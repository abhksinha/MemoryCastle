# Graph-guided journal ranking in pure Rust

Developer handoff · MemoryCastle 1.0.48 · 22 December 2026

**Start with a replay of existing results.** Measure whether the correct note has a useful connection to another strong result. If the graph rarely distinguishes correct notes from distractors, skip graph propagation and proceed to answer verification.

This plan updates the ranking experiments in [Adaptive retrieval](adaptive-retrieval.md). Use the tighter limits below. Keep the frozen 512d int8 Potion model, current RRF pool, MaxSim, bilinear bigrams and Newton-fitted fusion. No external inference, network calls, new neural reranker or dependency on future feedback.

| Metric | Reported baseline | Release requirement |
|---|---:|---:|
| October four-suite mean MRR | 0.754 | ≥0.754 |
| Gold-blind MRR | 0.557 | ≥0.560, stretch 0.650 |
| December dev MRR | 0.674 | ≥0.674 |
| October absent errors | 10/44 | ≤10/44 |
| December dev absent errors | 2/8 | ≤2/8 |
| Hard in-domain absent errors | 9/16 | ≤3/16 for the combined system |
| Apple M5 median query time, ~13k chunks | 19.6 ms | ≤20 ms |
| Peak process RSS | ~47 MB | ≤60 MB |

These starting figures come from the developer's benchmark report. Rerun the baseline on the same snapshot as every variant. The thresholds are proposed acceptance criteria. No gain has been measured for this plan.

## 1. Measure graph coverage and ranking headroom

### 1. END GOAL
Determine how many paraphrase errors a graph reranker could realistically fix before building one.

