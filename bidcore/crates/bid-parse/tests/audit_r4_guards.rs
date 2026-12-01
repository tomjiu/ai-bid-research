//! 审计轮 4 修复（先红后绿）：解压炸弹双闸 + 全角数字归一。
//!
//! 来源：2026-11-30 全仓审计轮 H-1（RunLengthDecode 输出无上限）、
//! H-2（CMap bfrange 展开无总量闸）、M-e（数值解析点不做全角归一）。
//! 机器辅助审计，供人工追认；修复须先红后绿——本文件先红。

use bid_parse::pdf_text::{run_length_decode, CMap};

// ================================================================ H-1：RLE 输出上限

/// 正常小流先钉住（上限不得伤正常解码面）。
#[test]
fn rle_small_stream_still_decodes() {
    // 129 → 'a'×128；5 → 后 6 字节原文拷贝（"hello!"）；128 → EOD。
    let data: Vec<u8> = vec![129, b'a', 5, b'h', b'e', b'l', b'l', b'o', b'!', 128];
    let out = run_length_decode(&data).unwrap();
    let mut want = vec![b'a'; 128];
    want.extend_from_slice(b"hello!");
    assert_eq!(out, want);
}

/// H-1 红：crafted 放大流（1MB 输入 → 67.5MB 输出，超 64MB 上限）必须拒。
///
/// 每对 `(129, byte)` 输出 128 字节（放大 64×）——与 INFLATE_LIMIT_BYTES
/// 同源的输出闸缺失即解压炸弹（#230 只封了 Flate）。
#[test]
fn rle_bomb_stream_is_rejected() {
    let mut data = Vec::with_capacity(1_080_000);
    for _ in 0..540_000 {
        data.push(129);
        data.push(b'x');
    }
    assert!(
        run_length_decode(&data).is_none(),
        "超上限 RLE 流必须 fail-closed 拒收（H-1）"
    );
}

// ================================================================ H-2：bfrange 总量闸

/// H-2 红：17 条不相交 triple（每条 65536 项）= 1,114,112 条 > 100 万上限。
///
/// 现状：全量展开（~1.1M BTreeMap 条目——crafted 大流的千倍二次放大入口）；
/// 修后：超限停插 + 截断可见（不冒充完整 CMap）。
#[test]
fn cmap_bfrange_expansion_is_capped() {
    let mut src = String::from("1 beginbfrange\n");
    for i in 1u32..=17 {
        let lo = 0x10000 * i;
        let hi = lo + 0xFFFF;
        src.push_str(&format!("<{lo:06X}> <{hi:06X}> <0041>\n"));
    }
    src.push_str("endbfrange\n");
    let cm = CMap::parse(&src);
    // 早期码位（第 1 条 triple 内）照常映射
    assert!(cm.get(0x10000).is_some(), "早期码位不受闸影响");
    // 超限码位（第 17 条 triple 起）被截断——现状为 Some → 红
    assert!(
        cm.get(0x110000).is_none(),
        "超限展开必须截断（H-2 总量闸）"
    );
}

/// 正常小 CMap 不受闸影响（既绿钉住）。
#[test]
fn cmap_small_bfrange_still_expands() {
    let cm = CMap::parse("1 beginbfrange\n<0020> <0023> <0041>\nendbfrange\n");
    assert_eq!(cm.get(0x0020), Some("A"), "区间首码映射");
    assert_eq!(cm.get(0x0023), Some("D"), "区间末码映射（4 项连续展开）");
}

// ================================================================ M-d：/ToUnicode 引用去重

/// M-d 红：重复 /ToUnicode 引用（对象号不存在）× 逐号全文件线性扫 =
/// O(N×M)——crafted PDF 可达数小时级 CPU 挂死（兜底路径）。
/// 修后（引用去重 + 对象头单遍索引快速失败）毫秒级。耗时上界 3s。
#[test]
fn cmap_duplicate_refs_do_not_degrade_quadratically() {
    let mut pdf: Vec<u8> = Vec::with_capacity(512 * 1024);
    pdf.extend_from_slice(b"%PDF-1.4\n");
    for _ in 0..6_000 {
        pdf.extend_from_slice(b"/ToUnicode 999999 0 R\n");
    }
    // 空白衬底撑到 ~400KB——每次未命中对象号扫描即全文件线性扫。
    pdf.extend_from_slice(&vec![b'%'; 400 * 1024][..]);
    let t0 = std::time::Instant::now();
    let _ = bid_parse::pdf_text::extract(&pdf);
    let dt = t0.elapsed();
    assert!(
        dt.as_secs() < 3,
        "重复引用解析耗时 {dt:?} 超上界（M-d：O(N×M) 挂死面——现状 ~6000×400KB 线性扫）"
    );
}

// ================================================================ M-e：全角数字归一

/// M-e 红：预算金额全角数字「３０００００」静默无信号 → 修后命中。
#[test]
fn budget_yuan_wan_fullwidth_digits_parse() {
    assert_eq!(
        bid_parse::extract::budget_yuan_wan("预算金额：３０００００元"),
        Some(30.0),
        "全角数字金额必须与半角同信号（M-e）"
    );
}
