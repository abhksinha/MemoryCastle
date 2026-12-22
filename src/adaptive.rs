//! Adaptive retrieval primitives (Sections 3–7 of
//! `recommendations/adaptive-retrieval.md`), kept strictly opt-in and
//! deterministic so normal search stays local and unchanged when disabled or
//! when a project has no verified feedback.
//!
//! - Section 3: Project-local explicit feedback ledger (`feedback_events`).
//! - Section 4: Offline sparse term associations (`SparseAssocTable`).
//! - Section 5: Offline L2-regularized pairwise logistic rerank weight fitter.
//! - Section 6: Low-rank global query embedding correction (`QueryLoRA`).
//! - Section 7: Opt-in, allowlisted cross-project term transfer.

use crate::{err, fts, secrets, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Feature order matching `static_rerank_hits` in `src/search.rs` before
/// metadata adjustments (`cue`, `superseded`, `scope.weight`).
pub const STATIC_RERANK_FEATURES: [&str; 8] = [
    "ms",      // IDF-weighted hinged token MaxSim
    "bm25",    // BM25 raw score (z-scored)
    "rm3",     // 1-step Rocchio/RM3 cosine (z-scored)
    "heading", // IDF-weighted heading overlap (z-scored)
    "gcos_c",  // centered global cosine (z-scored)
    "spec",    // note specificity 1 / ln(e + n_chunks) (z-scored)
    "prox",    // tight-window proximity (z-scored)
    "bigram",  // soft bigram MaxSim (z-scored)
];

/// Shipped coefficient vector `w0` used in `static_rerank_hits` (LOSO-CV
/// Newton-Raphson pairwise logistic weights, all 4 folds within ±0.01).
pub const STATIC_RERANK_W0: [f64; 8] = [0.87, 0.80, 0.29, 0.13, 0.33, 0.50, 0.07, 0.10];

/// Empirical-Bayes shrinkage schedule `lambda(n) = base / sqrt(1 + n / 20)`.
/// Keeps weights anchored near shipped `w0` when feedback is sparse so early
/// sessions never regress MRR, then relaxes smoothly as verified pairs grow.
pub fn adaptive_lambda(base_lambda: f64, num_pairs: usize) -> f64 {
    base_lambda.max(1e-4) / (1.0 + (num_pairs as f64) / 20.0).sqrt()
}

/// Current version tag for serialized sparse association tables.
pub const ASSOC_SCHEMA_VERSION: u32 = 1;

/// Minimum supporting distinct sessions for a term pair (Section 4).
pub const ASSOC_MIN_SESSIONS: usize = 3;

/// Maximum retained neighbors per query term (Section 4).
pub const ASSOC_MAX_NEIGHBORS: usize = 8;

/// Maximum total expansion terms added at search time (Section 4).
pub const ASSOC_MAX_EXPANSIONS: usize = 2;

/// Maximum extra lexical candidates fetched via expansion (Section 4).
pub const ASSOC_MAX_EXTRA_CANDIDATES: usize = 10;

/// Minimum distinct consenting projects required for shared transfer (Section 7).
pub const TRANSFER_MIN_PROJECTS: usize = 3;

// ============================================================================
// Section 3: Explicit project-local feedback ledger
// ============================================================================

/// Outcome label for an explicit confirmation tied to a search and note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Helpful,
    Incorrect,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Helpful => "helpful",
            Outcome::Incorrect => "incorrect",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "helpful" | "yes" | "good" | "pos" | "1" => Ok(Outcome::Helpful),
            "incorrect" | "no" | "bad" | "neg" | "0" => Ok(Outcome::Incorrect),
            other => Err(err!("invalid feedback outcome '{other}' (expected helpful|incorrect)")),
        }
    }
}

/// One deduplicated explicit feedback event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackEvent {
    pub project_id: i64,
    pub session: String,
    pub norm_question: String,
    pub note_id: i64,
    pub note_rev: i64,
    pub outcome: Outcome,
    pub search_id: Option<i64>,
    pub at: i64,
}

