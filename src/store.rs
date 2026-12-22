//! Save, forget, status and reindex. The note text is the only source of
//! truth; chunks and vectors are derived here and can always be rebuilt.

use crate::chunk;
use crate::embed::{self, Embedder, Space};
use crate::project::Project;
use crate::{err, secrets, sys, Result};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Unchanged,
    Added,
    Updated,
}

pub struct SaveOptions<'a> {
    pub source: &'a str,
    pub force: bool,
}

/// Saves one note. Unchanged content is skipped by hash. When the content
/// changed, the old chunks are replaced; vectors of chunks whose text did not
/// change are carried over so the model only sees new text.
pub fn save_note(
    conn: &mut Connection,
    project: &Project,
    rel_path: &str,
    content: &str,
    opts: &SaveOptions,
) -> Result<SaveOutcome> {
    if !opts.force {
        if secrets::suspicious_name(rel_path) {
            return Err(err!("{rel_path}: looks like a secrets file; pass --force to save it"));
        }
        if let Some(what) = secrets::suspicious_content(content) {
            return Err(err!("{rel_path}: contains what looks like a {what}; pass --force to save it"));
        }
    }
    let hash = Sha256::digest(content.as_bytes()).to_vec();
    let existing: Option<(i64, Vec<u8>, Option<i64>)> = conn
        .query_row(
            "SELECT id, content_hash, deleted_at FROM notes WHERE project_id = ?1 AND path = ?2",
            params![project.id, rel_path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((_, old_hash, None)) = &existing {
        if *old_hash == hash {
            return Ok(SaveOutcome::Unchanged);
        }
    }
    // Validate dated decision notes before ANY database/index mutation so an
    // invalid edit never replaces a valid indexed decision (and `--force` only
    // overrides secret detection, never structural journal validation).
    let source_scoped = crate::draft::is_source_scoped(conn, project.id, rel_path);
    let val_issues = crate::validate::validate_save(Some(conn), project.id, rel_path, content, source_scoped);
    if !val_issues.is_empty() {
        return Err(err!("{}", crate::validate::format_blocking(&val_issues)));
    }
    let fallback = Path::new(rel_path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let title = chunk::title_of(content, &fallback);
    let fm = chunk::frontmatter(content);
    let supersedes = chunk::supersedes(content).map(|t| crate::graph::resolve_note_ref(rel_path, &t));
    let author = chunk::author(content);
    let dated = chunk::dated(content);
    let source = author.as_deref().unwrap_or(opts.source);
    let note_slug = fm.id.as_deref().unwrap_or("");
    let status = fm.status.as_deref().unwrap_or("");
    let scope = fm.scope.as_deref().unwrap_or("");
    let invariant = fm.invariant.as_deref().unwrap_or("");
    let tests_json = serde_json::to_string(&fm.tests).unwrap_or_else(|_| "[]".to_string());
    let evidence_json = serde_json::to_string(&fm.evidence).unwrap_or_else(|_| "[]".to_string());
    let meta_json = if fm.is_empty() { "{}".to_string() } else { serde_json::to_string(&fm).unwrap_or_else(|_| "{}".to_string()) };
    let words = content.split_whitespace().count();
    if words > crate::limits::NOTE_MAX_WORDS {
        eprintln!("memorycastle: {rel_path}: {words} words; split it into notes of one decision each so search returns the answer, not a document");
    }
    for w in lint(content) {
        eprintln!("memorycastle: {rel_path}: {w}");
    }
    if chunk::dated(content).is_some() {
        let missing = files_missing_from_note(conn, project.id, rel_path, content)?;
        if !missing.is_empty() {
            eprintln!("memorycastle: {rel_path}: `Files:` does not name {} edited this session; add what this task touched", missing.join(", "));
        }
    }
    let chunks = chunk::split(content);
    let now = sys::now();
    let active = embed::active_space(conn)?;

    let tx = conn.transaction()?;
    let (note_id, outcome) = match existing {
        Some((id, _, _)) => {
            tx.execute(
                "UPDATE notes SET title = ?1, content = ?2, content_hash = ?3, source = ?4, saved_at = ?5, deleted_at = NULL, supersedes = ?7, dated = ?8, note_slug = ?9, status = ?10, scope = ?11, invariant = ?12, tests_json = ?13, evidence_json = ?14, meta_json = ?15 WHERE id = ?6",
                params![title, content, hash, source, now, id, supersedes, dated, note_slug, status, scope, invariant, tests_json, evidence_json, meta_json],
            )?;
            (id, SaveOutcome::Updated)
        }
        None => {
            tx.execute(
                "INSERT INTO notes(project_id, path, title, content, content_hash, source, saved_at, deleted_at, supersedes, dated, note_slug, status, scope, invariant, tests_json, evidence_json, meta_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![project.id, rel_path, title, content, hash, source, now, supersedes, dated, note_slug, status, scope, invariant, tests_json, evidence_json, meta_json],
            )?;
            (tx.last_insert_rowid(), SaveOutcome::Added)
        }
    };

    crate::graph::store_links(&tx, note_id, project.id, rel_path, content)?;

    // Supersession works in either save order: mark the note this one replaces,
    // and take over any claim an already-saved note makes on this path.
    tx.execute(
        "UPDATE notes SET superseded_by = NULL WHERE project_id = ?1 AND superseded_by = ?2",
        params![project.id, rel_path],
    )?;
    if let Some(target) = &supersedes {
        tx.execute(
            "UPDATE notes SET superseded_by = ?3 WHERE project_id = ?1 AND path = ?2",
            params![project.id, target, rel_path],
        )?;
    }
    tx.execute(
        "UPDATE notes SET superseded_by = (SELECT path FROM notes n2 WHERE n2.project_id = ?1 AND n2.supersedes = ?2 AND n2.deleted_at IS NULL ORDER BY n2.saved_at DESC LIMIT 1)
         WHERE id = ?3",
        params![project.id, rel_path, note_id],
    )?;

    // Keep vectors of unchanged chunk text: text -> vec blob.
    let mut kept: HashMap<String, Vec<u8>> = HashMap::new();
    if let (Some(space), SaveOutcome::Updated) = (&active, outcome) {
        let mut stmt = tx.prepare_cached(
            "SELECT c.heading_path, c.text, v.vec FROM chunks c JOIN vectors v ON v.chunk_id = c.id
             WHERE c.note_id = ?1 AND v.space_id = ?2",
        )?;
        for row in stmt.query_map(params![note_id, space.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
        })? {
            let (h, t, v) = row?;
            kept.insert(chunk_key(&h, &t), v);
        }
    }
    tx.execute("DELETE FROM chunks WHERE note_id = ?1", [note_id])?;
    write_sections(&tx, note_id, content)?;
    crate::search::invalidate_bits(&tx, project.id)?;
    {
        let mut ins = tx.prepare_cached(
            "INSERT INTO chunks(note_id, project_id, ordinal, heading_path, text, text_indexed, line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut ins_vec = tx.prepare_cached(
            "INSERT INTO vectors(chunk_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (i, c) in chunks.iter().enumerate() {
            let indexed = chunk::index_text(&c.text);
            ins.execute(params![note_id, project.id, i as i64, c.heading_path, c.text, indexed, c.line, c.end])?;
            if let Some(space) = &active {
                if let Some(v) = kept.get(&chunk_key(&c.heading_path, &c.text)) {
                    let chunk_id = tx.last_insert_rowid();
                    ins_vec.execute(params![chunk_id, space.id, project.id, v])?;
                }
            }
        }
    }
    tx.commit()?;
    crate::draft::clear_source_scoped(conn, project.id, rel_path);
    Ok(outcome)
}

fn chunk_key(heading: &str, text: &str) -> String {
    let mut k = String::with_capacity(heading.len() + text.len() + 1);
    k.push_str(heading);
    k.push('\u{1f}');
    k.push_str(text);
    k
}

/// Embeds every chunk in `space` that has no vector yet, in batches sorted by
/// length so padding is small. Returns the number embedded.
pub fn embed_missing(
    conn: &mut Connection,
    space: &Space,
    embedder: &mut dyn Embedder,
    project_id: Option<i64>,
) -> Result<usize> {
    if embedder.dims() != space.def.dims {
        return Err(err!("embedder produces {} dims but the space has {}", embedder.dims(), space.def.dims));
    }
    let sql = match project_id {
        Some(_) => "SELECT c.id, c.project_id, c.heading_path, c.text FROM chunks c
                    WHERE c.project_id = ?2 AND NOT EXISTS (SELECT 1 FROM vectors v WHERE v.chunk_id = c.id AND v.space_id = ?1)",
        None => "SELECT c.id, c.project_id, c.heading_path, c.text FROM chunks c
                 WHERE NOT EXISTS (SELECT 1 FROM vectors v WHERE v.chunk_id = c.id AND v.space_id = ?1)",
    };
    let mut pending: Vec<(i64, i64, String)> = {
        let mut stmt = conn.prepare(sql)?;
        let map = |r: &rusqlite::Row| -> rusqlite::Result<(i64, i64, String)> {
            let heading: String = r.get(2)?;
            let text: String = r.get(3)?;
            let doc = if crate::embed::static_emb::is_static_space(&space.def) && !heading.is_empty() {
                format!("{heading} {text}")
            } else {
                space.def.doc_text(&heading, &text)
            };
            Ok((r.get(0)?, r.get(1)?, doc))
        };
        let rows = match project_id {
            Some(pid) => stmt.query_map(params![space.id, pid], map)?.collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt.query_map(params![space.id], map)?.collect::<rusqlite::Result<Vec<_>>>()?,
        };
        rows
    };
    if pending.is_empty() {
        return Ok(0);
    }
    // Longest first: the runtime's arena grows to fit the first large batch
    // and every later batch fits inside it, instead of growing step by step.
    pending.sort_by_key(|p| std::cmp::Reverse(p.2.len()));

    // Activations, not weights, set the peak, and batching buys no throughput
    // on the CPU (measured: 200 ms per chunk alone, 190 ms per chunk in a
    // batch of 8). One chunk per call keeps peak RSS close to the query path.
    let dims = space.def.dims;
    let is_static = crate::embed::static_emb::is_static_space(&space.def);
    let batch_sz = embedder.preferred_batch_size().max(crate::limits::EMBED_BATCH);
    let mut floats: Vec<f32> = Vec::with_capacity(dims * batch_sz);
    let mut blob: Vec<u8> = Vec::with_capacity(dims * 2);
    let mut done = 0usize;
    if is_static {
        // Group all static-vector writes into large transactions (up to 4096 rows)
        // and invalidate `vector_bits` once per project instead of once per batch.
        let mut touched_pids = std::collections::HashSet::new();
        for tx_chunk in pending.chunks(4096) {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            {
                let mut ins = tx.prepare_cached(
                    "INSERT OR REPLACE INTO vectors(chunk_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for batch in tx_chunk.chunks(batch_sz) {
                    floats.clear();
                    let texts: Vec<&str> = batch.iter().map(|p| p.2.as_str()).collect();
                    embedder.embed(&texts, &mut floats)?;
                    if floats.len() != texts.len() * dims {
                        return Err(err!("embedder returned {} floats for {} texts", floats.len(), texts.len()));
                    }
                    for (i, (chunk_id, pid, _)) in batch.iter().enumerate() {
                        embed::encode_f16(&floats[i * dims..(i + 1) * dims], &mut blob);
                        ins.execute(params![chunk_id, space.id, pid, blob])?;
                        touched_pids.insert(*pid);
                    }
                    done += batch.len();
                }
            }
            tx.commit()?;
        }
        for pid in touched_pids {
            crate::search::invalidate_bits(conn, pid)?;
        }
    } else {
        for batch in pending.chunks(batch_sz) {
            floats.clear();
            let texts: Vec<&str> = batch.iter().map(|p| p.2.as_str()).collect();
            embedder.embed(&texts, &mut floats)?;
            if floats.len() != texts.len() * dims {
                return Err(err!("embedder returned {} floats for {} texts", floats.len(), texts.len()));
            }
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            {
                let mut ins = tx.prepare_cached(
                    "INSERT OR REPLACE INTO vectors(chunk_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (i, (chunk_id, pid, _)) in batch.iter().enumerate() {
                    embed::encode_f16(&floats[i * dims..(i + 1) * dims], &mut blob);
                    ins.execute(params![chunk_id, space.id, pid, blob])?;
                }
            }
            if let Some((_, pid, _)) = batch.first() {
                crate::search::invalidate_bits(&tx, *pid)?;
            }
            tx.commit()?;
            done += batch.len();
        }
    }
    Ok(done)
}

/// Soft-deletes a note (or hard-deletes with `purge`). Chunks and vectors go
/// either way: they are derived, and dropping them keeps the search path free
/// of a `deleted_at` join. Returns false when no such note exists.
pub fn forget(conn: &mut Connection, project_id: i64, path_or_id: &str, purge: bool) -> Result<bool> {
    let id: Option<i64> = match path_or_id.parse::<i64>() {
        Ok(n) => conn
            .query_row("SELECT id FROM notes WHERE id = ?1 AND project_id = ?2", params![n, project_id], |r| r.get(0))
            .optional()?,
        Err(_) => conn
            .query_row(
                "SELECT id FROM notes WHERE path = ?1 AND project_id = ?2",
                params![path_or_id, project_id],
                |r| r.get(0),
            )
            .optional()?,
    };
    let Some(id) = id else { return Ok(false) };
    let tx = conn.transaction()?;
    if purge {
        tx.execute("DELETE FROM notes WHERE id = ?1", [id])?;
    } else {
        tx.execute("DELETE FROM chunks WHERE note_id = ?1", [id])?;
        crate::search::invalidate_bits(&tx, project_id)?;
        tx.execute("UPDATE notes SET deleted_at = ?1 WHERE id = ?2", params![sys::now(), id])?;
    }
    tx.commit()?;
    Ok(true)
}

/// Removes a whole project's memory in one transaction.
pub fn forget_project(conn: &mut Connection, project_id: i64) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM projects WHERE id = ?1", [project_id])?;
    tx.execute("DELETE FROM vector_bits WHERE project_id = ?1", [project_id])?;
    tx.commit()?;
    Ok(())
}

/// Counts derived rows that still point at `project_id` notes that are
/// deleted, or at nothing. Zero means forgetting left nothing behind.
pub fn verify_clean(conn: &Connection) -> Result<i64> {
    let orphans: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM chunks c JOIN notes n ON n.id = c.note_id WHERE n.deleted_at IS NOT NULL)
              + (SELECT count(*) FROM chunks c WHERE NOT EXISTS (SELECT 1 FROM notes n WHERE n.id = c.note_id))
              + (SELECT count(*) FROM vectors v WHERE NOT EXISTS (SELECT 1 FROM chunks c WHERE c.id = v.chunk_id))
              + (SELECT count(*) FROM chunks_fts f WHERE NOT EXISTS (SELECT 1 FROM chunks c WHERE c.id = f.rowid))",
        [],
        |r| r.get(0),
    )?;
    Ok(orphans)
}

/// Rebuilds chunks from the notes of every live project (or one project), then
/// embeds whatever lacks a vector in `space`. Vectors for unchanged chunk text
/// are kept, as in `save_note`.
/// Rechunks every note once after `chunk::CHUNK_VERSION` changed. Vectors of
/// unchanged chunk text are kept; new chunks get theirs at the next embed.
pub fn ensure_chunk_version(conn: &mut Connection) -> Result<usize> {
    if crate::db::is_readonly(conn) || crate::db::meta_get(conn, "chunk_version")?.as_deref() == Some(chunk::CHUNK_VERSION) {
        return Ok(0);
    }
    let n = rechunk(conn, None)?;
    crate::db::meta_set(conn, "chunk_version", chunk::CHUNK_VERSION)?;
    Ok(n)
}

