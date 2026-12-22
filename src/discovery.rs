//! Repo-adaptive information retrieval primitives for code discovery:
//!
//! - [`morph_stem`]: self-contained multi-step English morphological stemmer
//!   (no external crates, keeps acronyms and short code tokens intact).
//! - [`CorpusStats`]: exact per-project document frequencies (`code_term_stats`)
//!   and field length statistics (`code_project_stats`) for true RSJ IDF and
//!   automatic high-DF stopword detection.
//! - [`score_bm25f`]: field-weighted BM25F across `name_words`, `path`, and
//!   `words` (signature/doc/body) with proper length normalization.
//! - [`rrf_fuse`]: scale-free Reciprocal Rank Fusion combining lexical (BM25F),
//!   call-graph proximity (CSR PPR), and optional semantic (`code_vectors`)
//!   channels without magic cross-channel scaling constants.
//! - [`infer_repo_roles`]: manifest-driven module & harness-directory discovery.
//! - [`eval_code_discovery`]: Hit@1 / MRR / Recall@8 / abstention evaluation.

use crate::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Porter-inspired multi-step English morphological stemmer.
/// Maps inflectional and derivational variants (`compression`/`compress`,
/// `serialization`/`serialize`, `allocation`/`allocate`, `verification`/`verify`,
/// `encapsulation`/`encapsulate`, `routes`/`routing`/`route`) to shared stems
/// without hardcoded synonym tables.
pub fn morph_stem(word: &str) -> String {
    let w = word.to_ascii_lowercase();
    if w.len() <= 3 || w.bytes().all(|b| b.is_ascii_digit()) {
        return w;
    }
    // Keep mixed alphanumeric identifiers/standards (e.g. `fips203`, `v2`, `sha256`, `p2p`) intact.
    if w.bytes().any(|b| b.is_ascii_digit()) {
        return w;
    }
    let mut s = w;

    // Step 1a: Plurals.
    if s.ends_with("sses") {
        s.truncate(s.len() - 2);
    } else if s.ends_with("ies") && s.len() > 4 {
        s.truncate(s.len() - 3);
        s.push('y');
    } else if s.ends_with("ss") || s.ends_with("us") || s.ends_with("is") {
        // Keep `pass`, `class`, `status`, `this`, `progress`.
    } else if s.ends_with('s') && s.len() > 3 {
        s.pop();
    }

    // Step 1b: Past & progressive endings.
    let mut stripped_verb = false;
    if let Some(base) = s.strip_suffix("eed") {
        if has_vowel(base) && base.len() >= 2 {
            s.truncate(s.len() - 1);
        }
    } else if let Some(base) = s.strip_suffix("ed") {
        if base.len() >= 3 && has_vowel(base) {
            s.truncate(base.len());
            stripped_verb = true;
        }
    } else if let Some(base) = s.strip_suffix("ing") {
        if base.len() >= 3 && has_vowel(base) {
            s.truncate(base.len());
            stripped_verb = true;
        }
    }
    if stripped_verb {
        if s.ends_with("at") || s.ends_with("bl") || s.ends_with("iz") {
            s.push('e');
        } else {
            collapse_double_consonant(&mut s);
        }
    }

    // Step 2: Common derivational suffixes (longest match first).
    const STEP2: &[(&str, &str)] = &[
        ("ization", "iz"),
        ("ational", "at"),
        ("iveness", "iv"),
        ("fulness", "ful"),
        ("ousness", "ous"),
        ("biliti", "ble"),
        ("ability", "abl"),
        ("ibility", "ibl"),
        ("ification", "if"),
        ("ication", "ic"),
        ("ation", "at"),
        ("ition", "it"),
        ("ator", "at"),
        ("alism", "al"),
        ("ement", ""),
        ("ment", ""),
        ("ness", ""),
        ("ance", ""),
        ("ence", ""),
        ("able", ""),
        ("ible", ""),
        ("sion", "s"),
        ("tion", "t"),
        ("ize", "iz"),
        ("ise", "is"),
        ("ify", "if"),
        ("ity", ""),
    ];
    for &(suf, rep) in STEP2 {
        if let Some(base) = s.strip_suffix(suf) {
            if base.len() >= 3 && has_vowel(base) {
                let mut next = String::with_capacity(base.len() + rep.len());
                next.push_str(base);
                next.push_str(rep);
                s = next;
                break;
            }
        }
    }

    // Step 3: Normalize trailing silent `e` on roots >= 5 so `route`/`routes`/`routing`,
    // `compute`/`computed`, `serialize`/`serialization`, `allocate`/`allocation`, and
    // `parse`/`parsing` converge, while keeping `line`/`file`/`type`/`queue`/`true` intact.
    if s.len() >= 5 && s.ends_with('e') {
        let base = &s[..s.len() - 1];
        let last = base.as_bytes()[base.len() - 1];
        if has_vowel(base) && !matches!(last, b'a' | b'e' | b'i' | b'o' | b'u') {
            s.pop();
        }
    }
    // Step 4: Normalize `-ion` / `-er` / `-or` carefully on longer roots.
    if s.len() >= 6 {
        if let Some(base) = s.strip_suffix("er") {
            if base.len() >= 4 && has_vowel(base) && !base.ends_with("iz") {
                let mut next = base.to_string();
                collapse_double_consonant(&mut next);
                s = next;
            }
        } else if let Some(base) = s.strip_suffix("or") {
            if base.len() >= 4 && has_vowel(base) {
                let mut next = base.to_string();
                collapse_double_consonant(&mut next);
                s = next;
            }
        }
    }
    // Step 5: Terminal `y` -> `i` when preceded by consonant and root >= 3 (e.g. `verify` -> `verifi`).
    if s.len() >= 4 && s.ends_with('y') {
        let prev = s.as_bytes()[s.len() - 2];
        if !is_vowel(prev) {
            s.pop();
            s.push('i');
        }
    }
    // Step 6: Collapse trailing double consonant if length >= 5 (keeps `pass`, `class`, `loss`, `all`, `call`, `add`, `full`, `null`, `cell`).
    if s.len() >= 5 && !s.ends_with("ss") && !s.ends_with("ll") {
        collapse_double_consonant(&mut s);
    }

    s
}

#[inline]
fn is_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
}

#[inline]
fn has_vowel(s: &str) -> bool {
    s.bytes().any(|b| is_vowel(b) || b == b'y')
}

fn collapse_double_consonant(s: &mut String) {
    let b = s.as_bytes();
    if b.len() >= 3 && b[b.len() - 1] == b[b.len() - 2] {
        let c = b[b.len() - 1];
        if !is_vowel(c) && !matches!(c, b's' | b'l' | b'z') {
            s.pop();
        }
    }
}

/// Split text (code identifier, path, or natural language) into lowercase tokens.
/// Splits on non-alphanumerics and camelCase boundaries (`AudioRecord` -> `audio`, `record`).
pub fn tokenize_field(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        let ch = chars[i];
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            continue;
        }
        let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
        let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
        let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
        if !cur.is_empty() && ch.is_ascii_uppercase() && (prev_lower || (prev_upper && next_lower)) {
            out.push(cur.to_ascii_lowercase());
            cur.clear();
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur.to_ascii_lowercase());
    }
    out
}

