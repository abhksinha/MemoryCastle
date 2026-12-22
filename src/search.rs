//! The search pipeline: BM25 always, the model only when it pays, reciprocal
//! rank fusion, and a trace on every result.

use crate::embed::{self, Embedder, Space};
use crate::fts;
use crate::project::Scope;
use crate::Result;
use rusqlite::{params, OptionalExtension};
use rusqlite::{params_from_iter, Connection};
use std::collections::HashMap;

pub use crate::limits::NO_COVERAGE_FACTOR;
use crate::limits::{BITS_CANDIDATES, BITS_MIN_ROWS, CHANNEL_TOP, RRF_K, SUPERSEDED_WEIGHT};


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Keyword first; the model only when cold and no exact identifier hit.
    Auto,
    /// Never load the model.
    Keyword,
    /// Always run the meaning channel.
    Meaning,
}

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub k: usize,
    pub mode: Mode,
    /// Files this session is working on, repo-relative, with a weight 0 to
    /// 1 (`Context::working_set`); notes linked to them rank higher.
    pub working: Vec<(String, f32)>,
}

/// Where a result came from. Ranks are 1-based; `None` means that channel did
/// not return the chunk.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Trace {
    pub bm25_rank: Option<u16>,
    pub vec_rank: Option<u16>,
    pub score: f32,
    pub weight: f32,
    /// Cosine between the query and this chunk (meaning channel), if computed.
    pub cosine: Option<f32>,
    /// Share of the query's terms found in the chunk text, 0 to 1.
    pub coverage: f32,
    /// 0 to 1: the best of cosine and coverage, what "relevant" is judged on.
    pub confidence: f32,
    /// Graph weight applied: 1.5 when the note links a file or symbol the
    /// question names, 1.2 when a question symbol is defined in a file the
    /// note links, 1.0 otherwise.
    pub graph: f32,
    /// Working-set weight applied: up to `WORKING_WEIGHT` when the note links
    /// a file the session is working on, or a symbol defined in one.
    pub working: f32,
    /// An identifier from the question found verbatim: confidence 1.0 that
    /// outranks the model, unlike a cosine at the ceiling.
    #[serde(skip)]
    pub identifier: bool,
    /// The confidence without the identifier proof: what the model and the
    /// words say. Recall judges by this, since a prompt with a pasted log
    /// holds rare identifiers that prove nothing about what is being asked.
    #[serde(skip)]
    pub judged: f32,
    /// Which wording found this note: 0 the question, 1 the first `--also`.
    pub via: u8,
    /// Cosine to a learned question of this note (`learned.rs`), 0 if none.
    pub learned: f32,
    /// The note's reading (`reader::read`): the question's rare words held
    /// together in its best chunk, 0 to 1.
    #[serde(default)]
    pub reader: f32,
    /// The policy's p(useful) for the note (`policy.rs`), 0 when it did not run.
    #[serde(default)]
    pub policy: f32,
    /// Shown by exploration: under the bar, lifted by a posterior draw.
    #[serde(default)]
    pub explore: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Hit {
    pub chunk_id: i64,
    pub note_id: i64,
    pub project_id: i64,
    pub project: String,
    pub path: String,
    pub heading: String,
    pub saved_at: i64,
    /// The note's own `Date:` header, when it has one.
    pub dated: Option<i64>,
    pub source: String,
    /// Set when the note's header declares a newer note replaced it.
    pub superseded_by: Option<String>,
    /// Codebase files the note is about (from its `Files:` line and body).
    pub files: Vec<String>,
    pub text: String,
    /// 1-based line in the note where the chunk starts.
    pub line: u32,
    /// The line the chunk ends on, from the splitter (0 in a store not yet
    /// rechunked: then the text's own line count stands in).
    #[serde(skip)]
    pub end: u32,
    pub trace: Trace,
    /// Symbols the note names whose code changed since the note was saved
    /// (filled by `mark_code_changed` when a checkout is at hand).
    #[serde(default)]
    pub code_changed: Vec<String>,
    /// True when the note file on disk differs from the indexed version (e.g.
    /// an edited or blocked draft retained on disk while older recall survives).
    #[serde(default)]
    pub draft_modified: bool,
    /// The note's scored chunks as line ranges, best first, at most
    /// `SEARCH_CHUNKS_PER_NOTE`: which lines of the note to read, with their
    /// own confidence. A note that qualified lists its other matching parts
    /// even under `MIN_CONFIDENCE` (a Rejected section missing one of the
    /// question's words still holds the answer).
    #[serde(default)]
    pub parts: Vec<Part>,
}

/// One chunk of a hit's note: lines `line..=end`, its section, its confidence.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Part {
    pub line: u32,
    pub end: u32,
    pub confidence: f32,
    pub section: String,
}

impl Hit {
    /// The last line of the chunk in its note.
    pub fn end_line(&self) -> u32 {
        let own = self.line + (self.text.trim_end().lines().count() as u32).saturating_sub(1);
        own.max(self.end)
    }
}

/// What the pipeline decided, for `--explain`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Explain {
    pub fts_query: Option<String>,
    pub bm25_hits: usize,
    pub model_used: bool,
    pub model_reason: &'static str,
    pub query_cached: bool,
    pub vec_hits: usize,
    /// Milliseconds spent in each stage.
    pub bm25_ms: f32,
    pub embed_ms: f32,
    pub scan_ms: f32,
    /// Learned questions: vector match and word match, milliseconds.
    pub learned_vec_ms: f32,
    pub learned_word_ms: f32,
    /// Vectors examined by the bit prefilter (0 when the exact scan ran).
    pub prefiltered: usize,
    /// Best confidence seen, including hits dropped as irrelevant.
    pub best_confidence: f32,
    /// The question's rare words, which a hit must hold for its cosine to count in full.
    pub distinctive: Vec<String>,
    /// Hits dropped for confidence under the floor.
    pub dropped: usize,
    /// Notes brought in or confirmed by a learned question.
    pub learned: usize,
    /// The question's vector and space when the model ran, for the search log.
    #[serde(skip)]
    pub qvec: Vec<f32>,
    #[serde(skip)]
    pub space_id: Option<i64>,
    /// Code ranges read after learned questions like this one, best first.
    #[serde(skip)]
    pub learned_spans: Vec<(String, u32, u32)>,
    /// The floor applied: `MIN_CONFIDENCE_MODEL` when the model ran, else `MIN_CONFIDENCE`.
    pub floor: f32,
    /// The policy's candidates: note, features, p (for the search log).
    #[serde(skip)]
    pub policy: Vec<(i64, [f32; crate::policy::NF])>,
    /// Hits of the candidate notes above the floor and under the bar, best p
    /// first, for exploration (`Context::search`).
    #[serde(skip)]
    pub under_bar: Vec<Hit>,
    /// Unique note paths in the pre-rerank candidate pool (BM25 + vector +
    /// learned), ordered by raw RRF score descending. Used by `eval` to
    /// separate candidate misses from ranking misses.
    #[serde(skip)]
    pub candidate_paths: Vec<String>,
}

/// A searchable memory: the store, or a baseline. The harness measures any of these.
pub trait Memory {
    fn search(&mut self, scope: &Scope, query: &str, opts: &SearchOptions) -> Result<Vec<Hit>>;
    fn search_with_explain(&mut self, scope: &Scope, query: &str, opts: &SearchOptions) -> Result<(Vec<Hit>, Explain)> {
        Ok((self.search(scope, query, opts)?, Explain::default()))
    }
}

/// Per note, the working-set weight 0 to 1 it earns: over the working files
/// it touches (links the file, or a symbol defined in it, by bare name),
/// the best of the file's session weight times its specificity,
/// `ln(notes / reach) / ln(notes)`: a file one note is about counts in full,
/// a file every note touches counts nothing. Without the discount a session
/// working set reached a median 57% of rushtex's notes (2026-10-22).
pub fn working_factors(conn: &Connection, scope: &Scope, working: &[(String, f32)]) -> Result<HashMap<i64, f32>> {
    let short = |t: &str| t.rsplit("::").next().unwrap_or(t).rsplit('.').next().unwrap_or(t).trim_end_matches("()").to_string();
    let mut out: HashMap<i64, f32> = HashMap::new();
    for pid in scope.ids() {
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM notes WHERE project_id = ?1 AND deleted_at IS NULL", [pid], |r| r.get(0))?;
        if total < 2 {
            continue;
        }
        let mut files: Vec<(i64, String)> = Vec::new();
        let mut syms: HashMap<String, Vec<i64>> = HashMap::new();
        let mut stmt = conn.prepare_cached(
            "SELECT l.note_id, l.kind, l.target FROM links l JOIN notes n ON n.id = l.note_id AND n.deleted_at IS NULL WHERE l.project_id = ?1 AND l.kind IN (0, 2)",
        )?;
        for row in stmt.query_map([pid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))? {
            let (note, kind, target) = row?;
            if kind == 0 {
                files.push((note, target));
            } else {
                syms.entry(short(&target)).or_default().push(note);
            }
        }
        let mut defs = conn.prepare_cached("SELECT name FROM code_defs WHERE project_id = ?1 AND path = ?2")?;
        for (path, w) in working {
            let mut reached: std::collections::HashSet<i64> = files.iter().filter(|(_, t)| crate::graph::same_file(t, path)).map(|(n, _)| *n).collect();
            for name in defs.query_map(rusqlite::params![pid, path], |r| r.get::<_, String>(0))? {
                if let Some(ns) = syms.get(&name?) {
                    reached.extend(ns.iter().copied());
                }
            }
            if reached.is_empty() {
                continue;
            }
            let specific = ((total as f32 / reached.len() as f32).ln() / (total as f32).ln()).clamp(0.0, 1.0);
            for n in reached {
                let e = out.entry(n).or_insert(0.0);
                *e = e.max(w * specific);
            }
        }
    }
    Ok(out)
}

