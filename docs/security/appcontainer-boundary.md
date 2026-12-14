# AppContainer boundary (issue #388)

Windows-only AppContainer boundary for the process launcher. It creates the
profile/SID, installs least-privilege filesystem ACEs through a retained object
handle, exposes `SECURITY_CAPABILITIES` for the child launch attribute list, and
performs terminal cleanup with durable recovery. It does not spawn processes and
does not claim isolation by itself.

## Invariants

- **Effective authority (F01).** The policy digest is recomputed from the
  `AuthoritySnapshot` content; a caller-supplied digest is never trusted alone.
  A missing or mismatched digest, a non-applying authority level, an
  unauthorized path, or a stale snapshot is rejected before any ACL mutation.
  Grants are `Read`, `ReadWrite` or `Execute`; broad rights (`WRITE_DAC`,
  `WRITE_OWNER`, `DELETE`, `GENERIC_ALL`) cannot be requested. Inheritable ACEs
  are limited to empty directories and are refused when a forbidden path lies
  in the subtree.
- **Handle-bound ACL work (F02).** One handle per object is opened with
  `READ_CONTROL | WRITE_DAC`, permissive sharing, `FILE_FLAG_OPEN_REPARSE_POINT`
  and `FILE_FLAG_BACKUP_SEMANTICS`. Volume serial and file index are read from
  that handle; the target and every ancestor must be free of reparse points;
  the handle's final path must match the canonicalized parent. The same handle
  performs DACL capture, install and restore. It is never reopened by path.
  The path comparison is a rejection check, not a proof of race freedom.
- **Terminal lifecycle (F03).** `Active -> CleanupPending -> Complete` is
  monotonic. Grants and capability exposure are rejected once cleanup begins.
  Cleanup retries are bounded, `Complete` is idempotent, and a partially
  cleaned context is never reused.
- **Profile ownership (F04).** Only a profile created by this invocation has a
  deletion owner; a derived existing profile is never deleted. SIDs are freed
  with `FreeSid`, converted strings with `LocalFree`, and partial
  initialization releases every owner. Profile deletion is refused while ACL
  restoration is outstanding, and failures are logged with exact HRESULTs and
  an honest `UNDETERMINED` status.
- **Durable recovery (F06).** A failed restoration is written to disk before
  its in-memory owner is destroyed. Records are schema-versioned and bound to
  the object identity, original security descriptor, SID/profile identity and
  policy digest. The record directory is protected by a DACL granting only the
  owner and SYSTEM, and records are published atomically after a flush.
  Recovery is explicit and bounded; it revalidates identity and SID before
  restoring and rejects malformed, tampered, stale or substituted records.
  The per-record SHA-256 detects corruption only: it is unkeyed and provides
  **no authenticity**. The restrictive ACL is the actual protection.

## Launcher integration

`spawn_contained` accepts an optional Windows `AppContainerLease`. When present,
its `SECURITY_CAPABILITIES` is installed through the same
`PROC_THREAD_ATTRIBUTE_LIST` as the existing handle allowlist (stdin/stdout/
stderr only), the child is still created `CREATE_SUSPENDED`, the Job Object is
still assigned before `ResumeThread`, and the context is moved into
`SpawnedChild`. It is retained while the child runs and cleaned up only after
the child has been terminated and reaped (`terminate_and_reap`,
`sweep_on_normal`, or the last-resort `Drop`). `WinProcess` owns its process
handle exactly once, so reaping and dropping cannot double-close it.

Both existing spawn callers (protocol bridge and external subject) pass `None`:
no authority-bearing caller is wired to them yet, so AppContainer activation is
an explicit opt-in and never implied. Unix ignores the lease placeholder and
keeps its process-group containment unchanged.

## Effective-authority contract for launcher activation (R8, DESIGN ONLY)

No production caller activates the boundary yet: all three spawn callers pass
`None`. This section traces what exists, what is missing, and the versioned
interface required before activation. Nothing here is implemented or claimed as
active.

### What exists
- `AuthoritySnapshot` (`workflow::portable_state`): authority level, allowed
  and forbidden path filters, dependency flag, file/line budgets, optional
  policy digest. Contract-integrity validation exists; it is not an
  authorization decision.
- Portable work state carries an `AuthoritySnapshot`, and its contract says a
  later run may reduce authority but never silently expand it.
- `GovernancePermit` (`workflow::governance_permit`) owns a compiled authority
  graph and exposes `authority_snapshot_digest()`. `NodeRunner` owns the permit
  privately and validates each request against it before any effect.
