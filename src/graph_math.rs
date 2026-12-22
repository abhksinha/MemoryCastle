//! Graph mathematics layer (P0.1 → P1.4):
//! - P0.1: Directed typed multigraph & weighted quotient graph (`S^T A_r S`)
//! - P0.2: Typed projections with separate importance, confidence, relevance
//! - P0.3: Deterministic CPM/Leiden-style communities & Jaccard stability matching
//! - P1.2: Local residual-push Personalized PageRank (forward & reverse)
//! - P1.3: Budgeted submodular evidence selection (greedy & exhaustive)
//! - P1.4: Delta-based incremental quotient updates (`(G \ Δ^-) ∪ Δ^+`)

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

// ---------------------------------------------------------------------------
// P0.2 — Typed Projections & Calibrated Weights
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Projection {
    Execution,
    Architecture,
    Ownership,
    EngineeringMemory,
    Discovery,
}

impl Projection {
    /// Whether an edge of `kind` and `evidence` is eligible in this projection.
    /// Strict separation: mentions, imports, and containment NEVER enter `Execution`.
    pub fn allows(self, kind: &str, evidence: &str) -> bool {
        match self {
            Projection::Execution => {
                matches!(kind, "calls" | "call" | "dispatch" | "spawn" | "queue" | "callback" | "handoff")
                    && !matches!(evidence, "mention" | "journal_only" | "containment" | "import")
            }
            Projection::Architecture => {
                matches!(kind, "calls" | "call" | "dispatch" | "spawn" | "queue" | "imports" | "import" | "implements" | "note" | "channel" | "shared_type")
            }
            Projection::Ownership => {
                matches!(kind, "borrow" | "borrow_mut" | "move" | "shared_clone" | "deep_copy" | "copy_into_dest" | "encode" | "release" | "retain" | "allocate")
            }
            Projection::EngineeringMemory => {
                matches!(kind, "note" | "invariant" | "decision" | "rejected" | "measured" | "test" | "supersedes" | "contradicts" | "refines" | "depends_on")
            }
            Projection::Discovery => {
                !matches!(evidence, "unlabeled_inference")
            }
        }
    }

    /// Initial hypothesis prior weight for a relation kind in Discovery/Architecture.
    /// Never interpret as a measured probability.
    pub fn prior_weight(self, kind: &str, evidence: &str) -> f64 {
        if evidence == "compiler_resolved" && matches!(kind, "calls" | "call" | "dispatch") {
            return 1.0;
        }
        match kind {
            "calls" | "call" | "dispatch" | "spawn" | "queue" | "handoff" => {
                if evidence == "syntax_derived" { 0.8 } else { 1.0 }
            }
            "implements" => 0.95,
            "imports" | "import" => 0.35,
            "mentions" | "mention" => 0.05,
            "in" | "contains" => 0.25,
            _ => 0.6,
        }
    }
}

/// Saturating weight transform for repeated links while keeping raw count intact.
#[inline]
pub fn saturate_log(raw_count: f64) -> f64 {
    (1.0 + raw_count.max(0.0)).ln()
}

// ---------------------------------------------------------------------------
// P0.1 — Directed Typed Multigraph & Weighted Quotient Graph
// ---------------------------------------------------------------------------

/// A single directed, typed, provenance-carrying edge in the multigraph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiEdge {
    pub id: u64,
    pub src: u32,
    pub dst: u32,
    pub kind: String,
    pub evidence: String,
    pub span: String,
    pub weight: f64,
    pub confidence: f64,
}

