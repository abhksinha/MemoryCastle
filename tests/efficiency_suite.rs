use memorycastle::code;
use memorycastle::db;
use memorycastle::graph;
use memorycastle::project::Project;
use memorycastle::store::{self, SaveOptions};
use std::time::Instant;

fn test_project(conn: &rusqlite::Connection, name: &str) -> Project {
    conn.execute(
        "INSERT INTO projects(name, paths, added_at) VALUES (?1, '[]', 1)",
        [name],
    )
    .unwrap();
    let id = conn.last_insert_rowid();
    Project { id, name: name.into(), paths: vec![".".into()], group: None }
}

#[test]
fn brief_candidates_ranks_multi_concept_ack_fanout_note_first() {
    let mut conn = db::open_memory().unwrap();
    let proj = test_project(&conn, "eff-brief");
    let opts = SaveOptions { source: "test", force: true };

    let ack_note = "\
---
id: early-delivery-acks
status: verified
scope: messaging.delivery
symbols: [MsgLedger::ensure_registered, run_post_commit_fanout_worker]
invariant: Preserve authenticated delivery ACKs through commit; do not drop records during fanout.
tests: [durable_fanout_preserves_early_bound_ack]
---
# Early delivery ACKs
Author: test | Date: 2026-12-18

## Decision
Reuse the existing delivery record in `run_post_commit_fanout_worker` so DCP fanout copies never overwrite an early ACK.
";
    let web_note = "\
---
id: chat-workload
status: accepted
scope: bench
---
# Chat workload pacing
Author: test | Date: 2026-12-19

## Decision
Use seeded fanout pacing in synthetic trials.
";
    store::save_note(&mut conn, &proj, "memorycastle/journal/2026-12-18-early-delivery-acks.md", ack_note, &opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/2026-12-19-chat-workload.md", web_note, &opts).unwrap();

    let cands = store::brief_candidates(&conn, proj.id, "Reduce DCP fanout copies without losing acknowledgments", 5).unwrap();
    assert!(!cands.is_empty());
    assert_eq!(cands[0].meta.slug, "early-delivery-acks", "expected multi-concept ACK+fanout note first: {cands:?}");
}

#[test]
fn incremental_code_index_matches_clean_rebuild_after_edit_and_delete() {
    let tmp = std::env::temp_dir().join(format!("mc_incr_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::process::Command::new("git").args(["init", "-q"]).current_dir(&tmp).status().unwrap();

    std::fs::write(tmp.join("src/a.rs"), "pub fn entry() {\n    helper_one();\n}\n").unwrap();
    std::fs::write(tmp.join("src/b.rs"), "pub fn helper_one() {\n    println!(\"1\");\n}\npub fn helper_two() {\n    println!(\"2\");\n}\n").unwrap();
    std::process::Command::new("git").args(["add", "."]).current_dir(&tmp).status().unwrap();

    let mut incr_conn = db::open_memory().unwrap();
    let incr_proj = test_project(&incr_conn, "incr");
    code::index(&mut incr_conn, incr_proj.id, &tmp).unwrap();

    // Edit src/a.rs to call helper_two instead of helper_one (add a newline so
    // the change is detected even within the same filesystem mtime second).
    std::fs::write(tmp.join("src/a.rs"), "pub fn entry() {\n    // updated\n    helper_two();\n}\n").unwrap();
    code::index(&mut incr_conn, incr_proj.id, &tmp).unwrap();

    // Clean rebuild from the exact same checkout state.
    let mut clean_conn = db::open_memory().unwrap();
    let clean_proj = test_project(&clean_conn, "clean");
    code::index(&mut clean_conn, clean_proj.id, &tmp).unwrap();

    let _ = std::fs::remove_dir_all(&tmp);

    let i_old = code::trace_path(&incr_conn, incr_proj.id, "entry", "helper_one", 4).unwrap();
    let c_old = code::trace_path(&clean_conn, clean_proj.id, "entry", "helper_one", 4).unwrap();
    assert_eq!(i_old.found, c_old.found);
    assert!(!i_old.found, "old edge helper_one must be invalidated after edit");

    let i_new = code::trace_path(&incr_conn, incr_proj.id, "entry", "helper_two", 4).unwrap();
    let c_new = code::trace_path(&clean_conn, clean_proj.id, "entry", "helper_two", 4).unwrap();
    assert_eq!(i_new.found, c_new.found);
    assert!(i_new.found, "new edge helper_two must be indexed after edit");
}

#[test]
fn graph_build_options_controls_mentions_and_calls_edges() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn, "gopt");
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/x.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner) VALUES (?1, 'src/x.rs', 'alpha', 'fn', 1, 5, '')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner) VALUES (?1, 'src/x.rs', 'beta', 'fn', 7, 10, '')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_mentions(project_id, src, name, n) VALUES (?1, 'src/x.rs', 'beta', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/x.rs', 'alpha', 'beta', 2, '')", [proj.id]).unwrap();

    let g_default = graph::build(&conn, proj.id, None).unwrap();
    assert!(g_default.edges.iter().any(|e| e.kind == "mentions"));
    assert!(!g_default.edges.iter().any(|e| e.kind == "calls"));

    let g_noment_calls = graph::build_with_options(&conn, proj.id, None, false, true).unwrap();
    assert!(!g_noment_calls.edges.iter().any(|e| e.kind == "mentions"));
    assert!(g_noment_calls.edges.iter().any(|e| e.kind == "calls"));
}