- `HarnessDispatch::call(capability, args, idempotency_key)` is the only effect
  path an adapter sees. It exposes no authority, and adapters are explicitly
  "never an authority source".
- `spawn_contained` can consume an `AppContainerLease` and `SpawnedChild`
  retains it until the tree is terminated and reaped.

### Missing contracts
1. No accessor hands an adapter the effective authority (the permit's compiled
   authority or a validated `AuthoritySnapshot`).
2. There is no defined mapping from workflow authority (capability grants,
   path scopes) to filesystem `allowed_paths`/`forbidden_paths` and access
   masks. Inventing one would fabricate authority.
3. No provenance type binds an authority value to where it came from
   (reviewed permit, verified portable-state import), so a self-consistent
   caller digest cannot be distinguished from real provenance.
4. The three harness configurations carry no sandbox policy, so there is no
   policy-controlled activation point and no fail-closed requirement.

### Proposed versioned interface (not implemented)
```text
SandboxAuthorityV1 {                 // versioned, serde-stable
  schema_version: 1,
  authority: AuthoritySnapshot,      // validated contract
  workspace_root: PathBuf,           // canonicalized by the boundary
  provenance: AuthorityProvenanceV1, // source kind + reviewed digest
}
AuthorityProvenanceV1 {
  source: PermitSnapshot | PortableStateImport,
  source_digest: String,             // digest of the reviewed object
}
SandboxPolicyV1 { require: bool, authority: Option<SandboxAuthorityV1> }
```

### Data flow
```text
reviewed workflow / verified portable state
   -> AuthoritySnapshot (contract validation, narrowing only)
   -> GovernancePermit (compiled authority, snapshot digest)
   -> NodeRunner.ensure_governed
   -> HarnessDispatch (new: sandbox_authority() accessor)
   -> harness config (new: SandboxPolicyV1)
   -> spawn_contained(Some(AppContainerLease))
   -> SpawnedChild retains lease -> terminate/reap -> cleanup/recovery
```

### Adapter compatibility matrix
| Adapter | Current | With `require=false` | With `require=true` |
|---|---|---|---|
| SubprocessHarness | unsandboxed | unchanged | refuse without authority |
| ProtocolBridgeHarness | unsandboxed | unchanged | refuse without authority |
| ExternalSubjectHarness | unsandboxed | unchanged | refuse without authority |

### Failure behavior
- Authority missing, stale, mismatched, or unprovenanced while `require=true`:
  refuse **before** spawn.
- Sandbox setup or grant failure: refuse; never fall back to an unsandboxed run.
- Termination unproven: retain profile/recovery, report the failure.
- Narrowing is enforced by comparing the requested snapshot with the permit's
  reviewed authority; expansion is refused before any ACL mutation.

### Proposed implementation and tests
1. Add `SandboxAuthorityV1`/`SandboxPolicyV1` with validation and a
   `HarnessDispatch` accessor sourced only from the runner's permit.
2. Add an optional policy to the three harness configs (default `require=false`).
3. When required, build the lease from the authority, grant only executable and
   working-directory access, and pass it to `spawn_contained`.
4. Tests: required without authority refuses with no spawn; stale/narrowed
   authority refuses; digest/provenance mismatch refuses; granted child reads
   its file while an equivalent ungranted file is denied; context survives until
   reap; no unsandboxed fallback on any failure path.

## Honest limits

- Object substitution between validation and open is detected by the
  canonical-parent final-path check, but this is not a formal race-freedom
  proof.
- Inheritable grants are for dedicated sandbox directories; descendants that
  inherit the ACE must be removed with the sandbox subtree before cleanup.
- The process probe proves AppContainer confinement and a successful child run.
  A granted-file positive process case additionally needs every ancestor of the
  test object to grant the container SID; on hosts whose volume roots are
  system-owned that cannot be arranged without unauthorized ancestor changes,
  so it is reported BLOCKED rather than claimed.
- Recovery records are durable only as far as the filesystem journal; the file
  data is flushed, the directory entry is not explicitly fsynced.
- No claim is made about network capabilities: the container receives none.

## Verification

Real Windows tests (not injected API doubles) live in
`tests/windows_appcontainer_boundary.rs` and
`tests/windows_appcontainer_recovery.rs`: real AppContainer profile SIDs,
disposable filesystem objects, exact ACE mask/inheritance checks, preservation
of unrelated ACEs, exact DACL restoration, reparse and substitution rejection,
terminal lifecycle, durable recovery from a fresh owner, corruption/tampering
rejection and a genuine child-process restart.
