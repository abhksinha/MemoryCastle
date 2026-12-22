use memorycastle::code;
use memorycastle::db;
use memorycastle::mcp;
use memorycastle::project::Project;
use memorycastle::store::{self, SaveOptions};

fn test_project(conn: &rusqlite::Connection) -> Project {
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('rg', '[]', 1)", []).unwrap();
    let id = conn.last_insert_rowid();
    Project { id, name: "rg".into(), paths: vec![".".into()], group: None }
}

#[test]
fn comparable_measurement_prefers_matching_workload_over_newer_unrelated_run() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let opts = SaveOptions { source: "test", force: true };

    let peak_note = "\
---
id: peak-chat-10k
status: verified
scope: messaging.perf
---
# Peak chat persistence latency
Author: test | Date: 2026-12-18

## Decision
Measure peak chat persistence under realistic burst pacing.

## Measured
- 10,000 sessions, 30s synthetic peak-chat trial: persistence p95 67.13 ms.
";
    let fixed_note = "\
---
id: fixed-rate-old
status: verified
scope: messaging.perf
---
# Fixed rate stress run
Author: test | Date: 2026-12-19

## Decision
Run fixed-rate baseline for comparison only.

## Measured
- Fixed-rate baseline: persistence p95 12.09 s.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/peak.md", peak_note, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/fixed.md", fixed_note, &opts).unwrap();

    let best = store::find_comparable_measurement(&conn, proj.id, "peak chat 10k sessions 30 second persistence p95 ms")
        .unwrap()
        .expect("expected comparable measurement");
    assert_eq!(best.source_id, "peak-chat-10k");
    assert!(best.text.contains("67.13 ms"), "{best:?}");
}

#[test]
fn conflict_detection_surfaces_active_contradictions() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let opts = SaveOptions { source: "test", force: true };

    let n1 = "\
---
id: dec-a
status: accepted
scope: messaging.delivery
contradicts: [dec-b]
---
# Decision A
Author: test | Date: 2026-12-19

## Decision
Use strategy A for delivery batching in this scope.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/a.md", n1, &opts).unwrap();
    let conflicts = store::detect_conflicts(&conn, proj.id, Some("messaging")).unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].source_id, "dec-a");
    assert_eq!(conflicts[0].contradicts, "dec-b");
}

#[test]
fn trace_data_flow_reports_encode_clone_and_copy_events() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let tmp = std::env::temp_dir().join(format!("mc_df_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let src = r#"use std::sync::Arc;
fn send_frame(buf: Vec<u8>) {
    let shared = Arc::new(buf.clone());
    let _h = shared.clone();
    let mut out = Vec::new();
    out.extend_from_slice(&buf);
    let _encoded = encode(&out);
}
"#;
    std::fs::write(tmp.join("net.rs"), src).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'net.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner) VALUES (?1, 'net.rs', 'send_frame', 'fn', 2, 8, '')", [proj.id]).unwrap();

    let (tr, events) = code::trace_data_flow(&conn, proj.id, &tmp, "send_frame", "encode", 4).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(tr.evidence, "static_data_flow");
    let kinds: Vec<&str> = events.iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&"shared_clone"), "{events:?}");
    assert!(kinds.contains(&"copy_into_dest"), "{events:?}");
    assert!(kinds.contains(&"encode"), "{events:?}");
}

#[test]
fn mcp_exposes_all_new_read_only_commands() {
    for cmd in [
        "brief \"reduce copies\"",
        "explore \"message delivery\"",
        "trace a b --mode execution",
        "trace a b --mode data-flow",
        "impact --diff --compact",
        "state messaging",
        "flow bytes",
        "clusters",
        "show some-slug",
    ] {
        assert!(mcp::arguments(cmd).is_ok(), "MCP should allow: {cmd}");
    }
    assert!(mcp::arguments("save foo.md").is_err());
}

#[test]
fn tool_comparison_note_never_beats_app_decision_even_with_shared_symbols() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    let opts = SaveOptions { source: "test", force: true };

    let app_note = "\
---
id: early-delivery-acks
status: verified
scope: messaging.delivery
---
# Live ACKs survive commit
Author: test | Date: 2026-12-18

## Decision
Preserve authenticated live ACKs through commit inside `run_post_commit_fanout_worker` and `MsgLedger::ensure_registered`.
";
    let tool_note = "\
---
id: graph-comparison
status: verified
scope: tooling
---
# Comparing call graphs
Author: test | Date: 2026-12-19

## Decision
Use MemoryCastle for `run_post_commit_fanout_worker` calling `MsgLedger::ensure_registered` and Graphify for structural neighbors.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/2026-12-18-early-delivery-acks.md", app_note, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/2026-12-19-graph-comparison.md", tool_note, &opts).unwrap();

    let cands = store::brief_candidates(&conn, proj.id, "Preserve early ACK in run_post_commit_fanout_worker and MsgLedger::ensure_registered", 5).unwrap();
    assert!(!cands.is_empty());
    assert_eq!(cands[0].meta.slug, "early-delivery-acks", "tool-comparison note must be downranked: {cands:?}");
}

