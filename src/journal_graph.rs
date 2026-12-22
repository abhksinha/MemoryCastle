//! Compact, project-isolated journal entity & explicit-reference graph (Stage 2–3
//! of `recommendations/graph-guided-ranking.md`).
//!
//! - Uses only real `graph::Kind` values (`0 = File`, `1 = Note`, `2 = Symbol`).
//! - Uses `notes.superseded_by IS NOT NULL` (never a nonexistent link kind).
//! - Fast path (`rerank_directed_refs`): **one indexed SQL query** fetching
//!   outgoing `kind = 1` references for the top-5 seed notes only (zero full-graph
//!   build per query, zero stale-cache invalidation bugs).
//! - Verified `trace.identifier == true` winners stay pinned in their original
//!   slot and can never be overtaken by graph-boosted candidates.
//! - Controlled by `MEMORYCASTLE_GRAPH_RANK=off|shadow|apply` (default `off`).

use crate::search::Hit;
use crate::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// Maximum linked entities retained per note (rarest first, degree before trim).
pub const MAX_ENTITIES_PER_NOTE: usize = 16;

/// Maximum distinct surviving notes considered for Stage 3 reranking.
pub const MAX_RERANK_NOTES: usize = 15;

/// Number of top surviving notes used as weighted seeds (`1 / rank`).
pub const SEED_COUNT: usize = 5;

/// Default boost weight `β` (validated in Stage 3 sweep: `+0.0016` Oct, `+0.006` blind).
pub const DEFAULT_BETA: f32 = 0.10;

/// Operating mode parsed from `MEMORYCASTLE_GRAPH_RANK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphRankMode {
    Off,
    Shadow,
    Apply,
}

impl GraphRankMode {
    pub fn from_env() -> Self {
        match std::env::var("MEMORYCASTLE_GRAPH_RANK").ok().as_deref() {
            Some("apply") | Some("on") | Some("1") => GraphRankMode::Apply,
            Some("shadow") => GraphRankMode::Shadow,
            _ => GraphRankMode::Off,
        }
    }
}

/// Diagnostic summary of proposed/applied directed-reference reranking.
#[derive(Debug, Clone, Default)]
pub struct RerankDiff {
    pub boosted_count: usize,
    pub moved_count: usize,
    pub top1_changed: bool,
    pub changes: Vec<(i64, usize, usize, f32)>, // (note_id, old_pos, new_pos, delta)
}

