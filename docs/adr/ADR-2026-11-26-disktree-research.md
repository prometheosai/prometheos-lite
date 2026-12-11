# ADR: Deferred resource-bound inspection and execution evidence

Status: Proposed / deferred research only. Date: 2026-11-26.
Tracking: https://github.com/prometheosai/prometheos-lite/issues/364 (non-closing; issue #364 remains open)

Research package DT-04/06; owner requested registration 2026-11-26. Documentary proposal only; deferred wherever existing gates apply.

## Registration versus implementation
A. **Documentary registration** of a deferred research proposal is the only scope authorized by the current campaign, and this ADR is that registration.
B. **Future implementation and execution** of resource-bound inspection mechanisms is not authorized here. It remains subject to applicable security prerequisites, including the separately owned PR #341, which remains open. This ADR does not declare PR #341's security requirements satisfied, waived or obsolete.

## Current evidence
Current source observations at main `3d09fca9266c784e1081239293b734549d754d3e`: Repo Workbench read-only analysis (`src/repo_workbench.rs`, `src/cli/commands/repo_workbench.rs`), context assembly (`src/context/builder.rs::ContextBuilder`, `src/context/budgeter.rs::ContextBudgeter`) and an experimental governed runtime (`src/workflow/evaluate`). Historical research provenance (research package DT-04/06, 2026-11-26) described the same surfaces before this reconciliation and remains distinct from these current observations.
Backlog boundaries: PR #341 remains separately owned security work. PR #361 registered the non-normative UMA/resource-admission proposal. PR #358 and PR #362 registered related evidence and behavioral-observation proposals. PR #381 registers deferred selective-context and qualified-inference research (research HOLD). None of these documentation merges proves implementation or acceptance of Disktree mechanisms.

## Proposed scope
Record only: future qualified scanner intake, host/volume identity, exact authorized scope, mount/symlink/reparse-point protection, Git preservation, fresh preconditions, typed refusals, resource leases, cancellation, authorization, independently verified receipts and explicit partial-scan uncertainty. Use Mnemosyne candidates for bounded context assembly; keep SOMA normative and Foundry independent. Do not duplicate the context-assembly research registered by PR #381 or introduce another subsystem. No code, dispatch, or new repair scope until the applicable security prerequisites (including the separately owned PR #341) are resolved and the owner permits; do not touch #341 or existing PR branches.

## Acceptance and dependencies
These are proposed acceptance criteria, not verified capabilities. After hold: synthetic negative controls for stale observations, path/identity replacement, mount crossing, concurrent mutation, unauthorized scope, unknown owner, partial scan, cancellation and mismatched volume metrics; exact-head evidence. No host privilege, auto-cleanup, scanner execution, helper deployment or runtime activation.

## Evidence status
Documentary validation and repository-native build qualification (core/platform/smoke at an exact commit) are not scanner, filesystem or security research execution and do not verify any mechanism proposed here.

Reference: https://github.com/tobi/disktree/tree/be79d03b3c34061832474f82b83d0490015ab880 (pinned reference only; no Disktree source was inspected or copied in this registration; verify its license, notices and dependency licenses before any reuse). Reconcile overlapping issues before dispatch. Existing security holds, zero-cost policy, exact-head independent acceptance and owner gates remain. No runtime activation, host changes, paid operations or merges.

## Decision candidate
Adopt selected measured mechanisms only after gates. Compare unchanged baseline and isolated alternatives; no wholesale adoption or normative change.
