# Jcode adoption research — LITE

Status: PROPOSED / NOT_IMPLEMENTED. Registration only. Ref: https://github.com/prometheosai/prometheos-lite/issues/378

Upstream: https://github.com/1jehuang/jcode/tree/6a130d114e5d428a37741bc598ff00017bcd2a95. MIT license, third-party licenses must be checked. Base: `a2bf5e44907c7947d07483ed99842cdd9bf01848`. Existing evidence: [docs/architecture/harness-spine.md](https://github.com/prometheosai/prometheos-lite/blob/a2bf5e44907c7947d07483ed99842cdd9bf01848/docs/architecture/harness-spine.md).

Extend governed harness, preserve principal repair/qualification holds; no second executor.

![Proposed ownership flow](./architecture.svg)

### LITE-JC-01 — Canonical runtime ownership and execution fencing
- [ ] LITE-JC-I01 Canonical session registry — candidate PR: `research/lite-jc-i01`; acceptance: Concurrent restore has one owner; stale output rejected; reservation lasts through drain.
- [ ] LITE-JC-I02 Turn execution leases — candidate PR: `research/lite-jc-i02`; acceptance: Concurrent restore has one owner; stale output rejected; reservation lasts through drain.
- [ ] LITE-JC-I03 Output publication pins — candidate PR: `research/lite-jc-i03`; acceptance: Concurrent restore has one owner; stale output rejected; reservation lasts through drain.

### LITE-JC-02 — Shared runtime and security-scoped service pools
- [ ] LITE-JC-I04 Shared execution services — candidate PR: `research/lite-jc-i04`; acceptance: Pool only equal tenant/credential/permission scopes; measure marginal cost; standalone runs remain possible.
- [ ] LITE-JC-I05 Scoped MCP pooling — candidate PR: `research/lite-jc-i05`; acceptance: Pool only equal tenant/credential/permission scopes; measure marginal cost; standalone runs remain possible.
- [ ] LITE-JC-I06 On-demand daemon — candidate PR: `research/lite-jc-i06`; acceptance: Pool only equal tenant/credential/permission scopes; measure marginal cost; standalone runs remain possible.

### LITE-JC-03 — Recoverable session hibernation
- [ ] LITE-JC-I07 Idle cache eviction — candidate PR: `research/lite-jc-i07`; acceptance: Release only reconstructible state; crash replay or fail closed.
- [ ] LITE-JC-I08 Journal recovery — candidate PR: `research/lite-jc-i08`; acceptance: Release only reconstructible state; crash replay or fail closed.

### LITE-JC-04 — Context budgets and provider-cache preservation
- [ ] LITE-JC-I09 Context budget management — candidate PR: `research/lite-jc-i09`; acceptance: Enforce ceilings; measure cache reuse, preserve tool-pair integrity.
- [ ] LITE-JC-I10 Cache-prefix preservation — candidate PR: `research/lite-jc-i10`; acceptance: Enforce ceilings; measure cache reuse, preserve tool-pair integrity.

### LITE-JC-05 — Governed executable tool programs
- [ ] LITE-JC-I11 Bounded Codemode prototype — candidate PR: `research/lite-jc-i11`; acceptance: Every host effect gated; bounded execution; classifier is not sandbox.
- [ ] LITE-JC-I13 Command-risk assessment — candidate PR: `research/lite-jc-i13`; acceptance: Every host effect gated; bounded execution; classifier is not sandbox.

### LITE-JC-06 — Controlled runtime replacement
- [ ] LITE-JC-I12 Runtime replacement — candidate PR: `research/lite-jc-i12`; acceptance: Checkpoint, isolated candidate, independent evidence, owner promotion; rollback.

### LITE-JC-07 — Stable harness API and event publication
- [ ] LITE-JC-I15 Soft interruption — candidate PR: `research/lite-jc-i15`; acceptance: Safe-point exact generation cancellation; bundled docs match binary.
- [ ] LITE-JC-I16 Version-matched documentation — candidate PR: `research/lite-jc-i16`; acceptance: Safe-point exact generation cancellation; bundled docs match binary.

### LITE-JC-08 — Session-owned environment and subprocess isolation
- [ ] LITE-JC-I14 Environment isolation — candidate PR: `research/lite-jc-i14`; acceptance: Snapshot job env; never leak credentials; measure rebuild graph.
- [ ] LITE-JC-I17 Provider compilation isolation — candidate PR: `research/lite-jc-i17`; acceptance: Snapshot job env; never leak credentials; measure rebuild graph.

## Evidence and non-goals
README benchmark claims are not independent evidence. Runtime and local gates NOT_RUN. No production code, existing decisions, workflows or main modifications. No new authority. Candidate branch names are proposals only. Existing open work and owner decisions prevail. Reconcile duplicate semantics before implementation.
