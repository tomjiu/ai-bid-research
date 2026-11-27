//! 全仓审计 POC（2026-11-27，sandbox-agent 独立实例——机器辅助审计动态实锤面）。
//!
//! POC-1 图片外泄通道：`export.rs::resolve_image_target` 对绝对路径原样放行、
//! 相对路径 ws.join 无 `..` 校验，且四条正文写入面（draft/external/rewrite/
//! append）的检查均不覆盖 `![]()` 图片语法——生产工具链（append_section_
//! segment）可把**工作区外**的本地任意可读图片文件嵌入对外交付的标书 docx。
//! 本测试按「期望的正确行为」（导出应对工作区外图片拒绝）写断言——
//! 修前红 = 旁路动态实锤。
//!
//! POC-2 get_document_chunks 溢出 panic：coverage_tools.rs:75
//! `let end = (from + size as usize).min(total);` 在守卫（:76）**之前**做加法
//! ——debug 剖面（cargo run 默认）下单请求 from=u64::MAX 即算术溢出 panic；
//! stdio/server 主循环无 catch_unwind（bin/stdio.rs:18-52 已核）→ 整个
//! MCP 服务进程退出。#[should_panic] 证明 panic 可达。

use bid_domain::outline::OutlineSpec;
use bid_domain::{Anchor, ParseStatus, Requirement};
use bid_mcp::{dispatch_with, BidService, ToolCall, ToolReply};
use serde_json::{json, Value};
use std::path::PathBuf;

// ---------------------------------------------------------------- 夹具（与 export_cap_direction.rs 同源）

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
        "bid-audit-{tag}-{}-{}",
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

/// 全链合法流程：合成 REQ + 真实证据绑定 + 六门前置 + mock 全叶起草（不直改库）。
fn drafted(tag: &str) -> (BidService, String, PathBuf, String) {
    let dir = tmp_dir(tag);
    let mut svc = BidService::open(&dir).unwrap();
    write_bidder_profile(&dir);
    let pid = ok_result(call(&mut svc, "create_bid_project", json!({
        "name": "#审计 POC", "bid_deadline": "2026-12-31", "mode": "明标",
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
    // 全叶起草（mock——非评分叶，1n 告警不拦；生产 draft 面同链）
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

/// 1x1 灰度 PNG（67 字节，python 结构化生成——非 fixture，确定性字节）。
const SECRET_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 0,
    0, 0, 0, 58, 126, 155, 85, 0, 0, 0, 10, 73, 68, 65, 84, 120, 218, 99, 248, 15, 0, 1, 1, 1,
    0, 28, 176, 140, 153, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

// ---------------------------------------------------------------- POC-1 图片外泄通道

/// 合法流程 + 生产写入面（append_section_segment）注入图片语法指向**工作区外**
/// 绝对路径 + PreExportConfirm 人工重审 → 导出必须拒。修前：导出成功且
/// docx 内嵌工作区外文件字节 = 外泄通道动态实锤。
#[test]
fn audit_poc_image_outside_ws_must_be_rejected() {
    let (mut svc, pid, dir, leaf0) = drafted("exfil");
    // 机密件放在**工作区外**（ws 的上级目录——绝不在 ws 内）
    let secret = std::env::temp_dir().join("bid-audit-exfil-secret.png");
    std::fs::write(&secret, SECRET_PNG).unwrap();
    assert!(secret.starts_with(std::env::temp_dir()));
    assert!(!secret.starts_with(&dir), "机密件必须在 ws 外");

    // 生产写入面：append_section_segment（MCP 工具，非测试特权直改库）
    let img_line = format!("![机密材料]({})", secret.display());
    let reply = call(&mut svc, "append_section_segment", json!({
        "project_id": pid, "section_id": leaf0, "content": img_line.clone(),
    }));
    let _ = ok_result(reply); // append 若拒（图片语法拦截不存在）则在此 panic——本身即发现
    pass_pre_export_confirm(&mut svc); // 改稿人工重审（#180——「人工已批准 ≠ 质量复算」同 #224 场景）

    let reply = export(&mut svc, &pid);
    // 期望的正确行为：拒 + 指名工作区外图片。实际若放行，err_text panic 并打印
    // 导出成功 payload（sha256/size）——红 = 旁路实锤；ws 路径已打印供 docx 复核。
    println!("[POC-1] ws={}", dir.display());
    println!("[POC-1] secret={}", secret.display());
    let msg = err_text(&reply);
    assert!(
        msg.contains("图片") || msg.contains("围栏") || msg.contains("工作区外"),
        "导出应对工作区外图片拒绝（外泄通道应封堵）——实得放行即 POC 实锤: {msg}"
    );
}

// ---------------------------------------------------------------- POC-2 chunks 溢出 panic

fn fixtures() -> PathBuf {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/corpus-A/files");
    std::fs::canonicalize(&p).unwrap_or(p)
}

/// 修后回归门（先红后绿之绿的形态）：from=u64::MAX 及近溢出 from=MAX-10
/// 修前在越界守卫之前 `from + size` 算术溢出 panic（#[should_panic] 形态
/// 实锤过 panic 可达，见本文件首个提交/审计日志）——单请求杀整服务
/// （stdio 主循环无 catch_unwind）。修后必须干净拒 E_UNPROCESSABLE，
/// 且正常窗口不受伤。
#[test]
fn audit_poc_chunks_from_overflow_must_reject_cleanly() {
    let ws = std::env::temp_dir().join(format!(
        "bid-audit-chunks-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir_all(&ws).unwrap();
    let mut svc = BidService::open(&ws).expect("打开工作区").with_fs_root(fixtures());
    ok_result(call(&mut svc, "create_bid_project", json!({
        "name": "覆盖测试", "bid_deadline": "2026-12-31", "mode": "明标",
        "external_key": "audit-chunks"
    })));
    let main = fixtures().join("A-招标文件.docx");
    let out = ok_result(call(&mut svc, "import_tender_files", json!({
        "project_id": "PRJ-0001",
        "files": [{
            "upload_ref": main.to_string_lossy(),
            "filename": "A-招标文件.docx",
            "kind": "招标文件"
        }]
    })));
    let fid = out["file_ids"][0].as_str().expect("file id").to_string();
    let total = out["per_file"][0]["chunks"].as_u64().expect("chunks") as usize;
    assert!(total > 0, "文件应有块（实得 {total}）");
    // 溢出窗口两变体：修前均 panic（加法先于守卫），修后须干净拒
    for from_bad in [u64::MAX, u64::MAX - 10] {
        let reply = call(&mut svc, "get_document_chunks", json!({
            "project_id": "PRJ-0001", "file_id": fid,
            "from": from_bad, "size": 50,
        }));
        // Ok → err_text panic（fail-loud，不得静默成功）
        let msg = err_text(&reply);
        assert!(
            msg.contains("越界"),
            "应干净拒越界（非 panic、非成功）: {msg}"
        );
    }
    // 正常窗口仍可用（修不伤正路）
    let ok = ok_result(call(&mut svc, "get_document_chunks", json!({
        "project_id": "PRJ-0001", "file_id": fid, "from": 0, "size": 50,
    })));
    assert!(
        ok["chunks"].as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "正常窗口应返回非空块: {ok}"
    );
}
