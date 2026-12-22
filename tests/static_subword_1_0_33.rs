use memorycastle::embed::{static_emb, Embedder};

#[test]
fn static_embedder_resolves_oov_words_via_wordpiece_subwords() {
    let tmp = std::env::temp_dir().join(format!("mc_1033_sub_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Whole word "key" + continuation subword "##store" (NOT whole word "keystore"!).
    let entries = vec![
        ("key".to_string(), 1.0f32, vec![1.0, 0.0, 0.0, 0.0]),
        ("##store".to_string(), 1.0f32, vec![0.0, 1.0, 0.0, 0.0]),
        ("store".to_string(), 1.0f32, vec![0.0, 0.0, 1.0, 0.0]),
        ("unrelated".to_string(), 1.0f32, vec![0.0, 0.0, 0.0, 1.0]),
    ];
    let p = tmp.join("sub.bin");
    static_emb::write_mcvec(&p, 4, &entries, true).unwrap();

    let mut emb = static_emb::StaticEmbedder::open(&p).unwrap();
    let mut out = Vec::new();
    emb.embed(&["keystore"], &mut out).unwrap();

    assert!(out[0] > 0.65, "expected prefix 'key' hit in 'keystore': {out:?}");
    assert!(out[1] > 0.65, "expected continuation '##store' hit in 'keystore': {out:?}");
    assert!(out[2].abs() < 0.05, "whole-word 'store' must stay distinct from '##store': {out:?}");
    assert!(out[3].abs() < 0.05, "unrelated dim must be zero: {out:?}");

    // Pipe characters inside Markdown tables/headers must NOT truncate text.
    let mut toks = Vec::new();
    static_emb::tokenize_code("Author: abhi | Date: 2026 | keystore backup", &mut toks);
    assert!(toks.contains(&"author".to_string()), "text before ' | ' was dropped: {toks:?}");
    assert!(toks.contains(&"keystore".to_string()), "{toks:?}");

    // Structured prefix ` | text: ` IS still stripped.
    static_emb::tokenize_code("title: heading | text: payload body", &mut toks);
    assert!(!toks.contains(&"heading".to_string()), "prefix should be stripped: {toks:?}");
    assert!(toks.contains(&"payload".to_string()), "{toks:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