/// Exact per-project corpus statistics for BM25F and automatic high-DF stopword detection.
#[derive(Debug, Clone)]
pub struct CorpusStats {
    pub total_defs: usize,
    pub avg_name_len: f64,
    pub avg_path_len: f64,
    pub avg_body_len: f64,
    df: HashMap<String, usize>,
}

impl CorpusStats {
    pub fn empty() -> Self {
        Self {
            total_defs: 0,
            avg_name_len: 3.0,
            avg_path_len: 4.0,
            avg_body_len: 12.0,
            df: HashMap::new(),
        }
    }

    /// Exact document frequency of a raw or stemmed token.
    pub fn df(&self, term: &str) -> usize {
        let st = morph_stem(term);
        self.df.get(&st).copied().unwrap_or(0)
    }

    /// Robertson–Sparck Jones smoothed exact IDF:
    /// `ln(1 + (N - df + 0.5) / (df + 0.5))`.
    pub fn rsj_idf(&self, term: &str) -> f64 {
        let n = self.total_defs.max(1) as f64;
        let df = self.df(term).min(self.total_defs) as f64;
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln().max(0.05)
    }

    /// True when `term` appears in more than 14% of all definitions in a
    /// non-trivial corpus (`N >= 40`), identifying repo-specific boilerplate
    /// automatically without hardcoded lists.
    pub fn is_auto_stopword(&self, term: &str) -> bool {
        if self.total_defs < 40 {
            return false;
        }
        let ratio = self.df(term) as f64 / self.total_defs as f64;
        ratio > 0.14
    }
}

/// Recompute exact `code_term_stats` and `code_project_stats` for `project_id`.
/// Fast in practice: ~15–40 ms for 25k definitions inside a single transaction.
pub fn rebuild_term_stats(conn: &mut Connection, project_id: i64) -> Result<CorpusStats> {
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut total_defs = 0usize;
    let mut sum_name = 0usize;
    let mut sum_path = 0usize;
    let mut sum_body = 0usize;
    let mut doc_terms: HashSet<String> = HashSet::with_capacity(32);

    {
        let mut stmt = conn.prepare_cached(
            "SELECT path, name_words, words FROM code_defs WHERE project_id = ?1",
        )?;
        let rows = stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (path, nw, words) = row?;
            total_defs += 1;
            doc_terms.clear();

            let p_toks = tokenize_field(&path);
            sum_path += p_toks.len();
            for t in p_toks {
                if t.len() >= 2 {
                    doc_terms.insert(morph_stem(&t));
                }
            }

            let n_toks = tokenize_field(&nw);
            sum_name += n_toks.len();
            for t in n_toks {
                if t.len() >= 2 {
                    doc_terms.insert(morph_stem(&t));
                }
            }

            let b_toks = tokenize_field(&words);
            sum_body += b_toks.len();
            for t in b_toks {
                if t.len() >= 2 && t != "zztestzz" {
                    doc_terms.insert(morph_stem(&t));
                }
            }

            for st in &doc_terms {
                *df.entry(st.clone()).or_insert(0) += 1;
            }
        }
    }

    let n = total_defs.max(1) as f64;
    let avg_name_len = (sum_name as f64 / n).max(1.0);
    let avg_path_len = (sum_path as f64 / n).max(1.0);
    let avg_body_len = (sum_body as f64 / n).max(1.0);

    let now = crate::sys::now();
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM code_term_stats WHERE project_id = ?1", [project_id])?;
    {
        let mut ins = tx.prepare_cached(
            "INSERT INTO code_term_stats(project_id, term, df) VALUES (?1, ?2, ?3)",
        )?;
        for (term, count) in &df {
            // Keep all df >= 2 terms (and all terms on small repos < 1000 defs).
            if total_defs < 1000 || *count >= 2 {
                ins.execute(params![project_id, term, *count as i64])?;
            }
        }
    }
    tx.execute(
        "INSERT INTO code_project_stats(project_id, total_defs, avg_name_len, avg_path_len, avg_body_len, built_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(project_id) DO UPDATE SET
           total_defs = excluded.total_defs,
           avg_name_len = excluded.avg_name_len,
           avg_path_len = excluded.avg_path_len,
           avg_body_len = excluded.avg_body_len,
           built_at = excluded.built_at",
        params![project_id, total_defs as i64, avg_name_len, avg_path_len, avg_body_len, now],
    )?;
    tx.commit()?;

    Ok(CorpusStats {
        total_defs,
        avg_name_len,
        avg_path_len,
        avg_body_len,
        df,
    })
}

/// Load cached `CorpusStats` from SQLite; returns `None` if not yet built.
pub fn load_corpus_stats(conn: &Connection, project_id: i64) -> Result<Option<CorpusStats>> {
    let row: Option<(i64, f64, f64, f64)> = conn
        .query_row(
            "SELECT total_defs, avg_name_len, avg_path_len, avg_body_len FROM code_project_stats WHERE project_id = ?1",
            [project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((total_defs, avg_name_len, avg_path_len, avg_body_len)) = row else {
        return Ok(None);
    };
    let mut df = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT term, df FROM code_term_stats WHERE project_id = ?1",
    )?;
    for r in stmt.query_map([project_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)))? {
        let (t, c) = r?;
        df.insert(t, c);
    }
    Ok(Some(CorpusStats {
        total_defs: total_defs.max(0) as usize,
        avg_name_len: avg_name_len.max(1.0),
        avg_path_len: avg_path_len.max(1.0),
        avg_body_len: avg_body_len.max(1.0),
        df,
    }))
}

