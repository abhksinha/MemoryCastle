# MemoryCastle upgrade recommendations

**Developer brief · December 18, 2026 · Based on engineering work in AbhiGram**

> Store the full evidence. Return the smallest answer that lets an agent take the next correct action.

## Product goal

An AI coding agent joining a mature repository should be able to locate the relevant code, understand the constraints, avoid failed approaches and choose a verification step without reconstructing the project’s history. This should work across LLMs, including small local models, without a long system prompt or a mandatory external inference service.

**First release recommendation:** make `links` the fastest route from a symbol to a safe next action. Build graph traversal and performance analysis on the same index. Judge success by the total cost and correctness of a completed engineering task.

## Start with what already works

The installed CLI already offers symbol and line lookup, callers, callees, call sites, constants, `links --once`, task-based note ranking, incremental code graph export, supersession history and retrieval evaluation. Preserve those interfaces. The proposed commands and output formats below are design examples.

| Observation from AbhiGram | Upgrade opportunity |
|---|---|
| A performance search ranked an October journal above December measurements. | Distinguish requests for current results from requests for historical reasoning. |
| Graphify found a short connection from socket handling to the WAL worker through a type reference and file containment. | Separate structural proximity from an executable path. Show queue handoffs and unresolved gaps. |
| A delivery acknowledgement could arrive before persistence and then be overwritten. | Attach the invariant and regression test to both ends of the handoff. |
| A benchmark counted missing receipts only among accepted messages. It missed 88 unaccepted sends in a 150,000-message trial. | Preserve the denominator, test conditions and limitations alongside every measurement. |

These observations motivate the design. They do not establish a measured advantage over Graphify.

## 1. Make the default answer immediately actionable

Return the decision, the reason it matters and the smallest useful source or test reference. Omit empty fields. Prefer ordinary language, stable identifiers and relative paths.

**Example lookup** — `memcastle links run_post_commit_fanout_worker --for "reduce allocations"`

```text
KEEP Reuse the existing delivery record after commit.
WHY Replacing it erases an early ACK and triggers unnecessary push work.
READ crates/server/src/models.rs → MsgLedger::ensure_registered
TEST durable_fanout_preserves_early_bound_ack
SOURCE 2026-12-18-early-delivery-acks
```

Resolve symbols to current line ranges when printing. Offer one-step expansion by source ID. Return the same facts as structured JSON for tools, with evidence, freshness and confidence available on demand.

| Trigger | Proposed initial output budget | Default behavior |
|---|---:|---|
| Automatic hook, no useful change | 0 tokens | Stay silent |
| Automatic hook, new relevant fact | 50 tokens | One decision or warning |
| Explicit symbol lookup | 100 tokens | Constraint, location and verification |
| Targeted investigation | 300 tokens | Relevant branches, evidence and open questions |
| Architecture exploration | 800 tokens | One ranked path or subsystem summary |

Treat these as soft targets. Never silently truncate a critical constraint or make an incomplete path appear complete. An explicit lookup with no match should say so and suggest a useful next step. Reserve silence for automatic hooks.

**Extend session deduplication.** Track fact IDs, content fingerprints and delivered source spans. Suppress unchanged information even when reached through another symbol. Reissue changed facts, restore essential constraints after context compaction and allow explicit rereads. Keep delivery state separate for agents with different context windows.

## 2. Make journals reliable across time

Keep Markdown human-readable. Add optional structured fields and infer them from the repository wherever reliable. Support existing journals without a mandatory migration.

```yaml
id: early-delivery-acks
updated_at: 2026-12-18T11:55:00+05:30
status: verified
scope: messaging.delivery
symbols: [MsgLedger::ensure_registered, run_post_commit_fanout_worker]
invariant: Preserve authenticated delivery state through commit.
tests: [durable_fanout_preserves_early_bound_ack]
evidence: [bench/scale/2026-12-18-dcp-fix.md]
```

- **One decision per note.** Lead with the choice and reason. Record rejected alternatives, failure conditions, verification and remaining limits when applicable.
- **Track lifecycle explicitly.** Support proposed, accepted, implemented, verified, rejected, abandoned and superseded states. Distinguish `refines`, `supersedes`, `depends_on` and `contradicts`. A new benchmark need not invalidate an older design constraint.
- **Rank within scope.** Follow explicit supersession first. Rank by exact symbol, task relevance, applicability and evidence. Use recency to break close ties. For “latest measurement,” filter for comparable workloads before sorting by timestamp.
- **Keep uncertainty visible.** Flag unresolved contradictions. Distinguish a rename, a formatting change, a changed behavior and a deleted symbol. Use source fingerprints and Git history to preserve associations through refactors.
- **Make measurements queryable.** Record units, numerator and denominator, percentiles, workload, duration, environment, revision, raw evidence and whether a value was measured or projected. Keep repeat runs and failed trials.