pub fn rechunk(conn: &mut Connection, project_id: Option<i64>) -> Result<usize> {
    let notes: Vec<(i64, i64, String)> = {
        let sql = match project_id {
            Some(_) => "SELECT id, project_id, content FROM notes WHERE deleted_at IS NULL AND project_id = ?1",
            None => "SELECT id, project_id, content FROM notes WHERE deleted_at IS NULL",
        };
        let mut stmt = conn.prepare(sql)?;
        let map = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
        match project_id {
            Some(pid) => stmt.query_map([pid], map)?.collect::<rusqlite::Result<_>>()?,
            None => stmt.query_map([], map)?.collect::<rusqlite::Result<_>>()?,
        }
    };
    let active = embed::active_space(conn)?;
    let mut total = 0usize;
    for (note_id, pid, content) in notes {
        let chunks = chunk::split(&content);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut kept: HashMap<String, Vec<u8>> = HashMap::new();
        if let Some(space) = &active {
            let mut stmt = tx.prepare_cached(
                "SELECT c.heading_path, c.text, v.vec FROM chunks c JOIN vectors v ON v.chunk_id = c.id
                 WHERE c.note_id = ?1 AND v.space_id = ?2",
            )?;
            for row in stmt.query_map(params![note_id, space.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
            })? {
                let (h, t, v) = row?;
                kept.insert(chunk_key(&h, &t), v);
            }
        }
        tx.execute("DELETE FROM chunks WHERE note_id = ?1", [note_id])?;
        crate::search::invalidate_bits(&tx, pid)?;
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO chunks(note_id, project_id, ordinal, heading_path, text, text_indexed, line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut ins_vec = tx.prepare_cached(
                "INSERT INTO vectors(chunk_id, space_id, project_id, vec) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (i, c) in chunks.iter().enumerate() {
                ins.execute(params![note_id, pid, i as i64, c.heading_path, c.text, chunk::index_text(&c.text), c.line, c.end])?;
                if let Some(space) = &active {
                    if let Some(v) = kept.get(&chunk_key(&c.heading_path, &c.text)) {
                        ins_vec.execute(params![tx.last_insert_rowid(), space.id, pid, v])?;
                    }
                }
            }
        }
        tx.commit()?;
        total += chunks.len();
    }
    Ok(total)
}

/// What the agent's hooks saw it read: bytes returned by each file read and
/// the file's whole size. A read is `guided` when a span for that file was
/// printed shortly before. Saving = whole − bytes over guided reads, with
/// the one stated assumption that the whole file would have been read.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Observed {
    pub reads: u64,
    pub read_bytes: u64,
    pub guided_reads: u64,
    pub guided_bytes: u64,
    pub guided_whole: u64,
    /// Bytes a grep-then-range read of each guided file would have cost.
    pub guided_range: u64,
    /// Saving against the whole file (ceiling).
    pub saved_tokens: u64,
    pub saved_pct: f64,
    /// Saving against a range read (floor).
    pub saved_tokens_min: u64,
    pub saved_pct_min: f64,
    /// Tokens of search/links output in the same scope, already subtracted
    /// from both savings figures.
    pub lookup_tokens: u64,
    /// Guided reads followed within the window by another read of the same file.
    pub rereads: u64,
    /// Files edited after a lookup printed a span for them, with no read of
    /// the file in the session: the lookup answered, the file stayed closed.
    pub avoided_reads: u64,
    pub avoided_whole: u64,
    pub avoided_range: u64,
}



/// Cumulative savings for a project: bytes printed by search and links
/// against the bytes of the notes and files they stood in for.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Usage {
    /// Guided reads by the rank of the span they followed: index 0 is a
    /// `links`/`code:` span, 1.. the `read first:` position. The label log
    /// that says whether the ranking is right.
    pub reads_by_rank: Vec<u64>,
    /// The label log: notes a search printed, and how many were opened after.
    pub served_notes: i64,
    pub opened_notes: i64,
    /// Observed by the agent's hooks, when installed: all time.
    pub observed: Observed,
    /// Observed in the current agent session (set by the session-start hook).
    pub observed_session: Observed,
    /// Observed over the `RECENT_SESSIONS` most recent sessions, and how many that was.
    pub observed_recent: Observed,
    pub recent_sessions: usize,
    pub session: Option<String>,
    pub calls_session: u64,
    /// Distinct files the `edits` ledger holds for the current session.
    pub edits_session: u64,
    /// Of those, the files no `links` call of the agent's answered for.
    pub unlooked_session: Vec<String>,
    pub saved_tokens_session: u64,
    pub saved_pct_session: f64,
    pub calls: u64,
    pub served: u64,
    pub stood_for: u64,
    /// Tokens not read, from bytes at `limits::BYTES_PER_TOKEN`.
    pub saved_tokens: u64,
    /// 0 to 100: share not read because the answer was printed instead.
    pub saved_pct: f64,
    pub calls_today: u64,
    pub saved_pct_today: f64,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Status {
    pub usage: Usage,
    pub project: Option<String>,
    pub project_id: Option<i64>,
    pub group: Option<String>,
    pub notes: i64,
    pub chunks: i64,
    pub vectors: i64,
    pub projects: i64,
    pub space: Option<String>,
    pub db_bytes: u64,
    pub notes_newer_on_disk: Vec<String>,
    /// `Files:` targets of live notes that no longer exist in the checkout, with note counts.
    pub dangling_files: Vec<(String, usize)>,
    /// Agent instruction files that still point at an old notes location.
    pub stale_instructions: Vec<String>,
    pub links: i64,
    pub last_eval: Option<serde_json::Value>,
}

/// Counts for the current project (or the whole store) and the notes whose
/// file on disk is newer than the saved copy (one `stat` per note, no git).
pub fn status(conn: &mut Connection, project: Option<&Project>, repo_root: Option<&Path>, db_path: &Path) -> Result<Status> {
    let mut st = Status { projects: conn.query_row("SELECT count(*) FROM projects", [], |r| r.get(0))?, ..Status::default() };
    if let Some(p) = project {
        crate::graph::ensure_links(conn, p.id)?;
        st.project = Some(p.name.clone());
        st.project_id = Some(p.id);
        st.group = p.group.clone();
        st.notes = conn.query_row(
            "SELECT count(*) FROM notes WHERE project_id = ?1 AND deleted_at IS NULL",
            [p.id],
            |r| r.get(0),
        )?;
        st.chunks = conn.query_row("SELECT count(*) FROM chunks WHERE project_id = ?1", [p.id], |r| r.get(0))?;
        st.vectors = conn.query_row(
            "SELECT count(*) FROM vectors v WHERE v.project_id = ?1 AND v.space_id = (SELECT id FROM spaces WHERE status = 'active')",
            [p.id],
            |r| r.get(0),
        )?;
        st.links = conn.query_row("SELECT count(*) FROM links WHERE project_id = ?1", [p.id], |r| r.get(0))?;
        if let Some(root) = repo_root {
            st.dangling_files = crate::graph::dangling_files(conn, p.id, root)?;
            st.stale_instructions = stale_instructions(root);
            // A note counts as changed on disk when it is newer than its save
            // and its bytes differ: a checkout or a touch moves the mtime of an
            // identical file, and reading the few that moved is cheap.
            let mut stmt = conn.prepare(
                "SELECT path, saved_at, content_hash FROM notes WHERE project_id = ?1 AND deleted_at IS NULL",
            )?;
            for row in stmt.query_map([p.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))? {
                let (path, saved_at, hash) = row?;
                if let Ok(md) = std::fs::metadata(root.join(&path)) {
                    let mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if mtime > saved_at {
                        let same = std::fs::read(root.join(&path)).map(|b| Sha256::digest(&b).to_vec() == hash).unwrap_or(false);
                        if !same {
                            st.notes_newer_on_disk.push(path);
                        }
                    }
                }
            }
        }
    } else {
        st.notes = conn.query_row("SELECT count(*) FROM notes WHERE deleted_at IS NULL", [], |r| r.get(0))?;
        st.chunks = conn.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))?;
        st.vectors = conn.query_row(
            "SELECT count(*) FROM vectors WHERE space_id = (SELECT id FROM spaces WHERE status = 'active')",
            [],
            |r| r.get(0),
        )?;
    }
    if let Some(s) = embed::active_space(conn)? {
        st.space = Some(format!("{} {}d {} via {}", s.def.model, s.def.dims, s.def.precision, s.def.runtime));
    }
    st.db_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if let Some(pid) = st.project_id {
        st.usage = usage_summary(conn, pid)?;
    }
    if let Some(v) = crate::db::meta_get(conn, "last_eval")? {
        st.last_eval = serde_json::from_str(&v).ok();
    }
    Ok(st)
}

/// Writes every live note of `project_id` back to `root/<path>`, creating
/// directories. Files whose content already matches are left alone (and not
/// counted). Returns the number written.
pub fn export(conn: &Connection, project_id: i64, root: &Path) -> Result<usize> {
    let mut stmt = conn.prepare("SELECT path, content FROM notes WHERE project_id = ?1 AND deleted_at IS NULL ORDER BY path")?;
    let mut written = 0;
    for row in stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (path, content) = row?;
        if path.contains("..") || path.starts_with('/') {
            continue;
        }
        let full = root.join(&path);
        if std::fs::read_to_string(&full).map(|c| c == content).unwrap_or(false) {
            continue;
        }
        if let Some(dir) = full.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&full, content)?;
        written += 1;
    }
    Ok(written)
}

/// Relative path of `file` inside `root`, refusing symlinks that escape it.
pub fn relative_note_path(root: &Path, file: &Path) -> Result<String> {
    let canon = std::fs::canonicalize(file).map_err(|e| err!("{}: {e}", file.display()))?;
    let root_c = std::fs::canonicalize(root)?;
    let rel = canon
        .strip_prefix(&root_c)
        .map_err(|_| err!("{}: outside the repository {}", file.display(), root.display()))?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// CLAUDE.md, AGENTS.md or GEMINI.md lines that name `journal/` outside
/// `memorycastle/journal/`: a note location the layout moved away from.
pub fn stale_instructions(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for name in ["CLAUDE.md", "AGENTS.md", "GEMINI.md"] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else { continue };
        if crate::install::section_start(&text).is_some() && !text.contains(crate::app::SNIPPET_MARKER) && !text.contains(crate::app::REPO_SNIPPET_MARKER) {
            out.push(format!("{name}: memorycastle section is older than this binary's; replace the section with the output of `memcastle init`"));
        }
        for (i, line) in text.lines().enumerate() {
            let mut from = 0;
            while let Some(j) = line[from..].find("journal/") {
                let at = from + j;
                let before = &line[..at];
                if !before.ends_with("memorycastle/") && !before.ends_with("memorycastle/graph/") {
                    out.push(format!("{name}:{}: names journal/ but notes live in memorycastle/journal/", i + 1));
                    break;
                }
                from = at + 8;
            }
        }
    }
    out
}

/// Records one search or links call. `stood_for` is the byte size of every
/// distinct note and file the output drew from, read whole. Skipped on a
/// read-only store.
pub fn record_usage(conn: &Connection, project_id: i64, cmd: &str, served: usize, stood_for: usize) -> Result<()> {
    let session = current_session(conn, project_id)?;
    record_usage_at(conn, project_id, &via(cmd), served, stood_for, crate::sys::now(), session.as_deref())
}

/// As `record_usage`, at a given time and session (imported transcripts).
pub fn record_usage_at(conn: &Connection, project_id: i64, cmd: &str, served: usize, stood_for: usize, at: i64, session: Option<&str>) -> Result<()> {
    if crate::db::is_readonly(conn) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO usage(at, project_id, cmd, served, stood_for, session) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![at, project_id, cmd, served as i64, stood_for as i64, session],
    )?;
    Ok(())
}

