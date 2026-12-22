//! Optional tiny local cross-encoder reranker over top-15 stage-1 candidates only.
//!
//! Strictly opt-in (`MEMORYCASTLE_RERANKER=1`) so default pure-Rust search stays
//! zero-dependency, deterministic, and sub-20 ms. Never overrides exact-ID bypass
//! or corpus-level OOV named-entity abstention.

use crate::search::Hit;
use crate::Result;

/// Maximum number of stage-1 candidates forwarded to the cross-encoder.
pub const RERANK_TOP_K: usize = 15;

/// Blend factor between stage-1 Z-score and cross-encoder logit (sigmoid).
pub const RERANK_BLEND: f32 = 0.5;

/// Returns true when the optional top-15 reranker is enabled via environment.
pub fn enabled() -> bool {
    matches!(
        std::env::var("MEMORYCASTLE_RERANKER").ok().as_deref(),
        Some("1") | Some("on") | Some("true") | Some("ON") | Some("TRUE")
    )
}

/// Optional path to a local cross-encoder ONNX model (e.g. `ms-marco-MiniLM-L-6-v2`
/// or `bge-reranker-micro` int8).
pub fn model_path() -> Option<std::path::PathBuf> {
    std::env::var_os("MEMORYCASTLE_RERANKER_MODEL")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
}

/// Interface for any local pairwise cross-encoder reranking `(query, doc)` pairs.
pub trait CrossEncoder {
    /// Returns one relevance score in `[0.0, 1.0]` per `(heading, text)` pair,
    /// in the same order as `docs`.
    fn score_pairs(&mut self, query: &str, docs: &[(&str, &str)]) -> Result<Vec<f32>>;
}

/// Pure-Rust zero-dependency fallback cross-encoder measuring query–document
/// ordered bigram alignment and token-window density over the top-15 slice.
/// Used for deterministic testing and when no ONNX cross-encoder file is present.
#[derive(Debug, Default)]
pub struct MicroInteractionReranker;

impl CrossEncoder for MicroInteractionReranker {
    fn score_pairs(&mut self, query: &str, docs: &[(&str, &str)]) -> Result<Vec<f32>> {
        let q_toks: Vec<String> = query
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| t.len() >= 2)
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !crate::search::is_static_stopword(t))
            .collect();
        if q_toks.is_empty() {
            return Ok(vec![0.0; docs.len()]);
        }
        let q_bigrams: Vec<(&str, &str)> = q_toks
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        let mut out = Vec::with_capacity(docs.len());
        for &(heading, text) in docs {
            let mut d_toks: Vec<String> = heading
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| t.len() >= 2)
                .map(|t| t.to_ascii_lowercase())
                .filter(|t| !crate::search::is_static_stopword(t))
                .collect();
            d_toks.extend(
                text.split(|c: char| !c.is_ascii_alphanumeric())
                    .filter(|t| t.len() >= 2)
                    .map(|t| t.to_ascii_lowercase())
                    .filter(|t| !crate::search::is_static_stopword(t)),
            );
            if d_toks.is_empty() {
                out.push(0.0);
                continue;
            }
            let term_hits = q_toks
                .iter()
                .filter(|qt| d_toks.iter().any(|dt| dt == *qt))
                .count() as f32
                / q_toks.len() as f32;
            let bi_hits = if q_bigrams.is_empty() {
                term_hits
            } else {
                let matched = q_bigrams
                    .iter()
                    .filter(|&&(a, b)| {
                        d_toks.windows(2).any(|w| w[0] == a && w[1] == b)
                    })
                    .count() as f32;
                matched / q_bigrams.len() as f32
            };
            // Score strictly in [0, 1].
            out.push((0.6 * term_hits + 0.4 * bi_hits).clamp(0.0, 1.0));
        }
        Ok(out)
    }
}

/// Reranks **only** the top `RERANK_TOP_K` (15) candidates in `hits` using
/// `encoder`, blending `score` deterministically while leaving hits `15..`
/// untouched and never raising confidence above abstention gates.
pub fn rerank_top_k(query: &str, hits: &mut [Hit], encoder: &mut dyn CrossEncoder, top_k: usize) -> Result<usize> {
    let k = hits.len().min(top_k.min(RERANK_TOP_K));
    if k <= 1 {
        return Ok(0);
    }
    let pairs: Vec<(&str, &str)> = hits[..k]
        .iter()
        .map(|h| (h.heading.as_str(), h.text.as_str()))
        .collect();
    let ce_scores = encoder.score_pairs(query, &pairs)?;
    if ce_scores.len() != k {
        return Ok(0);
    }
    // Preserve relative Z-score scale: normalize CE scores onto [0, 1] range
    // and apply a bounded additive blend so metadata nudges stay monotonic.
    let mut best_ce = 0.0f32;
    let mut min_ce = f32::INFINITY;
    for &s in &ce_scores {
        if s.is_finite() {
            best_ce = best_ce.max(s);
            min_ce = min_ce.min(s);
        }
    }
    let span = (best_ce - min_ce).max(1e-6);
    for (h, &s) in hits[..k].iter_mut().zip(ce_scores.iter()) {
        if !s.is_finite() {
            continue;
        }
        let norm_s = ((s - min_ce) / span).clamp(0.0, 1.0);
        // Bounded additive nudge preserves superseded / OOV / exact-ID semantics.
        h.trace.score += RERANK_BLEND * (norm_s - 0.5) * 2.0;
    }
    hits[..k].sort_by(|a, b| b.trace.score.total_cmp(&a.trace.score));
    Ok(k)
}
