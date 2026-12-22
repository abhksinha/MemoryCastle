use memorycastle::bit_rerank_v2::{
    drmm_hist_and_quantiles, lambda_mrr_weight, mine_title_decision_triples, section_flags,
    v2_flags, BitRerankerV2, BitRerankerV2Trainer, PackedFeaturesV2, TokenProj, V2_CONT_DIM,
};
use memorycastle::db;
use rusqlite::params;
use std::time::Instant;

#[test]
fn v2_size_alignment_drmm_and_identity() {
    let bytes = BitRerankerV2::size_bytes();
    assert!(bytes <= 4096, "V2 should fit comfortably inside 4 KB L1d cache, got {bytes} B");
    assert_eq!(std::mem::size_of::<PackedFeaturesV2>(), 28);
    assert_eq!(std::mem::align_of::<BitRerankerV2>(), 64);

    // DRMM histogram sums to 1.0 and quantiles are monotonic.
    let (hist, q) = drmm_hist_and_quantiles(&[0.1, 0.35, 0.55, 0.75, 0.95]);
    let hsum: f32 = hist.iter().sum();
    assert!((hsum - 1.0).abs() < 1e-5);
    assert!(q[0] <= q[1] && q[1] <= q[2] && q[2] <= q[3]);

    // Section flags encode Decision + dated + short note.
    let sf = section_flags("Title > Decision", "memorycastle/journal/2026-12-22-foo.md", 3, 7);
    assert_ne!(sf & v2_flags::SEC_DECISION, 0);
    assert_ne!(sf & v2_flags::IS_DATED, 0);
    assert_ne!(sf & v2_flags::IS_SHORT_NOTE, 0);
    assert_ne!(sf & v2_flags::IS_LONG_QUERY, 0);

    // MRR LambdaRank weight prioritizes top-1 vs top-2 over rank-8 vs rank-9.
    assert!(lambda_mrr_weight(1, 2) > lambda_mrr_weight(8, 9));

    // Identity at initialization.
    let zero = BitRerankerV2::default();
    let f = PackedFeaturesV2::pack(&[0.5; V2_CONT_DIM], v2_flags::HAS_BM25 | v2_flags::SEC_DECISION);
    assert_eq!(zero.score_delta(&f), 0.0);
}

#[test]
fn v2_lambda_train_quantize_roundtrip_and_self_update() {
    let conn = db::open_memory().unwrap();
    let mut pc = [0.0f32; V2_CONT_DIM];
    pc[0] = 1.6; pc[1] = 1.2; pc[12] = 0.8; pc[16] = 0.95; // high DRMM bin 4 + max
    let mut nc = [0.0f32; V2_CONT_DIM];
    nc[0] = -0.5; nc[8] = 0.9; // low DRMM bin 0
    let pos = PackedFeaturesV2::pack(&pc, v2_flags::HAS_BM25 | v2_flags::HAS_VEC | v2_flags::SEC_DECISION | v2_flags::IS_DATED);
    let neg = PackedFeaturesV2::pack(&nc, v2_flags::SEC_REJECTED | v2_flags::IS_SUPERSEDED);

    let w_pairs = vec![(pos, neg, lambda_mrr_weight(1, 2)); 8];
    let trained = BitRerankerV2::self_update_project(&conn, 1, &w_pairs, 20261222)
        .unwrap()
        .expect("should self-update V2 model");
    assert!(trained.score_delta(&pos) > trained.score_delta(&neg));

    let restored = BitRerankerV2::load_for_project(&conn, 1).unwrap().expect("must reload V2");
    assert_eq!(restored.score_delta(&pos), trained.score_delta(&pos));
    assert!(BitRerankerV2::load_for_project(&conn, 2).unwrap().is_none());

    // Verify self-supervised miner & TokenProj identity.
    conn.execute("INSERT INTO projects(id, name, paths, added_at) VALUES (1, 'p1', '[]', 1)", []).unwrap();
    for i in 1..=3 {
        conn.execute(
            "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at) VALUES (1, ?1, ?2, 'c', zeroblob(32), 'journal', ?3)",
            params![format!("memorycastle/journal/2026-12-0{i}-t.md"), format!("Decision note title number {i}"), i],
        ).unwrap();
    }
    let triples = mine_title_decision_triples(&conn, 1, 10).unwrap();
    assert_eq!(triples.len(), 3);
    assert!(triples.iter().all(|t| t.pos_note_id != t.neg_note_id));

    let tp = TokenProj::init("potion-512d-i8", 512, 16, 7);
    assert_eq!(tp.weight_bytes(), 65_536);
    let mut v = vec![0.0f32; 512];
    v[0] = 1.0;
    assert_eq!(tp.project("potion-512d-i8", &v), v);
}

#[test]
fn v2_top15_latency_is_sub_millisecond() {
    let f = PackedFeaturesV2::pack(&[0.5; V2_CONT_DIM], v2_flags::HAS_BM25 | v2_flags::SEC_DECISION);
    let mut tr = BitRerankerV2Trainer::init(9, 0.5);
    tr.train_lambda_pairs(&[(f, PackedFeaturesV2::default(), 0.5)], 0.1, 0.01, 15);
    let net = tr.quantize();

    let mut items = vec![(1.0f32, f); 15];
    let iters = 10_000usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        net.rerank_top_k(&mut items, 15);
    }
    let avg_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
    eprintln!("BitRerankerV2 (40->48->24->1) top-15 avg latency: {avg_us:.2} us (size={} B)", BitRerankerV2::size_bytes());
    assert!(avg_us < 500.0, "expected sub-0.5ms top-15 rerank, got {avg_us:.2} us");
}
