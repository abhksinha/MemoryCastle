//! Pure-Rust static token embeddings (`MCVEC1`) designed for low-end hardware.
//!
//! No ONNX Runtime, no `dlopen`, no tokenizer JSON, no background daemon:
//! - Maps a compact binary file directly via `libc::mmap(PROT_READ, MAP_SHARED)`
//!   so the OS only pages in the rows touched by the query (`< 1 MB` active RAM).
//! - Looks up lowercased, code-aware subtokens (splitting `snake_case`,
//!   `camelCase`, and punctuation) via O(log V) binary search over sorted 64-bit
//!   FNV-1a hashes directly inside the mmap.
//! - Supports both `f16` (2 B/dim) and row-scaled `i8` (2 B scale + 1 B/dim).
//!
//! File layout (all integers little-endian):
//! - Header (32 bytes): magic `"MCVEC1\0\0"`, version `1`, dims, vocab_len, dtype
//!   (`1 = f16`, `2 = i8`), flags `0`, reserved `0`.
//! - Index (`vocab_len * 12` bytes): sorted `[token_hash: u64, weight: f32]` rows
//!   (packed tightly with no padding).
//! - Vectors (`vocab_len * row_bytes` bytes): contiguous row-major embeddings.

use super::{Embedder, SpaceDef};
use crate::{err, sys, Result};
use half::f16;
use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr;

pub const MAGIC: &[u8; 8] = b"MCVEC1\0\0";
pub const VERSION: u32 = 1;
pub const HEADER_BYTES: usize = 32;
pub const INDEX_ENTRY_BYTES: usize = 12; // u64 hash + f32 weight
pub const DTYPE_F16: u32 = 1;
pub const DTYPE_I8: u32 = 2;

/// 64-bit FNV-1a hash used for portable, zero-allocation token lookup.
pub fn token_hash(token: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in token.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Code-aware subtoken splitter: splits punctuation, `snake_case`, and
/// `camelCase` boundaries, lowercasing ASCII letters.
pub fn tokenize_code(text: &str, out: &mut Vec<String>) {
    out.clear();
    // Only strip structured task/doc prefixes (`title: X | text: Y` or
    // `task: X | query: Y`). Never blindly `rsplit(" | ")`, which would drop
    // everything before the last pipe inside Markdown tables or author headers!
    let body = if let Some((_, after)) = text.split_once(" | text: ") {
        after
    } else if let Some((_, after)) = text.split_once(" | query: ") {
        after
    } else {
        text
    };
    let chars: Vec<char> = body.chars().collect();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.len() >= 2 {
            out.push(cur.to_ascii_lowercase());
        }
        cur.clear();
    };
    for i in 0..chars.len() {
        let c = chars[i];
        if !c.is_alphanumeric() {
            flush(&mut cur, out);
            continue;
        }
        if !cur.is_empty() && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && next_lower) {
                flush(&mut cur, out);
            }
        }
        cur.push(c);
    }
    flush(&mut cur, out);
}

/// Default location checked for a local static embedding table:
/// `$MEMORYCASTLE_STATIC_MODEL`, else `<data_dir>/models/static/static_vec.bin`.
pub fn default_static_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MEMORYCASTLE_STATIC_MODEL") {
        return PathBuf::from(p);
    }
    sys::data_dir().join("models").join("static").join("static_vec.bin")
}

