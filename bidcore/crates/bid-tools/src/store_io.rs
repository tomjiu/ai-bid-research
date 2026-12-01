//! store_io.rs —— T-8 服务态持久化磁盘层（issue #11 批次 v3 / V3-1）。
//!
//! 定位：`DomainStore` 快照（bid-domain 纯函数面）↔ 磁盘的单桥。crate 纪律
//! 「bid-domain 零 IO」不变——本模块住 bid-tools（服务层），与 runner.rs 的
//! write_run 平级。
//!
//! ## 提交纪律（#411：写放大收口 + fsync）
//!
//! ```text
//! db.json       域快照（小、高频变更——bind/draft/review/override 每次都重写）
//! parsed-{sha8}.json  解析产物（大、低频变更——仅内容变化时落新文件）
//! ```
//!
//! - **原子性（无撕裂窗口）**：parsed 文件按内容寻址且**不可变**（同名即同容，
//!   写时若缺才落盘）→ db.json `parsed_ref` 的一次 rename 提交，前后崩溃
//!   均得完整的新/旧 pair（旧 parsed 文件永不就地改写——这是分离后仍无
//!   双文件撕裂的根因）；
//! - **fsync 纪律**：tmp `sync_all` 后才 rename（提交点前刷盘）；rename 后
//!   父目录 fsync（unix——目录项持久化；Windows 无目录 fsync 语义，文档化
//!   容忍：进程崩溃安全，掉电面依赖 NTFS 日志）；
//! - **写放大收口**：域-only 高频路径只重写 db.json（数十 MB 的 parsed 块
//!   文本不再随行）；parsed 内容变化（import/extract 低频路径）才落新文件。
//!
//! 版本门（borrow：mdcore `schema_version_gate` 测试口径）：
//! - v1：`parsed` 内联在 db.json（旧快照，加性迁移继续可载）；
//! - v2：`parsed_ref: "parsed-{sha8}.json" | null` 指向内容寻址文件（当前）；
//! - 高于当前支持版本 → `SchemaUnsupported` 响亮拒绝（不猜测降级加载）。
//!
//! 损坏语义（borrow：mdcore `corrupt_file_rejected_not_guessed`）：坏 JSON →
//! `Corrupt`（带 serde 行列定位），原文件保留不覆写——fail-closed 不猜测。
//! `parsed_ref` 指向的文件缺失/损坏 → 同样 `Corrupt`（不猜测空 parsed）。

use bid_domain::StoreSnapshot;
use bid_parse::ParsedFile;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 服务态数据库文件名（store 目录内）。
pub const DB_FILE: &str = "db.json";

/// parsed 内容寻址文件名前缀（`parsed-{sha8}.json`——sha8 = 序列化字节的
/// SHA-256 前 8 个十六进制位，碰撞面由完整字节比对兜底：同名必先比对内容）。
const PARSED_PREFIX: &str = "parsed-";
const PARSED_SUFFIX: &str = ".json";

/// 当前包装 schema 版本（v2：parsed_ref 分离；v1：parsed 内联——可载可升格）。
const WRAPPER_SCHEMA_VERSION: u32 = 2;

fn wrapper_default_version() -> u32 {
    1 // 缺省 = v1（首版快照无该字段）
}

/// 服务态快照 IO 错误（typed——调用方按变体分支，不解析 message）。
#[derive(Debug)]
pub enum StoreIoError {
    Io(std::io::Error),
    Serialize(serde_json::Error),
    /// schema_version 高于当前支持（未来数据遇旧代码——响亮拒绝不猜测）
    SchemaUnsupported { found: u32, supported: u32 },
    /// JSON 语法损坏 / 域语义不完整（restore 拒绝面）——原文件保留
    Corrupt(String),
    /// #186（AUD2-2）：跨进程 lost-update 防线——盘上 content_version
    /// 高于本内存态（另一进程已提交新版本），本态整态覆盖会静默吞掉
    /// 先写者全部变更。拒绝并要求调用方重载（mang-app 指纹重开 / bid-mcp
    /// 重启）后再写。
    StaleOverwrite { disk: u64, mine: u64 },
}

impl std::fmt::Display for StoreIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreIoError::Io(e) => write!(f, "store IO 失败: {e}"),
            StoreIoError::Serialize(e) => write!(f, "store 序列化失败: {e}"),
            StoreIoError::SchemaUnsupported { found, supported } => write!(
                f, "快照 schema_version={found} 高于当前支持 {supported}（升级程序后重试）"
            ),
            StoreIoError::Corrupt(why) => write!(f, "快照损坏（拒绝加载，原文件保留）: {why}"),
            StoreIoError::StaleOverwrite { disk, mine } => write!(
                f,
                "跨进程 lost-update 防线拒绝陈旧覆盖：盘上 content_version={disk} 高于内存 {mine}——另一进程（bid-mcp-stdio / Agent）已提交新版本，本内存态已过期；重载后再写，不得直接覆盖"
            ),
        }
    }
}

impl std::error::Error for StoreIoError {}

/// 磁盘上的服务态全量（v2：域快照 + parsed 内容寻址引用）。
///
/// - `domain`：[`StoreSnapshot`]（schema_version 自带——域级版本独立演进）；
/// - `parsed_ref`：`Some("parsed-{sha8}.json")` 指向同目录不可变文件；
///   `None` = 无解析产物（不落空文件）；
/// - v1 兼容：`parsed` 内联字段继续可读（`#[serde(default)]`——旧快照
///   加载后在 [`StoreFile::save`] 时升格 v2，不就地改写旧文件）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ServiceSnapshot {
    #[serde(default = "wrapper_default_version")]
    schema_version: u32,
    domain: StoreSnapshot,
    /// v2：内容寻址引用（与 v1 内联字段互斥——save 恒写 ref，load 双兼容）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parsed_ref: Option<String>,
    /// v1 旧形态：内联 parsed（只读兼容面——save 不再写出该字段）。
    #[serde(default, skip_serializing)]
    parsed: Vec<ParsedFile>,
}

impl ServiceSnapshot {
    /// v2 构造（parsed 走内容寻址分离）。
    fn v2(domain: StoreSnapshot, parsed_ref: Option<String>) -> Self {
        Self { schema_version: WRAPPER_SCHEMA_VERSION, domain, parsed_ref, parsed: Vec::new() }
    }
}

/// 存储目录句柄（`{dir}/db.json`）。
pub struct StoreFile {
    dir: PathBuf,
    /// #249（audit-r4 M-a）parsed 名字复用缓存：save 高频路径（每个写工具
    /// 末尾 auto_checkpoint）在 parsed 未变（gen 命中）时跳过 GB 级
    /// to_vec + SHA-256。gen 由调用方（service checkpoint 面）维护：
    /// parsed 唯一写点 import_files 每次变更 +1，save 成功后记 (gen, name)
    /// ——gen 一致即「逐字节未变」的强判据（同一 Vec 无人改动）。
    /// RefCell：save 是 `&self`（写序不可变借用——与 #186 陈旧检测同构）。
    parsed_cache: std::cell::RefCell<Option<ParsedNameCache>>,
}

/// #249：parsed 内容寻址名复用缓存条目。
#[derive(Debug)]
struct ParsedNameCache {
    /// 调用方维护的 parsed 世代号（变更必 +1）。
    gen: u64,
    /// 上次 save 落盘的内容寻址名（parsed-{sha8}.json）。
    name: String,
}

