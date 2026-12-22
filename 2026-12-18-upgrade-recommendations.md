# MemoryCastle — Recommendations for Improving Engineering Memory

## 1. Intended use case

MemoryCastle should enable AI coding agents to work on large, long-running engineering projects while retaining architectural knowledge, historical decisions, experimental results and engineering constraints across independent sessions.

An AI agent starting a new session should be able to determine:

- What is the current implementation?
- Why was it implemented this way?
- What alternatives have already been attempted?
- Which approaches failed, and why?
- What performance characteristics have been measured?
- Which constraints must be preserved?
- What remains unresolved?

The primary objective should be maximum useful engineering knowledge per token, with minimum redundant exploration and computation.

———

## 2. Current strengths

Based on practical usage in AbhiGram, MemoryCastle already provides significant value through:

- Persistent cross-session engineering knowledge.
- Function-level historical context through memcastle links.
- Semantic and keyword-based retrieval.
- Historical benchmark preservation.
- Source-code range recommendations.
- Identification of potentially stale decisions.
- Reduced repetition of previous investigations.

The links --at functionality is particularly valuable because it allows agents to retrieve historical context directly from the code being modified.

———

## 3. Recommended improvements

### P0 — Decision lifecycle management

Problem: Relevant historical decisions and current decisions can appear together without sufficiently clear precedence.

Recommendation: Introduce an explicit decision lifecycle.

Proposed
    ↓
Accepted
    ↓
Implemented
    ↓
Verified
    ↓
Superseded

Additional terminal states should include Rejected and Abandoned.

MemoryCastle should maintain relationships between decisions, including:

- Supersedes
- Superseded by
- Refines
- Depends on
- Invalidates
- Confirms
- Contradicts

Intended use case: An AI agent investigating messaging performance should immediately discover the latest verified optimization while retaining access to earlier unsuccessful approaches.

### P0 — Standardized structured journals

Introduce machine-readable metadata alongside human-readable Markdown.

Suggested structure:

id: decision-20261218-004
title: Batch delivery completion records before WAL submission
created_at: 2026-12-18T11:52:00+05:30
updated_at: 2026-12-18T11:55:00+05:30

status: verified
type: performance-optimization
confidence: measured

scope:
  subsystem: messaging
  component: persistence

symbols:
  - run_wal_coordinator
  - run_post_commit_fanout_worker
  - submit_all

relationships:
  refines:
    - decision-20261218-003

verification:
  environment: local-macos-arm64
  workload: 5000-messages-per-second
  duration_seconds: 30
  result: passed

measurements:
  - metric: persistence_p95
    unit: milliseconds
    before: 12088.89
    after: 58.03

The Markdown body should contain:

- Context
- Decision
- Reasoning
- Constraints
- Rejected alternatives
- Measurements
- Verification
- Remaining limitations

Metadata should be automatically populated wherever possible. Agents should only provide information that cannot be reliably inferred.

### P0 — Relevance combined with recency

Problem: Semantic relevance alone can prioritize older information over newer engineering decisions.

Recommendation: Introduce lifecycle-aware ranking.

Suggested initial ranking factors:

| Factor | Proposed weight |
|---|---:|
| Exact symbol and file association | 30% |
| Semantic relevance | 25% |
| Decision validity and status | 20% |
| Recency | 15% |
| Verification and confidence | 10% |

These weights should be experimentally calibrated.

Additional rules:

- Explicit supersession should take precedence over ordinary ranking.
- Recent verified measurements should outrank older comparable measurements.
- Active architectural constraints should remain important regardless of age.
- Rejected approaches should surface when an agent is considering a similar approach.
- Same-day decisions should support timestamp-level ordering.

Intended use case: Searching for current persistence performance should surface the latest applicable measurements before historical baselines.

### P0 — Current engineering state

Introduce a command that retrieves the consolidated current understanding of a subsystem.

memcastle state messaging.persistence

Example output:

MESSAGING / PERSISTENCE

Current implementation
  Grouped WAL completion submission.

Latest verification
  5,000 messages/sec
  Persistence P95: 55–61 ms
  Missing receipts: 0

