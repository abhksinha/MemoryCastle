# MemoryCastle | Better retrieval from journal evidence

Developer handoff · 2026-12-22 · Starting point 1.0.48

Can a frozen 512-dimensional int8 Potion model retrieve the right engineering decision when the next agent uses unfamiliar words? Start with sections 1–2. Submit each stage separately for review. Sections 5–7 are conditional experiments. Keep normal search local and deterministic throughout.

The [recorded comparison](../memorycastle/journal/2026-12-22-potion-512d-vs-embeddinggemma-2.md#L13-L19) gives the following historical reference. These figures have not been rerun for this plan.

| System | Mean MRR | Blind MRR | Recall@3 | False answers on absent queries | Median latency | RSS |
|---|---:|---:|---:|---:|---:|---:|
| Potion pipeline | .740 | .533 | .798 | 12/44 | 28–39 ms | ~48 MB |
| EmbeddingGemma 2 | .742 | .565 | .757 | 10/44 | 120–138 ms | ~295 MB |

The .093 gain since 1.0.36 includes a dimension change. Isolate every new effect below. A win applies only to the evaluated workloads.

## 1. Establish a reproducible comparison

### 1. END GOAL
Measure gains on future questions while keeping evaluation data out of learning.

### 2. Detailed instruction for achieving the end goal.
- Pin the baseline executable, source including uncommitted changes, model checksum, project IDs, configuration, hardware and database snapshot. Use isolated copies for each run. Disable automatic downloads and evaluation writes to production history.
- Reproduce the four historical suites using their original project mappings. Run `memcastle eval --project "$PROJECT" --gold "$GOLD" --json` per suite. Use `--compare "$BASELINE_BIN"` for compatible schemas. Save the full output and explain discrepancies before tuning.
- Treat previously consulted suites as regression tests. Within each project, split sessions chronologically into training, development and sealed test periods. Group duplicate intents across agents and exclude repeats from the unseen-intent slice. Freeze notes and feedback at the cutoff. Have an independent reviewer label acceptable note IDs and genuinely absent questions before viewing rankings.
- Add a replay harness if `src/eval.rs` cannot load frozen learning state. Prove it exercises the same learned channels as interactive search with a fixture whose rank changes only when history is loaded. Confirm repeated runs leave the snapshot unchanged.
- Record per-query ranks, candidate membership before reranking, abstention, latency and peak RSS. Report per-project and equal-weight project averages. Compute reciprocal rank as zero for misses and abstentions on answerable queries. Report absent errors separately. Preserve historical metrics under their original definitions.

## 2. Test richer journal entries first

### 1. END GOAL
Help an agent find a decision by symptom, terminology or rejected approach without filling search results with speculative synonyms.

### 2. Detailed instruction for achieving the end goal.
- Extend draft guidance in `src/draft.rs` and the agent guide. Preserve one decision per note, current headings, file and symbol links, and existing supersession rules. Keep all additions optional.
- Put the observed symptom in Context. State the choice and reason in the first Decision sentence. Put alternatives and failure conditions in Rejected. Record evidence and applicability limits in Measured or Open. Include at most two alternate phrasings actually observed in the original task or issue. Omit unknowns.
- Example for a hypothetical note, using existing headings

  > **Context** — A restart repeats an already acknowledged job. The issue calls this “duplicate delivery.”
  >
  > **Decision** — Persist the acknowledgement before releasing the job because a restart can otherwise enqueue it again.
  >
  > **Rejected** — Increasing the retry delay leaves the restart window open.

- Build paired indexes from the same source material and stable note IDs. Keep authors blind to evaluation questions. Compare original and enriched notes with identical ranking and history. Measure unseen-intent MRR, median note length, retrieved tokens and false hits where a rejected choice appears to be current. Preserve compatibility with old notes.

## 3. Establish reliable project-local feedback

### 1. END GOAL
Learn from verified outcomes across sessions without reinforcing accidental reads or leaking information between repositories.

### 2. Detailed instruction for achieving the end goal.
- Audit `src/learned.rs`, `Context::search` and `src/policy.rs`. Preserve existing question matching as a baseline. Keep online policy updates disabled during experiments.
- Add an explicit local confirmation action tied to a recorded search and note ID. Verify project membership. Record outcome, session, timestamp and note revision. A read alone is weak evidence. Use only explicit helpful or incorrect labels for the first experiment. Unread results remain unlabeled.
- Deduplicate each project, session, normalized question and note revision. Make corrections replace previous votes. Exclude evaluation, synthetic and automatic recall events. Respect disabled logging. Rebuild derived data after deletion, revision or supersession.
- Test duplicate events, retractions, simultaneous agents, project isolation and an empty history. Require identical baseline rankings when disabled or when no usable evidence exists. Report distinct confirmed intents per project before deciding whether training is feasible.

## 4. Test sparse term associations

### 1. END GOAL
Recover relevant notes missing from the candidate set because the question and decision use different vocabulary.

### 2. Detailed instruction for achieving the end goal.
- From helpful pairs in section 3, collect distinct normalized query terms and distinct title or Decision terms. Reuse existing tokenization and stopword handling. Exclude secrets, paths and exact identifiers from expansion. Count each term pair once per deduplicated example.
- Let N be the number of examples, a and b the numbers containing the respective query and note terms, and c the number containing both. Start with `weight = c/(c+5) × max(0, ln(cN/(ab)))`. Skip pairs with fewer than three supporting sessions. Retain eight neighbors per query term, breaking ties lexically. These constants are initial hypotheses.
- Build a versioned sparse table offline per project. At search time take at most two expansions in total. Retrieve up to ten extra lexical candidates, merge by note ID and rerank against the original query. Keep expansion evidence separate from verbatim matches, exact-ID bypass, confidence gates and feedback labels.
- Compare baseline, existing learned questions, and learned questions plus expansion. Measure candidate recall@50, final ranks and absent errors separately. Inspect every new false answer. Drop expansion if it adds candidates without improving final retrieval. Test ambiguous terms and negation explicitly.

## 5. Adapt ranking only when the correct note is already retrieved

### 1. END GOAL
Improve ordering while preserving reliable abstention and exact-identifier behavior.

### 2. Detailed instruction for achieving the end goal.
- Proceed only if error analysis shows frequent ranking misses inside the candidate pool and enough explicitly judged pairs to evaluate. Start from the actual coefficients in `static_rerank_hits` in `src/search.rs`. Export existing standardized features before metadata adjustments.
- For a confirmed helpful and confirmed incorrect note from the same query, form d = helpful features minus incorrect features. Fit weights w offline by minimizing mean `log(1 + exp(-w·d)) + λ‖w−w₀‖²`, where w₀ is the shipped vector. Use stable softplus, fixed ordering and deterministic optimization. Choose λ on development sessions only.
- Freeze metadata adjustments, identifier rules and abstention thresholds. Compare against fixed weights using identical candidates. Log changes in the top result and confidence. If evidence is sparse or gains disappear across time splits, retain shipped weights.

## 6. Evaluate a low-rank embedding correction only for residual misses

### 1. END GOAL
Test whether project-specific semantic adaptation adds measurable value beyond journaling, sparse expansion and ranking.

### 2. Detailed instruction for achieving the end goal.
- Proceed only if verified paraphrase misses remain and the training data support a separate validation set. Keep Potion frozen. Apply `q′ = normalize(q + U(Vᵀq))` to the global query vector only. Leave stored vectors and token MaxSim unchanged. Preserve the original vector for confidence gates.
- Use 512 × r matrices. Compare r = 4, 8 and 16. Rank 16 costs 65,536 bytes for float32 weights alone. Initialize U to zero and V to a fixed seeded nonzero matrix so the first update can learn. Fall back to q for invalid or zero outputs.
- Train on the same verified pairs using pairwise logistic loss on corrected cosine differences with L2 regularization. Test identity at initialization, reproducible replay, model-version invalidation and cold start. Compare against the best simpler configuration. Discard if the incremental gain is uncertain.

## 7. Keep cross-project transfer optional

### 1. END GOAL
Determine whether shared technical vocabulary helps a new repository while preserving local control.

### 2. Detailed instruction for achieving the end goal.
- Defer until section 4 demonstrates a project-local benefit. Default to isolated projects. Require explicit opt-in for each contributing and receiving repository. Keep all data on the device.
- Start with a manually reviewed allowlist of public technical term pairs supported by at least three consenting projects. Transfer only approved pairs and aggregate weights. Exclude raw prompts, note content, identifiers, paths and project names. Maintain local provenance for revocation.
- Evaluate each receiving project with its own data excluded from the shared table. Compare cold start with and without transfer. Test withdrawal, deletion and conflicting meanings. Disable transfer when evidence or consent is missing.

## 8. Review each change and decide whether to ship

### 1. END GOAL
Give the developer and reviewer a repeatable release decision with a working rollback path.

### 2. Detailed instruction for achieving the end goal.
- Submit one change per review with a commit or patch, fixture tests, reproducible commands, snapshot manifest, paired metrics, resource costs, five representative rank changes and every new absent error. Redact private text. Include the disable switch and a tested rollback command.
- Use development data for intermediate decisions. Compare each addition against the previous accepted configuration and the original baseline. Run the sealed test once on the selected stack. Retire that test for tuning after disclosure.
- Proposed release criteria are a positive lower bound on the 95% paired bootstrap interval for unseen-intent MRR gain, no drop in overall MRR or recall@3, no increase in absent errors and zero exact-ID fixture regressions. Resample intent groups within projects 10,000 times with a recorded seed. Report sample counts and uncertainty. Keep inconclusive features experimental.
- Budget at most 5 ms added median latency and 10 MiB added peak RSS for the complete stack. Alternate baseline and candidate runs on the same machine for five passes after warm-up. Report p50, p95, cold start, disk growth and rebuild time separately.
- For a transformer comparison, run both systems against the same notes, queries, hardware and feedback access. Compare original and enriched journals for both. Claim a workload-specific lead only if the paired interval supports it. Report any abstention trade-off.
- Reviewer returns **accept**, **revise** or **stop**, with the evidence and next experiment. Record the decision in the journal. The first review needs only the baseline report and paired journal experiment.
