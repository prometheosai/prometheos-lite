# Proposed ADR — Governed behavioral observation and outcome learning

Date: 2026-11-25. Status: PROPOSED, research-only; not accepted or implemented. Owner-requested registration of prior source audit. Historical repository baseline: `b9553f3f21bb79cc7e73b0b5c54390e8d649398d`. Reconciliation baseline: `a2bf5e44907c7947d07483ed99842cdd9bf01848`. Current source-inspection baseline: `9ec724f3576fa327b709ad0022016ce4b7fe77b9` (synchronized main for this documentary update). The first two are historical records; only the last describes the source inspected for the presence table below.

## Context and evidence
Reference: [Anton pinned source](https://github.com/mindsdb/anton/tree/6b83930e510a984aa822a2cc46a2143a4e94343f), [MindsHub pinned source](https://github.com/mindsdb/mindshub/tree/3f7d3c690295c52b64f512333c59465d20bce0b9). Relevant Anton files: `anton/core/memory/acc.py`, `cerebellum.py`, `cortex.py`, `consolidator.py`, `session.py`, `skills.py`. Deterministic behavioral detectors, selective reflection, context selection, replay and procedural retrieval are useful principles; direct memory encoding, weak text-based failure identity and advisory-only enforcement are not proof of correctness.

Local inspection (targeted symbol search, not an exhaustive repository audit): docs/research/autonomous-loop-graduation-criteria.md; docs/harness-evidence-completion.md; src/harness; src/workflow; src/context; src/flow; src/db/repository; src/work; src/api. Original research execution was a documentary source audit: no runtime test, hardware experiment or benchmark was run, and every candidate remains NOT_QUALIFIED at runtime. Subsequent documentary review is review of a document only. Repository-native build qualification (the project's core/platform/smoke suites at an exact commit) verifies the repository build; it is not runtime research for these mechanisms and does not upgrade any row.

## Backlog reconciliation
Merged research documentation does not implement, complete or close any issue. Overlapping owners: #156 (failure attribution and replayable failure fixtures); #334 (governed evaluation execution and replay); #343 (execution invariants: idempotency, atomic admission, crash/restart boundaries); #133 and #137 (routing and resource admission/pressure recovery); #155 (continuation and checkpoint portability); #337 (observation and recovery); #136–#139 (qualification). PR #358 and PR #361 are merged non-normative research proposals that overlap this ADR's observation/attribution and resource-admission themes without superseding it. Security work (#340 and the security PRs) is outside this ADR's scope and is handled separately.

## Candidate register
A = adopt principle; I = investigate improvement to existing mechanism; R = research before adoption. These A/I/R labels are proposed candidate classifications, not implementation authority. IDs are traceability only, not new issues or approved scope.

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

Inspected at the current source-inspection baseline `9ec724f` across the scope listed above; each SOURCE_PRESENT or PARTIAL row names the actual path and symbol. The earlier three-file inspection (`src/flow/loop_detection.rs`, `src/context/budgeter.rs`, `src/harness/context_budget.rs`) was insufficient to support all 22 classifications and is superseded by this table.

Status legend: SOURCE_PRESENT = the mechanism exists in source; PARTIAL = only an adjacent or incomplete mechanism exists; NOT_FOUND_IN_INSPECTED_SCOPE = no mechanism found in the inspected scope (not a repository-wide absence assertion). Every row is NOT_QUALIFIED for runtime behavior: no test or experiment was run.

| ID | Candidate | Actual mechanism | Status |
|---|---|---|---|
| LITE-01 | repeated equivalent failures | `src/flow/loop_detection.rs`: `LoopDetector::record_node`, `record_transition`, `record_tool_call` (repetition caps 10/5/3); `src/harness/failure.rs`: `analyze_failure_pattern` / `FailurePattern` (typed frequency and concentration). No identity-bound failure equivalence. | PARTIAL |
| LITE-02 | no-material-progress loops | `src/flow/loop_detection.rs`: `LoopDetector::detect_cycle` (repeated transition >= 3). No material-progress metric. | PARTIAL |
| LITE-03 | repair churn | `src/workflow/model_repair.rs`: `ModelRepairAttempt`, `ModelRepairReport`, `ModelRepairStatus`. No churn detector. | PARTIAL |
| LITE-04 | reset churn | no mechanism found in inspected scope | NOT_FOUND_IN_INSPECTED_SCOPE |
| LITE-05 | severity escalation | `src/harness/failure.rs`: `FailureKind::is_critical`, `FailureSeverity`, `FailureKind::default_severity`. No escalation detector. | PARTIAL |
| LITE-06 | actionable diagnostics | `src/harness/failure.rs`: `FailureKind`, `FailureCategory`, `FailureSeverity`, `RecoveryAction`, `create_failure_details`, `format_failure_report`. | SOURCE_PRESENT |
| LITE-07 | enforce existing budgets | `src/flow/budget/budget_guard.rs`: `BudgetGuard` (check/record per dimension); `src/flow/budget/execution_budget.rs`: `ExecutionBudget`, `BudgetUsage`. | SOURCE_PRESENT |
| LITE-08 | expected/actual outcomes | `src/harness/acceptance.rs`: `AcceptanceCriterion`, `CompiledAcceptanceCriteria`, `AcceptanceCompiler`; `src/workflow/model_repair.rs`: `ModelRepairReport`; `src/harness/patch_applier.rs`: expected post-patch hash versus actual. No unified expected/actual outcome model. | PARTIAL |
| LITE-09 | semantic verification | `src/harness/semantic_diff.rs`: `SemanticDiffAnalyzer::analyze`, `analyze_semantic_diff`, `has_breaking_changes`. | PARTIAL |
| LITE-10 | selective significant-failure extraction | `src/harness/failure.rs`: `FailureAggregator` (bounded collection; `get_critical`, `get_by_kind`, `has_fatal`, `generate_report`) and `analyze_failure_pattern`. Severity/kind filtering exists; no selective significant-failure extraction or identity-bound deduplication. | PARTIAL |
| LITE-11 | task context compilation | `src/context/builder.rs`: `ContextBuilder::build`; `src/workflow/context_planner.rs`: `plan` (`PlannerInputsV1`, `PlanOutcome`). | SOURCE_PRESENT |
| LITE-12 | mandatory-context preservation | `src/context/budgeter.rs`: `ContextBudgeter::build_context` hard-preserves `ContextPriority::System` items only (errors if System alone exceeds budget); other priorities are trimmable. | PARTIAL |
| LITE-13 | progressive disclosure | no mechanism found in inspected scope | NOT_FOUND_IN_INSPECTED_SCOPE |
| LITE-14 | context ceilings | `src/context/budgeter.rs`: `ContextBudgeter::build_context`; `src/harness/context_budget.rs`: `ContextBudget::enforce_budget`, `SectionBudget::max_tokens`, approximate `estimate_tokens` (~4 chars/token) with configurable `BudgetPolicy`. Declared ceilings are separate: `src/harness/contract.rs`: `WorkContextBudget::max_input_tokens`; `src/workflow/context_planner.rs`: `ModelProfileV1::context_window_tokens` (accessed through `PlannerInputsV1.profile.context_window_tokens`; `effective_budget` limits the declared model window minus `reserved_output_tokens`); `src/config/settings/types.rs`: `context_window_size`. Declared limits do not independently prove actual backend enforcement. | SOURCE_PRESENT |
| LITE-15 | planning/coding/summary model roles | `src/harness/model_strategy.rs`: `ModelStrategyEngine::select_model`, `ModelTier`, `ModelProfile`, `TaskRequirements`, `select_model_for_task`. Tiered selection; no explicit planning/coding/summary role split. | PARTIAL |
| LITE-16 | incomplete tool-history recovery | `src/db/repository/outbox.rs`: `OutboxOperations::admit_outbox_operation`, `mark_outbox_completed_checked`, `list_pending_outbox`, `list_all_pending_outbox` (atomic canonical/legacy claim admission, pending-state refusal, checked completion; reconciled in the merged PR #358 ADR). Complete tool-history recovery across actual process interruption/restart remains unproven. | PARTIAL |
| LITE-17 | evidence replay | `src/workflow/failure_replay.rs`: `FailureReplayDescriptor`, `LiteFailureReplayEvidence::verify`; `src/flow/tracing/storage.rs`: `TraceStorage`; `src/workflow/evaluate/journal.rs`: `JournalEvent`, `read_journal`, `validate_journal`. | SOURCE_PRESENT |
| LITE-18 | pre/post execution hooks | `src/flow/node.rs`: canonical `Node` trait with `prep`, `exec`, `post`; `src/flow/adapter.rs` implements it for the legacy-feature `AgentNode`. Hook enforcement is not universal. | SOURCE_PRESENT |
| LITE-19 | bounded scratchpad sessions | no mechanism found in inspected scope | NOT_FOUND_IN_INSPECTED_SCOPE |
| LITE-20 | adapter capability discovery | `src/api/runtime_capabilities.rs`: `RuntimeCapabilityDeclaration`; `src/harness/patch_provider.rs`: `ProviderCapabilities`, `PatchProvider::capabilities`. | SOURCE_PRESENT |
| LITE-21 | explain decisions | read-only projections: `src/workflow/projection/timeline.rs::render_timeline_projection`, `src/workflow/projection/review.rs::render_review_projection`, `src/workflow/projection/envelope.rs::VersionedProjectionEnvelope`; structured reports: `src/workflow/model_repair.rs::ModelRepairReport`, `src/workflow/context_planner.rs::PlanningAuditV1`. No unified decision-explanation surface. | PARTIAL |
| LITE-22 | cancellation consistency | `src/work/run_cancellation.rs`: `RunCancelRegistry` (#222), `RunGuard`; module documents the per-process limitation and checkpoint-based cross-process observation via durable `Cancelled` status. | SOURCE_PRESENT |

## Boundary separation

| Mechanism | Current owner/evidence | Must remain separate from |
|---|---|---|
| Selective failure extraction (LITE-10) | `src/harness/failure.rs::FailureAggregator` bounded collection and severity/kind filtering; no selective significant-failure extraction | identity-bound significance ranking; repetition counters; error-text heuristics |
| Repeated-failure analysis (LITE-01) | `src/flow/loop_detection.rs::LoopDetector` repetition counters; `src/harness/failure.rs::analyze_failure_pattern` typed frequency/concentration | identity-bound failure equivalence |
| Metadata-first context selection (LITE-11/13) | `src/workflow/context_planner.rs::plan` assembles the final bundle and sorts retrieved candidates by relevance, applying freshness and token budgets; a distinct metadata-first selection stage before content retrieval is not established in the inspected scope | token ceilings and trimming |
| System-priority preservation (LITE-12) | `src/context/budgeter.rs::ContextBudgeter::build_context` hard-preserves `ContextPriority::System` only | general mandatory-item preservation; approximate token estimation |
| Context ceilings (LITE-14) | `src/harness/context_budget.rs::ContextBudget::enforce_budget`; declared `WorkContextBudget::max_input_tokens` and `ModelProfileV1::context_window_tokens` | token-estimation accuracy; mandatory preservation; actual backend enforcement |
| Cache preservation | provider cache identity; no Lite measurement | context budgets (Jcode I10 / SSA-06 own measurement) |
| Authority-bound prefetch | host lease/admission; no prefetch in Lite | budget trimming |
| Behavioral attribution (LITE-01/02/08) | raw counters (`LoopDetector`), typed aggregates (`FailurePattern`), repair reports | attributed cause without identity evidence |

Identifier note: `LITE-01` and `LITE-R01` are distinct literal identifiers and no collision is demonstrated. Current identifiers are retained. If a namespace convention is later desired, a stable one-to-one mapping must be published; no silent rename.

## Proposed acceptance and rejection controls
Shadow-only detectors over revision/task/attempt/operation/input identity; distinguish changed input from equivalent retry and technical exit from semantic success. Negative controls: stale receipt, unrelated task, policy denial, exhausted budget, crash after effect. Preserve stable read-only alpha, existing authority, checkpoints, and explicit graduation gates. No automatic memory writes, arbitrary persistent code, or recovery based solely on error text.

## Decision boundary
Use existing project objectives, contracts, backlog, priority order, independent exact-head review and local verification. Reconcile each candidate against current code and issue acceptance before selecting a bounded implementation. No new project, unified cognitive architecture, mandatory integration, new service, external code reuse without license approval, paid services, production effect, host mutation, self-approval or merge. No performance or implementation claims. Reject duplicates; retain unresolved gaps as research. No runtime tests run for this documentation-only registration.
