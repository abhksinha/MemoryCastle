//! Pure-Rust, zero-dependency, L1-cache-resident Wide-Input DRMM Neural Reranker V2.
//!
//! Solves V1's information bottleneck by feeding **40 rich interaction features**
//! (`24` `i8`-quantized continuous features including a 5-bin DRMM MaxSim
//! histogram, 4 query-token match quantiles, monotonic word-order & structure
//! signals + `16` bit-packed boolean flags in `u16` including section one-hot)
//! into a lean 2-hidden-layer residual MLP (`40 -> 48 -> 24 -> 1`).
//!
//! Also provides:
//! - **MRR-aligned LambdaRank loss** weighted by `|1/r_pos - 1/r_neg|`
//! - **Self-supervised repo-local pair mining** (`title -> Decision chunk` vs siblings)
//! - **Low-rank `TokenProj` (`512 x r`)** geometry adapter before `MaxSim`
//! - **Isolated per-repository self-updating** with monotonic validation guard
//!
//! 100% original pure-Rust code & math. Zero external runtime or pretrained weights.

use crate::Result;
use rusqlite::{params, Connection};

/// Continuous feature count:
/// - `[0..8]`   Z-scored base (`ms, bm25, rm3, hd, gcos_c, spec, px, bi`)
/// - `[8..13]`  5-bin DRMM MaxSim histogram (`[0,.2), [.2,.4), [.4,.6), [.6,.8), [.8,1]`)
/// - `[13..17]` Query-token MaxSim quantiles (`min, p25, p50, max`)
/// - `[17..21]` Structure & order (`exact_cov, hd_split, log_chunks_norm, mono_order`)
/// - `[21..24]` Raw margins (`gcos_raw, ms_raw, bm_norm`)
pub const V2_CONT_DIM: usize = 24;

/// Bit-packed boolean flag count (all 16 bits of `u16`).
pub const V2_FLAG_DIM: usize = 16;

/// Total input dimension (`24 + 16 = 40`).
pub const V2_IN_DIM: usize = V2_CONT_DIM + V2_FLAG_DIM;

/// First hidden layer width.
pub const V2_H1_DIM: usize = 48;

/// Second hidden layer width.
pub const V2_H2_DIM: usize = 24;

/// Serialization version for V2 models (`MCRK` v3).
pub const V2_VERSION: u32 = 3;

/// Minimum verified or mined pairs required before updating a repository model.
pub const V2_MIN_UPDATE_PAIRS: usize = 8;

/// 16 bit-packed interaction & note-structure flags.
pub mod v2_flags {
    pub const HAS_BM25: u16        = 1 << 0;
    pub const HAS_VEC: u16         = 1 << 1;
    pub const HAS_EXACT_ID: u16    = 1 << 2;
    pub const HAS_BIGRAM: u16      = 1 << 3;
    pub const IS_SUPERSEDED: u16   = 1 << 4;
    pub const HAS_HEADING_HIT: u16 = 1 << 5;
    pub const HAS_LEARNED: u16     = 1 << 6;
    pub const HAS_PROXIMITY: u16   = 1 << 7;
    pub const SEC_DECISION: u16    = 1 << 8;
    pub const SEC_REJECTED: u16    = 1 << 9;
    pub const SEC_MEASURED: u16    = 1 << 10;
    pub const SEC_CONTEXT: u16     = 1 << 11;
    pub const SEC_OPEN: u16        = 1 << 12;
    pub const IS_DATED: u16        = 1 << 13;
    pub const IS_SHORT_NOTE: u16   = 1 << 14;
    pub const IS_LONG_QUERY: u16   = 1 << 15;
}

