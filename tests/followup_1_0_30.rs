use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery;
use memorycastle::embed::{self, static_emb, Embedder};

#[test]
fn static_embedder_filters_syntax_noise_and_keeps_domain_signal() {
    let tmp = std::env::temp_dir().join(format!("mc_1030_noise_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Give boilerplate keyword `pub`/`fn`/`let`/`mut` a huge misleading vector,
    // and domain word `invoice` a clean unit vector.
    let entries = vec![
        ("pub".to_string(), 1.0f32, vec![0.0, 1.0, 0.0, 0.0]),
        ("fn".to_string(), 1.0f32, vec![0.0, 1.0, 0.0, 0.0]),
        ("let".to_string(), 1.0f32, vec![0.0, 1.0, 0.0, 0.0]),
        ("mut".to_string(), 1.0f32, vec![0.0, 1.0, 0.0, 0.0]),
        ("invoice".to_string(), 1.0f32, vec![1.0, 0.0, 0.0, 0.0]),
    ];
    let p = tmp.join("noise.bin");
    static_emb::write_mcvec(&p, 4, &entries, false).unwrap();
    let mut emb = static_emb::StaticEmbedder::open(&p).unwrap().with_code_syntax_filter(true);

    let mut vec = Vec::new();
    emb.embed(&["pub fn let mut invoice"], &mut vec).unwrap();
    assert!(vec[0] > 0.99, "domain token must dominate after filtering syntax noise: {vec:?}");
    assert!(vec[1].abs() < 1e-4, "syntax noise must be filtered: {vec:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn compact_def_text_filters_boilerplate_and_duplicates_name_words() {
    let (_title, compact, body) = discovery::compact_def_text(
        "crates/billing/src/tax.rs",
        "fn",
        "TaxEngine",
        "calculate_tax",
        "calculate tax tax engine",
        "billing tax pub fn let mut self calculate tax return usize invoice rate",
    );
    assert!(!compact.contains("pub "), "syntax noise leaked into compact: {compact}");
    assert!(!compact.contains("usize"), "type noise leaked into compact: {compact}");
    assert!(compact.contains("invoice"), "domain token missing from compact: {compact}");
    assert_eq!(body.matches("tax engine").count(), 2, "name_words should be weighted 2x: {body}");
}

#[test]
fn embed_code_defs_enriches_vectors_with_callee_tokens() {
    let tmp = std::env::temp_dir().join(format!("mc_1030_callee_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/pay.rs"),
        r#"
pub fn encrypt_card_token(v: u32) -> u32 { v }
pub fn submit_order(v: u32) -> u32 { encrypt_card_token(v) }
"#,
    )
    .unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('CalleeDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let sdef = embed::HashEmbedder::space_def(64);
    let space = embed::ensure_space(&conn, &sdef).unwrap();
    let mut emb = embed::HashEmbedder { dims: 64 };
    let n = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, None).unwrap();
    assert_eq!(n, 2);

    // Query vector containing callee token "encrypt card" should score submit_order positively.
    let mut qv = Vec::new();
    emb.embed(&["encrypt card"], &mut qv).unwrap();
    let scores = discovery::code_vector_scores(&conn, pid, space.id, &qv, None).unwrap();
    assert_eq!(scores.len(), 2);
    assert!(scores.iter().all(|(_, s)| *s > 0.0), "callee enrichment must give submit_order > 0 similarity: {scores:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
