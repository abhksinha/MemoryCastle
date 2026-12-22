#!/usr/bin/env python3
"""Ultra-fast exact LOSO-CV optimizer over `MC_EVAL_DUMP` JSONL (sub-second!)."""
import json, math, os, sys
from collections import defaultdict

SUITES = ["gold.json", "gold-blind.json", "gold-memorycastle.json", "gold-rushtex.json"]
NAMES = ["ms", "bm25", "rm3", "hd", "gcos_c", "spec", "px", "bi"]
W0 = [1.0, 1.0, 0.4, 0.3, 0.4, 0.4, 0.3, 0.25]


def load_data(dump_dir, gdir):
    out = {}
    for s in SUITES:
        gold = json.load(open(os.path.join(gdir, s)))["questions"]
        dmap = {}
        for line in open(os.path.join(dump_dir, s + ".jsonl")):
            d = json.loads(line)
            dmap[d["q"]] = d
        out[s] = []
        for q in gold:
            d = dmap.get(q["question"])
            if d is not None:
                out[s].append({"q": q["question"], "ans": q["answer"], "proj": q["project"], "d": d})
    return out


def eval_suites(data, suites, w, gate_fn, note_agg="max", agg_a=0.0, top1_gate=True):
    mrrs, r3s, r10s = [], [], []
    abs_tot, abs_err = 0, 0
    for s in suites:
        ranks = []
        for item in data[s]:
            ans = item["ans"]
            hits = item["d"]["hits"]
            has_bi = item["d"]["has_bi"]
            scored = []
            for h in hits:
                zf = h["zf"]
                sc = sum(w[j] * zf[j] for j in range(7)) + (w[7] * zf[7] if has_bi else 0.0)
                if h["sup"]:
                    sc -= 0.35
                conf = gate_fn(h)
                if h.get("idb"):
                    conf = max(conf, 0.36)
                scored.append((sc, conf, h["p"]))
            scored.sort(key=lambda x: x[0], reverse=True)
            if top1_gate:
                if not scored or scored[0][1] < 0.36:
                    scored = []
                else:
                    scored = [x for x in scored if x[1] >= 0.36]
            else:
                scored = [x for x in scored if x[1] >= 0.36]
            # Aggregate per note
            by_note = defaultdict(list)
            for sc, conf, p in scored:
                by_note[p].append(sc)
            notes = []
            for p, vals in by_note.items():
                best = vals[0]
                if note_agg == "max2" and len(vals) >= 2:
                    best = best + agg_a * vals[1]
                elif note_agg == "top3" and len(vals) >= 2:
                    best = best + agg_a * sum(vals[1:3]) / len(vals[1:3])
                notes.append((best, p))
            notes.sort(key=lambda x: x[0], reverse=True)
            if not ans:
                abs_tot += 1
                if notes:
                    abs_err += 1
                    ranks.append(None)
                else:
                    ranks.append(1)
            else:
                rk = None
                for i, (_, p) in enumerate(notes[:10], 1):
                    if p == ans:
                        rk = i
                        break
                ranks.append(rk)
        n = len(ranks)
        mrrs.append(sum(1.0 / r for r in ranks if r is not None) / n)
        r3s.append(sum(1 for r in ranks if r is not None and r <= 3) / n)
        r10s.append(sum(1 for r in ranks if r is not None and r <= 10) / n)
    return {"mrr": sum(mrrs) / len(mrrs), "per": mrrs, "r3": sum(r3s) / len(r3s), "r10": sum(r10s) / len(r10s), "abs": abs_err, "abs_tot": abs_tot}


def sigmoid(x):
    if x >= 0:
        e = math.exp(-x)
        return 1.0 / (1.0 + e)
    e = math.exp(x)
    return e / (1.0 + e)


def fit_newton(diffs, w0, lam=0.1, iters=30):
    if not diffs:
        return list(w0)
    w = list(w0)
    n = float(len(diffs))
    for _ in range(iters):
        g = [2.0 * lam * (w[j] - w0[j]) for j in range(8)]
        H = [[(2.0 * lam if i == j else 0.0) for j in range(8)] for i in range(8)]
        for d in diffs:
            dot = sum(w[j] * d[j] for j in range(8))
            s = sigmoid(-dot)
            c = s * (1.0 - s)
            for i in range(8):
                g[i] -= (s * d[i]) / n
                for j in range(8):
                    H[i][j] += (c * d[i] * d[j]) / n
        if max(abs(x) for x in g) < 1e-8:
            break
        # Gaussian elimination
        A = [H[i][:] + [-g[i]] for i in range(8)]
        for col in range(8):
            piv = max(range(col, 8), key=lambda r: abs(A[r][col]))
            A[col], A[piv] = A[piv], A[col]
            if abs(A[col][col]) < 1e-12:
                break
            for r in range(col + 1, 8):
                f = A[r][col] / A[col][col]
                for k in range(col, 9):
                    A[r][k] -= f * A[col][k]
        step = [0.0] * 8
        for r in range(7, -1, -1):
            step[r] = (A[r][8] - sum(A[r][k] * step[k] for k in range(r + 1, 8))) / (A[r][r] or 1.0)
        for j in range(8):
            w[j] += 0.5 * step[j]
    return w