/// The model source for a search: already warm, loadable on demand, or absent.
pub enum ModelSource<'a> {
    None,
    Warm(&'a mut dyn Embedder),
    Lazy(&'a mut dyn FnMut() -> Result<Box<dyn Embedder>>),
}

pub fn search(
    conn: &Connection,
    scope: &Scope,
    query: &str,
    opts: &SearchOptions,
    mut model: ModelSource<'_>,
) -> Result<(Vec<Hit>, Explain)> {
    let mut ex = Explain::default();
    if scope.is_empty() {
        return Ok((Vec::new(), ex));
    }
    // 1. BM25, always.
    let fts_query = fts::build(query);
    ex.fts_query = fts_query.clone();
    let t = std::time::Instant::now();
    let bm25: Vec<(i64, f32)> = match &fts_query {
        Some(q) => bm25_channel(conn, scope, q)?,
        None => Vec::new(),
    };
    ex.bm25_ms = t.elapsed().as_secs_f32() * 1000.0;
    ex.bm25_hits = bm25.len();
    // Identifiers from the question that prove a hit when found verbatim.
    let idents = rare_identifiers(conn, scope, query)?;

    // 2. Decide whether the model runs.
    let space = embed::active_space(conn)?;
    let run_model = match (opts.mode, &space, &model) {
        (Mode::Keyword, _, _) => {
            ex.model_reason = "--keyword";
            false
        }
        (_, None, _) => {
            ex.model_reason = "no active embedding space";
            false
        }
        (_, _, ModelSource::None) => {
            ex.model_reason = "no embedding runtime";
            false
        }
        (Mode::Meaning, _, _) => {
            ex.model_reason = "--meaning";
            true
        }
        (Mode::Auto, _, ModelSource::Warm(_)) => {
            ex.model_reason = "model warm";
            true
        }
        (Mode::Auto, _, ModelSource::Lazy(_)) => {
            if bm25.first().is_some_and(|&(id, _)| exact_identifier_hit(conn, &idents, id).unwrap_or(false)) {
                ex.model_reason = "cold model, exact identifier hit";
                false
            } else {
                ex.model_reason = "cold model loaded";
                true
            }
        }
    };

    // 3. Meaning channel.
    let mut vec_hits: Vec<(f32, i64)> = Vec::new();
    let mut qvec: Vec<f32> = Vec::new();
    if run_model {
        let space = space.as_ref().unwrap();
        let qtext = space.def.query_text(query);
        qvec.reserve(space.def.dims);
        let t = std::time::Instant::now();
        if embed::cached_query(conn, space.id, &qtext, &mut qvec)? {
            ex.query_cached = true;
        } else {
            let mut owned;
            let embedder: &mut dyn Embedder = match &mut model {
                ModelSource::Warm(e) => *e,
                ModelSource::Lazy(open) => {
                    owned = open()?;
                    owned.as_mut()
                }
                ModelSource::None => unreachable!(),
            };
            embedder.embed(&[qtext.as_str()], &mut qvec)?;
            embed::truncate_normalise(&mut qvec, space.def.dims);
            embed::cache_query(conn, space.id, &qtext, &qvec)?;
        }
        ex.embed_ms = t.elapsed().as_secs_f32() * 1000.0;
        ex.model_used = true;
        let t = std::time::Instant::now();
        let (hits_v, prefiltered) = vector_channel(conn, scope, space, &qvec)?;
        vec_hits = hits_v;
        ex.prefiltered = prefiltered;
        ex.scan_ms = t.elapsed().as_secs_f32() * 1000.0;
        ex.vec_hits = vec_hits.len();
    }

    // 4. Fuse.
    let terms: Vec<String> = fts::terms(query).iter().filter(|t| !is_stopword(t)).map(|t| t.to_ascii_lowercase()).collect();
    // An acronym written in capitals (NDK, JWT) is rare and topical even at
    // three letters; everyday short words are not.
    let acronyms: Vec<String> = fts::terms(query).iter().filter(|t| t.len() >= 3 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())).map(|t| t.to_ascii_lowercase()).collect();
    let distinctive = distinctive_terms(conn, scope, &terms, &acronyms)?;
    ex.distinctive = distinctive.clone();
    let mut fused: HashMap<i64, Trace> = HashMap::with_capacity(bm25.len() + vec_hits.len());
    let mut bm25_raw: HashMap<i64, f32> = HashMap::with_capacity(bm25.len());
    for (i, (id, bscore)) in bm25.iter().enumerate() {
        let t = fused.entry(*id).or_default();
        t.bm25_rank = Some(i as u16 + 1);
        t.score += 1.0 / (RRF_K + i as f32 + 1.0);
        bm25_raw.insert(*id, *bscore);
    }
    for (i, (cos, id)) in vec_hits.iter().enumerate() {
        let t = fused.entry(*id).or_default();
        t.vec_rank = Some(i as u16 + 1);
        t.score += 1.0 / (RRF_K + i as f32 + 1.0);
        t.cosine = Some(*cos);
    }
    // Learned questions: an earlier question in other words whose asker
    // then opened a note. That note's closest chunk joins as a third
    // channel, its confidence from the question match (`learned.rs`).
    let mut learned_cos: HashMap<i64, f32> = HashMap::new();
    if run_model {
        let space = space.as_ref().unwrap();
        ex.qvec = qvec.clone();
        ex.space_id = Some(space.id);
        if crate::learned::enabled() {
            let t = std::time::Instant::now();
            let pids: Vec<i64> = scope.ids().collect();
            let m = crate::learned::matches(conn, &pids, space.id, &qvec)?;
            ex.learned_spans = m.spans;
            for (i, (note, qcos)) in m.notes.into_iter().enumerate() {
                if let Some((chunk, ccos)) = best_chunk(conn, space, note, &qvec)? {
                    let t = fused.entry(chunk).or_default();
                    t.score += 1.0 / (RRF_K + i as f32 + 1.0);
                    t.cosine.get_or_insert(ccos);
                    learned_cos.insert(chunk, qcos);
                }
            }
            ex.learned = learned_cos.len();
            ex.learned_vec_ms = t.elapsed().as_secs_f32() * 1000.0;
        }
    }
    // Learned question words: a new question naming the rare things an
    // answered one named. With the model, confidence stays the chunk's
    // cosine, so shared words never lift an absent topic over the floor;
    // without it, the learned question counts as the note's text: its share
    // of words repeated is the coverage.
    let mut learned_cov: HashMap<i64, f32> = HashMap::new();
    if crate::learned::enabled() {
        let started = std::time::Instant::now();
        let pids: Vec<i64> = scope.ids().collect();
        let words = content_words(query);
        for (i, (note, share)) in crate::learned::word_matches(conn, &pids, &words)?.into_iter().take(LEARNED_WORD_NOTES).enumerate() {
            let chunk = match (run_model, space.as_ref()) {
                (true, Some(space)) => best_chunk(conn, space, note, &qvec)?.map(|(c, cos)| (c, Some(cos))),
                _ => lead_chunk(conn, note)?.map(|c| (c, None)),
            };
            if let Some((chunk, cos)) = chunk {
                let t = fused.entry(chunk).or_default();
                t.score += 1.0 / (RRF_K + i as f32 + 1.0);
                match cos {
                    Some(c) => {
                        t.cosine.get_or_insert(c);
                    }
                    None => {
                        learned_cov.insert(chunk, share);
                    }
                }
            }
        }
        ex.learned_word_ms = started.elapsed().as_secs_f32() * 1000.0;
    }
    if fused.is_empty() {
        return Ok((Vec::new(), ex));
    }
    // 5. Metadata for the fused set, then project weights, section cues,
    //    confidence, then top k.
    let ids: Vec<i64> = fused.keys().copied().collect();
    let mut hits = fetch_hits(conn, &ids)?;
    {
        let mut order: Vec<(f32, &str)> = hits
            .iter()
            .map(|h| (fused.get(&h.chunk_id).map(|t| t.score).unwrap_or(0.0), h.path.as_str()))
            .collect();
        order.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        let mut seen = std::collections::HashSet::with_capacity(order.len().min(100));
        for (_, p) in order {
            if seen.insert(p) {
                ex.candidate_paths.push(p.to_string());
                if ex.candidate_paths.len() >= 100 {
                    break;
                }
            }
        }
    }
    let is_static_space = space.as_ref().is_some_and(|s| embed::static_emb::is_static_space(&s.def));
    let (cos_floor, cos_ceil) = if is_static_space {
        // Static bag-of-subword models span a wider, lower cosine range than
        // EmbeddingGemma 2's compressed [0.60, 0.80] interval.
        (0.15f32, 0.60f32)
    } else {
        (COSINE_FLOOR, COSINE_CEIL)
    };
    let cue = section_cue(query);
    for h in hits.iter_mut() {
        let mut t = fused.remove(&h.chunk_id).unwrap_or_default();
        t.weight = scope.weight(h.project_id);
        if h.superseded_by.is_some() {
            t.weight *= SUPERSEDED_WEIGHT;
        }
        if let Some(c) = cue {
            if h.heading.to_ascii_lowercase().contains(c) {
                t.weight *= SECTION_CUE_WEIGHT;
            }
        }
        t.score *= t.weight;
        // Heading and text together: a title holds the words a body implies.
        let with_heading = ChunkWords::new(&format!("{}\n{}", h.heading, h.text));
        t.coverage = coverage(&terms, &with_heading);
        // The model judges relevance when it ran. Coverage stands in when it
        // did not, and an identifier from the question found verbatim in the
        // chunk is relevant whatever the model thinks.
        let ident_hit = idents.iter().any(|t| h.text.contains(t.as_str()));
        let cos = t.cosine.map(|c| ((c - cos_floor) / (cos_ceil - cos_floor)).clamp(0.0, 1.0)).unwrap_or(0.0);
        // Coverage of one content word proves little ("memorycastle" in
        // passing); of four, a lot. Scale by how many words the question had.
        // Without the model, the words are all there is, and a chunk that
        // has them is what a keyword search means.
        let cov = if run_model { t.coverage * (terms.len().min(4) as f32 / 4.0) } else { t.coverage };
        if run_model {
            t.score *= crate::limits::COSINE_SCORE_BASE + cos;
        }
        // A chunk with none of the question's distinctive words (the rare
        // ones, by document frequency) is a near miss whatever the model
        // says: same area, different feature. Its cosine counts for a
        // fraction, so only a very close match survives.
        // Graded: the cosine counts in full only when every rare word is
        // present; with none it counts for NO_COVERAGE_FACTOR of itself.
        // How much the gate bites grows with how many rare words there were:
        // one absent word is weak evidence of a near miss (it may be the
        // asker's synonym), three absent words are strong.
        let share = if distinctive.is_empty() { 1.0 } else { coverage(&distinctive, &with_heading) };
        let weight = (distinctive.len().min(3) as f32) / 3.0;
        let cos = if run_model { cos * (1.0 - (1.0 - NO_COVERAGE_FACTOR) * (1.0 - share) * weight) } else { cos };
        // When the question has rare words, coverage is coverage of those:
        // "status editor" in passing proves nothing about "blurred backdrop".
        // One rare word present is weak evidence (0.25, under the gate); the
        // model's cosine must carry such a hit on its own.
        let cov = if distinctive.is_empty() { cov } else { coverage(&distinctive, &with_heading) * if run_model { distinctive.len().min(4) as f32 / 4.0 } else { 1.0 } };
        // The model judges relevance when it ran: words can add to its
        // verdict but not overrule it, so coverage is capped at the raw
        // rescaled cosine (a chunk the model put under the floor stays there).
        let raw_cos = t.cosine.map(|c| ((c - cos_floor) / (cos_ceil - cos_floor)).clamp(0.0, 1.0)).unwrap_or(0.0);
        t.identifier = ident_hit;
        if let Some(q) = learned_cos.get(&h.chunk_id) {
            t.learned = *q;
        }
        // What the model, the words and the learned questions say; the
        // identifier proof is added on top, so recall can judge without it.
        t.judged = if run_model { cos.max(cov.min(raw_cos)) } else { cos.max(cov) };
        if t.learned > 0.0 {
            t.judged = t.judged.max(crate::learned::confidence(t.learned));
        }
        if let Some(c) = learned_cov.get(&h.chunk_id) {
            t.judged = t.judged.max(*c);
        }
        // A verbatim name proves nothing the model calls off topic: a
        // question on image-engine cache layout put a connectivity note at
        // 1.00 by a shared name with the model at 0.07.
        let ident_hit = ident_hit && (!run_model || is_static_space || t.judged >= crate::limits::IDENT_MIN_JUDGED);
        t.identifier = ident_hit;
        t.confidence = if ident_hit { 1.0 } else { t.judged };
        h.trace = t;
    }
    // Pure-math late-interaction rerank for static spaces (`MCVEC1`):
    // IDF-weighted noise-hinged ColBERT MaxSim + 1-step Rocchio/RM3 feedback
    // + heading match + exact BM25 fused via Z-scores, with LOSO-CV calibrated
    // joint abstention (`gcos + 0.2 * ms_h25`). Zero extra index bytes or daemon.
    if run_model && is_static_space {
        let mut owned_static;
        let st_opt = match &mut model {
            ModelSource::Warm(e) => e.as_static(),
            _ => {
                owned_static = embed::static_emb::StaticEmbedder::open_default();
                owned_static.as_mut()
            }
        };
        if let Some(st) = st_opt {
            if let Some(space_ref) = space.as_ref() {
                // Tighten stage-1 candidate pool to top-80 by raw RRF score before
                // running MaxSim + bilinear bigrams (sub-20ms p50, ~47MB RSS).
                // Optional note-diversified truncation (`MEMORYCASTLE_NOTE_DIVERSIFY_NOTES=<D>`):
                // preserves `trace.identifier` hits, takes 1 best chunk per distinct note
                // up to `D`, then fills remaining slots up to `80` by fused RRF score.
                const MAX_RERANK_CANDIDATES: usize = 80;
                if hits.len() > MAX_RERANK_CANDIDATES {
                    hits.sort_by(|a, b| b.trace.score.total_cmp(&a.trace.score).then_with(|| a.chunk_id.cmp(&b.chunk_id)));
                    let div_notes: usize = std::env::var("MEMORYCASTLE_NOTE_DIVERSIFY_NOTES")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    if div_notes > 0 {
                        let mut picked = vec![false; hits.len()];
                        let mut selected: Vec<usize> = Vec::with_capacity(MAX_RERANK_CANDIDATES);
                        let mut seen_notes: std::collections::HashSet<i64> = std::collections::HashSet::with_capacity(div_notes);
                        // 1. Preserve exact identifier hits first.
                        for (i, h) in hits.iter().enumerate() {
                            if h.trace.identifier && selected.len() < MAX_RERANK_CANDIDATES {
                                picked[i] = true;
                                seen_notes.insert(h.note_id);
                                selected.push(i);
                            }
                        }
                        // 2. Best chunk from each of the top `div_notes` distinct notes.
                        for (i, h) in hits.iter().enumerate() {
                            if selected.len() >= MAX_RERANK_CANDIDATES || seen_notes.len() >= div_notes {
                                break;
                            }
                            if !picked[i] && seen_notes.insert(h.note_id) {
                                picked[i] = true;
                                selected.push(i);
                            }
                        }
                        // 3. Fill remaining slots by fused RRF relevance.
                        for i in 0..hits.len() {
                            if selected.len() >= MAX_RERANK_CANDIDATES {
                                break;
                            }
                            if !picked[i] {
                                picked[i] = true;
                                selected.push(i);
                            }
                        }
                        selected.sort_unstable();
                        let mut out = Vec::with_capacity(selected.len());
                        let mut old = std::mem::take(&mut hits);
                        for (i, h) in old.drain(..).enumerate() {
                            if picked[i] {
                                out.push(h);
                            }
                        }
                        hits = out;
                    } else {
                        hits.truncate(MAX_RERANK_CANDIDATES);
                    }
                }
                // P4 pre-MaxSim verified `implemented_by` file-neighbor recovery (default K=12;
                // set `MEMORYCASTLE_PRE_GRAPH_EXPAND=0` to disable). Validated: +0.0069 Oct MRR
                // (+0.007 blind, +0.009 mc, +0.011 rushtex, +0.001 dev), 0 extra absent errors.
                let pre_exp: usize = std::env::var("MEMORYCASTLE_PRE_GRAPH_EXPAND")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(12);
                if pre_exp > 0 {
                    let _ = crate::journal_graph::expand_verified_file_neighbors(conn, &mut hits, pre_exp);
                }
                static_rerank_hits(conn, scope, space_ref, st, query, cue, &qvec, &bm25_raw, &mut hits)?;
            }
        }
    }
    // Graph rerank: what the note declares it is about, against what the
    // question names. Links for the whole fused set, one indexed query.
    let (q_files, q_symbols) = crate::graph::query_entities(query);
    let mut note_ids: Vec<i64> = hits.iter().map(|h| h.note_id).collect();
    note_ids.sort_unstable();
    note_ids.dedup();
    let links = crate::graph::links_of(conn, &note_ids)?;
    if !q_files.is_empty() || !q_symbols.is_empty() {
        // Bridge: files that define the question's symbols, from the code index.
        let mut def_files: Vec<String> = Vec::new();
        for pid in scope.ids() {
            for sym in &q_symbols {
                for d in crate::code::defs_named(conn, pid, sym).unwrap_or_default() {
                    def_files.push(d.path);
                }
            }
        }
        for h in hits.iter_mut() {
            let Some(l) = links.get(&h.note_id) else { continue };
            let direct = l.iter().any(|(k, t)| match k {
                crate::graph::Kind::File => q_files.iter().any(|f| crate::graph::same_file(t, f)),
                crate::graph::Kind::Symbol => q_symbols.iter().any(|s| crate::graph::same_symbol(s, t)),
                crate::graph::Kind::Note => false,
            });
            let bridge = !direct
                && l.iter().any(|(k, t)| *k == crate::graph::Kind::File && def_files.iter().any(|f| crate::graph::same_file(t, f)));
            h.trace.graph = if direct { GRAPH_DIRECT_WEIGHT } else if bridge { GRAPH_BRIDGE_WEIGHT } else { 1.0 };
            if is_static_space && run_model {
                // Translation-invariant σ nudge instead of multiplying `(z - z_min)`
                // (which scales artificially with the worst outlier in the pool).
                h.trace.score += if direct { 0.35 } else if bridge { 0.15 } else { 0.0 };
            } else {
                h.trace.score *= h.trace.graph;
            }
        }
    }
    // Working set: notes about the files this session edited or read rank
    // higher. A smaller factor than the graph's, and only the score moves, so
    // it orders hits inside a confidence quarter and never lifts one over
    // the floor.
    if !opts.working.is_empty() {
        let factors = working_factors(conn, scope, &opts.working)?;
        for h in hits.iter_mut() {
            if let Some(f) = factors.get(&h.note_id) {
                h.trace.working = 1.0 + (WORKING_WEIGHT - 1.0) * f;
                if is_static_space && run_model {
                    h.trace.score += 0.20 * f;
                } else {
                    h.trace.score *= h.trace.working;
                }
            }
        }
    }
    // The reader: what the notes' own text says, by counting. The note that
    // holds the question's rare words together rises in its quarter.
    // On static spaces, `static_rerank_hits` already fuses exact BM25,
    // MaxSim, and heading overlap via Z-scores; skip multiplying/cutting by
    // `reader` so exact-word counts aren't double-counted and paraphrases
    // aren't dropped.
    let reader_on = crate::reader::enabled() && !(run_model && is_static_space);
    // The calibrated policy decides what is shown when the model ran
    // (`policy.rs`); otherwise the reader's cut does.
    // The calibrated policy weights were fitted on EmbeddingGemma 2's cosine
    // distribution; skip them on static spaces so note diversity & recall stay intact.
    let policy_on = run_model && !is_static_space && crate::policy::enabled();
    let mut reader_terms = 0;
    if reader_on {
        let rterms = crate::reader::terms(conn, scope, query)?;
        // The question's own words: one identifier split into its parts is
        // still one word asked, and reads all or nothing.
        reader_terms = content_words(query).len().min(rterms.len());
        if !rterms.is_empty() {
            crate::reader::read_hits(&rterms, &mut hits);
            let base = crate::reader::knob("SCORE_BASE", crate::limits::READER_SCORE_BASE);
            for h in hits.iter_mut() {
                h.trace.score *= base + h.trace.reader;
            }
        }
    }
    for h in hits.iter_mut() {
        if h.trace.graph == 0.0 {
            h.trace.graph = 1.0;
        }
        if h.trace.working == 0.0 {
            h.trace.working = 1.0;
        }
    }
    // Order by the number that is printed, in quarters: a 0.44 never sits
    // above a 0.80. Within a quarter the fused score decides, so section cues
    // and graph links still order near-equal hits; then newer first.
    // Without the model, confidence is word overlap, too coarse to order by;
    // the fused score (with section cue and graph) orders alone.
    // A cosine at the ceiling (1.00) is in the top quarter, not above it;
    // only a verbatim identifier hit sits over the quarters.
    let bucket = |t: &Trace| {
        if !run_model {
            0
        } else if is_static_space {
            // Static spaces order smoothly by Z-fused MaxSim + BM25 + RM3 + heading
            // (times graph/section/superseded weights) without coarse 0.25 cliffs
            // or raw identifier overrides burying the best note (`B-17`, `ML-KEM-1024`).
            1
        } else if t.identifier {
            4
        } else {
            ((t.confidence * 4.0).floor() as i32).min(3)
        }
    };
    hits.sort_by(|a, b| {
        bucket(&b.trace)
            .cmp(&bucket(&a.trace))
            .then(b.trace.score.total_cmp(&a.trace.score))
            .then(b.saved_at.cmp(&a.saved_at))
            .then(a.chunk_id.cmp(&b.chunk_id))
    });
    ex.best_confidence = hits.iter().map(|h| h.trace.confidence).fold(0.0, f32::max);
    // Every scored chunk per note, before the floor, for `parts`.
    let mut by_note: HashMap<i64, Vec<Part>> = HashMap::new();
    for h in &hits {
        let section = h.heading.rsplit(" > ").next().unwrap_or("").to_string();
        by_note.entry(h.note_id).or_default().push(Part { line: h.line, end: h.end_line(), confidence: h.trace.confidence, section });
    }
    // The policy: candidates are the notes among the first chunks (duplicates
    // collapsed, no floor), each read from its best chunk, as in the replay
    // that fitted it; p decides what is shown and in which order.
    let mut note_p: HashMap<i64, f32> = HashMap::new();
    if policy_on {
        let post = crate::policy::load(conn, scope.ids().next().unwrap_or(0))?;
        let mut seen_keys = std::collections::HashSet::new();
        let mut cands: Vec<crate::policy::Cand> = Vec::new();
        for h in hits.iter().filter(|h| seen_keys.insert(dedupe_key(&h.text))).take(crate::limits::POLICY_CANDIDATE_CHUNKS) {
            if cands.iter().any(|c| c.note_id == h.note_id) {
                continue;
            }
            let mut parts = by_note.get(&h.note_id).cloned().unwrap_or_default();
            parts.sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then(a.line.cmp(&b.line)));
            let mut lines = std::collections::HashSet::new();
            parts.retain(|p| lines.insert(p.line));
            parts.truncate(crate::limits::SEARCH_CHUNKS_PER_NOTE);
            let files = links.get(&h.note_id).map(|l| l.iter().filter(|(k, _)| *k == crate::graph::Kind::File).count()).unwrap_or(0);
            cands.push(crate::policy::Cand {
                note_id: h.note_id,
                conf: h.trace.confidence,
                cosine: h.trace.cosine,
                coverage: h.trace.coverage,
                reader: h.trace.reader,
                graph: h.trace.graph > 1.0,
                bm25_rank: h.trace.bm25_rank,
                vec_rank: h.trace.vec_rank,
                decision: h.heading.to_ascii_lowercase().ends_with("decision"),
                decision_part: parts.iter().filter(|p| p.section.to_ascii_lowercase().starts_with("decision")).map(|p| p.confidence).fold(0.0, f32::max),
                parts: parts.len(),
                superseded: h.superseded_by.is_some(),
                files,
                rank: cands.len() + 1,
            });
        }
        for (c, x) in cands.iter().zip(crate::policy::features(&cands)) {
            note_p.insert(c.note_id, post.prob(&x));
            ex.policy.push((c.note_id, x));
        }
        for h in hits.iter_mut() {
            h.trace.policy = note_p.get(&h.note_id).copied().unwrap_or(0.0);
        }
    }
    let before = hits.len();
    ex.floor = if run_model { crate::limits::MIN_CONFIDENCE_MODEL } else { MIN_CONFIDENCE };
    // `MEMORYCASTLE_NO_FLOOR=1` keeps every hit: for measuring a judge over
    // the candidates the floor drops (`examples/eval_judge.py`).
    if std::env::var_os("MEMORYCASTLE_NO_FLOOR").is_none() {
        if is_static_space && run_model {
            // LOSO-CV calibrated top-2 gate: pass if either of the Z-ranker's
            // top two chunks clears the floor, avoiding silent drops when #1 is
            // a short noisy chunk and #2 is a high-confidence answer.
            if !hits.iter().take(2).any(|h| h.trace.confidence >= ex.floor) {
                hits.clear();
            } else {
                hits.retain(|h| h.trace.confidence >= ex.floor);
            }
        } else {
            hits.retain(|h| h.trace.confidence >= ex.floor);
        }
    }
    // Relative cut: a note reading far under the best note this question
    // found is noise beside it. Not a hit the model puts in the top quarter
    // (a paraphrase reads poorly and is still the answer), a verbatim name
    // or a note the question names, nor a superseded note (it stays
    // searchable, weighted down and labelled with what replaced it); and
    // only when the best note reads at all, so a question no note words
    // like is left to the floor.
    // Only when the model ran: without it nothing guards a paraphrase, and
    // the cut lost 5 answers from the top ten over four gold sets.
    if reader_on && run_model && !policy_on && reader_terms >= 2 {
        let best = hits.iter().map(|h| h.trace.reader).fold(0.0, f32::max);
        let cut = crate::reader::knob("CUT", crate::limits::READER_CUT) * best;
        let keep_conf = crate::reader::knob("KEEP_CONF", crate::limits::READER_KEEP_CONF);
        // The model's word for a paraphrase: close to the best hit's
        // confidence, the hit stays whatever the counting says.
        let best_conf = hits.iter().map(|h| h.trace.confidence).fold(0.0, f32::max);
        let gap = crate::reader::knob("KEEP_GAP", crate::limits::READER_KEEP_GAP);
        if best >= crate::reader::knob("MIN_BEST", crate::limits::READER_MIN_BEST) {
            hits.retain(|h| {
                h.trace.reader >= cut || h.trace.identifier || h.superseded_by.is_some() || h.trace.graph >= GRAPH_DIRECT_WEIGHT || h.trace.confidence >= keep_conf || h.trace.confidence >= best_conf - gap
            });
        }
    }
    ex.dropped = before - hits.len();
    // Shown when p reaches the bar, ordered by p (a note's chunks keep their
    // order). What the floor kept under the bar waits for exploration.
    if policy_on {
        let tau = crate::policy::tau();
        // A note a learned question brought in stays: that question is an
        // earlier reward, and the prior was fitted with the channel off.
        let learned_notes: std::collections::HashSet<i64> = hits.iter().filter(|h| h.trace.learned > 0.0).map(|h| h.note_id).collect();
        let (keep, under): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| h.trace.policy >= tau || learned_notes.contains(&h.note_id));
        hits = keep;
        ex.under_bar = under;
        hits.sort_by(|a, b| {
            let pa = if learned_notes.contains(&a.note_id) { a.trace.policy.max(a.trace.confidence) } else { a.trace.policy };
            let pb = if learned_notes.contains(&b.note_id) { b.trace.policy.max(b.trace.confidence) } else { b.trace.policy };
            pb.total_cmp(&pa)
        });
        // Each note's best chunk first, in p order, then the other chunks:
        // `k` counts chunks, and a note's three chunks side by side pushed
        // other notes out of it (its parts list those lines anyway).
        let mut firsts = std::collections::HashSet::new();
        let (first, rest): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| firsts.insert(h.note_id));
        hits = first;
        hits.extend(rest);
        ex.under_bar.sort_by(|a, b| b.trace.policy.total_cmp(&a.trace.policy));
    } else if is_static_space {
        // Ensure static-space note-level diversity before `hits.truncate(opts.k)`.
        let mut firsts = std::collections::HashSet::new();
        let (first, rest): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| firsts.insert(h.note_id));
        hits = first;
        hits.extend(rest);
    }
    // Optional tiny local cross-encoder reranker over top-15 candidates only.
    // Disabled by default (`MEMORYCASTLE_RERANKER=1` opts in); never alters
    // confidence or abstention gates.
    if crate::rerank::enabled() && hits.len() > 1 {
        let mut ce = crate::rerank::MicroInteractionReranker;
        let _ = crate::rerank::rerank_top_k(query, &mut hits, &mut ce, crate::rerank::RERANK_TOP_K)?;
    }
    // The same fact in a tracker entry and a dated note: keep one, the dated
    // one when both are present (it carries the context the tracker lacks).
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut keep: Vec<Hit> = Vec::with_capacity(hits.len());
    for h in hits {
        let key = dedupe_key(&h.text);
        match seen.get(&key) {
            None => {
                seen.insert(key, keep.len());
                keep.push(h);
            }
            Some(&i) if !is_dated(&keep[i].path) && is_dated(&h.path) => keep[i] = h,
            Some(_) => {}
        }
    }
    hits = keep;
    // Stage 3: directed explicit-reference rerank (`MEMORYCASTLE_GRAPH_RANK=off|shadow|apply`).
    // P1 fast path: single indexed SQL query for the top-5 seeds' outgoing `kind = 1`
    // references only (zero full-graph build per query, zero stale-cache hazard).
    // Genuine shadow mode runs the logic without mutating `hits` and logs diffs.
    if is_static_space && run_model {
        let gmode = crate::journal_graph::GraphRankMode::from_env();
        if gmode != crate::journal_graph::GraphRankMode::Off && hits.len() > 1 {
            let apply = gmode == crate::journal_graph::GraphRankMode::Apply;
            if let Ok(diff) = crate::journal_graph::rerank_directed_refs(
                conn,
                &mut hits,
                crate::journal_graph::DEFAULT_BETA,
                apply,
            ) {
                if gmode == crate::journal_graph::GraphRankMode::Shadow && diff.moved_count > 0 {
                    eprintln!(
                        "[graph_rank:shadow] boosted={} moved={} top1_changed={} changes={:?}",
                        diff.boosted_count, diff.moved_count, diff.top1_changed, diff.changes
                    );
                }
            }
        }
        // Experimental code call-edge reranker (`MEMORYCASTLE_CALL_EDGE_RANK=off|shadow|apply`).
        let cmode = crate::journal_graph::CallEdgeRankMode::from_env();
        if cmode != crate::journal_graph::CallEdgeRankMode::Off && hits.len() > 1 {
            let apply = cmode == crate::journal_graph::CallEdgeRankMode::Apply;
            if let Ok(diff) = crate::journal_graph::rerank_code_calls(
                conn,
                &mut hits,
                crate::journal_graph::DEFAULT_BETA,
                apply,
            ) {
                if cmode == crate::journal_graph::CallEdgeRankMode::Shadow && diff.moved_count > 0 {
                    eprintln!(
                        "[call_edge_rank:shadow] boosted={} moved={} top1_changed={} changes={:?}",
                        diff.boosted_count, diff.moved_count, diff.top1_changed, diff.changes
                    );
                }
            }
        }
        // Stage 5: explicit property–value–unit evidence verifier
        // (`MEMORYCASTLE_EVIDENCE=off|shadow|soft|apply`, default `off`).
        // - `soft`: hard-drops `Contradicted`, applies bounded penalty (`-0.75`) to `Unresolved`.
        // - `apply`: hard-drops both `Contradicted` and `Unresolved`.
        // - `shadow`: logs diffs without mutating `hits`.
        let emode = crate::evidence::EvidenceMode::from_env();
        if emode != crate::evidence::EvidenceMode::Off
            && !hits.is_empty()
            && crate::evidence::classify_value_request(query).is_some()
        {
            match emode {
                crate::evidence::EvidenceMode::Shadow => {
                    let would_drop = hits
                        .iter()
                        .filter(|h| {
                            !h.trace.identifier
                                && matches!(
                                    crate::evidence::verify_candidate(query, &h.heading, &h.text),
                                    crate::evidence::Verdict::Contradicted | crate::evidence::Verdict::Unresolved
                                )
                        })
                        .count();
                    if would_drop > 0 {
                        eprintln!(
                            "[evidence:shadow] query={:?} would_suppress={}/{}",
                            query, would_drop, hits.len()
                        );
                    }
                }
                crate::evidence::EvidenceMode::Soft => {
                    let mut penalized = false;
                    hits.retain_mut(|h| {
                        if h.trace.identifier {
                            return true;
                        }
                        match crate::evidence::verify_candidate(query, &h.heading, &h.text) {
                            crate::evidence::Verdict::Contradicted => false,
                            crate::evidence::Verdict::Unresolved => {
                                h.trace.score -= 0.75;
                                penalized = true;
                                true
                            }
                            _ => true,
                        }
                    });
                    if penalized {
                        hits.sort_by(|a, b| b.trace.score.total_cmp(&a.trace.score));
                    }
                }
                crate::evidence::EvidenceMode::Apply => {
                    hits.retain(|h| {
                        h.trace.identifier
                            || matches!(
                                crate::evidence::verify_candidate(query, &h.heading, &h.text),
                                crate::evidence::Verdict::Unclassified | crate::evidence::Verdict::Supported
                            )
                    });
                }
                crate::evidence::EvidenceMode::Off => {}
            }
        }
    }
    hits.truncate(opts.k);
    for h in &mut hits {
        if let Some(mut parts) = by_note.get(&h.note_id).cloned() {
            parts.sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then(a.line.cmp(&b.line)));
            // One entry per line: a chunk and its re-scored copy share it,
            // and after the sort they need not be adjacent.
            let mut seen_lines = std::collections::HashSet::new();
            parts.retain(|p| seen_lines.insert(p.line));
            parts.truncate(crate::limits::SEARCH_CHUNKS_PER_NOTE);
            h.parts = parts;
        }
    }
    // Decorate with file links (already fetched for the fused set).
    for h in &mut hits {
        if let Some(l) = links.get(&h.note_id) {
            h.files = l.iter().filter(|(k, _)| *k == crate::graph::Kind::File).map(|(_, t)| t.clone()).collect();
        }
    }
    Ok((hits, ex))
}