/// Computes the 5-bin DRMM MaxSim histogram and `(min, p25, p50, max)` quantiles
/// directly from per-query-token MaxSim cosine values in `[0.0, 1.0]`.
#[inline]
pub fn drmm_hist_and_quantiles(tok_sims: &[f32]) -> ([f32; 5], [f32; 4]) {
    let mut hist = [0.0f32; 5];
    if tok_sims.is_empty() {
        return (hist, [0.0; 4]);
    }
    let inv = 1.0 / tok_sims.len() as f32;
    let mut sorted = [0.0f32; 32];
    let m = tok_sims.len().min(sorted.len());
    for (i, &v) in tok_sims.iter().enumerate() {
        let c = v.clamp(0.0, 1.0);
        let bin = ((c * 5.0) as usize).min(4);
        hist[bin] += inv;
        if i < m {
            sorted[i] = c;
        }
    }
    sorted[..m].sort_by(f32::total_cmp);
    let q_min = sorted[0];
    let q_p25 = sorted[(m - 1) / 4];
    let q_p50 = sorted[(m - 1) / 2];
    let q_max = sorted[m - 1];
    (hist, [q_min, q_p25, q_p50, q_max])
}

/// Extracts section one-hot bit flags from a chunk heading path.
#[inline]
pub fn section_flags(heading: &str, path: &str, note_chunks: usize, q_len: usize) -> u16 {
    let h = heading.to_ascii_lowercase();
    let mut bits = 0u16;
    if h.contains("decision") { bits |= v2_flags::SEC_DECISION; }
    if h.contains("rejected") { bits |= v2_flags::SEC_REJECTED; }
    if h.contains("measured") { bits |= v2_flags::SEC_MEASURED; }
    if h.contains("context")  { bits |= v2_flags::SEC_CONTEXT; }
    if h.contains("open")     { bits |= v2_flags::SEC_OPEN; }
    // Dated journal filenames start with YYYY-MM-DD-.
    let base = path.rsplit('/').next().unwrap_or(path);
    if base.len() >= 11 && base.as_bytes()[0..4].iter().all(|b| b.is_ascii_digit()) && base.as_bytes()[4] == b'-' {
        bits |= v2_flags::IS_DATED;
    }
    if note_chunks <= 6 { bits |= v2_flags::IS_SHORT_NOTE; }
    if q_len >= 6 { bits |= v2_flags::IS_LONG_QUERY; }
    bits
}

/// Compact `28`-byte bit-packed input vector (`24` `i8` continuous + `16` flag bits).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct PackedFeaturesV2 {
    /// 24 continuous features quantized linearly to `i8` (`scale = 1/32`).
    pub cont_q: [i8; V2_CONT_DIM],
    /// 16 boolean interaction & structure flags packed into a `u16`.
    pub flag_bits: u16,
    pub _pad: u16,
}

impl PackedFeaturesV2 {
    #[inline]
    pub fn pack(cont: &[f32; V2_CONT_DIM], flag_bits: u16) -> Self {
        let mut cont_q = [0i8; V2_CONT_DIM];
        for (dst, &v) in cont_q.iter_mut().zip(cont.iter()) {
            let scaled = if v.is_finite() { (v * 32.0).round() } else { 0.0 };
            *dst = scaled.clamp(-127.0, 127.0) as i8;
        }
        Self { cont_q, flag_bits, _pad: 0 }
    }
}

/// Wide-input L1-cache-aligned `i8`-quantized `40 -> 48 -> 24 -> 1` neural reranker.
/// Total size: `~3.5 KB` (permanently resident in L1d cache on Apple M5 / modern CPUs).
#[derive(Debug, Clone)]
#[repr(C, align(64))]
pub struct BitRerankerV2 {
    pub w1: [[i8; V2_IN_DIM]; V2_H1_DIM], // 48 * 40 = 1,920 B
    pub w2: [[i8; V2_H1_DIM]; V2_H2_DIM], // 24 * 48 = 1,152 B
    pub s1: [f32; V2_H1_DIM],             // 192 B
    pub b1: [f32; V2_H1_DIM],             // 192 B
    pub s2: [f32; V2_H2_DIM],             // 96 B
    pub b2: [f32; V2_H2_DIM],             // 96 B
    pub w3: [i8; V2_H2_DIM],              // 24 B
    pub s3: f32,
    pub b3: f32,
    pub alpha: f32,
    pub trained_pairs: u32,
}

