use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery::{self, CodeEvalCase};
use memorycastle::graph;
use rusqlite::params;

#[test]
fn p0_trace_resolves_unique_same_file_dot_receiver_and_rejects_ambiguous_owners() {
    let tmp = std::env::temp_dir().join(format!("mc_1024_trace_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    std::fs::write(
        tmp.join("src/supervisor.rs"),
        "\
impl Row {
    pub fn route_push(&self) -> bool { true }
}

pub fn run_worker(outcome: Outcome) {
    let item = outcome.row;
    let _ = item.route_push();
}

impl Alpha {
    pub fn dispatch(&self) {}
}

impl Beta {
    pub fn dispatch(&self) {}
}

pub fn call_ambig(obj: Unknown) {
    obj.dispatch();
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('TraceDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Unique same-file dot receiver (`item.route_push`) resolves cleanly.
    let ok = code::trace_path_at(&conn, pid, Some(&tmp), "run_worker", "route_push", 4).unwrap();
    assert!(ok.found, "expected path to unique same-file route_push, got {ok:?}");
    assert_eq!(ok.hops.len(), 1);
    assert!(ok.hops[0].to.ends_with("route_push"), "{ok:?}");

    // Ambiguous two-owner dot receiver (`obj.dispatch`) stays strictly unresolved,
    // AND formats as `obj.dispatch` (never `.objdispatch`).
    let amb = code::trace_path_at(&conn, pid, Some(&tmp), "call_ambig", "Alpha::dispatch", 4).unwrap();
    assert!(!amb.found, "ambiguous method must stay unresolved, got {amb:?}");
    assert!(amb.gap_hint.contains("obj.dispatch"), "expected dot-formatted expr in {}", amb.gap_hint);
    assert!(!amb.gap_hint.contains(".objdispatch"), "broken dot concat in {}", amb.gap_hint);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_negated_action_ipv4_preservation_and_ambiguous_bare_symbol() {
    let tmp = std::env::temp_dir().join(format!("mc_1024_rank_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    std::fs::write(
        tmp.join("src/editor.rs"),
        "\
/// Preview a document without writing a PDF.
pub fn run_session_preview(src: &str) {}

/// Write PDF bytes to disk.
pub fn write_pdf(path: &str) {}

#[test]
fn ipv4_proves_after_the_ipv6_head_start() {
    assert!(true);
}

#[test]
fn silent_direct_break_falls_back_on_stale_receipts() {
    assert!(true);
}

impl Index {
    pub fn build(&self) {}
}

pub fn build(path: &str) {}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('RankDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Negated behavior (`without writing a PDF`) excludes `write_pdf`.
    let r_prev = code::explore(&conn, pid, "How can the editor preview a document without writing a PDF?", 4).unwrap();
    assert_eq!(r_prev.nodes[0].name, "run_session_preview", "{r_prev:?}");

    // IPv4 / IPv6 are preserved cleanly (never split to `pv4`/`pv6`).
    let r_ip = code::explore_with_options(&conn, pid, "Which test covers falling back to IPv4 if IPv6 stays silent?", 4, true).unwrap();
    assert_eq!(r_ip.nodes[0].name, "ipv4_proves_after_the_ipv6_head_start", "{r_ip:?}");
    let matched = r_ip.explain.unwrap().matched_concepts;
    assert!(matched.iter().any(|m| m == "ipv4") && matched.iter().any(|m| m == "ipv6"), "{matched:?}");

    // Bare ambiguous exact symbol `build` populates qualified alternatives.
    let r_amb = code::explore_with_options(&conn, pid, "build", 4, true).unwrap();
    assert!(r_amb.alternatives.len() >= 2, "{r_amb:?}");
    assert!(r_amb.alternatives.iter().any(|a| a.contains("Index::build")), "{r_amb:?}");
    assert!(r_amb.explain.unwrap().stop_reason.contains("exact_symbol_ambiguous"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p2_eval_unmeasured_abstention_details_and_missing_note_files() {
    let tmp = std::env::temp_dir().join(format!("mc_1024_eval_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(tmp.join("src/lib.rs"), "pub fn parse_tokens(s: &str) -> usize { s.len() }\n").unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('EvalDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // Zero absence cases -> abstention_accuracy must be None (unmeasured), not 1.0!
    let cases = vec![CodeEvalCase {
        query: "parse_tokens".into(),
        target: "parse_tokens".into(),
        alternatives: vec![],
        file: "src/lib.rs".into(),
        category: "symbol".into(),
    }];
    let agg = discovery::eval_code_discovery(&conn, pid, Some(&tmp), &cases).unwrap();
    assert_eq!(agg.abstention_accuracy, None, "0 abstain cases must report None");
    assert!(agg.details.is_empty(), "aggregate mode omits details by default");

    let det = discovery::eval_code_discovery_detailed(&conn, pid, Some(&tmp), &cases, true).unwrap();
    assert_eq!(det.abstention_accuracy, None);
    assert_eq!(det.details.len(), 1);
    assert_eq!(det.details[0].target_rank, Some(1));
    assert_eq!(det.details[0].reason.as_deref(), Some("hit_at_1"));

    // Missing note files detection for historical leads outside indexed subset.
    conn.execute(
        "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at, note_slug, status)
         VALUES (?1, 'memorycastle/journal/wasm.md', 'WASM compiler', 'Details', 'h1', 'user', 1, 'wasm', 'active')",
        [pid],
    ).unwrap();
    let nid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO links(project_id, note_id, kind, target) VALUES (?1, ?2, ?3, 'crates/wasm/src/lib.rs')",
        params![pid, nid, graph::Kind::File as i64],
    ).unwrap();
    conn.execute(
        "INSERT INTO links(project_id, note_id, kind, target) VALUES (?1, ?2, ?3, 'src/lib.rs')",
        params![pid, nid, graph::Kind::File as i64],
    ).unwrap();
    let missing = discovery::missing_note_files(&conn, pid, nid);
    assert_eq!(missing, vec!["crates/wasm/src/lib.rs"]);

    let _ = std::fs::remove_dir_all(&tmp);
}
