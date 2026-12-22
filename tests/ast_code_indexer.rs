use memorycastle::{code, code_ast, db, project};
use std::collections::HashMap;
use std::path::Path;

fn make_proj(conn: &rusqlite::Connection, name: &str) -> project::Project {
    conn.execute(
        "INSERT INTO projects(name, paths, added_at) VALUES (?1, '[]', 1)",
        [name],
    )
    .unwrap();
    let pid = conn.last_insert_rowid();
    project::Project {
        id: pid,
        name: name.to_string(),
        paths: vec![".".into()],
        group: None,
    }
}

fn canonical_defs(conn: &rusqlite::Connection, project_id: i64) -> Vec<(String, String, String, u32, u32)> {
    let mut stmt = conn
        .prepare("SELECT path, name, kind, line, end_line FROM code_defs WHERE project_id = ?1 ORDER BY path, line, name, kind")
        .unwrap();
    stmt.query_map([project_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn canonical_calls(conn: &rusqlite::Connection, project_id: i64) -> Vec<(String, String, String, u32, String)> {
    let mut stmt = conn
        .prepare("SELECT src, caller, callee, line, qual FROM code_calls WHERE project_id = ?1 ORDER BY src, caller, callee, line, qual")
        .unwrap();
    stmt.query_map([project_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn rust_ast_ignores_strings_and_comments_and_handles_crlf_utf8() {
    let src = "// fn fake_comment() {}\r\npub struct Widget;\r\nimpl Widget {\r\n    pub fn execute(&self) {\r\n        let _s = \"fn fake_string() {} // 😀\";\r\n        helper();\r\n    }\r\n}\r\npub fn helper() {}\r\n";
    let by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    let facts = code_ast::extract_file("src/lib.rs", src, &by_name, None, code_ast::ParserMode::Auto).unwrap();
    assert_eq!(facts.parser, "ra_ap_syntax");
    assert!(!facts.recovered);
    assert!(facts.fallback_reason.is_none());

    let names: Vec<&str> = facts.defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"Widget"), "defs={names:?}");
    assert!(names.contains(&"execute"), "defs={names:?}");
    assert!(names.contains(&"helper"), "defs={names:?}");
    assert!(!names.contains(&"fake_comment"), "comment leaked into defs: {names:?}");
    assert!(!names.contains(&"fake_string"), "string leaked into defs: {names:?}");

    let exec_def = facts.defs.iter().find(|d| d.name == "execute").unwrap();
    assert_eq!(exec_def.line, 4);
    assert_eq!(exec_def.end, 7);

    assert!(
        facts.calls.iter().any(|(caller, callee, line, _)| caller == "execute" && callee == "helper" && *line == 6),
        "expected execute -> helper call at line 6, got {:?}",
        facts.calls
    );
}

#[test]
fn rust_ast_extracts_enum_variants_with_enclosing_owner() {
    let src = "pub enum Outcome {\n    Helpful,\n    Incorrect { reason: String },\n}\n";
    let by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    let facts = code_ast::extract_file("src/adaptive.rs", src, &by_name, None, code_ast::ParserMode::Auto).unwrap();
    let lines: Vec<&str> = src.lines().collect();
    let owners = code::owners("src/adaptive.rs", &lines, &facts.defs);

    let helpful = facts.defs.iter().zip(owners.iter()).find(|(d, _)| d.name == "Helpful").expect("missing Helpful variant");
    assert_eq!(helpful.0.kind, "variant");
    assert_eq!(helpful.1, "Outcome", "variant owner must be enclosing enum");

    let incorrect = facts.defs.iter().zip(owners.iter()).find(|(d, _)| d.name == "Incorrect").expect("missing Incorrect variant");
    assert_eq!(incorrect.0.kind, "variant");
    assert_eq!(incorrect.1, "Outcome", "variant owner must be enclosing enum");

    assert!(code_ast::ADAPTER_VERSIONS.contains("oxc_parser=0.75.1"));
}

#[test]
fn js_ts_tsx_ast_extracts_defs_imports_and_calls() {
    let src = "import { calc } from './math';\n\nexport interface Config { n: number; }\nexport type Mode = 'a' | 'b';\nexport const runTask = (x: number) => {\n  const s = 'function fakeFn() {}';\n  return calc(x) + s.length;\n};\n\nexport function Component() {\n  return <div onClick={() => runTask(1)}>ok</div>;\n}\n";
    let math_path = "src/math.ts".to_string();
    let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    by_name.insert("math.ts", vec![&math_path]);

    let facts = code_ast::extract_file("src/app.tsx", src, &by_name, None, code_ast::ParserMode::Auto).unwrap();
    assert_eq!(facts.parser, "oxc_parser");
    assert!(facts.fallback_reason.is_none());

    let names: Vec<&str> = facts.defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"Config"), "defs={names:?}");
    assert!(names.contains(&"Mode"), "defs={names:?}");
    assert!(names.contains(&"runTask"), "defs={names:?}");
    assert!(names.contains(&"Component"), "defs={names:?}");
    assert!(!names.contains(&"fakeFn"), "string leaked into defs: {names:?}");

    assert_eq!(facts.imports, vec!["src/math.ts".to_string()]);
    assert!(facts.calls.iter().any(|(c, t, _, _)| c == "runTask" && t == "calc"), "calls={:?}", facts.calls);
    assert!(facts.calls.iter().any(|(c, t, _, _)| c == "Component" && t == "runTask"), "calls={:?}", facts.calls);
}

#[test]
fn python_ast_extracts_defs_imports_and_calls() {
    let src = "from utils import normalize\n\nclass Worker:\n    async def handle(self, text):\n        \"\"\"def fake_doc(): pass\"\"\"\n        return normalize(text)\n\ndef entry():\n    w = Worker()\n    return w.handle('hi')\n";
    let utils_path = "pkg/utils.py".to_string();
    let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    by_name.insert("utils.py", vec![&utils_path]);

    let facts = code_ast::extract_file("pkg/worker.py", src, &by_name, None, code_ast::ParserMode::Auto).unwrap();
    assert_eq!(facts.parser, "rustpython-parser");
    assert!(facts.fallback_reason.is_none());

    let names: Vec<&str> = facts.defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"Worker"), "defs={names:?}");
    assert!(names.contains(&"handle"), "defs={names:?}");
    assert!(names.contains(&"entry"), "defs={names:?}");
    assert!(!names.contains(&"fake_doc"), "docstring leaked into defs: {names:?}");

    assert_eq!(facts.imports, vec!["pkg/utils.py".to_string()]);
    assert!(facts.calls.iter().any(|(c, t, _, _)| c == "handle" && t == "normalize"), "calls={:?}", facts.calls);
    assert!(facts.calls.iter().any(|(c, t, _, q)| c == "entry" && t == "handle" && q == "w"), "calls={:?}", facts.calls);
}

