use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_early_ack_rejects_mismatched_message_recipient_and_ledger_ids() {
    let tmp = std::env::temp_dir().join(format!("mc_1015_p0_{}", std::process::id()));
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
            "valid_trimmed_without_lines_1197_1198",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger::new();
    let ack = || ledger.try_batch_tick_ack_bound(&[3; 16], &[[1; 16]], 1, 7, 9);
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered([1; 16], [2; 16], [3; 16]));
    assert_eq!(ledger.try_bound_delivery_state_raw(&[3; 16], &[1; 16]), Some((1, 7, 9)));
}
",
            true,
        ),
        (
            "mismatch_message_id_8_vs_1",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger::new();
    let ack = || ledger.try_batch_tick_ack_bound(&[3; 16], &[[1; 16]], 1, 7, 9);
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered([1; 16], [2; 16], [3; 16]));
    assert_eq!(ledger.try_bound_delivery_state_raw(&[3; 16], &[8; 16]), Some((1, 7, 9)));
}
",
            false,
        ),
        (
            "mismatch_recipient_id_4_vs_3",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger::new();
    let ack = || ledger.try_batch_tick_ack_bound(&[3; 16], &[[1; 16]], 1, 7, 9);
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered([1; 16], [2; 16], [3; 16]));
    assert_eq!(ledger.try_bound_delivery_state_raw(&[4; 16], &[1; 16]), Some((1, 7, 9)));
}
",
            false,
        ),
        (
            "mismatch_ledger_receiver",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn durable_fanout_preserves_early_bound_ack() {
    let ledger = MsgLedger::new();
    let other_ledger = MsgLedger::new();
    let ack = || ledger.try_batch_tick_ack_bound(&[3; 16], &[[1; 16]], 1, 7, 9);
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered([1; 16], [2; 16], [3; 16]));
    assert_eq!(other_ledger.try_bound_delivery_state_raw(&[3; 16], &[1; 16]), Some((1, 7, 9)));
}
",
            false,
        ),
        (
            "renamed_valid_test",
            "\
pub struct MsgLedger;
impl MsgLedger { pub fn ensure_registered(&self) -> bool { true } }
#[tokio::test]
async fn check_ack_order_custom_name() {
    let ledger = MsgLedger::new();
    let ack = || ledger.try_batch_tick_ack_bound(&[3; 16], &[[1; 16]], 1, 7, 9);
    assert_eq!(ack().0.len(), 1);
    assert!(!ledger.ensure_registered([1; 16], [2; 16], [3; 16]));
    assert_eq!(ledger.try_bound_delivery_state_raw(&[3; 16], &[1; 16]), Some((1, 7, 9)));
}
",
            true,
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
fn p2_broad_delivery_excludes_clear_and_visual_media() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    for (p, l) in [
        ("crates/server/src/worker.rs", "rust"),
        ("crates/message-store/src/store.rs", "rust"),
        ("web/src/state/messages.ts", "ts"),
        ("apps/android/app/Models.kt", "kt"),
    ] {
        conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, ?2, X'01', ?3, 1)", rusqlite::params![pid, p, l]).unwrap();
    }
    for (p, n, nw, w) in [
        ("crates/server/src/worker.rs", "run_post_commit_fanout_worker", "run post commit fanout worker", "server message delivery post commit fanout"),
        ("crates/message-store/src/store.rs", "persist_message_watermark", "persist message watermark", "store persist message delivery watermark"),
        ("web/src/state/messages.ts", "clear", "clear message store", "web message delivery clear"),
        ("apps/android/app/Models.kt", "isVisualMediaMessage", "is visual media message", "android message delivery media"),
        ("web/src/state/messages.ts", "queueDeliveryAck", "queue delivery ack", "web message delivery receipt ack"),
    ] {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, ?2, '', ?3, 'fn', 1, 10, ?4, ?5)",
            rusqlite::params![pid, p, n, nw, w],
        ).unwrap();
    }
    let exp = code::explore(&conn, pid, "message delivery", 8).unwrap();
    let names: Vec<&str> = exp.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"run_post_commit_fanout_worker"), "{names:?}");
    assert!(names.contains(&"persist_message_watermark"), "{names:?}");
    assert!(!names.contains(&"clear"), "peripheral clear leaked: {names:?}");
    assert!(!names.contains(&"isVisualMediaMessage"), "peripheral media leaked: {names:?}");
}
