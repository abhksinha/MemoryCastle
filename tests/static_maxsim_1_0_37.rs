use memorycastle::embed::static_emb::{write_mcvec, StaticEmbedder};
use memorycastle::embed;
use memorycastle::project::{Repo, Scope};
use memorycastle::search::{self, Mode, ModelSource, SearchOptions};
use memorycastle::{db, project, store};

fn temp_mcvec(tag: &str, entries: &[(String, f32, Vec<f32>)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mc_maxsim_{}_{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("static_vec.bin");
    write_mcvec(&p, 4, entries, true).unwrap();
    p
}

#[test]
fn token_unit_vec_uses_exact_and_subword_fallback() {
    let p = temp_mcvec(
        "unit",
        &[
            ("cache".into(), 1.0, vec![3.0, 4.0, 0.0, 0.0]),
            ("sub".into(), 1.0, vec![1.0, 0.0, 0.0, 0.0]),
            ("##word".into(), 1.0, vec![0.0, 1.0, 0.0, 0.0]),
        ],
    );
    let mut emb = StaticEmbedder::open(&p).unwrap();
    let mut out = Vec::new();
    assert!(emb.token_unit_vec("cache", &mut out));
    assert!((out[0] - 0.6).abs() < 0.02);
    assert!((out[1] - 0.8).abs() < 0.02);
    // OOV compound word falls back to `sub` + `##word` and normalizes.
    assert!(emb.token_unit_vec("subword", &mut out));
    let norm: f32 = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-4);
    assert!(out[0] > 0.5 && out[1] > 0.5);
    assert!(!emb.token_unit_vec("zzzzunknown", &mut out));
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[test]
fn static_maxsim_rerank_lifts_matching_note_and_abstains_off_topic() {
    // Construct a tiny semantic vocabulary where `gpu` ~= `neural` and `apple`
    // is orthogonal to `banana`.
    let p = temp_mcvec(
        "rerank",
        &[
            ("neural".into(), 1.0, vec![1.0, 0.0, 0.0, 0.0]),
            ("gpu".into(), 1.0, vec![0.95, 0.31, 0.0, 0.0]),
            ("engine".into(), 1.0, vec![0.8, 0.6, 0.0, 0.0]),
            ("shader".into(), 1.0, vec![0.75, 0.66, 0.0, 0.0]),
            ("banana".into(), 1.0, vec![0.0, 0.0, 1.0, 0.0]),
            ("smoothie".into(), 1.0, vec![0.0, 0.0, 0.0, 1.0]),
        ],
    );
    let mut emb = StaticEmbedder::open(&p).unwrap();
    let mut conn = db::open_memory().unwrap();
    let repo = Repo {
        root: p.parent().unwrap().to_path_buf(),
        main: p.parent().unwrap().to_path_buf(),
        remote: None,
    };
    let proj = project::ensure(&conn, &repo).unwrap();
    let scope = Scope::single(proj.id);

    let space = embed::ensure_space(&conn, &emb.space_def()).unwrap();
    embed::activate_space(&mut conn, space.id).unwrap();

    let save_opts = store::SaveOptions { source: "journal", force: true };
    store::save_note(
        &mut conn,
        &proj,
        "memorycastle/journal/2026-12-01-gpu.md",
        "# GPU shader engine\n\n## Decision\nWe use gpu shader execution for fast inference.\n",
        &save_opts,
    )
    .unwrap();
    store::save_note(
        &mut conn,
        &proj,
        "memorycastle/journal/2026-12-02-noise.md",
        "# Fruit notes\n\n## Decision\nBanana smoothie recipe with extra ice and filler words about fruit.\n",
        &save_opts,
    )
    .unwrap();
    let embedded = store::embed_missing(&mut conn, &space, &mut emb, Some(proj.id)).unwrap();
    assert_eq!(embedded, 2);

    // Synonym query ("neural engine") should rank GPU shader engine first.
    let opts = SearchOptions { k: 5, mode: Mode::Meaning, working: Vec::new() };
    let (hits, ex) = search::search(&conn, &scope, "neural engine", &opts, ModelSource::Warm(&mut emb)).unwrap();
    assert!(!hits.is_empty(), "expected semantic MaxSim hit for synonym query; ex={ex:?}");
    assert_eq!(hits[0].path, "memorycastle/journal/2026-12-01-gpu.md");
    assert!(hits[0].trace.confidence >= memorycastle::limits::MIN_CONFIDENCE_MODEL);

    // Completely unrelated query should abstain cleanly (empty hits).
    let (off, _) = search::search(&conn, &scope, "quantum toaster", &opts, ModelSource::Warm(&mut emb)).unwrap();
    assert!(off.is_empty(), "expected abstention for unrelated query, got {off:?}");

    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[test]
fn static_short_exact_identifier_bypasses_low_gcos_floor() {
    // Only `gpu` and noise words are in the table; `B-17` is OOV (zero gcos!)
    // yet matches verbatim in BM25, so the short exact-id bypass must keep it.
    let p = temp_mcvec(
        "idbypass",
        &[
            ("filler".into(), 1.0, vec![1.0, 0.0, 0.0, 0.0]),
            ("alpha".into(), 1.0, vec![0.0, 1.0, 0.0, 0.0]),
            ("beta".into(), 1.0, vec![0.0, 0.0, 1.0, 0.0]),
            ("gamma".into(), 1.0, vec![0.0, 0.0, 0.0, 1.0]),
        ],
    );
    let mut emb = StaticEmbedder::open(&p).unwrap();
    let mut conn = db::open_memory().unwrap();
    let repo = Repo {
        root: p.parent().unwrap().to_path_buf(),
        main: p.parent().unwrap().to_path_buf(),
        remote: None,
    };
    let proj = project::ensure(&conn, &repo).unwrap();
    let scope = Scope::single(proj.id);

    let space = embed::ensure_space(&conn, &emb.space_def()).unwrap();
    embed::activate_space(&mut conn, space.id).unwrap();

    let save_opts = store::SaveOptions { source: "journal", force: true };
    store::save_note(
        &mut conn,
        &proj,
        "memorycastle/journal/app-bugs.md",
        "# Bug log\n\nFixed B-17 crash during filler alpha beta gamma startup.\n",
        &save_opts,
    )
    .unwrap();
    store::embed_missing(&mut conn, &space, &mut emb, Some(proj.id)).unwrap();

    let opts = SearchOptions { k: 5, mode: Mode::Meaning, working: Vec::new() };
    let (hits, ex) = search::search(&conn, &scope, "B-17", &opts, ModelSource::Warm(&mut emb)).unwrap();
    assert_eq!(hits.len(), 1, "short exact identifier B-17 should pass top-1 gate; ex={ex:?}");
    assert_eq!(hits[0].path, "memorycastle/journal/app-bugs.md");

    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[test]
fn mark_code_changed_preserves_smooth_score_order_on_static_spaces() {
    let p = temp_mcvec("mcc_order", &[("alpha".into(), 1.0, vec![1.0, 0.0, 0.0, 0.0])]);
    let emb = StaticEmbedder::open(&p).unwrap();
    let mut conn = db::open_memory().unwrap();
    let repo = Repo {
        root: p.parent().unwrap().to_path_buf(),
        main: p.parent().unwrap().to_path_buf(),
        remote: None,
    };
    let proj = project::ensure(&conn, &repo).unwrap();
    let space = embed::ensure_space(&conn, &emb.space_def()).unwrap();
    embed::activate_space(&mut conn, space.id).unwrap();

    let save_opts = store::SaveOptions { source: "journal", force: true };
    store::save_note(&mut conn, &proj, "memorycastle/journal/a.md", "# A\n\nAlpha first note body.\n", &save_opts).unwrap();
    store::save_note(&mut conn, &proj, "memorycastle/journal/b.md", "# B\n\nAlpha second note body.\n", &save_opts).unwrap();

    let scope = Scope::single(proj.id);
    let opts = SearchOptions { k: 5, mode: Mode::Keyword, working: Vec::new() };
    let (mut hits, _) = search::search(&conn, &scope, "Alpha", &opts, ModelSource::None).unwrap();
    assert!(hits.len() >= 2);
    // Simulate a lower-score passing-mention hit carrying `identifier = true`
    // and lower confidence against a stronger Z-scored hit.
    hits[0].trace.cosine = Some(0.25);
    hits[0].trace.identifier = true;
    hits[0].trace.confidence = 0.40;
    hits[0].trace.score = 4.5;
    hits[1].trace.cosine = Some(0.54);
    hits[1].trace.identifier = false;
    hits[1].trace.confidence = 0.80;
    hits[1].trace.score = 8.1;
    let higher_path = hits[1].path.clone();

    search::mark_code_changed(&conn, p.parent().unwrap(), &mut hits).unwrap();
    assert_eq!(hits[0].path, higher_path, "mark_code_changed must not hoist identifier=true above higher static Z-score");

    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[test]
fn static_oov_named_entity_abstains_despite_generic_overlap() {
    let p = temp_mcvec(
        "oov_ent",
        &[
            ("scale".into(), 1.0, vec![1.0, 0.0, 0.0, 0.0]),
            ("server".into(), 1.0, vec![0.95, 0.3, 0.0, 0.0]),
            ("architecture".into(), 1.0, vec![0.9, 0.4, 0.0, 0.0]),
            ("replica".into(), 1.0, vec![0.85, 0.5, 0.0, 0.0]),
        ],
    );
    let mut emb = StaticEmbedder::open(&p).unwrap();
    let mut conn = db::open_memory().unwrap();
    let repo = Repo {
        root: p.parent().unwrap().to_path_buf(),
        main: p.parent().unwrap().to_path_buf(),
        remote: None,
    };
    let proj = project::ensure(&conn, &repo).unwrap();
    let scope = Scope::single(proj.id);

    let space = embed::ensure_space(&conn, &emb.space_def()).unwrap();
    embed::activate_space(&mut conn, space.id).unwrap();

    let save_opts = store::SaveOptions { source: "journal", force: true };
    // >= 10 chunks so corpus-level OOV entity gate activates.
    for i in 0..10 {
        store::save_note(
            &mut conn,
            &proj,
            &format!("memorycastle/journal/2026-12-{:02}-note.md", i + 1),
            "# Scale server architecture\n\n## Decision\nScale server architecture uses replica nodes for resilience.\n",
            &save_opts,
        )
        .unwrap();
    }
    store::embed_missing(&mut conn, &space, &mut emb, Some(proj.id)).unwrap();

    let opts = SearchOptions { k: 5, mode: Mode::Meaning, working: Vec::new() };
    // Strong in-corpus query passes normally.
    let (in_hits, _) = search::search(&conn, &scope, "scale server architecture replica", &opts, ModelSource::Warm(&mut emb)).unwrap();
    assert!(!in_hits.is_empty(), "expected hit for in-corpus query");

    // Same generic words + OOV strong named entity `PostgreSQL` must abstain.
    let (oov_hits, _) = search::search(&conn, &scope, "how to shard PostgreSQL server architecture replica", &opts, ModelSource::Warm(&mut emb)).unwrap();
    assert!(oov_hits.is_empty(), "expected abstention when named entity PostgreSQL is OOV, got {oov_hits:?}");

    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}