/// Write a compact `MCVEC1` static embedding file from `(token, weight, vec)` rows.
/// Automatically lowercases tokens, hashes via FNV-1a, deduplicates collisions
/// (keeping the higher-weight entry), and sorts by hash for binary search.
pub fn write_mcvec(
    path: &Path,
    dims: usize,
    entries: &[(String, f32, Vec<f32>)],
    use_i8: bool,
) -> Result<usize> {
    if dims == 0 || dims > 4096 {
        return Err(err!("invalid static embedding dims: {dims}"));
    }
    let mut rows: Vec<(u64, f32, Vec<f32>)> = Vec::with_capacity(entries.len());
    for (tok, weight, vec) in entries {
        if vec.len() != dims {
            return Err(err!("token '{tok}' has len {} != dims {dims}", vec.len()));
        }
        let low = tok.trim().to_ascii_lowercase();
        if low.is_empty() {
            continue;
        }
        rows.push((token_hash(&low), *weight, vec.clone()));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)));
    rows.dedup_by(|a, b| a.0 == b.0);

    let dtype = if use_i8 { DTYPE_I8 } else { DTYPE_F16 };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = File::create(path)?;
    // 32-byte header
    f.write_all(MAGIC)?;
    f.write_all(&VERSION.to_le_bytes())?;
    f.write_all(&(dims as u32).to_le_bytes())?;
    f.write_all(&(rows.len() as u32).to_le_bytes())?;
    f.write_all(&dtype.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?; // flags
    f.write_all(&0u32.to_le_bytes())?; // reserved

    // Sorted index
    for (h, w, _) in &rows {
        f.write_all(&h.to_le_bytes())?;
        f.write_all(&w.to_le_bytes())?;
    }

    // Contiguous row-major vectors
    let mut row_buf: Vec<u8> = Vec::with_capacity(if use_i8 { 2 + dims } else { dims * 2 });
    for (_, _, v) in &rows {
        row_buf.clear();
        if use_i8 {
            let max_abs = v.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
            let scale = if max_abs > 1e-12 { max_abs / 127.0 } else { 1.0 };
            row_buf.extend_from_slice(&f16::from_f32(scale).to_le_bytes());
            for &x in v {
                let q = (x / scale).round().clamp(-127.0, 127.0) as i8;
                row_buf.push(q as u8);
            }
        } else {
            for &x in v {
                row_buf.extend_from_slice(&f16::from_f32(x).to_le_bytes());
            }
        }
        f.write_all(&row_buf)?;
    }
    f.flush()?;
    Ok(rows.len())
}

struct MappedFile {
    ptr: *mut libc::c_void,
    len: usize,
}

unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
}

impl MappedFile {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| err!("{}: {e}", path.display()))?;
        let len = file.metadata()?.len() as usize;
        if len < HEADER_BYTES {
            return Err(err!("{}: file too small for MCVEC1 header", path.display()));
        }
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(err!("{}: mmap failed", path.display()));
        }
        Ok(MappedFile { ptr, len })
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

/// Memory-mapped pure-Rust static token embedder (`MCVEC1`).
const TOKEN_CACHE_SLOTS: usize = 4096; // power of two; ~64 KB L1/L2 friendly
const CACHE_EMPTY: u32 = u32::MAX;

pub struct StaticEmbedder {
    map: MappedFile,
    dims: usize,
    vocab_len: usize,
    dtype: u32,
    row_bytes: usize,
    vec_offset: usize,
    /// When `true`, skip language syntax boilerplate tokens during pooling
    /// (useful for code definitions; keep `false` for prose/journal notes so
    /// the model's distilled Zipf/PCA geometry stays intact).
    filter_code_syntax: bool,
    tok_buf: Vec<String>,
    sub_buf: String,
    /// Tiny direct-mapped cache `(hash, row_idx_or_sentinel, weight)` to skip
    /// repeated `O(log V)` binary searches for frequent tokens/subwords.
    lookup_cache: Box<[(u64, u32, f32)]>,
    pool_buf: Vec<f32>,
}

impl StaticEmbedder {
    pub fn open(path: &Path) -> Result<Self> {
        let map = MappedFile::open(path)?;
        let bytes = map.as_bytes();
        if &bytes[0..8] != MAGIC {
            return Err(err!("{}: invalid MCVEC1 magic", path.display()));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(err!("{}: unsupported MCVEC1 version {version}", path.display()));
        }
        let dims = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let vocab_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let dtype = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        if dims == 0 || dims > 4096 {
            return Err(err!("{}: invalid dims {dims}", path.display()));
        }
        let row_bytes = match dtype {
            DTYPE_F16 => dims * 2,
            DTYPE_I8 => 2 + dims,
            _ => return Err(err!("{}: unknown dtype {dtype}", path.display())),
        };
        let idx_bytes = vocab_len
            .checked_mul(INDEX_ENTRY_BYTES)
            .ok_or_else(|| err!("index overflow"))?;
        let vec_offset = HEADER_BYTES
            .checked_add(idx_bytes)
            .ok_or_else(|| err!("offset overflow"))?;
        let vec_bytes = vocab_len
            .checked_mul(row_bytes)
            .ok_or_else(|| err!("vector table overflow"))?;
        let need = vec_offset
            .checked_add(vec_bytes)
            .ok_or_else(|| err!("file size overflow"))?;
        if bytes.len() < need {
            return Err(err!("{}: truncated MCVEC1 file (have {}, need {need})", path.display(), bytes.len()));
        }
        Ok(StaticEmbedder {
            map,
            dims,
            vocab_len,
            dtype,
            row_bytes,
            vec_offset,
            filter_code_syntax: false,
            tok_buf: Vec::new(),
            sub_buf: String::new(),
            lookup_cache: vec![(0u64, CACHE_EMPTY, 0.0f32); TOKEN_CACHE_SLOTS].into_boxed_slice(),
            pool_buf: vec![0.0f32; dims],
        })
    }