/// Merges the hits of the question and its other wordings (`--also`), one
/// hit per note: the best-confidence hit stands for the note, the order is
/// confidence quarter (as in `search`), then reciprocal rank summed over the
/// wordings, so a note several wordings find rises and one wording's near
/// miss cannot outrank the printed number.
pub fn merge_queries(lists: Vec<Vec<Hit>>, k: usize) -> Vec<Hit> {
    merge_queries_with(lists, k, false)
}

/// Like `merge_queries`, optionally disabling coarse `0.25` confidence quarters
/// (`smooth = true`) for static embedding spaces while preserving verified
/// identifier matches (`judged >= floor`) regardless of wording order.
pub fn merge_queries_with(lists: Vec<Vec<Hit>>, k: usize, smooth: bool) -> Vec<Hit> {
    let mut notes: HashMap<i64, (Hit, f32)> = HashMap::new();
    for (qi, hits) in lists.into_iter().enumerate() {
        let mut rank = 0usize;
        let mut seen = std::collections::HashSet::new();
        for mut h in hits {
            if seen.contains(&h.note_id) {
                continue;
            }
            h.trace.via = qi as u8;
            // Preserve strong operation-specific identifier evidence from any
            // wording (`--also` included) when the scorer also agrees it meets
            // the floor; otherwise downgrade to a normal hit instead of dropping.
            if qi > 0 && h.trace.identifier {
                let floor = if h.trace.cosine.is_some() { crate::limits::MIN_CONFIDENCE_MODEL } else { MIN_CONFIDENCE };
                if h.trace.judged < floor {
                    h.trace.identifier = false;
                }
            }
            seen.insert(h.note_id);
            rank += 1;
            let rrf = 1.0 / (RRF_K + rank as f32);
            match notes.get_mut(&h.note_id) {
                Some((best, sum)) => {
                    *sum += rrf;
                    let better_id = h.trace.identifier && !best.trace.identifier;
                    let same_id = h.trace.identifier == best.trace.identifier;
                    if better_id
                        || (same_id
                            && (if smooth {
                                h.trace.score > best.trace.score
                            } else {
                                h.trace.confidence > best.trace.confidence
                            }))
                    {
                        *best = h;
                    }
                }
                None => {
                    notes.insert(h.note_id, (h, rrf));
                }
            }
        }
    }
    let bucket = |h: &Hit| {
        if h.trace.cosine.is_none() {
            0
        } else if h.trace.identifier {
            4
        } else if smooth {
            1
        } else {
            ((h.trace.confidence * 4.0).floor() as i32).min(3)
        }
    };
    let mut out: Vec<(Hit, f32)> = notes.into_values().collect();
    // When the policy scored the notes, its p orders them, as in one wording.
    let p = |h: &Hit| if h.trace.learned > 0.0 { h.trace.policy.max(h.trace.confidence) } else { h.trace.policy };
    if out.iter().all(|(h, _)| h.trace.policy > 0.0 || h.trace.learned > 0.0) && out.iter().any(|(h, _)| h.trace.policy > 0.0) {
        out.sort_by(|a, b| p(&b.0).total_cmp(&p(&a.0)).then(b.1.total_cmp(&a.1)).then(a.0.chunk_id.cmp(&b.0.chunk_id)));
    } else if smooth {
        out.sort_by(|a, b| {
            bucket(&b.0)
                .cmp(&bucket(&a.0))
                .then(b.0.trace.score.total_cmp(&a.0.trace.score))
                .then(b.1.total_cmp(&a.1))
                .then(a.0.chunk_id.cmp(&b.0.chunk_id))
        });
    } else {
        out.sort_by(|a, b| {
            bucket(&b.0)
                .cmp(&bucket(&a.0))
                .then(b.1.total_cmp(&a.1))
                .then(b.0.trace.score.total_cmp(&a.0.trace.score))
                .then(a.0.chunk_id.cmp(&b.0.chunk_id))
        });
    }
    out.truncate(k);
    out.into_iter().map(|(h, _)| h).collect()
}

