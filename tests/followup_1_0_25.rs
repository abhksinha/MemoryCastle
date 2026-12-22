use memorycastle::code;
use memorycastle::db;
use memorycastle::discovery::{self, Bm25fParams};

#[test]
fn grouped_bm25f_scores_alias_stems_and_fixes_completion_marker_test() {
    let tmp = std::env::temp_dir().join(format!("mc_1025_bm25g_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/mobile/src")).unwrap();

    std::fs::write(
        tmp.join("crates/mobile/src/rush_data.rs"),
        "\
#[test]
fn a_new_receive_voids_an_earlier_finish() {
    assert!(true);
}

#[test]
fn the_wait_wakes_on_finish_and_on_start() {
    assert!(true);
}
",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('AliasBm25', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    let stats = discovery::load_corpus_stats(&conn, pid).unwrap().unwrap();
    let groups = vec![
        (vec![discovery::morph_stem("clear"), discovery::morph_stem("void")], stats.rsj_idf("clear")),
        (vec![discovery::morph_stem("previous"), discovery::morph_stem("earlier")], stats.rsj_idf("earlier")),
    ];
    let (s_alias, cov, tot) = discovery::score_bm25f_grouped(
        &groups,
        "a new receive voids an earlier finish",
        "crates/mobile/src/rush_data.rs",
        "fn a new receive voids an earlier finish",
        &stats,
        Bm25fParams::default(),
    );
    assert!(s_alias > 0.0 && (cov - tot).abs() < 1e-9, "s={s_alias} cov={cov} tot={tot}");

    let res = code::explore_with_root(
        &conn,
        pid,
        Some(&tmp),
        "Which test checks that starting a new RUSH receive clears a previous completion marker?",
        4,
        true,
    ).unwrap();
    assert_eq!(res.nodes[0].name, "a_new_receive_voids_an_earlier_finish", "{res:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn cli_scope_and_webassembly_abstention_without_source() {
    let tmp = std::env::temp_dir().join(format!("mc_1025_cli_wasm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src/engine")).unwrap();

    std::fs::write(
        tmp.join("src/main.rs"),
        "fn watch_and_compile() {}\n/// Select between guarded direct lowering and the oracle engine.\nfn build(doc: &str) {}\n",
    ).unwrap();
    std::fs::write(
        tmp.join("src/engine/vf.rs"),
        "impl Vf { pub fn direct(&self) {} }\n",
    ).unwrap();

    let mut conn = db::open_memory().unwrap();
    conn.execute("INSERT INTO projects(name, paths, added_at) VALUES ('CliWasm', '[]', 1)", []).unwrap();
    let pid = conn.last_insert_rowid();
    code::index(&mut conn, pid, &tmp).unwrap();

    // `cli` scope prefers src/main.rs over src/engine/vf.rs.
    let r_cli = code::explore_with_options(
        &conn,
        pid,
        "Where does the CLI select between guarded direct lowering and the oracle engine?",
        4,
        true,
    ).unwrap();
    assert_eq!(r_cli.nodes[0].path, "src/main.rs", "{r_cli:?}");

    // `WebAssembly` normalizes to `wasm` and cleanly abstains when no wasm source exists.
    let r_wasm = code::explore_with_options(
        &conn,
        pid,
        "How does CliWasm compile a document in the browser with WebAssembly?",
        4,
        true,
    ).unwrap();
    assert!(r_wasm.abstained, "expected abstention when wasm is missing, got {r_wasm:?}");
    let unsup = r_wasm.explain.unwrap().unsupported_concepts;
    assert!(unsup.iter().any(|u| u == "wasm"), "{unsup:?}");

    let _ = std::fs::remove_dir_all(&tmp);
}
