use memorycastle::code;
use memorycastle::db;
use memorycastle::store;
use std::path::PathBuf;

fn make_abhi_bench_fixture(tag: &str, include_receipt: bool, reorder_cols: bool) -> PathBuf {
    let tmp = std::env::temp_dir().join(format!("mc_fu_{}_{}_{}", tag, std::process::id(), include_receipt as u8));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();

    let pad = "Workload assumptions prose line to exceed legacy header truncation. ".repeat(35);
    let md = if reorder_cols {
        format!(
            "\
# DCP chat workload, 19 December 2026
Of 10,000 connected sessions. {pad}
One 30-second trial per stage.
| Persistence p95 ms | Receipt p95 ms | Delivery p95 ms | Stage |
|---:|---:|---:|---|
| 59.92 | 18.53 | 16.14 | Social |
| 67.13 | 17.89 | 14.13 | Peak |
"
        )
    } else {
        format!(
            "\
# DCP chat workload, 19 December 2026
Of 10,000 connected sessions. {pad}
One 30-second trial per stage.
| Stage | Delivery p95 ms | Persistence p95 ms | Receipt p95 ms |
|---|---:|---:|---:|
| Social | 16.14 | 59.92 | 18.53 |
| Peak | 14.13 | 67.13 | 17.89 |
"
        )
    };
    let receipt_line = if include_receipt {
        "receipt 4397 ms p50 p95 p99 max 2.91 17.89 20.48 22.57\n"
    } else {
        ""
    };
    let txt = format!(
        "\
social logical 912 copies 4397
connected 10000
server CPU time and RSS KiB before 0:01.24 278144
sent 4397 seconds 30.0012 rate 146.5
errors Counter() drain seconds 0.5012792919999995
persisted 4397 ms p50 p95 p99 max 31.10 59.92 67.66 80.01
peak logical 912 copies 4397
connected 10000
server CPU time and RSS KiB before 0:01.27 278048
sent 4397 seconds 30.0017 rate 146.5
errors Counter() drain seconds 0.5012600829999982
accepted 4397 ms p50 p95 p99 max 1.79 11.9 14.78 18.92
persisted 4397 ms p50 p95 p99 max 36.23 67.13 77.59 90.66
delivered 4397 ms p50 p95 p99 max 2.34 14.13 17.35 18.99
{receipt_line}"
    );
    let fixed_md = "\
# Fixed rate benchmark
Targeting 10,000 messages/s sustained load.
| Stage | Target msg/s | Persistence p95 ms |
|---|---:|---:|
| Fixed | 10,000 | 169 |
";
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md).unwrap();
    std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.txt"), txt).unwrap();
    std::fs::write(tmp.join("bench/scale/README.md"), fixed_md).unwrap();
    tmp
}

