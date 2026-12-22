#!/usr/bin/env python3
"""Build a compact MCPHR1 learned contextual phrase embedding table from a
project's journal corpus and an existing MCVEC1 static embedding file.

Binary layout (little-endian):
  Header (16 B): magic b"MCPHR1\0\0", dims: u32, count: u32
  Index (count * 12 B): sorted [phrase_hash: u64, row_idx: u32]
  Rows  (count * (4 + dims) B): [scale: f32, vec: i8[dims]]
"""
import argparse
import bisect
import math
import os
import re
import sqlite3
import struct
from collections import Counter

import numpy as np

STOP = {
    "the","and","for","that","this","with","from","not","are","was","were","have","has","had",
    "but","all","can","use","used","using","when","will","more","than","only","also","into",
    "each","one","two","new","now","may","our","its","out","any","per","via","off","set","get",
    "run","add","keep","make","made","see","file","files","line","lines","code","note","notes",
    "decision","rejected","measured","open","context","why","how","what","which","does","did",
    "been","both","over","under","after","before","first","last","next","same","such","then",
    "there","they","their","them","these","those","very","well","without","would","should",
    "could","being","because","still","about","above","below","between","through","while",
    "where","every","other","just","like","most","much","many","need","needs","work","works",
    "author","date","abhi","codex","claude","antigravity","gemini","journal","memorycastle",
}


def fnv1a_64(s: str) -> int:
    h = 0xcbf29ce484222325
    for b in s.encode("utf-8"):
        h ^= b
        h = (h * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
    return h


def tokenize(txt: str):
    return [t for t in re.findall(r"[a-z][a-z0-9_]{1,28}", txt.lower()) if t not in STOP and not t.isdigit()]


class MCVecReader:
    def __init__(self, path: str):
        with open(path, "rb") as f:
            self.data = f.read()
        magic, version, dims, vocab_len, dtype, _flags, _res = struct.unpack_from("<8sIIIIII", self.data, 0)
        assert magic == b"MCVEC1\0\0", f"bad magic: {magic!r}"
        self.dims = dims
        self.vocab_len = vocab_len
        self.dtype = dtype
        self.idx_off = 32
        self.vec_off = 32 + vocab_len * 12
        self.row_bytes = (dims * 2) if dtype == 1 else (2 + dims)
        self.hashes = [struct.unpack_from("<Q", self.data, self.idx_off + i * 12)[0] for i in range(vocab_len)]
        self.cache = {}

    def lookup(self, token: str):
        v = self.cache.get(token)
        if v is not None:
            return v
        h = fnv1a_64(token)
        i = bisect.bisect_left(self.hashes, h)
        if i >= self.vocab_len or self.hashes[i] != h:
            self.cache[token] = False
            return False
        w = struct.unpack_from("<f", self.data, self.idx_off + i * 12 + 8)[0]
        off = self.vec_off + i * self.row_bytes
        if self.dtype == 1:
            vec = np.frombuffer(self.data, dtype="<f2", count=self.dims, offset=off).astype(np.float32)
        else:
            sc = float(np.frombuffer(self.data, dtype="<f2", count=1, offset=off)[0])
            vec = np.frombuffer(self.data, dtype=np.int8, count=self.dims, offset=off + 2).astype(np.float32) * sc
        res = (vec, w)
        self.cache[token] = res
        return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--min-count", type=int, default=3)
    ap.add_argument("--min-npmi", type=float, default=0.40)
    ap.add_argument("--window", type=int, default=6)
    ap.add_argument("--alpha", type=float, default=0.55, help="weight on contextual vector vs compositional")
    ap.add_argument("--max-phrases", type=int, default=20000)
    args = ap.parse_args()

    mc = MCVecReader(args.model)
    con = sqlite3.connect(args.db)
    docs = [tokenize(r[0]) for r in con.execute("SELECT content FROM notes WHERE deleted_at IS NULL AND superseded_by IS NULL")]
    con.close()

    uni = Counter()
    bi = Counter()
    total_uni = 0
    total_bi = 0
    for t in docs:
        uni.update(t)
        total_uni += len(t)
        for i in range(len(t) - 1):
            bi[(t[i], t[i + 1])] += 1
            total_bi += 1

    selected = {}
    scored = []
    for (a, b), c in bi.items():
        if c < args.min_count or uni[a] < args.min_count or uni[b] < args.min_count:
            continue
        p_ab = c / max(1, total_bi)
        p_a = uni[a] / max(1, total_uni)
        p_b = uni[b] / max(1, total_uni)
        denom = -math.log(p_ab)
        npmi = (math.log(p_ab / (p_a * p_b)) / denom) if denom > 1e-9 else 0.0
        if npmi >= args.min_npmi:
            scored.append((npmi * math.log1p(c), (a, b)))
    scored.sort(reverse=True)
    for _, pair in scored[:args.max_phrases]:
        selected[pair] = np.zeros(mc.dims, dtype=np.float32)

    counts = Counter()
    w = args.window
    for t in docs:
        n = len(t)
        for i in range(n - 1):
            pair = (t[i], t[i + 1])
            if pair not in selected:
                continue
            acc = selected[pair]
            lo = max(0, i - w)
            hi = min(n, i + 2 + w)
            for j in range(lo, hi):
                if j == i or j == i + 1:
                    continue
                res = mc.lookup(t[j])
                if res is False:
                    continue
                vec, wt = res
                acc += vec * wt
                counts[pair] += 1

    entries = []
    for (a, b), ctx in selected.items():
        cn = float(np.linalg.norm(ctx))
        if cn < 1e-6:
            continue
        ctx = ctx / cn
        ra = mc.lookup(a)
        rb = mc.lookup(b)
        if ra is False and rb is False:
            continue
        comp = np.zeros(mc.dims, dtype=np.float32)
        if ra is not False:
            comp += ra[0] * ra[1]
        if rb is not False:
            comp += rb[0] * rb[1]
        comp_n = float(np.linalg.norm(comp))
        if comp_n > 1e-6:
            comp = comp / comp_n
            final = args.alpha * ctx + (1.0 - args.alpha) * comp
        else:
            final = ctx
        fn = float(np.linalg.norm(final))
        if fn < 1e-6:
            continue
        final = final / fn
        max_abs = float(np.max(np.abs(final)))
        scale = (max_abs / 127.0) if max_abs > 1e-8 else 1.0
        q = np.clip(np.rint(final / scale), -127, 127).astype(np.int8)
        key = f"{a} {b}"
        entries.append((fnv1a_64(key), scale, q))

    entries.sort(key=lambda x: x[0])
    # Deduplicate any hash collision
    dedup = []
    prev_h = None
    for h, sc, q in entries:
        if h != prev_h:
            dedup.append((h, sc, q))
            prev_h = h

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "wb") as f:
        f.write(struct.pack("<8sII", b"MCPHR1\0\0", mc.dims, len(dedup)))
        for idx, (h, _, _) in enumerate(dedup):
            f.write(struct.pack("<QI", h, idx))
        for _, sc, q in dedup:
            f.write(struct.pack("<f", sc))
            f.write(q.tobytes())

    sz_mb = os.path.getsize(args.out) / (1024 * 1024)
    print(f"wrote {len(dedup)} learned phrase vectors (dims={mc.dims}, i8) to {args.out} ({sz_mb:.2f} MB)")


if __name__ == "__main__":
    main()
