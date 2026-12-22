use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery::{
    self, Bm25fParams, CodeEvalCase, CorpusStats,
};
use memorycastle::embed;
use rusqlite::params;
use std::collections::HashSet;

#[test]
fn morph_stem_converges_derivations_and_preserves_standards() {
    assert_eq!(discovery::morph_stem("compression"), discovery::morph_stem("compress"));
    assert_eq!(discovery::morph_stem("serialization"), discovery::morph_stem("serialize"));
    assert_eq!(discovery::morph_stem("allocation"), discovery::morph_stem("allocate"));
    assert_eq!(discovery::morph_stem("verification"), discovery::morph_stem("verify"));
    assert_eq!(discovery::morph_stem("encapsulation"), discovery::morph_stem("encapsulate"));
    assert_eq!(discovery::morph_stem("routes"), discovery::morph_stem("route"));
    assert_eq!(discovery::morph_stem("routing"), discovery::morph_stem("route"));
    assert_eq!(discovery::morph_stem("allocations"), discovery::morph_stem("allocation"));

    // Preserve standards, mixed alphanumeric tokens, and short double-consonant words.
    assert_eq!(discovery::morph_stem("fips203"), "fips203");
    assert_eq!(discovery::morph_stem("sha256"), "sha256");
    assert_eq!(discovery::morph_stem("p2p"), "p2p");
    assert_eq!(discovery::morph_stem("pass"), "pass");
    assert_eq!(discovery::morph_stem("class"), "class");
    assert_eq!(discovery::morph_stem("loss"), "loss");
}

