use memorycastle::code;
use memorycastle::db;

#[test]
fn idf_weighting_prefers_rare_domain_concepts_over_high_frequency_terms() {
    let tmp = std::env::temp_dir().join(format!("mc_1022_idf_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/backend")).unwrap();
    std::fs::create_dir_all(tmp.join("src/data")).unwrap();

    // Populate many high-frequency `font` / `stream` / `pdf` defs to saturate their df.
    let mut noise = String::new();
    for i in 0..80 {
        noise.push_str(&format!("pub fn font_stream_pdf_{i}(stream: &[u8]) -> usize {{ stream.len() }}\n"));
    }
    std::fs::write(tmp.join("src/data/noise.rs"), noise).unwrap();
    std::fs::write(
        tmp.join("src/data/tfm.rs"),
        "impl FontTable { pub fn lookup(&self, id: u32) -> Option<u32> { Some(id) } }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/backend/cff_outline.rs"),
        "pub struct CffFontOutliner { pub outlines: usize }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/backend/deflate.rs"),
        "pub fn deflate_compress(stream: &[u8]) -> Vec<u8> { stream.to_vec() }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/backend/cache.rs"),
        "impl PdfCache { pub fn stream(&self) -> &[u8] { &[] } }\n",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('IdfDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // `lookup` matches only saturated `font` (1/3 anchors) -> must NOT beat CffFontOutliner.
    let r_cff = code::explore(&conn, pid, "Where does it read CFF font outlines?", 4).unwrap();
    assert_eq!(r_cff.nodes[0].name, "CffFontOutliner");

    // Rare `deflate` + `compress` beats saturated `pdf` + `stream`.
    let r_def = code::explore(&conn, pid, "Where does it deflate streams for PDF compression?", 4).unwrap();
    assert_eq!(r_def.nodes[0].name, "deflate_compress");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn harness_dir_deprioritized_and_build_vs_undump_direction() {
    let tmp = std::env::temp_dir().join(format!("mc_1022_harness_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/backend")).unwrap();
    std::fs::create_dir_all(tmp.join("src/engine")).unwrap();
    std::fs::create_dir_all(tmp.join("testing/src")).unwrap();

    std::fs::write(
        tmp.join("testing/src/main.rs"),
        "pub fn inflate(zlib: &[u8]) -> Vec<u8> { zlib.to_vec() }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/backend/inflate.rs"),
        "pub fn inflate_zlib(stream: &[u8]) -> Vec<u8> { stream.to_vec() }\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/engine/snapshot.rs"),
        "\
impl Engine {
    pub fn undump(bytes: &[u8]) -> usize { bytes.len() }
    pub fn build_snapshot(&self) -> Vec<u8> { Vec::new() }
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('HarnessDemo', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let r_inf = code::explore(&conn, pid, "Where does it inflate zlib streams?", 4).unwrap();
    assert_eq!(r_inf.nodes[0].path, "src/backend/inflate.rs");

    let r_snap = code::explore(&conn, pid, "Which function builds an engine snapshot?", 4).unwrap();
    assert_eq!(r_snap.nodes[0].name, "Engine::build_snapshot");

    let _ = std::fs::remove_dir_all(&tmp);
}