#[test]
fn pr1_all_observation_regression_cases_pass() {
    let tmp = make_abhi_bench_fixture("main", true, false);

    // Peak persistence p95 at 10k sessions -> 67.13 ms, clean conditions without year/RSS/drain noise
    let o1 = store::find_bench_observation(&tmp, "peak human chat persistence p95 at 10k sessions").unwrap();
    assert_eq!((o1.metric.as_str(), o1.stat.as_str(), o1.value.as_str(), o1.unit.as_str()), ("persistence", "p95", "67.13", "ms"));
    assert_eq!(o1.conditions, "sessions=10000, duration=30s", "unexpected conditions: {o1:?}");

    // Duration aliases: "30 seconds", "30s", "half a minute" all retain 67.13 ms!
    for dur in ["30 seconds", "30s", "half a minute"] {
        let q = format!("peak human chat persistence p95 at 10k sessions {dur}");
        let o = store::find_bench_observation(&tmp, &q).unwrap_or_else(|| panic!("failed for `{dur}`"));
        assert_eq!(o.value, "67.13", "duration `{dur}` changed value: {o:?}");
        assert_eq!(o.conditions, "sessions=10000, duration=30s", "duration `{dur}` polluted conditions: {o:?}");
    }

    // 120 seconds -> no compatible run
    assert!(store::find_bench_observation(&tmp, "peak human chat persistence p95 at 10k sessions 120 seconds").is_none());

    // Change only the metric at p99!
    let o_acc = store::find_bench_observation(&tmp, "peak human chat acceptance p99 10k sessions").unwrap();
    assert_eq!(o_acc.value, "14.78");
    assert_eq!(o_acc.conditions, "sessions=10000, duration=30s", "raw txt polluted conditions: {o_acc:?}");
    assert_eq!(store::find_bench_observation(&tmp, "peak human chat persistence p99 10k sessions").unwrap().value, "77.59");
    assert_eq!(store::find_bench_observation(&tmp, "peak human chat delivery p99 10k sessions").unwrap().value, "17.35");
    assert_eq!(store::find_bench_observation(&tmp, "peak human chat receipt p99 10k sessions").unwrap().value, "20.48");

    // Change only the stage to social at persistence p99 -> 67.66 ms!
    assert_eq!(store::find_bench_observation(&tmp, "social human chat persistence p99 10k sessions").unwrap().value, "67.66");

    // Replace 10k sessions with 10k messages/s -> reject fixed-rate run!
    assert!(store::find_bench_observation(&tmp, "peak human chat persistence p95 10k messages/s").is_none());

    // Ask for p99.9 -> missing statistic!
    assert!(store::find_bench_observation(&tmp, "peak human chat persistence p99.9 10k sessions").is_none());

    let _ = std::fs::remove_dir_all(&tmp);

    // Remove receipt row -> report missing metric!
    let tmp_norec = make_abhi_bench_fixture("norec", false, false);
    assert!(store::find_bench_observation(&tmp_norec, "peak human chat receipt p99 10k sessions").is_none());
    let _ = std::fs::remove_dir_all(&tmp_norec);

    // Reorder columns -> preserve 67.13 ms!
    let tmp_reord = make_abhi_bench_fixture("reord", true, true);
    let o_r = store::find_bench_observation(&tmp_reord, "peak human chat persistence p95 at 10k sessions").unwrap();
    assert_eq!(o_r.value, "67.13");
    let _ = std::fs::remove_dir_all(&tmp_reord);
}

#[test]
fn pr3_focused_tests_excludes_benchmarks_for_behavior_tasks() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('pr3', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/models.rs', X'01', 'rust', 1)", [pid]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/models.rs', 'bench_ensure_registered_alloc', 'ensure_registered', 10, '')", [pid]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/models.rs', 'durable_fanout_preserves_early_bound_ack', 'ensure_registered', 20, '')", [pid]).unwrap();

    let ft = code::focused_tests_for(&conn, pid, "MsgLedger::ensure_registered", "preserve early ACK during fanout", 2).unwrap();
    assert_eq!(ft, vec!["durable_fanout_preserves_early_bound_ack"]);
}

#[test]
fn pr4_rename_continuity_distinguishes_same_function_from_unrelated() {
    let same = code::rename_continuity_score(
        "fn old_worker(ledger: Arc<MsgLedger>, rx: Receiver)",
        "fn new_worker(ledger: Arc<MsgLedger>, rx: Receiver)",
        &["ensure_registered", "record_stage_us"],
        &["ensure_registered", "record_stage_us"],
    );
    let diff = code::rename_continuity_score(
        "fn old_worker(ledger: Arc<MsgLedger>, rx: Receiver)",
        "fn render_badge(theme: Color, label: String)",
        &["ensure_registered", "record_stage_us"],
        &["draw_rect"],
    );
    assert!(same >= 0.75, "expected high rename score: {same}");
    assert!(diff < 0.2, "expected low score for unrelated fn: {diff}");
}