pub fn usage_summary(conn: &Connection, project_id: i64) -> Result<Usage> {
    let mut u = Usage::default();
    let (calls, served, stood): (i64, i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(served), 0), coalesce(sum(stood_for), 0) FROM usage WHERE project_id = ?1",
        [project_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let day = crate::sys::now() - 86_400;
    let (calls_d, served_d, stood_d): (i64, i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(served), 0), coalesce(sum(stood_for), 0) FROM usage WHERE project_id = ?1 AND at >= ?2",
        params![project_id, day],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let pct = |served: i64, stood: i64| if stood > 0 { (100.0 * (stood - served) as f64 / stood as f64).max(0.0) } else { 0.0 };
    u.calls = calls as u64;
    u.served = served as u64;
    u.stood_for = stood as u64;
    u.saved_pct = pct(served, stood);
    u.saved_tokens = ((stood - served).max(0) as f64 / crate::limits::BYTES_PER_TOKEN) as u64;
    u.calls_today = calls_d as u64;
    u.saved_pct_today = pct(served_d, stood_d);
    u.observed = observed(conn, project_id, None)?;
    {
        let mut stmt = conn.prepare_cached("SELECT rank, count(*) FROM reads WHERE project_id = ?1 AND rank IS NOT NULL GROUP BY rank ORDER BY rank")?;
        for row in stmt.query_map([project_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (rank, n) = row?;
            let rank = rank.max(0) as usize;
            if u.reads_by_rank.len() <= rank {
                u.reads_by_rank.resize(rank + 1, 0);
            }
            u.reads_by_rank[rank] = n as u64;
        }
    }
    (u.served_notes, u.opened_notes) = crate::quality::label_totals(conn, project_id)?;
    {
        let mut stmt = conn.prepare_cached("SELECT session FROM reads WHERE project_id = ?1 AND session IS NOT NULL GROUP BY session ORDER BY max(at) DESC LIMIT ?2")?;
        let recent: Vec<String> = stmt.query_map(params![project_id, crate::limits::RECENT_SESSIONS as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        u.recent_sessions = recent.len();
        if !recent.is_empty() {
            u.observed_recent = observed_sessions(conn, project_id, &recent)?;
        }
    }
    u.session = current_session(conn, project_id)?;
    if let Some(sid) = &u.session {
        u.observed_session = observed(conn, project_id, Some(sid))?;
        let (calls_s, served_s, stood_s): (i64, i64, i64) = conn.query_row(
            "SELECT count(*) FILTER (WHERE cmd NOT LIKE 'gate%' AND cmd NOT LIKE 'changed%'), coalesce(sum(served), 0), coalesce(sum(stood_for), 0) FROM usage WHERE project_id = ?1 AND session = ?2",
            params![project_id, sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        u.calls_session = calls_s as u64;
        u.edits_session = conn.query_row("SELECT count(DISTINCT path) FROM edits WHERE project_id = ?1 AND session = ?2", params![project_id, sid], |r| r.get::<_, i64>(0))? as u64;
        u.unlooked_session = crate::gate::edited_unlooked(conn, project_id, sid)?;
        u.saved_tokens_session = ((stood_s - served_s).max(0) as f64 / crate::limits::BYTES_PER_TOKEN) as u64;
        u.saved_pct_session = pct(served_s, stood_s);
    }
    Ok(u)
}

/// `observed` summed over several sessions.
fn observed_sessions(conn: &Connection, project_id: i64, sessions: &[String]) -> Result<Observed> {
    let mut total = Observed::default();
    let (mut g_whole, mut g_range, mut g_bytes, mut lookup, mut a_whole, mut a_range) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    for s in sessions {
        let o = observed(conn, project_id, Some(s))?;
        total.reads += o.reads;
        total.read_bytes += o.read_bytes;
        total.guided_reads += o.guided_reads;
        total.guided_bytes += o.guided_bytes;
        total.guided_whole += o.guided_whole;
        total.guided_range += o.guided_range;
        total.rereads += o.rereads;
        total.avoided_reads += o.avoided_reads;
        total.avoided_whole += o.avoided_whole;
        total.avoided_range += o.avoided_range;
        total.lookup_tokens += o.lookup_tokens;
        g_whole += o.guided_whole as i64;
        g_range += o.guided_range as i64;
        g_bytes += o.guided_bytes as i64;
        a_whole += o.avoided_whole as i64;
        a_range += o.avoided_range as i64;
        lookup += (o.lookup_tokens as f64 * crate::limits::BYTES_PER_TOKEN) as i64;
    }
    let pct = |served: i64, stood: i64| if stood > 0 { (100.0 * (stood - served) as f64 / stood as f64).max(0.0) } else { 0.0 };
    let tokens = |b: i64| (b.max(0) as f64 / crate::limits::BYTES_PER_TOKEN) as u64;
    total.saved_tokens = tokens(g_whole + a_whole - g_bytes - lookup);
    total.saved_pct = pct(g_bytes + lookup, g_whole + a_whole);
    total.saved_tokens_min = tokens(g_range + a_range - g_bytes - lookup);
    total.saved_pct_min = pct(g_bytes + lookup, g_range + a_range);
    Ok(total)
}

fn observed(conn: &Connection, project_id: i64, session: Option<&str>) -> Result<Observed> {
    let sql = format!(
        "SELECT count(*), coalesce(sum(bytes), 0),
                coalesce(sum(after_span), 0),
                coalesce(sum(CASE WHEN after_span THEN bytes END), 0),
                coalesce(sum(CASE WHEN after_span THEN whole END), 0),
                coalesce(sum(CASE WHEN after_span THEN range_bytes END), 0)
         FROM reads WHERE project_id = ?1{}",
        if session.is_some() { " AND session = ?2" } else { "" }
    );
    let row = |r: &rusqlite::Row| -> rusqlite::Result<(i64, i64, i64, i64, i64, i64)> { Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)) };
    let (reads, read_bytes, g_reads, g_bytes, g_whole, g_range) = match session {
        Some(sid) => conn.query_row(&sql, params![project_id, sid], row)?,
        None => conn.query_row(&sql, [project_id], row)?,
    };
    let pct = |served: i64, stood: i64| if stood > 0 { (100.0 * (stood - served) as f64 / stood as f64).max(0.0) } else { 0.0 };
    // Net: the lookup output that produced the spans is a cost too.
    let lookup_sql = format!("SELECT coalesce(sum(served), 0) FROM usage WHERE project_id = ?1{}", if session.is_some() { " AND session = ?2" } else { "" });
    let lookup: i64 = match session {
        Some(sid) => conn.query_row(&lookup_sql, params![project_id, sid], |r| r.get(0))?,
        None => conn.query_row(&lookup_sql, [project_id], |r| r.get(0))?,
    };
    let reread_sql = format!(
        "SELECT count(*) FROM reads a WHERE a.project_id = ?1 AND a.after_span = 1{} AND EXISTS (
             SELECT 1 FROM reads b WHERE b.project_id = a.project_id AND b.path = a.path AND b.at > a.at AND b.at <= a.at + {})",
        if session.is_some() { " AND a.session = ?2" } else { "" },
        crate::limits::SPAN_FOLLOW_SECS
    );
    let rereads: i64 = match session {
        Some(sid) => conn.query_row(&reread_sql, params![project_id, sid], |r| r.get(0))?,
        None => conn.query_row(&reread_sql, [project_id], |r| r.get(0))?,
    };
    // Reads avoided: an edit of a file that a lookup printed a span for
    // within the window, with no read of that file in the same session
    // before the edit. Counted once per file per session.
    let avoided_sql = format!(
        "SELECT count(*), coalesce(sum(whole), 0), coalesce(sum(range_bytes), 0) FROM (
             SELECT e.path, max(e.whole) AS whole, max(e.range_bytes) AS range_bytes FROM edits e
             WHERE e.project_id = ?1{}
               AND EXISTS (SELECT 1 FROM served_spans s WHERE s.project_id = e.project_id AND s.path = e.path AND s.at <= e.at AND s.at >= e.at - {})
               AND NOT EXISTS (SELECT 1 FROM reads r WHERE r.project_id = e.project_id AND r.path = e.path AND r.at <= e.at AND coalesce(r.session, '') = coalesce(e.session, ''))
             GROUP BY e.path, e.session)",
        if session.is_some() { " AND e.session = ?2" } else { "" },
        crate::limits::SPAN_FOLLOW_SECS
    );
    let arow = |r: &rusqlite::Row| -> rusqlite::Result<(i64, i64, i64)> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) };
    let (a_n, a_whole, a_range) = match session {
        Some(sid) => conn.query_row(&avoided_sql, params![project_id, sid], arow)?,
        None => conn.query_row(&avoided_sql, [project_id], arow)?,
    };
    let tokens = |b: i64| (b.max(0) as f64 / crate::limits::BYTES_PER_TOKEN) as u64;
    Ok(Observed {
        reads: reads as u64,
        read_bytes: read_bytes as u64,
        guided_reads: g_reads as u64,
        guided_bytes: g_bytes as u64,
        guided_whole: g_whole as u64,
        guided_range: g_range as u64,
        saved_tokens: tokens(g_whole + a_whole - g_bytes - lookup),
        saved_pct: pct(g_bytes + lookup, g_whole + a_whole),
        saved_tokens_min: tokens(g_range + a_range - g_bytes - lookup),
        saved_pct_min: pct(g_bytes + lookup, g_range + a_range),
        lookup_tokens: tokens(lookup),
        rereads: rereads as u64,
        avoided_reads: a_n as u64,
        avoided_whole: a_whole as u64,
        avoided_range: a_range as u64,
    })
}

/// The first sentence of a section's text, whole: heading and bullet marks
/// dropped, lines joined; `### 1. The pipeline` does not end at `1.`, nor
/// "Search prints `n. path`" inside code.
pub fn first_sentence(text: &str) -> String {
    let body: String = text.lines().map(|l| l.trim().trim_start_matches('#').trim().trim_start_matches("- ")).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let numbered = |i: usize| body[..i].rsplit(' ').next().is_some_and(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()));
    let in_code = |i: usize| body[..i].bytes().filter(|&b| b == b'`').count() % 2 == 1;
    let end = body.match_indices(". ").map(|(i, _)| i).find(|&i| !numbered(i) && !in_code(i)).map(|i| i + 1).unwrap_or(body.len());
    body[..end].trim().to_string()
}

/// The first sentence of a note's `Decision` section, at most
/// `limits::RECALL_DECISION_CHARS`, cut at a word and ended with `...` when
/// longer; `None` when the note has no such section.
pub fn decision_sentence(conn: &Connection, note_id: i64) -> Result<Option<String>> {
    let content: Option<String> = conn.query_row("SELECT content FROM notes WHERE id = ?1", params![note_id], |r| r.get(0)).optional()?;
    let Some(content) = content else { return Ok(None) };
    for (heading, _, text) in crate::chunk::sections(&content) {
        if !heading.to_ascii_lowercase().starts_with("decision") {
            continue;
        }
        let body = first_sentence(&text);
        let mut end = body.len();
        let mut cut = false;
        if end > crate::limits::RECALL_DECISION_CHARS {
            end = body.char_indices().map(|(i, _)| i).take_while(|&i| i < crate::limits::RECALL_DECISION_CHARS).last().unwrap_or(0);
            // At the last space, so a word is never split ("that answ").
            end = body[..end].rfind(' ').unwrap_or(end);
            cut = true;
        }
        let mut sentence = body[..end].trim().to_string();
        if cut {
            sentence.push_str(" ...");
        }
        return Ok(if sentence.is_empty() { None } else { Some(sentence) });
    }
    Ok(None)
}

/// The session a call belongs to: `MEMORYCASTLE_SESSION` when the caller
/// knows it (every hook sets it from its own event, and the children it
/// spawns inherit it), else the session last declared for the project. The
/// declared slot alone mixed concurrent sessions in one repo: a second
/// window, or a Codex session, took over the first one's status line, edit
/// gate, owed files and stop hold.
pub fn current_session(conn: &Connection, project_id: i64) -> Result<Option<String>> {
    if let Some(s) = std::env::var("MEMORYCASTLE_SESSION").ok().filter(|s| !s.is_empty()) {
        return Ok(Some(s));
    }
    crate::db::meta_get(conn, &format!("session:{project_id}"))
}

pub fn set_session(conn: &Connection, project_id: i64, id: &str, agent: Option<&str>) -> Result<()> {
    if crate::db::is_readonly(conn) {
        return Ok(());
    }
    let same = current_session(conn, project_id)?.as_deref() == Some(id);
    crate::db::meta_set(conn, &format!("session:{project_id}"), id)?;
    if !same {
        crate::db::meta_set(conn, &format!("session_at:{project_id}"), &crate::sys::now().to_string())?;
    }
    // Per session as well, so a session other than the last declared one
    // still knows when it began and which agent it is.
    let at_key = format!("session_at:{project_id}:{id}");
    if crate::db::meta_get(conn, &at_key)?.is_none() {
        crate::db::meta_set(conn, &at_key, &crate::sys::now().to_string())?;
    }
    if let Some(a) = agent {
        crate::db::meta_set(conn, &format!("agent:{project_id}"), a)?;
        crate::db::meta_set(conn, &format!("agent:{project_id}:{id}"), a)?;
    }
    Ok(())
}

/// The label log: which notes a search printed and how much of each.
/// A lookup the edit gate ran for the agent is logged as `gate-<cmd>` (or
/// `gateblock-<cmd>` when blocking was on), not as the agent's own: the gate
/// raising the lookup count says nothing about whether anything was read,
/// and the label log's opened rate per mode is what tells context from block.
fn via(cmd: &str) -> String {
    match std::env::var("MEMORYCASTLE_VIA") {
        Ok(v) if !v.is_empty() => format!("{v}-{cmd}"),
        _ => cmd.to_string(),
    }
}

pub fn record_served_notes(conn: &Connection, project_id: i64, notes: &[i64], mode: &str) -> Result<()> {
    let mode = &via(mode);
    if crate::db::is_readonly(conn) || notes.is_empty() || std::env::var_os("MEMORYCASTLE_NO_LEDGER").is_some() {
        return Ok(());
    }
    let session = current_session(conn, project_id)?;
    let now = crate::sys::now();
    let mut ins = conn.prepare_cached("INSERT INTO served_notes(at, project_id, note_id, mode, session) VALUES (?1, ?2, ?3, ?4, ?5)")?;
    for id in notes {
        ins.execute(params![now, project_id, id, mode, session])?;
    }
    Ok(())
}

/// The agent the session-start hook declared (`session <id> --agent claude`).
pub fn current_agent(conn: &Connection, project_id: i64) -> Result<Option<String>> {
    if let Some(sid) = current_session(conn, project_id)? {
        if let Some(a) = crate::db::meta_get(conn, &format!("agent:{project_id}:{sid}"))? {
            return Ok(Some(a));
        }
    }
    crate::db::meta_get(conn, &format!("agent:{project_id}"))
}

/// When the current session began, for "did this session save a note": the
/// first read or edit recorded under its id, or when the id was declared if
/// earlier. The declared time alone moved forward on a resume (a Claude
/// restart declared another id first, then the old one again), and a note
/// saved before the restart no longer counted.
pub fn session_started(conn: &Connection, project_id: i64) -> Result<Option<i64>> {
    let slot: Option<i64> = crate::db::meta_get(conn, &format!("session_at:{project_id}"))?.and_then(|v| v.parse().ok());
    let Some(session) = current_session(conn, project_id)? else { return Ok(slot) };
    // This session's own declared time; the project's slot only when this
    // is the session it belongs to (stores from before the per-session key).
    let declared: Option<i64> = match crate::db::meta_get(conn, &format!("session_at:{project_id}:{session}"))?.and_then(|v| v.parse().ok()) {
        Some(t) => Some(t),
        None if crate::db::meta_get(conn, &format!("session:{project_id}"))?.as_deref() == Some(session.as_str()) => slot,
        None => None,
    };
    let first: Option<i64> = conn.query_row(
        "SELECT MIN(at) FROM (SELECT MIN(at) AS at FROM edits WHERE project_id = ?1 AND session = ?2 UNION ALL SELECT MIN(at) FROM reads WHERE project_id = ?1 AND session = ?2)",
        params![project_id, session],
        |r| r.get(0),
    )?;
    Ok(match (declared, first) {
        (Some(d), Some(f)) => Some(d.min(f)),
        (d, f) => d.or(f),
    })
}

/// The git user name, from the checkout's config then the global one. No
/// `git` process: both files are INI with a `[user]` section.
pub fn git_user(root: &Path) -> Option<String> {
    let mut candidates = vec![root.join(".git/config")];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(Path::new(&home).join(".gitconfig"));
        candidates.push(Path::new(&home).join(".config/git/config"));
    }
    for c in candidates {
        let Ok(text) = std::fs::read_to_string(&c) else { continue };
        let mut in_user = false;
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with('[') {
                in_user = l.eq_ignore_ascii_case("[user]");
                continue;
            }
            if in_user {
                if let Some(v) = l.strip_prefix("name") {
                    let v = v.trim_start().trim_start_matches('=').trim().trim_matches('"');
                    if !v.is_empty() {
                        return Some(v.split_whitespace().next().unwrap_or(v).to_ascii_lowercase());
                    }
                }
            }
        }
    }
    None
}

