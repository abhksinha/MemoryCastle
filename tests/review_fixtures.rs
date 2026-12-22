use memorycastle::code;
use memorycastle::db;
use memorycastle::project::Project;
use std::path::Path;

const REPRO_MULTILINE: &str = r#"use std::sync::Arc;
struct A;
struct B;
impl A {
    fn dispatch(&self) {
        first();
    }
}
impl B {
    fn dispatch(&self) {
        second();
    }
}
fn first() {}
fn second() {}
fn entry() {
        A.dispatch();
    }
fn main() {
    entry();
    B.dispatch();
    let bytes = vec![1u8,2];
    let shared = Arc::new(bytes.clone());
    let handle = shared.clone();
    let copied = bytes.clone();
    let mut out = Vec::new();
    out.extend_from_slice(&bytes);
    drop((handle, copied, out));
}
"#;

const REPRO_SINGLELINE: &str = r#"use std::sync::Arc;
struct A;
struct B;
impl A {
    fn dispatch(&self) { first(); }
}
impl B {
    fn dispatch(&self) { second(); }
}
fn first() {}
fn second() {}
fn entry() { A.dispatch(); }
fn main() {
    entry();
    B.dispatch();
}
"#;

use std::sync::atomic::{AtomicUsize, Ordering};

static REPRO_SEQ: AtomicUsize = AtomicUsize::new(0);

fn setup_repro(source: &str) -> (rusqlite::Connection, Project, std::path::PathBuf) {
    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('repro', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    let proj = Project { id: pid, name: "repro".into(), paths: vec![".".into()], group: None };
    let seq = REPRO_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("mc_repro_{}_{seq}_{}", std::process::id(), source.len()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("main.rs"), source).unwrap();
    index_single_file(&conn, pid, "main.rs", source);
    (conn, proj, tmp)
}

fn index_single_file(conn: &rusqlite::Connection, pid: i64, path: &str, text: &str) {
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, ?2, X'01', 'rust', 1)",
        rusqlite::params![pid, path],
    )
    .unwrap();
    let defs = code::definitions(path, text);
    let lines: Vec<&str> = text.lines().collect();
    let owners = code::owners(path, &lines, &defs);
    let mut names = std::collections::HashMap::new();
    for (d, owner) in defs.iter().zip(owners.iter()) {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![pid, d.path, d.name, d.kind, d.line, d.end, owner, d.anchor],
        )
        .unwrap();
        *names.entry(d.name.clone()).or_insert(0usize) += 1;
    }
    let calls = code::calls_in(path, text, &names);
    for (caller, callee, line, qual) in calls {
        conn.execute(
            "INSERT OR IGNORE INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![pid, path, caller, callee, line, qual],
        )
        .unwrap();
    }
}