#[test]
fn pr2_source_only_discovery_joins_fanout_and_ack_and_abstains_out_of_domain() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();

    for (path, lang) in [
        ("crates/dcp-pq/src/reduce.rs", "rust"),
        ("crates/server/src/worker.rs", "rust"),
        ("crates/server/src/models.rs", "rust"),
        ("crates/message-store/src/derived.rs", "rust"),
        ("web/src/storage/dcp_pq_store.ts", "ts"),
    ] {
        conn.execute(
            "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, ?2, X'01', ?3, 1)",
            rusqlite::params![pid, path, lang],
        )
        .unwrap();
    }

    let defs = [
        ("crates/dcp-pq/src/reduce.rs", "", "montgomery_reduce", "fn", 10, 20, "montgomery reduce", "dcp pq fips reduce math"),
        ("crates/server/src/worker.rs", "", "run_post_commit_fanout_worker", "fn", 100, 180, "run post commit fanout worker", "server dcp post commit fanout worker message delivery copies"),
        ("crates/server/src/models.rs", "MsgLedger", "ensure_registered", "fn", 40, 55, "ensure registered", "server models msg ledger register message"),
        ("crates/server/src/models.rs", "", "durable_fanout_preserves_early_bound_ack", "fn", 200, 220, "durable fanout preserves early bound ack", "server models fanout preserves early ack _test"),
        ("crates/server/src/models.rs", "", "admission_batch_poll_and_release_allocate_zero_bytes", "fn", 230, 250, "admission batch poll release allocate zero bytes", "server alloc bench _test"),
        ("crates/server/src/models.rs", "", "ChatAppService", "type", 1, 15, "chat app service", "chat app service"),
        ("crates/message-store/src/derived.rs", "DerivedIndexes", "persist_message_watermark", "fn", 30, 45, "persist message watermark", "message store persist watermark commit delivery"),
        ("crates/message-store/src/derived.rs", "DerivedIndexes", "record_delivery_receipt", "fn", 60, 75, "record delivery receipt", "message store delivery receipt ack confirm"),
        ("web/src/storage/dcp_pq_store.ts", "DcpPqStore", "saveFanoutSessionsAtomic", "fn", 20, 60, "save fanout sessions atomic", "web storage dcp pq store save fanout sessions copies"),
    ];
    for (p, o, n, k, l, e, nw, w) in defs {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![pid, p, o, n, k, l, e, nw, w],
        )
        .unwrap();
    }
    for (src, caller, callee, line, qual) in [
        ("crates/server/src/worker.rs", "run_post_commit_fanout_worker", "ensure_registered", 120, ".ledger"),
        ("crates/server/src/models.rs", "durable_fanout_preserves_early_bound_ack", "ensure_registered", 210, ".ledger"),
        ("crates/server/src/models.rs", "admission_batch_poll_and_release_allocate_zero_bytes", "ensure_registered", 240, ".ledger"),
    ] {
        conn.execute(
            "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![pid, src, caller, callee, line, qual],
        )
        .unwrap();
    }

    // 1. Multi-concept join: fanout worker + early ACK test connected via ensure_registered
    let r1 = code::explore_with_options(&conn, pid, "Reduce DCP fanout copies without losing acknowledgments", 6, true).unwrap();
    assert!(!r1.abstained, "{r1:?}");
    assert_eq!(r1.nodes[0].name, "run_post_commit_fanout_worker", "expected server fanout worker first: {r1:?}");
    assert!(r1.tests.first().is_some_and(|t| t.contains("durable_fanout_preserves_early_bound_ack")), "expected early ACK test first: {r1:?}");
    assert!(!r1.tests.iter().any(|t| t.contains("allocate_zero_bytes")), "alloc test must be excluded: {r1:?}");
    let ex1 = r1.explain.unwrap();
    assert!(!ex1.supporting_edges.is_empty(), "expected supporting call edges: {ex1:?}");

    // 2. Scope constraint + symbol cue: web DcpPqStore
    let r2 = code::explore_with_options(&conn, pid, "Reduce copies when saving web fanout sessions in DcpPqStore", 4, true).unwrap();
    assert_eq!(r2.nodes[0].name, "DcpPqStore::saveFanoutSessionsAtomic", "{r2:?}");

    // 3. Backend alias + distribute->fanout + commit
    let r3 = code::explore_with_options(&conn, pid, "Where does the backend distribute messages after commit?", 4, true).unwrap();
    assert_eq!(r3.nodes[0].name, "run_post_commit_fanout_worker", "{r3:?}");

    // 4. Broad pipeline explore covers multiple stages
    let r4 = code::explore_with_options(&conn, pid, "Explore message delivery", 6, true).unwrap();
    let mods: Vec<&str> = r4.nodes.iter().map(|n| n.community.as_str()).collect();
    assert!(mods.contains(&"mod:crates/server"), "missing server stage: {r4:?}");
    assert!(mods.contains(&"mod:crates/message-store"), "missing store stage: {r4:?}");
    assert!(mods.contains(&"mod:web/src"), "missing client stage: {r4:?}");

    // 5. Out-of-domain abstention: project name `ChatApp` and generic `delivery` must not match `parcel`
    let r5 = code::explore_with_options(&conn, pid, "Parcel delivery tracking in ChatApp", 4, true).unwrap();
    assert!(r5.abstained, "must abstain on unsupported parcel domain: {r5:?}");
    assert!(r5.nodes.is_empty(), "{r5:?}");
    assert!(r5.explain.unwrap().unsupported_concepts.iter().any(|c| c == "parcel"));
}