/// Load `CorpusStats` for only the queried terms (very fast on read-only DBs
/// or warm MCP calls: avoids reading the whole `code_term_stats` table per query).
pub fn load_term_stats_for(
    conn: &Connection,
    project_id: i64,
    terms: &[String],
) -> Result<CorpusStats> {
    let row: Option<(i64, f64, f64, f64)> = conn
        .query_row(
            "SELECT total_defs, avg_name_len, avg_path_len, avg_body_len FROM code_project_stats WHERE project_id = ?1",
            [project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (total_defs, avg_name_len, avg_path_len, avg_body_len) = match row {
        Some((n, an, ap, ab)) if n > 0 => (n as usize, an.max(1.0), ap.max(1.0), ab.max(1.0)),
        _ => {
            // Fallback when term stats haven't been built yet (e.g. upgraded v36 DB).
            let n: i64 = conn
                .query_row("SELECT count(*) FROM code_defs WHERE project_id = ?1", [project_id], |r| r.get(0))
                .unwrap_or(0);
            let mut df = HashMap::new();
            if let Ok(mut fstmt) = conn.prepare_cached(
                "SELECT count(*) FROM code_defs_fts WHERE code_defs_fts MATCH ?1",
            ) {
                for raw in terms {
                    let st = morph_stem(raw);
                    let safe: String = raw.chars().filter(|c| c.is_alphanumeric() || *c == '_').collect();
                    if safe.len() >= 2 {
                        let q = format!("\"{safe}\"");
                        let c: i64 = fstmt.query_row([q], |r| r.get(0)).unwrap_or(0);
                        df.insert(st, c.max(0) as usize);
                    }
                }
            }
            return Ok(CorpusStats {
                total_defs: n.max(0) as usize,
                avg_name_len: 3.5,
                avg_path_len: 5.0,
                avg_body_len: 14.0,
                df,
            });
        }
    };

    let mut df = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT df FROM code_term_stats WHERE project_id = ?1 AND term = ?2",
    )?;
    for raw in terms {
        let st = morph_stem(raw);
        if !df.contains_key(&st) {
            let c: Option<i64> = stmt.query_row(params![project_id, st], |r| r.get(0)).optional()?;
            df.insert(st, c.unwrap_or(0).max(0) as usize);
        }
    }
    Ok(CorpusStats {
        total_defs,
        avg_name_len,
        avg_path_len,
        avg_body_len,
        df,
    })
}

/// Field-weighted BM25F hyperparameters (Robertson, Zaragoza & Taylor 2004).
#[derive(Debug, Clone, Copy)]
pub struct Bm25fParams {
    pub k1: f64,
    pub w_name: f64,
    pub b_name: f64,
    pub w_path: f64,
    pub b_path: f64,
    pub w_body: f64,
    pub b_body: f64,
}

impl Default for Bm25fParams {
    fn default() -> Self {
        Self {
            k1: 1.2,
            w_name: 4.0,
            // Code identifiers are descriptive, not prose spam: gentle length norm.
            b_name: 0.30,
            w_path: 1.8,
            b_path: 0.45,
            w_body: 1.0,
            b_body: 0.70,
        }
    }
}

/// Score a single candidate definition with exact BM25F across its three fields:
/// `name_words` (name + owner), tokenized `path`, and `words` (signature/doc/body).
/// Returns `(score, covered_idf_mass, total_idf_mass)`.
pub fn score_bm25f(
    query_stems: &[(String, f64)], // (morph_stem, idf_weight)
    name_words: &str,
    path: &str,
    body_words: &str,
    stats: &CorpusStats,
    params: Bm25fParams,
) -> (f64, f64, f64) {
    let name_toks = tokenize_field(name_words);
    let path_toks = tokenize_field(path);
    let body_toks = tokenize_field(body_words);

    let mut tf_name: HashMap<String, f64> = HashMap::new();
    let mut tf_path: HashMap<String, f64> = HashMap::new();
    let mut tf_body: HashMap<String, f64> = HashMap::new();

    for t in &name_toks {
        *tf_name.entry(morph_stem(t)).or_insert(0.0) += 1.0;
    }
    for t in &path_toks {
        *tf_path.entry(morph_stem(t)).or_insert(0.0) += 1.0;
    }
    for t in &body_toks {
        if t != "zztestzz" {
            *tf_body.entry(morph_stem(t)).or_insert(0.0) += 1.0;
        }
    }

    let norm_name = 1.0 - params.b_name + params.b_name * (name_toks.len() as f64 / stats.avg_name_len);
    let norm_path = 1.0 - params.b_path + params.b_path * (path_toks.len() as f64 / stats.avg_path_len);
    let norm_body = 1.0 - params.b_body + params.b_body * (body_toks.len() as f64 / stats.avg_body_len);

    let mut score = 0.0;
    let mut covered_idf = 0.0;
    let mut total_idf = 0.0;

    for (qstem, idf) in query_stems {
        total_idf += *idf;
        let tfn = tf_name.get(qstem).copied().unwrap_or(0.0);
        let tfp = tf_path.get(qstem).copied().unwrap_or(0.0);
        let tfb = tf_body.get(qstem).copied().unwrap_or(0.0);
        let pseudo_tf = params.w_name * (tfn / norm_name.max(0.25))
            + params.w_path * (tfp / norm_path.max(0.25))
            + params.w_body * (tfb / norm_body.max(0.25));
        if pseudo_tf > 0.0 {
            covered_idf += *idf;
            score += idf * (pseudo_tf * (params.k1 + 1.0)) / (pseudo_tf + params.k1);
        }
    }

    (score, covered_idf, total_idf)
}

/// Alias-aware BM25F: each query concept carries a slice of synonymous/stemmed
/// terms (`concept_groups`), taking the maximum per-field TF across aliases in
/// each group so synonyms (e.g. `clear` <-> `void`, `previous` <-> `earlier`)
/// receive full BM25F name/path/body weight without double-counting.
pub fn score_bm25f_grouped(
    concept_groups: &[(Vec<String>, f64)],
    name_words: &str,
    path: &str,
    body_words: &str,
    stats: &CorpusStats,
    params: Bm25fParams,
) -> (f64, f64, f64) {
    let name_toks = tokenize_field(name_words);
    let path_toks = tokenize_field(path);
    let body_toks = tokenize_field(body_words);

    let mut tf_name: HashMap<String, f64> = HashMap::new();
    let mut tf_path: HashMap<String, f64> = HashMap::new();
    let mut tf_body: HashMap<String, f64> = HashMap::new();

    for t in &name_toks {
        *tf_name.entry(morph_stem(t)).or_insert(0.0) += 1.0;
    }
    for t in &path_toks {
        *tf_path.entry(morph_stem(t)).or_insert(0.0) += 1.0;
    }
    for t in &body_toks {
        if t != "zztestzz" {
            *tf_body.entry(morph_stem(t)).or_insert(0.0) += 1.0;
        }
    }

    let norm_name = 1.0 - params.b_name + params.b_name * (name_toks.len() as f64 / stats.avg_name_len);
    let norm_path = 1.0 - params.b_path + params.b_path * (path_toks.len() as f64 / stats.avg_path_len);
    let norm_body = 1.0 - params.b_body + params.b_body * (body_toks.len() as f64 / stats.avg_body_len);

    let mut score = 0.0;
    let mut covered_idf = 0.0;
    let mut total_idf = 0.0;

    for (aliases, idf) in concept_groups {
        total_idf += *idf;
        let tfn = aliases.iter().filter_map(|a| tf_name.get(a)).copied().fold(0.0f64, f64::max);
        let tfp = aliases.iter().filter_map(|a| tf_path.get(a)).copied().fold(0.0f64, f64::max);
        let tfb = aliases.iter().filter_map(|a| tf_body.get(a)).copied().fold(0.0f64, f64::max);
        let pseudo_tf = params.w_name * (tfn / norm_name.max(0.25))
            + params.w_path * (tfp / norm_path.max(0.25))
            + params.w_body * (tfb / norm_body.max(0.25));
        if pseudo_tf > 0.0 {
            covered_idf += *idf;
            score += idf * (pseudo_tf * (params.k1 + 1.0)) / (pseudo_tf + params.k1);
        }
    }

    (score, covered_idf, total_idf)
}

/// Scale-free Reciprocal Rank Fusion (Cormack, Clarke & Büttcher 2009):
/// `RRF(d) = sum_c weight_c / (k0 + rank_c(d))` with 1-based ranks.
/// Each channel slice MUST already be sorted descending by channel score.
pub fn rrf_fuse(channels: &[(&[(i64, f64)], f64)], k0: f64) -> HashMap<i64, f64> {
    let mut out: HashMap<i64, f64> = HashMap::new();
    for &(ranked, weight) in channels {
        if weight <= 0.0 {
            continue;
        }
        for (idx, &(id, _score)) in ranked.iter().enumerate() {
            let r = (idx + 1) as f64;
            *out.entry(id).or_insert(0.0) += weight / (k0 + r);
        }
    }
    out
}

/// Compute SHA-256 content hash for a code definition's canonical embedding text
/// so moves, line-number shifts, reformats, and duplicate boilerplate reuse cached
/// vectors without re-embedding.
pub fn code_def_content_hash(kind: &str, name_words: &str, compact_body: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(kind.as_bytes());
    h.update(b"\0");
    h.update(name_words.as_bytes());
    h.update(b"\0");
    h.update(compact_body.as_bytes());
    h.finalize().into()
}

/// Compact, intent-focused representation of a code definition for embedding:
/// strips leading path tokens from `compact_body` (stable across file moves),
/// filters syntax boilerplate (`pub`, `fn`, `let`, `mut`, `self`, types), and
/// duplicates `name_words` (2x weight for the symbol's own name & owner).
pub fn compact_def_text(path: &str, kind: &str, owner: &str, name: &str, name_words: &str, words: &str) -> (String, String, String) {
    let sym = if owner.is_empty() { name.to_string() } else { format!("{owner}::{name}") };
    let title = format!("{path} {sym}");
    let path_toks: HashSet<String> = tokenize_field(path).into_iter().collect();
    let mut rem = words;
    while let Some((first, rest)) = {
        let t = rem.trim_start();
        t.split_once(char::is_whitespace).or_else(|| (!t.is_empty()).then_some((t, "")))
    } {
        if path_toks.contains(first) {
            rem = rest;
        } else {
            break;
        }
    }
    let mut sem_words: Vec<&str> = Vec::new();
    let mut char_len = 0usize;
    for tok in rem.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        if low.len() < 2 || crate::embed::static_emb::is_code_syntax_noise(&low) {
            continue;
        }
        sem_words.push(tok);
        char_len += tok.len() + 1;
        if char_len >= 160 || sem_words.len() >= 28 {
            break;
        }
    }
    let compact_words = sem_words.join(" ");
    let body = format!("{kind} {name_words} {name_words} {compact_words}");
    (title, compact_words, body)
}