/// Top chunk ids by BM25, filtered by project inside the FTS query.
fn bm25_channel(conn: &Connection, scope: &Scope, fts_query: &str) -> Result<Vec<(i64, f32)>> {
    let sql = format!(
        "SELECT rowid, -bm25(chunks_fts) FROM chunks_fts WHERE chunks_fts MATCH ?1 AND project_id IN {} ORDER BY rank LIMIT {CHANNEL_TOP}",
        scope.placeholders(2)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let binds = std::iter::once(rusqlite::types::Value::Text(fts_query.to_string())).chain(scope.bind());
    let rows = stmt.query_map(params_from_iter(binds), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)? as f32)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn zscore_inplace(vals: &mut [f32]) {
    if vals.is_empty() {
        return;
    }
    let n = vals.len() as f64;
    let mean = vals.iter().map(|&v| v as f64).sum::<f64>() / n;
    let var = vals.iter().map(|&v| { let d = v as f64 - mean; d * d }).sum::<f64>() / n;
    let std = var.sqrt();
    if std < 1e-9 {
        vals.fill(0.0);
        return;
    }
    for v in vals.iter_mut() {
        *v = ((*v as f64 - mean) / std) as f32;
    }
}

/// Late-interaction pure-math reranking for `MCVEC1` static embedding spaces:
/// 1. Batch-loads exact `f16` chunk vectors for the fused candidates (filling
///    exact cosine for BM25-only hits as well as computing 1-step Rocchio/RM3).
/// 2. Computes IDF-weighted noise-hinged ColBERT `MaxSim` (`hinge = 0.25`) over
///    unit-normalized token/subword vectors with exact/stem floor `1.0`.
/// 3. Computes IDF-weighted exact/stem heading overlap.
/// 4. Fuses `Z(MaxSim_h25) + Z(BM25) + 0.5*Z(RM3) + 0.3*Z(heading)`, shifted
///    strictly positive so existing metadata weights (`graph`, `section_cue`,
///    `superseded`, `working`) remain monotonic.
/// 5. Sets calibrated `judged = clamp(gcos + 0.2 * ms_h25, 0, 1)` (LOSO-CV
///    threshold `0.364`, aligning directly with `MIN_CONFIDENCE_MODEL = 0.36`).
/// Cache-friendly 4-wide unrolled dot product (breaks FMA dependency chain so
/// LLVM emits parallel NEON/AVX2 `fmla` instructions).
#[inline]
fn dot_f32_4(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let chunks = n / 4;
    let (mut s0, mut s1, mut s2, mut s3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut i = 0;
    for _ in 0..chunks {
        s0 += a[i] * b[i];
        s1 += a[i + 1] * b[i + 1];
        s2 += a[i + 2] * b[i + 2];
        s3 += a[i + 3] * b[i + 3];
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

fn static_rerank_hits(
    conn: &Connection,
    scope: &Scope,
    space: &Space,
    st: &mut embed::static_emb::StaticEmbedder,
    query: &str,
    cue: Option<&str>,
    qvec: &[f32],
    bm25_raw: &HashMap<i64, f32>,
    hits: &mut [Hit],
) -> Result<()> {
    if hits.is_empty() || qvec.len() != space.def.dims {
        return Ok(());
    }
    let dims = space.def.dims;

    // 1. Batch-load f16 vectors for every fused candidate chunk (fills missing
    //    exact cosine on BM25-only hits and powers 1-step Rocchio/RM3).
    let mut vec_map: HashMap<i64, Vec<f32>> = HashMap::with_capacity(hits.len());
    let mut chunk_ids: Vec<i64> = hits.iter().map(|h| h.chunk_id).collect();
    chunk_ids.sort_unstable();
    chunk_ids.dedup();
    let mut fbuf: Vec<f32> = Vec::with_capacity(dims);
    for batch in chunk_ids.chunks(500) {
        let ph = (0..batch.len()).map(|i| format!("?{}", i + 2)).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT chunk_id, vec FROM vectors WHERE space_id = ?1 AND chunk_id IN ({ph})");
        let mut stmt = conn.prepare(&sql)?;
        let binds = std::iter::once(rusqlite::types::Value::Integer(space.id))
            .chain(batch.iter().map(|&id| rusqlite::types::Value::Integer(id)));
        let rows = stmt.query_map(params_from_iter(binds), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (cid, blob) = row?;
            if blob.len() == dims * 2 {
                fbuf.clear();
                embed::decode_f16(&blob, &mut fbuf);
                vec_map.insert(cid, fbuf.clone());
            }
        }
    }

    // Build 1-step Rocchio/RM3 feedback centroid from top-5 RRF-fused hits.
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by(|&a, &b| hits[b].trace.score.total_cmp(&hits[a].trace.score));
    let mut fb = vec![0.0f32; dims];
    let mut fb_any = false;
    for &idx in order.iter().take(5) {
        let w = hits[idx].trace.score.max(0.0);
        if let Some(dv) = vec_map.get(&hits[idx].chunk_id) {
            for (f, &d) in fb.iter_mut().zip(dv.iter()) {
                *f += d * w;
            }
            fb_any = true;
        }
    }
    let q_rm3: Vec<f32> = if fb_any {
        let fbn = fb.iter().map(|x| x * x).sum::<f32>().sqrt();
        if fbn > 1e-12 {
            let mut q = vec![0.0f32; dims];
            for ((out, &qv), &fv) in q.iter_mut().zip(qvec.iter()).zip(fb.iter()) {
                *out = qv * 0.65 + (fv / fbn) * 0.35;
            }
            let qn = q.iter().map(|x| x * x).sum::<f32>().sqrt();
            if qn > 1e-12 {
                let inv = 1.0 / qn;
                q.iter_mut().for_each(|x| *x *= inv);
            }
            q
        } else {
            qvec.to_vec()
        }
    } else {
        qvec.to_vec()
    };

    // 2. Query content tokens + real corpus IDF via chunks_fts.
    let mut q_raw: Vec<String> = Vec::new();
    embed::static_emb::tokenize_code(query, &mut q_raw);
    let mut q_ct: Vec<String> = Vec::new();
    for t in &q_raw {
        if !is_static_stopword(t) && !q_ct.contains(t) {
            q_ct.push(t.clone());
        }
    }
    if q_ct.is_empty() {
        for t in &q_raw {
            if !q_ct.contains(t) {
                q_ct.push(t.clone());
            }
        }
    }
    let n_docs: f32 = conn
        .query_row(
            &format!("SELECT count(*) FROM chunks WHERE project_id IN {}", scope.placeholders(1)),
            params_from_iter(scope.ids()),
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(1)
        .max(1) as f32;
    let df_sql = format!(
        "SELECT count(*) FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid WHERE chunks_fts MATCH ?1 AND c.project_id IN {}",
        scope.placeholders(2)
    );
    let mut df_stmt = conn.prepare_cached(&df_sql)?;
    // Corpus-level OOV named-entity check: when a query names a strong proper
    // noun or tech acronym (`CallKit`, `PostgreSQL`, `CUDA`, `MongoDB`) that
    // appears in zero project chunks, cap confidence under `MIN_CONFIDENCE_MODEL`.
    let oov_entity = if n_docs >= 10.0 {
        query_strong_entities(query).into_iter().any(|ent| {
            let qf = format!("\"{}\"", ent.replace('"', ""));
            let df: i64 = df_stmt
                .query_row(
                    params_from_iter(std::iter::once(rusqlite::types::Value::Text(qf)).chain(scope.bind())),
                    |r| r.get(0),
                )
                .unwrap_or(0);
            df == 0
        })
    } else {
        false
    };
    // Flat contiguous unit-vector slab (`dims` floats per unique token) +
    // cross-candidate similarity caches so every (token, query-term/bigram)
    // dot product is computed ONCE per unique token across the whole pool,
    // eliminating ~20,000 heap allocations per search.
    const NO_VEC: u32 = u32::MAX;
    const MAX_SLAB_TOKENS: usize = 2048;
    let mut tok_id_map: HashMap<String, u32> = HashMap::with_capacity(512);
    let mut vec_slab: Vec<f32> = Vec::with_capacity(512 * dims);
    let mut tmp_v: Vec<f32> = Vec::with_capacity(dims);
    let intern_vec = |tok: &str,
                      st: &mut embed::static_emb::StaticEmbedder,
                      map: &mut HashMap<String, u32>,
                      slab: &mut Vec<f32>,
                      tmp: &mut Vec<f32>|
     -> u32 {
        if let Some(&id) = map.get(tok) {
            return id;
        }
        if slab.len() / dims >= MAX_SLAB_TOKENS {
            return NO_VEC;
        }
        let id = if st.token_unit_vec(tok, tmp) {
            let next = (slab.len() / dims) as u32;
            slab.extend_from_slice(tmp);
            next
        } else {
            NO_VEC
        };
        map.insert(tok.to_string(), id);
        id
    };

    let mut q_info: Vec<(String, String, u32, f32)> = Vec::with_capacity(q_ct.len());
    let mut w_sum = 0.0f32;
    for t in &q_ct {
        let qf = format!("\"{}\"", t.replace('"', ""));
        let df: f32 = df_stmt
            .query_row(
                params_from_iter(std::iter::once(rusqlite::types::Value::Text(qf)).chain(scope.bind())),
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as f32;
        let idf = ((n_docs + 1.0) / (df + 0.5)).ln().max(0.0);
        let vid = intern_vec(t, st, &mut tok_id_map, &mut vec_slab, &mut tmp_v);
        w_sum += idf;
        q_info.push((t.clone(), stem(t).to_string(), vid, idf));
    }
    if w_sum <= 1e-9 {
        w_sum = 1.0;
    }

    // 3. Project mean vector for All-but-the-Top centering (`gcos_c`).
    //    Removes shared repo boilerplate (e.g. "journal", "measured", repo name).
    //    Cached in-process keyed by `(space_id, sorted_pids, vec_count)`.
    let proj_mu: Option<Vec<f32>> = project_mean_vec(conn, scope, space.id, dims)?;
    let qvec_c: Vec<f32> = if let Some(mu) = proj_mu.as_ref() {
        let mut q = vec![0.0f32; dims];
        for ((out, &qv), &mv) in q.iter_mut().zip(qvec.iter()).zip(mu.iter()) {
            *out = qv - mv;
        }
        let qn = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        if qn.is_finite() && qn > 1e-12 {
            let inv = 1.0 / qn;
            q.iter_mut().for_each(|x| *x *= inv);
            q
        } else {
            qvec.to_vec()
        }
    } else {
        qvec.to_vec()
    };

    // 4. Per-candidate features.
    //    Flat hinge 0.38 sits on a broad plateau (0.38-0.45) that suppresses
    //    low-cosine background noise without hurting recall.
    const MAXSIM_HINGE: f32 = 0.38;
    const MAXSIM_INV_SPAN: f32 = 1.0 / (1.0 - MAXSIM_HINGE);
    const BIGRAM_HINGE: f32 = 0.30;
    const BIGRAM_INV_SPAN: f32 = 1.0 / (1.0 - BIGRAM_HINGE);
    const MAX_DOC_UNIQUE_TOKENS: usize = 128;

    // Precompute normalized adjacent query content-token bigram vectors in a flat slab.
    let mut q_bg_slab: Vec<f32> = Vec::new();
    let mut n_q_bigrams: usize = 0;
    {
        let phrase_tbl = crate::embed::phrase::global().filter(|t| t.dims() == dims);
        let phrase_beta: f32 = std::env::var("MEMORYCASTLE_PHRASE_BETA")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.70);
        let mut p_vec: Vec<f32> = Vec::new();
        let q_seq: Vec<&String> = q_raw.iter().filter(|t| !is_static_stopword(t)).collect();
        q_bg_slab.reserve(q_seq.len().saturating_sub(1) * dims);
        for w in q_seq.windows(2) {
            let ia = intern_vec(w[0], st, &mut tok_id_map, &mut vec_slab, &mut tmp_v);
            let ib = intern_vec(w[1], st, &mut tok_id_map, &mut vec_slab, &mut tmp_v);
            let has_phrase = phrase_tbl.is_some_and(|t| t.lookup_pair(w[0], w[1], &mut p_vec));
            if ia != NO_VEC && ib != NO_VEC {
                let a = &vec_slab[ia as usize * dims..(ia as usize + 1) * dims];
                let b = &vec_slab[ib as usize * dims..(ib as usize + 1) * dims];
                let start = q_bg_slab.len();
                let mut nm2 = 0.0f32;
                if has_phrase {
                    for i in 0..dims {
                        let s = phrase_beta * p_vec[i] + (1.0 - phrase_beta) * (a[i] + b[i]) * 0.5;
                        nm2 += s * s;
                        q_bg_slab.push(s);
                    }
                } else {
                    for (&x, &y) in a.iter().zip(b.iter()) {
                        let s = x + y;
                        nm2 += s * s;
                        q_bg_slab.push(s);
                    }
                }
                let nm = nm2.sqrt();
                if nm.is_finite() && nm > 1e-12 {
                    let inv = 1.0 / nm;
                    for v in &mut q_bg_slab[start..] {
                        *v *= inv;
                    }
                    n_q_bigrams += 1;
                } else {
                    q_bg_slab.truncate(start);
                }
            } else if has_phrase {
                let start = q_bg_slab.len();
                let mut nm2 = 0.0f32;
                for &x in &p_vec {
                    nm2 += x * x;
                    q_bg_slab.push(x);
                }
                let nm = nm2.sqrt();
                if nm.is_finite() && nm > 1e-12 {
                    let inv = 1.0 / nm;
                    for v in &mut q_bg_slab[start..] {
                        *v *= inv;
                    }
                    n_q_bigrams += 1;
                } else {
                    q_bg_slab.truncate(start);
                }
            }
        }
    }
    let has_bigrams = n_q_bigrams > 0;
    // Copy query unigram vectors into a compact contiguous slab (immutable borrow during dot loop).
    let n_q = q_info.len();
    let mut q_u_slab: Vec<f32> = vec![0.0f32; n_q * dims];
    let mut q_has_u: Vec<bool> = vec![false; n_q];
    for (qi, (_, _, vid, _)) in q_info.iter().enumerate() {
        if *vid != NO_VEC {
            let src = &vec_slab[*vid as usize * dims..(*vid as usize + 1) * dims];
            q_u_slab[qi * dims..(qi + 1) * dims].copy_from_slice(src);
            q_has_u[qi] = true;
        }
    }
    // Cross-candidate caches keyed by slab token ID (`u32`):
    // - `u_dot_cache[id * n_q + qi]` = cached `q_i · doc_tok_id`
    // - `bg_dot_cache[id * n_q_bigrams + bi]` = cached `qb_bi · doc_tok_id`
    // - `pair_inv_norm[(lo, hi)]` = cached `1 / sqrt(2 + 2*(a · b))` for bigram identity
    let mut u_dot_cache: Vec<f32> = Vec::new();
    let mut bg_dot_cache: Vec<f32> = Vec::new();
    let mut cached_toks: usize = 0;
    let mut pair_inv_norm: HashMap<(u32, u32), f32> = HashMap::with_capacity(512);

    let n = hits.len();
    let mut ms_vals = vec![0.0f32; n];
    let mut ms_bi_vals = vec![0.0f32; n];
    let mut xc_vals = vec![0.0f32; n];
    let mut px_vals = vec![0.0f32; n];
    let mut bm_vals = vec![0.0f32; n];
    let mut rm3_vals = vec![0.0f32; n];
    let mut hd_vals = vec![0.0f32; n];
    let mut gcos_vals = vec![0.0f32; n];
    let mut gcos_c_vals = vec![0.0f32; n];
    let dump_path_opt = std::env::var("MC_EVAL_DUMP").ok().filter(|v| !v.is_empty());
    let mut drmm_hists: Vec<[f32; 5]> = if dump_path_opt.is_some() { vec![[0.0; 5]; n] } else { Vec::new() };
    let mut drmm_quants: Vec<[f32; 4]> = if dump_path_opt.is_some() { vec![[0.0; 4]; n] } else { Vec::new() };
    let mut tok_sims_buf: Vec<f32> = if dump_path_opt.is_some() { Vec::with_capacity(n_q) } else { Vec::new() };
    let mut d_toks: Vec<String> = Vec::new();
    let mut d_uniq_ids: Vec<u32> = Vec::with_capacity(MAX_DOC_UNIQUE_TOKENS);
    let mut d_set: std::collections::HashSet<String> = std::collections::HashSet::with_capacity(MAX_DOC_UNIQUE_TOKENS);
    let mut d_stems: std::collections::HashSet<String> = std::collections::HashSet::with_capacity(MAX_DOC_UNIQUE_TOKENS);
    let mut d_stem_seq: Vec<String> = Vec::with_capacity(MAX_DOC_UNIQUE_TOKENS);
    let mut d_ct_ids: Vec<u32> = Vec::with_capacity(MAX_DOC_UNIQUE_TOKENS);
    let q_stem_seq: Vec<String> = q_raw
        .iter()
        .filter(|t| !is_static_stopword(t))
        .map(|t| stem(t).to_string())
        .collect();

    for (i, h) in hits.iter().enumerate() {
        bm_vals[i] = bm25_raw.get(&h.chunk_id).copied().unwrap_or(0.0);
        let (gcos, gcos_c, rm3) = if let Some(dv) = vec_map.get(&h.chunk_id) {
            let g = dot_f32_4(dv, qvec);
            let r = dot_f32_4(dv, &q_rm3);
            let gc: f32 = if let Some(mu) = proj_mu.as_ref() {
                let mut dot = 0.0f32;
                let mut n2 = 0.0f32;
                for ((&d, &m), &qc) in dv.iter().zip(mu.iter()).zip(qvec_c.iter()) {
                    let c = d - m;
                    dot += c * qc;
                    n2 += c * c;
                }
                let dn = n2.sqrt();
                if dn.is_finite() && dn > 1e-12 { dot / dn } else { g }
            } else {
                g
            };
            (g, gc, r)
        } else {
            let g = h.trace.cosine.unwrap_or(0.0);
            (g, g, g)
        };
        gcos_vals[i] = if gcos.is_finite() { gcos } else { 0.0 };
        gcos_c_vals[i] = if gcos_c.is_finite() { gcos_c } else { 0.0 };
        rm3_vals[i] = if rm3.is_finite() { rm3 } else { 0.0 };

        // Tokenize heading and text directly (no combined String allocation).
        d_toks.clear();
        if !h.heading.is_empty() {
            embed::static_emb::tokenize_code(&h.heading, &mut d_toks);
        }
        let mut t_toks: Vec<String> = Vec::new();
        embed::static_emb::tokenize_code(&h.text, &mut t_toks);
        d_toks.extend(t_toks);

        d_uniq_ids.clear();
        d_set.clear();
        d_stems.clear();
        d_stem_seq.clear();
        d_ct_ids.clear();
        let mut unique_cnt = 0usize;
        for tok in &d_toks {
            if is_static_stopword(tok) {
                continue;
            }
            let st_tok = stem(tok).to_string();
            d_stem_seq.push(st_tok.clone());
            let is_new = d_set.insert(tok.clone());
            if is_new {
                d_stems.insert(st_tok);
            }
            let need_ct = has_bigrams && d_ct_ids.len() < MAX_DOC_UNIQUE_TOKENS;
            let need_uniq = is_new && unique_cnt < MAX_DOC_UNIQUE_TOKENS;
            if need_ct || need_uniq {
                let vid = intern_vec(tok, st, &mut tok_id_map, &mut vec_slab, &mut tmp_v);
                if need_ct {
                    d_ct_ids.push(vid);
                }
                if need_uniq {
                    unique_cnt += 1;
                    if vid != NO_VEC {
                        d_uniq_ids.push(vid);
                    }
                }
            }
        }
        // Populate cross-candidate dot-product caches ONLY for newly interned tokens.
        let total_toks = vec_slab.len() / dims;
        if total_toks > cached_toks {
            u_dot_cache.resize(total_toks * n_q, 0.0);
            if has_bigrams {
                bg_dot_cache.resize(total_toks * n_q_bigrams, 0.0);
            }
            for tid in cached_toks..total_toks {
                let dv = &vec_slab[tid * dims..(tid + 1) * dims];
                let u_off = tid * n_q;
                for qi in 0..n_q {
                    if q_has_u[qi] {
                        u_dot_cache[u_off + qi] = dot_f32_4(&q_u_slab[qi * dims..(qi + 1) * dims], dv);
                    }
                }
                if has_bigrams {
                    let b_off = tid * n_q_bigrams;
                    for bi in 0..n_q_bigrams {
                        bg_dot_cache[b_off + bi] = dot_f32_4(&q_bg_slab[bi * dims..(bi + 1) * dims], dv);
                    }
                }
            }
            cached_toks = total_toks;
        }
        // IDF-weighted noise-hinged ColBERT MaxSim (zero 512d dots — pure cache reads!).
        let mut ms = 0.0f32;
        let mut xc = 0.0f32;
        let hp_low = h.heading.to_ascii_lowercase();
        let mut hd = 0.0f32;
        if dump_path_opt.is_some() {
            tok_sims_buf.clear();
        }
        for (qi, (qt, qst, _, qw)) in q_info.iter().enumerate() {
            let wn = *qw / w_sum;
            if hp_low.contains(qt.as_str()) || (!qst.is_empty() && hp_low.contains(qst.as_str())) {
                hd += wn;
            }
            let exact = d_set.contains(qt) || d_stems.contains(qst);
            if exact {
                xc += wn;
            }
            let mut best = if exact { 1.0f32 } else { 0.0f32 };
            if best < 1.0 && q_has_u[qi] {
                for &tid in &d_uniq_ids {
                    let dot = u_dot_cache[tid as usize * n_q + qi];
                    if dot > best {
                        best = dot;
                    }
                }
            }
            if dump_path_opt.is_some() {
                tok_sims_buf.push(best.clamp(0.0, 1.0));
            }
            let hinged = ((best.clamp(0.0, 1.0) - MAXSIM_HINGE) * MAXSIM_INV_SPAN).clamp(0.0, 1.0);
            ms += wn * hinged;
        }
        if dump_path_opt.is_some() {
            let (hh, qq) = crate::bit_rerank_v2::drmm_hist_and_quantiles(&tok_sims_buf);
            drmm_hists[i] = hh;
            drmm_quants[i] = qq;
        }
        ms_vals[i] = ms;
        xc_vals[i] = xc;
        hd_vals[i] = hd;
        // Soft bigram phrase MaxSim via exact bilinear identity:
        //   qb · normalize(a + b) = (qb·a + qb·b) / sqrt(2 + 2*(a·b))
        // Zero bigram vector allocations!
        if has_bigrams && d_ct_ids.len() >= 2 {
            let mut bsum = 0.0f32;
            let mut bests = [0.0f32; 16];
            let cap_bi = n_q_bigrams.min(bests.len());
            let mut any_pair = false;
            for w in d_ct_ids.windows(2) {
                let (ia, ib) = (w[0], w[1]);
                if ia == NO_VEC || ib == NO_VEC {
                    continue;
                }
                any_pair = true;
                let key = if ia <= ib { (ia, ib) } else { (ib, ia) };
                let inv_nm = *pair_inv_norm.entry(key).or_insert_with(|| {
                    let va = &vec_slab[ia as usize * dims..(ia as usize + 1) * dims];
                    let vb = &vec_slab[ib as usize * dims..(ib as usize + 1) * dims];
                    let ab = dot_f32_4(va, vb);
                    let denom2 = (2.0 + 2.0 * ab).max(0.0);
                    let denom = denom2.sqrt();
                    if denom.is_finite() && denom > 1e-12 { 1.0 / denom } else { 0.0 }
                });
                if inv_nm == 0.0 {
                    continue;
                }
                let oa = ia as usize * n_q_bigrams;
                let ob = ib as usize * n_q_bigrams;
                for bi in 0..cap_bi {
                    let s = (bg_dot_cache[oa + bi] + bg_dot_cache[ob + bi]) * inv_nm;
                    if s > bests[bi] {
                        bests[bi] = s;
                    }
                }
            }
            if any_pair {
                for &best in &bests[..cap_bi] {
                    bsum += ((best.clamp(0.0, 1.0) - BIGRAM_HINGE) * BIGRAM_INV_SPAN).clamp(0.0, 1.0);
                }
                ms_bi_vals[i] = bsum / cap_bi as f32;
            }
        }
        // Tight-window proximity: fraction of adjacent query content-term pairs
        // whose stems appear within 5 content tokens of each other in the chunk.
        if q_stem_seq.len() >= 2 && !d_stem_seq.is_empty() {
            let mut pos_map: HashMap<&str, Vec<usize>> = HashMap::new();
            for (pos, ds) in d_stem_seq.iter().enumerate() {
                pos_map.entry(ds.as_str()).or_default().push(pos);
            }
            let pairs = q_stem_seq.len() - 1;
            let mut phits = 0usize;
            for w in q_stem_seq.windows(2) {
                if let (Some(pa), Some(pb)) = (pos_map.get(w[0].as_str()), pos_map.get(w[1].as_str())) {
                    if pa.iter().any(|&x| pb.iter().any(|&y| x.abs_diff(y) <= 5)) {
                        phits += 1;
                    }
                }
            }
            px_vals[i] = phits as f32 / pairs as f32;
        }
    }

    // 5. Note specificity: dedicated short decision notes (`1 / ln(e + n_chunks)`)
    //    outscore giant rolling logs (`app-bugs.md`, `progress.md`) on passing mentions.
    let mut uniq_nids: Vec<i64> = hits.iter().map(|h| h.note_id).collect();
    uniq_nids.sort_unstable();
    uniq_nids.dedup();
    let mut note_chunks: HashMap<i64, f32> = HashMap::with_capacity(uniq_nids.len());
    for batch in uniq_nids.chunks(500) {
        let ph = (0..batch.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT note_id, count(*) FROM chunks WHERE note_id IN ({ph}) GROUP BY note_id");
        let mut stmt = conn.prepare(&sql)?;
        let binds = batch.iter().map(|&id| rusqlite::types::Value::Integer(id));
        let rows = stmt.query_map(params_from_iter(binds), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (nid, cnt) = row?;
            note_chunks.insert(nid, cnt as f32);
        }
    }
    let spec_vals: Vec<f32> = hits
        .iter()
        .map(|h| {
            let c = note_chunks.get(&h.note_id).copied().unwrap_or(1.0);
            1.0 / (std::f32::consts::E + c).ln()
        })
        .collect();

    // 6. Z-score fusion with translation-invariant σ metadata nudges
    //    (multiplying `z - z_min` by 1.6x/0.3x made metadata swing ±5σ!).
    let mut z_ms = ms_vals.clone();
    let mut z_bm = bm_vals.clone();
    let mut z_rm = rm3_vals;
    let mut z_hd = hd_vals;
    let mut z_gc = gcos_c_vals.clone();
    let mut z_sp = spec_vals;
    let mut z_px = px_vals;
    let mut z_bi = ms_bi_vals;
    zscore_inplace(&mut z_ms);
    zscore_inplace(&mut z_bm);
    zscore_inplace(&mut z_rm);
    zscore_inplace(&mut z_hd);
    zscore_inplace(&mut z_gc);
    zscore_inplace(&mut z_sp);
    zscore_inplace(&mut z_px);
    if has_bigrams {
        zscore_inplace(&mut z_bi);
    }

    let mut combined = vec![0.0f32; n];
    let mut z_min = f32::INFINITY;
    // LOSO-CV Newton-Raphson pairwise logistic weights (lam=0.5, all 4 folds agree within 0.01).
    for (i, h) in hits.iter().enumerate() {
        let mut z = 0.87 * z_ms[i]
            + 0.80 * z_bm[i]
            + 0.29 * z_rm[i]
            + 0.13 * z_hd[i]
            + 0.33 * z_gc[i]
            + 0.50 * z_sp[i]
            + 0.07 * z_px[i];
        if has_bigrams {
            z += 0.10 * z_bi[i];
        }
        if let Some(c) = cue {
            if h.heading.to_ascii_lowercase().contains(c) {
                z += 0.35;
            }
        }
        if h.superseded_by.is_some() {
            z -= 0.35;
        }
        combined[i] = z;
        if z < z_min {
            z_min = z;
        }
    }
    if !z_min.is_finite() {
        z_min = 0.0;
    }

    // Short exact-identifier queries (e.g. `B-17`) shrink `gcos` as O(1/sqrt(L));
    // let them clear the top-1 floor when every content token matched verbatim
    // in BM25, without forcing `bucket = 4` ahead of stronger Z-ranked notes.
    let has_id_shape = fts::terms(query)
        .iter()
        .any(|t| fts::is_identifier(t) || t.contains('_') || t.bytes().any(|b| b.is_ascii_digit()));
    let short_id_query = q_ct.len() <= 2 && has_id_shape;

    // Multi-chunk note evidence pooling (`max2`, alpha = 0.10): notes with a
    // second strong chunk gain a bounded boost over single-mention hits.
    let mut note_top2: HashMap<i64, (f32, f32)> = HashMap::new();
    for (i, h) in hits.iter().enumerate() {
        let s = combined[i];
        note_top2
            .entry(h.note_id)
            .and_modify(|(b1, b2)| {
                if s > *b1 {
                    *b2 = *b1;
                    *b1 = s;
                } else if s > *b2 {
                    *b2 = s;
                }
            })
            .or_insert((s, f32::NEG_INFINITY));
    }

    for (i, h) in hits.iter_mut().enumerate() {
        // Fill exact global cosine even for BM25-only hits.
        h.trace.cosine = Some(gcos_vals[i]);
        let mut sc = combined[i];
        if let Some(&(_, b2)) = note_top2.get(&h.note_id) {
            if b2.is_finite() {
                sc += 0.10 * b2;
            }
        }
        // Scale strictly by `scope.weight` only (cross-project weight); cue,
        // superseded, graph, and working are bounded σ nudges above/below.
        let sw = scope.weight(h.project_id);
        h.trace.score = (sc - z_min + 0.5) * if sw > 0.0 { sw } else { 1.0 };
        // LOSO-CV calibrated joint abstention signal (`gcos_c + 0.2*ms + 0.012*bm`),
        // rescaled from its optimal 0.42 cutoff onto `MIN_CONFIDENCE_MODEL = 0.36`
        // (ROC-AUC 0.9128 vs 0.9073; cuts absent errors 12/44 -> 9/44).
        let mut raw_joint = ((gcos_c_vals[i] + 0.2 * ms_vals[i] + 0.012 * bm_vals[i]) * (0.36 / 0.42)).clamp(0.0, 1.0);
        // Distinctive exact-coverage floor (cuts in-domain absent false positives):
        // default `xc >= 0.20` (<=0.002 Oct cost; cuts G100 abs 10/24 -> 7/24,
        // INDOM 11/16 -> 9/16); `MEMORYCASTLE_STRICT_ABSTAIN=1` raises to `0.40`
        // (DEV 0/8, G100 1/24, INDOM 3/16). Bypassed when `gcos_c >= 0.40` or learned.
        let min_xc = if std::env::var_os("MEMORYCASTLE_STRICT_ABSTAIN").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
            0.40f32
        } else {
            0.20f32
        };
        let low_xc_and_cos = xc_vals[i] < min_xc && gcos_c_vals[i] < 0.40;
        if (oov_entity || low_xc_and_cos) && h.trace.learned <= 0.0 {
            raw_joint = raw_joint.min(crate::limits::MIN_CONFIDENCE_MODEL - 0.01);
        }
        if h.trace.learned > 0.0 {
            raw_joint = raw_joint.max(crate::learned::confidence(h.trace.learned));
        }
        h.trace.judged = raw_joint;
        let id_bypass = short_id_query && xc_vals[i] >= 0.99 && h.trace.bm25_rank.is_some();
        h.trace.confidence = if id_bypass {
            raw_joint.max(crate::limits::MIN_CONFIDENCE_MODEL)
        } else {
            raw_joint
        };
    }
    // Optional zero-overhead diagnostic dump for fast offline LOSO-CV math optimization.
    if let Some(dump_path) = dump_path_opt {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&dump_path) {
            let mut rows = Vec::with_capacity(hits.len());
            for (i, h) in hits.iter().enumerate() {
                let nc = note_chunks.get(&h.note_id).copied().unwrap_or(1.0);
                let sflags = crate::bit_rerank_v2::section_flags(&h.heading, &h.path, nc as usize, q_ct.len());
                rows.push(serde_json::json!({
                    "p": h.path,
                    "nid": h.note_id,
                    "cid": h.chunk_id,
                    "f": [ms_vals[i], bm_vals[i], z_rm[i], z_hd[i], gcos_c_vals[i], z_sp[i], z_px[i], z_bi[i]],
                    "zf": [z_ms[i], z_bm[i], z_rm[i], z_hd[i], z_gc[i], z_sp[i], z_px[i], z_bi[i]],
                    "hist": drmm_hists[i],
                    "quant": drmm_quants[i],
                    "nc": nc,
                    "sflags": sflags,
                    "gcos": gcos_vals[i],
                        "gcos_c": gcos_c_vals[i],
                        "ms": ms_vals[i],
                        "bm": bm_vals[i],
                        "bi": z_bi[i],
                        "px": z_px[i],
                        "xc": xc_vals[i],
                        "sup": h.superseded_by.is_some(),
                        "lrn": h.trace.learned,
                        "br": h.trace.bm25_rank,
                        "vr": h.trace.vec_rank,
                        "idb": short_id_query && xc_vals[i] >= 0.99 && h.trace.bm25_rank.is_some(),
                        "conf": h.trace.confidence,
                        "score": h.trace.score,
                    }));
                }
                let rec = serde_json::json!({
                    "q": query,
                    "q_len": q_ct.len(),
                    "has_bi": has_bigrams,
                    "sid": short_id_query,
                    "hits": rows,
                });
                let _ = writeln!(f, "{rec}");
            }
        }
    Ok(())
}

/// Computes (and caches in-process) the mean unit vector of all chunks in `scope`
/// for `space_id`. Returns `None` when fewer than 10 vectors exist (so tiny test
/// fixtures keep their raw semantic cosine).
fn project_mean_vec(conn: &Connection, scope: &Scope, space_id: i64, dims: usize) -> Result<Option<Vec<f32>>> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<(i64, Vec<i64>, i64), Option<Vec<f32>>>>> = OnceLock::new();

    let mut pids: Vec<i64> = scope.ids().collect();
    pids.sort_unstable();
    let count: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM vectors WHERE space_id = ?1 AND project_id IN {}", scope.placeholders(2)),
            params_from_iter(std::iter::once(rusqlite::types::Value::Integer(space_id)).chain(scope.bind())),
            |r| r.get(0),
        )
        .unwrap_or(0);
    if count < 10 {
        return Ok(None);
    }
    let key = (space_id, pids, count);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            return Ok(hit.clone());
        }
    }
    let sql = format!("SELECT vec FROM vectors WHERE space_id = ?1 AND project_id IN {}", scope.placeholders(2));
    let mut stmt = conn.prepare(&sql)?;
    let binds = std::iter::once(rusqlite::types::Value::Integer(space_id)).chain(scope.bind());
    let mut rows = stmt.query(params_from_iter(binds))?;
    let mut sum = vec![0.0f64; dims];
    let mut n = 0usize;
    let mut fbuf: Vec<f32> = Vec::with_capacity(dims);
    while let Some(r) = rows.next()? {
        let blob = r.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
        if blob.len() != dims * 2 {
            continue;
        }
        fbuf.clear();
        embed::decode_f16(blob, &mut fbuf);
        for (s, &x) in sum.iter_mut().zip(fbuf.iter()) {
            if x.is_finite() {
                *s += x as f64;
            }
        }
        n += 1;
    }
    let res = if n >= 10 {
        let inv = 1.0 / n as f64;
        Some(sum.into_iter().map(|s| (s * inv) as f32).collect())
    } else {
        None
    };
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 32 {
            guard.clear();
        }
        guard.insert(key, res.clone());
    }
    Ok(res)
}

