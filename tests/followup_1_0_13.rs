use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_restore_delete_restore_with_competing_push_and_shared_ack_tests() {
    let tmp = std::env::temp_dir().join(format!("mc_1013_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();

    std::fs::write(
        tmp.join("crates/server/src/l3_supervisor.rs"),
        "\
/// DCP post-commit fanout worker.
pub fn run_post_commit_fanout_worker(ledger: &MsgLedger, router: &ShardedRouter) {
    ledger.ensure_registered();
    router.has_push_preferred();
    router.send_to();
    live_ack_deadline();
}
pub fn live_ack_deadline() {}
",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/server/src/raw_engine.rs"),
        "\
pub struct ShardedRouter;
impl ShardedRouter {
    pub fn has_push_preferred(&self) -> bool { true }
    pub fn send_to(&self) {}
    pub fn is_online(&self) -> bool { true }
}
#[test]
fn push_preference_is_device_and_epoch_bound() {
    let router = ShardedRouter;
    assert!(router.has_push_preferred());
}
",
    ).unwrap();

    let models_full = "\
pub struct MsgLedger;
impl MsgLedger {
    pub fn ensure_registered(&self) -> bool { true }
    pub fn acknowledge_one(&self) -> bool { true }
}
#[test]
fn single_and_batched_acks_share_state_and_check_recipient() {
    let ledger = MsgLedger;
    assert!(ledger.ensure_registered());
    assert!(ledger.acknowledge_one());
}
#[test]
fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    ledger.register_live();
    assert_eq!(ledger.try_batch_tick_ack_bound(), 1);
    assert!(!ledger.ensure_registered());
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some(1));
}
";
    let models_deleted = "\
pub struct MsgLedger;
impl MsgLedger {
    pub fn ensure_registered(&self) -> bool { true }
    pub fn acknowledge_one(&self) -> bool { true }
}
#[test]
fn single_and_batched_acks_share_state_and_check_recipient() {
    let ledger = MsgLedger;
    assert!(ledger.ensure_registered());
    assert!(ledger.acknowledge_one());
}
";

    let query = "Reduce DCP fanout copies without losing acknowledgments";
    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();

    // 1. Initial (present): selects worker + ONLY early ACK test (no push_preference test!)
    std::fs::write(tmp.join("crates/server/src/models.rs"), models_full).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let e1 = code::explore_with_options(&conn, pid, query, 4, true).unwrap();
    assert_eq!(e1.nodes[0].name, "run_post_commit_fanout_worker");
    let vp1 = code::verify_tests_for(&conn, pid, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert_eq!(vp1.tests.len(), 1, "push_preference and shared_ack must be excluded: {vp1:?}");
    assert_eq!(vp1.tests[0].test_name, "durable_fanout_preserves_early_bound_ack");

    // 2. Delete early ACK test -> SAME worker, explicit exact gap, NO push/shared_ack substitute!
    std::fs::write(tmp.join("crates/server/src/models.rs"), models_deleted).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let e2 = code::explore_with_options(&conn, pid, query, 4, true).unwrap();
    assert_eq!(e2.nodes[0].name, "run_post_commit_fanout_worker");
    let vp2 = code::verify_tests_for(&conn, pid, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert!(vp2.tests.is_empty(), "must not substitute push or shared ACK test: {vp2:?}");
    assert_eq!(vp2.coverage_gap.as_deref(), Some("coverage unknown for early ACK survival across commit"));

    // 3. Restore early ACK test -> SAME worker, early ACK test returns!
    std::fs::write(tmp.join("crates/server/src/models.rs"), models_full).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();
    let e3 = code::explore_with_options(&conn, pid, query, 4, true).unwrap();
    assert_eq!(e3.nodes[0].name, "run_post_commit_fanout_worker");
    let vp3 = code::verify_tests_for(&conn, pid, Some(&tmp), "run_post_commit_fanout_worker", "crates/server/src/l3_supervisor.rs", query, 2).unwrap();
    assert_eq!(vp3.tests.len(), 1, "{vp3:?}");
    assert_eq!(vp3.tests[0].test_name, "durable_fanout_preserves_early_bound_ack");

    // P1: outbound routing evidence rejects presence check (`is_online`) and ACK helper (`acknowledge_one`).
    assert!(code::has_outbound_routing_evidence(&conn, pid, "crates/server/src/l3_supervisor.rs", "run_post_commit_fanout_worker"));
    assert!(!code::has_outbound_routing_evidence(&conn, pid, "crates/server/src/raw_engine.rs", "is_online"));
    assert!(!code::has_outbound_routing_evidence(&conn, pid, "crates/server/src/models.rs", "acknowledge_one"));

    // P1: action-relevance gate omits unrelated status-reaction KEEP on durable-forwarding prompt.
    assert!(!code::journal_supports_action(
        "How does the server forward messages once they are durable?",
        "The reaction is kept once, on the server, and read back from the feed; no phone-only copy.",
        Some("run_post_commit_fanout_worker"),
    ));
    assert!(code::journal_supports_action(
        "Reduce DCP fanout copies without losing acknowledgments",
        "Preserve the authenticated live ACK through commit and group completion records before WAL submission.",
        Some("run_post_commit_fanout_worker"),
    ));

    let _ = std::fs::remove_dir_all(&tmp);
}