#[test]
fn pr2_courier_project_discovers_parcel_tracking_including_after_rename() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('CourierOps', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();

    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/dispatch.rs', X'01', 'rust', 1)", [pid]).unwrap();
    // Renamed entry point retains meaningful parcel/tracking/delivery behavior evidence in words & tests.
    conn.execute(
        "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/dispatch.rs', 'CourierHub', 'advance_handoff_step', 'fn', 10, 40, 'advance handoff step', 'courier parcel delivery tracking handoff scan')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/dispatch.rs', '', 'test_parcel_tracking_records_handoff', 'fn', 50, 70, 'test parcel tracking records handoff', 'courier parcel delivery tracking test _test')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/dispatch.rs', 'test_parcel_tracking_records_handoff', 'advance_handoff_step', 58, '')",
        [pid],
    )
    .unwrap();

    let res = code::explore_with_options(&conn, pid, "Parcel delivery tracking in a courier project", 4, true).unwrap();
    assert!(!res.abstained, "{res:?}");
    assert_eq!(res.nodes[0].name, "CourierHub::advance_handoff_step", "{res:?}");
    assert!(res.tests.iter().any(|t| t.contains("test_parcel_tracking_records_handoff")), "{res:?}");
}

#[test]
fn pr3_verify_evidence_complete_and_deleted_test_gap() {
    let build_fixture = |tag: &str, include_ack_test: bool| {
        let tmp = std::env::temp_dir().join(format!("mc_pr3_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();
        let models_rs = "\
fn placeholder() {}
fn early_ack_regression() {
    let ledger = MsgLedger::new();
    let ack = ledger.try_batch_tick_ack_bound();
    assert!(!ledger.ensure_registered(1, 2, 3));
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some(ack));
}
fn bench_alloc_test() {
    let ledger = MsgLedger::new();
    assert!(ledger.ensure_registered(1, 2, 3));
}
";
        std::fs::write(tmp.join("crates/server/src/models.rs"), models_rs).unwrap();
        std::fs::write(tmp.join("crates/server/src/l3_supervisor.rs"), "fn run_post_commit_fanout_worker() { ledger.ensure_registered(1, 2, 3); }\n").unwrap();

        let conn = db::open_memory().unwrap();
        conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
        let pid = conn.last_insert_rowid();
        for p in ["crates/server/src/l3_supervisor.rs", "crates/server/src/models.rs"] {
            conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, ?2, X'01', 'rust', 1)", rusqlite::params![pid, p]).unwrap();
        }
        conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/l3_supervisor.rs', '', 'run_post_commit_fanout_worker', 'fn', 1, 1, 'run post commit fanout worker', 'server fanout worker')", [pid]).unwrap();
        conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', 'MsgLedger', 'ensure_registered', 'fn', 1, 1, 'ensure registered', 'ledger register')", [pid]).unwrap();
        conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'ensure_registered', 1, '.ledger')", [pid]).unwrap();
        if include_ack_test {
            conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', '', 'durable_fanout_preserves_early_bound_ack', 'fn', 2, 7, 'durable fanout preserves early bound ack', 'fanout early ack _test')", [pid]).unwrap();
            conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/models.rs', 'durable_fanout_preserves_early_bound_ack', 'ensure_registered', 5, '.ledger')", [pid]).unwrap();
        }
        // Allocation/benchmark test is ALWAYS present and MUST NEVER be substituted.
        conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', '', 'admission_batch_poll_and_release_allocate_zero_bytes', 'fn', 8, 11, 'admission batch poll allocate zero bytes', 'alloc bench _test')", [pid]).unwrap();
        conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/models.rs', 'admission_batch_poll_and_release_allocate_zero_bytes', 'ensure_registered', 10, '.ledger')", [pid]).unwrap();
        // Unrelated same-module test with zero guarantee match must also be excluded.
        conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'crates/server/src/models.rs', '', 'test_crypto_fips_kat', 'fn', 1, 1, 'test crypto fips kat', 'crypto fips bench _test')", [pid]).unwrap();
        (tmp, conn, pid)
    };

    // 1. Complete fixture: worker -> MsgLedger::ensure_registered <- durable_fanout_preserves_early_bound_ack
    let (tmp_full, conn_full, pid_full) = build_fixture("full", true);
    let vp_full = code::verify_tests_for(
        &conn_full,
        pid_full,
        Some(&tmp_full),
        "run_post_commit_fanout_worker",
        "crates/server/src/l3_supervisor.rs",
        "Reduce DCP fanout copies without losing acknowledgments",
        2,
    ).unwrap();
    assert!(vp_full.coverage_gap.is_none(), "{vp_full:?}");
    assert_eq!(vp_full.tests[0].test_name, "durable_fanout_preserves_early_bound_ack", "{vp_full:?}");
    assert_eq!(vp_full.tests[0].grade, "asserts_outcome", "{vp_full:?}");
    assert_eq!(vp_full.tests[0].run_status, "unverified", "{vp_full:?}");
    assert!(vp_full.tests[0].assertion_loc.as_deref().is_some_and(|l| l.starts_with("crates/server/src/models.rs:")), "{vp_full:?}");
    assert!(vp_full.tests[0].call_path.iter().any(|s| s.contains("MsgLedger::ensure_registered")), "{vp_full:?}");
    assert!(!vp_full.tests.iter().any(|t| t.test_name.contains("allocate_zero_bytes")), "{vp_full:?}");
    let _ = std::fs::remove_dir_all(&tmp_full);

    // 2. Deleted-test fixture: explicit `coverage unknown` gap instead of alloc/crypto bench!
    let (tmp_del, conn_del, pid_del) = build_fixture("del", false);
    let vp_del = code::verify_tests_for(
        &conn_del,
        pid_del,
        Some(&tmp_del),
        "run_post_commit_fanout_worker",
        "crates/server/src/l3_supervisor.rs",
        "Reduce DCP fanout copies without losing acknowledgments",
        2,
    ).unwrap();
    assert!(vp_del.tests.is_empty(), "must not substitute alloc/crypto test: {vp_del:?}");
    assert!(vp_del.coverage_gap.as_deref().is_some_and(|g| g.starts_with("coverage unknown")), "{vp_del:?}");
    let _ = std::fs::remove_dir_all(&tmp_del);
}

