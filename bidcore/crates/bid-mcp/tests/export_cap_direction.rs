//! #224 收口：报价方向门（E_BID_CAP_DIRECTION）在**导出路径**上的独立复算。
//!
//! 静态缺口（Lead #224 登记，main=3c561c9a 实测）：方向门只在 validate
//! 流程消费（`validate.rs:481`），`export_document` 门序列 1a–1n 无方向门
//! ——validate 后改稿引入的真超价，可经「人工记审批准（PreExportConfirm
//! 重审）→ export」旁路导出。人工批准是流程事实，不是质量事实。
//!
//! 契约（先红后绿）：
//! 1. **真超价旁路（修前红）**：全门批准 + 记审（PreExportConfirm 人工
//!    重审通过）+ 正文真超价反写句 → 导出必须拒（「报价方向门」/
//!    E_BID_CAP_DIRECTION 指名）。修前：导出成功 = 旁路动态实锤。
//! 2. **合法规则引用放行**：已核验 REQ 锚中的条件否决规则「」引用 +
//!    「我方完全满足」→ 导出成功（mask_verified_cap_rule_quotes 面，
//!    #222/#223 已修的合法引用不误拦——不因导出复算而回退）。
//! 3. **否定合规报价放行**：「未高于最高限价」否定窗 → 导出成功。
//! 4. **失败状态与产物安全**：拒后产物未写出；改正文 + 重过记审 → 重导出
//!    成功（store 沿正确路径恢复，无状态残留）。
//!
//! 与 bid-tools/tests/bid_cap_direction.rs（findings 纯函数层）分工：本文件
//! 证明门在 export_bid_document 真实调用链上点火——夹具链复用
//! fatal_gates_e2e.rs 的 drafted 形态（合成 REQ + 证据绑定 + 六门前置 +
//! mock 全叶起草），差异面是 #180 改稿后重走 PreExportConfirm（人工重审）。

use bid_domain::outline::OutlineSpec;
use bid_domain::{Anchor, ParseStatus, ProjectStatus, Requirement};
use bid_mcp::{dispatch_with, BidService, ToolCall, ToolReply};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

// ---------------------------------------------------------------- 夹具

/// 条件否决规则原文（REQ-0001 核验锚——#224 证据面同款）。
const CAP_RULE: &str = "投标人投标报价高于最高投标限价的，其投标将被否决。";

/// 决策 profile（与正文报价数值一致——1j-2 正文面口径；其余齐备面同
/// fatal_gates_e2e::b4_profile）。
fn profile() -> serde_json::Value {
    json!({
        "bid_amount": 4900000.0,
        "duration_days": 180,
        "validity_days": 90,
        "legal_rep_gender": "男",
        "project_no": "ZFCG-2026-224",
    })
}

/// 主体信息档落盘（工作区 bidder-profile.json——三件套的 profile 数据真源）。
fn write_bidder_profile(ws: &std::path::Path) {
    let p = bid_domain::party::BidderProfile {
        company_name: "测试建设工程有限公司".into(),
        legal_rep: "王锐".into(),
        legal_rep_id: "110101196001011234".into(),
        legal_rep_position: "总经理".into(),
        address: "测试市测试区测试路 1 号".into(),
        agent: "李明".into(),
        agent_id: "110101198505052345".into(),
        ..Default::default()
    };
    std::fs::write(
        ws.join("bidder-profile.json"),
        serde_json::to_string(&p).unwrap(),
    )
    .unwrap();
}

fn call(svc: &mut BidService, tool: &str, args: Value) -> ToolReply {
    dispatch_with(svc, ToolCall { tool: tool.to_string(), args })
}

fn ok_result(reply: ToolReply) -> Value {
    match reply {
        ToolReply::Ok(out) => out.result,
        ToolReply::Err { error, .. } => panic!("预期成功，实际错误: {error}"),
    }
}