/// Fills a missing `Author:` (and `Date:`, from the file name) in a note's
/// header from the session's agent and the git user, so attribution never
/// depends on the writer. Returns the new content when something was added.
pub fn fill_header(content: &str, rel_path: &str, user: Option<&str>, agent: Option<&str>) -> Option<String> {
    let has_author = chunk::author(content).is_some();
    let has_date = chunk::dated(content).is_some();
    let name = Path::new(rel_path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let date_from_name = name.get(..10).filter(|d| crate::render::parse_date(d).is_some());
    if has_author && (has_date || date_from_name.is_none()) {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if !has_author {
        if let (Some(u), Some(a)) = (user, agent) {
            parts.push(format!("Author: {u}+{a}"));
        }
    }
    if !has_date {
        if let Some(d) = date_from_name {
            parts.push(format!("Date: {d}"));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let added = parts.join(" | ");
    let mut out = String::with_capacity(content.len() + added.len() + 1);
    let mut lines = content.lines();
    let mut done = false;
    // After the title line; or, when only a date is missing and an Author
    // line exists, appended to that line.
    for line in lines.by_ref() {
        if !done && !has_author && line.starts_with("# ") {
            out.push_str(line);
            out.push('\n');
            out.push_str(&added);
            out.push('\n');
            done = true;
            continue;
        }
        if !done && has_author && line.contains("Author:") {
            out.push_str(line.trim_end());
            out.push_str(" | ");
            out.push_str(&added);
            out.push('\n');
            done = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !done {
        return None;
    }
    Some(out)
}

/// Files the agent edited in this session (outside `memorycastle/`) that
/// the note's `Files:` line does not name: the ledger knows what the task
/// touched better than the writer remembers.
/// The code files this session edited since the previous note (not
/// `rel_path`), and that note's save time: a long session writes several
/// notes, and each covers its own task, not the whole session.
pub fn edited_for_note(conn: &Connection, project_id: i64, rel_path: &str) -> Result<(i64, Vec<String>)> {
    let Some(session) = current_session(conn, project_id)? else { return Ok((0, Vec::new())) };
    let since: i64 = conn
        .query_row(
            "SELECT MAX(saved_at) FROM notes WHERE project_id = ?1 AND path != ?2 AND deleted_at IS NULL",
            params![project_id, rel_path],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0);
    let mut stmt = conn.prepare_cached("SELECT DISTINCT path FROM edits WHERE project_id = ?1 AND session = ?2 AND at >= ?3 ORDER BY path")?;
    let edited: Vec<String> = stmt.query_map(params![project_id, session, since], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok((since, edited.into_iter().filter(|e| !e.starts_with("memorycastle/")).collect()))
}

pub fn files_missing_from_note(conn: &Connection, project_id: i64, rel_path: &str, content: &str) -> Result<Vec<String>> {
    let mut declared: Vec<String> = crate::graph::extract("", content).into_iter().filter(|(k, _)| *k == crate::graph::Kind::File).map(|(_, v)| v).collect();
    // A file another note of this session names is that note's: an edit made
    // after it was saved and before an unchanged re-save (which keeps the old
    // save time) was put on the next note, which decided nothing about it
    // (`CLAUDE.md`, named by the reader note, asked of the policy note).
    let started = session_started(conn, project_id)?.unwrap_or(i64::MAX);
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare_cached("SELECT id FROM notes WHERE project_id = ?1 AND path != ?2 AND saved_at >= ?3 AND deleted_at IS NULL")?;
        let rows = stmt.query_map(params![project_id, rel_path, started], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for l in crate::graph::links_of(conn, &ids)?.into_values() {
        declared.extend(l.into_iter().filter(|(k, _)| *k == crate::graph::Kind::File).map(|(_, v)| v));
    }
    let (_, edited) = edited_for_note(conn, project_id, rel_path)?;
    Ok(edited
        .into_iter()
        .filter(|e| !declared.iter().any(|d| e == d || e.ends_with(&format!("/{d}")) || d.ends_with(&format!("/{e}")) || Path::new(e).file_name() == Path::new(d).file_name()))
        .collect())
}

/// Remembers that a span was printed for `path`, so a read of it soon after
/// counts as guided.
pub fn record_span(conn: &Connection, project_id: i64, path: &str, start: u32, end: u32, rank: u32) -> Result<()> {
    if crate::db::is_readonly(conn) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO served_spans(at, project_id, path, start, end, rank) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![crate::sys::now(), project_id, path, start as i64, end as i64, rank as i64],
    )?;
    Ok(())
}

/// Which served span (if any) a read of `path` lines `a..=b` followed: the
/// most recent within the window whose range overlaps. `rank` 0 means a
/// `links`/`code:` span, 1.. the position in `read first:`.
fn guiding_rank(conn: &Connection, project_id: i64, path: &str, a: u32, b: u32) -> Result<Option<u32>> {
    let since = crate::sys::now() - crate::limits::SPAN_FOLLOW_SECS;
    Ok(conn
        .query_row(
            "SELECT rank FROM served_spans WHERE project_id = ?1 AND path = ?2 AND at >= ?3
               AND (start = 0 OR end = 0 OR (start <= ?5 AND end >= ?4))
             ORDER BY at DESC LIMIT 1",
            params![project_id, path, since, a as i64, b as i64],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .map(|r| r as u32))
}

/// Records a file read reported by an agent hook. `path` is relative to the
/// repo root; `bytes` is what the tool returned. Returns whether it was guided.
pub fn record_read(conn: &Connection, project_id: i64, root: &Path, path: &str, bytes: usize) -> Result<bool> {
    record_read_lines(conn, project_id, root, path, bytes, None, None)
}

/// As `record_read`, with the line range when known (a `sed -n` or a Read
/// with offset) and, for imported logs, the guided decision already made.
pub fn record_read_lines(conn: &Connection, project_id: i64, root: &Path, path: &str, bytes: usize, lines_read: Option<(u32, u32)>, forced: Option<Option<u32>>) -> Result<bool> {
    let session = current_session(conn, project_id)?;
    record_read_at(conn, project_id, root, path, bytes, lines_read, forced, crate::sys::now(), session.as_deref())
}

/// As `record_read_lines`, at a given time and session: for transcripts
/// imported after the fact, so the ledger keeps their original timeline.
#[allow(clippy::too_many_arguments)]
pub fn record_read_at(conn: &Connection, project_id: i64, root: &Path, path: &str, bytes: usize, lines_read: Option<(u32, u32)>, forced: Option<Option<u32>>, at: i64, session: Option<&str>) -> Result<bool> {
    if crate::db::is_readonly(conn) {
        return Ok(false);
    }
    let size = std::fs::metadata(root.join(path)).map(|m| m.len() as usize).unwrap_or(bytes).max(bytes);
    let lines = std::fs::read(root.join(path)).map(|b| b.iter().filter(|&&c| c == b'\n').count().max(1)).unwrap_or(1);
    // Floor baseline: a grep-then-range read of RANGE_READ_LINES lines at the
    // file's own average line length, never less than what was read.
    let range = (size * crate::limits::RANGE_READ_LINES.min(lines) / lines).max(bytes);
    // Ceiling: what an agent reads of this file without a span, which is the
    // whole file only up to WHOLE_READ_LINES; past that, the head it gets
    // plus one range it greps to. Never less than what was read.
    let whole = if lines <= crate::limits::WHOLE_READ_LINES { size } else { (size * crate::limits::WHOLE_READ_LINES / lines + range).min(size) }.max(bytes);
    let (a, b) = lines_read.unwrap_or((1, u32::MAX));
    let rank = match forced {
        Some(r) => r,
        None => guiding_rank(conn, project_id, path, a, b)?,
    };
    let guided = rank.is_some();
    conn.execute(
        "INSERT INTO reads(at, project_id, path, bytes, whole, range_bytes, after_span, session, rank, start, end) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![at, project_id, path, bytes as i64, whole as i64, range as i64, guided as i64, session, rank.map(|r| r as i64), lines_read.map_or(0, |l| l.0), lines_read.map_or(0, |l| l.1)],
    )?;
    Ok(guided)
}

/// Records an edit reported by the agent hook. Sizes are taken now, before
/// the edit lands, so they describe what a read would have cost.
pub fn record_edit(conn: &Connection, project_id: i64, root: &Path, path: &str) -> Result<()> {
    record_edit_at(conn, project_id, root, path, crate::sys::now())
}

/// As `record_edit`, at a given time: the after-command hook passes the
/// file's mtime, since the hook runs after the whole command and a note
/// saved in that same command was otherwise followed by an "edit" and owed.
pub fn record_edit_at(conn: &Connection, project_id: i64, root: &Path, path: &str, at: i64) -> Result<()> {
    if crate::db::is_readonly(conn) {
        return Ok(());
    }
    let size = std::fs::metadata(root.join(path)).map(|m| m.len() as i64).unwrap_or(0);
    let lines = std::fs::read(root.join(path)).map(|b| b.iter().filter(|&&c| c == b'\n').count().max(1)).unwrap_or(1);
    let range = size * crate::limits::RANGE_READ_LINES.min(lines) as i64 / lines as i64;
    let whole = if lines <= crate::limits::WHOLE_READ_LINES { size } else { (size * crate::limits::WHOLE_READ_LINES as i64 / lines as i64 + range).min(size) };
    let session = current_session(conn, project_id)?;
    // The same file at the same mtime in the same session is one edit, however
    // many hooks report it.
    conn.execute(
        "INSERT INTO edits(at, project_id, path, whole, range_bytes, session)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE NOT EXISTS (SELECT 1 FROM edits WHERE project_id = ?2 AND at = ?1 AND path = ?3 AND coalesce(session, '') = coalesce(?6, ''))",
        params![at, project_id, path, whole, range, session],
    )?;
    Ok(())
}

/// The read guard: spans served for `path` within the window that no read
/// has followed and that the guard has not pointed at before. Marks them
/// guarded, so the agent is redirected once and never blocked twice.
pub fn unread_spans(conn: &Connection, project_id: i64, path: &str) -> Result<Vec<(u32, u32)>> {
    if crate::db::is_readonly(conn) {
        return Ok(Vec::new());
    }
    let since = crate::sys::now() - crate::limits::SPAN_FOLLOW_SECS;
    let mut stmt = conn.prepare(
        "SELECT rowid, start, end FROM served_spans s WHERE project_id = ?1 AND path = ?2 AND at >= ?3 AND guarded = 0
           AND start > 0 AND end >= start
           AND NOT EXISTS (SELECT 1 FROM reads r WHERE r.project_id = s.project_id AND r.path = s.path AND r.at >= s.at)
         ORDER BY at DESC, start LIMIT ?4",
    )?;
    let rows: Vec<(i64, u32, u32)> = stmt
        .query_map(params![project_id, path, since, crate::limits::READ_SPANS as i64], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, i64>(2)? as u32)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (id, a, b) in rows {
        conn.execute("UPDATE served_spans SET guarded = 1 WHERE rowid = ?1", [id])?;
        if !out.contains(&(a, b)) {
            out.push((a, b));
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// The sections of a note that name any of `names` (a whole word, so `run`
/// is not `running`), as `(first line, last line, section)`: the lines to
/// read instead of the whole note. The header lines are left out: `Files:`
/// names every file the note is about.
pub fn note_lines_naming(conn: &Connection, note_id: i64, names: &[&str]) -> Result<Vec<(u32, u32, String)>> {
    let content: Option<String> = conn.query_row("SELECT content FROM notes WHERE id = ?1", [note_id], |r| r.get(0)).optional()?;
    let Some(content) = content else { return Ok(Vec::new()) };
    let lines: Vec<&str> = content.lines().collect();
    let names: Vec<&str> = names.iter().copied().filter(|n| !n.is_empty()).collect();
    let mut out = Vec::new();
    for (name, at, _) in crate::chunk::sections(&content) {
        // Body: from after the heading to the line before the next heading.
        let first = at as usize; // 0-based index of the line after the heading
        let mut last = first;
        while last < lines.len() && !(last > first && lines[last].starts_with("## ")) {
            last += 1;
        }
        let body = &lines[first.min(lines.len())..last];
        if !body.iter().any(|l| names.iter().any(|n| names_word(l, n))) {
            continue;
        }
        let mut end = last;
        while end > first && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        let mut start = first;
        while start < end && lines[start].trim().is_empty() {
            start += 1;
        }
        if start < end {
            out.push((start as u32 + 1, end as u32, name));
        }
    }
    Ok(out)
}

/// The printed `lines` field and the ranges it names.
pub type LinesField = (String, Vec<(u32, u32)>);

/// The `links` line under a note: `   lines      12-14 Decision, 18 Rejected`,
/// the sections that name `target` (or the spelling `via` the note used),
/// matched by the last segment (`store::save` by `save`, `src/a.rs` by `a.rs`).
pub fn lines_field(conn: &Connection, note_id: i64, target: &str, via: &str) -> Result<Option<LinesField>> {
    fn bare(s: &str) -> &str {
        s.rsplit(['/', ':']).next().unwrap_or(s)
    }
    let names = [bare(target), bare(via)];
    let found = note_lines_naming(conn, note_id, &names)?;
    if found.is_empty() {
        return Ok(None);
    }
    let parts: Vec<String> = found.iter().map(|(a, b, s)| if b > a { format!("{a}-{b} {s}") } else { format!("{a} {s}") }).collect();
    Ok(Some((format!("   lines      {}\n", parts.join(", ")), found.iter().map(|(a, b, _)| (*a, *b)).collect())))
}

/// True when `line` holds `name` with no identifier character on either side.
fn names_word(line: &str, name: &str) -> bool {
    let is_id = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(name).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + name.len()..].chars().next();
        !before.is_some_and(is_id) && !after.is_some_and(is_id)
    })
}

/// Records the printed line ranges of a long note as served spans (rank 0),
/// so the read guard can point a whole read of it at them.
pub fn record_note_spans(conn: &Connection, project_id: i64, note_id: i64, path: &str, ranges: &[(u32, u32)]) -> Result<()> {
    if ranges.is_empty() || note_bytes(conn, note_id)? < crate::limits::NOTE_GUARD_MIN_BYTES {
        return Ok(());
    }
    for (a, b) in ranges {
        record_span(conn, project_id, path, *a, *b, 0)?;
    }
    Ok(())
}

/// Byte size of a note's stored text.
pub fn note_bytes(conn: &Connection, note_id: i64) -> Result<usize> {
    Ok(conn.query_row("SELECT length(content) FROM notes WHERE id = ?1", [note_id], |r| r.get::<_, i64>(0))? as usize)
}

/// Known section names, in the order the snippet lists them.
pub const SECTION_NAMES: &[&str] = &["Context", "Decision", "Rejected", "Measured", "Open"];

/// Replaces the note's typed section rows.
pub fn write_sections(conn: &Connection, note_id: i64, content: &str) -> Result<()> {
    conn.execute("DELETE FROM sections WHERE note_id = ?1", [note_id])?;
    let mut ins = conn.prepare_cached("INSERT INTO sections(note_id, ordinal, name, line, body) VALUES (?1, ?2, ?3, ?4, ?5)")?;
    for (i, (name, line, body)) in chunk::sections(content).into_iter().enumerate() {
        // canonical capitalisation for the known names
        let canon = canonical_section(&name).map(str::to_string).unwrap_or(name);
        ins.execute(params![note_id, i as i64, canon, line as i64, body])?;
    }
    Ok(())
}

/// `Measured (correction, same day)` is a `Measured` section: a known name,
/// then anything. Appended sections keep the old text untouched, as the
/// rules require, and still print.
pub fn canonical_section(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    SECTION_NAMES.iter().copied().find(|n| lower.starts_with(&n.to_ascii_lowercase()))
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct NoteMeta {
    pub slug: String,
    pub status: String,
    pub scope: String,
    pub invariant: String,
    pub tests: Vec<String>,
    pub evidence: Vec<String>,
    pub fingerprint: String,
}

/// Compact hex fingerprint of a note's stored SHA-256 content hash.
pub fn hex_fingerprint(hash: &[u8]) -> String {
    hash.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Read structured frontmatter metadata and content fingerprint for a note.
pub fn note_meta(conn: &Connection, note_id: i64) -> Result<NoteMeta> {
    let row = conn
        .query_row(
            "SELECT note_slug, status, scope, invariant, tests_json, evidence_json, content_hash FROM notes WHERE id = ?1",
            [note_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((slug, status, scope, invariant, tests_json, evidence_json, hash)) = row else {
        return Ok(NoteMeta::default());
    };
    Ok(NoteMeta {
        slug,
        status,
        scope,
        invariant,
        tests: serde_json::from_str(&tests_json).unwrap_or_default(),
        evidence: serde_json::from_str(&evidence_json).unwrap_or_default(),
        fingerprint: hex_fingerprint(&hash),
    })
}

/// Content fingerprints keyed by note id, for fact-level session deduplication.
pub fn note_fingerprints(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::with_capacity(ids.len());
    let mut stmt = conn.prepare_cached("SELECT content_hash FROM notes WHERE id = ?1")?;
    for &id in ids {
        if let Some(hash) = stmt.query_row([id], |r| r.get::<_, Vec<u8>>(0)).optional()? {
            out.insert(id, hex_fingerprint(&hash));
        }
    }
    Ok(out)
}

/// Compact stable source identifier for a note: frontmatter `id` if present,
/// else the file stem (e.g. `2026-12-18-early-delivery-acks`).
pub fn source_id_for(slug: &str, path: &str) -> String {
    if !slug.is_empty() {
        slug.to_string()
    } else {
        Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StateEntry {
    pub source_id: String,
    pub path: String,
    pub title: String,
    pub status: String,
    pub scope: String,
    pub summary: String,
    pub invariant: String,
    pub tests: Vec<String>,
    pub evidence: Vec<String>,
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SubsystemState {
    pub subsystem: String,
    pub matched_by: String,
    pub active: Vec<StateEntry>,
    pub proposed: Vec<StateEntry>,
    pub rejected: Vec<StateEntry>,
    pub superseded: Vec<StateEntry>,
    pub measurements: Vec<(String, String)>,
    pub open_items: Vec<(String, String)>,
}

/// Derive current engineering state for a subsystem from live journals.
/// Matches structured `scope` first (exact or dot-prefix), falling back to
/// path/title substring matching when no scoped notes exist.
pub fn subsystem_state(conn: &Connection, project_id: i64, subsystem: &str) -> Result<SubsystemState> {
    let sub = subsystem.trim();
    let mut stmt = conn.prepare(
        "SELECT id, path, title, note_slug, status, scope, invariant, tests_json, evidence_json, superseded_by
         FROM notes
         WHERE project_id = ?1 AND deleted_at IS NULL
           AND (lower(scope) = lower(?2) OR lower(scope) LIKE lower(?2) || '.%')
         ORDER BY (superseded_by IS NOT NULL),
                  CASE lower(status) WHEN 'verified' THEN 0 WHEN 'implemented' THEN 1 WHEN 'accepted' THEN 2 WHEN '' THEN 2 WHEN 'proposed' THEN 3 WHEN 'rejected' THEN 4 WHEN 'abandoned' THEN 5 WHEN 'superseded' THEN 6 ELSE 2 END,
                  saved_at DESC",
    )?;
    let mut matched_by = "scope".to_string();
    let mut rows: Vec<(i64, String, String, String, String, String, String, String, String, Option<String>)> = stmt
        .query_map(params![project_id, sub], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() && !sub.is_empty() {
        matched_by = "path_or_title".to_string();
        let mut fallback = conn.prepare(
            "SELECT id, path, title, note_slug, status, scope, invariant, tests_json, evidence_json, superseded_by
             FROM notes
             WHERE project_id = ?1 AND deleted_at IS NULL
               AND (lower(path) LIKE '%' || lower(?2) || '%' OR lower(title) LIKE '%' || lower(?2) || '%')
             ORDER BY (superseded_by IS NOT NULL),
                      CASE lower(status) WHEN 'verified' THEN 0 WHEN 'implemented' THEN 1 WHEN 'accepted' THEN 2 WHEN '' THEN 2 WHEN 'proposed' THEN 3 WHEN 'rejected' THEN 4 WHEN 'abandoned' THEN 5 WHEN 'superseded' THEN 6 ELSE 2 END,
                      saved_at DESC
             LIMIT 40",
        )?;
        rows = fallback
            .query_map(params![project_id, sub], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
    }

    let mut state = SubsystemState {
        subsystem: sub.to_string(),
        matched_by,
        ..Default::default()
    };

    for (id, path, title, slug, status, scope, invariant, tests_json, evidence_json, superseded_by) in rows {
        let source_id = source_id_for(&slug, &path);
        let summary = if !invariant.is_empty() {
            invariant.clone()
        } else {
            decision_sentence(conn, id)?.unwrap_or_else(|| title.clone())
        };
        let tests: Vec<String> = serde_json::from_str(&tests_json).unwrap_or_default();
        let evidence: Vec<String> = serde_json::from_str(&evidence_json).unwrap_or_default();

        if let Some(m) = section_body(conn, id, "Measured")? {
            if let Some(first) = m.lines().map(str::trim).find(|l| !l.is_empty()) {
                let s: String = first.trim_start_matches("- ").chars().take(160).collect();
                state.measurements.push((source_id.clone(), s));
            }
        }
        if let Some(o) = section_body(conn, id, "Open")? {
            for line in o.lines().map(str::trim).filter(|l| !l.is_empty()).take(3) {
                let s: String = line.trim_start_matches("- ").chars().take(160).collect();
                state.open_items.push((source_id.clone(), s));
            }
        }

        let entry = StateEntry {
            source_id,
            path,
            title,
            status: status.clone(),
            scope,
            summary,
            invariant,
            tests,
            evidence,
            superseded_by: superseded_by.clone(),
        };
        if superseded_by.is_some() || status.eq_ignore_ascii_case("superseded") {
            state.superseded.push(entry);
        } else if status.eq_ignore_ascii_case("rejected") || status.eq_ignore_ascii_case("abandoned") {
            state.rejected.push(entry);
        } else if status.eq_ignore_ascii_case("proposed") {
            state.proposed.push(entry);
        } else {
            state.active.push(entry);
        }
    }
    Ok(state)
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ImpactReport {
    pub files: Vec<String>,
    pub affected_defs: Vec<String>,
    pub invariants: Vec<(String, String)>,
    pub rejected: Vec<(String, String)>,
    pub notes: Vec<StateEntry>,
    pub tests: Vec<String>,
}

/// Analyze changed files and line numbers against indexed definitions and notes.
/// Returns affected contracts/invariants, rejected approaches, and the minimal
/// union of regression tests named in affected notes.
pub fn impact_for_changes(
    conn: &Connection,
    project_id: i64,
    changes: &[(String, Vec<u32>)],
) -> Result<ImpactReport> {
    use std::collections::{BTreeSet, HashSet};
    let mut report = ImpactReport::default();
    let mut seen_notes: HashSet<i64> = HashSet::new();
    let mut seen_defs: HashSet<String> = HashSet::new();
    let mut test_set: BTreeSet<String> = BTreeSet::new();

    for (path, lines) in changes {
        if !report.files.contains(path) {
            report.files.push(path.clone());
        }
        let mut candidate_notes = crate::graph::notes_for(conn, project_id, crate::graph::Kind::File, path)?;
        for &line in lines {
            if let Some(d) = crate::code::def_enclosing(conn, project_id, path, line)? {
                let label = format!("{}::{} ({}:{})", d.path, d.name, d.line, d.end);
                if seen_defs.insert(label.clone()) {
                    report.affected_defs.push(label);
                }
                for n in crate::graph::notes_for_def(conn, project_id, &d)? {
                    if !candidate_notes.iter().any(|o| o.id == n.id) {
                        candidate_notes.push(n);
                    }
                }
            }
        }
        for n in candidate_notes {
            if !seen_notes.insert(n.id) {
                continue;
            }
            let meta = note_meta(conn, n.id)?;
            let source_id = source_id_for(&meta.slug, &n.path);
            let summary = if !meta.invariant.is_empty() {
                meta.invariant.clone()
            } else {
                decision_sentence(conn, n.id)?.unwrap_or_else(|| n.title.clone())
            };
            for t in &meta.tests {
                test_set.insert(t.clone());
            }
            if !meta.invariant.is_empty() && n.superseded_by.is_none() {
                report.invariants.push((source_id.clone(), meta.invariant.clone()));
            }
            if (meta.status == "rejected" || meta.status == "abandoned") && n.superseded_by.is_none() {
                report.rejected.push((source_id.clone(), summary.clone()));
            }
            report.notes.push(StateEntry {
                source_id,
                path: n.path,
                title: n.title,
                status: meta.status,
                scope: meta.scope,
                summary,
                invariant: meta.invariant,
                tests: meta.tests,
                evidence: meta.evidence,
                superseded_by: n.superseded_by,
            });
        }
    }
    report.tests = test_set.into_iter().collect();
    Ok(report)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ComparableMeasurement {
    pub source_id: String,
    pub path: String,
    pub text: String,
    pub score: usize,
    pub comparable_terms: Vec<String>,
    pub dated: i64,
}

fn workload_tokens(s: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let lower = s.to_ascii_lowercase().replace(',', "");
    for raw in lower.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '.') {
        let tok = raw.trim_matches(|c: char| c == '.' || c == '-');
        if tok.is_empty() {
            continue;
        }
        // Normalize common workload synonyms.
        match tok {
            "10000" | "10k" => { out.insert("10k".into()); }
            "100000" | "100k" => { out.insert("100k".into()); }
            "150000" | "150k" => { out.insert("150k".into()); }
            "30s" | "30-second" | "30-sec" => { out.insert("30s".into()); }
            "sec" | "second" | "seconds" => { out.insert("seconds".into()); }
            "fixed" | "fixed-rate" => { out.insert("fixed-rate".into()); }
            "ms" | "millis" | "milliseconds" => { out.insert("ms".into()); }
            _ if tok.len() >= 2 => { out.insert(tok.to_string()); }
            _ => {}
        }
    }
    out
}

fn trim_complete_fact(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars).collect();
    if let Some(dot) = prefix.rfind(". ") {
        if dot > max_chars / 3 {
            return prefix[..=dot].trim().to_string();
        }
    }
    if let Some(semi) = prefix.rfind("; ") {
        if semi > max_chars / 3 {
            return prefix[..semi].trim().to_string();
        }
    }
    if let Some(sp) = prefix.rfind(' ') {
        return format!("{}…", prefix[..sp].trim_end_matches([',', ';', ':']));
    }
    prefix
}

fn normalize_metric_family(s: &str) -> Option<&'static str> {
    let l = s.to_ascii_lowercase();
    if l.contains("accept") {
        Some("acceptance")
    } else if l.contains("persist") {
        Some("persistence")
    } else if l.contains("deliver") {
        Some("delivery")
    } else if l.contains("receipt") {
        Some("receipt")
    } else {
        None
    }
}

/// Normalize phrase-level duration expressions before token parsing
/// (e.g. `"half a minute"` -> `"30s"`, `"a minute"` -> `"60s"`, `"two minutes"` -> `"120s"`).
fn normalize_duration_phrases(s: &str) -> String {
    s.to_ascii_lowercase()
        .replace("half a minute", "30s")
        .replace("half minute", "30s")
        .replace("two minutes", "120s")
        .replace("one minute", "60s")
        .replace("a minute", "60s")
}

#[derive(Debug, Clone, Default)]
struct MeasurementSpec {
    percentiles: Vec<String>,
    metric_families: Vec<&'static str>,
    session_counts: Vec<u64>,
    composite_counts: Vec<String>,
    throughput_rates: Vec<u64>,
    durations_secs: Vec<u64>,
}

fn is_percentile_token(t: &str) -> bool {
    let Some(rest) = t.strip_prefix('p') else { return false };
    if rest.is_empty() {
        return false;
    }
    let mut dots = 0;
    for ch in rest.chars() {
        if ch == '.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
        } else if !ch.is_ascii_digit() {
            return false;
        }
    }
    let val = rest.parse::<f64>().unwrap_or(-1.0);
    (0.0..=100.0).contains(&val)
}

fn parse_duration_secs(tok: &str, next: &str) -> Option<u64> {
    if let Some(rest) = tok.strip_suffix("-second").or_else(|| tok.strip_suffix("-seconds")).or_else(|| tok.strip_suffix("-sec")) {
        return rest.parse::<u64>().ok();
    }
    if let Some(rest) = tok.strip_suffix('s') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) && !tok.ends_with("/s") {
            return rest.parse::<u64>().ok();
        }
    }
    if let Some(rest) = tok.strip_suffix('m') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return rest.parse::<u64>().ok().map(|v| v * 60);
        }
    }
    if let Ok(v) = tok.parse::<u64>() {
        if matches!(next, "s" | "sec" | "secs" | "second" | "seconds") {
            return Some(v);
        }
        if matches!(next, "m" | "min" | "mins" | "minute" | "minutes") {
            return Some(v * 60);
        }
    }
    None
}

fn parse_scaled_number(tok: &str) -> Option<u64> {
    let clean = tok.trim().to_ascii_lowercase().replace(',', "");
    if let Some(rest) = clean.strip_suffix('k') {
        rest.parse::<u64>().ok().map(|v| v * 1000)
    } else if let Some(rest) = clean.strip_suffix('m') {
        rest.parse::<u64>().ok().map(|v| v * 1_000_000)
    } else {
        clean.parse::<u64>().ok()
    }
}

fn md_heading_level(line: &str) -> Option<usize> {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && t.as_bytes().get(hashes).is_some_and(|&b| b == b' ' || b == b'\t') {
        Some(hashes)
    } else {
        None
    }
}

fn is_planning_heading(line: &str) -> bool {
    let low = line.trim().to_ascii_lowercase();
    low.contains("next experiment")
        || low.contains("next step")
        || low.contains("future work")
        || low.contains("todo")
}

/// Remove planning/future sections and their deeper child headings while
/// preserving peer or higher-level headings that follow them (e.g. `## Trial B`).
fn strip_future_sections(md: &str) -> String {
    let mut out = String::new();
    let mut skip_level: Option<usize> = None;
    for line in md.lines() {
        if let Some(level) = md_heading_level(line) {
            if let Some(sl) = skip_level {
                if level <= sl {
                    skip_level = None;
                } else {
                    continue;
                }
            }
            if is_planning_heading(line) {
                skip_level = Some(level);
                continue;
            }
        } else if skip_level.is_some() {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Extract typed decimal percentile (`p95`, `p99`, `p99.9`), session/user count,
/// throughput-rate, and duration constraints from a query or measurement text.
/// Preserves punctuation boundaries (`,`, `;`, `.`, newline) so `"sessions, 500"`
/// or `"sessions.\n3. Increase"` never bind subgroup/list numbers as session counts.
fn parse_measurement_spec(s: &str) -> MeasurementSpec {
    let low = normalize_duration_phrases(s);
    let mut spec = MeasurementSpec::default();
    // Insert explicit boundary markers `§` for clause/line breaks while keeping
    // thousands commas inside digits (`10,000`) intact.
    let chars: Vec<char> = low.chars().collect();
    let mut norm = String::with_capacity(low.len() + 16);
    for i in 0..chars.len() {
        let c = chars[i];
        let prev_d = i > 0 && chars[i - 1].is_ascii_digit();
        let next_d = chars.get(i + 1).is_some_and(char::is_ascii_digit);
        match c {
            '\n' | '\r' | '|' | ';' | '(' | ')' | '[' | ']' | '"' => norm.push_str(" § "),
            ',' if prev_d && next_d => norm.push(','),
            ',' | '?' | '!' => norm.push_str(" § "),
            '.' if prev_d && next_d => norm.push('.'),
            '.' => norm.push_str(" § "),
            ':' if prev_d && next_d => norm.push(':'),
            ':' => norm.push(':'),
            _ => norm.push(c),
        }
    }
    let raw_toks: Vec<&str> = norm
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .collect();

    for i in 0..raw_toks.len() {
        let t = raw_toks[i];
        if t == "§" {
            continue;
        }
        let prev = if i > 0 { raw_toks[i - 1] } else { "" };
        let next = raw_toks.get(i + 1).copied().unwrap_or("");
        let next2 = raw_toks.get(i + 2).copied().unwrap_or("");
        let prev_clean = prev.trim_end_matches([':', '=']);
        let next_is_bound = next == "§" || next.is_empty();
        let next2_is_bound = next2 == "§" || next2.is_empty();
        if let Some(fam) = normalize_metric_family(t) {
            if !spec.metric_families.contains(&fam) {
                spec.metric_families.push(fam);
            }
        }
        if is_percentile_token(t) && !spec.percentiles.iter().any(|p| p == t) {
            spec.percentiles.push(t.to_string());
            continue;
        }
        let next_dur = if next_is_bound { "" } else { next };
        if let Some(secs) = parse_duration_secs(t, next_dur) {
            if !spec.durations_secs.contains(&secs) {
                spec.durations_secs.push(secs);
            }
            continue;
        }
        // Check throughput suffix attached directly (e.g. `5k/s`, `10000/s`, `2k/sec`).
        if let Some(num_part) = t.strip_suffix("/s").or_else(|| t.strip_suffix("/sec")) {
            if let Some(v) = parse_scaled_number(num_part) {
                if !spec.throughput_rates.contains(&v) {
                    spec.throughput_rates.push(v);
                }
            }
            continue;
        }
        // Check slash-delimited multi-count breakdown (e.g. `500/3/487/9 sessions`) so
        // composite counts are matched strictly rather than silently dropped.
        if t.contains('/') {
            let segs: Vec<&str> = t.split('/').collect();
            if segs.len() >= 2 && segs.iter().all(|seg| parse_scaled_number(seg).is_some()) {
                let norm_cc = segs
                    .iter()
                    .map(|seg| parse_scaled_number(seg).unwrap().to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                if !spec.composite_counts.contains(&norm_cc) {
                    spec.composite_counts.push(norm_cc);
                }
                continue;
            }
        }
        let Some(v) = parse_scaled_number(t) else { continue };
        // Explicit key=value forms (`sessions=10000`, `connected 10000`) with NO clause break.
        let is_rate = !next_is_bound
            && (next == "messages/s"
                || next == "msg/s"
                || next == "msgs/s"
                || next == "sends/s"
                || next == "req/s"
                || next == "rps"
                || (next == "per" && !next2_is_bound && next2.starts_with("sec"))
                || ((next.starts_with("msg") || next.starts_with("message")) && !next2_is_bound && next2.starts_with("per")));
        let prev_is_label = prev != "§"
            && matches!(prev_clean, "connected" | "connections" | "sessions" | "users" | "concurrent" | "clients");
        let next_is_session = !next_is_bound
            && (next.starts_with("session")
                || next.starts_with("user")
                || next.starts_with("concurrent")
                || next.starts_with("conn")
                || next.starts_with("socket"));
        let next2_is_session = !next_is_bound
            && !next2_is_bound
            && (next == "connected" || next == "concurrent" || next == "local" || next == "active")
            && (next2.starts_with("session") || next2.starts_with("user") || next2.starts_with("conn"));
        // Exclude tiny un-contextualized list numbers even if preceded by `sessions:`.
        let is_session = next_is_session || next2_is_session || (prev_is_label && (prev.ends_with(':') || prev.ends_with('=') || prev_clean == "connected" || v >= 10));
        if is_rate {
            if !spec.throughput_rates.contains(&v) {
                spec.throughput_rates.push(v);
            }
        } else if is_session {
            if !spec.session_counts.contains(&v) {
                spec.session_counts.push(v);
            }
        }
    }
    spec
}

/// Strictly verify whether a candidate text satisfies all percentile, duration,
/// session-count, and throughput-rate constraints requested by `q_spec`.
fn satisfies_measurement_spec(q_spec: &MeasurementSpec, cand_spec: &MeasurementSpec) -> bool {
    for p in &q_spec.percentiles {
        if !cand_spec.percentiles.iter().any(|cp| cp == p) {
            return false;
        }
    }
    if !q_spec.composite_counts.is_empty() {
        if !q_spec.composite_counts.iter().all(|cc| cand_spec.composite_counts.contains(cc)) {
            return false;
        }
    }
    if !q_spec.session_counts.is_empty() {
        if cand_spec.session_counts.is_empty() {
            return false;
        }
        if !q_spec.session_counts.iter().any(|qv| cand_spec.session_counts.contains(qv)) {
            return false;
        }
    }
    if !q_spec.throughput_rates.is_empty() {
        if !q_spec.throughput_rates.iter().any(|qv| cand_spec.throughput_rates.contains(qv)) {
            return false;
        }
    }
    if !q_spec.durations_secs.is_empty() {
        if cand_spec.durations_secs.is_empty() {
            return false;
        }
        if !q_spec.durations_secs.iter().any(|qv| cand_spec.durations_secs.contains(qv)) {
            return false;
        }
    }
    true
}

/// Describe the explicit constraints in a metric query so a missing-match
/// answer clearly names what condition was unavailable.
pub fn measurement_query_conditions(query: &str) -> String {
    let spec = parse_measurement_spec(query);
    let mut parts = Vec::new();
    if !spec.percentiles.is_empty() {
        parts.push(format!("percentile={}", spec.percentiles.join(",")));
    }
    if !spec.composite_counts.is_empty() {
        parts.push(format!("breakdown={}", spec.composite_counts.join(",")));
    }
    if !spec.session_counts.is_empty() {
        parts.push(format!("sessions={}", spec.session_counts.iter().map(u64::to_string).collect::<Vec<_>>().join(",")));
    }
    if !spec.throughput_rates.is_empty() {
        parts.push(format!("rate={}/s", spec.throughput_rates.iter().map(u64::to_string).collect::<Vec<_>>().join(",")));
    }
    if !spec.durations_secs.is_empty() {
        parts.push(format!("duration={}s", spec.durations_secs.iter().map(u64::to_string).collect::<Vec<_>>().join(",")));
    }
    if parts.is_empty() {
        "requested metric/workload".to_string()
    } else {
        parts.join(", ")
    }
}

/// True if `query` asks for an explicit latency/percentile metric (`p50`, `p95`, `p99`, `p99.9`, `ms`, `latency`).
pub fn query_wants_metric(query: &str) -> bool {
    let low = query.to_ascii_lowercase();
    low.split(|c: char| c.is_whitespace() || matches!(c, '|' | ':' | ';' | ',' | '(' | ')' | '[' | ']' | '"' | '?'))
        .map(|t| t.trim_matches('.'))
        .any(|t| is_percentile_token(t) || matches!(t, "ms" | "latency"))
}

/// Rank `Measured` bullets across live notes by workload/metric comparability
/// before using date/recency as a tie-breaker. Strictly rejects incompatible
/// percentiles (e.g. p95 for p99), incompatible session counts (10k for 50k),
/// and throughput-vs-session unit mismatches.
pub fn find_comparable_measurement(
    conn: &Connection,
    project_id: i64,
    query: &str,
) -> Result<Option<ComparableMeasurement>> {
    let q_toks = workload_tokens(query);
    if q_toks.is_empty() {
        return Ok(None);
    }
    let q_spec = parse_measurement_spec(query);
    let wants_metric = query_wants_metric(query);
    let key_metrics: &[&str] = &["p50", "p95", "p99", "ms", "10k", "100k", "150k", "30s", "peak", "persistence", "fixed-rate", "reconnect"];
    let mut stmt = conn.prepare(
        "SELECT n.id, n.path, n.note_slug, coalesce(n.dated, n.saved_at), s.body
         FROM notes n JOIN sections s ON s.note_id = n.id
         WHERE n.project_id = ?1 AND n.deleted_at IS NULL AND n.superseded_by IS NULL AND s.name = 'Measured'",
    )?;
    let mut best: Option<ComparableMeasurement> = None;
    for row in stmt.query_map([project_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?))
    })? {
        let (_id, path, slug, dated, body) = row?;
        for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let clean = line.trim_start_matches("- ").trim();
            if clean.is_empty() {
                continue;
            }
            let cand_spec = parse_measurement_spec(clean);
            if !satisfies_measurement_spec(&q_spec, &cand_spec) {
                continue;
            }
            let l_toks = workload_tokens(clean);
            let mut matched: Vec<String> = q_toks.intersection(&l_toks).cloned().collect();
            if matched.is_empty() {
                continue;
            }
            if wants_metric && !matched.iter().any(|t| is_percentile_token(t) || matches!(t.as_str(), "ms" | "latency")) {
                continue;
            }
            matched.sort();
            let weighted_score: usize = matched
                .iter()
                .map(|t| if key_metrics.contains(&t.as_str()) { 3 } else { 1 })
                .sum();
            let better = match &best {
                None => true,
                Some(b) => (weighted_score, dated) > (b.score, b.dated),
            };
            if better {
                best = Some(ComparableMeasurement {
                    source_id: source_id_for(&slug, &path),
                    path: path.clone(),
                    text: trim_complete_fact(clean, 240),
                    score: weighted_score,
                    comparable_terms: matched,
                    dated,
                });
            }
        }
    }
    Ok(best)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ConflictPair {
    pub source_id: String,
    pub path: String,
    pub contradicts: String,
}

/// Detect active (non-superseded) notes declaring `contradicts:` in frontmatter.
pub fn detect_conflicts(conn: &Connection, project_id: i64, scope_prefix: Option<&str>) -> Result<Vec<ConflictPair>> {
    let mut stmt = conn.prepare(
        "SELECT path, note_slug, scope, meta_json FROM notes
         WHERE project_id = ?1 AND deleted_at IS NULL AND superseded_by IS NULL AND meta_json != '{}'",
    )?;
    let mut out = Vec::new();
    for row in stmt.query_map([project_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
    })? {
        let (path, slug, scope, meta_json) = row?;
        if let Some(pref) = scope_prefix {
            let p = pref.to_ascii_lowercase();
            let s = scope.to_ascii_lowercase();
            if !p.is_empty() && s != p && !s.starts_with(&format!("{p}.")) {
                continue;
            }
        }
        let Ok(fm) = serde_json::from_str::<chunk::Frontmatter>(&meta_json) else { continue };
        for c in fm.contradicts {
            if !c.is_empty() {
                out.push(ConflictPair {
                    source_id: source_id_for(&slug, &path),
                    path: path.clone(),
                    contradicts: c,
                });
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct BriefCandidate {
    pub note_id: i64,
    pub path: String,
    pub title: String,
    pub meta: NoteMeta,
    pub decision: Option<String>,
    pub overlap: usize,
    pub is_tool: bool,
    pub dated: i64,
}

/// Recall candidate notes for `brief` without being choked by `search`'s
/// single-hit confidence/policy gate. Expands common engineering aliases and
/// scores by distinct task concepts covered so a multi-concept invariant
/// (e.g. `fanout` + `ack`) beats an isolated single-word hit.
pub fn brief_candidates(conn: &Connection, project_id: i64, task: &str, limit: usize) -> Result<Vec<BriefCandidate>> {
    let lower = task.to_ascii_lowercase();
    let mentions_mc = lower.contains("memorycastle") || lower.contains("memcastle") || lower.contains("graphify");
    let mut expanded = lower.clone();
    if lower.contains("acknowledg") { expanded.push_str(" ack acks"); }
    if lower.contains("fanout") { expanded.push_str(" fan-out"); }
    if lower.contains("copies") || lower.contains("copy") { expanded.push_str(" clone copy"); }
    if lower.contains("persist") { expanded.push_str(" wal persist"); }

    let q_words: std::collections::HashSet<String> = crate::search::content_words(&expanded).into_iter().collect();
    if q_words.is_empty() {
        return Ok(Vec::new());
    }

    let mut stmt = conn.prepare(
        "SELECT id, path, title, note_slug, status, scope, invariant, tests_json, evidence_json, content_hash, coalesce(dated, saved_at), content
         FROM notes
         WHERE project_id = ?1 AND deleted_at IS NULL AND superseded_by IS NULL",
    )?;
    let mut out = Vec::new();
    let is_tool_text = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("memorycastle")
            || l.contains("memcastle")
            || l.contains("graphify")
            || l.contains("graph-comparison")
            || l.contains("tool-comparison")
            || l.contains("-review")
            || l.contains("-retest")
            || l.contains("benchmark-cognee")
            || l.contains("benchmark-mem0")
    };
    let lower_q = task.to_ascii_lowercase();
    let mut alias_extra = String::new();
    if lower_q.contains("acknowledg") || lower_q.contains("ack") {
        alias_extra.push_str(" ack acks acknowledgment confirmation receipt");
    }
    if lower_q.contains("fanout") || lower_q.contains("fan-out") {
        alias_extra.push_str(" fanout fan-out worker");
    }
    if lower_q.contains("losing") || lower_q.contains("preserv") || lower_q.contains("keep") {
        alias_extra.push_str(" preserve survive keep reset");
    }
    let q_words_ext: std::collections::HashSet<String> = crate::search::content_words(&format!("{lower_q} {alias_extra}")).into_iter().collect();
    // Extract explicit symbol names (containing `_` or `::`) from the task for exact boosting.
    let explicit_syms: Vec<String> = task
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`' | '"' | '\''))
        .filter(|t| t.len() >= 4 && (t.contains('_') || t.contains("::")))
        .map(|t| t.trim_end_matches('.').to_string())
        .collect();

    for row in stmt.query_map([project_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, Vec<u8>>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, String>(11)?,
        ))
    })? {
        let (id, path, title, slug, status, scope, invariant, tests_json, evidence_json, hash, dated, content) = row?;
        let decision = decision_sentence(conn, id)?;
        let file_name = std::path::Path::new(&path).file_name().and_then(|s| s.to_str()).unwrap_or(&path);
        let is_tool = !mentions_mc
            && (is_tool_text(file_name)
                || is_tool_text(&title)
                || is_tool_text(&invariant)
                || decision.as_deref().is_some_and(is_tool_text));
        let mut hay = format!("{path} {title} {scope} {invariant} ");
        hay.push_str(&content.chars().take(1600).collect::<String>());
        let n_words: std::collections::HashSet<String> = crate::search::content_words(&hay).into_iter().collect();
        let body_overlap = q_words_ext.intersection(&n_words).count();
        if body_overlap == 0 && explicit_syms.is_empty() {
            continue;
        }
        // Weight title + invariant + Decision coverage 2x higher than incidental context words.
        let head_text = format!("{title} {invariant} {}", decision.as_deref().unwrap_or(""));
        let head_words: std::collections::HashSet<String> = crate::search::content_words(&head_text).into_iter().collect();
        let head_overlap = q_words_ext.intersection(&head_words).count();
        let sym_boost: usize = explicit_syms
            .iter()
            .filter(|s| {
                let short = s.rsplit("::").next().unwrap_or(s);
                content.contains(s.as_str()) || content.contains(short)
            })
            .count()
            * 5;
        let overlap = body_overlap + head_overlap + sym_boost;
        if overlap == 0 {
            continue;
        }
        let meta = NoteMeta {
            slug,
            status,
            scope,
            invariant,
            tests: serde_json::from_str(&tests_json).unwrap_or_default(),
            evidence: serde_json::from_str(&evidence_json).unwrap_or_default(),
            fingerprint: hex_fingerprint(&hash),
        };
        out.push(BriefCandidate { note_id: id, path, title, meta, decision, overlap, is_tool, dated });
    }
    out.sort_by(|a, b| {
        a.is_tool
            .cmp(&b.is_tool)
            .then_with(|| b.overlap.cmp(&a.overlap))
            .then_with(|| crate::chunk::status_rank(&a.meta.status, None).cmp(&crate::chunk::status_rank(&b.meta.status, None)))
            .then_with(|| a.meta.invariant.is_empty().cmp(&b.meta.invariant.is_empty()))
            .then_with(|| b.dated.cmp(&a.dated))
    });
    out.truncate(limit);
    Ok(out)
}

/// Individual observation parsed from a raw log line or Markdown table cell,
/// keyed by run, stage, metric family, statistic, and unit.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Observation {
    pub run_id: String,
    pub stage: String,
    pub metric: String,
    pub stat: String,
    pub value: String,
    pub unit: String,
    pub source_id: String,
    pub conditions: String,
    pub score: usize,
}

/// Parse one raw trial line such as
/// `persisted 4397 ms p50 p95 p99 max 36.23 67.13 77.59 90.66`
/// into separate per-statistic observations.
fn parse_raw_trial_observations(
    line: &str,
    run_id: &str,
    stage: &str,
    source_id: &str,
    doc_spec: &MeasurementSpec,
    durations_secs: &[u64],
) -> Vec<Observation> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let Some(first) = toks.first() else { return Vec::new() };
    let Some(metric) = normalize_metric_family(first) else { return Vec::new() };
    let Some(unit_idx) = toks.iter().position(|&t| t == "ms") else { return Vec::new() };
    let stats: Vec<&str> = toks[unit_idx + 1..]
        .iter()
        .copied()
        .take_while(|t| is_percentile_token(t) || *t == "max" || *t == "min" || *t == "avg" || *t == "mean")
        .collect();
    let values: Vec<&str> = toks[unit_idx + 1 + stats.len()..]
        .iter()
        .copied()
        .take(stats.len())
        .collect();
    if stats.is_empty() || values.len() < stats.len() {
        return Vec::new();
    }
    let mut cond_parts = Vec::new();
    if !doc_spec.session_counts.is_empty() {
        cond_parts.push(format!(
            "sessions={}",
            doc_spec.session_counts.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
        ));
    }
    if !durations_secs.is_empty() {
        cond_parts.push(format!("duration={}s", durations_secs[0]));
    }
    let cond = cond_parts.join(", ");
    stats
        .into_iter()
        .zip(values.into_iter())
        .map(|(st, val)| Observation {
            run_id: run_id.to_string(),
            stage: stage.to_string(),
            metric: metric.to_string(),
            stat: st.to_string(),
            value: val.to_string(),
            unit: "ms".to_string(),
            source_id: source_id.to_string(),
            conditions: cond.clone(),
            score: 0,
        })
        .collect()
}

/// Select the single best compatible `Observation` across `bench/**/*.md` and
/// `bench/**/*.txt`. Strictly enforces metric family (`acceptance`, `persistence`,
/// `delivery`, `receipt`), exact percentile (`p50`, `p95`, `p99`, `p99.9`),
/// stage (`control`, `burst`, `social`, `peak`), session count, throughput rate,
/// and duration (including `"half a minute"` -> `30s` and nominal `30.0017s` -> `30s`).
pub fn find_bench_observation(root: &Path, query: &str) -> Option<Observation> {
    let q_toks = workload_tokens(&normalize_duration_phrases(query));
    if !query_wants_metric(query) {
        return None;
    }
    let q_spec = parse_measurement_spec(query);
    let bench_dir = root.join("bench");
    if !bench_dir.is_dir() {
        return None;
    }
    let mut stack = vec![bench_dir];
    let mut best: Option<Observation> = None;
    let mut files_checked = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext != "md" && ext != "txt" {
                continue;
            }
            files_checked += 1;
            if files_checked > 96 {
                return best;
            }
            let Ok(content) = std::fs::read_to_string(&p) else { continue };
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().into_owned();
            // Exclude future-work / next-experiments sections from run-configuration extraction.
            let active_md = if ext == "md" { strip_future_sections(&content) } else { content.clone() };
            let doc_head: String = active_md.chars().take(6000).collect();
            let doc_toks = workload_tokens(&format!("{rel} {doc_head}"));
            let doc_spec = parse_measurement_spec(&doc_head);

            if ext == "txt" {
                let mut cur_stage = String::new();
                let mut cur_dur: Vec<u64> = doc_spec.durations_secs.clone();
                let mut cur_sessions: Vec<u64> = doc_spec.session_counts.clone();
                let lines: Vec<&str> = content.lines().collect();
                for (idx, line) in lines.iter().enumerate() {
                    let t = line.trim();
                    let t_low = t.to_ascii_lowercase();
                    if let Some(first_word) = t_low.split_whitespace().next() {
                        if matches!(first_word, "control" | "burst" | "social" | "peak") && !t_low.contains("p95") {
                            cur_stage = first_word.to_string();
                            cur_dur = Vec::new();
                            cur_sessions = Vec::new();
                        }
                    }
                    if t_low.starts_with("stage ") {
                        if let Some(st) = t_low.strip_prefix("stage ").and_then(|r| r.split_whitespace().next()) {
                            cur_stage = st.to_string();
                            cur_dur = Vec::new();
                            cur_sessions = Vec::new();
                        }
                    }
                    let line_spec = parse_measurement_spec(t);
                    if !line_spec.session_counts.is_empty() {
                        cur_sessions = line_spec.session_counts;
                    }
                    let line_toks: Vec<&str> = t_low.split_whitespace().collect();
                    for wi in 0..line_toks.len().saturating_sub(1) {
                        if line_toks[wi] == "seconds" {
                            let prev_w = if wi > 0 { line_toks[wi - 1] } else { "" };
                            if prev_w != "drain" {
                                if let Ok(sec_f) = line_toks[wi + 1].parse::<f64>() {
                                    cur_dur = vec![sec_f.round() as u64];
                                }
                            }
                        }
                    }
                    let mut block_spec = doc_spec.clone();
                    if !cur_sessions.is_empty() {
                        block_spec.session_counts = cur_sessions.clone();
                    }
                    let source_id = format!("{rel}:{}", idx + 1);
                    for mut obs in parse_raw_trial_observations(t, &rel, &cur_stage, &source_id, &block_spec, &cur_dur) {
                        let mut cand_spec = MeasurementSpec::default();
                        cand_spec.percentiles.push(obs.stat.clone());
                        cand_spec.metric_families.push(normalize_metric_family(&obs.metric).unwrap_or("persistence"));
                        cand_spec.session_counts = block_spec.session_counts.clone();
                        cand_spec.throughput_rates = block_spec.throughput_rates.clone();
                        cand_spec.durations_secs = cur_dur.clone();
                        if !satisfies_measurement_spec(&q_spec, &cand_spec) {
                            continue;
                        }
                        if !q_spec.metric_families.is_empty() && !q_spec.metric_families.iter().any(|&f| f == obs.metric) {
                            continue;
                        }
                        // Stage match check when query names a stage.
                        let wants_stage: Vec<&str> = ["control", "burst", "social", "peak"]
                            .into_iter()
                            .filter(|s| q_toks.contains(*s))
                            .collect();
                        if !wants_stage.is_empty() && !wants_stage.iter().any(|s| obs.stage.contains(s)) {
                            continue;
                        }
                        let mut combined = doc_toks.clone();
                        combined.extend(workload_tokens(&obs.stage));
                        combined.insert(obs.metric.clone());
                        combined.insert(obs.stat.clone());
                        let overlap = q_toks.intersection(&combined).count();
                        obs.score = overlap * 3 + if !wants_stage.is_empty() { 10 } else { 0 };
                        let better = best.as_ref().is_none_or(|b| (obs.score, obs.source_id.as_str()) > (b.score, b.source_id.as_str()));
                        if better {
                            best = Some(obs);
                        }
                    }
                }
                continue;
            }

            // Markdown table: bind each table to its OWN nearest heading/prose section
            // (and row-level Sessions/Rate columns when present) so two trial tables in
            // one document never inherit each other's scale. Skip planning sections and
            // their children, then resume cleanly at the next peer/higher heading.
            let mut header_cols: Vec<String> = Vec::new();
            let mut in_table = false;
            let mut skip_level: Option<usize> = None;
            let mut resumed_after_planning = false;
            let mut section_prose = String::new();
            let mut section_spec = MeasurementSpec::default();
            let mut preamble_prose = String::new();
            let mut saw_first_table = false;
            for (idx, line) in content.lines().enumerate() {
                let t = line.trim();
                if let Some(level) = md_heading_level(t) {
                    if let Some(sl) = skip_level {
                        if level <= sl {
                            skip_level = None;
                            resumed_after_planning = true;
                        } else {
                            continue;
                        }
                    }
                    if is_planning_heading(t) {
                        skip_level = Some(level);
                        header_cols.clear();
                        in_table = false;
                        section_prose.clear();
                        section_spec = MeasurementSpec::default();
                        continue;
                    }
                    header_cols.clear();
                    in_table = false;
                    section_prose.clear();
                    section_prose.push_str(t);
                    section_prose.push('\n');
                    section_spec = parse_measurement_spec(&section_prose);
                    continue;
                }
                if skip_level.is_some() {
                    continue;
                }
                if t.starts_with('|') && (t.contains("p95") || t.contains("p99") || t.contains("p50")) && !t.contains("---") {
                    header_cols = t.split('|').map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
                    in_table = true;
                    saw_first_table = true;
                    continue;
                }
                if !t.starts_with('|') {
                    if in_table {
                        // Ending a table resets section prose so the next table binds its own context.
                        header_cols.clear();
                        in_table = false;
                        section_prose.clear();
                    }
                    section_prose.push_str(t);
                    section_prose.push('\n');
                    section_spec = parse_measurement_spec(&section_prose);
                    if !saw_first_table && !resumed_after_planning {
                        preamble_prose.push_str(t);
                        preamble_prose.push('\n');
                    }
                    continue;
                }
                if !(t.starts_with('|') && !t.contains("---") && t.chars().any(|c| c.is_ascii_digit()) && !header_cols.is_empty()) {
                    continue;
                }
                let cells: Vec<&str> = t.split('|').map(str::trim).filter(|c| !c.is_empty()).collect();
                if cells.len() != header_cols.len() {
                    continue;
                }
                let stage = cells[0].to_ascii_lowercase();
                let mut rate_cols = Vec::new();
                let mut session_cols = Vec::new();
                for (h, v) in header_cols.iter().zip(cells.iter()) {
                    let hl = h.to_ascii_lowercase();
                    if hl.contains("msg/s") || hl.contains("req/s") || hl.contains("rps") || hl.contains("achieved") || hl.contains("rate") {
                        if let Some(num) = parse_scaled_number(v) {
                            rate_cols.push(num);
                        }
                    } else if hl.contains("session") || hl.contains("concurren") || hl.contains("connected") {
                        if let Some(num) = parse_scaled_number(v) {
                            session_cols.push(num);
                        }
                    }
                }
                // After resuming past a planning section, never inherit earlier trials' preamble context.
                let preamble_spec = if resumed_after_planning {
                    MeasurementSpec::default()
                } else {
                    parse_measurement_spec(&preamble_prose)
                };
                let eff_sessions = if !session_cols.is_empty() {
                    session_cols
                } else if !rate_cols.is_empty() {
                    Vec::new()
                } else if !section_spec.session_counts.is_empty() {
                    section_spec.session_counts.clone()
                } else {
                    preamble_spec.session_counts.clone()
                };
                let eff_durs = if !section_spec.durations_secs.is_empty() {
                    section_spec.durations_secs.clone()
                } else {
                    preamble_spec.durations_secs.clone()
                };
                let sessions = eff_sessions;
                let rates = if !rate_cols.is_empty() { rate_cols } else if !section_spec.throughput_rates.is_empty() { section_spec.throughput_rates.clone() } else { preamble_spec.throughput_rates.clone() };
                let mut cond_parts = Vec::new();
                if !sessions.is_empty() {
                    cond_parts.push(format!("sessions={}", sessions.iter().map(u64::to_string).collect::<Vec<_>>().join(",")));
                }
                if !eff_durs.is_empty() {
                    cond_parts.push(format!("duration={}s", eff_durs[0]));
                }
                let cond = cond_parts.join(", ");
                let source_id = format!("{rel}:{}", idx + 1);
                for (h, v) in header_cols.iter().zip(cells.iter()) {
                    let Some(metric) = normalize_metric_family(h) else { continue };
                    let h_low = h.to_ascii_lowercase();
                    let stat = h_low
                        .split(|c: char| !c.is_alphanumeric() && c != '.')
                        .find(|tok| is_percentile_token(tok))
                        .unwrap_or("")
                        .to_string();
                    if stat.is_empty() {
                        continue;
                    }
                    // Reject slash-packed multi-percentile cells (`36 / 169 / 262 ms`) for single-observation selection.
                    if v.contains('/') {
                        continue;
                    }
                    let mut cand_spec = MeasurementSpec::default();
                    cand_spec.percentiles.push(stat.clone());
                    cand_spec.metric_families.push(metric);
                    cand_spec.session_counts = sessions.clone();
                    cand_spec.throughput_rates = rates.clone();
                    cand_spec.durations_secs = eff_durs.clone();
                    if !satisfies_measurement_spec(&q_spec, &cand_spec) {
                        continue;
                    }
                    if !q_spec.metric_families.is_empty() && !q_spec.metric_families.iter().any(|&f| f == metric) {
                        continue;
                    }
                    let wants_stage: Vec<&str> = ["control", "burst", "social", "peak"]
                        .into_iter()
                        .filter(|s| q_toks.contains(*s))
                        .collect();
                    if !wants_stage.is_empty() && !wants_stage.iter().any(|s| stage.contains(s)) {
                        continue;
                    }
                    let mut combined = doc_toks.clone();
                    combined.extend(workload_tokens(&stage));
                    combined.insert(metric.to_string());
                    combined.insert(stat.clone());
                    let overlap = q_toks.intersection(&combined).count();
                    let score = overlap * 3 + if !wants_stage.is_empty() { 10 } else { 0 };
                    let obs = Observation {
                        run_id: rel.clone(),
                        stage: stage.clone(),
                        metric: metric.to_string(),
                        stat,
                        value: v.trim_end_matches(" ms").to_string(),
                        unit: "ms".to_string(),
                        source_id: source_id.clone(),
                        conditions: cond.clone(),
                        score,
                    };
                    let better = best.as_ref().is_none_or(|b| (obs.score, obs.source_id.as_str()) > (b.score, b.source_id.as_str()));
                    if better {
                        best = Some(obs);
                    }
                }
            }
        }
    }
    best
}

/// Search `bench/**/*.md` and `bench/**/*.txt` reports directly when a
/// metric/percentile query has no matching journal `Measured` bullet.
/// Strictly enforces percentile, session/user count, and throughput-rate checks
/// against the enclosing document's workload description.
pub fn find_bench_report_measurement(root: &Path, query: &str) -> Option<ComparableMeasurement> {
    let q_toks = workload_tokens(query);
    if !query_wants_metric(query) {
        return None;
    }
    let q_spec = parse_measurement_spec(query);
    let bench_dir = root.join("bench");
    if !bench_dir.is_dir() {
        return None;
    }
    let mut stack = vec![bench_dir];
    let mut best: Option<ComparableMeasurement> = None;
    let mut files_checked = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "md" || e == "txt") {
                files_checked += 1;
                if files_checked > 96 {
                    return best;
                }
                let Ok(content) = std::fs::read_to_string(&p) else { continue };
                let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().into_owned();
                let doc_head: String = content.chars().take(1800).collect();
                let doc_toks = workload_tokens(&format!("{rel} {doc_head}"));
                let doc_spec = parse_measurement_spec(&doc_head);
                let is_txt = p.extension().is_some_and(|e| e == "txt");
                if is_txt {
                    // Raw trial output format: track enclosing stage header (e.g. `=== peak ===` or `stage peak`).
                    let mut cur_stage = String::new();
                    for (idx, line) in content.lines().enumerate() {
                        let t = line.trim();
                        let t_low = t.to_ascii_lowercase();
                        if t_low.contains("control") || t_low.contains("burst") || t_low.contains("social") || t_low.contains("peak") {
                            if !t_low.contains("p50") && !t_low.contains("p95") && !t_low.contains("p99") {
                                cur_stage = t.to_string();
                            }
                        }
                        if t_low.contains("persisted") && t_low.contains("p99") && t_low.contains("ms") {
                            let mut cand_spec = parse_measurement_spec(t);
                            if cand_spec.session_counts.is_empty() {
                                cand_spec.session_counts = doc_spec.session_counts.clone();
                            }
                            if cand_spec.throughput_rates.is_empty() {
                                cand_spec.throughput_rates = doc_spec.throughput_rates.clone();
                            }
                            if cand_spec.durations_secs.is_empty() {
                                cand_spec.durations_secs = doc_spec.durations_secs.clone();
                            }
                            // Check for raw `sent N seconds 30.00` nearby if duration wasn't in header.
                            if cand_spec.durations_secs.is_empty() {
                                for back in content.lines().skip(idx.saturating_sub(8)).take(9) {
                                    let bl = back.to_ascii_lowercase();
                                    if let Some(pos) = bl.find("seconds ") {
                                        let num_s: String = bl[pos + 8..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                                        if let Ok(sec_f) = num_s.parse::<f64>() {
                                            cand_spec.durations_secs.push(sec_f.round() as u64);
                                            break;
                                        }
                                    }
                                }
                            }
                            if !satisfies_measurement_spec(&q_spec, &cand_spec) {
                                continue;
                            }
                            let stage_toks = workload_tokens(&cur_stage);
                            let stage_bonus = q_toks.intersection(&stage_toks).count() * 6;
                            let mut combined = doc_toks.clone();
                            combined.extend(stage_toks);
                            combined.extend(workload_tokens(t));
                            let mut matched: Vec<String> = q_toks.intersection(&combined).cloned().collect();
                            matched.sort();
                            let score = matched.len() * 2 + stage_bonus;
                            let text = if cur_stage.is_empty() {
                                t.to_string()
                            } else {
                                format!("{cur_stage} | {t}")
                            };
                            if best.as_ref().is_none_or(|b| (score, rel.as_str()) > (b.score, b.path.as_str())) {
                                best = Some(ComparableMeasurement {
                                    source_id: format!("{rel}:{}", idx + 1),
                                    path: rel.clone(),
                                    text: trim_complete_fact(&text, 240),
                                    score,
                                    comparable_terms: matched,
                                    dated: 0,
                                });
                            }
                        }
                    }
                    continue;
                }
                let mut header_cols: Vec<String> = Vec::new();
                for (idx, line) in content.lines().enumerate() {
                    let t = line.trim();
                    if t.starts_with('|') && (t.contains("p95") || t.contains("p99") || t.contains("p50")) && !t.contains("---") {
                        header_cols = t.split('|').map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
                        continue;
                    }
                    if t.starts_with('|') && !t.contains("---") && t.chars().any(|c| c.is_ascii_digit()) && !header_cols.is_empty() {
                        let cells: Vec<&str> = t.split('|').map(str::trim).filter(|c| !c.is_empty()).collect();
                        if cells.len() == header_cols.len() {
                            let row_text = header_cols
                                .iter()
                                .zip(cells.iter())
                                .map(|(h, v)| format!("{h}: {v}"))
                                .collect::<Vec<_>>()
                                .join(" | ");
                            // Build candidate spec from header context + non-copy table cells so
                            // `Copies: 4,397` is never misread as a session count and
                            // `Target msg/s: 10,000` is classified as a throughput rate, not sessions!
                            let mut rate_cols = Vec::new();
                            let non_copy_text: String = header_cols
                                .iter()
                                .zip(cells.iter())
                                .filter(|(h, _)| {
                                    let hl = h.to_ascii_lowercase();
                                    !hl.contains("copies") && !hl.contains("busiest") && !hl.contains("rss") && !hl.contains("cpu")
                                })
                                .filter_map(|(h, v)| {
                                    let hl = h.to_ascii_lowercase();
                                    if hl.contains("msg/s") || hl.contains("req/s") || hl.contains("rps") || hl.contains("achieved") || hl.contains("rate") {
                                        if let Some(num) = parse_scaled_number(v) {
                                            rate_cols.push(num);
                                        }
                                        None
                                    } else {
                                        Some(format!("{h}: {v}"))
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join(" | ");
                            let mut cand_spec = parse_measurement_spec(&non_copy_text);
                            cand_spec.throughput_rates.extend(rate_cols);
                            if cand_spec.session_counts.is_empty() && cand_spec.throughput_rates.is_empty() {
                                cand_spec.session_counts = doc_spec.session_counts.clone();
                            }
                            if cand_spec.throughput_rates.is_empty() {
                                cand_spec.throughput_rates = doc_spec.throughput_rates.clone();
                            }
                            if cand_spec.durations_secs.is_empty() {
                                cand_spec.durations_secs = doc_spec.durations_secs.clone();
                            }
                            if !satisfies_measurement_spec(&q_spec, &cand_spec) {
                                continue;
                            }
                            let mut combined = doc_toks.clone();
                            combined.extend(workload_tokens(&row_text));
                            let mut matched: Vec<String> = q_toks.intersection(&combined).cloned().collect();
                            if !matched.iter().any(|m| is_percentile_token(m) || matches!(m.as_str(), "ms" | "latency")) {
                                continue;
                            }
                            // If query asks for a named workload stage (`peak`/`social`/`burst`)
                            // AND a throughput rate, require the stage itself to match (so fixed-rate
                            // README rows never answer a `peak human chat` query).
                            if !q_spec.throughput_rates.is_empty() && (q_toks.contains("peak") || q_toks.contains("social") || q_toks.contains("burst")) {
                                let stage_low = cells[0].to_ascii_lowercase();
                                let wants_stage = ["peak", "social", "burst"].into_iter().filter(|s| q_toks.contains(*s)).collect::<Vec<_>>();
                                if !wants_stage.iter().any(|s| stage_low.contains(s)) {
                                    continue;
                                }
                            }
                            matched.sort();
                            let row_toks = workload_tokens(cells[0]);
                            let stage_bonus = q_toks.intersection(&row_toks).count() * 6;
                            let score = matched.len() * 2 + stage_bonus;
                            let better = best.as_ref().is_none_or(|b| (score, rel.as_str()) > (b.score, b.path.as_str()));
                            if better {
                                best = Some(ComparableMeasurement {
                                    source_id: format!("{rel}:{}", idx + 1),
                                    path: rel.clone(),
                                    text: trim_complete_fact(&row_text, 240),
                                    score,
                                    comparable_terms: matched,
                                    dated: 0,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    best
}

/// Resolve a note by exact path, frontmatter slug (`id:`), file stem, or unique
/// path suffix (`show <source-id>`).
pub fn find_note_by_source(conn: &Connection, project_id: i64, source: &str) -> Result<Option<(i64, String, String, String)>> {
    let q = source.trim();
    if q.is_empty() {
        return Ok(None);
    }
    let with_md = if q.ends_with(".md") { q.to_string() } else { format!("{q}.md") };
    let row = conn
        .query_row(
            "SELECT id, path, title, content FROM notes
             WHERE project_id = ?1 AND deleted_at IS NULL
               AND (path = ?2 OR note_slug = ?2 OR path LIKE '%/' || ?3)
             ORDER BY (path = ?2) DESC, (note_slug = ?2) DESC, saved_at DESC
             LIMIT 1",
            params![project_id, q, with_md],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(row)
}

/// A note's section bodies by canonical name, in note order, joined by a
/// blank line; `None` when the note has no such section.
pub fn section_body(conn: &Connection, note_id: i64, name: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached("SELECT body FROM sections WHERE note_id = ?1 AND name = ?2 ORDER BY ordinal")?;
    let bodies: Vec<String> = stmt.query_map(params![note_id, name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(if bodies.is_empty() { None } else { Some(bodies.join("\n\n")) })
}

/// A note's section bodies by canonical name, each line with its line
/// number in the note file, in note order.
pub fn section_lines(conn: &Connection, note_id: i64, name: &str) -> Result<Vec<(u32, String)>> {
    let content: String = conn.query_row("SELECT content FROM notes WHERE id = ?1", [note_id], |r| r.get(0))?;
    let lines: Vec<&str> = content.lines().collect();
    let mut stmt = conn.prepare_cached("SELECT line, body FROM sections WHERE note_id = ?1 AND name = ?2 ORDER BY ordinal")?;
    let mut out = Vec::new();
    for row in stmt.query_map(params![note_id, name], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (heading, body) = row?;
        // The body is trimmed: skip the blank lines under the heading.
        let mut at = heading as usize;
        while at < lines.len() && lines[at].trim().is_empty() {
            at += 1;
        }
        for (i, l) in body.lines().enumerate() {
            out.push(((at + i + 1) as u32, l.to_string()));
        }
    }
    Ok(out)
}

/// Fills `sections` for every note once after the v14 migration.
pub fn ensure_sections(conn: &Connection) -> Result<()> {
    if crate::db::meta_get(conn, "sections_rebuild")?.is_none() || crate::db::is_readonly(conn) {
        return Ok(());
    }
    let notes: Vec<(i64, String)> = conn
        .prepare("SELECT id, content FROM notes WHERE deleted_at IS NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, content) in notes {
        write_sections(conn, id, &content)?;
        conn.execute("UPDATE notes SET dated = ?2 WHERE id = ?1", params![id, chunk::dated(&content)])?;
    }
    conn.execute("DELETE FROM meta WHERE key = 'sections_rebuild'", [])?;
    Ok(())
}

/// What is wrong with a note's shape, as one line each. Warnings, never a
/// refusal: a thin note beats no note, and the author sees how to fix it.
pub fn lint(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let words = content.split_whitespace().count();
    if words > crate::limits::NOTE_MAX_WORDS {
        // A living tracker (no Date: header) grows by closed entries; those
        // are what to move out. A dated note is one task and should split.
        let closed = content.lines().filter(|l| l.trim_start().starts_with("- [x]")).count();
        if chunk::dated(content).is_none() && closed > 0 {
            out.push(format!("{words} words, {closed} closed `[x]` entries; move the closed ones to an archive note (`<name>-archive.md`) so open items rank first"));
        } else {
            out.push(format!("{words} words; split it into notes of one decision each so search returns the answer, not a document"));
        }
    }
    if !chunk::has_files_line(content) {
        out.push("header has no `Files:` line (the codebase files this note is about)".into());
    }
    if chunk::author(content).is_none() {
        out.push("header has no `Author:` line (user+agent, e.g. abhi+claude)".into());
    }
    let secs = chunk::sections(content);
    let get = |n: &str| secs.iter().find(|(name, _, _)| canonical_section(name) == Some(n)).map(|(_, _, b)| b.as_str());
    match get("Decision") {
        None => out.push("no `## Decision` section; search --sections has nothing to print for it".into()),
        Some(b) if b.split_whitespace().count() < crate::limits::DECISION_MIN_WORDS => {
            out.push(format!("`## Decision` is under {} words; say what was chosen and why", crate::limits::DECISION_MIN_WORDS))
        }
        Some(b) => {
            // Search prints this sentence and nothing else of the note; past
            // the limit it prints it cut (55 of 172 notes, 2026-10-29).
            let first = first_sentence(b).chars().count();
            if first > crate::limits::RECALL_DECISION_CHARS {
                out.push(format!(
                    "the first `## Decision` sentence is {first} characters; search prints only that sentence, cut at {}: state the choice and its reason in one shorter sentence",
                    crate::limits::RECALL_DECISION_CHARS
                ));
            }
            let words = b.split_whitespace().count();
            let bullets = b.lines().filter(|l| l.trim_start().starts_with("- ")).count();
            if words > crate::limits::DECISION_MAX_WORDS || bullets > crate::limits::DECISION_MAX_BULLETS {
                out.push(format!(
                    "`## Decision` is {words} words in {bullets} bullets; one decision per note (under {} words), the why goes in Rejected: split it",
                    crate::limits::DECISION_MAX_WORDS
                ));
            }
        }
    }
    if chunk::title_of(content, "") == crate::draft::PLACEHOLDER_TITLE {
        out.push("title is the draft placeholder; state the decision in one line".into());
    }
    {
        let title = chunk::title_of(content, "").to_ascii_lowercase();
        let task_words: Vec<&str> = title.split(|c: char| !c.is_alphanumeric()).filter(|w| crate::limits::TASK_TITLE_WORDS.contains(w)).collect();
        if !task_words.is_empty() {
            out.push(format!("title names a task ({}); the title is embedded with every chunk, so state the decision (\"Choose int8 over q4\")", task_words.join(", ")));
        }
    }
    // Self-contained `## Decision` notes pass quietly without requiring `## Context`.
    if !content.contains('`') {
        out.push("no backticked file or symbol; name them (`src/store.rs`, `embed_missing`) so `links` can find this note".into());
    }
    let has_number = content.contains(" ms") || content.contains(" MB") || content.contains('%');
    if get("Measured").is_none() && has_number {
        out.push("numbers in the text but no `## Measured` section; put them there so a numeric question finds them".into());
    } else if let Some(measured) = get("Measured") {
        if crate::validate::measured_missing_units(measured) {
            out.push("`## Measured` has numbers without units or workload context; state units/denominator and what was measured".into());
        }
    }
    for (name, line, _) in &secs {
        if canonical_section(name).is_none() {
            out.push(format!("line {line}: section `## {name}` is not one of Context, Decision, Rejected, Measured, Open; it is indexed but not printed by --sections"));
        }
    }
    out
}

#[cfg(test)]
mod header_tests {
    #[test]
    fn fills_author_and_date_after_title() {
        let out = super::fill_header("# T\nFiles: `a.rs`\n\n## Decision\nx\n", "memorycastle/journal/2026-10-19-t.md", Some("abhi"), Some("claude")).unwrap();
        assert!(out.starts_with("# T\nAuthor: abhi+claude | Date: 2026-10-19\nFiles:"), "{out}");
        assert!(super::fill_header(&out, "memorycastle/journal/2026-10-19-t.md", Some("abhi"), Some("claude")).is_none());
    }
    #[test]
    fn appends_date_to_an_author_line() {
        let out = super::fill_header("# T\nAuthor: abhi+codex\n## Decision\nx\n", "j/2026-10-01-t.md", None, None).unwrap();
        assert!(out.contains("Author: abhi+codex | Date: 2026-10-01\n"), "{out}");
    }
    #[test]
    fn tracker_without_date_in_name_gets_author_only() {
        let out = super::fill_header("# Bugs\n## Decision\nx\n", "j/app-bugs.md", Some("abhi"), Some("claude")).unwrap();
        assert!(out.starts_with("# Bugs\nAuthor: abhi+claude\n"), "{out}");
        assert!(super::fill_header("# Bugs\n## Decision\nx\n", "j/app-bugs.md", None, Some("claude")).is_none());
    }
}

#[cfg(test)]
mod lint_tests {
    #[test]
    fn long_or_bulleted_decision_is_told_to_split() {
        let long = format!("# Choose x\nAuthor: a+b | Date: 2026-10-19\nFiles: `src/a.rs`\n## Context\nx\n## Decision\n{}", "word ".repeat(130));
        let w = super::lint(&long);
        assert!(w.iter().any(|m| m.contains("split it")), "{w:?}");
        let bullets = "# Choose x\nAuthor: a+b | Date: 2026-10-19\nFiles: `src/a.rs`\n## Context\nx\n## Decision\n- one two three\n- four five six\n- seven eight nine\n- ten eleven twelve\n";
        let w = super::lint(bullets);
        assert!(w.iter().any(|m| m.contains("4 bullets")), "{w:?}");
        let fine = "# Choose x\nAuthor: a+b | Date: 2026-10-19\nFiles: `src/a.rs`\n## Context\nx\n## Decision\nOne two three four five six seven eight nine ten.\n";
        assert!(!super::lint(fine).iter().any(|m| m.contains("split it") || m.contains("names a task")));
    }

    #[test]
    fn oversized_tracker_is_told_to_archive_closed_entries() {
        let filler = "word ".repeat(1600);
        let tracker = format!("# Bugs\nAuthor: abhi+claude\nFiles: `src/a.rs`\n## Context\nx\n## Decision\none two three four five six seven eight nine\n- [x] done\n- [ ] open\n{filler}");
        let w = super::lint(&tracker);
        assert!(w.iter().any(|m| m.contains("closed `[x]` entries")), "{w:?}");
        assert!(super::lint("# Expert review batch\nAuthor: a+b | Date: 2026-10-19\nFiles: `a.rs`\n## Context\nx\n## Decision\nOne two three four five six seven eight nine.\n").iter().any(|m| m.contains("title names a task (review, batch)")));
        let dated = tracker.replace("Author: abhi+claude", "Author: abhi+claude | Date: 2026-10-19");
        let w = super::lint(&dated);
        assert!(w.iter().any(|m| m.contains("split it into notes")), "{w:?}");
    }
}

/// One unresolved item from a note's `## Open` section.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OpenItem {
    pub path: String,
    pub line: u32,
    pub text: String,
    pub dated: i64,
}

/// The items of the `## Open` sections of live notes (not superseded, not
/// forgotten), newest note first; only `ids` when given. An item is a
/// top-level bullet or numbered line, or a paragraph, with its wrapped
/// lines joined; a ticked box (`[x]`) is done and left out. A superseded
/// note's items are not listed: its replacement says what is still open.
pub fn open_items(conn: &Connection, project_id: i64, ids: Option<&[i64]>) -> Result<Vec<OpenItem>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, COALESCE(dated, saved_at) FROM notes WHERE project_id = ?1 AND deleted_at IS NULL AND superseded_by IS NULL
         AND EXISTS (SELECT 1 FROM sections s WHERE s.note_id = notes.id AND s.name = 'Open') ORDER BY COALESCE(dated, saved_at) DESC, path",
    )?;
    let notes: Vec<(i64, String, i64)> = stmt.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, path, dated) in notes {
        if ids.is_some_and(|v| !v.contains(&id)) {
            continue;
        }
        let mut prev_blank = true;
        let mut open = false;
        for (line, l) in section_lines(conn, id, "Open")? {
            let t = l.trim();
            let starts = !l.starts_with([' ', '\t']) && !t.is_empty() && !t.starts_with('#') && !t.starts_with('|');
            let bullet = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| {
                let d = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
                if d > 0 { t[d..].strip_prefix(". ").or_else(|| t[d..].strip_prefix(") ")) } else { None }
            });
            if starts && (bullet.is_some() || prev_blank) {
                let text = bullet.unwrap_or(t).trim();
                // Ticked boxes are done.
                if !text.starts_with("[x]") && !text.starts_with("[X]") {
                    out.push(OpenItem { path: path.clone(), line, text: text.trim_start_matches("[ ]").trim().to_string(), dated });
                    open = true;
                } else {
                    open = false;
                }
            } else if open && !t.is_empty() {
                // A wrapped line continues the item.
                if let Some(it) = out.last_mut() {
                    it.text.push(' ');
                    it.text.push_str(t);
                }
            }
            prev_blank = t.is_empty();
        }
    }
    Ok(out)
}
