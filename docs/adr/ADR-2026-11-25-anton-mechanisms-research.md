# Proposed ADR — Governed behavioral observation and outcome learning

Date: 2026-11-25. Status: PROPOSED, research-only; not accepted or implemented. Owner-requested registration of prior source audit. Historical repository baseline: `b9553f3f21bb79cc7e73b0b5c54390e8d649398d`. Reconciliation baseline: `a2bf5e44907c7947d07483ed99842cdd9bf01848`.

## Context and evidence
Reference: [Anton pinned source](https://github.com/mindsdb/anton/tree/6b83930e510a984aa822a2cc46a2143a4e94343f), [MindsHub pinned source](https://github.com/mindsdb/mindshub/tree/3f7d3c690295c52b64f512333c59465d20bce0b9). Relevant Anton files: `anton/core/memory/acc.py`, `cerebellum.py`, `cortex.py`, `consolidator.py`, `session.py`, `skills.py`. Deterministic behavioral detectors, selective reflection, context selection, replay and procedural retrieval are useful principles; direct memory encoding, weak text-based failure identity and advisory-only enforcement are not proof of correctness.

Local inspection: docs/research/autonomous-loop-graduation-criteria.md; docs/harness-evidence-completion.md; src/workflow; src/harness. These are selected source observations, not a complete duplication audit or executed benchmark.

## Backlog reconciliation
#156 (failure fixtures), #337 (observation/recovery), #343 (invariants), #133 (resource/routing), #155 (continuation), #136–#139 (qualification); PR #358 overlaps outcome attribution; #340/#341 security gate and all existing PRs retain precedence.

## Candidate register
A = adopt principle; I = investigate improvement to existing mechanism; R = research before adoption. IDs are traceability only, not new issues or approved scope.

| ID | Disposition | Candidate |
|---|---|---|
| LITE-01 | A | repeated equivalent failures |
| LITE-02 | A | no-material-progress loops |
| LITE-03 | A | repair churn |
| LITE-04 | A | reset churn |
| LITE-05 | A | severity escalation |
| LITE-06 | A | actionable diagnostics |
| LITE-07 | I | enforce existing budgets |
| LITE-08 | A | expected/actual outcomes |
| LITE-09 | I | semantic verification |
| LITE-10 | R | selective significant-failure extraction |
| LITE-11 | I | task context compilation |
| LITE-12 | I | mandatory-context preservation |
| LITE-13 | I | progressive disclosure |
| LITE-14 | I | context ceilings |
| LITE-15 | R | planning/coding/summary model roles |
| LITE-16 | I | incomplete tool-history recovery |
| LITE-17 | R | evidence replay |
| LITE-18 | A | pre/post execution hooks |
| LITE-19 | R | bounded scratchpad sessions |
| LITE-20 | I | adapter capability discovery |
| LITE-21 | I | explain decisions |
| LITE-22 | I | cancellation consistency |

## Source reconciliation: implementation presence, not runtime qualification

Inspected at the reconciliation baseline (the three files are unchanged between `b9553f3` and `a2bf5e4`): `src/flow/loop_detection.rs`, `src/context/budgeter.rs`, `src/harness/context_budget.rs`.

Status legend: SOURCE_PRESENT = the mechanism exists in source; PARTIAL = only an adjacent mechanism exists; ABSENT = no mechanism found in the inspected files. Every row is NOT_QUALIFIED for runtime behavior: no test or experiment was run.

| ID | Candidate | Actual mechanism | Status |
|---|---|---|---|
| LITE-01 | repeated equivalent failures | `LoopDetector` counts repeated node, transition and tool call (max 10/5/3); not keyed by failure equivalence | PARTIAL |
| LITE-02 | no-material-progress loops | `LoopDetector::detect_cycle`; no material-progress metric | PARTIAL |
| LITE-03 | repair churn | `model_repair` attempt receipts; no churn detector | PARTIAL |
| LITE-04 | reset churn | none found | ABSENT |
| LITE-05 | severity escalation | `FailureKind::is_critical` classification; no escalation detector | PARTIAL |
| LITE-06 | actionable diagnostics | typed `FailureKind` and recovery taxonomy | SOURCE_PRESENT |
| LITE-07 | enforce existing budgets | `flow/budget` guard and execution budget | SOURCE_PRESENT |
| LITE-08 | expected/actual outcomes | acceptance and repair receipts | PARTIAL |
| LITE-09 | semantic verification | `harness/semantic_diff`, validation and review | PARTIAL |
| LITE-10 | selective significant-failure extraction | none found | ABSENT |
| LITE-11 | task context compilation | `context/builder`, `workflow/context_planner` | SOURCE_PRESENT |
| LITE-12 | mandatory-context preservation | `ContextBudgeter` hard preservation of system items | SOURCE_PRESENT |
| LITE-13 | progressive disclosure | none found | ABSENT |
| LITE-14 | context ceilings | `ContextBudgeter` and `ContextBudget` section budgets | SOURCE_PRESENT |
| LITE-15 | planning/coding/summary model roles | tiered `ModelStrategy`; no role-specific planning/coding/summary split | PARTIAL |
| LITE-16 | incomplete tool-history recovery | outbox refuses unresolved pending state; recovery behavior partial | PARTIAL |
| LITE-17 | evidence replay | `failure_replay`, trace storage, evaluation journal | SOURCE_PRESENT |
| LITE-18 | pre/post execution hooks | flow `Node` prep/exec/post lifecycle | SOURCE_PRESENT |
| LITE-19 | bounded scratchpad sessions | none found | ABSENT |
| LITE-20 | adapter capability discovery | `runtime_capabilities`, execution-harness negotiation | SOURCE_PRESENT |
| LITE-21 | explain decisions | receipts and read-only projections | PARTIAL |
| LITE-22 | cancellation consistency | `RunCancelRegistry` (#222), documented per-process limitation | SOURCE_PRESENT |

## Boundary separation

| Mechanism | Current owner/evidence | Must remain separate from |
|---|---|---|
| Selective failure extraction (LITE-10) | no source mechanism | repetition counters; error-text heuristics |
| Metadata-first context selection (LITE-11/13) | context planner assembles the final bundle; no metadata-first selector | token ceilings and trimming |
| Cache preservation | provider cache identity; no Lite measurement | context budgets (Jcode I10 / SSA-06 own measurement) |
| Authority-bound prefetch | host lease/admission; no prefetch in Lite | budget trimming |
| Behavioral attribution (LITE-01/02/08) | raw counters and receipts | attributed cause without identity evidence |

Identifier note: `LITE-01` and `LITE-R01` are distinct literal identifiers and no collision is demonstrated. Current identifiers are retained. If a namespace convention is later desired, a stable one-to-one mapping must be published; no silent rename.

## Proposed acceptance and rejection controls
Shadow-only detectors over revision/task/attempt/operation/input identity; distinguish changed input from equivalent retry and technical exit from semantic success. Negative controls: stale receipt, unrelated task, policy denial, exhausted budget, crash after effect. Preserve stable read-only alpha, existing authority, checkpoints, and explicit graduation gates. No automatic memory writes, arbitrary persistent code, or recovery based solely on error text.

## Decision boundary
Use existing project objectives, contracts, backlog, priority order, independent exact-head review and local verification. Reconcile each candidate against current code and issue acceptance before selecting a bounded implementation. No new project, unified cognitive architecture, mandatory integration, new service, external code reuse without license approval, paid services, production effect, host mutation, self-approval or merge. No performance or implementation claims. Reject duplicates; retain unresolved gaps as research. No runtime tests run for this documentation-only registration.
