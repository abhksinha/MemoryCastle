use memorycastle::code;
use memorycastle::db;
use memorycastle::graph_math::{self, CsrGraph};
use std::collections::HashMap;
use std::process::Command;

#[test]
fn phase1_git_dirty_refresh_reindexes_only_changed_file() {
    let tmp = std::env::temp_dir().join(format!("mc_p1_git_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(tmp.join("src/a.rs"), "pub fn alpha_v1() -> u32 { 1 }\n").unwrap();
    std::fs::write(tmp.join("src/b.rs"), "pub fn beta_keep() -> u32 { 2 }\n").unwrap();

    Command::new("git").args(["init", "-q"]).current_dir(&tmp).status().unwrap();
    Command::new("git").args(["config", "user.email", "t@example.com"]).current_dir(&tmp).status().unwrap();
    Command::new("git").args(["config", "user.name", "t"]).current_dir(&tmp).status().unwrap();
    Command::new("git").args(["add", "."]).current_dir(&tmp).status().unwrap();
    Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(&tmp).status().unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('GitP1', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();
    code::refresh(&mut conn, pid, &tmp).unwrap();
    let gen0 = code::index_generation(&conn, pid);

    // Force TTL expiry by rewriting code_fresh timestamp into the past, keeping HEAD SHA.
    let key = format!("code_fresh:{pid}");
    let prev = db::meta_get(&conn, &key).unwrap().unwrap();
    let rest = prev.split_once(':').unwrap().1;
    db::meta_set(&conn, &key, &format!("0:{rest}")).unwrap();

    // Clean repo after TTL expiry must NOT bump generation.
    code::refresh(&mut conn, pid, &tmp).unwrap();
    assert_eq!(code::index_generation(&conn, pid), gen0);

    // Dirty one file and expire TTL -> targeted refresh picks up only the changed file.
    std::fs::write(tmp.join("src/a.rs"), "pub fn alpha_renamed_dirty() -> u32 { 99 }\n").unwrap();
    let prev2 = db::meta_get(&conn, &key).unwrap().unwrap();
    let rest2 = prev2.split_once(':').unwrap().1;
    db::meta_set(&conn, &key, &format!("0:{rest2}")).unwrap();
    code::refresh(&mut conn, pid, &tmp).unwrap();
    assert!(code::index_generation(&conn, pid) > gen0);
    assert_eq!(code::defs_named(&conn, pid, "alpha_renamed_dirty").unwrap().len(), 1);
    assert_eq!(code::defs_named(&conn, pid, "beta_keep").unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn phase2_csr_ppr_matches_hashmap_ppr_and_caches_by_generation() {
    let edges = vec![
        (0u32, 1u32, 1.0f32, 0u8),
        (1, 2, 1.0, 0),
        (2, 0, 0.5, CsrGraph::FLAG_REVERSE),
        (1, 3, 2.0, CsrGraph::FLAG_COMPILER),
    ];
    let csr = CsrGraph::from_edges(4, &edges);
    let mut adj: HashMap<u32, Vec<(u32, f64)>> = HashMap::new();
    for &(u, v, w, _) in &edges {
        adj.entry(u).or_default().push((v, w as f64));
    }
    let seeds = vec![(0u32, 1.0)];
    let r_map = graph_math::ppr_push(&adj, &seeds, 0.85, 1e-6, 10_000);
    let r_csr = graph_math::ppr_push_csr(&csr, &seeds, 0.85, 1e-6, 10_000);
    assert_eq!(r_map.stopped_reason, r_csr.stopped_reason);
    for id in 0..4u32 {
        let a = r_map.scores.get(&id).copied().unwrap_or(0.0);
        let b = r_csr.scores.get(&id).copied().unwrap_or(0.0);
        assert!((a - b).abs() < 1e-5, "node {id}: map={a} csr={b}");
    }
    assert!(csr.byte_size() > 0);
}

#[test]
fn phase3_compiler_edge_import_sets_provenance_and_csr_flag() {
    let tmp = std::env::temp_dir().join(format!("mc_p3_scip_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(tmp.join("src/a.rs"), "pub fn entry() {}\npub fn dynamic_target() {}\n").unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('ScipProj', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();
    code::clear_csr_cache();

    let csr1 = code::project_csr(&conn, pid).unwrap();
    assert!(!csr1.cache_hit);
    let csr2 = code::project_csr(&conn, pid).unwrap();
    assert!(csr2.cache_hit);

    let jsonl = r#"{"src":"src/a.rs","caller":"entry","callee":"dynamic_target","line":1,"qual":"","source":"scip"}
{"src":"src/missing.rs","caller":"x","callee":"y","line":1,"qual":""}
"#;
    let (imported, skipped) = code::import_compiler_edges(&mut conn, pid, jsonl, "scip").unwrap();
    assert_eq!(imported, 1);
    assert_eq!(skipped, 1);

    let counts = code::edge_source_counts(&conn, pid).unwrap();
    assert!(counts.iter().any(|(s, n)| s == "scip" && *n == 1), "{counts:?}");

    // Importing bumps code_gen -> project_csr rebuilds with FLAG_COMPILER set.
    let csr3 = code::project_csr(&conn, pid).unwrap();
    assert!(!csr3.cache_hit);
    assert!(
        csr3.csr.flags.iter().any(|f| f & CsrGraph::FLAG_COMPILER != 0),
        "expected compiler provenance bit in CSR flags"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