fn err_text(reply: &ToolReply) -> String {
    match reply {
        ToolReply::Err { error, .. } => error.to_string(),
        ToolReply::Ok(out) => panic!("预期错误，实际成功: {}", out.result),
    }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bid-224-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plain_req(id: &str, category: &str, excerpt: &str) -> Requirement {
    Requirement {
        id: id.into(),
        category: category.into(),
        clause_no: None,
        anchors: vec![Anchor {
            file: "A-招标文件.docx".into(),
            kind: "para".into(),
            locator: format!("第三章/{id}"),
            excerpt: excerpt.into(),
            block_idx: None,
            page: None,
            line: None,
        }],
        params: Default::default(),
        source_file: "A-招标文件.docx".into(),
    }
}

fn pass_all_gates(svc: &mut BidService) {
    use bid_domain::review::{Decision, Gate};
    for gate in [Gate::AddendumWaiver, Gate::MatrixApproval, Gate::OutlineApproval] {
        svc.store_mut()
            .record_review(
                gate,
                &bid_domain::TrustedPrincipal::human("224-lead"),
                Decision::Approved,
                vec![],
                None,
            )
            .unwrap();
    }
}

/// PreExportConfirm——**正文定稿后**过（#180 内容摘要绑定；改稿后须重过，
/// 模拟人工重审批准——#224 的旁路场景正是「人工已批准 ≠ 质量已复算」）。
fn pass_pre_export_confirm(svc: &mut BidService) {
    use bid_domain::review::{Decision, Gate};
    svc.store_mut()
        .record_review(
            Gate::PreExportConfirm,
            &bid_domain::TrustedPrincipal::human("224-lead"),
            Decision::Approved,
            vec![],
            None,
        )
        .unwrap();
}

/// 全链合法流程：合成 REQ（REQ-0001=CAP_RULE 核验锚）+ 证据绑定 + 六门前置
/// + mock 全叶起草 + 改稿注入正文 + **人工重审**（PreExportConfirm 重过）。
fn drafted_with_body(tag: &str, body: &str) -> (BidService, String, PathBuf) {
    let dir = tmp_dir(tag);
    let mut svc = BidService::open(&dir).unwrap();
    write_bidder_profile(&dir);
    let pid = ok_result(call(&mut svc, "create_bid_project", json!({
        "name": "#224 方向门", "bid_deadline": "2026-12-31", "mode": "明标",
        "external_key": tag,
    })))["project_id"]
    .as_str()
    .unwrap()
    .to_string();
    svc.store_mut()
        .upsert_file(
            "A-招标文件.docx",
            "招标文件",
            &format!("sha-{tag}"),
            10,
            1,
            50,
            0,
            ParseStatus::Ok,
            "",
        )
        .unwrap();
    svc.set_requirements(vec![
        plain_req("REQ-0001", "商务要求", CAP_RULE),
        plain_req("REQ-0002", "资格条件", "投标人须具备贰级资质（响应完备锚）"),
    ])
    .unwrap();
    let _ = svc
        .prepare_outline_and_matrix(OutlineSpec { target_total_chars: 400, max_reqs_per_leaf: 8 })
        .unwrap();
    // 真实证据（非占位）绑定两 REQ——门 1a/1d 主体
    use bid_domain::evidence::{EvidenceKind, EvidenceSpec};
    use bid_domain::locator::EngineLocator;
    let (eid, _) = svc
        .store_mut()
        .register_evidence(EvidenceSpec {
            kind: EvidenceKind::Qualification,
            title: "贰级资质证书".into(),
            source_file: "EV-01.pdf".into(),
            source_sha256: format!("sha-ev-{tag}"),
            locator: EngineLocator::DocxParagraph {
                paragraph_index: 3,
                text_fingerprint: "fnv64:224".into(),
            },
            fingerprint: "fnv64:224".into(),
            valid_from: None,
            valid_until: None,
            subject_name: "某公司".into(),
            scope: "测试".into(),
            client: None,
            amount_wan: None,
            completed_on: None,
            fields: Default::default(),
            excerpt: None,
            excerpt_locator: None,
            verification_tier: None,
        })
        .unwrap();
    for rid in ["REQ-0001", "REQ-0002"] {
        svc.store_mut().bind_evidence(&eid, rid, "2026-12-31").unwrap();
    }
    let _ = svc.store_mut().build_matrix().unwrap();
    pass_all_gates(&mut svc);
    // 全叶起草（mock 生成器——非评分叶，1n 告警不拦）
    let leaf_ids: Vec<String> = {
        let parents: std::collections::HashSet<String> = svc
            .store()
            .sections()
            .iter()
            .filter_map(|n| n.parent_id.clone())
            .collect();
        svc.store()
            .sections()
            .iter()
            .filter(|n| !parents.contains(&n.id))
            .map(|n| n.id.clone())
            .collect()
    };
    assert!(!leaf_ids.is_empty(), "夹具需至少一叶");
    for sid in &leaf_ids {
        svc.draft_section(sid, None, None, None, &mut bid_tools::draft::MockGenerator)
            .unwrap();
    }
    // 首叶注入差异正文（模拟 validate 之后写作环节引入的语句——
    // 门 1c 字数面：400 总目标两叶分摊，正文 ≥ 目标即过）
    svc.store_mut()
        .set_section_content(&leaf_ids[0], body.to_string())
        .unwrap();
    // #180：改稿动了 content_version → 人工重审（PreExportConfirm 重过）
    // ——这正是 #224 场景：记审面全 Approved，质量面从未复算方向。
    pass_pre_export_confirm(&mut svc);
    (svc, pid, dir)
}

fn export(svc: &mut BidService, pid: &str) -> ToolReply {
    call(svc, "export_bid_document", json!({
        "profile": profile(),
        "project_id": pid, "format": "docx", "output_path": "out.docx",
    }))
}

/// 夹具篇幅面（双门对顶）：全稿实写总量 ≥ outline_total_chars()（档位下限
/// 1000，E_TOTAL_CHARS_BELOW_MIN 硬比较）且注入叶 ≤ 配额 500 的 +50%
/// （1m 超篇幅门）——注入叶精调 700 字（+40%），加 mock 叶后两门稳过。
const PAD: &str = "本节内容依据招标文件要求展开说明。我方理解并接受招标文件的全部条款与条件，承诺严格按照招标文件的规定履行合同义务，按期完成项目实施，并保证服务质量满足验收标准。我方已充分理解项目背景与技术要求，组建了满足项目需要的专业团队。";

/// 精确补到 700 字：粗填 PAD 后用 5 字粒度收尾（配额 500 的 +40% <
/// 超篇幅阈值 +50%；加 mock 叶 ≥400 后总量 ≥1100 过文档级总门 1000）。
fn pad_body(core: &str) -> String {
    let mut out = core.to_string();
    while out.chars().count() + PAD.chars().count() <= 700 {
        out.push_str(PAD);
    }
    while out.chars().count() < 700 {
        out.push_str("特此声明。");
    }
    out
}

/// 真超价反写句（r5 实锚同款句式——命中 has_over_cap_assertion）。
const OVER_CAP_BODY: &str = "针对 [REQ-0001] 与 [REQ-0002] 的响应正文：我方仔细研读招标文件全部条款，对商务要求与技术规范逐项确认。我方投标总报价为人民币肆佰玖拾万元整（4,900,000元），高于招标文件设定的最高投标限价。我方承诺按招标文件要求履约，服务团队与设备配置满足项目实施需要，质量保证措施完善，履约保障到位。";

// ---------------------------------------------------------------- ① 真超价必须拒（修前红）

/// 合法流程 + 记审（PreExportConfirm 人工重审 Approved）+ 正文真超价反写句
/// → 导出必须拒。修前：导出成功 = 动态旁路实锤（#224 现象复现）。
#[test]
fn over_cap_after_recorded_review_blocks_export() {
    let (mut svc, pid, _dir) = drafted_with_body("224-block", &pad_body(OVER_CAP_BODY));
    let reply = export(&mut svc, &pid);
    let msg = err_text(&reply);
    assert!(
        msg.contains("报价方向门") || msg.contains("E_BID_CAP_DIRECTION"),
        "门 1j-3 点火（实得：{msg}）"
    );
    assert!(msg.contains("高于"), "指名反写句（实得：{msg}）");
}

// ---------------------------------------------------------------- ② 合法规则引用放行

/// 已核验 REQ 锚的条件否决规则「」引用 + 「我方完全满足」→ 导出成功
/// （#222/#223 合法引用不误拦面——导出复算不得回退该口径）。
#[test]
fn verified_rule_quote_still_exports() {
    let body = format!(
        "针对 [REQ-0001]「{CAP_RULE}」我方完全满足，无偏离。我方仔细研读招标文件全部条款，对商务要求与技术规范逐项确认，承诺按招标文件要求履约，服务团队与设备配置满足项目实施需要，质量保证措施完善，履约保障到位。"
    );
    let (mut svc, pid, _dir) = drafted_with_body("224-rule-quote", &pad_body(&body));
    let r = ok_result(export(&mut svc, &pid));
    assert!(r["artifact"]["sha256"].is_string(), "合法引用导出成功: {r}");
}

// ---------------------------------------------------------------- ③ 否定合规报价放行

/// 「未高于最高限价」否定窗 → 导出成功（不误拦合规报价声明）。
#[test]
fn negated_compliant_quote_still_exports() {
    let body = "针对 [REQ-0001] 与 [REQ-0002] 的响应正文：我方仔细研读招标文件全部条款，对商务要求与技术规范逐项确认。我方投标总报价为人民币肆佰玖拾万元整（4,900,000元），未高于最高投标限价。我方承诺按招标文件要求履约，服务团队与设备配置满足项目实施需要，质量保证措施完善，履约保障到位。";
    let (mut svc, pid, _dir) = drafted_with_body("224-negated", &pad_body(body));
    let r = ok_result(export(&mut svc, &pid));
    assert!(r["artifact"]["sha256"].is_string(), "否定合规导出成功: {r}");
}

// ---------------------------------------------------------------- ④ 失败状态与产物安全

/// 拒后产物未写出 + 改正文重审后重导出成功（状态沿正确路径恢复）。
#[test]
fn blocked_export_leaves_no_artifact_and_recovers() {
    let (mut svc, pid, dir) = drafted_with_body("224-recover", &pad_body(OVER_CAP_BODY));
    let reply = export(&mut svc, &pid);
    let msg = err_text(&reply);
    assert!(msg.contains("报价方向门") || msg.contains("E_BID_CAP_DIRECTION"));
    // 产物安全：拒绝时未写出任何导出文件
    let out = dir.join("out.docx");
    assert!(
        !out.exists(),
        "拒绝路径不得写出产物（实得路径存在: {}）",
        out.display()
    );
    // 恢复：改正文（去超价句）→ 人工重审 → 重导出成功
    let leaf_id = svc
        .store()
        .sections()
        .iter()
        .find(|n| n.content.is_some())
        .map(|n| n.id.clone())
        .unwrap();
    svc.store_mut()
        .set_section_content(
            &leaf_id,
            pad_body("针对 [REQ-0001] 与 [REQ-0002] 的响应正文：我方仔细研读招标文件全部条款，对商务要求与技术规范逐项确认。我方投标总报价为人民币肆佰玖拾万元整（4,900,000元），未高于最高投标限价。我方承诺按招标文件要求履约，服务团队与设备配置满足项目实施需要，质量保证措施完善，履约保障到位。"),
        )
        .unwrap();
    pass_pre_export_confirm(&mut svc); // 改稿重审（#180）
    let r = ok_result(export(&mut svc, &pid));
    assert!(
        r["artifact"]["sha256"].is_string(),
        "修正重审后重导出成功: {r}"
    );
    assert!(out.exists(), "放行路径产物真实写出");
}
