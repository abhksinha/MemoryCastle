use memorycastle::code;
use memorycastle::db;

#[test]
fn p0_outbound_guard_analyzer_handles_failure_mixed_batch_and_unknown() {
    let tmp = std::env::temp_dir().join(format!("mc_1016_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    // 1. Per-item loop guard + inbox_sequence enclosing condition (mirrors mixed batch worker).
    std::fs::write(
        tmp.join("src/worker.rs"),
        "\
pub fn run_post_commit_fanout_worker(batch: Vec<Item>, router: &Router) {
    for outcome in batch {
        if !outcome.durable {
            continue;
        }
        if outcome.inbox_sequence != 0 {
            router.send_to(outcome);
        }
    }
}
pub fn router_unguarded_send(item: Item, router: &Router) {
    router.send_to(item);
}
pub struct Router;
impl Router { pub fn send_to(&self, _x: Item) {} }
pub struct Item { pub durable: bool, pub inbox_sequence: u64 }
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('GuardProj', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Query classification: success vs failure
    assert!(!code::query_asks_failure_outcome("Where are messages dispatched after the database transaction succeeds?"));
    assert!(code::query_asks_failure_outcome("Where are messages dispatched after a failed database transaction?"));
    assert!(code::query_asks_failure_outcome("Where does the server route messages if persistence fails?"));
    assert!(code::query_asks_failure_outcome("Which code sends messages to online recipients after a failed commit?"));

    // Guarded mixed-batch worker
    let gr = code::analyze_outbound_guards(&conn, pid, Some(&tmp), "src/worker.rs", "run_post_commit_fanout_worker").unwrap();
    assert!(gr.blocked_for_failure, "{gr:?}");
    assert!(gr.per_item_loop, "{gr:?}");
    assert_eq!(gr.call_callee, "send_to");
    assert!(gr.summary.contains("!outcome.durable"), "{gr:?}");
    assert!(gr.summary.contains("inbox_sequence != 0"), "{gr:?}");
    assert!(gr.summary.contains("per item in a loop"), "{gr:?}");
    assert!(gr.summary.contains("unverified"), "{gr:?}");

    // Unguarded send -> explicit uncertainty (never claims failure is blocked or safe!)
    let gr_u = code::analyze_outbound_guards(&conn, pid, Some(&tmp), "src/worker.rs", "router_unguarded_send").unwrap();
    assert!(!gr_u.blocked_for_failure, "{gr_u:?}");
    assert!(gr_u.summary.contains("uncertain"), "{gr_u:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p2_broad_delivery_excludes_delete_and_ranks_worker_ahead_of_status() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ChatApp', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    for (p, l) in [
        ("crates/server/src/worker.rs", "rust"),
        ("crates/message-store/src/store.rs", "rust"),
        ("web/src/state/messages.ts", "ts"),
        ("apps/android/app/StatusKeys.kt", "kt"),
    ] {
        conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, ?2, X'01', ?3, 1)", rusqlite::params![pid, p, l]).unwrap();
    }
    for (p, n, nw, w) in [
        ("crates/server/src/worker.rs", "run_post_commit_fanout_worker", "run post commit fanout worker", "server message delivery post commit fanout"),
        ("crates/message-store/src/store.rs", "persist_message_watermark", "persist message watermark", "store persist message delivery watermark"),
        ("web/src/state/messages.ts", "deleteMessage", "delete message", "web message delivery delete"),
        ("web/src/state/messages.ts", "queueDeliveryAck", "queue delivery ack", "web message delivery receipt ack"),
        ("apps/android/app/StatusKeys.kt", "deliver", "status keys deliver", "android message delivery status keys"),
    ] {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, owner, name, kind, line, end_line, name_words, words) VALUES (?1, ?2, '', ?3, 'fn', 1, 10, ?4, ?5)",
            rusqlite::params![pid, p, n, nw, w],
        ).unwrap();
    }
    let exp = code::explore(&conn, pid, "message delivery", 8).unwrap();
    let names: Vec<&str> = exp.nodes.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names[0], "run_post_commit_fanout_worker", "{names:?}");
    assert!(!names.contains(&"deleteMessage"), "deleteMessage leaked: {names:?}");
    assert!(names.contains(&"queueDeliveryAck"), "{names:?}");
}