impl StoreFile {
    /// 存储目录（工作区锚点——`db.json`、`chapters/`、导出产物共用根）。
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn new(dir: impl AsRef<Path>) -> Self {
        StoreFile {
            dir: dir.as_ref().to_path_buf(),
            parsed_cache: std::cell::RefCell::new(None),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(DB_FILE)
    }

    /// 加载服务态全量（None = 目录无 db.json——首启空态）。
    ///
    /// 双兼容：v2（parsed_ref → 内容寻址文件）与 v1（parsed 内联）。
    pub fn load(&self) -> Result<Option<(StoreSnapshot, Vec<ParsedFile>)>, StoreIoError> {
        let path = self.path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).map_err(StoreIoError::Io)?;
        let value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| StoreIoError::Corrupt(format!("db.json 语法损坏: {e}")))?;
        let svc: ServiceSnapshot = migrate(value)?;
        let parsed = match &svc.parsed_ref {
            Some(name) => {
                // fail-closed：ref 指向的文件缺失/名字不合法/内容损坏 → Corrupt
                // （不猜测空 parsed——静默空面会让 extract 面看起来「无输入」）。
                if !is_valid_parsed_name(name) {
                    return Err(StoreIoError::Corrupt(format!(
                        "parsed_ref 名字非法（需 parsed-{{sha8}}.json）: {name}"
                    )));
                }
                let ppath = self.dir.join(name);
                let praw = std::fs::read_to_string(&ppath).map_err(|e| {
                    StoreIoError::Corrupt(format!(
                        "parsed_ref 文件缺失/不可读（{name}）: {e}"
                    ))
                })?;
                serde_json::from_str(&praw).map_err(|e| {
                    StoreIoError::Corrupt(format!("{name} 语法损坏: {e}"))
                })?
            }
            None => svc.parsed, // v1 内联（v2 无 parsed 时也是空表）
        };
        Ok(Some((svc.domain, parsed)))
    }

    /// 保存服务态全量（fsync + tmp + rename 原子提交；失败时原文件不动）。
    ///
    /// 兼容入口：无世代号担保 → 永远全量重算（旧语义零变化）；增量写路径
    /// 走 [`StoreFile::save_with_gen`]（#249 写放大收口）。
    pub fn save(&self, domain: &StoreSnapshot, parsed: &[ParsedFile]) -> Result<(), StoreIoError> {
        self.save_with_gen(domain, parsed, None)
    }

    /// #249（audit-r4 M-a）带 parsed 世代号的 save——输入不变（gen 一致）
    /// 时复用上次内容寻址名，跳过 GB 级序列化 + SHA-256。
    ///
    /// 正确性链：parsed 唯一写点 import_files 每次变更 +1 gen → gen 一致
    /// ⇒ parsed 逐字节未变 ⇒ 序列化字节相同 ⇒ 内容寻址名相同（不可变文件
    /// 同名即同容）。缓存命中后仍验证盘上文件在位（外部删除/隔离 → 全量
    /// 重算重落，fail-visible——见 `save_with_stable_gen_recovers_when
    /// _cached_file_vanishes` 钉）。
    ///
    /// 写序（#411）不变：
    /// 1. parsed 内容寻址落盘（仅缺时写；缓存命中时完全跳过）；
    /// 2. db.json v2 tmp 写盘 → sync_all → rename；
    /// 3. 父目录 fsync + GC 未引用 parsed 文件。
    pub fn save_with_gen(
        &self,
        domain: &StoreSnapshot,
        parsed: &[ParsedFile],
        parsed_gen: Option<u64>,
    ) -> Result<(), StoreIoError> {
        std::fs::create_dir_all(&self.dir).map_err(StoreIoError::Io)?;

        // #186（AUD2-2）：写前陈旧检测——盘上 content_version 高于本内存态
        // 时拒绝（双进程共写是设计预期场景：mang-app 侧指纹重开只防自己读
        // 陈旧，防不了 bid-mcp 侧陈旧覆盖）。盘上读不出（损坏/锁窗口/首建）
        // → 放行（与 GC 的 Unreadable 同保守面——不能因读不出阻塞正常写）。
        if let Some(disk) = self.disk_content_version() {
            let mine = domain.project.as_ref().map(|p| p.content_version);
            let stale = match mine {
                Some(m) => disk > m,
                // 内存无项目而盘上有项目：空态覆盖会吞掉整项目——同拒
                None => true,
            };
            if stale {
                return Err(StoreIoError::StaleOverwrite {
                    disk,
                    mine: mine.unwrap_or(0),
                });
            }
        }

        // ---- 1. parsed 内容寻址落盘（仅在文件缺时写入；#249 缓存命中则全跳）
        let parsed_ref = if parsed.is_empty() {
            // 空面清缓存：防「空 → 非空同 gen」的假命中（防御深度——
            // gen 单调递增本身已拒此面，双保险零成本）。
            self.parsed_cache.borrow_mut().take();
            None
        } else {
            // 缓存命中：gen 一致 + 盘上文件在位 → 复用名字（跳过序列化+哈希）
            let hit = parsed_gen.and_then(|g| {
                self.parsed_cache
                    .borrow()
                    .as_ref()
                    .filter(|c| c.gen == g)
                    .map(|c| c.name.clone())
            });
            match hit.filter(|name| self.dir.join(name).exists()) {
                Some(name) => Some(name),
                None => {
                    let bytes = serde_json::to_vec(parsed).map_err(StoreIoError::Serialize)?;
                    let name = parsed_file_name(&bytes);
                    let ppath = self.dir.join(&name);
                    if !ppath.exists() {
                        write_fsync_atomic(&ppath, &bytes).map_err(StoreIoError::Io)?;
                    }
                    if let Some(g) = parsed_gen {
                        *self.parsed_cache.borrow_mut() =
                            Some(ParsedNameCache { gen: g, name: name.clone() });
                    }
                    Some(name)
                }
            }
        };

        // ---- 2. db.json v2（域面 + ref）原子提交
        let svc = ServiceSnapshot::v2(domain.clone(), parsed_ref);
        let json = serde_json::to_string_pretty(&svc).map_err(StoreIoError::Serialize)?;
        write_fsync_atomic(&self.path(), json.as_bytes()).map_err(StoreIoError::Io)?;

        // ---- 3. GC：清除未被引用的 parsed 文件（单进程串行——服务态无并发写）
        self.gc_parsed()?;
        Ok(())
    }

    /// 盘上 db.json 的 content_version（#186 陈旧检测用）。
    ///
    /// None = 读不出（无文件/IO 失败/解析失败）——保守放行面，与
    /// [`StoreFile::current_parsed_ref_state`] 的 Unreadable 语义同族：
    /// 「读不出」与「盘上旧」是两种语义，前者不得阻塞正常写。
    fn disk_content_version(&self) -> Option<u64> {
        let raw = std::fs::read_to_string(self.path()).ok()?;
        let svc: ServiceSnapshot = serde_json::from_str(&raw).ok()?;
        svc.domain.project.as_ref().map(|p| p.content_version)
    }

    /// 删除目录内未被 db.json 引用的 `parsed-*.json`。
    ///
    /// 失败容忍（GC 是优化不是语义面——残留文件不影响正确性，下次再清）。
    ///
    /// #460 语义分流：db.json **存在但读/解析失败**（Defender 锁窗口或损坏）
    /// → 跳过本轮 GC——读不出引用时当作 keep=None 删光 parsed 文件会误删
    /// 步骤 1/2 刚落盘刚引用的那份（db.json 的 parsed_ref 悬空 → 下次 load
    /// 报 Corrupt）。「读不出」与「无引用」是两种语义，不得共用 None。
    fn gc_parsed(&self) -> Result<(), StoreIoError> {
        let keep = match self.current_parsed_ref_state() {
            ParsedRefState::Ref(name) => Some(name),
            ParsedRefState::NoRef => None, // v1 内联 / v2 空 parsed：文件本就不该在，可清
            ParsedRefState::Unreadable => return Ok(()), // 读/解析失败：跳过本轮，残留留下轮
        };
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(_) => return Ok(()),
        };
        for ent in entries.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if is_valid_parsed_name(&fname) && Some(&fname) != keep.as_ref() {
                let _ = std::fs::remove_file(ent.path()); // 失败留待下轮
            }
        }
        Ok(())
    }

    /// db.json 引用状态（#460 三态——取代旧 Option<String> 的两义面）。
    ///
    /// - `NoRef`：无 db.json，或可读但无 ref（v1 内联 / v2 空 parsed）；
    /// - `Unreadable`：db.json 存在但读失败（锁/IO）或解析失败（损坏）——
    ///   引用未知，消费方（GC）应保守跳过；
    /// - `Ref`：读成功且带 ref。
    fn current_parsed_ref_state(&self) -> ParsedRefState {
        let raw = match std::fs::read_to_string(self.path()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ParsedRefState::NoRef
            }
            Err(_) => return ParsedRefState::Unreadable,
        };
        match serde_json::from_str::<ServiceSnapshot>(&raw) {
            Ok(s) => match s.parsed_ref {
                Some(name) => ParsedRefState::Ref(name),
                None => ParsedRefState::NoRef,
            },
            // 解析失败与读失败同等保守：不猜引用面（损坏件可能正是刚写的）
            Err(_) => ParsedRefState::Unreadable,
        }
    }
}

