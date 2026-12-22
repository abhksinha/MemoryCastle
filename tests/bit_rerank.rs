use memorycastle::bit_rerank::{
    flags, BitReranker, BitRerankerTrainer, PackedFeatures, MIN_SELF_UPDATE_PAIRS,
};
use memorycastle::db;
use std::time::Instant;

#[test]
fn bit_reranker_fits_in_l1_cache_and_starts_at_identity() {
    let bytes = BitReranker::size_bytes();
    assert!(bytes <= 1600, "2-layer BitReranker must fit inside 1.6 KB L1d slice, got {bytes} B");
    assert_eq!(std::mem::size_of::<PackedFeatures>(), 12);
    assert_eq!(std::mem::align_of::<BitReranker>(), 64);

    let zero = BitReranker::default();
    let f = PackedFeatures::pack(&[1.2, 0.8, 0.4, 0.2, 0.5, 0.3, 0.1, 0.2], flags::HAS_BM25 | flags::HAS_VEC);
    assert_eq!(zero.score_delta(&f), 0.0);
}

#[test]
fn bit_reranker_trains_quantizes_roundtrips_and_separates_pairs() {
    let pos = PackedFeatures::pack(
        &[1.8, 1.2, 0.7, 0.5, 1.0, 0.8, 0.6, 0.9],
        flags::HAS_BM25 | flags::HAS_VEC | flags::HAS_BIGRAM | flags::HAS_HEADING_HIT,
    );
    let neg = PackedFeatures::pack(
        &[-0.5, -0.3, 0.1, 0.0, -0.4, -0.6, 0.0, -0.2],
        flags::IS_SUPERSEDED,
    );
    let mut trainer = BitRerankerTrainer::init(20261222, 0.8);
    let pairs = vec![(pos, neg); 8];
    trainer.train_pairs(&pairs, 0.2, 0.005, 80);
    let net = trainer.quantize();

    let sp = net.score_delta(&pos);
    let sn = net.score_delta(&neg);
    assert!(sp > sn, "quantized 2-layer BitReranker should score helpful > incorrect: pos={sp}, neg={sn}");

    // Verify exact byte round-trip.
    let raw = net.to_bytes();
    let restored = BitReranker::from_bytes(&raw).expect("valid MCRK v2 bytes");
    assert_eq!(restored.score_delta(&pos), sp);
    assert_eq!(restored.score_delta(&neg), sn);

    // Verify top-15 cap leaves index 18 untouched.
    let mut items: Vec<(f32, PackedFeatures)> = (0..20)
        .map(|i| (10.0 - i as f32 * 0.05, neg))
        .collect();
    items[5].1 = pos;
    items[18].1 = pos;
    let s18_before = items[18].0;
    let touched = net.rerank_top_k(&mut items, 15);
    assert_eq!(touched, 15);
    assert_eq!(items[18].0, s18_before, "item outside top 15 must remain untouched");
}

#[test]
fn bit_reranker_self_updates_per_repo_with_min_pair_guard() {
    let conn = db::open_memory().unwrap();
    let pos = PackedFeatures::pack(&[1.6, 1.1, 0.6, 0.4, 0.9, 0.7, 0.5, 0.8], flags::HAS_BM25 | flags::HAS_VEC);
    let neg = PackedFeatures::pack(&[-0.6, -0.4, 0.0, 0.0, -0.5, -0.5, 0.0, -0.1], flags::IS_SUPERSEDED);

    // Below MIN_SELF_UPDATE_PAIRS -> refuses to update (prevents overfitting).
    let few = vec![(pos, neg); MIN_SELF_UPDATE_PAIRS - 1];
    assert!(BitReranker::self_update_project(&conn, 1, &few, 7).unwrap().is_none());
    assert!(BitReranker::load_for_project(&conn, 1).unwrap().is_none());

    // At MIN_SELF_UPDATE_PAIRS -> trains, persists, isolates per project.
    let enough = vec![(pos, neg); MIN_SELF_UPDATE_PAIRS];
    let trained = BitReranker::self_update_project(&conn, 1, &enough, 7).unwrap().expect("should self-update");
    assert_eq!(trained.trained_pairs, MIN_SELF_UPDATE_PAIRS as u32);
    assert!(BitReranker::load_for_project(&conn, 1).unwrap().is_some());
    assert!(BitReranker::load_for_project(&conn, 2).unwrap().is_none(), "models must stay isolated per repository");
}

#[test]
fn bit_reranker_top15_latency_is_sub_millisecond() {
    let pos = PackedFeatures::pack(&[1.2, 0.9, 0.5, 0.2, 0.8, 0.4, 0.3, 0.4], flags::HAS_BM25 | flags::HAS_VEC);
    let mut trainer = BitRerankerTrainer::init(42, 0.5);
    trainer.train_pairs(&[(pos, PackedFeatures::default())], 0.1, 0.01, 20);
    let net = trainer.quantize();

    let mut items = vec![(1.0f32, pos); 15];
    let iters = 10_000usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        net.rerank_top_k(&mut items, 15);
    }
    let avg_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
    eprintln!("2-layer BitReranker (16->32->16->1) top-15 avg latency: {avg_us:.2} us (size={} B)", BitReranker::size_bytes());
    assert!(avg_us < 500.0, "expected sub-0.5ms top-15 rerank, got {avg_us:.2} us");
}