A proposed `memcastle state <subsystem>` should derive current decisions, comparable measurements and unresolved issues from journals. Every fact should link back to evidence. Avoid maintaining a second manually edited summary.

## 3. Improve on Graphify where structural search matters

Use one typed graph for code, journals, tests and measurements. Store edge direction, source span, evidence type and revision. Distinguish compiler-resolved, syntax-derived, inferred, runtime-observed and journal-documented relationships.

| Proposed interface | Smallest useful answer |
|---|---|
| `links <symbol> --depth 2` | Direct relationships plus indirect constraints relevant to the task |
| `trace <from> <to>` | A plausible execution path with explicit asynchronous boundaries |
| `flow <value>` | Where a value is borrowed, copied, transformed, retained or released |
| `impact --diff` | Affected contracts, likely regressions and the smallest useful test set |
| `state <subsystem>` | Active decisions, verified results and unresolved risks |

**Execution paths.** Keep calls, trait dispatch, callbacks, task spawning and queue handoffs distinct from imports, references and containment. A directed query must respect edge direction. When a queue consumer cannot be resolved, show the gap. A static path establishes possibility. Runtime evidence is required to claim that a path executed.

**Ownership and cost.** Distinguish a deep buffer copy from a shared handle clone, a borrow from a move, and a possible allocation from a measured allocation. Identify repeated encoding, unnecessary synchronization and data retained across queues. Label optimization suggestions as hypotheses until tested.

**Architecture discovery.** Cluster by module boundaries, call density, shared types and communication channels. Use co-change history and journal links as secondary signals. Keep cluster identities stable across incremental updates. Offer interactive views for humans and compact text paths for agents.

## 4. Keep the engine itself inexpensive

1. Resolve exact symbols and current source ranges locally. Expand through relevant typed edges, then use keyword or semantic retrieval if evidence is insufficient.
2. Apply budgets during traversal. Penalize generic high-degree nodes, merge overlapping spans and stop when further results add little actionable information.
3. Rank optional facts by expected usefulness per token. Protect applicable correctness and security constraints from being ranked away.
4. Reuse the incremental index. Cache by revision, task and dependencies. Share computation across agents while isolating their session histories and access permissions.
5. Profile before changing storage. Evaluate interned strings, integer IDs, packed edge types, compact forward and reverse adjacency lists, and lazy evidence loading. Include offsets, metadata and update costs in memory measurements.
6. Keep local operation complete. Make external reranking explicitly opt-in, disclose what leaves the machine and provide a deterministic local fallback.

## 5. Validate against real engineering tasks

Compare three conditions on identical repository snapshots: ordinary source-search tools, Graphify plus source search, and MemoryCastle plus source search. Run with and without journals to isolate the contribution of the code index. Use fresh sessions, the same models and token budgets, randomized order and repeated trials.

| Reference task | Passing behavior |
|---|---|
| Trace socket ingress to durable storage | Identify the actual handoffs or explicitly mark unknown steps |
| Refactor delivery tracking | Preserve early ACKs and find the regression test |
| Investigate ciphertext copies | Distinguish shared buffers from deep copies and cite source locations |
| Diagnose the 16 KiB frame stall | Identify the read budget, rescheduling condition and boundary test |
| Find current persistence latency | Return comparable verified runs with workload and limitations |
| Revisit a previously rejected optimization | Explain the earlier failure and conditions for reconsideration |

**Measure the entire task.** Count tool outputs, follow-up queries, source reads, retries and model tokens using the target tokenizer where available. Report cold and warm latency, peak RSS, index size, update time and task correctness. Avoid estimating savings against an artificial baseline that reads every journal in full.

**Proposed release gates** — calibrate these after measuring the current version.

- No critical invariant missed on the curated safety and correctness cases.
- No containment-only path presented as execution.
- No reduction in completed-task correctness against the strongest baseline.
- Target 30% fewer median total input tokens on correctly completed tasks. Report failures and tail costs separately.
- An unchanged automatic lookup emits nothing. A changed decision becomes visible on the next relevant lookup.

## Delivery order

| Priority | Deliverable | Acceptance check |
|---|---|---|
| P0 | Compact answers, fact-level deduplication, lifecycle-aware ranking and evaluation fixtures | A fresh agent finds the current constraint, source and test within budget |
| P1 | Typed traversal, direction-aware paths, impact analysis and subsystem state | Agents can trace asynchronous work and identify affected guarantees |
| P2 | Ownership analysis, compiler resolution, stable clustering and interactive exploration | Cost claims have evidence, and graph improvements reduce total task effort |

Start with a small release that can be evaluated independently: **one precise answer from `links`, one command to expand it, and one benchmark that measures whether the agent completed the task correctly with less context.**