pub use crate::limits::{COSINE_CEIL, COSINE_FLOOR, GRAPH_BRIDGE_WEIGHT, GRAPH_DIRECT_WEIGHT, MIN_CONFIDENCE, SECTION_CUE_WEIGHT, WORKING_WEIGHT};

/// After ranking, with the checkout at hand: a hit whose note names a symbol
/// whose body changed since the note was saved is labelled and weighted by
/// `CODE_CHANGED_WEIGHT`, like a superseded note. Deterministic: the hash
/// then against the hash now. The search's order is kept.
pub fn mark_code_changed(conn: &Connection, root: &std::path::Path, hits: &mut [Hit]) -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut cache: HashMap<i64, Vec<String>> = HashMap::new();
    let mut draft_cache: HashMap<i64, bool> = HashMap::new();
    for h in hits.iter_mut() {
        let changed = match cache.get(&h.note_id) {
            Some(c) => c.clone(),
            None => {
                let c = crate::graph::code_changed(conn, h.project_id, root, h.note_id)?;
                cache.insert(h.note_id, c.clone());
                c
            }
        };
        if !changed.is_empty() {
            h.trace.score *= crate::limits::CODE_CHANGED_WEIGHT;
            h.code_changed = changed;
        }
        let modified = match draft_cache.get(&h.note_id) {
            Some(&m) => m,
            None => {
                let m = (|| -> bool {
                    let Ok(bytes) = std::fs::read(root.join(&h.path)) else { return false };
                    let Ok(indexed): rusqlite::Result<Vec<u8>> = conn.query_row(
                        "SELECT content_hash FROM notes WHERE id = ?1",
                        [h.note_id],
                        |r| r.get(0),
                    ) else {
                        return false;
                    };
                    Sha256::digest(&bytes).as_slice() != indexed.as_slice()
                })();
                draft_cache.insert(h.note_id, m);
                m
            }
        };
        h.draft_modified = modified;
    }
    // Keep the search's order (confidence quarters, then fused score): a
    // stable sort by the weighted score within a quarter only moves a
    // changed-code hit under its unchanged neighbours. Without the model
    // or on static spaces (which order smoothly by Z-fused MaxSim/BM25/RM3)
    // every hit stays in one bucket so `score` orders alone.
    let is_static = embed::active_space(conn)?.is_some_and(|s| embed::static_emb::is_static_space(&s.def));
    let bucket = |h: &Hit| {
        if h.trace.cosine.is_none() || is_static {
            0
        } else if h.trace.identifier {
            4
        } else {
            ((h.trace.confidence * 4.0).floor() as i32).min(3)
        }
    };
    hits.sort_by(|a, b| bucket(b).cmp(&bucket(a)).then(b.trace.score.total_cmp(&a.trace.score)));
    Ok(())
}