/// P1 fast path: fetches outgoing directed explicit note references (`kind = 1`)
/// for the top-5 seed notes in **one indexed SQL query** (active, non-superseded,
/// same-project notes only), computes bounded support `G(i)`, and returns/applies
/// proposed swaps within the first `MAX_RERANK_NOTES` (15) distinct notes while
/// pinning every `trace.identifier == true` hit in its original slot.
pub fn rerank_directed_refs(
    conn: &Connection,
    hits: &mut [Hit],
    beta: f32,
    apply: bool,
) -> Result<RerankDiff> {
    let mut diff = RerankDiff::default();
    if hits.len() <= 1 || beta == 0.0 || !beta.is_finite() {
        return Ok(diff);
    }

    // Collect first `MAX_RERANK_NOTES` distinct note representatives.
    let mut seen = HashSet::with_capacity(MAX_RERANK_NOTES);
    let mut reps: Vec<usize> = Vec::with_capacity(MAX_RERANK_NOTES);
    for (idx, h) in hits.iter().enumerate() {
        if seen.insert(h.note_id) {
            reps.push(idx);
            if reps.len() >= MAX_RERANK_NOTES {
                break;
            }
        }
    }
    if reps.len() <= 1 {
        return Ok(diff);
    }

    let seeds: Vec<(usize, i64, i64)> = reps
        .iter()
        .take(SEED_COUNT)
        .enumerate()
        .filter_map(|(r, &hi)| {
            let h = &hits[hi];
            (h.superseded_by.is_none()).then_some((r, h.note_id, h.project_id))
        })
        .collect();
    if seeds.is_empty() {
        return Ok(diff);
    }

    // Single indexed SQL query: outgoing `kind = 1` references from top-5 seeds.
    // Strict project isolation, active & non-superseded on BOTH endpoints.
    let ph = (0..seeds.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT l.note_id, n_t.id, l.project_id
         FROM links l
         JOIN notes n_s ON n_s.id = l.note_id
           AND n_s.project_id = l.project_id
           AND n_s.deleted_at IS NULL
           AND n_s.superseded_by IS NULL
         JOIN notes n_t ON n_t.project_id = l.project_id
           AND n_t.path = l.target
           AND n_t.deleted_at IS NULL
           AND n_t.superseded_by IS NULL
         WHERE l.kind = 1 AND l.note_id IN ({ph})"
    );
    let mut outgoing: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut stmt = conn.prepare_cached(&sql)?;
    let binds = seeds.iter().map(|&(_, nid, _)| rusqlite::types::Value::Integer(nid));
    let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
    })?;
    for row in rows {
        let (src, dst, _pid) = row?;
        if src != dst {
            outgoing.entry(src).or_default().insert(dst);
        }
    }
    if outgoing.is_empty() {
        return Ok(diff);
    }

    let sw_sum: f32 = (0..reps.len().min(SEED_COUNT)).map(|r| 1.0 / (r as f32 + 1.0)).sum();
    if sw_sum <= 1e-9 {
        return Ok(diff);
    }

    // Separate pinned exact-ID winners from movable non-identifier representatives.
    let mut movable: Vec<(usize, usize, i64, f32, f32)> = Vec::new(); // (slot_pos, hit_idx, nid, new_score, delta)
    for (slot_pos, &hit_idx) in reps.iter().enumerate() {
        let h = &hits[hit_idx];
        if h.trace.identifier || h.superseded_by.is_some() {
            continue;
        }
        let mut g = 0.0f32;
        for &(r, seed_nid, seed_pid) in &seeds {
            if seed_nid == h.note_id || seed_pid != h.project_id {
                continue;
            }
            if outgoing.get(&seed_nid).is_some_and(|set| set.contains(&h.note_id)) {
                let w = (1.0 / (r as f32 + 1.0)) / sw_sum;
                // L = 1.0 -> L/(1+L) = 0.5
                g += w * 0.5;
            }
        }
        let delta = if g > 0.0 {
            diff.boosted_count += 1;
            beta * g.clamp(0.0, 1.0)
        } else {
            0.0
        };
        movable.push((slot_pos, hit_idx, h.note_id, h.trace.score + delta, delta));
    }
    if diff.boosted_count == 0 || movable.len() <= 1 {
        return Ok(diff);
    }

    let target_slots: Vec<usize> = movable.iter().map(|m| m.0).collect();
    let mut sorted = movable.clone();
    sorted.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.0.cmp(&b.0)));

    for (new_idx, item) in sorted.iter().enumerate() {
        let new_slot = target_slots[new_idx];
        if new_slot != item.0 {
            diff.moved_count += 1;
            if new_slot == 0 || item.0 == 0 {
                diff.top1_changed = true;
            }
            diff.changes.push((item.2, item.0, new_slot, item.4));
        }
    }

    if apply && diff.moved_count > 0 {
        let snapshot: HashMap<usize, Hit> = target_slots
            .iter()
            .map(|&s| (s, hits[reps[s]].clone()))
            .collect();
        for (new_idx, item) in sorted.iter().enumerate() {
            let dst_hit_idx = reps[target_slots[new_idx]];
            let mut moved = snapshot[&item.0].clone();
            moved.trace.score = item.3;
            hits[dst_hit_idx] = moved;
        }
    }
    Ok(diff)
}

/// Experimental AST/scanner call-edge reranker mode (`MEMORYCASTLE_CALL_EDGE_RANK=off|shadow|apply`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEdgeRankMode {
    Off,
    Shadow,
    Apply,
}

impl CallEdgeRankMode {
    pub fn from_env() -> Self {
        match std::env::var("MEMORYCASTLE_CALL_EDGE_RANK").ok().as_deref() {
            Some("apply") | Some("on") | Some("1") => CallEdgeRankMode::Apply,
            Some("shadow") => CallEdgeRankMode::Shadow,
            _ => CallEdgeRankMode::Off,
        }
    }
}