fn assert_trace_and_direction(source: &str) {
    let (conn, proj, tmp) = setup_repro(source);

    // `trace entry first`: must reach first via A::dispatch, with NO `queue` edge.
    let fwd = code::trace_path(&conn, proj.id, "entry", "first", 6).unwrap();
    assert!(fwd.found, "expected entry -> first path");
    assert!(!fwd.has_async_boundary, "synchronous dispatch must not be async/queue: {fwd:?}");
    assert!(fwd.hops.iter().all(|h| h.edge_kind != "queue"), "unexpected queue edge: {fwd:?}");
    assert!(fwd.hops.iter().any(|h| h.to == "A::dispatch"), "expected A::dispatch in path: {fwd:?}");

    // `trace entry second`: must NOT report a false path through B::dispatch.
    let bad = code::trace_path(&conn, proj.id, "entry", "second", 6).unwrap();
    assert!(!bad.found, "false path entry -> second via B::dispatch: {bad:?}");

    // `transitive_calls_bounded` for entry: main is caller, A::dispatch is callee; no B::dispatch or second.
    let tr = code::transitive_calls_bounded(&conn, proj.id, &["entry".to_string()], 2, 16).unwrap();
    let main_hop = tr.hops.iter().find(|h| h.name == "main").expect("expected main caller hop");
    assert_eq!(main_hop.direction, "caller", "main must be marked as caller: {main_hop:?}");
    assert_eq!(main_hop.via, "entry");

    let a_hop = tr.hops.iter().find(|h| h.name == "A::dispatch").expect("expected A::dispatch callee hop");
    assert_eq!(a_hop.direction, "callee", "A::dispatch must be marked as callee: {a_hop:?}");
    assert_eq!(a_hop.via, "entry");

    assert!(!tr.hops.iter().any(|h| h.name == "B::dispatch" && h.via != "main"), "B::dispatch must not be reached via entry/A: {tr:?}");
    assert!(!tr.hops.iter().any(|h| h.name == "second"), "second must not appear from entry: {tr:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn abhigram_repro_multiline_trace_and_direction() {
    assert_trace_and_direction(REPRO_MULTILINE);
}

#[test]
fn abhigram_repro_singleline_trace_and_direction() {
    assert_trace_and_direction(REPRO_SINGLELINE);
}

#[test]
fn abhigram_repro_ownership_flow_distinguishes_vec_arc_and_extend() {
    let (conn, proj, tmp) = setup_repro(REPRO_MULTILINE);
    let root: &Path = &tmp;

    let bytes_events = code::ownership_flow(&conn, proj.id, root, "bytes", None, 20).unwrap();
    let bytes_kinds: Vec<&str> = bytes_events.iter().map(|e| e.kind).collect();
    assert!(bytes_kinds.contains(&"deep_copy"), "expected deep_copy for Vec clone: {bytes_events:?}");
    assert!(bytes_kinds.contains(&"borrow"), "expected borrow on extend_from_slice(&bytes): {bytes_events:?}");
    assert!(bytes_kinds.contains(&"copy_into_dest"), "expected copy_into_dest on extend_from_slice: {bytes_events:?}");

    let shared_events = code::ownership_flow(&conn, proj.id, root, "shared", None, 20).unwrap();
    let shared_kinds: Vec<&str> = shared_events.iter().map(|e| e.kind).collect();
    assert!(shared_kinds.contains(&"shared_clone"), "expected shared_clone for Arc clone: {shared_events:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn receiver_param_types_resolve_for_value_ref_arc_and_ref_arc() {
    for param_ty in ["A", "&A", "Arc<A>", "&Arc<A>"] {
        let src = format!(
            r#"use std::sync::Arc;
struct A;
struct B;
impl A {{
    fn dispatch(&self) {{
        first();
    }}
}}
impl B {{
    fn dispatch(&self) {{
        second();
    }}
}}
fn first() {{}}
fn second() {{}}
fn call_via_param(receiver: {param_ty}) {{
    receiver.dispatch();
}}
"#
        );
        let (conn, proj, tmp) = setup_repro(&src);
        let fwd = code::trace_path(&conn, proj.id, "call_via_param", "first", 6).unwrap();
        assert!(fwd.found, "param `{param_ty}` must reach first via A::dispatch: {fwd:?}");
        assert!(fwd.hops.iter().any(|h| h.to == "A::dispatch"), "param `{param_ty}` expected A::dispatch: {fwd:?}");
        assert!(!fwd.has_async_boundary, "param `{param_ty}` must not be marked async/queue: {fwd:?}");

        let bad = code::trace_path(&conn, proj.id, "call_via_param", "second", 6).unwrap();
        assert!(!bad.found, "param `{param_ty}` must NOT reach second via B::dispatch: {bad:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[test]
fn unresolved_receiver_reports_call_site_gap_hint() {
    let src = r#"struct A;
struct B;
impl A {
    fn dispatch(&self) {
        first();
    }
}
impl B {
    fn dispatch(&self) {
        second();
    }
}
fn first() {}
fn second() {}
fn call_unknown(unknown: Unknown) {
    unknown.dispatch();
}
"#;
    let (conn, proj, tmp) = setup_repro(src);
    let res = code::trace_path(&conn, proj.id, "call_unknown", "first", 6).unwrap();
    assert!(!res.found);
    assert!(res.gap_hint.contains("unresolved receiver"), "expected unresolved receiver gap hint: {res:?}");
    assert!(res.gap_hint.contains("main.rs:"), "expected call site in gap hint: {res:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn frontmatter_symbols_are_indexed_for_qualified_links() {
    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('fm', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    let proj = Project { id: pid, name: "fm".into(), paths: vec![".".into()], group: None };
    let note = "\
---
id: ack-fm
status: verified
scope: messaging.delivery
symbols: [MsgLedger::ensure_registered, run_post_commit_fanout_worker]
invariant: Preserve early ACK state.
tests: [durable_fanout_preserves_early_bound_ack]
---
# Early ACK
Author: test | Date: 2026-12-19

## Decision
Reuse the existing delivery record after commit.
";
    memorycastle::store::save_note(&mut conn, &proj, "memorycastle/journal/ack.md", note, &memorycastle::store::SaveOptions { source: "test", force: true }).unwrap();
    let notes = memorycastle::graph::notes_for(&conn, pid, memorycastle::graph::Kind::Symbol, "MsgLedger::ensure_registered").unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].path, "memorycastle/journal/ack.md");
}