/// The words of a prompt that could name a topic: four letters or more, not
/// generic. The recall hook asks nothing of a prompt with fewer than
/// `RECALL_MIN_WORDS` of them.
pub fn content_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = fts::terms(text).into_iter().map(|t| t.to_ascii_lowercase()).filter(|t| t.len() >= 4 && !GENERIC_WORDS.contains(&t.as_str())).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// What recall searches of a prompt: its prose, not its paste. Lines inside
/// code fences, stack-trace frames (`at f (file:12)`, `  File "x.py"`) and
/// lines mostly made of identifiers are dropped, then the text is cut after
/// `RECALL_QUERY_WORDS` content words. A 2,000-word prompt's vector is a
/// blur, and a pasted log's identifiers are not what is asked.
pub fn recall_query(prompt: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    let mut words = 0;
    for line in prompt.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || is_trace_frame(t) || is_identifier_line(t) {
            continue;
        }
        let n = content_words(t).len();
        if words + n > crate::limits::RECALL_QUERY_WORDS {
            // Keep the line's first words up to the cap.
            let mut kept = 0;
            for w in t.split_whitespace() {
                if kept + words >= crate::limits::RECALL_QUERY_WORDS {
                    break;
                }
                kept += content_words(w).len();
                out.push_str(w);
                out.push(' ');
            }
            break;
        }
        words += n;
        out.push_str(t);
        out.push('\n');
    }
    out
}