#[test]
fn graph_calls_rejects_wrong_owner_and_cross_language_fields() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn, "parity");
    // Files: Rust server + unrelated Rust crate + Kotlin file with a field named `pending`.
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/l3_supervisor.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/models.rs', X'02', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/ams-lite/src/chrono_index.rs', X'03', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'apps/android/CallActionRunner.kt', X'04', 'kotlin', 1)", [proj.id]).unwrap();

    // Definitions
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'fn', 1120, 1290, '', 'fn run_post_commit_fanout_worker(ledger: Arc<MsgLedger>)')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/server/src/models.rs', 'ensure_registered', 'fn', 400, 440, 'MsgLedger', 'fn ensure_registered(&self)')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/ams-lite/src/chrono_index.rs', 'with_capacity', 'fn', 30, 50, 'ChronoIndex', 'fn with_capacity(n: usize)')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'apps/android/CallActionRunner.kt', 'pending', 'field', 11, 11, 'CallActionRunner', 'val pending: Int')", [proj.id]).unwrap();

    // Calls from run_post_commit_fanout_worker
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'ensure_registered', 1168, '.ledger')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'with_capacity', 1160, 'FanoutCompletions::')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'pending', 1278, 'future::')", [proj.id]).unwrap();

    let g = graph::build_with_options(&conn, proj.id, None, false, true).unwrap();
    let call_targets: Vec<&str> = g.edges.iter()
        .filter(|e| e.kind == "calls" && g.nodes[e.src as usize].key == "run_post_commit_fanout_worker")
        .map(|e| g.nodes[e.dst as usize].loc.as_str())
        .collect();

    assert!(call_targets.iter().any(|l| l.starts_with("crates/server/src/models.rs:400")), "expected models.rs ensure_registered: {call_targets:?}");
    assert!(!call_targets.iter().any(|l| l.contains("chrono_index.rs")), "must NOT target ChronoIndex::with_capacity: {call_targets:?}");
    assert!(!call_targets.iter().any(|l| l.contains("CallActionRunner.kt")), "must NOT target Kotlin field pending: {call_targets:?}");
}

#[test]
fn multiline_sig_resolves_sharded_router_not_call_control_router() {
    let tmp = std::env::temp_dir().join(format!("mc_sharded_router_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/server/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/call-control/src")).unwrap();
    std::fs::write(
        tmp.join("crates/server/src/l3_supervisor.rs"),
        "async fn run_post_commit_fanout_worker(\n    shard_id: usize,\n    router: Arc<ShardedRouter>,\n) {\n    router.send_to(&id, ev);\n}\n",
    )
    .unwrap();

    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn, "sharded");
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/l3_supervisor.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/server/src/raw_engine.rs', X'02', 'rust', 1)", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'crates/call-control/src/router.rs', X'03', 'rust', 1)", [proj.id]).unwrap();

    // Multi-line anchor stops at `(`, just like real AbhiGram indexing!
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'fn', 1, 6, '', 'async fn run_post_commit_fanout_worker(')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/server/src/raw_engine.rs', 'send_to', 'fn', 1216, 1240, 'ShardedRouter', 'pub fn send_to(&self, user_id: &UserId, event: OutboundEvent)')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner, anchor) VALUES (?1, 'crates/call-control/src/router.rs', 'send_to', 'fn', 174, 190, 'Router', 'pub fn send_to(&self, a: u32, b: u32, c: u32)')", [proj.id]).unwrap();
    conn.execute("INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'crates/server/src/l3_supervisor.rs', 'run_post_commit_fanout_worker', 'send_to', 5, '.router')", [proj.id]).unwrap();

    let tr = code::trace_path_at(&conn, proj.id, Some(&tmp), "run_post_commit_fanout_worker", "send_to", 4).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(tr.found, "expected ShardedRouter::send_to path: {tr:?}");
    assert_eq!(tr.hops[0].to, "ShardedRouter::send_to", "must NOT resolve to call-control Router: {tr:?}");
}

#[test]
fn warm_engine_trace_p95_is_under_10ms() {
    let conn = db::open_memory().unwrap();
    let proj = test_project(&conn, "lat");
    conn.execute("INSERT INTO code_files(project_id, path, hash, lang, mtime) VALUES (?1, 'src/x.rs', X'01', 'rust', 1)", [proj.id]).unwrap();
    for i in 0..50 {
        conn.execute(
            "INSERT INTO code_defs(project_id, path, name, kind, line, end_line, owner) VALUES (?1, 'src/x.rs', ?2, 'fn', ?3, ?4, '')",
            rusqlite::params![proj.id, format!("fn_{i}"), i * 10 + 1, i * 10 + 5],
        )
        .unwrap();
        if i > 0 {
            conn.execute(
                "INSERT INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, 'src/x.rs', ?2, ?3, ?4, '')",
                rusqlite::params![proj.id, format!("fn_{}", i - 1), format!("fn_{i}"), (i - 1) * 10 + 2],
            )
            .unwrap();
        }
    }
    let mut times_ms = Vec::with_capacity(100);
    for _ in 0..100 {
        let t0 = Instant::now();
        let res = code::trace_path(&conn, proj.id, "fn_0", "fn_3", 6).unwrap();
        assert!(res.found);
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p95 = times_ms[94];
    assert!(p95 < 10.0, "expected warm engine p95 < 10ms, got {p95:.3}ms");
}
