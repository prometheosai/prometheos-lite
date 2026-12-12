# Proposed ADR — Sophon acquisition research

Status: PROPOSED / HOLD. Refs #376. Baseline: a2bf5e44907c7947d07483ed99842cdd9bf01848.

# SOPHON-ACQ-2026-12-01 / LITE
Status: research registration only / HOLD implementation. Owner requested registration, not execution, qualification, merge or release.

## Proposed ADR dispositions
Bounded observation; cancellation generations; provider resource descriptors.

## Existing lineage (reconcile; do not duplicate)
 #337 #370 #334 #133 #147.

## Acquisition patterns
SPH-05, SPH-13, SPH-29

## Proposed issue work units (tracked here as a checklist until dependency/duplicate reconciliation)
- [ ] Observation channels
- [ ] cancellation propagation
- [ ] stale result rejection
- [ ] reaping/resource release
- [ ] replay
- [ ] capability profiles
- [ ] reconcile ongoing lifecycle dispatches

## Proposed PR queue (not opened implementation PRs)
- docs
- generation isolation
- late results/resource tests
- provider descriptors

## Sources and evidence
- https://huggingface.co/adventists-ai/Sophon-Realtime-4B-Flash
- https://github.com/adventists-ai/sophon-realtime
- https://github.com/adventists-ai/duplexjev
- https://github.com/adventists-ai/sophon-realtime/blob/main/CHANGELOG.md
- https://huggingface.co/nvidia/personaplex-7b-v1
Vendor claims (210 ms first audio, ~21 GB VRAM, 96.3 duplex score) are unreplicated; pin revisions and validate independently. Continuous interaction is not continual learning.

## Acceptance and restrictions
Reconcile existing ADRs/issues/PRs and roadmap first; preserve existing exact-head gates. No new dependencies, model downloads, live capture, hosted workflows, paid operations, host changes, implementation or merge. Record NOT_RUN for gates. Use synthetic offline fixtures, negative controls, matched budgets, and exact revision evidence. A probabilistic decision is not authority. No raw sensory persistence by default. No mandatory sibling dependencies. Source/license verification required before reuse.

## Diagram (conceptual)
```mermaid
flowchart LR
 A[Observation] --> B[Typed decision]
 B --> C[Policy and validation]
 C --> D[Bounded action]
 D --> E[Outcome and evidence]
 E --> F[Independent qualification]
```


Existing lifecycle dispatches take precedence. Local gates NOT_RUN; independent review NOT_RUN. Manual-only PR341 acceptance workflow was not invoked. No acceptance or merge authority.