/// Filter trivial standard-library / noise callee names when building semantic
/// callee enrichment strings for `embed_code_defs`.
fn is_semantic_noise_callee(cal: &str) -> bool {
    let low = cal.to_ascii_lowercase();
    low.len() < 3
        || matches!(
            low.as_str(),
            "new" | "default" | "clone" | "from" | "into" | "unwrap" | "expect"
                | "len" | "is_empty" | "push" | "pop" | "get" | "set" | "insert"
                | "remove" | "contains" | "iter" | "map" | "filter" | "collect"
                | "to_string" | "as_str" | "ok" | "err" | "some" | "none" | "drop"
                | "fmt" | "eq" | "cmp" | "hash" | "debug" | "info" | "warn" | "error"
                | "trace" | "println" | "eprintln" | "format" | "assert" | "assert_eq"
        )
}

/// Encode a vector into mean-centered 1-bit binary quantization (BQ) packed as
/// little-endian `u64` words (`ceil(dims/64) * 8` bytes). Subtracting `centroid`
/// before thresholding preserves discrimination even for tightly clustered
/// embedding spaces such as EmbeddingGemma 2 (`[0.67, 0.87]`).
pub fn encode_bq(vec: &[f32], centroid: &[f32]) -> Vec<u8> {
    let n_words = (vec.len() + 63) / 64;
    let mut out = vec![0u8; n_words * 8];
    for (i, (&v, &c)) in vec.iter().zip(centroid.iter()).enumerate() {
        if v >= c {
            let word = i / 64;
            let bit = i % 64;
            let off = word * 8;
            let mut w = u64::from_le_bytes(out[off..off + 8].try_into().unwrap());
            w |= 1u64 << bit;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
    }
    out
}

/// Hardware-accelerated (`POPCNT`) Hamming distance between two packed BQ codes.
#[inline]
pub fn hamming_dist(a: &[u8], b: &[u8]) -> u32 {
    let n = a.len().min(b.len());
    let words = n / 8;
    let mut dist = 0u32;
    for i in 0..words {
        let off = i * 8;
        let wa = u64::from_le_bytes(a[off..off + 8].try_into().unwrap());
        let wb = u64::from_le_bytes(b[off..off + 8].try_into().unwrap());
        dist += (wa ^ wb).count_ones();
    }
    for i in (words * 8)..n {
        dist += (a[i] ^ b[i]).count_ones();
    }
    dist
}

/// Encode a centroid vector as little-endian `f32` bytes.
fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode a centroid vector from little-endian `f32` bytes.
fn decode_f32_le(blob: &[u8]) -> Vec<f32> {
    let n = blob.len() / 4;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = i * 4;
        out.push(f32::from_le_bytes(blob[off..off + 4].try_into().unwrap()));
    }
    out
}

