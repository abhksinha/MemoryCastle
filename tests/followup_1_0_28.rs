use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery;
use memorycastle::embed::{self, static_emb, Embedder};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct CountingEmbedder {
    dims: usize,
    calls: Arc<AtomicUsize>,
    items: Arc<AtomicUsize>,
}

impl Embedder for CountingEmbedder {
    fn dims(&self) -> usize {
        self.dims
    }
    fn preferred_batch_size(&self) -> usize {
        8
    }
    fn embed(&mut self, texts: &[&str], out: &mut Vec<f32>) -> memorycastle::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.items.fetch_add(texts.len(), Ordering::SeqCst);
        let mut h = embed::HashEmbedder { dims: self.dims };
        h.embed(texts, out)
    }
}

#[test]
fn static_mcvec_f16_and_i8_mmap_roundtrip_and_code_tokens() {
    let tmp = std::env::temp_dir().join(format!("mc_1028_static_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let mut toks = Vec::new();
    static_emb::tokenize_code("sendMessagePayload_v2", &mut toks);
    assert!(toks.contains(&"send".to_string()), "{toks:?}");
    assert!(toks.contains(&"message".to_string()), "{toks:?}");
    assert!(toks.contains(&"payload".to_string()), "{toks:?}");

    let entries = vec![
        ("rotate".to_string(), 1.0f32, vec![1.0, 0.0, 0.0, 0.0, 0.2, 0.0, 0.0, 0.0]),
        ("signing".to_string(), 1.2f32, vec![0.8, 0.2, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0]),
        ("render".to_string(), 1.0f32, vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.2, 0.0, 0.0]),
        ("banner".to_string(), 1.0f32, vec![0.0, 0.0, 0.9, 0.2, 0.0, 0.1, 0.0, 0.0]),
    ];

    for (name, use_i8) in [("f16.bin", false), ("i8.bin", true)] {
        let p = tmp.join(name);
        let written = static_emb::write_mcvec(&p, 8, &entries, use_i8).unwrap();
        assert_eq!(written, 4);
        let mut emb = static_emb::StaticEmbedder::open(&p).unwrap();
        assert_eq!(emb.dims(), 8);
        assert_eq!(emb.preferred_batch_size(), 64);

        let mut vecs = Vec::new();
        emb.embed(&["rotateSigningKey", "render_banner"], &mut vecs).unwrap();
        assert_eq!(vecs.len(), 16);
        let v_auth = &vecs[0..8];
        let v_ui = &vecs[8..16];
        let dot: f32 = v_auth.iter().zip(v_ui.iter()).map(|(a, b)| a * b).sum();
        assert!(dot.abs() < 0.05, "unrelated vectors should be near-orthogonal ({name}), got {dot}");
        assert!(v_auth[0] > 0.7, "{name}: {v_auth:?}");
        assert!(v_ui[2] > 0.7, "{name}: {v_ui:?}");
    }

    // Corrupt/truncated file returns clean error.
    let bad = tmp.join("bad.bin");
    std::fs::write(&bad, b"NOT_MCVEC").unwrap();
    assert!(static_emb::StaticEmbedder::open(&bad).is_err());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn content_hash_cache_reuses_vectors_across_duplicates_and_moves() {
    let tmp = std::env::temp_dir().join(format!("mc_1028_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/a")).unwrap();
    std::fs::create_dir_all(tmp.join("src/b")).unwrap();

    let body = "pub fn compute_checksum(data: &[u8]) -> u32 { data.len() as u32 }\n";
    std::fs::write(tmp.join("src/a/one.rs"), body).unwrap();
    std::fs::write(tmp.join("src/b/two.rs"), body).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('CacheDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let items = Arc::new(AtomicUsize::new(0));
    let mut emb = CountingEmbedder {
        dims: 64,
        calls: calls.clone(),
        items: items.clone(),
    };
    let space = embed::ensure_space(&conn, &embed::HashEmbedder::space_def(64)).unwrap();

    // Two identical defs in different files must only call embed() on ONE unique hash!
    let n = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, None).unwrap();
    assert_eq!(n, 2);
    assert_eq!(items.load(Ordering::SeqCst), 1, "duplicate content_hash must embed only once");

    // Moving the file to a new path reuses the cached vector with ZERO embed calls!
    std::fs::remove_file(tmp.join("src/a/one.rs")).unwrap();
    std::fs::write(tmp.join("src/b/moved.rs"), body).unwrap();
    code::index(&mut conn, pid, &tmp).unwrap();

    let n2 = discovery::embed_code_defs(&mut conn, pid, &space, &mut emb, None).unwrap();
    assert_eq!(n2, 1);
    assert_eq!(items.load(Ordering::SeqCst), 1, "moved file with identical content_hash must hit cache");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn mean_centered_bq_discriminates_compressed_embeddings_and_rescores() {
    // Simulate EmbeddingGemma-style tightly clustered positive vectors around a centroid.
    let dims = 64usize;
    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('BqDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    let space = embed::ensure_space(&conn, &embed::HashEmbedder::space_def(dims)).unwrap();

    let mut target_id = 0i64;
    let mut q_vec = vec![0.0f32; dims];
    for i in 0..30usize {
        let path = format!("src/f{i}.rs");
        conn.execute(
            "INSERT INTO code_files (project_id, path, hash, lang, size, mtime, head, head_end)
             VALUES (?1, ?2, X'00', 'rs', 10, 1, 1, 1)",
            rusqlite::params![pid, &path],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO code_defs (project_id, path, name, kind, line, end_line, anchor, owner, name_words, words)
             VALUES (?1, ?2, ?3, 'fn', 1, 5, 'a', '', ?3, ?3)",
            rusqlite::params![pid, &path, format!("fn_{i}")],
        )
        .unwrap();
        let def_id = conn.last_insert_rowid();

        // Shared positive bias across all dims + small distinguishing offset on one slot.
        let mut v = vec![0.12f32; dims];
        v[i % dims] += 0.15;
        if i == 17 {
            v[17] += 0.50;
            v[18] += 0.35;
            target_id = def_id;
            q_vec = v.clone();
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut v {
            *x /= norm;
        }
        if i == 17 {
            q_vec = v.clone();
        }
        let mut blob = Vec::new();
        embed::encode_f16(&v, &mut blob);
        conn.execute(
            "INSERT INTO code_vectors (space_id, project_id, def_id, vec) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![space.id, pid, def_id, &blob],
        )
        .unwrap();
    }

    let built = discovery::rebuild_code_bq(&mut conn, pid, space.id, dims).unwrap();
    assert_eq!(built, 30);

    let res = discovery::code_vector_scores_bq(&conn, pid, space.id, &q_vec, None, 12).unwrap();
    assert!(res.used_bq, "expected BQ prefilter path");
    assert_eq!(res.top.len(), 12);
    assert_eq!(res.top[0].0, target_id, "exact f16 rescore must recover target as #1");
    assert!(res.bg_std > 0.0, "SimHash background std should be positive, got {}", res.bg_std);
}