#[test]
fn python_malformed_file_falls_back_in_auto_and_errors_in_strict() {
    let bad_py = "def broken(\n    pass\n";
    let by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    let auto_facts = code_ast::extract_file("bad.py", bad_py, &by_name, None, code_ast::ParserMode::Auto).unwrap();
    assert_eq!(auto_facts.parser, "scanner");
    assert!(auto_facts.fallback_reason.is_some());

    let strict_res = code_ast::extract_file("bad.py", bad_py, &by_name, None, code_ast::ParserMode::AstStrict);
    assert!(strict_res.is_err(), "ast-strict must reject fatal parse fallback");
}

#[test]
fn migration_v27_to_v28_unchanged_refresh_and_incremental_parity() {
    let tmp = std::env::temp_dir().join(format!("mc_ast_mig_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(tmp.join("src/a.rs"), "pub fn entry() {\n    helper_one();\n}\n").unwrap();
    std::fs::write(tmp.join("src/b.rs"), "pub fn helper_one() {}\npub fn helper_two() {}\n").unwrap();
    std::fs::write(tmp.join("src/c.py"), "def py_main():\n    return py_helper()\ndef py_helper():\n    return 1\n").unwrap();
    std::fs::write(tmp.join("src/d.ts"), "export function tsMain() { return tsHelper(); }\nexport function tsHelper() { return 2; }\n").unwrap();

    let mut conn = db::open_memory().unwrap();
    let proj = make_proj(&conn, "astmig");
    // Simulate legacy v27 store.
    db::meta_set(&conn, &format!("code_version:{}", proj.id), "27").unwrap();
    conn.execute(
        "INSERT INTO code_files(project_id, path, hash, lang, size, mtime) VALUES (?1, 'src/a.rs', X'00', 'rs', 1, 1)",
        [proj.id],
    )
    .unwrap();

    // First index automatically migrates to CODE_VERSION 28 / auto AST.
    let st1 = code::index(&mut conn, proj.id, Path::new(&tmp)).unwrap();
    assert_eq!(st1.files_indexed, 4);
    assert_eq!(st1.by_parser.get("ra_ap_syntax").copied().unwrap_or(0), 2);
    assert_eq!(st1.by_parser.get("rustpython-parser").copied().unwrap_or(0), 1);
    assert_eq!(st1.by_parser.get("oxc_parser").copied().unwrap_or(0), 1);
    assert_eq!(db::meta_get(&conn, &format!("code_version:{}", proj.id)).unwrap().as_deref(), Some("28"));

    // No-change refresh parses zero files.
    let st2 = code::index(&mut conn, proj.id, Path::new(&tmp)).unwrap();
    assert_eq!(st2.files_indexed, 0);
    assert_eq!(st2.files_unchanged, 4);

    // Edit src/a.rs and run incremental `index_paths`.
    std::fs::write(tmp.join("src/a.rs"), "pub fn entry() {\n    // changed\n    helper_two();\n}\n").unwrap();
    let st3 = code::index_paths(&mut conn, proj.id, Path::new(&tmp), &["src/a.rs".to_string()]).unwrap();
    assert_eq!(st3.files_indexed, 1);

    // Compare against clean rebuild on the exact same checkout state.
    let mut clean_conn = db::open_memory().unwrap();
    let clean_proj = make_proj(&clean_conn, "astclean");
    code::index(&mut clean_conn, clean_proj.id, Path::new(&tmp)).unwrap();

    assert_eq!(canonical_defs(&conn, proj.id), canonical_defs(&clean_conn, clean_proj.id));
    assert_eq!(canonical_calls(&conn, proj.id), canonical_calls(&clean_conn, clean_proj.id));

    let _ = std::fs::remove_dir_all(&tmp);
}