/// Recompute the per-project mean centroid (`code_vector_centroids`) and
/// mean-centered 1-bit BQ codes (`code_vectors.bq`) in two streaming passes.
pub fn rebuild_code_bq(conn: &mut Connection, project_id: i64, space_id: i64, dims: usize) -> Result<usize> {
    if dims == 0 {
        return Ok(0);
    }
    let mut sum = vec![0.0f64; dims];
    let mut count = 0usize;
    let mut buf = Vec::with_capacity(dims);
    {
        let mut stmt = conn.prepare(
            "SELECT vec FROM code_vectors WHERE space_id = ?1 AND project_id = ?2",
        )?;
        let rows = stmt.query_map(params![space_id, project_id], |r| r.get::<_, Vec<u8>>(0))?;
        for row in rows {
            let blob = row?;
            buf.clear();
            crate::embed::decode_f16(&blob, &mut buf);
            if buf.len() == dims {
                for (s, &v) in sum.iter_mut().zip(buf.iter()) {
                    *s += v as f64;
                }
                count += 1;
            }
        }
    }
    if count == 0 {
        conn.execute(
            "DELETE FROM code_vector_centroids WHERE space_id = ?1 AND project_id = ?2",
            params![space_id, project_id],
        )?;
        return Ok(0);
    }
    let centroid: Vec<f32> = sum.iter().map(|&s| (s / count as f64) as f32).collect();
    let centroid_blob = encode_f32_le(&centroid);
    let pairs: Vec<(i64, Vec<u8>)> = {
        let mut stmt = conn.prepare(
            "SELECT def_id, vec FROM code_vectors WHERE space_id = ?1 AND project_id = ?2",
        )?;
        let rows = stmt.query_map(params![space_id, project_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::with_capacity(count);
        for row in rows {
            let (id, blob) = row?;
            buf.clear();
            crate::embed::decode_f16(&blob, &mut buf);
            if buf.len() == dims {
                out.push((id, encode_bq(&buf, &centroid)));
            }
        }
        out
    };
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO code_vector_centroids (space_id, project_id, dims, count, centroid)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![space_id, project_id, dims as i64, count as i64, &centroid_blob],
    )?;
    {
        let mut upd = tx.prepare_cached(
            "UPDATE code_vectors SET bq = ?1 WHERE space_id = ?2 AND def_id = ?3",
        )?;
        for (id, bq) in &pairs {
            upd.execute(params![bq, space_id, id])?;
        }
    }
    tx.commit()?;
    Ok(pairs.len())
}

/// Result of mean-centered 1-bit BQ search + exact `f16` rescoring over the
/// top oversampled candidates.
#[derive(Debug, Clone, Default)]
pub struct BqSearchResult {
    /// Exact `f16` cosine similarities sorted descending (top rescored candidates).
    pub top: Vec<(i64, f64)>,
    /// Full-corpus background mean cosine (estimated via SimHash identity when BQ
    /// ran, or exact when brute-force fell back).
    pub bg_mean: f64,
    /// Full-corpus background cosine std dev.
    pub bg_std: f64,
    /// True when the query used the 1-bit BQ prefilter + rescore path.
    pub used_bq: bool,
}

/// Mean-centered 1-bit BQ prefilter (`XOR` + `POPCNT`) followed by exact `f16`
/// cosine rescore of only the top `oversample` candidates. Falls back cleanly
/// to brute-force `f16` scan when no centroid/BQ codes are built yet or when
/// `candidate_ids` already restricts the pool.
pub fn code_vector_scores_bq(
    conn: &Connection,
    project_id: i64,
    space_id: i64,
    query_vec: &[f32],
    candidate_ids: Option<&HashSet<i64>>,
    oversample: usize,
) -> Result<BqSearchResult> {
    if query_vec.is_empty() {
        return Ok(BqSearchResult::default());
    }
    let dims = query_vec.len();
    let centroid_row: Option<(i64, Vec<u8>)> = if candidate_ids.is_none() {
        conn.query_row(
            "SELECT dims, centroid FROM code_vector_centroids WHERE space_id = ?1 AND project_id = ?2",
            params![space_id, project_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    } else {
        None
    };

    if let Some((c_dims, c_blob)) = centroid_row {
        if c_dims as usize == dims && c_blob.len() == dims * 4 {
            let centroid = decode_f32_le(&c_blob);
            let q_bq = encode_bq(query_vec, &centroid);
            let mut ham: Vec<(u32, i64)> = Vec::new();
            let mut missing_bq = false;
            {
                let mut stmt = conn.prepare_cached(
                    "SELECT def_id, bq FROM code_vectors WHERE space_id = ?1 AND project_id = ?2",
                )?;
                let rows = stmt.query_map(params![space_id, project_id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
                })?;
                for row in rows {
                    let (id, bq_opt) = row?;
                    let Some(bq) = bq_opt else {
                        missing_bq = true;
                        break;
                    };
                    if bq.len() != q_bq.len() {
                        missing_bq = true;
                        break;
                    }
                    ham.push((hamming_dist(&q_bq, &bq), id));
                }
            }
            if !missing_bq && !ham.is_empty() {
                // Estimate full-corpus cosine mean/std via Charikar SimHash identity
                // (`cos_hat = cos(pi * d / dims)`) with zero extra I/O!
                let n = ham.len() as f64;
                let inv_d = std::f64::consts::PI / (dims as f64);
                let mut sum = 0.0f64;
                for &(d, _) in &ham {
                    sum += ((d as f64) * inv_d).cos();
                }
                let bg_mean = sum / n;
                let mut var = 0.0f64;
                for &(d, _) in &ham {
                    let c = ((d as f64) * inv_d).cos();
                    let diff = c - bg_mean;
                    var += diff * diff;
                }
                let bg_std = (var / n).sqrt();

                let k = oversample.max(1).min(ham.len());
                if k < ham.len() {
                    ham.select_nth_unstable_by_key(k - 1, |&(d, _)| d);
                }
                let shortlist = &ham[..k];

                // Stage 2: exact f16 reconstruction/rescore of ONLY the shortlist!
                let mut fetch = conn.prepare_cached(
                    "SELECT vec FROM code_vectors WHERE space_id = ?1 AND def_id = ?2",
                )?;
                let mut buf = Vec::with_capacity(dims);
                let mut top = Vec::with_capacity(shortlist.len());
                for &(_d, id) in shortlist {
                    if let Ok(blob) = fetch.query_row(params![space_id, id], |r| r.get::<_, Vec<u8>>(0)) {
                        buf.clear();
                        crate::embed::decode_f16(&blob, &mut buf);
                        if buf.len() == dims {
                            let dot: f64 = query_vec.iter().zip(buf.iter()).map(|(&a, &b)| (a as f64) * (b as f64)).sum();
                            top.push((id, dot));
                        }
                    }
                }
                top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                return Ok(BqSearchResult { top, bg_mean, bg_std, used_bq: true });
            }
        }
    }

    // Fallback: exact brute-force f16 scan.
    let mut stmt = conn.prepare_cached(
        "SELECT def_id, vec FROM code_vectors WHERE space_id = ?1 AND project_id = ?2",
    )?;
    let mut scores = Vec::new();
    let mut buf: Vec<f32> = Vec::with_capacity(dims);
    for row in stmt.query_map(params![space_id, project_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    })? {
        let (id, blob) = row?;
        if let Some(filter) = candidate_ids {
            if !filter.contains(&id) {
                continue;
            }
        }
        buf.clear();
        crate::embed::decode_f16(&blob, &mut buf);
        if buf.len() == dims {
            let dot: f64 = query_vec.iter().zip(buf.iter()).map(|(&a, &b)| (a as f64) * (b as f64)).sum();
            scores.push((id, dot));
        }
    }
    let (bg_mean, bg_std) = if scores.len() >= 2 {
        let n = scores.len() as f64;
        let m = scores.iter().map(|(_, s)| *s).sum::<f64>() / n;
        let v = scores.iter().map(|(_, s)| (*s - m) * (*s - m)).sum::<f64>() / n;
        (m, v.sqrt())
    } else {
        (0.0, 0.0)
    };
    scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(BqSearchResult { top: scores, bg_mean, bg_std, used_bq: false })
}

/// Compute cosine similarity ranks over `code_vectors` for `candidate_ids`
/// when an embedding space is active and populated. Uses mean-centered 1-bit BQ
/// prefilter + exact `f16` rescore when centroids are built.
pub fn code_vector_scores(
    conn: &Connection,
    project_id: i64,
    space_id: i64,
    query_vec: &[f32],
    candidate_ids: Option<&HashSet<i64>>,
) -> Result<Vec<(i64, f64)>> {
    Ok(code_vector_scores_bq(conn, project_id, space_id, query_vec, candidate_ids, 128)?.top)
}

/// Repository roles discovered automatically from manifests & layout.
#[derive(Debug, Clone, Default)]
pub struct RepoRoles {
    pub module_prefixes: Vec<String>,
    pub harness_prefixes: Vec<String>,
    pub test_prefixes: Vec<String>,
}

/// Infer repository module prefixes and test/harness directories from standard
/// manifests (`Cargo.toml`, `package.json`, `settings.gradle*`, `pyproject.toml`,
/// `go.mod`) and top-level layout — avoiding hardcoded repository assumptions.
pub fn infer_repo_roles(root: &Path) -> RepoRoles {
    let mut roles = RepoRoles::default();
    let mut seen_mod = HashSet::new();
    let mut seen_har = HashSet::new();
    let mut seen_tst = HashSet::new();

    // Common structural harness/test directory names across ecosystems.
    for h in ["testing/", "examples/", "benches/", "benchmarks/", "fuzz/", "fixtures/"] {
        if seen_har.insert(h.to_string()) {
            roles.harness_prefixes.push(h.to_string());
        }
    }
    for t in ["tests/", "test/", "androidtest/", "__tests__/"] {
        if seen_tst.insert(t.to_string()) {
            roles.test_prefixes.push(t.to_string());
        }
    }

    // Parse Cargo.toml workspace members & `[[bin]]`/`[[example]]`/`[[bench]]` paths.
    if let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml")) {
        let mut in_members = false;
        let mut in_example_or_bench = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                in_members = false;
                in_example_or_bench = t == "[[example]]" || t == "[[bench]]";
                continue;
            }
            if t.starts_with("members") && t.contains('[') {
                in_members = true;
            }
            if in_members {
                for seg in t.split('"').skip(1).step_by(2) {
                    let clean = seg.trim_end_matches("/*").trim_end_matches('/').to_string();
                    if !clean.is_empty() {
                        let low = clean.to_ascii_lowercase();
                        if low.contains("bench") || low.contains("test") || low.contains("example") || low.contains("fuzz") {
                            let p = format!("{low}/");
                            if seen_har.insert(p.clone()) {
                                roles.harness_prefixes.push(p);
                            }
                        } else if seen_mod.insert(clean.clone()) {
                            roles.module_prefixes.push(clean);
                        }
                    }
                }
                if t.contains(']') {
                    in_members = false;
                }
            } else if in_example_or_bench && t.starts_with("path") {
                if let Some(p) = t.split('"').nth(1) {
                    let low = p.to_ascii_lowercase();
                    if seen_har.insert(low.clone()) {
                        roles.harness_prefixes.push(low);
                    }
                }
            }
        }
    }

    // Parse package.json workspaces.
    if let Ok(text) = std::fs::read_to_string(root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(arr) = v.get("workspaces").and_then(|w| w.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        let clean = s.trim_end_matches("/*").trim_end_matches('/').to_string();
                        if !clean.is_empty() && seen_mod.insert(clean.clone()) {
                            roles.module_prefixes.push(clean);
                        }
                    }
                }
            }
        }
    }

    roles
}