#[test]
fn pr3_verify_follows_bounded_fixture_wrapper_and_excludes_wrong_owner() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('WrapApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/a.rs', X'01', 'rust', 1)", [pid]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/b.rs', X'02', 'rust', 1)", [pid]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/a.rs', 'Alpha', 'dispatch', 'fn', 1, 5, 'dispatch', 'alpha dispatch')", [pid]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/a.rs', '', 'dispatch_fixture_helper', 'fn', 10, 15, 'dispatch fixture helper', 'helper')", [pid]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/a.rs', '', 'test_alpha_dispatch_preserves_order', 'fn', 20, 25, 'test alpha dispatch preserves order', 'alpha order _test')", [pid]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, 'src/b.rs', '', 'test_beta_dispatch', 'fn', 1, 5, 'test beta dispatch', 'beta _test')", [pid]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/a.rs', 'dispatch_fixture_helper', 'dispatch', 12, 'Alpha::')", [pid]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/a.rs', 'test_alpha_dispatch_preserves_order', 'dispatch_fixture_helper', 22, '')", [pid]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/b.rs', 'test_beta_dispatch', 'dispatch', 3, 'Beta::')", [pid]).unwrap();

    let vp = code::verify_tests_for(&conn, pid, None, "Alpha::dispatch", "src/a.rs", "dispatch preserves order", 2).unwrap();
    assert_eq!(vp.tests.len(), 1, "{vp:?}");
    assert_eq!(vp.tests[0].test_name, "test_alpha_dispatch_preserves_order");
    assert_eq!(vp.tests[0].call_path, vec!["test_alpha_dispatch_preserves_order", "dispatch_fixture_helper", "Alpha::dispatch"]);
}