/// Initializes the `feedback_events` table idempotently.
pub fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS feedback_events (
            project_id    INTEGER NOT NULL,
            session       TEXT    NOT NULL,
            norm_question TEXT    NOT NULL,
            note_id       INTEGER NOT NULL,
            note_rev      INTEGER NOT NULL,
            outcome       TEXT    NOT NULL CHECK (outcome IN ('helpful', 'incorrect')),
            search_id     INTEGER,
            at            INTEGER NOT NULL,
            retracted     INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (project_id, session, norm_question, note_id, note_rev)
        );
        CREATE INDEX IF NOT EXISTS idx_feedback_project_active
            ON feedback_events(project_id, retracted, outcome);
        CREATE TABLE IF NOT EXISTS transfer_consent (
            project_id  INTEGER PRIMARY KEY,
            contribute  INTEGER NOT NULL DEFAULT 0,
            receive     INTEGER NOT NULL DEFAULT 0,
            updated_at  INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

/// Returns true when feedback logging is enabled (respects `MEMORYCASTLE_NO_LEDGER=1`
/// and `MEMORYCASTLE_FEEDBACK=0|off|false`).
pub fn feedback_logging_enabled() -> bool {
    if std::env::var_os("MEMORYCASTLE_NO_LEDGER").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return false;
    }
    !matches!(
        std::env::var("MEMORYCASTLE_FEEDBACK").ok().as_deref(),
        Some("0") | Some("off") | Some("false") | Some("OFF") | Some("FALSE")
    )
}

