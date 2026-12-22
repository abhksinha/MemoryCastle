use memorycastle::code;
use memorycastle::db;
use memorycastle::project::Project;
use memorycastle::store::{self, SaveOptions};

fn test_project(conn: &rusqlite::Connection) -> Project {
    conn.execute(
        "INSERT INTO projects(name, paths, added_at) VALUES ('p123', '[]', 1)",
        [],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    Project { id, name: "p123".into(), paths: vec![".".into()], group: None }
}

fn seed_code_graph(conn: &rusqlite::Connection, pid: i64) {
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/ingress.rs', X'01', 'rust', 1)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/worker.rs', X'02', 'rust', 1)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line) VALUES (?1, 'src/ingress.rs', 'handle_socket', 'fn', 1, 20)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line) VALUES (?1, 'src/ingress.rs', 'unrelated_helper', 'fn', 25, 40)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line) VALUES (?1, 'src/worker.rs', 'spawn_worker', 'fn', 1, 25)",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_defs(project_id, path, name, kind, line, end_line) VALUES (?1, 'src/worker.rs', 'persist_wal', 'fn', 30, 60)",
        [pid],
    )
    .unwrap();
    // Directed call graph: handle_socket -> enqueue_msg -> spawn_worker -> persist_wal
    conn.execute(
        "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/ingress.rs', 'handle_socket', 'enqueue_msg', 10, '')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/ingress.rs', 'enqueue_msg', 'spawn_worker', 15, '')",
        [pid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/worker.rs', 'spawn_worker', 'persist_wal', 12, '')",
        [pid],
    )
    .unwrap();
}

#[test]
fn trace_respects_direction_and_flags_async_boundaries() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    seed_code_graph(&conn, proj.id);

    let fwd = code::trace_path(&conn, proj.id, "handle_socket", "persist_wal", 6).unwrap();
    assert!(fwd.found);
    assert!(fwd.has_async_boundary);
    assert_eq!(fwd.hops.len(), 3);
    assert_eq!(fwd.hops[0].edge_kind, "call");
    assert_eq!(fwd.hops[1].edge_kind, "spawn");

    // Reverse direction must NOT be presented as an execution path.
    let rev = code::trace_path(&conn, proj.id, "persist_wal", "handle_socket", 6).unwrap();
    assert!(!rev.found);
    assert!(!rev.gap_hint.is_empty());

    // Same file containment (handle_socket -> unrelated_helper) must NOT be presented as execution.
    let contain = code::trace_path(&conn, proj.id, "handle_socket", "unrelated_helper", 6).unwrap();
    assert!(!contain.found);
}

#[test]
fn transitive_calls_never_include_unrelated_same_file_defs() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    seed_code_graph(&conn, proj.id);

    let hops = code::transitive_calls(&conn, proj.id, &["handle_socket".to_string()], 2, 16).unwrap();
    let names: Vec<&str> = hops.iter().map(|h| h.name.as_str()).collect();
    assert!(names.contains(&"enqueue_msg"));
    assert!(names.contains(&"spawn_worker"));
    assert!(!names.contains(&"unrelated_helper"));
}

#[test]
fn state_and_impact_surface_invariants_rejected_and_tests() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    seed_code_graph(&conn, proj.id);
    let opts = SaveOptions { source: "test", force: true };

    let active = "\
---
id: early-ack-inv
status: verified
scope: messaging.delivery
invariant: Preserve authenticated delivery state through commit.
tests: [durable_fanout_preserves_early_bound_ack]
---
# Early delivery ACKs
Author: test | Date: 2026-12-18
Files: `src/worker.rs`

## Decision
Reuse existing record in `persist_wal`.

## Measured
- 150000 messages trial: 0 lost ACKs among accepted sends; 88 unaccepted sends tracked separately.

## Open
- Verify reconnect storm recovery.
";
    let rejected = "\
---
id: drop-record-rej
status: rejected
scope: messaging.delivery
tests: [ack_overwrite_regression]
---
# Reject replacing delivery record
Author: test | Date: 2026-12-17
Files: `src/worker.rs`

## Decision
Do not overwrite delivery records in `persist_wal`.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/early-ack.md", active, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/drop-record.md", rejected, &opts).unwrap();

    // Subsystem state matches scope prefix `messaging`.
    let st = store::subsystem_state(&conn, proj.id, "messaging").unwrap();
    assert_eq!(st.matched_by, "scope");
    assert_eq!(st.active.len(), 1);
    assert_eq!(st.rejected.len(), 1);
    assert_eq!(st.measurements.len(), 1);
    assert_eq!(st.open_items.len(), 1);

    // Impact analysis maps changed line 40 in src/worker.rs -> persist_wal -> invariants, rejected & minimal tests.
    let imp = store::impact_for_changes(&conn, proj.id, &[("src/worker.rs".into(), vec![40])]).unwrap();
    assert_eq!(imp.invariants.len(), 1);
    assert_eq!(imp.rejected.len(), 1);
    assert_eq!(
        imp.tests,
        vec![
            "ack_overwrite_regression",
            "durable_fanout_preserves_early_bound_ack",
        ]
    );
}

#[test]
fn ownership_flow_and_clusters_work_deterministically() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn);
    seed_code_graph(&conn, proj.id);

    let c1 = code::clusters(&conn, proj.id).unwrap();
    let c2 = code::clusters(&conn, proj.id).unwrap();
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0].id, "mod:src");
    assert_eq!(c1[0].id, c2[0].id);
    assert_eq!(c1[0].files, 2);
    assert_eq!(c1[0].internal_calls, 2);
    assert!(c1[0].hubs.contains(&"spawn_worker".to_string()));

    // Verify static ownership flow classifies borrows, clones, moves, allocations, releases.
    let tmp = std::env::temp_dir().join(format!("mc_flow_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/ingress.rs"),
        "fn f(buf: &Vec<u8>) {\n    let a = &buf;\n    let b = buf.clone();\n    tx.send(buf);\n    drop(buf);\n}\n",
    )
    .unwrap();
    let events = code::ownership_flow(&conn, proj.id, &tmp, "buf", Some("ingress.rs"), 20).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    let kinds: Vec<&str> = events.iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&"borrow"), "{events:?}");
    assert!(kinds.contains(&"clone"), "{events:?}");
    assert!(kinds.contains(&"move_or_retain"), "{events:?}");
    assert!(kinds.contains(&"release"), "{events:?}");
    assert!(events.iter().all(|e| e.static_hypothesis));
}