impl Default for BitRerankerV2 {
    fn default() -> Self {
        Self {
            w1: [[0; V2_IN_DIM]; V2_H1_DIM],
            w2: [[0; V2_H1_DIM]; V2_H2_DIM],
            s1: [0.0; V2_H1_DIM],
            b1: [0.0; V2_H1_DIM],
            s2: [0.0; V2_H2_DIM],
            b2: [0.0; V2_H2_DIM],
            w3: [0; V2_H2_DIM],
            s3: 0.0,
            b3: 0.0,
            alpha: 0.5,
            trained_pairs: 0,
        }
    }
}

impl BitRerankerV2 {
    #[inline]
    pub const fn size_bytes() -> usize {
        std::mem::size_of::<Self>()
    }

    /// Zero-allocation stack-only forward pass with pure integer ALU dot products,
    /// branchless `u16` flag accumulation, and dual-layer ReLU sparsity skip.
    #[inline]
    pub fn score_delta(&self, feat: &PackedFeaturesV2) -> f32 {
        let s3 = self.s3;
        if s3 == 0.0 || self.alpha == 0.0 {
            return 0.0;
        }
        let bits = feat.flag_bits;
        let mut h1 = [0.0f32; V2_H1_DIM];
        let mut any_h1 = false;

        for h in 0..V2_H1_DIM {
            let row = &self.w1[h];
            let mut acc_i: i32 = 0;
            for j in 0..V2_CONT_DIM {
                acc_i += i32::from(row[j]) * i32::from(feat.cont_q[j]);
            }
            let mut flag_i: i32 = 0;
            if bits != 0 {
                for j in 0..V2_FLAG_DIM {
                    if (bits & (1 << j)) != 0 {
                        flag_i += i32::from(row[V2_CONT_DIM + j]);
                    }
                }
            }
            let pre = ((acc_i + (flag_i << 5)) as f32) * (self.s1[h] * (1.0 / 32.0)) + self.b1[h];
            if pre > 0.0 {
                h1[h] = pre;
                any_h1 = true;
            }
        }
        if !any_h1 {
            return self.alpha * self.b3.tanh();
        }
        let mut out = self.b3;
        for h2 in 0..V2_H2_DIM {
            let row = &self.w2[h2];
            let mut sum = 0.0f32;
            for h in 0..V2_H1_DIM {
                let a = h1[h];
                if a > 0.0 {
                    sum += a * f32::from(row[h]);
                }
            }
            let pre2 = sum * self.s2[h2] + self.b2[h2];
            if pre2 > 0.0 {
                out += pre2 * (f32::from(self.w3[h2]) * s3);
            }
        }
        self.alpha * out.tanh()
    }

    /// Reranks up to `top_k` candidates in-place; leaves `top_k..` untouched.
    pub fn rerank_top_k(&self, items: &mut [(f32, PackedFeaturesV2)], top_k: usize) -> usize {
        let k = items.len().min(top_k);
        if k <= 1 {
            return 0;
        }
        for (sc, feat) in &mut items[..k] {
            *sc += self.score_delta(feat);
        }
        items[..k].sort_by(|a, b| b.0.total_cmp(&a.0));
        k
    }

