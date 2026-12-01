# ADR: Execution delivery, cancellation and resource lifecycle research

## Status
PROPOSED / RESEARCH ONLY / HOLD. Tracking #373. Inspected baseline: `a2bf5e44907c7947d07483ed99842cdd9bf01848`. Owner-authorized registration only, not a dispatch, normative ratification or implementation.

## Context
Lite already owns execution, SQLite effect admission, checkpoints and harness normalization. External delivery mechanisms must not weaken existing refusal of uncertain irreversible effects. Existing PR341 and host workload restrictions remain unchanged; the sole hosted workflow is manual-only and is not invoked.

## Decision (proposed)
Evaluate bounded replay-safe notification delivery, event-stream backpressure, verified cancellation and resource retirement through existing contracts and fixtures. Each candidate requires current authority and exact-head gates before implementation.

## Alternatives considered
Reject automatic replay of uncertain effects, duplicate kernels, speculative resource allocation and new hosted CI.

## Candidate work register
## Status
PROPOSED / RESEARCH ONLY — owner requested registration, not ratification, implementation, execution or merge. This issue is a held research umbrella, not dependency-ready dispatch work. Do not auto-select or close it.

## Existing foundation / non-duplication
src/db/repository/outbox.rs; src/flow/idempotency.rs; src/db/repository/graph_checkpoints.rs; src/harness; src/flow/budget

Preserve existing security holds, exact-head campaigns, exclusive host workload queue and exhausted allowances; not a dispatch.

## ADR / issue / future PR candidates
### LITE-R01: Effect admission versus outcome delivery
- [ ] Reconcile existing ADRs, open issues and PRs; extend the existing owner where equivalent.
- Candidate issue scope / acceptance: Preserve atomic uncertain-effect refusal; inject failure before/after commit and acknowledgment; replay-safe notifications only.
- Candidate implementation PR branch (not created or authorized): `test/outbox-crash-recovery`

### LITE-R02: Durable execution communication
- [ ] Reconcile existing ADRs, open issues and PRs; extend the existing owner where equivalent.
- Candidate issue scope / acceptance: Qualify bounded per-session queues, replay cursors, fairness and backpressure; transient deltas never override terminal records.
- Candidate implementation PR branch (not created or authorized): `feat/session-stream-flow-control`

### LITE-R03: Verified termination
- [ ] Reconcile existing ADRs, open issues and PRs; extend the existing owner where equivalent.
- Candidate issue scope / acceptance: Separate cancel request, process termination, containment, and lease release; no premature release.
- Candidate implementation PR branch (not created or authorized): `test/termination-lifecycle-invariants`

### LITE-R04: Harness event normalization
- [ ] Reconcile existing ADRs, open issues and PRs; extend the existing owner where equivalent.
- Candidate issue scope / acceptance: Compare current provider adapters using offline golden event traces; preserve capability differences.
- Candidate implementation PR branch (not created or authorized): `test/harness-event-conformance`

### LITE-R05: Resource lifecycle
- [ ] Reconcile existing ADRs, open issues and PRs; extend the existing owner where equivalent.
- Candidate issue scope / acceptance: Evaluate atomic claims, fencing, uncertain retirement and reconciliation; no speculative allocation.
- Candidate implementation PR branch (not created or authorized): `spec/resource-retirement-contract`

## Source provenance
- OpenComputer, inspected tree `103050016d43a6568609367c85cfbab8af7deda5`: https://github.com/diggerhq/opencomputer/tree/103050016d43a6568609367c85cfbab8af7deda5
- OpenMuse, inspected tree `2fff664dac90f8d24b67b754912485106660c034`: https://github.com/diggerhq/openmuse/tree/2fff664dac90f8d24b67b754912485106660c034
- Research references: https://martinfowler.com/articles/durable-execution-agents.html
- External patterns are candidates, not qualification evidence; no source copying. OpenMuse license not established.

## Gate
Separate owner disposition, exact-head evidence, native policy and independent review remain mandatory. No source implementation, paid service, training, model execution, host allocation, deployment, gate weakening or automatic merge. Documentary proposal only; all tests NOT_RUN.

## Consequences and acceptance
Each item requires non-duplication review, separate owner disposition, exact-head evidence and independent acceptance under native governance. No runtime, schema or release change. All implementation and native qualification gates NOT_RUN; draft is not review-ready or merge-ready. No future implementation branch created.