fn is_trace_frame(t: &str) -> bool {
    let frame = t.strip_prefix("at ").is_some_and(|r| {
        let r = r.trim_end_matches(')');
        r.rsplit(':').next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    frame || t.starts_with("File \"") || t.starts_with("Traceback (") || t.starts_with("thread '") && t.contains("panicked at")
}

/// A line where more than 60% of the words are code shapes (`a_b`, `aB`,
/// `a::b`, `a.b(`, paths): a paste, not a question.
fn is_identifier_line(t: &str) -> bool {
    let ws: Vec<&str> = t.split_whitespace().collect();
    if ws.len() < 3 {
        return false;
    }
    let code = ws
        .iter()
        .filter(|w| {
            w.contains("::") || w.contains('_') || w.contains('/') || w.contains(['(', ')', '=', '{', '}', ';', '&', '<', '>'])
                || (w.chars().any(|c| c.is_ascii_lowercase()) && w.chars().skip(1).any(|c| c.is_ascii_uppercase()))
        })
        .count();
    code * 10 > ws.len() * 6
}

/// Words that say nothing about which note is meant.
pub const STOPWORDS: &[&str] = &["a", "an", "the", "is", "are", "was", "were", "be", "do", "does", "did", "we", "i", "it", "to", "of", "in", "on", "for", "and", "or", "what", "which", "how", "why", "when", "where", "who", "that", "this", "with", "from", "by", "at", "as", "our", "my", "you", "me", "us", "any", "about", "have", "has", "had", "not", "no", "can", "could", "should", "would", "will"];

fn is_stopword(t: &str) -> bool {
    t.len() < 3 || STOPWORDS.contains(&t.to_ascii_lowercase().as_str())
}

/// Additional English function words filtered only during static MaxSim
/// (leaving EmbeddingGemma 2's `STOPWORDS` unchanged). Without these, words
/// like `after`, `before`, `than`, `only`, `instead` match almost every chunk
/// and inflate static `MaxSim` mass on off-topic notes.
const STATIC_EXTRA_STOPWORDS: &[&str] = &[
    "after", "all", "also", "because", "been", "before", "being", "between", "both", "but",
    "down", "during", "each", "few", "he", "her", "here", "his", "if", "instead", "into",
    "its", "just", "many", "may", "might", "more", "most", "much", "must", "nor", "off",
    "once", "only", "other", "out", "over", "own", "same", "shall", "she", "so", "some",
    "such", "than", "their", "them", "then", "there", "these", "they", "those", "through",
    "too", "under", "until", "up", "very", "while", "whom", "whose", "your",
];

/// Static MaxSim keeps 2-char technical tokens (`17`, `ui`, `gl`, `gc`, `io`,
/// `db`, `hd`, `ws`, `rs`, `kt`) so short identifiers like `B-17` match in both
/// `q_ct` and `d_set` instead of being discarded by `t.len() < 3`.
/// Strong named-entity / technical-identifier tokens extracted from the raw
/// query (before lowercasing) for the corpus-level OOV abstention check:
/// - mixed-case / CamelCase (`CallKit`, `PostgreSQL`, `LuaTeX`, `gRPC`)
/// - all-caps acronyms >= 3 chars (`CUDA`, `MSIX`, `FFI`, `TLS`)
/// - mid-sentence capitalized proper nouns >= 4 chars (`Firebase`, `MongoDB`, `Electron`)
/// Skips stopwords, plain sentence-start words (`How`, `Why`, `Which`), and
/// short 2-letter tokens (`EU`, `UI`, `OK`) to avoid false abstentions.
fn query_strong_entities(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        let w = raw.trim_matches(|c: char| c == '-' || c == '_');
        if w.len() < 3 {
            if !w.is_empty() {
                idx += 1;
            }
            continue;
        }
        let bytes = w.as_bytes();
        let has_upper_inner = bytes[1..].iter().any(|b| b.is_ascii_uppercase());
        let has_upper = bytes.iter().any(|b| b.is_ascii_uppercase());
        let is_all_upper = has_upper && bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        let is_mid_cap = idx > 0 && bytes[0].is_ascii_uppercase() && w.len() >= 4;
        if has_upper_inner || (is_all_upper && w.len() >= 3) || is_mid_cap {
            let low = w.to_ascii_lowercase();
            if !is_static_stopword(&low) && !out.contains(&low) {
                out.push(low);
            }
        }
        idx += 1;
    }
    out
}

pub(crate) fn is_static_stopword(t: &str) -> bool {
    if t.len() < 2 {
        return true;
    }
    let low = t.to_ascii_lowercase();
    STOPWORDS.contains(&low.as_str()) || STATIC_EXTRA_STOPWORDS.contains(&low.as_str())
}

/// Share of the query's content terms (lowercased) found in `text`.
/// The question's rare words: content terms found in at most
/// `DISTINCTIVE_MAX_SHARE` of the scope's chunks (one FTS count each, under
/// a millisecond). Empty when nothing is rare, so the gate stays off.
fn distinctive_terms(conn: &Connection, scope: &Scope, terms: &[String], acronyms: &[String]) -> Result<Vec<String>> {
    if terms.len() < 2 {
        return Ok(Vec::new());
    }
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM chunks WHERE project_id IN {}", scope.placeholders(1)),
        rusqlite::params_from_iter(scope.ids()),
        |r| r.get(0),
    )?;
    if total < 10 {
        return Ok(Vec::new());
    }
    let limit = ((total as f32) * crate::limits::DISTINCTIVE_MAX_SHARE).max(1.0) as i64;
    let mut out = Vec::new();
    let mut stmt = conn.prepare_cached("SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH ?1")?;
    for t in terms {
        if (t.len() < 4 && !acronyms.contains(t)) || GENERIC_WORDS.contains(&t.as_str()) {
            continue;
        }
        let q = format!("\"{}\"", t.replace('"', ""));
        let df: i64 = stmt.query_row([q], |r| r.get(0)).unwrap_or(0);
        // Absent from the store entirely is the rarest of all: the question
        // names a thing no note covers.
        if df <= limit {
            out.push(t.clone());
        }
    }
    Ok(out)
}

/// The question's rare words in one project, for `render` to keep a folded
/// block that holds one: on the Sonnet A/B, n2's answer ("doubling" rejected)
/// sat in a Rejected bullet no scored chunk reached.
pub fn rare_question_words(conn: &Connection, project_id: i64, query: &str) -> Result<Vec<String>> {
    let words = distinctive_terms(conn, &Scope::single(project_id), &content_words(query), &[])?;
    let total: i64 = conn.query_row("SELECT count(*) FROM chunks WHERE project_id = ?1", [project_id], |r| r.get(0))?;
    let limit = ((total as f32) * crate::limits::RARE_BLOCK_MAX_SHARE).max(1.0) as i64;
    let mut stmt = conn.prepare_cached("SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH ?1")?;
    Ok(words.into_iter().filter(|t| stmt.query_row([format!("\"{}\"", t.replace('"', ""))], |r| r.get::<_, i64>(0)).unwrap_or(0) <= limit).collect())
}

/// True when `text` holds one of `terms`, matched as coverage matches them.
pub fn has_any_word(text: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let words = ChunkWords::new(text);
    terms.iter().any(|t| words.has(t))
}

/// True for an everyday word (`GENERIC_WORDS`), stemmed or not.
pub fn is_generic(w: &str) -> bool {
    GENERIC_WORDS.iter().any(|g| *g == w || stem(g) == w)
}

/// Everyday words that are rare in a small store without being distinctive:
/// a question's verbs and quantifiers. Never counted as rare.
const GENERIC_WORDS: &[&str] = &[
    "reject", "rejected", "tried", "decide", "decided", "decision", "measured", "level", "about", "above", "after", "again", "against", "along", "already", "always", "among", "another", "around", "because", "before", "behind", "being", "below", "between", "both", "called", "cannot", "changed", "changes", "check", "comes", "could", "doing", "during", "each", "either", "enough", "every", "exactly", "first", "found", "getting", "given", "gives", "going", "happen", "happens", "having", "inside", "instead", "keep", "keeps", "kept", "large", "last", "later", "least", "less", "little", "longer", "made", "make", "makes", "making", "many", "maybe", "might", "more", "most", "much", "needs", "never", "newer", "next", "nothing", "often", "older", "other", "others", "outside", "over", "part", "perhaps", "place", "please", "quite", "rather", "reach", "reached", "really", "remove", "removed", "rendered", "returns", "right", "same", "second", "seems", "several", "shall", "should", "since", "small", "some", "something", "still", "such", "take", "taken", "takes", "than", "their", "them", "then", "there", "these", "they", "thing", "things", "think", "those", "though", "through", "times", "today", "under", "until", "upon", "used", "uses", "using", "usually", "want", "wanted", "well", "went", "were", "what", "whatever", "where", "whether", "while", "within", "without", "work", "worked", "working", "works", "would", "years",
];

fn coverage(terms: &[String], words: &ChunkWords) -> f32 {
    if terms.is_empty() {
        return 0.0;
    }
    let found = terms.iter().filter(|t| words.has(t)).count();
    found as f32 / terms.len() as f32
}

/// A chunk's words, split as FTS splits them, lowercased, with the parts of
/// a `snake_case` or `kebab-case` word added. A term is present when a word
/// starts with its stem: "collapsed" finds "collapse", but "port" no longer
/// finds "support" nor "cast" "broadcast", which a substring test did and so
/// let a near miss pass the distinctive-word gate. A term that is not one
/// word (`src/store.rs`, `a::b`) is still looked for as text.
struct ChunkWords {
    lower: String,
    words: Vec<String>,
}

impl ChunkWords {
    fn new(text: &str) -> Self {
        let lower = text.to_ascii_lowercase();
        let mut words: Vec<String> = Vec::new();
        for w in crate::fts::terms(&lower) {
            if w.contains(['_', '-']) {
                words.extend(w.split(['_', '-']).filter(|p| !p.is_empty()).map(str::to_string));
            }
            words.push(w.to_string());
        }
        ChunkWords { lower, words }
    }

    fn has(&self, term: &str) -> bool {
        let s = stem(term);
        if s.chars().any(|c| !(c.is_alphanumeric() || c == '_' || c == '-')) {
            return self.lower.contains(s);
        }
        self.words.iter().any(|w| w.starts_with(s))
    }
}

/// A word without its common English suffix, so "collapsed" is found in
/// "collapse" and "reindexing" in "reindex". Never shorter than four letters.
pub fn stem(word: &str) -> &str {
    for suf in ["ing", "ies", "ed", "es", "ly", "s"] {
        if let Some(base) = word.strip_suffix(suf) {
            if base.len() >= 4 {
                return base;
            }
        }
    }
    word
}

/// Which section a question is really after, from its wording: numbers want
/// Measured, "why" wants Decision, "tried" wants Rejected. None when unsure.
pub fn section_cue(query: &str) -> Option<&'static str> {
    let q = query.to_ascii_lowercase();
    // Words and phrases match whole: "fit" is not in "benefit", "size" not
    // in "resize".
    let padded = format!(" {} ", fts::terms(&q).join(" "));
    let has = |ws: &[&str]| ws.iter().any(|w| padded.contains(&format!(" {} ", fts::terms(w).join(" "))));
    // A number is a token of digits, or digits and a unit ("40ms", "3mb"),
    // never digits inside an identifier ("int8", "q4", "v4").
    let number = fts::terms(&q).iter().any(|t| {
        let d = t.trim_start_matches(|c: char| c.is_ascii_digit());
        d.len() < t.len() && ["", "ms", "s", "mb", "kb", "gb", "x", "k", "m"].contains(&d)
    });
    let measured_words = has(&["how much", "how many", "how long", "how fast", "ms", "mb", "kb", "latency", "budget", "measured", "number", "percent", "faster", "slower", "size", "fit"]);
    let decision = has(&["why", "decide", "decided", "decision", "chose", "chosen", "pick", "picked", "reason"]);
    // "why did we pick int8 over q4 at 512 dims" asks for the reason; a
    // number alone does not make it a measurement question.
    if measured_words || (number && !decision) {
        Some("measured")
    } else if has(&["reject", "rejected", "tried", "instead of", "dropped", "abandon", "abandoned", "why not", "alternative", "didn't work", "did not work"]) {
        Some("rejected")
    } else if has(&["open question", "what remains", "still open", "unfinished", "todo", "next step", "left to do"]) {
        Some("open")
    } else if decision {
        Some("decision")
    } else {
        None
    }
}

/// Normalised head of a chunk: same first 160 letters means the same fact.
/// A tracker id in front (`B-7 `) is not part of the fact.
fn dedupe_key(text: &str) -> String {
    let body = match crate::chunk::entry_id(text) {
        Some(id) => text.split_once(id).map(|(_, rest)| rest).unwrap_or(text),
        None => text,
    };
    body.chars().filter(|c| c.is_alphanumeric()).map(|c| c.to_ascii_lowercase()).take(160).collect()
}

/// A dated note (`YYYY-MM-DD-topic.md`) rather than a living tracker.
fn is_dated(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.len() > 10 && name.as_bytes()[4] == b'-' && name.as_bytes()[7] == b'-' && name[..4].chars().all(|c| c.is_ascii_digit())
}