/// Evaluation case for multi-repo code-discovery benchmarking.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CodeEvalCase {
    pub query: String,
    /// Expected symbol (short or qualified `Owner::name`), empty for abstention cases.
    #[serde(default)]
    pub target: String,
    /// Optional accepted alternative symbols.
    #[serde(default)]
    pub alternatives: Vec<String>,
    /// Optional filename/suffix constraint (e.g. `rush_data.rs`).
    #[serde(default)]
    pub file: String,
    /// Category tag (`symbol`, `technical`, `everyday`, `test`, `abstain`).
    #[serde(default)]
    pub category: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CodeEvalCaseResult {
    pub query: String,
    pub category: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_rank: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_alt: Option<String>,
    pub abstained: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drop_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CodeEvalReport {
    pub total: usize,
    pub hit_at_1: f64,
    pub recall_at_8: f64,
    pub mrr: f64,
    /// `None` (unmeasured) when `abstain_cases == 0` so zero absence controls
    /// never masquerade as a 1.0 abstention score.
    pub abstention_accuracy: Option<f64>,
    pub abstain_cases: usize,
    pub by_category: HashMap<String, (usize, usize)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<CodeEvalCaseResult>,
}

/// Run a frozen `CodeEvalCase` suite against `project_id` and compute Hit@1,
/// Recall@8, MRR, and abstention accuracy (aggregate-only output).
pub fn eval_code_discovery(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    cases: &[CodeEvalCase],
) -> Result<CodeEvalReport> {
    eval_code_discovery_detailed(conn, project_id, root, cases, false)
}

/// Variant of `eval_code_discovery` that optionally populates per-query
/// `details` (target rank, selected location, matched alternative, and reason).
pub fn eval_code_discovery_detailed(
    conn: &Connection,
    project_id: i64,
    root: Option<&Path>,
    cases: &[CodeEvalCase],
    with_details: bool,
) -> Result<CodeEvalReport> {
    let mut hits1 = 0usize;
    let mut hits8 = 0usize;
    let mut mrr_sum = 0.0f64;
    let mut answerable = 0usize;
    let mut abstain_cases = 0usize;
    let mut abstain_ok = 0usize;
    let mut by_cat: HashMap<String, (usize, usize)> = HashMap::new();
    let mut details: Vec<CodeEvalCaseResult> = Vec::new();

    for c in cases {
        let res = crate::code::explore_with_root(conn, project_id, root, &c.query, 8, with_details)?;
        let cat = if c.category.is_empty() { "default".to_string() } else { c.category.clone() };
        let entry = by_cat.entry(cat.clone()).or_insert((0, 0));
        entry.1 += 1;

        let selected = res.nodes.first().map(|n| format!("{} ({}:{})", n.name, n.path, n.line));
        let stop_reason = res.explain.as_ref().map(|e| e.stop_reason.clone());

        if c.target.is_empty() {
            abstain_cases += 1;
            let ok = res.abstained || res.nodes.is_empty();
            if ok {
                abstain_ok += 1;
                entry.0 += 1;
            }
            if with_details {
                details.push(CodeEvalCaseResult {
                    query: c.query.clone(),
                    category: cat,
                    target_rank: None,
                    selected,
                    matched_alt: None,
                    abstained: res.abstained || res.nodes.is_empty(),
                    alternatives: res.alternatives.clone(),
                    drop_stage: Some(if ok { "abstained_ok".into() } else { "false_positive".into() }),
                    reason: if ok {
                        stop_reason.or_else(|| Some("abstained_ok".into()))
                    } else {
                        Some("false_positive_on_absence_control".into())
                    },
                });
            }
            continue;
        }
        answerable += 1;
        let match_sym = |n: &crate::code::ExploreNode, sym: &str| -> bool {
            let short = n.name.rsplit("::").next().unwrap_or(&n.name);
            let sym_ok = short == sym || n.name == sym;
            let file_ok = c.file.is_empty() || n.path == c.file || n.path.ends_with(&format!("/{}", c.file));
            sym_ok && file_ok
        };
        let mut target_rank: Option<usize> = None;
        let mut matched_alt: Option<String> = None;
        for (idx, n) in res.nodes.iter().enumerate() {
            if match_sym(n, &c.target) {
                target_rank = Some(idx + 1);
                break;
            }
            if let Some(alt) = c.alternatives.iter().find(|a| match_sym(n, a)) {
                target_rank = Some(idx + 1);
                matched_alt = Some(alt.clone());
                break;
            }
        }
        if let Some(rank) = target_rank {
            hits8 += 1;
            mrr_sum += 1.0 / rank as f64;
            if rank == 1 {
                hits1 += 1;
                entry.0 += 1;
            }
        }
        if with_details {
            let is_abst = res.abstained || res.nodes.is_empty();
            let drop_stage = if target_rank == Some(1) {
                "hit_at_1"
            } else if target_rank.is_some() {
                "ranked_below_1"
            } else if is_abst {
                if res.explain.as_ref().is_some_and(|e| !e.unsupported_concepts.is_empty()) {
                    "concept_missing_abstained"
                } else {
                    "abstained_no_match"
                }
            } else {
                // Distinguish target completely absent from corpus vs missed retrieval/top-8.
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM code_defs WHERE project_id = ?1 AND name = ?2)",
                        params![project_id, c.target],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                if !exists {
                    "target_not_indexed"
                } else {
                    let target_words_hit = res.explain.as_ref().is_some_and(|e| !e.matched_concepts.is_empty());
                    if !target_words_hit { "concept_parse_miss" } else { "below_top_8" }
                }
            };
            details.push(CodeEvalCaseResult {
                query: c.query.clone(),
                category: cat,
                target_rank,
                selected,
                matched_alt,
                abstained: is_abst,
                alternatives: res.alternatives.clone(),
                drop_stage: Some(drop_stage.to_string()),
                reason: if target_rank == Some(1) {
                    Some("hit_at_1".into())
                } else if let Some(r) = target_rank {
                    Some(format!("ranked_{r}"))
                } else {
                    stop_reason.or_else(|| Some("absent_from_top_8".into()))
                },
            });
        }
    }

    Ok(CodeEvalReport {
        total: cases.len(),
        hit_at_1: if answerable > 0 { hits1 as f64 / answerable as f64 } else { 0.0 },
        recall_at_8: if answerable > 0 { hits8 as f64 / answerable as f64 } else { 0.0 },
        mrr: if answerable > 0 { mrr_sum / answerable as f64 } else { 0.0 },
        abstention_accuracy: if abstain_cases > 0 { Some(abstain_ok as f64 / abstain_cases as f64) } else { None },
        abstain_cases,
        by_category: by_cat,
        details,
    })
}