/// Experimental default-off code call-edge signal (Section 5 of `ast-default-reindex-benchmark.md`):
/// connects top-5 seed notes to the first 15 surviving candidate notes via one verified
/// `code_calls` hop between their linked `kind = 2` symbols within the same project.
/// Pins `trace.identifier == true` winners and downweights broad symbol hubs.
pub fn rerank_code_calls(
    conn: &Connection,
    hits: &mut [Hit],
    beta: f32,
    apply: bool,
) -> Result<RerankDiff> {
    let mut diff = RerankDiff::default();
    if hits.len() <= 1 || beta == 0.0 || !beta.is_finite() {
        return Ok(diff);
    }

    let mut seen = HashSet::with_capacity(MAX_RERANK_NOTES);
    let mut reps: Vec<usize> = Vec::with_capacity(MAX_RERANK_NOTES);
    for (idx, h) in hits.iter().enumerate() {
        if seen.insert(h.note_id) {
            reps.push(idx);
            if reps.len() >= MAX_RERANK_NOTES {
                break;
            }
        }
    }
    if reps.len() <= 1 {
        return Ok(diff);
    }

    let rep_nids: Vec<i64> = reps.iter().map(|&hi| hits[hi].note_id).collect();
    let seeds: Vec<(usize, i64, i64)> = reps
        .iter()
        .take(SEED_COUNT)
        .enumerate()
        .filter_map(|(r, &hi)| {
            let h = &hits[hi];
            (h.superseded_by.is_none()).then_some((r, h.note_id, h.project_id))
        })
        .collect();
    if seeds.is_empty() {
        return Ok(diff);
    }

    // Fetch `kind = 2` symbol links for the 15 candidate notes in one indexed SQL query.
    let ph = (0..rep_nids.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    let sym_sql = format!(
        "SELECT l.note_id, l.project_id, l.target
         FROM links l
         JOIN notes n ON n.id = l.note_id
           AND n.project_id = l.project_id
           AND n.deleted_at IS NULL
           AND n.superseded_by IS NULL
         WHERE l.kind = 2 AND l.note_id IN ({ph})"
    );
    let mut note_syms: HashMap<i64, Vec<String>> = HashMap::new();
    let mut all_syms: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut sym_note_deg: HashMap<(i64, String), usize> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(&sym_sql)?;
        let binds = rep_nids.iter().map(|&nid| rusqlite::types::Value::Integer(nid));
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (nid, pid, sym) = row?;
            let short = sym.rsplit("::").next().unwrap_or(&sym).to_string();
            if short.len() < 3 {
                continue;
            }
            note_syms.entry(nid).or_default().push(short.clone());
            all_syms.entry(pid).or_default().insert(short.clone());
            *sym_note_deg.entry((pid, short)).or_insert(0) += 1;
        }
    }
    if all_syms.is_empty() {
        return Ok(diff);
    }

    // Build undirected 1-hop adjacency between project symbols present in the 15 notes.
    let mut adj: HashMap<(i64, String), HashSet<String>> = HashMap::new();
    for (pid, syms) in &all_syms {
        if syms.len() < 2 {
            continue;
        }
        let mut stmt = conn.prepare_cached(
            "SELECT caller, callee FROM code_calls WHERE project_id = ?1 AND caller != callee",
        )?;
        let rows = stmt.query_map([*pid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (caller, callee) = row?;
            if syms.contains(&caller) && syms.contains(&callee) {
                adj.entry((*pid, caller.clone())).or_default().insert(callee.clone());
                adj.entry((*pid, callee)).or_default().insert(caller);
            }
        }
    }
    if adj.is_empty() {
        return Ok(diff);
    }

    let sw_sum: f32 = (0..reps.len().min(SEED_COUNT)).map(|r| 1.0 / (r as f32 + 1.0)).sum();
    if sw_sum <= 1e-9 {
        return Ok(diff);
    }

    let mut movable: Vec<(usize, usize, i64, f32, f32)> = Vec::new();
    for (slot_pos, &hit_idx) in reps.iter().enumerate() {
        let h = &hits[hit_idx];
        if h.trace.identifier || h.superseded_by.is_some() {
            continue;
        }
        let mut g = 0.0f32;
        if let Some(c_syms) = note_syms.get(&h.note_id) {
            for &(r, seed_nid, seed_pid) in &seeds {
                if seed_nid == h.note_id || seed_pid != h.project_id {
                    continue;
                }
                let Some(s_syms) = note_syms.get(&seed_nid) else { continue };
                let mut best_hub = 0.0f32;
                for ss in s_syms {
                    if let Some(nbrs) = adj.get(&(seed_pid, ss.clone())) {
                        for cs in c_syms {
                            if nbrs.contains(cs) {
                                let deg = sym_note_deg.get(&(seed_pid, cs.clone())).copied().unwrap_or(1) as f32;
                                let hub_w = 1.0 / (2.0 + deg).ln();
                                if hub_w > best_hub {
                                    best_hub = hub_w;
                                }
                            }
                        }
                    }
                }
                if best_hub > 0.0 {
                    let w = (1.0 / (r as f32 + 1.0)) / sw_sum;
                    g += w * best_hub;
                }
            }
        }
        let delta = if g > 0.0 {
            diff.boosted_count += 1;
            beta * g.clamp(0.0, 1.0)
        } else {
            0.0
        };
        movable.push((slot_pos, hit_idx, h.note_id, h.trace.score + delta, delta));
    }
    if diff.boosted_count == 0 || movable.len() <= 1 {
        return Ok(diff);
    }

    let target_slots: Vec<usize> = movable.iter().map(|m| m.0).collect();
    let mut sorted = movable.clone();
    sorted.sort_by(|a, b| b.3.total_cmp(&a.3).then_with(|| a.0.cmp(&b.0)));

    for (new_idx, item) in sorted.iter().enumerate() {
        let new_slot = target_slots[new_idx];
        if new_slot != item.0 {
            diff.moved_count += 1;
            if new_slot == 0 || item.0 == 0 {
                diff.top1_changed = true;
            }
            diff.changes.push((item.2, item.0, new_slot, item.4));
        }
    }

    if apply && diff.moved_count > 0 {
        let snapshot: HashMap<usize, Hit> = target_slots
            .iter()
            .map(|&s| (s, hits[reps[s]].clone()))
            .collect();
        for (new_idx, item) in sorted.iter().enumerate() {
            let dst_hit_idx = reps[target_slots[new_idx]];
            let mut moved = snapshot[&item.0].clone();
            moved.trace.score = item.3;
            hits[dst_hit_idx] = moved;
        }
    }
    Ok(diff)
}