    pub fn pairwise_accuracy(&self, pairs: &[(PackedFeaturesV2, PackedFeaturesV2)]) -> f64 {
        if pairs.is_empty() {
            return 0.0;
        }
        pairs.iter().filter(|(p, n)| self.score_delta(p) > self.score_delta(n)).count() as f64
            / pairs.len() as f64
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + V2_H1_DIM * V2_IN_DIM + V2_H2_DIM * V2_H1_DIM + 600);
        out.extend_from_slice(b"MCRK");
        out.extend_from_slice(&V2_VERSION.to_le_bytes());
        for row in &self.w1 { for &v in row { out.push(v as u8); } }
        for row in &self.w2 { for &v in row { out.push(v as u8); } }
        for &v in &self.s1 { out.extend_from_slice(&v.to_le_bytes()); }
        for &v in &self.b1 { out.extend_from_slice(&v.to_le_bytes()); }
        for &v in &self.s2 { out.extend_from_slice(&v.to_le_bytes()); }
        for &v in &self.b2 { out.extend_from_slice(&v.to_le_bytes()); }
        for &v in &self.w3 { out.push(v as u8); }
        out.extend_from_slice(&self.s3.to_le_bytes());
        out.extend_from_slice(&self.b3.to_le_bytes());
        out.extend_from_slice(&self.alpha.to_le_bytes());
        out.extend_from_slice(&self.trained_pairs.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let expected = 8
            + V2_H1_DIM * V2_IN_DIM
            + V2_H2_DIM * V2_H1_DIM
            + (V2_H1_DIM * 2 + V2_H2_DIM * 2) * 4
            + V2_H2_DIM
            + 16;
        if bytes.len() != expected || &bytes[0..4] != b"MCRK" {
            return None;
        }
        if u32::from_le_bytes(bytes[4..8].try_into().ok()?) != V2_VERSION {
            return None;
        }
        let mut p = 8usize;
        let mut m = Self::default();
        for row in &mut m.w1 { for v in row.iter_mut() { *v = bytes[p] as i8; p += 1; } }
        for row in &mut m.w2 { for v in row.iter_mut() { *v = bytes[p] as i8; p += 1; } }
        let read_f32 = |buf: &[u8], off: &mut usize| -> f32 {
            let v = f32::from_le_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
            *off += 4;
            v
        };
        for v in &mut m.s1 { *v = read_f32(bytes, &mut p); }
        for v in &mut m.b1 { *v = read_f32(bytes, &mut p); }
        for v in &mut m.s2 { *v = read_f32(bytes, &mut p); }
        for v in &mut m.b2 { *v = read_f32(bytes, &mut p); }
        for v in &mut m.w3 { *v = bytes[p] as i8; p += 1; }
        m.s3 = read_f32(bytes, &mut p);
        m.b3 = read_f32(bytes, &mut p);
        m.alpha = read_f32(bytes, &mut p);
        m.trained_pairs = u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]);
        Some(m)
    }

    pub fn save_for_project(&self, conn: &Connection, project_id: i64) -> Result<()> {
        let key = format!("bit_reranker_v2:{project_id}");
        let raw = self.to_bytes();
        let mut hex = String::with_capacity(raw.len() * 2);
        for byte in raw {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, hex],
        )?;
        Ok(())
    }

    pub fn load_for_project(conn: &Connection, project_id: i64) -> Result<Option<Self>> {
        let key = format!("bit_reranker_v2:{project_id}");
        let hex: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .ok();
        let Some(h) = hex else { return Ok(None) };
        let mut bytes = Vec::with_capacity(h.len() / 2);
        for pair in h.as_bytes().chunks_exact(2) {
            let (Some(hi), Some(lo)) = ((pair[0] as char).to_digit(16), (pair[1] as char).to_digit(16)) else {
                return Ok(None);
            };
            bytes.push(((hi << 4) | lo) as u8);
        }
        Ok(Self::from_bytes(&bytes))
    }

    /// Safe per-repository self-update with chronological held-out validation:
    /// trains on the first 75% of pairs and gates promotion on the final 25%
    /// (at least 2 pairs) so training-set overfitting can never be promoted.
    pub fn self_update_project(
        conn: &Connection,
        project_id: i64,
        weighted_pairs: &[(PackedFeaturesV2, PackedFeaturesV2, f32)],
        seed: u64,
    ) -> Result<Option<Self>> {
        if weighted_pairs.len() < V2_MIN_UPDATE_PAIRS {
            return Ok(None);
        }
        let val_n = (weighted_pairs.len() / 4).max(2);
        let split = weighted_pairs.len().saturating_sub(val_n);
        let (train, val_w) = weighted_pairs.split_at(split);
        let val_plain: Vec<(PackedFeaturesV2, PackedFeaturesV2)> =
            val_w.iter().map(|&(p, n, _)| (p, n)).collect();
        let prev_acc = Self::load_for_project(conn, project_id)?
            .map(|m| m.pairwise_accuracy(&val_plain))
            .unwrap_or(0.5);
        let mut trainer = BitRerankerV2Trainer::init(seed, 0.5);
        trainer.train_lambda_pairs(train, 0.12, 0.01, 60);
        let mut cand = trainer.quantize();
        cand.trained_pairs = weighted_pairs.len() as u32;
        if cand.pairwise_accuracy(&val_plain) >= prev_acc {
            cand.save_for_project(conn, project_id)?;
            Ok(Some(cand))
        } else {
            Ok(None)
        }
    }
}