#[test]
fn pr4_incremental_rename_chaining_competing_recreated_and_ambiguous() {
    let tmp = std::env::temp_dir().join(format!("mc_pr4_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    // Seed initial checkout with helpers, primary worker, competing same-name fn, and caller test.
    std::fs::write(
        tmp.join("src/helpers.rs"),
        "pub fn validate_envelope(x: u32) -> u32 { x }\npub fn persist_ledger_row(x: u32) -> u32 { x }\npub fn emit_receipt_ack(x: u32) -> u32 { x }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
use crate::helpers::{validate_envelope, persist_ledger_row, emit_receipt_ack};

/// Dispatches a durable batch and records sender receipt acknowledgments.
pub fn dispatch_batch_v1(ledger: &str, count: usize) -> usize {
    validate_envelope(count as u32);
    persist_ledger_row(count as u32);
    emit_receipt_ack(count as u32);
    count
}

pub fn shared_op(v: u32) -> u32 {
    validate_envelope(v)
}

#[test]
fn test_dispatch_path() {
    dispatch_batch_v1(\"main\", 4);
}
",
    ).unwrap();
    std::fs::write(
        tmp.join("src/other.rs"),
        "use crate::helpers::validate_envelope;\npub fn shared_op(v: u32) -> u32 { validate_envelope(v) }\n",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('RenProj', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // 1. Incremental rename: dispatch_batch_v1 -> dispatch_durable_batch_v2 (same signature, doc, callees)
    //    Also rename src/worker.rs::shared_op while src/other.rs::shared_op still exists (competing same-name).
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
use crate::helpers::{validate_envelope, persist_ledger_row, emit_receipt_ack};

/// Dispatches a durable batch and records sender receipt acknowledgments.
pub fn dispatch_durable_batch_v2(ledger: &str, count: usize) -> usize {
    validate_envelope(count as u32);
    persist_ledger_row(count as u32);
    emit_receipt_ack(count as u32);
    count
}

pub fn shared_op_renamed_local(v: u32) -> u32 {
    validate_envelope(v)
}

#[test]
fn test_dispatch_path() {
    dispatch_durable_batch_v2(\"main\", 4);
}
",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();

    let aliased = code::defs_named(&conn, pid, "dispatch_batch_v1").unwrap();
    assert_eq!(aliased.len(), 1, "old name must resolve via active alias: {aliased:?}");
    assert_eq!(aliased[0].name, "dispatch_durable_batch_v2");
    assert_eq!(aliased[0].path, "src/worker.rs");

    // Competing same-name `shared_op` must NOT be redirected away from live `src/other.rs::shared_op`.
    let shared = code::defs_named(&conn, pid, "shared_op").unwrap();
    assert_eq!(shared.len(), 1, "{shared:?}");
    assert_eq!(shared[0].path, "src/other.rs");
    assert!(code::resolve_aliases(&conn, pid, "shared_op").unwrap().is_empty());

    // 2. Chained rename: dispatch_durable_batch_v2 -> dispatch_durable_batch_final_v3
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
use crate::helpers::{validate_envelope, persist_ledger_row, emit_receipt_ack};

/// Dispatches a durable batch and records sender receipt acknowledgments.
pub fn dispatch_durable_batch_final_v3(ledger: &str, count: usize) -> usize {
    validate_envelope(count as u32);
    persist_ledger_row(count as u32);
    emit_receipt_ack(count as u32);
    count
}

pub fn shared_op_renamed_local(v: u32) -> u32 {
    validate_envelope(v)
}

#[test]
fn test_dispatch_path() {
    dispatch_durable_batch_final_v3(\"main\", 4);
}
",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();

    let chained = code::defs_named(&conn, pid, "dispatch_batch_v1").unwrap();
    assert_eq!(chained[0].name, "dispatch_durable_batch_final_v3", "chained rename must stay live: {chained:?}");

    // 3. Deleted-then-recreated symbol expires the old alias immediately.
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
use crate::helpers::{validate_envelope, persist_ledger_row, emit_receipt_ack};

/// Dispatches a durable batch and records sender receipt acknowledgments.
pub fn dispatch_durable_batch_final_v3(ledger: &str, count: usize) -> usize {
    validate_envelope(count as u32);
    persist_ledger_row(count as u32);
    emit_receipt_ack(count as u32);
    count
}

pub fn dispatch_batch_v1() -> bool { true }

pub fn shared_op_renamed_local(v: u32) -> u32 {
    validate_envelope(v)
}
",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let recreated = code::defs_named(&conn, pid, "dispatch_batch_v1").unwrap();
    assert_eq!(recreated[0].name, "dispatch_batch_v1");
    assert!(code::resolve_aliases(&conn, pid, "dispatch_batch_v1").unwrap().is_empty(), "alias must expire on recreation");

    // 4. Target deletion expires alias pointing to removed target.
    std::fs::write(tmp.join("src/worker.rs"), "pub fn unrelated_entry() -> usize { 0 }\n").unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    assert!(code::resolve_aliases(&conn, pid, "dispatch_durable_batch_v2").unwrap().is_empty(), "alias must expire when target is deleted");

    // 5. Absent domain evidence AND ambiguous identical candidates must NOT fabricate an alias.
    std::fs::write(tmp.join("src/ambig.rs"), "pub fn alpha_one(x: i32) -> i32 { x + 1 }\n").unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    std::fs::write(
        tmp.join("src/ambig.rs"),
        "pub fn beta_copy_one(x: i32) -> i32 { x + 1 }\npub fn beta_copy_two(x: i32) -> i32 { x + 1 }\n",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    assert!(code::resolve_aliases(&conn, pid, "alpha_one").unwrap().is_empty(), "ambiguous rename must not fabricate alias");

    // 6. Clean checkout (fresh empty DB containing only renamed code): discovers via doc comments & domain words.
    let mut clean_conn = db::open_memory().unwrap();
    clean_conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('CleanProj', '[]', 1)", []).unwrap();
    let cpid = clean_conn.last_insert_rowid();
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
/// Dispatches a durable batch and records sender receipt acknowledgments.
pub fn totally_renamed_entry(ledger: &str, count: usize) -> usize { count }
",
    ).unwrap();
    code::index(&mut clean_conn, cpid, &tmp).unwrap();
    let exp = code::explore(&clean_conn, cpid, "durable batch sender receipt acknowledgments", 4).unwrap();
    assert!(!exp.abstained && !exp.nodes.is_empty(), "{exp:?}");
    assert!(exp.nodes.iter().any(|n| n.name == "totally_renamed_entry"), "{exp:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pr5_ppr_neighborhood_cache_hits_and_invalidates_on_edit() {
    let tmp = std::env::temp_dir().join(format!("mc_pr5_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/flow.rs"),
        "pub fn leaf_step() -> u32 { 1 }\npub fn entry_step() -> u32 { leaf_step() }\n",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('Pr5Proj', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();
    code::clear_ppr_cache();

    let exp = code::explore(&conn, pid, "entry_step", 2).unwrap();
    assert!(!exp.nodes.is_empty());

    let p1 = code::local_ppr_graph_with_stats(&conn, pid, &exp.nodes, 32).unwrap();
    assert!(!p1.cache_hit, "first build must populate cache");
    assert!(p1.inspected_edges > 0, "expected inspected edges > 0: {p1:?}");
    let gen1 = p1.index_gen;

    let p2 = code::local_ppr_graph_with_stats(&conn, pid, &exp.nodes, 32).unwrap();
    assert!(p2.cache_hit, "repeated build on same generation must hit cache");
    assert_eq!(p2.id_to_label, p1.id_to_label);

    // Edit file -> index generation bumps -> cache automatically invalidated.
    std::fs::write(
        tmp.join("src/flow.rs"),
        "pub fn leaf_step() -> u32 { 1 }\npub fn extra_step() -> u32 { leaf_step() }\npub fn entry_step() -> u32 { extra_step() }\n",
    ).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let p3 = code::local_ppr_graph_with_stats(&conn, pid, &exp.nodes, 32).unwrap();
    assert!(p3.index_gen > gen1, "expected generation bump on edit");
    assert!(!p3.cache_hit, "cache must invalidate after edit");

    // Push-limit cutoff reports non-converged stop reason.
    let truncated = memorycastle::graph_math::ppr_push(&p3.adj, &p3.seeds, 0.85, 1e-12, 1);
    assert_eq!(truncated.stopped_reason, "max_pushes");

    let _ = std::fs::remove_dir_all(&tmp);
}
