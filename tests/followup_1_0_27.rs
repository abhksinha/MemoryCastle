use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery;
use memorycastle::embed::{self, HashEmbedder};

#[test]
fn zscore_map_standardizes_compressed_cosine_distributions() {
    // Tight EmbeddingGemma-style range `[0.70, 0.86]`
    let scores = vec![
        (1, 0.70),
        (2, 0.71),
        (3, 0.71),
        (4, 0.72),
        (5, 0.72),
        (6, 0.73),
        (7, 0.86),
    ];
    let z = discovery::zscore_map(&scores);
    assert!(z[&7] > 2.2, "outlier should exceed z=2.2, got {}", z[&7]);
    assert!(z[&1] < 0.0, "below-mean score should be negative, got {}", z[&1]);

    // Degenerate / tiny inputs return empty map safely
    assert!(discovery::zscore_map(&[]).is_empty());
    assert!(discovery::zscore_map(&[(1, 0.8)]).is_empty());
    assert!(discovery::zscore_map(&[(1, 0.75), (2, 0.75)]).is_empty());
}

#[test]
fn embed_code_defs_prioritizes_tests_ahead_of_types_and_skips_variants() {
    let tmp = std::env::temp_dir().join(format!("mc_1027_order_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/lib.rs"),
        r#"
pub enum Mode {
    Fast,
    Slow,
    Exact,
}
pub fn prod_fn() -> u32 { 1 }
#[test]
fn checks_mode_behavior() {
    assert_eq!(prod_fn(), 1);
}
"#,
    )
    .unwrap();

    let conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('OrderDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    let mut conn = conn;
    code::index(&mut conn, pid, &tmp).unwrap();

    let sdef = HashEmbedder::space_def(64);
    let space = embed::ensure_space(&conn, &sdef).unwrap();
    let mut emb = HashEmbedder { dims: 64 };

    // Request limit=2: must embed BOTH prod_fn AND checks_mode_behavior (skipping Mode variants).
    let n = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, Some(2)).unwrap();
    assert_eq!(n, 2);

    let mut names: Vec<String> = Vec::new();
    let mut stmt = conn
        .prepare("SELECT d.name FROM code_vectors v JOIN code_defs d ON d.id = v.def_id ORDER BY d.name")
        .unwrap();
    for r in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
        names.push(r.unwrap());
    }
    assert_eq!(names, vec!["checks_mode_behavior", "prod_fn"]);

    let _ = std::fs::remove_dir_all(&tmp);
}