impl MultiEdge {
    /// Deduplication key so repeated extraction of the exact same evidence is
    /// counted once while parallel call sites remain distinct.
    fn dedup_key(&self) -> (u32, u32, &str, &str, &str) {
        (self.src, self.dst, self.kind.as_str(), self.evidence.as_str(), self.span.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BucketKey {
    pub src_comm: u32,
    pub dst_comm: u32,
    pub kind: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotientBucket {
    pub src_comm: u32,
    pub dst_comm: u32,
    pub kind: String,
    pub evidence: String,
    pub count: usize,
    pub weight: f64,
    pub saturated_weight: f64,
    pub internal: bool,
    pub sample_refs: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuotientGraph {
    pub schema_version: u32,
    pub projection: String,
    pub eligible_edges: usize,
    pub duplicate_edges_dropped: usize,
    pub internal_edges: usize,
    pub external_edges: usize,
    pub total_weight: f64,
    pub internal_weight: f64,
    pub external_weight: f64,
    pub distinct_directed_pairs: usize,
    pub distinct_unordered_pairs: usize,
    pub communities: Vec<u32>,
    pub buckets: Vec<QuotientBucket>,
}

impl QuotientGraph {
    /// Verify the conservation invariant: internal + external == eligible (count & weight).
    pub fn check_conservation(&self, tol: f64) -> bool {
        let count_ok = self.internal_edges + self.external_edges == self.eligible_edges;
        let bucket_count: usize = self.buckets.iter().map(|b| b.count).sum();
        let bucket_weight: f64 = self.buckets.iter().map(|b| b.weight).sum();
        let weight_ok = (self.internal_weight + self.external_weight - self.total_weight).abs() <= tol
            && (bucket_weight - self.total_weight).abs() <= tol;
        count_ok && bucket_count == self.eligible_edges && weight_ok
    }

    /// Count distinct unordered cross-community pairs covered by this quotient.
    pub fn unordered_pairs(&self) -> BTreeSet<(u32, u32)> {
        self.buckets
            .iter()
            .filter(|b| !b.internal)
            .map(|b| if b.src_comm < b.dst_comm { (b.src_comm, b.dst_comm) } else { (b.dst_comm, b.src_comm) })
            .collect()
    }
}

const MAX_BUCKET_REFS: usize = 5;

/// Build a weighted directed typed quotient graph in one `O(V + E)` pass.
/// Computes `W^(r)_{ij} = sum_{e=(u,v) in E_r} 1[C(u)=i] 1[C(v)=j] w_e` without
/// allocating dense matrices.
pub fn build_quotient(
    node_community: &[u32],
    edges: &[MultiEdge],
    projection: Projection,
) -> QuotientGraph {
    let mut seen: HashSet<(u32, u32, &str, &str, &str)> = HashSet::new();
    let mut map: BTreeMap<BucketKey, QuotientBucket> = BTreeMap::new();
    let mut comms: BTreeSet<u32> = node_community.iter().copied().collect();

    let mut eligible_edges = 0usize;
    let mut duplicate_edges_dropped = 0usize;
    let mut internal_edges = 0usize;
    let mut external_edges = 0usize;
    let mut total_weight = 0.0f64;
    let mut internal_weight = 0.0f64;
    let mut external_weight = 0.0f64;

    for e in edges {
        if !projection.allows(&e.kind, &e.evidence) {
            continue;
        }
        let Some(&cu) = node_community.get(e.src as usize) else { continue };
        let Some(&cv) = node_community.get(e.dst as usize) else { continue };
        if !seen.insert(e.dedup_key()) {
            duplicate_edges_dropped += 1;
            continue;
        }
        comms.insert(cu);
        comms.insert(cv);

        eligible_edges += 1;
        total_weight += e.weight;
        let is_internal = cu == cv;
        if is_internal {
            internal_edges += 1;
            internal_weight += e.weight;
        } else {
            external_edges += 1;
            external_weight += e.weight;
        }

        let key = BucketKey {
            src_comm: cu,
            dst_comm: cv,
            kind: e.kind.clone(),
            evidence: e.evidence.clone(),
        };
        let b = map.entry(key).or_insert_with(|| QuotientBucket {
            src_comm: cu,
            dst_comm: cv,
            kind: e.kind.clone(),
            evidence: e.evidence.clone(),
            count: 0,
            weight: 0.0,
            saturated_weight: 0.0,
            internal: is_internal,
            sample_refs: Vec::new(),
        });
        b.count += 1;
        b.weight += e.weight;
        if !e.span.is_empty() && !b.sample_refs.contains(&e.span) {
            b.sample_refs.push(e.span.clone());
            b.sample_refs.sort();
            b.sample_refs.truncate(MAX_BUCKET_REFS);
        }
    }

    let mut directed_pairs: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut unordered_pairs: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut buckets: Vec<QuotientBucket> = Vec::with_capacity(map.len());
    for (_, mut b) in map {
        b.sample_refs.sort();
        b.saturated_weight = saturate_log(b.count as f64);
        if !b.internal {
            directed_pairs.insert((b.src_comm, b.dst_comm));
            let pair = if b.src_comm < b.dst_comm { (b.src_comm, b.dst_comm) } else { (b.dst_comm, b.src_comm) };
            unordered_pairs.insert(pair);
        }
        buckets.push(b);
    }

    QuotientGraph {
        schema_version: 1,
        projection: format!("{projection:?}").to_ascii_lowercase(),
        eligible_edges,
        duplicate_edges_dropped,
        internal_edges,
        external_edges,
        total_weight,
        internal_weight,
        external_weight,
        distinct_directed_pairs: directed_pairs.len(),
        distinct_unordered_pairs: unordered_pairs.len(),
        communities: comms.into_iter().collect(),
        buckets,
    }
}

/// Measure how many distinct unordered cross-community pairs a hub-only filter
/// conceals compared with the full quotient graph.
pub fn hub_filter_coverage(node_community: &[u32], node_degree: &[usize], edges: &[MultiEdge], projection: Projection) -> (usize, usize) {
    let mut hubs: HashMap<u32, u32> = HashMap::new();
    for (i, &c) in node_community.iter().enumerate() {
        let deg = node_degree.get(i).copied().unwrap_or(0);
        match hubs.get(&c) {
            None => { hubs.insert(c, i as u32); }
            Some(&prev) if deg > node_degree.get(prev as usize).copied().unwrap_or(0) => {
                hubs.insert(c, i as u32);
            }
            _ => {}
        }
    }
    let visible: HashSet<u32> = hubs.values().copied().collect();
    let mut all_pairs: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut kept_pairs: BTreeSet<(u32, u32)> = BTreeSet::new();
    for e in edges {
        if !projection.allows(&e.kind, &e.evidence) {
            continue;
        }
        let Some(&cu) = node_community.get(e.src as usize) else { continue };
        let Some(&cv) = node_community.get(e.dst as usize) else { continue };
        if cu == cv {
            continue;
        }
        let pair = if cu < cv { (cu, cv) } else { (cv, cu) };
        all_pairs.insert(pair);
        if visible.contains(&e.src) && visible.contains(&e.dst) {
            kept_pairs.insert(pair);
        }
    }
    (all_pairs.len(), kept_pairs.len())
}

// ---------------------------------------------------------------------------
// P0.3 — Deterministic CPM / Leiden-style Community Detection & Jaccard Match
// ---------------------------------------------------------------------------

/// Constant Potts Model objective:
/// `Q = sum_C (W_internal(C) - gamma * |C| * (|C| - 1) / 2)`.
pub fn cpm_score(n_nodes: usize, community: &[u32], undirected_edges: &[(u32, u32, f64)], gamma: f64) -> f64 {
    let mut sizes: HashMap<u32, usize> = HashMap::new();
    for &c in community.iter().take(n_nodes) {
        *sizes.entry(c).or_insert(0) += 1;
    }
    let mut w_int = 0.0f64;
    for &(u, v, w) in undirected_edges {
        if u == v {
            continue;
        }
        if community.get(u as usize) == community.get(v as usize) {
            w_int += w;
        }
    }
    let penalty: f64 = sizes.values().map(|&sz| gamma * (sz as f64) * (sz.saturating_sub(1) as f64) * 0.5).sum();
    w_int - penalty
}

/// Deterministic Leiden-style CPM community detection on an undirected weighted graph.
/// Returns a normalized community ID vector (0..k) and the final CPM score.
pub fn detect_communities_cpm(
    n_nodes: usize,
    edges: &[(u32, u32, f64)],
    gamma: f64,
    seed: u64,
    max_iters: usize,
) -> (Vec<u32>, f64) {
    if n_nodes == 0 {
        return (Vec::new(), 0.0);
    }
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n_nodes];
    for &(u, v, w) in edges {
        let (a, b) = (u as usize, v as usize);
        if a < n_nodes && b < n_nodes && a != b && w > 0.0 {
            adj[a].push((b, w));
            adj[b].push((a, w));
        }
    }

    // Start with singletons; deterministic visit order derived from `seed`.
    let mut comm: Vec<u32> = (0..n_nodes as u32).collect();
    let mut size: Vec<usize> = vec![1; n_nodes];
    let mut order: Vec<usize> = (0..n_nodes).collect();
    let mut rng = seed.wrapping_add(0x9e3779b97f4a7c15);
    for i in (1..n_nodes).rev() {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let j = (rng as usize) % (i + 1);
        order.swap(i, j);
    }

    for _ in 0..max_iters {
        let mut moved = false;
        for &u in &order {
            let cu = comm[u] as usize;
            let mut weights_to: BTreeMap<usize, f64> = BTreeMap::new();
            for &(v, w) in &adj[u] {
                *weights_to.entry(comm[v] as usize).or_insert(0.0) += w;
            }
            let w_cur = weights_to.get(&cu).copied().unwrap_or(0.0);
            let loss_remove = w_cur - gamma * (size[cu].saturating_sub(1) as f64);

            let mut best_c = cu;
            let mut best_gain = 1e-12f64;
            for (cand, w_cand) in weights_to {
                if cand == cu {
                    continue;
                }
                let gain = (w_cand - gamma * (size[cand] as f64)) - loss_remove;
                if gain > best_gain || ((gain - best_gain).abs() <= 1e-12 && cand < best_c) {
                    best_gain = gain;
                    best_c = cand;
                }
            }
            if best_c != cu {
                size[cu] -= 1;
                size[best_c] += 1;
                comm[u] = best_c as u32;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }

    // Normalize community IDs deterministically by first member index.
    let mut remap: HashMap<u32, u32> = HashMap::new();
    let mut next_id = 0u32;
    for c in &mut comm {
        let id = *remap.entry(*c).or_insert_with(|| {
            let x = next_id;
            next_id += 1;
            x
        });
        *c = id;
    }
    let score = cpm_score(n_nodes, &comm, edges, gamma);
    (comm, score)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityMatch {
    pub old_id: u32,
    pub new_id: u32,
    pub jaccard: f64,
}

/// Match old and new community partitions via Jaccard similarity `|A∩B|/|A∪B|`.
/// Returns one-to-one matches sorted by descending overlap.
pub fn match_communities_jaccard(old_comm: &[u32], new_comm: &[u32]) -> Vec<CommunityMatch> {
    let mut old_sets: BTreeMap<u32, BTreeSet<usize>> = BTreeMap::new();
    let mut new_sets: BTreeMap<u32, BTreeSet<usize>> = BTreeMap::new();
    for (i, &c) in old_comm.iter().enumerate() {
        old_sets.entry(c).or_default().insert(i);
    }
    for (i, &c) in new_comm.iter().enumerate() {
        new_sets.entry(c).or_default().insert(i);
    }
    let mut pairs = Vec::new();
    for (&oid, os) in &old_sets {
        for (&nid, ns) in &new_sets {
            let inter = os.intersection(ns).count();
            if inter == 0 {
                continue;
            }
            let union = os.len() + ns.len() - inter;
            pairs.push(CommunityMatch {
                old_id: oid,
                new_id: nid,
                jaccard: inter as f64 / union as f64,
            });
        }
    }
    pairs.sort_by(|a, b| b.jaccard.total_cmp(&a.jaccard).then(a.old_id.cmp(&b.old_id)).then(a.new_id.cmp(&b.new_id)));
    let mut used_old = HashSet::new();
    let mut used_new = HashSet::new();
    let mut out = Vec::new();
    for p in pairs {
        if used_old.insert(p.old_id) && used_new.insert(p.new_id) {
            out.push(p);
        }
    }
    out
}

/// Pick distinctive representative labels for a community, downweighting generic hubs.
pub fn distinctive_labels(names_with_degree: &[(&str, usize)], max_labels: usize) -> Vec<String> {
    const GENERIC: &[&str] = &["new", "default", "run", "main", "store", "get", "set", "from", "into", "len", "is_empty", "clone", "fmt"];
    let mut ranked: Vec<(&str, usize, bool)> = names_with_degree
        .iter()
        .map(|&(name, deg)| {
            let low = name.to_ascii_lowercase();
            let is_gen = GENERIC.contains(&low.as_str()) || name.len() <= 2;
            (name, deg, is_gen)
        })
        .collect();
    ranked.sort_by(|a, b| a.2.cmp(&b.2).then(b.1.cmp(&a.1)).then(a.0.cmp(b.0)));
    ranked.into_iter().take(max_labels).map(|(n, _, _)| n.to_string()).collect()
}

// ---------------------------------------------------------------------------
// P1.2 — Local Residual-Push Personalized PageRank
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PprResult {
    pub scores: BTreeMap<u32, f64>,
    pub residual_mass: f64,
    pub pushes: usize,
    pub stopped_reason: &'static str,
}

/// Local residual-push approximation of `r = (1-α)s + α P^T r`.
/// Returns dangling-node mass to `s`. Supports forward or reverse adjacency.
pub fn ppr_push(
    adj: &HashMap<u32, Vec<(u32, f64)>>,
    seeds: &[(u32, f64)],
    alpha: f64,
    eps: f64,
    max_pushes: usize,
) -> PprResult {
    let seed_sum: f64 = seeds.iter().map(|(_, w)| w.max(0.0)).sum();
    if seed_sum <= 0.0 || seeds.is_empty() {
        return PprResult { scores: BTreeMap::new(), residual_mass: 0.0, pushes: 0, stopped_reason: "empty_seeds" };
    }
    let norm_seeds: Vec<(u32, f64)> = seeds.iter().map(|&(u, w)| (u, w.max(0.0) / seed_sum)).collect();

    let mut estimate: BTreeMap<u32, f64> = BTreeMap::new();
    let mut residual: HashMap<u32, f64> = HashMap::new();
    let mut queue: std::collections::VecDeque<u32> = std::collections::VecDeque::new();
    let mut in_queue: HashSet<u32> = HashSet::new();

    for &(u, w) in &norm_seeds {
        *residual.entry(u).or_insert(0.0) += w;
        if in_queue.insert(u) {
            queue.push_back(u);
        }
    }

    let mut pushes = 0usize;
    let mut stopped_reason = "converged";
    while let Some(u) = queue.pop_front() {
        in_queue.remove(&u);
        let ru = residual.get(&u).copied().unwrap_or(0.0);
        if ru <= eps {
            continue;
        }
        if pushes >= max_pushes {
            stopped_reason = "max_pushes";
            break;
        }
        pushes += 1;
        residual.insert(u, 0.0);
        *estimate.entry(u).or_insert(0.0) += (1.0 - alpha) * ru;

        let out = adj.get(&u);
        let w_sum: f64 = out.map(|v| v.iter().map(|(_, w)| w.max(0.0)).sum()).unwrap_or(0.0);
        if w_sum <= 0.0 {
            // Dangling node: return continuation mass to seed distribution.
            for &(s, sw) in &norm_seeds {
                let add = alpha * ru * sw;
                let nr = residual.entry(s).or_insert(0.0);
                *nr += add;
                if *nr > eps && in_queue.insert(s) {
                    queue.push_back(s);
                }
            }
        } else if let Some(neighbors) = out {
            for &(v, w) in neighbors {
                if w <= 0.0 {
                    continue;
                }
                let add = alpha * ru * (w / w_sum);
                let nr = residual.entry(v).or_insert(0.0);
                *nr += add;
                if *nr > eps && in_queue.insert(v) {
                    queue.push_back(v);
                }
            }
        }
    }

    let residual_mass: f64 = residual.values().sum();
    PprResult { scores: estimate, residual_mass, pushes, stopped_reason }
}

/// Compact Compressed-Sparse-Row (CSR) graph representation packed for L1/L2
/// cache locality on large monorepos (no `HashMap` lookups or `String` hashing
/// inside traversal/PPR loops).
///
/// Edge metadata bit layout in `flags`:
/// - bits `0..=3`: edge kind (`0` = call, `1` = spawn, `2` = queue, `3` = import, `4` = contains)
/// - bit `4`: reverse edge (`1 << 4`)
/// - bit `5`: compiler/SCIP/LSP verified edge (`1 << 5`)
#[derive(Debug, Clone, Default)]
pub struct CsrGraph {
    pub num_nodes: u32,
    pub offsets: Vec<u32>,
    pub targets: Vec<u32>,
    pub weights: Vec<f32>,
    pub flags: Vec<u8>,
}

impl CsrGraph {
    pub const FLAG_REVERSE: u8 = 1 << 4;
    pub const FLAG_COMPILER: u8 = 1 << 5;

    /// Build a CSR graph from `(src, dst, weight, flags)` edges with nodes `0..num_nodes`.
    pub fn from_edges(num_nodes: u32, edges: &[(u32, u32, f32, u8)]) -> Self {
        let n = num_nodes as usize;
        let mut deg = vec![0u32; n];
        for &(u, v, _, _) in edges {
            if (u as usize) < n && (v as usize) < n {
                deg[u as usize] += 1;
            }
        }
        let mut offsets = vec![0u32; n + 1];
        for i in 0..n {
            offsets[i + 1] = offsets[i] + deg[i];
        }
        let m = offsets[n] as usize;
        let mut targets = vec![0u32; m];
        let mut weights = vec![0.0f32; m];
        let mut flags = vec![0u8; m];
        let mut cursor = offsets[..n].to_vec();
        for &(u, v, w, f) in edges {
            if (u as usize) < n && (v as usize) < n {
                let idx = cursor[u as usize] as usize;
                targets[idx] = v;
                weights[idx] = w;
                flags[idx] = f;
                cursor[u as usize] += 1;
            }
        }
        Self { num_nodes, offsets, targets, weights, flags }
    }

    #[inline]
    pub fn neighbors(&self, u: u32) -> (&[u32], &[f32], &[u8]) {
        let i = u as usize;
        if i >= self.num_nodes as usize {
            return (&[], &[], &[]);
        }
        let s = self.offsets[i] as usize;
        let e = self.offsets[i + 1] as usize;
        (&self.targets[s..e], &self.weights[s..e], &self.flags[s..e])
    }

    /// Approximate heap footprint in bytes (useful for memory budgeting/benchmarks).
    pub fn byte_size(&self) -> usize {
        self.offsets.len() * 4 + self.targets.len() * 4 + self.weights.len() * 4 + self.flags.len()
    }
}

/// Zero-`HashMap` residual-push Personalized PageRank over a flat `CsrGraph`.
/// All hot state (`estimate`, `residual`, `in_queue`) lives in contiguous `Vec`s
/// indexed by `u32` node ID for L1/L2 cache efficiency.
pub fn ppr_push_csr(
    g: &CsrGraph,
    seeds: &[(u32, f64)],
    alpha: f64,
    eps: f64,
    max_pushes: usize,
) -> PprResult {
    let n = g.num_nodes as usize;
    let seed_sum: f64 = seeds.iter().filter(|(u, _)| (*u as usize) < n).map(|(_, w)| w.max(0.0)).sum();
    if n == 0 || seed_sum <= 0.0 || seeds.is_empty() {
        return PprResult { scores: BTreeMap::new(), residual_mass: 0.0, pushes: 0, stopped_reason: "empty_seeds" };
    }
    let norm_seeds: Vec<(u32, f64)> = seeds
        .iter()
        .filter(|(u, _)| (*u as usize) < n)
        .map(|&(u, w)| (u, w.max(0.0) / seed_sum))
        .collect();

    let mut estimate = vec![0.0f64; n];
    let mut residual = vec![0.0f64; n];
    let mut in_queue = vec![false; n];
    let mut queue: std::collections::VecDeque<u32> = std::collections::VecDeque::new();

    for &(u, w) in &norm_seeds {
        let ui = u as usize;
        residual[ui] += w;
        if !in_queue[ui] {
            in_queue[ui] = true;
            queue.push_back(u);
        }
    }

    let mut pushes = 0usize;
    let mut stopped_reason = "converged";
    while let Some(u) = queue.pop_front() {
        let ui = u as usize;
        in_queue[ui] = false;
        let ru = residual[ui];
        if ru <= eps {
            continue;
        }
        if pushes >= max_pushes {
            stopped_reason = "max_pushes";
            break;
        }
        pushes += 1;
        residual[ui] = 0.0;
        estimate[ui] += (1.0 - alpha) * ru;

        let (nbrs, wts, _fl) = g.neighbors(u);
        let w_sum: f64 = wts.iter().map(|&w| (w as f64).max(0.0)).sum();
        if w_sum <= 0.0 {
            for &(s, sw) in &norm_seeds {
                let si = s as usize;
                residual[si] += alpha * ru * sw;
                if residual[si] > eps && !in_queue[si] {
                    in_queue[si] = true;
                    queue.push_back(s);
                }
            }
        } else {
            let inv = 1.0 / w_sum;
            for (&v, &w) in nbrs.iter().zip(wts.iter()) {
                let wf = w as f64;
                if wf <= 0.0 {
                    continue;
                }
                let vi = v as usize;
                residual[vi] += alpha * ru * (wf * inv);
                if residual[vi] > eps && !in_queue[vi] {
                    in_queue[vi] = true;
                    queue.push_back(v);
                }
            }
        }
    }

    let mut scores = BTreeMap::new();
    for (i, &val) in estimate.iter().enumerate() {
        if val > 0.0 {
            scores.insert(i as u32, val);
        }
    }
    let residual_mass: f64 = residual.iter().sum();
    PprResult { scores, residual_mass, pushes, stopped_reason }
}

/// Exact power-iteration Personalized PageRank for small-graph validation.
pub fn ppr_exact(
    nodes: &[u32],
    adj: &HashMap<u32, Vec<(u32, f64)>>,
    seeds: &[(u32, f64)],
    alpha: f64,
    iters: usize,
) -> BTreeMap<u32, f64> {
    let seed_sum: f64 = seeds.iter().map(|(_, w)| w.max(0.0)).sum();
    let mut s_map: HashMap<u32, f64> = HashMap::new();
    for &(u, w) in seeds {
        if seed_sum > 0.0 {
            *s_map.entry(u).or_insert(0.0) += w.max(0.0) / seed_sum;
        }
    }
    let mut r: BTreeMap<u32, f64> = nodes.iter().map(|&u| (u, s_map.get(&u).copied().unwrap_or(0.0))).collect();
    for _ in 0..iters {
        let mut next: BTreeMap<u32, f64> = nodes.iter().map(|&u| (u, (1.0 - alpha) * s_map.get(&u).copied().unwrap_or(0.0))).collect();
        let mut dangling = 0.0f64;
        for &u in nodes {
            let ru = r.get(&u).copied().unwrap_or(0.0);
            let out = adj.get(&u);
            let w_sum: f64 = out.map(|v| v.iter().map(|(_, w)| w.max(0.0)).sum()).unwrap_or(0.0);
            if w_sum <= 0.0 {
                dangling += ru;
            } else if let Some(neighbors) = out {
                for &(v, w) in neighbors {
                    if w > 0.0 {
                        *next.entry(v).or_insert(0.0) += alpha * ru * (w / w_sum);
                    }
                }
            }
        }
        if dangling > 0.0 {
            for (&s, &sw) in &s_map {
                *next.entry(s).or_insert(0.0) += alpha * dangling * sw;
            }
        }
        r = next;
    }
    r
}

// ---------------------------------------------------------------------------
// P1.3 — Budgeted Submodular Evidence Selection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactCandidate {
    pub id: String,
    pub tokens: usize,
    pub mandatory: bool,
    pub citation: String,
    pub citation_tokens: usize,
    /// Coverage offered per requirement index `j`: `q_{fj} in [0, 1]`.
    pub coverage: Vec<f64>,
}

/// Diminishing-returns weighted coverage utility:
/// `U(S) = sum_j a_j * max_{f in S} q_{fj}`.
pub fn coverage_utility(req_weights: &[f64], facts: &[FactCandidate], selected: &[usize]) -> f64 {
    let mut sum = 0.0;
    for (j, &aj) in req_weights.iter().enumerate() {
        let mut best = 0.0f64;
        for &idx in selected {
            let q = facts[idx].coverage.get(j).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            if q > best {
                best = q;
            }
        }
        sum += aj.max(0.0) * best;
    }
    sum
}

/// Greedy marginal-utility-per-token selection under `budget`.
/// Mandatory facts are always reserved first; shared citations are counted once.
pub fn select_budgeted_coverage(
    req_weights: &[f64],
    facts: &[FactCandidate],
    budget: usize,
) -> (Vec<usize>, usize, f64) {
    let mut selected: Vec<usize> = Vec::new();
    let mut used_cites: HashSet<&str> = HashSet::new();
    let mut spent = 0usize;

    // 1. Reserve mandatory facts unconditionally (bundle safety).
    for (i, f) in facts.iter().enumerate() {
        if f.mandatory {
            selected.push(i);
            spent += f.tokens;
            if !f.citation.is_empty() && used_cites.insert(f.citation.as_str()) {
                spent += f.citation_tokens;
            }
        }
    }

    // 2. Greedy marginal gain per incremental token for optional facts.
    let mut cur_u = coverage_utility(req_weights, facts, &selected);
    loop {
        let mut best: Option<(usize, f64, usize, f64)> = None; // (idx, ratio, cost, new_u)
        for (i, f) in facts.iter().enumerate() {
            if selected.contains(&i) {
                continue;
            }
            let cite_cost = if !f.citation.is_empty() && !used_cites.contains(f.citation.as_str()) {
                f.citation_tokens
            } else {
                0
            };
            let cost = f.tokens + cite_cost;
            if spent + cost > budget {
                continue;
            }
            selected.push(i);
            let new_u = coverage_utility(req_weights, facts, &selected);
            selected.pop();
            let gain = new_u - cur_u;
            if gain <= 1e-12 {
                continue;
            }
            let ratio = gain / (cost.max(1) as f64);
            let better = match best {
                None => true,
                Some((bi, br, _, _)) => ratio > br + 1e-12 || ((ratio - br).abs() <= 1e-12 && i < bi),
            };
            if better {
                best = Some((i, ratio, cost, new_u));
            }
        }
        let Some((idx, _, cost, new_u)) = best else { break };
        selected.push(idx);
        spent += cost;
        cur_u = new_u;
        if !facts[idx].citation.is_empty() {
            used_cites.insert(facts[idx].citation.as_str());
        }
    }
    (selected, spent, cur_u)
}

/// Exhaustive optimal solver for small fixtures (n <= 18) to benchmark greedy.
pub fn select_exhaustive_coverage(
    req_weights: &[f64],
    facts: &[FactCandidate],
    budget: usize,
) -> (Vec<usize>, usize, f64) {
    let n = facts.len().min(18);
    let mut mandatory = Vec::new();
    let mut optional = Vec::new();
    for i in 0..n {
        if facts[i].mandatory { mandatory.push(i); } else { optional.push(i); }
    }
    let mut best_sel = mandatory.clone();
    let mut best_u = -1.0;
    let mut best_cost = 0usize;
    let masks = 1usize << optional.len();
    for mask in 0..masks {
        let mut sel = mandatory.clone();
        for (bit, &idx) in optional.iter().enumerate() {
            if (mask >> bit) & 1 == 1 {
                sel.push(idx);
            }
        }
        let mut cites: HashSet<&str> = HashSet::new();
        let mut cost = 0usize;
        for &idx in &sel {
            cost += facts[idx].tokens;
            if !facts[idx].citation.is_empty() && cites.insert(facts[idx].citation.as_str()) {
                cost += facts[idx].citation_tokens;
            }
        }
        if mask != 0 && cost > budget {
            continue;
        }
        let u = coverage_utility(req_weights, facts, &sel);
        if u > best_u + 1e-12 || ((u - best_u).abs() <= 1e-12 && cost < best_cost) {
            best_u = u;
            best_cost = cost;
            best_sel = sel;
        }
    }
    (best_sel, best_cost, best_u)
}

// ---------------------------------------------------------------------------
// P1.4 — Delta-Based Incremental Quotient Maintenance
// ---------------------------------------------------------------------------

/// Mutable quotient overlay supporting exact edge and community-move deltas:
/// `G_{t+1} = (G_t \ Δ^-) ∪ Δ^+`.
pub struct DeltaQuotient {
    pub projection: Projection,
    pub node_community: Vec<u32>,
    edges: HashMap<u64, MultiEdge>,
    node_edges: HashMap<u32, HashSet<u64>>,
    buckets: BTreeMap<BucketKey, (usize, f64)>,
}

impl DeltaQuotient {
    pub fn new(node_community: Vec<u32>, initial_edges: Vec<MultiEdge>, projection: Projection) -> Self {
        let mut dq = Self {
            projection,
            node_community,
            edges: HashMap::new(),
            node_edges: HashMap::new(),
            buckets: BTreeMap::new(),
        };
        for e in initial_edges {
            dq.add_edge(e);
        }
        dq
    }

    fn bucket_key_for(&self, e: &MultiEdge) -> Option<BucketKey> {
        if !self.projection.allows(&e.kind, &e.evidence) {
            return None;
        }
        let &cu = self.node_community.get(e.src as usize)?;
        let &cv = self.node_community.get(e.dst as usize)?;
        Some(BucketKey {
            src_comm: cu,
            dst_comm: cv,
            kind: e.kind.clone(),
            evidence: e.evidence.clone(),
        })
    }

    fn adjust_bucket(&mut self, key: BucketKey, delta_count: isize, delta_weight: f64) {
        let entry = self.buckets.entry(key.clone()).or_insert((0, 0.0));
        entry.0 = (entry.0 as isize + delta_count).max(0) as usize;
        entry.1 += delta_weight;
        if entry.0 == 0 {
            self.buckets.remove(&key);
        }
    }

    pub fn add_edge(&mut self, e: MultiEdge) {
        if let Some(old) = self.edges.remove(&e.id) {
            self.remove_edge_contribution(&old);
        }
        if let Some(k) = self.bucket_key_for(&e) {
            self.adjust_bucket(k, 1, e.weight);
        }
        self.node_edges.entry(e.src).or_default().insert(e.id);
        self.node_edges.entry(e.dst).or_default().insert(e.id);
        self.edges.insert(e.id, e);
    }

    fn remove_edge_contribution(&mut self, old: &MultiEdge) {
        if let Some(k) = self.bucket_key_for(old) {
            self.adjust_bucket(k, -1, -old.weight);
        }
        if let Some(s) = self.node_edges.get_mut(&old.src) {
            s.remove(&old.id);
        }
        if let Some(s) = self.node_edges.get_mut(&old.dst) {
            s.remove(&old.id);
        }
    }

    pub fn remove_edge(&mut self, id: u64) {
        if let Some(old) = self.edges.remove(&id) {
            self.remove_edge_contribution(&old);
        }
    }

    /// Move `node` to `new_comm`, updating every incident bucket exactly once
    /// (including self-loops and edges whose both endpoints move).
    pub fn move_node_community(&mut self, node: u32, new_comm: u32) {
        if node as usize >= self.node_community.len() {
            return;
        }
        if self.node_community[node as usize] == new_comm {
            return;
        }
        let incident: Vec<u64> = self.node_edges.get(&node).map(|s| s.iter().copied().collect()).unwrap_or_default();
        // Subtract old contributions once per unique incident edge ID.
        for &eid in &incident {
            if let Some(e) = self.edges.get(&eid).cloned() {
                if let Some(k) = self.bucket_key_for(&e) {
                    self.adjust_bucket(k, -1, -e.weight);
                }
            }
        }
        self.node_community[node as usize] = new_comm;
        // Add new contributions once per unique incident edge ID.
        for &eid in &incident {
            if let Some(e) = self.edges.get(&eid).cloned() {
                if let Some(k) = self.bucket_key_for(&e) {
                    self.adjust_bucket(k, 1, e.weight);
                }
            }
        }
    }

    /// Materialize the current bucket map `(BucketKey -> (count, weight))`.
    pub fn snapshot(&self) -> BTreeMap<BucketKey, (usize, f64)> {
        self.buckets.clone()
    }

    /// Rebuild cleanly from stored edges to check delta equivalence.
    pub fn clean_rebuild(&self) -> BTreeMap<BucketKey, (usize, f64)> {
        let edges: Vec<MultiEdge> = self.edges.values().cloned().collect();
        let q = build_quotient(&self.node_community, &edges, self.projection);
        q.buckets
            .into_iter()
            .map(|b| (BucketKey { src_comm: b.src_comm, dst_comm: b.dst_comm, kind: b.kind, evidence: b.evidence }, (b.count, b.weight)))
            .collect()
    }
}