/// Normalizes a question string for deduplication: lowercase, collapse whitespace.
pub fn normalize_question(q: &str) -> String {
    q.split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Records an explicit feedback label tied to a project, session, normalized
/// question, note ID, and note revision. Verifies project membership and active
/// note status. Deduplicates by `(project_id, session, norm_question, note_id, note_rev)`;
/// corrections replace the previous vote and clear any retraction flag.
///
/// Returns `Ok(true)` when persisted, `Ok(false)` when skipped because logging
/// is disabled or the event is marked synthetic/evaluation.
#[allow(clippy::too_many_arguments)]
pub fn record_feedback(
    conn: &Connection,
    project_id: i64,
    session: &str,
    question: &str,
    note_id: i64,
    outcome: Outcome,
    search_id: Option<i64>,
    at: i64,
    is_synthetic: bool,
) -> Result<bool> {
    if is_synthetic || !feedback_logging_enabled() {
        return Ok(false);
    }
    ensure_schema(conn)?;
    let norm_q = normalize_question(question);
    if norm_q.is_empty() {
        return Err(err!("feedback question must not be empty"));
    }
    // Verify note belongs to project and is not deleted.
    let note_rev: i64 = conn
        .query_row(
            "SELECT saved_at FROM notes WHERE id = ?1 AND project_id = ?2 AND deleted_at IS NULL",
            params![note_id, project_id],
            |r| r.get(0),
        )
        .map_err(|_| err!("note {note_id} does not belong to active project {project_id}"))?;
    if let Some(sid) = search_id {
        let ok: i64 = conn
            .query_row(
                "SELECT count(*) FROM searches WHERE id = ?1 AND project_id = ?2",
                params![sid, project_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if ok == 0 {
            return Err(err!("search {sid} does not belong to project {project_id}"));
        }
    }
    conn.execute(
        "INSERT INTO feedback_events
            (project_id, session, norm_question, note_id, note_rev, outcome, search_id, at, retracted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)
         ON CONFLICT(project_id, session, norm_question, note_id, note_rev)
         DO UPDATE SET outcome = excluded.outcome,
                       search_id = excluded.search_id,
                       at = excluded.at,
                       retracted = 0",
        params![project_id, session, norm_q, note_id, note_rev, outcome.as_str(), search_id, at],
    )?;
    Ok(true)
}

/// Retracts a previously recorded feedback vote for the given key.
pub fn retract_feedback(
    conn: &Connection,
    project_id: i64,
    session: &str,
    question: &str,
    note_id: i64,
    note_rev: i64,
) -> Result<bool> {
    ensure_schema(conn)?;
    let norm_q = normalize_question(question);
    let changed = conn.execute(
        "UPDATE feedback_events
         SET retracted = 1
         WHERE project_id = ?1 AND session = ?2 AND norm_question = ?3
           AND note_id = ?4 AND note_rev = ?5 AND retracted = 0",
        params![project_id, session, norm_q, note_id, note_rev],
    )?;
    Ok(changed > 0)
}

/// Rebuilds derived feedback eligibility after note deletion, revision, or
/// supersession: retracts feedback tied to deleted or superseded notes or stale
/// revisions (`note_rev != notes.saved_at`).
pub fn rebuild_derived_feedback(conn: &Connection, project_id: i64) -> Result<usize> {
    ensure_schema(conn)?;
    let changed = conn.execute(
        "UPDATE feedback_events
         SET retracted = 1
         WHERE project_id = ?1
           AND retracted = 0
           AND NOT EXISTS (
               SELECT 1 FROM notes n
               WHERE n.id = feedback_events.note_id
                 AND n.project_id = feedback_events.project_id
                 AND n.deleted_at IS NULL
                 AND n.saved_at = feedback_events.note_rev
           )",
        params![project_id],
    )?;
    // Retract votes for notes superseded according to `notes.superseded_by`.
    let sup_changed = conn.execute(
        "UPDATE feedback_events
         SET retracted = 1
         WHERE project_id = ?1
           AND retracted = 0
           AND EXISTS (
               SELECT 1 FROM notes n
               WHERE n.id = feedback_events.note_id
                 AND n.project_id = feedback_events.project_id
                 AND n.superseded_by IS NOT NULL
           )",
        params![project_id],
    )?;
    Ok(changed + sup_changed)
}

/// Lists active (non-retracted) feedback events for a project in deterministic order.
pub fn active_feedback(conn: &Connection, project_id: i64) -> Result<Vec<FeedbackEvent>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(
        "SELECT project_id, session, norm_question, note_id, note_rev, outcome, search_id, at
         FROM feedback_events
         WHERE project_id = ?1 AND retracted = 0
         ORDER BY at ASC, session ASC, norm_question ASC, note_id ASC, note_rev ASC",
    )?;
    let rows = stmt
        .query_map([project_id], |r| {
            let outcome_s: String = r.get(5)?;
            Ok(FeedbackEvent {
                project_id: r.get(0)?,
                session: r.get(1)?,
                norm_question: r.get(2)?,
                note_id: r.get(3)?,
                note_rev: r.get(4)?,
                outcome: if outcome_s == "helpful" { Outcome::Helpful } else { Outcome::Incorrect },
                search_id: r.get(6)?,
                at: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Counts distinct confirmed normalized intents for a project (feasibility metric).
pub fn distinct_confirmed_intents(conn: &Connection, project_id: i64) -> Result<usize> {
    ensure_schema(conn)?;
    let n: i64 = conn.query_row(
        "SELECT count(DISTINCT norm_question) FROM feedback_events
         WHERE project_id = ?1 AND retracted = 0",
        [project_id],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

// ============================================================================
// Section 4: Sparse term associations (versioned, project-local, deterministic)
// ============================================================================

/// One weighted association from a query term to a note term.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TermNeighbor {
    pub term: String,
    pub weight: f64,
    pub sessions: usize,
}

/// Versioned offline sparse term association table for a single project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SparseAssocTable {
    pub version: u32,
    pub project_id: i64,
    pub num_examples: usize,
    pub neighbors: BTreeMap<String, Vec<TermNeighbor>>,
}

/// A single clean lexical term eligible for sparse expansion (excludes secrets,
/// file paths, exact identifiers, and stopwords).
pub fn is_expandable_term(tok: &str) -> bool {
    if tok.len() < 3 || tok.len() > 32 {
        return false;
    }
    if tok.contains('/') || tok.contains('\\') || tok.contains('.') || tok.contains("::") || tok.contains('_') {
        return false;
    }
    if tok.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    if fts::is_identifier(tok) || crate::search::is_static_stopword(tok) {
        return false;
    }
    if secrets::suspicious_name(tok) || secrets::suspicious_content(tok).is_some() {
        return false;
    }
    tok.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
}

/// Extracts distinct normalized expandable terms from text.
pub fn extract_expandable_terms(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '/' && c != '.') {
        let low = raw.trim_matches('-').to_ascii_lowercase();
        if is_expandable_term(&low) {
            out.insert(low);
        }
    }
    out
}

/// Computes the exact smoothed PMI weight specified in Section 4:
/// `weight = c / (c + 5) * max(0, ln(c * N / (a * b)))`.
pub fn smoothed_pmi_weight(n: usize, a: usize, b: usize, c: usize) -> f64 {
    if n == 0 || a == 0 || b == 0 || c == 0 {
        return 0.0;
    }
    let nf = n as f64;
    let af = a as f64;
    let bf = b as f64;
    let cf = c as f64;
    let ratio = (cf * nf) / (af * bf);
    if !ratio.is_finite() || ratio <= 1.0 {
        return 0.0;
    }
    (cf / (cf + 5.0)) * ratio.ln().max(0.0)
}

/// One deduplicated helpful example for building `SparseAssocTable`.
#[derive(Debug, Clone)]
pub struct HelpfulPair {
    pub session: String,
    pub query: String,
    pub note_title_and_decision: String,
}

impl SparseAssocTable {
    pub fn empty(project_id: i64) -> Self {
        Self {
            version: ASSOC_SCHEMA_VERSION,
            project_id,
            num_examples: 0,
            neighbors: BTreeMap::new(),
        }
    }

    /// Builds a deterministic sparse term association table from helpful pairs.
    /// Counts each term pair once per deduplicated example, skips pairs with
    /// fewer than `min_sessions` supporting distinct sessions, and retains at
    /// most `max_neighbors` per query term (ties broken lexically).
    pub fn build(
        project_id: i64,
        examples: &[HelpfulPair],
        min_sessions: usize,
        max_neighbors: usize,
    ) -> Self {
        let n = examples.len();
        if n == 0 {
            return Self::empty(project_id);
        }
        let mut df_q: HashMap<String, usize> = HashMap::new();
        let mut df_d: HashMap<String, usize> = HashMap::new();
        let mut co: HashMap<(String, String), (usize, BTreeSet<String>)> = HashMap::new();

        for ex in examples {
            let qterms = extract_expandable_terms(&ex.query);
            let dterms = extract_expandable_terms(&ex.note_title_and_decision);
            for qt in &qterms {
                *df_q.entry(qt.clone()).or_insert(0) += 1;
            }
            for dt in &dterms {
                *df_d.entry(dt.clone()).or_insert(0) += 1;
            }
            for qt in &qterms {
                for dt in &dterms {
                    if qt == dt {
                        continue;
                    }
                    let entry = co.entry((qt.clone(), dt.clone())).or_insert_with(|| (0, BTreeSet::new()));
                    entry.0 += 1;
                    entry.1.insert(ex.session.clone());
                }
            }
        }

        let max_df = if n >= 5 { ((n as f64) * 0.60).floor() as usize } else { n };
        let mut grouped: BTreeMap<String, Vec<TermNeighbor>> = BTreeMap::new();
        for ((qt, dt), (c, sessions)) in co {
            let sc = sessions.len();
            if sc < min_sessions {
                continue;
            }
            let a = df_q.get(&qt).copied().unwrap_or(0);
            let b = df_d.get(&dt).copied().unwrap_or(0);
            // Suppress boilerplate terms appearing in >60% of examples (keeps
            // domain synonyms like `titlesec -> fancyhdr`, drops `first -> session`).
            if a > max_df || b > max_df {
                continue;
            }
            let w = smoothed_pmi_weight(n, a, b, c);
            if w > 0.0 && w.is_finite() {
                grouped.entry(qt).or_default().push(TermNeighbor {
                    term: dt,
                    weight: w,
                    sessions: sc,
                });
            }
        }
        for list in grouped.values_mut() {
            list.sort_by(|x, y| {
                y.weight
                    .total_cmp(&x.weight)
                    .then_with(|| x.term.cmp(&y.term))
            });
            list.truncate(max_neighbors);
        }
        Self {
            version: ASSOC_SCHEMA_VERSION,
            project_id,
            num_examples: n,
            neighbors: grouped,
        }
    }

    /// Returns at most `max_expansions` (default `ASSOC_MAX_EXPANSIONS = 2`)
    /// expansion terms for `query`, excluding terms already in `query`.
    /// Callers MUST keep these separate from verbatim matches, exact-ID bypass,
    /// confidence gates, and feedback labels.
    pub fn expand_query(&self, query: &str, max_expansions: usize) -> Vec<TermNeighbor> {
        let qterms = extract_expandable_terms(query);
        if qterms.is_empty() || self.neighbors.is_empty() || max_expansions == 0 {
            return Vec::new();
        }
        // Simple negation guard: skip expanding a term immediately preceded by "not"/"no"/"never"/"without".
        let toks: Vec<String> = query
            .split_whitespace()
            .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-').to_ascii_lowercase())
            .collect();
        let mut negated: HashSet<String> = HashSet::new();
        for w in toks.windows(2) {
            if matches!(w[0].as_str(), "not" | "no" | "never" | "without") {
                negated.insert(w[1].clone());
            }
        }
        let mut best: BTreeMap<String, TermNeighbor> = BTreeMap::new();
        for qt in &qterms {
            if negated.contains(qt) {
                continue;
            }
            if let Some(nbrs) = self.neighbors.get(qt) {
                for nb in nbrs {
                    if qterms.contains(&nb.term) {
                        continue;
                    }
                    best.entry(nb.term.clone())
                        .and_modify(|cur| {
                            if nb.weight > cur.weight {
                                *cur = nb.clone();
                            }
                        })
                        .or_insert_with(|| nb.clone());
                }
            }
        }
        let mut out: Vec<TermNeighbor> = best.into_values().collect();
        out.sort_by(|x, y| y.weight.total_cmp(&x.weight).then_with(|| x.term.cmp(&y.term)));
        out.truncate(max_expansions);
        out
    }
}

// ============================================================================
// Section 5: Offline pairwise logistic ranking weight fitter
// ============================================================================

/// Numerically stable `log(1 + exp(x))`.
#[inline]
pub fn softplus(x: f64) -> f64 {
    if x > 30.0 {
        x
    } else if x < -30.0 {
        x.exp()
    } else {
        (1.0 + x.exp()).ln()
    }
}

/// Logistic sigmoid `1 / (1 + exp(-x))`, numerically stable.
#[inline]
pub fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        let e = (-x).exp();
        1.0 / (1.0 + e)
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// One preference pair difference vector `d = features(helpful) - features(incorrect)`.
pub type PairDiff = [f64; 8];

/// Evaluates objective `mean(softplus(-w·d)) + lambda * ||w - w0||^2`.
pub fn pairwise_objective(w: &[f64; 8], w0: &[f64; 8], diffs: &[PairDiff], lambda: f64) -> f64 {
    let n = diffs.len().max(1) as f64;
    let loss: f64 = diffs
        .iter()
        .map(|d| {
            let dot: f64 = w.iter().zip(d.iter()).map(|(a, b)| a * b).sum();
            softplus(-dot)
        })
        .sum::<f64>()
        / n;
    let reg: f64 = w.iter().zip(w0.iter()).map(|(a, b)| (a - b) * (a - b)).sum();
    loss + lambda * reg
}

/// Solves `A x = b` for an `8×8` symmetric positive definite matrix via
/// Gaussian elimination with partial pivoting. Returns `None` if singular.
fn solve_8x8(mut a: [[f64; 8]; 8], mut b: [f64; 8]) -> Option<[f64; 8]> {
    for col in 0..8 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (row, rvals) in a.iter().enumerate().skip(col + 1) {
            let v = rvals[col].abs();
            if v > best {
                best = v;
                pivot = row;
            }
        }
        if !best.is_finite() || best < 1e-12 {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for row in (col + 1)..8 {
            let f = a[row][col] / diag;
            a[row][col] = 0.0;
            for k in (col + 1)..8 {
                a[row][k] -= f * a[col][k];
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = [0.0f64; 8];
    for row in (0..8).rev() {
        let mut s = b[row];
        for k in (row + 1)..8 {
            s -= a[row][k] * x[k];
        }
        let val = s / a[row][row];
        if !val.is_finite() {
            return None;
        }
        x[row] = val;
    }
    Some(x)
}

/// Evaluates gradient of `mean(softplus(-w·d)) + lambda * ||w - w0||^2`.
pub fn pairwise_gradient(w: &[f64; 8], w0: &[f64; 8], diffs: &[PairDiff], lambda: f64) -> [f64; 8] {
    let mut g = [0.0f64; 8];
    if diffs.is_empty() {
        return g;
    }
    let n = diffs.len() as f64;
    for d in diffs {
        let dot: f64 = w.iter().zip(d.iter()).map(|(a, b)| a * b).sum();
        let s = sigmoid(-dot);
        for j in 0..8 {
            g[j] -= s * d[j];
        }
    }
    for j in 0..8 {
        g[j] = g[j] / n + 2.0 * lambda * (w[j] - w0[j]);
    }
    g
}

/// Deterministic offline damped Newton-Raphson solver with Armijo backtracking
/// minimizing the strictly convex objective:
/// `mean(log(1 + exp(-w·d))) + lambda * ||w - w0||^2`.
/// Converges quadratically in ~10 iterations to `||grad||_inf < 1e-8` with no
/// learning-rate sensitivity. Returns `w0` unchanged when `diffs` is empty.
pub fn fit_rerank_weights(
    diffs: &[PairDiff],
    w0: &[f64; 8],
    lambda: f64,
    _lr: f64,
    max_iters: usize,
) -> [f64; 8] {
    if diffs.is_empty() || max_iters == 0 {
        return *w0;
    }
    let mut w = *w0;
    let n = diffs.len() as f64;
    let damp = (2.0 * lambda).max(1e-8);
    for _ in 0..max_iters {
        let g = pairwise_gradient(&w, w0, diffs, lambda);
        let g_inf = g.iter().map(|x| x.abs()).fold(0.0f64, f64::max);
        if g_inf < 1e-9 {
            break;
        }
        let mut h = [[0.0f64; 8]; 8];
        for d in diffs {
            let dot: f64 = w.iter().zip(d.iter()).map(|(a, b)| a * b).sum();
            let s = sigmoid(-dot);
            let curv = s * (1.0 - s);
            for i in 0..8 {
                for j in 0..8 {
                    h[i][j] += curv * d[i] * d[j];
                }
            }
        }
        for i in 0..8 {
            for j in 0..8 {
                h[i][j] /= n;
            }
            h[i][i] += damp;
        }
        let rhs = [-g[0], -g[1], -g[2], -g[3], -g[4], -g[5], -g[6], -g[7]];
        let step = match solve_8x8(h, rhs) {
            Some(s) => s,
            None => rhs, // fallback to steepest descent
        };
        let f0 = pairwise_objective(&w, w0, diffs, lambda);
        let dir_deriv: f64 = g.iter().zip(step.iter()).map(|(a, b)| a * b).sum();
        if !dir_deriv.is_finite() || dir_deriv >= 0.0 {
            break;
        }
        // Armijo backtracking line search guarantees strict monotone decrease.
        let mut alpha = 1.0f64;
        let mut accepted = false;
        while alpha >= 1e-6 {
            let mut cand = [0.0f64; 8];
            for j in 0..8 {
                cand[j] = w[j] + alpha * step[j];
            }
            if cand.iter().all(|x| x.is_finite()) {
                let fc = pairwise_objective(&cand, w0, diffs, lambda);
                if fc <= f0 + 1e-4 * alpha * dir_deriv {
                    w = cand;
                    accepted = true;
                    break;
                }
            }
            alpha *= 0.5;
        }
        if !accepted {
            break;
        }
    }
    w
}

/// Selects `lambda` strictly on the development split by minimizing dev loss.
pub fn select_lambda(
    train_diffs: &[PairDiff],
    dev_diffs: &[PairDiff],
    w0: &[f64; 8],
    candidates: &[f64],
    lr: f64,
    steps: usize,
) -> (f64, [f64; 8]) {
    if train_diffs.is_empty() || dev_diffs.is_empty() || candidates.is_empty() {
        return (1.0, *w0);
    }
    let mut best_lam = candidates[0];
    let mut best_w = *w0;
    let mut best_dev = f64::INFINITY;
    for &lam in candidates {
        let w = fit_rerank_weights(train_diffs, w0, lam, lr, steps);
        let dev_loss = pairwise_objective(&w, w0, dev_diffs, 0.0);
        if dev_loss < best_dev {
            best_dev = dev_loss;
            best_lam = lam;
            best_w = w;
        }
    }
    (best_lam, best_w)
}

// ============================================================================
// Section 6: Low-rank global query embedding correction (`q' = norm(q + U(V^T q))`)
// ============================================================================

/// Low-rank adapter over a frozen query vector of dimension `dims` (512 for Potion).
/// Stored as row-major `u: dims × rank` and `v: dims × rank` float32 arrays.
/// At `dims = 512, rank = 16`, `u` + `v` = `65,536` bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryLoRA {
    pub model_version: String,
    pub dims: usize,
    pub rank: usize,
    /// `dims * rank` row-major weights, initialized to `0.0` so `apply(q) == normalize(q)`.
    pub u: Vec<f32>,
    /// `dims * rank` row-major weights, initialized deterministically nonzero.
    pub v: Vec<f32>,
}

impl QueryLoRA {
    /// Initializes `U = 0` and `V` to a fixed seeded nonzero matrix (xorshift64).
    /// Supports `rank` in `{4, 8, 16}` (or any `rank > 0`).
    pub fn init(model_version: impl Into<String>, dims: usize, rank: usize, seed: u64) -> Self {
        let n = dims * rank;
        let u = vec![0.0f32; n];
        let mut v = Vec::with_capacity(n);
        let mut s = if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed };
        let scale = (1.0f32 / (dims.max(1) as f32).sqrt()) * 0.1;
        for _ in 0..n {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let unit = ((s as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32;
            v.push(unit * scale);
        }
        Self {
            model_version: model_version.into(),
            dims,
            rank,
            u,
            v,
        }
    }

    /// Raw weight size in bytes (`(u.len() + v.len()) * 4`).
    pub fn weight_bytes(&self) -> usize {
        (self.u.len() + self.v.len()) * std::mem::size_of::<f32>()
    }

    /// Returns true if the adapter matches `expected_model_version` and shapes are valid.
    pub fn is_valid_for(&self, expected_model_version: &str) -> bool {
        self.model_version == expected_model_version
            && self.dims > 0
            && self.rank > 0
            && self.u.len() == self.dims * self.rank
            && self.v.len() == self.dims * self.rank
    }

    /// Applies `q' = normalize(q + U(V^T q))` to the global query vector only.
    /// Falls back to `q` verbatim for model-version mismatch, wrong shape,
    /// non-finite values, or zero output.
    pub fn apply(&self, expected_model_version: &str, q: &[f32]) -> Vec<f32> {
        if !self.is_valid_for(expected_model_version) || q.len() != self.dims {
            return q.to_vec();
        }
        if q.iter().any(|x| !x.is_finite()) {
            return q.to_vec();
        }
        // z = V^T q  (len = rank)
        let mut z = vec![0.0f32; self.rank];
        for (i, &qi) in q.iter().enumerate() {
            let row = &self.v[i * self.rank..(i + 1) * self.rank];
            for r in 0..self.rank {
                z[r] += row[r] * qi;
            }
        }
        // out = q + U z
        let mut out = q.to_vec();
        let mut norm2 = 0.0f32;
        for (i, o) in out.iter_mut().enumerate() {
            let row = &self.u[i * self.rank..(i + 1) * self.rank];
            let mut delta = 0.0f32;
            for r in 0..self.rank {
                delta += row[r] * z[r];
            }
            *o += delta;
            if !o.is_finite() {
                return q.to_vec();
            }
            norm2 += *o * *o;
        }
        let norm = norm2.sqrt();
        if !norm.is_finite() || norm <= 1e-12 {
            return q.to_vec();
        }
        let inv = 1.0 / norm;
        for o in &mut out {
            *o *= inv;
        }
        out
    }

    /// One deterministic SGD epoch of pairwise logistic loss on corrected cosine
    /// differences `(q' · (pos - neg))` with L2 regularization on `U` and `V`.
    pub fn train_pairs(
        &mut self,
        pairs: &[(Vec<f32>, Vec<f32>, Vec<f32>)], // (q, pos_doc, neg_doc)
        lr: f32,
        l2: f32,
        epochs: usize,
    ) {
        if pairs.is_empty() || epochs == 0 {
            return;
        }
        let dims = self.dims;
        let rank = self.rank;
        let mut g_u = vec![0.0f32; dims * rank];
        let mut g_v = vec![0.0f32; dims * rank];
        let mut z = vec![0.0f32; rank];
        let mut uz = vec![0.0f32; dims];
        let mut g_z = vec![0.0f32; rank];

        for _ in 0..epochs {
            g_u.fill(0.0);
            g_v.fill(0.0);
            let n = pairs.len() as f32;
            for (q, pos, neg) in pairs {
                if q.len() != dims || pos.len() != dims || neg.len() != dims {
                    continue;
                }
                // z = V^T q
                z.fill(0.0);
                for (i, &qi) in q.iter().enumerate() {
                    let row = &self.v[i * rank..(i + 1) * rank];
                    for r in 0..rank {
                        z[r] += row[r] * qi;
                    }
                }
                // h = q + U z, q_hat = h / ||h|| (exact unit-sphere projection matching `apply`).
                let mut h = vec![0.0f32; dims];
                let mut norm2 = 0.0f32;
                for i in 0..dims {
                    let row = &self.u[i * rank..(i + 1) * rank];
                    let mut d = 0.0f32;
                    for r in 0..rank {
                        d += row[r] * z[r];
                    }
                    uz[i] = d;
                    let hi = q[i] + d;
                    h[i] = hi;
                    norm2 += hi * hi;
                }
                let norm = norm2.sqrt();
                if !norm.is_finite() || norm <= 1e-12 {
                    continue;
                }
                let inv_norm = 1.0 / norm;
                let mut margin = 0.0f32;
                let mut dot_gd_qhat = 0.0f32;
                for i in 0..dims {
                    let qhi = h[i] * inv_norm;
                    let di = pos[i] - neg[i];
                    margin += qhi * di;
                    dot_gd_qhat += qhi * di;
                }
                let coeff = -(sigmoid((-margin) as f64) as f32);
                // Unit-sphere Jacobian: dL/dh = coeff * ((pos - neg) - ((pos - neg)·q_hat)*q_hat) / ||h||
                // Eliminates radial norm-inflation cheating; trains true cosine separation.
                g_z.fill(0.0);
                for i in 0..dims {
                    let qhi = h[i] * inv_norm;
                    let g_hi = coeff * ((pos[i] - neg[i]) - dot_gd_qhat * qhi) * inv_norm;
                    let ur = &self.u[i * rank..(i + 1) * rank];
                    let gur = &mut g_u[i * rank..(i + 1) * rank];
                    for r in 0..rank {
                        gur[r] += g_hi * z[r];
                        g_z[r] += g_hi * ur[r];
                    }
                }
                // g_v[i, r] += q[i] * g_z[r]
                for (i, &qi) in q.iter().enumerate() {
                    let gvr = &mut g_v[i * rank..(i + 1) * rank];
                    for r in 0..rank {
                        gvr[r] += qi * g_z[r];
                    }
                }
            }
            for idx in 0..dims * rank {
                self.u[idx] -= lr * (g_u[idx] / n + 2.0 * l2 * self.u[idx]);
                self.v[idx] -= lr * (g_v[idx] / n + 2.0 * l2 * self.v[idx]);
            }
        }
    }
}

// ============================================================================
// Section 7: Optional cross-project transfer allowlist (default: isolated)
// ============================================================================

/// Per-project consent flags for cross-project term transfer. Default is false/false.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferConsent {
    pub contribute: bool,
    pub receive: bool,
}

/// Persists explicit opt-in consent flags for a project.
pub fn set_transfer_consent(conn: &Connection, project_id: i64, consent: TransferConsent, at: i64) -> Result<()> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO transfer_consent (project_id, contribute, receive, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(project_id) DO UPDATE SET
             contribute = excluded.contribute,
             receive = excluded.receive,
             updated_at = excluded.updated_at",
        params![project_id, i32::from(consent.contribute), i32::from(consent.receive), at],
    )?;
    Ok(())
}

/// Reads consent flags for a project (defaults to fully isolated).
pub fn get_transfer_consent(conn: &Connection, project_id: i64) -> Result<TransferConsent> {
    ensure_schema(conn)?;
    let row = conn.query_row(
        "SELECT contribute, receive FROM transfer_consent WHERE project_id = ?1",
        [project_id],
        |r| Ok(TransferConsent { contribute: r.get::<_, i32>(0)? != 0, receive: r.get::<_, i32>(1)? != 0 }),
    );
    match row {
        Ok(c) => Ok(c),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(TransferConsent::default()),
        Err(e) => Err(e.into()),
    }
}

/// One approved aggregate term pair with local provenance count (no project names,
/// no raw prompts, no paths, no identifiers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedTermPair {
    pub query_term: String,
    pub note_term: String,
    pub weight: f64,
    pub consenting_projects: usize,
}

/// Builds an opt-in, allowlisted shared term table for a receiving project.
/// - Returns empty unless `receiving_project` explicitly opted in to `receive`.
/// - Excludes `receiving_project`'s own data (leave-one-project-out).
/// - Requires `allowlist` membership and support from at least
///   `TRANSFER_MIN_PROJECTS` (3) consenting contributing projects.
pub fn build_shared_transfer_table(
    receiving_project: i64,
    receiving_consent: TransferConsent,
    project_tables: &[(i64, TransferConsent, SparseAssocTable)],
    allowlist: &BTreeSet<(String, String)>,
) -> Vec<SharedTermPair> {
    if !receiving_consent.receive || allowlist.is_empty() {
        return Vec::new();
    }
    let mut agg: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for (pid, consent, tbl) in project_tables {
        if *pid == receiving_project || !consent.contribute {
            continue;
        }
        for (qt, nbrs) in &tbl.neighbors {
            for nb in nbrs {
                let key = (qt.clone(), nb.term.clone());
                if allowlist.contains(&key) && nb.weight > 0.0 && nb.weight.is_finite() {
                    agg.entry(key).or_default().push(nb.weight);
                }
            }
        }
    }
    let mut out = Vec::new();
    for ((qt, nt), ws) in agg {
        if ws.len() < TRANSFER_MIN_PROJECTS {
            continue;
        }
        let mean_w = ws.iter().sum::<f64>() / ws.len() as f64;
        out.push(SharedTermPair {
            query_term: qt,
            note_term: nt,
            weight: mean_w,
            consenting_projects: ws.len(),
        });
    }
    out.sort_by(|a, b| {
        b.weight
            .total_cmp(&a.weight)
            .then_with(|| a.query_term.cmp(&b.query_term))
            .then_with(|| a.note_term.cmp(&b.note_term))
    });
    out
}