/// P4 pre-truncation candidate recovery (`MEMORYCASTLE_PRE_GRAPH_EXPAND=<K>`, default `0`):
/// from the top-8 distinct active seed notes, fetches up to `K` additional active,
/// non-superseded same-project candidate notes sharing a rare verified `implemented_by`
/// file link (`links.kind = 0` verified in `code_files`, file degree `<= 12`), returning
/// one best chunk per recovered note so `static_rerank_hits` (MaxSim + exact cosine +
/// unchanged `0.42` gate) can score them.
pub fn expand_verified_file_neighbors(
    conn: &Connection,
    hits: &mut Vec<Hit>,
    max_expand: usize,
) -> Result<usize> {
    if hits.is_empty() || max_expand == 0 {
        return Ok(0);
    }
    let mut existing_nids: HashSet<i64> = hits.iter().map(|h| h.note_id).collect();
    let mut seeds: Vec<i64> = Vec::with_capacity(8);
    let mut seen_seed: HashSet<i64> = HashSet::with_capacity(8);
    for h in hits.iter() {
        if h.superseded_by.is_none() && seen_seed.insert(h.note_id) {
            seeds.push(h.note_id);
            if seeds.len() >= 8 {
                break;
            }
        }
    }
    if seeds.is_empty() {
        return Ok(0);
    }

    let ph = (0..seeds.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    // Single indexed SQL query: verified `code_files` links (`kind = 0`), hub-suppressed (`deg <= 12`).
    // Fast scoped SQL: compute `fdeg` ONLY for files touched by the top-8 seeds
    // (avoids full-table GROUP BY over all `links` rows on every query).
    let sql = format!(
        "WITH seed_files AS (
             SELECT DISTINCT l.project_id, l.target
             FROM links l
             WHERE l.kind = 0 AND l.note_id IN ({ph})
               AND EXISTS(SELECT 1 FROM code_files cf WHERE cf.project_id = l.project_id AND cf.path = l.target)
         ),
         fdeg AS (
             SELECT l.project_id, l.target, COUNT(DISTINCT l.note_id) AS deg
             FROM links l
             JOIN seed_files sf ON sf.project_id = l.project_id AND sf.target = l.target
             WHERE l.kind = 0
             GROUP BY l.project_id, l.target
             HAVING COUNT(DISTINCT l.note_id) BETWEEN 2 AND 12
         )
         SELECT l2.note_id, n2.project_id, p.name, n2.path, n2.saved_at, n2.dated, n2.source, n2.superseded_by,
                c.id, c.heading_path, c.text, c.line, c.end_line,
                SUM(1.0 / (1.0 + fdeg.deg)) AS graph_w
         FROM fdeg
         JOIN links l2 ON l2.project_id = fdeg.project_id AND l2.target = fdeg.target AND l2.kind = 0
         JOIN notes n2 ON n2.id = l2.note_id AND n2.project_id = l2.project_id
           AND n2.deleted_at IS NULL AND n2.superseded_by IS NULL
         JOIN projects p ON p.id = n2.project_id
         JOIN chunks c ON c.note_id = n2.id AND c.ordinal = 0
         GROUP BY l2.note_id
         ORDER BY graph_w DESC, n2.saved_at DESC
         LIMIT ?{}",
        seeds.len() + 1
    );

    let mut binds: Vec<rusqlite::types::Value> = seeds.iter().map(|&id| rusqlite::types::Value::Integer(id)).collect();
    binds.push(rusqlite::types::Value::Integer((max_expand * 3) as i64));

    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, String>(10)?,
            r.get::<_, u32>(11)?,
            r.get::<_, u32>(12)?,
        ))
    })?;

    let mut added = 0usize;
    let base_score = hits.iter().map(|h| h.trace.score).fold(f32::INFINITY, f32::min).min(0.01);
    for row in rows {
        if added >= max_expand {
            break;
        }
        let (nid, pid, project, path, saved_at, dated, source, superseded_by, cid, heading, text, line, end) = row?;
        if !existing_nids.insert(nid) {
            continue;
        }
        let h = Hit {
            chunk_id: cid,
            note_id: nid,
            project_id: pid,
            project,
            path,
            heading,
            saved_at,
            dated,
            source,
            superseded_by,
            files: Vec::new(),
            text,
            line,
            end,
            trace: crate::search::Trace {
                score: base_score * 0.99,
                ..Default::default()
            },
            code_changed: Vec::new(),
            draft_modified: false,
            parts: Vec::new(),
        };
        hits.push(h);
        added += 1;
    }
    Ok(added)
}

