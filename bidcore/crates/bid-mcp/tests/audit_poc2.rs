//! 全仓审计二轮 POC（2026-11-27，sandbox-agent——机器辅助审计动态实锤面）。
//!
//! 三洞（均按「期望的正确行为」写断言——修前红 = 洞动态实锤）：
//!
//! POC-3（F3）marks 无界落库：`validate_marks` 的 OutOfBounds 检查带
//! `total_blocks > 0` 前置（coverage.rs:198），**零块文件豁免**——
//! `submit_block_marks` 提交 `to=u64::MAX` 的 mark 在零块件上通过校验落库；
//! 消费点 `get_document_chunks` 的 `(m.from..=m.to)` 无 clamp
//! （coverage_tools.rs:83-86）→ 约 1.8e19 次迭代挂死/OOM（非 panic，
//! catch_unwind 也救不了）；`merge.rs:181` 同款。`compute_coverage`
//! 自带 `m.to.min(total-1)` clamp 证明纪律存在、两消费点漏对齐。
//!
//! POC-4（F4）投标函大写金额段数组越界：`amount_to_cn_upper` 的
//! `SCALES: [&str; 4]`（万/亿/万亿），`yuan ≥ 10^16`（亿亿元）时分段循环
//! `si` 达 4 → `SCALES[*si]` 索引越界 **panic（debug/release 双剖面）**；
//! 上游 `parse_export_decision`（tools.rs）对 `profile.bid_amount`
//! 无值域上界（f64→u128 饱和转型不挡巨值），入参完全外部可控。
//!
//! 修复口径（先红后绿）：入参门（parse_export_decision 值域哨兵拒
//! EUnprocessable）+ 换写防御（amount_to_cn_upper 超界返回空串——渲染层
//! 落【待填】，与「金额缺失/非正 → 空串」同款口径：大写不凭空造）。

use bid_domain::outline::OutlineSpec;
use bid_domain::{Anchor, ParseStatus, Requirement};
use bid_mcp::{dispatch_with, BidService, ToolCall, ToolReply};
use serde_json::{json, Value};
use std::path::PathBuf;

// ---------------------------------------------------------------- 夹具（与 audit_poc.rs 同源，自包含）

fn profile() -> serde_json::Value {
    json!({
        "bid_amount": 4900000.0,
        "duration_days": 180,
        "validity_days": 90,
        "legal_rep_gender": "男",
        "project_no": "ZFCG-2026-224",
    })
}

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
        "bid-audit2-{tag}-{}-{}",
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
                &bid_domain::TrustedPrincipal::human("audit-lead"),
                Decision::Approved,
                vec![],
                None,
            )
            .unwrap();
    }
}

fn pass_pre_export_confirm(svc: &mut BidService) {
    use bid_domain::review::{Decision, Gate};
    svc.store_mut()
        .record_review(
            Gate::PreExportConfirm,
            &bid_domain::TrustedPrincipal::human("audit-lead"),
            Decision::Approved,
            vec![],
            None,
        )
        .unwrap();
}

