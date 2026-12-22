use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_early_ack_event_order_rejects_swapped_lines_and_closure_only() {
    let tmp = std::env::temp_dir().join(format!("mc_1014_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();

    std::fs::write(
        tmp.join("crates/server/src/l3_supervisor.rs"),
        "\
/// DCP post-commit fanout worker.
pub fn run_post_commit_fanout_worker(ledger: &MsgLedger, router: &ShardedRouter) {
    ledger.ensure_registered();
    router.send_to();
    live_ack_deadline();
}
pub fn live_ack_deadline() {}
",
    ).unwrap();

    let query = "Reduce DCP fanout copies without losing acknowledgments";
    let variants = [
        (
            "valid_original",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    let ack = || ledger.try_batch_tick_ack_bound();
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered());
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some((1, 7, 9)));
}
",
            true,
        ),
        (
            "swapped_lines_1194_1195",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    let ack = || ledger.try_batch_tick_ack_bound();
    assert!(!ledger.ensure_registered());
    assert_eq!(ack().0.len(), 1);
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some((1, 7, 9)));
}
",
            false,
        ),
        (
            "removed_registration",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    let ack = || ledger.try_batch_tick_ack_bound();
    assert_eq!(ack().0.len(), 1);
    assert_eq!(ledger.try_bound_delivery_state_raw(), Some((1, 7, 9)));
}
",
            false,
        ),
        (
            "arithmetic_assertion_only",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger;
    let ack = || ledger.try_batch_tick_ack_bound();
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered());
    assert_eq!(1 + 1, 2);
}
",
            false,
        ),
    ];

    for (tag, models_src, should_match) in variants {
        std::fs::write(tmp.join("crates/server/src/models.rs"), models_src).unwrap();
        let mut conn = db::open_memory().unwrap();
        conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
        let pid = conn.last_insert_rowid();
        code::index(&mut conn, pid, &tmp).unwrap();

        let vp = code::verify_tests_for(
            &conn,
            pid,
            Some(&tmp),
            "run_post_commit_fanout_worker",
            "crates/server/src/l3_supervisor.rs",
            query,
            2,
        ).unwrap();
        if should_match {
            assert_eq!(vp.tests.len(), 1, "{tag}: {vp:?}");
            assert_eq!(vp.tests[0].test_name, "durable_fanout_preserves_early_bound_ack");
        } else {
            assert!(vp.tests.is_empty(), "{tag} must be rejected: {vp:?}");
            assert_eq!(
                vp.coverage_gap.as_deref(),
                Some("coverage unknown for early ACK survival across commit"),
                "{tag}: {vp:?}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_journal_explains_handoff_filters_app_visibility_and_receipt_metrics() {
    assert!(!code::journal_explains_handoff(
        "online means the app is visible on screen, not merely connected",
        Some("run_post_commit_fanout_worker"),
    ));
    assert!(!code::journal_explains_handoff(
        "Report recipient delivery, persistence and sender receipts separately because pushes arrived while confirmations lagged.",
        Some("run_post_commit_fanout_worker"),
    ));
    assert!(code::journal_explains_handoff(
        "After commit, the fanout worker dispatches durable rows to connected recipients.",
        Some("run_post_commit_fanout_worker"),
    ));
}
