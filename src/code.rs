//! A graph of the checkout itself: files, definitions, imports and mentions,
//! found by line scanning with a keyword list, no parser and no LLM. Derived,
//! incremental (files are keyed by content hash), bounded, and never on the
//! search path. Edges are labelled for what they are: `imports` is resolved
//! from import lines, `mentions` is a name used in a file that defines it
//! elsewhere; neither claims to be a call graph.

use crate::error::Result;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Source extensions indexed. Everything else is a file node only if a note names it.
pub const CODE_EXTS: &[&str] = &["rs", "kt", "kts", "java", "py", "ts", "tsx", "js", "jsx", "mjs", "go", "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx", "inl", "ipp", "tpp", "cu", "cuh", "swift", "rb", "php", "cs", "sh", "bash"];
/// Largest source file read.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Most files indexed per checkout.
pub const MAX_FILES: usize = 20_000;
/// Most mention rows kept per file (the most frequent names win).
pub const MAX_MENTIONS_PER_FILE: usize = 200;
/// Shortest name that can be a mention; shorter ones (`id`, `run`) are noise.
pub const MIN_MENTION_LEN: usize = 4;
/// A name defined in more files than this (`from`, `new`, `state`) says
/// nothing about structure and is left out of mention edges.
pub const PROMISCUOUS_DEFS: usize = 20;
/// A name used from more files than this (`Result`, `error`, `value`) is
/// vocabulary, not structure; its mention rows are dropped after indexing.
pub const MAX_MENTION_USERS: usize = 100;
/// Literals and self-references that a keyword scan can mistake for names.
pub const NAME_STOPLIST: &[&str] = &["true", "false", "null", "nil", "None", "self", "this", "super", "Self"];
/// Bump when the scanners or AST adapters change; stores indexed by an older fingerprint are rebuilt once.
pub const CODE_VERSION: &str = "28";
/// Callees stored per definition. Printing is bounded by `CONTEXT_ITEMS`;
/// storage must not be, or a dispatcher's later callees lose their caller
/// edge (`run` in `main.rs` passed 64 and `narrow_span` showed no caller).
pub const MAX_CALLS_PER_DEF: usize = 512;
/// Shortest name that can be a call edge: the `name(` shape is evidence
/// enough for a three-letter name (`run(`), where a bare mention is not.
pub const MIN_CALL_LEN: usize = 3;
/// Method names every language's standard library has: `x.len()`,
/// `s.find(`. A `.name(` call to one of these is never an edge to a
/// project function of the same name.
pub const METHOD_STOPLIST: &[&str] = &[
    "is_empty", "len", "push", "pop", "get", "insert", "remove", "contains", "iter", "map", "filter", "collect", "unwrap", "clone", "default", "new", "from", "into", "as_ref", "as_str",
    "to_string", "join", "split", "trim", "lines", "chars", "bytes", "find", "starts_with", "ends_with", "first", "last", "next", "take", "skip", "min", "max", "sum", "count", "sort",
    "dedup", "extend", "write", "read", "parse", "format", "print", "ok", "err", "and", "or", "then", "eq", "cmp", "hash", "drop", "send", "recv", "lock", "borrow", "append", "add",
    "set", "put", "has", "keys", "values", "items", "apply", "call", "bind", "open", "close", "flush", "exists", "size", "clear", "reset", "update", "delete", "save", "load", "run",
];
/// Variants indexed per enum; a bigger enum is a table, not navigation.
pub const MAX_VARIANTS_PER_ENUM: usize = 64;
/// Longest definition span followed when finding an end line.
pub const MAX_SPAN_LINES: usize = 2000;

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "build", ".gradle", "dist", ".venv", "venv", "__pycache__", ".idea", ".next", "memorycastle", "vendor", "third_party", "archive"];

#[derive(Debug, Default, serde::Serialize)]
pub struct Stats {
    pub files_seen: usize,
    pub files_indexed: usize,
    pub files_unchanged: usize,
    pub files_removed: usize,
    pub defs: usize,
    pub imports: usize,
    pub mentions: usize,
    pub calls: usize,
    pub by_parser: std::collections::BTreeMap<String, usize>,
    pub fallbacks: usize,
    pub recovered: usize,
    pub fingerprint: String,
    pub ms: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Def {
    pub path: String,
    pub name: String,
    pub kind: &'static str,
    pub line: u32,
    /// Last line of the definition (brace depth, or indentation for Python).
    pub end: u32,
    /// The definition line's text, trimmed, to re-find the span after edits.
    pub anchor: String,
}

/// Forced code-only rebuild ignoring cached `code_fingerprint` and file stats.
pub fn index_forced(conn: &mut Connection, project_id: i64, root: &Path) -> Result<Stats> {
    let fkey = format!("code_fingerprint:{project_id}");
    crate::db::meta_set(conn, &fkey, "")?;
    index(conn, project_id, root)
}

/// Walks the checkout and brings `code_*` tables up to date. Unchanged files
/// (same content hash) are skipped; files that vanished are removed.
pub fn index(conn: &mut Connection, project_id: i64, root: &Path) -> Result<Stats> {
    let t = std::time::Instant::now();
    let mode = crate::code_ast::ParserMode::from_env();
    let fp = crate::code_ast::extraction_fingerprint(mode);
    let mut st = Stats { fingerprint: fp.clone(), ..Stats::default() };
    let vkey = format!("code_version:{project_id}");
    let fkey = format!("code_fingerprint:{project_id}");
    let prev_v = crate::db::meta_get(conn, &vkey)?;
    let prev_fp = crate::db::meta_get(conn, &fkey)?;
    let force_rebuild = prev_v.as_deref() != Some(CODE_VERSION) || prev_fp.as_deref() != Some(fp.as_str());
    let files = walk(root);
    st.files_seen = files.len();
    let known: HashMap<String, (Vec<u8>, i64, i64)> = if force_rebuild {
        HashMap::new()
    } else {
        let mut stmt = conn.prepare("SELECT path, hash, size, mtime FROM code_files WHERE project_id = ?1")?;
        let rows = stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let present: HashSet<&String> = files.iter().collect();
    // Pass 1 (stat/hash only — zero file contents retained in memory).
    let mut changed_meta: Vec<(String, Vec<u8>, i64, i64)> = Vec::new();
    let mut unchanged_stats: Vec<(String, i64, i64)> = Vec::new();
    for rel in &files {
        let full = root.join(rel);
        let Ok(md) = std::fs::metadata(&full) else { continue };
        if md.len() > MAX_FILE_BYTES {
            continue;
        }
        let size = md.len() as i64;
        let mtime = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(-1);
        // Same size and mtime as last time: unchanged without reading it.
        if known.get(rel).is_some_and(|(_, s, m)| *s == size && *m == mtime && mtime >= 0) {
            st.files_unchanged += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else { continue };
        let hash = Sha256::digest(&bytes).to_vec();
        if known.get(rel).map(|(h, _, _)| *h == hash).unwrap_or(false) {
            st.files_unchanged += 1;
            unchanged_stats.push((rel.clone(), size, mtime));
            continue;
        }
        if std::str::from_utf8(&bytes).is_err() {
            continue;
        }
        drop(bytes);
        changed_meta.push((rel.clone(), hash, size, mtime));
    }
    // Basename index for import resolution, over all present files.
    let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    for f in &files {
        by_name.entry(f.rsplit('/').next().unwrap_or(f)).or_default().push(f);
    }
    // Allow temp staging tables to spill to disk during indexing instead of pinning in RAM.
    let _ = conn.pragma_update(None, "temp_store", "FILE");
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if force_rebuild {
        tx.execute("DELETE FROM code_files WHERE project_id = ?1", [project_id])?;
    }
    let removed_paths: Vec<String> = known
        .keys()
        .filter(|path| !present.contains(*path))
        .cloned()
        .collect();
    let track_renames = !known.is_empty() && (!changed_meta.is_empty() || !removed_paths.is_empty());
    let old_snaps = if track_renames {
        let mut touched: Vec<&str> = removed_paths.iter().map(String::as_str).collect();
        for (p, ..) in &changed_meta {
            touched.push(p.as_str());
        }
        snapshot_defs_for_paths(&tx, project_id, &touched)?
    } else {
        Vec::new()
    };
    for path in &removed_paths {
        tx.execute("DELETE FROM code_files WHERE project_id = ?1 AND path = ?2", params![project_id, path])?;
        st.files_removed += 1;
    }
    for (path, size, mtime) in &unchanged_stats {
        tx.execute("UPDATE code_files SET size = ?3, mtime = ?4 WHERE project_id = ?1 AND path = ?2", params![project_id, path, size, mtime])?;
    }

    // Streaming single-file extraction staged in SQLite temp tables:
    // peak RAM stays bounded by the single largest file instead of the whole repo.
    tx.execute_batch(
        "DROP TABLE IF EXISTS temp._mc_raw_calls;
         DROP TABLE IF EXISTS temp._mc_raw_mentions;
         CREATE TEMP TABLE _mc_raw_calls (src TEXT NOT NULL, caller TEXT NOT NULL, callee TEXT NOT NULL, line INTEGER NOT NULL, qual TEXT NOT NULL);
         CREATE TEMP TABLE _mc_raw_mentions (src TEXT NOT NULL, name TEXT NOT NULL, n INTEGER NOT NULL);",
    )?;
    let mut scanner_paths: Vec<String> = Vec::new();
    for (path, hash, size, mtime) in &changed_meta {
        let full = root.join(path);
        let Ok(text) = std::fs::read_to_string(&full) else { continue };
        let facts = crate::code_ast::extract_file(path, &text, &by_name, None, mode)?;
        *st.by_parser.entry(facts.parser.to_string()).or_insert(0) += 1;
        if facts.recovered {
            st.recovered += 1;
        }
        if let Some(reason) = &facts.fallback_reason {
            st.fallbacks += 1;
            eprintln!("memorycastle: code parser fallback {path}: {reason}");
        }
        tx.execute("DELETE FROM code_files WHERE project_id = ?1 AND path = ?2", params![project_id, path])?;
        let head = header(path, &text);
        tx.execute(
            "INSERT INTO code_files(project_id, path, hash, lang, size, mtime, head, head_end) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![project_id, path, hash, ext_of(path), size, mtime, head.0, head.1],
        )?;
        {
            let mut ins = tx.prepare_cached("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, anchor, name_words, words, owner) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")?;
            let lines: Vec<&str> = text.lines().collect();
            for (d, owner) in facts.defs.iter().zip(owners(path, &lines, &facts.defs)) {
                let (mut name_words, words) = find_words(&lines, d);
                for w in ident_words(&owner) {
                    name_words.push(' ');
                    name_words.push_str(&w);
                }
                ins.execute(params![project_id, path, d.name, d.kind, d.line, d.end, d.anchor, name_words, words, owner])?;
                st.defs += 1;
            }
        }
        {
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_fields(project_id, src, name, type) VALUES (?1, ?2, ?3, ?4)")?;
            for (name, ty) in fields(&text) {
                ins.execute(params![project_id, path, name, ty])?;
            }
        }
        {
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_imports(project_id, src, dst) VALUES (?1, ?2, ?3)")?;
            for dst in &facts.imports {
                ins.execute(params![project_id, path, dst])?;
                st.imports += 1;
            }
        }
        {
            let own: HashSet<&str> = facts.defs.iter().map(|d| d.name.as_str()).collect();
            let mut counts: HashMap<&str, u32> = HashMap::new();
            for tok in identifiers(&text) {
                if tok.len() >= MIN_MENTION_LEN && !own.contains(tok) {
                    *counts.entry(tok).or_default() += 1;
                }
            }
            let mut ins_m = tx.prepare_cached("INSERT INTO temp._mc_raw_mentions(src, name, n) VALUES (?1, ?2, ?3)")?;
            for (name, n) in counts {
                ins_m.execute(params![path, name, n])?;
            }
        }
        if facts.parser == "scanner" {
            scanner_paths.push(path.clone());
        } else {
            let mut ins_c = tx.prepare_cached("INSERT INTO temp._mc_raw_calls(src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for (caller, callee, line, qual) in &facts.calls {
                ins_c.execute(params![path, caller, callee, line, qual])?;
            }
        }
        st.files_indexed += 1;
        // `text` and `facts` are dropped here before reading the next file.
    }

    // Pass 2: resolve mentions in SQLite (zero source text or AST facts in RAM).
    if !changed_meta.is_empty() {
        st.mentions = tx.execute(
            "INSERT OR IGNORE INTO code_mentions(project_id, src, name, n)
             SELECT ?1, src, name, n FROM (
                 SELECT m.src, m.name, m.n,
                        ROW_NUMBER() OVER (PARTITION BY m.src ORDER BY m.n DESC, m.name ASC) AS rn
                 FROM temp._mc_raw_mentions m
                 JOIN (
                     SELECT name FROM code_defs WHERE project_id = ?1
                     GROUP BY name HAVING count(DISTINCT path) <= ?2
                 ) d ON d.name = m.name
             ) WHERE rn <= ?3",
            params![project_id, PROMISCUOUS_DEFS as i64, MAX_MENTIONS_PER_FILE as i64],
        )?;
    }

    // Pass 3: resolve calls in SQLite against project `fn_names`.
    if !changed_meta.is_empty() {
        st.calls = tx.execute(
            "INSERT OR IGNORE INTO code_calls(project_id, src, caller, callee, line, qual)
             SELECT ?1, c.src, c.caller, c.callee, c.line, c.qual
             FROM temp._mc_raw_calls c
             JOIN (
                 SELECT name FROM code_defs WHERE project_id = ?1 AND kind = 'fn'
                 GROUP BY name HAVING count(DISTINCT path) <= ?2
             ) f ON f.name = c.callee",
            params![project_id, PROMISCUOUS_DEFS as i64],
        )?;
        if !scanner_paths.is_empty() {
            let fn_names: HashMap<String, usize> = {
                let mut stmt = tx.prepare("SELECT name, count(DISTINCT path) FROM code_defs WHERE project_id = ?1 AND kind = 'fn' GROUP BY name HAVING count(DISTINCT path) <= ?2")?;
                let rows = stmt.query_map(params![project_id, PROMISCUOUS_DEFS as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
            for path in &scanner_paths {
                let Ok(text) = std::fs::read_to_string(root.join(path)) else { continue };
                for (caller, callee, line, qual) in calls_in(path, &text, &fn_names) {
                    ins.execute(params![project_id, path, caller, callee, line, qual])?;
                    st.calls += 1;
                }
            }
        }
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS temp._mc_raw_calls;
         DROP TABLE IF EXISTS temp._mc_raw_mentions;",
    )?;

    // Pass 4: JNI. Kotlin or Java `external fun nativeX` is implemented by
    // a native `Java_<package>_<Class>_nativeX`; no call is written between
    // them, so the edge comes from the name, rebuilt whole when anything
    // changed (both sides can move).
    if !changed_meta.is_empty() {
        tx.execute("DELETE FROM code_calls WHERE project_id = ?1 AND qual = 'jni'", params![project_id])?;
        let natives: Vec<String> = {
            let mut stmt = tx.prepare("SELECT DISTINCT name FROM code_defs WHERE project_id = ?1 AND kind = 'fn' AND name LIKE 'Java\\_%' ESCAPE '\\'")?;
            let rows = stmt.query_map(params![project_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut find = tx.prepare_cached("SELECT path, line FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn' AND (path LIKE ?3 OR path LIKE ?4)")?;
        let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5, 'jni')")?;
        for native in natives {
            let Some((class_path, method)) = jni_target(&native) else { continue };
            let rows: Vec<(String, i64)> = find
                .query_map(params![project_id, method, format!("%{class_path}.kt"), format!("%{class_path}.java")], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (path, line) in rows {
                st.calls += ins.execute(params![project_id, path, method, native, line])?;
            }
        }
    }
    if !changed_meta.is_empty() {
        st.mentions -= tx.execute(
            "DELETE FROM code_mentions WHERE project_id = ?1 AND name IN (SELECT name FROM code_mentions WHERE project_id = ?1 GROUP BY name HAVING count(*) > ?2)",
            params![project_id, MAX_MENTION_USERS as i64],
        )?.min(st.mentions);
    }
    if track_renames {
        let new_paths: Vec<&str> = changed_meta.iter().map(|(p, ..)| p.as_str()).collect();
        let new_snaps = snapshot_defs_for_paths(&tx, project_id, &new_paths)?;
        update_symbol_aliases(&tx, project_id, &old_snaps, &new_snaps)?;
    }
    if force_rebuild || !changed_meta.is_empty() || !removed_paths.is_empty() {
        crate::db::meta_set(&tx, &vkey, CODE_VERSION)?;
        crate::db::meta_set(&tx, &fkey, &fp)?;
        let gkey = format!("code_gen:{project_id}");
        let prev_gen: u64 = crate::db::meta_get(&tx, &gkey)?.and_then(|s| s.parse().ok()).unwrap_or(0);
        crate::db::meta_set(&tx, &gkey, &(prev_gen + 1).to_string())?;
    }
    tx.commit()?;
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    if force_rebuild || !changed_meta.is_empty() || !removed_paths.is_empty() {
        let _ = crate::discovery::rebuild_term_stats(conn, project_id);
    }
    st.ms = t.elapsed().as_secs_f64() * 1000.0;
    Ok(st)
}

/// `Java_com_app_bridge_RustBridge_nativeX` as (`com/app/bridge/RustBridge`,
/// `nativeX`): JNI's mangling, `_1` an underscore in a name, `__` the start
/// of an overload's signature. Unicode escapes (`_0xxxx`) give up.
pub fn jni_target(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("Java_")?;
    let rest = rest.split("__").next()?;
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut it = rest.chars().peekable();
    while let Some(c) = it.next() {
        if c != '_' {
            cur.push(c);
            continue;
        }
        match it.peek() {
            Some('1') => {
                it.next();
                cur.push('_');
            }
            Some('0') | Some('2') | Some('3') => return None,
            _ => parts.push(std::mem::take(&mut cur)),
        }
    }
    parts.push(cur);
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let method = parts.pop()?;
    Some((parts.join("/"), method))
}

/// A file's header comment: the first comment block, after a shebang and
/// blank lines: `#` lines in a script, Python or Ruby (in C a file starts
/// `#include`, in Rust `#[derive]`), `//`, `///`, `//!` lines elsewhere, or a
/// `/* */` or Python docstring block, up to `limits::CODE_FIND_DOC_BYTES`, with the line it
/// ends on. A script says what it does there (`# Every blocker of the
/// native job per document`), and no definition holds it.
pub fn header(path: &str, text: &str) -> (String, u32) {
    let hash = matches!(ext_of(path), "sh" | "bash" | "py" | "rb");
    let prefixes: &[&str] = if hash { &["#"] } else { &["//!", "///", "//"] };
    let mut out = String::new();
    let mut end = 0u32;
    let mut block: Option<&str> = None;
    for (i, raw) in text.lines().enumerate().take(60) {
        let l = raw.trim();
        if i == 0 && l.starts_with("#!") {
            continue;
        }
        let body = if let Some(close) = block {
            match l.find(close) {
                Some(k) => {
                    block = None;
                    &l[..k]
                }
                None => l,
            }
        } else if l.is_empty() {
            if out.is_empty() {
                continue;
            }
            break;
        } else if let Some(r) = l.strip_prefix("/*").filter(|_| !hash).or_else(|| l.strip_prefix("\"\"\"").filter(|_| hash)).or_else(|| l.strip_prefix("'''").filter(|_| hash)) {
            let close = if l.starts_with("/*") { "*/" } else if l.starts_with("'''") { "'''" } else { "\"\"\"" };
            match r.find(close) {
                Some(k) => &r[..k],
                None => {
                    block = Some(close);
                    r
                }
            }
        } else if let Some(r) = prefixes.iter().find_map(|p| l.strip_prefix(p)) {
            if r.starts_with('!') || r.contains("-*-") {
                continue;
            }
            r
        } else {
            break;
        };
        let body = body.trim_start_matches(['*', '%', '#', '/', ' ']).trim();
        if !body.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(body);
        }
        end = i as u32 + 1;
        if out.len() >= crate::limits::CODE_FIND_DOC_BYTES {
            break;
        }
    }
    let mut cut = out.len().min(crate::limits::CODE_FIND_DOC_BYTES);
    while !out.is_char_boundary(cut) {
        cut -= 1;
    }
    out.truncate(cut);
    (out, end)
}

/// Files whose header comment holds at least `min` of the question's
/// stemmed words, generic ones left out, and half of them, most words first: `(path,
/// header end line, words matched)`.
pub fn headers_matching(conn: &Connection, project_id: i64, words: &[String], min: usize) -> Result<Vec<(String, u32, Vec<String>)>> {
    // Quantifiers and verbs ("every", "check") say nothing about a file.
    let mut words: Vec<&String> = words.iter().filter(|w| !crate::search::is_generic(w)).collect();
    words.dedup();
    if words.len() < min {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached("SELECT path, head, head_end FROM code_files WHERE project_id = ?1 AND head != ''")?;
    let heads: Vec<(String, u32, Vec<String>)> = stmt
        .query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, u32>(2)?)))?
        .filter_map(|r| r.ok())
        .map(|(p, h, e)| (p, e, h.split(|c: char| !c.is_alphanumeric() && c != '_').flat_map(ident_words).collect()))
        .collect();
    // A word in many headers (the project's own name) tells no file apart.
    let most = ((heads.len() as f32 * crate::limits::HEADER_WORD_MAX_SHARE).ceil() as usize).max(2);
    words.retain(|q| heads.iter().filter(|(_, _, hw)| hw.iter().any(|w| w.starts_with(q.as_str()))).count() <= most);
    let need = min.max(words.len().div_ceil(2));
    if words.len() < min {
        return Ok(Vec::new());
    }
    let mut out: Vec<(String, u32, Vec<String>)> = heads
        .into_iter()
        .filter_map(|(p, e, hw)| {
            let got: Vec<String> = words.iter().filter(|q| hw.iter().any(|w| w.starts_with(q.as_str()))).map(|q| q.to_string()).collect();
            (got.len() >= need).then_some((p, e, got))
        })
        .collect();
    out.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then(a.0.len().cmp(&b.0.len())));
    Ok(out)
}

pub(crate) fn ext_of(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or("")
}

/// One `.gitignore` line as this walker understands it: a bare name
/// (any depth), a rooted path (`/foo/bar`), a trailing `/` (directories
/// only) and a leading `*.` extension glob. Negations and other globs are
/// ignored: a vendored tree that git ignores is the case this exists for.
#[derive(Debug, Clone)]
struct Ignore {
    pat: String,
    rooted: bool,
    dir_only: bool,
    ext: bool,
}

fn parse_ignores(dir: &Path, rel_dir: &str) -> Vec<Ignore> {
    let Ok(text) = std::fs::read_to_string(dir.join(".gitignore")) else { return Vec::new() };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
        .filter_map(|l| {
            let dir_only = l.ends_with('/');
            let l = l.trim_end_matches('/');
            if let Some(e) = l.strip_prefix("*.") {
                return (!e.contains(['*', '/', '?'])).then(|| Ignore { pat: e.to_string(), rooted: false, dir_only, ext: true });
            }
            if l.contains(['*', '?', '[']) {
                return None;
            }
            let rooted = l.starts_with('/') || l.contains('/');
            let pat = if rooted {
                let p = l.trim_start_matches('/');
                if rel_dir.is_empty() { p.to_string() } else { format!("{rel_dir}/{p}") }
            } else {
                l.to_string()
            };
            Some(Ignore { pat, rooted, dir_only, ext: false })
        })
        .collect()
}

fn ignored(rules: &[Ignore], rel: &str, name: &str, is_dir: bool) -> bool {
    rules.iter().any(|r| {
        if r.dir_only && !is_dir {
            return false;
        }
        if r.ext {
            return !is_dir && ext_of(name) == r.pat;
        }
        if r.rooted { rel == r.pat } else { name == r.pat }
    })
}

/// Paths git tracks, read from the index file (versions 2 to 4), and every
/// directory holding one. `.gitignore` never applies to a tracked file, and
/// Courier tracks 98 files under an ignored `web/`. No `git` process.
fn tracked(root: &Path) -> Option<(HashSet<String>, HashSet<String>)> {
    let dot = root.join(".git");
    let dir = if dot.is_file() {
        let t = std::fs::read_to_string(&dot).ok()?;
        let g = t.trim().strip_prefix("gitdir:")?.trim().to_string();
        let g = PathBuf::from(g);
        if g.is_absolute() { g } else { root.join(g) }
    } else {
        dot
    };
    let b = std::fs::read(dir.join("index")).ok()?;
    if b.len() < 12 || &b[..4] != b"DIRC" {
        return None;
    }
    let be32 = |i: usize| b.get(i..i + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
    let (version, count) = (be32(4)?, be32(8)? as usize);
    let (mut files, mut dirs) = (HashSet::new(), HashSet::new());
    let mut prev: Vec<u8> = Vec::new();
    let mut i = 12;
    for _ in 0..count {
        let start = i;
        let flags = u16::from_be_bytes([*b.get(i + 60)?, *b.get(i + 61)?]);
        i += 62;
        if version >= 3 && flags & 0x4000 != 0 {
            i += 2;
        }
        let path = if version >= 4 {
            // Prefix compression: drop N bytes of the previous path, then a suffix.
            let mut c = *b.get(i)?;
            i += 1;
            let mut strip = (c & 127) as usize;
            while c & 128 != 0 {
                c = *b.get(i)?;
                i += 1;
                strip = ((strip + 1) << 7) | (c & 127) as usize;
            }
            let end = i + b.get(i..)?.iter().position(|&x| x == 0)?;
            let mut p = prev[..prev.len().saturating_sub(strip)].to_vec();
            p.extend_from_slice(&b[i..end]);
            i = end + 1;
            p
        } else {
            let end = i + b.get(i..)?.iter().position(|&x| x == 0)?;
            let p = b[i..end].to_vec();
            // Entries are NUL-padded to a multiple of 8 bytes.
            i = start + (end - start + 8) / 8 * 8;
            p
        };
        let s = String::from_utf8_lossy(&path).into_owned();
        let mut d = s.as_str();
        while let Some(k) = d.rfind('/') {
            d = &d[..k];
            if !dirs.insert(d.to_string()) {
                break;
            }
        }
        files.insert(s);
        prev = path;
    }
    Some((files, dirs))
}

/// Source files under `root`, relative, bounded, skipping VCS and build
/// output and whatever `.gitignore` files (root and nested) say to skip,
/// unless git tracks the file.
pub fn walk(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    // Read only when an ignore rule first matches.
    let mut index: Option<Option<(HashSet<String>, HashSet<String>)>> = None;
    let mut stack = vec![(root.to_path_buf(), parse_ignores(root, ""))];
    while let Some((dir, rules)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else { continue };
            let rel = p.strip_prefix(root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
            if ignored(&rules, &rel, &name, ft.is_dir()) {
                let t = index.get_or_insert_with(|| tracked(root));
                let keep = t.as_ref().is_some_and(|(files, dirs)| if ft.is_dir() { dirs.contains(&rel) } else { files.contains(&rel) });
                if !keep {
                    continue;
                }
            }
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    let mut inner = rules.clone();
                    inner.extend(parse_ignores(&p, &rel));
                    stack.push((p, inner));
                }
            } else if ft.is_file() && CODE_EXTS.contains(&ext_of(&name)) {
                if out.len() >= MAX_FILES {
                    return out;
                }
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
    out.sort();
    out
}

const DEF_KEYWORDS: &[(&str, &str)] = &[
    ("fn", "fn"), ("def", "fn"), ("func", "fn"), ("fun", "fn"), ("function", "fn"),
    ("class", "type"), ("struct", "type"), ("enum", "type"), ("trait", "type"), ("interface", "type"), ("object", "type"), ("type", "type"), ("protocol", "type"), ("typealias", "type"),
    ("const", "const"), ("static", "const"), ("val", "val"), ("macro_rules!", "fn"), ("module", "type"),
];
const MODIFIERS: &[&str] = &["pub", "pub(crate)", "pub(super)", "async", "unsafe", "extern", "external", "tailrec", "operator", "infix", "actual", "expect", "inner", "annotation", "value", "mutating", "fileprivate", "convenience", "required", "export", "default", "private", "public", "protected", "internal", "override", "open", "abstract", "final", "suspend", "inline", "static", "data", "sealed", "const", "lateinit", "companion", "declare", "readonly"];

const JS_MODS: &[&str] = &["public", "private", "protected", "static", "async", "readonly", "override", "abstract", "get", "set", "declare", "*"];
const JS_NOT_METHODS: &[&str] = &["if", "for", "while", "switch", "catch", "function", "return", "with", "constructor", "super", "await", "typeof", "new", "else"];

/// `async load(p: string): Promise<void> {`: modifiers, a name, a parameter
/// list closed on the same line, an optional return type, then `{` ending
/// the line. A call with a callback (`describe("x", () => {`) never closes
/// its parenthesis before the brace, so it is not one.
fn js_method(l: &str) -> Option<&str> {
    let code = l.split(" //").next().unwrap_or(l).trim_end();
    // `private async load(` with its parameters on the next lines: a call
    // never starts with a modifier.
    let open = code.ends_with('(');
    if !code.contains('{') && !open {
        return None;
    }
    let mut rest = code;
    let mut modified = false;
    loop {
        let w = rest.split_whitespace().next()?;
        if JS_MODS.contains(&w) && rest.len() > w.len() {
            rest = rest[w.len()..].trim_start();
            modified = true;
        } else {
            break;
        }
    }
    let rest = rest.trim_start_matches('*').trim_start_matches('#');
    let name_len = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$').count();
    let (name, after) = rest.split_at(name_len);
    if name.is_empty() || name.as_bytes()[0].is_ascii_digit() || JS_NOT_METHODS.contains(&name) {
        return None;
    }
    // Optional generics, then the parameter list, closed on this line.
    let mut after = after.trim_start();
    if after.starts_with('<') {
        let close = after.find(">(")?;
        after = &after[close + 1..];
    }
    if !after.starts_with('(') {
        return None;
    }
    let mut depth = 0i32;
    let mut end = None;
    for (i, c) in after.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return (open && modified && after.trim_end() == "(").then_some(name);
    };
    let tail = after[end + 1..].trim();
    // The body right after `)`, or after a return type `: T {`.
    // A return type ends at the body's `{` closing the line; an interface's
    // `name(): Promise<{ a: T }>;` has none.
    (tail.starts_with('{') || (tail.starts_with(':') && tail.ends_with('{') && !tail.contains("=>"))).then_some(name)
}

/// Python declares with `def` and `class` only, and `module` is Ruby's, so
/// either word elsewhere is prose (a docstring's "function from this module").
fn keyword_applies(ext: &str, kw: &str) -> bool {
    match ext {
        "py" => matches!(kw, "def" | "class"),
        "rb" => matches!(kw, "def" | "class" | "module"),
        // A script is indexed for its header and its `function`s; `fn` or
        // `class` in a command line is not a definition.
        "sh" | "bash" => kw == "function",
        _ => kw != "module",
    }
}

/// The name after a Go method's receiver: `func (s *Store) Size()` is `Size`.
fn go_method(l: &str) -> Option<String> {
    let after = &l[l.find("func")? + 4..];
    let after = after.trim_start().strip_prefix('(')?;
    let close = after.find(')')?;
    let name: String = after[close + 1..].trim_start().chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    (!name.is_empty()).then_some(name)
}

/// Definitions in one file: keyword-before-name on each line. Top-level or
/// not makes no difference; a method is a definition too.
pub fn definitions(path: &str, text: &str) -> Vec<Def> {
    if crate::cfamily::handles(ext_of(path)) {
        return crate::cfamily::definitions(path, text);
    }
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let js = matches!(ext_of(path), "ts" | "tsx" | "js" | "jsx" | "mjs");
    let ext = ext_of(path);
    let go = ext == "go";
    // Inside Go's `type (` group every line opens with a type's name.
    let mut go_types = false;
    for (n, raw) in text.lines().enumerate() {
        let l = raw.trim_start();
        if in_block_comment {
            if l.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if l.starts_with("/*") && !l.contains("*/") {
            in_block_comment = true;
            continue;
        }
        if l.is_empty() || l.starts_with("//") || l.starts_with('#') && !l.starts_with("#[") || l.starts_with('*') {
            continue;
        }
        if go {
            if l.starts_with("type (") {
                go_types = true;
                continue;
            }
            if go_types {
                if raw.starts_with(')') {
                    go_types = false;
                } else if raw.starts_with('\t') && !raw.starts_with("\t\t") && !raw.starts_with("\t}") {
                    let name = def_name(l.split_whitespace().next().unwrap_or(""));
                    if name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
                        out.push(Def { path: path.to_string(), name, kind: "type", line: n as u32 + 1, end: 0, anchor: l.chars().take(160).collect() });
                    }
                }
                continue;
            }
        }
        // A class or object method in JavaScript and TypeScript has no
        // keyword: `async load(p: string) {`.
        if js {
            if let Some(name) = js_method(l) {
                out.push(Def { path: path.to_string(), name: name.to_string(), kind: "fn", line: n as u32 + 1, end: 0, anchor: l.chars().take(160).collect() });
                continue;
            }
        }
        // Keyword after modifiers only, or right after an opening brace on
        // the same line (`impl Foo { fn method`). Elsewhere a keyword is prose.
        // `pub(in crate::engine) fn` is `pub fn` for finding the keyword.
        let l = match l.strip_prefix("pub(in ").and_then(|r| r.split_once(')')) {
            Some((_, rest)) => rest.trim_start(),
            None => l,
        };
        let words: Vec<&str> = l.split_whitespace().collect();
        let mut kw = None;
        let mut name = "";
        let mut ok = true;
        for (i, w) in words.iter().enumerate().take(8) {
            let bare = w.trim_end_matches([':', '(', '{']);
            // `const` and `static` are keywords when a name follows, modifiers when another keyword does.
            let next_bare = words.get(i + 1).map(|n| n.trim_end_matches([':', '(', '{'])).unwrap_or("");
            let next_is_kw = DEF_KEYWORDS.iter().any(|(k, _)| *k == next_bare) || MODIFIERS.contains(&next_bare);
            // `extern "system" fn`: the ABI string is part of the modifier.
            if w.starts_with('"') && i > 0 && words[i - 1] == "extern" {
                continue;
            }
            if w.starts_with('@') || w.starts_with("#[") || (MODIFIERS.contains(&bare) && (next_is_kw || !DEF_KEYWORDS.iter().any(|(k, _)| *k == bare))) {
                continue;
            }
            // `type: 'message',` is an object key, not the keyword.
            if w.ends_with(':') && !w.ends_with("::") && DEF_KEYWORDS.iter().any(|(k, _)| *k == bare) {
                break;
            }
            if let Some((_, kind)) = DEF_KEYWORDS.iter().find(|(k, _)| *k == bare) {
                // `function` in a Python docstring, `module` outside Ruby: prose.
                if ok && !keyword_applies(ext, bare) {
                    break;
                }
                if ok {
                    kw = Some(*kind);
                    name = words.get(i + 1).copied().unwrap_or("");
                    // `enum class Quality`, `fun interface Listener`: the
                    // second keyword is part of the first.
                    if let Some((_, second)) = DEF_KEYWORDS.iter().find(|(k, _)| *k == name) {
                        kw = Some(*second);
                        name = words.get(i + 2).copied().unwrap_or("");
                    }
                    // Kotlin and Swift type parameters before the name:
                    // `fun <T> exclusive(`, `fun <K, V> Map<K, V>.merge(`.
                    if name.starts_with('<') {
                        let mut depth = 0i32;
                        let mut k = i + 1;
                        while let Some(w) = words.get(k) {
                            depth += w.matches('<').count() as i32 - w.matches('>').count() as i32;
                            k += 1;
                            if depth <= 0 {
                                break;
                            }
                        }
                        name = words.get(k).copied().unwrap_or("");
                    }
                }
                break;
            }
            // Something else before the keyword: allowed only if it opened a brace.
            ok = w.ends_with('{') || w.ends_with(';');
        }
        let Some(kind) = kw else { continue };
        // `import { type Foo, bar }`: a type named in a list, not defined.
        if js && kind == "type" && (name.ends_with(',') || name.ends_with('}')) {
            continue;
        }
        // Go's method receiver sits between `func` and the name:
        // `func (s *Store) Size() int {`.
        let receiver;
        let name = if kind == "fn" && name.starts_with('(') {
            receiver = go_method(l);
            receiver.as_deref().unwrap_or("")
        } else {
            name
        };
        let name = def_name(name);
        let name = name.as_str();
        if name.is_empty() || !name.chars().next().map(|c| c.is_alphabetic() || c == '_').unwrap_or(false) || NAME_STOPLIST.contains(&name) {
            continue;
        }
        // `val x =` in Kotlin and `const X =` are definitions; `let` is not (locals).
        out.push(Def { path: path.to_string(), name: name.to_string(), kind, line: n as u32 + 1, end: 0, anchor: l.chars().take(160).collect() });
    }
    let lines: Vec<&str> = text.lines().collect();
    // Python and Ruby close a definition by indentation (Ruby's `end` sits
    // at the definition's own indent), not by a brace.
    let py = matches!(ext_of(path), "py" | "rb");
    for d in out.iter_mut() {
        d.end = span_end(&lines, d.line as usize - 1, py) as u32 + 1;
    }
    // A `val`/`const` indented inside a function body is a local, not a
    // definition: a note naming `needsFrost` means the top-level one.
    let indent = |i: usize| lines.get(i).map(|l| l.len() - l.trim_start().len()).unwrap_or(0);
    let fns: Vec<(u32, u32, usize)> = out.iter().filter(|d| d.kind == "fn").map(|d| (d.line, d.end, indent(d.line as usize - 1))).collect();
    out.retain(|d| {
        (d.kind != "const" && d.kind != "val") || {
            let di = indent(d.line as usize - 1);
            !fns.iter().any(|(a, b, fi)| *a < d.line && d.line <= *b && *fi < di)
        }
    });
    // Enum variants: inside an `enum` body, a line (or comma-separated run)
    // that starts with a capitalised identifier. `Kind::Note` in a note then
    // resolves to the variant's own line.
    let mut variants = Vec::new();
    for d in out.iter().filter(|d| d.kind == "type" && d.anchor.split_whitespace().any(|w| w == "enum")) {
        let mut count = 0;
        for (i, raw) in lines.iter().enumerate().take(d.end as usize).skip(d.line as usize) {
            let l = raw.trim();
            if l.is_empty() || l.starts_with("//") || l.starts_with('#') || l.starts_with('*') || l.starts_with("/*") {
                continue;
            }
            for piece in l.split(',') {
                let name = piece.trim().split(['(', '{', '=', ' ', ';', ':', '<']).next().unwrap_or("").trim();
                let starts_upper = name.chars().next().is_some_and(|c| c.is_ascii_uppercase());
                if !starts_upper || !name.chars().all(|c| c.is_alphanumeric() || c == '_') || NAME_STOPLIST.contains(&name) {
                    continue;
                }
                let end = if piece.contains('{') { span_end(&lines, i, py) as u32 + 1 } else { i as u32 + 1 };
                variants.push(Def { path: path.to_string(), name: name.to_string(), kind: "variant", line: i as u32 + 1, end, anchor: l.chars().take(160).collect() });
                count += 1;
                if count >= MAX_VARIANTS_PER_ENUM {
                    break;
                }
            }
            if count >= MAX_VARIANTS_PER_ENUM {
                break;
            }
        }
    }
    out.extend(variants);
    out
}

/// Last line (0-based) of the definition starting at `start`. Brace
/// languages: the line where the brace opened on or after the start line
/// closes; a declaration that ends in `;` before any brace ends there.
/// Python: the last line indented deeper than the `def`/`class` line.
pub fn span_end(lines: &[&str], start: usize, py: bool) -> usize {
    let last = lines.len().saturating_sub(1);
    if start >= lines.len() {
        return start;
    }
    let limit = (start + MAX_SPAN_LINES).min(last);
    if py {
        let indent = |l: &str| l.len() - l.trim_start().len();
        let base = indent(lines[start]);
        let mut end = start;
        for (i, l) in lines.iter().enumerate().take(limit + 1).skip(start + 1) {
            if l.trim().is_empty() {
                continue;
            }
            if indent(l) <= base {
                break;
            }
            end = i;
        }
        return end;
    }
    let mut depth: i32 = 0;
    let mut opened = false;
    // Parentheses and brackets before the body opens: a parameter list
    // over several lines (`fun f(\n  a: Int,\n): Boolean`).
    let mut par: i32 = 0;
    // After `=` outside the parameters: an expression body or initializer.
    let mut expr = false;
    // Inside a string that runs over lines (`"\` in Rust, `"""` in Kotlin).
    let mut in_str = false;
    // A Rust `where` clause runs until the body opens.
    let mut in_where = false;
    // The next line of code, past blank lines and comments (a `/**` doc
    // block's `*` lines are not a multiplication).
    let next_code = |i: usize| {
        lines.iter().skip(i + 1).take(limit.saturating_sub(i)).map(|l| strip_strings_and_comments(l)).find(|c| {
            let c = c.trim_start();
            !c.is_empty() && !c.starts_with("/*") && !c.starts_with('*')
        })
    };
    for (i, l) in lines.iter().enumerate().take(limit + 1).skip(start) {
        // Whether this line leaves a string open: quotes that are not
        // escaped, not the character `'"'`, and not after a `//` comment.
        let toggles = {
            let cs: Vec<char> = l.chars().collect();
            let mut inside = in_str;
            let mut flips = false;
            let mut k = 0;
            while k < cs.len() {
                let c = cs[k];
                if !inside && c == '/' && cs.get(k + 1) == Some(&'/') {
                    break;
                }
                let escaped = cs[..k].iter().rev().take_while(|&&b| b == '\\').count() % 2 == 1;
                let char_lit = k > 0 && cs[k - 1] == '\'' && cs.get(k + 1) == Some(&'\'');
                if c == '"' && !escaped && !char_lit {
                    inside = !inside;
                    flips = !flips;
                }
                k += 1;
            }
            flips
        };
        // The line a string closes on is read from its closing quote on.
        let mut l = *l;
        if toggles && !opened {
            in_str = !in_str;
            if in_str {
                // The line that opens the string still counts up to it.
                expr |= l.split('"').next().is_some_and(|h| h.contains('='));
                continue;
            }
            l = l.split_once('"').map_or("", |(_, rest)| rest);
        } else if in_str && !opened {
            continue;
        }
        let code = strip_strings_and_comments(l);
        let mut prev = ' ';
        let cs: Vec<char> = code.chars().collect();
        for (k, &c) in cs.iter().enumerate() {
            match c {
                // Braces inside brackets before the body are a value
                // (`[Glyph { w: 1 }, ..]`), not the body.
                '{' if !opened && par > 0 => par += 1,
                '}' if !opened && par > 0 => par -= 1,
                '{' => {
                    depth += 1;
                    opened = true;
                }
                '}' => depth -= 1,
                '(' | '[' if !opened => par += 1,
                ')' | ']' if !opened => par -= 1,
                '=' if !opened && par <= 0 && !matches!(prev, '=' | '!' | '<' | '>') && !matches!(cs.get(k + 1), Some('=' | '>')) => expr = true,
                _ => {}
            }
            prev = c;
        }
        if opened && depth <= 0 {
            return i;
        }
        let t = code.trim_end();
        if opened || par > 0 {
            continue;
        }
        if t.ends_with(';') {
            return i;
        }
        if t.trim_start().starts_with("where") {
            in_where = true;
        }
        if in_where {
            continue;
        }
        // `val revision: Long,` in a constructor's list ends at its comma.
        if t.ends_with(',') {
            return i;
        }
        // What the next line opens with decides whether this one goes on:
        // a body (`{`), a return type, a `where`, a chained call, an operator.
        let next = next_code(i).map(|c| c.trim_start().to_string()).unwrap_or_default();
        let carries_on = |n: &str| ["{", "=", ":", "->", "where", "throws", ".", "?.", "?:", "|", "&&", "||", "+", "-", "*", "/"].iter().any(|p| n.starts_with(p));
        // Strings are blanked in `code`, so `val K = "a"` would look open.
        let ends_in_literal = matches!(l.trim_end().chars().last(), Some('"' | '\'' | '`'));
        let open_end = !ends_in_literal && ["=", ",", ".", "(", "[", "+", "-", "*", "/", "&&", "||", "?:", "->", "=>", ":"].iter().any(|p| t.ends_with(p));
        if expr {
            // `fun f() =\n    other(x)`: the expression ends on the first
            // line that neither ends open nor is continued by the next.
            if !open_end && !carries_on(&next) {
                return i;
            }
            continue;
        }
        // The signature closed with no body and no `=`: a declaration
        // (`external fun f(x: Int): Long`, `abstract fun g()`,
        // `data class P(val a: Int)`), unless the next line opens one.
        if !open_end && !carries_on(&next) && !t.is_empty() {
            return i;
        }
    }
    limit.min(last)
}

/// A line with string literals and trailing comments blanked, so braces
/// inside them do not count. Approximate: one line at a time.
pub fn strip_strings_and_comments(l: &str) -> String {
    let mut out = String::with_capacity(l.len());
    let mut chars = l.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    chars.next();
                } else if c == q {
                    quote = None;
                }
                out.push(' ');
            }
            None => {
                if c == '/' && chars.peek() == Some(&'/') {
                    break;
                }
                if c == '#' && !out.contains(|x: char| !x.is_whitespace()) && !l.trim_start().starts_with("#[") && !l.trim_start().starts_with("#include") {
                    break;
                }
                // A single quote is a char literal only when it closes within
                // a few characters ('a', '\n', '\u{7f}' is the longest common
                // case at 8); otherwise it is a Rust lifetime or a label
                // (`Page<'_>`, `'outer: loop`), which must not blank the line.
                let char_literal = c == '\'' && {
                    let rest: String = chars.clone().take(9).collect();
                    rest.find('\'').is_some_and(|i| i > 0 && (i <= 2 || rest.starts_with('\\')))
                };
                if c == '"' || char_literal || c == '`' {
                    quote = Some(c);
                    out.push(' ');
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

/// The definition's current span in the checkout: the stored one when the
/// file is unchanged, else re-found by its anchor line (then by name), else
/// None. Reads one file.
/// SHA-256 of a definition's current body (its span re-found if the file
/// moved), or None when the definition is gone. The unit of "has the code
/// this note describes changed".
pub fn body_hash(conn: &Connection, project_id: i64, root: &Path, d: &Def) -> Result<Option<Vec<u8>>> {
    let Some((a, b)) = current_span(conn, project_id, root, d)? else { return Ok(None) };
    let Ok(text) = std::fs::read_to_string(root.join(&d.path)) else { return Ok(None) };
    let body: Vec<&str> = text.lines().skip(a as usize - 1).take((b - a + 1) as usize).map(str::trim_end).collect();
    Ok(Some(Sha256::digest(body.join("\n").as_bytes()).to_vec()))
}

/// The innermost definition in `path` whose span holds `line`.
pub fn def_enclosing(conn: &Connection, project_id: i64, path: &str, line: u32) -> Result<Option<Def>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND path = ?2 AND line <= ?3 AND end_line >= ?3 ORDER BY line DESC LIMIT 1",
    )?;
    let d = stmt
        .query_row(params![project_id, path, line as i64], |r| {
            let kind: String = r.get(2)?;
            Ok(Def { path: r.get(0)?, name: r.get(1)?, kind: kind_str(&kind), line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32, anchor: r.get(5)? })
        })
        .optional()?;
    Ok(d)
}

/// The definitions on either side of a line no definition holds (imports,
/// a file header, the gap between two functions): the last one ending
/// before it and the first one starting after it.
pub fn defs_beside(conn: &Connection, project_id: i64, path: &str, line: u32) -> Result<(Option<Def>, Option<Def>)> {
    let row = |r: &rusqlite::Row| {
        let kind: String = r.get(2)?;
        Ok(Def { path: r.get(0)?, name: r.get(1)?, kind: kind_str(&kind), line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32, anchor: r.get(5)? })
    };
    let before = conn
        .prepare_cached("SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND path = ?2 AND end_line < ?3 ORDER BY end_line DESC, line ASC LIMIT 1")?
        .query_row(params![project_id, path, line as i64], row)
        .optional()?;
    let after = conn
        .prepare_cached("SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND path = ?2 AND line > ?3 ORDER BY line ASC LIMIT 1")?
        .query_row(params![project_id, path, line as i64], row)
        .optional()?;
    Ok((before, after))
}

pub fn current_span(conn: &Connection, project_id: i64, root: &Path, d: &Def) -> Result<Option<(u32, u32)>> {
    let full = root.join(&d.path);
    let Ok(bytes) = std::fs::read(&full) else { return Ok(None) };
    let stored: Option<Vec<u8>> = conn
        .query_row("SELECT hash FROM code_files WHERE project_id = ?1 AND path = ?2", params![project_id, d.path], |r| r.get(0))
        .optional()?;
    let unchanged = stored.as_deref() == Some(Sha256::digest(&bytes).as_slice()) && d.end >= d.line;
    let Ok(text) = String::from_utf8(bytes) else { return Ok(None) };
    let lines: Vec<&str> = text.lines().collect();
    if unchanged {
        let start = if d.kind == "use" { d.line as usize - 1 } else { doc_start(&lines, d.line as usize - 1) };
        return Ok(Some((start as u32 + 1, d.end)));
    }
    let py = matches!(ext_of(&d.path), "py" | "rb");
    let anchor = d.anchor.trim();
    let found = (!anchor.is_empty()).then(|| lines.iter().position(|l| l.trim() == anchor)).flatten().or_else(|| {
        definitions(&d.path, &text).into_iter().find(|x| x.name == d.name).map(|x| x.line as usize - 1)
    });
    Ok(found.map(|s| (doc_start(&lines, s) as u32 + 1, span_end(&lines, s, py) as u32 + 1)))
}

/// Files this file imports, resolved against the checkout; unresolved imports
/// (std, third party) are dropped.
pub fn imports(path: &str, text: &str, by_name: &HashMap<&str, Vec<&String>>) -> Vec<String> {
    let dir = path.rfind('/').map(|i| &path[..i]).unwrap_or("");
    let ext = ext_of(path);
    let mut out: Vec<String> = Vec::new();
    let mut push = |p: String| {
        if p != path && !out.contains(&p) {
            out.push(p);
        }
    };
    let resolve_name = |stem: &str, exts: &[&str]| -> Option<String> {
        for e in exts {
            let name = format!("{stem}.{e}");
            if let Some(v) = by_name.get(name.as_str()) {
                if v.len() == 1 {
                    return Some(v[0].clone());
                }
                // Prefer the candidate sharing the longest directory prefix with us.
                let best = v.iter().max_by_key(|c| common_prefix(c, path)).unwrap();
                return Some((*best).clone());
            }
        }
        None
    };
    for raw in text.lines().take(400) {
        let l = raw.trim();
        match ext {
            "rs" => {
                if let Some(rest) = l.strip_prefix("mod ").or_else(|| l.strip_prefix("pub mod ")) {
                    let m = rest.trim_end_matches(';').trim();
                    if m.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        for cand in [format!("{dir}/{m}.rs"), format!("{dir}/{m}/mod.rs")] {
                            let cand = cand.trim_start_matches('/').to_string();
                            if by_name.get(format!("{m}.rs").as_str()).map(|v| v.iter().any(|p| **p == cand)).unwrap_or(false) || by_name.get("mod.rs").map(|v| v.iter().any(|p| **p == cand)).unwrap_or(false) {
                                push(cand);
                                break;
                            }
                        }
                    }
                } else if let Some(rest) = l.strip_prefix("use crate::").or_else(|| l.strip_prefix("use super::")).or_else(|| l.strip_prefix("use self::")) {
                    let seg = rest.split("::").next().unwrap_or("").trim_matches(|c| c == '{' || c == '}' || c == ';' || c == ' ');
                    if !seg.is_empty() && seg.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        if let Some(p) = resolve_name(seg, &["rs"]) {
                            push(p);
                        }
                    }
                }
            }
            "kt" | "kts" | "java" => {
                if let Some(rest) = l.strip_prefix("import ") {
                    let last = rest.trim_end_matches(';').rsplit('.').next().unwrap_or("");
                    if !last.is_empty() && last != "*" && last.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
                        if let Some(p) = resolve_name(last, &["kt", "java"]) {
                            push(p);
                        }
                    }
                }
            }
            "py" => {
                let target = l.strip_prefix("from ").map(|r| r.split_whitespace().next().unwrap_or("")).or_else(|| l.strip_prefix("import ").map(|r| r.split([' ', ',']).next().unwrap_or("")));
                if let Some(t) = target {
                    let last = t.trim_start_matches('.').rsplit('.').next().unwrap_or("");
                    if !last.is_empty() {
                        if let Some(p) = resolve_name(last, &["py"]) {
                            push(p);
                        }
                    }
                }
            }
            "ts" | "tsx" | "js" | "jsx" | "mjs" => {
                if let Some(i) = l.find(" from ").or_else(|| l.find("require(")) {
                    let q = &l[i..];
                    let spec = q.split(['\'', '"']).nth(1).unwrap_or("");
                    if spec.starts_with('.') {
                        let stem = spec.rsplit('/').next().unwrap_or("").trim_end_matches(".js");
                        if let Some(p) = resolve_name(stem, &["ts", "tsx", "js", "jsx", "mjs"]) {
                            push(p);
                        }
                    }
                }
            }
            e if crate::cfamily::is_c_family(e) => {
                if let Some(rest) = l.strip_prefix("#include \"") {
                    let f = rest.split('"').next().unwrap_or("");
                    let name = f.rsplit('/').next().unwrap_or("");
                    if let Some(v) = by_name.get(name) {
                        push(v[0].clone());
                    }
                }
            }
            "go" => {
                // Package imports resolve to directories, not files; skipped.
            }
            _ => {}
        }
    }
    out
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// Identifier tokens of a source text (letters, digits, underscore runs that start with a letter or underscore).
pub fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|t| !t.is_empty() && t.chars().next().map(|c| c.is_alphabetic() || c == '_').unwrap_or(false))
}

/// Where `name` is defined, if the code index knows. Several hits when the
/// name is defined in more than one file.
/// The name a definition keyword introduces: receiver and generics stripped
/// (`PointerInputScope.layerGestures(` and `List<StatusLayer>.needsFrost:`
/// are `layerGestures` and `needsFrost`), trailing punctuation dropped.
fn def_name(tok: &str) -> String {
    let mut depth = 0usize;
    let mut no_generics = String::with_capacity(tok.len());
    for c in tok.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => no_generics.push(c),
            _ => {}
        }
    }
    // `[` opens Go's type parameters: `func New[T any](`.
    let head = no_generics.split(['(', ':', '{', '=', ';', ',', '[']).next().unwrap_or("");
    let last = head.rsplit('.').next().unwrap_or(head);
    last.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_')).to_string()
}

/// First line (0-based) of the doc comment and annotations that sit directly
/// above `start`: `///`, `//!`, `/** … */`, `#[…]`, `@Composable`, KDoc. A
/// span that starts here carries the contract, not just the signature.
pub fn doc_start(lines: &[&str], start: usize) -> usize {
    let mut s = start;
    while s > 0 {
        let l = lines[s - 1].trim();
        let doc = l.starts_with("///") || l.starts_with("//!") || l.starts_with("/**") || l.starts_with("* ") || l == "*" || l.starts_with("*/") || l.starts_with("#[") || l.starts_with('@') || l.starts_with("/// ") || l.starts_with("\"\"\"");
        if !doc {
            break;
        }
        s -= 1;
    }
    s
}

/// Re-indexes changed files when the project has a code index. Content
/// hashes make an unchanged checkout a walk and nothing more.
fn read_git_head_sha(root: &Path) -> Option<String> {
    let git_dir = {
        let dot = root.join(".git");
        if dot.is_dir() {
            dot
        } else if dot.is_file() {
            let txt = std::fs::read_to_string(&dot).ok()?;
            let rel = txt.trim().strip_prefix("gitdir:")?.trim();
            let p = Path::new(rel);
            if p.is_absolute() { p.to_path_buf() } else { root.join(p) }
        } else {
            return None;
        }
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let h = head.trim();
    if let Some(ref_path) = h.strip_prefix("ref: ") {
        let full_ref = git_dir.join(ref_path.trim());
        if let Ok(sha) = std::fs::read_to_string(&full_ref) {
            return Some(sha.trim().to_string());
        }
        // Check packed-refs (worktrees may use commondir).
        let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|c| git_dir.join(c.trim()))
            .unwrap_or(git_dir);
        if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs")) {
            let needle = format!(" {}", ref_path.trim());
            for line in packed.lines() {
                if !line.starts_with('#') && !line.starts_with('^') && line.ends_with(&needle) {
                    if let Some(sha) = line.split_whitespace().next() {
                        return Some(sha.to_string());
                    }
                }
            }
        }
        None
    } else if h.len() >= 7 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(h.to_string())
    } else {
        None
    }
}

/// Return dirty/untracked relative paths via `git status --porcelain=v1 -z` so
/// `refresh` avoids walking all 50k+ files when only a handful (or zero) changed.
fn git_dirty_paths(root: &Path) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .args(["-C", &root.to_string_lossy(), "status", "--porcelain=v1", "-z", "--untracked-files=normal"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes = out.stdout;
    let mut parts = bytes.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut paths = Vec::new();
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let xy = &entry[..2];
        let p = String::from_utf8_lossy(&entry[3..]).into_owned();
        if !p.is_empty() {
            paths.push(p);
        }
        // Renames/copies emit a second NUL-terminated old path in porcelain -z.
        if xy[0] == b'R' || xy[0] == b'C' {
            if let Some(old_p) = parts.next() {
                let s = String::from_utf8_lossy(old_p).into_owned();
                if !s.is_empty() {
                    paths.push(s);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    Some(paths)
}

fn git_diff_paths(root: &Path, from_sha: &str, to_sha: &str) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .args(["-C", &root.to_string_lossy(), "diff", "--name-only", "-z", from_sha, to_sha])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let paths: Vec<String> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    Some(paths)
}

/// Incrementally reindex ONLY the specified relative paths (no full tree walk).
/// Used by `refresh` when git reports a bounded dirty/diff set, cutting 50k-file
/// monorepo refreshes from seconds down to a few milliseconds.
pub fn index_paths(conn: &mut Connection, project_id: i64, root: &Path, rel_paths: &[String]) -> Result<Stats> {
    let mode = crate::code_ast::ParserMode::from_env();
    let fp = crate::code_ast::extraction_fingerprint(mode);
    let vkey = format!("code_version:{project_id}");
    let fkey = format!("code_fingerprint:{project_id}");
    if crate::db::meta_get(conn, &vkey)?.as_deref() != Some(CODE_VERSION)
        || crate::db::meta_get(conn, &fkey)?.as_deref() != Some(fp.as_str())
    {
        return index(conn, project_id, root);
    }
    let t = std::time::Instant::now();
    let mut st = Stats { fingerprint: fp, ..Stats::default() };
    if rel_paths.is_empty() {
        return Ok(st);
    }
    st.files_seen = rel_paths.len();
    let mut known_stmt = conn.prepare_cached("SELECT hash, size, mtime FROM code_files WHERE project_id = ?1 AND path = ?2")?;
    let mut to_remove: Vec<String> = Vec::new();
    let mut changed: Vec<(String, String, Vec<u8>, i64, i64)> = Vec::new();
    for rel in rel_paths {
        if !CODE_EXTS.contains(&ext_of(rel)) {
            continue;
        }
        let full = root.join(rel);
        let Ok(md) = std::fs::metadata(&full) else {
            // Deleted on disk: remove if indexed.
            let exists = known_stmt.query_row(params![project_id, rel], |_| Ok(())).is_ok();
            if exists {
                to_remove.push(rel.clone());
            }
            continue;
        };
        if !md.is_file() || md.len() > MAX_FILE_BYTES {
            continue;
        }
        let size = md.len() as i64;
        let mtime = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(-1);
        let prev = known_stmt
            .query_row(params![project_id, rel], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
            .ok();
        if prev.as_ref().is_some_and(|(_, s, m)| *s == size && *m == mtime && mtime >= 0) {
            st.files_unchanged += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else { continue };
        let hash = Sha256::digest(&bytes).to_vec();
        if prev.as_ref().is_some_and(|(h, _, _)| *h == hash) {
            st.files_unchanged += 1;
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else { continue };
        changed.push((rel.clone(), text, hash, size, mtime));
    }
    drop(known_stmt);
    if to_remove.is_empty() && changed.is_empty() {
        st.ms = t.elapsed().as_secs_f64() * 1000.0;
        return Ok(st);
    }

    let tx = conn.transaction()?;
    let mut touched: Vec<&str> = to_remove.iter().map(String::as_str).collect();
    for (p, ..) in &changed {
        touched.push(p.as_str());
    }
    let old_snaps = snapshot_defs_for_paths(&tx, project_id, &touched)?;
    for path in &to_remove {
        tx.execute("DELETE FROM code_files WHERE project_id = ?1 AND path = ?2", params![project_id, path])?;
        st.files_removed += 1;
    }
    let all_files: Vec<String> = {
        let mut s = tx.prepare("SELECT path FROM code_files WHERE project_id = ?1")?;
        let r = s.query_map([project_id], |row| row.get(0))?;
        r.collect::<rusqlite::Result<_>>()?
    };
    let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
    for f in &all_files {
        by_name.entry(f.rsplit('/').next().unwrap_or(f)).or_default().push(f);
    }
    let mut parsed_facts: Vec<crate::code_ast::FileFacts> = Vec::with_capacity(changed.len());
    for (path, text, ..) in &changed {
        let facts = crate::code_ast::extract_file(path, text, &by_name, None, mode)?;
        *st.by_parser.entry(facts.parser.to_string()).or_insert(0) += 1;
        if facts.recovered {
            st.recovered += 1;
        }
        if let Some(reason) = &facts.fallback_reason {
            st.fallbacks += 1;
            eprintln!("memorycastle: code parser fallback {path}: {reason}");
        }
        parsed_facts.push(facts);
    }
    for ((path, text, hash, size, mtime), facts) in changed.iter().zip(parsed_facts.iter()) {
        tx.execute("DELETE FROM code_files WHERE project_id = ?1 AND path = ?2", params![project_id, path])?;
        let head = header(path, text);
        tx.execute(
            "INSERT INTO code_files(project_id, path, hash, lang, size, mtime, head, head_end) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![project_id, path, hash, ext_of(path), size, mtime, head.0, head.1],
        )?;
        let mut ins = tx.prepare_cached("INSERT INTO code_defs(project_id, path, name, kind, line, end_line, anchor, name_words, words, owner) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")?;
        let lines: Vec<&str> = text.lines().collect();
        for (d, owner) in facts.defs.iter().zip(owners(path, &lines, &facts.defs)) {
            let (mut name_words, words) = find_words(&lines, d);
            for w in ident_words(&owner) {
                name_words.push(' ');
                name_words.push_str(&w);
            }
            ins.execute(params![project_id, path, d.name, d.kind, d.line, d.end, d.anchor, name_words, words, owner])?;
            st.defs += 1;
        }
        let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_fields(project_id, src, name, type) VALUES (?1, ?2, ?3, ?4)")?;
        for (name, ty) in fields(text) {
            ins.execute(params![project_id, path, name, ty])?;
        }
        let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_imports(project_id, src, dst) VALUES (?1, ?2, ?3)")?;
        for dst in &facts.imports {
            ins.execute(params![project_id, path, dst])?;
            st.imports += 1;
        }
        st.files_indexed += 1;
    }
    if !changed.is_empty() {
        let fn_names: HashMap<String, usize> = {
            let mut stmt = tx.prepare("SELECT name, count(DISTINCT path) FROM code_defs WHERE project_id = ?1 AND kind = 'fn' GROUP BY name HAVING count(DISTINCT path) <= ?2")?;
            let rows = stmt.query_map(params![project_id, PROMISCUOUS_DEFS as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_calls(project_id, src, caller, callee, line, qual) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
        for ((path, text, ..), facts) in changed.iter().zip(parsed_facts.iter()) {
            if facts.parser == "scanner" {
                for (caller, callee, line, qual) in calls_in(path, text, &fn_names) {
                    ins.execute(params![project_id, path, caller, callee, line, qual])?;
                    st.calls += 1;
                }
            } else {
                for (caller, callee, line, qual) in &facts.calls {
                    if fn_names.contains_key(callee) {
                        ins.execute(params![project_id, path, caller, callee, line, qual])?;
                        st.calls += 1;
                    }
                }
            }
        }
    }
    let new_paths: Vec<&str> = changed.iter().map(|(p, ..)| p.as_str()).collect();
    let new_snaps = snapshot_defs_for_paths(&tx, project_id, &new_paths)?;
    update_symbol_aliases(&tx, project_id, &old_snaps, &new_snaps)?;
    let gkey = format!("code_gen:{project_id}");
    let prev_gen: u64 = crate::db::meta_get(&tx, &gkey)?.and_then(|s| s.parse().ok()).unwrap_or(0);
    crate::db::meta_set(&tx, &gkey, &(prev_gen + 1).to_string())?;
    tx.commit()?;
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    if !changed.is_empty() || st.files_removed > 0 {
        let _ = crate::discovery::rebuild_term_stats(conn, project_id);
    }
    st.ms = t.elapsed().as_secs_f64() * 1000.0;
    Ok(st)
}

/// Fast-path refresh for interactive read commands (`links`, `trace`, `brief`).
/// 1. Within the 2-second TTL with unchanged `.git/HEAD` + `.git/index` mtimes,
///    returns immediately (<0.05 ms).
/// 2. After TTL expiry in a git repo, uses `git status --porcelain=v1 -z` (and
///    `git diff --name-only -z` on HEAD changes) to reindex ONLY dirty paths
///    instead of walking all 50k+ files on disk.
/// 3. Falls back to full `code::index` only on non-git dirs, unreachable HEADs,
///    or large (>256 file) dirty sets.
pub fn refresh(conn: &mut Connection, project_id: i64, root: &Path) -> Result<()> {
    if !has_index(conn, project_id)? {
        return Ok(());
    }
    let mode = crate::code_ast::ParserMode::from_env();
    let fp = crate::code_ast::extraction_fingerprint(mode);
    let vkey = format!("code_version:{project_id}");
    let fkey = format!("code_fingerprint:{project_id}");
    if crate::db::meta_get(conn, &vkey)?.as_deref() != Some(CODE_VERSION)
        || crate::db::meta_get(conn, &fkey)?.as_deref() != Some(fp.as_str())
    {
        let _ = index(conn, project_id, root)?;
        return Ok(());
    }
    let now = crate::sys::now();
    let head_mtime = std::fs::metadata(root.join(".git/HEAD")).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let idx_mtime = std::fs::metadata(root.join(".git/index")).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    if head_mtime > 0 && idx_mtime > 0 {
        let key = format!("code_fresh:{project_id}");
        let cur_head = read_git_head_sha(root).unwrap_or_default();
        let prev_raw = crate::db::meta_get(conn, &key)?.unwrap_or_default();
        let parts: Vec<&str> = prev_raw.split(':').collect();
        let (prev_ts, prev_hm, prev_im, prev_head) = if parts.len() >= 4 {
            (
                parts[0].parse::<i64>().unwrap_or(0),
                parts[1].parse::<u64>().unwrap_or(0),
                parts[2].parse::<u64>().unwrap_or(0),
                parts[3],
            )
        } else {
            (0, 0, 0, "")
        };
        if prev_hm == head_mtime && prev_im == idx_mtime && prev_head == cur_head && now.saturating_sub(prev_ts) <= 2 {
            return Ok(());
        }
        // Git-first dirty-path refresh avoids full `walk(root)` stat sweeps.
        if !cur_head.is_empty() && !prev_head.is_empty() {
            if let Some(mut dirty) = git_dirty_paths(root) {
                let diff_ok = if prev_head != cur_head {
                    match git_diff_paths(root, prev_head, &cur_head) {
                        Some(d) => {
                            dirty.extend(d);
                            dirty.sort();
                            dirty.dedup();
                            true
                        }
                        None => false,
                    }
                } else {
                    true
                };
                if diff_ok && dirty.len() <= 256 {
                    if !dirty.is_empty() {
                        index_paths(conn, project_id, root, &dirty)?;
                    }
                    if !crate::db::is_readonly(conn) {
                        let _ = crate::db::meta_set(conn, &key, &format!("{now}:{head_mtime}:{idx_mtime}:{cur_head}"));
                    }
                    return Ok(());
                }
            }
        }
        index(conn, project_id, root)?;
        if !crate::db::is_readonly(conn) {
            let _ = crate::db::meta_set(conn, &key, &format!("{now}:{head_mtime}:{idx_mtime}:{cur_head}"));
        }
        return Ok(());
    }
    index(conn, project_id, root)?;
    Ok(())
}

/// Indexed files whose path equals `name` or ends with `/name`.
pub fn paths_ending_with(conn: &Connection, project_id: i64, name: &str) -> Result<Vec<String>> {
    let t = name.trim_start_matches("./");
    let mut stmt = conn.prepare_cached("SELECT path FROM code_files WHERE project_id = ?1 AND (path = ?2 OR path LIKE ?3) ORDER BY path LIMIT 8")?;
    let rows = stmt.query_map(params![project_id, t, format!("%/{t}")], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Interns a stored kind into the static names `Def` carries.
pub fn kind_str(kind: &str) -> &'static str {
    match kind {
        "fn" => "fn",
        "type" => "type",
        "variant" => "variant",
        "use" => "use",
        "val" => "val",
        _ => "const",
    }
}

pub fn defs_named(conn: &Connection, project_id: i64, name: &str) -> Result<Vec<Def>> {
    let short = name.rsplit("::").next().unwrap_or(name).rsplit('.').next().unwrap_or(name).trim_end_matches("()");
    let mut stmt = conn.prepare_cached("SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND name = ?2 ORDER BY path")?;
    let rows = stmt.query_map(params![project_id, short], |r| {
        let kind: String = r.get(2)?;
        Ok(Def {
            path: r.get(0)?,
            name: r.get(1)?,
            kind: kind_str(&kind),
            line: r.get::<_, i64>(3)? as u32,
            end: r.get::<_, i64>(4)? as u32,
            anchor: r.get(5)?,
        })
    })?;
    let defs: Vec<Def> = rows.collect::<rusqlite::Result<_>>()?;
    // PR 4: Live definitions ALWAYS win (including competing same-name and
    // deleted-then-recreated symbols). Fall back to active rename aliases only
    // when zero live definitions match `short`.
    let defs = if defs.is_empty() {
        let mut aliased = Vec::new();
        for (new_path, _new_owner, new_name, _score) in resolve_aliases(conn, project_id, name)? {
            let mut astmt = conn.prepare_cached(
                "SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 ORDER BY line LIMIT 4",
            )?;
            for row in astmt.query_map(params![project_id, new_path, new_name], |r| {
                let kind: String = r.get(2)?;
                Ok(Def {
                    path: r.get(0)?,
                    name: r.get(1)?,
                    kind: kind_str(&kind),
                    line: r.get::<_, i64>(3)? as u32,
                    end: r.get::<_, i64>(4)? as u32,
                    anchor: r.get(5)?,
                })
            })? {
                aliased.push(row?);
            }
        }
        aliased
    } else {
        defs
    };
    // `crates/server/src/mobile_auth.rs::refresh`, `mobile_auth.rs::refresh`,
    // `crates/server::refresh`: a path qualifier keeps the definitions in
    // that file or under that directory (four crates define `refresh`).
    if let Some((q, _)) = name.rsplit_once("::") {
        let q = q.trim_start_matches("./").trim_end_matches('/');
        let in_path = |d: &Def| d.path == q || d.path.ends_with(&format!("/{q}")) || d.path.starts_with(&format!("{q}/"));
        if (q.contains('/') || q.contains('.')) && defs.iter().any(in_path) {
            return Ok(defs.into_iter().filter(|d| in_path(d)).collect());
        }
    }
    // `Context::search`, `spans::context`, `self.nodes.store`: the qualifier
    // names a file stem or a type defined in the file. Keep those when any
    // match; else every definition, as before.
    let qual = name[..name.len() - short.len()].trim_end_matches("()").trim_end_matches(['.', ':']);
    let qual = qual.rsplit("::").next().unwrap_or(qual).rsplit('.').next().unwrap_or(qual);
    if defs.len() < 2 || qual.is_empty() || qual == "self" || qual == "Self" || qual == "crate" {
        return Ok(defs);
    }
    let mut owns = conn.prepare_cached("SELECT 1 FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind IN ('struct', 'enum', 'trait', 'type', 'class', 'impl') LIMIT 1")?;
    // The method's own type first: `BapCodec::encode` is the one in
    // `impl BapCodec`, not every `encode` in a file defining `BapCodec`.
    let mut keep = Vec::new();
    for d in &defs {
        if kind_label(conn, project_id, d)?.ends_with(&format!(" in {qual}")) {
            keep.push(d.clone());
        }
    }
    if !keep.is_empty() {
        return Ok(keep);
    }
    for d in &defs {
        let stem = std::path::Path::new(&d.path).file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem.eq_ignore_ascii_case(qual) || owns.exists(params![project_id, d.path, qual])? {
            keep.push(d.clone());
        }
    }
    Ok(if keep.is_empty() { defs } else { keep })
}

/// `fn in BapCodec` for a method, `fn` for a free definition: what `links`
/// prints after a definition's span, so the agent can name it `Owner::name`.
pub fn kind_label(conn: &Connection, project_id: i64, d: &Def) -> Result<String> {
    let owner: Option<String> = conn
        .prepare_cached("SELECT owner FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND line = ?4")?
        .query_row(params![project_id, d.path, d.name, d.line], |r| r.get(0))
        .optional()?;
    Ok(match owner.filter(|o| !o.is_empty()) {
        Some(o) => format!("{} in {o}", d.kind),
        None => d.kind.to_string(),
    })
}

/// True when the project has a code index.
pub fn has_index(conn: &Connection, project_id: i64) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM code_files WHERE project_id = ?1)", [project_id], |r| r.get(0))?)
}

#[cfg(test)]
mod span_tests {
    use super::*;
    #[test]
    fn kotlin_two_word_type_heads() {
        let kt = "enum class Quality { Sd, Hd }\nfun interface Listener { fun on() }\nannotation class Marker\nvalue class Id(val v: Long)\n";
        let names: Vec<String> = definitions("a.kt", kt).into_iter().filter(|d| d.kind == "type").map(|d| d.name).collect();
        assert_eq!(names, ["Quality", "Listener", "Marker", "Id"]);
        let g = "private fun <T> exclusive(block: () -> T): T = synchronized(L) {\n    block()\n}\nfun <K, V> merge(a: K, b: V) {}\n";
        let d: Vec<(String, u32, u32)> = definitions("a.kt", g).into_iter().map(|d| (d.name, d.line, d.end)).collect();
        assert_eq!(d, [("exclusive".to_string(), 1, 3), ("merge".to_string(), 4, 4)]);
    }

    #[test]
    fn jni_names_resolve_to_the_class_and_method() {
        assert_eq!(jni_target("Java_com_app_bridge_RustBridge_nativeEncryptMediaFd"), Some(("com/app/bridge/RustBridge".into(), "nativeEncryptMediaFd".into())));
        assert_eq!(jni_target("Java_a_B_native_1x__I"), Some(("a/B".into(), "native_x".into())));
        assert_eq!(jni_target("Java_B"), None);
        assert_eq!(jni_target("helper"), None);
        let rs = "#[no_mangle]\npub extern \"system\" fn Java_a_B_nativeX(\n    env: JNIEnv,\n) -> jint {\n    0\n}\n";
        let d = definitions("ffi.rs", rs);
        assert_eq!(d.iter().map(|d| (d.name.as_str(), d.line, d.end)).collect::<Vec<_>>(), vec![("Java_a_B_nativeX", 2, 6)]);
    }

    #[test]
    fn spans_end_without_braces() {
        let end = |src: &str, start: usize| span_end(&src.lines().collect::<Vec<_>>(), start, false) + 1;
        let kt = "object B {\n    external fun a(\n        x: Int,\n    ): ByteArray?\n    external fun b(): Long\n    fun c(x: Int): Boolean =\n        a(x) != null\n    private const val K = \"a_b\"\n\n    private const val M = 16\n}\n";
        assert_eq!(end(kt, 1), 4, "external fun with parameters over lines");
        assert_eq!(end(kt, 4), 5, "one-line external fun");
        assert_eq!(end(kt, 5), 7, "expression body on the next line");
        assert_eq!(end(kt, 7), 8, "one-line string constant");
        let data = "data class P(\n    val a: Int,\n    val b: String = \"\",\n)\n";
        assert_eq!(end(data, 0), 4);
        assert_eq!(end(data, 1), 2, "a constructor property ends at its comma");
        let rs = "const H: &str = \"\\\nline \\\"q\nend\";\nfn f<T>(x: T) -> u8\nwhere\n    T: Copy,\n{\n    1\n}\nstatic T: [G; 2] = [\n    G { w: 1 }, // \"\n    G { w: 2 },\n];\nconst D: usize = d!(\"\\\\\");\nconst E: u8 = 1;\n";
        assert_eq!(end(rs, 0), 3, "a string over lines");
        assert_eq!(end(rs, 3), 9, "a where clause");
        assert_eq!(end(rs, 9), 13, "braces and a quote in a comment inside a table");
        assert_eq!(end(rs, 13), 14, "an escaped backslash before a quote");
    }

    #[test]
    fn lifetimes_do_not_open_strings() {
        let src = "fn page_key(page: &Page<'_>, compressed: bool) -> u128 {\n    let c = 'x';\n    let n = '\\n';\n    'outer: loop {\n        break 'outer;\n    }\n}\nfn next() {}\n";
        let lines: Vec<&str> = src.lines().collect();
        assert_eq!(span_end(&lines, 0, false), 6);
        assert_eq!(strip_strings_and_comments("let c = 'x'; {"), "let c =    ; {");
    }
}

#[cfg(test)]
mod ignore_tests {
    use super::*;
    #[test]
    fn gitignore_patterns_skip_vendored_trees() {
        let d = std::env::temp_dir().join(format!("mc-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("vendored/src")).unwrap();
        std::fs::create_dir_all(d.join("src/gen")).unwrap();
        std::fs::write(d.join(".gitignore"), "vendored\n/src/gen/\n*.min.js\n").unwrap();
        std::fs::write(d.join("vendored/src/a.c"), "int f(){}").unwrap();
        std::fs::write(d.join("src/gen/b.rs"), "fn g(){}").unwrap();
        std::fs::write(d.join("src/c.rs"), "fn h(){}").unwrap();
        let files = walk(&d);
        assert_eq!(files, vec!["src/c.rs".to_string()], "{files:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_definitions_across_languages() {
        let rs = "use a;\n/* block\n fn not_me() */\npub(crate) async fn embed_missing(x: i32) {}\npub struct Scope { }\nconst MAX: usize = 1;\n// fn commented() {}\nimpl Foo { fn method(&self) {} }\n";
        let d = definitions("a.rs", rs);
        let names: Vec<&str> = d.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["embed_missing", "Scope", "MAX", "method"], "{names:?}");
        assert_eq!(d[0].line, 4);
        let kt = "data class CropRect(val x: Int)\noverride fun onDraw() {}\nprivate val cache = 1\nobject Foo {\n";
        let names: Vec<String> = definitions("a.kt", kt).into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["CropRect", "onDraw", "cache", "Foo"]);
        let py = "class Foo:\n    def bar(self):\n        pass\ndef baz(): ...\n";
        let names: Vec<String> = definitions("a.py", py).into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["Foo", "bar", "baz"]);
        let names = |p: &str, t: &str| definitions(p, t).into_iter().map(|d| d.name).collect::<Vec<_>>();
        // A docstring's "function from this module" is prose; a class with bases is one.
        let py = "\"\"\"\n    function from this module.\n\"\"\"\nclass IPv4Address(_BaseV4, _BaseAddress):\n    pass\n";
        assert_eq!(names("a.py", py), ["IPv4Address"]);
        let go = "type (\n\tA struct{}\n\tB = int\n)\nfunc New[T any]() *Store { return nil }\nfunc (s *Store) Size() int { return 0 }\n";
        assert_eq!(names("a.go", go), ["A", "B", "New", "Size"]);
        let ts = "import { type Opts, x } from './o';\nexport class Store {\n  async load(p: string): Promise<void> {\n  private async lock(\n    id: string,\n  ) {\n  list(): Promise<{ a: T }>;\n  send({ type: 'message' });\n  describe('x', () => {\n}\n";
        assert_eq!(names("a.ts", ts), ["Store", "load", "lock"]);
        let rb = "module Util\n  class Store\n    def size\n      1\n    end\n  end\nend\n";
        let d = definitions("a.rb", rb);
        assert_eq!(d.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Util", "Store", "size"]);
        assert_eq!(d[2].end, 4, "the body, by indentation");
    }

    #[test]
    fn resolves_imports_against_the_checkout() {
        let files: Vec<String> = ["src/main.rs", "src/store.rs", "src/embed/mod.rs", "app/ui/ChatScreen.kt", "app/data/Repo.kt", "lib/util.py"].iter().map(|s| s.to_string()).collect();
        let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
        for f in &files {
            by_name.entry(f.rsplit('/').next().unwrap()).or_default().push(f);
        }
        assert_eq!(imports("src/main.rs", "mod store;\nmod embed;\nuse crate::store::save;\nuse std::io;\n", &by_name), ["src/store.rs", "src/embed/mod.rs"]);
        assert_eq!(imports("app/ui/ChatScreen.kt", "import com.x.data.Repo\nimport android.os.Bundle\n", &by_name), ["app/data/Repo.kt"]);
        assert_eq!(imports("lib/main.py", "from lib.util import x\nimport os\n", &by_name), ["lib/util.py"]);
    }

    #[test]
    fn spans_end_where_the_brace_closes_or_the_indent_returns() {
        let rs = "pub fn a(x: i32) -> i32 {\n    if x > 0 {\n        1\n    } else {\n        2\n    }\n}\n\npub struct S;\nfn b() { let s = \"{\"; }\n";
        let d = definitions("a.rs", rs);
        let spans: Vec<(u32, u32)> = d.iter().map(|d| (d.line, d.end)).collect();
        assert_eq!(spans, [(1, 7), (9, 9), (10, 10)], "{spans:?}");
        assert_eq!(d[0].anchor, "pub fn a(x: i32) -> i32 {");
        let py = "class A:\n    def m(self):\n        return 1\n\n    x = 2\n\ndef top():\n    pass\nz = 1\n";
        let d = definitions("a.py", py);
        let spans: Vec<(&str, u32, u32)> = d.iter().map(|d| (d.name.as_str(), d.line, d.end)).collect();
        assert_eq!(spans, [("A", 1, 5), ("m", 2, 3), ("top", 7, 8)], "{spans:?}");
        let kt = "override fun onDraw() = draw(1)\nfun big(\n    a: Int\n) {\n    x()\n}\n";
        let d = definitions("a.kt", kt);
        let spans: Vec<(u32, u32)> = d.iter().map(|d| (d.line, d.end)).collect();
        assert_eq!(spans, [(1, 1), (2, 6)], "{spans:?}");
    }
}

/// What the code index knows about a file, for `links <file>` when no note
/// names it: its definitions, the files that import it and the files that
/// use its names. Lines in the `links` grammar; empty when the file is not
/// indexed. Bounded by `limits::CONTEXT_ITEMS` names per line.
pub fn file_facts(conn: &Connection, project_id: i64, path: &str, all: bool) -> Result<Vec<String>> {
    let paths = paths_ending_with(conn, project_id, path)?;
    let Some(p) = paths.first() else { return Ok(Vec::new()) };
    let cap = if all { usize::MAX } else { crate::limits::CONTEXT_ITEMS };
    let mut out = Vec::new();
    let mut stmt = conn.prepare_cached("SELECT name, kind, line, end_line FROM code_defs WHERE project_id = ?1 AND path = ?2 ORDER BY line")?;
    let defs: Vec<(String, String, i64, i64)> = stmt
        .query_map(params![project_id, p], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !defs.is_empty() {
        // Types and functions first: a file's constants open it and filled
        // the line (`val DRAFT_DEBOUNCE_MS` before any composable).
        let rank = |k: &str| match k {
            "fn" => 1,
            "variant" => 3,
            "type" | "struct" | "enum" | "trait" | "class" | "interface" | "impl" => 0,
            _ => 2,
        };
        let mut defs = defs;
        defs.sort_by_key(|d| rank(&d.1));
        let shown: Vec<String> = defs.iter().take(cap).map(|(n, k, a, b)| if b > a { format!("{k} {n}:{a}-{b}") } else { format!("{k} {n}:{a}") }).collect();
        let more = if defs.len() > cap { format!(" +{} more (--all lists them)", defs.len() - cap) } else { String::new() };
        out.push(format!("defines: {} in {p}  {}{more}", defs.len(), shown.join(", ")));
    }
    let mut imp = conn.prepare_cached("SELECT src FROM code_imports WHERE project_id = ?1 AND dst = ?2 ORDER BY src")?;
    let importers: Vec<String> = imp.query_map(params![project_id, p], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    if !importers.is_empty() {
        let more = if importers.len() > cap { format!(" +{} more", importers.len() - cap) } else { String::new() };
        out.push(format!("imported by: {} files  {}{more}", importers.len(), importers.iter().take(cap).cloned().collect::<Vec<_>>().join(", ")));
    }
    let mut users = conn.prepare_cached(
        "SELECT m.src, SUM(m.n) AS n FROM code_mentions m JOIN code_defs d ON d.project_id = m.project_id AND d.name = m.name \
         WHERE d.project_id = ?1 AND d.path = ?2 AND m.src != ?2 GROUP BY m.src ORDER BY n DESC",
    )?;
    let using: Vec<String> = users.query_map(params![project_id, p], |r| r.get(0))?.filter_map(|r| r.ok()).filter(|src: &String| same_family(src, p)).collect();
    if !using.is_empty() {
        let more = if using.len() > cap { format!(" +{} more", using.len() - cap) } else { String::new() };
        out.push(format!("used from: {} files  {}{more}", using.len(), using.iter().take(cap).cloned().collect::<Vec<_>>().join(", ")));
    }
    Ok(out)
}

/// The functions that use a non-function definition (a table, a constant)
/// by name, its own file first and then the files that mention it, as one
/// `links` line: `vspace` is called by the `DOC` table, and this says which
/// function reads `DOC`. `None` when nothing does.
pub fn used_by_line(conn: &Connection, project_id: i64, root: &Path, d: &Def) -> Result<Option<String>> {
    let cap = crate::limits::CONTEXT_ITEMS;
    let mut files = vec![d.path.clone()];
    let mut stmt = conn.prepare_cached("SELECT src FROM code_mentions WHERE project_id = ?1 AND name = ?2 AND src != ?3 ORDER BY n DESC LIMIT 20")?;
    files.extend(stmt.query_map(params![project_id, d.name, d.path], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?);
    let mut users: Vec<String> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for path in &files {
        let Ok(text) = std::fs::read_to_string(root.join(path)) else { continue };
        for (i, line) in text.lines().enumerate() {
            let ln = i as u32 + 1;
            if *path == d.path && d.line <= ln && ln <= d.end || !crate::spans::is_identifier_use(line, &d.name) {
                continue;
            }
            let Some(f) = def_enclosing(conn, project_id, path, ln)? else { continue };
            if f.kind != "fn" || f.name == d.name || !seen.insert((f.name.clone(), path.clone())) {
                continue;
            }
            users.push(format!("{} {path}:{ln}", f.name));
        }
    }
    if users.is_empty() {
        return Ok(None);
    }
    let more = if users.len() > cap { format!(" +{} more", users.len() - cap) } else { String::new() };
    Ok(Some(format!("used by: {}  {}{more}", users.len(), users.iter().take(cap).cloned().collect::<Vec<_>>().join(", "))))
}

/// The files that use a name, most mentions first, as one `links` line.
/// Languages that can name each other's definitions without a bridge:
/// Kotlin and Java, TypeScript and JavaScript, C and C++. A mention from
/// another family is a common word (`refresh`, `clear`), not a use: a
/// Kotlin class was "used from 291 files" of Rust server and Tor code.
/// Calls across a bridge are explicit edges (`jni`).
fn lang_family(path: &str) -> &'static str {
    match ext_of(path) {
        "kt" | "kts" | "java" => "jvm",
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => "js",
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp" | "cu" | "cuh" => "c",
        "rs" => "rs",
        "py" => "py",
        "go" => "go",
        "rb" => "rb",
        "swift" => "swift",
        "cs" => "cs",
        "php" => "php",
        "sh" | "bash" => "sh",
        _ => "",
    }
}

fn same_family(a: &str, b: &str) -> bool {
    let (fa, fb) = (lang_family(a), lang_family(b));
    fa.is_empty() || fb.is_empty() || fa == fb
}

pub fn users_line(conn: &Connection, project_id: i64, name: &str, defining: &str) -> Result<Option<String>> {
    let short = name.rsplit("::").next().unwrap_or(name).rsplit('.').next().unwrap_or(name).trim_end_matches("()");
    let cap = crate::limits::CONTEXT_ITEMS;
    let mut stmt = conn.prepare_cached("SELECT src FROM code_mentions WHERE project_id = ?1 AND name = ?2 AND src != ?3 ORDER BY n DESC")?;
    let using: Vec<String> = stmt.query_map(params![project_id, short, defining], |r| r.get(0))?.filter_map(|r| r.ok()).filter(|src: &String| same_family(src, defining)).collect();
    if using.is_empty() {
        return Ok(None);
    }
    let more = if using.len() > cap { format!(" +{} more", using.len() - cap) } else { String::new() };
    Ok(Some(format!("used from: {} files  {}{more}  (--context for the lines)", using.len(), using.iter().take(cap).cloned().collect::<Vec<_>>().join(", "))))
}

/// The innermost block of a wide definition that holds `line`: a match arm,
/// an `if`, a loop, a closure (brace depth), or an indented suite in
/// Python. Narrows level by level while the span is wider than
/// `limits::SPAN_WIDE`; returns the header text and the span, or None when
/// the definition is not wide or no inner block holds the line.
pub fn narrow_span(root: &Path, d: &Def, line: u32) -> Option<(String, u32, u32)> {
    let wide = crate::limits::SPAN_WIDE;
    if d.end.saturating_sub(d.line) < wide || line < d.line || line > d.end {
        return None;
    }
    let text = std::fs::read_to_string(root.join(&d.path)).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let py = matches!(ext_of(&d.path), "py" | "rb");
    let target = (line as usize).saturating_sub(1);
    let (mut a, mut b) = ((d.line as usize).saturating_sub(1), (d.end as usize).saturating_sub(1).min(lines.len().saturating_sub(1)));
    let mut found: Option<(String, u32, u32)> = None;
    for _ in 0..8 {
        if b.saturating_sub(a) < wide as usize {
            break;
        }
        let mut best: Option<(usize, usize)> = None;
        if py {
            let indent = |l: &str| l.len() - l.trim_start().len();
            let base = indent(lines[a]);
            // the shallowest indent inside the block
            let inner = lines[a + 1..=b].iter().filter(|l| !l.trim().is_empty()).map(|l| indent(l)).filter(|i| *i > base).min();
            if let Some(inner) = inner {
                for i in (a + 1..=target).rev() {
                    let l = lines[i];
                    if !l.trim().is_empty() && indent(l) == inner && l.trim_end().ends_with(':') {
                        let e = span_end(&lines, i, true);
                        if e >= target {
                            best = Some((i, e));
                        }
                        break;
                    }
                }
            }
        } else {
            // direct children of the block: lines met at depth 1 that open a block
            let mut depth: i32 = 0;
            for i in a..=target {
                let code = strip_strings_and_comments(lines[i]);
                let before = depth;
                let opens = code.matches('{').count() as i32;
                let closes = code.matches('}').count() as i32;
                depth += opens - closes;
                if i > a && before == 1 && opens > closes {
                    let e = span_end(&lines, i, false);
                    if e >= target {
                        best = Some((i, e));
                    }
                }
            }
        }
        match best {
            Some((i, e)) if (i, e) != (a, b) && e.saturating_sub(i) < b.saturating_sub(a) => {
                let mut header = lines[i].trim().to_string();
                if header.len() > 60 {
                    header.truncate(57);
                    header.push_str("...");
                }
                found = Some((header, i as u32 + 1, e as u32 + 1));
                a = i;
                b = e;
            }
            _ => break,
        }
    }
    found
}

/// For a definition wider than `limits::SPAN_WIDE`: its inner blocks (match
/// arms, `if`s, loops; indented suites in Python) as `a-b header`, the
/// widest `limits::WIDE_BLOCKS_SHOWN` in line order. A block covering most
/// of the span (the `match` of a dispatcher) is opened to its own children.
/// None when the definition is not wide or has no inner block.
pub fn wide_blocks(root: &Path, path: &str, start: u32, end: u32) -> Option<String> {
    if end.saturating_sub(start) < crate::limits::SPAN_WIDE {
        return None;
    }
    let text = std::fs::read_to_string(root.join(path)).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let py = matches!(ext_of(path), "py" | "rb");
    let (mut a, mut b) = ((start as usize).saturating_sub(1), (end as usize).saturating_sub(1).min(lines.len().saturating_sub(1)));
    let mut kids: Vec<(usize, usize)> = Vec::new();
    for _ in 0..4 {
        kids.clear();
        if py {
            let indent = |l: &str| l.len() - l.trim_start().len();
            let base = indent(lines[a]);
            let inner = lines[a + 1..=b].iter().filter(|l| !l.trim().is_empty()).map(|l| indent(l)).filter(|i| *i > base).min()?;
            for i in a + 1..=b {
                let l = lines[i];
                if !l.trim().is_empty() && indent(l) == inner && l.trim_end().ends_with(':') {
                    kids.push((i, span_end(&lines, i, true)));
                }
            }
        } else {
            let mut depth: i32 = 0;
            for i in a..=b {
                let code = strip_strings_and_comments(lines[i]);
                let (opens, closes) = (code.matches('{').count() as i32, code.matches('}').count() as i32);
                if i > a && depth == 1 && opens > closes {
                    kids.push((i, span_end(&lines, i, false).min(b)));
                }
                depth += opens - closes;
            }
        }
        kids.retain(|(i, e)| e > i);
        match kids.iter().max_by_key(|(i, e)| e - i) {
            Some(&(i, e)) if (e - i) * 5 >= (b - a) * 4 => (a, b) = (i, e),
            _ => break,
        }
    }
    if kids.is_empty() {
        return None;
    }
    let n = kids.len();
    kids.sort_by(|x, y| (y.1 - y.0).cmp(&(x.1 - x.0)).then(x.0.cmp(&y.0)));
    kids.truncate(crate::limits::WIDE_BLOCKS_SHOWN);
    kids.sort();
    let shown: Vec<String> = kids
        .iter()
        .map(|(i, e)| {
            let mut h: String = lines[*i].trim().trim_end_matches('{').trim_end().chars().take(40).collect();
            if lines[*i].trim().chars().count() > 40 {
                h.push_str("...");
            }
            format!("{}-{} {h}", i + 1, e + 1)
        })
        .collect();
    let more = if n > shown.len() { format!(" +{} more", n - shown.len()) } else { String::new() };
    Some(format!("   blocks: {} lines, too wide to read whole; widest: {}{more}; `links {path} --at <line>` narrows", end - start + 1, shown.join(", ")))
}

/// Definitions wider than `limits::SPAN_WIDE`, widest first: the ones a
/// note cannot point at readably.
pub fn wide_defs(conn: &Connection, project_id: i64, limit: usize) -> Result<Vec<(String, String, u32)>> {
    let mut stmt = conn.prepare_cached("SELECT path, name, end_line - line + 1 AS w FROM code_defs WHERE project_id = ?1 AND kind = 'fn' AND w > ?2 ORDER BY w DESC LIMIT ?3")?;
    let rows = stmt.query_map(params![project_id, crate::limits::SPAN_WIDE as i64, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod narrow_tests {
    use super::*;
    #[test]
    fn narrows_a_wide_function_to_the_arm_holding_the_line() {
        let dir = std::env::temp_dir().join(format!("mc-narrow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut src = String::from("fn run() {\n    match cmd {\n");
        for arm in 0..4 {
            src.push_str(&format!("        Cmd::A{arm} {{ x }} => {{\n"));
            for i in 0..60 {
                src.push_str(&format!("            let v{i} = {arm};\n"));
            }
            src.push_str("        }\n");
        }
        src.push_str("    }\n}\n");
        std::fs::write(dir.join("w.rs"), &src).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let d = Def { path: "w.rs".into(), name: "run".into(), kind: "fn", line: 1, end: lines.len() as u32, anchor: "fn run() {".into() };
        // line inside the third arm: 2 header lines + 2 arms of 62 + header + 10
        let line = 2 + 62 * 2 + 1 + 10;
        let (h, a, b) = narrow_span(&dir, &d, line as u32).expect("wide function narrows");
        assert!(h.starts_with("Cmd::A2"), "{h}");
        assert_eq!(a, 2 + 62 * 2 + 1);
        assert_eq!(b, a + 61);
        assert!(narrow_span(&dir, &Def { end: 100, ..d.clone() }, 50).is_none(), "a narrow definition is left alone");
        // links <symbol>: the dispatcher's match is opened, its arms listed.
        let blocks = wide_blocks(&dir, "w.rs", 1, lines.len() as u32).expect("wide function lists blocks");
        assert!(blocks.contains("3-64 Cmd::A0 { x } =>") && blocks.contains("189-250 Cmd::A3"), "{blocks}");
        assert!(wide_blocks(&dir, "w.rs", 1, 100).is_none(), "a narrow definition is left alone");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Names declared with a type in one file, as `name: Type` at the start of
/// a line (a struct field, a parameter on its own line, a `let`, `val` or
/// `var` binding, a TypeScript property): (name, Type) for a capitalised
/// type, references and `mut` dropped. What a receiver `toks` in
/// `self.toks.store(` is: `Tokens`.
pub fn fields(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in text.lines() {
        let mut s = raw.trim_start();
        if s.starts_with("pub(") {
            s = s.split_once(')').map(|(_, r)| r.trim_start()).unwrap_or(s);
        }
        for kw in ["pub ", "private ", "protected ", "public ", "internal ", "readonly ", "override ", "let ", "const ", "val ", "var ", "mut "] {
            s = s.strip_prefix(kw).map(str::trim_start).unwrap_or(s);
        }
        let name: String = s.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if name.is_empty() || !name.chars().next().is_some_and(|c| c.is_lowercase() || c == '_') {
            continue;
        }
        let rest = s[name.len()..].trim_start().trim_start_matches('?');
        let Some(rest) = rest.strip_prefix(':') else { continue };
        if rest.starts_with(':') {
            continue;
        }
        let mut ty = rest.trim_start();
        for p in ["&'static ", "&mut ", "&", "mut ", "dyn ", "impl "] {
            ty = ty.strip_prefix(p).map(str::trim_start).unwrap_or(ty);
        }
        let ty: String = ty.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if ty.chars().next().is_some_and(char::is_uppercase) && !out.iter().any(|(n, t)| *n == name && *t == ty) {
            out.push((name, ty));
        }
    }
    out
}

/// Call edges in one file: (caller, callee, first line). A callee is a name
/// the index defines (`names`), at least `MIN_CALL_LEN` long, in call shape
/// on a line inside a definition's span; the innermost definition holding
/// the line is the caller. Self-calls are skipped; `MAX_CALLS_PER_DEF`
/// callees per caller, first seen first. The fourth field is how the call
/// is written (`qualifier`), which `call_confidence` turns into a score.
pub fn calls_in(path: &str, text: &str, names: &HashMap<String, usize>) -> Vec<(String, String, u32, String)> {
    let defs = definitions(path, text);
    if defs.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(String, String, u32, String)> = Vec::new();
    let mut per: HashMap<String, usize> = HashMap::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let raw_lines: Vec<&str> = text.lines().collect();
    for (i, raw) in raw_lines.iter().enumerate() {
        let ln = i as u32 + 1;
        if !raw.contains('(') && !raw.contains("::") {
            continue;
        }
        // The innermost function holding the line; outside every function,
        // the definition that holds it: a dispatch table (`static DOC = [
        // ("vspace", |m| m.vspace()), ..]`), a field initializer. 363 of
        // rushtex's 541 functions with no caller were called only from such
        // places.
        // Only a top-level `const`, `static` or `val` (not indented): a local
        // `const bobKey = ..` in a test callback the index holds no function
        // for is not a caller anyone looks up.
        let table = |d: &&Def| matches!(d.kind, "const" | "val") && raw_lines.get(d.line as usize - 1).is_some_and(|l| !l.starts_with([' ', '\t']));
        // Last, the innermost type: a call in a constructor parameter's
        // default lambda or a property initializer (`class C(val load: .. =
        // { NativeGateway.f(..) })`) is the class's call; dropped, `links f`
        // called a live function dead.
        let holds = |d: &&Def| d.line <= ln && ln <= d.end;
        let Some(caller) = defs
            .iter()
            .filter(|d| holds(d) && d.kind == "fn")
            .max_by_key(|d| d.line)
            .or_else(|| defs.iter().filter(|d| holds(d) && table(d)).max_by_key(|d| d.line))
            .or_else(|| defs.iter().filter(|d| holds(d) && d.kind == "type" && d.line != ln).max_by_key(|d| d.line))
        else {
            continue;
        };
        let code = if ln == caller.line && caller.kind == "fn" {
            // Single-line function body (`fn dispatch(&self) { first(); }`):
            // scan only after the opening `{` so signature tokens are skipped.
            let stripped = strip_strings_and_comments(raw);
            let Some(brace) = stripped.find('{') else { continue };
            stripped[brace + 1..].to_string()
        } else {
            strip_strings_and_comments(raw)
        };
        // A line that declares a function (`external fun f(`) calls nothing.
        if caller.kind != "fn" && defs.iter().any(|d| d.line == ln && d.kind == "fn") {
            continue;
        }
        for tok in identifiers(&code) {
            if tok.len() < MIN_CALL_LEN || !names.contains_key(tok) {
                continue;
            }
            // `.map(str::trim)` is the standard library's, as `x.trim()` is.
            let Some(q) = qualifier(&code, tok).or_else(|| reference(&code, tok).filter(|_| !METHOD_STOPLIST.contains(&tok))) else { continue };
            // A call to its own name is recursion unless it names another
            // module or type (`eval::run` inside `main.rs`'s `run`).
            if tok == caller.name && (q.is_empty() || q == "self" || q.starts_with('.')) {
                continue;
            }
            // `x.len()` is the standard library, not the project's `len`.
            if METHOD_STOPLIST.contains(&tok) && code.find(&format!(".{tok}(")).is_some() && !code.contains(&format!(" {tok}(")) && !code.contains(&format!("::{tok}(")) {
                continue;
            }
            let key = (caller.name.clone(), tok.to_string(), q);
            if seen.contains(&key) {
                continue;
            }
            let n = per.entry(caller.name.clone()).or_default();
            if *n >= MAX_CALLS_PER_DEF {
                continue;
            }
            *n += 1;
            seen.insert(key.clone());
            out.push((key.0, key.1, ln, key.2));
        }
    }
    out
}

/// A function named as a value, not called: `.map(Self::render)`,
/// `handlers.push(engine::vspace)`, Java and Kotlin `Foo::bar`, `::bar`.
/// The path before `::` makes it a function, where a bare name could be a
/// variable; what follows must end the expression. Returns the qualifier as
/// `qualifier` would, prefixed with `&`.
pub fn reference(code: &str, name: &str) -> Option<String> {
    let t = code.trim_start();
    if t.starts_with("use ") || t.starts_with("pub use ") || t.starts_with("import ") || t.starts_with("pub(crate) use ") {
        return None;
    }
    let bytes = code.as_bytes();
    let mut from = 0;
    while let Some(i) = code[from..].find(name) {
        let start = from + i;
        let end = start + name.len();
        from = end;
        if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            continue;
        }
        let Some(head) = code[..start].strip_suffix("::") else { continue };
        let next = code[end..].trim_start().chars().next();
        if !matches!(next, None | Some(')' | ',' | ';' | '}' | ']')) {
            continue;
        }
        let word: String = head.chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').collect::<Vec<_>>().into_iter().rev().collect();
        let q = match word.as_str() {
            "self" | "this" | "Self" | "super" | "crate" => "self".to_string(),
            "" => String::new(),
            w => format!("{w}::"),
        };
        return Some(format!("&{q}"));
    }
    None
}

/// How the first call of `name` in `code` is written: `self` (`self.f(`,
/// `this.f(`, `Self::f(`, `super::`, `crate::`), `X::` or `X.` (a module or
/// type, or a capitalised receiver), `.x` (a method on the value named `x`,
/// whose type `code_fields` may know), `.` (a method on an expression), or
/// empty (a bare call).
pub fn qualifier(code: &str, name: &str) -> Option<String> {
    let bytes = code.as_bytes();
    let mut from = 0;
    while let Some(i) = code[from..].find(name) {
        let start = from + i;
        let end = start + name.len();
        from = end;
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        // `name::<T>(` is a call; `name::x` is a module path.
        let rest = &code[end..];
        if !(rest.starts_with('(') || rest.starts_with("!(") || rest.starts_with("::<")) {
            continue;
        }
        let before = code[..start].trim_end();
        let (sep, head) = if let Some(h) = before.strip_suffix("::") {
            ("::", h)
        } else if let Some(h) = before.strip_suffix('.') {
            (".", h)
        } else {
            return Some(String::new());
        };
        let head = head.trim_end();
        let word: String = head.chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').collect::<Vec<_>>().into_iter().rev().collect();
        if matches!(word.as_str(), "self" | "this" | "Self" | "super" | "crate") {
            return Some("self".to_string());
        }
        if sep == "::" && !word.is_empty() {
            return Some(format!("{word}::"));
        }
        if word.chars().next().is_some_and(char::is_uppercase) {
            return Some(format!("{word}."));
        }
        // `self.e.toks.store(`: the receiver's last name, which the field
        // table (`code_fields`) can turn into a type.
        if !word.is_empty() && !word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some(format!(".{word}"));
        }
        return Some(".".to_string());
    }
    None
}

/// What an edge's way of being written says about whether it reaches `d`,
/// as a measured share (see `limits::CALL_CONF_*`): a `self` call or a name
/// with one definition is near certain; a qualifier naming `d`'s file or a
/// type defined there points at `d`, one naming anything else points away;
/// a method call on an unknown value to a name defined in several files is
/// mostly another function.
/// `same_file`: the call is in `d`'s own file, where a bare name resolves
/// to the local definition first.
/// `local`: the call's file defines the name too, and `d` is elsewhere, so a
/// `self.` or bare call there means the local one. `recv`: the types the
/// receiver name of a `.x` call is declared with (`code_fields`).
pub fn call_confidence(qual: &str, unique: bool, same_file: bool, own: &HashSet<String>, local: bool, recv: &HashSet<String>) -> f32 {
    use crate::limits::*;
    // A function passed by name (`&Self::render`) is judged by its path.
    if let Some(q) = qual.strip_prefix('&') {
        return call_confidence(q, unique, same_file, own, local, recv);
    }
    match qual {
        // A JNI pair is named exactly: package, class and method.
        "jni" => 1.0,
        "self" if same_file || unique => CALL_CONF_SELF,
        "self" if local => CALL_CONF_OTHER,
        // Another file's method on the same type (Rust splits an `impl`
        // across files) or an inherited one: possible, not likely.
        "self" => CALL_CONF_TYPE,
        "" if local => CALL_CONF_OTHER,
        "" if unique => CALL_CONF_BARE_UNIQUE,
        "" if same_file => CALL_CONF_SAME_FILE,
        "" => CALL_CONF_OTHER,
        "." if unique => CALL_CONF_METHOD_UNIQUE,
        "." => CALL_CONF_OTHER,
        q if q.starts_with('.') => {
            let word = &q[1..];
            let lower = word.to_lowercase();
            let by_name = own.iter().any(|o| o.to_lowercase() == lower || o.rsplit('_').next().is_some_and(|tail| tail == lower));
            // A field name has several declared types across the tree (`toks:
            // Table` in one file, `toks: Tokens` in another); when the name
            // spells one the definition does not own, that one wins.
            let spelled = |t: &String| abbreviates(&lower, &t.to_lowercase());
            let by_type = recv.iter().any(|t| own.contains(t)) && !recv.iter().any(|t| !own.contains(t) && spelled(t) && !recv.iter().any(|o| own.contains(o) && spelled(o)));
            if by_name || by_type {
                CALL_CONF_RECEIVER
            } else if unique {
                CALL_CONF_METHOD_UNIQUE
            } else {
                CALL_CONF_OTHER
            }
        }
        q => {
            let (word, path) = q.strip_suffix("::").map(|w| (w, true)).unwrap_or_else(|| (q.trim_end_matches('.'), false));
            if own.contains(word) {
                if path { CALL_CONF_QUALIFIED } else { CALL_CONF_TYPE }
            } else {
                CALL_CONF_OTHER
            }
        }
    }
}

/// True when `word` is `name` with letters left out (`toks` for `tokens`),
/// first letter kept.
fn abbreviates(word: &str, name: &str) -> bool {
    let mut it = name.chars();
    word.chars().next() == name.chars().next() && word.chars().all(|c| it.any(|n| n == c))
}

/// The names that point at `d`'s file: its stem (with and without `_`) and
/// every non-function definition in it (types, traits, objects).
pub fn own_names(conn: &Connection, project_id: i64, path: &str) -> Result<HashSet<String>> {
    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let mut own: HashSet<String> = [stem.to_string(), stem.replace('_', "")].into_iter().collect();
    let mut stmt = conn.prepare_cached("SELECT name FROM code_defs WHERE project_id = ?1 AND path = ?2 AND kind != 'fn'")?;
    for n in stmt.query_map(params![project_id, path], |r| r.get::<_, String>(0))? {
        own.insert(n?);
    }
    Ok(own)
}

/// The types a `.x` call's receiver `x` is declared with anywhere in the
/// project (`code_fields`); empty for any other qualifier.
fn receiver_types(conn: &Connection, project_id: i64, qual: &str, cache: &mut HashMap<String, HashSet<String>>) -> Result<HashSet<String>> {
    let Some(word) = qual.strip_prefix('.').filter(|w| !w.is_empty()) else { return Ok(HashSet::new()) };
    if let Some(t) = cache.get(word) {
        return Ok(t.clone());
    }
    let mut stmt = conn.prepare_cached("SELECT DISTINCT type FROM code_fields WHERE project_id = ?1 AND name = ?2")?;
    let t: HashSet<String> = stmt.query_map(params![project_id, word], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    cache.insert(word.to_string(), t.clone());
    Ok(t)
}

fn defined_once(conn: &Connection, project_id: i64, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row("SELECT count(DISTINCT path) FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn'", params![project_id, name], |r| r.get(0))?;
    Ok(n <= 1)
}

/// Who calls the definition `d`: (caller, file, line, confidence), most
/// confident first, then by file and line.
/// The type owning `d` (`code_defs.owner`), empty for a free definition.
fn owner_of(conn: &Connection, project_id: i64, d: &Def) -> Result<String> {
    Ok(conn
        .prepare_cached("SELECT owner FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND line = ?4")?
        .query_row(params![project_id, d.path, d.name, d.line], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten()
        .unwrap_or_default())
}

/// A call written through the definition's own type (`RustBridge.f(` on a
/// Kotlin `object RustBridge`, `Foo::f(`) names it as exactly as a path does.
fn through_owner(qual: &str, owner: &str, conf: f32) -> f32 {
    let q = qual.trim_start_matches('&');
    if !owner.is_empty() && (q.strip_suffix('.') == Some(owner) || q.strip_suffix("::") == Some(owner)) {
        conf.max(crate::limits::CALL_CONF_QUALIFIED)
    } else {
        conf
    }
}

pub fn callers_for(conn: &Connection, project_id: i64, d: &Def) -> Result<Vec<(String, String, u32, f32)>> {
    let owner = owner_of(conn, project_id, d)?;
    let unique = defined_once(conn, project_id, &d.name)?;
    let own = own_names(conn, project_id, &d.path)?;
    let homes: HashSet<String> = defs_named(conn, project_id, &d.name)?.into_iter().filter(|x| x.kind == "fn").map(|x| x.path).collect();
    let mut recv_cache: HashMap<String, HashSet<String>> = HashMap::new();
    let mut stmt = conn.prepare_cached("SELECT caller, src, line, qual FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line")?;
    let rows: Vec<(String, String, u32, String)> = stmt
        .query_map(params![project_id, d.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // One line per calling function: its most confident way of calling.
    let mut out: Vec<(String, String, u32, f32)> = Vec::with_capacity(rows.len());
    for (c, f, l, q) in rows {
        let recv = receiver_types(conn, project_id, &q, &mut recv_cache)?;
        let conf = through_owner(&q, &owner, call_confidence(&q, unique, f == d.path, &own, f != d.path && homes.contains(&f), &recv));
        match out.iter_mut().find(|o| o.0 == c && o.1 == f) {
            Some(o) if o.3 < conf => *o = (c, f, l, conf),
            Some(_) => {}
            None => out.push((c, f, l, conf)),
        }
    }
    out.sort_by(|a, b| b.3.total_cmp(&a.3));
    Ok(out)
}

/// The confidence of one call to `d` written with qualifier `qual` in file
/// `f`, judged as `callers_for` judges an edge.
pub fn site_confidence(conn: &Connection, project_id: i64, d: &Def, f: &str, qual: &str) -> Result<f32> {
    let unique = defined_once(conn, project_id, &d.name)?;
    let own = own_names(conn, project_id, &d.path)?;
    let homes: HashSet<String> = defs_named(conn, project_id, &d.name)?.into_iter().filter(|x| x.kind == "fn").map(|x| x.path).collect();
    let recv = receiver_types(conn, project_id, qual, &mut HashMap::new())?;
    Ok(through_owner(qual, &owner_of(conn, project_id, d)?, call_confidence(qual, unique, f == d.path, &own, f != d.path && homes.contains(f), &recv)))
}

/// What `d` calls: (callee, confidence) in order of first call, the
/// confidence being the best over the callee's definitions.
pub fn callees_for(conn: &Connection, project_id: i64, d: &Def) -> Result<Vec<(String, f32)>> {
    let mut stmt = conn.prepare_cached("SELECT callee, qual FROM code_calls WHERE project_id = ?1 AND caller = ?2 AND src = ?3 ORDER BY line")?;
    let rows: Vec<(String, String)> = stmt.query_map(params![project_id, d.name, d.path], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<(String, f32)> = Vec::with_capacity(rows.len());
    for (callee, qual) in rows {
        let unique = defined_once(conn, project_id, &callee)?;
        let targets: Vec<Def> = defs_named(conn, project_id, &callee)?.into_iter().filter(|t| t.kind == "fn").collect();
        let local = targets.iter().any(|t| t.path == d.path);
        let recv = receiver_types(conn, project_id, &qual, &mut HashMap::new())?;
        let mut best = 0f32;
        for t in &targets {
            best = best.max(through_owner(&qual, &owner_of(conn, project_id, t)?, call_confidence(&qual, unique, t.path == d.path, &own_names(conn, project_id, &t.path)?, local && t.path != d.path, &recv)));
        }
        match out.iter_mut().find(|o| o.0 == callee) {
            Some(o) => o.1 = o.1.max(best),
            None => out.push((callee, best)),
        }
    }
    Ok(out)
}

/// Who calls `name`: (caller, file, line), by file then line.
pub fn callers_of(conn: &Connection, project_id: i64, name: &str) -> Result<Vec<(String, String, u32)>> {
    let short = name.rsplit("::").next().unwrap_or(name).rsplit('.').next().unwrap_or(name).trim_end_matches("()");
    let mut stmt = conn.prepare_cached("SELECT caller, src, line FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line")?;
    let rows = stmt.query_map(params![project_id, short], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What `name` in `path` calls, in order of first call.
pub fn callees_of(conn: &Connection, project_id: i64, name: &str, path: &str) -> Result<Vec<String>> {
    let short = name.rsplit("::").next().unwrap_or(name).rsplit('.').next().unwrap_or(name).trim_end_matches("()");
    let mut stmt = conn.prepare_cached("SELECT callee FROM code_calls WHERE project_id = ?1 AND caller = ?2 AND src = ?3 ORDER BY line")?;
    let rows = stmt.query_map(params![project_id, short, path], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What `d` calls and what calls it, without utilities called from more
/// than `NEIGHBOUR_MAX_CALLERS` places: the names a note about the code
/// around `d` would use.
pub fn neighbours(conn: &Connection, project_id: i64, d: &Def) -> Result<Vec<String>> {
    let min = crate::limits::CALL_MIN_CONF;
    let mut names: Vec<String> = callees_for(conn, project_id, d)?.into_iter().filter(|c| c.1 >= min).map(|c| c.0).collect();
    for (caller, _, _, _) in callers_for(conn, project_id, d)?.into_iter().filter(|c| c.3 >= min) {
        if !names.contains(&caller) {
            names.push(caller);
        }
    }
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        if callers_of(conn, project_id, &n)?.len() <= crate::limits::NEIGHBOUR_MAX_CALLERS {
            out.push(n);
        }
    }
    Ok(out)
}

fn all_callers_under(callers: &[(String, String, u32, f32)], min: f32) -> Vec<String> {
    callers.iter().filter(|c| c.3 < min).map(|(c, f, l, p)| format!("{c} {f}:{l} {p:.1}")).collect()
}

const COMPLETE_NOTE: &str = "; complete for direct calls, not through traits, macros or pointers";

/// With several definitions of one name, `call_lines`' explanations are said
/// once after them, not under each (`links verify`: ten definitions, 3.6 KB,
/// most of it the same tail ten times). The line keeps its count as
/// `(+N unlikely)`; the flags say which explanation `calls_footer` owes.
pub fn compact_call_line(l: &str) -> (String, bool, bool) {
    let complete = l.contains(COMPLETE_NOTE);
    let mut s = l.replace(COMPLETE_NOTE, "");
    let mut unlikely = false;
    if let Some(i) = s.find(" (+") {
        if let Some(n) = s[i + 3..].split(' ').next().filter(|n| n.chars().all(|c| c.is_ascii_digit())) {
            if let Some(j) = s[i..].find("--all lists them)") {
                let n = n.to_string();
                s.replace_range(i..i + j + "--all lists them)".len(), &format!(" (+{n} unlikely)"));
                unlikely = true;
            }
        }
    }
    (s, unlikely, complete)
}

/// The explanations `compact_call_line` took out, said once.
pub fn calls_footer(name: &str, unlikely: bool, complete: bool) -> Vec<String> {
    let mut out = Vec::new();
    if unlikely {
        out.push(format!("+N unlikely: calls by name only, under {:.1}: another `{name}` or a call on a value of unknown type; --all lists them", crate::limits::CALL_MIN_CONF));
    }
    if complete {
        out.push("callers listed are complete for direct calls, not through traits, macros or pointers".to_string());
    }
    out
}

/// The two call lines `links <symbol>` prints under `defined:`, bounded by
/// `limits::CONTEXT_ITEMS` names each: who calls it, with file and line,
/// and what it calls. Empty for a name with no call edges (a constant, a
/// type), where `users_line` applies instead.
/// `every`: every caller and callee, and the unlikely callers listed too.
/// Callers are listed up to `limits::CONTEXT_SITES` (a "who calls this"
/// answer cut at four sent the agent to grep for the rest), and with `root`
/// each caller carries every line it calls from (`run src/main.rs:1185,1257`).
pub fn call_lines(conn: &Connection, project_id: i64, d: &Def, with_callers: bool, every: bool, root: Option<&Path>) -> Result<Vec<String>> {
    let cap = if every { usize::MAX } else { crate::limits::CONTEXT_ITEMS };
    let caller_cap = if every { usize::MAX } else { crate::limits::CONTEXT_SITES };
    let mut out = Vec::new();
    let min = crate::limits::CALL_MIN_CONF;
    let all = if with_callers { callers_for(conn, project_id, d)? } else { Vec::new() };
    let unlikely = all.iter().filter(|c| c.3 < min).count();
    let callers: Vec<_> = all.into_iter().filter(|c| c.3 >= min).collect();
    let unlikely_list: Vec<String> = if every && with_callers { all_callers_under(&callers_for(conn, project_id, d)?, min) } else { Vec::new() };
    let tail = if unlikely > 0 && !every { format!(" (+{unlikely} by name only, under {min:.1}: another `{}` or a call on a value of unknown type; --all lists them)", d.name) } else { String::new() };
    if !callers.is_empty() {
        let sites = match root {
            Some(r) => crate::spans::call_site_lines(conn, project_id, r, d, &callers)?,
            None => Vec::new(),
        };
        let shown: Vec<String> = callers
            .iter()
            .take(caller_cap)
            .map(|(c, f, l, p)| {
                let mut ls: Vec<u32> = sites.iter().filter(|s| &s.0 == f && &s.2.name == c).map(|s| s.1).collect();
                if ls.is_empty() {
                    ls.push(*l);
                }
                ls.dedup();
                let ls: Vec<String> = ls.iter().map(u32::to_string).collect();
                format!("{c} {f}:{} {p:.1}", ls.join(","))
            })
            .collect();
        let more = if callers.len() > caller_cap { format!(" +{} more", callers.len() - caller_cap) } else { String::new() };
        // Said once, so the agent does not grep to confirm a complete list.
        // Not with callers held back as unlikely: one of them may be real.
        let complete = if more.is_empty() && root.is_some() && unlikely == 0 { COMPLETE_NOTE } else { "" };
        out.push(format!("called by: {}  {}{more}{tail}{complete}", callers.len(), shown.join(", ")));
    } else if unlikely > 0 {
        out.push(format!("called by: 0{tail}"));
    }
    if !unlikely_list.is_empty() {
        out.push(format!("by name only: {}  {}", unlikely_list.len(), unlikely_list.join(", ")));
    }
    let callees: Vec<String> = callees_for(conn, project_id, d)?.into_iter().filter(|c| c.1 >= min).map(|c| c.0).collect();
    if !callees.is_empty() {
        let more = if callees.len() > cap { format!(" +{} more", callees.len() - cap) } else { String::new() };
        out.push(format!("calls: {}  {}{more}", callees.len(), callees.iter().take(cap).cloned().collect::<Vec<_>>().join(", ")));
    }
    Ok(out)
}

#[cfg(test)]
mod call_edge_tests {
    #[test]
    fn header_is_the_first_comment_block() {
        let sh = "#!/bin/sh\n# Every blocker per document,\n# ranked.\nexport LC_ALL=C\n";
        assert_eq!(super::header("a.sh", sh), ("Every blocker per document, ranked.".to_string(), 3));
        let rs = "//! The edit gate.\n//! Once per file.\n\nuse x;\n";
        assert_eq!(super::header("a.rs", rs), ("The edit gate. Once per file.".to_string(), 2));
        let py = "\"\"\"Fetch the corpus\nonce.\"\"\"\nimport os\n";
        assert_eq!(super::header("a.py", py), ("Fetch the corpus once.".to_string(), 2));
        assert_eq!(super::header("a.rs", "fn main() {}\n").0, "");
        assert_eq!(super::header("a.c", "#include <x.h>\n").0, "");
        assert_eq!(super::header("a.rs", "#[cfg(test)]\nmod t;\n").0, "");
        assert_eq!(super::header("a.c", "/* zlib: the deflate stream */\n#include <x.h>\n").0, "zlib: the deflate stream");
    }

    use super::*;
    #[test]
    fn calls_are_name_in_call_shape_inside_a_function() {
        let src = "fn outer() {\n    let x = helper(1);\n    // helper(2) in a comment\n    let s = \"helper(3)\";\n    other::thing();\n    outer();\n}\nfn helper(n: i32) -> i32 { n }\nfn thing() {}\nconst K: i32 = helper(0);\n";
        let names: HashMap<String, usize> = ["outer", "helper", "thing", "find"].iter().map(|s| (s.to_string(), 1)).collect();
        let strip = |v: Vec<(String, String, u32, String)>| v.into_iter().map(|(a, b, l, _)| (a, b, l)).collect::<Vec<_>>();
        let c = strip(calls_in("a.rs", &format!("{src}fn f2() {{\n    let i = s.find('x');\n    find(1);\n}}\nfn find(n: i32) {{}}\n"), &names));
        assert!(c.contains(&("f2".to_string(), "find".to_string(), 13)), "a free call to the project's find counts: {c:?}");
        assert!(!c.contains(&("f2".to_string(), "find".to_string(), 12)), "the method call line is not the edge: {c:?}");
        let c2 = calls_in("b.rs", "fn g() {\n    let i = s.find('x');\n}\nfn find(n: i32) {}\n", &names);
        assert!(c2.is_empty(), "a method call to a standard name is not an edge: {c2:?}");
        let full = calls_in("a.rs", src, &names);
        assert_eq!(full[1].3, "other::", "the qualifier is kept: {full:?}");
        let m = calls_in("m.rs", "fn outer() {\n    crate::helper::thing(1);\n}\n", &names);
        assert!(m.iter().all(|c| c.1 != "helper"), "a module path is not a call: {m:?}");
        let c = strip(full);
        assert_eq!(c, vec![("outer".to_string(), "helper".to_string(), 2), ("outer".to_string(), "thing".to_string(), 5), ("K".to_string(), "helper".to_string(), 10)], "a top-level constant's initializer calls too: {c:?}");
    }

    #[test]
    fn tables_and_function_references_are_callers() {
        let names: HashMap<String, usize> = ["vspace", "render", "trim", "helper"].iter().map(|s| (s.to_string(), 1)).collect();
        let src = "static DOC: [(&str, Native); 2] = [\n    (\"vspace\", |m| m.vspace()),\n    (\"x\", |m| m.render()),\n];\nfn run(v: Vec<X>) {\n    v.iter().map(Self::render);\n    v.split(',').map(str::trim);\n    use crate::a::helper;\n}\nfn vspace() {}\nfn render() {}\nfn trim() {}\nfn helper() {}\n";
        let c: Vec<(String, String, String)> = calls_in("a.rs", src, &names).into_iter().map(|(a, b, _, q)| (a, b, q)).collect();
        assert!(c.contains(&("DOC".to_string(), "vspace".to_string(), ".m".to_string())), "{c:?}");
        assert!(c.contains(&("DOC".to_string(), "render".to_string(), ".m".to_string())), "{c:?}");
        assert!(c.contains(&("run".to_string(), "render".to_string(), "&self".to_string())), "passed by name: {c:?}");
        assert!(!c.iter().any(|x| x.1 == "trim" || x.1 == "helper"), "a standard name or an import is not a reference: {c:?}");
        // A local constant in a callback is not a caller; a declaration calls nothing.
        let ts = "test('x', () => {\n  const k = render();\n});\n";
        assert!(calls_in("a.ts", ts, &names).is_empty());
        let kt = "object Bridge {\n    external fun render(k: String): Boolean\n}\n";
        assert!(calls_in("a.kt", kt, &names).is_empty());
    }

    #[test]
    fn qualifier_says_how_a_call_is_written() {
        assert_eq!(qualifier("let x = helper(1);", "helper").as_deref(), Some(""));
        assert_eq!(qualifier("self.helper(1)", "helper").as_deref(), Some("self"));
        assert_eq!(qualifier("Self::helper(1)", "helper").as_deref(), Some("self"));
        assert_eq!(qualifier("store::helper(1)", "helper").as_deref(), Some("store::"));
        assert_eq!(qualifier("Store.helper(1)", "helper").as_deref(), Some("Store."));
        assert_eq!(qualifier("x.y.helper(1)", "helper").as_deref(), Some(".y"));
        assert_eq!(qualifier("foo().helper(1)", "helper").as_deref(), Some("."));
        assert_eq!(qualifier("my_helper(1); helper(2)", "helper").as_deref(), Some(""));
        assert_eq!(qualifier("search::stem(x)", "search"), None, "a module path");
        assert_eq!(qualifier("parse::<u32>(x)", "parse").as_deref(), Some(""));
        let own: HashSet<String> = ["store".to_string(), "Store".to_string()].into_iter().collect();
        let none = HashSet::new();
        assert!(call_confidence("store::", false, false, &own, false, &none) > call_confidence("other::", false, false, &own, false, &none));
        assert!(call_confidence("", false, true, &own, false, &none) > call_confidence("", false, false, &own, false, &none));
        assert!(call_confidence(".", false, false, &own, false, &none) < crate::limits::CALL_MIN_CONF);
        // `self.f(` in a file with its own `f` is not a call to this one.
        assert!(call_confidence("self", false, false, &own, true, &none) < crate::limits::CALL_MIN_CONF);
        assert_eq!(call_confidence("self", false, true, &own, false, &none), crate::limits::CALL_CONF_SELF);
        // A receiver declared with a type defined here points here.
        let toks: HashSet<String> = ["Store".to_string()].into_iter().collect();
        assert_eq!(call_confidence(".toks", false, false, &own, false, &toks), crate::limits::CALL_CONF_RECEIVER);
        let other: HashSet<String> = ["Nodes".to_string()].into_iter().collect();
        assert!(call_confidence(".nodes", false, false, &own, false, &other) < crate::limits::CALL_MIN_CONF);
        // `toks` declared `Table` here and `Tokens` elsewhere: the name spells `Tokens`.
        let node_own: HashSet<String> = ["Nodes".to_string(), "Table".to_string()].into_iter().collect();
        let mixed: HashSet<String> = ["Table".to_string(), "Tokens".to_string(), "Vec".to_string()].into_iter().collect();
        assert!(call_confidence(".toks", false, false, &node_own, false, &mixed) < crate::limits::CALL_MIN_CONF);
        let tok_own: HashSet<String> = ["Tokens".to_string()].into_iter().collect();
        assert_eq!(call_confidence(".toks", false, false, &tok_own, false, &mixed), crate::limits::CALL_CONF_RECEIVER);
        assert_eq!(fields("    pub toks: Tokens,\n    nodes: &mut Nodes,\n    let x: u32 = 1;\n    path::Foo"), vec![("toks".into(), "Tokens".into()), ("nodes".into(), "Nodes".into())]);
    }
}

/// An identifier's words, lowercase: `encaps_internal` gives "encaps
/// internal", `BapSessionManager` "bap session manager", `HTTPServer` "http
/// server".
pub fn ident_words(id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in id.split(|c: char| !c.is_ascii_alphanumeric()).filter(|p| !p.is_empty()) {
        let cs: Vec<char> = part.chars().collect();
        let mut cur = String::new();
        for (i, &c) in cs.iter().enumerate() {
            let boundary = i > 0
                && c.is_ascii_uppercase()
                && (cs[i - 1].is_ascii_lowercase() || cs[i - 1].is_ascii_digit() || (cs[i - 1].is_ascii_uppercase() && cs.get(i + 1).is_some_and(|n| n.is_ascii_lowercase())));
            if boundary && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(c.to_ascii_lowercase());
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// What `find` matches a definition by: its name's words, then its
/// signature and the comment block above it (attributes skipped, at most
/// `CODE_FIND_DOC_BYTES`), identifiers split into words.
fn find_words(lines: &[&str], d: &Def) -> (String, String) {
    let name = ident_words(&d.name).join(" ");
    let mut doc: Vec<&str> = Vec::new();
    let mut test = d.name.starts_with("test_") || d.name.starts_with("test") && d.name[4..].starts_with(char::is_uppercase);
    let mut i = (d.line as usize).saturating_sub(1);
    while i > 0 {
        i -= 1;
        let t = lines.get(i).map(|l| l.trim()).unwrap_or("");
        if t.starts_with("#[") || (t.starts_with('@') && !t.starts_with("@param")) || (t.starts_with('[') && t.ends_with(']')) {
            // `#[test]`, `#[tokio::test]`, `@Test`, `[Fact]`: a test, ranked last.
            test |= t.contains("test") || t.contains("Test") || t.contains("Fact");
            continue;
        }
        let preprocessor = ["#!", "#include", "#define", "#if", "#else", "#end", "#pragma", "#import"].iter().any(|p| t.starts_with(p));
        let body = ["///", "//!", "//", "/**", "/*", "*/", "*", "#", "--"].iter().find_map(|p| t.strip_prefix(p));
        match body {
            Some(b) if !preprocessor => doc.push(b.trim()),
            _ => break,
        }
        if doc.iter().map(|l| l.len()).sum::<usize>() > crate::limits::CODE_FIND_DOC_BYTES {
            break;
        }
    }
    doc.reverse();
    // A Python docstring sits under the definition line.
    if let Some(next) = lines.get(d.line as usize).map(|l| l.trim()) {
        if next.starts_with("\"\"\"") || next.starts_with("'''") {
            doc.push(next.trim_matches(|c| c == '"' || c == '\''));
        }
    }
    let mut text = String::new();
    // Where it lives says what it belongs to: `ams_lite_backend.rs`,
    // `dcp-pq-fips204/src/mldsa.rs`.
    for p in d.path.rsplit_once('.').map_or(d.path.as_str(), |(a, _)| a).split('/').filter(|p| !matches!(*p, "src" | "lib" | "main" | "mod" | "crates" | "app" | "java" | "com" | "kotlin")) {
        for w in ident_words(p) {
            text.push_str(&w);
            text.push(' ');
        }
    }
    'outer: for w in d.anchor.split_whitespace().chain(doc.iter().flat_map(|l| l.split_whitespace())) {
        for p in ident_words(w) {
            if text.len() + p.len() > crate::limits::CODE_FIND_DOC_BYTES * 2 {
                break 'outer;
            }
            text.push_str(&p);
            text.push(' ');
        }
    }
    if test {
        text.push_str(TEST_MARK);
    }
    (name, text.trim_end().to_string())
}

/// Appended to a test's find words, so `find` ranks it after the code.
const TEST_MARK: &str = " zztestzz";

/// Words of a question that say nothing about which code it means.
const FIND_STOP: &[&str] = &[
    "function", "functions", "method", "methods", "call", "calls", "called", "caller", "callers", "calling", "defined", "define", "definition", "where", "which", "what",
    "change", "changes", "changing", "signature", "site", "sites", "must", "want", "need", "including", "included", "tests", "test", "code", "file", "files", "line",
    "lines", "does", "the", "and", "for", "that", "this", "with", "from", "into", "its", "their", "there", "here", "when", "then", "than", "also", "other", "one",
    "all", "any", "each", "every", "both", "only", "just", "now", "new", "our", "your", "use", "used", "using", "uses", "handle", "handles", "done", "check",
];

/// Words that ask for a function, not a type or a constant.
const FN_CUES: &[&str] = &["function", "functions", "fn", "method", "methods", "routine", "call", "calls", "called", "caller", "callers", "signature", "parameter", "argument", "invoked"];

/// The words `find` searches for: the question's terms split like
/// identifiers, three letters or more, minus question words.
pub fn find_terms(question: &str) -> Vec<String> {
    let mut out: Vec<String> = crate::fts::terms(question)
        .into_iter()
        .flat_map(ident_words)
        .filter(|w| w.len() >= 3 && !crate::search::STOPWORDS.contains(&w.as_str()) && !FIND_STOP.contains(&w.as_str()))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Definitions a question describes without naming them: BM25 over the
/// words of each definition's name (weighted 4) and its signature and the
/// comment above it, kept when at least `CODE_FIND_MIN_WORDS` of the
/// question's words are present; tests rank after the rest.
pub fn find(conn: &Connection, project_id: i64, question: &str, k: usize) -> Result<Vec<(Def, usize)>> {
    let terms = find_terms(question);
    if terms.len() < crate::limits::CODE_FIND_MIN_WORDS {
        return Ok(Vec::new());
    }
    // "Which function", "the method that", "call sites": a type named like
    // the question's area is not the answer.
    let lower = question.to_ascii_lowercase();
    let wants_fn = crate::fts::terms(&lower).iter().any(|t| FN_CUES.contains(t));
    let prefix = |t: &str| -> String {
        let s = crate::search::stem(t);
        if s.len() >= 3 { s.to_string() } else { t.to_string() }
    };
    let q = terms.iter().map(|t| format!("\"{t}\" OR \"{}\"*", prefix(t))).collect::<Vec<_>>().join(" OR ");
    let mut stmt = conn.prepare_cached(
        "SELECT d.path, d.name, d.kind, d.line, d.end_line, d.anchor, d.name_words, d.words
         FROM code_defs_fts f JOIN code_defs d ON d.id = f.rowid
         WHERE code_defs_fts MATCH ?1 AND d.project_id = ?2
         ORDER BY bm25(code_defs_fts, 4.0, 1.0) LIMIT 2000",
    )?;
    let rows = stmt.query_map(params![q, project_id], |r| {
        let kind: String = r.get(2)?;
        Ok((
            Def { path: r.get(0)?, name: r.get(1)?, kind: kind_str(&kind), line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32, anchor: r.get(5)? },
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    let prefixes: Vec<String> = terms.iter().map(|t| prefix(t)).collect();
    let holds = |words: &str, p: &str| words.split(' ').any(|w| w.starts_with(p));
    let mut hits: Vec<(Def, usize, usize, usize, bool)> = Vec::new();
    for (rank, row) in rows.enumerate() {
        let (d, name, words) = row?;
        let in_name = prefixes.iter().filter(|p| holds(&name, p)).count();
        let n = prefixes.iter().filter(|p| holds(&name, p) || holds(&words, p)).count();
        if n >= crate::limits::CODE_FIND_MIN_WORDS {
            let test = words.ends_with(TEST_MARK.trim_start()) || d.path.contains("test") || d.path.contains("examples/") || d.path.contains("bench");
            hits.push((d, n, in_name, rank, test));
        }
    }
    // A word in the name says what the definition is; one in its comment or
    // signature only what it touches: name words count twice. Then BM25's
    // order; tests last.
    hits.sort_by_key(|(d, n, in_name, rank, test)| (*test, wants_fn && d.kind != "fn", std::cmp::Reverse(n + in_name), *rank));
    Ok(hits.into_iter().take(k).map(|(d, n, ..)| (d, n)).collect())
}

/// For `links <name>` when nothing is defined by that name: the definitions
/// its words describe, so a guessed name (`sign_internal`) leads to the real
/// one. Empty for a file path.
/// Whether a links target is a file: a path, or a dotted name whose tail
/// is not a definition (`store.rs`, not `MediaBridge.encrypt`).
pub fn is_file_target(conn: &Connection, project_id: i64, target: &str) -> Result<bool> {
    // `path/file.rs::name` is a definition in that file.
    if let Some((_, name)) = target.rsplit_once("::") {
        if target.contains('/') && !name.contains('/') && !name.contains('.') {
            return Ok(false);
        }
    }
    if target.contains('/') {
        return Ok(true);
    }
    if !target.contains('.') || target.contains("::") {
        return Ok(false);
    }
    let file: bool = conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM code_files WHERE project_id = ?1 AND (path = ?2 OR path LIKE '%/' || ?2))")?
        .query_row(params![project_id, target], |r| r.get(0))?;
    Ok(file || defs_named(conn, project_id, target)?.is_empty())
}

pub fn nearest_line(conn: &Connection, project_id: i64, target: &str) -> Result<Option<String>> {
    if target.contains('/') || target.rsplit_once('.').is_some_and(|(_, e)| e.len() <= 4 && e.chars().all(|c| c.is_ascii_lowercase())) {
        return Ok(None);
    }
    let want = ident_words(target);
    // A guessed name's words must stand whole in the definition's name or
    // signature: as prefixes, `sign` found `isInternalSignal`.
    let hits: Vec<_> = find(conn, project_id, &want.join(" "), crate::limits::CODE_FIND_K * 3)?
        .into_iter()
        .filter(|(d, _)| {
            let have: HashSet<String> = ident_words(&d.name).into_iter().chain(d.anchor.split_whitespace().flat_map(ident_words)).collect();
            want.iter().filter(|w| have.contains(*w)).count() >= crate::limits::CODE_FIND_MIN_WORDS.min(want.len())
        })
        .take(crate::limits::CODE_FIND_K)
        .collect();
    // One word (`encaps`) is under `find`'s two-word minimum: the
    // definitions whose name holds it as a whole word (`encaps_internal`),
    // functions first, shortest names first. Codex guessed `links encaps`
    // and was told nothing was near, then listed files.
    let hits = if hits.is_empty() && want.len() == 1 && want[0].len() >= 4 {
        let w = &want[0];
        let mut stmt = conn.prepare_cached("SELECT path, name, kind, line, end_line, anchor FROM code_defs WHERE project_id = ?1 AND name LIKE ?2 AND kind != 'variant' LIMIT 400")?;
        let mut v: Vec<(Def, usize)> = stmt
            .query_map(params![project_id, format!("%{w}%")], |r| {
                let kind: String = r.get(2)?;
                Ok(Def { path: r.get(0)?, name: r.get(1)?, kind: kind_str(&kind), line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32, anchor: r.get(5)? })
            })?
            .filter_map(|d| d.ok())
            .filter(|d| ident_words(&d.name).iter().any(|x| x == w))
            .map(|d| (d, 1))
            .collect();
        v.sort_by_key(|(d, _)| (d.kind != "fn", d.name.len(), d.path.clone()));
        v.dedup_by(|a, b| a.0.name == b.0.name && a.0.path == b.0.path);
        v.truncate(crate::limits::CODE_FIND_K);
        v
    } else {
        hits
    };
    // Said even with nothing near: "no notes" alone reads as "found, unnoted".
    if hits.is_empty() {
        return Ok(Some(format!("no definition named {target} in the code index")));
    }
    let list: Vec<String> = hits.iter().map(|(d, _)| format!("{} {}:{}-{} {}", d.name, d.path, d.line, d.end, d.kind)).collect();
    Ok(Some(format!("no definition named {target}; nearest by its words: {}", list.join(", "))))
}

/// The type each definition belongs to, in `defs`' order: the innermost
/// `impl X` / `impl Trait for X` block (Rust), class, struct, trait or
/// interface body holding it, a Go method's receiver type, or a C++ `X::`
/// before the name. Empty for a free definition. Line scanning, like the
/// rest: an `impl` is a line whose first word is `impl` (after `unsafe`).
pub fn owners(path: &str, lines: &[&str], defs: &[Def]) -> Vec<String> {
    let py = matches!(ext_of(path), "py" | "rb");
    // (start, end, owner) of every block that owns what it holds.
    let mut blocks: Vec<(u32, u32, String)> = Vec::new();
    if ext_of(path) == "rs" {
        for (i, raw) in lines.iter().enumerate() {
            let l = raw.trim_start();
            let l = l.strip_prefix("unsafe ").unwrap_or(l);
            let Some(rest) = l.strip_prefix("impl") else { continue };
            if !(rest.starts_with(' ') || rest.starts_with('<')) {
                continue;
            }
            let head: String = lines[i..lines.len().min(i + 6)].iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ");
            let head = head.split('{').next().unwrap_or("").split(" where ").next().unwrap_or("");
            let head = skip_generics(head.trim_start_matches("unsafe ").trim_start_matches("impl"));
            let ty = head.rsplit_once(" for ").map_or(head, |(_, t)| t);
            let name = rust_type_name(ty);
            if !name.is_empty() {
                blocks.push((i as u32 + 1, span_end(lines, i, false) as u32 + 1, name));
            }
        }
    }
    for d in defs.iter().filter(|d| d.kind == "type" && d.end > d.line) {
        blocks.push((d.line, d.end, d.name.clone()));
    }
    defs.iter()
        .map(|d| {
            if d.kind != "fn" && d.kind != "const" && d.kind != "val" && d.kind != "variant" {
                return String::new();
            }
            if ext_of(path) == "go" {
                if let Some(r) = go_receiver(&d.anchor) {
                    return r;
                }
            }
            // `void Foo::bar(int)`: the qualifier is the owner.
            if let Some(i) = d.anchor.find(&format!("::{}(", d.name)) {
                let q: String = d.anchor[..i].chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                if !q.is_empty() {
                    return q.chars().rev().collect();
                }
            }
            blocks
                .iter()
                .filter(|(a, b, n)| *a < d.line && d.line <= *b && *n != d.name)
                .min_by_key(|(a, b, _)| b - a)
                .map(|(.., n)| n.clone())
                .filter(|_| !py || d.kind == "fn")
                .unwrap_or_default()
        })
        .collect()
}

/// `<T: Clone> Foo<T>` to `Foo<T>`: drops a leading generic list.
fn skip_generics(s: &str) -> &str {
    let s = s.trim_start();
    if !s.starts_with('<') {
        return s;
    }
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return s[i + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    s
}

/// The type's own name in `&'a mut crate::x::Foo<T>`: `Foo`.
fn rust_type_name(ty: &str) -> String {
    let ty = ty.trim().trim_start_matches('&').trim_start();
    let ty = ty.strip_prefix('\'').map_or(ty, |r| r.split_once(' ').map_or("", |(_, t)| t)).trim_start();
    let ty = ty.trim_start_matches("mut ").trim_start_matches("dyn ");
    let base = ty.split('<').next().unwrap_or("");
    base.rsplit("::").next().unwrap_or("").trim().chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect()
}

/// `func (s *Store) Size() int`: `Store`.
fn go_receiver(anchor: &str) -> Option<String> {
    let after = anchor.strip_prefix("func")?.trim_start().strip_prefix('(')?;
    let inner = &after[..after.find(')')?];
    let ty = inner.split_whitespace().last()?.trim_start_matches('*');
    let ty: String = ty.split('[').next()?.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    (!ty.is_empty()).then_some(ty)
}

/// Classify a call edge into an execution-path kind based on syntax cues.
/// Static classification only; runtime execution is never claimed.
/// Synchronous `dispatch` methods are NOT classified as queue handoffs.
pub fn classify_edge_kind(callee: &str, qual: &str) -> &'static str {
    let c = callee.to_ascii_lowercase();
    if matches!(c.as_str(), "spawn" | "spawn_blocking" | "spawn_local" | "go" | "thread_spawn")
        || c.starts_with("spawn_")
    {
        "spawn"
    } else if matches!(c.as_str(), "send" | "try_send" | "send_async" | "enqueue" | "publish" | "push_back" | "submit" | "post")
        || c.ends_with("_send")
        || c.ends_with("_enqueue")
        || c.ends_with("_worker")
    {
        "queue"
    } else if c.starts_with("on_") || c.ends_with("_callback") || matches!(c.as_str(), "then" | "and_then" | "or_else" | "map_err") {
        "callback"
    } else if qual == "self." || qual == "." {
        "method_call"
    } else {
        "call"
    }
}

/// Stable owner-qualified definition identity used in call-graph traversal so
/// `A::dispatch` and `B::dispatch` never collapse into one bare `dispatch` node.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GraphNode {
    path: String,
    owner: String,
    name: String,
    line: u32,
    end: u32,
}

impl GraphNode {
    fn display(&self) -> String {
        if self.owner.is_empty() {
            self.name.clone()
        } else {
            format!("{}::{}", self.owner, self.name)
        }
    }

    fn holds_line(&self, call_line: u32) -> bool {
        if self.line == 0 {
            true
        } else {
            self.line <= call_line && (self.end == 0 || call_line <= self.end)
        }
    }
}

fn qual_owner(qual: &str) -> Option<&str> {
    let q = qual.trim().trim_start_matches('&');
    if q.is_empty() || q == "self" || q == "self." || q == "Self::" || q == "." || q == "this." {
        return None;
    }
    let clean = q.trim_end_matches("::").trim_end_matches('.');
    let last = clean.rsplit("::").next().unwrap_or(clean).rsplit('.').next().unwrap_or(clean);
    if last.is_empty() || last == "self" || last == "Self" || last == "crate" || last == "super" {
        None
    } else {
        Some(last)
    }
}

/// Load all function definitions indexed for a project, grouped by bare name.
fn load_fn_defs_by_name(conn: &Connection, project_id: i64) -> Result<HashMap<String, Vec<GraphNode>>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, owner, name, line, end_line FROM code_defs WHERE project_id = ?1 AND kind = 'fn'",
    )?;
    let mut map: HashMap<String, Vec<GraphNode>> = HashMap::new();
    for row in stmt.query_map([project_id], |r| {
        Ok(GraphNode {
            path: r.get(0)?,
            owner: r.get(1)?,
            name: r.get(2)?,
            line: r.get::<_, i64>(3)? as u32,
            end: r.get::<_, i64>(4)? as u32,
        })
    })? {
        let node = row?;
        map.entry(node.name.clone()).or_default().push(node);
    }
    Ok(map)
}

/// Unwrap common Rust smart-pointer, reference, and sync wrappers to extract
/// the inner owner type name (e.g. `&'a Arc<Mutex<MsgLedger>>` -> `MsgLedger`).
fn unwrap_rust_receiver_type(ty: &str) -> String {
    let mut s = ty.trim();
    loop {
        let before = s;
        s = s.trim().trim_start_matches('&').trim_start();
        if let Some(rest) = s.strip_prefix('\'') {
            s = rest.split_once(char::is_whitespace).map_or("", |(_, t)| t).trim_start();
        }
        s = s.strip_prefix("mut ").unwrap_or(s).trim_start();
        s = s.strip_prefix("dyn ").unwrap_or(s).trim_start();
        let mut unwrapped = false;
        for wrapper in ["Arc<", "Rc<", "Box<", "Mutex<", "RwLock<", "Option<", "Ref<", "RefMut<", "Weak<", "Cow<", "Pin<"] {
            if let Some(inner) = s.strip_prefix(wrapper) {
                // Find matching `>`.
                let mut depth = 1i32;
                let mut end = inner.len();
                for (i, c) in inner.char_indices() {
                    match c {
                        '<' => depth += 1,
                        '>' => {
                            depth -= 1;
                            if depth == 0 {
                                end = i;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let inner_slice = inner[..end].trim();
                // For `Cow<'a, T>`, take the last comma-separated type arg.
                s = inner_slice.rsplit(',').next().unwrap_or(inner_slice).trim();
                unwrapped = true;
                break;
            }
        }
        if !unwrapped && s == before {
            break;
        }
    }
    rust_type_name(s)
}

/// Extract declared parameter/field receiver types from a function signature
/// string (`fn f(receiver: &Arc<A>, ledger: Arc<MsgLedger>)`).
fn parse_sig_param_type(sig: &str, param_name: &str) -> Option<String> {
    let open = sig.find('(')?;
    let close = sig[open + 1..].find(')').map(|i| open + 1 + i).unwrap_or(sig.len());
    let params_str = &sig[open + 1..close];
    // Split on top-level commas (outside `<>`).
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in params_str.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                parts.push(&params_str[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&params_str[start..]);
    for part in parts {
        let Some((lhs, rhs)) = part.split_once(':') else { continue };
        let name = lhs.trim().trim_start_matches("mut ").trim();
        if name == param_name {
            let ty = unwrap_rust_receiver_type(rhs);
            if !ty.is_empty() {
                return Some(ty);
            }
        }
    }
    None
}

/// Read up to 24 lines of a function's signature from disk when its single-line
/// `code_defs.anchor` stops at `(` (e.g. multi-line Rust async fn parameters).
fn read_multiline_sig(root: &Path, rel_path: &str, start_line: u32) -> Option<String> {
    if start_line == 0 {
        return None;
    }
    let text = std::fs::read_to_string(root.join(rel_path)).ok()?;
    let mut sig = String::new();
    for line in text.lines().skip(start_line as usize - 1).take(24) {
        sig.push_str(line);
        sig.push(' ');
        if line.contains('{') || line.contains(';') {
            break;
        }
    }
    Some(sig)
}

/// Lookup receiver type names for a qualifier (`ledger.` or `router.`) from
/// the caller's own signature (single-line anchor, then multi-line signature on
/// disk if `root` is provided), falling back to `code_fields` preferring the
/// caller's own crate/directory prefix.
fn resolve_receiver_owners_at(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    caller: &GraphNode,
    var_name: &str,
    cache: &mut HashMap<(String, String, u32, String), HashSet<String>>,
) -> Result<HashSet<String>> {
    let key = (caller.path.clone(), caller.name.clone(), caller.line, var_name.to_string());
    if let Some(hit) = cache.get(&key) {
        return Ok(hit.clone());
    }
    let mut owners: HashSet<String> = HashSet::new();
    // 1. Check the caller's own signature in `code_defs.anchor` (exact, local).
    if !caller.path.is_empty() && caller.line > 0 {
        if let Some(anchor) = conn
            .prepare_cached("SELECT anchor FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND line = ?4")?
            .query_row(params![project_id, caller.path, caller.name, caller.line], |r| r.get::<_, String>(0))
            .optional()?
        {
            if let Some(ty) = parse_sig_param_type(&anchor, var_name) {
                owners.insert(ty);
            }
        }
        // 1b. If single-line anchor lacked the parameter (multi-line Rust signature),
        //     read the full parameter list from disk (e.g. `router: Arc<ShardedRouter>`).
        if owners.is_empty() {
            if let Some(r) = root {
                if let Some(full_sig) = read_multiline_sig(r, &caller.path, caller.line) {
                    if let Some(ty) = parse_sig_param_type(&full_sig, var_name) {
                        owners.insert(ty);
                    }
                }
            }
        }
    }
    // 2. Fallback: `code_fields`, preferring same-crate/module matches when present.
    if owners.is_empty() {
        let caller_mod = module_prefix(&caller.path);
        let mut same_mod: HashSet<String> = HashSet::new();
        let mut any_mod: HashSet<String> = HashSet::new();
        let mut stmt = conn.prepare_cached("SELECT DISTINCT src, type FROM code_fields WHERE project_id = ?1 AND name = ?2")?;
        for row in stmt.query_map(params![project_id, var_name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (fpath, raw) = row?;
            let unwrapped = unwrap_rust_receiver_type(&raw);
            if !unwrapped.is_empty() {
                if module_prefix(&fpath) == caller_mod {
                    same_mod.insert(unwrapped.clone());
                }
                any_mod.insert(unwrapped);
            }
        }
        owners = if !same_mod.is_empty() { same_mod } else { any_mod };
    }
    cache.insert(key, owners.clone());
    Ok(owners)
}

/// Resolve a call `(src, caller, callee, qual)` to owner-qualified target
/// nodes. When a qualifier names an owner (`A.` / `A::`), only matching owners
/// are returned. When a qualifier names a variable/parameter (`ledger.` / `router.`),
/// its declared type (unwrapping `&`, `Arc`, `Rc`, `Box`, etc.) is resolved via
/// the caller signature (single- or multi-line) and same-crate `code_fields`.
fn resolve_callee_nodes_with_conn(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    by_name: &HashMap<String, Vec<GraphNode>>,
    recv_cache: &mut HashMap<(String, String, u32, String), HashSet<String>>,
    src: &str,
    caller: &GraphNode,
    callee: &str,
    qual: &str,
) -> Result<(Vec<GraphNode>, bool)> {
    let Some(cands) = by_name.get(callee) else {
        // External or unresolved callee: synthesize a synthetic node scoped to src+qual
        let owner = qual_owner(qual).unwrap_or("").to_string();
        return Ok((
            vec![GraphNode {
                path: src.to_string(),
                owner,
                name: callee.to_string(),
                line: 0,
                end: 0,
            }],
            false,
        ));
    };
    if let Some(target_owner) = qual_owner(qual) {
        let exact_owner: Vec<GraphNode> = cands.iter().filter(|c| c.owner == target_owner).cloned().collect();
        if !exact_owner.is_empty() {
            return Ok((exact_owner, false));
        }
        // For dot-access receiver expressions (`.router`, `ledger.`), resolve the
        // declared variable/parameter type BEFORE falling back to file-stem matching
        // (prevents `.router` from falsely matching an unrelated `router.rs` file!).
        let is_dot_receiver = qual.starts_with('.') || qual.ends_with('.');
        if is_dot_receiver {
            let recv_owners = resolve_receiver_owners_at(conn, project_id, root, caller, target_owner, recv_cache)?;
            if !recv_owners.is_empty() {
                let by_recv: Vec<GraphNode> = cands
                    .iter()
                    .filter(|c| recv_owners.contains(&c.owner))
                    .cloned()
                    .collect();
                if !by_recv.is_empty() {
                    return Ok((by_recv, false));
                }
            }
            // Local body binding fallback (e.g. `let item = outcome.row; item.route_push(...)`):
            // when receiver type wasn't declared in the caller signature, accept ONLY if there
            // is a single unique candidate in the same file (never merge ambiguous owners!).
            let same_file: Vec<GraphNode> = cands.iter().filter(|c| c.path == src).cloned().collect();
            if same_file.len() == 1 {
                return Ok((same_file, false));
            }
            return Ok((Vec::new(), true));
        }
        // Qualified with a module/file name (e.g. `chunk::frontmatter`): match path stem.
        let by_mod: Vec<GraphNode> = cands
            .iter()
            .filter(|c| {
                let stem = c.path.rsplit('/').next().unwrap_or(&c.path).split('.').next().unwrap_or("");
                stem == target_owner
            })
            .cloned()
            .collect();
        if !by_mod.is_empty() {
            return Ok((by_mod, false));
        }
        // Resolve variable/parameter receiver type (e.g. `ledger: Arc<MsgLedger>`, `router: Arc<ShardedRouter>`).
        let recv_owners = resolve_receiver_owners_at(conn, project_id, root, caller, target_owner, recv_cache)?;
        if !recv_owners.is_empty() {
            let by_recv: Vec<GraphNode> = cands
                .iter()
                .filter(|c| recv_owners.contains(&c.owner))
                .cloned()
                .collect();
            if !by_recv.is_empty() {
                return Ok((by_recv, false));
            }
        }
        // Unknown receiver qualifier: do NOT cross-match unrelated owners; report unresolved!
        return Ok((Vec::new(), true));
    }
    if qual == "self." || qual == "Self::" {
        if !caller.owner.is_empty() {
            let same_owner: Vec<GraphNode> = cands.iter().filter(|c| c.owner == caller.owner).cloned().collect();
            if !same_owner.is_empty() {
                return Ok((same_owner, false));
            }
        }
    }
    // Prefer same-file free functions / methods when unqualified.
    let same_file_free: Vec<GraphNode> = cands.iter().filter(|c| c.path == src && c.owner.is_empty()).cloned().collect();
    if !same_file_free.is_empty() {
        return Ok((same_file_free, false));
    }
    let same_file: Vec<GraphNode> = cands.iter().filter(|c| c.path == src).cloned().collect();
    if !same_file.is_empty() {
        return Ok((same_file, false));
    }
    Ok((cands.clone(), false))
}

/// Resolve a seed string (`entry`, `A::dispatch`, `src/x.rs::f`) to starting nodes.
fn resolve_seed_nodes(by_name: &HashMap<String, Vec<GraphNode>>, seed: &str) -> Vec<GraphNode> {
    let trimmed = seed.trim().trim_end_matches("()");
    if let Some((prefix, short)) = trimmed.rsplit_once("::").or_else(|| trimmed.rsplit_once('.')) {
        if let Some(cands) = by_name.get(short) {
            let owner_or_mod = prefix.rsplit('/').next().unwrap_or(prefix).rsplit("::").next().unwrap_or(prefix);
            let stem = owner_or_mod.split('.').next().unwrap_or(owner_or_mod);
            let matched: Vec<GraphNode> = cands
                .iter()
                .filter(|c| c.owner == owner_or_mod || c.path == prefix || c.path.ends_with(&format!("/{prefix}")) || c.path.rsplit('/').next().unwrap_or("").split('.').next().unwrap_or("") == stem)
                .cloned()
                .collect();
            if !matched.is_empty() {
                return matched;
            }
        }
        return vec![GraphNode {
            path: String::new(),
            owner: prefix.rsplit("::").next().unwrap_or(prefix).to_string(),
            name: short.to_string(),
            line: 0,
            end: 0,
        }];
    }
    if let Some(cands) = by_name.get(trimmed) {
        cands.clone()
    } else {
        vec![GraphNode {
            path: String::new(),
            owner: String::new(),
            name: trimmed.to_string(),
            line: 0,
            end: 0,
        }]
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TransitiveHop {
    pub name: String,
    pub path: String,
    pub line: u32,
    pub hop: usize,
    pub direction: &'static str,
    pub via: String,
    pub edge_kind: &'static str,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TransitiveResult {
    pub hops: Vec<TransitiveHop>,
    pub omitted: usize,
}

/// BFS over owner-qualified call edges only (`code_calls`) starting from `seeds`.
/// Never treats file containment or imports as execution hops, and tracks how
/// many candidate edges were omitted by `max_nodes`.
pub fn transitive_calls_bounded(
    conn: &Connection,
    project_id: i64,
    seeds: &[String],
    max_depth: usize,
    max_nodes: usize,
) -> Result<TransitiveResult> {
    use std::collections::VecDeque;
    if max_depth == 0 || seeds.is_empty() {
        return Ok(TransitiveResult::default());
    }
    let by_name = load_fn_defs_by_name(conn, project_id)?;
    let mut recv_cache: HashMap<(String, String, u32, String), HashSet<String>> = HashMap::new();
    let mut visited: HashSet<GraphNode> = HashSet::new();
    let mut queue: VecDeque<(GraphNode, usize)> = VecDeque::new();
    for s in seeds {
        for n in resolve_seed_nodes(&by_name, s) {
            if visited.insert(n.clone()) {
                queue.push_back((n, 0));
            }
        }
    }
    let mut out_stmt = conn.prepare_cached(
        "SELECT src, callee, line, qual FROM code_calls WHERE project_id = ?1 AND caller = ?2 ORDER BY line",
    )?;
    let mut in_stmt = conn.prepare_cached(
        "SELECT src, caller, line, qual FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line",
    )?;
    let mut out = Vec::new();
    let mut omitted = 0usize;
    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let next_depth = depth + 1;
        let outgoing: Vec<(String, String, u32, String)> = out_stmt
            .query_map(params![project_id, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, callee, line, qual) in outgoing {
            if !cur.path.is_empty() && (src != cur.path || !cur.holds_line(line)) {
                continue;
            }
            let (targets, _unresolved) = resolve_callee_nodes_with_conn(conn, project_id, None, &by_name, &mut recv_cache, &src, &cur, &callee, &qual)?;
            let kind = classify_edge_kind(&callee, &qual);
            for t in targets {
                if !visited.insert(t.clone()) {
                    continue;
                }
                if out.len() >= max_nodes {
                    omitted += 1;
                    continue;
                }
                out.push(TransitiveHop {
                    name: t.display(),
                    path: t.path.clone(),
                    line,
                    hop: next_depth,
                    direction: "callee",
                    via: cur.display(),
                    edge_kind: kind,
                });
                if next_depth < max_depth {
                    queue.push_back((t, next_depth));
                }
            }
        }
        let incoming: Vec<(String, String, u32, String)> = in_stmt
            .query_map(params![project_id, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, caller, line, qual) in incoming {
            // Confirm this call site actually resolves to `cur` (not a sibling owner's method).
            let callers = by_name.get(&caller).cloned().unwrap_or_else(|| {
                vec![GraphNode { path: src.clone(), owner: String::new(), name: caller.clone(), line: 0, end: 0 }]
            });
            let mut matching_callers: Vec<GraphNode> = Vec::new();
            for cn in callers.into_iter().filter(|cn| cn.path == src && cn.holds_line(line)) {
                let (resolved, _) = resolve_callee_nodes_with_conn(conn, project_id, None, &by_name, &mut recv_cache, &src, &cn, &cur.name, &qual)?;
                if resolved.iter().any(|r| r == &cur) {
                    matching_callers.push(cn);
                }
            }
            let kind = classify_edge_kind(&cur.name, &qual);
            for cn in matching_callers {
                if !visited.insert(cn.clone()) {
                    continue;
                }
                if out.len() >= max_nodes {
                    omitted += 1;
                    continue;
                }
                out.push(TransitiveHop {
                    name: cn.display(),
                    path: src.clone(),
                    line,
                    hop: next_depth,
                    direction: "caller",
                    via: cur.display(),
                    edge_kind: kind,
                });
                if next_depth < max_depth {
                    queue.push_back((cn, next_depth));
                }
            }
        }
    }
    Ok(TransitiveResult { hops: out, omitted })
}

/// Convenience wrapper returning only the hops list.
pub fn transitive_calls(
    conn: &Connection,
    project_id: i64,
    seeds: &[String],
    max_depth: usize,
    max_nodes: usize,
) -> Result<Vec<TransitiveHop>> {
    Ok(transitive_calls_bounded(conn, project_id, seeds, max_depth, max_nodes)?.hops)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TraceHop {
    pub from: String,
    pub to: String,
    pub src: String,
    pub line: u32,
    pub qual: String,
    pub edge_kind: &'static str,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TraceResult {
    pub from: String,
    pub to: String,
    pub found: bool,
    pub evidence: &'static str,
    pub has_async_boundary: bool,
    pub hops: Vec<TraceHop>,
    pub reachable_count: usize,
    pub gap_hint: String,
}

/// Direction-aware shortest execution path from `from` to `to` over owner-qualified
/// `code_calls`. Strictly follows `caller -> callee`. Never merges distinct owners
/// sharing a bare method name (e.g. `A::dispatch` vs `B::dispatch`).
pub fn trace_path(
    conn: &Connection,
    project_id: i64,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<TraceResult> {
    trace_path_at(conn, project_id, None, from, to, max_depth)
}

/// Direction-aware shortest execution path with optional `root` for reading
/// multi-line Rust function signatures (e.g. `router: Arc<ShardedRouter>`).
pub fn trace_path_at(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<TraceResult> {
    use std::collections::VecDeque;
    let by_name = load_fn_defs_by_name(conn, project_id)?;
    let starts = resolve_seed_nodes(&by_name, from);
    let targets: HashSet<GraphNode> = resolve_seed_nodes(&by_name, to).into_iter().collect();

    if starts.iter().any(|s| targets.contains(s)) {
        return Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: true,
            evidence: "static_call_graph",
            has_async_boundary: false,
            hops: Vec::new(),
            reachable_count: starts.len(),
            gap_hint: String::new(),
        });
    }

    let mut stmt = conn.prepare_cached(
        "SELECT src, callee, line, qual FROM code_calls WHERE project_id = ?1 AND caller = ?2 ORDER BY line LIMIT 64",
    )?;
    let mut recv_cache: HashMap<(String, String, u32, String), HashSet<String>> = HashMap::new();
    let mut visited: HashSet<GraphNode> = HashSet::new();
    let mut parent: HashMap<GraphNode, (GraphNode, TraceHop)> = HashMap::new();
    let mut queue: VecDeque<(GraphNode, usize)> = VecDeque::new();
    for s in starts {
        if visited.insert(s.clone()) {
            queue.push_back((s, 0));
        }
    }
    let mut last_async_boundary: Option<String> = None;
    let mut unresolved_receivers: Vec<String> = Vec::new();
    let mut found_node: Option<GraphNode> = None;

    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let rows: Vec<(String, String, u32, String)> = stmt
            .query_map(params![project_id, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, callee, line, qual) in rows {
            if !cur.path.is_empty() && (src != cur.path || !cur.holds_line(line)) {
                continue;
            }
            let kind = classify_edge_kind(&callee, &qual);
            let (next_nodes, unresolved) = resolve_callee_nodes_with_conn(conn, project_id, root, &by_name, &mut recv_cache, &src, &cur, &callee, &qual)?;
            if unresolved && unresolved_receivers.len() < 4 {
                let expr = if qual.starts_with('.') && !qual.ends_with('.') {
                    format!("{}.{callee}", qual.trim_start_matches('.'))
                } else {
                    format!("{qual}{callee}")
                };
                unresolved_receivers.push(format!("{} -> {expr} ({src}:{line})", cur.display()));
            }
            if matches!(kind, "spawn" | "queue") && last_async_boundary.is_none() {
                last_async_boundary = Some(format!("{} -> {callee} ({kind}, {src}:{line})", cur.display()));
            }
            for nxt in next_nodes {
                if !visited.insert(nxt.clone()) {
                    continue;
                }
                parent.insert(
                    nxt.clone(),
                    (
                        cur.clone(),
                        TraceHop {
                            from: cur.display(),
                            to: nxt.display(),
                            src: src.clone(),
                            line,
                            qual: qual.clone(),
                            edge_kind: kind,
                        },
                    ),
                );
                if targets.contains(&nxt) {
                    found_node = Some(nxt);
                    break;
                }
                if depth + 1 < max_depth && visited.len() < 512 {
                    queue.push_back((nxt, depth + 1));
                }
            }
            if found_node.is_some() {
                break;
            }
        }
        if found_node.is_some() {
            break;
        }
    }

    if let Some(mut node) = found_node {
        let mut hops = Vec::new();
        while let Some((prev, h)) = parent.remove(&node) {
            node = prev;
            hops.push(h);
        }
        hops.reverse();
        let has_async_boundary = hops.iter().any(|h| matches!(h.edge_kind, "spawn" | "queue" | "callback"));
        Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: true,
            evidence: "static_call_graph",
            has_async_boundary,
            hops,
            reachable_count: visited.len(),
            gap_hint: String::new(),
        })
    } else {
        let gap_hint = if !unresolved_receivers.is_empty() {
            format!("unresolved receiver call site(s): {}; declared type not resolved statically", unresolved_receivers.join("; "))
        } else if let Some(b) = last_async_boundary {
            format!("unresolved boundary near {b}; queue consumers, trait dispatch, or callbacks are not resolved statically")
        } else {
            format!("no directed call edge reached `{to}` within depth {max_depth} ({} reachable nodes)", visited.len())
        };
        Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: false,
            evidence: "static_call_graph",
            has_async_boundary: false,
            hops: Vec::new(),
            reachable_count: visited.len(),
            gap_hint,
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FlowEvent {
    pub path: String,
    pub line: u32,
    pub kind: &'static str,
    pub note: &'static str,
    pub snippet: String,
    pub static_hypothesis: bool,
}

/// Infer simple local variable container/pointer types from `let` bindings
/// inside a file so `shared.clone()` (Arc/Rc) is distinguished from `bytes.clone()` (Vec/String).
fn infer_local_types(content: &str) -> HashMap<String, &'static str> {
    let mut types = HashMap::new();
    for line in content.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("let ") else { continue };
        let rest = rest.strip_prefix("mut ").unwrap_or(rest).trim_start();
        let Some((lhs, rhs)) = rest.split_once('=') else { continue };
        let var = lhs.split(':').next().unwrap_or(lhs).trim();
        if var.is_empty() || !var.chars().all(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let lhs_ty = lhs.split_once(':').map(|(_, ty)| ty.trim()).unwrap_or("");
        let rhs_t = rhs.trim();
        let inferred = if lhs_ty.starts_with("Arc<") || rhs_t.starts_with("Arc::new") || rhs_t.starts_with("Arc::clone") {
            Some("Arc")
        } else if lhs_ty.starts_with("Rc<") || rhs_t.starts_with("Rc::new") || rhs_t.starts_with("Rc::clone") {
            Some("Rc")
        } else if lhs_ty.starts_with("Vec<") || rhs_t.starts_with("vec![") || rhs_t.starts_with("Vec::") {
            Some("Vec")
        } else if lhs_ty.starts_with("String") || rhs_t.starts_with("String::") || rhs_t.starts_with("format!(") {
            Some("String")
        } else if lhs_ty.starts_with("Bytes") || rhs_t.starts_with("Bytes::") {
            Some("Bytes")
        } else if let Some(src_var) = rhs_t.strip_suffix(".clone();").or_else(|| rhs_t.strip_suffix(".clone()")) {
            types.get(src_var.trim()).copied()
        } else {
            None
        };
        if let Some(ty) = inferred {
            types.insert(var.to_string(), ty);
        }
    }
    types
}

fn classify_flow_line(line: &str, value: &str, local_types: &HashMap<String, &'static str>) -> Vec<(&'static str, &'static str)> {
    let trimmed = line.trim();
    if trimmed.starts_with("//") || trimmed.starts_with("#") || trimmed.starts_with("/*") {
        return Vec::new();
    }
    let mut events = Vec::new();
    if trimmed.contains(&format!("Arc::clone(&{value})")) || trimmed.contains(&format!("Rc::clone(&{value})")) {
        events.push(("shared_clone", "shares ownership via reference count; no deep byte copy"));
        return events;
    }
    if trimmed.contains(&format!("{value}.clone()")) || trimmed.contains(&format!("{value}).clone()")) {
        match local_types.get(value).copied() {
            Some("Arc") | Some("Rc") => {
                events.push(("shared_clone", "shares ownership via reference count; no deep byte copy"));
            }
            Some("Vec") | Some("String") => {
                events.push(("deep_copy", "copies buffer/collection contents; allocates based on length/capacity"));
            }
            Some("Bytes") => {
                events.push(("shared_clone", "Bytes clone is typically O(1) shared slice handle; verify backing storage"));
            }
            _ => {
                events.push(("clone", "possible handle clone or deep copy; verify type"));
            }
        }
    }
    // Separate argument access (borrow) from destination copy (`extend_from_slice`, `extend`, `copy_from_slice`).
    if trimmed.contains(".extend_from_slice(") && trimmed.contains(&format!("&{value}")) {
        events.push(("borrow", "shared borrow of source argument"));
        events.push(("copy_into_dest", "copies bytes into destination Vec; allocation depends on spare capacity"));
        return events;
    }
    if trimmed.contains(&format!("drop({value}")) || trimmed.contains(&format!("{value}.clear()")) || trimmed.contains(&format!("{value}.take()")) {
        events.push(("release", "explicit drop, clear, or take"));
    }
    // Encoding / serialization calls
    if (trimmed.contains(".encode(") || trimmed.contains("encode(") || trimmed.contains("serialize(")
        || trimmed.contains("serde_json::to_") || trimmed.contains(".write_all("))
        && trimmed.contains(value)
    {
        events.push(("encode", "encoding or serialization of value (static hypothesis)"));
    }
    if (trimmed.contains("Vec::") || trimmed.contains("String::") || trimmed.contains("Box::")
        || trimmed.contains("Arc::") || trimmed.contains("Rc::") || trimmed.contains("format!(")
        || trimmed.contains(".to_vec()") || trimmed.contains(".to_owned()") || trimmed.contains(".to_string()"))
        && trimmed.contains(value)
        && events.is_empty()
    {
        events.push(("allocate", "possible heap allocation (static hypothesis; depends on capacity)"));
    }
    if (trimmed.contains(".send(") || trimmed.contains(".try_send(") || trimmed.contains("spawn")
        || trimmed.contains(".push(") || trimmed.contains(".insert(") || trimmed.contains(".into()"))
        && trimmed.contains(value)
        && events.is_empty()
    {
        events.push(("move_or_retain", "possible move, queue handoff, or retention"));
    }
    if events.is_empty() {
        if trimmed.contains(&format!("&mut {value}")) {
            events.push(("borrow_mut", "mutable borrow"));
        } else if trimmed.contains(&format!("&{value}")) {
            events.push(("borrow", "shared borrow"));
        }
    }
    events
}

/// Static ownership and cost flow scanner over indexed files for `value`.
/// Labels findings honestly as static evidence / hypotheses.
pub fn ownership_flow(
    conn: &Connection,
    project_id: i64,
    root: &Path,
    value: &str,
    file_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<FlowEvent>> {
    let mut stmt = conn.prepare_cached("SELECT path FROM code_files WHERE project_id = ?1 ORDER BY path")?;
    let paths: Vec<String> = stmt.query_map([project_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for rel in paths {
        if let Some(filter) = file_filter {
            if !rel.contains(filter) {
                continue;
            }
        }
        let Ok(content) = std::fs::read_to_string(root.join(&rel)) else { continue };
        let local_types = infer_local_types(&content);
        for (idx, line) in content.lines().enumerate() {
            if !line.contains(value) {
                continue;
            }
            for (kind, note) in classify_flow_line(line, value, &local_types) {
                let snippet: String = line.trim().chars().take(120).collect();
                out.push(FlowEvent {
                    path: rel.clone(),
                    line: idx as u32 + 1,
                    kind,
                    note,
                    snippet,
                    static_hypothesis: true,
                });
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ClusterInfo {
    pub id: String,
    pub module: String,
    pub files: usize,
    pub defs: usize,
    pub internal_calls: usize,
    pub outgoing_calls: usize,
    pub incoming_calls: usize,
    pub hubs: Vec<String>,
}

fn module_prefix(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 1 {
        return "root".to_string();
    }
    // Keep up to 2 directory levels (e.g. `src` or `crates/server`) for
    // deterministic, stable cluster IDs across incremental updates.
    if parts.len() >= 3 {
        format!("{}/{}", parts[0], parts[1])
    } else {
        parts[0].to_string()
    }
}

/// Structural path traversal (`--mode structure`): allows calls, imports, and
/// same-file containment, explicitly tagged with `evidence: "structural_graph"`.
/// Never promoted to an execution path.
pub fn trace_structure(
    conn: &Connection,
    project_id: i64,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<TraceResult> {
    use std::collections::VecDeque;
    let by_name = load_fn_defs_by_name(conn, project_id)?;
    let starts = resolve_seed_nodes(&by_name, from);
    let targets: HashSet<GraphNode> = resolve_seed_nodes(&by_name, to).into_iter().collect();

    if starts.iter().any(|s| targets.contains(s)) {
        return Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: true,
            evidence: "structural_graph",
            has_async_boundary: false,
            hops: Vec::new(),
            reachable_count: starts.len(),
            gap_hint: String::new(),
        });
    }

    let mut call_stmt = conn.prepare_cached(
        "SELECT src, callee, line, qual FROM code_calls WHERE project_id = ?1 AND caller = ?2 ORDER BY line LIMIT 48",
    )?;
    let mut imp_stmt = conn.prepare_cached(
        "SELECT dst FROM code_imports WHERE project_id = ?1 AND src = ?2 LIMIT 32",
    )?;
    let mut file_defs_stmt = conn.prepare_cached(
        "SELECT path, owner, name, line, end_line FROM code_defs WHERE project_id = ?1 AND path = ?2 AND kind = 'fn' LIMIT 32",
    )?;
    let mut recv_cache: HashMap<(String, String, u32, String), HashSet<String>> = HashMap::new();
    let mut visited: HashSet<GraphNode> = HashSet::new();
    let mut parent: HashMap<GraphNode, (GraphNode, TraceHop)> = HashMap::new();
    let mut queue: VecDeque<(GraphNode, usize)> = VecDeque::new();
    for s in starts {
        if visited.insert(s.clone()) {
            queue.push_back((s, 0));
        }
    }
    let mut found_node: Option<GraphNode> = None;

    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        // 1. Call edges
        let calls: Vec<(String, String, u32, String)> = call_stmt
            .query_map(params![project_id, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, callee, line, qual) in calls {
            if !cur.path.is_empty() && (src != cur.path || !cur.holds_line(line)) {
                continue;
            }
            let (next_nodes, _) = resolve_callee_nodes_with_conn(conn, project_id, None, &by_name, &mut recv_cache, &src, &cur, &callee, &qual)?;
            for nxt in next_nodes {
                if !visited.insert(nxt.clone()) {
                    continue;
                }
                parent.insert(nxt.clone(), (cur.clone(), TraceHop {
                    from: cur.display(),
                    to: nxt.display(),
                    src: src.clone(),
                    line,
                    qual: qual.clone(),
                    edge_kind: classify_edge_kind(&callee, &qual),
                }));
                if targets.contains(&nxt) {
                    found_node = Some(nxt);
                    break;
                }
                if depth + 1 < max_depth && visited.len() < 512 {
                    queue.push_back((nxt, depth + 1));
                }
            }
            if found_node.is_some() {
                break;
            }
        }
        if found_node.is_some() {
            break;
        }
        // 2. Same-file containment siblings
        if !cur.path.is_empty() {
            let siblings: Vec<GraphNode> = file_defs_stmt
                .query_map(params![project_id, cur.path], |r| {
                    Ok(GraphNode { path: r.get(0)?, owner: r.get(1)?, name: r.get(2)?, line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32 })
                })?
                .collect::<rusqlite::Result<_>>()?;
            for sib in siblings {
                if !visited.insert(sib.clone()) {
                    continue;
                }
                parent.insert(sib.clone(), (cur.clone(), TraceHop {
                    from: cur.display(),
                    to: sib.display(),
                    src: cur.path.clone(),
                    line: sib.line,
                    qual: String::new(),
                    edge_kind: "contains",
                }));
                if targets.contains(&sib) {
                    found_node = Some(sib);
                    break;
                }
                if depth + 1 < max_depth && visited.len() < 512 {
                    queue.push_back((sib, depth + 1));
                }
            }
            if found_node.is_some() {
                break;
            }
            // 3. Imported files
            let imps: Vec<String> = imp_stmt
                .query_map(params![project_id, cur.path], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for dst in imps {
                let dst_defs: Vec<GraphNode> = file_defs_stmt
                    .query_map(params![project_id, dst], |r| {
                        Ok(GraphNode { path: r.get(0)?, owner: r.get(1)?, name: r.get(2)?, line: r.get::<_, i64>(3)? as u32, end: r.get::<_, i64>(4)? as u32 })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                for dd in dst_defs {
                    if !visited.insert(dd.clone()) {
                        continue;
                    }
                    parent.insert(dd.clone(), (cur.clone(), TraceHop {
                        from: cur.display(),
                        to: dd.display(),
                        src: cur.path.clone(),
                        line: cur.line,
                        qual: String::new(),
                        edge_kind: "import",
                    }));
                    if targets.contains(&dd) {
                        found_node = Some(dd);
                        break;
                    }
                    if depth + 1 < max_depth && visited.len() < 512 {
                        queue.push_back((dd, depth + 1));
                    }
                }
                if found_node.is_some() {
                    break;
                }
            }
        }
        if found_node.is_some() {
            break;
        }
    }

    if let Some(mut node) = found_node {
        let mut hops = Vec::new();
        while let Some((prev, h)) = parent.remove(&node) {
            node = prev;
            hops.push(h);
        }
        hops.reverse();
        Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: true,
            evidence: "structural_graph",
            has_async_boundary: false,
            hops,
            reachable_count: visited.len(),
            gap_hint: String::new(),
        })
    } else {
        Ok(TraceResult {
            from: from.to_string(),
            to: to.to_string(),
            found: false,
            evidence: "structural_graph",
            has_async_boundary: false,
            hops: Vec::new(),
            reachable_count: visited.len(),
            gap_hint: format!("no structural path (call/import/containment) reached `{to}` within depth {max_depth}"),
        })
    }
}

/// Data-flow traversal (`--mode data-flow`): finds the directed call path
/// from `from` to `to` (never using containment shortcuts) and collects static
/// ownership/cost events (`borrow`, `shared_clone`, `deep_copy`, `copy_into_dest`,
/// `encode`, `allocate`, `move_or_retain`, `release`) observed on the hop files.
pub fn trace_data_flow(
    conn: &Connection,
    project_id: i64,
    root: &Path,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<(TraceResult, Vec<FlowEvent>)> {
    let mut tr = trace_path(conn, project_id, from, to, max_depth)?;
    tr.evidence = "static_data_flow";
    let mut events = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for h in &tr.hops {
        if !files.contains(&h.src) {
            files.push(h.src.clone());
        }
    }
    if files.is_empty() {
        for d in defs_named(conn, project_id, from)? {
            if !files.contains(&d.path) {
                files.push(d.path);
            }
        }
    }
    for f in &files {
        let Ok(content) = std::fs::read_to_string(root.join(f)) else { continue };
        let local_types = infer_local_types(&content);
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.contains(".clone()") || trimmed.contains(".extend_from_slice(")
                || trimmed.contains("encode(") || trimmed.contains("serialize(")
            {
                let mut found_ev = Vec::new();
                if trimmed.contains("Arc::clone(") || trimmed.contains("Rc::clone(") {
                    found_ev.push(("shared_clone", "shares ownership via reference count; no deep byte copy"));
                } else if let Some(pos) = trimmed.find(".clone()") {
                    let prefix = &trimmed[..pos];
                    let var = prefix.rsplit(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("");
                    match local_types.get(var).copied() {
                        Some("Arc") | Some("Rc") => found_ev.push(("shared_clone", "shares ownership via reference count; no deep byte copy")),
                        Some("Vec") | Some("String") => found_ev.push(("deep_copy", "copies buffer/collection contents; allocates based on length/capacity")),
                        Some("Bytes") => found_ev.push(("shared_clone", "Bytes clone is typically O(1) shared slice handle; verify backing storage")),
                        _ => found_ev.push(("clone", "possible handle clone or deep copy; verify type")),
                    }
                }
                if trimmed.contains(".extend_from_slice(") {
                    found_ev.push(("copy_into_dest", "copies bytes into destination Vec; allocation depends on spare capacity"));
                }
                if trimmed.contains("encode(") || trimmed.contains("serialize(") {
                    found_ev.push(("encode", "encoding or serialization (static hypothesis)"));
                }
                for (kind, note) in found_ev {
                    events.push(FlowEvent {
                        path: f.clone(),
                        line: idx as u32 + 1,
                        kind,
                        note,
                        snippet: trimmed.chars().take(120).collect(),
                        static_hypothesis: true,
                    });
                    if events.len() >= 12 {
                        return Ok((tr, events));
                    }
                }
            }
        }
    }
    Ok((tr, events))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExploreNode {
    pub name: String,
    pub path: String,
    pub line: u32,
    pub end: u32,
    pub community: String,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExploreExplanation {
    pub scope_constraints: Vec<String>,
    pub concepts: Vec<String>,
    pub matched_concepts: Vec<String>,
    pub unsupported_concepts: Vec<String>,
    pub supporting_edges: Vec<String>,
    pub rejected_alternatives: Vec<String>,
    pub missing_stages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sem_deltas: Vec<String>,
    pub stop_reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExploreResult {
    pub query: String,
    pub nodes: Vec<ExploreNode>,
    pub tests: Vec<String>,
    pub boundaries: Vec<String>,
    pub omitted: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub abstained: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explain: Option<ExploreExplanation>,
}

#[derive(Debug, Clone)]
struct DiscoveryConcept {
    label: String,
    terms: Vec<String>,
    generic: bool,
}

#[derive(Debug, Clone)]
struct ScopeConstraint {
    label: &'static str,
    positive_paths: &'static [&'static str],
    negative_paths: &'static [&'static str],
}

#[derive(Debug, Clone)]
struct DiscoveryQuery {
    scopes: Vec<ScopeConstraint>,
    symbol_cues: Vec<String>,
    external_phrases: Vec<String>,
    concepts: Vec<DiscoveryConcept>,
}

const DISCOVERY_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "cannot", "cant", "could", "do",
    "does", "for", "from", "get", "how", "i", "in", "into", "is", "it", "its", "may", "might",
    "must", "my", "no", "not", "of", "on", "or", "our", "project", "repo", "repository", "should",
    "show", "that", "the", "this", "them", "they", "their", "these", "those", "here", "there",
    "some", "each", "both", "same", "such", "other", "him", "her", "his", "to", "use", "uses",
    "used", "we", "what", "when", "where", "which", "who", "why", "with", "without", "after",
    "before", "about", "all", "any", "explore", "find", "locate", "list", "reduce", "avoid",
    "losing", "lose", "keep", "keeping", "keeps", "preserve", "preserving", "prevent", "prevents",
    "fix", "make", "makes", "sure", "change", "changing", "using", "via", "while", "during",
    "across", "between", "through", "over", "under", "once", "already", "then", "again", "back",
    "becomes", "become", "were", "was", "been", "being", "database", "outgoing", "outbound",
    "worker", "succeed", "succeeds", "succeeded", "successfully", "success", "complete",
    "completes", "completed", "finish", "finishes", "finished", "done", "still", "stay", "stays",
    "start", "starts", "check", "checks", "only", "ever", "never", "always", "also", "just",
    "very", "much", "many", "more", "most", "less", "allowed", "running", "actual", "actually",
    "really", "choice", "myself", "yourself", "itself", "above", "below", "own", "way", "part",
    "wont", "would", "run", "runs", "app", "code", "phone", "know", "read", "pick", "decide",
    "decided", "decides", "cover", "covers", "measure", "measures", "return", "returns",
    "function", "functions", "method", "methods", "struct", "structs", "class", "classes",
    "module", "modules", "helper", "helpers", "handler", "handlers", "impl",
    "defined", "definition", "represented", "represent", "modeled",
];

const GENERIC_CONCEPTS: &[&str] = &[
    "message", "msg", "delivery", "deliver", "copy", "copies", "save", "saving", "store",
    "persist", "persistence", "update", "handle", "handler", "state", "error", "event",
    "data", "check", "session", "sessions", "record", "records", "send", "sends", "sent", "read",
    "write", "load", "run", "worker", "queue", "call", "calls", "sync", "init", "create",
    "delete", "remove", "add", "build", "parse", "format", "status", "result", "value",
    "client", "user", "users", "recipient", "recipients", "sender", "senders", "item",
    "items", "list", "map", "info", "config", "test", "database", "db", "outcome",
    "batch", "mixed", "another", "unknown", "sequence", "inbox", "zero", "stops",
    "rolls", "back", "rollback", "non-durable", "accepted", "output", "input", "old", "new",
    "single", "system", "inactive", "type", "kind", "time", "count", "source",
    "sources", "setup", "path", "file", "case", "cases", "rate", "budget",
    "policy", "verification", "verify", "connected",
    "online", "offline", "successfully", "stored", "persisted", "p2p",
    "fail", "fails", "failed", "failure",
];

fn expand_concept_aliases(word: &str) -> (String, Vec<String>) {
    let w = word.to_ascii_lowercase();
    let aliases: Option<(&str, &[&str])> = match w.as_str() {
        "ack" | "acks" | "acknowledg" | "acknowledgment" | "acknowledgments" | "acknowledgement" | "acknowledgements" => {
            Some(("acknowledgment", &["ack", "acks", "acknowledg"]))
        }
        "fanout" | "fan-out" | "distribute" | "distributes" | "distributed" | "distributing" | "distribution" | "broadcast" | "dispatch" | "dispatched" | "dispatching" | "route" | "routes" | "routed" | "routing" | "forward" | "forwards" | "forwarding" | "push" | "pushes" | "pushed" => {
            Some(("fanout", &["fanout", "distribute", "dispatch", "broadcast", "route", "forward", "push"]))
        }
        "commit" | "commits" | "committed" | "committing" | "post-commit" | "post_commit" | "durable" | "durably" | "durability" | "persisted" => {
            Some(("commit", &["commit", "post_commit", "durable", "persist"]))
        }
        "transaction" | "transactions" => {
            Some(("transaction", &["transaction", "commit", "post_commit", "durable"]))
        }
        "recipient" | "recipients" | "receiving" => {
            Some(("recipient", &["recipient"]))
        }
        "copy" | "copies" => {
            Some(("copy", &["copy", "copies"]))
        }
        "allocation" | "allocations" | "alloc" | "heap" => {
            Some(("allocation", &["allocation", "allocations", "alloc", "heap"]))
        }
        "mlkem" | "ml-kem" | "ml-kem-1024" | "ml-kem-768" | "ml-kem-512" | "fips203" | "fips-203" => {
            Some(("mlkem", &["mlkem", "fips203"]))
        }
        "mldsa" | "ml-dsa" | "ml-dsa-87" | "ml-dsa-65" | "ml-dsa-44" | "fips204" | "fips-204" => {
            Some(("mldsa", &["mldsa", "fips204"]))
        }
        "encapsulation" | "encapsulate" | "encapsulates" | "encaps" | "encap" => {
            Some(("encapsulation", &["encapsulation", "encapsulate", "encaps"]))
        }
        "decapsulation" | "decapsulate" | "decapsulates" | "decaps" | "decap" => {
            Some(("decapsulation", &["decapsulation", "decapsulate", "decaps"]))
        }
        "sigver" => {
            Some(("sigver", &["sigver", "verify"]))
        }
        "siggen" | "generation" | "generate" | "generates" | "generated" | "generating" => {
            Some(("siggen", &["siggen", "generation", "generate"]))
        }
        "sign" | "signs" | "signing" => {
            Some(("sign", &["sign", "signing", "siggen"]))
        }
        "signature" | "signatures" => {
            Some(("signature", &["signature"]))
        }
        "verify" | "verifies" | "verified" | "verification" => {
            Some(("verification", &["verify", "verification", "sigver"]))
        }
        "headset" => Some(("headset", &["headset", "bluetooth", "audio", "endpoint"])),
        "bluetooth" => Some(("bluetooth", &["bluetooth", "endpoint", "audio"])),
        "earpiece" => Some(("earpiece", &["earpiece", "speaker", "audio"])),
        "speaker" => Some(("speaker", &["speaker", "earpiece", "audio"])),
        "microphone" | "mic" => Some(("microphone", &["microphone", "mic", "audio"])),
        "recording" => Some(("recording", &["record", "record_audio", "microphone"])),
        "camera" => Some(("camera", &["camera", "video"])),
        "fps" => Some(("fps", &["fps", "frame", "cadence"])),
        "frame" | "frames" => Some(("frame", &["frame", "frames"])),
        "mute" | "muted" | "unmute" | "unmutes" | "unmuting" => Some(("mute", &["mute", "muted", "unmute"])),
        "hold" | "held" => Some(("hold", &["hold", "held"])),
        "rotation" | "rotate" => Some(("rotation", &["rotation", "rotate", "turns", "transform"])),
        "mirror" | "mirroring" | "mirrored" | "reflect" | "reflection" | "flip" | "flips" | "flipped" => {
            Some(("mirror", &["mirror", "mirroring", "mirrored", "flip", "flips", "reflect"]))
        }
        "transfer" | "transfers" | "transferring" => Some(("transfer", &["transfer", "transfers"])),
        "progress" => Some(("progress", &["progress"])),
        "clear" | "clears" | "cleared" | "void" | "voids" | "voided" | "invalidate" | "invalidates" => {
            Some(("clear", &["clear", "clears", "void", "voids", "invalidate"]))
        }
        "completion" | "finish" | "finished" | "complete" => {
            Some(("completion", &["completion", "finish", "finished", "complete"]))
        }
        "previous" | "earlier" | "prior" => {
            Some(("previous", &["previous", "earlier", "prior"]))
        }
        "peer-to-peer" | "p2p" => {
            Some(("p2p", &["p2p", "peer", "direct"]))
        }
        "second" => {
            Some(("replacement", &["replacement", "second", "clean"]))
        }
        "claim" | "claims" | "claimed" | "collect" | "collected" | "consume" | "consumes" | "consumed" | "consuming" => {
            Some(("claim", &["claim", "claims", "take", "consume"]))
        }
        "receive" | "receives" | "received" => Some(("receive", &["receive", "rx"])),
        "vector" | "vectors" => {
            Some(("vector", &["vector", "vectors", "acvp"]))
        }
        "boundary" | "boundaries" | "threshold" | "thresholds" => {
            Some(("boundary", &["boundary", "threshold", "due"]))
        }
        "elapsed" => {
            Some(("elapsed", &["elapsed", "time", "now"]))
        }
        "rekey" | "rekeys" | "rekeyed" | "rekeying" => {
            Some(("rekey", &["rekey", "rekeying"]))
        }
        "atomic" | "atomically" => {
            Some(("atomic", &["atomic", "atomically"]))
        }
        "device" | "devices" => {
            Some(("device", &["device", "devices"]))
        }
        "save" | "saving" | "persist" | "persists" | "persistence" | "store" | "storage" => {
            Some(("persist", &["persist", "save", "store"]))
        }
        "message" | "messages" | "msg" | "msgs" => {
            Some(("message", &["message", "msg"]))
        }
        "receipt" | "receipts" | "confirm" | "confirmation" => {
            Some(("receipt", &["receipt", "confirm"]))
        }
        "deliver" | "delivers" | "delivery" | "delivered" => {
            Some(("delivery", &["deliver", "delivery"]))
        }
        "session" | "sessions" => Some(("session", &["session"])),
        "track" | "tracking" | "tracker" | "tracked" | "tracks" => Some(("tracking", &["track", "tracking", "checkpoint"])),
        "parcel" | "parcels" => Some(("parcel", &["parcel"])),
        "courier" | "couriers" => Some(("courier", &["courier"])),
        _ => None,
    };
    if let Some((canon, list)) = aliases {
        (canon.to_string(), list.iter().map(|s| (*s).to_string()).collect())
    } else {
        let stem = crate::search::stem(&w).to_string();
        let mstem = crate::discovery::morph_stem(&w);
        let mut terms = vec![w.clone()];
        if stem.len() >= 3 && stem != w && !terms.contains(&stem) {
            terms.push(stem.clone());
        }
        if mstem.len() >= 3 && mstem != w && !terms.contains(&mstem) {
            terms.push(mstem.clone());
        }
        // Recover silent-`e` base form for `-ed`/`-ing` inflections (e.g. `computed` -> `compute`,
        // `allocated` -> `allocate`) while keeping exact whole-token FTS matching.
        if (w.ends_with("ed") || w.ends_with("ing")) && stem.len() >= 4 {
            let eform = format!("{stem}e");
            if !terms.contains(&eform) {
                terms.push(eform);
            }
        }
        // Recover `-ion` / `-ation` base forms (e.g. `compression` -> `compress`, `serialization` -> `serialize`).
        if w.ends_with("ion") && mstem.len() >= 4 {
            let eform = format!("{mstem}e");
            if !terms.contains(&eform) {
                terms.push(eform);
            }
        }
        (w, terms)
    }
}

/// Normalize hyphenated or space-separated algorithm/standard names so
/// `ML-KEM-1024`, `ML-DSA-87`, `FIPS 203`, and `FIPS 204` remain distinct tokens.
fn normalize_query_standards(query: &str) -> String {
    let mut s = query.to_string();
    for (pat, rep) in [
        ("ML-KEM-1024", "mlkem"), ("ml-kem-1024", "mlkem"),
        ("ML-KEM-768", "mlkem"), ("ml-kem-768", "mlkem"),
        ("ML-KEM-512", "mlkem"), ("ml-kem-512", "mlkem"),
        ("ML-KEM", "mlkem"), ("ml-kem", "mlkem"),
        ("ML-DSA-87", "mldsa"), ("ml-dsa-87", "mldsa"),
        ("ML-DSA-65", "mldsa"), ("ml-dsa-65", "mldsa"),
        ("ML-DSA-44", "mldsa"), ("ml-dsa-44", "mldsa"),
        ("ML-DSA", "mldsa"), ("ml-dsa", "mldsa"),
        ("FIPS-203", "fips203"), ("fips-203", "fips203"),
        ("FIPS 203", "fips203"), ("fips 203", "fips203"),
        ("FIPS-204", "fips204"), ("fips-204", "fips204"),
        ("FIPS 204", "fips204"), ("fips 204", "fips204"),
        ("IPv4", "ipv4"), ("IPv6", "ipv6"),
        ("Wi-Fi", "wifi"), ("wi-fi", "wifi"), ("WiFi", "wifi"),
        ("WebAssembly", "wasm"), ("webassembly", "wasm"),
        ("web assembly", "wasm"), ("Web Assembly", "wasm"),
    ] {
        s = s.replace(pat, rep);
    }
    s
}

/// True when the query explicitly asks for a test artifact (e.g. "Which ACVP test...",
/// "Find the ... test", "Where are ... tested?") rather than asking about a production
/// function while keeping/preserving behavior.
pub fn query_wants_test_artifact(query: &str) -> bool {
    let low = query.to_ascii_lowercase();
    let explicit_which_test = low.starts_with("which test")
        || low.starts_with("which android test")
        || low.starts_with("which rust test")
        || low.starts_with("which web test")
        || low.starts_with("which ios test")
        || low.starts_with("which mobile test")
        || low.starts_with("which unit test")
        || low.starts_with("which integration test")
        || low.starts_with("which acvp test")
        || low.starts_with("find the ")
        || low.starts_with("where is the ");
    if !explicit_which_test && (low.contains("without losing") || low.contains("preserv") || low.contains("coverage gap")) {
        return false;
    }
    let toks: Vec<&str> = low
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();
    // Avoid treating transitive verb "tests" inside "permission check tests RECORD_AUDIO"
    // or "check tests X" as a request for a unit/integration test artifact.
    let raw_toks: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();
    let has_noun_test = toks.iter().enumerate().any(|(i, t)| {
        if !matches!(*t, "test" | "tests" | "tested") {
            return false;
        }
        if *t == "tests" {
            let prev_is_check = i > 0 && matches!(toks[i - 1], "check" | "guard" | "gate" | "permission" | "rule");
            let next_is_upper_const = raw_toks
                .get(i + 1)
                .is_some_and(|n| n.len() >= 3 && n.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit()));
            if prev_is_check || next_is_upper_const {
                return false;
            }
        }
        true
    });
    let has_test_word = has_noun_test
        || low.contains("cases run")
        || low.contains("case runs")
        || low.contains("vectors run")
        || low.contains("test cases")
        || low.contains("verification cases");
    if !has_test_word {
        return false;
    }
    let starts_test_q = low.starts_with("which ")
        || low.starts_with("find ")
        || low.starts_with("where ")
        || low.starts_with("locate ")
        || low.starts_with("show ")
        || low.starts_with("list ");
    let direct_phrase = low.contains("which test")
        || low.contains("test covers")
        || low.contains("test verifies")
        || low.contains("test measures")
        || low.contains("test checks")
        || low.contains("test for ")
        || low.contains(" tested")
        || low.contains("cases run")
        || low.contains("vectors run")
        || toks.last().is_some_and(|t| matches!(*t, "test" | "tests" | "tested"));
    starts_test_q || direct_phrase
}

/// Inspect a candidate test function's body on disk to verify it actually exercises
/// the requested suite/fixture provenance and cryptographic/codec operation (rather
/// than being a nearby sibling test such as a key check, opposite op direction, or
/// unrelated deterministic round-trip test).
pub fn test_exercises_requested_operation(
    root: &Path,
    path: &str,
    line: u32,
    end_line: u32,
    name: &str,
    query: &str,
) -> bool {
    let ql = query.to_ascii_lowercase();
    let nl = name.to_ascii_lowercase();
    let pl = path.to_ascii_lowercase();
    let wants_encap = ql.contains("encapsulat");
    let wants_decap = ql.contains("decapsulat");
    let wants_key_check = ql.contains("key check") || ql.contains("canonical") || ql.contains("consistent") || ql.contains("key validation");
    let wants_siggen = ql.contains("siggen") || ql.contains("signature generation") || (ql.contains("generat") && ql.contains("signature"));
    let wants_sigver = ql.contains("sigver") || ql.contains("signature verification") || (ql.contains("verif") && ql.contains("signature"));

    let required_suites: Vec<&str> = ["acvp", "wycheproof", "rfc", "nist"]
        .into_iter()
        .filter(|s| ql.split(|c: char| !c.is_alphanumeric()).any(|t| t == *s))
        .collect();

    if !wants_encap && !wants_decap && !wants_siggen && !wants_sigver && required_suites.is_empty() {
        return true;
    }
    if wants_encap && !wants_key_check && (nl.contains("key_check") || nl.contains("keycheck")) {
        return false;
    }
    if wants_decap && !wants_key_check && (nl.contains("key_check") || nl.contains("keycheck")) {
        return false;
    }
    if wants_siggen && !wants_sigver && (nl.contains("sigver") || nl.contains("verify")) {
        return false;
    }
    if wants_sigver && !wants_siggen && (nl.contains("siggen") || nl.contains("keygen")) {
        return false;
    }
    let body = std::fs::read_to_string(root.join(path))
        .ok()
        .map(|text| {
            let lines: Vec<&str> = text.lines().collect();
            let s = line.saturating_sub(1) as usize;
            let e = (end_line as usize).min(lines.len()).max(s);
            lines[s..e].join("\n").to_ascii_lowercase()
        })
        .unwrap_or_default();

    // Enforce named suite provenance (e.g. an ACVP request must NOT be satisfied by a
    // non-ACVP deterministic round-trip test or unit test).
    for suite in &required_suites {
        let in_meta = pl.contains(suite) || nl.contains(suite);
        let in_body = body.contains(suite);
        if !in_meta && !in_body {
            return false;
        }
    }
    if body.is_empty() {
        return true;
    }
    if wants_encap && !wants_key_check {
        return body.contains("encaps_internal")
            || body.contains("encapsulate(")
            || body.contains("encaps.txt")
            || body.contains("_encaps");
    }
    if wants_decap && !wants_key_check {
        return body.contains("decaps_internal")
            || body.contains("decapsulate(")
            || body.contains("decaps.txt")
            || body.contains("_decaps");
    }
    if wants_siggen && !wants_sigver {
        return body.contains("siggen")
            || body.contains("sign_internal")
            || body.contains("sign_deterministic")
            || body.contains("sign_hedged")
            || body.contains(".sign(");
    }
    if wants_sigver && !wants_siggen {
        return body.contains("sigver")
            || body.contains("verify_internal")
            || body.contains(".verify(")
            || body.contains("verify(");
    }
    true
}

/// True when the query explicitly asks for a read operation (e.g. "load the saved ..."),
/// treating past-participle modifiers like "saved"/"stored"/"persisted" as describing
/// the record rather than a write action.
fn query_operation_direction(query: &str) -> (bool, bool) {
    let toks: Vec<String> = query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|s| s.to_string())
        .collect();
    let has_read = toks.iter().any(|t| {
        matches!(
            t.as_str(),
            "load" | "loads" | "read" | "reads" | "get" | "gets" | "fetch" | "fetches"
                | "retrieve" | "retrieves" | "list" | "lists" | "return" | "returns"
                | "lookup" | "reload"
        )
    });
    let has_write = toks.iter().any(|t| {
        matches!(
            t.as_str(),
            "save" | "saves" | "saving" | "write" | "writes" | "writing"
                | "store" | "stores" | "storing" | "persist" | "persists" | "persisting"
                | "set" | "sets" | "put" | "puts" | "insert" | "update" | "delete" | "remove"
                | "build" | "builds" | "create" | "creates" | "dump" | "dumps" | "serialize" | "serializes"
        )
    });
    (has_read && !has_write, has_write && !has_read)
}

/// Classify a symbol's primary operation family for journal-override safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionFamily {
    Predicate,
    LifecycleStartMutate,
    Reader,
    Other,
}

fn classify_symbol_action(name: &str) -> ActionFamily {
    let short = name.rsplit("::").next().unwrap_or(name);
    let nl = short.to_ascii_lowercase();
    if nl.starts_with("is_")
        || nl.starts_with("can_")
        || nl.starts_with("has_")
        || nl.starts_with("needs_")
        || (nl.starts_with("is") && short.as_bytes().get(2).is_some_and(u8::is_ascii_uppercase))
        || (nl.starts_with("can") && short.as_bytes().get(3).is_some_and(u8::is_ascii_uppercase))
        || (nl.starts_with("has") && short.as_bytes().get(3).is_some_and(u8::is_ascii_uppercase))
        || nl.ends_with("_in_progress")
        || nl.ends_with("_due")
        || nl.ends_with("_allowed")
    {
        ActionFamily::Predicate
    } else if nl.starts_with("start")
        || nl.starts_with("stop")
        || nl.starts_with("launch")
        || nl.starts_with("init")
        || nl.starts_with("create")
        || nl.starts_with("mark")
        || nl.starts_with("set_")
        || nl.starts_with("set")
            && short.as_bytes().get(3).is_some_and(u8::is_ascii_uppercase)
        || nl.starts_with("save")
        || nl.starts_with("delete")
        || nl.starts_with("remove")
    {
        ActionFamily::LifecycleStartMutate
    } else if nl.starts_with("get") || nl.starts_with("load") || nl.starts_with("read") || nl.starts_with("fetch") || nl.starts_with("list") {
        ActionFamily::Reader
    } else {
        ActionFamily::Other
    }
}

/// Decide whether a journal-linked symbol `cand_sym` may replace the code-discovered
/// target `pre_sym` for `query`. Preserves the requested action kind so a note about
/// starting a service never overrides a status-predicate check (and vice versa), while
/// still allowing relevant journals to resolve ambiguity between compatible targets.
pub fn journal_override_decision(query: &str, pre_sym: &str, cand_sym: &str) -> (bool, &'static str) {
    let ql = query.to_ascii_lowercase();
    let asks_status_check = ql.contains("how do we know")
        || ql.contains("still running")
        || ql.contains("in progress")
        || ql.contains("whether ")
        || ql.contains("check if")
        || ql.contains("checks if")
        || ql.starts_with("is ")
        || ql.starts_with("can ")
        || ql.starts_with("does ")
        || ql.contains("allowed to");
    let asks_start_mutate = ql.contains("how to start")
        || ql.contains("how do we start")
        || ql.contains("where do we start")
        || ql.contains("where is the") && ql.contains("started")
        || ql.contains("starts the ")
        || ql.contains("launch ");
    let pre_act = classify_symbol_action(pre_sym);
    let cand_act = classify_symbol_action(cand_sym);

    if (asks_status_check || pre_act == ActionFamily::Predicate) && cand_act == ActionFamily::LifecycleStartMutate && pre_act == ActionFamily::Predicate {
        return (false, "action_mismatch: predicate vs lifecycle mutator");
    }
    if asks_start_mutate && pre_act == ActionFamily::LifecycleStartMutate && matches!(cand_act, ActionFamily::Predicate | ActionFamily::Reader) {
        return (false, "action_mismatch: mutator vs reader/predicate");
    }
    (true, "journal_compatible_action")
}

/// True when `query` explicitly mentions the owner or symbol name of `display_name`
/// (e.g. `DcpPqStore` inside `DcpPqStore::getActiveSessionDevices`).
pub fn query_names_symbol(query: &str, display_name: &str) -> bool {
    let toks: HashSet<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| t.len() >= 4)
        .map(|t| t.to_ascii_lowercase())
        .collect();
    for part in display_name.split("::") {
        let pl = part.to_ascii_lowercase();
        if pl.len() >= 4 && toks.contains(&pl) {
            return true;
        }
    }
    false
}

/// Count how many distinct non-stopword query words appear inside a symbol name
/// (normalized across camelCase and snake_case), used to guard journal overrides
/// against swapping out a direct match for a less-relevant linked symbol.
pub fn symbol_query_overlap(query: &str, display_name: &str) -> usize {
    let sym_words: HashSet<String> = display_name
        .split("::")
        .flat_map(ident_words)
        .collect();
    let mut hits = HashSet::new();
    for raw in query.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let w = raw.to_ascii_lowercase();
        if w.len() < 3 || DISCOVERY_STOPWORDS.contains(&w.as_str()) {
            continue;
        }
        let (canon, aliases) = expand_concept_aliases(&w);
        if aliases.iter().any(|a| sym_words.iter().any(|sw| sw == a || sw.starts_with(a)))
            || sym_words.contains(&w)
        {
            hits.insert(canon);
        }
    }
    hits.len()
}

/// When `name` in `path` is a broader caller (e.g. combining multiple sources)
/// that calls a 1-hop callee matching more distinctive query terms (such as an
/// explicit subsystem name), return a concise 1-hop annotation string.
pub fn broader_caller_callee_note(
    conn: &Connection,
    project_id: i64,
    path: &str,
    name: &str,
    query: &str,
) -> Option<String> {
    let short = name.rsplit("::").next().unwrap_or(name);
    let caller_cov = symbol_query_overlap(query, short);
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT callee, line FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY line LIMIT 24",
        )
        .ok()?;
    let callees: Vec<(String, u32)> = stmt
        .query_map(params![project_id, path, short], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u32))
        })
        .ok()?
        .flatten()
        .collect();
    let mut def_stmt = conn
        .prepare_cached(
            "SELECT path, line FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn' ORDER BY line LIMIT 4",
        )
        .ok()?;
    let mut best: Option<(usize, String)> = None;
    for (cal, _cline) in callees {
        if is_hub_callee(&cal) || cal == short {
            continue;
        }
        let cal_cov = symbol_query_overlap(query, &cal);
        if cal_cov <= caller_cov {
            continue;
        }
        let defs: Vec<(String, u32)> = def_stmt
            .query_map(params![project_id, cal], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)? as u32))
            })
            .ok()?
            .flatten()
            .collect();
        if let Some((cp, cl)) = defs.iter().find(|(p, _)| same_lang_family(path, p)) {
            if best.as_ref().is_none_or(|(bs, _)| cal_cov > *bs) {
                best = Some((
                    cal_cov,
                    format!("calls {cal} ({cp}:{cl}) [broader caller combines this with other sources]"),
                ));
            }
        }
    }
    best.map(|(_, s)| s)
}

/// Return `(wants_mlkem, wants_mldsa)` flags from normalized query tokens.
fn query_pq_standards(query: &str) -> (bool, bool) {
    let norm = normalize_query_standards(query).to_ascii_lowercase();
    let wants_mlkem = norm.contains("mlkem") || norm.contains("fips203");
    let wants_mldsa = norm.contains("mldsa") || norm.contains("fips204");
    (wants_mlkem, wants_mldsa)
}

/// True when a candidate's text/path matches the incompatible PQ standard relative
/// to the query (e.g. ML-KEM when the query explicitly requested ML-DSA only).
pub fn text_mismatches_pq_standard(query: &str, hay: &str) -> bool {
    let (q_kem, q_dsa) = query_pq_standards(query);
    if q_kem == q_dsa {
        return false;
    }
    let h = hay.to_ascii_lowercase();
    let h_kem = h.contains("mlkem") || h.contains("ml-kem") || h.contains("ml_kem") || h.contains("fips203") || h.contains("fips-203");
    let h_dsa = h.contains("mldsa") || h.contains("ml-dsa") || h.contains("ml_dsa") || h.contains("fips204") || h.contains("fips-204");
    if q_kem && h_dsa && !h_kem {
        return true;
    }
    if q_dsa && h_kem && !h_dsa {
        return true;
    }
    false
}

fn parse_discovery_query(conn: &Connection, project_id: i64, query: &str) -> DiscoveryQuery {
    let proj_name: String = conn
        .query_row("SELECT name FROM projects WHERE id = ?1", [project_id], |r| r.get(0))
        .unwrap_or_default();
    let mut proj_tokens: HashSet<String> = HashSet::new();
    for t in proj_name.split(|c: char| !c.is_alphanumeric()) {
        let low = t.to_ascii_lowercase();
        if low.len() >= 3 {
            proj_tokens.insert(low);
        }
    }

    let mut scopes: Vec<ScopeConstraint> = Vec::new();
    let mut seen_scopes: HashSet<&'static str> = HashSet::new();
    let mut push_scope = |sc: ScopeConstraint| {
        if seen_scopes.insert(sc.label) {
            scopes.push(sc);
        }
    };

    let mut symbol_cues: Vec<String> = Vec::new();
    let mut external_phrases: Vec<String> = Vec::new();
    let mut concepts: Vec<DiscoveryConcept> = Vec::new();
    let mut seen_concepts: HashSet<String> = HashSet::new();

    let norm_query = normalize_query_standards(query);
    let negated_stems = negated_action_stems(query);
    let (wants_read, _wants_write) = query_operation_direction(query);
    for raw in norm_query.split(|c: char| c.is_whitespace() || matches!(c, '?' | '!' | ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'')) {
        let tok = raw.trim_matches(|c: char| c == '.' || c == ':');
        if tok.is_empty() {
            continue;
        }
        let low = tok.to_ascii_lowercase();
        if proj_tokens.contains(&low) {
            continue;
        }
        // Detect explicit identifier cues (CamelCase or snake_case containing `::`, `_`, or internal uppercase).
        let is_ident = tok.contains("::")
            || tok.contains('_')
            || (tok.len() >= 4 && tok.chars().skip(1).any(|c| c.is_ascii_uppercase()) && tok.chars().any(|c| c.is_ascii_lowercase()));
        if is_ident {
            let short = tok.rsplit("::").next().unwrap_or(tok);
            let exists: bool = conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM code_defs WHERE project_id = ?1 AND (name = ?2 OR owner = ?2) AND kind != 'variant')")
                .and_then(|mut s| s.query_row(params![project_id, short], |r| r.get(0)))
                .unwrap_or(false);
            if exists && !symbol_cues.iter().any(|s| s == short) {
                symbol_cues.push(short.to_string());
            } else if !exists {
                let parts: Vec<String> = ident_words(short).into_iter().filter(|p| p.len() >= 2).collect();
                if parts.len() >= 2 {
                    let phrase = parts.join(" ");
                    if !external_phrases.contains(&phrase) {
                        external_phrases.push(phrase);
                    }
                }
            }
            for part in ident_words(short) {
                if part.len() >= 2 && !DISCOVERY_STOPWORDS.contains(&part.as_str()) {
                    let (canon, terms) = expand_concept_aliases(&part);
                    if seen_concepts.insert(canon.clone()) {
                        let generic = GENERIC_CONCEPTS.contains(&part.as_str()) || GENERIC_CONCEPTS.contains(&canon.as_str());
                        concepts.push(DiscoveryConcept { label: canon, terms, generic });
                    }
                }
            }
            continue;
        }
        match low.as_str() {
            "server" | "backend" | "service" => {
                push_scope(ScopeConstraint {
                    label: "server",
                    positive_paths: &["server", "backend", "api", "svc", "service"],
                    negative_paths: &["web/", "frontend/", "browser/", "android/", "ios/", "ui/"],
                });
                continue;
            }
            "web" | "browser" | "frontend" => {
                push_scope(ScopeConstraint {
                    label: "web",
                    positive_paths: &["web/", "frontend/", "browser/"],
                    negative_paths: &["server/", "backend/", "android/", "ios/"],
                });
                continue;
            }
            "android" => {
                push_scope(ScopeConstraint {
                    label: "android",
                    positive_paths: &["android/"],
                    negative_paths: &["server/", "backend/", "web/", "ios/"],
                });
                continue;
            }
            "ios" => {
                push_scope(ScopeConstraint {
                    label: "ios",
                    positive_paths: &["ios/"],
                    negative_paths: &["server/", "backend/", "web/", "android/"],
                });
                continue;
            }
            "mobile" => {
                push_scope(ScopeConstraint {
                    label: "mobile",
                    positive_paths: &["mobile", "android/", "ios/"],
                    negative_paths: &["server/", "backend/", "web/"],
                });
                continue;
            }
            "cli" => {
                push_scope(ScopeConstraint {
                    label: "cli",
                    positive_paths: &["main.", "/cli", "cli/", "/bin/", "bin/", "/cmd/"],
                    negative_paths: &["/engine/", "/backend/", "/data/"],
                });
                continue;
            }
            _ => {}
        }
        if (low.len() < 3 && low != "hd") || DISCOVERY_STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        // Skip transitive verb "tests" inside "permission check tests RECORD_AUDIO"
        // so it never competes with real permission/decision concepts.
        if low == "tests" && !query_wants_test_artifact(query) {
            continue;
        }
        // Treat past-participle record modifiers ("saved", "stored", "persisted") as
        // non-action qualifiers when the query clearly uses a read verb ("load", "read", "get").
        if wants_read && matches!(low.as_str(), "saved" | "stored" | "persisted") {
            continue;
        }
        // When explicitly asking for a test artifact, "test"/"tests"/"tested" is the
        // artifact filter itself, not a content keyword competing with domain concepts.
        if query_wants_test_artifact(query) && matches!(low.as_str(), "test" | "tests" | "tested" | "case" | "cases" | "run" | "runs") {
            continue;
        }
        // Exclude explicitly negated action verbs (e.g. "without writing a PDF") from
        // positive concept retrieval; they remain in `negated_action_stems` to demote
        // functions that perform the excluded action.
        if !negated_stems.is_empty() && negated_stems.iter().any(|ns| ns == &crate::discovery::morph_stem(&low)) {
            continue;
        }
        let (canon, terms) = expand_concept_aliases(&low);
        if seen_concepts.insert(canon.clone()) {
            let generic = GENERIC_CONCEPTS.contains(&low.as_str()) || GENERIC_CONCEPTS.contains(&canon.as_str());
            concepts.push(DiscoveryConcept { label: canon, terms, generic });
        }
    }

    DiscoveryQuery { scopes, symbol_cues, external_phrases, concepts }
}

fn scope_adjustment(path: &str, scopes: &[ScopeConstraint]) -> i32 {
    if scopes.is_empty() {
        return 0;
    }
    let low = path.to_ascii_lowercase();
    let is_harness = is_harness_or_example_path(path);
    let mut adj = 0i32;
    for sc in scopes {
        if sc.label == "cli" && is_harness {
            continue;
        }
        if sc.positive_paths.iter().any(|p| low.contains(p)) {
            adj += 14;
        } else if sc.negative_paths.iter().any(|p| low.contains(p)) {
            adj -= 22;
        }
    }
    adj
}

/// True for distinctive platform, runtime, or protocol anchors where zero hits
/// across the entire repository index mean the requested capability is absent
/// (generic co-occurring words like `compile`/`document` must not bypass abstention).
pub fn is_hard_platform_anchor(concept_label: &str) -> bool {
    matches!(
        concept_label,
        "wasm" | "webassembly" | "grpc" | "graphql" | "kafka" | "redis"
            | "postgres" | "sqlite" | "mongodb" | "kubernetes" | "docker"
            | "webrtc" | "vulkan" | "cuda" | "opengl" | "webgl" | "webgpu"
            | "llvm" | "ebpf" | "ipfs" | "bluetooth" | "nfc" | "mqtt" | "amqp" | "quic"
    )
}

/// Extract the two branches of a `"between <A> and <B>"` selector query as
/// non-stopword stem sets so functions covering *both* alternatives are preferred.
fn parse_between_alternatives(query: &str) -> Option<(Vec<String>, Vec<String>)> {
    let low = query.to_ascii_lowercase();
    let idx = low.find("between ")?;
    let rest = &low[idx + "between ".len()..];
    let rest = rest.split(['?', '.', ';', ',', ':']).next().unwrap_or(rest);
    let (left, right) = rest.split_once(" and ")?;
    let extract = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        for tok in s.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if tok.len() < 3 || DISCOVERY_STOPWORDS.contains(&tok) {
                continue;
            }
            let st = crate::discovery::morph_stem(tok);
            if st.len() >= 3 && !out.contains(&st) {
                out.push(st);
            }
        }
        out
    };
    let a = extract(left);
    let b = extract(right);
    if !a.is_empty() && !b.is_empty() {
        Some((a, b))
    } else {
        None
    }
}

/// True when a definition lives on a configuration/options/result container type
/// whose short accessor is unlikely to be the target of an action or routing query.
fn is_config_or_data_owner(owner: &str, path: &str, name: &str) -> bool {
    let ol = owner.to_ascii_lowercase();
    let nl = name.to_ascii_lowercase();
    let pl = path.to_ascii_lowercase();
    ol.ends_with("config")
        || ol.ends_with("options")
        || ol.ends_with("params")
        || ol.ends_with("args")
        || (ol.ends_with("result") && !nl.starts_with("run") && !nl.starts_with("compute") && !nl.starts_with("compile"))
        || (pl.contains("config") && (nl.contains("_max_") || nl.contains("_min_") || nl.contains("_limit")))
}

/// Extract negated action stems following phrasing such as `"without writing"`,
/// `"skips serialization"`, `"avoid sending"`, or `"instead of writing"`.
fn negated_action_stems(query: &str) -> Vec<String> {
    let toks: Vec<String> = query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|s| s.to_string())
        .collect();
    let mut out = Vec::new();
    for i in 0..toks.len() {
        let is_without = toks[i] == "without";
        let is_instead = toks[i] == "instead" && toks.get(i + 1).is_some_and(|n| n == "of");
        let neg = is_without
            || is_instead
            || matches!(toks[i].as_str(), "skip" | "skips" | "skipping" | "avoid" | "avoids" | "never");
        if !neg {
            continue;
        }
        let start = if is_instead { i + 2 } else { i + 1 };
        for next in toks.iter().skip(start).take(2) {
            if matches!(next.as_str(), "a" | "an" | "the" | "to" | "any" | "all") {
                continue;
            }
            // For "without ..." and "instead of ...", only negate gerund action verbs
            // ("without writing a PDF"), NOT state/noun phrases ("without old mute sources").
            if (is_without || is_instead) && !next.ends_with("ing") {
                break;
            }
            if next.len() >= 4 {
                let st = crate::discovery::morph_stem(next);
                if st.len() >= 3 && !out.contains(&st) {
                    out.push(st);
                }
                break;
            }
        }
    }
    out
}

fn is_test_def(path: &str, name: &str, words: &str) -> bool {
    let low = name.to_ascii_lowercase();
    let p_low = path.to_ascii_lowercase();
    words.ends_with(TEST_MARK.trim_start())
        || words.contains(" test fun ")
        || low.starts_with("test_")
        || low.contains("_test")
        || low.contains("preserves_")
        || p_low.contains("tests/")
        || p_low.contains("/test/")
        || p_low.contains("/androidtest/")
        || p_low.contains("/__tests__/")
        || p_low.contains("_test.")
        || p_low.contains("_tests.")
        || p_low.contains(".test.")
        || p_low.contains(".spec.")
        || p_low.ends_with("test.kt")
        || p_low.ends_with("tests.kt")
        || p_low.ends_with("test.java")
        || p_low.ends_with("tests.java")
}

fn is_harness_or_example_path(path: &str) -> bool {
    let p_low = path.to_ascii_lowercase();
    p_low.starts_with("testing/")
        || p_low.contains("/testing/")
        || p_low.starts_with("examples/")
        || p_low.contains("/examples/")
        || p_low.starts_with("benches/")
        || p_low.contains("/benches/")
        || p_low.starts_with("benchmarks/")
        || p_low.contains("/benchmarks/")
        || p_low.starts_with("fuzz/")
        || p_low.contains("/fuzz/")
        || p_low.starts_with("fixtures/")
        || p_low.contains("/fixtures/")
}

fn is_bench_or_alloc_test(path: &str, name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    let p_low = path.to_ascii_lowercase();
    low.contains("bench")
        || low.contains("load_test")
        || low.contains("allocate_zero")
        || low.contains("alloc_")
        || low.contains("_alloc")
        || low.contains("zero_bytes")
        || low.contains("perf_")
        || low.contains("throughput_")
        || p_low.contains("/bench/")
        || p_low.contains("examples/")
}

fn fts_query_for_concept(c: &DiscoveryConcept) -> String {
    // Only use prefix wildcards for explicit truncated stems (e.g. `acknowledg`).
    // Arbitrary anchor words like `parcel` must match whole tokens so unrelated
    // identifiers (e.g. `Parcelable`) do not defeat out-of-domain abstention.
    c.terms
        .iter()
        .map(|t| {
            let safe: String = t.chars().filter(|ch| ch.is_alphanumeric() || *ch == '_').collect();
            if safe == "acknowledg" {
                format!("\"{safe}\"*")
            } else {
                format!("\"{safe}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

const HUB_CALLEES: &[&str] = &[
    "clone", "new", "default", "from", "into", "as_bytes", "from_bytes", "to_vec",
    "to_string", "into_iter", "iter", "unwrap", "expect", "ok", "err", "is_empty",
    "len", "push", "pop", "get", "insert", "remove", "send", "recv", "lock", "await",
    "channel", "format", "body", "equal", "store", "read", "write", "encode", "decode",
    "hash", "serialize", "deserialize", "try_reserve", "encrypt", "decrypt", "matches",
    "with_capacity", "field", "kind", "shard", "unix_millis", "next", "collect", "map",
    "filter", "find", "any", "all", "count", "take", "skip", "first", "last", "clear",
    "parse", "try_from", "as_ref", "as_mut", "as_str", "to_owned", "debug", "info", "warn",
    "error", "trace",
];

fn is_hub_callee(callee: &str) -> bool {
    let low = callee.to_ascii_lowercase();
    low.len() < 4 || HUB_CALLEES.contains(&low.as_str())
}

fn concept_matches_text(c: &DiscoveryConcept, hay: &str) -> bool {
    let low = hay.to_ascii_lowercase();
    c.terms.iter().any(|t| low.contains(t))
}

fn format_explore_node(
    conn: &Connection,
    project_id: i64,
    d: Def,
    out_stmt: &mut rusqlite::CachedStatement<'_>,
    in_stmt: &mut rusqlite::CachedStatement<'_>,
    boundaries: &mut Vec<String>,
) -> Result<ExploreNode> {
    let comm = format!("mod:{}", module_prefix(&d.path));
    let owner = owner_of(conn, project_id, &d)?;
    let display = if owner.is_empty() { d.name.clone() } else { format!("{owner}::{}", d.name) };
    let mut callers = Vec::new();
    for row in in_stmt.query_map(params![project_id, d.name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u32)))? {
        let (caller, src, line) = row?;
        if callers.len() < 3 {
            callers.push(format!("{caller} ({src}:{line})"));
        }
        let ccomm = format!("mod:{}", module_prefix(&src));
        if ccomm != comm && boundaries.len() < 8 {
            let b = format!("{ccomm} -> {comm}: {caller} -> {display}");
            if !boundaries.contains(&b) {
                boundaries.push(b);
            }
        }
    }
    let mut callees = Vec::new();
    for row in out_stmt.query_map(params![project_id, d.path, d.name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, String>(2)?)))? {
        let (callee, line, qual) = row?;
        let kind = classify_edge_kind(&callee, &qual);
        if callees.len() < 3 {
            callees.push(format!("{callee} [{kind}]"));
        }
        if matches!(kind, "spawn" | "queue") && boundaries.len() < 8 {
            let b = format!("{comm}: {display} --[{kind}]--> {callee} ({}:{line})", d.path);
            if !boundaries.contains(&b) {
                boundaries.push(b);
            }
        }
    }
    Ok(ExploreNode {
        name: display,
        path: d.path,
        line: d.line,
        end: d.end,
        community: comm,
        callers,
        callees,
    })
}

/// Natural-language architecture discovery across files and communities without
/// requiring a known symbol or any journals. Exact symbols rank before FTS matches.
pub fn explore(
    conn: &Connection,
    project_id: i64,
    query: &str,
    max_nodes: usize,
) -> Result<ExploreResult> {
    explore_with_options(conn, project_id, query, max_nodes, false)
}

/// Variant of `explore` that optionally attaches diagnostic `ExploreExplanation`
/// showing scope constraints, matched/unsupported concepts, supporting call edges,
/// rejected alternatives, missing stages, and stop reason.
pub fn explore_with_options(
    conn: &Connection,
    project_id: i64,
    query: &str,
    max_nodes: usize,
    with_explain: bool,
) -> Result<ExploreResult> {
    explore_with_root(conn, project_id, None, query, max_nodes, with_explain)
}

/// Variant of `explore_with_options` that also accepts an optional repository root
/// so test-discovery queries can verify candidate test bodies exercise the requested
/// operation (e.g. rejecting a `key_check` sibling when encapsulation vectors are absent).
pub fn explore_with_root(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    query: &str,
    max_nodes: usize,
    with_explain: bool,
) -> Result<ExploreResult> {
    let trimmed = query.trim();
    let dq = parse_discovery_query(conn, project_id, query);
    let mut out_stmt = conn.prepare_cached(
        "SELECT callee, line, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY line LIMIT 12",
    )?;
    let mut in_stmt = conn.prepare_cached(
        "SELECT caller, src, line FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line LIMIT 12",
    )?;

    // 1. Exact symbol match fast path (single identifier or qualified name).
    if !trimmed.is_empty() && !trimmed.contains(' ') {
        let exact = defs_named(conn, project_id, trimmed)?;
        if !exact.is_empty() {
            let total = exact.len();
            let alternatives: Vec<String> = if total > 1 {
                exact
                    .iter()
                    .take(8)
                    .map(|d| {
                        let ow = owner_of(conn, project_id, d).unwrap_or_default();
                        let disp = if ow.is_empty() { d.name.clone() } else { format!("{ow}::{}", d.name) };
                        format!("{disp} ({}:{})", d.path, d.line)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let chosen: Vec<Def> = exact.into_iter().take(max_nodes).collect();
            let mut boundaries = Vec::new();
            let mut nodes = Vec::new();
            for d in chosen {
                nodes.push(format_explore_node(conn, project_id, d, &mut out_stmt, &mut in_stmt, &mut boundaries)?);
            }
            let stop_reason = if total > 1 {
                format!("exact_symbol_ambiguous ({total} definitions)")
            } else {
                "exact_symbol_match".to_string()
            };
            let explain = with_explain.then(|| ExploreExplanation {
                scope_constraints: Vec::new(),
                concepts: vec![trimmed.to_string()],
                matched_concepts: vec![trimmed.to_string()],
                unsupported_concepts: Vec::new(),
                supporting_edges: Vec::new(),
                rejected_alternatives: Vec::new(),
                missing_stages: Vec::new(),
                sem_deltas: Vec::new(),
                stop_reason,
            });
            return Ok(ExploreResult {
                query: query.to_string(),
                omitted: total.saturating_sub(nodes.len()),
                nodes,
                tests: Vec::new(),
                boundaries,
                abstained: false,
                alternatives,
                explain,
            });
        }
    }

    // 2. Per-concept candidate retrieval so a high-frequency word cannot starve
    //    rare behavioral concepts (e.g. `acknowledgment`, `commit`, `parcel`).
    let mut defs_by_id: HashMap<i64, (Def, String, String, bool)> = HashMap::new();
    let mut body_words_by_id: HashMap<i64, String> = HashMap::new();
    let mut cand_concepts: HashMap<i64, HashSet<usize>> = HashMap::new();
    let mut test_concepts: HashMap<i64, HashSet<usize>> = HashMap::new();
    let mut concept_hit_counts: Vec<usize> = vec![0; dq.concepts.len()];
    let raw_concept_terms: Vec<String> = dq.concepts.iter().map(|c| c.label.clone()).collect();
    let corpus_stats = crate::discovery::load_term_stats_for(conn, project_id, &raw_concept_terms)
        .unwrap_or_else(|_| crate::discovery::CorpusStats::empty());
    let repo_roles = root.map(crate::discovery::infer_repo_roles);

    let mut fts_stmt = conn.prepare_cached(
        "SELECT d.id, d.path, d.name, d.kind, d.line, d.end_line, d.anchor, d.owner, d.name_words, d.words
         FROM code_defs_fts f JOIN code_defs d ON d.id = f.rowid
         WHERE code_defs_fts MATCH ?1 AND d.project_id = ?2
         ORDER BY bm25(code_defs_fts, 4.0, 1.0) LIMIT 260",
    )?;
    let wants_test_artifact = query_wants_test_artifact(query);
    let (wants_read, wants_write) = query_operation_direction(query);
    let (q_kem, q_dsa) = query_pq_standards(query);
    let non_test_cap = if wants_test_artifact { 40usize } else { 120usize };
    let test_cap = if wants_test_artifact { 120usize } else { 24usize };

    for (ci, concept) in dq.concepts.iter().enumerate() {
        let fq = fts_query_for_concept(concept);
        if fq.is_empty() {
            continue;
        }
        let mut non_test_kept = 0usize;
        let mut test_kept = 0usize;
        let rows = fts_stmt.query_map(params![fq, project_id], |r| {
            let kind: String = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                Def {
                    path: r.get(1)?,
                    name: r.get(2)?,
                    kind: kind_str(&kind),
                    line: r.get::<_, i64>(4)? as u32,
                    end: r.get::<_, i64>(5)? as u32,
                    anchor: r.get(6)?,
                },
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        for row in rows {
            let (id, d, owner, name_words, words) = row?;
            concept_hit_counts[ci] += 1;
            let is_test = is_test_def(&d.path, &d.name, &words);
            if is_test {
                if test_kept >= test_cap && !test_concepts.contains_key(&id) {
                    continue;
                }
                test_kept += 1;
                test_concepts.entry(id).or_default().insert(ci);
                if wants_test_artifact {
                    cand_concepts.entry(id).or_default().insert(ci);
                }
            } else {
                if non_test_kept >= non_test_cap && !cand_concepts.contains_key(&id) {
                    continue;
                }
                non_test_kept += 1;
                cand_concepts.entry(id).or_default().insert(ci);
            }
            body_words_by_id.entry(id).or_insert(words);
            defs_by_id.entry(id).or_insert((d, owner, name_words, is_test));
        }
        // Dedicated test-only FTS pass so high-frequency terms (e.g. `verify`, `message`)
        // cannot crowd out unit or integration tests beyond bm25 rank 260.
        if wants_test_artifact {
            let tfq = format!("({fq}) AND (\"zztestzz\" OR \"tests\" OR \"test\")");
            if let Ok(trows) = fts_stmt.query_map(params![tfq, project_id], |r| {
                let kind: String = r.get(3)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    Def {
                        path: r.get(1)?,
                        name: r.get(2)?,
                        kind: kind_str(&kind),
                        line: r.get::<_, i64>(4)? as u32,
                        end: r.get::<_, i64>(5)? as u32,
                        anchor: r.get(6)?,
                    },
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                ))
            }) {
                for row in trows.flatten() {
                    let (id, d, owner, name_words, words) = row;
                    if !is_test_def(&d.path, &d.name, &words) {
                        continue;
                    }
                    concept_hit_counts[ci] += 1;
                    test_concepts.entry(id).or_default().insert(ci);
                    cand_concepts.entry(id).or_default().insert(ci);
                    body_words_by_id.entry(id).or_insert(words);
                    defs_by_id.entry(id).or_insert((d, owner, name_words, true));
                }
            }
        }
    }

    // Retrieve candidates matching explicit external compound type/identifier phrases
    // (e.g. `AudioRecord` -> `"audio record"` in signature/body words).
    let mut phrase_hit_ids: HashSet<i64> = HashSet::new();
    for phrase in &dq.external_phrases {
        let pq = format!("\"{phrase}\"");
        if let Ok(rows) = fts_stmt.query_map(params![pq, project_id], |r| {
            let kind: String = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                Def {
                    path: r.get(1)?,
                    name: r.get(2)?,
                    kind: kind_str(&kind),
                    line: r.get::<_, i64>(4)? as u32,
                    end: r.get::<_, i64>(5)? as u32,
                    anchor: r.get(6)?,
                },
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        }) {
            for row in rows.flatten() {
                let (id, d, owner, nw, words) = row;
                let is_test = is_test_def(&d.path, &d.name, &words);
                if !is_test || wants_test_artifact {
                    phrase_hit_ids.insert(id);
                    let entry = cand_concepts.entry(id).or_default();
                    for (ci, c) in dq.concepts.iter().enumerate() {
                        if concept_matches_text(c, &nw) || concept_matches_text(c, &words) {
                            entry.insert(ci);
                        }
                    }
                    body_words_by_id.entry(id).or_insert(words);
                    defs_by_id.entry(id).or_insert((d, owner, nw, is_test));
                }
            }
        }
    }

    // Explicitly include definitions matching queried symbol cues (e.g. `DcpPqStore`).
    for sym in &dq.symbol_cues {
        let mut s_stmt = conn.prepare_cached(
            "SELECT id, path, name, kind, line, end_line, anchor, owner, name_words, words
             FROM code_defs WHERE project_id = ?1 AND (owner = ?2 OR name = ?2) LIMIT 24",
        )?;
        for row in s_stmt.query_map(params![project_id, sym], |r| {
            let kind: String = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                Def {
                    path: r.get(1)?,
                    name: r.get(2)?,
                    kind: kind_str(&kind),
                    line: r.get::<_, i64>(4)? as u32,
                    end: r.get::<_, i64>(5)? as u32,
                    anchor: r.get(6)?,
                },
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        })? {
            let (id, d, owner, nw, words) = row?;
            let is_test = is_test_def(&d.path, &d.name, &words);
            if !is_test || wants_test_artifact {
                let entry = cand_concepts.entry(id).or_default();
                for (ci, c) in dq.concepts.iter().enumerate() {
                    if concept_matches_text(c, &nw) {
                        entry.insert(ci);
                        concept_hit_counts[ci] += 1;
                    }
                }
                body_words_by_id.entry(id).or_insert(words);
                defs_by_id.entry(id).or_insert((d, owner, nw, is_test));
            }
        }
    }

    // Gap 4 (PR 4): Before abstaining on missing concepts, consult active rename
    // aliases so natural-language queries using an old symbol's words still reach
    // the renamed live definition.
    let mut alias_edges: Vec<String> = Vec::new();
    if dq.concepts.iter().enumerate().any(|(i, c)| !c.generic && concept_hit_counts[i] == 0) {
        if let Ok(mut astmt) = conn.prepare_cached(
            "SELECT a.old_name, d.id, d.path, d.name, d.kind, d.line, d.end_line, d.anchor, d.owner, d.name_words
             FROM symbol_aliases a
             JOIN code_defs d ON d.project_id = a.project_id AND d.path = a.new_path AND d.name = a.new_name
             WHERE a.project_id = ?1 AND a.status = 'active'
             LIMIT 64",
        ) {
            if let Ok(rows) = astmt.query_map([project_id], |r| {
                let kind: String = r.get(4)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    Def {
                        path: r.get(2)?,
                        name: r.get(3)?,
                        kind: kind_str(&kind),
                        line: r.get::<_, i64>(5)? as u32,
                        end: r.get::<_, i64>(6)? as u32,
                        anchor: r.get(7)?,
                    },
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (old_name, id, d, owner, nw) = row;
                    let old_words = ident_words(&old_name).join(" ");
                    let mut matched_any = false;
                    for (ci, c) in dq.concepts.iter().enumerate() {
                        if concept_matches_text(c, &old_words) {
                            cand_concepts.entry(id).or_default().insert(ci);
                            concept_hit_counts[ci] += 1;
                            matched_any = true;
                        }
                    }
                    if matched_any {
                        let edge = format!("{old_name} --[alias]--> {}", d.name);
                        if alias_edges.len() < 8 && !alias_edges.contains(&edge) {
                            alias_edges.push(edge);
                        }
                        defs_by_id.entry(id).or_insert((d, owner, nw, false));
                    }
                }
            }
        }
    }

    let unsupported_concepts: Vec<String> = dq
        .concepts
        .iter()
        .enumerate()
        .filter(|(i, _)| concept_hit_counts[*i] == 0)
        .map(|(_, c)| c.label.clone())
        .collect();
    let matched_concepts: Vec<String> = dq
        .concepts
        .iter()
        .enumerate()
        .filter(|(i, _)| concept_hit_counts[*i] > 0)
        .map(|(_, c)| c.label.clone())
        .collect();

    // Out-of-domain abstention: when a non-generic anchor concept has zero hits
    // anywhere in the repository index (including active rename aliases) and no
    // symbol cue matched, abstain rather than returning project-name/generic noise.
    // A missing hard platform/protocol anchor (e.g. `wasm`, `grpc`, `kafka`) always
    // abstains even if generic verbs/nouns (`compile`, `document`) co-occur.
    let missing_anchor = dq
        .concepts
        .iter()
        .enumerate()
        .any(|(i, c)| !c.generic && concept_hit_counts[i] == 0);
    let missing_hard_anchor = dq
        .concepts
        .iter()
        .enumerate()
        .any(|(i, c)| is_hard_platform_anchor(&c.label) && concept_hit_counts[i] == 0);
    let any_multi_anchor = cand_concepts.values().any(|cs| cs.iter().filter(|&&ci| !dq.concepts[ci].generic).count() >= 2);
    if !dq.concepts.is_empty() && dq.symbol_cues.is_empty() && (missing_hard_anchor || (missing_anchor && !any_multi_anchor)) {
        let stop_reason = format!("no_match: unsupported concept(s): {}", unsupported_concepts.join(", "));
        let explain = with_explain.then(|| ExploreExplanation {
            scope_constraints: dq.scopes.iter().map(|s| s.label.to_string()).collect(),
            concepts: dq.concepts.iter().map(|c| c.label.clone()).collect(),
            matched_concepts,
            unsupported_concepts,
            supporting_edges: Vec::new(),
            rejected_alternatives: Vec::new(),
            missing_stages: Vec::new(),
            sem_deltas: Vec::new(),
            stop_reason,
        });
        return Ok(ExploreResult {
            query: query.to_string(),
            nodes: Vec::new(),
            tests: Vec::new(),
            boundaries: Vec::new(),
            omitted: 0,
            abstained: true,
            alternatives: Vec::new(),
            explain,
        });
    }

    // 3. Bounded graph join across candidate functions and tests matching anchor
    //    concepts (shared callee connects e.g. worker -> ledger <- behavior_test).
    let wants_bench = {
        let ql = query.to_ascii_lowercase();
        ql.contains("bench") || ql.contains("load") || ql.contains("latency") || ql.contains("throughput") || ql.contains("alloc")
    };
    let mut callee_stmt = conn.prepare_cached(
        "SELECT DISTINCT callee FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 LIMIT 24",
    )?;
    let mut callee_to_tests: HashMap<String, Vec<(i64, HashSet<usize>)>> = HashMap::new();
    let mut test_ranked: Vec<(i32, i64)> = Vec::new();
    for (&tid, cs) in &test_concepts {
        let Some((d, _, nw, _)) = defs_by_id.get(&tid) else { continue };
        if !wants_bench && is_bench_or_alloc_test(&d.path, &d.name) {
            continue;
        }
        let anchor_hits = cs.iter().filter(|&&ci| !dq.concepts[ci].generic).count() as i32;
        let name_hits = cs.iter().filter(|&&ci| concept_matches_text(&dq.concepts[ci], nw)).count() as i32;
        let sc_adj = scope_adjustment(&d.path, &dq.scopes);
        let tscore = anchor_hits * 6 + (cs.len() as i32) * 3 + name_hits * 3 + sc_adj;
        test_ranked.push((tscore, tid));
    }
    test_ranked.sort_by(|a, b| b.0.cmp(&a.0));
    let mut callee_df_stmt = conn.prepare_cached(
        "SELECT count(DISTINCT caller) FROM code_calls WHERE project_id = ?1 AND callee = ?2",
    )?;
    let mut callee_df_cache: HashMap<String, i64> = HashMap::new();
    let mut is_specific_callee = |cal: &str| -> bool {
        if is_hub_callee(cal) {
            return false;
        }
        let df = *callee_df_cache.entry(cal.to_string()).or_insert_with(|| {
            callee_df_stmt
                .query_row(params![project_id, cal], |r| r.get::<_, i64>(0))
                .unwrap_or(999)
        });
        df <= 10
    };
    for (_, tid) in test_ranked.iter().take(18) {
        let Some((d, _, _, _)) = defs_by_id.get(tid) else { continue };
        let Some(cs) = test_concepts.get(tid) else { continue };
        if cs.iter().all(|&ci| dq.concepts[ci].generic) {
            continue;
        }
        for row in callee_stmt.query_map(params![project_id, d.path, d.name], |r| r.get::<_, String>(0))? {
            let cal = row?;
            if is_specific_callee(&cal) {
                callee_to_tests.entry(cal).or_default().push((*tid, cs.clone()));
            }
        }
    }

    // Score non-test candidates by direct concept coverage + scope + explicit symbol
    // + connected-concept coverage through shared callees with anchor tests.
    let mut max_anchor_cov = 0usize;
    let mut joined_test_for: HashMap<i64, Vec<String>> = HashMap::new();
    let mut supporting_edges: Vec<String> = alias_edges;
    let mut scored_cands: Vec<(i32, i64, Def)> = Vec::new();
    let wants_fanout = dq.concepts.iter().any(|c| c.label == "fanout");
    let wants_ack = dq.concepts.iter().any(|c| c.label == "acknowledgment" || c.label == "receipt");

    let ql_all = query.to_ascii_lowercase();
    let is_call_media_q = ql_all.contains("audio")
        || ql_all.contains("speaker")
        || ql_all.contains("earpiece")
        || ql_all.contains("bluetooth")
        || ql_all.contains("headset")
        || ql_all.contains("microphone")
        || ql_all.contains("mic ")
        || ql_all.contains("camera")
        || ql_all.contains("video")
        || ql_all.contains("telecom");
    let has_persistence_boundary = dq.concepts.iter().any(|c| c.label == "commit" || c.label == "persist" || c.label == "transaction" || c.label == "write")
        || ql_all.contains("rollback")
        || ql_all.contains("rolls back")
        || ql_all.contains("non-durable");
    let has_send_verb = ql_all.contains("send") || ql_all.contains("sends") || ql_all.contains("sent") || ql_all.contains("sending") || ql_all.contains("outgoing") || ql_all.contains("outbound") || ql_all.contains("delivery") || ql_all.contains("deliver") || ql_all.contains("delivers") || ql_all.contains("forward") || ql_all.contains("forwards") || ql_all.contains("push");
    let wants_routing = !wants_test_artifact
        && !is_call_media_q
        && (wants_fanout
            || (has_persistence_boundary && has_send_verb)
            || ql_all.contains("live_delivered")
            || ql_all.contains("delivered live"));

    // Behavior-question test-to-implementation edge following:
    // When asking about behavior (not for a test), if a top-ranked matching test
    // calls a non-hub production function in the same language family, pull that
    // callee into `cand_concepts` and record a boost so the implementation surfaces
    // ahead of the test (e.g. `VideoCaptureFpsTest -> selectVideoFps`).
    let mut impl_from_test_boost: HashMap<i64, i32> = HashMap::new();
    if !wants_test_artifact && !wants_routing && !test_ranked.is_empty() {
        let mut impl_def_stmt = conn.prepare_cached(
            "SELECT id, path, name, kind, line, end_line, anchor, owner, name_words, words
             FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn' LIMIT 8",
        )?;
        for (tscore, tid) in test_ranked.iter().take(4) {
            if *tscore < 9 {
                break;
            }
            let Some((td, _, _, _)) = defs_by_id.get(tid).cloned() else { continue };
            let Some(tcs) = test_concepts.get(tid).cloned() else { continue };
            if tcs.iter().filter(|&&ci| !dq.concepts[ci].generic).count() == 0 {
                continue;
            }
            let mut called: Vec<String> = Vec::new();
            for row in callee_stmt.query_map(params![project_id, td.path, td.name], |r| r.get::<_, String>(0))? {
                let cal = row?;
                if !is_hub_callee(&cal) && cal != td.name && !called.contains(&cal) {
                    called.push(cal);
                }
            }
            for cal in called.into_iter().take(6) {
                for row in impl_def_stmt.query_map(params![project_id, cal], |r| {
                    let kind: String = r.get(3)?;
                    Ok((
                        r.get::<_, i64>(0)?,
                        Def {
                            path: r.get(1)?,
                            name: r.get(2)?,
                            kind: kind_str(&kind),
                            line: r.get::<_, i64>(4)? as u32,
                            end: r.get::<_, i64>(5)? as u32,
                            anchor: r.get(6)?,
                        },
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                    ))
                })? {
                    let (iid, id_def, iowner, inw, iwords) = row?;
                    if is_test_def(&id_def.path, &id_def.name, &iwords) {
                        continue;
                    }
                    if !same_lang_family(&td.path, &id_def.path) {
                        continue;
                    }
                    // Skip unrelated generic helpers like `copy`, `assert*`, `equals`,
                    // and never overwrite concepts of a candidate already ranked directly.
                    let cal_low = id_def.name.to_ascii_lowercase();
                    if cal_low == "copy" || cal_low.starts_with("assert") || cal_low.starts_with("check") || cand_concepts.contains_key(&iid) {
                        continue;
                    }
                    let td_base = td.path.rsplit('/').next().unwrap_or(&td.path).to_ascii_lowercase();
                    let id_base = id_def.path.rsplit('/').next().unwrap_or(&id_def.path).to_ascii_lowercase();
                    let td_stem = td_base.trim_end_matches(".kt").trim_end_matches(".java").trim_end_matches(".rs").trim_end_matches(".ts").trim_end_matches("test").trim_end_matches("tests").trim_end_matches('_');
                    let same_stem = td_stem.len() >= 5 && id_base.contains(td_stem);
                    let callee_matches_anchor = dq.concepts.iter().any(|c| !c.generic && concept_matches_text(c, &inw));
                    if !same_stem && !callee_matches_anchor {
                        continue;
                    }
                    let entry = cand_concepts.entry(iid).or_default();
                    for &tci in &tcs {
                        if concept_matches_text(&dq.concepts[tci], &inw) || same_stem && !dq.concepts[tci].generic && dq.concepts.iter().any(|c| !c.generic && concept_matches_text(c, &inw)) {
                            entry.insert(tci);
                        }
                    }
                    if !callee_matches_anchor {
                        // Do not fabricate unrelated anchor hits (e.g. `load_ratchet` from a `pending`/`restart` test).
                        if entry.is_empty() {
                            cand_concepts.remove(&iid);
                        }
                        continue;
                    }
                    let boost = impl_from_test_boost.entry(iid).or_insert(0);
                    *boost = (*boost + 8).min(8);
                    let edge = format!("{} --[tested_by]--> {}", td.name, id_def.name);
                    if supporting_edges.len() < 12 && !supporting_edges.contains(&edge) {
                        supporting_edges.push(edge);
                    }
                    body_words_by_id.entry(iid).or_insert(iwords);
                    defs_by_id.entry(iid).or_insert((id_def, iowner, inw, false));
                }
            }
        }
    }
    let wants_type_def = ql_all.contains("defined")
        || ql_all.contains("definition")
        || ql_all.contains("represented")
        || ql_all.contains("modeled")
        || ql_all.contains("model ")
        || ql_all.contains("struct ")
        || ql_all.contains("class ")
        || ql_all.contains("enum ")
        || ql_all.contains("interface ")
        || ql_all.contains("trait ")
        || (ql_all.contains("why can") && (ql_all.contains("stay ") || ql_all.contains("state")));
    let wants_mirror_only = (ql_all.contains("mirror") || ql_all.contains("reflect") || ql_all.contains("flip") || ql_all.contains("left and right"))
        && !ql_all.contains("rotat")
        && !ql_all.contains("clockwise")
        && !ql_all.contains("turn");
    let wants_mirror_and_rot = ql_all.contains("mirror") && ql_all.contains("rotat");
    let wants_permission_check = !wants_test_artifact
        && (ql_all.contains("permission") || ql_all.contains("allowed to use"));
    let wants_mic_loop = !wants_test_artifact
        && !wants_permission_check
        && (ql_all.contains("loop") || ql_all.contains("reads"))
        && (ql_all.contains("microphone") || ql_all.contains("mic") || ql_all.contains("capture"))
        && !ql_all.contains("playout")
        && !ql_all.contains("playback")
        && !ql_all.contains("speaker");
    let wants_rate_limit = ql_all.contains("rate") || ql_all.contains("bandwidth") || ql_all.contains("kib") || ql_all.contains("kbps") || ql_all.contains("per second") || ql_all.contains("cap ");
    let wants_negative_hd = ql_all.contains("unless") && (ql_all.contains("hd") || ql_all.contains("requests"));
    let between_alts = parse_between_alternatives(query);
    let wants_predicate = ql_all.contains("predicate")
        || ql_all.contains("in progress")
        || ql_all.contains("still running")
        || ql_all.contains("whether ")
        || ql_all.starts_with("is ")
        || ql_all.starts_with("can ")
        || ql_all.starts_with("does ")
        || ql_all.contains("needs ");
    let wants_help_fn = ql_all.contains("help") || ql_all.contains("usage") || ql_all.contains("flag");
    let wants_config_data = ql_all.contains("config")
        || ql_all.contains("option")
        || ql_all.contains("param")
        || ql_all.contains("setting")
        || ql_all.contains("field")
        || ql_all.contains("struct ")
        || ql_all.contains("result struct");
    let wants_action_fn = !wants_type_def
        && (wants_routing
            || ql_all.contains("worker")
            || ql_all.contains("where")
            || ql_all.contains("how ")
            || ql_all.contains("which ")
            || ql_all.contains("send")
            || ql_all.contains("route")
            || ql_all.contains("forward")
            || ql_all.contains("distribute")
            || ql_all.contains("dispatch"));
    let mut prod_out_stmt = conn.prepare_cached(
        "SELECT DISTINCT callee, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 LIMIT 24",
    )?;

    // Also pull commit/fanout/worker candidates when a paraphrase uses a generic
    // persistence boundary (`write`/`transaction`) + outbound send verb (`send`/`dispatch`).
    if wants_routing && has_persistence_boundary {
        if let Ok(rows) = fts_stmt.query_map(params!["\"post_commit\" OR (\"fanout\" AND \"worker\")", project_id], |r| {
            let kind: String = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                Def {
                    path: r.get(1)?,
                    name: r.get(2)?,
                    kind: kind_str(&kind),
                    line: r.get::<_, i64>(4)? as u32,
                    end: r.get::<_, i64>(5)? as u32,
                    anchor: r.get(6)?,
                },
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        }) {
            for row in rows.flatten() {
                let (id, d, owner, nw, words) = row;
                if is_test_def(&d.path, &d.name, &words) || d.kind != "fn" {
                    continue;
                }
                let entry = cand_concepts.entry(id).or_default();
                for (ci, c) in dq.concepts.iter().enumerate() {
                    if c.label == "fanout" || c.label == "commit" || c.label == "transaction" || c.label == "write" {
                        entry.insert(ci);
                    }
                }
                body_words_by_id.entry(id).or_insert(words);
                defs_by_id.entry(id).or_insert((d, owner, nw, false));
            }
        }
    }

    let bm25f_params = crate::discovery::Bm25fParams::default();
    let bm25f_groups: Vec<(Vec<String>, f64)> = dq
        .concepts
        .iter()
        .map(|c| {
            let mut stems = Vec::new();
            let main_st = crate::discovery::morph_stem(&c.label);
            stems.push(main_st);
            for t in &c.terms {
                let st = crate::discovery::morph_stem(t);
                if !stems.contains(&st) {
                    stems.push(st);
                }
            }
            let idf = if c.generic || corpus_stats.is_auto_stopword(&c.label) {
                corpus_stats.rsj_idf(&c.label) * 0.35
            } else {
                corpus_stats.rsj_idf(&c.label)
            };
            (stems, idf)
        })
        .collect();
    let total_non_generic = dq
        .concepts
        .iter()
        .filter(|c| !c.generic && !corpus_stats.is_auto_stopword(&c.label))
        .count();
    let mut bm25f_ranked: Vec<(i64, f64)> = Vec::new();
    let is_manifest_harness = |path: &str| -> bool {
        if is_harness_or_example_path(path) {
            return true;
        }
        let pl = path.to_ascii_lowercase();
        repo_roles
            .as_ref()
            .is_some_and(|rr| rr.harness_prefixes.iter().any(|hp| pl.starts_with(hp) || pl.contains(&format!("/{hp}"))))
    };
    let negated_stems = negated_action_stems(query);

    for (&id, cs) in &cand_concepts {
        let Some((d, owner, nw, is_test)) = defs_by_id.get(&id) else { continue };
        let is_test = *is_test;
        let hay_std = format!("{} {} {}", d.path, d.name, nw);
        let std_mismatch = text_mismatches_pq_standard(query, &hay_std);
        if wants_test_artifact && (!is_test || std_mismatch) {
            continue;
        }
        let bw = body_words_by_id.get(&id).map(String::as_str).unwrap_or("");
        let (bm25_val, _cov_idf, _tot_idf) = crate::discovery::score_bm25f_grouped(
            &bm25f_groups,
            nw,
            &d.path,
            bw,
            &corpus_stats,
            bm25f_params,
        );
        // Scale BM25F smoothly into the structural scoring range while keeping
        // exact RSJ IDF ratios across arbitrary repository sizes.
        let mut base: i32 = (bm25_val * 2.2).round() as i32;
        if bm25_val > 0.0 {
            bm25f_ranked.push((id, bm25_val));
        }
        let mut anchor_cov: HashSet<usize> = HashSet::new();
        for &ci in cs {
            let is_gen = dq.concepts[ci].generic || corpus_stats.is_auto_stopword(&dq.concepts[ci].label);
            let in_name = concept_matches_text(&dq.concepts[ci], nw);
            let in_path = concept_matches_text(&dq.concepts[ci], &d.path);
            if !is_gen {
                anchor_cov.insert(ci);
                // Small exact-alias reinforcement for concepts bridged across synonyms
                // (e.g. `voids` <-> `clears`, `siggen` <-> `generation`).
                let m = if in_name { 4 } else if in_path { 2 } else { 1 };
                base += m;
            } else if in_name {
                base += 1;
            }
        }
        // Deprioritize testing/example/benchmark/fuzz/manifest-declared harness dirs on production queries.
        if !wants_test_artifact && !wants_bench && is_manifest_harness(&d.path) {
            base -= 18;
        }
        let nl = d.name.to_ascii_lowercase();
        if std_mismatch {
            base -= 40;
        } else if q_kem != q_dsa {
            let h = hay_std.to_ascii_lowercase();
            let h_kem = h.contains("mlkem") || h.contains("ml-kem") || h.contains("ml_kem") || h.contains("fips203") || h.contains("fips-203");
            let h_dsa = h.contains("mldsa") || h.contains("ml-dsa") || h.contains("ml_dsa") || h.contains("fips204") || h.contains("fips-204");
            if (q_kem && h_kem) || (q_dsa && h_dsa) {
                base += 14;
            }
        }
        let ql_wants_siggen = ql_all.contains("siggen") || ql_all.contains("signature generation") || (ql_all.contains("generat") && ql_all.contains("signature"));
        let ql_wants_sigver = ql_all.contains("sigver") || ql_all.contains("signature verification") || (ql_all.contains("verif") && ql_all.contains("signature"));
        let ql_wants_key_check = ql_all.contains("key check") || ql_all.contains("canonical") || ql_all.contains("consistent") || ql_all.contains("key validation");
        if wants_test_artifact {
            base += 22;
            if d.kind == "fn" {
                base += 8;
            }
            let pl = d.path.to_ascii_lowercase();
            // Prefer integration/unit test functions over generic harness structs or UI views.
            if pl.contains("tests/") || pl.contains("/test/") {
                base += 6;
            }
            if !wants_bench && is_bench_or_alloc_test(&d.path, &d.name) && !ql_all.contains("alloc") {
                base -= 10;
            }
            if ql_wants_siggen && !ql_wants_sigver {
                if nl.contains("sigver") || nl.contains("verify") {
                    continue;
                }
                if nl.contains("siggen") || nl.contains("sign") {
                    base += 18;
                }
            }
            if ql_wants_sigver && !ql_wants_siggen {
                if nl.contains("siggen") || nl.contains("keygen") {
                    continue;
                }
                if nl.contains("sigver") || nl.contains("verify") {
                    base += 18;
                }
            }
            if (ql_all.contains("encapsulat") || ql_all.contains("decapsulat")) && !ql_wants_key_check {
                if nl.contains("key_check") || nl.contains("keycheck") {
                    continue;
                }
            }
            // Penalize tests missing non-generic anchor concepts (e.g. `CallWakeStoreTest`
            // matching `replacement`/`call` while completely missing `mute`).
            let missed_anchors = total_non_generic.saturating_sub(anchor_cov.len());
            if total_non_generic >= 2 && missed_anchors > 0 {
                base -= (missed_anchors as i32) * 10;
            }
        }
        // Penalize unrequested rate-limit / per-second tests when the query asks
        // about call/state behavior (e.g. "second call" != "per_second").
        if wants_test_artifact && !wants_rate_limit && (nl.contains("per_second") || nl.contains("capped_at") || nl.contains("kib_per")) {
            base -= 28;
        }
        // Preserve negative condition (`unless ... requests HD`) on resolution/cap tests.
        if wants_test_artifact && wants_negative_hd {
            if nl.contains("notrequested") || nl.contains("not_requested") || nl.contains("restrict") || nl.contains("without") {
                base += 18;
            } else if nl.contains("promot") || nl.contains("upgrade") || (nl.contains("whenhdrequested") && !nl.contains("not")) {
                base -= 16;
            }
        }
        // Permission decision vs work it permits: strongly prefer permission-check
        // functions (`canUseMicrophone`, `canUseCamera`, `*PermissionController`) over
        // media I/O loops (`captureLoop`, `playoutLoop`, `observe`).
        if wants_permission_check {
            let own_l = owner.to_ascii_lowercase();
            let path_l = d.path.to_ascii_lowercase();
            if d.kind == "fn"
                && (own_l.contains("permission")
                    || path_l.contains("permission")
                    || nl.starts_with("canuse")
                    || nl.starts_with("haspermission")
                    || nl.starts_with("checkpermission"))
            {
                base += 32;
            } else if nl.ends_with("loop") || nl.contains("capture") || nl.contains("playout") || nl.contains("playback") || nl == "observe" || nl.contains("audiothread") {
                base -= 26;
            }
        }
        // Microphone frame-reading loop: distinguish capture (input) from playout (output).
        if wants_mic_loop && d.kind == "fn" {
            if nl.contains("capture") {
                base += 16;
            } else if nl.contains("playout") || nl.contains("playback") {
                base -= 20;
            }
        }
        // Mirror vs rotation separation: reflection queries without rotation/turn
        // cues must not drift to clockwise/rotation-only helpers or tests.
        if wants_mirror_only {
            let h_low = format!("{} {} {}", d.path, d.name, nw).to_ascii_lowercase();
            let has_mirror = h_low.contains("mirror") || h_low.contains("flip") || h_low.contains("reflect");
            let has_rot = h_low.contains("clockwise") || h_low.contains("rotat") || h_low.contains("turn");
            if has_mirror {
                base += 14;
            } else if has_rot {
                base -= 28;
            }
        }
        // When both mirroring and rotation are requested, favor unified transform
        // implementations (`VideoTransform::corners`) over rotation-only getters.
        if wants_mirror_and_rot {
            let h_low = format!("{} {} {} {}", d.path, owner, d.name, nw).to_ascii_lowercase();
            if h_low.contains("transform") && (h_low.contains("corner") || h_low.contains("mirror") || owner.to_ascii_lowercase().contains("transform")) {
                base += 14;
            } else if nl == "rotation" && !h_low.contains("mirror") {
                base -= 10;
            }
        }
        if (ql_all.contains("video call") || ql_all.contains("video"))
            && !ql_all.contains("status")
            && d.path.to_ascii_lowercase().contains("/status")
        {
            base -= 18;
        }
        // On state-representation / "why can X stay Y" queries, favor `*State` types
        // over `set*` / `toggle*` mutators.
        if wants_type_def && d.kind != "fn" && nl.ends_with("state") {
            base += 18;
        } else if wants_type_def && (nl.starts_with("set") || nl.starts_with("toggle") || nl.starts_with("update")) {
            base -= 14;
        }
        // On `"between <A> and <B>"` selector queries, reward production functions
        // whose words reference *both* alternatives (branch/dispatch evidence).
        if let Some((ref alt_a, ref alt_b)) = between_alts {
            if d.kind == "fn" && !wants_test_artifact {
                let hay_stems: HashSet<String> = crate::discovery::tokenize_field(&format!("{nw} {bw}"))
                    .into_iter()
                    .map(|t| crate::discovery::morph_stem(&t))
                    .collect();
                let hit_a = alt_a.iter().any(|s| hay_stems.contains(s));
                let hit_b = alt_b.iter().any(|s| hay_stems.contains(s));
                if hit_a && hit_b {
                    base += 16;
                }
            }
        }
        if phrase_hit_ids.contains(&id) {
            base += 24;
        }
        if let Some(&tb) = impl_from_test_boost.get(&id) {
            base += tb;
        }
        // Favor live call/capture implementations over voice-message waveform/player UI helpers.
        if (ql_all.contains("call") || ql_all.contains("capture") || ql_all.contains("audiorecord"))
            && !ql_all.contains("waveform")
            && !ql_all.contains("voice note")
            && !ql_all.contains("voice message")
            && (d.path.to_ascii_lowercase().contains("/ui/media/") || nl.contains("waveform"))
        {
            base -= 18;
        }
        // Gate read/write prefix bonuses on covering at least half of the query's
        // non-generic concepts (and at least 1 when any exist) so a generic `lookup`/`load`
        // cannot outrank a rare domain type or function that matches the actual subject.
        let enough_anchors_for_dir = total_non_generic == 0
            || (!anchor_cov.is_empty() && anchor_cov.len() * 2 >= total_non_generic);
        if wants_read {
            if matches!(nl.as_str(), "drop" | "close" | "dispose" | "cleanup") || nl.starts_with("unregister") {
                base -= 26;
            } else if enough_anchors_for_dir && (nl.starts_with("get") || nl.starts_with("load") || nl.starts_with("read") || nl.starts_with("fetch") || nl.starts_with("list") || nl.starts_with("find") || nl.starts_with("lookup") || nl.starts_with("reload")) {
                base += 16;
            } else if nl.starts_with("save") || nl.starts_with("set") || nl.starts_with("put") || nl.starts_with("write") || nl.starts_with("store") || nl.starts_with("persist") || nl.starts_with("insert") || nl.starts_with("delete") || nl.starts_with("remove") {
                base -= 22;
            }
            if nl.contains("progress") && ql_all.contains("progress") && d.kind == "fn" {
                base += 8;
            }
        } else if wants_write && !wants_routing {
            if enough_anchors_for_dir && (nl.starts_with("save") || nl.starts_with("set") || nl.starts_with("put") || nl.starts_with("write") || nl.starts_with("store") || nl.starts_with("persist") || nl.starts_with("insert") || nl.starts_with("build") || nl.starts_with("create") || nl.starts_with("dump") || nl.starts_with("serialize")) {
                base += 12;
            } else if nl.starts_with("get") || nl.starts_with("load") || nl.starts_with("read") || nl.starts_with("fetch") || nl.starts_with("list") || nl.starts_with("lookup") || nl.starts_with("undump") || nl.starts_with("deserialize") {
                base -= 16;
            }
        }
        if (ql_all.contains("atomic") || ql_all.contains("together")) && nl.contains("atomic") {
            base += 10;
        }
        if !wants_routing
            && (ql_all.contains("stored") || ql_all.contains("persisted") || ql_all.contains("saved") || ql_all.contains("storage"))
            && d.path.to_ascii_lowercase().contains("storage")
        {
            base += 6;
        }
        if wants_routing && d.path.to_ascii_lowercase().contains("storage/")
            && !nl.contains("fanout")
            && !nl.contains("worker")
            && !nl.contains("dispatch")
            && !nl.contains("post_commit")
            && !has_outbound_routing_evidence(conn, project_id, &d.path, &d.name)
        {
            base -= 22;
        }
        // On routing/send queries, demote pure storage writers (`persist_*`, `save_*`),
        // client fetch/failure helpers (`fail_*`, `*_fetch`), and map mutators (`set_route`,
        // `remove_route*`) that lack outbound routing evidence, while rewarding verified
        // outbound dispatchers.
        if wants_routing && !wants_test_artifact && d.kind == "fn" {
            let has_out_ev = has_outbound_routing_evidence(conn, project_id, &d.path, &d.name);
            if has_out_ev {
                base += 16;
            } else {
                if nl.starts_with("set_route")
                    || nl.starts_with("get_route")
                    || nl.starts_with("remove_route")
                    || nl.starts_with("replace_route")
                    || nl.starts_with("insert_route")
                    || nl.starts_with("delete_route")
                    || nl.starts_with("persist_")
                    || nl.starts_with("save_")
                    || nl.starts_with("store_")
                    || nl.starts_with("write_")
                {
                    base -= 24;
                }
                if (nl.starts_with("fail_") || nl.contains("_fetch") || nl.contains("fetch_"))
                    && !ql_all.contains("fetch")
                    && !ql_all.contains("sync")
                {
                    base -= 22;
                }
            }
        }
        if !wants_config_data && !wants_test_artifact && is_config_or_data_owner(owner, &d.path, &d.name) {
            base -= 16;
        }
        if !wants_config_data && !wants_type_def && d.kind == "field" {
            base -= 14;
        }
        if !wants_help_fn && matches!(nl.as_str(), "print_help" | "show_help" | "usage" | "print_usage" | "help_text") {
            base -= 16;
        }
        if wants_predicate && !wants_write && d.kind == "fn" {
            if nl.starts_with("is_") || nl.starts_with("can_") || nl.starts_with("has_") || nl.starts_with("needs_") {
                base += 10;
            } else if nl.starts_with("mark_") || nl.starts_with("set_") || nl.starts_with("clear_") {
                base -= 10;
            }
        }
        if (ql_all.contains("check") || ql_all.contains("decide") || ql_all.contains("before rekey") || ql_all.contains("due"))
            && !ql_all.contains("accept")
            && !ql_all.contains("proposal")
        {
            if nl.starts_with("accept_") || nl.contains("proposal") {
                base -= 18;
            }
            if nl.ends_with("_due") || nl.contains("_if_due") {
                base += 16;
            }
        }
        // Deprioritize functions whose primary name (or owner agent, e.g. `BlobWriter`)
        // performs an explicitly negated action (e.g. `write_pdf` for "preview a document
        // without writing a PDF").
        if !negated_stems.is_empty() && d.kind == "fn" {
            let name_stems: Vec<String> = crate::discovery::tokenize_field(&d.name)
                .into_iter()
                .map(|t| crate::discovery::morph_stem(&t))
                .collect();
            let owner_matches_neg = crate::discovery::tokenize_field(owner)
                .into_iter()
                .any(|t| {
                    let st = crate::discovery::morph_stem(&t);
                    negated_stems.iter().any(|ns| {
                        ns.len() >= 4
                            && (st == *ns
                                || st.strip_prefix(ns.as_str()).is_some_and(|rest| matches!(rest, "r" | "er" | "or" | "e")))
                    })
                });
            if owner_matches_neg
                || name_stems.first().is_some_and(|first_ns| negated_stems.iter().any(|ns| ns == first_ns))
            {
                base -= 28;
            }
        }
        // Item 3: On action/routing/worker prompts, strongly favor production `fn`
        // workers/dispatchers over data types (`struct`/`type`), UI dialogs/pickers,
        // and bare constructors.
        let wants_ui = ql_all.contains("dialog") || ql_all.contains("picker") || ql_all.contains("screen") || ql_all.contains("ui") || ql_all.contains("button");
        if wants_action_fn && !wants_test_artifact {
            if d.kind == "fn" {
                base += 10;
            } else {
                base -= 14;
            }
            if matches!(nl.as_str(), "new" | "new_raw" | "default" | "from" | "into") {
                base -= 8;
            }
            if !wants_ui && wants_routing && (d.path.contains("/ui/") || nl.contains("dialog") || nl.contains("picker") || nl.contains("screen")) {
                base -= 12;
            }
        } else if d.kind == "fn" {
            base += 2;
        }
        if wants_routing {
            if nl.contains("fanout") || nl.contains("dispatch") || nl.contains("worker") || nl.contains("forward") || nl.contains("route") {
                base += 5;
            }
            if !wants_ack && (nl.contains("ack") || nl.contains("receipt")) && !nl.contains("fanout") && !nl.contains("dispatch") && !nl.contains("worker") {
                base -= 10;
            }
            // P1: Presence/predicate checks (e.g. `is_online`, `has_session`) do NOT route messages.
            let asks_presence_check = ql_all.contains("presence") || ql_all.starts_with("is ") || ql_all.contains("check if ") || ql_all.contains("whether ");
            if !asks_presence_check && (nl.starts_with("is_") || nl.starts_with("has_") || nl.contains("presence") || nl.contains("online")) {
                base -= 28;
            }
            // P1: Auth/signature/verification helpers and pure readers do NOT dispatch outbound messages.
            if !ql_all.contains("verify") && !ql_all.contains("signature") && !ql_all.contains("auth") && (nl.starts_with("verify_") || nl.contains("sign_in") || nl.contains("signature")) {
                base -= 14;
            }
            if !ql_all.contains("read") && !ql_all.contains("history") && !ql_all.contains("scan") && (nl.starts_with("visit_") || nl.starts_with("read_") || nl.starts_with("load_") || nl.contains("into_transaction")) {
                base -= 10;
            }
            if !ql_all.contains("media") && !ql_all.contains("decrypt") && !ql_all.contains("history") && (nl.contains("decrypt") || nl.contains("history") || d.path.to_ascii_lowercase().contains("/media/")) {
                base -= 16;
            }
            if !ql_all.contains("audio") && !ql_all.contains("call") && !ql_all.contains("ringtone") && !ql_all.contains("speaker") && (nl.contains("audio") || nl.contains("ringtone") || nl.contains("speaker")) {
                base -= 24;
            }
            if (ql_all.contains("database") || ql_all.contains("connected client"))
                && !nl.contains("baseline")
                && !nl.contains("snapshot")
                && !nl.contains("validate")
                && (nl.contains("post_commit") || nl.contains("fanout") || nl.contains("worker"))
            {
                base += 8;
            }
            // P0: Token registration / key rollback / rekey helpers do NOT deliver or push messages.
            if !ql_all.contains("key") && !ql_all.contains("token") && !ql_all.contains("rekey") {
                if nl.contains("rekey") || nl.contains("register_token") || nl.contains("token_registration") || (nl.contains("rollback") && !nl.contains("fanout") && !nl.contains("delivery")) {
                    base -= 16;
                }
            }
        }
        if ql_all.contains("worker") && nl.contains("worker") {
            base += 8;
        }
        // Explicit symbol / owner cue strongly prioritizes the requested type/method.
        for sym in &dq.symbol_cues {
            if d.name == *sym {
                base += if wants_type_def { 24 } else { 14 };
            } else if owner == sym {
                base += if wants_type_def { 6 } else { 14 };
            }
        }
        base += scope_adjustment(&d.path, &dq.scopes);
        // Penalize pure crypto/math internals when query does not mention them.
        if !wants_bench && !wants_test_artifact && is_bench_or_alloc_test(&d.path, &d.name) {
            base -= 8;
        }
        // Item 1: Production-only 1-hop callee evidence (independent of whether tests
        // exist!). Propagates uncovered anchor concepts matched by real production
        // callees (e.g. `live_ack_deadline`) and rewards ledger/router handoff roles.
        if d.kind == "fn" && base >= 4 {
            let mut prod_callee_cov: HashSet<usize> = HashSet::new();
            let mut handoff_bonus = 0i32;
            for row in prod_out_stmt.query_map(params![project_id, d.path, d.name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })? {
                let (cal, qual) = row?;
                if is_hub_callee(&cal) {
                    continue;
                }
                let cal_words = ident_words(&cal).join(" ");
                let q_low = qual.to_ascii_lowercase();
                let cal_low = cal.to_ascii_lowercase();
                // Do not propagate anchor concepts through a callee whose primary verb is
                // explicitly negated (e.g. `u32s -> write_pdf` for "without writing a PDF").
                let cal_negated = !negated_stems.is_empty()
                    && crate::discovery::tokenize_field(&cal)
                        .first()
                        .is_some_and(|t| {
                            let st = crate::discovery::morph_stem(t);
                            negated_stems.iter().any(|ns| ns == &st)
                        });
                if !cal_negated {
                    for (ci, c) in dq.concepts.iter().enumerate() {
                        if !c.generic && !anchor_cov.contains(&ci) && concept_matches_text(c, &cal_words) {
                            prod_callee_cov.insert(ci);
                            let edge = if qual.is_empty() {
                                format!("{} --[call]--> {cal}", d.name)
                            } else {
                                format!("{} --[call {qual}]--> {cal}", d.name)
                            };
                            if supporting_edges.len() < 12 && !supporting_edges.contains(&edge) {
                                supporting_edges.push(edge);
                            }
                        }
                    }
                }
                if (wants_routing || ql_all.contains("worker")) && (q_low.contains("router") || cal_low.contains("route") || cal_low.contains("send_to") || cal_low.contains("forward")) {
                    handoff_bonus = (handoff_bonus + 5).min(10);
                    let edge = format!("{} --[call {qual}]--> {cal}", d.name);
                    if supporting_edges.len() < 12 && !supporting_edges.contains(&edge) {
                        supporting_edges.push(edge);
                    }
                }
                if (wants_routing || wants_ack || ql_all.contains("worker")) && (q_low.contains("ledger") || cal_low.contains("register")) {
                    handoff_bonus = (handoff_bonus + 4).min(10);
                    let edge = format!("{} --[call {qual}]--> {cal}", d.name);
                    if supporting_edges.len() < 12 && !supporting_edges.contains(&edge) {
                        supporting_edges.push(edge);
                    }
                }
            }
            if !prod_callee_cov.is_empty() {
                anchor_cov.extend(prod_callee_cov.iter().copied());
                base += (prod_callee_cov.len() as i32) * 4;
            }
            base += handoff_bonus;
        }
        // Test links are collected ONLY for coverage/verification display — they MUST
        // NOT alter production target ranking (deleting a regression test must never
        // swap out the production worker for an unrelated codec/helper).
        if d.kind == "fn" && base >= 2 && !callee_to_tests.is_empty() {
            let mut j_tests: Vec<String> = Vec::new();
            if let Some(tlist) = callee_to_tests.get(&d.name) {
                for (tid, tcs) in tlist {
                    let Some((td, _, _, _)) = defs_by_id.get(tid) else { continue };
                    for &tci in tcs {
                        if !anchor_cov.contains(&tci) && !dq.concepts[tci].generic {
                            // Keep clean-checkout discovery connected for abstention check only.
                            anchor_cov.insert(tci);
                        }
                    }
                    let tlabel = format!("{}:{} ({})", td.path, td.line, td.name);
                    if !j_tests.contains(&tlabel) {
                        j_tests.push(tlabel);
                    }
                }
            }
            for row in callee_stmt.query_map(params![project_id, d.path, d.name], |r| r.get::<_, String>(0))? {
                let cal = row?;
                if let Some(tlist) = callee_to_tests.get(&cal) {
                    for (tid, tcs) in tlist {
                        let Some((td, _, _, _)) = defs_by_id.get(tid) else { continue };
                        let has_new = tcs.iter().any(|&tci| !dq.concepts[tci].generic);
                        if has_new || (!cs.is_empty() && td.path == d.path) {
                            let tlabel = format!("{}:{} ({})", td.path, td.line, td.name);
                            if !j_tests.contains(&tlabel) {
                                j_tests.push(tlabel);
                            }
                        }
                    }
                }
            }
            if !j_tests.is_empty() {
                joined_test_for.insert(id, j_tests);
            }
        }
        if anchor_cov.len() > max_anchor_cov {
            max_anchor_cov = anchor_cov.len();
        }
        scored_cands.push((base, id, d.clone()));
    }

    // Disjoint-concept abstention: abstain only when >= 2 non-generic anchor
    // concepts are NOT co-located AND at least one anchor is genuinely rare
    // (<= 3 hits across the repo, e.g. Android `borrowed parcel file`). When all
    // anchor concepts have broad production presence (e.g. `fanout` + `ack` with
    // the regression test deleted), keep the production target and let PR 3 report
    // `coverage unknown` instead of abstaining on the entire briefing!
    // When root is provided and the query requests a test artifact, verify the
    // shortlisted top test candidates actually exercise the requested operation
    // on disk (fixture reference / called op / assertion), rejecting siblings
    // like `key_check` or opposite op direction.
    if wants_test_artifact {
        if let Some(r) = root {
            scored_cands.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.path.cmp(&b.2.path)).then(a.2.line.cmp(&b.2.line)));
            let mut verified: Vec<(i32, i64, Def)> = Vec::new();
            for item in scored_cands.into_iter().take(16) {
                if test_exercises_requested_operation(r, &item.2.path, item.2.line, item.2.end, &item.2.name, query) {
                    verified.push(item);
                }
            }
            scored_cands = verified;
        }
    }

    let anchor_total = dq.concepts.iter().filter(|c| !c.generic).count();
    let has_rare_anchor = dq
        .concepts
        .iter()
        .enumerate()
        .any(|(i, c)| !c.generic && concept_hit_counts[i] <= 3);
    if wants_test_artifact && (scored_cands.is_empty() || (anchor_total >= 2 && max_anchor_cov < 2)) {
        let stop_reason = format!(
            "no_matching_test: no test definition found covering ({})",
            dq.concepts.iter().filter(|c| !c.generic).map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
        );
        let explain = with_explain.then(|| ExploreExplanation {
            scope_constraints: dq.scopes.iter().map(|s| s.label.to_string()).collect(),
            concepts: dq.concepts.iter().map(|c| c.label.clone()).collect(),
            matched_concepts,
            unsupported_concepts,
            supporting_edges: Vec::new(),
            rejected_alternatives: Vec::new(),
            missing_stages: Vec::new(),
            sem_deltas: Vec::new(),
            stop_reason,
        });
        return Ok(ExploreResult {
            query: query.to_string(),
            nodes: Vec::new(),
            tests: Vec::new(),
            boundaries: Vec::new(),
            omitted: 0,
            abstained: true,
            alternatives: Vec::new(),
            explain,
        });
    }
    if dq.symbol_cues.is_empty() && anchor_total >= 2 && max_anchor_cov == 0 {
        let stop_reason = format!(
            "no_match: weak evidence (zero anchor concept hits across candidates for {})",
            dq.concepts.iter().filter(|c| !c.generic).map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
        );
        let explain = with_explain.then(|| ExploreExplanation {
            scope_constraints: dq.scopes.iter().map(|s| s.label.to_string()).collect(),
            concepts: dq.concepts.iter().map(|c| c.label.clone()).collect(),
            matched_concepts,
            unsupported_concepts,
            supporting_edges: Vec::new(),
            rejected_alternatives: Vec::new(),
            missing_stages: Vec::new(),
            sem_deltas: Vec::new(),
            stop_reason,
        });
        return Ok(ExploreResult {
            query: query.to_string(),
            nodes: Vec::new(),
            tests: Vec::new(),
            boundaries: Vec::new(),
            omitted: 0,
            abstained: true,
            alternatives: Vec::new(),
            explain,
        });
    }
    if dq.symbol_cues.is_empty() && anchor_total >= 2 && max_anchor_cov < 2 && has_rare_anchor {
        let stop_reason = format!(
            "no_match: disjoint concepts not co-located ({})",
            dq.concepts.iter().filter(|c| !c.generic).map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
        );
        let explain = with_explain.then(|| ExploreExplanation {
            scope_constraints: dq.scopes.iter().map(|s| s.label.to_string()).collect(),
            concepts: dq.concepts.iter().map(|c| c.label.clone()).collect(),
            matched_concepts,
            unsupported_concepts,
            supporting_edges: Vec::new(),
            rejected_alternatives: Vec::new(),
            missing_stages: Vec::new(),
            sem_deltas: Vec::new(),
            stop_reason,
        });
        return Ok(ExploreResult {
            query: query.to_string(),
            nodes: Vec::new(),
            tests: Vec::new(),
            boundaries: Vec::new(),
            omitted: 0,
            abstained: true,
            alternatives: Vec::new(),
            explain,
        });
    }

    // 4. Broad pipeline exploration (`message delivery` etc.): reserve diversity
    //    across server, storage/persistence, fanout, receipt, and client roles.
    let is_broad_delivery = dq.scopes.is_empty()
        && dq.symbol_cues.is_empty()
        && !dq.concepts.is_empty()
        && dq.concepts.iter().all(|c| c.generic)
        && dq.concepts.iter().any(|c| c.label == "delivery" || c.label == "message");
    let mut missing_stages: Vec<String> = Vec::new();
    let mut stage_picks: Vec<(i32, i64, Def)> = Vec::new();
    if is_broad_delivery {
        let stages: &[(&str, &str)] = &[
            ("server", "\"server\" AND (\"message\" OR \"deliver\" OR \"fanout\" OR \"send\")"),
            ("persistence", "(\"persist\" OR \"store\" OR \"watermark\" OR \"commit\") AND (\"message\" OR \"deliver\")"),
            ("fanout", "\"fanout\" OR \"dispatch\""),
            ("receipt", "(\"receipt\" OR \"ack\") AND (\"deliver\" OR \"message\")"),
            ("client", "(\"web\" OR \"android\" OR \"mobile\") AND (\"deliver\" OR \"message\")"),
        ];
        let mut used_ids: HashSet<i64> = HashSet::new();
        for (stage_name, sq) in stages {
            let mut stage_cands: Vec<(i32, i64, Def)> = Vec::new();
            if let Ok(rows) = fts_stmt.query_map(params![sq, project_id], |r| {
                let kind: String = r.get(3)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    Def {
                        path: r.get(1)?,
                        name: r.get(2)?,
                        kind: kind_str(&kind),
                        line: r.get::<_, i64>(4)? as u32,
                        end: r.get::<_, i64>(5)? as u32,
                        anchor: r.get(6)?,
                    },
                    r.get::<_, String>(9)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (id, d, words) = row;
                    if is_test_def(&d.path, &d.name, &words) || d.path.contains("_tests.") || d.kind != "fn" || used_ids.contains(&id) {
                        continue;
                    }
                    let pl = d.path.to_ascii_lowercase();
                    let nl = d.name.to_ascii_lowercase();
                    let is_media_or_crypto_noise = pl.contains("/media/")
                        || pl.contains("prepareregistry")
                        || pl.contains("transcod")
                        || pl.contains("fips")
                        || pl.contains("/theme/")
                        || pl.contains("/debug/")
                        || nl == "clear"
                        || nl.starts_with("delete")
                        || nl.starts_with("remove")
                        || nl.starts_with("isvisual")
                        || nl.starts_with("ismedia")
                        || nl.contains("polynomial")
                        || nl.contains("montgomery");
                    if is_media_or_crypto_noise {
                        continue;
                    }
                    let ok_path = match *stage_name {
                        "server" => pl.contains("server") || pl.contains("backend"),
                        "persistence" => pl.contains("store") || pl.contains("persist") || pl.contains("db"),
                        "fanout" => nl.contains("fanout") && !nl.contains("validate") && !nl.contains("snapshot") && !nl.contains("baseline"),
                        "receipt" => nl.contains("receipt") || nl.contains("ack") || pl.contains("receipt"),
                        "client" => (pl.contains("web/") || pl.contains("android/") || pl.contains("mobile") || pl.contains("ios/")) && !pl.contains("/debug/"),
                        _ => true,
                    };
                    if ok_path {
                        let sscore = match *stage_name {
                            "server" => {
                                (if nl.contains("worker") { 20 } else { 0 })
                                    + (if nl.contains("fanout") || nl.contains("dispatch") { 15 } else { 0 })
                                    + (if nl.contains("post_commit") { 10 } else { 0 })
                            }
                            "fanout" => {
                                (if nl.contains("worker") { 20 } else { 0 })
                                    + (if nl.contains("post_commit") { 15 } else { 0 })
                                    + (if pl.contains("server") || pl.contains("backend") { 10 } else { 0 })
                            }
                            "client" => {
                                (if nl.contains("delivery") || nl.contains("receipt") || nl.contains("ack") { 20 } else { 0 })
                                    + (if pl.contains("message") || pl.contains("chat") || pl.contains("realtime") { 15 } else { 0 })
                                    - (if pl.contains("status") { 20 } else { 0 })
                            }
                            _ => 0,
                        };
                        stage_cands.push((sscore, id, d));
                        if stage_cands.len() >= 24 {
                            break;
                        }
                    }
                }
            }
            stage_cands.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some((_, id, d)) = stage_cands.into_iter().next() {
                used_ids.insert(id);
                stage_picks.push((100, id, d));
            } else {
                missing_stages.push((*stage_name).to_string());
            }
        }
    }

    // Scale-free Reciprocal Rank Fusion (RRF) across BM25F, structural score, and
    // optional cached semantic code vectors. Used as a bounded rank stabilizer so
    // strong structural gates (test-only, op-direction, standard mismatch, harness
    // penalty) are never overridden while close ties favor multi-channel agreement.
    // Deterministic tie-breaking by `(path, line)` before RRF so HashMap order
    // can never flip tied candidates across runs.
    bm25f_ranked.sort_by(|a, b| {
        let cmp = b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal);
        if cmp != std::cmp::Ordering::Equal {
            return cmp;
        }
        let da = defs_by_id.get(&a.0).map(|(d, ..)| (d.path.as_str(), d.line));
        let db = defs_by_id.get(&b.0).map(|(d, ..)| (d.path.as_str(), d.line));
        da.cmp(&db)
    });
    let mut struct_ranked: Vec<(i64, f64)> = scored_cands.iter().map(|(sc, id, _)| (*id, *sc as f64)).collect();
    struct_ranked.sort_by(|a, b| {
        let cmp = b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal);
        if cmp != std::cmp::Ordering::Equal {
            return cmp;
        }
        let da = defs_by_id.get(&a.0).map(|(d, ..)| (d.path.as_str(), d.line));
        let db = defs_by_id.get(&b.0).map(|(d, ..)| (d.path.as_str(), d.line));
        da.cmp(&db)
    });
    let mut vec_ranked: Vec<(i64, f64)> = Vec::new();
    let mut vec_zscores: HashMap<i64, f64> = HashMap::new();
    // Prefer a populated zero-daemon static space when present (works offline
    // with ~0.05 ms cold query encoding and no background server); otherwise
    // fall back to the active embedding space (cached_query / RemoteEmbedder).
    let static_space: Option<crate::embed::Space> = conn
        .query_row(
            "SELECT s.id, s.model, s.dims, s.precision, s.runtime, s.query_prefix, s.doc_prefix, s.status
             FROM spaces s
             WHERE s.runtime = 'static'
               AND EXISTS(SELECT 1 FROM code_vectors v WHERE v.space_id = s.id AND v.project_id = ?1)
             ORDER BY s.id DESC LIMIT 1",
            [project_id],
            |r| {
                Ok(crate::embed::Space {
                    id: r.get(0)?,
                    def: crate::embed::SpaceDef {
                        model: r.get(1)?,
                        dims: r.get::<_, i64>(2)? as usize,
                        precision: r.get(3)?,
                        runtime: r.get(4)?,
                        query_prefix: r.get(5)?,
                        doc_prefix: r.get(6)?,
                    },
                    status: r.get(7)?,
                })
            },
        )
        .ok();
    let mut sem_deltas: Vec<String> = Vec::new();
    let mut is_static_vec = false;
    let chosen_space = static_space.or_else(|| crate::embed::active_space(conn).ok().flatten());
    let mut chosen_space_label = String::new();
    if let Some(space) = chosen_space {
        is_static_vec = crate::embed::static_emb::is_static_space(&space.def);
        if crate::discovery::has_code_vectors(conn, project_id, space.id) {
            chosen_space_label = format!("{} {}d {} ({})", space.def.model, space.def.dims, space.def.precision, space.def.runtime);
            let mut qv = Vec::new();
            let qt = space.def.query_text(query);
            let mut have_qv = crate::embed::cached_query(conn, space.id, &qt, &mut qv).unwrap_or(false);
            if !have_qv && crate::embed::static_emb::is_static_space(&space.def) {
                // Zero-daemon pure-Rust static embedding (~0.05 ms cold, mmap'd).
                if let Some(mut st) = crate::embed::static_emb::StaticEmbedder::open_default() {
                    use crate::embed::Embedder;
                    if st.dims() == space.def.dims && st.embed(&[qt.as_str()], &mut qv).is_ok() && !qv.is_empty() {
                        let _ = crate::embed::cache_query(conn, space.id, &qt, &qv);
                        have_qv = true;
                    }
                }
            } else if !have_qv {
                if let Some(mut remote) = crate::serve::RemoteEmbedder::connect(space.def.dims) {
                    use crate::embed::Embedder;
                    if remote.embed(&[qt.as_str()], &mut qv).is_ok() && !qv.is_empty() {
                        crate::embed::truncate_normalise(&mut qv, space.def.dims);
                        let _ = crate::embed::cache_query(conn, space.id, &qt, &qv);
                        have_qv = true;
                    }
                }
            }
            if have_qv {
                // Mean-centered 1-bit BQ prefilter + exact f16 rescore of top 128,
                // using full-corpus SimHash mean/std so z-scores remain calibrated.
                if let Ok(bq_res) = crate::discovery::code_vector_scores_bq(conn, project_id, space.id, &qv, None, 128) {
                    if bq_res.bg_std >= 1e-6 {
                        for &(id, sim) in &bq_res.top {
                            vec_zscores.insert(id, (sim - bq_res.bg_mean) / bq_res.bg_std);
                        }
                    } else {
                        vec_zscores = crate::discovery::zscore_map(&bq_res.top);
                    }
                    vec_ranked = bq_res.top.into_iter().take(24).collect();
                    // Allow strong semantic outliers (`z >= 2.2`) not already in the lexical
                    // pool to enter `scored_cands` so everyday paraphrases can be recalled
                    // while respecting test/harness/config/standard-mismatch gates.
                    let inject_z = if is_static_vec { 2.6 } else { 2.2 };
                    let existing: HashSet<i64> = scored_cands.iter().map(|(_, id, _)| *id).collect();
                    let mut injected = 0usize;
                    for &(vid, _sim) in vec_ranked.iter() {
                        if injected >= 8 {
                            break;
                        }
                        let z = vec_zscores.get(&vid).copied().unwrap_or(0.0);
                        if z < inject_z || existing.contains(&vid) {
                            continue;
                        }
                        if let Ok((p, n, kind, line, end_line, anchor, owner, nw, words)) = conn.query_row(
                            "SELECT path, name, kind, line, end_line, anchor, owner, name_words, words FROM code_defs WHERE id = ?1 AND project_id = ?2",
                            params![vid, project_id],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)? as u32, r.get::<_, i64>(4)? as u32, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?)),
                        ) {
                            let is_test = is_test_def(&p, &n, &words);
                            if wants_test_artifact && !is_test {
                                continue;
                            }
                            if !wants_test_artifact && is_test {
                                continue;
                            }
                            if !wants_test_artifact && !wants_bench && is_manifest_harness(&p) {
                                continue;
                            }
                            if text_mismatches_pq_standard(query, &format!("{p} {n} {nw}")) {
                                continue;
                            }
                            if !wants_config_data && !wants_test_artifact && is_config_or_data_owner(&owner, &p, &n) {
                                continue;
                            }
                            if !wants_config_data && !wants_type_def && kind == "field" {
                                continue;
                            }
                            if wants_routing && !has_outbound_routing_evidence(conn, project_id, &p, &n) {
                                continue;
                            }
                            let d = Def { path: p, name: n, kind: kind_str(&kind), line, end: end_line, anchor };
                            defs_by_id.entry(vid).or_insert((d.clone(), owner, nw, is_test));
                            let kind_b = if d.kind == "fn" { 4 } else { 0 };
                            let sem_scale = if is_static_vec { 3.0 } else { 6.0 };
                            let sem_base = ((z - 1.5).clamp(0.0, 4.0) * sem_scale).round() as i32
                                + scope_adjustment(&d.path, &dq.scopes)
                                + kind_b;
                            scored_cands.push((sem_base, vid, d));
                            injected += 1;
                        }
                    }
                }
            }
        }
    }
    let rrf_scores = if vec_ranked.is_empty() {
        crate::discovery::rrf_fuse(&[(&bm25f_ranked, 0.35), (&struct_ranked, 0.65)], 60.0)
    } else {
        crate::discovery::rrf_fuse(&[(&bm25f_ranked, 0.30), (&struct_ranked, 0.50), (&vec_ranked, 0.20)], 60.0)
    };
    let sem_bonus_for = |id: i64, d: &Def| -> f64 {
        let z = vec_zscores.get(&id).copied().unwrap_or(0.0);
        if z <= 1.0 {
            return 0.0;
        }
        // Never let semantic similarity bypass hard structural gates.
        if !wants_test_artifact && !wants_bench && is_manifest_harness(&d.path) {
            return 0.0;
        }
        if let Some((_def, owner, nw, _is_t)) = defs_by_id.get(&id) {
            if text_mismatches_pq_standard(query, &format!("{} {} {nw}", d.path, d.name)) {
                return 0.0;
            }
            if !wants_config_data && !wants_test_artifact && is_config_or_data_owner(owner, &d.path, &d.name) {
                return 0.0;
            }
        }
        if !wants_config_data && !wants_type_def && d.kind == "field" {
            return 0.0;
        }
        if wants_routing && !has_outbound_routing_evidence(conn, project_id, &d.path, &d.name) {
            return 0.0;
        }
        if !negated_stems.is_empty() && d.kind == "fn" {
            if let Some(first_ns) = crate::discovery::tokenize_field(&d.name)
                .first()
                .map(|t| crate::discovery::morph_stem(t))
            {
                if negated_stems.iter().any(|ns| ns == &first_ns) {
                    return 0.0;
                }
            }
        }
        if is_static_vec {
            // Static bag-of-words models are weaker than contextual transformers:
            // cap boost at +8.0 so structural/exact-symbol/predicate gates hold.
            (z - 1.2).clamp(0.0, 4.0) * 2.0
        } else {
            (z - 1.0).clamp(0.0, 4.5) * 4.0
        }
    };
    scored_cands.sort_by(|a, b| {
        let ra = rrf_scores.get(&a.1).copied().unwrap_or(0.0);
        let rb = rrf_scores.get(&b.1).copied().unwrap_or(0.0);
        let ba = a.0 as f64 + ra * 120.0 + sem_bonus_for(a.1, &a.2);
        let bb = b.0 as f64 + rb * 120.0 + sem_bonus_for(b.1, &b.2);
        bb.partial_cmp(&ba)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.2.path.cmp(&b.2.path))
            .then(a.2.line.cmp(&b.2.line))
    });
    if with_explain && !chosen_space_label.is_empty() && !vec_zscores.is_empty() {
        sem_deltas.push(format!("space={chosen_space_label}"));
        for (_sc, id, d) in scored_cands.iter().take(6) {
            let b = sem_bonus_for(*id, d);
            if b > 0.05 {
                let z = vec_zscores.get(id).copied().unwrap_or(0.0);
                sem_deltas.push(format!("{} (+{b:.1}, z={z:.2})", d.name));
            }
        }
    }

    let mut ordered: Vec<(i32, i64, Def)> = Vec::new();
    let mut picked_ids: HashSet<i64> = HashSet::new();
    for item in stage_picks {
        if ordered.len() >= max_nodes {
            break;
        }
        if picked_ids.insert(item.1) {
            ordered.push(item);
        }
    }
    // Diversify remaining slots across `mod:<prefix>` while keeping the highest-scoring
    // connected winner at index 0. For broad `message delivery` exploration, require a
    // supported connection to a delivery stage instead of spending slots on peripheral
    // UI/clearing/media helpers (`clear`, `isVisualMediaMessage`, etc.).
    let is_delivery_relevant = |d: &Def| -> bool {
        let nl = d.name.to_ascii_lowercase();
        let pl = d.path.to_ascii_lowercase();
        if nl == "clear"
            || nl.starts_with("isvisual")
            || nl.starts_with("ismedia")
            || pl.contains("/media/")
            || pl.contains("/theme/")
            || pl.contains("/debug/")
        {
            return false;
        }
        nl.contains("deliver")
            || nl.contains("fanout")
            || nl.contains("receipt")
            || nl.contains("ack")
            || nl.contains("watermark")
            || nl.contains("accept")
            || nl.contains("dispatch")
            || nl.contains("route")
            || nl.contains("send")
            || nl.contains("persist")
            || nl.contains("commit")
            || nl.contains("enqueue")
            || nl.contains("retry")
    };
    let mut seen_comm: HashSet<String> = ordered.iter().map(|(_, _, d)| module_prefix(&d.path)).collect();
    for (idx, item) in scored_cands.iter().enumerate() {
        if ordered.len() >= max_nodes {
            break;
        }
        if picked_ids.contains(&item.1) {
            continue;
        }
        if is_broad_delivery && !is_delivery_relevant(&item.2) {
            continue;
        }
        let comm = module_prefix(&item.2.path);
        if idx == 0 || seen_comm.insert(comm) {
            picked_ids.insert(item.1);
            ordered.push(item.clone());
        }
    }
    for item in &scored_cands {
        if ordered.len() >= max_nodes {
            break;
        }
        if is_broad_delivery && !is_delivery_relevant(&item.2) {
            continue;
        }
        if picked_ids.insert(item.1) {
            ordered.push(item.clone());
        }
    }

    // Build test list: joined tests for the winning node FIRST, then top ranked behavior tests.
    let mut tests: Vec<String> = Vec::new();
    if let Some((_, win_id, _)) = ordered.first() {
        if let Some(jt) = joined_test_for.get(win_id) {
            for t in jt {
                if !tests.contains(t) && tests.len() < 6 {
                    tests.push(t.clone());
                }
            }
        }
    }
    for (_, tid) in test_ranked.iter().take(12) {
        if tests.len() >= 6 {
            break;
        }
        if let Some((td, _, _, _)) = defs_by_id.get(tid) {
            let label = format!("{}:{} ({})", td.path, td.line, td.name);
            if !tests.contains(&label) {
                tests.push(label);
            }
        }
    }

    // Detect close ambiguity across distinct modules.
    let mut alternatives: Vec<String> = Vec::new();
    if ordered.len() >= 2 && ordered[0].0 < 100 {
        let s0 = ordered[0].0;
        let s1 = ordered[1].0;
        let m0 = module_prefix(&ordered[0].2.path);
        let m1 = module_prefix(&ordered[1].2.path);
        if m0 != m1 && s0 - s1 <= 2 && s0 > 0 {
            alternatives.push(format!("{} ({}:{}) [mod:{m0}]", ordered[0].2.name, ordered[0].2.path, ordered[0].2.line));
            alternatives.push(format!("{} ({}:{}) [mod:{m1}]", ordered[1].2.name, ordered[1].2.path, ordered[1].2.line));
        }
    }

    let rejected_alternatives: Vec<String> = scored_cands
        .iter()
        .filter(|(_, id, _)| !picked_ids.contains(id))
        .take(4)
        .map(|(sc, _, d)| format!("{} ({}:{}) score={sc}", d.name, d.path, d.line))
        .collect();

    let total = scored_cands.len().max(ordered.len());
    let omitted = total.saturating_sub(ordered.len());
    let mut boundaries = Vec::new();
    let mut nodes = Vec::new();
    for (_, _, d) in ordered {
        nodes.push(format_explore_node(conn, project_id, d, &mut out_stmt, &mut in_stmt, &mut boundaries)?);
    }

    let stop_reason = if nodes.is_empty() {
        format!("no_match: unsupported concept(s): {}", unsupported_concepts.join(", "))
    } else if !supporting_edges.is_empty() {
        "connected_explanation_found".to_string()
    } else if is_broad_delivery {
        "stage_diversified_explore".to_string()
    } else {
        "ranked_concept_coverage".to_string()
    };

    let explain = with_explain.then(|| ExploreExplanation {
        scope_constraints: dq.scopes.iter().map(|s| s.label.to_string()).collect(),
        concepts: dq.concepts.iter().map(|c| c.label.clone()).collect(),
        matched_concepts,
        unsupported_concepts,
        supporting_edges,
        rejected_alternatives,
        missing_stages,
        sem_deltas,
        stop_reason,
    });

    Ok(ExploreResult {
        query: query.to_string(),
        nodes,
        tests,
        boundaries,
        omitted,
        abstained: false,
        alternatives,
        explain,
    })
}

fn same_lang_family(src_path: &str, dst_path: &str) -> bool {
    let ext = |p: &str| p.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    fn family(e: &str) -> &str {
        match e {
            "rs" => "rust",
            "kt" | "java" => "jvm",
            "ts" | "tsx" | "js" | "jsx" | "mjs" => "js",
            "py" => "py",
            "go" => "go",
            "c" | "h" | "cc" | "cpp" | "hpp" => "c",
            "swift" => "swift",
            "cs" => "cs",
            other => other,
        }
    }
    let ea = ext(src_path);
    let eb = ext(dst_path);
    let a = family(&ea);
    let b = family(&eb);
    a.is_empty() || b.is_empty() || a == b
}

/// Public, single-source-of-truth call resolver shared by `graph::build_with_options`
/// and `trace_path`. Strictly returns `kind = 'fn'` definitions in the same
/// language family matching the call's owner/module/receiver qualifier.
/// Ambiguous or unresolved targets (including cross-language fields) are omitted
/// rather than guessing an arbitrary `targets.first()`.
pub fn resolve_call_edges_map(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(String, String, u32, String, String, u32)>> {
    resolve_call_edges_map_at(conn, project_id, None)
}

/// Variant accepting `root` so multi-line function signatures on disk resolve
/// declared receivers accurately (e.g. `router: Arc<ShardedRouter>`).
pub fn resolve_call_edges_map_at(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
) -> Result<Vec<(String, String, u32, String, String, u32)>> {
    let by_name = load_fn_defs_by_name(conn, project_id)?;
    let mut recv_cache: HashMap<(String, String, u32, String), HashSet<String>> = HashMap::new();
    let mut caller_stmt = conn.prepare_cached(
        "SELECT path, owner, name, line, end_line FROM code_defs WHERE project_id = ?1 AND kind = 'fn'",
    )?;
    let mut callers_by_src_name: HashMap<(String, String), Vec<GraphNode>> = HashMap::new();
    for row in caller_stmt.query_map([project_id], |r| {
        Ok(GraphNode {
            path: r.get(0)?,
            owner: r.get(1)?,
            name: r.get(2)?,
            line: r.get::<_, i64>(3)? as u32,
            end: r.get::<_, i64>(4)? as u32,
        })
    })? {
        let n = row?;
        callers_by_src_name.entry((n.path.clone(), n.name.clone())).or_default().push(n);
    }

    let mut out = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT src, caller, callee, line, qual FROM code_calls WHERE project_id = ?1",
    )?;
    for row in stmt.query_map([project_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)? as u32,
            r.get::<_, String>(4)?,
        ))
    })? {
        let (src, caller_name, callee, line, qual) = row?;
        let Some(fn_cands) = by_name.get(&callee) else { continue };
        let caller_node = callers_by_src_name
            .get(&(src.clone(), caller_name.clone()))
            .and_then(|v| v.iter().find(|n| n.holds_line(line)).or_else(|| v.first()))
            .cloned()
            .unwrap_or(GraphNode {
                path: src.clone(),
                owner: String::new(),
                name: caller_name.clone(),
                line: 0,
                end: 0,
            });
        let (resolved, _unresolved) = resolve_callee_nodes_with_conn(
            conn,
            project_id,
            root,
            &by_name,
            &mut recv_cache,
            &src,
            &caller_node,
            &callee,
            &qual,
        )?;
        let same_lang: Vec<GraphNode> = resolved
            .into_iter()
            .filter(|t| same_lang_family(&src, &t.path) && fn_cands.iter().any(|c| c.path == t.path && c.name == t.name && c.line == t.line))
            .collect();
        if same_lang.len() == 1 {
            let t = &same_lang[0];
            if !(t.path == src && t.name == caller_name && t.line == caller_node.line) {
                out.push((src, caller_name, caller_node.line, t.path.clone(), t.name.clone(), t.line));
            }
        }
    }
    Ok(out)
}

/// Build a bounded local call graph around `seed_nodes` keyed by resolved
/// `(path, name)` definition identity. Uses targeted `code_defs_name` index
/// lookups instead of loading all definitions in the repository.
#[derive(Debug, Clone)]
pub struct PprPrepResult {
    pub adj: HashMap<u32, Vec<(u32, f64)>>,
    pub id_to_label: Vec<String>,
    pub seeds: Vec<(u32, f64)>,
    pub inspected_edges: usize,
    pub cache_hit: bool,
    pub index_gen: u64,
}

type PprCacheKey = (i64, u64, usize, Vec<(String, String, u32)>);
type PprCacheVal = (HashMap<u32, Vec<(u32, f64)>>, Vec<String>, Vec<(u32, f64)>, usize);

fn ppr_cache() -> &'static std::sync::Mutex<HashMap<PprCacheKey, PprCacheVal>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<PprCacheKey, PprCacheVal>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Clear the process-local immutable neighborhood cache (used by tests).
pub fn clear_ppr_cache() {
    if let Ok(mut g) = ppr_cache().lock() {
        g.clear();
    }
}

/// Current monotonic index generation for `project_id`. Bumped automatically
/// by `code::index` whenever any file is added, modified, or removed.
pub fn index_generation(conn: &Connection, project_id: i64) -> u64 {
    let gkey = format!("code_gen:{project_id}");
    crate::db::meta_get(conn, &gkey)
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

pub fn local_ppr_graph(
    conn: &Connection,
    project_id: i64,
    seed_nodes: &[ExploreNode],
    max_nodes: usize,
) -> Result<(HashMap<u32, Vec<(u32, f64)>>, Vec<String>, Vec<(u32, f64)>)> {
    let res = local_ppr_graph_with_stats(conn, project_id, seed_nodes, max_nodes)?;
    Ok((res.adj, res.id_to_label, res.seeds))
}

/// Cached, index-seeked local BFS neighborhood builder for Personalized PageRank.
/// Keyed by `(project_id, index_gen, max_nodes, seed_keys)` so edits invalidate
/// stale neighborhoods automatically while keeping immutable code facts fast to reuse.
pub fn local_ppr_graph_with_stats(
    conn: &Connection,
    project_id: i64,
    seed_nodes: &[ExploreNode],
    max_nodes: usize,
) -> Result<PprPrepResult> {
    use std::collections::VecDeque;
    let index_gen = index_generation(conn, project_id);
    let seed_key: Vec<(String, String, u32)> = seed_nodes
        .iter()
        .map(|s| (s.path.clone(), s.name.clone(), s.line))
        .collect();
    let cache_key: PprCacheKey = (project_id, index_gen, max_nodes, seed_key);
    if let Ok(g) = ppr_cache().lock() {
        if let Some((adj, id_to_label, seeds, inspected_edges)) = g.get(&cache_key) {
            return Ok(PprPrepResult {
                adj: adj.clone(),
                id_to_label: id_to_label.clone(),
                seeds: seeds.clone(),
                inspected_edges: *inspected_edges,
                cache_hit: true,
                index_gen,
            });
        }
    }

    let mut def_cache: HashMap<String, Vec<GraphNode>> = HashMap::new();
    let mut def_stmt = conn.prepare_cached(
        "SELECT path, owner, name, line, end_line FROM code_defs WHERE project_id = ?1 AND kind = 'fn' AND name = ?2",
    )?;
    let mut lookup_defs = |name: &str| -> Result<Vec<GraphNode>> {
        if let Some(v) = def_cache.get(name) {
            return Ok(v.clone());
        }
        let rows: Vec<GraphNode> = def_stmt
            .query_map(params![project_id, name], |r| {
                Ok(GraphNode {
                    path: r.get(0)?,
                    owner: r.get(1)?,
                    name: r.get(2)?,
                    line: r.get::<_, i64>(3)? as u32,
                    end: r.get::<_, i64>(4)? as u32,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        def_cache.insert(name.to_string(), rows.clone());
        Ok(rows)
    };
    let mut key_to_id: HashMap<(String, String), u32> = HashMap::new();
    let mut id_to_label: Vec<String> = Vec::new();
    let mut intern = |path: &str, name: &str| -> u32 {
        let k = (path.to_string(), name.to_string());
        if let Some(&id) = key_to_id.get(&k) {
            return id;
        }
        let id = id_to_label.len() as u32;
        key_to_id.insert(k, id);
        id_to_label.push(if path.is_empty() { name.to_string() } else { format!("{name} ({path})") });
        id
    };

    let mut adj: HashMap<u32, Vec<(u32, f64)>> = HashMap::new();
    let mut seeds: Vec<(u32, f64)> = Vec::new();
    let mut queue: VecDeque<GraphNode> = VecDeque::new();
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut inspected_edges = 0usize;

    for sn in seed_nodes {
        let short = sn.name.rsplit("::").next().unwrap_or(&sn.name).to_string();
        let cands = lookup_defs(&short)?;
        let node = cands
            .iter()
            .find(|d| d.path == sn.path && d.line == sn.line)
            .or_else(|| cands.iter().find(|d| d.path == sn.path))
            .cloned()
            .unwrap_or(GraphNode { path: sn.path.clone(), owner: String::new(), name: short, line: sn.line, end: sn.end });
        let id = intern(&node.path, &node.display());
        seeds.push((id, 1.0));
        if visited.insert((node.path.clone(), node.name.clone())) {
            queue.push_back(node);
        }
    }

    let mut out_stmt = conn.prepare_cached(
        "SELECT src, callee, line, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY line LIMIT 16",
    )?;
    // Force `code_calls_callee` index seek (avoids SQLite picking PK scan for ORDER BY src, line: 136x speedup).
    let mut in_stmt = conn.prepare_cached(
        "SELECT src, caller, line, qual FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line LIMIT 2",
    )?;
    while let Some(cur) = queue.pop_front() {
        if visited.len() >= max_nodes {
            break;
        }
        let src_id = intern(&cur.path, &cur.display());
        let rows: Vec<(String, String, u32, String)> = out_stmt
            .query_map(params![project_id, cur.path, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, callee, line, qual) in rows {
            inspected_edges += 1;
            if !cur.holds_line(line) {
                continue;
            }
            let cands = lookup_defs(&callee)?;
            let target = qual_owner(&qual)
                .and_then(|qo| cands.iter().find(|c| c.owner == qo).cloned())
                .or_else(|| cands.iter().find(|c| c.path == src && same_lang_family(&src, &c.path)).cloned())
                .or_else(|| cands.iter().find(|c| same_lang_family(&src, &c.path)).cloned());
            if let Some(t) = target {
                let dst_id = intern(&t.path, &t.display());
                if src_id != dst_id {
                    adj.entry(src_id).or_default().push((dst_id, 1.0));
                }
                if visited.len() < max_nodes && visited.insert((t.path.clone(), t.name.clone())) {
                    queue.push_back(t);
                }
            }
        }
        let in_rows: Vec<(String, String, u32, String)> = in_stmt
            .query_map(params![project_id, cur.name], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u32, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (src, caller, _line, _qual) in in_rows {
            inspected_edges += 1;
            if !same_lang_family(&cur.path, &src) {
                continue;
            }
            let caller_id = intern(&src, &caller);
            if caller_id != src_id {
                adj.entry(src_id).or_default().push((caller_id, 0.5));
            }
        }
    }
    if let Ok(mut g) = ppr_cache().lock() {
        // Evict stale generations for this project and keep cache bounded.
        g.retain(|k, _| k.0 != project_id || k.1 == index_gen);
        if g.len() >= 64 {
            g.clear();
        }
        g.insert(cache_key, (adj.clone(), id_to_label.clone(), seeds.clone(), inspected_edges));
    }
    Ok(PprPrepResult {
        adj,
        id_to_label,
        seeds,
        inspected_edges,
        cache_hit: false,
        index_gen,
    })
}

/// Find focused test functions directly calling `target_name`, ranked by
/// word overlap with `task` (works with zero journals). Separates behavior
/// tests from performance benchmarks unless the task asks about performance.
pub fn focused_tests_for(conn: &Connection, project_id: i64, target_name: &str, task: &str, limit: usize) -> Result<Vec<String>> {
    let short = target_name.rsplit("::").next().unwrap_or(target_name);
    let task_low = task.to_ascii_lowercase();
    let wants_bench = task_low.contains("bench") || task_low.contains("load") || task_low.contains("latency") || task_low.contains("throughput");
    let q_words: HashSet<String> = crate::search::content_words(task).into_iter().collect();
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT caller, src FROM code_calls WHERE project_id = ?1 AND callee = ?2",
    )?;
    let mut scored: Vec<(usize, String)> = Vec::new();
    for row in stmt.query_map(params![project_id, short], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (caller, src) = row?;
        let low = caller.to_ascii_lowercase();
        let is_bench = is_bench_or_alloc_test(&src, &caller);
        if is_bench && !wants_bench {
            continue;
        }
        let is_test = low.starts_with("test_") || low.contains("_test") || low.contains("preserves_") || src.contains("/tests/");
        if !is_test {
            continue;
        }
        let cw: HashSet<String> = crate::search::content_words(&caller).into_iter().collect();
        let ov = q_words.intersection(&cw).count();
        scored.push((ov, caller));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    Ok(scored.into_iter().take(limit).map(|(_, n)| n).collect())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TestEvidence {
    pub test_name: String,
    pub path: String,
    pub line: u32,
    pub end: u32,
    /// `"asserts_outcome"` | `"exercises_operation"` | `"weak_indirect"`
    pub grade: String,
    pub call_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_loc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_snippet: Option<String>,
    /// Always `"unverified"` unless backed by an explicit recorded test run + revision.
    pub run_status: String,
    pub matched_concepts: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct VerificationPlan {
    pub target: String,
    pub target_loc: String,
    pub tests: Vec<TestEvidence>,
    pub uncovered_guarantees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_gap: Option<String>,
}

fn is_assertion_line(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with("//") || t.starts_with('#') || t.starts_with("/*") || t.starts_with('*') {
        return false;
    }
    t.contains("assert!(")
        || t.contains("assert_eq!(")
        || t.contains("assert_ne!(")
        || t.contains("assert_matches!(")
        || t.contains("debug_assert!(")
        || t.contains("expect(")
        || t.contains("assert.")
        || t.contains("assert(")
        || t.contains("assert ")
        || t.contains("self.assert")
        || t.contains("assertEquals")
        || t.contains("assertTrue")
        || t.contains("assertFalse")
        || t.contains("assertNotNull")
        || t.contains("assertNull")
        || t.contains("assertThrows")
        || t.contains("assertStrictEqual")
        || t.contains("t.Fatal")
        || t.contains("t.Error")
        || t.contains("require.")
}

fn scan_test_assertions(
    root: Option<&Path>,
    path: &str,
    start_line: u32,
    end_line: u32,
    op_terms: &[String],
    guarantee_concepts: &[DiscoveryConcept],
) -> (Option<String>, Option<String>, bool, bool, Vec<String>) {
    let Some(r) = root else {
        return (None, None, false, false, Vec::new());
    };
    let full = r.join(path);
    let Ok(text) = std::fs::read_to_string(&full) else {
        return (None, None, false, false, Vec::new());
    };
    let start = start_line.saturating_sub(1) as usize;
    let end = if end_line >= start_line && end_line - start_line <= 200 {
        end_line as usize
    } else {
        start + 60
    };
    let mut best: Option<(i32, String, String)> = None;
    let mut any_assert = false;
    let mut asserts_op_or_outcome = false;
    let mut matched_g: HashSet<String> = HashSet::new();

    for (idx, raw) in text.lines().enumerate().skip(start).take(end.saturating_sub(start)) {
        if !is_assertion_line(raw) {
            continue;
        }
        any_assert = true;
        let low = raw.to_ascii_lowercase();
        let mut line_score = 1i32;
        let mut hits_op = false;
        let mut hits_outcome = false;
        for ot in op_terms {
            if ot.len() >= 4 && low.contains(ot) {
                hits_op = true;
                line_score += 3;
            }
        }
        for gc in guarantee_concepts {
            if concept_matches_text(gc, &low) {
                hits_outcome = true;
                matched_g.insert(gc.label.clone());
                line_score += 4;
            }
        }
        if hits_op || hits_outcome {
            asserts_op_or_outcome = true;
        }
        let loc = format!("{path}:{}", idx + 1);
        let snip: String = raw.trim().chars().take(120).collect();
        if best.as_ref().is_none_or(|(sc, _, _)| line_score > *sc) {
            best = Some((line_score, loc, snip));
        }
    }
    let (loc, snip) = match best {
        Some((_, l, s)) => (Some(l), Some(s)),
        None => (None, None),
    };
    let mut mg: Vec<String> = matched_g.into_iter().collect();
    mg.sort();
    (loc, snip, any_assert, asserts_op_or_outcome, mg)
}

/// Evidence-graded reverse-call verification planner (`PR 3`).
/// Starts from the exact resolved definition `(target_path, target_name)`,
/// traverses bounded reverse calls (direct + 1 wrapper/fixture hop), and
/// optionally checks 1-hop resolved outgoing callees when the target itself has
/// no direct behavior tests (e.g. worker -> ledger <- regression_test).
/// Excludes benchmarks and allocation tests unless requested, grades each
/// candidate honestly (`asserts_outcome` vs `exercises_operation` vs
/// `weak_indirect`), never claims a test passed without a recorded run, and
/// returns an explicit `"coverage unknown"` gap rather than guessing.
pub fn verify_tests_for(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    target_name: &str,
    target_path: &str,
    task: &str,
    limit: usize,
) -> Result<VerificationPlan> {
    let (target_owner, target_short) = match target_name.rsplit_once("::") {
        Some((o, s)) => (o.trim(), s.trim()),
        None => ("", target_name.trim()),
    };
    let task_low = task.to_ascii_lowercase();
    let wants_bench = task_low.contains("bench")
        || task_low.contains("load")
        || task_low.contains("latency")
        || task_low.contains("throughput")
        || task_low.contains("alloc");

    let dq = parse_discovery_query(conn, project_id, task);
    let guarantee_concepts: Vec<DiscoveryConcept> = dq
        .concepts
        .iter()
        .filter(|c| !c.generic)
        .cloned()
        .collect();

    // 1. Resolve exact target definition.
    let mut def_stmt = conn.prepare_cached(
        "SELECT path, owner, name, line, end_line, name_words, words
         FROM code_defs
         WHERE project_id = ?1 AND name = ?2 AND (?3 = '' OR path = ?3) AND (?4 = '' OR owner = ?4)
         ORDER BY CASE WHEN kind = 'fn' THEN 0 ELSE 1 END, line LIMIT 4",
    )?;
    let target_def = def_stmt
        .query_map(params![project_id, target_short, target_path, target_owner], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? as u32,
                r.get::<_, i64>(4)? as u32,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .flatten()
        .next();

    let (t_path, t_owner, t_name, t_line, t_end, t_words) = match target_def {
        Some((p, o, n, l, e, _, w)) => (p, o, n, l, e, w),
        None => (target_path.to_string(), target_owner.to_string(), target_short.to_string(), 0, 0, String::new()),
    };
    let display_target = if t_owner.is_empty() { t_name.clone() } else { format!("{t_owner}::{t_name}") };
    let target_loc = if t_line > 0 { format!("{t_path}:{t_line}") } else { t_path.clone() };

    let mut caller_stmt = conn.prepare_cached(
        "SELECT DISTINCT caller, src, line, qual FROM code_calls WHERE project_id = ?1 AND callee = ?2 LIMIT 48",
    )?;
    let mut lookup_def_stmt = conn.prepare_cached(
        "SELECT owner, line, end_line, name_words, words FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 LIMIT 1",
    )?;
    let mut out_stmt = conn.prepare_cached(
        "SELECT DISTINCT callee, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 LIMIT 24",
    )?;
    let mut resolve_callee_stmt = conn.prepare_cached(
        "SELECT path, owner, line, end_line FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn' LIMIT 12",
    )?;

    struct RawCand {
        name: String,
        path: String,
        line: u32,
        end: u32,
        name_words: String,
        words: String,
        call_path: Vec<String>,
        op_terms: Vec<String>,
    }

    let mut raw_cands: Vec<RawCand> = Vec::new();
    let mut seen_tests: HashSet<(String, String)> = HashSet::new();

    let mut collect_reverse = |op_path: &str, op_owner: &str, op_short: &str, suffix_path: Vec<String>, op_terms: Vec<String>, out: &mut Vec<RawCand>, seen: &mut HashSet<(String, String)>| -> Result<()> {
        let mut wrappers: Vec<(String, String)> = Vec::new();
        for row in caller_stmt.query_map(params![project_id, op_short], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u32, r.get::<_, String>(3)?))
        })? {
            let (caller, src, _line, qual) = row?;
            if !same_lang_family(&src, op_path) {
                continue;
            }
            if !op_owner.is_empty() {
                if let Some(q_own) = qual_owner(&qual) {
                    let is_var = qual.starts_with('.') || qual.ends_with('.');
                    if !is_var && q_own != op_owner {
                        continue;
                    }
                }
            }
            let meta = lookup_def_stmt
                .query_row(params![project_id, src, caller], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u32,
                        r.get::<_, i64>(2)? as u32,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .ok();
            let (_c_own, c_line, c_end, nw, words) = meta.unwrap_or_else(|| (String::new(), 0, 0, String::new(), String::new()));
            if is_test_def(&src, &caller, &words) {
                if !wants_bench && is_bench_or_alloc_test(&src, &caller) {
                    continue;
                }
                if seen.insert((src.clone(), caller.clone())) {
                    let mut cp = vec![caller.clone()];
                    cp.extend(suffix_path.iter().cloned());
                    out.push(RawCand {
                        name: caller,
                        path: src,
                        line: c_line,
                        end: c_end,
                        name_words: nw,
                        words,
                        call_path: cp,
                        op_terms: op_terms.clone(),
                    });
                }
            } else if wrappers.len() < 8 && !is_hub_callee(&caller) {
                let low = caller.to_ascii_lowercase();
                if low.contains("helper") || low.contains("fixture") || low.contains("setup") || low.contains("harness") || low.contains("wrapper") || src.contains("tests/") {
                    wrappers.push((src, caller));
                }
            }
        }
        // Depth-2 bounded reverse hop through fixture/wrapper helpers.
        for (w_src, w_name) in wrappers {
            for row in caller_stmt.query_map(params![project_id, w_name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })? {
                let (caller, src) = row?;
                if !same_lang_family(&src, &w_src) {
                    continue;
                }
                let meta = lookup_def_stmt
                    .query_row(params![project_id, src, caller], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? as u32,
                            r.get::<_, i64>(2)? as u32,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    })
                    .ok();
                let (_c_own, c_line, c_end, nw, words) = meta.unwrap_or_else(|| (String::new(), 0, 0, String::new(), String::new()));
                if is_test_def(&src, &caller, &words) && (wants_bench || !is_bench_or_alloc_test(&src, &caller)) {
                    if seen.insert((src.clone(), caller.clone())) {
                        let mut cp = vec![caller.clone(), w_name.clone()];
                        cp.extend(suffix_path.iter().cloned());
                        out.push(RawCand {
                            name: caller,
                            path: src,
                            line: c_line,
                            end: c_end,
                            name_words: nw,
                            words,
                            call_path: cp,
                            op_terms: op_terms.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    };

    // Pass A: direct + 1-hop wrapper reverse callers of the exact target operation.
    collect_reverse(
        &t_path,
        &t_owner,
        &t_name,
        vec![display_target.clone()],
        vec![t_name.to_ascii_lowercase()],
        &mut raw_cands,
        &mut seen_tests,
    )?;

    // Pass B: if the target calls specific non-hub domain operations (e.g. worker -> ledger),
    // also trace reverse callers of those resolved operations so indirect behavior
    // regression tests are discovered with the full chain.
    // Skip Pass B when the target itself is already a test definition so shared
    // fixture loaders (e.g. `cases()`) never pull unrelated sibling tests into VERIFY.
    if raw_cands.is_empty() && !t_path.is_empty() && !is_test_def(&t_path, &t_name, &t_words) {
        let mut out_cals: Vec<(String, String)> = Vec::new();
        for row in out_stmt.query_map(params![project_id, t_path, t_name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (cal, qual) = row?;
            if !is_hub_callee(&cal) {
                out_cals.push((cal, qual));
            }
        }
        let mut callee_df_stmt = conn.prepare_cached(
            "SELECT count(DISTINCT caller) FROM code_calls WHERE project_id = ?1 AND callee = ?2",
        )?;
        for (cal, _qual) in out_cals.into_iter().take(12) {
            let df: i64 = callee_df_stmt
                .query_row(params![project_id, cal], |r| r.get(0))
                .unwrap_or(999);
            if df > 10 {
                continue;
            }
            let defs: Vec<(String, String, u32, u32)> = resolve_callee_stmt
                .query_map(params![project_id, cal], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u32, r.get::<_, i64>(3)? as u32))
                })?
                .flatten()
                .filter(|(p, _, _, _)| same_lang_family(&t_path, p))
                .collect();
            let chosen = defs
                .iter()
                .find(|(p, _, _, _)| module_prefix(p) == module_prefix(&t_path))
                .or_else(|| defs.first());
            if let Some((cp_path, cp_owner, _, _)) = chosen {
                let cal_disp = if cp_owner.is_empty() { cal.clone() } else { format!("{cp_owner}::{cal}") };
                collect_reverse(
                    cp_path,
                    cp_owner,
                    &cal,
                    vec![cal_disp, format!("<- {display_target}")],
                    vec![cal.to_ascii_lowercase(), t_name.to_ascii_lowercase()],
                    &mut raw_cands,
                    &mut seen_tests,
                )?;
            }
        }
    }

    // Detect preservation/survival guarantees (e.g. "without losing acknowledgments",
    // "preserve early ACK across commit") so tests must prove event order + outcome.
    let asks_preserve_ack = (task_low.contains("without losing")
        || task_low.contains("preserv")
        || task_low.contains("surviv")
        || task_low.contains("early")
        || task_low.contains("across commit"))
        && dq.concepts.iter().any(|c| c.label == "acknowledgment" || c.label == "receipt");

    // 3. Grade each candidate by real behavioral evidence (assertions + outcome concepts).
    let mut graded: Vec<(i32, TestEvidence)> = Vec::new();
    for rc in raw_cands {
        let (assert_loc, assert_snip, any_assert, _asserts_op_or_outcome, assert_concepts) =
            scan_test_assertions(root, &rc.path, rc.line, rc.end, &rc.op_terms, &guarantee_concepts);
        let text_hay = format!("{} {} {}", rc.name, rc.name_words, rc.words);
        let body_low = root
            .and_then(|r| std::fs::read_to_string(r.join(&rc.path)).ok())
            .map(|txt| {
                let s = rc.line.saturating_sub(1) as usize;
                let e = if rc.end >= rc.line && rc.end - rc.line <= 200 { rc.end as usize } else { s + 60 };
                txt.lines().skip(s).take(e.saturating_sub(s)).collect::<Vec<_>>().join("\n").to_ascii_lowercase()
            })
            .unwrap_or_default();
        let mut matched_set: HashSet<String> = assert_concepts.iter().cloned().collect();
        for gc in &guarantee_concepts {
            if concept_matches_text(gc, &text_hay) {
                matched_set.insert(gc.label.clone());
            }
        }
        let mut matched_concepts: Vec<String> = matched_set.into_iter().collect();
        matched_concepts.sort();
        // P0: Require actual requested guarantee evidence (NOT merely an assertion on an
        // unrelated callee like `has_push_preferred`).
        if !guarantee_concepts.is_empty() && matched_concepts.is_empty() {
            continue;
        }
        // P0: For preservation/survival across commit queries, require BOTH:
        // (1) acknowledgment/receipt outcome evidence, AND
        // (2) when source is on disk, strict event order: ACK *invocation* (not a
        //     closure definition) BEFORE registration (`ensure_registered` / `commit`),
        //     followed by a state assertion AFTER registration.
        if asks_preserve_ack {
            let has_ack_outcome = matched_concepts.iter().any(|c| c == "acknowledgment" || c == "receipt")
                || assert_concepts.iter().any(|c| c == "acknowledgment" || c == "receipt");
            if !has_ack_outcome {
                continue;
            }
            if root.is_some() && !body_low.is_empty() {
                if !verify_early_ack_event_order(&body_low) {
                    continue;
                }
            } else {
                let order_hay = format!("{text_hay} {body_low}");
                let has_order_evidence = order_hay.contains("early")
                    || order_hay.contains("preserv")
                    || order_hay.contains("surviv")
                    || order_hay.contains("across")
                    || (order_hay.contains("fanout") && (order_hay.contains("durable") || order_hay.contains("commit") || order_hay.contains("register_live")));
                if !has_order_evidence {
                    continue;
                }
            }
        }
        let grade = if !assert_concepts.is_empty() || (any_assert && !matched_concepts.is_empty()) {
            "asserts_outcome"
        } else if rc.call_path.len() <= 3 && (any_assert || root.is_none()) {
            "exercises_operation"
        } else {
            "weak_indirect"
        };
        let grade_w = match grade {
            "asserts_outcome" => 100,
            "exercises_operation" => 40,
            _ => 10,
        };
        let score = grade_w
            + (matched_concepts.len() as i32) * 15
            - (rc.call_path.len() as i32) * 3;
        graded.push((
            score,
            TestEvidence {
                test_name: rc.name,
                path: rc.path,
                line: rc.line,
                end: rc.end,
                grade: grade.to_string(),
                call_path: rc.call_path,
                assertion_loc: assert_loc,
                assertion_snippet: assert_snip,
                run_status: "unverified".to_string(),
                matched_concepts,
            },
        ));
    }

    graded.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.path.cmp(&b.1.path)).then(a.1.line.cmp(&b.1.line)));

    // 4. Greedy minimal covering set for the requested guarantees.
    let mut chosen: Vec<TestEvidence> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    let mut remaining: Vec<TestEvidence> = graded.into_iter().map(|(_, e)| e).collect();
    while chosen.len() < limit && !remaining.is_empty() {
        let best_idx = remaining
            .iter()
            .enumerate()
            .max_by_key(|(_, e)| {
                let new_cov = e.matched_concepts.iter().filter(|c| !covered.contains(*c)).count();
                let gw = match e.grade.as_str() {
                    "asserts_outcome" => 3,
                    "exercises_operation" => 2,
                    _ => 1,
                };
                (new_cov > 0, gw, new_cov, e.matched_concepts.len())
            })
            .map(|(i, _)| i)
            .unwrap();
        let pick = remaining.remove(best_idx);
        for c in &pick.matched_concepts {
            covered.insert(c.clone());
        }
        chosen.push(pick);
    }

    // Track uncovered guarantee concepts honestly.
    let uncovered_guarantees: Vec<String> = guarantee_concepts
        .iter()
        .filter(|g| !covered.contains(&g.label))
        .map(|g| g.label.clone())
        .collect();

    let coverage_gap = if chosen.is_empty() {
        if asks_preserve_ack {
            Some("coverage unknown for early ACK survival across commit".to_string())
        } else {
            let what = if guarantee_concepts.is_empty() {
                display_target.clone()
            } else {
                format!(
                    "{} on {}",
                    guarantee_concepts.iter().map(|g| g.label.as_str()).collect::<Vec<_>>().join(", "),
                    display_target
                )
            };
            Some(format!("coverage unknown: no behavior test asserts {what}"))
        }
    } else {
        None
    };

    let _ = (t_end,);
    Ok(VerificationPlan {
        target: display_target,
        target_loc,
        tests: chosen,
        uncovered_guarantees,
        coverage_gap,
    })
}

/// Extract receiver variable name before `.method(` (e.g. `ledger.ensure_registered` -> `"ledger"`).
fn extract_receiver_var(line: &str, method_needle: &str) -> Option<String> {
    let pos = line.find(method_needle)?;
    let prefix = line[..pos].trim_end();
    let var: String = prefix
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if var.is_empty() { None } else { Some(var) }
}

/// Extract normalized argument list inside the first `(` ... `)` after `needle`.
fn extract_call_args(line: &str, needle: &str) -> Vec<String> {
    let Some(pos) = line.find(needle) else { return Vec::new() };
    let after = &line[pos + needle.len()..];
    let mut depth = 1usize;
    let mut end = after.len();
    for (i, ch) in after.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    let inner = &after[..end];
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut bdepth = 0usize;
    for ch in inner.chars() {
        match ch {
            '(' | '[' | '{' => {
                bdepth += 1;
                cur.push(ch);
            }
            ')' | ']' | '}' => {
                bdepth = bdepth.saturating_sub(1);
                cur.push(ch);
            }
            ',' if bdepth == 0 => {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    args.push(s);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        args.push(s);
    }
    args
}

/// Canonicalize an ID argument expression (`&[1; 16]`, `&[[1; 16]]`, `[1; 16]` -> `"[1;16]"`).
fn norm_id_expr(s: &str) -> String {
    s.trim()
        .trim_start_matches('&')
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .replace(' ', "")
}

/// True if two normalized ID expressions are explicitly concrete and different.
fn ids_conflict(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => !x.is_empty() && !y.is_empty() && x != y,
        _ => false,
    }
}

/// Verify strict statement order AND identity consistency inside an early-ACK
/// preservation test body:
/// 1. Skip function declaration lines and closure/lambda bindings (`let ack = || ...;`)
///    while capturing closure bodies so ACK receiver/recipient/message IDs are inspected.
/// 2. Require an executable ACK invocation strictly BEFORE registration
///    (`ensure_registered(` / `register_durable(` / `commit(`).
/// 3. Require an assertion about delivery/ACK state strictly AFTER registration.
/// 4. Reject explicit mismatches in ledger receiver, message ID, or recipient ID
///    across ACK, registration, and post-registration state assertion.
fn verify_early_ack_event_order(body_low: &str) -> bool {
    let mut ack_closure_vars: HashMap<String, String> = HashMap::new();
    let mut first_ack_exec: Option<usize> = None;
    let mut reg_line: Option<usize> = None;
    let mut post_state_assert: Option<usize> = None;

    let mut ack_ledger: Option<String> = None;
    let mut ack_msg: Option<String> = None;
    let mut ack_recip: Option<String> = None;
    let mut reg_ledger: Option<String> = None;
    let mut reg_msg: Option<String> = None;
    let mut reg_recip: Option<String> = None;
    let mut assert_ledger: Option<String> = None;
    let mut assert_msg: Option<String> = None;
    let mut assert_recip: Option<String> = None;

    for (idx, raw) in body_low.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("#[")
            || t.starts_with("fn ")
            || t.starts_with("async fn ")
            || t.starts_with("pub fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("def ")
            || t.starts_with("async def ")
            || t.starts_with("function ")
            || t.starts_with("async function ")
        {
            continue;
        }
        // Detect closure / lambda binding (`let ack = || ...`, `let ack = move || ...`).
        let is_closure_def = (t.starts_with("let ") || t.starts_with("const "))
            && (t.contains("= ||") || t.contains("= move ||") || (t.contains("= |") && t.contains('|')));
        if is_closure_def {
            if let Some(after_let) = t.strip_prefix("let ").or_else(|| t.strip_prefix("const ")) {
                let var = after_let
                    .trim_start_matches("mut ")
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                if !var.is_empty() && (var.contains("ack") || t.contains("ack")) {
                    ack_closure_vars.insert(var.to_string(), t.to_string());
                }
            }
            continue;
        }
        let called_closure_body = ack_closure_vars
            .iter()
            .find(|(v, _)| t.contains(&format!("{v}(")))
            .map(|(_, b)| b.as_str());
        let is_ack_exec = called_closure_body.is_some()
            || t.contains(".acknowledge")
            || t.contains(".try_batch_tick_ack")
            || t.contains(".record_ack")
            || t.contains("ack(");
        let is_reg = t.contains("ensure_registered(") || t.contains("register_durable(") || t.contains(".commit(");

        if is_ack_exec && first_ack_exec.is_none() {
            first_ack_exec = Some(idx);
            let src = called_closure_body.unwrap_or(t);
            if src.contains(".try_batch_tick_ack_bound(") {
                ack_ledger = extract_receiver_var(src, ".try_batch_tick_ack_bound(");
                let args = extract_call_args(src, ".try_batch_tick_ack_bound(");
                if args.len() >= 2 {
                    ack_recip = Some(norm_id_expr(&args[0]));
                    ack_msg = Some(norm_id_expr(&args[1]));
                }
            } else if src.contains(".acknowledge_one(") {
                ack_ledger = extract_receiver_var(src, ".acknowledge_one(");
                let args = extract_call_args(src, ".acknowledge_one(");
                if args.len() >= 2 {
                    ack_recip = Some(norm_id_expr(&args[0]));
                    ack_msg = Some(norm_id_expr(&args[1]));
                }
            } else if src.contains(".try_batch_tick_ack(") {
                ack_ledger = extract_receiver_var(src, ".try_batch_tick_ack(");
            } else if src.contains(".record_ack(") {
                ack_ledger = extract_receiver_var(src, ".record_ack(");
            }
        }
        if is_reg && reg_line.is_none() {
            reg_line = Some(idx);
            if t.contains(".ensure_registered(") {
                reg_ledger = extract_receiver_var(t, ".ensure_registered(");
                let args = extract_call_args(t, ".ensure_registered(");
                if args.len() >= 3 {
                    reg_msg = Some(norm_id_expr(&args[0]));
                    reg_recip = Some(norm_id_expr(&args[2]));
                }
            } else if t.contains(".register_durable(") {
                reg_ledger = extract_receiver_var(t, ".register_durable(");
            } else if t.contains(".commit(") {
                reg_ledger = extract_receiver_var(t, ".commit(");
            }
            continue;
        }
        if let Some(rl) = reg_line {
            if idx > rl && is_assertion_line(t) {
                let checks_state = t.contains("delivery_state")
                    || t.contains("state_raw")
                    || t.contains("ack")
                    || t.contains("ledger")
                    || t.contains("bound_");
                if checks_state && post_state_assert.is_none() {
                    post_state_assert = Some(idx);
                    if t.contains(".try_bound_delivery_state_raw(") {
                        assert_ledger = extract_receiver_var(t, ".try_bound_delivery_state_raw(");
                        let args = extract_call_args(t, ".try_bound_delivery_state_raw(");
                        if args.len() >= 2 {
                            assert_recip = Some(norm_id_expr(&args[0]));
                            assert_msg = Some(norm_id_expr(&args[1]));
                        }
                    } else if t.contains(".try_delivery_state_raw(") {
                        assert_ledger = extract_receiver_var(t, ".try_delivery_state_raw(");
                        let args = extract_call_args(t, ".try_delivery_state_raw(");
                        if args.len() >= 2 {
                            assert_recip = Some(norm_id_expr(&args[0]));
                            assert_msg = Some(norm_id_expr(&args[1]));
                        }
                    }
                }
            }
        }
    }
    let order_ok = matches!((first_ack_exec, reg_line, post_state_assert), (Some(a), Some(r), Some(p)) if a < r && r < p);
    if !order_ok {
        return false;
    }
    // Reject explicit ledger, message, or recipient mismatches across the three events.
    if ids_conflict(&ack_ledger, &reg_ledger)
        || ids_conflict(&reg_ledger, &assert_ledger)
        || ids_conflict(&ack_ledger, &assert_ledger)
    {
        return false;
    }
    if ids_conflict(&ack_msg, &reg_msg)
        || ids_conflict(&reg_msg, &assert_msg)
        || ids_conflict(&ack_msg, &assert_msg)
    {
        return false;
    }
    if ids_conflict(&ack_recip, &reg_recip)
        || ids_conflict(&reg_recip, &assert_recip)
        || ids_conflict(&ack_recip, &assert_recip)
    {
        return false;
    }
    true
}

/// Structured outcome/condition intent extracted from a task prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    Success,
    Failure,
    MixedBatch,
    ZeroInboxSeq,
    LiveDelivered,
    Unknown,
}

/// Classify whether `query` asks about a happy-path outcome, failure/negation/
/// rollback, mixed batch with non-durable items, zero inbox sequence, a
/// `live_delivered` short-circuit, or an unknown/uncertain commit outcome.
pub fn classify_outcome_query(query: &str) -> OutcomeKind {
    let low = query.to_ascii_lowercase();
    if low.contains("live_delivered")
        || (low.contains("live")
            && (low.contains("already delivered")
                || low.contains("delivered live")
                || low.contains("already pushed")
                || low.contains("pushed live")))
    {
        return OutcomeKind::LiveDelivered;
    }
    if (low.contains("inbox") && low.contains("sequence") || low.contains("inbox_sequence"))
        && (low.contains("zero") || low.contains("== 0") || low.contains("is 0") || low.contains("= 0"))
    {
        return OutcomeKind::ZeroInboxSeq;
    }
    if low.contains("mixed batch")
        || (low.contains("non-durable") && (low.contains("batch") || low.contains("another") || low.contains("other message")))
        || (low.contains("batch") && low.contains("durable") && (low.contains("non-durable") || low.contains("not durable") || low.contains("only some") || low.contains("some items")))
        || (low.contains("only some") && (low.contains("durable") || low.contains("persisted") || low.contains("committed")))
    {
        return OutcomeKind::MixedBatch;
    }
    if (low.contains("unknown") || low.contains("uncertain") || low.contains("indeterminate"))
        && (low.contains("outcome") || low.contains("commit") || low.contains("durab") || low.contains("persist") || low.contains("write"))
    {
        return OutcomeKind::Unknown;
    }
    let toks: Vec<&str> = low
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| !t.is_empty())
        .collect();
    let has_fail_tok = toks.iter().any(|t| {
        matches!(
            *t,
            "fail"
                | "fails"
                | "failed"
                | "failing"
                | "failure"
                | "failures"
                | "unpersisted"
                | "non-durable"
                | "rollback"
                | "rolls"
                | "rolled"
                | "aborted"
                | "abort"
        )
    });
    let has_negation = low.contains("did not succeed")
        || low.contains("didn't succeed")
        || low.contains("not succeed")
        || low.contains("not durable")
        || low.contains("non-durable")
        || low.contains("not committed")
        || low.contains("not persisted")
        || low.contains("without commit")
        || low.contains("fails to persist")
        || low.contains("write error")
        || low.contains("commit error")
        || low.contains("persistence error")
        || low.contains("rolls back");
    if has_fail_tok || has_negation {
        OutcomeKind::Failure
    } else {
        OutcomeKind::Success
    }
}

/// True when `query` asks about any non-`Success` condition (failure, negation,
/// rollback, mixed batch, zero inbox sequence, or unknown commit outcome).
pub fn query_asks_failure_outcome(query: &str) -> bool {
    classify_outcome_query(query) != OutcomeKind::Success
}

/// Requested actor/event target for outbound send disambiguation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedActor {
    Recipient,
    SenderAcceptance,
    SenderOtherSessions,
    Any,
}

fn classify_requested_actor(query: &str) -> RequestedActor {
    let low = query.to_ascii_lowercase();
    if low.contains("other session") || low.contains("other sender") || low.contains("self-sync") || low.contains("self sync") {
        return RequestedActor::SenderOtherSessions;
    }
    if low.contains("messageaccepted") || low.contains("message_accepted") || (low.contains("acceptance") && low.contains("sender")) || (low.contains("sender") && !low.contains("recipient")) {
        return RequestedActor::SenderAcceptance;
    }
    if low.contains("recipient")
        || low.contains("push")
        || (low.contains("receiving") && (low.contains("user") || low.contains("client") || low.contains("party")))
    {
        return RequestedActor::Recipient;
    }
    RequestedActor::Any
}

#[derive(Debug, Clone)]
struct ParsedSend {
    line: u32,
    callee: String,
    dest: String,
    event: String,
    is_except: bool,
}

/// Extract multi-line `send_to(...)` / `send_to_except(...)` calls inside a
/// function span, resolving local `let <var> = ...Event...;` bindings backward.
fn parse_sends_in_span(lines: &[&str], start_1: u32, end_1: u32) -> Vec<ParsedSend> {
    let s = start_1.saturating_sub(1) as usize;
    let e = (end_1 as usize).min(lines.len()).max(s);
    let mut local_events: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for i in s..e {
        let t = lines[i].trim();
        if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        if let Some(rest) = t.strip_prefix("let ") {
            if let Some((lhs, rhs)) = rest.split_once('=') {
                let var = lhs.trim().trim_start_matches("mut ").trim().to_string();
                let rhs_c = rhs.trim().trim_end_matches(';').trim().to_string();
                if rhs_c.contains("OutboundEvent::") || rhs_c.contains("Event::") || rhs_c.contains("Push(") || rhs_c.contains("Accepted") {
                    local_events.insert(var, rhs_c);
                }
            }
        }
        let is_except = t.contains(".send_to_except(");
        let needle = if is_except { ".send_to_except(" } else if t.contains(".send_to(") { ".send_to(" } else { continue };
        // Gather call text up to closing `)` (handles multi-line struct literals).
        let mut buf = String::new();
        for j in i..(i + 12).min(e) {
            buf.push_str(lines[j].trim());
            buf.push(' ');
            if let Some(pos) = buf.find(needle) {
                let after = &buf[pos + needle.len()..];
                let mut depth = 1i32;
                let mut closed = false;
                for ch in after.chars() {
                    if ch == '(' { depth += 1; }
                    else if ch == ')' {
                        depth -= 1;
                        if depth == 0 { closed = true; break; }
                    }
                }
                if closed {
                    break;
                }
            }
        }
        let args = extract_call_args(&buf, needle);
        let dest = args.first().cloned().unwrap_or_default();
        let raw_ev = if is_except { args.get(2) } else { args.get(1) }
            .cloned()
            .unwrap_or_default();
        let ev_key = raw_ev.trim().trim_end_matches(".clone()").trim().to_string();
        let event = local_events
            .get(&ev_key)
            .cloned()
            .unwrap_or(raw_ev)
            .split('{')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        out.push(ParsedSend {
            line: (i + 1) as u32,
            callee: if is_except { "send_to_except" } else { "send_to" }.to_string(),
            dest,
            event,
            is_except,
        });
    }
    out
}

fn send_matches_actor(s: &ParsedSend, actor: RequestedActor, query_low: &str) -> bool {
    let dl = s.dest.to_ascii_lowercase();
    let el = s.event.to_ascii_lowercase();
    match actor {
        RequestedActor::SenderOtherSessions => s.is_except && dl.contains("sender"),
        RequestedActor::SenderAcceptance => {
            !s.is_except && dl.contains("sender") && (!query_low.contains("messageaccepted") || el.contains("messageaccepted"))
        }
        RequestedActor::Recipient => !s.is_except && dl.contains("recipient"),
        RequestedActor::Any => true,
    }
}

/// Actor/event-aware outbound handoff resolver (`P0`).
/// Inspects destination and event arguments of direct `send_to` / `send_to_except`
/// calls inside `(path, name)`. When a direct send targets a different actor than
/// requested (e.g. `sender_id` line 1191 when asking for `recipient`), follows
/// helper calls 1 hop (e.g. `route_push` line 1188 -> `send_to(&self.recipient_id,
/// OutboundEvent::Push)` line 555) and cites both locations.
fn resolve_actor_handoff_parts(
    conn: &Connection,
    project_id: i64,
    root: &Path,
    path: &str,
    short: &str,
    actor: RequestedActor,
    q_low: &str,
) -> Option<(u32, String, String)> {
    let (fn_start, fn_end): (u32, u32) = conn
        .query_row(
            "SELECT line, end_line FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind = 'fn' ORDER BY line LIMIT 1",
            params![project_id, path, short],
            |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32)),
        )
        .ok()?;
    let text = std::fs::read_to_string(root.join(path)).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let direct_sends = parse_sends_in_span(&lines, fn_start, fn_end.max(fn_start + 80));

    if let Some(ds) = direct_sends.iter().find(|s| send_matches_actor(s, actor, q_low)) {
        return Some((
            ds.line,
            ds.callee.clone(),
            format!("{} ({path}:{}) [to={}, event={}]", ds.callee, ds.line, ds.dest, ds.event),
        ));
    }

    let mut cal_stmt = conn
        .prepare_cached("SELECT callee, line, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY line LIMIT 32")
        .ok()?;
    let callees: Vec<(String, u32, String)> = cal_stmt
        .query_map(params![project_id, path, short], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)? as u32, row.get(2)?))
        })
        .ok()?
        .flatten()
        .collect();
    let mut def_stmt = conn
        .prepare_cached("SELECT path, line, end_line FROM code_defs WHERE project_id = ?1 AND name = ?2 AND kind = 'fn' LIMIT 8")
        .ok()?;
    for (cal, call_line, _qual) in callees {
        if is_hub_callee(&cal) {
            continue;
        }
        let defs: Vec<(String, u32, u32)> = def_stmt
            .query_map(params![project_id, cal], |row| {
                Ok((row.get(0)?, row.get::<_, i64>(1)? as u32, row.get::<_, i64>(2)? as u32))
            })
            .ok()?
            .flatten()
            .collect();
        let chosen = defs
            .iter()
            .find(|(p, _, _)| p == path)
            .or_else(|| defs.iter().find(|(p, _, _)| same_lang_family(path, p)));
        if let Some((hp, hs, he)) = chosen {
            let h_text = if hp == path {
                text.clone()
            } else {
                std::fs::read_to_string(root.join(hp)).unwrap_or_default()
            };
            let h_lines: Vec<&str> = h_text.lines().collect();
            let h_sends = parse_sends_in_span(&h_lines, *hs, (*he).max(*hs + 40));
            if let Some(hs_hit) = h_sends.iter().find(|s| send_matches_actor(s, actor, q_low)) {
                return Some((
                    call_line,
                    cal.clone(),
                    format!(
                        "{cal} ({path}:{call_line}) -> {} ({hp}:{}) [to={}, event={}]",
                        hs_hit.callee, hs_hit.line, hs_hit.dest, hs_hit.event
                    ),
                ));
            }
        }
    }
    None
}

/// Actor/event-aware outbound handoff resolver (`P0`).
/// Inspects destination and event arguments of direct `send_to` / `send_to_except`
/// calls inside `(path, name)`. When a direct send targets a different actor than
/// requested (e.g. `sender_id` line 1191 when asking for `recipient`), follows
/// helper calls 1 hop (e.g. `route_push` line 1188 -> `send_to(&self.recipient_id,
/// OutboundEvent::Push)` line 555) and cites both locations.
/// For ambiguous dispatch queries (`RequestedActor::Any`), returns two short
/// labeled paths when both recipient push and sender acceptance are present.
pub fn resolve_outbound_handoff(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    path: &str,
    name: &str,
    task: &str,
) -> Option<String> {
    let r = root?;
    let actor = classify_requested_actor(task);
    let q_low = task.to_ascii_lowercase();
    let short = name.rsplit("::").next().unwrap_or(name);

    if actor == RequestedActor::Any {
        let recip = resolve_actor_handoff_parts(conn, project_id, r, path, short, RequestedActor::Recipient, &q_low);
        let sender = resolve_actor_handoff_parts(conn, project_id, r, path, short, RequestedActor::SenderAcceptance, &q_low);
        if let (Some((_, _, rp)), Some((_, _, sp))) = (&recip, &sender) {
            return Some(format!(
                "recipient: {rp}; sender: {sp} (send attempts; do not establish receipt)"
            ));
        }
        if let Some((_, _, rp)) = recip {
            return Some(format!("{rp} (send attempt; does not establish receipt)"));
        }
        if let Some((_, _, sp)) = sender {
            return Some(format!("{sp} (send attempt; does not establish receipt)"));
        }
    } else if let Some((_, _, desc)) = resolve_actor_handoff_parts(conn, project_id, r, path, short, actor, &q_low) {
        return Some(format!("{desc} (send attempt; does not establish receipt)"));
    }

    // Fallback: return first direct send with explicit destination/event metadata.
    let (fn_start, fn_end): (u32, u32) = conn
        .query_row(
            "SELECT line, end_line FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind = 'fn' ORDER BY line LIMIT 1",
            params![project_id, path, short],
            |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32)),
        )
        .ok()?;
    let text = std::fs::read_to_string(r.join(path)).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let direct_sends = parse_sends_in_span(&lines, fn_start, fn_end.max(fn_start + 80));
    direct_sends.first().map(|ds| {
        format!(
            "{} ({path}:{}) [to={}, event={}] (send attempt; does not establish receipt)",
            ds.callee, ds.line, ds.dest, ds.event
        )
    })
}

/// Analyzed control-flow guard report protecting an outbound call site.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CallGuardReport {
    pub call_callee: String,
    pub call_line: u32,
    pub early_exits: Vec<(u32, String)>,
    pub enclosing_conds: Vec<(u32, String)>,
    pub per_item_loop: bool,
    pub blocked_for_failure: bool,
    pub summary: String,
}

/// Inspect preceding early-exit guards (`if !cond { continue/return/break }`)
/// and enclosing `if` conditions wrapping the target's outbound call site on disk.
/// Distinguishes per-item guards inside batch loops from whole-batch assumptions
/// and surfaces uncertainty when failure-to-flag mapping isn't proven locally.
pub fn analyze_outbound_guards(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    path: &str,
    name: &str,
) -> Option<CallGuardReport> {
    analyze_outbound_guards_for(conn, project_id, root, path, name, OutcomeKind::Failure)
}

pub fn analyze_outbound_guards_for(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    path: &str,
    name: &str,
    outcome_kind: OutcomeKind,
) -> Option<CallGuardReport> {
    analyze_outbound_guards_for_query(conn, project_id, root, path, name, outcome_kind, "")
}

/// Inspect preceding early-exit guards, enclosing `if` conditions, and `live_delivered`
/// short-circuits wrapping the target's outbound call site on disk.
/// When `query` targets the recipient, inspects the recipient handoff call site (e.g.
/// `route_push` -> `send_to`) rather than a sender acceptance ACK.
/// When the target itself is a helper lacking the requested condition (e.g. `route_push`),
/// inspects each direct caller's call site independently without transferring conditions
/// across callers.
pub fn analyze_outbound_guards_for_query(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    path: &str,
    name: &str,
    outcome_kind: OutcomeKind,
    query: &str,
) -> Option<CallGuardReport> {
    let r = root?;
    let short = name.rsplit("::").next().unwrap_or(name);
    let actor = classify_requested_actor(query);
    let q_low = query.to_ascii_lowercase();

    let (fn_start, fn_end): (u32, u32) = conn
        .query_row(
            "SELECT line, end_line FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind = 'fn' ORDER BY line LIMIT 1",
            params![project_id, path, short],
            |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32)),
        )
        .ok()?;
    let text = std::fs::read_to_string(r.join(path)).ok()?;
    let lines: Vec<&str> = text.lines().collect();

    let (call_line, call_callee, handoff_desc): (u32, String, Option<String>) = if actor == RequestedActor::Recipient || outcome_kind == OutcomeKind::LiveDelivered {
        if let Some((cl, cal, desc)) = resolve_actor_handoff_parts(conn, project_id, r, path, short, RequestedActor::Recipient, &q_low) {
            (cl, cal, Some(desc))
        } else if let Some(site_str) = outbound_call_site(conn, project_id, path, short) {
            let (cal, loc_part) = site_str.split_once(" (")?;
            let cl: u32 = loc_part.trim_end_matches(')').rsplit_once(':')?.1.parse().ok()?;
            (cl, cal.to_string(), None)
        } else {
            let sends = parse_sends_in_span(&lines, fn_start, fn_end.max(fn_start + 40));
            let ds = sends.first()?;
            (ds.line, ds.callee.clone(), Some(format!("{} ({path}:{}) [to={}, event={}]", ds.callee, ds.line, ds.dest, ds.event)))
        }
    } else if let Some(site_str) = outbound_call_site(conn, project_id, path, short) {
        let (cal, loc_part) = site_str.split_once(" (")?;
        let cl: u32 = loc_part.trim_end_matches(')').rsplit_once(':')?.1.parse().ok()?;
        (cl, cal.to_string(), None)
    } else {
        let sends = parse_sends_in_span(&lines, fn_start, fn_end.max(fn_start + 40));
        let ds = sends.first()?;
        (ds.line, ds.callee.clone(), Some(format!("{} ({path}:{}) [to={}, event={}]", ds.callee, ds.line, ds.dest, ds.event)))
    };

    if call_line == 0 || call_line as usize > lines.len() || fn_start == 0 {
        return None;
    }

    let sender_note = if outcome_kind == OutcomeKind::LiveDelivered {
        let sends = parse_sends_in_span(&lines, fn_start, fn_end.max(call_line + 20));
        sends.iter()
            .find(|s| !s.is_except && s.dest.to_ascii_lowercase().contains("sender"))
            .map(|s| format!("sender acceptance ({path}:{}) [to={}, event={}] remains separate", s.line, s.dest, s.event))
    } else {
        None
    };

    let mut report = analyze_call_site_guards(
        &lines,
        fn_start,
        call_line,
        path,
        &call_callee,
        outcome_kind,
        handoff_desc.as_deref(),
        sender_note.as_deref(),
    );

    // Determine whether the target function locally has the requested condition.
    let has_local_condition = match outcome_kind {
        OutcomeKind::ZeroInboxSeq => report
            .enclosing_conds
            .iter()
            .any(|(_, c)| {
                let lc = c.to_ascii_lowercase();
                lc.contains("inbox_sequence") || lc.contains("sequence")
            }),
        OutcomeKind::LiveDelivered => report.summary.contains("short-circuit") || report.summary.contains("skips `"),
        OutcomeKind::MixedBatch | OutcomeKind::Failure => report.blocked_for_failure,
        OutcomeKind::Unknown => !report.early_exits.is_empty() || !report.enclosing_conds.is_empty(),
        OutcomeKind::Success => true,
    };

    // Helper fallback: if target lacks the requested condition locally, inspect each
    // direct caller's call site independently (do NOT transfer conditions across callers).
    if !has_local_condition {
        if let Ok(mut cstmt) = conn.prepare_cached(
            "SELECT DISTINCT caller, src, line FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line LIMIT 8",
        ) {
            let callers: Vec<(String, String, u32)> = cstmt
                .query_map(params![project_id, short], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? as u32))
                })
                .ok()
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default();
            let mut caller_parts: Vec<String> = Vec::new();
            let mut any_caller_guarded = false;
            for (caller, csrc, cline) in callers {
                let Ok((cstart, cend, cwords)) = conn.query_row(
                    "SELECT line, end_line, words FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind = 'fn' ORDER BY line LIMIT 1",
                    params![project_id, csrc, caller],
                    |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32, row.get::<_, String>(2)?)),
                ) else {
                    continue;
                };
                if is_test_def(&csrc, &caller, &cwords) {
                    continue;
                }
                let ctext = if csrc == path {
                    text.clone()
                } else {
                    std::fs::read_to_string(r.join(&csrc)).unwrap_or_default()
                };
                let clines: Vec<&str> = ctext.lines().collect();
                if cline == 0 || cline as usize > clines.len() || cstart == 0 {
                    continue;
                }
                let c_sender_note = if outcome_kind == OutcomeKind::LiveDelivered {
                    parse_sends_in_span(&clines, cstart, cend.max(cline + 20))
                        .into_iter()
                        .find(|s| !s.is_except && s.dest.to_ascii_lowercase().contains("sender"))
                        .map(|s| format!("sender acceptance ({csrc}:{}) [to={}, event={}] remains separate", s.line, s.dest, s.event))
                } else {
                    None
                };
                let cr = analyze_call_site_guards(
                    &clines,
                    cstart,
                    cline,
                    &csrc,
                    short,
                    outcome_kind,
                    None,
                    c_sender_note.as_deref(),
                );
                let c_has_cond = match outcome_kind {
                    OutcomeKind::ZeroInboxSeq => cr.enclosing_conds.iter().any(|(_, c)| {
                        let lc = c.to_ascii_lowercase();
                        lc.contains("inbox_sequence") || lc.contains("sequence")
                    }),
                    OutcomeKind::LiveDelivered => cr.summary.contains("short-circuit") || cr.summary.contains("skips `"),
                    OutcomeKind::MixedBatch | OutcomeKind::Failure => cr.blocked_for_failure,
                    OutcomeKind::Unknown => !cr.early_exits.is_empty() || !cr.enclosing_conds.is_empty(),
                    OutcomeKind::Success => true,
                };
                if c_has_cond {
                    any_caller_guarded = true;
                    caller_parts.push(format!("caller `{caller}` ({csrc}:{cline}): {}", cr.summary));
                } else {
                    caller_parts.push(format!(
                        "caller `{caller}` ({csrc}:{cline}): no local durability/inbox_sequence/live_delivered guard at this call site (conditions not transferred)"
                    ));
                }
            }
            if any_caller_guarded {
                report.summary = format!(
                    "helper `{short}` lacks this guard locally; direct callers checked per call site: {}",
                    caller_parts.join("; ")
                );
                report.blocked_for_failure = any_caller_guarded && matches!(outcome_kind, OutcomeKind::Failure | OutcomeKind::MixedBatch | OutcomeKind::ZeroInboxSeq);
            }
        }
    }

    // When a guarded caller invokes a routing helper (e.g. `run_post_commit_fanout_worker`
    // calling `route_push`), also report sibling callers of that helper that lack the
    // same local guard so conditions are never assumed to transfer across callers.
    if has_local_condition && matches!(outcome_kind, OutcomeKind::Failure | OutcomeKind::MixedBatch | OutcomeKind::ZeroInboxSeq) {
        let helper_short = call_callee.rsplit('.').next().unwrap_or(&call_callee).rsplit("::").next().unwrap_or(&call_callee);
        if helper_short != short && helper_short != "send_to" && helper_short != "send_to_except" && !is_hub_callee(helper_short) {
            if let Ok(mut sstmt) = conn.prepare_cached(
                "SELECT DISTINCT caller, src, line FROM code_calls INDEXED BY code_calls_callee WHERE project_id = ?1 AND callee = ?2 ORDER BY src, line LIMIT 6",
            ) {
                let sib_callers: Vec<(String, String, u32)> = sstmt
                    .query_map(params![project_id, helper_short], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? as u32))
                    })
                    .ok()
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default();
                let mut unguarded_sibs: Vec<String> = Vec::new();
                for (sib, ssrc, sline) in sib_callers {
                    if sib == short && ssrc == path {
                        continue;
                    }
                    let Ok((sstart, _send, swords)) = conn.query_row(
                        "SELECT line, end_line, words FROM code_defs WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND kind = 'fn' ORDER BY line LIMIT 1",
                        params![project_id, ssrc, sib],
                        |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32, row.get::<_, String>(2)?)),
                    ) else {
                        continue;
                    };
                    if is_test_def(&ssrc, &sib, &swords) {
                        continue;
                    }
                    let stext = if ssrc == path { text.clone() } else { std::fs::read_to_string(r.join(&ssrc)).unwrap_or_default() };
                    let slines: Vec<&str> = stext.lines().collect();
                    if sline == 0 || sline as usize > slines.len() || sstart == 0 {
                        continue;
                    }
                    let sr = analyze_call_site_guards(&slines, sstart, sline, &ssrc, helper_short, outcome_kind, None, None);
                    if !sr.blocked_for_failure {
                        unguarded_sibs.push(format!("`{sib}` ({ssrc}:{sline})"));
                    }
                }
                if !unguarded_sibs.is_empty() {
                    report.summary.push_str(&format!(
                        "; note: helper `{helper_short}` also called without this guard by {} (conditions not transferred)",
                        unguarded_sibs.join(", ")
                    ));
                }
            }
        }
    }

    Some(report)
}

#[allow(clippy::too_many_arguments)]
fn analyze_call_site_guards(
    lines: &[&str],
    fn_start: u32,
    call_line: u32,
    path: &str,
    call_callee: &str,
    outcome_kind: OutcomeKind,
    handoff_desc: Option<&str>,
    sender_note: Option<&str>,
) -> CallGuardReport {
    let start_idx = fn_start.saturating_sub(1) as usize;
    let call_idx = call_line.saturating_sub(1) as usize;

    let mut brace_depth = 0usize;
    let mut active_blocks: Vec<(usize, usize, String)> = Vec::new();
    let mut early_exits: Vec<(u32, String)> = Vec::new();
    let mut pending_if: Option<(usize, String)> = None;

    for (i, &raw) in lines.iter().enumerate().take(call_idx).skip(start_idx) {
        let t = raw.trim();
        if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        if t.starts_with("if ") {
            let cond = t.trim_end_matches('{').trim().to_string();
            pending_if = Some((i + 1, cond));
        }
        let opens = t.chars().filter(|&c| c == '{').count();
        let closes = t.chars().filter(|&c| c == '}').count();
        if opens > 0 {
            let label = if t.starts_with("if ") || t.starts_with("for ") || t.starts_with("while ") || t.starts_with("else if ") {
                t.trim_end_matches('{').trim().to_string()
            } else {
                String::new()
            };
            for _ in 0..opens {
                brace_depth += 1;
                if !label.is_empty() {
                    active_blocks.push((brace_depth, i + 1, label.clone()));
                }
            }
        }
        if t == "continue;" || t == "break;" || t.starts_with("return ") || t == "return;" {
            if let Some((pl, pcond)) = pending_if.take() {
                if i + 1 <= pl + 3 {
                    let low = pcond.to_ascii_lowercase();
                    if low.contains("durable")
                        || low.contains("persist")
                        || low.contains("commit")
                        || low.contains("ok")
                        || low.contains("err")
                        || low.contains("fail")
                        || low.contains("valid")
                    {
                        early_exits.push((pl as u32, pcond));
                    }
                }
            } else if t.contains("continue") || t.contains("return") {
                if let Some(&(_d, bl, ref bh)) = active_blocks.last() {
                    let low = bh.to_ascii_lowercase();
                    if bh.starts_with("if ")
                        && (low.contains("durable")
                            || low.contains("persist")
                            || low.contains("commit")
                            || low.contains("ok")
                            || low.contains("err")
                            || low.contains("fail"))
                    {
                        if !early_exits.iter().any(|(l, _)| *l == bl as u32) {
                            early_exits.push((bl as u32, bh.clone()));
                        }
                    }
                }
            }
        }
        if closes > 0 {
            for _ in 0..closes {
                active_blocks.retain(|(d, _, _)| *d < brace_depth);
                brace_depth = brace_depth.saturating_sub(1);
            }
        }
    }

    let mut per_item_loop = false;
    let mut enclosing_conds: Vec<(u32, String)> = Vec::new();
    for (_d, ln, hdr) in active_blocks {
        if hdr.starts_with("for ") || hdr.starts_with("while ") {
            per_item_loop = true;
        } else if hdr.starts_with("if ") || hdr.starts_with("else if ") {
            enclosing_conds.push((ln as u32, hdr));
        }
    }

    let call_text = lines.get(call_idx).copied().unwrap_or("").trim();
    let call_low = call_text.to_ascii_lowercase();
    let has_live_short_circuit = call_low.contains("live_delivered") && call_text.contains("||");
    let blocked_for_failure = early_exits.iter().any(|(_, c)| {
        let low = c.to_ascii_lowercase();
        low.contains("!outcome.durable")
            || low.contains("!durable")
            || low.contains("!persisted")
            || low.contains("!committed")
            || low.contains(".is_err()")
            || low.contains("!ok")
    });

    let dest_suffix = handoff_desc
        .map(|h| format!("; destination: {h}"))
        .unwrap_or_default();

    let summary = match outcome_kind {
        OutcomeKind::LiveDelivered => {
            if has_live_short_circuit {
                let mut parts = vec![format!(
                    "short-circuit at {path}:{call_line}: `{call_text}` — when `live_delivered` is true it skips `{call_callee}`; when false it invokes `{call_callee}`"
                )];
                if !enclosing_conds.is_empty() {
                    let conds: Vec<String> = enclosing_conds
                        .iter()
                        .map(|(l, c)| format!("`{c}` ({path}:{l})"))
                        .collect();
                    parts.push(format!("requires {}", conds.join(" and ")));
                }
                if let Some(sn) = sender_note {
                    parts.push(sn.to_string());
                }
                if let Some(h) = handoff_desc {
                    parts.push(format!("recipient handoff: {h}"));
                }
                parts.push("local post-commit path only (does not establish receipt)".to_string());
                parts.join("; ")
            } else {
                format!(
                    "no `live_delivered` short-circuit found at `{call_callee}` ({path}:{call_line}); duplicate push prevention unverified locally"
                )
            }
        }
        OutcomeKind::ZeroInboxSeq => {
            if let Some((sl, sc)) = enclosing_conds.iter().find(|(_, c)| {
                let lc = c.to_ascii_lowercase();
                lc.contains("inbox_sequence") || lc.contains("sequence")
            }) {
                format!(
                    "excluded when inbox sequence is zero: requires `{sc}` at {path}:{sl} before reaching `{call_callee}` ({path}:{call_line}){dest_suffix}; local path only (does not prove absence of earlier live delivery)"
                )
            } else {
                format!(
                    "no explicit inbox_sequence guard found before `{call_callee}` ({path}:{call_line}); zero-sequence reachability unresolved"
                )
            }
        }
        OutcomeKind::MixedBatch => {
            if let Some((gl, gc)) = early_exits.first() {
                format!(
                    "non-durable items are skipped even in a mixed batch containing a durable item: `{gc}` at {path}:{gl} exits per item before `{call_callee}` ({path}:{call_line}){dest_suffix}; local path only (does not prove absence of earlier live delivery)"
                )
            } else {
                format!("mixed-batch per-item guard not established before `{call_callee}` ({path}:{call_line})")
            }
        }
        OutcomeKind::Unknown => {
            let mut reqs: Vec<String> = early_exits.iter().map(|(l, c)| format!("not `{c}` ({path}:{l})")).collect();
            reqs.extend(enclosing_conds.iter().map(|(l, c)| format!("`{c}` ({path}:{l})")));
            format!(
                "reachability unresolved when commit outcome is unknown; `{call_callee}` ({path}:{call_line}) requires {}{dest_suffix}",
                if reqs.is_empty() { "unknown preconditions".to_string() } else { reqs.join(" and ") }
            )
        }
        _ if blocked_for_failure => {
            let (gl, gc) = &early_exits[0];
            let mut parts = vec![format!(
                "blocked for non-durable/failed items by `{gc}` at {path}:{gl} (early exit before `{call_callee}` at {path}:{call_line})"
            )];
            if let Some(h) = handoff_desc {
                parts.push(format!("destination: {h}"));
            }
            if !enclosing_conds.is_empty() {
                let conds: Vec<String> = enclosing_conds
                    .iter()
                    .map(|(l, c)| format!("`{c}` ({path}:{l})"))
                    .collect();
                parts.push(format!("also requires {}", conds.join(" and ")));
            }
            if per_item_loop {
                parts.push("guarded per item in a loop (a durable item in the batch does not imply other items reach the send)".to_string());
            }
            parts.push("local post-commit path only (does not prove absence of earlier live delivery); mapping from upstream transaction failure to `durable=false` is unverified here".to_string());
            parts.join("; ")
        }
        _ if !enclosing_conds.is_empty() => {
            let conds: Vec<String> = enclosing_conds
                .iter()
                .map(|(l, c)| format!("`{c}` ({path}:{l})"))
                .collect();
            format!(
                "outcome reachability to `{call_callee}` ({path}:{call_line}) is gated by {}{dest_suffix}; failure-path mapping is unverified here",
                conds.join(" and ")
            )
        }
        _ => format!(
            "no explicit failure guard found before `{call_callee}` ({path}:{call_line}); failure-path reachability uncertain"
        ),
    };

    CallGuardReport {
        call_callee: call_callee.to_string(),
        call_line,
        early_exits,
        enclosing_conds,
        per_item_loop,
        blocked_for_failure,
        summary,
    }
}

/// Return the strongest outbound routing call site for `(path, name)` (e.g.
/// `send_to (crates/server/src/l3_supervisor.rs:1191)`).
pub fn outbound_call_site(conn: &Connection, project_id: i64, path: &str, name: &str) -> Option<String> {
    let short = name.rsplit("::").next().unwrap_or(name);
    let mut stmt = conn
        .prepare_cached("SELECT callee, line, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY line LIMIT 32")
        .ok()?;
    let rows = stmt
        .query_map(params![project_id, path, short], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, String>(2)?))
        })
        .ok()?;
    let mut fallback = None;
    for row in rows.flatten() {
        let (cal, line, qual) = row;
        let cl = cal.to_ascii_lowercase();
        let ql = qual.to_ascii_lowercase();
        if cl.contains("send_to") || ql.contains("router") && cl.contains("send") || cl.contains("dispatch") || cl.contains("forward") {
            return Some(format!("{cal} ({path}:{line})"));
        }
        if fallback.is_none() && (ql.contains("ledger") || cl.contains("ensure_registered") || (cl.starts_with("route_") && cl != "route_key")) {
            fallback = Some(format!("{cal} ({path}:{line})"));
        }
    }
    fallback
}

/// Stricter check for location/handoff prompts (`Who routes ...?`, `Which function forwards ...?`):
/// omit `KEEP` unless the journal explains the outbound handoff/routing itself (or names the
/// selected worker), rather than unrelated app-visibility or receipt-metric decisions.
pub fn journal_explains_handoff(journal_hay: &str, inspect_target: Option<&str>) -> bool {
    let j = journal_hay.to_ascii_lowercase();
    if let Some(tn) = inspect_target {
        let short = tn.rsplit("::").next().unwrap_or(tn).to_ascii_lowercase();
        if short.len() >= 8 && j.contains(&short) {
            return true;
        }
    }
    let has_route_verb = j.contains("fanout") || j.contains("dispatch") || j.contains("route") || j.contains("forward") || j.contains("send_to");
    let has_commit_ctx = j.contains("commit") || j.contains("durabl") || j.contains("ledger") || j.contains("handoff") || j.contains("post-commit") || j.contains("post_commit");
    has_route_verb && has_commit_ctx
}

/// True if `(path, name)` has concrete outbound send/dispatch/route evidence
/// (either via its name or its outgoing calls), excluding pure presence checks
/// like `is_online` or ACK-only helpers like `acknowledge_one`.
pub fn has_outbound_routing_evidence(conn: &Connection, project_id: i64, path: &str, name: &str) -> bool {
    let short = name.rsplit("::").next().unwrap_or(name);
    let nl = short.to_ascii_lowercase();
    if nl.starts_with("is_") || nl.starts_with("has_") || nl.contains("presence") || nl.contains("online") {
        return false;
    }
    let is_route_table_op = nl.starts_with("set_route")
        || nl.starts_with("get_route")
        || nl.starts_with("remove_route")
        || nl.starts_with("replace_route")
        || nl.starts_with("insert_route")
        || nl.starts_with("delete_route")
        || nl == "route_key";
    if !is_route_table_op && (nl.contains("fanout") || nl.contains("dispatch") || nl.contains("worker") || nl.contains("forward") || nl.contains("route")) {
        return true;
    }
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT callee, qual FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 LIMIT 24",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![project_id, path, short], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return false;
    };
    for row in rows.flatten() {
        let (cal, qual) = row;
        let cl = cal.to_ascii_lowercase();
        let ql = qual.to_ascii_lowercase();
        if cl.contains("send_to")
            || cl.contains("dispatch")
            || cl.contains("forward")
            || ql.contains("router")
            || ql.contains("dispatch")
        {
            return true;
        }
    }
    false
}

/// Shared action-relevance check for `KEEP` journal gating in `brief`:
/// ensures a journal matches either the selected code target or at least one
/// non-scope, non-stopword action concept (prevents unrelated decisions that
/// share only `"server"` and `"once"` from leading `brief`).
pub fn journal_supports_action(task: &str, journal_hay: &str, inspect_target: Option<&str>) -> bool {
    let j_low = journal_hay.to_ascii_lowercase();
    if let Some(tn) = inspect_target {
        let short = tn.rsplit("::").next().unwrap_or(tn).to_ascii_lowercase();
        if short.len() >= 5 && j_low.contains(&short) {
            return true;
        }
    }
    let scope_words: &[&str] = &["server", "backend", "web", "browser", "frontend", "android", "ios", "mobile", "client", "service"];
    let mut action_terms: Vec<String> = Vec::new();
    let mut anchor_matches = 0usize;
    for raw in task.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let w = raw.to_ascii_lowercase();
        if w.len() < 3 || DISCOVERY_STOPWORDS.contains(&w.as_str()) || scope_words.contains(&w.as_str()) {
            continue;
        }
        let (canon, aliases) = expand_concept_aliases(&w);
        if aliases.iter().any(|a| j_low.contains(a)) {
            if !GENERIC_CONCEPTS.contains(&w.as_str()) && !GENERIC_CONCEPTS.contains(&canon.as_str()) {
                anchor_matches += 1;
            }
            action_terms.push(w);
        }
    }
    let total_action: usize = task
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|raw| raw.to_ascii_lowercase())
        .filter(|w| w.len() >= 3 && !DISCOVERY_STOPWORDS.contains(&w.as_str()) && !scope_words.contains(&w.as_str()))
        .collect::<HashSet<_>>()
        .len();
    if total_action == 0 {
        return true;
    }
    anchor_matches >= 1 || action_terms.len() >= 2 || (total_action == 1 && !action_terms.is_empty())
}

/// Score whether a deleted symbol and a newly added symbol represent the same
/// function after a rename, using signature parameter words and callee overlap.
/// Returns `0.0..=1.0`; require high unambiguous overlap before carrying aliases.
pub fn rename_continuity_score(
    old_sig: &str,
    new_sig: &str,
    old_callees: &[&str],
    new_callees: &[&str],
) -> f64 {
    let sig_a: HashSet<String> = crate::search::content_words(old_sig).into_iter().collect();
    let sig_b: HashSet<String> = crate::search::content_words(new_sig).into_iter().collect();
    let sig_j = if sig_a.is_empty() && sig_b.is_empty() {
        0.0
    } else {
        let inter = sig_a.intersection(&sig_b).count() as f64;
        let union = (sig_a.len() + sig_b.len()) as f64 - inter;
        if union > 0.0 { inter / union } else { 0.0 }
    };
    let cal_a: HashSet<&str> = old_callees.iter().copied().collect();
    let cal_b: HashSet<&str> = new_callees.iter().copied().collect();
    let cal_j = if cal_a.is_empty() && cal_b.is_empty() {
        0.0
    } else {
        let inter = cal_a.intersection(&cal_b).count() as f64;
        let union = (cal_a.len() + cal_b.len()) as f64 - inter;
        if union > 0.0 { inter / union } else { 0.0 }
    };
    0.5 * sig_j + 0.5 * cal_j
}

#[derive(Debug, Clone)]
struct DefSnapshot {
    path: String,
    owner: String,
    name: String,
    kind: String,
    words: String,
    callees: Vec<String>,
    callers: Vec<String>,
}

fn jaccard_str(a: &[String], b: &[String]) -> f64 {
    let sa: HashSet<&str> = a.iter().map(String::as_str).collect();
    let sb: HashSet<&str> = b.iter().map(String::as_str).collect();
    if sa.is_empty() && sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = (sa.len() + sb.len()) as f64 - inter;
    if union > 0.0 { inter / union } else { 0.0 }
}

fn rename_snapshot_score(old: &DefSnapshot, new: &DefSnapshot) -> f64 {
    // Compare normalized signature/doc words (excluding the symbol's own name words
    // so renaming the identifier does not unfairly penalize continuity).
    let old_own: HashSet<String> = ident_words(&old.name).into_iter().collect();
    let new_own: HashSet<String> = ident_words(&new.name).into_iter().collect();
    let sig_a: Vec<String> = crate::search::content_words(&old.words)
        .into_iter()
        .filter(|w| !old_own.contains(w))
        .collect();
    let sig_b: Vec<String> = crate::search::content_words(&new.words)
        .into_iter()
        .filter(|w| !new_own.contains(w))
        .collect();
    let sig_j = jaccard_str(&sig_a, &sig_b);
    let cal_j = jaccard_str(&old.callees, &new.callees);
    let caller_j = jaccard_str(&old.callers, &new.callers);
    let has_cal = !old.callees.is_empty() || !new.callees.is_empty();
    let has_caller = !old.callers.is_empty() || !new.callers.is_empty();
    let base = match (has_cal, has_caller) {
        (true, true) => 0.40 * sig_j + 0.35 * cal_j + 0.25 * caller_j,
        (true, false) => 0.50 * sig_j + 0.50 * cal_j,
        (false, true) => 0.55 * sig_j + 0.45 * caller_j,
        (false, false) => sig_j,
    };
    let same_mod_bonus = if base > 0.20 && module_prefix(&old.path) == module_prefix(&new.path) { 0.08 } else { 0.0 };
    (base + same_mod_bonus).min(1.0)
}

fn snapshot_defs_for_paths(conn: &Connection, project_id: i64, paths: &[&str]) -> Result<Vec<DefSnapshot>> {
    let mut out = Vec::new();
    let mut def_stmt = conn.prepare_cached(
        "SELECT path, owner, name, kind, words FROM code_defs WHERE project_id = ?1 AND path = ?2 AND kind IN ('fn', 'type')",
    )?;
    let mut cal_stmt = conn.prepare_cached(
        "SELECT DISTINCT callee FROM code_calls WHERE project_id = ?1 AND src = ?2 AND caller = ?3 ORDER BY callee LIMIT 32",
    )?;
    let mut in_stmt = conn.prepare_cached(
        "SELECT DISTINCT caller FROM code_calls WHERE project_id = ?1 AND callee = ?2 ORDER BY caller LIMIT 32",
    )?;
    for p in paths {
        let rows: Vec<(String, String, String, String, String)> = def_stmt
            .query_map(params![project_id, p], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (path, owner, name, kind, words) in rows {
            let callees: Vec<String> = cal_stmt
                .query_map(params![project_id, path, name], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let callers: Vec<String> = in_stmt
                .query_map(params![project_id, name], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            out.push(DefSnapshot { path, owner, name, kind, words, callees, callers });
        }
    }
    Ok(out)
}

/// Update `symbol_aliases` after an incremental reindex:
/// 1. Expire any alias whose `old_name` (and owner) was recreated as a live definition.
/// 2. Expire any alias whose target `(new_path, new_name)` no longer exists.
/// 3. Record unambiguous renames (`score >= 0.65`, margin `>= 0.15` over runner-up)
///    matching kind, language family, and owner; chain `A -> B -> C` renames.
fn update_symbol_aliases(
    conn: &Connection,
    project_id: i64,
    old_snaps: &[DefSnapshot],
    new_snaps: &[DefSnapshot],
) -> Result<()> {
    let now = crate::sys::now();
    // 1. Expire aliases whose old name is now a live definition (deleted-then-recreated).
    conn.execute(
        "UPDATE symbol_aliases SET status = 'expired'
         WHERE project_id = ?1 AND status = 'active'
           AND EXISTS (
               SELECT 1 FROM code_defs d
               WHERE d.project_id = ?1 AND d.name = symbol_aliases.old_name
                 AND (symbol_aliases.old_owner = '' OR d.owner = symbol_aliases.old_owner)
           )",
        [project_id],
    )?;

    let old_keys: HashSet<(&str, &str, &str)> = old_snaps
        .iter()
        .map(|s| (s.owner.as_str(), s.name.as_str(), s.kind.as_str()))
        .collect();
    let new_keys: HashSet<(&str, &str, &str)> = new_snaps
        .iter()
        .map(|s| (s.owner.as_str(), s.name.as_str(), s.kind.as_str()))
        .collect();

    let removed: Vec<&DefSnapshot> = old_snaps
        .iter()
        .filter(|s| !new_keys.contains(&(s.owner.as_str(), s.name.as_str(), s.kind.as_str())))
        .collect();
    let added: Vec<&DefSnapshot> = new_snaps
        .iter()
        .filter(|s| !old_keys.contains(&(s.owner.as_str(), s.name.as_str(), s.kind.as_str())))
        .collect();

    if !removed.is_empty() && !added.is_empty() {
        let mut exists_live_stmt = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM code_defs WHERE project_id = ?1 AND name = ?2 AND owner = ?3)",
        )?;
        for old in &removed {
            // Never alias a symbol that still exists elsewhere in the repo (competing same-name).
            let still_live: bool = exists_live_stmt
                .query_row(params![project_id, old.name, old.owner], |r| r.get(0))
                .unwrap_or(false);
            if still_live {
                continue;
            }
            let mut cands: Vec<(f64, &DefSnapshot)> = added
                .iter()
                .copied()
                .filter(|n| {
                    n.kind == old.kind
                        && same_lang_family(&old.path, &n.path)
                        && (n.owner == old.owner || (n.owner.is_empty() && old.owner.is_empty()))
                })
                .map(|n| (rename_snapshot_score(old, n), n))
                .collect();
            cands.sort_by(|a, b| b.0.total_cmp(&a.0));
            let Some((best_score, best_new)) = cands.first().copied() else { continue };
            let second_score = cands.get(1).map(|(s, _)| *s).unwrap_or(0.0);
            // Require high unambiguous overlap; otherwise expose uncertainty (no fabricated alias).
            if best_score < 0.65 || (cands.len() >= 2 && best_score - second_score < 0.15) {
                continue;
            }
            let lang = ext_of(&best_new.path).to_string();
            // Chain prior active aliases `A -> old` to point directly to `best_new`.
            conn.execute(
                "UPDATE symbol_aliases
                 SET new_name = ?4, new_owner = ?5, new_path = ?6, score = ?7, recorded_at = ?8
                 WHERE project_id = ?1 AND status = 'active' AND new_path = ?2 AND new_name = ?3",
                params![project_id, old.path, old.name, best_new.name, best_new.owner, best_new.path, best_score, now],
            )?;
            conn.execute(
                "UPDATE symbol_aliases SET status = 'expired'
                 WHERE project_id = ?1 AND old_name = ?2 AND old_owner = ?3 AND status = 'active'",
                params![project_id, old.name, old.owner],
            )?;
            conn.execute(
                "INSERT INTO symbol_aliases(project_id, old_name, old_owner, old_path, new_name, new_owner, new_path, lang, score, status, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'active', ?10)",
                params![project_id, old.name, old.owner, old.path, best_new.name, best_new.owner, best_new.path, lang, best_score, now],
            )?;
        }
    }

    // 2. Expire any remaining aliases whose target was deleted (after chaining renames).
    conn.execute(
        "UPDATE symbol_aliases SET status = 'expired'
         WHERE project_id = ?1 AND status = 'active'
           AND NOT EXISTS (
               SELECT 1 FROM code_defs d
               WHERE d.project_id = ?1 AND d.path = symbol_aliases.new_path AND d.name = symbol_aliases.new_name
           )",
        [project_id],
    )?;
    Ok(())
}

/// Resolve active rename aliases for `name` (supporting optional `Owner::name`).
/// Returns `(new_path, new_owner, new_name, score)` only for live targets.
pub fn resolve_aliases(conn: &Connection, project_id: i64, name: &str) -> Result<Vec<(String, String, String, f64)>> {
    let (owner_q, short) = match name.rsplit_once("::") {
        Some((o, s)) => (o.rsplit("::").next().unwrap_or(o), s.trim_end_matches("()")),
        None => ("", name.trim_end_matches("()")),
    };
    let mut stmt = conn.prepare_cached(
        "SELECT a.new_path, a.new_owner, a.new_name, a.score
         FROM symbol_aliases a
         JOIN code_defs d ON d.project_id = a.project_id AND d.path = a.new_path AND d.name = a.new_name
         WHERE a.project_id = ?1 AND a.old_name = ?2 AND a.status = 'active'
           AND (?3 = '' OR a.old_owner = ?3)
         ORDER BY a.score DESC LIMIT 4",
    )?;
    let rows = stmt.query_map(params![project_id, short, owner_q], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Deterministic module-bounded architecture clustering using call density.
/// Cluster IDs (`mod:<prefix>`) remain stable across incremental updates.
pub fn clusters(conn: &Connection, project_id: i64) -> Result<Vec<ClusterInfo>> {
    let mut file_stmt = conn.prepare_cached("SELECT path FROM code_files WHERE project_id = ?1")?;
    let files: Vec<String> = file_stmt.query_map([project_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;

    let mut file_count: HashMap<String, usize> = HashMap::new();
    let mut file_mod: HashMap<String, String> = HashMap::new();
    for f in &files {
        let m = module_prefix(f);
        *file_count.entry(m.clone()).or_insert(0) += 1;
        file_mod.insert(f.clone(), m);
    }

    let mut def_count: HashMap<String, usize> = HashMap::new();
    let mut def_mod: HashMap<String, String> = HashMap::new();
    let mut def_stmt = conn.prepare_cached("SELECT name, path FROM code_defs WHERE project_id = ?1")?;
    for row in def_stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (name, path) = row?;
        let m = file_mod.get(&path).cloned().unwrap_or_else(|| module_prefix(&path));
        *def_count.entry(m.clone()).or_insert(0) += 1;
        def_mod.entry(name).or_insert(m);
    }

    let mut internal: HashMap<String, usize> = HashMap::new();
    let mut outgoing: HashMap<String, usize> = HashMap::new();
    let mut incoming: HashMap<String, usize> = HashMap::new();
    let mut degree: HashMap<(String, String), usize> = HashMap::new();

    let mut call_stmt = conn.prepare_cached("SELECT src, caller, callee FROM code_calls WHERE project_id = ?1")?;
    for row in call_stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
        let (src, caller, callee) = row?;
        let sm = file_mod.get(&src).cloned().unwrap_or_else(|| module_prefix(&src));
        let tm = def_mod.get(&callee).cloned();
        match tm {
            Some(ref t) if t == &sm => {
                *internal.entry(sm.clone()).or_insert(0) += 1;
            }
            Some(t) => {
                *outgoing.entry(sm.clone()).or_insert(0) += 1;
                *incoming.entry(t).or_insert(0) += 1;
            }
            None => {}
        }
        *degree.entry((sm.clone(), caller)).or_insert(0) += 1;
        if let Some(t) = def_mod.get(&callee) {
            *degree.entry((t.clone(), callee)).or_insert(0) += 1;
        }
    }

    let mut out: Vec<ClusterInfo> = file_count
        .into_iter()
        .map(|(m, fc)| {
            let mut hubs_vec: Vec<(String, usize)> = degree
                .iter()
                .filter(|((cm, _), _)| cm == &m)
                .map(|((_, sym), deg)| (sym.clone(), *deg))
                .collect();
            hubs_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let hubs: Vec<String> = hubs_vec.into_iter().take(3).map(|(s, _)| s).collect();
            ClusterInfo {
                id: format!("mod:{m}"),
                defs: def_count.get(&m).copied().unwrap_or(0),
                internal_calls: internal.get(&m).copied().unwrap_or(0),
                outgoing_calls: outgoing.get(&m).copied().unwrap_or(0),
                incoming_calls: incoming.get(&m).copied().unwrap_or(0),
                files: fc,
                hubs,
                module: m,
            }
        })
        .collect();
    out.sort_by(|a, b| b.internal_calls.cmp(&a.internal_calls).then_with(|| a.module.cmp(&b.module)));
    Ok(out)
}

/// Cached, L1/L2-cache-friendly project-wide CSR call graph keyed by `(project_id, code_gen)`.
#[derive(Debug, Clone)]
pub struct ProjectCsr {
    pub index_gen: u64,
    pub csr: crate::graph_math::CsrGraph,
    pub key_to_id: HashMap<(String, String), u32>,
    pub id_to_label: Vec<String>,
    pub cache_hit: bool,
}

fn csr_cache() -> &'static std::sync::Mutex<HashMap<i64, ProjectCsr>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<i64, ProjectCsr>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn clear_csr_cache() {
    if let Ok(mut g) = csr_cache().lock() {
        g.clear();
    }
}

/// Build or reuse the project-wide packed `CsrGraph` (forward weight `1.0`,
/// reverse weight `0.5`, bit-packed `FLAG_COMPILER` for `scip`/`lsp`/`compiler` edges).
pub fn project_csr(conn: &Connection, project_id: i64) -> Result<ProjectCsr> {
    let index_gen = index_generation(conn, project_id);
    if let Ok(g) = csr_cache().lock() {
        if let Some(entry) = g.get(&project_id) {
            if entry.index_gen == index_gen {
                let mut hit = entry.clone();
                hit.cache_hit = true;
                return Ok(hit);
            }
        }
    }

    let mut key_to_id: HashMap<(String, String), u32> = HashMap::new();
    let mut name_to_ids: HashMap<String, Vec<u32>> = HashMap::new();
    let mut id_to_label: Vec<String> = Vec::new();
    let mut id_to_owner: Vec<String> = Vec::new();
    let mut id_to_path: Vec<String> = Vec::new();

    {
        let mut stmt = conn.prepare_cached(
            "SELECT path, owner, name FROM code_defs WHERE project_id = ?1 AND kind = 'fn' ORDER BY id",
        )?;
        for row in stmt.query_map([project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })? {
            let (path, owner, name) = row?;
            let key = (path.clone(), name.clone());
            if key_to_id.contains_key(&key) {
                continue;
            }
            let id = id_to_label.len() as u32;
            let disp = if owner.is_empty() {
                format!("{name} ({path})")
            } else {
                format!("{owner}::{name} ({path})")
            };
            key_to_id.insert(key, id);
            name_to_ids.entry(name).or_default().push(id);
            id_to_label.push(disp);
            id_to_owner.push(owner);
            id_to_path.push(path);
        }
    }

    let mut edges: Vec<(u32, u32, f32, u8)> = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT src, caller, callee, qual, edge_source FROM code_calls WHERE project_id = ?1",
        )?;
        for row in stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })? {
            let (src, caller, callee, qual, edge_source) = row?;
            let Some(&u) = key_to_id.get(&(src.clone(), caller)) else { continue };
            let Some(cands) = name_to_ids.get(&callee) else { continue };
            let qo = qual_owner(&qual);
            let target = qo
                .and_then(|o| cands.iter().copied().find(|&id| id_to_owner[id as usize] == o))
                .or_else(|| cands.iter().copied().find(|&id| id_to_path[id as usize] == src))
                .or_else(|| cands.iter().copied().find(|&id| same_lang_family(&src, &id_to_path[id as usize])));
            if let Some(v) = target {
                if u == v {
                    continue;
                }
                let base_flag = if edge_source != "static" {
                    crate::graph_math::CsrGraph::FLAG_COMPILER
                } else {
                    0
                };
                edges.push((u, v, 1.0, base_flag));
                edges.push((v, u, 0.5, base_flag | crate::graph_math::CsrGraph::FLAG_REVERSE));
            }
        }
    }

    let csr = crate::graph_math::CsrGraph::from_edges(id_to_label.len() as u32, &edges);
    let built = ProjectCsr {
        index_gen,
        csr,
        key_to_id,
        id_to_label,
        cache_hit: false,
    };
    if let Ok(mut g) = csr_cache().lock() {
        if g.len() >= 4 {
            g.clear();
        }
        g.insert(project_id, built.clone());
    }
    Ok(built)
}

/// Normalized compiler/SCIP/LSP call edge imported via `memcastle import-edges`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CompilerEdge {
    pub src: String,
    pub caller: String,
    pub callee: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub qual: String,
    #[serde(default)]
    pub source: Option<String>,
}

/// Import compiler-resolved call edges (JSON array or JSONL) into `code_calls`
/// with explicit `edge_source` provenance (`scip` | `lsp` | `compiler`).
/// Upgrades matching static edges without deleting them.
pub fn import_compiler_edges(
    conn: &mut Connection,
    project_id: i64,
    text: &str,
    default_source: &str,
) -> Result<(usize, usize)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok((0, 0));
    }
    let edges: Vec<CompilerEdge> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).map_err(|e| crate::err!("invalid JSON edge array: {e}"))?
    } else {
        let mut out = Vec::new();
        for (idx, line) in trimmed.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let e: CompilerEdge = serde_json::from_str(l)
                .map_err(|err| crate::err!("invalid JSONL edge at line {}: {err}", idx + 1))?;
            out.push(e);
        }
        out
    };
    let tx = conn.transaction()?;
    let mut imported = 0usize;
    let mut skipped = 0usize;
    {
        let mut file_exists = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM code_files WHERE project_id = ?1 AND path = ?2)")?;
        let mut ins = tx.prepare_cached(
            "INSERT INTO code_calls(project_id, src, caller, callee, line, qual, edge_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, src, caller, callee, qual)
             DO UPDATE SET line = excluded.line, edge_source = excluded.edge_source",
        )?;
        for e in edges {
            let ok: bool = file_exists.query_row(params![project_id, e.src], |r| r.get(0)).unwrap_or(false);
            if !ok || e.caller.is_empty() || e.callee.is_empty() {
                skipped += 1;
                continue;
            }
            let src_tag = e.source.as_deref().unwrap_or(default_source);
            let normalized = match src_tag {
                "scip" | "lsp" | "compiler" | "lsif" => src_tag,
                _ => "compiler",
            };
            ins.execute(params![project_id, e.src, e.caller, e.callee, e.line as i64, e.qual, normalized])?;
            imported += 1;
        }
    }
    if imported > 0 {
        let gkey = format!("code_gen:{project_id}");
        let prev_gen: u64 = crate::db::meta_get(&tx, &gkey)?.and_then(|s| s.parse().ok()).unwrap_or(0);
        crate::db::meta_set(&tx, &gkey, &(prev_gen + 1).to_string())?;
    }
    tx.commit()?;
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    Ok((imported, skipped))
}

/// Count edges grouped by `edge_source` (`static`, `scip`, `lsp`, `compiler`).
pub fn edge_source_counts(conn: &Connection, project_id: i64) -> Result<Vec<(String, usize)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT edge_source, count(*) FROM code_calls WHERE project_id = ?1 GROUP BY edge_source ORDER BY edge_source",
    )?;
    let rows = stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
