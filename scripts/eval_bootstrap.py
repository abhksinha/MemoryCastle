#!/usr/bin/env python3
"""Deterministic paired bootstrap CI evaluator (Section 8).

Compares two `memcastle eval` JSON reports over the same gold set:
- 10,000 resamples of intent groups within projects with a fixed seed.
- Reports delta MRR, 95% paired bootstrap CI, delta r@3, delta absent errors,
  and a release verdict (accept / revise / stop).
"""
import argparse
import json
import random
import sys
from collections import defaultdict


def reciprocal_rank(r):
    return 1.0 / r if r is not None else 0.0


def parse_project(label):
    if label.startswith("[") and "]" in label:
        return label[1 : label.index("]")]
    return "default"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base", help="Baseline eval JSON path")
    ap.add_argument("cand", help="Candidate eval JSON path")
    ap.add_argument("--seed", type=int, default=20261222)
    ap.add_argument("--resamples", type=int, default=10000)
    args = ap.parse_args()

    b = json.load(open(args.base))
    c = json.load(open(args.cand))

    b_map = {q: r for q, r in b.get("ranks", [])}
    c_map = {q: r for q, r in c.get("ranks", [])}
    keys = [q for q in b_map if q in c_map]
    if not keys:
        sys.exit("no overlapping queries between base and candidate")

    by_proj = defaultdict(list)
    for q in keys:
        by_proj[parse_project(q)].append(reciprocal_rank(c_map[q]) - reciprocal_rank(b_map[q]))

    obs_delta = sum(sum(v) for v in by_proj.values()) / len(keys)
    rng = random.Random(args.seed)
    projs = sorted(by_proj.keys())
    deltas = []
    for _ in range(args.resamples):
        tot = 0.0
        for p in projs:
            vals = by_proj[p]
            m = len(vals)
            tot += sum(vals[rng.randrange(m)] for _ in range(m))
        deltas.append(tot / len(keys))
    deltas.sort()
    lo = deltas[int(0.025 * args.resamples)]
    hi = deltas[int(0.975 * args.resamples)]

    d_r3 = c["recall_at_3"] - b["recall_at_3"]
    d_abs = c.get("absent_answered", 0) - b.get("absent_answered", 0)
    d_mrr = c["mrr"] - b["mrr"]

    if lo > 0.0 and d_mrr >= 0.0 and d_r3 >= 0.0 and d_abs <= 0:
        verdict = "accept"
    elif hi < 0.0 or d_abs > 0:
        verdict = "stop"
    else:
        verdict = "revise"

    out = {
        "n_queries": len(keys),
        "n_projects": len(projs),
        "seed": args.seed,
        "resamples": args.resamples,
        "delta_mrr": round(obs_delta, 4),
        "ci95_low": round(lo, 4),
        "ci95_high": round(hi, 4),
        "delta_recall_at_3": round(d_r3, 4),
        "delta_absent_errors": d_abs,
        "verdict": verdict,
    }
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