### 2. Detailed instruction for achieving the end goal.
- Pin the executable, source diff, model, database snapshot, graph generation and feature flags. Disable experimental rerankers. Keep existing graph bonuses enabled in the reference. Exclude experiment notes and evaluation feedback. Leave the sealed suite unopened.
- Trace [journal search](../src/search.rs#L550-L603). Static search already adds 0.35 for direct file or symbol matches, 0.15 for a symbol's defining file, and up to 0.20 for working-set context. Note links do not receive the direct bonus. [Call-neighbor ranking](../src/graph.rs#L556-L572) and [local PageRank](../src/code.rs#L7230) are available elsewhere.
- Capture note IDs and ranks at four boundaries for each labeled question — candidate pool, before confidence filtering, after filtering and deduplication but before truncation, and final output. Use the evaluator's accepted answers and cutoff. Keep labels out of scoring.
- Classify each miss by its first cause — missing candidate, filtered answer, answer outside the first 15 distinct surviving notes, or misordered within those 15. Only the last category is recoverable by the first reranker.
- For each surviving candidate, check for support from a **different** top-five note through an explicit reference, shared resolved symbol or shared file. Report support rates separately for correct and wrong candidates at similar baseline ranks. Split results by project and by presence of an explicit code identifier.
- Calculate an optimistic MRR bound by moving the first supported correct note in the eligible set to rank one and leaving all other queries unchanged. Average reciprocal ranks using the same denominator as the baseline. If the bound cannot reach the target, report the shortfall before expanding scope. If there is no headroom, stop this branch.

**Review output** — A table of miss counts, supported positives and distractors, oracle MRR, and three real paths from failed queries. Include disconnected notes.

## 2. Build a compact graph with trustworthy edges

### 1. END GOAL
Make structural evidence available within roughly 0.4 ms of remaining median latency, without letting common files dominate.

### 2. Detailed instruction for achieving the end goal.
- Add a proposed `src/journal_graph.rs` module. Reuse existing link extraction and code-definition resolution. Key nodes by project, type and stable local ID. Resolve symbols to a definition in the owning file. Skip ambiguous names, unresolved references and cross-project edges.
- Begin with explicit note references, note-to-symbol links and note-to-file links. Keep direction for references. Count a repeated link once per note. Never treat supersession as endorsement. Exclude superseded notes from propagation while preserving historical search behavior.
- Build sorted adjacency arrays during indexing, including reverse postings and the distinct active-note degree of each entity. Use compact integer IDs, offsets and edge kinds. Avoid a dense note-by-note matrix, per-hit SQL and whole-project allocations during search.
- Start with a maximum of 16 linked entities per note, preferring rarer entities with stable ID tie breaks. Compute degree **before** trimming. Test caller/callee edges separately only after the simpler graph wins. Follow the existing call-neighbor precedent of excluding broad hubs.
- Version the derived data by project, link generation, code-index generation and format. Publish complete generations atomically. Invalidate on note edits, deletion, supersession and code reindex. Missing, stale or malformed data must produce baseline results. Measure index build time, cold loading and resident bytes.

**Review output** — Edge counts by kind, unresolved rate, degree distribution, notes with no links, memory footprint and a test for isolation between projects with identical symbol names.

## 3. Rerank with evidence from other notes

### 1. END GOAL
Promote a relevant decision when independent retrieved notes point to the same specific implementation. Preserve every existing abstention decision.

### 2. Detailed instruction for achieving the end goal.
- Add a proposed `MEMORYCASTLE_GRAPH_RANK=off|shadow|apply`, default `off`. In [search](../src/search.rs#L780-L811), run on the static path after `hits = keep` and before `hits.truncate(opts.k)`. In shadow mode record proposed changes without mutating results. Leave confidence, candidate membership and exact-ID precedence intact.
- Take the first 15 distinct notes in baseline order. Use one representative per note. Reorder only those representative slots, retaining the relative order of ties. If duplicate chunks could precede their representative, move the whole note group consistently or skip that case. Keep verified identifier winners fixed.
- Use the first five distinct notes as seeds. For seed rank r, use weight `1/r`, normalized across all seeds. Do not use labels, synthetic question links or the candidate's own seed weight as evidence for itself.
- For each pair of different notes i and j, intersect their sorted entity lists. Compute an Adamic–Adar score `A(i,j) = Σ 1/ln(degree(e))` over distinct shared entities of degree at least two. Compute symbol and file channels separately. Skip the file contribution if the same shared symbol already explains that file.
- Start with symbols alone. Then test files and explicit references one at a time. For the combined experiment use `L(i,j) = A_symbol + 0.5 A_file + I(j explicitly references i)`. Saturate repeated support using `G(i) = Σ[j ≠ i] seed_weight(j) × L(i,j)/(1+L(i,j))`. This bounds G between zero and one.
- Try `score_new = score_base + β G` with β in {0, 0.05, 0.10, 0.20} on development folds only. Use the final static ordering score. Break ties by original rank. Preserve the existing graph trace and add separate fields for G, delta, contributing seed and strongest path. Test excluding entities already rewarded by direct or bridge bonuses.
- Use a fixed iteration order, finite-value checks and reusable buffers. At most 75 candidate–seed comparisons are needed before excluding self-pairs. Empty support, β = 0 and disabled mode must reproduce the original ranking exactly. Verify CLI, MCP and multiple-wording searches.

**Review output** — A paired rank-difference report showing every new top-one error and the graph path responsible. A pure reorder must leave the number of empty result sets unchanged.

## 4. Test Personalized PageRank only if it adds independent evidence

### 1. END GOAL
Find out whether longer paths recover decisions that direct shared-neighbor scoring misses.

### 2. Detailed instruction for achieving the end goal.
- Proceed only if stage 1 identifies useful paths beyond shared entities. Reuse [CsrGraph and ppr_push_csr](../src/graph_math.rs#L622). The code-exploration graph uses code nodes. Construct an explicit journal projection with a local ID mapping.
- Build a deterministic subgraph of at most 64 nodes and 256 directed edges around the seeds. Include the candidate notes, their most specific entities and verified references. Test one additional high-confidence code-call edge as a separate variant. Cap expansion by stable edge priority. Normalize outgoing weights and verify the routine's handling of weights and dangling nodes against a tiny exact calculation.
- Start offline with continuation probability 0.65, epsilon 0.0001 and a 256-push limit per seed. Run each seed separately, exclude its contribution to itself, then combine incoming scores using the stage 3 seed weights. This prevents restart mass and return cycles from counting as independent support.
- Record residual mass, pushes and cap hits. Reject unreliable approximations. Compare with stage 3 at identical candidate membership. Do not stack both bonuses unless a separate ablation supports it. If query-time work exceeds the budget, test precomputed sparse seed neighborhoods and measure their full memory and invalidation costs.

**Review output** — Incremental wins over shared-neighbor scoring, new errors and end-to-end cost. Keep the simpler method if gains are inconclusive.

## 5. Verify the requested fact independently of graph popularity

### 1. END GOAL
Reduce hard in-domain false positives without imposing strict lexical coverage on symptom-based paraphrases.

### 2. Detailed instruction for achieving the end goal.
- Implement a separate proposed `MEMORYCASTLE_EVIDENCE=off|shadow|apply`. A post-gate reorder cannot reduce absent errors. Evaluate this verifier independently before combining it with graph ranking.
- Start with explicit requests for a count, duration, size, rate or numeric transition. Distinguish a request for a value from a question about how a measurement works. Reuse existing numeric token rules. Exclude version strings, issue IDs and digits inside identifiers.
- At index time record sentence offsets, normalized quantities, units, ranges, negation and section identity. Include explicit statements such as “no fixed limit.” Keep links to original source spans. Exclude examples and rejected settings as evidence of an adopted value unless the question asks about them.
- Check the candidate's relevant sentence and adjacent sentence for the requested property, compatible value type and relation. A number elsewhere in the note is insufficient. For a claimed transition, verify old and new values in the correct direction. A question about a symptom alone imposes no numeric requirement.
- Example — A retry policy mentioning five attempts does not establish a backoff multiplier. A decision stating that the delay doubles after each retry supports a multiplier of two even without a written numeral.
- If local evidence is incomplete, inspect at most two explicit, current, same-project note references with matching property context. A shared file or a high PageRank score cannot prove a fact. Return the supporting note and span when linked evidence is used. If the output cannot surface that evidence, leave the case unresolved.
- Record supported, contradicted or unresolved in shadow mode. For high-precision value requests only, test suppressing unsupported candidates among the already accepted results. Abstain when none survives. Never resurrect a filtered answer. Preserve existing behavior for unclassified questions and verified ID navigation.
- Pair each hard absent intent with an independently authored answerable control of the same form. Include unit conversions, written numbers, explicit absence of a limit, unrelated quantities and historical settings. Report correct answers lost alongside false positives removed. Do not tune individual rules to the 16 known questions.

**Review output** — A confusion table by intent, a source span for each supported decision and all newly suppressed correct answers. Treat the small hard suite as a regression check.

## 6. Validate and release the smallest winning configuration

### 1. END GOAL
Demonstrate an improvement on unseen questions under the Apple M5 latency and memory limits, with a one-step rollback.

### 2. Detailed instruction for achieving the end goal.
1. Compare the baseline, shared-neighbor ranking alone, optional PageRank alone, evidence verification alone and the best ranker plus verification. Freeze candidate retrieval and current Newton weights throughout. Add a degree-preserving shuffled-edge control offline to check whether real links outperform popularity alone.
2. Only if the graph feature generalizes, test adding G to the existing regularized pairwise Newton fit. Use identical post-gate candidates and leave one suite out. Fit and select parameters inside training folds. Replace the manual bonus when using the fitted coefficient. Never count it twice.
3. Run `cargo test --locked` and `cargo build --release --locked`. Use `memcastle eval --gold "$GOLD" --json` with the pinned release binary and original project mappings. Capture per-query results separately if the summary omits ranks. Compare enabled and disabled modes in the same build and against the original binary.
4. Repeat five interleaved warm passes on the same M5 and report per-suite p50, p95, pooled p50, cold start and peak process RSS. Include graph lookup, verifier and cache misses. Do not average suite medians to claim the pooled latency target. Disable detailed tracing for timing.
5. Report candidate recall, MRR, recall@3 and @10, correct answers lost, absent errors and rank changes by project. Use paired resampling by intent within project, with 10,000 fixed-seed repeats. Protect exact-ID fixtures and require no recall@3 regression. Report uncertainty when samples are too small to establish a gain.
6. Lock the configuration before opening the sealed suite. Require the table's ranking and resource limits for a ranking release, unchanged absent counts for ranking alone, and the full table for the combined release. Require independent held-out improvement for the claimed benefit. Leave inconclusive features disabled.
7. Roll back by setting both proposed flags to `off`. Confirm byte-equivalent ranked IDs, confidence and abstentions on the frozen fixtures. Save a journal decision with the measured result and rejected variants.

**First developer checkpoint** — Submit stage 1 only, with the baseline manifest, miss breakdown, oracle bound and example paths. Decide whether to build stage 3, pursue answer verification first or stop. No production ranking change is needed for that review.