/// Compact per-project adjacency lists for active non-superseded notes.
/// Uses `notes.superseded_by IS NOT NULL` (never a nonexistent link kind).
#[derive(Debug, Default, Clone)]
pub struct JournalGraph {
    pub note_project: HashMap<i64, i64>,
    pub note_syms: HashMap<i64, Vec<u32>>,
    pub note_files: HashMap<i64, Vec<u32>>,
    pub note_refs: HashMap<i64, Vec<i64>>,
    pub sym_degree: Vec<u32>,
    pub file_degree: Vec<u32>,
    pub superseded: HashSet<i64>,
}

impl JournalGraph {
    /// Builds the compact journal graph for `project_ids` (used for analysis/tests).
    pub fn build(conn: &Connection, project_ids: &[i64]) -> Result<Self> {
        if project_ids.is_empty() {
            return Ok(Self::default());
        }
        let ph = (0..project_ids.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
        let mut g = Self::default();
        let mut path_to_nid: HashMap<(i64, String), i64> = HashMap::new();

        {
            let sql = format!(
                "SELECT id, project_id, path, superseded_by FROM notes WHERE deleted_at IS NULL AND project_id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let binds = project_ids.iter().map(|&id| rusqlite::types::Value::Integer(id));
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
            })?;
            for row in rows {
                let (nid, pid, path, sup) = row?;
                g.note_project.insert(nid, pid);
                path_to_nid.insert((pid, path), nid);
                if sup.is_some() {
                    g.superseded.insert(nid);
                }
            }
        }

        let mut sym_intern: HashMap<(i64, String), u32> = HashMap::new();
        let mut file_intern: HashMap<(i64, String), u32> = HashMap::new();
        let mut raw_syms: HashMap<i64, HashSet<u32>> = HashMap::new();
        let mut raw_files: HashMap<i64, HashSet<u32>> = HashMap::new();
        let mut raw_refs: HashMap<i64, HashSet<i64>> = HashMap::new();

        {
            let sql = format!(
                "SELECT l.note_id, l.project_id, l.kind, l.target
                 FROM links l
                 JOIN notes n ON n.id = l.note_id AND n.deleted_at IS NULL
                 WHERE l.project_id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let binds = project_ids.iter().map(|&id| rusqlite::types::Value::Integer(id));
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
            })?;
            for row in rows {
                let (nid, pid, kind, target) = row?;
                if g.note_project.get(&nid) != Some(&pid) {
                    continue;
                }
                match kind {
                    0 => {
                        let id = *file_intern.entry((pid, target)).or_insert_with(|| {
                            let next = g.file_degree.len() as u32;
                            g.file_degree.push(0);
                            next
                        });
                        raw_files.entry(nid).or_default().insert(id);
                    }
                    1 => {
                        if let Some(&tnid) = path_to_nid.get(&(pid, target)) {
                            if tnid != nid {
                                raw_refs.entry(nid).or_default().insert(tnid);
                            }
                        }
                    }
                    2 => {
                        let id = *sym_intern.entry((pid, target.to_ascii_lowercase())).or_insert_with(|| {
                            let next = g.sym_degree.len() as u32;
                            g.sym_degree.push(0);
                            next
                        });
                        raw_syms.entry(nid).or_default().insert(id);
                    }
                    _ => {}
                }
            }
        }