#[test]
fn term_stats_exact_rsj_idf_auto_stopwords_and_bm25f() {
    let tmp = std::env::temp_dir().join(format!("mc_1023_bm25f_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/engine")).unwrap();

    let mut src = String::new();
    for i in 0..60 {
        src.push_str(&format!(
            "pub fn common_helper_{i}(widget: usize) -> usize {{ widget + {i} }}\n"
        ));
    }
    src.push_str("pub fn rare_deflate_block(widget: usize) -> usize { widget }\n");
    src.push_str("pub fn bloated_entry(widget: usize) -> usize { /* rare deflate block repeated noise noise noise noise noise noise noise noise noise noise noise */ widget }\n");
    std::fs::write(tmp.join("src/engine/ops.rs"), src).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('StatsDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let stats = discovery::load_corpus_stats(&conn, pid).unwrap().unwrap();
    assert_eq!(stats.total_defs, 62);
    assert!(stats.is_auto_stopword("widget"), "widget appears in all 62 defs");
    assert!(stats.is_auto_stopword("common"), "common appears in 60/62 defs");
    assert!(!stats.is_auto_stopword("deflate"), "deflate is rare");
    assert!(
        stats.rsj_idf("deflate") > stats.rsj_idf("widget") * 5.0,
        "rare idf={} vs common idf={}",
        stats.rsj_idf("deflate"),
        stats.rsj_idf("widget")
    );

    // Name match in concise def strictly beats body mention in bloated def.
    let q = vec![
        (discovery::morph_stem("deflate"), stats.rsj_idf("deflate")),
        (discovery::morph_stem("block"), stats.rsj_idf("block")),
    ];
    let p = Bm25fParams::default();
    let (s_name, cov_n, tot_n) = discovery::score_bm25f(
        &q,
        "rare deflate block",
        "src/engine/ops.rs",
        "engine ops pub fn rare deflate block widget usize",
        &stats,
        p,
    );
    let (s_body, _, _) = discovery::score_bm25f(
        &q,
        "bloated entry",
        "src/engine/ops.rs",
        "engine ops pub fn bloated entry widget rare deflate block noise noise noise noise noise noise noise noise noise noise",
        &stats,
        p,
    );
    assert!((cov_n - tot_n).abs() < 1e-9);
    assert!(s_name > s_body, "expected name match {s_name:.3} > body match {s_body:.3}");

    // Pseudo-relevance extraction skips auto-stopwords and already-present stems.
    let mut already = HashSet::new();
    already.insert(discovery::morph_stem("deflate"));
    let prf = discovery::pseudo_relevance_terms(
        &[("rare deflate block".into(), "widget common compressor".into())],
        &already,
        &stats,
        3,
    );
    assert!(!prf.contains(&discovery::morph_stem("widget")));
    assert!(!prf.contains(&discovery::morph_stem("common")));
    assert!(!prf.contains(&discovery::morph_stem("deflate")));
    assert!(!prf.is_empty());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn rrf_fuse_and_code_vectors_cosine_ranking() {
    let c1: &[(i64, f64)] = &[(10, 9.0), (20, 8.0), (30, 7.0)];
    let c2: &[(i64, f64)] = &[(20, 0.99), (40, 0.95), (10, 0.90)];
    let fused = discovery::rrf_fuse(&[(c1, 1.0), (c2, 1.0), (c1, 0.0)], 60.0);

    // 20 is rank (2, 1), 10 is rank (1, 3), 30 is rank (3, -), 40 is rank (-, 2)
    let expected_20 = 1.0 / 62.0 + 1.0 / 61.0;
    let expected_10 = 1.0 / 61.0 + 1.0 / 63.0;
    assert!((fused[&20] - expected_20).abs() < 1e-12);
    assert!((fused[&10] - expected_10).abs() < 1e-12);
    assert!(fused[&20] > fused[&10], "balanced top-2 beats (1, 3)");
    assert!(fused[&10] > fused[&40], "present in both beats single-channel");

    // Verify schema v37 code_vectors table + cosine scoring.
    let tmp = std::env::temp_dir().join(format!("mc_1023_vec_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("lib.rs"), "pub fn alpha() {}\npub fn beta() {}\n").unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('VecDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let space = embed::ensure_space(&conn, &embed::SpaceDef::gemma2_default()).unwrap();
    let defs: Vec<(i64, String)> = conn
        .prepare("SELECT id, name FROM code_defs WHERE project_id = ?1 ORDER BY name")
        .unwrap()
        .query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let alpha_id = defs.iter().find(|(_, n)| n == "alpha").unwrap().0;
    let beta_id = defs.iter().find(|(_, n)| n == "beta").unwrap().0;

    let mut va = vec![0.0f32; space.def.dims];
    let mut vb = vec![0.0f32; space.def.dims];
    va[0] = 1.0;
    vb[1] = 1.0;
    let mut ba = Vec::new();
    let mut bb = Vec::new();
    embed::encode_f16(&va, &mut ba);
    embed::encode_f16(&vb, &mut bb);
    conn.execute(
        "INSERT INTO code_vectors(def_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
        params![alpha_id, space.id, pid, ba],
    ).unwrap();
    conn.execute(
        "INSERT INTO code_vectors(def_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
        params![beta_id, space.id, pid, bb],
    ).unwrap();

    let qv = {
        let mut v = vec![0.0f32; space.def.dims];
        v[1] = 0.99;
        v[0] = 0.01;
        v
    };
    let ranked = discovery::code_vector_scores(&conn, pid, space.id, &qv, None).unwrap();
    assert_eq!(ranked[0].0, beta_id);
    assert_eq!(ranked[1].0, alpha_id);
    assert!(ranked[0].1 > ranked[1].1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn infer_repo_roles_and_code_eval_harness() {
    let tmp = std::env::temp_dir().join(format!("mc_1023_roles_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/core/src")).unwrap();
    std::fs::create_dir_all(tmp.join("crates/mybench/src")).unwrap();
    std::fs::create_dir_all(tmp.join("web/src")).unwrap();

    std::fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = [
    "crates/core",
    "crates/mybench",
]

[[example]]
name = "demo_runner"
path = "tools/demo_runner.rs"
"#,
    ).unwrap();
    std::fs::write(
        tmp.join("package.json"),
        r#"{"workspaces": ["web", "packages/*"]}"#,
    ).unwrap();
    std::fs::write(
        tmp.join("crates/core/src/lib.rs"),
        "pub fn compute_checksum(data: &[u8]) -> u32 { data.len() as u32 }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("crates/mybench/src/lib.rs"),
        "pub fn compute_checksum(data: &[u8]) -> u32 { 0 }\n",
    ).unwrap();

    let roles = discovery::infer_repo_roles(&tmp);
    assert!(roles.module_prefixes.iter().any(|m| m == "crates/core"), "{roles:?}");
    assert!(roles.module_prefixes.iter().any(|m| m == "web"), "{roles:?}");
    assert!(roles.harness_prefixes.iter().any(|h| h == "crates/mybench/"), "{roles:?}");
    assert!(roles.harness_prefixes.iter().any(|h| h == "tools/demo_runner.rs"), "{roles:?}");

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('EvalDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let cases = vec![
        CodeEvalCase {
            query: "compute_checksum".into(),
            target: "compute_checksum".into(),
            alternatives: vec![],
            file: "".into(),
            category: "symbol".into(),
        },
        CodeEvalCase {
            query: "Where is the checksum computed?".into(),
            target: "compute_checksum".into(),
            alternatives: vec![],
            file: "crates/core/src/lib.rs".into(),
            category: "technical".into(),
        },
        CodeEvalCase {
            query: "Where is the quantum blockchain wallet initialized?".into(),
            target: "".into(),
            alternatives: vec![],
            file: "".into(),
            category: "abstain".into(),
        },
    ];
    let report = discovery::eval_code_discovery(&conn, pid, Some(&tmp), &cases).unwrap();
    assert_eq!(report.total, 3);
    assert!((report.hit_at_1 - 1.0).abs() < 1e-9, "{report:?}");
    assert!((report.recall_at_8 - 1.0).abs() < 1e-9, "{report:?}");
    assert!((report.mrr - 1.0).abs() < 1e-9, "{report:?}");
    assert!((report.abstention_accuracy.unwrap() - 1.0).abs() < 1e-9, "{report:?}");

    // Also verify empty CorpusStats never panics or yields NaN.
    let empty = CorpusStats::empty();
    assert!(empty.rsj_idf("anything").is_finite());
    assert!(!empty.is_auto_stopword("anything"));

    let _ = std::fs::remove_dir_all(&tmp);
}