/// The sentence of `text` holding most query terms, with one neighbour each
/// side, and its line offset inside the chunk. The whole text when short.
pub fn focus(text: &str, query: &str, max_bytes: usize) -> (String, u32) {
    if text.len() <= max_bytes {
        return (text.to_string(), 0);
    }
    let terms: Vec<String> = fts::terms(query).iter().map(|t| t.to_ascii_lowercase()).collect();
    let sents: Vec<&str> = text.split_inclusive(['.', '\n', '!', '?']).collect();
    let mut best = 0;
    let mut best_n = 0;
    for (i, s) in sents.iter().enumerate() {
        let l = s.to_ascii_lowercase();
        let n = terms.iter().filter(|t| l.contains(t.as_str())).count();
        if n > best_n {
            best_n = n;
            best = i;
        }
    }
    let lo = best.saturating_sub(1);
    let hi = (best + 2).min(sents.len());
    let mut out: String = sents[lo..hi].concat().trim().to_string();
    if out.len() > max_bytes {
        let mut end = max_bytes;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    let line = sents[..lo].iter().map(|s| s.matches('\n').count() as u32).sum();
    (out, line)
}

/// Identifier-looking query terms that are rare in the scope: at most
/// `DISTINCTIVE_MAX_SHARE` of its chunks hold them. A common one is the
/// project's own vocabulary (its name, a core type): "Courier" sits in
/// every note of Courier, so finding it verbatim proves nothing, and as a
/// proof it had recall print three unrelated notes at confidence 1.00.
/// Under ten chunks every identifier counts, as for distinctive words.
fn rare_identifiers(conn: &Connection, scope: &Scope, query: &str) -> Result<Vec<String>> {
    let mut idents: Vec<String> = fts::terms(query).iter().filter(|t| fts::is_identifier(t)).map(|t| t.to_string()).collect();
    if idents.is_empty() {
        return Ok(idents);
    }
    // Mixed case alone is how names are spelled too (`arXiv`, `LaTeX`,
    // `GitHub`): such a word proves a hit only when the checkout defines it.
    // `arXiv` in a question about paper counts had four notes at 1.00.
    // An `_` or a digit is code's own shape and needs no index.
    let indexed: Vec<i64> = scope.ids().filter(|&p| crate::code::has_index(conn, p).unwrap_or(false)).collect();
    if !indexed.is_empty() {
        idents.retain(|t| t.contains('_') || t.bytes().any(|b| b.is_ascii_digit()) || indexed.iter().any(|&p| crate::code::defs_named(conn, p, t).is_ok_and(|d| !d.is_empty())));
        if idents.is_empty() {
            return Ok(idents);
        }
    }
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM chunks WHERE project_id IN {}", scope.placeholders(1)),
        rusqlite::params_from_iter(scope.ids()),
        |r| r.get(0),
    )?;
    if total < 10 {
        return Ok(idents);
    }
    let limit = ((total as f32) * crate::limits::DISTINCTIVE_MAX_SHARE).max(1.0) as i64;
    let sql = format!(
        "SELECT count(*) FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid WHERE chunks_fts MATCH ?1 AND c.project_id IN {}",
        scope.placeholders(2)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut out = Vec::with_capacity(idents.len());
    for t in idents {
        let q = format!("\"{}\"", t.replace('"', ""));
        let df: i64 = stmt.query_row(rusqlite::params_from_iter(std::iter::once(rusqlite::types::Value::from(q)).chain(scope.ids().map(rusqlite::types::Value::from))), |r| r.get(0)).unwrap_or(0);
        if df <= limit {
            out.push(t);
        }
    }
    Ok(out)
}

/// True when one of the question's rare identifiers appears verbatim in the chunk.
fn exact_identifier_hit(conn: &Connection, idents: &[String], chunk_id: i64) -> Result<bool> {
    if idents.is_empty() {
        return Ok(false);
    }
    let text: String = conn.query_row("SELECT text FROM chunks WHERE id = ?1", [chunk_id], |r| r.get(0))?;
    Ok(idents.iter().any(|t| text.contains(t.as_str())))
}

/// A plain scan over the scope's vectors in `space`, keeping the top 100 by
/// dot product (vectors are unit length, so this is cosine).
/// Nearest chunks to `qvec` in scope. Two paths: an exact f16 scan for small
/// scopes, and for larger ones a bit-packed prefilter (one sign bit per
/// dimension, 64 bytes per vector, one contiguous blob per project) scored
/// by XOR + popcount, then an exact rerank of the best candidates. Returns
/// the ids and how many vectors the prefilter examined.
fn vector_channel(conn: &Connection, scope: &Scope, space: &Space, qvec: &[f32]) -> Result<(Vec<(f32, i64)>, usize)> {
    let dims = space.def.dims;
    let bytes_per = dims.div_ceil(8);
    let force_exact = std::env::var_os("MEMORYCASTLE_NO_BITS").is_some();
    // Gather the packed blobs for every project in scope, building missing ones.
    let mut packs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(scope.members.len());
    let mut total = 0usize;
    if !force_exact {
        for &(pid, _) in &scope.members {
            let row: Option<(i64, Vec<u8>, Vec<u8>)> = conn
                .query_row(
                    "SELECT n, ids, bits FROM vector_bits WHERE space_id = ?1 AND project_id = ?2",
                    params![space.id, pid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (n, ids, bits) = match row {
                Some(r) => r,
                None => build_bits(conn, space, pid, dims)?,
            };
            total += n as usize;
            packs.push((ids, bits));
        }
    }
    if force_exact || total < BITS_MIN_ROWS {
        return Ok((exact_scan(conn, scope, space, qvec)?, 0));
    }
    // Query sign bits, as u64 words.
    let words = bytes_per.div_ceil(8);
    let mut q = vec![0u64; words];
    for (i, &x) in qvec.iter().enumerate() {
        if x > 0.0 {
            q[i / 64] |= 1 << (i % 64);
        }
    }
    // Hamming pass: keep the best BITS_CANDIDATES (smallest distance).
    let mut cand: Vec<(u32, i64)> = Vec::with_capacity(BITS_CANDIDATES + 1);
    let mut worst = u32::MAX;
    let mut row = vec![0u64; words];
    for (ids, bits) in &packs {
        let n = ids.len() / 8;
        for i in 0..n {
            let b = &bits[i * bytes_per..(i + 1) * bytes_per];
            for (w, chunk) in row.iter_mut().zip(b.chunks(8)) {
                let mut arr = [0u8; 8];
                arr[..chunk.len()].copy_from_slice(chunk);
                *w = u64::from_le_bytes(arr);
            }
            let d: u32 = row.iter().zip(&q).map(|(a, b)| (a ^ b).count_ones()).sum();
            if cand.len() < BITS_CANDIDATES || d < worst {
                let id = i64::from_le_bytes(ids[i * 8..(i + 1) * 8].try_into().unwrap());
                let pos = cand.partition_point(|(x, _)| *x <= d);
                cand.insert(pos, (d, id));
                if cand.len() > BITS_CANDIDATES {
                    cand.pop();
                }
                if cand.len() == BITS_CANDIDATES {
                    worst = cand[BITS_CANDIDATES - 1].0;
                }
            }
        }
    }
    // Exact rerank of the candidates: primary-key lookups, f16 dot.
    let mut stmt = conn.prepare_cached("SELECT vec FROM vectors WHERE space_id = ?1 AND chunk_id = ?2")?;
    let mut u16s: Vec<u16> = vec![0; dims];
    let mut floats: Vec<f32> = vec![0.0; dims];
    let mut top: Vec<(f32, i64)> = Vec::with_capacity(cand.len());
    for (_, id) in &cand {
        let blob: Vec<u8> = match stmt.query_row(params![space.id, id], |r| r.get(0)).optional()? {
            Some(b) => b,
            None => continue,
        };
        if blob.len() != dims * 2 {
            continue;
        }
        top.push((dot_f16(&blob, qvec, &mut u16s, &mut floats), *id));
    }
    top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    top.truncate(CHANNEL_TOP);
    Ok((top, total))
}

/// Notes a learned question's words can bring in per search.
const LEARNED_WORD_NOTES: usize = 5;

/// A note's first chunk in its Decision section, else its first chunk.
fn lead_chunk(conn: &Connection, note_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM chunks WHERE note_id = ?1 ORDER BY heading_path NOT LIKE '%Decision%', line LIMIT 1",
            [note_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// The chunk of a note closest to the question, as (chunk id, cosine).
fn best_chunk(conn: &Connection, space: &Space, note_id: i64, qvec: &[f32]) -> Result<Option<(i64, f32)>> {
    let dims = space.def.dims;
    let mut stmt = conn.prepare_cached("SELECT c.id, v.vec FROM chunks c JOIN vectors v ON v.chunk_id = c.id AND v.space_id = ?1 WHERE c.note_id = ?2")?;
    let mut u16s: Vec<u16> = vec![0; dims];
    let mut floats: Vec<f32> = vec![0.0; dims];
    let mut best: Option<(i64, f32)> = None;
    for row in stmt.query_map(params![space.id, note_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))? {
        let (id, blob) = row?;
        if blob.len() != dims * 2 {
            continue;
        }
        let c = dot_f16(&blob, qvec, &mut u16s, &mut floats);
        if best.is_none_or(|(_, b)| c > b) {
            best = Some((id, c));
        }
    }
    Ok(best)
}

/// Packs the sign bits of every vector of `project_id` into one blob and
/// stores it. One scan, same cost as a single exact search.
fn build_bits(conn: &Connection, space: &Space, project_id: i64, dims: usize) -> Result<(i64, Vec<u8>, Vec<u8>)> {
    let bytes_per = dims.div_ceil(8);
    let mut stmt = conn.prepare_cached("SELECT chunk_id, vec FROM vectors WHERE space_id = ?1 AND project_id = ?2 ORDER BY chunk_id")?;
    let mut rows = stmt.query(params![space.id, project_id])?;
    let mut ids: Vec<u8> = Vec::new();
    let mut bits: Vec<u8> = Vec::new();
    let mut n = 0i64;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let blob = r.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        if blob.len() != dims * 2 {
            continue;
        }
        let start = bits.len();
        bits.resize(start + bytes_per, 0);
        for (i, pair) in blob.chunks_exact(2).enumerate() {
            // Sign bit of the f16 is the top bit of the second byte; positive and non-zero.
            let v = u16::from_le_bytes([pair[0], pair[1]]);
            if v & 0x8000 == 0 && v != 0 {
                bits[start + i / 8] |= 1 << (i % 8);
            }
        }
        ids.extend_from_slice(&id.to_le_bytes());
        n += 1;
    }
    if !crate::db::is_readonly(conn) {
        conn.execute(
            "INSERT OR REPLACE INTO vector_bits(space_id, project_id, n, ids, bits) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![space.id, project_id, n, ids, bits],
        )?;
    }
    Ok((n, ids, bits))
}

/// Drops the packed bits of a project; rebuilt on the next meaning search.
pub fn invalidate_bits(conn: &Connection, project_id: i64) -> Result<()> {
    conn.execute("DELETE FROM vector_bits WHERE project_id = ?1", [project_id])?;
    Ok(())
}

fn exact_scan(conn: &Connection, scope: &Scope, space: &Space, qvec: &[f32]) -> Result<Vec<(f32, i64)>> {
    let sql = format!(
        "SELECT chunk_id, vec FROM vectors WHERE space_id = ?1 AND project_id IN {}",
        scope.placeholders(2)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let binds = std::iter::once(rusqlite::types::Value::Integer(space.id)).chain(scope.bind());
    let mut rows = stmt.query(params_from_iter(binds))?;
    let dims = space.def.dims;
    let mut top: Vec<(f32, i64)> = Vec::with_capacity(CHANNEL_TOP + 1);
    let mut threshold = f32::NEG_INFINITY;
    // Scratch for one row: the blob as aligned u16, then as f32 (SIMD convert).
    let mut bits: Vec<u16> = vec![0; dims];
    let mut floats: Vec<f32> = vec![0.0; dims];
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let blob = r.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        if blob.len() != dims * 2 {
            continue;
        }
        let score = dot_f16(blob, qvec, &mut bits, &mut floats);
        if top.len() < CHANNEL_TOP || score > threshold {
            let pos = top.partition_point(|(s, _)| *s > score);
            top.insert(pos, (score, id));
            if top.len() > CHANNEL_TOP {
                top.pop();
            }
            if top.len() == CHANNEL_TOP {
                threshold = top[CHANNEL_TOP - 1].0;
            }
        }
    }
    Ok(top)
}

/// Dot product of a little-endian f16 blob with an f32 query. The blob is
/// copied into aligned u16s (a memcpy), converted with the crate's vectorised
/// path, then multiplied in four independent accumulators.
#[inline]
fn dot_f16(blob: &[u8], q: &[f32], bits: &mut [u16], floats: &mut [f32]) -> f32 {
    use half::slice::{HalfBitsSliceExt, HalfFloatSliceExt};
    for (b, pair) in bits.iter_mut().zip(blob.chunks_exact(2)) {
        *b = u16::from_le_bytes([pair[0], pair[1]]);
    }
    bits.reinterpret_cast::<half::f16>().convert_to_f32_slice(floats);
    let mut acc = [0.0f32; 4];
    for (f, x) in floats.chunks_exact(4).zip(q.chunks_exact(4)) {
        acc[0] += f[0] * x[0];
        acc[1] += f[1] * x[1];
        acc[2] += f[2] * x[2];
        acc[3] += f[3] * x[3];
    }
    acc[0] + acc[1] + acc[2] + acc[3]
}

fn fetch_hits(conn: &Connection, ids: &[i64]) -> Result<Vec<Hit>> {
    let sql = format!(
        "SELECT c.id, c.note_id, c.project_id, p.name, n.path, c.heading_path, n.saved_at, n.source, c.text, n.superseded_by, c.line, n.dated, c.end_line
         FROM chunks c JOIN notes n ON n.id = c.note_id JOIN projects p ON p.id = c.project_id
         WHERE c.id IN {}",
        crate::db::placeholders(1, ids.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter()), |r| {
        Ok(Hit {
            chunk_id: r.get(0)?,
            note_id: r.get(1)?,
            project_id: r.get(2)?,
            project: r.get(3)?,
            path: r.get(4)?,
            heading: r.get(5)?,
            saved_at: r.get(6)?,
            dated: r.get(11)?,
            code_changed: Vec::new(),
            draft_modified: false,
            parts: Vec::new(),
            source: r.get(7)?,
            text: r.get(8)?,
            superseded_by: r.get(9)?,
            line: r.get::<_, i64>(10)? as u32,
            end: r.get::<_, i64>(12)? as u32,
            files: Vec::new(),
            trace: Trace::default(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The store as a [`Memory`], with an optional warm embedder.
pub struct StoreMemory<'a> {
    pub conn: &'a Connection,
    pub embedder: Option<&'a mut (dyn Embedder + 'static)>,
}

impl Memory for StoreMemory<'_> {
    fn search(&mut self, scope: &Scope, query: &str, opts: &SearchOptions) -> Result<Vec<Hit>> {
        let model = match self.embedder.as_deref_mut() {
            Some(e) => ModelSource::Warm(e),
            None => ModelSource::None,
        };
        Ok(search(self.conn, scope, query, opts, model)?.0)
    }
    fn search_with_explain(&mut self, scope: &Scope, query: &str, opts: &SearchOptions) -> Result<(Vec<Hit>, Explain)> {
        let model = match self.embedder.as_deref_mut() {
            Some(e) => ModelSource::Warm(e),
            None => ModelSource::None,
        };
        search(self.conn, scope, query, opts, model)
    }
}

/// The `rg` bar: ranks notes by how many distinct query terms they contain,
/// case-insensitively. No index, no model. The first thing to beat.
pub struct GrepMemory<'a> {
    pub conn: &'a Connection,
}

impl Memory for GrepMemory<'_> {
    fn search(&mut self, scope: &Scope, query: &str, opts: &SearchOptions) -> Result<Vec<Hit>> {
        let terms: Vec<String> = fts::terms(query).iter().map(|t| t.to_lowercase()).collect();
        let sql = format!(
            "SELECT n.id, n.project_id, p.name, n.path, n.saved_at, n.source, n.content
             FROM notes n JOIN projects p ON p.id = n.project_id
             WHERE n.deleted_at IS NULL AND n.project_id IN {}",
            scope.placeholders(1)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut scored: Vec<(usize, Hit)> = Vec::new();
        let rows = stmt.query_map(params_from_iter(scope.bind()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        for row in rows {
            let (id, pid, pname, path, saved_at, source, content) = row?;
            let lower = content.to_lowercase();
            let n = terms.iter().filter(|t| lower.contains(t.as_str())).count();
            if n > 0 {
                scored.push((
                    n,
                    Hit {
                        chunk_id: id,
                        note_id: id,
                        project_id: pid,
                        project: pname,
                        path,
                        heading: String::new(),
                        saved_at,
                        dated: None,
                        source,
                        superseded_by: None,
                        files: Vec::new(),
                        text: String::new(),
                        line: 1,
                        end: 0,
                        trace: Trace { score: n as f32, weight: 1.0, ..Default::default() },
                        code_changed: Vec::new(),
                        draft_modified: false,
                        parts: Vec::new(),
                    },
                ));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.note_id.cmp(&b.1.note_id)));
        Ok(scored.into_iter().take(opts.k).map(|(_, h)| h).collect())
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn coverage_matches_words_not_substrings() {
        let has = |term: &str, text: &str| ChunkWords::new(text).has(term);
        assert!(!has("port", "we support imports and reports"));
        assert!(!has("cast", "a broadcast"));
        assert!(has("collapsed", "collapse the duplicates"));
        assert!(has("reindexing", "a reindex of the store"));
        assert!(has("missing", "`embed_missing` runs at save"));
        assert!(has("rotate", "WalSegment::rotate closes it"));
        assert!(has("src/store.rs", "Files: `src/store.rs`"));
    }

    #[test]
    fn section_cue_reads_numbers_and_whole_words() {
        assert_eq!(section_cue("why did we pick int8 over q4"), Some("decision"));
        assert_eq!(section_cue("why 512 dims and not 768"), Some("decision"));
        assert_eq!(section_cue("query latency at 3619 chunks"), Some("measured"));
        assert_eq!(section_cue("search takes 40ms"), Some("measured"));
        assert_eq!(section_cue("what is the benefit of the arena"), None);
        assert_eq!(section_cue("how fast is the scan"), Some("measured"));
        assert_eq!(section_cue("what did we try instead of porter"), Some("rejected"));
        assert_eq!(section_cue("didn't work with the q4 model"), Some("rejected"));
    }

    #[test]
    fn recall_query_keeps_prose_and_drops_the_paste() {
        let p = "why does the session hello fail after sign in\n```\nlet x = foo_bar();\n```\n    at com.app.Main.run(Main.kt:42)\n  File \"x.py\", line 3\nERROR handle_frame() crypto::open_box(ctx, &key) failed=true\nplease look";
        let q = recall_query(p);
        assert!(q.contains("session hello"));
        assert!(q.contains("please look"));
        assert!(!q.contains("foo_bar") && !q.contains("Main.kt") && !q.contains("x.py") && !q.contains("open_box"));
        let long = "word ".repeat(10) + &"alpha beta gamma delta ".repeat(100);
        assert!(content_words(&recall_query(&long)).len() <= crate::limits::RECALL_QUERY_WORDS);
    }
}