/// 全链合法流程（同 audit_poc.rs::drafted——合成 REQ + 六门前置 + mock 全叶起草）。
fn drafted(tag: &str) -> (BidService, String, PathBuf, String) {
    let dir = tmp_dir(tag);
    let mut svc = BidService::open(&dir).unwrap();
    write_bidder_profile(&dir);
    let pid = ok_result(call(&mut svc, "create_bid_project", json!({
        "name": "#审计二轮 POC", "bid_deadline": "2026-12-31", "mode": "明标",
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
        plain_req("REQ-0001", "商务要求", "投标人投标报价不得高于最高投标限价。"),
        plain_req("REQ-0002", "资格条件", "投标人须具备贰级资质（响应完备锚）"),
    ])
    .unwrap();
    let _ = svc
        .prepare_outline_and_matrix(OutlineSpec { target_total_chars: 400, max_reqs_per_leaf: 8 })
        .unwrap();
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
                text_fingerprint: "fnv64:audit".into(),
            },
            fingerprint: "fnv64:audit".into(),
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
    (svc, pid, dir, leaf_ids[0].clone())
}

fn export(svc: &mut BidService, pid: &str) -> ToolReply {
    call(svc, "export_bid_document", json!({
        "profile": profile(),
        "project_id": pid, "format": "docx", "output_path": "out.docx",
    }))
}

fn fixtures() -> PathBuf {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/corpus-A/files");
    std::fs::canonicalize(&p).unwrap_or(p)
}

// ---------------------------------------------------------------- POC-3（F3）marks 无界落库

/// 零块文件上提交 `to=u64::MAX` 的 mark：修前 `validate_marks` 的
/// `total_blocks > 0` 前置豁免放行 → 落库后任一消费点
/// （get_document_chunks / merge）对 0..=u64::MAX 无 clamp 迭代挂死。
/// 期望的正确行为：零块文件无块可标，应干净拒。
#[test]
fn audit_poc_marks_on_zero_block_file_must_be_rejected() {
    // 真实可达链（不直改状态机）：create → import（推进 FilesImported——
    // submit_block_marks 的相位窗口）→ 补零块件 → 提交无界 mark。
    let ws = std::env::temp_dir().join(format!(
        "bid-audit2-marks0-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir_all(&ws).unwrap();
    let mut svc = BidService::open(&ws).expect("打开工作区").with_fs_root(fixtures());
    let pid = ok_result(call(&mut svc, "create_bid_project", json!({
        "name": "#审计二轮 marks", "bid_deadline": "2026-12-31", "mode": "明标",
        "external_key": "audit2-marks0"
    })))["project_id"]
    .as_str()
    .unwrap()
    .to_string();
    let main = fixtures().join("A-招标文件.docx");
    let _ = ok_result(call(&mut svc, "import_tender_files", json!({
        "project_id": pid,
        "files": [{
            "upload_ref": main.to_string_lossy(),
            "filename": "A-招标文件.docx",
            "kind": "招标文件"
        }]
    })));
    // 零块「招标文件」（真实可达状态：空 docx / 零产出空白扫描 PDF——
    // service.rs ocr_blank_scan_warning 明示 chunks==0 是真实状态）
    svc.store_mut()
        .upsert_file(
            "B-零块件.docx",
            "招标文件",
            "sha-zero-audit2",
            0,
            0,
            0,
            0,
            ParseStatus::Ok,
            "",
        )
        .unwrap();
    let file_id = svc
        .store()
        .files()
        .iter()
        .find(|f| f.name == "B-零块件.docx")
        .map(|f| f.id.clone())
        .expect("零块件应在库内");
    let reply = call(&mut svc, "submit_block_marks", json!({
        "project_id": pid,
        "file_id": file_id,
        "marks": [{"from": 0, "to": 18446744073709551615u64, "verdict": "noise",
                   "reason": "audit-poc: 无界 mark 在零块件上应被拒"}],
    }));
    // 期望的正确行为：干净拒（零块无块可标）。修前红 = 豁免放行落库。
    let msg = err_text(&reply);
    assert!(
        msg.contains("越界") || msg.contains("无块") || msg.contains("拒绝") || msg.contains("拒"),
        "零块文件上的无界 mark 应被拒（消费点将无 clamp 迭代至 u64::MAX——挂死/OOM）: {msg}"
    );
}

// ---------------------------------------------------------------- POC-4（F4）投标函大写金额段越界

/// `profile.bid_amount` 外部可控且无值域上界：`yuan ≥ 10^16` 时
/// `amount_to_cn_upper` 的 `SCALES[*si]`（[&str; 4]）索引越界 panic
/// （debug/release 双剖面）。stdio/server 主循环无 catch_unwind →
/// 单请求杀整服务。期望的正确行为：入参门值域哨兵干净拒。
#[test]
fn audit_poc_bid_amount_overflow_scale_must_be_rejected() {
    let (mut svc, pid, _dir, _leaf) = drafted("amount1e16");
    pass_pre_export_confirm(&mut svc); // 改稿人工重审（同 #224 场景——人工批准 ≠ 质量复算）
    let mut prof = profile();
    // 一亿亿元（1e16）——非正常投标金额（万亿已是业务顶界），修前：
    // 分段循环 si=4 → SCALES 越界 panic。
    prof["bid_amount"] = json!(1e16);
    let reply = call(&mut svc, "export_bid_document", json!({
        "profile": prof,
        "project_id": pid, "format": "docx", "output_path": "out.docx",
    }));
    // 期望的正确行为：值域哨兵干净拒（E_UNPROCESSABLE fail-closed）
    let msg = err_text(&reply);
    assert!(
        msg.contains("金额") || msg.contains("值域") || msg.contains("bid_amount"),
        "超界 bid_amount（1e16）应被入参门干净拒（修前 SCALES 越界 panic 杀服务）: {msg}"
    );
}