    pub fn with_code_syntax_filter(mut self, enabled: bool) -> Self {
        self.filter_code_syntax = enabled;
        self
    }

    /// Compute the L2-normalized embedding of a single token (exact match first,
    /// greedy longest-prefix `##subword` fallback when OOV). Returns `false` if
    /// no subword matched or the resulting norm is zero.
    pub fn token_unit_vec(&mut self, tok: &str, out: &mut Vec<f32>) -> bool {
        out.clear();
        out.resize(self.dims, 0.0);
        let hits = self.accumulate_token_or_subwords(tok, out);
        if hits == 0 {
            return false;
        }
        let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
        if !norm.is_finite() || norm <= 1e-12 {
            return false;
        }
        let inv = 1.0 / norm;
        for x in out.iter_mut() {
            *x *= inv;
        }
        true
    }

    /// Accumulate a token using exact lookup first, falling back to greedy
    /// longest-prefix WordPiece (`piece` at offset 0, `##piece` thereafter)
    /// for out-of-vocabulary technical, compound, and domain words.
    #[inline]
    fn accumulate_token_or_subwords(&mut self, tok: &str, dst: &mut [f32]) -> usize {
        if let Some((idx, w)) = self.find_token(token_hash(tok)) {
            self.accumulate_row(idx, w, dst);
            return 1;
        }
        let b = tok.as_bytes();
        let mut i = 0usize;
        let mut hits = 0usize;
        while i < b.len() {
            let max_end = b.len().min(i + 16);
            let mut matched = None;
            for j in (i + 2..=max_end).rev() {
                if !tok.is_char_boundary(i) || !tok.is_char_boundary(j) {
                    continue;
                }
                let piece = &tok[i..j];
                let h = if i == 0 {
                    token_hash(piece)
                } else {
                    self.sub_buf.clear();
                    self.sub_buf.push_str("##");
                    self.sub_buf.push_str(piece);
                    token_hash(&self.sub_buf)
                };
                if let Some((idx, w)) = self.find_token(h) {
                    matched = Some((j, idx, w));
                    break;
                }
            }
            if let Some((next_i, idx, w)) = matched {
                self.accumulate_row(idx, w, dst);
                hits += 1;
                i = next_i;
            } else {
                // Advance one UTF-8 character.
                i += tok[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            }
        }
        hits
    }

    pub fn open_default() -> Option<Self> {
        let p = default_static_path();
        if p.is_file() {
            Self::open(&p).ok()
        } else {
            None
        }
    }

    pub fn space_def(&self) -> SpaceDef {
        let precision = if self.dtype == DTYPE_I8 { "i8" } else { "f16" };
        SpaceDef {
            model: "mcvec-static".into(),
            dims: self.dims,
            precision: precision.into(),
            runtime: "static".into(),
            query_prefix: String::new(),
            doc_prefix: String::new(),
        }
    }

    /// Binary-search `token_hash` directly in the mmap'd index, fronted by a
    /// tiny direct-mapped cache (`TOKEN_CACHE_SLOTS`) for hot words/subwords.
    #[inline]
    fn find_token(&mut self, h: u64) -> Option<(usize, f32)> {
        let slot = (h as usize) & (TOKEN_CACHE_SLOTS - 1);
        let (ch, ci, cw) = self.lookup_cache[slot];
        if ci != CACHE_EMPTY && ch == h {
            return if ci == CACHE_EMPTY - 1 { None } else { Some((ci as usize, cw)) };
        }
        let bytes = self.map.as_bytes();
        let mut lo = 0usize;
        let mut hi = self.vocab_len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = HEADER_BYTES + mid * INDEX_ENTRY_BYTES;
            let mh = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            match mh.cmp(&h) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let w = f32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap());
                    if (mid as u32) < CACHE_EMPTY - 1 {
                        self.lookup_cache[slot] = (h, mid as u32, w);
                    }
                    return Some((mid, w));
                }
            }
        }
        self.lookup_cache[slot] = (h, CACHE_EMPTY - 1, 0.0);
        None
    }

    #[inline]
    fn accumulate_row(&self, row_idx: usize, weight: f32, dst: &mut [f32]) {
        let bytes = self.map.as_bytes();
        let start = self.vec_offset + row_idx * self.row_bytes;
        if self.dtype == DTYPE_F16 {
            for i in 0..self.dims {
                let off = start + i * 2;
                let bits = u16::from_le_bytes([bytes[off], bytes[off + 1]]);
                dst[i] += f16::from_bits(bits).to_f32() * weight;
            }
        } else {
            let sbits = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
            let scale = f16::from_bits(sbits).to_f32() * weight;
            let qslice = &bytes[start + 2..start + 2 + self.dims];
            for (d, &qb) in dst.iter_mut().zip(qslice.iter()) {
                *d += (qb as i8 as f32) * scale;
            }
        }
    }
}