/// `parsed-{sha8}.json` 名字合法性（防 ref 注入路径面——只接受本格式）。
fn is_valid_parsed_name(name: &str) -> bool {
    name.starts_with(PARSED_PREFIX)
        && name.ends_with(PARSED_SUFFIX)
        && name.len() == PARSED_PREFIX.len() + 8 + PARSED_SUFFIX.len()
        && name[PARSED_PREFIX.len()..name.len() - PARSED_SUFFIX.len()]
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
}

/// parsed 内容寻址名：`parsed-{sha8}.json`（sha8 = SHA-256 前 8 位 hex）。
fn parsed_file_name(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(8);
    for b in &digest[..4] {
        let _ = write!(hex, "{b:02x}");
    }
    format!("{PARSED_PREFIX}{hex}{PARSED_SUFFIX}")
}

/// 原子写 + fsync 纪律：tmp 写盘 → sync_all → rename → 父目录 fsync（unix）。
///
/// Windows：目录 fsync 无对应语义（std 无目录句柄 sync）——文档化容忍，
/// 进程崩溃安全（rename 原子），掉电面依赖 NTFS 日志。
///
/// #460：`File::create` / `fs::rename` 接瞬态重试（Windows Defender 扫描
/// 窗口撞锁 → os error 2/5/32；实测证据：e2e_pipeline 假红两撞，见 issue）。
///
/// #564 复发修正：**create / rename 必须作为同一重试单元**。旧版对两者
/// 各自单独重试（3×50ms），存在结构性不可自愈面——若 Defender 在 create
/// 与 rename 之间抢走/隔离了 tmp 文件，rename 单独重试是在重试一个必然
/// 失败的操作（源不存在，os error 2 恒返），烧完预算后失败。实测：main
/// f0e3ca9a（#461 已合入）run 992 仍红，e2e 启动后 140ms panic = 3 次尝试
/// × 2 次 50ms 退避被完整烧穿的时间线。修正后整个「create→write→sync→
/// **单一真源（#546）**：本函数是全仓唯一的 `write_fsync_atomic` 定义点
/// ——[`profile_io`]（bidder-profile.json 落盘）改调此处，不再自备副本。
/// 原双副本纪律分裂面：#457（profile_io 自备）× #460/#461（本处加有界
/// 重试）——收敛后重试语义自动覆盖两侧。返回裸 [`std::io::Result`]：
/// 错误类型适配（StoreIoError::Io / FormError::Io）由调用方 map_err 承担。
///
/// rename」序列作为一个闭包进 retry_transient：任何一步瞬态失败 → 重做
/// 全序列（重建 tmp）。#411 的 fsync 纪律不变——重试只针对路径竞态，
/// 不取消刷盘；sync_all 也随之获得瞬态重试覆盖。
pub fn write_fsync_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {


    // #186（AUD2-2）：tmp 名唯一化（pid + nanos）——原固定名 `db.json.tmp`
    // 两个并发写者互踩同一 tmp（A truncate 后 B 覆写，A 的 rename 提交的
    // 是 B 的内容——无感知数据错位）。唯一名后各写各的 tmp，rename 各自
    // 提交；崩溃残骸由目录属主清理（与固定名时代同面，不新增）。
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), nanos));
    // 重试耗尽后清 tmp 残骸（#457 增量，#546 统一后两侧同享）——
    // 注意闭包内部的重试成功路径不经过此分支。
    if let Err(e) = retry_transient(|| -> std::io::Result<()> {


        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?; // 提交点前刷盘（#411）
        drop(f); // 关句柄再 rename（Windows: 句柄在开时 rename 失败面更大）
        std::fs::rename(&tmp, path)?; // 原子提交点
        Ok(())
    }) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }



    if cfg!(unix) {
        if let Some(parent) = path.parent() {
            if let Ok(d) = std::fs::File::open(parent) {
                let _ = d.sync_all(); // 目录项持久化（best-effort）
            }
        }
    }
    Ok(())
}

/// db.json 引用状态三态（[`StoreFile::current_parsed_ref_state`] 返回值）。
enum ParsedRefState {
    /// 无 db.json / 可读但无 ref（v1 内联、v2 空 parsed）。
    NoRef,
    /// db.json 存在但读/解析失败——引用未知，消费方应保守跳过。
    Unreadable,
    /// 读成功且带 ref。
    Ref(String),
}

/// #460：Windows 瞬态 IO 错误判定（Defender 扫描窗口/文件锁竞态）。
///
/// - 2 = ERROR_FILE_NOT_FOUND（rename 源被隔离/抢先移走）；
/// - 5 = ERROR_ACCESS_DENIED（ACL/扫描器占用）；
/// - 32 = ERROR_SHARING_VIOLATION（经典共享锁）。
///
/// 只列“重试可能自愈”的；其余（磁盘满/权限/路径非法）直报不重试。
fn is_transient_io_error(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(2) | Some(5) | Some(32))
}

