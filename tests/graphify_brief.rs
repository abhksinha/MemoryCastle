use memorycastle::code;
use memorycastle::db;

fn seed_multi_module(conn: &rusqlite::Connection, pid: i64) {
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/net/src/ingress.rs', X'01', 'rust', 1)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/core/src/delivery.rs', X'02', 'rust', 1)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_imports(project_id, src, dst) VALUES (?1, 'crates/net/src/ingress.rs', 'crates/core/src/delivery.rs')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, name_words, words) VALUES (?1, 'crates/net/src/ingress.rs', 'handle_socket_read', 'fn', 1, 20, '', 'handle socket read', 'socket ingress message frame')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, name_words, words) VALUES (?1, 'crates/net/src/ingress.rs', 'unrelated_codec', 'fn', 25, 45, '', 'unrelated codec', 'codec helper')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, name_words, words) VALUES (?1, 'crates/core/src/delivery.rs', 'record_delivery_ack', 'fn', 1, 30, 'MsgLedger', 'record delivery ack', 'message delivery acknowledge persist')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, name_words, words) VALUES (?1, 'crates/core/src/delivery.rs', 'test_delivery_ack', 'fn', 35, 50, '', 'test delivery ack', 'message delivery test')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/net/src/ingress.rs', 'handle_socket_read', 'record_delivery_ack', 12, 'MsgLedger::')",
        [pid],
    )
    .unwrap();
}

#[test]
fn trace_separates_execution_and_structure_modes() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('gf', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    seed_multi_module(&conn, pid);

    // Same-file containment MUST fail in execution mode.
    let exec_contain = code::trace_path(&conn, pid, "handle_socket_read", "unrelated_codec", 6).unwrap();
    assert!(!exec_contain.found);
    assert_eq!(exec_contain.evidence, "static_call_graph");

    // In structure mode, containment IS found and explicitly tagged as `contains` / `structural_graph`.
    let struct_contain = code::trace_structure(&conn, pid, "handle_socket_read", "unrelated_codec", 6).unwrap();
    assert!(struct_contain.found);
    assert_eq!(struct_contain.evidence, "structural_graph");
    assert!(struct_contain.hops.iter().any(|h| h.edge_kind == "contains"));
}

#[test]
fn explore_discovers_components_boundaries_and_tests_without_journals() {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('gf2', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    seed_multi_module(&conn, pid);

    let res = code::explore(&conn, pid, "message delivery", 8).unwrap();
    assert!(!res.nodes.is_empty(), "explore must discover symbols without journals");
    let names: Vec<&str> = res.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"MsgLedger::record_delivery_ack"), "{res:?}");
    assert!(!res.boundaries.is_empty(), "expected cross-community boundary: {res:?}");
    assert!(res.tests.iter().any(|t| t.contains("test_delivery_ack")), "expected test discovery: {res:?}");
}