/// Language syntax boilerplate filtered during static mean pooling so vectors
/// represent domain/intent words rather than `pub fn let mut self`.
#[inline]
pub fn is_code_syntax_noise(tok: &str) -> bool {
    matches!(
        tok,
        "pub" | "priv" | "fn" | "fun" | "func" | "def" | "let" | "mut" | "var" | "val"
            | "const" | "static" | "self" | "this" | "super" | "ref" | "return" | "returns"
            | "async" | "await" | "true" | "false" | "none" | "some" | "ok" | "err" | "null"
            | "nil" | "void" | "vec" | "str" | "string" | "option" | "result" | "bool"
            | "usize" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16"
            | "i32" | "i64" | "i128" | "f32" | "f64" | "int" | "float" | "char" | "byte"
            | "impl" | "trait" | "struct" | "enum" | "class" | "interface" | "type" | "mod"
            | "use" | "import" | "from" | "as" | "in" | "for" | "if" | "else" | "match"
            | "while" | "loop" | "break" | "continue" | "where" | "new" | "zztestzz"
            | "rs" | "kt" | "java" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "cpp" | "src"
    )
}

impl Embedder for StaticEmbedder {
    fn dims(&self) -> usize {
        self.dims
    }

    fn preferred_batch_size(&self) -> usize {
        64
    }

    fn as_static(&mut self) -> Option<&mut StaticEmbedder> {
        Some(self)
    }

    fn embed(&mut self, texts: &[&str], out: &mut Vec<f32>) -> Result<()> {
        let dims = self.dims;
        for t in texts {
            let start = out.len();
            out.resize(start + dims, 0.0);
            let mut toks = std::mem::take(&mut self.tok_buf);
            tokenize_code(t, &mut toks);
            let mut buf = std::mem::take(&mut self.pool_buf);
            buf.clear();
            buf.resize(dims, 0.0);
            let mut hits = 0usize;
            for tok in &toks {
                if self.filter_code_syntax && is_code_syntax_noise(tok) {
                    continue;
                }
                hits += self.accumulate_token_or_subwords(tok, &mut buf);
            }
            // Fallback: if every token was filtered as syntax noise, keep all tokens.
            if hits == 0 && self.filter_code_syntax {
                for tok in &toks {
                    self.accumulate_token_or_subwords(tok, &mut buf);
                }
            }
            self.tok_buf = toks;
            let norm = buf.iter().map(|x| x * x).sum::<f32>().sqrt();
            let dst = &mut out[start..start + dims];
            if norm > 0.0 {
                let inv = 1.0 / norm;
                for (d, &x) in dst.iter_mut().zip(buf.iter()) {
                    *d = x * inv;
                }
            }
            self.pool_buf = buf;
        }
        Ok(())
    }
}

/// True when `space` belongs to the zero-daemon static embedder (`runtime == "static"`).
pub fn is_static_space(def: &SpaceDef) -> bool {
    def.runtime == "static"
}