/// Return file paths linked by `note_id` (kind = File) that are NOT present in
/// the indexed `code_files` table for `project_id`. Useful when a journal note
/// is a valid historical lead whose implementation lives outside the indexed subset.
pub fn missing_note_files(conn: &Connection, project_id: i64, note_id: i64) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT l.target FROM links l
         WHERE l.note_id = ?1 AND l.kind = ?2
           AND NOT EXISTS (
               SELECT 1 FROM code_files f
               WHERE f.project_id = ?3 AND (f.path = l.target OR f.path LIKE '%/' || l.target)
           )
         ORDER BY l.target LIMIT 6",
    ) else {
        return Vec::new();
    };
    stmt.query_map(params![note_id, crate::graph::Kind::File as i64, project_id], |r| r.get(0))
        .ok()
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// Extract top `k` distinctive pseudo-relevance expansion terms (RM3-style)
/// from a small set of seed definitions' indexed words, filtering high-DF terms.
pub fn pseudo_relevance_terms(
    seed_docs: &[(String, String)], // (name_words, body_words)
    already: &HashSet<String>,
    stats: &CorpusStats,
    k: usize,
) -> Vec<String> {
    if seed_docs.is_empty() || k == 0 {
        return Vec::new();
    }
    let mut scores: HashMap<String, f64> = HashMap::new();
    for (nw, bw) in seed_docs {
        let mut seen = HashSet::new();
        for t in tokenize_field(nw).into_iter().chain(tokenize_field(bw).into_iter()) {
            if t.len() < 3 || t == "zztestzz" {
                continue;
            }
            let st = morph_stem(&t);
            if already.contains(&st) || stats.is_auto_stopword(&t) || !seen.insert(st.clone()) {
                continue;
            }
            *scores.entry(st).or_insert(0.0) += stats.rsj_idf(&t);
        }
    }
    let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.into_iter().take(k).map(|(t, _)| t).collect()
}

/// True if at least one semantic code vector exists for `(space_id, project_id)`.
pub fn has_code_vectors(conn: &Connection, project_id: i64, space_id: i64) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM code_vectors WHERE space_id = ?1 AND project_id = ?2)",
        params![space_id, project_id],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// Standardize raw similarity scores `(id, sim)` to model-agnostic z-scores
/// `z_i = (sim_i - mean) / std`. Works cleanly regardless of whether an embedding
/// model's cosines cluster tightly in `[0.67, 0.87]` (EmbeddingGemma 2) or span
/// `[-0.1, 0.6]` (hash/TF-IDF). Returns an empty map for fewer than 2 scores or
/// near-zero variance.
pub fn zscore_map(scores: &[(i64, f64)]) -> HashMap<i64, f64> {
    let mut out = HashMap::new();
    if scores.len() < 2 {
        return out;
    }
    let n = scores.len() as f64;
    let mean = scores.iter().map(|(_, s)| *s).sum::<f64>() / n;
    let var = scores.iter().map(|(_, s)| (*s - mean) * (*s - mean)).sum::<f64>() / n;
    let std = var.sqrt();
    if std < 1e-6 {
        return out;
    }
    out.reserve(scores.len());
    for &(id, s) in scores {
        out.insert(id, (s - mean) / std);
    }
    out
}

/// Report returned by `embed_code_defs_report` so CLI/diagnostics always
/// expose remaining unembedded definitions (never a silent partial cap).
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct EmbedCodeReport {
    pub embedded: usize,
    pub reused: usize,
    pub pending_remaining: usize,
}