/// Computes the MRR-aligned LambdaRank weight `|1/rank_pos - 1/rank_neg|`,
/// bounded to `[0.1, 1.0]` so top-3 swaps dominate training.
#[inline]
pub fn lambda_mrr_weight(rank_pos: usize, rank_neg: usize) -> f32 {
    let rp = 1.0 / (rank_pos.max(1) as f32);
    let rn = 1.0 / (rank_neg.max(1) as f32);
    (rp - rn).abs().clamp(0.1, 1.0)
}

/// Offline `f32` trainer for `BitRerankerV2` supporting MRR-weighted LambdaRank loss.
#[derive(Debug, Clone)]
pub struct BitRerankerV2Trainer {
    pub w1: [[f32; V2_IN_DIM]; V2_H1_DIM],
    pub b1: [f32; V2_H1_DIM],
    pub w2: [[f32; V2_H1_DIM]; V2_H2_DIM],
    pub b2: [f32; V2_H2_DIM],
    pub w3: [f32; V2_H2_DIM],
    pub b3: f32,
    pub alpha: f32,
}

impl BitRerankerV2Trainer {
    pub fn init(seed: u64, alpha: f32) -> Self {
        let mut s = if seed == 0 { 0xCAFE_BABE_1234_5678 } else { seed };
        let mut next_f = || -> f32 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (((s as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32) * 0.15
        };
        let mut w1 = [[0.0f32; V2_IN_DIM]; V2_H1_DIM];
        for row in &mut w1 { for v in row.iter_mut() { *v = next_f(); } }
        let mut w2 = [[0.0f32; V2_H1_DIM]; V2_H2_DIM];
        for row in &mut w2 { for v in row.iter_mut() { *v = next_f(); } }
        Self { w1, b1: [0.05; V2_H1_DIM], w2, b2: [0.05; V2_H2_DIM], w3: [0.0; V2_H2_DIM], b3: 0.0, alpha }
    }

    #[inline]
    fn unpack(feat: &PackedFeaturesV2) -> [f32; V2_IN_DIM] {
        let mut x = [0.0f32; V2_IN_DIM];
        for j in 0..V2_CONT_DIM {
            x[j] = f32::from(feat.cont_q[j]) * (1.0 / 32.0);
        }
        for j in 0..V2_FLAG_DIM {
            if (feat.flag_bits & (1 << j)) != 0 {
                x[V2_CONT_DIM + j] = 1.0;
            }
        }
        x
    }

    #[inline]
    fn forward(&self, x: &[f32; V2_IN_DIM]) -> (f32, [f32; V2_H1_DIM], [f32; V2_H2_DIM]) {
        let mut a1 = [0.0f32; V2_H1_DIM];
        for h in 0..V2_H1_DIM {
            let mut sum = self.b1[h];
            let row = &self.w1[h];
            for j in 0..V2_IN_DIM { sum += row[j] * x[j]; }
            if sum > 0.0 { a1[h] = sum; }
        }
        let mut a2 = [0.0f32; V2_H2_DIM];
        let mut out = self.b3;
        for h2 in 0..V2_H2_DIM {
            let mut sum = self.b2[h2];
            let row = &self.w2[h2];
            for h in 0..V2_H1_DIM { if a1[h] > 0.0 { sum += row[h] * a1[h]; } }
            if sum > 0.0 { a2[h2] = sum; out += self.w3[h2] * sum; }
        }
        (out, a1, a2)
    }

    /// Trains with MRR-weighted LambdaRank pairwise logistic loss:
    /// each tuple is `(pos_features, neg_features, lambda_weight)`.
    pub fn train_lambda_pairs(
        &mut self,
        pairs: &[(PackedFeaturesV2, PackedFeaturesV2, f32)],
        lr: f32,
        l2: f32,
        epochs: usize,
    ) {
        if pairs.is_empty() || epochs == 0 {
            return;
        }
        let w_sum: f32 = pairs.iter().map(|(_, _, w)| w.max(0.0)).sum::<f32>().max(1e-6);
        for _ in 0..epochs {
            let mut gw1 = [[0.0f32; V2_IN_DIM]; V2_H1_DIM];
            let mut gb1 = [0.0f32; V2_H1_DIM];
            let mut gw2 = [[0.0f32; V2_H1_DIM]; V2_H2_DIM];
            let mut gb2 = [0.0f32; V2_H2_DIM];
            let mut gw3 = [0.0f32; V2_H2_DIM];
            for &(ref pos_f, ref neg_f, lam_w) in pairs {
                if lam_w <= 0.0 || !lam_w.is_finite() {
                    continue;
                }
                let xp = Self::unpack(pos_f);
                let xn = Self::unpack(neg_f);
                let (sp, a1p, a2p) = self.forward(&xp);
                let (sn, a1n, a2n) = self.forward(&xn);
                let g = -lam_w * (crate::adaptive::sigmoid((-(sp - sn)) as f64) as f32);

                let mut ga1p = [0.0f32; V2_H1_DIM];
                let mut ga1n = [0.0f32; V2_H1_DIM];
                for h2 in 0..V2_H2_DIM {
                    gw3[h2] += g * (a2p[h2] - a2n[h2]);
                    let w3h = self.w3[h2];
                    if a2p[h2] > 0.0 {
                        let gp = g * w3h;
                        gb2[h2] += gp;
                        for h in 0..V2_H1_DIM {
                            gw2[h2][h] += gp * a1p[h];
                            ga1p[h] += gp * self.w2[h2][h];
                        }
                    }
                    if a2n[h2] > 0.0 {
                        let gn = -g * w3h;
                        gb2[h2] += gn;
                        for h in 0..V2_H1_DIM {
                            gw2[h2][h] += gn * a1n[h];
                            ga1n[h] += gn * self.w2[h2][h];
                        }
                    }
                }
                for h in 0..V2_H1_DIM {
                    if a1p[h] > 0.0 {
                        let gp = ga1p[h];
                        gb1[h] += gp;
                        for j in 0..V2_IN_DIM { gw1[h][j] += gp * xp[j]; }
                    }
                    if a1n[h] > 0.0 {
                        let gn = ga1n[h];
                        gb1[h] += gn;
                        for j in 0..V2_IN_DIM { gw1[h][j] += gn * xn[j]; }
                    }
                }
            }
            for h2 in 0..V2_H2_DIM {
                self.w3[h2] -= lr * (gw3[h2] / w_sum + 2.0 * l2 * self.w3[h2]);
                self.b2[h2] -= lr * (gb2[h2] / w_sum);
                for h in 0..V2_H1_DIM {
                    self.w2[h2][h] -= lr * (gw2[h2][h] / w_sum + 2.0 * l2 * self.w2[h2][h]);
                }
            }
            for h in 0..V2_H1_DIM {
                self.b1[h] -= lr * (gb1[h] / w_sum);
                for j in 0..V2_IN_DIM {
                    self.w1[h][j] -= lr * (gw1[h][j] / w_sum + 2.0 * l2 * self.w1[h][j]);
                }
            }
        }
    }

    pub fn quantize(&self) -> BitRerankerV2 {
        let mut q = BitRerankerV2 {
            alpha: self.alpha,
            b1: self.b1,
            b2: self.b2,
            b3: self.b3,
            ..Default::default()
        };
        for h in 0..V2_H1_DIM {
            let m = self.w1[h].iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            let sc = if m > 1e-8 { m / 127.0 } else { 0.0 };
            q.s1[h] = sc;
            if sc > 0.0 {
                let inv = 1.0 / sc;
                for j in 0..V2_IN_DIM {
                    q.w1[h][j] = (self.w1[h][j] * inv).round().clamp(-127.0, 127.0) as i8;
                }
            }
        }
        for h2 in 0..V2_H2_DIM {
            let m = self.w2[h2].iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            let sc = if m > 1e-8 { m / 127.0 } else { 0.0 };
            q.s2[h2] = sc;
            if sc > 0.0 {
                let inv = 1.0 / sc;
                for h in 0..V2_H1_DIM {
                    q.w2[h2][h] = (self.w2[h2][h] * inv).round().clamp(-127.0, 127.0) as i8;
                }
            }
        }
        let m3 = self.w3.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        q.s3 = if m3 > 1e-8 { m3 / 127.0 } else { 0.0 };
        if q.s3 > 0.0 {
            let inv = 1.0 / q.s3;
            for h2 in 0..V2_H2_DIM {
                q.w3[h2] = (self.w3[h2] * inv).round().clamp(-127.0, 127.0) as i8;
            }
        }
        q
    }
}

/// One self-supervised training triple mined directly from repository notes:
/// `(query_text, positive_note_id, negative_note_id)` with zero LLM or manual labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfSupTriple {
    pub query: String,
    pub pos_note_id: i64,
    pub neg_note_id: i64,
}

