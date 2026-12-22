//! Pure-Rust loader for `MCPHR1` learned contextual phrase embedding tables.
//!
//! Layout (little-endian):
//! - Header (16 B): magic `b"MCPHR1\0\0"`, `dims: u32`, `count: u32`
//! - Index (`count * 12` B): sorted `[phrase_hash: u64, row_idx: u32]`
//! - Rows (`count * (4 + dims)` B): `[scale: f32, vec: i8[dims]]`
//!
//! Deterministic O(log N) lookup with zero per-query heap allocation.

use crate::embed::static_emb::token_hash;
use std::path::Path;
use std::sync::OnceLock;

pub const PHRASE_MAGIC: &[u8; 8] = b"MCPHR1\0\0";
const HEADER_BYTES: usize = 16;
const INDEX_ENTRY_BYTES: usize = 12;

pub struct PhraseTable {
    data: Vec<u8>,
    dims: usize,
    count: usize,
    vec_off: usize,
    row_bytes: usize,
}

impl PhraseTable {
    pub fn open(path: &Path) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        if data.len() < HEADER_BYTES || &data[0..8] != PHRASE_MAGIC {
            return None;
        }
        let dims = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
        let count = u32::from_le_bytes(data[12..16].try_into().ok()?) as usize;
        if dims == 0 || dims > 4096 {
            return None;
        }
        let vec_off = HEADER_BYTES + count.checked_mul(INDEX_ENTRY_BYTES)?;
        let row_bytes = 4 + dims;
        let need = vec_off.checked_add(count.checked_mul(row_bytes)?)?;
        if data.len() < need {
            return None;
        }
        Some(Self { data, dims, count, vec_off, row_bytes })
    }

    pub fn dims(&self) -> usize {
        self.dims
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn hash_at(&self, idx: usize) -> u64 {
        let off = HEADER_BYTES + idx * INDEX_ENTRY_BYTES;
        u64::from_le_bytes(self.data[off..off + 8].try_into().unwrap())
    }

    #[inline]
    fn row_at(&self, idx: usize) -> usize {
        let off = HEADER_BYTES + idx * INDEX_ENTRY_BYTES + 8;
        u32::from_le_bytes(self.data[off..off + 4].try_into().unwrap()) as usize
    }

    /// Looks up `"a b"` (exact lowercased phrase) and writes dequantized unit vector into `out`.
    pub fn lookup_pair(&self, a: &str, b: &str, out: &mut Vec<f32>) -> bool {
        if self.count == 0 {
            return false;
        }
        // Compute FNV-1a hash of `a + " " + b` with zero allocation.
        let mut h: u64 = 0xcbf29ce484222325;
        for byte in a.bytes().chain(std::iter::once(b' ')).chain(b.bytes()) {
            h ^= byte as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let _ = token_hash; // keep import clear
        let mut lo = 0usize;
        let mut hi = self.count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mh = self.hash_at(mid);
            if mh < h {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= self.count || self.hash_at(lo) != h {
            return false;
        }
        let row = self.row_at(lo);
        let off = self.vec_off + row * self.row_bytes;
        let scale = f32::from_le_bytes(self.data[off..off + 4].try_into().unwrap());
        out.clear();
        out.reserve(self.dims);
        for &q in &self.data[off + 4..off + 4 + self.dims] {
            out.push((q as i8) as f32 * scale);
        }
        true
    }
}

/// Process-wide optional phrase table loaded from `MEMORYCASTLE_PHRASE_MODEL`.
pub fn global() -> Option<&'static PhraseTable> {
    static CACHE: OnceLock<Option<PhraseTable>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let p = std::env::var_os("MEMORYCASTLE_PHRASE_MODEL")?;
            PhraseTable::open(Path::new(&p))
        })
        .as_ref()
}