/// #460/#564：瞬态错误有界重试（6 次指数退避 50→800ms，零依赖）。
///
/// 成功返回 Ok；非瞬态错误或耗尽重试后返回最后一次 Err（fail-closed）。
/// 与 #447（annotations 读面）同模式，本处是写面（create→write→sync→
/// rename 全序列单元，见 [`write_fsync_atomic`]）。
///
/// #564 预算扩容依据：旧版 3×50ms（累计退避 100ms）在 GH Actions Windows
/// runner 上被实测烧穿（main f0e3ca9a run 992，e2e 启动 140ms panic）。
/// Defender 对新落盘文件的扫描窗口可达数百毫秒至秒级，指数退避把累计
/// 预算提到 1.55s（50+100+200+400+800ms），正常路径零退避零开销。
fn retry_transient<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const ATTEMPTS: u32 = 6;
    const BASE_BACKOFF_MS: u64 = 50;
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..ATTEMPTS {
        match op() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let transient = is_transient_io_error(&e);
                last_err = Some(e);
                if !transient || attempt + 1 == ATTEMPTS {
                    break;
                }
                // 指数退避：50ms << attempt（50/100/200/400/800，#564）
                let backoff = BASE_BACKOFF_MS << attempt;
                std::thread::sleep(std::time::Duration::from_millis(backoff));
            }
        }
    }
    Err(last_err.expect("循环至少遇错一次才会跳出"))
}