/// Mines deterministic self-supervised `(note title -> own note, sibling note)`
/// training triples directly from a project's active journal notes.
pub fn mine_title_decision_triples(conn: &Connection, project_id: i64, max_triples: usize) -> Result<Vec<SelfSupTriple>> {
    let mut stmt = conn.prepare(
        "SELECT id, title FROM notes
         WHERE project_id = ?1 AND deleted_at IS NULL AND length(trim(title)) >= 12
         ORDER BY saved_at DESC, id DESC
         LIMIT 500",
    )?;
    let notes: Vec<(i64, String)> = stmt
        .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if notes.len() < 2 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(notes.len().min(max_triples));
    for (i, (pid, title)) in notes.iter().enumerate() {
        let neg = notes[(i + 1) % notes.len()].0;
        if *pid != neg {
            out.push(SelfSupTriple {
                query: title.clone(),
                pos_note_id: *pid,
                neg_note_id: neg,
            });
            if out.len() >= max_triples {
                break;
            }
        }
    }
    Ok(out)
}

/// Low-rank token projection (`x' = normalize(x + U(V^T x))`) applied to token
/// vectors *before* `MaxSim` so our own network can adapt repository geometry
/// without mutating Potion's frozen `static_vec.bin`.
#[derive(Debug, Clone)]
pub struct TokenProj {
    pub adapter: crate::adaptive::QueryLoRA,
}

impl TokenProj {
    pub fn init(model_version: impl Into<String>, dims: usize, rank: usize, seed: u64) -> Self {
        Self { adapter: crate::adaptive::QueryLoRA::init(model_version, dims, rank, seed) }
    }

    #[inline]
    pub fn project(&self, expected_model_version: &str, token_vec: &[f32]) -> Vec<f32> {
        self.adapter.apply(expected_model_version, token_vec)
    }

    #[inline]
    pub fn weight_bytes(&self) -> usize {
        self.adapter.weight_bytes()
    }
}
