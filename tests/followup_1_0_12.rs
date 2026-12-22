use memorycastle::code;
use memorycastle::db;
use memorycastle::store;

#[test]
fn item1_deleting_early_ack_test_preserves_worker_with_competing_codec() {
    let tmp = std::env::temp_dir().join(format!("mc_1012_i1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/dcp-core/src")).unwrap();

    // Competing codec with zero-copy and fuzz tests (must NOT hijack ranking when ACK test disappears).
    std::fs::write(
        tmp.join("crates/dcp-core/src/codec.rs"),
        "\
pub struct BitwiseCodec;
impl BitwiseCodec {
    /// Zero-copy borrowed iterator over 16-byte message IDs in an ACK payload.
    pub fn iter_ack_ids(buf: &[u8]) -> usize { buf.len() }
}
#[test]
fn test_iter_ack_ids_zero_copy() { assert_eq!(BitwiseCodec::iter_ack_ids(&[1; 16]), 16); }
#[test]
fn test_fuzz_adversarial_truncations() { assert_eq!(BitwiseCodec::iter_ack_ids(&[]), 0); }
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/server/src/l3_supervisor.rs"),
        "\
/// Post-commit fanout worker handling durable rows and outbound routing.
pub fn run_post_commit_fanout_worker(ledger: &MsgLedger, router: &Router) {
    ledger.ensure_registered();
    router.send_to();
    live_ack_deadline();
}
pub fn live_ack_deadline() {}
pub struct CommitResults { pub count: usize }
",
    ).unwrap();

    let models_with_test = "\
pub struct MsgLedger;
impl MsgLedger {
    pub fn ensure_registered(&self) -> bool { true }
}
pub struct MsgSlot;
impl MsgSlot {
    pub fn new_raw() -> Self { Self }
}
#[test]
fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    assert_eq!(ledger.try_batch_tick_ack_bound(), 1);
    assert!(ledger.ensure_registered());
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some(1));
}
";
    let models_without_test = "\
pub struct MsgLedger;
impl MsgLedger {
    pub fn ensure_registered(&self) -> bool { true }
}
pub struct MsgSlot;
impl MsgSlot {
    pub fn new_raw() -> Self { Self }
}
";
    let query = "Reduce DCP fanout copies without losing acknowledgments";

    // 1. Fresh store WITH early ACK test
    std::fs::write(tmp.join("crates/server/src/models.rs"), models_with_test).unwrap();
    let mut conn_full = db::open_memory().unwrap();
    conn_full.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid_full = conn_full.last_insert_rowid();
    code::index(&mut conn_full, pid_full, &tmp).unwrap();
    let e_full = code::explore_with_options(&conn_full, pid_full, query, 6, true).unwrap();
    assert_eq!(e_full.nodes[0].name, "run_post_commit_fanout_worker", "{e_full:?}");
    let vp_full = code::verify_tests_for(&conn_full, pid_full, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert_eq!(vp_full.tests[0].test_name, "durable_fanout_preserves_early_bound_ack", "{vp_full:?}");

    // 2. Fresh store WITHOUT early ACK test -> SAME worker, explicit coverage gap!
    std::fs::write(tmp.join("crates/server/src/models.rs"), models_without_test).unwrap();
    let mut conn_red = db::open_memory().unwrap();
    conn_red.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid_red = conn_red.last_insert_rowid();
    code::index(&mut conn_red, pid_red, &tmp).unwrap();
    let e_red = code::explore_with_options(&conn_red, pid_red, query, 6, true).unwrap();
    assert_eq!(e_red.nodes[0].name, "run_post_commit_fanout_worker", "worker changed when test deleted: {e_red:?}");
    let vp_red = code::verify_tests_for(&conn_red, pid_red, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert!(vp_red.tests.is_empty(), "must not recommend codec tests: {vp_red:?}");
    assert!(vp_red.coverage_gap.as_deref().is_some_and(|g| g.starts_with("coverage unknown")), "{vp_red:?}");

    // 3. Incremental deletion & restoration on conn_full
    code::index(&mut conn_full, pid_full, &tmp).unwrap();
    let e_inc_del = code::explore_with_options(&conn_full, pid_full, query, 6, true).unwrap();
    assert_eq!(e_inc_del.nodes[0].name, "run_post_commit_fanout_worker");
    let vp_inc_del = code::verify_tests_for(&conn_full, pid_full, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert!(vp_inc_del.coverage_gap.is_some());

    std::fs::write(tmp.join("crates/server/src/models.rs"), models_with_test).unwrap();
    code::index(&mut conn_full, pid_full, &tmp).unwrap();
    let vp_restored = code::verify_tests_for(&conn_full, pid_full, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert_eq!(vp_restored.tests[0].test_name, "durable_fanout_preserves_early_bound_ack");

    // Item 3 paraphrases on the same realistic codebase
    for q in [
        "Where are outgoing messages routed after persistence?",
        "How does the server forward messages once they are durable?",
        "Which worker sends messages to recipients after the database commit?",
    ] {
        let er = code::explore_with_options(&conn_full, pid_full, q, 4, true).unwrap();
        assert!(!er.abstained, "abstained on `{q}`: {er:?}");
        assert_eq!(er.nodes[0].name, "run_post_commit_fanout_worker", "wrong target on `{q}`: {er:?}");
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn item2_resumes_markdown_extraction_after_planning_sections() {
    let tmp = std::env::temp_dir().join(format!("mc_1012_i2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bench/scale")).unwrap();

    for heading in ["Next experiments", "Next steps", "Future work", "TODO"] {
        let md = format!(
            "\
# DCP chat workload

## Local trial
Of 10,000 connected sessions. One 30-second trial per stage.

| Stage | Persistence p95 ms |
|---|---:|
| Peak | 67.13 |

## {heading}
### Planned 90k trial
90,000 connected sessions, 120-second trial.

| Stage | Persistence p95 ms |
|---|---:|
| Peak | 999.99 |

## Trial B
20,000 connected sessions, 60-second trial.

| Stage | Persistence p95 ms |
|---|---:|
| Peak | 101.23 |
"
        );
        std::fs::write(tmp.join("bench/scale/2026-12-19-human-chat.md"), md).unwrap();

        let a = store::find_bench_observation(&tmp, "Peak human chat, 10000 sessions, 30 seconds, persistence p95").unwrap();
        assert_eq!((a.value.as_str(), a.conditions.as_str()), ("67.13", "sessions=10000, duration=30s"), "heading={heading}");

        let b = store::find_bench_observation(&tmp, "Peak human chat, 20000 sessions, 60 seconds, persistence p95")
            .unwrap_or_else(|| panic!("failed to resume after `{heading}`"));
        assert_eq!((b.value.as_str(), b.conditions.as_str()), ("101.23", "sessions=20000, duration=60s"), "heading={heading}");

        // Planned child table MUST remain excluded.
        assert!(store::find_bench_observation(&tmp, "Peak human chat, 90000 sessions, 120 seconds, persistence p95").is_none(), "planned leaked under `{heading}`");
        // Crossed scale/duration MUST remain unavailable.
        assert!(store::find_bench_observation(&tmp, "Peak human chat, 20000 sessions, 30 seconds, persistence p95").is_none(), "crossed 20k/30s matched under `{heading}`");
        assert!(store::find_bench_observation(&tmp, "Peak human chat, 10000 sessions, 60 seconds, persistence p95").is_none(), "crossed 10k/60s matched under `{heading}`");
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
