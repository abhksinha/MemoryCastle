#!/usr/bin/env bash
# Fast, cached end-to-end benchmark for pure-Rust static MemoryCastle (`MCVEC1`).
# Caches the converted `static_vec.bin` (30.5 MB) and pre-embedded snapshot DB
# under `$MC_BENCH_CACHE` (default: ~/.cache/memorycastle/bench) so ranking
# changes evaluate all 4 gold sets in ~6 seconds instead of re-downloading.
#
# Usage:
#   scripts/bench_static.sh              # reuse cached model + DB snapshot (~6s)
#   scripts/bench_static.sh --reindex    # reuse cached model, re-embed fresh copy
#   scripts/bench_static.sh --keys       # also print B-17, StatusLayers.kt, ML-KEM-1024
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CACHE="${MC_BENCH_CACHE:-$HOME/.cache/memorycastle/bench}"
BIN="${MC_BENCH_BIN:-$ROOT/target/noml/release/memcastle}"
GOLD_DIR="${MC_GOLD_DIR:-$HOME/.local/share/memorycastle}"
PROD_DB="${MC_PROD_DB:-$HOME/.local/share/memorycastle/memory.db}"
STATIC_BIN="$CACHE/static_vec.bin"
SNAP_DB="$CACHE/bench-memory.db"
MODEL_URL="https://huggingface.co/minishlab/potion-retrieval-32M/resolve/main"

DO_REINDEX=0
SHOW_KEYS=0
for arg in "$@"; do
    case "$arg" in
        --reindex) DO_REINDEX=1 ;;
        --keys) SHOW_KEYS=1 ;;
        *) echo "unknown arg: $arg" >&2; exit 2 ;;
    esac
done

mkdir -p "$CACHE"

# 1. Build/reuse converted 512d i8 MCVEC1 table (one-time download).
if [ ! -f "$STATIC_BIN" ]; then
    echo "=== [1/3] One-time download & convert potion-retrieval-32M -> 512d i8 ==="
    SRC="$CACHE/src_tmp"
    mkdir -p "$SRC"
    python3 - "$MODEL_URL" "$SRC" <<'PYEOF'
import os, sys, time, urllib.request
base, dst_dir = sys.argv[1], sys.argv[2]
for name in ("tokenizer.json", "model.safetensors"):
    dst = os.path.join(dst_dir, name)
    for attempt in range(20):
        have = os.path.getsize(dst) if os.path.exists(dst) else 0
        req = urllib.request.Request(f"{base}/{name}", headers={"Range": f"bytes={have}-"} if have else {})
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                total = int(r.headers.get("Content-Length", "0")) + have
                mode = "ab" if (have and r.status == 206) else "wb"
                if mode == "wb": have = 0
                with open(dst, mode) as f:
                    while (ch := r.read(262144)):
                        f.write(ch); have += len(ch)
                if total == 0 or have >= total:
                    print(f"  downloaded {name}: {have/1e6:.1f} MB", flush=True)
                    break
        except Exception as e:
            print(f"  retry {attempt+1} {name} (have={have}): {e}", flush=True)
            time.sleep(2)
    else:
        raise SystemExit(f"failed to download {name}")
PYEOF
    python3 "$ROOT/scripts/convert_model2vec.py" --i8 "$SRC" "$STATIC_BIN"
    rm -rf "$SRC"
else
    echo "=== [1/3] Reusing cached $STATIC_BIN ($(du -h "$STATIC_BIN" | cut -f1)) ==="
fi

# 2. Build/reuse pre-embedded snapshot DB (read-only copy of prod DB).
TMP_HOME="$(mktemp -d -t mc_bench_run.XXXXXX)"
trap 'rm -rf "$TMP_HOME"' EXIT
export MEMORYCASTLE_HOME="$TMP_HOME"
export MEMORYCASTLE_STATIC_MODEL="$STATIC_BIN"

if [ "$DO_REINDEX" -eq 1 ] || [ ! -f "$SNAP_DB" ]; then
    echo "=== [2/3] Reindexing snapshot DB (13k chunks) ==="
    cp "$PROD_DB" "$TMP_HOME/memory.db"
    python3 - "$BIN" <<'PYEOF'
import subprocess, sys, time
t0 = time.perf_counter()
subprocess.run([sys.argv[1], "reindex", "--space", "new"], check=True)
print(f"  reindex wall: {time.perf_counter()-t0:.2f}s")
PYEOF
    cp "$TMP_HOME/memory.db" "$SNAP_DB"
else
    echo "=== [2/3] Reusing cached snapshot $SNAP_DB ==="
    cp "$SNAP_DB" "$TMP_HOME/memory.db"
fi

# 3. Evaluate all 4 journal gold sets.
echo "=== [3/3] Evaluating 4 journal gold sets ($("$BIN" --version)) ==="
python3 - "$BIN" "$GOLD_DIR" <<'PYEOF'
import json, os, subprocess, sys, time
bin_p, gdir = sys.argv[1], sys.argv[2]
sets = ["gold.json", "gold-blind.json", "gold-memorycastle.json", "gold-rushtex.json"]
t_all = time.perf_counter()
mrrs=[]; r3s=[]; r10s=[]; abst=0; abss=0; amrrs=[]
for g in sets:
    gp = os.path.join(gdir, g)
    t0 = time.perf_counter()
    p = subprocess.run([bin_p, "eval", "--gold", gp, "--meaning"], capture_output=True, text=True, check=True)
    dt = time.perf_counter() - t0
    obj = json.loads(p.stdout)
    qs = json.load(open(gp))["questions"]
    ar = [r[1] for q, r in zip(qs, obj["ranks"]) if q["answer"]]
    am = sum(1.0/r for r in ar if r) / len(ar)
    mrrs.append(obj["mrr"]); r3s.append(obj["recall_at_3"]); r10s.append(obj["recall_at_10"])
    abst += obj["absent"]; abss += obj["absent_answered"]; amrrs.append(am)
    print(f"  {g:24s} mrr={obj['mrr']:.3f} r@3={obj['recall_at_3']:.3f} r@10={obj['recall_at_10']:.3f} abs={obj['absent_answered']}/{obj['absent']} ans={am:.3f} p50={obj['p50_ms']:.1f}ms p95={obj['p95_ms']:.1f}ms rss={obj['peak_rss_mb']:.1f}MB ({dt:.2f}s)")
print(f"  {'AVERAGE':24s} mrr={sum(mrrs)/4:.3f} r@3={sum(r3s)/4:.3f} r@10={sum(r10s)/4:.3f} abs={abss}/{abst} ans={sum(amrrs)/4:.3f}  (total eval: {time.perf_counter()-t_all:.2f}s)")
print("  REF Gemma2 (512d FULL) : mrr=0.742 r@3=0.757 r@10=0.797 abs=10/44 ans=0.729 p50=120-138ms rss=295MB")
PYEOF

if [ "$SHOW_KEYS" -eq 1 ]; then
    echo "=== Key queries ==="
    "$BIN" search "B-17" --project AbhiGram --meaning --explain
    "$BIN" search "what do we know about StatusLayers.kt" --project AbhiGram --meaning --explain
    "$BIN" search "ML-KEM-1024 hot loop optimisation" --project AbhiGram --meaning --explain
fi