def build_diffs(data, suites, top_neg=5):
    diffs = []
    for s in suites:
        for item in data[s]:
            ans = item["ans"]
            if not ans:
                continue
            hits = item["d"]["hits"]
            pos = [h for h in hits if h["p"] == ans]
            if not pos:
                continue
            p_best = max(pos, key=lambda h: h["score"])
            negs = [h for h in hits if h["p"] != ans]
            negs.sort(key=lambda h: h["score"], reverse=True)
            for neg in negs[:top_neg]:
                diffs.append([p_best["zf"][j] - neg["zf"][j] for j in range(8)])
    return diffs


def main():
    dump_dir = sys.argv[1]
    gdir = os.path.expanduser("~/.local/share/memorycastle")
    data = load_data(dump_dir, gdir)

    base_gate = lambda h: max(0.0, min(1.0, h["gcos_c"] + 0.2 * h["ms"] + 0.008 * h["bm"]))
    b = eval_suites(data, SUITES, W0, base_gate, top1_gate=True)
    print(f"BASE W0 (top1_gate=True) : mrr={b['mrr']:.4f} per={[round(x,3) for x in b['per']]} r@3={b['r3']:.3f} r@10={b['r10']:.3f} abs={b['abs']}/{b['abs_tot']}")

    # 1. Exact Newton-Raphson LOSO-CV across all 4 suites!
    print("\n=== Strict Leave-One-Suite-Out CV (Newton-Raphson Pairwise Logistic) ===")
    for lam in [0.05, 0.2, 0.5, 1.0, 2.0, 5.0]:
        oof_mrr, oof_r3, oof_abs, oof_tot = [], [], 0, 0
        ws = []
        for hold in SUITES:
            train = [s for s in SUITES if s != hold]
            diffs = build_diffs(data, train, top_neg=5)
            w = fit_newton(diffs, W0, lam=lam)
            ws.append(w)
            r = eval_suites(data, [hold], w, base_gate, top1_gate=True)
            oof_mrr.append(r["mrr"]); oof_r3.append(r["r3"])
            oof_abs += r["abs"]; oof_tot += r["abs_tot"]
        w_avg = [round(sum(x[j] for x in ws) / 4, 2) for j in range(8)]
        print(f"  lam={lam:4.2f}  OOF mrr={sum(oof_mrr)/4:.4f} per={[round(x,3) for x in oof_mrr]} r@3={sum(oof_r3)/4:.3f} abs={oof_abs}/{oof_tot}  w_avg={w_avg}")

    # 2. Multi-chunk note aggregation sweep (max2)
    print("\n=== Multi-chunk note aggregation (best + alpha * 2nd_best) ===")
    for a in [0.05, 0.10, 0.15, 0.20, 0.30, 0.40]:
        r = eval_suites(data, SUITES, W0, base_gate, note_agg="max2", agg_a=a, top1_gate=True)
        print(f"  alpha={a:.2f}  mrr={r['mrr']:.4f} per={[round(x,3) for x in r['per']]} r@3={r['r3']:.3f} abs={r['abs']}/{r['abs_tot']}")

    # 3. Top-1 gate feature sweep (strictly checking abs <= 12/44)
    print("\n=== Top-1 gate sweep (gcos_c + a*ms + b*bm >= th, abs <= 12/44) ===")
    best = None
    for a in [0.15, 0.20, 0.25, 0.30, 0.35]:
        for b_bm in [0.004, 0.008, 0.012, 0.016]:
            for th in [0.30, 0.32, 0.34, 0.36, 0.38, 0.40, 0.42]:
                gfn = lambda h, a=a, b_bm=b_bm, th=th: max(0.0, min(1.0, h["gcos_c"] + a * h["ms"] + b_bm * h["bm"])) * (0.36 / th)
                r = eval_suites(data, SUITES, W0, gfn, top1_gate=True)
                if r["abs"] <= 12 and (best is None or r["mrr"] > best[0]):
                    best = (r["mrr"], a, b_bm, th, r)
    if best:
        _, a, b_bm, th, r = best
        print(f"  BEST(abs<=12): a={a} b={b_bm} th={th} -> mrr={r['mrr']:.4f} per={[round(x,3) for x in r['per']]} r@3={r['r3']:.3f} abs={r['abs']}/{r['abs_tot']}")


if __name__ == "__main__":
    main()