/// 版本门 + 迁移（v1 内联 / v2 引用双兼容直通；未来版本在此逐级升格）。
fn migrate(value: serde_json::Value) -> Result<ServiceSnapshot, StoreIoError> {
    let found = value
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(WRAPPER_SCHEMA_VERSION); // 缺省 = 1（首版快照无该字段）
    if found > WRAPPER_SCHEMA_VERSION {
        return Err(StoreIoError::SchemaUnsupported { found, supported: WRAPPER_SCHEMA_VERSION });
    }
    serde_json::from_value(value).map_err(|e| {
        StoreIoError::Corrupt(format!("db.json 结构不匹配（字段级）: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bid_domain::{DomainStore, ParseStatus, STORE_SCHEMA_VERSION};

    /// borrow：mdcore `sidecar.rs::save_load_roundtrip_and_atomicity`（792-845）
    /// ——快照读写往返全等 + `.tmp` rename 清除（原子写不留残骸）。
    #[test]
    fn save_load_roundtrip_and_atomicity() {
        let dir = std::env::temp_dir().join(format!("bid-store-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        // 构造带全集合的域快照
        let mut store = DomainStore::new();
        store.create_project("往返项目", "ZFCG-2026-RT-001", "明标", "rt-key").unwrap();
        store.upsert_file("A-招标文件.docx", "招标文件", "aa", 3, 1, 30, 0,
                          ParseStatus::Ok, "engine-docx @ test").unwrap();
        let snap = store.to_snapshot();
        let parsed = vec![ParsedFile {
            name: "A-招标文件.docx".into(), sha256: "aa".into(), pages: 3, tables: 1,
            has_text_layer: true, ocr_blocks: 0,
            blocks: vec![bid_parse::Block { idx: 0, kind: bid_parse::BlockKind::Para,
                locator: "第一章".into(), text: "往返块".into(), cells: vec![] }],
            parse_summary: "test".into(), components: vec![],
        }];
        sf.save(&snap, &parsed).unwrap();
        // 原子性：tmp 已被 rename 清除
        assert!(!dir.join(format!("{DB_FILE}.tmp")).exists(), "临时文件必须被 rename 清除");
        // 往返全等（域面 + 解析面）
        let (snap2, parsed2) = sf.load().unwrap().unwrap();
        assert_eq!(snap2, snap, "域快照往返必须全等");
        assert_eq!(parsed2, parsed, "解析产物往返必须全等");
        // 恢复后语义等价
        let store2 = DomainStore::restore(snap2).unwrap();
        assert_eq!(store2.project().unwrap().id, store.project().unwrap().id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// borrow：mdcore `sidecar.rs::schema_version_gate`（847-863）
    /// ——未来版本响亮拒绝（不猜测降级加载）。
    #[test]
    fn schema_version_gate_rejects_future_versions() {
        let dir = std::env::temp_dir().join(format!("bid-store-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let future = serde_json::json!({
            "schema_version": 99,
            "domain": { "schema_version": STORE_SCHEMA_VERSION }
        });
        std::fs::write(sf.path(), serde_json::to_string(&future).unwrap()).unwrap();
        match sf.load() {
            Err(StoreIoError::SchemaUnsupported { found: 99, supported: 2 }) => (),
            other => panic!("未来版本必须 SchemaUnsupported 响亮拒绝，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// borrow：mdcore `sidecar.rs::corrupt_file_rejected_not_guessed`（865-873）
    /// ——坏 JSON 拒载（原文件保留不覆写）。
    #[test]
    fn corrupt_file_rejected_not_guessed() {
        let dir = std::env::temp_dir().join(format!("bid-store-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(sf.path(), b"{ not valid").unwrap();
        match sf.load() {
            Err(StoreIoError::Corrupt(msg)) => {
                assert!(msg.contains("语法损坏"), "损坏分类可辨识: {msg}");
            }
            other => panic!("坏 JSON 必须 Corrupt 拒载，实际: {other:?}"),
        }
        // 原文件保留（不被读半路覆写）
        assert!(sf.path().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 加性迁移面：缺新集合字段的旧版 JSON（v1 最小面）可加载，缺省空集合。
    #[test]
    fn legacy_minimal_snapshot_loads_with_defaults() {
        let dir = std::env::temp_dir().join(format!("bid-store-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 模拟「V3.1 之前」的最小快照：无 evidences/sections/parsed 字段、
        // 无 schema_version（首版缺省 = 1）
        let legacy = serde_json::json!({
            "domain": {
                "project": {
                    "id": "PRJ-0001", "name": "旧项目", "code": "C", "mode": "明标",
                    "status": "REQUIREMENTS_EXTRACTED", "content_version": 3,
                    "external_key": "legacy-key"
                },
                "files": [{ "id": "TF-0002", "name": "A.docx", "kind": "招标文件",
                    "sha256": "aa", "pages": 1, "tables": 0, "chunks": 5, "ocr_blocks": 0,
                    "parse_status": "ok", "parse_summary": "" }],
                "requirements": [],
                "id_seq": 2
            }
        });
        std::fs::write(sf.path(), serde_json::to_string(&legacy).unwrap()).unwrap();
        let (snap, parsed) = sf.load().unwrap().unwrap();
        assert_eq!(snap.schema_version, STORE_SCHEMA_VERSION, "缺省 schema_version = 1");
        assert_eq!(snap.evidences.len(), 0, "旧版无证据集合 → 空集合加载（加性迁移）");
        assert_eq!(snap.sections.len(), 0, "旧版无章节树 → 空集合加载");
        assert!(parsed.is_empty(), "旧版无 parsed → 空集合加载");
        let store = DomainStore::restore(snap).unwrap();
        assert_eq!(store.files().len(), 1, "既有面无损");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 确定性：同状态双保存字节一致（断点续跑的对账地基——run_tests T13 口径）。
    #[test]
    fn double_save_is_byte_identical() {
        let dir = std::env::temp_dir().join(format!("bid-store-det-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        let mut store = DomainStore::new();
        store.create_project("确定性", "C-DET", "暗标", "det-key").unwrap();
        let snap = store.to_snapshot();
        sf.save(&snap, &[]).unwrap();
        let b1 = std::fs::read(sf.path()).unwrap();
        sf.save(&snap, &[]).unwrap();
        let b2 = std::fs::read(sf.path()).unwrap();
        assert_eq!(b1, b2, "同状态双保存必须字节一致（serde 无序性防线：HashMap 需稳定）");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空目录 = 首启（None——不伪装「有库」）。
    #[test]
    fn missing_dir_is_fresh_start() {
        let dir = std::env::temp_dir().join(format!("bid-store-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        assert!(sf.load().unwrap().is_none(), "无 db.json = 首启空态");
        // save 自建目录
        let mut store = DomainStore::new();
        store.create_project("p", "c", "明标", "k").unwrap();
        sf.save(&store.to_snapshot(), &[]).unwrap();
        assert!(sf.load().unwrap().is_some(), "保存后可加载");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─────────────────────────── #411：写放大收口 + fsync + v2 分离 ──────────

    fn tmp_store(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bid-store-411-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn parsed_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("parsed-") && n.ends_with(".json"))
            .collect()
    }

    fn sample_parsed(text: &str) -> Vec<ParsedFile> {
        vec![ParsedFile {
            name: "A-招标文件.docx".into(), sha256: "aa".into(), pages: 1, tables: 0,
            has_text_layer: true, ocr_blocks: 0,
            blocks: vec![bid_parse::Block { idx: 0, kind: bid_parse::BlockKind::Para,
                locator: "第一章".into(), text: text.into(), cells: vec![] }],
            parse_summary: "test".into(), components: vec![],
        }]
    }

    /// 验收①：同 parsed 双 save（domain 变更）→ 只 1 个 parsed 文件、ref 复用
    /// ——写放大收口实证（域-only 高频路径不重写数十 MB parsed）。
    #[test]
    fn domain_only_saves_reuse_parsed_file() {
        let dir = tmp_store("amp");
        let sf = StoreFile::new(&dir);
        let mut store = DomainStore::new();
        store.create_project("放大", "AMP-1", "明标", "amp-key").unwrap();
        let parsed = sample_parsed("初始解析块");

        sf.save(&store.to_snapshot(), &parsed).unwrap();
        let first = parsed_files(&dir);
        assert_eq!(first.len(), 1, "首次落盘恰 1 个 parsed 文件");
        let ref_name = first[0].clone();

        // 域变更（模拟 bind/draft/review/override 后的 checkpoint）× 3
        // （单项目存储——用 upsert_file 制造域面变化，同真实 checkpoint 面貌）
        for i in 0..3 {
            store.upsert_file(&format!("域变更证据{i}.txt"), "证据", &format!("sha-{i}"),
                              1, 0, 5, 0, ParseStatus::Ok, "").unwrap();
            sf.save(&store.to_snapshot(), &parsed).unwrap();
        }
        assert_eq!(parsed_files(&dir), vec![ref_name], "同 parsed 的域-only save 复用同一文件（不重写）");
        // db.json 不含 parsed 内联（v2 分离实证）：块文本不得出现在 db.json
        let db = std::fs::read_to_string(sf.path()).unwrap();
        assert!(!db.contains("初始解析块"), "db.json 不内联 parsed 块文本");
        assert!(db.contains("parsed_ref"), "v2 形态：db.json 持 parsed_ref");
        // 往返
        let (snap, p2) = sf.load().unwrap().unwrap();
        assert_eq!(p2, parsed);
        assert_eq!(snap, store.to_snapshot());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收②：v1 内联快照（含 parsed）继续可载；保存后升格 v2。
    #[test]
    fn v1_inline_upgrades_to_v2_on_save() {
        let dir = tmp_store("v1up");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 手工构造 v1 内联快照（无 schema_version 字段 = 缺省 v1）
        let mut store = DomainStore::new();
        store.create_project("旧项目", "V1-UP", "明标", "v1-key").unwrap();
        let snap = store.to_snapshot();
        let v1 = serde_json::json!({
            "domain": serde_json::to_value(&snap).unwrap(),
            "parsed": serde_json::to_value(sample_parsed("旧内联块")).unwrap(),
        });
        std::fs::write(sf.path(), serde_json::to_string(&v1).unwrap()).unwrap();

        // v1 可载（内联 parsed 读回）
        let (s1, p1) = sf.load().unwrap().unwrap();
        assert_eq!(p1, sample_parsed("旧内联块"), "v1 内联 parsed 可载");
        assert_eq!(s1, snap);

        // 保存 → 升格 v2（ref 分离 + 内联消失）
        sf.save(&snap, &p1).unwrap();
        let db = std::fs::read_to_string(sf.path()).unwrap();
        assert!(!db.contains("旧内联块"), "升格后 db.json 不再内联");
        assert!(db.contains("\"schema_version\": 2"), "升格为 v2");
        let (_, p2) = sf.load().unwrap().unwrap();
        assert_eq!(p2, p1, "升格往返语义等价");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收③：崩溃窗口原子性——新 parsed 文件在场 + 旧 db.json（rename 前崩溃）
    /// → 旧 pair 完整可载；新 db + 新 parsed（rename 后）→ 新 pair 可载。
    /// 不可变文件（同名即同容）是「分离后仍无撕裂」的根因。
    #[test]
    fn crash_window_yields_consistent_pair() {
        let dir = tmp_store("crash");
        let sf = StoreFile::new(&dir);
        let mut store = DomainStore::new();
        store.create_project("崩溃窗", "CR-1", "明标", "cr-key").unwrap();

        // 旧 pair 落盘
        let old_parsed = sample_parsed("旧版本内容");
        sf.save(&store.to_snapshot(), &old_parsed).unwrap();
        let old_db = std::fs::read(sf.path()).unwrap();
        let old_ref = parsed_files(&dir)[0].clone();

        // 模拟「parsed 新文件已落盘、db.json rename 前崩溃」：只走 save 的
        // 步骤①（新 parsed 内容寻址落盘），不走步骤②（db rename）与
        // 步骤③（GC）——旧 db/旧 parsed 均不动，与真实崩溃现场一致。
        let new_parsed = sample_parsed("新版本内容——文件更大一些，内容不同");
        let new_bytes = serde_json::to_vec(&new_parsed).unwrap();
        let new_ref = parsed_file_name(&new_bytes);
        write_fsync_atomic(&dir.join(&new_ref), &new_bytes).unwrap();
        assert_ne!(old_ref, new_ref, "新旧 parsed 是不同内容寻址文件");
        // 步骤①不动 db.json（字节不变——rename 才是提交点）
        assert_eq!(std::fs::read(sf.path()).unwrap(), old_db,
            "parsed 落盘阶段 db.json 必须保持字节不变（提交点 = db rename）");
        // 崩溃窗口：新 parsed 文件在场 + 旧 db.json → 旧 pair 完整可载
        let (s_old, p_old) = sf.load().unwrap().unwrap();
        assert_eq!(p_old, old_parsed, "崩溃窗口：旧 db + 旧 ref 文件（不可变仍在）→ 旧 pair 完整");
        assert_eq!(s_old, store.to_snapshot());
        // 正常完成态：完整 save → 新 pair，GC 清旧
        sf.save(&store.to_snapshot(), &new_parsed).unwrap();
        let (_, p_new) = sf.load().unwrap().unwrap();
        assert_eq!(p_new, new_parsed, "正常态：新 pair 完整");
        assert_eq!(parsed_files(&dir), vec![new_ref], "GC 后只剩新引用");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收④：parsed_ref 指向缺失文件 → Corrupt 响亮拒绝（fail-closed 不猜测）。
    #[test]
    fn missing_parsed_ref_is_corrupt_not_silent_empty() {
        let dir = tmp_store("missref");
        let sf = StoreFile::new(&dir);
        let mut store = DomainStore::new();
        store.create_project("缺引用", "MR-1", "明标", "mr-key").unwrap();
        sf.save(&store.to_snapshot(), &sample_parsed("将被删的块")).unwrap();
        // 删掉 parsed 文件（模拟外部破坏/盘损）
        std::fs::remove_file(dir.join(&parsed_files(&dir)[0])).unwrap();
        match sf.load() {
            Err(StoreIoError::Corrupt(msg)) => {
                assert!(msg.contains("缺失"), "缺失面可辨识: {msg}");
            }
            other => panic!("parsed_ref 缺文件必须 Corrupt，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收⑤：GC——parsed 内容变化后仅剩被引用文件；无 .tmp 残留。
    #[test]
    fn gc_keeps_only_referenced_parsed() {
        let dir = tmp_store("gc");
        let sf = StoreFile::new(&dir);
        let mut store = DomainStore::new();
        store.create_project("GC", "GC-1", "明标", "gc-key").unwrap();
        sf.save(&store.to_snapshot(), &sample_parsed("第一版")).unwrap();
        sf.save(&store.to_snapshot(), &sample_parsed("第二版")).unwrap();
        sf.save(&store.to_snapshot(), &sample_parsed("第三版")).unwrap();
        let left = parsed_files(&dir);
        assert_eq!(left.len(), 1, "三代 parsed 只剩被引用的一个");
        let (_, p) = sf.load().unwrap().unwrap();
        assert_eq!(p, sample_parsed("第三版"), "幸存者 = 最新引用");
        // 回到旧内容 → 旧文件名复现（内容寻址缓存效应）且仍只有 1 个
        sf.save(&store.to_snapshot(), &sample_parsed("第一版")).unwrap();
        assert_eq!(parsed_files(&dir).len(), 1);
        let (_, p) = sf.load().unwrap().unwrap();
        assert_eq!(p, sample_parsed("第一版"));
        // 无 tmp 残留（fsync 原子写不留残骸）
        let tmps: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(tmps.is_empty(), "无 .tmp 残骸: {tmps:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 名字面防御：parsed_ref 注入路径（`../`）→ 拒载（名字格式门）。
    #[test]
    fn parsed_ref_path_injection_rejected() {
        let dir = tmp_store("inject");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = DomainStore::new();
        store.create_project("注入", "INJ-1", "明标", "inj-key").unwrap();
        let evil = serde_json::json!({
            "schema_version": 2,
            "domain": serde_json::to_value(store.to_snapshot()).unwrap(),
            "parsed_ref": "../../etc/passwd"
        });
        std::fs::write(sf.path(), serde_json::to_string(&evil).unwrap()).unwrap();
        match sf.load() {
            Err(StoreIoError::Corrupt(msg)) => {
                assert!(msg.contains("非法"), "注入面可辨识: {msg}");
            }
            other => panic!("路径注入 ref 必须 Corrupt，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ================================================= #460：瞬态重试 + GC 三态

    /// #460：瞬态错误分类——只有 2/5/32 是「重试可能自愈」面。
    #[test]
    fn transient_io_error_classification() {
        for code in [2, 5, 32] {
            assert!(
                is_transient_io_error(&std::io::Error::from_raw_os_error(code)),
                "os error {code} 应判瞬态"
            );
        }
        for code in [13, 28, 30] {
            // 13=permission(macos), 28=no space, 30=read-only fs
            assert!(
                !is_transient_io_error(&std::io::Error::from_raw_os_error(code)),
                "os error {code} 非瞬态（直报不重试）"
            );
        }
        // 无 os 码的错（如自定义/简单错误）不重试
        assert!(!is_transient_io_error(&std::io::Error::other("plain")));
    }

    /// #460：前两次瞬态错、第三次成功 → 重试自愈。
    #[test]
    fn retry_transient_recovers_within_budget() {
        let mut calls = 0;
        let r = retry_transient(|| {
            calls += 1;
            match calls {
                1 => Err(std::io::Error::from_raw_os_error(2)),
                2 => Err(std::io::Error::from_raw_os_error(32)),
                _ => Ok(calls),
            }
        });
        assert_eq!(r.unwrap(), 3, "第三次成功");
        assert_eq!(calls, 3, "恰好尝试三次");
    }

    /// #460/#564：瞬态错耗尽 6 次预算 → 报最后一次错（fail-closed 不吞）。
    ///
    /// 旧版预算 3 次；#564 复发实测烧穿后扩到 6 次指数退避（见
    /// retry_transient 文档）。
    #[test]
    fn retry_transient_fails_closed_after_exhaustion() {
        let mut calls = 0;
        let r = retry_transient(|| {
            calls += 1;
            Err::<(), _>(std::io::Error::from_raw_os_error(2))
        });
        let e = r.expect_err("耗尽必须报错");
        assert_eq!(e.raw_os_error(), Some(2), "报最后一次错");
        assert_eq!(calls, 6, "预算恰好 6 次（#564 扩容后），无无限重试");
    }

    /// #564 核心回归：**全序列重试自愈**——确定性建模「Defender 抢走
    /// tmp」场景：第 1 轮 create/write/sync 全成功，rename 提交点前 tmp
    /// 被隔离（remove）→ rename 报 os error 2（与线上同码）。
    ///
    /// 旧版 rename 单独重试在此形态下**永不可自愈**（重试的源永远不
    /// 在）；新版全序列单元第 2 轮重建 tmp → 提交成功。
    #[test]
    fn retry_whole_sequence_recovers_after_rename_source_vanished() {
        let dir = tmp_store("whole-seq-rename-vanish");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("db.json");
        let tmp = target.with_extension("json.tmp");

        let mut round = 0;
        let r = retry_transient(|| -> std::io::Result<()> {
            round += 1;
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(b"payload")?;
            f.sync_all()?;
            drop(f);
            if round == 1 {
                // Defender 在 rename 提交点前隔离了 tmp（#564 实测形态）
                std::fs::remove_file(&tmp)?;
                // 此时 rename 必然报 os error 2——与线上失败同码
                return Err(std::io::Error::from_raw_os_error(2));
            }
            std::fs::rename(&tmp, &target)?;
            Ok(())
        });
        assert!(r.is_ok(), "全序列重试必须自愈：{r:?}");
        assert_eq!(std::fs::read(&target).unwrap(), b"payload");
        assert_eq!(round, 2, "恰两轮：第一轮撞锁、第二轮重做全序列");
    }

    /// #564：全序列单元的 fail-closed 面——持续不可自愈的占用
    /// （tmp 位置被同名目录占据：Windows 上 File::create 报 error 5，
    /// Unix 报 EISDIR 21——两者都不在瞬态名单里）→ 一次即报，且目标文件
    /// 不被半截污染（rename 前不覆盖——原子性）。
    #[test]
    fn write_fsync_atomic_fail_closed_keeps_target_untouched() {
        let dir = tmp_store("whole-seq-fail-closed");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("db.json");
        // #186 tmp 名唯一化后，预置固定名 tmp 不再构成占用（这正是修复
        // 目的）。fail-closed 注入迁移：目标位置被目录占据——rename 提交
        // 点报 EISDIR/ENOTEMPTY（非瞬态，一次即报），目标不被半截污染。
        std::fs::create_dir_all(&target).unwrap(); // 目标位置被目录占据
        let r = write_fsync_atomic(&target, b"new-content");
        assert!(r.is_err(), "目标被目录占用必须报错（fail-closed）");
        assert!(
            target.is_dir(),
            "失败路径不得把目标目录替换成文件（rename 前不覆盖——原子性）"
        );
    }

    /// #460：非瞬态错误一次即返——不浪费预算（磁盘满等直报）。
    #[test]
    fn retry_transient_no_retry_on_non_transient() {
        let mut calls = 0;
        let r = retry_transient(|| {
            calls += 1;
            Err::<(), _>(std::io::Error::from_raw_os_error(28)) // ENOSPC
        });
        assert!(r.is_err());
        assert_eq!(calls, 1, "非瞬态只调一次（直报）");
    }

    /// #460 GC 三态之一（Unreadable）：db.json 损坏 → 跳过本轮——
    /// 刚落盘的 parsed 文件不得被误删（悬空引用防护）。
    #[test]
    fn gc_skips_when_db_json_corrupt_keeps_parsed_alive() {
        let dir = tmp_store("gc-corrupt");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 模拟「步骤 2 rename 后 Defender 锁窗口读到半截/损坏内容」：
        // 写一个合法 parsed 文件 + 损坏的 db.json
        std::fs::write(dir.join("parsed-0123abcd.json"), b"[]").unwrap();
        std::fs::write(sf.path(), b"{ not valid").unwrap();
        sf.gc_parsed().unwrap();
        assert!(
            dir.join("parsed-0123abcd.json").exists(),
            "db 读不出引用时必须跳过本轮 GC——parsed 误删 = db.json 悬空引用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #460 GC 三态之二（Ref）：正常引用保留、孤儿清除。
    #[test]
    fn gc_keeps_referenced_removes_orphan() {
        let dir = tmp_store("gc-ref");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = DomainStore::new();
        let snap = ServiceSnapshot::v2(store.to_snapshot(), Some("parsed-0123abcd.json".into()));
        std::fs::write(
            sf.path(),
            serde_json::to_string(&snap).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("parsed-0123abcd.json"), b"[]").unwrap(); // 被引用
        std::fs::write(dir.join("parsed-ffffeeee.json"), b"[]").unwrap(); // 孤儿
        sf.gc_parsed().unwrap();
        assert!(dir.join("parsed-0123abcd.json").exists(), "被引用的保留");
        assert!(!dir.join("parsed-ffffeeee.json").exists(), "孤儿被清");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #460 GC 三态之三（NoRef）：无 db.json（或 v1 内联）→ parsed 文件
    /// 本就不该在 → 照常清理（回归既有语义）。
    #[test]
    fn gc_with_no_db_removes_stray_parsed() {
        let dir = tmp_store("gc-noref");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("parsed-aaaa1111.json"), b"[]").unwrap();
        sf.gc_parsed().unwrap();
        assert!(
            !dir.join("parsed-aaaa1111.json").exists(),
            "无 db.json 时散落 parsed 可清（v1 内联语义不变）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #460 集成面：save（含 gc）在正常路径零回归——写两次（第二次内容
    /// 变化产生新 ref），老 parsed 被 GC、新 parsed + db.json 完整可载回。
    #[test]
    fn save_gc_roundtrip_zero_regression() {
        use bid_parse::{Block, BlockKind};
        let dir = tmp_store("gc-integ");
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = DomainStore::new();
        store.create_project("GC", "GC-1", "明标", "gc-key").unwrap();
        let mk = |text: &str| {
            vec![ParsedFile {
                name: "A.docx".into(),
                sha256: "aa11".into(),
                pages: 1,
                tables: 0,
                has_text_layer: true,
                ocr_blocks: 0,
                blocks: vec![Block {
                    idx: 0,
                    kind: BlockKind::Para,
                    locator: "第三章".into(),
                    text: text.into(),
                    cells: vec![],
                }],
                parse_summary: String::new(),
                components: vec![],
            }]
        };
        sf.save(&store.to_snapshot(), &mk("v1 内容")).unwrap();
        sf.save(&store.to_snapshot(), &mk("v2 内容——产生新内容寻址名")).unwrap();
        // 载回完整（db.json 引用的 parsed 在位、可解析）
        let (snap, parsed) = sf.load().unwrap().unwrap();
        assert_eq!(parsed.len(), 1, "新版本 parsed 可载回");
        assert_eq!(parsed[0].blocks.len(), 1);
        assert!(snap.project.is_some(), "domain 完整");
        // 旧 parsed 已被 GC（只留当前引用的 parsed）
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("parsed-"))
            .collect();
        assert_eq!(leftovers.len(), 1, "只留当前引用的 parsed: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #186（AUD2-2）：跨进程 lost-update 防线——盘上 content_version 高于
    /// 本内存态时 save 必须响亮拒绝（修复前静默整态覆盖，吞掉先写者全部
    /// 变更）。双进程共写是设计预期场景（mang-app 注释明示 bid-mcp-stdio
    /// / Agent 改写 db.json 后下一条命令自动重开——现防线只防读陈旧）。
    #[test]
    fn save_rejects_stale_overwrite_when_disk_version_newer() {
        let dir = std::env::temp_dir().join(format!("bid-store-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 进程 B 先写：盘上 content_version = 6（create=1 + 5 个不同名文件追加）
        // ——upsert 同名文件是幂等更新不递增，须用不同名驱动版本
        let mut disk_store = DomainStore::new();
        disk_store.create_project("B 进程项目", "B-2026", "明标", "b-key").unwrap();
        for i in 0..5 {
            disk_store.upsert_file(&format!("A-招标文件-{i}.docx"), "招标文件", &format!("aa{i}"), 3, 1, 30, 0,
                                   ParseStatus::Ok, "t").unwrap();
        }
        sf.save(&disk_store.to_snapshot(), &[]).unwrap();

        // 进程 A（陈旧内存态 v5 < 盘上 v6）：覆盖写必须拒绝
        let mut my_store = DomainStore::new();
        my_store.create_project("A 进程项目", "A-2026", "明标", "a-key").unwrap();
        for i in 0..4 {
            my_store.upsert_file(&format!("B-设备清单-{i}.pdf"), "设备清单", &format!("bb{i}"), 3, 1, 30, 0,
                                 ParseStatus::Ok, "t").unwrap();
        }
        let err = sf.save(&my_store.to_snapshot(), &[]).unwrap_err();
        assert!(
            matches!(err, StoreIoError::StaleOverwrite { disk: 6, mine: 5 }),
            "陈旧覆盖须 StaleOverwrite 拒绝（实得 {err:?}）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #186：正常写面零扰动——内存版本 ≥ 盘上（自己上次写的 / 单进程串行
    /// 递增）时 save 照常成功；同版本重写（幂等 checkpoint）也放行。
    #[test]
    fn save_allows_equal_or_newer_memory_version() {
        let dir = std::env::temp_dir().join(format!("bid-store-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = DomainStore::new();
        store.create_project("同进程项目", "S-2026", "明标", "s-key").unwrap();
        store.upsert_file("A-招标文件.docx", "招标文件", "aa", 3, 1, 30, 0,
                          ParseStatus::Ok, "t").unwrap();
        let snap = store.to_snapshot();
        sf.save(&snap, &[]).unwrap(); // v2 落盘（首次，盘上无文件 → 放行）
        sf.save(&snap, &[]).unwrap(); // 同版本幂等重写 → 放行

        // 内存递增（新变更）→ 盘上旧 → 放行
        store.upsert_file("C-补遗.docx", "补遗", "cc", 2, 0, 10, 0,
                          ParseStatus::Ok, "t").unwrap();
        sf.save(&store.to_snapshot(), &[]).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #186（AUD2-5 同面）：tmp 名唯一化——预置固定名 `db.json.tmp`（毒占
    /// 位/他进程残骸）不再阻塞或污染原子写；save 后 db.json 内容完整。
    #[test]
    fn tmp_name_unique_not_hijacked_by_preexisting_fixed_tmp() {
        let dir = std::env::temp_dir().join(format!("bid-store-tmpu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 预置固定名 tmp（旧实现的目标名——投毒/残骸面）
        std::fs::write(sf.dir.join("db.json.tmp"), b"poison-fixed-tmp").unwrap();

        let mut store = DomainStore::new();
        store.create_project("唯一tmp项目", "U-2026", "明标", "u-key").unwrap();
        sf.save(&store.to_snapshot(), &[]).unwrap();

        // db.json 完整可读且是本项目（预置毒 tmp 未进入提交路径）
        let raw = std::fs::read_to_string(sf.path()).unwrap();
        assert!(raw.contains("唯一tmp项目"), "db.json 须为本项目快照（非毒内容）");
        // 预置毒 tmp 原样残留（未被消费/篡改——唯一名写者不碰它）
        assert_eq!(
            std::fs::read(sf.dir.join("db.json.tmp")).unwrap(),
            b"poison-fixed-tmp",
            "固定名残骸不被唯一名写者触碰"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **#249（audit-r4 M-a）**：parsed 未变（gen 一致）的连续 save 不得
    /// 重做 GB 级 to_vec + SHA-256——大标摄取（导入上限 2GB）后每个写工具
    /// （bind/draft/review/matrix/override…）末尾的 auto_checkpoint 都白付
    /// 一次全量序列化+哈希再丢弃。
    ///
    /// 红存证：`save_with_gen` 方法不存在（编译红 E0599——先红）；机制钉：
    /// 热路径计时上界（命中缓存只写 db.json，毫秒级）+ 内容寻址语义不变钉
    /// （ref 前后一致）+ gen 变化保守全量钉（同名幂等）。
    #[test]
    fn save_with_stable_gen_skips_repeated_serialization() {
        use bid_parse::{Block, BlockKind};
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("bid-store-genskip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = DomainStore::new();
        store.create_project("缓存项目", "G-2026", "明标", "g-key").unwrap();

        // 大 parsed：40k 块 × ~1.5KB 文本（序列化 ~60MB——大标摄取后常态量级）
        let text = "投标参数正文样例块，用于模拟大标摄取后的解析产物。".repeat(48);
        let parsed = vec![ParsedFile {
            name: "大标.docx".into(),
            sha256: "big1".into(),
            pages: 1,
            tables: 0,
            has_text_layer: true,
            ocr_blocks: 0,
            blocks: (0..40_000)
                .map(|idx| Block {
                    idx,
                    kind: BlockKind::Para,
                    locator: "第三章".into(),
                    text: text.clone(),
                    cells: vec![],
                })
                .collect(),
            parse_summary: String::new(),
            components: vec![],
        }];
        let snap = store.to_snapshot();

        // 冷路径：首次 save（序列化+哈希+落盘，gen=1 记入缓存）
        sf.save_with_gen(&snap, &parsed, Some(1)).unwrap();
        let ref_of = |sf: &StoreFile| -> String {
            let raw = std::fs::read_to_string(sf.path()).unwrap();
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            v["parsed_ref"].as_str().unwrap().to_string()
        };
        let ref_cold = ref_of(&sf);

        // 热路径：parsed 未变（gen 仍=1）→ 必须跳过序列化+哈希
        let t = Instant::now();
        sf.save_with_gen(&snap, &parsed, Some(1)).unwrap();
        let hot = t.elapsed();
        assert!(
            hot < Duration::from_millis(80),
            "parsed 未变时 save 热路径须毫秒级（实测 {}ms）——重做 GB 级序列化即 #249 回归",
            hot.as_millis()
        );
        // 语义钉：内容寻址名前后一致（缓存复用不改变 ref 语义）
        assert_eq!(ref_of(&sf), ref_cold, "缓存复用不改变 parsed_ref");

        // gen 变化 → 缓存失配 → 保守全量重算（同内容同名幂等，无副作用）
        sf.save_with_gen(&snap, &parsed, Some(2)).unwrap();
        assert_eq!(ref_of(&sf), ref_cold, "gen 失配全量重算仍得同名（不可变承诺）");

        // 载回语义钉：缓存路径后的 db.json + parsed pair 完整可载
        let (_, back) = sf.load().unwrap().unwrap();
        assert_eq!(back.len(), 1, "parsed 载回完整");
        assert_eq!(back[0].blocks.len(), 40_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #249 缓存安全钉：gen 命中但盘上 parsed 文件被外部移除（合法面——
    /// 目录外拷贝/杀毒隔离）→ 不得复用悬空名字，须重算重落（fail-visible）。
    #[test]
    fn save_with_stable_gen_recovers_when_cached_file_vanishes() {
        use bid_parse::{Block, BlockKind};

        let dir = std::env::temp_dir().join(format!("bid-store-genvanish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sf = StoreFile::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = DomainStore::new();
        store.create_project("文件蒸发项目", "V-2026", "明标", "v-key").unwrap();

        let parsed = vec![ParsedFile {
            name: "A.docx".into(),
            sha256: "vv1".into(),
            pages: 1,
            tables: 0,
            has_text_layer: true,
            ocr_blocks: 0,
            blocks: vec![Block {
                idx: 0,
                kind: BlockKind::Para,
                locator: "第三章".into(),
                text: "内容".into(),
                cells: vec![],
            }],
            parse_summary: String::new(),
            components: vec![],
        }];
        let snap = store.to_snapshot();

        // 冷路径（记录缓存）→ 外部删除 parsed 文件 → 热路径必须感知缺失
        sf.save_with_gen(&snap, &parsed, Some(7)).unwrap();
        let raw = std::fs::read_to_string(sf.path()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let name = v["parsed_ref"].as_str().unwrap().to_string();
        std::fs::remove_file(dir.join(&name)).unwrap();

        sf.save_with_gen(&snap, &parsed, Some(7)).unwrap();
        // 悬空缓存不得沿用：文件须重落、db 引用有效、载回完整
        assert!(dir.join(&name).exists(), "parsed 文件蒸发后须重落（不得悬空引用）");
        let (_, back) = sf.load().unwrap().unwrap();
        assert_eq!(back.len(), 1, "重落后载回完整");

        let _ = std::fs::remove_dir_all(&dir);
    }

}
