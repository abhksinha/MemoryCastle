# Make AST parsing the default, rebuild the code index and benchmark retrieval

Developer handoff · MemoryCastle 1.0.49 · 22 December 2026

**Deliver a default-on parser, a safe migration and a paired benchmark report.** A normal installation should use syntax trees for supported files without configuration. Keep the scanner available for other languages, recovery and controlled comparisons. Measure code accuracy and journal retrieval separately.

The current [code indexer](../src/code.rs#L84) uses scanner version 27. The current [directed journal reranker](../src/journal_graph.rs#L104) reads note references. It cannot consume new call edges directly. This plan therefore includes an explicit experiment connecting AST-derived edges to ranking.

All new flags, modules and report paths below are proposed interfaces. The historical 1.0.48 figures are context only. Establish a new baseline from the same 1.0.49 source snapshot used for the experiment.

## 1. Make syntax-aware extraction the default

### 1. END GOAL
Use pure-Rust parsers for Rust, JavaScript, TypeScript and Python. Preserve existing language coverage and make the active parser observable.

### 2. Detailed instruction for achieving the end goal.
1. Add a shared extraction interface under `src/code/`. Route [full indexing](../src/code.rs#L84), [incremental indexing](../src/code.rs#L1359), refresh, CLI and MCP through the same dispatcher. Audit direct calls to `definitions`, `imports`, `calls_in`, span detection and live symbol lookup so they agree with persisted facts.
2. Implement Rust first using [rust-analyzer syntax](https://docs.rs/ra_ap_syntax/), then JS/JSX/TS/TSX using [Oxc](https://docs.rs/oxc_parser/), then Python and stubs using a compatible Rust parser such as Ruff. Select the grammar from the extension and project dialect. Test each adapter in isolation. Count languages actually shipped.
3. Before pinning crates, check licenses, transitive dependencies and the repository's Rust 1.85 minimum. Run locked builds on the minimum toolchain and the release toolchain. If an adapter needs newer Rust, evaluate a compatible release or alternative. Document any remaining scanner-only language. Keep C-based parser runtimes and external services out of the default parser path.
4. Include accepted adapters in the normal release and pure-Rust no-ML builds. Introduce `MEMORYCASTLE_CODE_PARSER=auto|scanner|ast-strict`. Unset means `auto`. Use the AST adapter by default, `scanner` to reproduce the old extractor, and `ast-strict` to fail benchmark runs when a supported file unexpectedly falls back. Unsupported languages retain the scanner in every mode and are counted separately.
5. Parse once per changed file. Emit compact facts and release parser arenas immediately. Bound concurrent work by file size. Preserve ignore rules and existing file limits. In auto mode recover valid regions when safe, otherwise fall back once for the whole file. Never merge duplicate AST and scanner results for the same region. Report fallback reason, language and path without logging source text.

**Review check** — A clean install with no environment overrides must report AST extraction for valid supported fixtures. A malformed file must not prevent indexing the rest of the project.

## 2. Extract reliable graph relationships

### 1. END GOAL
Give graph consumers precise source spans and trustworthy call relationships while preserving uncertainty about dynamic dispatch.

### 2. Detailed instruction for achieving the end goal.
- Emit language, project-relative path, qualified container, symbol name, kind, signature location, body range, imports and call sites. Retain byte offsets internally and convert to the existing one-based inclusive line convention at the storage boundary. Test CRLF, UTF-8 and multiple declarations on one line.
- Separate syntax extraction from name resolution. For a call such as `payment.execute()`, record the receiver expression and method name. Resolve a target only when scope, imports or trusted compiler data support it. Retain unresolved sites for diagnostics. Never generate one definite call to every matching method name.
- Start with definitions, calls and imports. Add explicit implementation or inheritance edges only where the grammar supplies evidence. Record source location, extractor, resolution method and confidence. Preserve compiler-imported edges and their provenance across rebuilds. Avoid counting the same call twice.
- Keep code and journal semantics distinct. An AST can show that a function calls another function. Require journal evidence before asserting that a decision fixes a symptom or rejects an alternative.
- Use a stable symbol key across rebuilds. Reconcile note-to-symbol links, definition spans, body hashes and stale-code warnings. Invalidate cached graph neighborhoods and refresh affected code-definition vectors when their inputs change. Preserve user-authored notes, feedback and journal embeddings.

**Review check** — Add fixtures for shadowed names, same-named methods in different modules, aliases, nested functions, closures, macros, decorators, JSX, comments, strings and partially edited files. Include missing, ambiguous and cross-project targets.

## 3. Rebuild existing code indexes safely

### 1. END GOAL
Upgrade existing scanner indexes automatically, including unchanged source files, and make interrupted upgrades and rollback safe.

### 2. Detailed instruction for achieving the end goal.
1. Bump `CODE_VERSION` from 27 to the next available revision. Persist an extraction fingerprint covering mode, enabled adapters, grammar versions and resolution rules. Record actual parser and fallback status per file. A mode or parser change must invalidate affected facts even when content hash, size and mtime match.
2. Check the fingerprint before every shortcut in `index`, `index_paths` and `refresh`. On first use after upgrade, schedule or run a complete code rebuild for the affected project. A partial refresh must never mark an entire project migrated.
3. Implement **`memcastle reindex --code --project NAME --json`** as a forced code-only rebuild using the same dispatcher. Preserve the existing journal-only behavior when `--code` is absent. Reject incompatible embedding-space options. Today `graph --code` invokes the indexer and `sync` refreshes it, but neither establishes a forced rebuild by itself.
4. Build into a staging generation or transaction. Resolve cross-file references after collecting definitions. Validate project isolation, dangling edges, row counts and source ranges before atomically publishing the generation and fingerprint together. A crash or cancellation must leave the prior complete index readable. Prevent concurrent CLI and MCP writers from publishing conflicting generations.
5. After publication, run a no-change refresh and require zero reparsed files. Then edit, rename and delete files, change an import target without touching its callers, and compare incremental output with a clean rebuild. Extend [the existing parity test](../tests/efficiency_suite.rs#L60). Compare canonical facts and edges independent of SQLite row IDs.
6. Verify rollback by selecting `scanner` and forcing a code-only rebuild. Compare against the frozen scanner baseline. Unset the override and confirm the normal migration returns the project to AST mode. Verify journal content and journal-vector checksums throughout.

**Review check** — Report files scanned, parsed by each adapter, skipped, recovered, fallen back and removed, plus definition and edge counts, elapsed time, peak RSS and index bytes. Include one interrupted rebuild test.

## 4. Benchmark parser quality before attributing retrieval gains

### 1. END GOAL
Establish whether the default parser produces more correct code facts per unit of indexing cost than the previous scanner.

### 2. Detailed instruction for achieving the end goal.
- Freeze repository revisions, local diffs, toolchain, binary checksum, model checksum, configuration and a consistent SQLite snapshot. Use a SQLite backup or a closed and checkpointed database. Give every arm its own writable copy and isolated `MEMORYCASTLE_HOME`. Verify the project roots and source revisions match the indexed notes. Never benchmark against a live user store.
- Use the same candidate binary for both modes. Also run the original scanner build once to check that the new scanner mode reproduces it. Keep graph ranking, evidence filtering, feedback updates and optional rerankers off. Use the same static model in both arms.
- Build a manually reviewed reference set per language. Sample independently of either extractor, including difficult files and ambiguous calls. Label complete definitions and call sites inside sampled scopes so missed edges are measurable. Keep generated fixtures and real-project results separate. Include true negative examples.
- Score definition precision, recall and F1, exact span accuracy, call-site F1, resolved caller-to-callee F1, import F1, unresolved rate and false definite edges. Match project, path, qualified name and site. A correct call site with an incorrect target counts as a target error. Report micro totals and per-language results.
- Measure forced full build, unchanged refresh, single-file edit, rename/delete and branching changes. Run five interleaved repetitions after warm-up. Separate cold and warm runs. Record wall time, files/s, peak indexing RSS, database size, binary size and fallback frequency. Report indexing memory separately from search memory.
- Run `cargo test --locked` and the repository's release and no-ML builds. Add a test that compares default mode with explicit auto mode. Run the following template **after implementing the proposed CLI** from each pinned checkout. Supply absolute paths and a fresh snapshot copy per mode. Repeat with fresh copies for timing.

```bash
set -eu
for mode in scanner auto; do
  export MEMORYCASTLE_HOME="$RUN_ROOT/$mode"
  export MEMORYCASTLE_CODE_PARSER="$mode"
  export MEMORYCASTLE_GRAPH_RANK=off MEMORYCASTLE_EVIDENCE=off
  export MEMORYCASTLE_STATIC_MODEL="$POTION_FILE"
  "$BIN" reindex --code --project "$PROJECT" --json > "$RUN_ROOT/$mode-index.json"
  "$BIN" eval --code "$CODE_GOLD" --details --json > "$RUN_ROOT/$mode-code.json"
done
```

**Review check** — Show paired errors fixed and introduced. More edges alone do not establish better extraction. Do not include scanner fallbacks in the AST-only quality score. Also report end-to-end auto-mode results including all fallbacks.

## 5. Test whether better code edges improve journal retrieval

### 1. END GOAL
Separate the effect of the parser from the effect of teaching the ranker to use code relationships.

### 2. Detailed instruction for achieving the end goal.
1. Run `links`, `trace`, `explore`, `impact` and code-discovery evaluation against both indexes. Record Hit@1, Recall@8, MRR, path validity and abstention. Include questions with known identifiers and symptom-only questions.
2. Add a separate **experimental**, default-off code-edge signal. Start with the first 15 distinct surviving notes and five distinct seeds. Resolve note symbols in project scope. Count one verified caller/callee hop between different notes, deduplicate paths and downweight broad hubs. Skip ambiguous targets, stale references and superseded notes. No new candidates or changes to confidence gates in this experiment.
3. Log the contributing seed, symbol pair, call-site location and score delta in shadow mode. Keep identifier slots and note diversity intact. Measure support rates at matched ranks for correct and incorrect candidates. Stop if correct notes rarely have distinct support. Do not add PageRank until simpler edges show measurable value.
4. Replay the following arms with fixed candidate limits, query order, existing fusion weights and evidence filtering off. Hold the existing directed-reference bonus off throughout the primary comparison.

| Arm | Extractor | Experimental call-edge ranking | Question answered |
|---|---|---|---|
| A | Scanner | Off | What is the baseline? |
| B | Default AST | Off | What changes through existing consumers? |
| C | Scanner | On | How useful are existing call edges? |
| D | Default AST | On | Do AST edges improve the same ranker? |

5. Report B−A, D−C and the interaction `(D−B)−(C−A)`. Report candidate changes separately from rank changes. Use an additional fixed-candidate replay to isolate reranking. Run the existing directed-reference and soft-evidence combination as a separate compatibility check.
6. Run `"$BIN" eval --gold "$GOLD" --meaning --json` once per unsealed suite per arm, preserving the original project mappings. Use gold, blind, MemoryCastle, rushtex, December dev, Gold-100 and hard in-domain absent. Keep the sealed suite closed during development. Do not pool overlapping suites as independent evidence.
7. Report the historical four-suite mean, answerable-only MRR, Recall@3/10, candidate recall, absent errors and per-query rank changes. Count abstentions separately because existing evaluation rewards correctly empty answers. Use paired bootstrap intervals grouped by intent within project. Disclose small sample sizes and repeated benchmark tuning.

**Review check** — A parser can improve code navigation even if journal MRR is unchanged. Claim a graph-assisted retrieval gain only when paired results support it.

## 6. Ship the default and document the outcome

### 1. END GOAL
Release AST indexing by default for validated languages while keeping search fast, reproducible and reversible.

### 2. Detailed instruction for achieving the end goal.
- Require deterministic canonical output, successful migration and rollback, incremental/full parity, no cross-project edges and no loss of imported compiler facts. Require improved real-code extraction accuracy with no material regression in resolved-target precision per enabled language. Publish failures and sample counts.
- For an adapter that fails, fix it or retain the scanner for that language and document the exception. Do not require users to opt into validated AST adapters. Keep the new call-edge ranker independently switchable.
- On the Apple M5 with approximately 13k chunks, target **≤20 ms pooled query p50 and ≤60 MB peak query RSS**. Instrument per-query timing if necessary. Report p95 and cold-start cost. Compare full indexing cost separately. If the scanner already misses the latency target, report the absolute miss and paired delta.
- Require no regression in answerable MRR, Recall@3, absent errors or exact-ID fixtures for the default configuration. Investigate each lost top-one result. Freeze settings before any final held-out validation. Leave experimental ranking off if the result is inconclusive.
- Write `recommendations/ast-benchmark-results.md` with the manifest, commands, per-language accuracy, migration checks, resource measurements, four-arm results, representative regressions and rollback procedure. Label each adapter **default**, **fallback** or **deferred**. Record the final decision in the project journal.

**First review** — Demonstrate Rust default extraction on a scanner-v27 snapshot, a forced code-only rebuild, an unchanged refresh, rollback and one paired code benchmark. Then repeat for the remaining adapters and run the complete retrieval comparison.
