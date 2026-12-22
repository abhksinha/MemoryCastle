#!/usr/bin/env python3
"""Convert a Model2Vec / Potion model directory (`tokenizer.json` +
`model.safetensors`) into MemoryCastle's zero-dep `MCVEC1` static embedding
format (`static_vec.bin`).

Usage:
  python3 scripts/convert_model2vec.py /path/to/potion-base-8M \
      ~/.local/share/memorycastle/models/static/static_vec.bin --i8

Requires only `safetensors` and `numpy` (standard Python packages).
"""
import argparse, json, os, struct, sys

MAGIC = b"MCVEC1\x00\x00"
VERSION = 1
DTYPE_F16 = 1
DTYPE_I8 = 2


def fnv1a64(s: str) -> int:
    h = 0xcbf29ce484222325
    for b in s.encode("utf-8"):
        h ^= b
        h = (h * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
    return h


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("src_dir", help="Model2Vec / Potion directory with tokenizer.json and model.safetensors")
    ap.add_argument("dst_file", help="Output static_vec.bin path")
    ap.add_argument("--i8", action="store_true", help="Quantize rows to i8 + f16 scale (2x smaller)")
    ap.add_argument("--dims", type=int, default=0, help="Optional Matryoshka truncation width")
    args = ap.parse_args()

    try:
        import numpy as np
    except ImportError:
        sys.exit("Need numpy: pip install numpy")

    tok_path = os.path.join(args.src_dir, "tokenizer.json")
    st_path = os.path.join(args.src_dir, "model.safetensors")
    tok_json = json.load(open(tok_path, "r", encoding="utf-8"))
    vocab = tok_json["model"]["vocab"]

    try:
        from safetensors import safe_open
        with safe_open(st_path, framework="numpy") as f:
            key = "embeddings" if "embeddings" in f.keys() else list(f.keys())[0]
            emb = f.get_tensor(key).astype("float32")
    except ImportError:
        # Pure-stdlib safetensors reader (no `safetensors` dependency required).
        with open(st_path, "rb") as sf:
            hdr_len = struct.unpack("<Q", sf.read(8))[0]
            hdr = json.loads(sf.read(hdr_len).decode("utf-8"))
            keys = [k for k in hdr.keys() if k != "__metadata__"]
            key = "embeddings" if "embeddings" in keys else keys[0]
            meta = hdr[key]
            dtype_map = {"F32": np.float32, "F16": np.float16, "I8": np.int8}
            dt = dtype_map.get(meta["dtype"])
            if dt is None:
                sys.exit(f"Unsupported safetensors dtype: {meta['dtype']} (install safetensors)")
            start, end = meta["data_offsets"]
            sf.seek(8 + hdr_len + start)
            raw = sf.read(end - start)
            emb = np.frombuffer(raw, dtype=dt).reshape(meta["shape"]).astype("float32")

    dims = emb.shape[1]
    if args.dims and args.dims < dims:
        emb = emb[:, :args.dims]
        dims = args.dims

    rows = {}
    whole_n = 0
    sub_n = 0
    for raw_tok, idx in vocab.items():
        if idx >= emb.shape[0]:
            continue
        if raw_tok.startswith("##"):
            clean = raw_tok[2:].strip().lower()
            if len(clean) < 2 or not clean.isalnum():
                continue
            key_tok = "##" + clean
            h = fnv1a64(key_tok)
            if h not in rows:
                rows[h] = (1.0, emb[idx])
                sub_n += 1
        else:
            clean = raw_tok.lstrip("Ġ▁").strip().lower()
            if len(clean) < 2 or not clean.isalnum():
                continue
            h = fnv1a64(clean)
            if h not in rows:
                rows[h] = (1.0, emb[idx])
                whole_n += 1

    ordered = sorted(rows.items(), key=lambda kv: kv[0])
    dtype = DTYPE_I8 if args.i8 else DTYPE_F16
    os.makedirs(os.path.dirname(os.path.abspath(args.dst_file)), exist_ok=True)
    with open(args.dst_file, "wb") as out:
        out.write(MAGIC)
        out.write(struct.pack("<IIIIII", VERSION, dims, len(ordered), dtype, 0, 0))
        for h, (w, _) in ordered:
            out.write(struct.pack("<Qf", h, w))
        for _, (_, v) in ordered:
            if args.i8:
                max_abs = float(np.max(np.abs(v)))
                scale = max_abs / 127.0 if max_abs > 1e-12 else 1.0
                out.write(np.float16(scale).tobytes())
                q = np.clip(np.round(v / scale), -127, 127).astype("int8")
                out.write(q.tobytes())
            else:
                out.write(v.astype("float16").tobytes())

    size_mb = os.path.getsize(args.dst_file) / (1024 * 1024)
    print(f"wrote {len(ordered)} tokens ({whole_n} whole + {sub_n} ##subword, {dims}d, {'i8' if args.i8 else 'f16'}) -> {args.dst_file} ({size_mb:.2f} MB)")


if __name__ == "__main__":
    main()