        for (&nid, set) in &raw_syms {
            if g.superseded.contains(&nid) { continue; }
            for &eid in set { g.sym_degree[eid as usize] += 1; }
        }
        for (&nid, set) in &raw_files {
            if g.superseded.contains(&nid) { continue; }
            for &eid in set { g.file_degree[eid as usize] += 1; }
        }

        for (nid, set) in raw_syms {
            let mut v: Vec<u32> = set.into_iter().collect();
            v.sort_by_key(|&id| (g.sym_degree[id as usize], id));
            v.truncate(MAX_ENTITIES_PER_NOTE);
            v.sort_unstable();
            g.note_syms.insert(nid, v);
        }
        for (nid, set) in raw_files {
            let mut v: Vec<u32> = set.into_iter().collect();
            v.sort_by_key(|&id| (g.file_degree[id as usize], id));
            v.truncate(MAX_ENTITIES_PER_NOTE);
            v.sort_unstable();
            g.note_files.insert(nid, v);
        }
        for (nid, set) in raw_refs {
            let mut v: Vec<i64> = set.into_iter().collect();
            v.sort_unstable();
            g.note_refs.insert(nid, v);
        }
        Ok(g)
    }

    #[inline]
    fn adamic_adar_sorted(a: &[u32], b: &[u32], degrees: &[u32]) -> f32 {
        let (mut i, mut j) = (0usize, 0usize);
        let mut sum = 0.0f32;
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    let deg = degrees.get(a[i] as usize).copied().unwrap_or(0);
                    if deg >= 2 { sum += 1.0 / (deg as f32).ln(); }
                    i += 1; j += 1;
                }
            }
        }
        sum
    }

    /// Directed support `L(cand, seed)`; strictly `0.0` across projects, for
    /// self-pairs, or when either note is superseded via `notes.superseded_by`.
    pub fn pair_support(&self, cand_nid: i64, seed_nid: i64, include_entities: bool) -> f32 {
        if cand_nid == seed_nid || self.superseded.contains(&cand_nid) || self.superseded.contains(&seed_nid) {
            return 0.0;
        }
        let pc = self.note_project.get(&cand_nid);
        let ps = self.note_project.get(&seed_nid);
        if pc.is_none() || pc != ps {
            return 0.0;
        }
        let ref_hit = self
            .note_refs
            .get(&seed_nid)
            .is_some_and(|v| v.binary_search(&cand_nid).is_ok());
        let mut l = if ref_hit { 1.0f32 } else { 0.0f32 };
        if include_entities {
            if let (Some(cs), Some(ss)) = (self.note_syms.get(&cand_nid), self.note_syms.get(&seed_nid)) {
                l += Self::adamic_adar_sorted(cs, ss, &self.sym_degree);
            }
            if let (Some(cf), Some(sf)) = (self.note_files.get(&cand_nid), self.note_files.get(&seed_nid)) {
                l += 0.5 * Self::adamic_adar_sorted(cf, sf, &self.file_degree);
            }
        }
        l
    }

    pub fn seed_support(&self, cand_nid: i64, seeds: &[i64], include_entities: bool) -> f32 {
        if seeds.is_empty() { return 0.0; }
        let sw_sum: f32 = (0..seeds.len()).map(|r| 1.0 / (r as f32 + 1.0)).sum();
        if sw_sum <= 1e-9 { return 0.0; }
        let mut g = 0.0f32;
        for (r, &sn) in seeds.iter().enumerate() {
            if sn == cand_nid { continue; }
            let l = self.pair_support(cand_nid, sn, include_entities);
            if l > 0.0 && l.is_finite() {
                g += ((1.0 / (r as f32 + 1.0)) / sw_sum) * (l / (1.0 + l));
            }
        }
        g.clamp(0.0, 1.0)
    }

    /// Reranks up to `MAX_RERANK_NOTES` (15) distinct note representatives while
    /// **pinning every `trace.identifier == true` hit** so no candidate overtakes it.
    pub fn rerank_hits(&self, hits: &mut [Hit], beta: f32, include_entities: bool) -> usize {
        if hits.len() <= 1 || beta == 0.0 || !beta.is_finite() {
            return 0;
        }
        let mut seen = HashSet::with_capacity(MAX_RERANK_NOTES);
        let mut reps: Vec<usize> = Vec::with_capacity(MAX_RERANK_NOTES);
        for (idx, h) in hits.iter().enumerate() {
            if seen.insert(h.note_id) {
                reps.push(idx);
                if reps.len() >= MAX_RERANK_NOTES { break; }
            }
        }
        if reps.len() <= 1 { return 0; }
        let seeds: Vec<i64> = reps.iter().take(SEED_COUNT).map(|&i| hits[i].note_id).collect();
        let mut movable: Vec<(usize, f32, usize)> = Vec::new(); // (slot, new_score, orig_pos)
        let mut boosted = 0usize;
        for (slot, &hit_idx) in reps.iter().enumerate() {
            let h = &hits[hit_idx];
            if h.trace.identifier || h.superseded_by.is_some() {
                continue;
            }
            let g = self.seed_support(h.note_id, &seeds, include_entities);
            let delta = if g > 0.0 { boosted += 1; beta * g } else { 0.0 };
            movable.push((slot, h.trace.score + delta, slot));
        }
        if boosted == 0 || movable.len() <= 1 { return 0; }
        let target_slots: Vec<usize> = movable.iter().map(|m| m.0).collect();
        let mut sorted = movable;
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        let snapshot: HashMap<usize, Hit> = target_slots.iter().map(|&s| (s, hits[reps[s]].clone())).collect();
        for (new_idx, &(orig_slot, new_score, _)) in sorted.iter().enumerate() {
            let mut moved = snapshot[&orig_slot].clone();
            moved.trace.score = new_score;
            hits[reps[target_slots[new_idx]]] = moved;
        }
        boosted
    }
}