#[test]
fn bench_report_measurement_finds_peak_persistence_p95() {
    let tmp = std::env::temp_dir().join(format!("mc_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();
    let md = "\
# DCP chat workload, 19 December 2026
10,000 connected sessions, 30-second trial.
| Stage | Copies | Delivery p95 ms | Persistence p95 ms |
|---|---:|---:|---:|
| Control | 912 | 1.52 | 35.03 |
| Peak | 4,397 | 14.13 | 67.13 |
";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md).unwrap();
    let m = store::find_bench_report_measurement(&tmp, "latest DCP persistence p95 10000 human chat peak").expect("expected peak measurement");
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(m.text.contains("Peak") && m.text.contains("67.13"), "{m:?}");
    assert!(m.source_id.contains("bench/scale/2026-12-19-human-chat.md"), "{m:?}");
}

#[test]
fn measurement_rejects_wrong_session_count_unit_and_missing_percentile() {
    let tmp = std::env::temp_dir().join(format!("mc_neg_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();
    let md_10k_p95 = "\
# DCP chat workload, 19 December 2026
10,000 connected sessions, 30-second trial.
| Stage | Copies | Delivery p95 ms | Persistence p95 ms |
|---|---:|---:|---:|
| Peak | 4,397 | 14.13 | 67.13 |
";
    let md_10k_rps_p99 = "\
# High throughput test
Targeting 10,000 messages/s sustained load.
| Stage | Persistence p99 ms |
|---|---:|
| Peak | 262.0 |
";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md_10k_p95).unwrap();
    std::fs::write(tmp.join("bench/scale/2026-12-17-throughput.md"), md_10k_rps_p99).unwrap();

    // 50,000 concurrent users must NOT silently return the 10,000-session result!
    let wrong_scale = store::find_bench_report_measurement(&tmp, "What was the peak chat persistence p95 for 50,000 concurrent users?");
    assert!(wrong_scale.is_none(), "must reject 10,000 sessions for 50,000 users: {wrong_scale:?}");

    // 10,000 sessions p99 must NOT return 10,000 messages/s throughput OR a p95-only table!
    let wrong_unit = store::find_bench_report_measurement(&tmp, "DCP human chat peak persistence p99 10000 sessions");
    assert!(wrong_unit.is_none(), "must reject 10,000 msg/s and p95-only table for p99 10,000 sessions: {wrong_unit:?}");

    // Add raw txt with true p99 for 10,000 sessions -> MUST match 77.59!
    let raw_txt = "10,000 connected sessions\nstage peak\npersisted 4397 ms p50 p95 p99 max 36.23 67.13 77.59 90.66\n";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.txt"), raw_txt).unwrap();
    let ok_p99 = store::find_bench_report_measurement(&tmp, "DCP human chat peak persistence p99 10000 sessions").expect("expected raw p99 match");
    assert!(ok_p99.text.contains("77.59"), "{ok_p99:?}");

    // 120 seconds duration must NOT match the 30-second trial!
    let wrong_dur = store::find_bench_report_measurement(&tmp, "Peak human chat, 10k sessions, 120 seconds, persistence p95");
    assert!(wrong_dur.is_none(), "must reject 30s trial for 120s query: {wrong_dur:?}");

    // Decimal percentile p99.9 must NOT match p95 or p99!
    let wrong_dec = store::find_bench_report_measurement(&tmp, "Peak human chat, 10k sessions, persistence p99.9");
    assert!(wrong_dec.is_none(), "must reject p95/p99 for p99.9 query: {wrong_dec:?}");

    // 10,000 messages/s peak human chat must NOT return the fixed-rate row!
    let wrong_stage_rate = store::find_bench_report_measurement(&tmp, "Peak human chat, 10,000 messages/s, persistence p95");
    assert!(wrong_stage_rate.is_none(), "must reject fixed-rate row for peak human chat msg/s: {wrong_stage_rate:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn focused_tests_for_discovers_direct_calling_behavior_test_without_journals() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/models.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/models.rs', 'durable_fanout_preserves_early_bound_ack', 'ensure_registered', 1195, '')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/models.rs', 'test_unrelated_helper', 'ensure_registered', 1300, '')", [proj.id]).unwrap();

    let ft = code::focused_tests_for(&conn, proj.id, "MsgLedger::ensure_registered", "Reduce DCP fanout copies without losing acknowledgments", 1).unwrap();
    assert_eq!(ft, vec!["durable_fanout_preserves_early_bound_ack"]);
}

#[test]
fn explore_does_not_hardcode_ensure_registered_for_parcel_delivery() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/server.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, name_words, words) VALUES (?1, 'src/server.rs', 'ensure_registered', 'fn', 1, 10, 'MsgLedger', 'ensure registered', 'ledger register')", [proj.id]).unwrap();

    let res = code::explore(&conn, proj.id, "parcel delivery tracking", 8).unwrap();
    assert!(!res.nodes.iter().any(|n| n.name.contains("ensure_registered")), "hardcoded delivery->ensure_registered leak: {res:?}");
}