Active constraints
  Preserve durability before persistence confirmation.
  Preserve authenticated delivery acknowledgements.
  Maintain per-conversation ordering.

Known limitations
  Short-duration local benchmarks.
  Production-scale endurance unverified.

Relevant decisions
  D-004  Grouped completion writes
  D-003  Early ACK preservation

Historical decisions: 4 hidden

This state should be derived from indexed journals and evidence, with references back to original sources. It should avoid creating another independently maintained source of truth.

———

## 4. Improvements to memcastle links

### P0 — Symbol-specific decision retrieval

When an agent requests:

memcastle links run_wal_coordinator

The ideal response would be:

run_wal_coordinator

ACTIVE DECISIONS
  D-004  Group completion records before WAL submission.

INVARIANTS
  Confirm durability only after successful synchronization.
  Preserve individual completion results.

KNOWN FAILURE MODES
  Interleaved completion writes caused excessive syncs.
  Individual marker submission increased backlog.

LATEST MEASUREMENTS
  Persistence P95: 55–61 ms at 5k msg/s.

RELATED TESTS
  grouped_completion_recovery_keeps_only_unfinished_rows

READ
  message_shadow.rs:2405-2442

Additional history available: 3 decisions

The default response should be concise, with expandable sections.

### P1 — Transitive decision discovery

Decisions affecting a function may originate in its callers, dependencies or associated data structures.

Introduce:

memcastle links <symbol> --depth 2

Return only dependencies carrying relevant engineering decisions.

Avoid expanding the entire dependency graph unless explicitly requested.

### P1 — Change-impact analysis

Introduce:

memcastle impact <symbol>

Expected information:

- Active decisions potentially affected.
- Architectural invariants at risk.
- Relevant regression tests.
- Performance budgets.
- Dependent functions.
- Previous failures involving the same area.

Intended use case: Before optimizing a message ledger, an agent should discover that replacing an existing record could erase authenticated delivery acknowledgements.

### P1 — Symbol continuity across refactoring

Maintain historical associations when:

- Functions are renamed.
- Files are moved.
- Functions are split or merged.
- Implementations migrate between modules.
- Public interfaces remain stable while internals change.

Possible mechanisms include Git history, structural fingerprints, syntax-tree matching and symbol relationships.

———

## 5. Token efficiency and context management

### P0 — Session-aware duplicate suppression

MemoryCastle should track information already delivered during the current agent session.

When a previously retrieved decision appears again:

D-004  Already reviewed in this session. Unchanged.

Return the complete content again only when:

- The decision has changed.
- The associated implementation has materially changed.
- The agent explicitly requests it.
- The previous context is no longer available.

### P0 — Token-budgeted retrieval

Support explicit retrieval budgets.

memcastle links <symbol> --budget 300
memcastle search "<question>" --budget 500

Suggested modes:

| Mode | Intended purpose | Suggested budget |
|---|---|---:|
| Minimal | Routine edits | 100–200 tokens |
| Standard | Function investigation | 300–500 tokens |
| Detailed | Architectural decisions | 1,000–2,000 tokens |
| Complete | Historical investigation | Explicit request |

Allocate the budget dynamically according to relevance and task complexity.

### P1 — Progressive disclosure

Return information in layers:

Layer 1: Decision summary
Layer 2: Reasoning and constraints
Layer 3: Measurements and verification
Layer 4: Historical alternatives
Layer 5: Complete original journal

Most routine engineering tasks should be solvable using the first two layers.

### P1 — Shared retrieval across agents

For multi-agent workflows, support an optional shared knowledge cache.

Agents working on different components should be able to reuse previously computed search results, relevant decision references and code-index information.

Each agent should still explicitly receive the information required for its own context.

———

## 6. Treat measurements as first-class knowledge

Engineering measurements should support structured storage, comparison and historical tracking.

Example:

memcastle metrics messaging.persistence

Metric: Persistence P95
Workload: 5,000 messages/sec

12,088.89 ms    Original baseline
10,036.27 ms    Intermediate optimization
    58.03 ms    Grouped WAL submission
    55.23 ms    Subsequent optimization
    61.15 ms    Repeat verification

MemoryCastle should preserve:

- Hardware and operating system.
- Commit or source fingerprint.
- Workload configuration.
- Payload distribution.
- Test duration.
- Concurrency.
- Measurement units.
- Percentiles.
- Error counts.
- Benchmark validity.
- Raw evidence references.

Measurements from incompatible environments should be explicitly distinguished.

Intended use case: Prevent an AI agent from comparing a Linux server's process memory with a macOS benchmark that includes estimated kernel allocations.

———

## 7. Improve stale knowledge detection

The current stale-note concept is valuable and should be expanded.

Suggested classifications:

| Classification | Meaning |
|---|---|
| Current | Supporting implementation remains applicable |
| Possibly stale | Associated code has changed |
| Behavior changed | Relevant implementation changed materially |
| Superseded | A newer decision explicitly replaced it |
| Contradicted | New evidence conflicts with the decision |
| Unverified | Implementation exists without sufficient verification |
| Orphaned | Associated symbol no longer exists |

Formatting changes, comments and unrelated modifications should receive lower stale-risk scores than changes to behavior, control flow, data structures or interfaces.

———

## 8. Preserve negative knowledge

Failed experiments are often exceptionally valuable to future engineering work.

Introduce dedicated support for rejected approaches.

memcastle rejected messaging.persistence

Each rejected approach should capture:

- What was attempted.
- Why it appeared promising.
- What happened.
- Measured results.
- Why it was rejected.
- Conditions under which reconsideration would be appropriate.

This prevents agents from repeatedly spending time and tokens rediscovering unsuccessful approaches.

———

## 9. Measure MemoryCastle's own effectiveness

Introduce optional telemetry to evaluate retrieval quality.

memcastle stats --session

Suggested metrics:

| Metric | Purpose |
|---|---|
| Retrieval tokens consumed | Measure memory overhead |
| Duplicate tokens suppressed | Measure context efficiency |
| Relevant decisions retrieved | Evaluate usefulness |
| Stale decisions surfaced | Evaluate freshness |
| Search latency | Measure operational cost |
| Source lines avoided | Estimate exploration reduction |
| Journal references reused | Measure long-term value |
| Incorrect recommendations | Identify retrieval weaknesses |
| Estimated net token savings | Evaluate overall efficiency |

Token savings should be validated through controlled A/B experiments comparing equivalent engineering tasks with and without MemoryCastle.

Use the actual target model's tokenizer where available and clearly distinguish measured consumption from estimates.

The evaluation should also measure task correctness. Lower token consumption provides little value if it increases engineering mistakes.

———

## 10. Recommended implementation roadmap

| Priority | Feature | Expected impact |
|---|---|---|
| P0 | Structured journal metadata | Very high |
| P0 | Decision lifecycle and supersession | Very high |
| P0 | Relevance and recency ranking | Very high |
| P0 | Session-aware duplicate suppression | Very high |
| P0 | Symbol-specific decision retrieval | Very high |
| P0 | Token-budgeted responses | Very high |
| P1 | Consolidated subsystem state | High |
| P1 | Structured benchmark history | High |
| P1 | Change-impact analysis | High |
| P1 | Behavioral stale detection | High |
| P1 | Rejected approach tracking | High |
| P1 | Retrieval effectiveness telemetry | High |
| P2 | Cross-agent retrieval caching | Medium |
| P2 | Refactoring-aware symbol tracking | Medium |

## Final recommendation

MemoryCastle should evolve into a persistent engineering knowledge system for AI agents.

Git preserves implementation history. Code indexes preserve structural relationships. MemoryCastle can uniquely preserve engineering intent, decisions, constraints, experiments and accumulated understanding.

Its guiding design principles should be:

- Retrieve only what is relevant.
- Prefer current, verified knowledge.
- Avoid repeating previously delivered information.
- Preserve the reasoning behind decisions.
- Prevent the repetition of failed experiments.
- Minimize computation, data movement and token consumption.
- Always retain traceability to original evidence.

The ideal outcome is that an AI agent joining a mature project for the first time can make informed engineering decisions with much of the accumulated knowledge of an experienced project contributor, without repeatedly reconstructing that knowledge from source code and historical conversations.