/// Summary of indexed vs pending code vectors for `memcastle status`.
pub fn code_vector_status(conn: &Connection, project_id: i64) -> Option<(String, usize, usize)> {
    let total: i64 = conn
        .query_row(
            "SELECT count(*) FROM code_defs WHERE project_id = ?1 AND kind != 'variant'",
            [project_id],
            |r| r.get(0),
        )
        .ok()?;
    if total == 0 {
        return None;
    }
    let space_row: Option<(i64, String, i64, String, String)> = conn
        .query_row(
            "SELECT s.id, s.model, s.dims, s.precision, s.runtime
             FROM spaces s
             WHERE EXISTS(SELECT 1 FROM code_vectors v WHERE v.space_id = s.id AND v.project_id = ?1)
             ORDER BY CASE WHEN s.runtime = 'static' THEN 0 ELSE 1 END, s.id DESC
             LIMIT 1",
            [project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let Some((sid, model, dims, prec, rt)) = space_row else {
        return Some(("none".to_string(), 0, total as usize));
    };
    let indexed: i64 = conn
        .query_row(
            "SELECT count(*) FROM code_vectors WHERE space_id = ?1 AND project_id = ?2",
            params![sid, project_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Some((format!("{model} {dims}d {prec} ({rt})"), indexed as usize, total as usize))
}

/// Embed pending `code_defs` rows for `project_id` into `code_vectors` under
/// `space`, pruning orphaned vectors whose definitions no longer exist.
/// Returns total defs populated (`embedded + reused`).
pub fn embed_code_defs(
    conn: &mut Connection,
    project_id: i64,
    space: &crate::embed::Space,
    embedder: &mut dyn crate::embed::Embedder,
    limit: Option<usize>,
) -> Result<usize> {
    let r = embed_code_defs_report(conn, project_id, space, embedder, limit)?;
    Ok(r.embedded + r.reused)
}

/// Detailed variant of `embed_code_defs`: embeds all pending non-variant defs
/// when `limit` is `None` on a fast static space (no silent `10_000` cap), and
/// reports `embedded`, `reused`, and `pending_remaining`.
pub fn embed_code_defs_report(
    conn: &mut Connection,
    project_id: i64,
    space: &crate::embed::Space,
    embedder: &mut dyn crate::embed::Embedder,
    limit: Option<usize>,
) -> Result<EmbedCodeReport> {
    conn.execute(
        "DELETE FROM code_vectors
         WHERE space_id = ?1 AND project_id = ?2
           AND def_id NOT IN (SELECT id FROM code_defs WHERE project_id = ?2)",
        params![space.id, project_id],
    )?;

    let sql_limit: i64 = match limit {
        Some(n) => n as i64,
        None if crate::embed::static_emb::is_static_space(&space.def) => i64::MAX,
        None => 10_000,
    };
    let pending: Vec<(i64, String, String, String, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT d.id, d.path, d.kind, d.owner, d.name, d.name_words, d.words
             FROM code_defs d
             LEFT JOIN code_vectors v
               ON v.space_id = ?1 AND v.project_id = d.project_id AND v.def_id = d.id
             WHERE d.project_id = ?2 AND v.def_id IS NULL AND d.kind != 'variant'
             ORDER BY
               CASE WHEN d.kind = 'fn' AND d.words NOT LIKE '%zztestzz%' THEN 0
                    WHEN d.kind = 'fn' THEN 1
                    WHEN d.kind IN ('type', 'class', 'struct', 'interface') THEN 2
                    ELSE 3 END,
               d.id
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![space.id, project_id, sql_limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    if pending.is_empty() {
        return Ok(EmbedCodeReport::default());
    }

    let dims = space.def.dims;
    let batch_size = embedder.preferred_batch_size().max(1);
    let mut embedded = 0usize;
    let mut reused = 0usize;
    let mut to_embed: Vec<(i64, [u8; 32], String)> = Vec::new();

    // Preload direct non-hub callee identifier words per `(path, caller)` in one
    // sequential scan so function embeddings capture *what they call*, not just
    // their own header/local tokens.
    let mut callees_by_fn: HashMap<(String, String), Vec<String>> = HashMap::new();
    {
        let mut cstmt = conn.prepare(
            "SELECT DISTINCT src, caller, callee FROM code_calls
             WHERE project_id = ?1 ORDER BY src, caller, callee",
        )?;
        let rows = cstmt.query_map([project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows.flatten() {
            let (src, caller, callee) = row;
            if is_semantic_noise_callee(&callee) {
                continue;
            }
            let entry = callees_by_fn.entry((src, caller)).or_default();
            if entry.len() < 8 {
                entry.push(callee);
            }
        }
    }

    // Pass 1: Content-addressed cache lookup (Cursor pattern). Moves, line shifts,
    // reformats, and duplicate boilerplate reuse cached vectors with 0 compute.
    {
        let tx = conn.transaction()?;
        {
            let mut cache_get = tx.prepare_cached(
                "SELECT vec FROM code_vector_cache WHERE space_id = ?1 AND content_hash = ?2",
            )?;
            let mut ins = tx.prepare_cached(
                "INSERT OR REPLACE INTO code_vectors (space_id, project_id, def_id, vec, content_hash, bq)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            )?;
            let mut callee_toks = Vec::new();
            for (id, path, kind, owner, name, name_words, words) in pending {
                let (title, mut compact_body, mut body) = compact_def_text(&path, &kind, &owner, &name, &name_words, &words);
                if let Some(cals) = callees_by_fn.get(&(path.clone(), name.clone())) {
                    let mut extra: Vec<String> = Vec::new();
                    for cal in cals {
                        crate::embed::static_emb::tokenize_code(cal, &mut callee_toks);
                        for t in &callee_toks {
                            if !crate::embed::static_emb::is_code_syntax_noise(t) && extra.len() < 12 {
                                extra.push(t.clone());
                            }
                        }
                    }
                    if !extra.is_empty() {
                        let cstr = extra.join(" ");
                        compact_body.push(' ');
                        compact_body.push_str(&cstr);
                        body.push(' ');
                        body.push_str(&cstr);
                    }
                }
                let hash = code_def_content_hash(&kind, &name_words, &compact_body);
                if let Ok(cached_vec) = cache_get.query_row(params![space.id, &hash[..]], |r| r.get::<_, Vec<u8>>(0)) {
                    ins.execute(params![space.id, project_id, id, &cached_vec, &hash[..]])?;
                    reused += 1;
                } else {
                    let doc = space.def.doc_text(&title, &body);
                    to_embed.push((id, hash, doc));
                }
            }
        }
        tx.commit()?;
    }

    // Deduplicate identical uncached content hashes within this run, and sort by
    // text length so batching never pads short functions to long ones.
    let mut by_hash: HashMap<[u8; 32], Vec<i64>> = HashMap::new();
    let mut unique_work: Vec<([u8; 32], String)> = Vec::new();
    for (id, hash, doc) in to_embed {
        let entry = by_hash.entry(hash).or_default();
        if entry.is_empty() {
            unique_work.push((hash, doc));
        }
        entry.push(id);
    }
    unique_work.sort_by_key(|(_, doc)| doc.len());

    let mut floats: Vec<f32> = Vec::new();
    let mut blob: Vec<u8> = Vec::with_capacity(dims * 2);

    for chunk in unique_work.chunks(batch_size) {
        let refs: Vec<&str> = chunk.iter().map(|(_, doc)| doc.as_str()).collect();
        floats.clear();
        embedder.embed(&refs, &mut floats)?;
        let emb_dims = embedder.dims();
        if emb_dims == 0 || floats.len() != chunk.len() * emb_dims {
            continue;
        }
        let tx = conn.transaction()?;
        {
            let mut ins_cache = tx.prepare_cached(
                "INSERT OR REPLACE INTO code_vector_cache (space_id, content_hash, vec)
                 VALUES (?1, ?2, ?3)",
            )?;
            let mut ins_vec = tx.prepare_cached(
                "INSERT OR REPLACE INTO code_vectors (space_id, project_id, def_id, vec, content_hash, bq)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            )?;
            for (i, (hash, _)) in chunk.iter().enumerate() {
                let mut v = floats[i * emb_dims..(i + 1) * emb_dims].to_vec();
                if v.len() > dims {
                    crate::embed::truncate_normalise(&mut v, dims);
                } else if v.len() < dims {
                    v.resize(dims, 0.0);
                }
                blob.clear();
                crate::embed::encode_f16(&v, &mut blob);
                ins_cache.execute(params![space.id, &hash[..], &blob])?;
                if let Some(ids) = by_hash.get(hash) {
                    for &def_id in ids {
                        ins_vec.execute(params![space.id, project_id, def_id, &blob, &hash[..]])?;
                        embedded += 1;
                    }
                }
            }
        }
        tx.commit()?;
    }

    // Build/refresh mean-centered 1-bit BQ centroid + packed codes whenever vectors changed.
    if embedded > 0 || reused > 0 {
        let _ = rebuild_code_bq(conn, project_id, space.id, dims);
    }

    let pending_remaining: i64 = conn
        .query_row(
            "SELECT count(*) FROM code_defs d
             LEFT JOIN code_vectors v
               ON v.space_id = ?1 AND v.project_id = d.project_id AND v.def_id = d.id
             WHERE d.project_id = ?2 AND v.def_id IS NULL AND d.kind != 'variant'",
            params![space.id, project_id],
            |r| r.get(0),
        )
        .unwrap_or(0);

    Ok(EmbedCodeReport {
        embedded,
        reused,
        pending_remaining: pending_remaining.max(0) as usize,
    })
}
