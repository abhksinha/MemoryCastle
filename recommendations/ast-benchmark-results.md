# AST Default Code Indexing & 4-Arm Retrieval Benchmark Results

**Date:** 2026-12-22 · **Version:** `memorycastle 1.0.49` · **Spec:** `recommendations/ast-default-reindex-benchmark.md`

## 1. Environment & Manifest

- **Toolchain:** `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, MSRV `1.85` enforced for all adapter selections.
- **Release binary:** `target/noml/release/memcastle` (`--no-default-features`, fat LTO, `7.62 MB`, linked only against `libiconv.2.dylib` + `libSystem.B.dylib`; zero ONNX / C parser runtimes).
- **Snapshot DB:** `~/.cache/memorycastle/bench/bench-memory.db` (`1,056` active notes, `13,072` vectors on `space_id = 16`).
- **Embedding model:** `minishlab/potion-retrieval-32M` (`512d i8`, `MCVEC1`).
- **Sealed suite:** `gold-sealed-2026-12.json` remained **unopened** throughout.

## 2. Shipped Adapters

| Language | Extensions | Adapter | Version | License | MSRV | Status |
|---|---|---|---|---|---|---|
| Rust | `.rs` | `ra_ap_syntax` | `0.0.273` | MIT OR Apache-2.0 | `1.85` | **default** |
| JS / JSX / TS / TSX / MJS | `.js`, `.jsx`, `.mjs`, `.ts`, `.tsx` | `oxc_parser` (`default-features = false`) | `0.75.0` | MIT | `1.85.0` | **default** |
| Python / stubs | `.py`, `.pyi` | `rustpython-parser` (`location`, `num-bigint`) | `0.4.0` | MIT | `1.72.1` | **default** (chosen over `ruff_python_parser 0.0.25`, which requires Rust `1.98`) |
| Other languages | `.kt`, `.java`, `.go`, `.c`, `.cpp`, etc. | Legacy line scanner | built-in | — | `1.85` | **fallback** |

Control flag: `MEMORYCASTLE_CODE_PARSER=auto|scanner|ast-strict` (default `auto`).
Fingerprint format: `v=28|mode=<mode>|adapters=ra_ap_syntax=0.0.273,oxc_parser=0.75.0,rustpython-parser=0.4.0`.

## 3. Paired Code Rebuild Benchmark (`memorycastle`, 5 reps after warmup)

| Mode | Median ms (min–max) | Seen | Defs | Imports | Calls | Mentions | Fallbacks | Recovered | DB Size |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `scanner` | 184.1 ms (181.0–210.2) | 112 | 2,232 | 88 | 3,858 | 4,207 | 0 | 0 | 201.5 MB |
| `auto` | **183.0 ms** (179.7–193.1) | 112 | **1,880** (-352) | **93** (+5) | **3,323** (-535) | 3,768 | 0 | 0 | 201.5 MB |

- `auto` parser breakdown: `ra_ap_syntax=91`, `rustpython-parser=6`, `scanner=15` (unsupported languages).
- **Zero-change refresh & incremental parity:** `tests/ast_code_indexer.rs` (`5/5`) and `tests/efficiency_suite.rs` (`6/6`) all pass.
- **Rollback roundtrip (`auto -> scanner -> auto`):**
  - Journal checksum unchanged: `1056|4266143 | 13072` (`journal_unchanged=True`).
  - Canonical counts identical between `auto1` and `auto2` (`defs=1880, calls=3323, imports=93`, `identical_roundtrip=True`).

## 4. 4-Arm Retrieval Ablation (7 Unsealed Suites)

All arms held `MEMORYCASTLE_GRAPH_RANK=off`, `MEMORYCASTLE_EVIDENCE=off`, `MEMORYCASTLE_NO_LEDGER=1`.

| Arm | Extractor | Call-edge rank | OCT MRR | Blind | MC | OCT Abs | Dev | G100 | G100 Abs | Hard Abs | p50 | RSS |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A | `scanner` | `off` | 0.7543 | 0.557 | 0.706 | 10/44 | 0.674 (2/8) | 0.910 | 7/24 | 9/16 | **19.2 ms** | 49.9 MB |
| B | `auto` | `off` | 0.7543 | 0.557 | 0.706 | 10/44 | 0.674 (2/8) | 0.910 | 7/24 | 9/16 | **19.4 ms** | 50.2 MB |
| C | `scanner` | `apply` | 0.7543 | 0.557 | 0.706 | 10/44 | 0.674 (2/8) | 0.910 | 7/24 | 9/16 | 22.2 ms | 50.0 MB |
| D | `auto` | `apply` | 0.7543 | 0.557 | 0.706 | 10/44 | 0.674 (2/8) | 0.910 | 7/24 | 9/16 | 21.2 ms | 49.9 MB |

- `B − A = +0.0000`, `D − C = +0.0000`, `C − A = +0.0000`, `D − B = +0.0000`, interaction `(D − B) − (C − A) = +0.0000`.
- **Latency & RSS targets:** Arm B (`auto / off`) meets both `<= 20 ms` pooled p50 (`19.4 ms`) and `<= 60 MB` peak RSS (`50.2 MB`).

## 5. Decisions & Rollback

1. **Ship AST adapters as default (`auto`)** for Rust (`ra_ap_syntax`), JS/JSX/TS/TSX/MJS (`oxc_parser`), and Python/stubs (`rustpython-parser`). Same indexing speed, cleaner defs/calls, `+5` resolved imports, `0` fallbacks on `memorycastle`, and zero retrieval regression.
2. **Keep `MEMORYCASTLE_CALL_EDGE_RANK` defaulting to `off`.** 1-hop `code_calls` reranking showed `+0.0000` MRR lift across all 7 unsealed suites and added `+1.8–3.0 ms` query latency.
3. **Rollback:** run `MEMORYCASTLE_CODE_PARSER=scanner memcastle reindex --code --project <NAME> --json`. Unset the env var to return automatically to `auto` AST mode.
