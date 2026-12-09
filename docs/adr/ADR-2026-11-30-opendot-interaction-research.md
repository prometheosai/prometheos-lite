# Proposed ADR register — OpenDot interaction architecture research

**Status:** Proposed — planning only; not accepted, not executable.
**Date:** 2026-11-30
**Tracking issue:** [#372](https://github.com/prometheosai/prometheos-lite/issues/372)
**Base inspected:** `a2bf5e44907c7947d07483ed99842cdd9bf01848`

Owner requested registration of the OpenDot research proposal catalogue on 2026-11-30. This is not acceptance of any ADR, dispatch, merge, model promotion or permission expansion.

Reference: https://github.com/itsperini/opendot/tree/9bf5a02cc7002bc5ca4212240308572ea33eef2f (AGPL-3.0; study mechanisms, independently implement; verify third-party licenses). Research references must be independently verified before use.

## Proposed ADR / issue / future PR register

| ID | Priority | ADR | Issue scope | Future PR branch |
|---|---|---|---|---|
| LITE-OD-01 | P0 | Proposed interaction adapter boundary | Proposed mapping of EIDOLON and OMNI to Lite's governed control API; external ownership is unconfirmed and requires separate owner confirmation. No EIDOLON or OMNI adapter exists in Lite today. | `docs/interaction-adapter-boundary` |
| LITE-OD-02 | P1 | Concurrent interaction and execution | Observe ongoing tasks during conversation | `test/async-interaction-conformance` |
| LITE-OD-03 | P1 | Control-action separation | Separate playback stop, pause, cancellation and revision | `feat/typed-interaction-control-mapping` |
| LITE-OD-04 | P1 | Journal-authoritative progress | Compatible work event read projections | `feat/interaction-progress-projection` |
| LITE-OD-05 | P1 | Resumable interaction references | Bind sessions to work identity and checkpoints | `test/interaction-resume-binding` |

## Interaction semantics (proposed)

These are proposed distinctions, not implemented behavior. None grants authority.

| Term | Proposed meaning | Not the same as |
|---|---|---|
| Interaction request | A user or agent message asking to inspect, steer or approve while a run is active. It does not itself change execution state. | A control decision or an effect |
| Control acknowledgement | A typed response that a control request was accepted or queued, carrying the relevant generation. | Proof that the requested effect occurred |
| Playback interruption | Stopping or pausing display/stream consumption only. | Execution cancellation |
| Execution cancellation | A request to stop the run, recorded durably and signalled to the run; it is not process termination or lease release. | Terminal outcome |
| Terminal execution outcome | The final journal-recorded state (completed, failed or cancelled). | An acknowledgement or a UI state |

## Boundary
Preserve Lite alpha boundary, current repair campaigns, host queue, authority, journal truth and exact-candidate gates.

Lite's durable journal (`src/work/journal_contract.rs`) and read-only WorkEvent projections (`src/work/soma_projection.rs`, `src/api/work_contexts.rs`) remain canonical. This register creates no new journal, executor, authority system or external adapter, and no external project is changed.

## Acceptance before dispatch
- Reconcile existing issues, PRs, ADRs, current roadmap and active exact-head campaigns; link/reuse equivalent work rather than duplicate it.
- Confirm canonical owner, source provenance, dependencies and explicit owner decision where required.
- Keep every applicable native verification, independent review, resource, economic and trust gate; no unrun checks claimed.
- Registration does not authorize implementation, external effects, downloads, paid work, or automatic merge.
- Proposed branch names are not existing branches. Split only eligible work into focused issues/PRs after reconciliation.


## Existing architecture reconciliation

Existing governance compiler, WorkContext, event projection and SOMA adapter contracts take precedence; no alpha promotion, API or runtime change, no dependency change.

## Alternatives and consequences

Prefer existing contracts and independent adaptation to a new framework or copied AGPL implementation. Defer implementation until duplication, ownership, dependency and evidence checks are complete. The individual identifiers above are proposed decisions, not normative amendments.

## Review status

Documentation-only candidate. Native repository gates and independent exact-head review are NOT_RUN. No implementation or merge authorization. No published contract modified.
