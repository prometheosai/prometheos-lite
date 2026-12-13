//! Issue #155 Slice B (bounded adapter-boundary core).
//!
//! Two layers are proved here:
//!
//! 1. The REAL adapters driven through the generic
//!    `ExecutionHarness::run` + `HarnessDispatch::call` boundary with
//!    deterministic fixtures, including the portable checkpoint/resume binding
//!    to an actual `PortableWorkState` digest.
//! 2. A cross-process continuation: worker A (a separate OS process) acquires
//!    a governed workspace, executes a completed semantic step through the real
//!    `NativeHarness`, persists canonical portable state, exports the actual
//!    native checkpoint and terminates. The parent recreates the workspace
//!    environment and launches worker B (a new OS process), which verifies the
//!    handoff, negotiates SPEC 007 for its protocol-bridge declaration, claims
//!    the pending step durably, executes it through the real
//!    `ProtocolBridgeHarness`, exports/resumes its own checkpoint against the
//!    exact state digest, persists its actual evidence and a distinct
//!    after-state (STEP2 completed), and binds the durable terminal claim to
//!    the evidence-bundle digest. A second invocation must observe
//!    `AlreadyComplete` only after re-verifying that persisted evidence, with
//!    zero new adapter executions.
//!
//! Honest labels:
//! * The pending step is a deterministic protocol exchange whose input is the
//!   verified artifact digest; it is not a model inference.
//! * Worker A performs governed inspection, never patch execution. Slice A's
//!   direct governed patch application is NOT relabelled as `NativeHarness::run`.
//! * The two adapters have deliberately different identities. Cross-harness
//!   handoff goes through verified portable state and SPEC 007 negotiation, not
//!   checkpoint-to-checkpoint resume.
//! * The protocol test worker is a fixture process. Its optional marker file
//!   and malformed-identity modes exist only to measure the real execution
//!   boundary; they are not production capability.

// The protocol fixture worker is a test-support target: this suite needs the
// `protocol-test-worker` feature (enabled by the repository-native
// `--all-features` test invocation, never by production builds).
#![cfg(feature = "protocol-test-worker")]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use prometheos_lite::workflow::AuthorityLevel;
use prometheos_lite::workflow::artifact_integrity::sha256_hex;
use prometheos_lite::workflow::durable::atomic_write_json;
use prometheos_lite::workflow::evaluate::{ProposalState, now_iso};
use prometheos_lite::workflow::execution_harness::{
    ExecutionHarness, HarnessCheckpointV1, HarnessDispatch, HarnessOutcome, HarnessStep,
};
use prometheos_lite::workflow::governance_compiler::map_lite_authority;
use prometheos_lite::workflow::native_harness::{
    NATIVE_HARNESS_ID, NATIVE_INSPECT_CAPABILITY, NATIVE_REVISION, NativeHarness,
    NativeInspectConfig, native_capability,
};
use prometheos_lite::workflow::node_contracts::NodeManifestV1;
use prometheos_lite::workflow::node_runner::{CapabilityRegistry, JournalEntryV1, NodeRunner};
use prometheos_lite::workflow::policy::{LocalRestrictions, resolve_effective};
use prometheos_lite::workflow::portable_state::{
    self, AuthoritySnapshot, CompatibilityMetadata, DecisionProvenance, DecisionRecord,
    DecisionStatus, ExecutionProvenance, Plan, PortableRef, PortableRefKind, PortableWorkState,
    ProvenanceKind, RepositorySnapshot, ValidationResult, WorkIdentity, WorkStep, WorkStepStatus,
};
use prometheos_lite::workflow::protocol_harness::{
    PROTOCOL_BRIDGE_CAPABILITY, PROTOCOL_HARNESS_ID, PROTOCOL_REVISION, ProtocolBridgeConfig,
    ProtocolBridgeHarness, protocol_bridge_capability, protocol_declaration,
};
use prometheos_lite::workflow::schema::PORTABLE_WORK_STATE_SCHEMA_VERSION;
use prometheos_lite::workflow::soma::capability::{
    DecisionStatus as CompatDecisionStatus, NegotiationInputs, SUPPORTED_CAPABILITY_SCHEMA_VERSION,
    WorkRequirements, resolve,
};
use prometheos_lite::workflow::soma::contracts::AuthorityProfile;
use prometheos_lite::workflow::soma::types::ExecutionClass;
use prometheos_lite::workflow::workspace::{
    ADAPTER_REVISION, AdapterKind, GitWorktreeWorkspace, RemapAuthorization,
    WORKSPACE_REF_SCHEMA_VERSION, WORKSPACE_SCHEMA_VERSION, WorkspaceAdapter, WorkspaceManifestV1,
    WorkspaceMode, WorkspaceRefV1,
};

mod common;

#[path = "common/continuation.rs"]
mod continuation;

use common::task_execution::{git, stage_source_repository};
use continuation::{
    ClaimOutcome, EffectiveAuthorityPolicy, check_authority_narrowing, claim_entry, claim_key,
    create_and_validate_remap_root_pinned_with_hook,
    create_and_validate_remap_root_pinned_with_hooks, create_and_validate_remap_root_with_hook,
    derive_effective_policy, mark_executing, path_pattern_covers, record_completed, record_failed,
    resolve_within_allowed, try_claim, verify_journal_entry_digest,
};

// ---------------------------------------------------------------------------
// Narrow adapter conformance (single process)
// ---------------------------------------------------------------------------

const NODE_ID: &str = "protocol-bridge-step";
const STEP_ID: &str = "step-1";

fn worker_exe() -> String {
    env!("CARGO_BIN_EXE_protocol_test_worker").to_string()
}

fn manifest() -> NodeManifestV1 {
    node_manifest(NODE_ID)
}

fn node_manifest(node_id: &str) -> NodeManifestV1 {
    NodeManifestV1::parse_json(
        &serde_json::json!({
            "schemaVersion": "1.0.0",
            "nodeId": node_id,
            "purpose": "governed continuation adapter fixture",
            "inputs": [],
            "outputs": [{"name": "out", "typeRef": "string"}],
            "readableScopes": ["repo://x"],
            "writableScopes": ["work://y"],
            "retry": {"maxAttempts": 2, "retryableClasses": ["infra"]}
        })
        .to_string(),
    )
    .expect("manifest parses")
}

fn restrictions() -> LocalRestrictions {
    LocalRestrictions {
        readable_scopes: vec!["repo://x".into()],
        writable_scopes: vec!["work://y".into()],
        token_budget_ceiling: None,
        denied_providers: vec![],
        forbidden_paths: vec![],
        max_attempts: 3,
        escalation_target: "human-review".into(),
    }
}

fn config() -> ProtocolBridgeConfig {
    ProtocolBridgeConfig::default().allowed_executables(vec![worker_exe()])
}

fn runner_for(
    config: ProtocolBridgeConfig,
    workspace_root: std::path::PathBuf,
    permit_caps: &[&str],
) -> NodeRunner {
    let mut registry = CapabilityRegistry::new();
    registry.declare(
        PROTOCOL_BRIDGE_CAPABILITY,
        protocol_bridge_capability(config, workspace_root),
    );
    NodeRunner::new(registry, common::permit_for(&[NODE_ID], permit_caps))
}

fn dispatch<'a>(
    harness: &'a dyn ExecutionHarness,
    manifest: &'a NodeManifestV1,
    restrictions: &'a LocalRestrictions,
    runner: &'a mut NodeRunner,
) -> HarnessDispatch<'a> {
    HarnessDispatch::new(harness, manifest, restrictions, vec![], runner)
}

fn step(input: serde_json::Value) -> HarnessStep {
    HarnessStep {
        step_id: STEP_ID.to_string(),
        capability: PROTOCOL_BRIDGE_CAPABILITY.to_string(),
        args: serde_json::json!({"exe": worker_exe(), "argv": [], "input": input}),
    }
}

/// The existing, valid portable-state fixture imported through the canonical
/// pipeline: the adapter checkpoint must bind a real portable-state digest,
/// never the journal entry digest by substitution.
fn fixture_state() -> portable_state::PortableWorkState {
    portable_state::from_json(include_str!(
        "fixtures/portable-work-state/current-v1/portable_work_state.json"
    ))
    .expect("existing portable-state fixture imports")
}

/// Positive: the generic adapter boundary executes once, returns the real
/// protocol harness outcome, and its checkpoint resumes on the exact digest.
#[tokio::test]
async fn generic_adapter_boundary_executes_and_checkpoints() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut runner = runner_for(
        config(),
        root.path().to_path_buf(),
        &[PROTOCOL_BRIDGE_CAPABILITY],
    );
    let harness = ProtocolBridgeHarness::new();
    let manifest = manifest();
    let restrictions = restrictions();
    let outcome = {
        let mut dispatch = dispatch(&harness, &manifest, &restrictions, &mut runner);
        harness
            .run(
                step(serde_json::json!({"mode": "echo", "payload": "slice-b"})),
                &mut dispatch,
            )
            .await
            .expect("generic adapter execution succeeds")
    };

    // The outcome is sealed and verifies as a whole.
    outcome.verify().expect("outcome verifies");
    assert_eq!(outcome.harness_id, PROTOCOL_HARNESS_ID);
    // `HarnessOutcome` carries no revision: the revision lives on the
    // adapter declaration, which is the identity that actually executed.
    assert_eq!(harness.declaration().identity.revision, PROTOCOL_REVISION);
    assert_eq!(harness.declaration().harness_id, PROTOCOL_HARNESS_ID);

    // Actual returned output: the worker's echo round-tripped through the
    // governed bridge and the sealed result document.
    let parsed: serde_json::Value =
        serde_json::from_str(&outcome.output).expect("bridge output is JSON");
    assert_eq!(parsed["success"], serde_json::json!(true));
    assert_eq!(parsed["status"], serde_json::json!("ok"));
    assert_eq!(
        parsed["output"]["echoed"]["mode"],
        serde_json::json!("echo")
    );
    assert_eq!(
        parsed["output"]["echoed"]["payload"],
        serde_json::json!("slice-b")
    );

    // Step identity and correlation events are the executed step's.
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(outcome.events[0].sequence, 0);
    assert_eq!(outcome.events[0].correlation_id, STEP_ID);
    assert_eq!(outcome.events[0].kind, "started");
    assert_eq!(outcome.events[1].sequence, 1);
    assert_eq!(outcome.events[1].correlation_id, STEP_ID);
    assert_eq!(outcome.events[1].kind, "completed");

    // Exactly one governed adapter call, and the outcome's evidence digest is
    // bound to the ACTUAL journal entry (not merely non-empty).
    assert_eq!(
        runner.journal().len(),
        1,
        "exactly one governed adapter call"
    );
    let entry = &runner.journal()[0];
    assert_eq!(entry.sequence, 0);
    assert_eq!(entry.identity_key, STEP_ID);
    assert_eq!(entry.prev_entry_digest, None);
    assert_eq!(outcome.evidence_entry_digest, entry.entry_digest);
    verify_journal_entry_digest(entry).expect("the journal entry digest verifies");

    // The checkpoint binds the ACTUAL portable-state digest of an imported
    // state document, and resumes only against that exact state.
    let state = fixture_state();
    let digest =
        portable_state::state_digest(&state).expect("canonical portable-state digest computes");
    let checkpoint = harness
        .checkpoint(&outcome, &digest)
        .await
        .expect("checkpoint exports");
    checkpoint.verify().expect("checkpoint verifies");
    assert_eq!(checkpoint.harness_id, PROTOCOL_HARNESS_ID);
    assert_eq!(checkpoint.harness_revision, PROTOCOL_REVISION);
    assert_eq!(checkpoint.portable_state_digest, digest);

    let continuation = harness
        .resume(&checkpoint, &digest)
        .await
        .expect("resume succeeds on the exact digest");
    assert_eq!(continuation.harness_id, PROTOCOL_HARNESS_ID);
    assert_eq!(continuation.harness_revision, PROTOCOL_REVISION);
    assert_eq!(continuation.portable_state_digest, digest);

    // A different but still valid portable state has a different digest and
    // must be refused by resume.
    let mut different_state = state.clone();
    different_state
        .work
        .objective
        .push_str(" — different objective");
    let different_digest =
        portable_state::state_digest(&different_state).expect("different valid portable state");
    assert_ne!(digest, different_digest);
    assert!(
        harness
            .resume(&checkpoint, &different_digest)
            .await
            .is_err()
    );
}

/// Negative control: without the governed capability permit the adapter is
/// never called and the journal stays empty. The dispatch attempt is counted,
/// but no child process or handler effect may exist.
#[tokio::test]
async fn unpermitted_capability_refuses_before_adapter_execution() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut runner = runner_for(config(), root.path().to_path_buf(), &[]);
    let harness = ProtocolBridgeHarness::new();
    let manifest = manifest();
    let restrictions = restrictions();
    let mut dispatch = dispatch(&harness, &manifest, &restrictions, &mut runner);
    let result = harness
        .run(step(serde_json::json!({"mode": "echo"})), &mut dispatch)
        .await;
    assert!(result.is_err(), "an unpermitted capability must refuse");
    let calls = dispatch.calls();
    drop(dispatch);
    assert!(
        runner.journal().is_empty(),
        "no governed adapter call may occur before the refusal"
    );
    assert_eq!(
        calls, 1,
        "the call was attempted but refused by governance before execution; \
         calls() alone is not proof a child ran"
    );
}

/// A capability outside the adapter declaration is refused at the dispatch
/// boundary itself: zero calls are issued to the runner.
#[tokio::test]
async fn undeclared_capability_refuses_at_dispatch_with_zero_calls() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut runner = runner_for(
        config(),
        root.path().to_path_buf(),
        &[PROTOCOL_BRIDGE_CAPABILITY],
    );
    let harness = ProtocolBridgeHarness::new();
    let manifest = manifest();
    let restrictions = restrictions();
    let mut dispatch = dispatch(&harness, &manifest, &restrictions, &mut runner);
    let bogus = HarnessStep {
        step_id: STEP_ID.to_string(),
        capability: "harness.native.inspect".to_string(),
        args: serde_json::json!({"path": "x"}),
    };
    let err = harness
        .run(bogus, &mut dispatch)
        .await
        .expect_err("undeclared capability must refuse");
    assert!(
        err.to_string().contains("outside its declaration"),
        "got: {err}"
    );
    assert_eq!(dispatch.calls(), 0);
    assert!(runner.journal().is_empty());
}

/// A real native checkpoint resumes in the native adapter and is REFUSED by
/// the protocol adapter. The mismatch is intentional; continuation goes
/// through portable state, never checkpoint-to-checkpoint.
#[tokio::test]
async fn native_checkpoint_is_not_accepted_by_protocol_adapter() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("a.txt"), "payload\n").expect("fixture file");
    let mut registry = CapabilityRegistry::new();
    registry.declare(
        NATIVE_INSPECT_CAPABILITY,
        native_capability(NativeInspectConfig::default(), root.path().to_path_buf()),
    );
    let mut runner = NodeRunner::new(
        registry,
        common::permit_for(&[NATIVE_NODE_ID], &[NATIVE_INSPECT_CAPABILITY]),
    );
    let native = NativeHarness::new();
    let manifest = node_manifest(NATIVE_NODE_ID);
    let restrictions = restrictions();
    let step = HarnessStep {
        step_id: STEP1.to_string(),
        capability: NATIVE_INSPECT_CAPABILITY.to_string(),
        args: json!({"path": "a.txt"}),
    };
    let outcome = {
        let mut dispatch =
            HarnessDispatch::new(&native, &manifest, &restrictions, vec![], &mut runner);
        native.run(step, &mut dispatch).await.expect("native run")
    };
    let state = fixture_state();
    let digest = portable_state::state_digest(&state).expect("portable digest");
    let checkpoint = native
        .checkpoint(&outcome, &digest)
        .await
        .expect("native checkpoint");
    checkpoint.verify().expect("native checkpoint verifies");
    native
        .resume(&checkpoint, &digest)
        .await
        .expect("native adapter resumes its own checkpoint");
    let protocol = ProtocolBridgeHarness::new();
    let error = protocol
        .resume(&checkpoint, &digest)
        .await
        .expect_err("protocol adapter must refuse a native checkpoint");
    assert!(
        error
            .to_string()
            .contains("harness checkpoint was exported by"),
        "got: {error}"
    );
}

// ---------------------------------------------------------------------------
// Cross-process continuation: durable handoff, separate processes,
// native completed step -> protocol pending step
// ---------------------------------------------------------------------------

const FIXTURE_ROOT: &str = "tests/fixtures/scenarios/rust-tokenbucket-bugfix/repo";
const REPO_IDENTITY_URL: &str = "https://repo.invalid/rust-tokenbucket-bugfix.git";
const WORK_ID: &str = "continuation-slice-b-tokenbucket";
const TASK_ID: &str = "rust-tokenbucket-bugfix";
const STEP1: &str = "step-1-native-inspect";
const STEP2: &str = "step-2-protocol-bridge";
const NATIVE_NODE_ID: &str = "slice-b-native-step";
const PROTOCOL_NODE_ID: &str = "slice-b-protocol-step";
const INSPECTED_FILE: &str = "src/bucket.rs";
const FIXED_TIME: &str = "2026-12-10T00:00:00Z";
const CHECKPOINT_FILE: &str = "slice_b_handoff.json";
const CHECKPOINT_SCHEMA_VERSION: &str = "lite.continuation.slice-b/1.0.0";
const EVIDENCE_SCHEMA_VERSION: &str = "lite.continuation.slice-b.evidence/1.0.0";
const CONTINUATION_REF: &str = "refs/continuation/continuation-slice-b-tokenbucket";
const AFTER_STATE_FILE: &str = "slice_b_after_state.json";
const OUTCOME_EVIDENCE_FILE: &str = "evidence/slice_b_harness_outcome.json";
const JOURNAL_EVIDENCE_FILE: &str = "evidence/slice_b_journal_entry.json";
const PROTOCOL_CHECKPOINT_EVIDENCE_FILE: &str = "evidence/slice_b_protocol_checkpoint.json";
const CONTINUATION_EVIDENCE_FILE: &str = "evidence/slice_b_continuation.json";
const WORKSPACE_MANIFEST_EVIDENCE_FILE: &str = "evidence/slice_b_workspace_manifest.json";
const WORKSPACE_REF_EVIDENCE_FILE: &str = "evidence/slice_b_workspace_ref.json";
const EVIDENCE_BUNDLE_FILE: &str = "slice_b_evidence_bundle.json";
const FAILURE_EVIDENCE_FILE: &str = "slice_b_failure_evidence.json";

/// The exact evidence inventory a terminal completion must carry: one
/// artifact per kind at its canonical checkpoint-relative path.
const REQUIRED_EVIDENCE_ARTIFACTS: &[(&str, &str)] = &[
    ("harness-outcome", OUTCOME_EVIDENCE_FILE),
    ("journal-entry", JOURNAL_EVIDENCE_FILE),
    ("protocol-checkpoint", PROTOCOL_CHECKPOINT_EVIDENCE_FILE),
    ("continuation", CONTINUATION_EVIDENCE_FILE),
    ("workspace-manifest", WORKSPACE_MANIFEST_EVIDENCE_FILE),
    ("workspace-ref", WORKSPACE_REF_EVIDENCE_FILE),
];

const ENV_ROLE: &str = "PROMETHEOS_SLICE_B_ROLE";
const ENV_SANDBOX: &str = "PROMETHEOS_SLICE_B_SANDBOX";
const ENV_RESULT: &str = "PROMETHEOS_SLICE_B_RESULT";
const ENV_CHECKPOINT: &str = "PROMETHEOS_SLICE_B_CHECKPOINT";
const ENV_CHECKPOINT_DIR: &str = "PROMETHEOS_SLICE_B_CHECKPOINT_DIR";
const ENV_SOURCE: &str = "PROMETHEOS_SLICE_B_SOURCE";
const ENV_REMAP_ROOT: &str = "PROMETHEOS_SLICE_B_WORKSPACES";
const ENV_RESUME_AUTHORITY: &str = "PROMETHEOS_SLICE_B_RESUME_AUTHORITY_JSON";
const ENV_CRASH_AFTER_CLAIM: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_CLAIM";
const ENV_CRASH_AFTER_MARK: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_MARK";
const ENV_CRASH_AFTER_ADAPTER: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_ADAPTER";
const ENV_CRASH_AFTER_EVIDENCE: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_EVIDENCE";
const ENV_WORKER_MODE: &str = "PROMETHEOS_SLICE_B_PROTOCOL_MODE";
const ENV_PROTOCOL_EXE: &str = "PROMETHEOS_SLICE_B_PROTOCOL_EXE";
const ENV_SWAP_REMAP: &str = "PROMETHEOS_SLICE_B_SWAP_REMAP";
const ENV_SWAP_TARGET: &str = "PROMETHEOS_SLICE_B_SWAP_TARGET";
const ENV_SWAP_ACQUIRE: &str = "PROMETHEOS_SLICE_B_SWAP_ACQUIRE";
const ENV_SWAP_ACQUIRE_TARGET: &str = "PROMETHEOS_SLICE_B_SWAP_ACQUIRE_TARGET";
const ENV_RACE_INJECT: &str = "PROMETHEOS_SLICE_B_RACE_INJECT";
const ENV_RACE_TARGET: &str = "PROMETHEOS_SLICE_B_RACE_TARGET";
const ENV_CHILD_HANG: &str = "PROMETHEOS_SLICE_B_CHILD_HANG";
const ROLE_A: &str = "worker-a";
const ROLE_B: &str = "worker-b";

fn fixture_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_ROOT)
}

/// Test-only marker channel shared with `protocol_test_worker`: the worker
/// records ONE `<nonce> <pid>` invocation record in a FIXED file in its cwd,
/// only when the control file carrying the nonce is present THERE. No path is
/// supplied by the request. The record is created exclusively (create-new), so
/// evidence can never be inherited from an earlier invocation.
const TEST_MARKER_CONTROL: &str = ".lite-test-marker";
const TEST_MARKER_EFFECTS: &str = ".lite-test-effects.log";

/// One measured invocation of the fixture worker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MarkerRecord {
    nonce: String,
    pid: u32,
}

/// Tri-state measurement. `Absent` is only zero starts when the caller can
/// prove no execution was attempted (or a typed pre-spawn refusal); after an
/// attempted execution it is uncertainty, never zero.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MarkerEvidence {
    Absent,
    Records(Vec<MarkerRecord>),
    Uncertain(String),
}

fn marker_link_like(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // FILE_ATTRIBUTE_REPARSE_POINT
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn parse_marker_records(text: &str) -> anyhow::Result<Vec<MarkerRecord>> {
    let mut records = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let nonce = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("marker record carries no nonce"))?;
        let pid_text = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("marker record carries no pid"))?;
        anyhow::ensure!(
            fields.next().is_none(),
            "marker record carries unexpected extra fields"
        );
        anyhow::ensure!(
            !nonce.is_empty()
                && nonce.len() <= 128
                && nonce
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "marker record nonce is malformed"
        );
        let pid: u32 = pid_text
            .parse()
            .map_err(|_| anyhow::anyhow!("marker record pid is not a u32"))?;
        anyhow::ensure!(pid != 0, "marker record pid must be non-zero");
        records.push(MarkerRecord {
            nonce: nonce.to_string(),
            pid,
        });
    }
    anyhow::ensure!(!records.is_empty(), "marker file carries no records");
    Ok(records)
}

fn read_marker_evidence(path: &Path) -> MarkerEvidence {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return MarkerEvidence::Absent;
        }
        Err(error) => {
            return MarkerEvidence::Uncertain(format!("marker metadata unreadable: {error}"));
        }
    };
    if marker_link_like(&metadata) {
        return MarkerEvidence::Uncertain("marker path is a symlink or reparse point".to_string());
    }
    if !metadata.is_file() {
        return MarkerEvidence::Uncertain("marker path is not a regular file".to_string());
    }
    match std::fs::read_to_string(path) {
        Err(error) => MarkerEvidence::Uncertain(format!("marker file unreadable: {error}")),
        Ok(text) => match parse_marker_records(&text) {
            Ok(records) => MarkerEvidence::Records(records),
            Err(error) => MarkerEvidence::Uncertain(format!("marker file corrupt: {error:#}")),
        },
    }
}

/// Marker count for contexts where no execution was attempted (or the
/// evidence was already read post-run): uncertainty fails the test closed.
fn marker_lines(path: &Path) -> usize {
    match read_marker_evidence(path) {
        MarkerEvidence::Absent => 0,
        MarkerEvidence::Records(records) => records.len(),
        MarkerEvidence::Uncertain(reason) => {
            panic!(
                "marker evidence for {} is uncertain: {reason}",
                path.display()
            )
        }
    }
}

/// Cross-check marker records against the control nonce written for this
/// invocation. Records from a prior/forged invocation become uncertainty, not
/// starts.
fn bind_marker_evidence(workspace_root: &Path) -> MarkerEvidence {
    let evidence = read_marker_evidence(&workspace_marker(workspace_root));
    match evidence {
        MarkerEvidence::Records(records) => {
            match std::fs::read_to_string(workspace_root.join(TEST_MARKER_CONTROL)) {
                Ok(nonce) if records.iter().all(|record| record.nonce == nonce.trim()) => {
                    MarkerEvidence::Records(records)
                }
                Ok(_) => MarkerEvidence::Uncertain(
                    "marker records do not carry the current control nonce".to_string(),
                ),
                Err(error) => MarkerEvidence::Uncertain(format!(
                    "marker records exist but the control nonce is unreadable: {error}"
                )),
            }
        }
        other => other,
    }
}

/// Child-start evidence for an ATTEMPTED adapter execution.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildAttempt {
    KnownNoStart,
    KnownStarts(usize),
    Uncertain(String),
}

/// Classify an attempted execution. A child-start absence is known-no-effect
/// ONLY under a typed pre-spawn refusal with absent evidence; missing,
/// unreadable, corrupt, stale or mismatched evidence is uncertainty.
fn classify_child_attempt(
    workspace_root: &Path,
    before: usize,
    pre_spawn_refusal: bool,
) -> ChildAttempt {
    match bind_marker_evidence(workspace_root) {
        MarkerEvidence::Records(records) => {
            if records.len() > before {
                ChildAttempt::KnownStarts(records.len() - before)
            } else if records.len() == before {
                if pre_spawn_refusal {
                    ChildAttempt::KnownNoStart
                } else {
                    ChildAttempt::Uncertain(
                        "no new nonce-bound marker record after an attempted execution".to_string(),
                    )
                }
            } else {
                ChildAttempt::Uncertain("marker records disappeared during the attempt".to_string())
            }
        }
        MarkerEvidence::Absent => {
            if before == 0 && pre_spawn_refusal {
                ChildAttempt::KnownNoStart
            } else {
                ChildAttempt::Uncertain(
                    "marker evidence is absent after an attempted execution".to_string(),
                )
            }
        }
        MarkerEvidence::Uncertain(reason) => ChildAttempt::Uncertain(reason),
    }
}

/// A typed pre-spawn refusal proves no child process was created.
fn is_typed_pre_spawn_refusal(error: &str) -> bool {
    error.contains("not allowlisted") || error.contains("outside its declaration")
}

fn enable_marker(workspace_root: &Path) -> String {
    // A unique per-invocation nonce; the worker binds its record to it.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = format!(
        "{}-{sequence}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let control = workspace_root.join(TEST_MARKER_CONTROL);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&control)
        .expect("marker control file is created exclusively");
    use std::io::Write as _;
    file.write_all(nonce.as_bytes())
        .expect("marker control nonce is written");
    nonce
}

fn workspace_marker(workspace_root: &Path) -> PathBuf {
    workspace_root.join(TEST_MARKER_EFFECTS)
}

fn control_nonce(workspace_root: &Path) -> String {
    std::fs::read_to_string(workspace_root.join(TEST_MARKER_CONTROL))
        .expect("marker control nonce readable")
}

fn write_result(env_key: &str, body: &Value) -> anyhow::Result<()> {
    let path = std::env::var(env_key)
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("slice_b_result.json"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(body)?)?;
    Ok(())
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({"outcome": "no-result-document"}))
}

/// Durable handoff document. It carries semantic work state and evidence
/// bindings only: no process, PTY, chat or conversation state crosses the
/// process boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SliceBHandoff {
    schema_version: String,
    portable_state: PortableWorkState,
    portable_state_digest: String,
    /// The ACTUAL checkpoint exported by the native adapter in worker A.
    harness_a: HarnessCheckpointV1,
    /// The ACTUAL sealed outcome the checkpoint was exported from.
    harness_a_outcome: HarnessOutcome,
    /// The ACTUAL governed journal entry the outcome evidence digest binds.
    harness_a_journal_entry: JournalEntryV1,
    workspace_manifest: WorkspaceManifestV1,
    workspace_ref: WorkspaceRefV1,
    workspace_remap: AllowedWorkspaceRemap,
    checkpoint_digest: String,
}

/// Explicit allow-list for recreating the workspace elsewhere: only inside
/// `allowedRootPrefix`, at exactly the pinned revision, for the same logical
/// workspace identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AllowedWorkspaceRemap {
    allowed_root_prefix: String,
    allowed_head_revision: String,
    base_revision: String,
    workspace_id: String,
    attestation: RemapAuthorization,
}

impl SliceBHandoff {
    fn compute_digest(&self) -> anyhow::Result<String> {
        let mut value = serde_json::to_value(self)?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("checkpointDigest");
        }
        prometheos_lite::workflow::soma::try_canonical_digest(&value)
            .map_err(|e| anyhow::anyhow!("canonical digest failed: {e}"))
    }

    /// Full fail-closed verification of the handoff: document digest, portable
    /// state import + digest, native checkpoint identity/revision/state
    /// binding, actual outcome and journal evidence, workspace attestation and
    /// remap authorization.
    fn verify(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == CHECKPOINT_SCHEMA_VERSION,
            "unsupported handoff schema version {:?}",
            self.schema_version
        );
        anyhow::ensure!(
            self.checkpoint_digest == self.compute_digest()?,
            "handoff digest does not verify"
        );

        let state = portable_state::from_json(&serde_json::to_string(&self.portable_state)?)
            .map_err(|error| {
                anyhow::anyhow!("embedded portable state does not import: {error:#}")
            })?;
        anyhow::ensure!(
            portable_state::state_digest(&state)? == self.portable_state_digest,
            "portable state digest does not match the recorded digest"
        );
        // Terminal semantics: the accepted handoff must carry exactly one
        // completed STEP1 and exactly one pending, timestamp-free STEP2.
        for (step_id, expected) in [
            (STEP1, WorkStepStatus::Completed),
            (STEP2, WorkStepStatus::Pending),
        ] {
            let matching: Vec<&WorkStep> = state
                .steps
                .iter()
                .filter(|step| step.step_id == step_id)
                .collect();
            anyhow::ensure!(
                matching.len() == 1,
                "accepted handoff must contain exactly one {step_id:?}, found {}",
                matching.len()
            );
            anyhow::ensure!(
                matching[0].status == expected,
                "{step_id:?} is not in the expected {expected:?} state"
            );
            if expected == WorkStepStatus::Pending {
                anyhow::ensure!(
                    matching[0].started_at.is_none() && matching[0].completed_at.is_none(),
                    "pending {step_id:?} already carries execution timestamps"
                );
            }
        }

        anyhow::ensure!(
            self.portable_state.repository.local_path.is_none(),
            "portable state must not carry a physical workspace path"
        );

        self.harness_a.verify()?;
        anyhow::ensure!(
            self.harness_a.harness_id == NATIVE_HARNESS_ID,
            "checkpoint was produced by {:?}, not {NATIVE_HARNESS_ID:?}",
            self.harness_a.harness_id
        );
        anyhow::ensure!(
            self.harness_a.harness_revision == NATIVE_REVISION,
            "checkpoint revision {:?} is not {NATIVE_REVISION:?}",
            self.harness_a.harness_revision
        );
        anyhow::ensure!(
            self.harness_a.portable_state_digest == self.portable_state_digest,
            "native checkpoint references a different portable state digest"
        );

        self.harness_a_outcome.verify()?;
        anyhow::ensure!(
            self.harness_a_outcome.harness_id == NATIVE_HARNESS_ID,
            "outcome was produced by {:?}",
            self.harness_a_outcome.harness_id
        );
        anyhow::ensure!(
            self.harness_a_outcome.evidence_entry_digest
                == self.harness_a_journal_entry.entry_digest,
            "outcome evidence digest is not bound to the persisted journal entry"
        );
        anyhow::ensure!(
            self.harness_a_journal_entry.sequence == 0
                && self.harness_a_journal_entry.prev_entry_digest.is_none(),
            "persisted journal entry is not the first entry of its chain"
        );
        anyhow::ensure!(
            self.harness_a_journal_entry.identity_key == STEP1,
            "persisted journal entry belongs to {:?}, not {STEP1:?}",
            self.harness_a_journal_entry.identity_key
        );
        verify_journal_entry_digest(&self.harness_a_journal_entry)?;

        anyhow::ensure!(
            self.workspace_ref.schema_version == WORKSPACE_REF_SCHEMA_VERSION,
            "workspace ref schema {:?} is not the post-write schema {WORKSPACE_REF_SCHEMA_VERSION:?}",
            self.workspace_ref.schema_version
        );
        self.workspace_ref
            .verify_manifest_attestation(&self.workspace_manifest)?;
        anyhow::ensure!(
            self.workspace_manifest.base_revision == self.workspace_remap.base_revision,
            "manifest base revision disagrees with the remap allow-list base"
        );
        anyhow::ensure!(
            self.workspace_ref.head_revision.as_deref()
                == Some(self.workspace_remap.allowed_head_revision.as_str()),
            "workspace ref head revision disagrees with the remap allow-list head"
        );
        anyhow::ensure!(
            self.workspace_remap.allowed_head_revision == self.portable_state.repository.revision,
            "remap allow-list head disagrees with the recorded repository revision"
        );
        anyhow::ensure!(
            self.workspace_remap.workspace_id == self.workspace_manifest.workspace_id,
            "remap allow-list names a different logical workspace"
        );
        anyhow::ensure!(
            !self.workspace_remap.attestation.reason.trim().is_empty()
                && !self
                    .workspace_remap
                    .attestation
                    .authorized_by
                    .trim()
                    .is_empty()
                && !self
                    .workspace_remap
                    .attestation
                    .recorded_at
                    .trim()
                    .is_empty(),
            "remap authorization attestation is incomplete"
        );
        Ok(())
    }
}

/// One persisted evidence document, content-addressed by its exact bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EvidenceArtifact {
    kind: String,
    /// Relative to the checkpoint directory; never absolute, never `..`.
    path: String,
    digest: String,
}

/// Durable B-side evidence bundle: binds the after-state digest and every
/// persisted evidence artifact. The registry's terminal claim binds THIS
/// bundle digest, so a claim cannot exist without its evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SliceBEvidenceBundle {
    schema_version: String,
    handoff_digest: String,
    after_state_path: String,
    after_state_digest: String,
    artifacts: Vec<EvidenceArtifact>,
    bundle_digest: String,
}

impl SliceBEvidenceBundle {
    fn compute_digest(&self) -> anyhow::Result<String> {
        let mut value = serde_json::to_value(self)?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("bundleDigest");
        }
        prometheos_lite::workflow::soma::try_canonical_digest(&value)
            .map_err(|e| anyhow::anyhow!("canonical digest failed: {e}"))
    }

    fn verify(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == EVIDENCE_SCHEMA_VERSION,
            "unsupported evidence bundle schema version {:?}",
            self.schema_version
        );
        anyhow::ensure!(
            self.bundle_digest == self.compute_digest()?,
            "evidence bundle digest does not verify"
        );
        anyhow::ensure!(
            self.after_state_path == AFTER_STATE_FILE,
            "evidence bundle names an unexpected after-state path {:?}",
            self.after_state_path
        );
        anyhow::ensure!(
            !self.artifacts.is_empty(),
            "evidence bundle carries no artifacts"
        );
        Ok(())
    }
}

/// Durable failure evidence: preserves the classification and child-start
/// count of an attempt that did not durably complete, so re-entry can
/// distinguish a known-no-effect failure from an uncertain post-start one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SliceBFailureEvidence {
    schema_version: String,
    handoff_digest: String,
    effect_class: String,
    child_starts: usize,
    adapter_executions: usize,
    journal_entries: usize,
    error: String,
    recorded_at: String,
    evidence_digest: String,
}

impl SliceBFailureEvidence {
    fn compute_digest(&self) -> anyhow::Result<String> {
        let mut value = serde_json::to_value(self)?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("evidenceDigest");
        }
        prometheos_lite::workflow::soma::try_canonical_digest(&value)
            .map_err(|e| anyhow::anyhow!("canonical digest failed: {e}"))
    }

    fn verify(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == EVIDENCE_SCHEMA_VERSION,
            "unsupported failure evidence schema version {:?}",
            self.schema_version
        );
        anyhow::ensure!(
            self.evidence_digest == self.compute_digest()?,
            "failure evidence digest does not verify"
        );
        Ok(())
    }
}

/// Write `value` atomically and return the SHA-256 of the exact persisted
/// bytes (read back, never of an in-memory approximation).
fn write_evidence_document<T: Serialize>(
    checkpoint_dir: &Path,
    relative: &str,
    value: &T,
) -> anyhow::Result<String> {
    let path = checkpoint_dir.join(relative);
    atomic_write_json(&path, value)?;
    Ok(sha256_hex(&std::fs::read(&path)?))
}

/// Construct the distinct post-execution portable state. A's completed step is
/// preserved, STEP2 becomes completed, and B's actual evidence is referenced.
///
/// Fallible by contract: the accepted handoff must contain EXACTLY ONE pending
/// STEP2, the supplied execution start is the actual start (never completion
/// time), and both timestamps must be valid and ordered.
fn build_after_state(
    before: &PortableWorkState,
    outcome_digest: &str,
    artifacts: &[EvidenceArtifact],
    started_at: &str,
    accepted_authority: &AuthoritySnapshot,
) -> anyhow::Result<PortableWorkState> {
    let started = chrono::DateTime::parse_from_rfc3339(started_at).map_err(|error| {
        anyhow::anyhow!("execution start timestamp {started_at:?} is not RFC 3339: {error}")
    })?;
    let t = now_iso();
    let completed = chrono::DateTime::parse_from_rfc3339(&t)
        .map_err(|error| anyhow::anyhow!("completion timestamp {t:?} is not RFC 3339: {error}"))?;
    anyhow::ensure!(
        started <= completed,
        "execution start {started_at} is after completion {t}"
    );
    let recorded_level = before.authority.authority;
    let mut after = before.clone();
    let mut step2_count = 0usize;
    for step in after.steps.iter_mut() {
        if step.step_id == STEP2 {
            step2_count += 1;
            anyhow::ensure!(
                step.status == WorkStepStatus::Pending,
                "STEP2 is not in the expected pending state: {:?}",
                step.status
            );
            anyhow::ensure!(
                step.started_at.is_none() && step.completed_at.is_none(),
                "STEP2 already carries execution timestamps"
            );
            step.status = WorkStepStatus::Completed;
            // The ACTUAL supplied start, never the completion time.
            step.started_at = Some(started_at.to_string());
            step.completed_at = Some(t.clone());
            step.notes.push(format!(
                "completed by worker B through {PROTOCOL_HARNESS_ID}@{PROTOCOL_REVISION}"
            ));
            step.notes.push(format!(
                "authority recorded {recorded_level:?}, accepted {accepted:?} (accepted is effective)",
                accepted = accepted_authority.authority
            ));
        }
    }
    anyhow::ensure!(
        step2_count == 1,
        "accepted handoff must contain exactly one {STEP2:?}, found {step2_count}"
    );
    // The accepted resumed snapshot becomes the effective authority. The
    // original broader snapshot remains preserved in A's untouched handoff
    // (history), never as effective authority here.
    after.authority = accepted_authority.clone();
    after.updated_at = t.clone();
    after.work.updated_at = t.clone();
    after.execution_history.push(ExecutionProvenance {
        execution_id: format!("run-slice-b-worker-b-{}", std::process::id()),
        provider: None,
        model: None,
        harness: Some(PROTOCOL_HARNESS_ID.to_string()),
        harness_version: Some(PROTOCOL_REVISION.to_string()),
        started_at: Some(started_at.to_string()),
        completed_at: Some(t.clone()),
    });
    after.validation_results.push(ValidationResult {
        result_id: "val-slice-b-step-2".to_string(),
        passed: true,
        summary: "protocol bridge completed the pending step with a verified outcome and \
                  journal entry"
            .to_string(),
        evidence: Some(PortableRef {
            kind: PortableRefKind::Validation,
            uri: OUTCOME_EVIDENCE_FILE.to_string(),
            digest: Some(outcome_digest.to_string()),
            media_type: Some("application/json".to_string()),
        }),
        executed_at: t,
    });
    for artifact in artifacts {
        after.artifact_refs.push(PortableRef {
            kind: PortableRefKind::Artifact,
            uri: artifact.path.clone(),
            digest: Some(artifact.digest.clone()),
            media_type: Some("application/json".to_string()),
        });
    }
    Ok(after)
}

/// Re-verify a durable terminal claim against its persisted evidence. Any
/// missing, corrupt or mismatched document is an error: a replay must never
/// report success without valid evidence.
fn verify_terminal_evidence(
    checkpoint_dir: &Path,
    handoff: &SliceBHandoff,
    terminal: &str,
) -> anyhow::Result<(SliceBEvidenceBundle, PortableWorkState)> {
    let claimed = terminal
        .strip_prefix("outcome:completed:")
        .ok_or_else(|| anyhow::anyhow!("terminal claim is not a completed outcome: {terminal}"))?;
    let bundle_path = checkpoint_dir.join(EVIDENCE_BUNDLE_FILE);
    let text = std::fs::read_to_string(&bundle_path).map_err(|e| {
        anyhow::anyhow!(
            "terminal evidence bundle is missing ({}): {e}",
            bundle_path.display()
        )
    })?;
    let bundle: SliceBEvidenceBundle = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("terminal evidence bundle is corrupt: {e}"))?;
    bundle.verify()?;
    anyhow::ensure!(
        bundle.bundle_digest == claimed,
        "terminal claim does not bind the persisted evidence bundle"
    );
    anyhow::ensure!(
        bundle.handoff_digest == handoff.checkpoint_digest,
        "terminal evidence belongs to a different handoff"
    );
    // Exact evidence inventory: every required artifact kind appears exactly
    // once at its canonical path, and no unaccounted artifact is accepted.
    for (kind, expected_path) in REQUIRED_EVIDENCE_ARTIFACTS {
        let matching: Vec<&EvidenceArtifact> = bundle
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == *kind)
            .collect();
        anyhow::ensure!(
            matching.len() == 1,
            "expected exactly one {kind:?} evidence artifact, found {}",
            matching.len()
        );
        anyhow::ensure!(
            matching[0].path == *expected_path,
            "{kind:?} evidence artifact has path {:?}, expected {expected_path:?}",
            matching[0].path
        );
    }
    for artifact in &bundle.artifacts {
        anyhow::ensure!(
            artifact.path.starts_with("evidence/") && !artifact.path.contains(".."),
            "evidence artifact escapes the checkpoint directory: {}",
            artifact.path
        );
        anyhow::ensure!(
            REQUIRED_EVIDENCE_ARTIFACTS.contains(&(artifact.kind.as_str(), artifact.path.as_str())),
            "unaccounted evidence artifact {} at {}",
            artifact.kind,
            artifact.path
        );
        let path = checkpoint_dir.join(&artifact.path);
        let bytes = std::fs::read(&path)
            .map_err(|e| anyhow::anyhow!("missing evidence artifact {}: {e}", path.display()))?;
        anyhow::ensure!(
            sha256_hex(&bytes) == artifact.digest,
            "evidence artifact digest mismatch: {}",
            artifact.path
        );
    }
    let after_path = checkpoint_dir.join(&bundle.after_state_path);
    let after_text = std::fs::read_to_string(&after_path)
        .map_err(|e| anyhow::anyhow!("after-state is missing ({}): {e}", after_path.display()))?;
    let after = portable_state::from_json(&after_text)
        .map_err(|e| anyhow::anyhow!("after-state does not import: {e:#}"))?;
    anyhow::ensure!(
        portable_state::state_digest(&after)? == bundle.after_state_digest,
        "after-state digest does not match the evidence bundle"
    );
    let step1: Vec<&WorkStep> = after.steps.iter().filter(|s| s.step_id == STEP1).collect();
    anyhow::ensure!(step1.len() == 1, "after-state must carry exactly one STEP1");
    anyhow::ensure!(
        step1[0].status == WorkStepStatus::Completed,
        "after-state does not record STEP1 as completed"
    );
    // Exactly one completed STEP2 with exactly one start and one completion
    // timestamp, ordered, and bound to B's persisted execution provenance.
    let step2: Vec<&WorkStep> = after.steps.iter().filter(|s| s.step_id == STEP2).collect();
    anyhow::ensure!(
        step2.len() == 1,
        "after-state must carry exactly one STEP2, found {}",
        step2.len()
    );
    anyhow::ensure!(
        step2[0].status == WorkStepStatus::Completed,
        "after-state does not record STEP2 as completed"
    );
    let started_at = step2[0]
        .started_at
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("after-state STEP2 carries no start timestamp"))?;
    let completed_at = step2[0]
        .completed_at
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("after-state STEP2 carries no completion timestamp"))?;
    let started = chrono::DateTime::parse_from_rfc3339(started_at)
        .map_err(|e| anyhow::anyhow!("STEP2 start timestamp is not RFC 3339: {e}"))?;
    let completed = chrono::DateTime::parse_from_rfc3339(completed_at)
        .map_err(|e| anyhow::anyhow!("STEP2 completion timestamp is not RFC 3339: {e}"))?;
    anyhow::ensure!(
        started <= completed,
        "STEP2 start timestamp is after completion"
    );
    let b_executions: Vec<&ExecutionProvenance> = after
        .execution_history
        .iter()
        .filter(|entry| entry.harness.as_deref() == Some(PROTOCOL_HARNESS_ID))
        .collect();
    anyhow::ensure!(
        b_executions.len() == 1,
        "after-state must carry exactly one B execution provenance entry"
    );
    anyhow::ensure!(
        b_executions[0].started_at.as_deref() == Some(started_at),
        "STEP2 started_at is not the actual execution start"
    );
    anyhow::ensure!(
        b_executions[0].completed_at.as_deref() == Some(completed_at),
        "STEP2 completed_at is not the recorded execution completion"
    );
    // Every bundle artifact is referenced EXACTLY (kind, path/URI and digest),
    // never by a coincidental digest match elsewhere.
    for artifact in &bundle.artifacts {
        let matching: Vec<&PortableRef> = after
            .artifact_refs
            .iter()
            .filter(|reference| reference.uri == artifact.path)
            .collect();
        anyhow::ensure!(
            matching.len() == 1,
            "after-state must reference evidence artifact {} exactly once, found {}",
            artifact.path,
            matching.len()
        );
        anyhow::ensure!(
            matching[0].kind == PortableRefKind::Artifact,
            "after-state reference {} is not an artifact reference",
            artifact.path
        );
        anyhow::ensure!(
            matching[0].digest.as_deref() == Some(artifact.digest.as_str()),
            "after-state reference {} carries a different digest",
            artifact.path
        );
    }
    // The outcome validation result references the exact outcome evidence.
    let outcome_artifact = bundle
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == "harness-outcome")
        .ok_or_else(|| anyhow::anyhow!("bundle carries no harness-outcome artifact"))?;
    let validations: Vec<&ValidationResult> = after
        .validation_results
        .iter()
        .filter(|validation| validation.result_id == "val-slice-b-step-2")
        .collect();
    anyhow::ensure!(
        validations.len() == 1,
        "after-state must carry exactly one STEP2 validation result"
    );
    let validation_evidence = validations[0]
        .evidence
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("STEP2 validation carries no evidence reference"))?;
    anyhow::ensure!(
        validation_evidence.kind == PortableRefKind::Validation
            && validation_evidence.uri == OUTCOME_EVIDENCE_FILE
            && validation_evidence.digest.as_deref() == Some(outcome_artifact.digest.as_str()),
        "STEP2 validation evidence does not bind the persisted outcome artifact"
    );
    // The replacement workspace provenance must verify mutually: strict
    // parses, the ref authenticates the manifest, and both agree with the
    // handoff's logical workspace and pinned revision (no physical path).
    let persisted_manifest = WorkspaceManifestV1::parse_json(
        &std::fs::read_to_string(checkpoint_dir.join(WORKSPACE_MANIFEST_EVIDENCE_FILE))
            .map_err(|e| anyhow::anyhow!("workspace manifest evidence missing: {e}"))?,
    )?;
    let persisted_ref = WorkspaceRefV1::parse_json(
        &std::fs::read_to_string(checkpoint_dir.join(WORKSPACE_REF_EVIDENCE_FILE))
            .map_err(|e| anyhow::anyhow!("workspace ref evidence missing: {e}"))?,
    )?;
    persisted_ref.verify_manifest_attestation(&persisted_manifest)?;
    anyhow::ensure!(
        persisted_ref.base_revision == persisted_manifest.base_revision,
        "workspace ref base revision disagrees with the manifest"
    );
    anyhow::ensure!(
        persisted_manifest.workspace_id == handoff.workspace_remap.workspace_id
            && persisted_ref.workspace_id == handoff.workspace_remap.workspace_id,
        "replacement workspace names a different logical workspace"
    );
    anyhow::ensure!(
        persisted_manifest.base_revision == handoff.workspace_remap.allowed_head_revision,
        "replacement workspace is not pinned at the handoff revision"
    );
    anyhow::ensure!(
        persisted_ref.head_revision.as_deref()
            == Some(handoff.workspace_remap.allowed_head_revision.as_str()),
        "replacement workspace ref does not carry the acquired revision"
    );
    anyhow::ensure!(
        persisted_manifest.repo_identity == handoff.workspace_manifest.repo_identity
            && persisted_ref.repo_identity == handoff.workspace_manifest.repo_identity,
        "replacement workspace names a different repository identity"
    );
    anyhow::ensure!(
        persisted_manifest.adapter == AdapterKind::GitWorktree
            && persisted_ref.adapter == AdapterKind::GitWorktree
            && persisted_manifest.adapter_revision == ADAPTER_REVISION
            && persisted_ref.adapter_revision == ADAPTER_REVISION,
        "replacement workspace carries a different adapter identity"
    );
    // A replay must never re-import an after-state that regains authority the
    // handoff did not have.
    check_authority_narrowing(&handoff.portable_state.authority, &after.authority)
        .map_err(|error| anyhow::anyhow!("after-state authority widens the handoff: {error:#}"))?;
    Ok((bundle, after))
}

fn build_portable_state(
    base_revision: &str,
    artifact_digest: &str,
    native_output_digest: &str,
    native_outcome: &HarnessOutcome,
    journal_entry: &JournalEntryV1,
) -> PortableWorkState {
    let t = FIXED_TIME.to_string();
    // The recorded policy digest is the digest of the ONE policy derived from
    // this snapshot: identity is bound to the enforced fields, not a literal.
    let mut authority = AuthoritySnapshot {
        authority: AuthorityLevel::Execute,
        allowed_paths: vec![INSPECTED_FILE.to_string()],
        forbidden_paths: vec![
            "Cargo.toml".to_string(),
            "Cargo.lock".to_string(),
            ".github/".to_string(),
        ],
        allow_dependency_changes: false,
        max_files_changed: Some(1),
        max_lines_changed: Some(4),
        policy_digest: None,
    };
    authority.policy_digest = Some(
        derive_effective_policy(&authority)
            .expect("fixture authority derives one valid policy")
            .digest(),
    );
    PortableWorkState {
        schema_version: PORTABLE_WORK_STATE_SCHEMA_VERSION,
        work: WorkIdentity {
            work_id: WORK_ID.to_string(),
            task_id: TASK_ID.to_string(),
            objective: "Inspect src/bucket.rs through the native adapter, then complete the \
                      pending protocol-bridge step against the verified artifact"
                .to_string(),
            created_at: t.clone(),
            updated_at: t.clone(),
        },
        repository: RepositorySnapshot {
            identity: REPO_IDENTITY_URL.to_string(),
            branch: "continuation-slice-b".to_string(),
            revision: base_revision.to_string(),
            // No physical workspace path: A's worktree is deleted after the
            // handoff, and workspace identity/remap carries recreation.
            local_path: None,
        },
        plan: Some(Plan {
            plan_id: "plan-continuation-slice-b-1".to_string(),
            title: "native inspection, then protocol bridge".to_string(),
            summary: "step 1 inspects the durable artifact through the native adapter; \
                      step 2 resumes it through the protocol bridge"
                .to_string(),
            step_ids: vec![STEP1.to_string(), STEP2.to_string()],
        }),
        steps: vec![
            WorkStep {
                step_id: STEP1.to_string(),
                title: format!("Inspect {INSPECTED_FILE} through the governed native adapter"),
                status: WorkStepStatus::Completed,
                blocked_reason: None,
                started_at: Some(t.clone()),
                completed_at: Some(t.clone()),
                notes: vec![
                    format!("native capability {NATIVE_INSPECT_CAPABILITY} via HarnessDispatch"),
                    format!("inspection output digest {native_output_digest}"),
                    format!(
                        "outcome evidence digest {}",
                        native_outcome.evidence_entry_digest
                    ),
                    format!("journal entry digest {}", journal_entry.entry_digest),
                ],
            },
            WorkStep {
                step_id: STEP2.to_string(),
                title: "Complete the pending protocol-bridge step against the verified artifact"
                    .to_string(),
                status: WorkStepStatus::Pending,
                blocked_reason: None,
                started_at: None,
                completed_at: None,
                notes: vec![],
            },
        ],
        decisions: vec![DecisionRecord {
            decision_id: "dec-continuation-slice-b-1".to_string(),
            subject: "continuation strategy".to_string(),
            decision: "Hand off through verified portable state; never resume a native \
                       checkpoint in the protocol adapter."
                .to_string(),
            status: DecisionStatus::Accepted,
            confidence: None,
            provenance: vec![
                DecisionProvenance {
                    kind: ProvenanceKind::RepositorySource,
                    source: None,
                    summary: format!("repository pinned at {base_revision}"),
                    recorded_at: t.clone(),
                },
                DecisionProvenance {
                    kind: ProvenanceKind::Artifact,
                    source: None,
                    summary: format!("verified inspected artifact digest {artifact_digest}"),
                    recorded_at: t.clone(),
                },
                DecisionProvenance {
                    kind: ProvenanceKind::ToolResult,
                    source: None,
                    summary: "native inspection executed through one governed dispatch call"
                        .to_string(),
                    recorded_at: t.clone(),
                },
            ],
            supersedes: vec![],
            superseded_by: None,
            conflicts_with: vec![],
            created_at: t.clone(),
        }],
        context_refs: vec![],
        artifact_refs: vec![
            PortableRef {
                kind: PortableRefKind::Artifact,
                uri: format!("artifacts/{artifact_digest}"),
                digest: Some(artifact_digest.to_string()),
                media_type: Some("text/plain".to_string()),
            },
            PortableRef {
                kind: PortableRefKind::Artifact,
                uri: format!("artifacts/{native_output_digest}"),
                digest: Some(native_output_digest.to_string()),
                media_type: Some("application/json".to_string()),
            },
        ],
        proposal_ref: None,
        diff_ref: None,
        validation_results: vec![],
        review_results: vec![],
        failures: vec![],
        authority,
        execution_history: vec![ExecutionProvenance {
            execution_id: "run-continuation-slice-b-1".to_string(),
            provider: None,
            model: None,
            harness: Some(NATIVE_HARNESS_ID.to_string()),
            harness_version: Some(NATIVE_REVISION.to_string()),
            started_at: Some(t.clone()),
            completed_at: Some(t),
        }],
        compatibility: CompatibilityMetadata {
            state_schema_version: PORTABLE_WORK_STATE_SCHEMA_VERSION,
            required_capabilities: vec!["process-exec".to_string()],
            optional_capabilities: vec!["filesystem-read".to_string()],
            resume_blockers: vec![],
        },
        created_at: FIXED_TIME.to_string(),
        updated_at: FIXED_TIME.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Worker A child process
// ---------------------------------------------------------------------------

#[tokio::test]
async fn slice_b_worker_a_child() {
    if std::env::var(ENV_ROLE).as_deref() != Ok(ROLE_A) {
        return;
    }
    let code = match worker_a_main().await {
        Ok(result) => {
            let _ = write_result(ENV_RESULT, &result);
            0
        }
        Err(error) => {
            let _ = write_result(
                ENV_RESULT,
                &json!({"outcome": "error", "diagnostics": [format!("{error:#}")]}),
            );
            2
        }
    };
    std::process::exit(code);
}

async fn worker_a_main() -> anyhow::Result<Value> {
    let sandbox = PathBuf::from(std::env::var(ENV_SANDBOX)?);
    let checkpoint_path = PathBuf::from(std::env::var(ENV_CHECKPOINT)?);
    let checkpoint_dir = PathBuf::from(std::env::var(ENV_CHECKPOINT_DIR)?);
    std::fs::create_dir_all(checkpoint_dir.join("artifacts"))?;
    let source = sandbox.join("source");
    let workspaces_a = sandbox.join("workspaces_a");
    std::fs::create_dir_all(&workspaces_a)?;

    let base_revision = stage_source_repository(&fixture_repo(), &source, REPO_IDENTITY_URL)
        .map_err(|e| anyhow::anyhow!("stage source: {e}"))?;

    let manifest = WorkspaceManifestV1 {
        schema_version: WORKSPACE_SCHEMA_VERSION.to_string(),
        workspace_id: WORK_ID.to_string(),
        adapter: AdapterKind::GitWorktree,
        adapter_revision: ADAPTER_REVISION.to_string(),
        repo_identity: REPO_IDENTITY_URL.to_string(),
        base_revision: base_revision.clone(),
        branch: None,
        mode: WorkspaceMode::Writable,
        writable_scopes: vec![INSPECTED_FILE.to_string()],
        resource_lock_id: format!("continuation-lock-{WORK_ID}"),
        created_at: FIXED_TIME.to_string(),
        content_digest: None,
    }
    .sealed();

    let adapter = GitWorktreeWorkspace {
        parent_dir: workspaces_a,
        source_repo: source.clone(),
    };
    let acquired = WorkspaceAdapter::acquire(&adapter, &manifest)?;
    anyhow::ensure!(
        acquired.revision == base_revision,
        "acquired revision {} != pinned {}",
        acquired.revision,
        base_revision
    );
    acquired.ensure_writable()?;
    WorkspaceAdapter::validate(&adapter, &acquired)?;
    let worktree_root = acquired.root.clone();

    // ---- Completed semantic step: REAL native inspection. ----
    let node_manifest = node_manifest(NATIVE_NODE_ID);
    let local_restrictions = restrictions();
    let mut registry = CapabilityRegistry::new();
    registry.declare(
        NATIVE_INSPECT_CAPABILITY,
        native_capability(NativeInspectConfig::default(), worktree_root.clone()),
    );
    let mut runner = NodeRunner::new(
        registry,
        common::permit_for(&[NATIVE_NODE_ID], &[NATIVE_INSPECT_CAPABILITY]),
    );
    let harness = NativeHarness::new();
    anyhow::ensure!(
        harness.declaration().harness_id == NATIVE_HARNESS_ID
            && harness.declaration().identity.revision == NATIVE_REVISION
    );
    let inspect_step = HarnessStep {
        step_id: STEP1.to_string(),
        capability: NATIVE_INSPECT_CAPABILITY.to_string(),
        args: json!({"path": INSPECTED_FILE}),
    };
    let (outcome, dispatch_calls) = {
        let mut dispatch = HarnessDispatch::new(
            &harness,
            &node_manifest,
            &local_restrictions,
            vec![],
            &mut runner,
        );
        let outcome = harness.run(inspect_step, &mut dispatch).await?;
        (outcome, dispatch.calls())
    };
    anyhow::ensure!(
        dispatch_calls == 1,
        "native step issued {dispatch_calls} calls"
    );
    outcome.verify()?;
    anyhow::ensure!(outcome.harness_id == NATIVE_HARNESS_ID);
    anyhow::ensure!(outcome.events.len() == 2);
    anyhow::ensure!(outcome.events[0].correlation_id == STEP1);
    anyhow::ensure!(outcome.events[1].correlation_id == STEP1);

    let journal_entry = runner
        .journal()
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("native step produced no governed journal entry"))?;
    anyhow::ensure!(
        outcome.evidence_entry_digest == journal_entry.entry_digest,
        "outcome evidence digest is not bound to the actual journal entry"
    );
    verify_journal_entry_digest(&journal_entry)?;

    let parsed: Value = serde_json::from_str(&outcome.output)?;
    let artifact_digest = parsed["sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("native output is missing sha256"))?
        .to_string();
    let file_bytes = std::fs::read(worktree_root.join(INSPECTED_FILE))?;
    anyhow::ensure!(
        artifact_digest == sha256_hex(&file_bytes),
        "native inspection digest does not match the workspace artifact"
    );
    anyhow::ensure!(parsed["path"] == json!(INSPECTED_FILE));
    anyhow::ensure!(parsed["sizeBytes"] == json!(file_bytes.len() as u64));
    anyhow::ensure!(parsed["contentReturned"] == json!(false));

    // Durable artifact pins: the inspected bytes and the sealed inspection
    // document, both content-addressed.
    std::fs::write(
        checkpoint_dir.join("artifacts").join(&artifact_digest),
        &file_bytes,
    )?;
    let native_output_digest = sha256_hex(outcome.output.as_bytes());
    std::fs::write(
        checkpoint_dir.join("artifacts").join(&native_output_digest),
        outcome.output.as_bytes(),
    )?;

    // ---- Canonical portable state + actual native checkpoint. ----
    let portable_state = build_portable_state(
        &base_revision,
        &artifact_digest,
        &native_output_digest,
        &outcome,
        &journal_entry,
    );
    let portable_state_digest = portable_state::state_digest(&portable_state)?;
    let harness_a = harness.checkpoint(&outcome, &portable_state_digest).await?;
    harness_a.verify()?;
    anyhow::ensure!(harness_a.harness_id == NATIVE_HARNESS_ID);
    anyhow::ensure!(harness_a.harness_revision == NATIVE_REVISION);
    anyhow::ensure!(harness_a.portable_state_digest == portable_state_digest);
    let native_continuation = harness.resume(&harness_a, &portable_state_digest).await?;
    anyhow::ensure!(native_continuation.harness_id == NATIVE_HARNESS_ID);
    anyhow::ensure!(native_continuation.harness_revision == NATIVE_REVISION);
    anyhow::ensure!(native_continuation.portable_state_digest == portable_state_digest);

    // Pin the repository revision for worker B. A performs inspection only, so
    // the head is the base revision; the ref makes that durable.
    git(&source, &["update-ref", CONTINUATION_REF, &base_revision])
        .map_err(|e| anyhow::anyhow!("pin continuation ref: {e}"))?;

    let mut workspace_ref = manifest.to_reference();
    workspace_ref.head_revision = Some(base_revision.clone());
    let remap = AllowedWorkspaceRemap {
        allowed_root_prefix: std::fs::canonicalize(&sandbox)?
            .to_string_lossy()
            .into_owned(),
        allowed_head_revision: base_revision.clone(),
        base_revision: base_revision.clone(),
        workspace_id: WORK_ID.to_string(),
        attestation: RemapAuthorization {
            reason: "resume in a fresh workspace recreated from the pinned durable revision"
                .to_string(),
            authorized_by: "operator-approved slice-b experiment".to_string(),
            recorded_at: FIXED_TIME.to_string(),
        },
    };

    let mut handoff = SliceBHandoff {
        schema_version: CHECKPOINT_SCHEMA_VERSION.to_string(),
        portable_state,
        portable_state_digest: portable_state_digest.clone(),
        harness_a: harness_a.clone(),
        harness_a_outcome: outcome.clone(),
        harness_a_journal_entry: journal_entry.clone(),
        workspace_manifest: manifest.clone(),
        workspace_ref,
        workspace_remap: remap,
        checkpoint_digest: String::new(),
    };
    handoff.checkpoint_digest = handoff.compute_digest()?;
    handoff.verify()?;
    atomic_write_json(&checkpoint_path, &handoff)?;

    // Worker B must not depend on A's workspace: tear it down after the
    // durable handoff exists.
    drop(acquired);
    git(
        &source,
        &[
            "worktree",
            "remove",
            "--force",
            &worktree_root.to_string_lossy(),
        ],
    )
    .map_err(|e| anyhow::anyhow!("remove worker A workspace: {e}"))?;

    Ok(json!({
        "role": "worker-a",
        "pid": std::process::id(),
        "outcome": "completed",
        "baseRevision": base_revision.clone(),
        "headRevision": base_revision,
        "worktreeRoot": worktree_root.to_string_lossy(),
        "artifactDigest": artifact_digest,
        "nativeOutputDigest": native_output_digest,
        "nativeEvidenceDigest": outcome.evidence_entry_digest,
        "nativeContinuationDigest": native_continuation.portable_state_digest,
        "nativeContinuationHarness": native_continuation.harness_id,
        "journalEntryDigest": journal_entry.entry_digest,
        "portableStateDigest": portable_state_digest,
        "harnessACheckpointDigest": harness_a.content_digest,
        "checkpointDigest": handoff.checkpoint_digest,
        "checkpointPath": checkpoint_path.to_string_lossy(),
        "adapterExecutions": 1,
        "governedJournalEntries": 1,
        "effectClass": "durable-completed",
    }))
}

// ---------------------------------------------------------------------------
// Worker B child process
// ---------------------------------------------------------------------------

struct WorkerBInputs {
    checkpoint_path: PathBuf,
    checkpoint_dir: PathBuf,
    source: PathBuf,
    remap_root: PathBuf,
    resume_authority: Option<AuthoritySnapshot>,
    worker_mode: String,
}

fn worker_b_inputs() -> anyhow::Result<WorkerBInputs> {
    let var = |k: &str| -> anyhow::Result<String> {
        std::env::var(k).map_err(|_| anyhow::anyhow!("missing env {k}"))
    };
    Ok(WorkerBInputs {
        checkpoint_path: PathBuf::from(var(ENV_CHECKPOINT)?),
        checkpoint_dir: PathBuf::from(var(ENV_CHECKPOINT_DIR)?),
        source: PathBuf::from(var(ENV_SOURCE)?),
        remap_root: PathBuf::from(var(ENV_REMAP_ROOT)?),
        resume_authority: std::env::var(ENV_RESUME_AUTHORITY)
            .ok()
            .map(|text| serde_json::from_str(&text))
            .transpose()?,
        worker_mode: std::env::var(ENV_WORKER_MODE).unwrap_or_else(|_| "echo".to_string()),
    })
}

#[tokio::test]
async fn slice_b_worker_b_child() {
    if std::env::var(ENV_ROLE).as_deref() != Ok(ROLE_B) {
        return;
    }
    let (code, result) = match worker_b_main().await {
        Ok(pair) => pair,
        Err(error) => (
            2,
            json!({"outcome": "error", "diagnostics": [format!("{error:#}")]}),
        ),
    };
    let _ = write_result(ENV_RESULT, &result);
    std::process::exit(code);
}

/// Child used only to prove the bounded wait kills and reaps a hung process.
#[test]
fn slice_b_hang_child() {
    if std::env::var(ENV_CHILD_HANG).as_deref() == Ok("1") {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

#[test]
#[should_panic(expected = "exceeded")]
fn child_timeout_kills_and_reaps() {
    run_child_with_timeout(
        "slice_b_hang_child",
        &[(ENV_CHILD_HANG, "1".to_string())],
        Duration::from_millis(500),
    );
}

fn refusal(mut result: Value, outcome: &str, diagnostics: Vec<String>) -> (i32, Value) {
    result["outcome"] = json!(outcome);
    result["effectClass"] = json!("refusal-before-execution");
    result["effectOutcomeUncertain"] = json!(false);
    result["adapterExecutions"] = json!(0);
    result["childExecutions"] = json!(0);
    result["diagnostics"] = json!(diagnostics);
    (3, result)
}

/// Every non-scope restriction the resumed operation must satisfy BEFORE any
/// effect, derived from ONE effective policy. The policy digest must bind
/// exactly that policy (not merely look like a SHA-256), the artifact must be
/// allowed and not forbidden, and a finite file budget must be able to cover
/// the declared effect surface.
fn authority_envelope_check(
    authority: &AuthoritySnapshot,
    artifact: &str,
) -> anyhow::Result<EffectiveAuthorityPolicy> {
    let policy = derive_effective_policy(authority)?;
    policy.verify_identity(authority)?;
    let artifact = continuation::normalize_authority_pattern(artifact)?;
    anyhow::ensure!(
        policy
            .allowed_paths
            .iter()
            .any(|pattern| path_pattern_covers(pattern, &artifact)),
        "artifact {artifact:?} is outside allowed_paths {:?}",
        policy.allowed_paths
    );
    anyhow::ensure!(
        !policy
            .forbidden_paths
            .iter()
            .any(|pattern| path_pattern_covers(pattern, &artifact)),
        "artifact {artifact:?} is forbidden"
    );
    if let Some(max_files) = policy.max_files_changed {
        // The bounded step consumes at least the verified artifact, so a zero
        // budget is unsatisfiable and is refused before the durable claim.
        anyhow::ensure!(
            max_files >= 1,
            "max_files_changed {max_files} cannot cover the declared effect surface"
        );
    }
    // RESIDUAL RISK, documented rather than papered over: the process-exec
    // contract exposes no filesystem sandbox, so a finite max_files_changed /
    // max_lines_changed cannot be enforced against arbitrary child writes
    // BEFORE they occur. Disposition chosen here: (a) bind the complete policy
    // (allowed/forbidden paths, dependency permission, budgets, digest) to the
    // permit and the declared effect surface before the child; (b) refuse when
    // the declared surface cannot fit the budget; (c) keep the post-effect
    // audit as defense in depth and classify any violation as uncertain. This
    // is NOT prevention. The equal-authority success case is preserved because
    // the fixture adapter's declared effect surface performs no workspace
    // writes: only the fixed marker channel writes, and it is excluded from
    // the audit.
    Ok(policy)
}

/// Post-effect enforcement (defense in depth only) of the SAME effective
/// policy against the actual workspace: changed paths, file count, line count
/// and dependency changes.
fn verify_workspace_within_authority(
    worktree: &Path,
    base_revision: &str,
    authority: &AuthoritySnapshot,
) -> anyhow::Result<()> {
    let policy = derive_effective_policy(authority)?;
    policy.verify_identity(authority)?;
    let status = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .map_err(|e| anyhow::anyhow!("workspace status unreadable: {e}"))?;
    let changed: Vec<String> = status
        .lines()
        .filter(|line| line.len() > 3)
        .map(|line| line[3..].trim().trim_matches('"').replace('\\', "/"))
        .filter(|path| path != TEST_MARKER_CONTROL && path != TEST_MARKER_EFFECTS)
        .collect();
    for path in &changed {
        anyhow::ensure!(
            policy
                .allowed_paths
                .iter()
                .any(|allowed| path_pattern_covers(allowed, path)),
            "changed path {path:?} is outside allowed_paths"
        );
        anyhow::ensure!(
            !policy
                .forbidden_paths
                .iter()
                .any(|forbidden| path_pattern_covers(forbidden, path)),
            "changed path {path:?} is forbidden"
        );
    }
    if let Some(max_files) = policy.max_files_changed {
        anyhow::ensure!(
            changed.len() <= max_files,
            "{} files changed exceed max_files_changed {max_files}",
            changed.len()
        );
    }
    if !policy.allow_dependency_changes {
        for path in &changed {
            for dependency in ["Cargo.toml", "Cargo.lock"] {
                anyhow::ensure!(
                    !path_pattern_covers(dependency, path),
                    "dependency file {path:?} changed without authorization"
                );
            }
        }
    }
    let numstat = git(worktree, &["diff", "--numstat", base_revision])
        .map_err(|e| anyhow::anyhow!("workspace diff unreadable: {e}"))?;
    let lines_changed: usize = numstat
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let _path = fields.next()?;
            let added = fields.next()?.parse::<usize>().ok()?;
            let deleted = fields.next()?.parse::<usize>().ok()?;
            Some(added + deleted)
        })
        .sum();
    if let Some(max_lines) = policy.max_lines_changed {
        anyhow::ensure!(
            lines_changed <= max_lines,
            "{lines_changed} lines changed exceed max_lines_changed {max_lines}"
        );
    }
    Ok(())
}

/// Capabilities the effective authority may invoke. A real process-exec
/// effect requires apply-capable authority (`Assist`/`Execute`); `Review` and
/// `Propose` receive none.
fn permitted_capabilities(level: AuthorityLevel) -> &'static [&'static str] {
    if level.can_apply() {
        &[PROTOCOL_BRIDGE_CAPABILITY]
    } else {
        &[]
    }
}

/// Local policy derived from the ONE effective authority policy: the
/// forbidden set is the policy's, and a level that cannot apply (or a policy
/// with no allowed path) loses the writable scope, not just a label.
fn restrictions_for(level: AuthorityLevel, policy: &EffectiveAuthorityPolicy) -> LocalRestrictions {
    let mut effective = restrictions();
    effective.forbidden_paths = policy.forbidden_paths.clone();
    if !level.can_apply() || policy.allowed_paths.is_empty() {
        effective.writable_scopes.clear();
    }
    effective
}

/// Map the Lite authority level to the SOMA authority profile through the
/// existing governance-compiler contract (never a hardcoded profile).
fn authority_profile_for(
    level: AuthorityLevel,
    authority: &AuthoritySnapshot,
) -> anyhow::Result<AuthorityProfile> {
    let manifest = node_manifest(PROTOCOL_NODE_ID);
    let policy = derive_effective_policy(authority)?;
    let local = restrictions_for(level, &policy);
    let snapshot = resolve_effective(&manifest, &local, FIXED_TIME.to_string())?;
    Ok(map_lite_authority(level, &snapshot, ExecutionClass::Deterministic).authority)
}

/// Install a deliberately invalid state and re-seal only the handoff document
/// digest: the recorded state digest is left stale so `verify()` must refuse
/// the state instead of accepting it.
fn reseal_handoff_with_unverified_state(handoff: &mut SliceBHandoff, state: PortableWorkState) {
    handoff.portable_state = state;
    reseal_handoff(handoff);
}

/// Recompute a snapshot's policy digest so it binds the mutated policy.
fn rebind_policy_digest(authority: &mut AuthoritySnapshot) {
    authority.policy_digest = Some(
        derive_effective_policy(authority)
            .expect("mutated authority derives a policy")
            .digest(),
    );
}

fn make_dir_link(target: &Path, link: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_err() {
            let status = Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()?;
            anyhow::ensure!(status.success(), "cannot create directory junction");
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)?;
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (target, link);
        anyhow::bail!("directory links are not supported on this platform");
    }
    Ok(())
}

fn remove_dir_link(link: &Path) {
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(link);
    }
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(link);
    }
}

fn write_failure_evidence(
    checkpoint_dir: &Path,
    handoff: &SliceBHandoff,
    effect_class: &str,
    child_starts: usize,
    adapter_executions: usize,
    journal_entries: usize,
    error: &str,
) -> anyhow::Result<SliceBFailureEvidence> {
    let mut evidence = SliceBFailureEvidence {
        schema_version: EVIDENCE_SCHEMA_VERSION.to_string(),
        handoff_digest: handoff.checkpoint_digest.clone(),
        effect_class: effect_class.to_string(),
        child_starts,
        adapter_executions,
        journal_entries,
        error: error.to_string(),
        recorded_at: now_iso(),
        evidence_digest: String::new(),
    };
    evidence.evidence_digest = evidence.compute_digest()?;
    atomic_write_json(&checkpoint_dir.join(FAILURE_EVIDENCE_FILE), &evidence)?;
    Ok(evidence)
}

fn verify_failure_evidence(
    checkpoint_dir: &Path,
    handoff: &SliceBHandoff,
    detail: &str,
) -> anyhow::Result<SliceBFailureEvidence> {
    let mut parts = detail.splitn(3, ':');
    let class = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("failure detail carries no effect class"))?;
    let child_starts: usize = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("failure detail carries no child-start count"))?
        .parse()?;
    let digest = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("failure detail carries no evidence digest"))?;
    let path = checkpoint_dir.join(FAILURE_EVIDENCE_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("failure evidence missing ({}): {e}", path.display()))?;
    let evidence: SliceBFailureEvidence = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("failure evidence corrupt: {e}"))?;
    evidence.verify()?;
    anyhow::ensure!(
        evidence.evidence_digest == digest,
        "failure evidence digest does not match the durable claim"
    );
    anyhow::ensure!(
        evidence.effect_class == class,
        "failure evidence class does not match the durable claim"
    );
    anyhow::ensure!(
        evidence.child_starts == child_starts,
        "failure evidence child-start count does not match the durable claim"
    );
    anyhow::ensure!(
        evidence.handoff_digest == handoff.checkpoint_digest,
        "failure evidence belongs to a different handoff"
    );
    Ok(evidence)
}

/// Effect state accumulated after the durable claim, consumed by the single
/// post-claim finalizer.
#[derive(Debug, Default)]
struct PostClaimTracking {
    adapter_calls: usize,
    adapter_executions: usize,
    journal_entries: usize,
    workspace_created: bool,
    child_attempt: Option<ChildAttempt>,
}

impl PostClaimTracking {
    /// Known-no-effect requires no adapter call and no child start. Anything
    /// else -- workspace acquisition, a measured/uncertain child, or
    /// unreadable marker evidence -- is uncertain.
    fn classification(&self) -> (&'static str, bool) {
        let no_effect = self.adapter_calls == 0
            && !self.workspace_created
            && matches!(&self.child_attempt, None | Some(ChildAttempt::KnownNoStart));
        if no_effect {
            ("refusal-before-execution", false)
        } else {
            ("post-start-uncertain", true)
        }
    }

    fn child_starts(&self) -> usize {
        match &self.child_attempt {
            Some(ChildAttempt::KnownStarts(starts)) => *starts,
            _ => 0,
        }
    }
}

/// The ONE finalizer for every ordinary post-claim exit. It preserves the
/// failure durably; if persistence itself fails it never launders the attempt
/// into a known-no-effect and never enables a retry (the claim stays
/// in-progress/uncertain).
fn finalize_claimed_failure(
    inputs: &WorkerBInputs,
    handoff: &SliceBHandoff,
    key: &str,
    run_id: &str,
    mut result: Value,
    tracked: &PostClaimTracking,
    error: anyhow::Error,
) -> (i32, Value) {
    let error_text = format!("{error:#}");
    let (effect_class, uncertain) = tracked.classification();
    let child_starts = tracked.child_starts();
    if result["outcome"].is_null() {
        result["outcome"] = json!("claimed-step-failed");
    }
    result["effectClass"] = json!(if uncertain {
        "effect-outcome-uncertain"
    } else {
        "refusal-before-execution"
    });
    result["effectOutcomeUncertain"] = json!(uncertain);
    result["adapterExecutions"] = json!(tracked.adapter_executions);
    result["childExecutions"] = match &tracked.child_attempt {
        Some(ChildAttempt::Uncertain(_)) => json!(null),
        Some(ChildAttempt::KnownStarts(starts)) => json!(starts),
        Some(ChildAttempt::KnownNoStart) | None => json!(0),
    };
    result["childStartEvidence"] = json!(match &tracked.child_attempt {
        None => "not-attempted".to_string(),
        Some(attempt) => format!("{attempt:?}"),
    });
    result["diagnostics"] = json!([error_text]);
    let persisted = write_failure_evidence(
        &inputs.checkpoint_dir,
        handoff,
        effect_class,
        child_starts,
        tracked.adapter_executions,
        tracked.journal_entries,
        &error_text,
    )
    .and_then(|evidence| {
        record_failed(
            &inputs.source,
            key,
            run_id,
            &format!("{effect_class}:{child_starts}:{}", evidence.evidence_digest),
        )?;
        Ok(evidence)
    });
    match persisted {
        Ok(evidence) => {
            result["priorFailure"] = serde_json::to_value(&evidence).unwrap_or(Value::Null);
            result["terminalEvidence"] = json!(
                claim_entry(&inputs.source, key)
                    .ok()
                    .flatten()
                    .and_then(|entry| entry.proposal_id)
            );
        }
        Err(persist_error) => {
            // No terminal record we can prove: the durable claim stays
            // in-progress/uncertain and a retry is impossible.
            result["outcome"] = json!("failure-record-uncertain");
            result["effectOutcomeUncertain"] = json!(true);
            result["effectClass"] = json!("effect-outcome-uncertain");
            result["failureRecordError"] = json!(format!("{persist_error:#}"));
            result["terminalEvidence"] = json!(
                claim_entry(&inputs.source, key)
                    .ok()
                    .flatten()
                    .and_then(|entry| entry.proposal_id)
            );
        }
    }
    (3, result)
}

async fn worker_b_main() -> anyhow::Result<(i32, Value)> {
    let inputs = worker_b_inputs()?;
    let started_at = now_iso();
    let protocol_manifest = node_manifest(PROTOCOL_NODE_ID);
    let run_id = format!(
        "worker-b-{}-{}",
        inputs.checkpoint_path.to_string_lossy(),
        std::process::id()
    );
    let mut result = json!({
        "role": "worker-b",
        "pid": std::process::id(),
        "checkpointDigest": null,
        "portableStateDigest": null,
        "nativeHarnessId": null,
        "nativeRevision": null,
        "protocolHarnessId": null,
        "protocolRevision": null,
        "outcome": null,
        "effectClass": null,
        "effectOutcomeUncertain": null,
        "adapterExecutions": 0,
        "childExecutions": 0,
        "workspaceCreated": false,
        "workspaceRoot": null,
        "workspaceRevision": null,
        "workspaceManifestDigest": null,
        "workspaceRefDigest": null,
        "raceSubstituted": null,
        "raceMovedPath": null,
        "stepClaim": "unclaimed",
        "terminalEvidence": null,
        "compatibility": null,
        "negotiatedEffectClasses": null,
        "coveredCapabilities": null,
        "invocationPermit": null,
        "declaredAuthorityProfile": null,
        "effectiveAuthorityProfile": null,
        "permittedCapabilities": null,
        "invocationPermitAuthorized": null,
        "resumeAuthority": "equal",
        "protocolCheckpointDigest": null,
        "continuationDigest": null,
        "afterStateDigest": null,
        "afterStateImported": false,
        "afterStateStep2": null,
        "afterStateAuthority": null,
        "evidenceBundleDigest": null,
        "markerPath": null,
        "priorFailure": null,
        "diagnostics": [],
    });

    // ---- 1. Load and verify the durable handoff. ----
    let bytes = match std::fs::read(&inputs.checkpoint_path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(refusal(result, "missing-checkpoint", vec![])),
    };
    let handoff: SliceBHandoff = match serde_json::from_slice(&bytes) {
        Ok(handoff) => handoff,
        Err(error) => {
            return Ok(refusal(
                result,
                "corrupted-checkpoint",
                vec![format!("handoff bytes do not parse: {error}")],
            ));
        }
    };
    result["checkpointDigest"] = json!(handoff.checkpoint_digest.clone());
    result["portableStateDigest"] = json!(handoff.portable_state_digest.clone());
    result["nativeHarnessId"] = json!(handoff.harness_a.harness_id.clone());
    result["nativeRevision"] = json!(handoff.harness_a.harness_revision.clone());
    if let Err(error) = handoff.verify() {
        return Ok(refusal(
            result,
            "corrupted-checkpoint",
            vec![format!("{error:#}")],
        ));
    }

    // ---- 2. Recompute the ACTUAL portable-state digest. ----
    let state = portable_state::from_json(&serde_json::to_string(&handoff.portable_state)?)
        .map_err(|error| anyhow::anyhow!("embedded portable state does not import: {error:#}"))?;
    let digest = portable_state::state_digest(&state)?;
    if digest != handoff.portable_state_digest {
        return Ok(refusal(
            result,
            "stale-portable-state",
            vec!["recomputed portable state digest differs from the handoff".to_string()],
        ));
    }

    // ---- 3. Verify the native checkpoint identity/revision/state binding. ----
    let native = NativeHarness::new();
    if let Err(error) = native.resume(&handoff.harness_a, &digest).await {
        return Ok(refusal(
            result,
            "corrupted-checkpoint",
            vec![format!("native checkpoint does not verify: {error:#}")],
        ));
    }
    // A's checkpoint is verified in A's own adapter above. It is NEVER used as
    // B's continuation: the cross-harness handoff is the portable state, and B
    // exports its own checkpoint from its own outcome later. The intentional
    // identity mismatch is exercised by the dedicated refusal test.

    // ---- 4. Repository revision and artifact pins. ----
    let pin = match git(&inputs.source, &["rev-parse", CONTINUATION_REF]) {
        Ok(pin) => pin,
        Err(error) => {
            return Ok(refusal(
                result,
                "stale-repository-revision",
                vec![format!("continuation ref unreadable: {error}")],
            ));
        }
    };
    if pin != state.repository.revision {
        return Ok(refusal(
            result,
            "stale-repository-revision",
            vec![format!(
                "pinned ref {CONTINUATION_REF} is {pin}, checkpoint recorded {}",
                state.repository.revision
            )],
        ));
    }
    if git(
        &inputs.source,
        &[
            "merge-base",
            "--is-ancestor",
            &handoff.workspace_remap.base_revision,
            &state.repository.revision,
        ],
    )
    .is_err()
    {
        return Ok(refusal(
            result,
            "stale-repository-revision",
            vec!["recorded revision is not a descendant of the base revision".to_string()],
        ));
    }
    let artifact_digest = match handoff
        .portable_state
        .artifact_refs
        .first()
        .and_then(|r| r.digest.clone())
    {
        Some(digest) => digest,
        None => {
            return Ok(refusal(
                result,
                "artifact-mismatch",
                vec!["portable state carries no artifact pin".to_string()],
            ));
        }
    };
    for reference in &handoff.portable_state.artifact_refs {
        anyhow::ensure!(
            reference.uri.starts_with("artifacts/") && !reference.uri.contains(".."),
            "artifact ref escapes the checkpoint directory: {:?}",
            reference.uri
        );
        let path = inputs.checkpoint_dir.join(&reference.uri);
        let artifact_bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                return Ok(refusal(
                    result,
                    "artifact-mismatch",
                    vec![format!("missing artifact blob {}", path.display())],
                ));
            }
        };
        if Some(sha256_hex(&artifact_bytes)) != reference.digest {
            return Ok(refusal(
                result,
                "artifact-mismatch",
                vec![format!(
                    "artifact blob digest differs for {}",
                    reference.uri
                )],
            ));
        }
    }

    // ---- 5. Authority may only narrow; the narrowed authority is what
    // governs negotiation and the actual permit. ----
    let resume_authority = inputs
        .resume_authority
        .clone()
        .unwrap_or_else(|| handoff.portable_state.authority.clone());
    if let Err(error) =
        check_authority_narrowing(&handoff.portable_state.authority, &resume_authority)
    {
        return Ok(refusal(
            result,
            "authority-widened",
            vec![format!("{error:#}")],
        ));
    }
    result["resumeAuthority"] = json!(if inputs.resume_authority.is_some() {
        "overridden"
    } else {
        "equal"
    });
    // Every non-scope restriction is checked here, before the claim or any
    // effect; an unenforceable/unsatisfied envelope refuses closed. The
    // returned policy is the ONE policy the permit and effect are bound to.
    let effective_policy = match authority_envelope_check(&resume_authority, INSPECTED_FILE) {
        Ok(policy) => policy,
        Err(error) => {
            return Ok(refusal(
                result,
                "authority-restriction-unsatisfied",
                vec![format!("{error:#}")],
            ));
        }
    };
    result["effectivePolicyDigest"] = json!(effective_policy.digest());
    let recorded_level = handoff.portable_state.authority.authority;
    let resumed_level = resume_authority.authority;
    let declared_profile =
        authority_profile_for(recorded_level, &handoff.portable_state.authority)?;
    let effective_profile = authority_profile_for(resumed_level, &resume_authority)?;
    result["declaredAuthorityProfile"] = serde_json::to_value(&declared_profile)?;
    result["effectiveAuthorityProfile"] = serde_json::to_value(&effective_profile)?;

    // ---- 6. SPEC 007 over B's ACTUAL declaration, the durable pending
    // requirements, and the DERIVED declared/effective authority pair. ----
    let declaration = protocol_declaration();
    result["protocolHarnessId"] = json!(declaration.harness_id.clone());
    result["protocolRevision"] = json!(declaration.identity.revision.clone());
    if declaration.harness_id != PROTOCOL_HARNESS_ID
        || declaration.identity.revision != PROTOCOL_REVISION
    {
        return Ok(refusal(
            result,
            "incompatible-harness",
            vec!["protocol declaration identity is not the expected adapter".to_string()],
        ));
    }
    let requirements: WorkRequirements = serde_json::from_value(json!({
        "id": "continuation-slice-b-resume",
        "schemaVersion": SUPPORTED_CAPABILITY_SCHEMA_VERSION,
        "version": "1.0.0",
        "requiredSpecVersion": SUPPORTED_CAPABILITY_SCHEMA_VERSION,
        "degradationPermitted": false,
        "forbidSubstitution": true,
        // Pending work requirements come from the durable handoff, not a
        // test-local literal: the negotiation is over what B must actually do.
        "requiredCapabilities": handoff.portable_state.compatibility.required_capabilities.clone(),
    }))?;
    let decision = match resolve(&NegotiationInputs {
        id: "continuation-slice-b-resume".to_string(),
        requirements: &requirements,
        capabilities: &declaration.capabilities,
        authority_declared: &declared_profile,
        authority_effective: &effective_profile,
        evaluated_at: FIXED_TIME.to_string(),
        substitutions: Vec::new(),
    }) {
        Ok(decision) => decision,
        Err(error) => {
            return Ok(refusal(
                result,
                "incompatible-harness",
                vec![format!("SPEC 007 negotiation failed closed: {error}")],
            ));
        }
    };
    if decision.authority.declared != declared_profile
        || decision.authority.effective != effective_profile
    {
        return Ok(refusal(
            result,
            "authority-profile-diverged",
            vec!["SPEC 007 did not bind the derived declared/effective authority pair".to_string()],
        ));
    }
    for required in &requirements.required_capabilities {
        if !decision.capabilities_covered.contains(required) {
            return Ok(refusal(
                result,
                "incompatible-harness",
                vec![format!("required effect class {required:?} is not covered")],
            ));
        }
    }
    result["compatibility"] = json!({
        "id": decision.id,
        "status": format!("{:?}", decision.status),
        "requirementsDigest": decision.requirements_digest,
        "capabilitySetDigest": decision.capability_set_digest,
    });
    // The negotiated effect classes are a SPEC 007 result; the invocation
    // permit is the separate capability the runner authorizes. Never conflate
    // "the adapter can perform process-exec" with "this call is permitted".
    result["negotiatedEffectClasses"] = json!(declaration.capabilities.effect_classes.clone());
    result["coveredCapabilities"] = json!(decision.capabilities_covered.clone());
    result["invocationPermit"] = json!(PROTOCOL_BRIDGE_CAPABILITY);
    if decision.status != CompatDecisionStatus::Compatible {
        let codes: Vec<String> = decision
            .diagnostics
            .iter()
            .map(|d| format!("{} {}", d.code, d.message))
            .collect();
        return Ok(refusal(result, "incompatible-harness", codes));
    }

    // ---- 7. The ACTUAL permit is derived from the effective authority. A
    // downgrade that cannot apply must not receive a process-exec permit. ----
    let granted = permitted_capabilities(resumed_level);
    let mut authorized_permit = None;
    let permit_authorization: anyhow::Result<()> = if granted.is_empty() {
        Err(anyhow::anyhow!(
            "effective authority {:?} grants no process-exec capability",
            resumed_level
        ))
    } else {
        let permit = common::permit_for(&[PROTOCOL_NODE_ID], granted);
        match permit.ensure_request(&protocol_manifest, PROTOCOL_BRIDGE_CAPABILITY) {
            Ok(()) => {
                authorized_permit = Some(permit);
                Ok(())
            }
            Err(diagnostics) => Err(anyhow::anyhow!(
                "{}",
                diagnostics
                    .iter()
                    .map(|d| format!("{} {}", d.code, d.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
        }
    };
    result["permittedCapabilities"] = json!(granted);
    result["invocationPermitAuthorized"] = json!(permit_authorization.is_ok());
    if let Err(error) = permit_authorization {
        return Ok(refusal(
            result,
            "authority-insufficient-for-effect",
            vec![format!("{error:#}")],
        ));
    }
    let derived_permit = authorized_permit
        .ok_or_else(|| anyhow::anyhow!("authorized permit missing after a successful check"))?;

    // ---- 8. Remap authorization: symlink-safe resolve, then create and
    // revalidate BEFORE the claim so a remap refusal consumes no claim. ----
    let resolved_remap = match resolve_within_allowed(
        &inputs.remap_root,
        &handoff.workspace_remap.allowed_root_prefix,
    ) {
        Ok(path) => path,
        Err(error) => {
            return Ok(refusal(
                result,
                "workspace-remap-unapproved",
                vec![format!("{error:#}")],
            ));
        }
    };
    // Deterministic swap hook for the adversarial check/use test: the
    // resolved path is replaced by a link to an unapproved location before
    // it is created. Creation must refuse it.
    if std::env::var(ENV_SWAP_REMAP).as_deref() == Ok("1") {
        let target = PathBuf::from(std::env::var(ENV_SWAP_TARGET)?);
        let _ = std::fs::remove_dir_all(&resolved_remap);
        if let Err(error) = make_dir_link(&target, &resolved_remap) {
            return Ok(refusal(
                result,
                "workspace-remap-unapproved",
                vec![format!("swap hook could not create the link: {error:#}")],
            ));
        }
    }
    let remap_creation = if std::env::var(ENV_RACE_INJECT).as_deref() == Ok("1") {
        // Deterministic substitution at the real boundary: the hook runs after
        // the parent is pinned/opened and before the missing component is
        // created.
        let target = PathBuf::from(std::env::var(ENV_RACE_TARGET)?);
        let parent = resolved_remap
            .parent()
            .ok_or_else(|| anyhow::anyhow!("remap root has no parent"))?
            .to_path_buf();
        let moved = parent.with_extension("slice-b-race-moved");
        let substituted = std::cell::Cell::new(false);
        let attempt_parent = parent.clone();
        let attempt_target = target.clone();
        let creation = create_and_validate_remap_root_pinned_with_hook(
            &resolved_remap,
            &handoff.workspace_remap.allowed_root_prefix,
            || {
                if std::fs::rename(&attempt_parent, &moved).is_ok()
                    && make_dir_link(&attempt_target, &attempt_parent).is_ok()
                {
                    substituted.set(true);
                }
            },
        );
        result["raceSubstituted"] = json!(substituted.get());
        result["raceMovedPath"] = json!(moved.to_string_lossy());
        result["raceLinkPath"] = json!(parent.to_string_lossy());
        creation
    } else {
        create_and_validate_remap_root_pinned_with_hook(
            &resolved_remap,
            &handoff.workspace_remap.allowed_root_prefix,
            || {},
        )
    };
    let (remap_root, pinned_remap) = match remap_creation {
        Ok(pair) => pair,
        Err(error) => {
            return Ok(refusal(
                result,
                "workspace-remap-unapproved",
                vec![format!("{error:#}")],
            ));
        }
    };

    // Deterministic acquisition-boundary substitution hook: swap the remap
    // root after the helper completed and before WorkspaceAdapter::acquire.
    // The pin must either deny the swap (Windows share-deny) or the identity
    // check must refuse before the adapter is called (Unix).
    if std::env::var(ENV_SWAP_ACQUIRE).as_deref() == Ok("1") {
        let target = PathBuf::from(std::env::var(ENV_SWAP_ACQUIRE_TARGET)?);
        let moved = remap_root.with_extension("slice-b-acquire-moved");
        let substituted = std::fs::rename(&remap_root, &moved).is_ok()
            && make_dir_link(&target, &remap_root).is_ok();
        result["acquireSubstituted"] = json!(substituted);
        result["acquireMovedPath"] = json!(moved.to_string_lossy());
        result["acquireLinkPath"] = json!(remap_root.to_string_lossy());
    }
    // The trusted boundary is preserved THROUGH acquisition: verify the
    // pathname still resolves to the pinned identity immediately before the
    // adapter runs (and again after it returns).
    if let Err(error) = pinned_remap.verify_unchanged() {
        return Ok(refusal(
            result,
            "workspace-remap-unapproved",
            vec![format!(
                "remap boundary changed before acquisition: {error:#}"
            )],
        ));
    }

    // ---- 9. Durable claim BEFORE any adapter effect. ----
    let key = claim_key(&handoff.checkpoint_digest, STEP2)?;
    match try_claim(&inputs.source, &key, &run_id)? {
        ClaimOutcome::AlreadyComplete => {
            let terminal = claim_entry(&inputs.source, &key)?.and_then(|entry| entry.proposal_id);
            let verified = match &terminal {
                Some(terminal) => {
                    verify_terminal_evidence(&inputs.checkpoint_dir, &handoff, terminal)
                }
                None => Err(anyhow::anyhow!(
                    "completed claim carries no terminal outcome"
                )),
            };
            match verified {
                Ok((bundle, after)) => {
                    result["outcome"] = json!("already-complete");
                    result["stepClaim"] = json!("already-complete");
                    result["effectClass"] = json!("durable-completed");
                    result["effectOutcomeUncertain"] = json!(false);
                    result["adapterExecutions"] = json!(0);
                    result["childExecutions"] = json!(0);
                    result["workspaceCreated"] = json!(false);
                    result["afterStateImported"] = json!(true);
                    result["afterStateStep2"] = json!("completed");
                    result["afterStateAuthority"] = json!(after.authority.authority.to_string());
                    result["afterStateDigest"] = json!(bundle.after_state_digest);
                    result["evidenceBundleDigest"] = json!(bundle.bundle_digest);
                    result["terminalEvidence"] = json!(terminal);
                    return Ok((0, result));
                }
                Err(error) => {
                    result["outcome"] = json!("terminal-evidence-uncertain");
                    result["stepClaim"] = json!("already-complete");
                    result["effectClass"] = json!("effect-outcome-uncertain");
                    result["effectOutcomeUncertain"] = json!(true);
                    result["adapterExecutions"] = json!(0);
                    result["childExecutions"] = json!(0);
                    result["terminalEvidence"] = json!(terminal);
                    result["diagnostics"] = json!([format!("{error:#}")]);
                    return Ok((3, result));
                }
            }
        }
        ClaimOutcome::InProgress => {
            result["outcome"] = json!("in-progress");
            result["stepClaim"] = json!("in-progress");
            result["effectClass"] = json!("effect-outcome-uncertain");
            result["effectOutcomeUncertain"] = json!(true);
            return Ok((3, result));
        }
        ClaimOutcome::OutcomeUncertain => {
            result["outcome"] = json!("outcome-uncertain");
            result["stepClaim"] = json!("outcome-uncertain");
            result["effectClass"] = json!("effect-outcome-uncertain");
            result["effectOutcomeUncertain"] = json!(true);
            return Ok((3, result));
        }
        ClaimOutcome::FailedPreviously(detail) => {
            match verify_failure_evidence(&inputs.checkpoint_dir, &handoff, &detail) {
                Ok(evidence) => {
                    let uncertain = evidence.effect_class != "refusal-before-execution";
                    result["outcome"] = json!("failed-previously");
                    result["stepClaim"] = json!("failed-previously");
                    result["effectClass"] = json!(if uncertain {
                        "effect-outcome-uncertain"
                    } else {
                        "refusal-before-execution"
                    });
                    result["effectOutcomeUncertain"] = json!(uncertain);
                    result["adapterExecutions"] = json!(0);
                    result["childExecutions"] = json!(0);
                    result["priorFailure"] = serde_json::to_value(&evidence)?;
                    return Ok((3, result));
                }
                Err(error) => {
                    result["outcome"] = json!("outcome-uncertain");
                    result["stepClaim"] = json!("failed-previously");
                    result["effectClass"] = json!("effect-outcome-uncertain");
                    result["effectOutcomeUncertain"] = json!(true);
                    result["diagnostics"] = json!([format!(
                        "prior failure evidence is not verifiable: {error:#}"
                    )]);
                    return Ok((3, result));
                }
            }
        }
        ClaimOutcome::Claimed => {
            result["stepClaim"] = json!("claimed");
            if std::env::var(ENV_CRASH_AFTER_CLAIM).as_deref() == Ok("1") {
                // Claim is durable (Reserved), the executing mark is not.
                std::process::exit(42);
            }
        }
    }

    // ---- Every ordinary exit after the durable claim goes through ONE
    // finalizer, including the executing mark itself. ----
    let mut tracked = PostClaimTracking::default();
    let claimed: anyhow::Result<i32> = async {
    mark_executing(&inputs.source, &key, &run_id)?;
    if std::env::var(ENV_CRASH_AFTER_MARK).as_deref() == Ok("1") {
        // Executing mark is durable, the adapter has not run. An abrupt exit
        // stays uncertain and is never auto-retried.
        std::process::exit(44);
    }
    // ---- 10. Recreate the authorized workspace environment at the
    // symlink-safe, revalidated remap root. ----
    let manifest_b = WorkspaceManifestV1 {
        schema_version: WORKSPACE_SCHEMA_VERSION.to_string(),
        workspace_id: handoff.workspace_remap.workspace_id.clone(),
        adapter: AdapterKind::GitWorktree,
        adapter_revision: ADAPTER_REVISION.to_string(),
        repo_identity: handoff.workspace_manifest.repo_identity.clone(),
        base_revision: handoff.workspace_remap.allowed_head_revision.clone(),
        branch: None,
        mode: WorkspaceMode::Writable,
        writable_scopes: handoff.workspace_manifest.writable_scopes.clone(),
        resource_lock_id: handoff.workspace_manifest.resource_lock_id.clone(),
        created_at: FIXED_TIME.to_string(),
        content_digest: None,
    }
    .sealed();
    let adapter = GitWorktreeWorkspace {
        parent_dir: remap_root.clone(),
        source_repo: inputs.source.clone(),
    };
    tracked.adapter_calls += 1;
    let acquired = match WorkspaceAdapter::acquire(&adapter, &manifest_b) {
        Ok(acquired) => acquired,
        Err(error) => {
            result["outcome"] = json!("workspace-acquisition-failed");
            result["workspaceCreated"] = json!(false);
            // A failed/ambiguous acquisition may have created a partial
            // worktree, the workspace parent or the owner lock: never
            // refusal-before-execution without cleanup and independent proof.
            return Err(anyhow::anyhow!("workspace acquisition failed: {error:#}"));
        }
    };
    tracked.workspace_created = true;
    if let Err(error) = pinned_remap.verify_unchanged() {
        result["outcome"] = json!("workspace-remap-escape");
        return Err(anyhow::anyhow!(
            "remap boundary changed during acquisition: {error:#}"
        ));
    }
    anyhow::ensure!(
        acquired.revision == handoff.workspace_remap.allowed_head_revision,
        "resumed workspace revision {} != pinned {}",
        acquired.revision,
        handoff.workspace_remap.allowed_head_revision
    );
    acquired.ensure_writable()?;
    WorkspaceAdapter::validate(&adapter, &acquired)?;
    let worktree_root = acquired.root.clone();
    let allowed_root_canonical =
        std::fs::canonicalize(&handoff.workspace_remap.allowed_root_prefix)?;
    match std::fs::canonicalize(&worktree_root) {
        Ok(canonical) if continuation::path_within(&canonical, &allowed_root_canonical) => {}
        _ => {
            let _ = git(
                &inputs.source,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &worktree_root.to_string_lossy(),
                ],
            );
            result["outcome"] = json!("workspace-remap-escape");
            return Err(anyhow::anyhow!(
                "acquired workspace escaped the approved root and was removed"
            ));
        }
    }
    result["workspaceCreated"] = json!(true);
    result["workspaceRoot"] = json!(worktree_root.to_string_lossy());
    result["workspaceRevision"] = json!(acquired.revision.clone());
    result["workspaceManifestDigest"] = json!(manifest_b.compute_digest());
    // The replacement workspace's own portable reference, attested against
    // the manifest that was actually acquired.
    let mut workspace_ref_b = manifest_b.to_reference();
    workspace_ref_b.head_revision = Some(acquired.revision.clone());
    workspace_ref_b.verify_manifest_attestation(&manifest_b)?;
    // Pre-effect enforcement against the ACTUAL starting workspace: a
    // workspace that already violates the effective policy is refused before
    // the child starts. The post-effect audit below stays defense in depth.
    if let Err(error) = verify_workspace_within_authority(
        &worktree_root,
        &handoff.workspace_remap.allowed_head_revision,
        &resume_authority,
    ) {
        result["outcome"] = json!("authority-pre-effect-violation");
        return Err(anyhow::anyhow!(
            "workspace violates the effective authority before execution: {error:#}"
        ));
    }

    // ---- 10. The durable artifact must be intact in the fresh workspace. ----
    let workspace_file = std::fs::read(worktree_root.join(INSPECTED_FILE))?;
    if sha256_hex(&workspace_file) != artifact_digest {
        result["outcome"] = json!("artifact-mismatch");
        return Err(anyhow::anyhow!(
            "fresh workspace does not carry the recorded artifact bytes"
        ));
    }

    // ---- 12. Execute the pending step through the REAL protocol adapter
    // using the authority-derived permit and narrowed local policy. ----
    let protocol_harness = ProtocolBridgeHarness::new();
    let local_restrictions = restrictions_for(resumed_level, &effective_policy);
    let mut registry = CapabilityRegistry::new();
    registry.declare(
        PROTOCOL_BRIDGE_CAPABILITY,
        protocol_bridge_capability(config(), worktree_root.clone()),
    );
    let mut runner = NodeRunner::new(registry, derived_permit);
    let protocol_exe = std::env::var(ENV_PROTOCOL_EXE).unwrap_or_else(|_| worker_exe());
    let pending_step = HarnessStep {
        step_id: STEP2.to_string(),
        capability: PROTOCOL_BRIDGE_CAPABILITY.to_string(),
        args: json!({
            "exe": protocol_exe,
            "argv": [],
            "input": {
                "mode": inputs.worker_mode.clone(),
                "payload": artifact_digest.clone(),
            }
        }),
    };
    // The marker channel is rooted in the governed workspace: the worker
    // records one nonce-bound invocation only if the control file is present
    // there. Missing/unreadable/corrupt evidence after an attempt is
    // instrumentation uncertainty, NEVER zero starts.
    enable_marker(&worktree_root);
    let marker_nonce = control_nonce(&worktree_root);
    let marker_path = workspace_marker(&worktree_root);
    result["markerPath"] = json!(marker_path.to_string_lossy());
    let marker_before = match read_marker_evidence(&marker_path) {
        MarkerEvidence::Absent => 0,
        MarkerEvidence::Records(records) => records.len(),
        // A corrupt pre-existing marker is not "zero": the worker will refuse
        // to create its record and the post-run evidence stays uncertain.
        MarkerEvidence::Uncertain(_) => 0,
    };
    let (run_result, adapter_executions) = {
        let mut dispatch = HarnessDispatch::new(
            &protocol_harness,
            &protocol_manifest,
            &local_restrictions,
            vec![],
            &mut runner,
        );
        let outcome = protocol_harness.run(pending_step, &mut dispatch).await;
        (outcome, dispatch.calls())
    };
    let error_text = run_result.as_ref().err().map(|error| format!("{error:#}"));
    let pre_spawn_refusal = error_text
        .as_deref()
        .is_some_and(is_typed_pre_spawn_refusal);
    let attempt = classify_child_attempt(&worktree_root, marker_before, pre_spawn_refusal);
    tracked.child_attempt = Some(attempt.clone());
    tracked.adapter_executions = adapter_executions;
    tracked.journal_entries = runner.journal().len();
    result["adapterExecutions"] = json!(adapter_executions);
    result["childStartEvidence"] = json!(format!("{attempt:?}"));
    result["childExecutions"] = match &attempt {
        ChildAttempt::KnownNoStart => json!(0),
        ChildAttempt::KnownStarts(starts) => json!(starts),
        ChildAttempt::Uncertain(_) => json!(null),
    };
    let outcome = match run_result {
        Ok(outcome) => {
            anyhow::ensure!(
                matches!(&attempt, ChildAttempt::KnownStarts(n) if *n == 1),
                "a successful adapter run must be backed by exactly one measured child start, got {attempt:?}"
            );
            let records = match read_marker_evidence(&marker_path) {
                MarkerEvidence::Records(records) => records,
                other => anyhow::bail!("successful run without marker records: {other:?}"),
            };
            anyhow::ensure!(
                records
                    .last()
                    .is_some_and(|record| record.nonce == marker_nonce),
                "marker record is not bound to this invocation's control nonce"
            );
            anyhow::ensure!(
                records
                    .last()
                    .is_some_and(|record| record.pid != std::process::id()),
                "marker pid is the orchestrating worker, not the executed child"
            );
            outcome
        }
        Err(error) => {
            result["outcome"] = json!("adapter-failed");
            return Err(error);
        }
    };

    // The successful adapter run above is backed by exactly one measured
    // nonce-bound child record; every later failure is therefore post-start.
    let measured_child_starts = 1usize;

    // ---- 12. Verify the ACTUAL outcome, output, journal and correlation. ----
    outcome.verify()?;
    anyhow::ensure!(outcome.harness_id == PROTOCOL_HARNESS_ID);
    anyhow::ensure!(outcome.events.len() == 2);
    anyhow::ensure!(outcome.events[0].correlation_id == STEP2);
    anyhow::ensure!(outcome.events[0].kind == "started");
    anyhow::ensure!(outcome.events[1].correlation_id == STEP2);
    anyhow::ensure!(outcome.events[1].kind == "completed");
    let journal_entry = runner
        .journal()
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("protocol step produced no governed journal entry"))?;
    anyhow::ensure!(
        outcome.evidence_entry_digest == journal_entry.entry_digest,
        "protocol outcome evidence digest is not bound to the actual journal entry"
    );
    anyhow::ensure!(journal_entry.identity_key == STEP2);
    verify_journal_entry_digest(&journal_entry)?;
    let parsed: Value = serde_json::from_str(&outcome.output)?;
    anyhow::ensure!(parsed["success"] == json!(true));
    anyhow::ensure!(parsed["status"] == json!("ok"));
    anyhow::ensure!(parsed["output"]["echoed"]["mode"] == json!(inputs.worker_mode));
    anyhow::ensure!(
        parsed["output"]["echoed"]["payload"] == json!(artifact_digest),
        "the pending step did not consume the durable artifact digest"
    );

    // Post-effect enforcement of the accepted authority against the ACTUAL
    // workspace (the child has already run, so a violation is uncertain).
    if let Err(error) = verify_workspace_within_authority(
        &worktree_root,
        &handoff.workspace_remap.allowed_head_revision,
        &resume_authority,
    ) {
        tracked.journal_entries = runner.journal().len();
        result["outcome"] = json!("authority-post-effect-violation");
        return Err(anyhow::anyhow!(
            "post-effect authority violation after a measured child start ({measured_child_starts}): {error:#}"
        ));
    }

    if std::env::var(ENV_CRASH_AFTER_ADAPTER).as_deref() == Ok("1") {
        // Effect happened, durable commit did not: the honest state is an
        // uncertain outcome, never a completed one.
        std::process::exit(43);
    }

    // ---- 13. Export the protocol checkpoint and resume on the exact digest. ----
    let protocol_checkpoint = protocol_harness.checkpoint(&outcome, &digest).await?;
    protocol_checkpoint.verify()?;
    anyhow::ensure!(protocol_checkpoint.harness_id == PROTOCOL_HARNESS_ID);
    anyhow::ensure!(protocol_checkpoint.harness_revision == PROTOCOL_REVISION);
    anyhow::ensure!(protocol_checkpoint.portable_state_digest == digest);
    let continuation = protocol_harness
        .resume(&protocol_checkpoint, &digest)
        .await?;
    anyhow::ensure!(continuation.harness_id == PROTOCOL_HARNESS_ID);
    anyhow::ensure!(continuation.harness_revision == PROTOCOL_REVISION);
    anyhow::ensure!(continuation.portable_state_digest == digest);
    result["protocolCheckpointDigest"] = json!(protocol_checkpoint.content_digest.clone());
    result["continuationDigest"] = json!(continuation.portable_state_digest.clone());

    // ---- 14. Persist B's actual evidence and after-state, then bind the
    // durable terminal claim to the evidence-bundle digest. Crash-safe order:
    // evidence, after-state, bundle, claim. A crash in between leaves an
    // in-progress (uncertain) claim, never a false success.
    let mut artifacts = Vec::new();
    for (kind, relative, value) in [
        (
            "harness-outcome",
            OUTCOME_EVIDENCE_FILE,
            serde_json::to_value(&outcome)?,
        ),
        (
            "journal-entry",
            JOURNAL_EVIDENCE_FILE,
            serde_json::to_value(&journal_entry)?,
        ),
        (
            "protocol-checkpoint",
            PROTOCOL_CHECKPOINT_EVIDENCE_FILE,
            serde_json::to_value(&protocol_checkpoint)?,
        ),
        (
            "continuation",
            CONTINUATION_EVIDENCE_FILE,
            serde_json::to_value(&continuation)?,
        ),
        (
            "workspace-manifest",
            WORKSPACE_MANIFEST_EVIDENCE_FILE,
            serde_json::to_value(&manifest_b)?,
        ),
        (
            "workspace-ref",
            WORKSPACE_REF_EVIDENCE_FILE,
            serde_json::to_value(&workspace_ref_b)?,
        ),
    ] {
        let digest = write_evidence_document(&inputs.checkpoint_dir, relative, &value)?;
        artifacts.push(EvidenceArtifact {
            kind: kind.to_string(),
            path: relative.to_string(),
            digest,
        });
    }
    let outcome_digest = artifacts
        .iter()
        .find(|artifact| artifact.kind == "harness-outcome")
        .map(|artifact| artifact.digest.clone())
        .ok_or_else(|| anyhow::anyhow!("persisted outcome evidence is missing"))?;
    result["workspaceRefDigest"] = json!(
        artifacts
            .iter()
            .find(|artifact| artifact.kind == "workspace-ref")
            .map(|artifact| artifact.digest.clone())
    );
    let after = build_after_state(
        &handoff.portable_state,
        &outcome_digest,
        &artifacts,
        &started_at,
        &resume_authority,
    )?;
    anyhow::ensure!(
        after.authority == resume_authority,
        "after-state authority is not the accepted resumed authority"
    );
    check_authority_narrowing(&handoff.portable_state.authority, &after.authority)
        .map_err(|error| anyhow::anyhow!("after-state authority widens the handoff: {error:#}"))?;
    let after_digest = portable_state::state_digest(&after)?;
    anyhow::ensure!(
        after_digest != handoff.portable_state_digest,
        "after-state must differ from the pending handoff state"
    );
    portable_state::export_portable_state(&after, &inputs.checkpoint_dir.join(AFTER_STATE_FILE))?;
    // Re-import the persisted bytes: only the durable document is trusted.
    let persisted_after = portable_state::from_json(&std::fs::read_to_string(
        inputs.checkpoint_dir.join(AFTER_STATE_FILE),
    )?)?;
    anyhow::ensure!(
        portable_state::state_digest(&persisted_after)? == after_digest,
        "persisted after-state does not import to the computed digest"
    );
    let mut bundle = SliceBEvidenceBundle {
        schema_version: EVIDENCE_SCHEMA_VERSION.to_string(),
        handoff_digest: handoff.checkpoint_digest.clone(),
        after_state_path: AFTER_STATE_FILE.to_string(),
        after_state_digest: after_digest.clone(),
        artifacts: artifacts.clone(),
        bundle_digest: String::new(),
    };
    bundle.bundle_digest = bundle.compute_digest()?;
    bundle.verify()?;
    atomic_write_json(&inputs.checkpoint_dir.join(EVIDENCE_BUNDLE_FILE), &bundle)?;
    if std::env::var(ENV_CRASH_AFTER_EVIDENCE).as_deref() == Ok("1") {
        // Evidence exists but the terminal claim does not: re-entry must see
        // an uncertain in-progress state and refuse to re-execute.
        std::process::exit(45);
    }
    // Re-read the EXACT persisted bytes and run the full semantic terminal
    // verifier against them and the expected terminal bundle digest BEFORE
    // recording completion. A missing/duplicate STEP2 or any semantic failure
    // therefore leaves no completed terminal claim.
    let expected_terminal = format!("outcome:completed:{}", bundle.bundle_digest);
    verify_terminal_evidence(&inputs.checkpoint_dir, &handoff, &expected_terminal)
        .map_err(|error| anyhow::anyhow!("pre-completion terminal verification failed: {error:#}"))?;
    record_completed(&inputs.source, &key, &run_id, &bundle.bundle_digest)?;
    let terminal = claim_entry(&inputs.source, &key)?.and_then(|entry| entry.proposal_id);
    result["terminalEvidence"] = json!(terminal);
    result["afterStateDigest"] = json!(after_digest);
    result["afterStateStep2"] = json!("completed");
    result["afterStateAuthority"] = json!(after.authority.authority.to_string());
    result["evidenceBundleDigest"] = json!(bundle.bundle_digest);
    result["outcome"] = json!("completed");
    result["effectClass"] = json!("durable-completed");
    result["effectOutcomeUncertain"] = json!(false);
    Ok(0)
    }
    .await;
    match claimed {
        Ok(code) => Ok((code, result)),
        Err(error) => Ok(finalize_claimed_failure(
            &inputs, &handoff, &key, &run_id, result, &tracked, error,
        )),
    }
}

// ---------------------------------------------------------------------------
// Parent harness: real child processes, only durable inputs passed
// ---------------------------------------------------------------------------

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("continuation sandbox tempdir"),
        }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn source(&self) -> PathBuf {
        self.root().join("source")
    }
    fn workspaces_b(&self) -> PathBuf {
        self.root().join("workspaces_b")
    }
    fn checkpoint_dir(&self) -> PathBuf {
        self.root().join("checkpoint")
    }
    fn checkpoint_path(&self) -> PathBuf {
        self.checkpoint_dir().join(CHECKPOINT_FILE)
    }
    fn result_a(&self) -> PathBuf {
        self.root().join("worker_a_result.json")
    }
    fn result_b(&self) -> PathBuf {
        self.root().join("worker_b_result.json")
    }
    fn result_b_second(&self) -> PathBuf {
        self.root().join("worker_b_result_second.json")
    }
}

/// Deterministic workspace B location (the adapter derives it from the
/// workspace id), and the marker file inside it.
fn remap_workspace_root(sandbox: &Sandbox) -> PathBuf {
    sandbox.workspaces_b().join(WORK_ID).join("worktree")
}

fn remap_marker(sandbox: &Sandbox) -> PathBuf {
    workspace_marker(&remap_workspace_root(sandbox))
}

fn current_test_exe() -> PathBuf {
    std::env::current_exe().expect("current test executable")
}

const DEFAULT_CHILD_TIMEOUT: Duration = Duration::from_secs(120);
const CHILD_POLL: Duration = Duration::from_millis(10);

/// Run a child with NO unbounded output capture and a bounded lifetime.
///
/// The child's durable result file is authoritative, so stdout/stderr are
/// discarded instead of buffered into memory. The wait is bounded; on timeout
/// the child is killed and reaped before the test fails.
fn run_child(test_name: &str, envs: &[(&str, String)]) -> ExitStatus {
    run_child_with_timeout(test_name, envs, DEFAULT_CHILD_TIMEOUT)
}

fn run_child_with_timeout(
    test_name: &str,
    envs: &[(&str, String)],
    timeout: Duration,
) -> ExitStatus {
    let mut command = Command::new(current_test_exe());
    command
        .arg("--exact")
        .arg(test_name)
        .arg("--test-threads=1")
        .arg("--nocapture");
    // A fresh OS process: every inherited continuation variable (Slice B and
    // the older Slice A namespace) is stripped, then the pinned experiment
    // variables are set explicitly. Nothing continuation-scoped leaks in.
    for (key, value) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if !name.starts_with("PROMETHEOS_SLICE_B_") && !name.starts_with("PROMETHEOS_CONTINUATION_")
        {
            command.env(key, value);
        }
    }
    for (key, value) in envs {
        command.env(*key, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("spawn continuation child");
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("wait continuation child") {
            Some(status) => return status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let status = child.wait().expect("reap timed-out continuation child");
                panic!(
                    "continuation child {test_name} exceeded {timeout:?}; killed and reaped ({status})"
                );
            }
            None => std::thread::sleep(CHILD_POLL),
        }
    }
}

fn run_worker_a(sandbox: &Sandbox) -> Value {
    let output = run_child(
        "slice_b_worker_a_child",
        &[
            (ENV_ROLE, ROLE_A.to_string()),
            (ENV_SANDBOX, sandbox.root().to_string_lossy().into_owned()),
            (
                ENV_CHECKPOINT,
                sandbox.checkpoint_path().to_string_lossy().into_owned(),
            ),
            (
                ENV_CHECKPOINT_DIR,
                sandbox.checkpoint_dir().to_string_lossy().into_owned(),
            ),
            (
                ENV_RESULT,
                sandbox.result_a().to_string_lossy().into_owned(),
            ),
        ],
    );
    assert_eq!(
        output.code(),
        Some(0),
        "worker A failed; result: {}",
        read_json(&sandbox.result_a())
    );
    read_json(&sandbox.result_a())
}

fn run_worker_b(sandbox: &Sandbox, extra_env: &[(&str, String)]) -> (i32, Value) {
    run_worker_b_to(sandbox, extra_env, &sandbox.result_b())
}

fn run_worker_b_to(
    sandbox: &Sandbox,
    extra_env: &[(&str, String)],
    result_path: &Path,
) -> (i32, Value) {
    // Fresh result file: a crashed invocation must never be read through a
    // stale document from an earlier invocation.
    let _ = std::fs::remove_file(result_path);
    let mut envs: Vec<(&str, String)> = vec![
        (ENV_ROLE, ROLE_B.to_string()),
        (ENV_SANDBOX, sandbox.root().to_string_lossy().into_owned()),
        (
            ENV_CHECKPOINT,
            sandbox.checkpoint_path().to_string_lossy().into_owned(),
        ),
        (
            ENV_CHECKPOINT_DIR,
            sandbox.checkpoint_dir().to_string_lossy().into_owned(),
        ),
        (ENV_SOURCE, sandbox.source().to_string_lossy().into_owned()),
        (
            ENV_REMAP_ROOT,
            sandbox.workspaces_b().to_string_lossy().into_owned(),
        ),
        (ENV_RESULT, result_path.to_string_lossy().into_owned()),
    ];
    envs.extend(extra_env.iter().cloned());
    let status = run_child("slice_b_worker_b_child", &envs);
    let code = status.code().unwrap_or(-1);
    let value = read_json(result_path);
    (code, value)
}

fn parse_handoff(path: &Path) -> SliceBHandoff {
    let bytes = std::fs::read(path).expect("handoff readable");
    serde_json::from_slice(&bytes).expect("handoff parses")
}

fn reseal_handoff(handoff: &mut SliceBHandoff) {
    handoff.checkpoint_digest = handoff.compute_digest().expect("handoff digest recomputes");
}

/// Replace the embedded portable state and re-seal every dependent binding
/// (state digest, A's checkpoint binding and the handoff's own digest).
fn reseal_handoff_with_state(handoff: &mut SliceBHandoff, state: &PortableWorkState) {
    handoff.portable_state = state.clone();
    handoff.portable_state_digest =
        portable_state::state_digest(state).expect("portable state digest");
    handoff.harness_a.portable_state_digest = handoff.portable_state_digest.clone();
    handoff.harness_a.content_digest = Some(handoff.harness_a.compute_digest());
    reseal_handoff(handoff);
}

/// Worker A completes and seals the handoff; its workspace is already gone.
fn completed_handoff() -> (Sandbox, Value) {
    let sandbox = Sandbox::new();
    let a = run_worker_a(&sandbox);
    assert_eq!(a["outcome"], "completed", "worker A: {a}");
    (sandbox, a)
}

/// Worker A and one successful Worker B run.
fn completed_continuation() -> (Sandbox, Value, Value) {
    let (sandbox, a) = completed_handoff();
    let (code, b) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 0, "worker B: {b}");
    assert_eq!(b["outcome"], "completed", "worker B: {b}");
    (sandbox, a, b)
}

fn claim_key_for(handoff: &SliceBHandoff) -> String {
    claim_key(&handoff.checkpoint_digest, STEP2).expect("full SHA-256 checkpoint digest")
}

// ---------------------------------------------------------------------------
// Primary cross-process proof
// ---------------------------------------------------------------------------

#[test]
fn cross_process_continuation_native_to_protocol() {
    let sandbox = Sandbox::new();
    let a = run_worker_a(&sandbox);
    assert_eq!(a["outcome"], "completed", "worker A: {a}");
    assert_eq!(a["adapterExecutions"], 1);
    assert_eq!(a["governedJournalEntries"], 1);
    let a_pid = a["pid"].as_u64().expect("worker A pid");
    let a_root = PathBuf::from(a["worktreeRoot"].as_str().expect("A root"));
    assert!(
        !a_root.exists(),
        "worker A's workspace must be torn down before B runs"
    );
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    handoff.verify().expect("handoff verifies from disk");
    assert!(
        handoff.portable_state.repository.local_path.is_none(),
        "the portable handoff must not point at A's deleted worktree"
    );
    let handoff_text = std::fs::read_to_string(sandbox.checkpoint_path()).expect("handoff text");
    assert!(
        !handoff_text.contains(a_root.to_string_lossy().as_ref()),
        "the handoff must not contain A's removed physical workspace path"
    );
    let handoff_bytes = std::fs::read(sandbox.checkpoint_path()).expect("handoff bytes");

    let (code, b) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 0, "worker B: {b}");
    assert_eq!(b["outcome"], "completed", "worker B: {b}");
    assert_eq!(b["stepClaim"], "claimed");
    assert_eq!(b["adapterExecutions"], 1);
    assert_eq!(b["childExecutions"], 1);
    assert_eq!(b["effectClass"], "durable-completed");
    assert_eq!(b["effectOutcomeUncertain"], false);
    assert_eq!(b["workspaceCreated"], true);
    assert_eq!(b["resumeAuthority"], "equal");
    assert_eq!(b["nativeHarnessId"], NATIVE_HARNESS_ID);
    assert_eq!(b["nativeRevision"], NATIVE_REVISION);
    assert_eq!(b["protocolHarnessId"], PROTOCOL_HARNESS_ID);
    assert_eq!(b["protocolRevision"], PROTOCOL_REVISION);
    assert_eq!(
        b["effectivePolicyDigest"],
        json!(
            derive_effective_policy(&handoff.portable_state.authority)
                .expect("effective policy derives")
                .digest()
        ),
        "the recorded policy digest is bound to the derived enforcement policy"
    );
    assert_eq!(
        b["portableStateDigest"].as_str(),
        Some(handoff.portable_state_digest.as_str())
    );
    assert_eq!(
        b["compatibility"]["status"].as_str(),
        Some("Compatible"),
        "SPEC 007 must accept the actual protocol declaration"
    );
    assert_eq!(b["invocationPermit"], PROTOCOL_BRIDGE_CAPABILITY);
    assert!(
        b["negotiatedEffectClasses"]
            .as_array()
            .expect("effect classes recorded")
            .iter()
            .any(|c| c.as_str() == Some("process-exec")),
        "the negotiated effect class is recorded separately from the permit"
    );

    let b_pid = b["pid"].as_u64().expect("worker B pid");
    let parent_pid = std::process::id() as u64;
    assert_ne!(
        a_pid, b_pid,
        "workers A and B must be distinct OS processes"
    );
    assert_ne!(a_pid, parent_pid);
    assert_ne!(b_pid, parent_pid);
    assert_eq!(
        b["continuationDigest"].as_str(),
        Some(handoff.portable_state_digest.as_str()),
        "B resumed against the exact canonical state digest"
    );
    assert!(
        b["protocolCheckpointDigest"].is_string(),
        "B exported an actual protocol checkpoint"
    );
    assert!(
        b["terminalEvidence"]
            .as_str()
            .is_some_and(|terminal| terminal.starts_with("outcome:completed:")),
        "durable completion is recorded"
    );
    assert_eq!(b["afterStateStep2"], "completed");
    assert!(b["afterStateDigest"].is_string());
    assert!(b["evidenceBundleDigest"].is_string());

    // The persisted after-state imports in this (fresh) process and shows the
    // pending step completed, with B's provenance and evidence references.
    let after_text = std::fs::read_to_string(sandbox.checkpoint_dir().join(AFTER_STATE_FILE))
        .expect("after-state persisted");
    let after = portable_state::from_json(&after_text).expect("after-state imports");
    let after_digest = portable_state::state_digest(&after).expect("after-state digest");
    assert_ne!(
        after_digest, handoff.portable_state_digest,
        "the after-state is distinct from the pending handoff state"
    );
    assert_eq!(b["afterStateDigest"], json!(after_digest.clone()));
    assert_eq!(after.repository.local_path, None);
    assert_eq!(
        after.authority.authority, handoff.portable_state.authority.authority,
        "equal-authority continuation persists the accepted (equal) level"
    );
    assert_eq!(
        derive_effective_policy(&after.authority).expect("after policy"),
        derive_effective_policy(&handoff.portable_state.authority).expect("handoff policy"),
        "equal-authority continuation persists the accepted (equal) policy"
    );
    assert_eq!(after.authority.authority, AuthorityLevel::Execute);
    for step in [STEP1, STEP2] {
        assert!(
            after
                .steps
                .iter()
                .any(|s| s.step_id == step && s.status == WorkStepStatus::Completed),
            "{step} must be completed in the after-state"
        );
    }
    assert!(
        after
            .execution_history
            .iter()
            .any(|e| e.harness.as_deref() == Some(PROTOCOL_HARNESS_ID)),
        "B execution provenance is recorded"
    );
    assert_eq!(after.validation_results.len(), 1);
    assert!(after.validation_results[0].passed);
    assert!(
        after.artifact_refs.len() >= 6,
        "A's artifacts plus B's persisted evidence refs: {}",
        after.artifact_refs.len()
    );

    let b_root = PathBuf::from(b["workspaceRoot"].as_str().expect("B root"));
    assert!(b_root.is_dir(), "recreated workspace exists");
    assert_ne!(a_root, b_root, "workspace was reconstructed elsewhere");
    let canonical_allowed = std::fs::canonicalize(sandbox.root()).expect("sandbox canonical");
    let canonical_b = std::fs::canonicalize(&b_root).expect("B root canonical");
    assert!(
        continuation::path_within(&canonical_b, &canonical_allowed),
        "recreated workspace is contained in the approved root"
    );
    assert_eq!(
        b["workspaceRevision"],
        json!(handoff.workspace_remap.allowed_head_revision.clone())
    );
    assert_eq!(
        permission_probe(&b_root.join(INSPECTED_FILE)),
        handoff.portable_state.artifact_refs[0].digest,
        "the resumed workspace carries the exact pinned artifact"
    );

    // Nothing about the durable handoff changed.
    assert_eq!(
        std::fs::read(sandbox.checkpoint_path()).expect("handoff bytes after"),
        handoff_bytes
    );

    // Second invocation against the same durable handoff.
    let marker_before = marker_lines(&remap_marker(&sandbox));
    assert_eq!(marker_before, 1, "one protocol child ran in the first B");
    let (code2, b2) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code2, 0, "second worker B: {b2}");
    assert_eq!(b2["outcome"], "already-complete", "second worker B: {b2}");
    assert_eq!(b2["stepClaim"], "already-complete");
    assert_eq!(b2["adapterExecutions"], 0);
    assert_eq!(b2["childExecutions"], 0);
    assert_eq!(b2["workspaceCreated"], false);
    assert_eq!(
        b2["afterStateImported"], true,
        "a fresh process re-imports the durable after-state"
    );
    assert_eq!(b2["afterStateStep2"], "completed");
    assert_eq!(b2["afterStateAuthority"], "execute");
    assert_eq!(b2["evidenceBundleDigest"], b["evidenceBundleDigest"]);
    assert_eq!(
        marker_lines(&remap_marker(&sandbox)),
        marker_before,
        "no repeated protocol effect"
    );
    let terminal = b2["terminalEvidence"]
        .as_str()
        .expect("terminal evidence preserved")
        .to_string();
    assert!(terminal.starts_with("outcome:completed:"));
    let entry = claim_entry(&sandbox.source(), &claim_key_for(&handoff))
        .expect("registry readable")
        .expect("claim entry exists");
    assert_eq!(entry.state, ProposalState::ValidationComplete);
    assert_eq!(entry.proposal_id.as_deref(), Some(terminal.as_str()));
}

fn permission_probe(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|bytes| sha256_hex(&bytes))
}

// ---------------------------------------------------------------------------
// Adversarial matrix (1-7): the adapter execution boundary
// ---------------------------------------------------------------------------

struct AdapterCaseResult {
    error: Option<String>,
    calls: usize,
    journal_entries: usize,
    child_starts: MarkerEvidence,
}

impl AdapterCaseResult {
    /// Known child-start count. Absence is zero ONLY when the adapter error is
    /// a typed pre-spawn refusal; any instrumentation uncertainty fails closed.
    fn known_child_starts(&self) -> usize {
        match &self.child_starts {
            MarkerEvidence::Records(records) => records.len(),
            MarkerEvidence::Absent => {
                if self
                    .error
                    .as_deref()
                    .is_some_and(is_typed_pre_spawn_refusal)
                {
                    0
                } else {
                    panic!(
                        "absent marker evidence cannot prove zero child starts: {:?}",
                        self.error
                    )
                }
            }
            MarkerEvidence::Uncertain(reason) => {
                panic!("marker instrumentation is uncertain: {reason}")
            }
        }
    }

    /// Known-no-effect requires BOTH a typed pre-spawn refusal and absent
    /// marker evidence; instrumentation uncertainty is never no-effect.
    fn is_known_no_effect(&self) -> bool {
        matches!(&self.child_starts, MarkerEvidence::Absent)
            && self
                .error
                .as_deref()
                .is_some_and(is_typed_pre_spawn_refusal)
    }
}

async fn run_protocol_case_in(
    root: &Path,
    mode: &str,
    capability: &str,
    exe: Option<String>,
) -> AdapterCaseResult {
    let mut runner = runner_for(config(), root.to_path_buf(), &[PROTOCOL_BRIDGE_CAPABILITY]);
    let harness = ProtocolBridgeHarness::new();
    let manifest = manifest();
    let restrictions = restrictions();
    let step = HarnessStep {
        step_id: STEP_ID.to_string(),
        capability: capability.to_string(),
        args: json!({
            "exe": exe.unwrap_or_else(worker_exe),
            "argv": [],
            "input": {"mode": mode},
        }),
    };
    let mut dispatch = dispatch(&harness, &manifest, &restrictions, &mut runner);
    let result = harness.run(step, &mut dispatch).await;
    let calls = dispatch.calls();
    drop(dispatch);
    AdapterCaseResult {
        error: result.err().map(|error| format!("{error:#}")),
        calls,
        journal_entries: runner.journal().len(),
        child_starts: bind_marker_evidence(root),
    }
}

/// One adapter case in a fresh, marker-enabled governed workspace.
async fn run_protocol_case(mode: &str, capability: &str, exe: Option<String>) -> AdapterCaseResult {
    let root = tempfile::tempdir().expect("tempdir");
    enable_marker(root.path());
    run_protocol_case_in(root.path(), mode, capability, exe).await
}

#[tokio::test]
async fn adversarial_01_unsupported_capability_refuses_before_execution() {
    let case = run_protocol_case("echo", "harness.native.inspect", None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("outside its declaration"), "{error}");
    assert_eq!(case.calls, 0, "no governed call may be issued");
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 0, "no child may start");
}

#[tokio::test]
async fn adversarial_02_wrong_executable_refuses_before_execution() {
    let other = std::env::current_exe()
        .expect("test exe")
        .to_string_lossy()
        .into_owned();
    let case = run_protocol_case("echo", PROTOCOL_BRIDGE_CAPABILITY, Some(other)).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("not allowlisted"), "{error}");
    assert_eq!(case.calls, 1, "the governed call was attempted");
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 0, "the executable never started");
}

#[tokio::test]
async fn adversarial_03_malformed_response_is_rejected_after_child_execution() {
    let case = run_protocol_case("malformed", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(
        error.contains("protocol response") || error.contains("response"),
        "{error}"
    );
    assert_eq!(case.calls, 1);
    assert_eq!(
        case.journal_entries, 0,
        "a rejected response is never journaled as success"
    );
    assert_eq!(
        case.known_child_starts(),
        1,
        "the child DID execute; an empty journal is not proof of zero effects"
    );
}

#[tokio::test]
async fn adversarial_04_wrong_request_identity_is_rejected() {
    let case = run_protocol_case("wrong-id", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("requestId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 1);
}

#[tokio::test]
async fn adversarial_05_wrong_correlation_identity_is_rejected() {
    let case = run_protocol_case("wrong-correlation", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("correlationId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 1);
}

#[tokio::test]
async fn adversarial_06_wrong_step_identity_is_rejected() {
    let case = run_protocol_case("wrong-step", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("stepId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 1);
}

#[tokio::test]
async fn adversarial_07_wrong_harness_revision_is_rejected() {
    let case = run_protocol_case("wrong-revision", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    let error = case.error.clone().expect("must refuse");
    assert!(error.contains("harnessRevision"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.known_child_starts(), 1);
}

// ---------------------------------------------------------------------------
// Adversarial matrix (8-16): durable continuation boundaries
// ---------------------------------------------------------------------------

#[test]
fn adversarial_08_unauthorized_workspace_remap_refuses() {
    let (sandbox, _a) = completed_handoff();
    let outside = tempfile::tempdir().expect("outside dir");
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_REMAP_ROOT,
            outside.path().to_string_lossy().into_owned(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "workspace-remap-unapproved", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "nothing may be created in the unapproved location"
    );
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none(),
        "an unapproved remap must not consume the durable claim"
    );
}

#[test]
fn adversarial_09_stale_checkpoint_refuses() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    // Advance the pinned continuation ref beyond what the checkpoint recorded.
    git(
        &sandbox.source(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "advance",
        ],
    )
    .expect("advance commit");
    let new_head = git(&sandbox.source(), &["rev-parse", "HEAD"]).expect("new head");
    git(
        &sandbox.source(),
        &["update-ref", CONTINUATION_REF, &new_head],
    )
    .expect("move continuation ref");
    let (code, b) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "stale-repository-revision", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
}

/// A forged native checkpoint revision is refused even when the document
/// itself is re-sealed: identity/revision are verified independently of the
/// document digest.
#[test]
fn adversarial_09b_forged_native_checkpoint_revision_refuses() {
    let (sandbox, _a) = completed_handoff();
    let mut forged = parse_handoff(&sandbox.checkpoint_path());
    forged.harness_a.harness_revision = "v9".to_string();
    forged.harness_a.content_digest = Some(forged.harness_a.compute_digest());
    reseal_handoff(&mut forged);
    let path = sandbox.checkpoint_dir().join("forged_revision.json");
    std::fs::write(&path, serde_json::to_string_pretty(&forged).unwrap()).unwrap();
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, path.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "corrupted-checkpoint", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

#[test]
fn adversarial_09c_missing_checkpoint_refuses_before_any_effect() {
    let sandbox = Sandbox::new();
    let ghost = sandbox.root().join("does-not-exist.json");
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, ghost.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "missing-checkpoint", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

#[test]
fn adversarial_09d_corrupted_checkpoint_refuses_before_any_effect() {
    let (sandbox, _a) = completed_handoff();
    let bytes = std::fs::read(sandbox.checkpoint_path()).expect("handoff bytes");
    let corrupted = sandbox.checkpoint_dir().join("corrupted_handoff.json");
    std::fs::write(&corrupted, &bytes[..bytes.len() / 2]).expect("write torn handoff");
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, corrupted.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "corrupted-checkpoint", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

#[test]
fn adversarial_09e_missing_artifact_refuses_before_claim() {
    let (sandbox, a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let artifact = sandbox
        .checkpoint_dir()
        .join("artifacts")
        .join(a["artifactDigest"].as_str().expect("artifact digest"));
    assert!(artifact.exists());
    std::fs::remove_file(&artifact).expect("remove artifact blob");
    let (code, b) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "artifact-mismatch", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none(),
        "a missing artifact must not consume the durable claim"
    );
}

#[test]
fn adversarial_10_authority_widening_refuses() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut widened = handoff.portable_state.authority.clone();
    widened.allowed_paths.push("src/limiter.rs".to_string());
    widened.max_files_changed = Some(2);
    widened.max_lines_changed = Some(10);
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&widened).unwrap(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "authority-widened", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
}

#[test]
fn adversarial_11_duplicate_durable_claim_refuses() {
    let (sandbox, _a) = completed_handoff();
    // First process claims, then dies before any adapter effect.
    let (code, _first) = run_worker_b(&sandbox, &[(ENV_CRASH_AFTER_CLAIM, "1".to_string())]);
    assert_eq!(code, 42, "crash injection must fire");
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let held = claim_entry(&sandbox.source(), &claim_key_for(&handoff))
        .expect("registry readable")
        .expect("claim is durable");
    assert_eq!(held.state, ProposalState::Reserved);
    // A duplicate claimer observes the live-looking claim and refuses.
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(second["childExecutions"], 0);
    assert_eq!(second["workspaceCreated"], false);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        !sandbox
            .workspaces_b()
            .join(WORK_ID)
            .join("worktree")
            .exists(),
        "no workspace may be created by a refused duplicate"
    );
}

/// The registry lock makes the claim exclusive even without process timing:
/// the second claimer observes `InProgress`, and a recorded terminal outcome
/// is observed as `AlreadyComplete`.
#[test]
fn adversarial_11b_claim_is_exclusive_under_the_registry_lock() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let key = claim_key_for(&handoff);
    assert_eq!(
        try_claim(&sandbox.source(), &key, "run-1").expect("first claim"),
        ClaimOutcome::Claimed
    );
    assert_eq!(
        try_claim(&sandbox.source(), &key, "run-2").expect("second claim"),
        ClaimOutcome::InProgress
    );
    mark_executing(&sandbox.source(), &key, "run-1").expect("mark executing");
    record_completed(&sandbox.source(), &key, "run-1", &"a".repeat(64)).expect("record completion");
    assert_eq!(
        try_claim(&sandbox.source(), &key, "run-3").expect("third claim"),
        ClaimOutcome::AlreadyComplete
    );
}

#[test]
fn adversarial_12_replayed_idempotency_identity_observes_completion() {
    let (sandbox, _a, _b) = completed_continuation();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let key = claim_key_for(&handoff);
    // Replay the same idempotency identity: keep the recorded terminal
    // outcome binding but reset the lifecycle state.
    let mut registry = continuation::load_registry(&sandbox.source()).expect("registry readable");
    let entry = registry.entries.get_mut(&key).expect("entry exists");
    let terminal = entry.proposal_id.clone().expect("terminal outcome bound");
    assert!(terminal.starts_with("outcome:completed:"));
    entry.state = ProposalState::Reserved;
    continuation::save_registry(&sandbox.source(), &registry).expect("registry saved");

    let marker_before = marker_lines(&remap_marker(&sandbox));
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 0, "{replay}");
    assert_eq!(replay["outcome"], "already-complete", "{replay}");
    assert_eq!(replay["adapterExecutions"], 0);
    assert_eq!(replay["childExecutions"], 0);
    assert_eq!(replay["workspaceCreated"], false);
    assert_eq!(replay["terminalEvidence"], json!(terminal));
    assert_eq!(marker_lines(&remap_marker(&sandbox)), marker_before);
}

#[test]
fn adversarial_13_interruption_before_adapter_effect_is_uncertain() {
    let (sandbox, _a) = completed_handoff();
    // Claim is durable, the adapter has not run.
    let (code, _first) = run_worker_b(&sandbox, &[(ENV_CRASH_AFTER_MARK, "1".to_string())]);
    assert_eq!(code, 44, "crash injection must fire after the durable mark");
    assert_eq!(
        marker_lines(&remap_marker(&sandbox)),
        0,
        "no adapter effect yet"
    );
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let held = claim_entry(&sandbox.source(), &claim_key_for(&handoff))
        .expect("registry readable")
        .expect("claim is durable");
    assert_eq!(held.state, ProposalState::Validating);

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["effectClass"], "effect-outcome-uncertain");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

#[test]
fn adversarial_14_interruption_after_adapter_effect_before_commit() {
    let (sandbox, _a) = completed_handoff();
    let (code, _first) = run_worker_b(&sandbox, &[(ENV_CRASH_AFTER_ADAPTER, "1".to_string())]);
    assert_eq!(
        code, 43,
        "crash injection must fire after the adapter effect"
    );
    assert_eq!(
        marker_lines(&remap_marker(&sandbox)),
        1,
        "the adapter child really executed"
    );
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["effectClass"], "effect-outcome-uncertain");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(
        marker_lines(&remap_marker(&sandbox)),
        1,
        "re-entry must not repeat the uncertain effect"
    );
}

#[test]
fn adversarial_15_interrupted_adapter_process_records_failure() {
    let (sandbox, _a) = completed_handoff();
    let (code, first) = run_worker_b(&sandbox, &[(ENV_WORKER_MODE, "exit-nonzero".to_string())]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(first["outcome"], "adapter-failed", "{first}");
    assert_eq!(first["adapterExecutions"], 1);
    assert_eq!(first["childExecutions"], 1);
    assert_eq!(first["effectClass"], "effect-outcome-uncertain");
    assert_eq!(first["effectOutcomeUncertain"], true);
    let marker_after = marker_lines(&remap_marker(&sandbox));
    assert_eq!(marker_after, 1);

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(
        second["priorFailure"]["effectClass"],
        "post-start-uncertain"
    );
    assert_eq!(second["effectOutcomeUncertain"], true);
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), marker_after);
}

// ---------------------------------------------------------------------------
// R4 repairs: after-state, authority-governed permit, remap symlinks, marker
// channel, full-digest idempotency, durable failure classification
// ---------------------------------------------------------------------------

/// The durable idempotency key uses the COMPLETE digest: two valid digests
/// sharing the old 16-hex prefix must not collide, and malformed digests are
/// rejected.
#[test]
fn adversarial_05b_full_digest_claim_keys_do_not_collide() {
    let a = format!("{}{}", "a".repeat(16), "0".repeat(48));
    let b = format!("{}{}", "a".repeat(16), "1".repeat(48));
    assert_eq!(
        &a[..16],
        &b[..16],
        "the old truncated key would collide here"
    );
    let key_a = claim_key(&a, STEP2).expect("valid digest");
    let key_b = claim_key(&b, STEP2).expect("valid digest");
    assert_ne!(key_a, key_b);
    assert!(key_a.contains(a.as_str()));
    assert!(key_b.contains(b.as_str()));
    let malformed = vec![
        String::new(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
    ];
    for value in &malformed {
        assert!(claim_key(value, STEP2).is_err(), "{value:?}");
    }
}

/// The marker channel is rooted in the worker's own cwd: a control file
/// outside the workspace cannot enable it, and nothing outside is written.
#[tokio::test]
async fn marker_control_outside_workspace_is_inert() {
    let root = tempfile::tempdir().expect("workspace");
    let outside = tempfile::tempdir().expect("outside");
    enable_marker(outside.path());
    let case = run_protocol_case_in(root.path(), "echo", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    assert!(case.error.is_none(), "{:?}", case.error);
    assert!(
        matches!(&case.child_starts, MarkerEvidence::Absent),
        "an outside control file must not enable the marker: {:?}",
        case.child_starts
    );
    assert!(!workspace_marker(root.path()).exists());
    assert!(!workspace_marker(outside.path()).exists());
}

/// A link placed at the fixed marker path is refused, never followed. The
/// worker terminates before processing the request, and that failure is
/// instrumentation uncertainty -- never a refusal-before-execution.
#[tokio::test]
async fn marker_effects_symlink_is_not_followed() {
    let root = tempfile::tempdir().expect("workspace");
    let outside = tempfile::tempdir().expect("outside");
    enable_marker(root.path());
    let effects = workspace_marker(root.path());
    make_dir_link(outside.path(), &effects).expect("link at the marker path");
    let case = run_protocol_case_in(root.path(), "echo", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    assert!(
        case.error.is_some(),
        "the worker must refuse to run without valid instrumentation"
    );
    assert!(
        matches!(&case.child_starts, MarkerEvidence::Uncertain(_)),
        "a linked marker path is uncertainty: {:?}",
        case.child_starts
    );
    assert!(
        !case.is_known_no_effect(),
        "instrumentation failure must not become refusal-before-execution"
    );
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "nothing may be written outside the workspace"
    );
    remove_dir_link(&effects);
}

/// A marker path that cannot be written (a directory occupies the fixed name)
/// terminates the worker and is classified as uncertainty.
#[tokio::test]
async fn marker_write_failure_is_uncertainty_not_refusal() {
    let root = tempfile::tempdir().expect("workspace");
    enable_marker(root.path());
    std::fs::create_dir(workspace_marker(root.path())).expect("obstruct the marker path");
    let case = run_protocol_case_in(root.path(), "echo", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    assert!(case.error.is_some(), "worker must refuse to run");
    assert!(
        matches!(&case.child_starts, MarkerEvidence::Uncertain(_)),
        "{:?}",
        case.child_starts
    );
    assert!(!case.is_known_no_effect());
}

/// Marker evidence that is corrupt or stale relative to the control nonce is
/// uncertainty, never zero starts and never a forged start.
#[test]
fn corrupt_or_stale_marker_is_uncertain() {
    let root = tempfile::tempdir().expect("workspace");
    enable_marker(root.path());
    let effects = workspace_marker(root.path());
    std::fs::write(&effects, b"not-a-valid-record\n").expect("corrupt marker");
    assert!(matches!(
        bind_marker_evidence(root.path()),
        MarkerEvidence::Uncertain(_)
    ));
    std::fs::write(&effects, b"forged-nonce 4242\n").expect("stale marker");
    assert!(
        matches!(
            bind_marker_evidence(root.path()),
            MarkerEvidence::Uncertain(_)
        ),
        "a record from another invocation is not a start of this one"
    );
}

/// End-to-end: a pre-existing marker record (even a well-formed one) blocks
/// the worker's exclusive create and is never counted as this invocation's
/// child start.
#[tokio::test]
async fn preexisting_marker_record_is_not_a_start() {
    let root = tempfile::tempdir().expect("workspace");
    enable_marker(root.path());
    std::fs::write(workspace_marker(root.path()), b"forged-nonce 4242\n")
        .expect("pre-existing marker");
    let case = run_protocol_case_in(root.path(), "echo", PROTOCOL_BRIDGE_CAPABILITY, None).await;
    assert!(case.error.is_some(), "worker must refuse to append");
    assert!(
        matches!(&case.child_starts, MarkerEvidence::Uncertain(_)),
        "{:?}",
        case.child_starts
    );
    assert!(!case.is_known_no_effect());
}

/// A valid DOWNGRADE that excludes process execution must refuse before the
/// child starts: the narrowed authority drives the SPEC 007 pair and the
/// actual GovernancePermit, not just a comparison.
#[test]
fn authority_downgrade_refuses_before_child() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut narrowed = handoff.portable_state.authority.clone();
    narrowed.authority = AuthorityLevel::Propose;
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&narrowed).unwrap(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "authority-insufficient-for-effect", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(b["childExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert_eq!(
        b["declaredAuthorityProfile"]["mutation"], "explicit",
        "declared authority comes from the persisted checkpoint"
    );
    assert_eq!(
        b["effectiveAuthorityProfile"]["mutation"], "none",
        "effective authority comes from the accepted downgrade"
    );
    assert_eq!(
        b["compatibility"]["status"], "Compatible",
        "SPEC 007 itself accepts the narrowed pair"
    );
    assert_eq!(
        b["invocationPermitAuthorized"], false,
        "the derived permit must not authorize process execution"
    );
    assert_eq!(b["permittedCapabilities"], json!([]));
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none(),
        "a refusal before the claim consumes no claim"
    );
}

/// An empty allowed-path set is a valid narrowing but leaves the process-exec
/// step unbounded: refuse before the claim and before any child.
#[test]
fn authority_allowed_paths_restriction_refuses_before_child() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut narrowed = handoff.portable_state.authority.clone();
    narrowed.allowed_paths.clear();
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&narrowed).unwrap(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "authority-restriction-unsatisfied", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(b["childExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
}

/// A zero file budget cannot cover the one allowed path: refuse before the
/// claim and before any child.
#[test]
fn authority_file_budget_restriction_refuses_before_child() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut narrowed = handoff.portable_state.authority.clone();
    narrowed.max_files_changed = Some(0);
    rebind_policy_digest(&mut narrowed);
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&narrowed).unwrap(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "authority-restriction-unsatisfied", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(b["childExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
}

/// A glob authority path is a real, positive finite-budget case: `src/**`
/// covers the artifact, the bound policy digest identifies exactly that
/// policy, and the bounded step completes.
#[test]
fn authority_glob_path_with_finite_budget_succeeds() {
    let (sandbox, _a) = completed_handoff();
    let mut handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut state = handoff.portable_state.clone();
    state.authority.allowed_paths = vec!["src/**".to_string()];
    rebind_policy_digest(&mut state.authority);
    reseal_handoff_with_state(&mut handoff, &state);
    let path = sandbox.checkpoint_dir().join("glob_authority.json");
    std::fs::write(&path, serde_json::to_string_pretty(&handoff).unwrap()).unwrap();
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, path.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 0, "{b}");
    assert_eq!(b["outcome"], "completed", "{b}");
    assert_eq!(b["adapterExecutions"], 1);
    assert_eq!(b["childExecutions"], 1);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 1);
    assert_eq!(
        b["effectivePolicyDigest"],
        json!(
            derive_effective_policy(&handoff.portable_state.authority)
                .unwrap()
                .digest()
        ),
        "the recorded policy digest identifies the enforced policy"
    );
    let after = portable_state::from_json(
        &std::fs::read_to_string(sandbox.checkpoint_dir().join(AFTER_STATE_FILE))
            .expect("after-state"),
    )
    .expect("after-state imports");
    assert_eq!(after.authority.allowed_paths, vec!["src/**".to_string()]);
}

/// A policy digest that no longer identifies the mutated enforcement policy is
/// refused before the claim and before any child, even when the mutation is
/// structurally a narrowing.
#[test]
fn authority_policy_digest_must_bind_the_enforced_policy() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut unbound = handoff.portable_state.authority.clone();
    unbound.max_files_changed = Some(0);
    // Deliberately keep the OLD digest: it is syntactically valid but does not
    // bind the policy that would be enforced.
    assert_eq!(
        unbound.policy_digest,
        handoff.portable_state.authority.policy_digest
    );
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&unbound).unwrap(),
        )],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "authority-widened", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(b["childExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
}

/// The dependency restriction is bound: a successful continuation under
/// `allow_dependency_changes=false` leaves both dependency files at the pinned
/// revision and keeps the restriction in the persisted after-state.
#[test]
fn authority_dependency_restriction_is_preserved() {
    let (sandbox, _a, _b) = completed_continuation();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let after_text = std::fs::read_to_string(sandbox.checkpoint_dir().join(AFTER_STATE_FILE))
        .expect("after-state");
    let after = portable_state::from_json(&after_text).expect("after-state imports");
    assert!(!after.authority.allow_dependency_changes);
    assert!(!handoff.portable_state.authority.allow_dependency_changes);
    let status = git(
        &remap_workspace_root(&sandbox),
        &["status", "--porcelain", "--", "Cargo.toml", "Cargo.lock"],
    )
    .expect("dependency status");
    assert!(status.is_empty(), "dependency files changed: {status}");
}

/// Execute -> Assist is a VALID narrowing that still permits the bounded
/// effect; the after-state must persist Assist, never the original Execute.
#[test]
fn authority_assist_continuation_persists_narrowed_authority() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut narrowed = handoff.portable_state.authority.clone();
    narrowed.authority = AuthorityLevel::Assist;
    let (code, b) = run_worker_b(
        &sandbox,
        &[(
            ENV_RESUME_AUTHORITY,
            serde_json::to_string(&narrowed).unwrap(),
        )],
    );
    assert_eq!(code, 0, "{b}");
    assert_eq!(b["outcome"], "completed", "{b}");
    assert_eq!(b["resumeAuthority"], "overridden");
    assert_eq!(b["afterStateAuthority"], "assist");

    let after_text = std::fs::read_to_string(sandbox.checkpoint_dir().join(AFTER_STATE_FILE))
        .expect("after-state persisted");
    let after = portable_state::from_json(&after_text).expect("after-state imports");
    assert_eq!(
        after.authority.authority, narrowed.authority,
        "the accepted level is persisted"
    );
    assert_eq!(
        derive_effective_policy(&after.authority).expect("after policy"),
        derive_effective_policy(&narrowed).expect("accepted policy"),
        "the accepted policy is persisted exactly (path lists are sets)"
    );
    assert_eq!(after.authority.authority, AuthorityLevel::Assist);

    // A later consumer cannot climb back to Execute through the narrowing
    // contract.
    let mut regain = after.authority.clone();
    regain.authority = AuthorityLevel::Execute;
    assert!(check_authority_narrowing(&after.authority, &regain).is_err());

    // Fresh-process replay imports the after-state and still sees Assist.
    let (code2, b2) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code2, 0, "{b2}");
    assert_eq!(b2["outcome"], "already-complete", "{b2}");
    assert_eq!(b2["afterStateImported"], true);
    assert_eq!(b2["afterStateAuthority"], "assist");
}

/// Control for the downgrade: the existing helper mapping grants the bridge
/// capability at apply-capable levels and withholds it below them.
#[test]
fn permitted_capability_set_follows_authority() {
    assert!(permitted_capabilities(AuthorityLevel::Review).is_empty());
    assert!(permitted_capabilities(AuthorityLevel::Propose).is_empty());
    assert_eq!(
        permitted_capabilities(AuthorityLevel::Assist),
        [PROTOCOL_BRIDGE_CAPABILITY].as_slice()
    );
    assert_eq!(
        permitted_capabilities(AuthorityLevel::Execute),
        [PROTOCOL_BRIDGE_CAPABILITY].as_slice()
    );
    let manifest = node_manifest(PROTOCOL_NODE_ID);
    let allowed = common::permit_for(
        &[PROTOCOL_NODE_ID],
        permitted_capabilities(AuthorityLevel::Execute),
    );
    assert!(
        allowed
            .ensure_request(&manifest, PROTOCOL_BRIDGE_CAPABILITY)
            .is_ok()
    );
}

#[test]
fn adversarial_08b_preexisting_symlink_remap_refuses() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let outside = tempfile::tempdir().expect("outside");
    let link = sandbox.root().join("escape-link");
    make_dir_link(outside.path(), &link).expect("directory link");
    let requested = link.join("workspaces");
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_REMAP_ROOT, requested.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "workspace-remap-unapproved", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "nothing may be created through the link"
    );
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
    remove_dir_link(&link);
}

#[test]
fn adversarial_08c_dangling_symlink_remap_refuses() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let target = sandbox.root().join("vanishing-target");
    std::fs::create_dir_all(&target).expect("target dir");
    let link = sandbox.root().join("dangling-link");
    make_dir_link(&target, &link).expect("directory link");
    std::fs::remove_dir_all(&target).expect("remove target, leaving a dangling link");
    let requested = link.join("workspaces");
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_REMAP_ROOT, requested.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "workspace-remap-unapproved", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert!(!target.exists());
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
    remove_dir_link(&link);
}

/// Deterministic substitution between resolve and create: the resolved root is
/// swapped for a link to an unapproved directory. Creation must refuse without
/// creating anything outside or consuming a claim.
#[test]
fn adversarial_08d_remap_swap_between_validation_and_use_refuses() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let outside = tempfile::tempdir().expect("outside");
    let (code, b) = run_worker_b(
        &sandbox,
        &[
            (ENV_SWAP_REMAP, "1".to_string()),
            (
                ENV_SWAP_TARGET,
                outside.path().to_string_lossy().into_owned(),
            ),
        ],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "workspace-remap-unapproved", "{b}");
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "the swapped link must not yield outside creation"
    );
    assert!(
        claim_entry(&sandbox.source(), &claim_key_for(&handoff))
            .expect("registry readable")
            .is_none()
    );
    remove_dir_link(&sandbox.workspaces_b());
}

/// Deterministic substitution at the REAL creation boundary: the hook runs
/// after the parent is pinned/opened and before the first missing component is
/// created. The outside directory must never receive anything.
#[test]
fn remap_creation_boundary_substitution_cannot_escape() {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let outside = tempfile::tempdir().expect("outside");
    let allowed = sandbox.path().to_string_lossy().into_owned();
    let requested = sandbox.path().join("workspaces");
    let resolved = resolve_within_allowed(&requested, &allowed).expect("resolves");
    let moved = sandbox.path().with_extension("slice-b-race-moved");
    let substituted = std::cell::Cell::new(false);
    let outside_path = outside.path().to_path_buf();
    let result = create_and_validate_remap_root_with_hook(&resolved, &allowed, || {
        if std::fs::rename(sandbox.path(), &moved).is_ok()
            && make_dir_link(&outside_path, sandbox.path()).is_ok()
        {
            substituted.set(true);
        }
    });
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "no outside directory, worktree or sentinel may be created"
    );
    #[cfg(windows)]
    {
        assert!(
            !substituted.get(),
            "pinned handles must deny the ancestor substitution"
        );
        result.expect("creation succeeds in the authorized root");
        assert!(requested.is_dir());
    }
    #[cfg(unix)]
    {
        assert!(substituted.get(), "the pathname swap is actually attempted");
        assert!(result.is_err(), "the substituted pathname must be refused");
        std::fs::remove_file(sandbox.path()).expect("remove link");
        std::fs::rename(&moved, sandbox.path()).expect("restore sandbox");
    }
}

/// Deterministic substitution of an ANCESTOR of the approved root immediately
/// before the initial root open. The root identity must have been captured
/// before the hook, so the open is compared against the authorized identity
/// rather than a re-resolution of the substituted path. Nothing may be created
/// outside.
#[test]
fn remap_ancestor_substitution_before_initial_open_is_refused() {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let outside = tempfile::tempdir().expect("outside");
    let outside_target = outside.path().join("approved");
    std::fs::create_dir_all(&outside_target).expect("outside target");
    let allowed = sandbox.path().join("approved");
    std::fs::create_dir_all(&allowed).expect("approved root");
    let allowed_text = allowed.to_string_lossy().into_owned();
    let requested = allowed.join("workspaces");
    let resolved = resolve_within_allowed(&requested, &allowed_text).expect("resolves");
    let moved = sandbox.path().with_extension("slice-b-ancestor-moved");
    let substituted = std::cell::Cell::new(false);
    let attempt_sandbox = sandbox.path().to_path_buf();
    let attempt_moved = moved.clone();
    let attempt_outside = outside_target.clone();
    let result = create_and_validate_remap_root_pinned_with_hooks(
        &resolved,
        &allowed_text,
        || {
            if std::fs::rename(&attempt_sandbox, &attempt_moved).is_ok() {
                match make_dir_link(&attempt_outside, &attempt_sandbox) {
                    Ok(()) => substituted.set(true),
                    Err(_) => {
                        let _ = std::fs::rename(&attempt_moved, &attempt_sandbox);
                    }
                }
            }
        },
        || {},
    );
    assert_eq!(
        std::fs::read_dir(&outside_target)
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "no outside directory, worktree or sentinel may be created"
    );
    assert!(
        !outside_target.join("workspaces").exists(),
        "creation must never follow the substituted ancestor"
    );
    if substituted.get() {
        assert!(
            result.is_err(),
            "a substituted ancestor must be refused by the pre-hook identity"
        );
        remove_dir_link(sandbox.path());
        std::fs::rename(&moved, sandbox.path()).expect("restore sandbox root");
    } else {
        result.expect("the pin denied the substitution and creation stayed authorized");
        assert!(requested.is_dir());
    }
}

/// Deterministic substitution after the remap helper completed and before the
/// actual acquisition. Windows pins deny the swap; on Unix the identity check
/// refuses before the adapter is called and nothing outside is created.
#[test]
fn remap_substitution_before_acquisition_is_refused() {
    let (sandbox, _a) = completed_handoff();
    let outside = tempfile::tempdir().expect("outside");
    let result_dir = tempfile::tempdir().expect("result dir");
    let result_path = result_dir.path().join("worker_b_result.json");
    let (code, b) = run_worker_b_to(
        &sandbox,
        &[
            (ENV_SWAP_ACQUIRE, "1".to_string()),
            (
                ENV_SWAP_ACQUIRE_TARGET,
                outside.path().to_string_lossy().into_owned(),
            ),
        ],
        &result_path,
    );
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "no outside directory, worktree or sentinel may be created: {b}"
    );
    #[cfg(windows)]
    {
        assert_eq!(
            b["acquireSubstituted"], false,
            "pinned handles deny the substitution: {b}"
        );
        assert_eq!(code, 0, "{b}");
        assert_eq!(marker_lines(&remap_marker(&sandbox)), 1);
    }
    #[cfg(unix)]
    {
        assert_eq!(b["acquireSubstituted"], true, "{b}");
        assert_eq!(code, 3, "{b}");
        assert_eq!(b["effectOutcomeUncertain"], false, "{b}");
        assert_eq!(b["adapterExecutions"], 0, "{b}");
        assert_eq!(b["workspaceCreated"], false, "{b}");
        let moved = PathBuf::from(b["acquireMovedPath"].as_str().expect("moved path"));
        let link = PathBuf::from(b["acquireLinkPath"].as_str().expect("link path"));
        std::fs::remove_file(&link).expect("remove link");
        std::fs::rename(&moved, &link).expect("restore sandbox");
        assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    }
}

/// End-to-end variant of the boundary race inside Worker B. On Windows the
/// pinned handles deny the substitution and the step runs in the authorized
/// workspace; on Unix the fd-relative creation cannot be redirected and the
/// substituted pathname is refused before any claim or child.
#[test]
fn adversarial_08e_remap_substitution_at_creation_boundary() {
    let (sandbox, _a) = completed_handoff();
    let outside = tempfile::tempdir().expect("outside");
    // The result document must not live under the swapped path, or writing it
    // would itself create a file outside the sandbox on the refusal path.
    let result_dir = tempfile::tempdir().expect("result dir");
    let result_path = result_dir.path().join("worker_b_result.json");
    let (code, b) = run_worker_b_to(
        &sandbox,
        &[
            (ENV_RACE_INJECT, "1".to_string()),
            (
                ENV_RACE_TARGET,
                outside.path().to_string_lossy().into_owned(),
            ),
        ],
        &result_path,
    );
    assert_eq!(
        std::fs::read_dir(outside.path())
            .map(|entries| entries.count())
            .unwrap_or(1),
        0,
        "no outside creation: {b}"
    );
    #[cfg(windows)]
    {
        assert_eq!(
            b["raceSubstituted"], false,
            "pinned handles deny the substitution: {b}"
        );
        assert_eq!(code, 0, "{b}");
        assert_eq!(marker_lines(&remap_marker(&sandbox)), 1);
    }
    #[cfg(unix)]
    {
        assert_eq!(b["raceSubstituted"], true, "{b}");
        assert_eq!(code, 3, "{b}");
        let moved = PathBuf::from(b["raceMovedPath"].as_str().expect("moved path"));
        let link = PathBuf::from(b["raceLinkPath"].as_str().expect("link path"));
        std::fs::remove_file(&link).expect("remove link");
        std::fs::rename(&moved, &link).expect("restore sandbox");
        assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
    }
}

/// Crash after the evidence bundle but before the terminal claim: re-entry is
/// uncertain and refuses to execute again.
#[test]
fn crash_after_evidence_before_claim_is_uncertain() {
    let (sandbox, _a) = completed_handoff();
    let (code, _first) = run_worker_b(&sandbox, &[(ENV_CRASH_AFTER_EVIDENCE, "1".to_string())]);
    assert_eq!(code, 45, "crash injection must fire after evidence");
    assert!(sandbox.checkpoint_dir().join(EVIDENCE_BUNDLE_FILE).exists());
    assert!(sandbox.checkpoint_dir().join(AFTER_STATE_FILE).exists());
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["effectOutcomeUncertain"], true);
    assert_eq!(
        marker_lines(&remap_marker(&sandbox)),
        1,
        "the uncertain effect must not be repeated"
    );
}

#[test]
fn terminal_evidence_missing_fails_closed() {
    let (sandbox, _a, _b) = completed_continuation();
    std::fs::remove_file(sandbox.checkpoint_dir().join(EVIDENCE_BUNDLE_FILE))
        .expect("remove evidence bundle");
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 3, "{replay}");
    assert_eq!(replay["outcome"], "terminal-evidence-uncertain", "{replay}");
    assert_eq!(replay["effectClass"], "effect-outcome-uncertain");
    assert_eq!(replay["effectOutcomeUncertain"], true);
    assert_eq!(replay["adapterExecutions"], 0);
}

#[test]
fn terminal_after_state_corrupt_fails_closed() {
    let (sandbox, _a, _b) = completed_continuation();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    // Replace the completed after-state with the original pending state: the
    // bundle still references the completed digest, so replay must refuse.
    portable_state::export_portable_state(
        &handoff.portable_state,
        &sandbox.checkpoint_dir().join(AFTER_STATE_FILE),
    )
    .expect("rewrite after-state");
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 3, "{replay}");
    assert_eq!(replay["outcome"], "terminal-evidence-uncertain", "{replay}");
    assert_eq!(replay["effectOutcomeUncertain"], true);
    assert_eq!(replay["adapterExecutions"], 0);
}

/// A validly re-sealed handoff with no STEP2 must be refused before any
/// claim, workspace or child effect.
#[test]
fn terminal_missing_step2_handoff_refuses_before_effect() {
    let (sandbox, _a) = completed_handoff();
    let mut handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut state = handoff.portable_state.clone();
    state.steps.retain(|step| step.step_id != STEP2);
    if let Some(plan) = state.plan.as_mut() {
        plan.step_ids.retain(|step| step != STEP2);
    }
    reseal_handoff_with_state(&mut handoff, &state);
    let path = sandbox.checkpoint_dir().join("missing_step2.json");
    std::fs::write(&path, serde_json::to_string_pretty(&handoff).unwrap()).unwrap();
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, path.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "corrupted-checkpoint", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

/// A validly re-sealed handoff with a duplicate STEP2 must be refused before
/// any claim, workspace or child effect.
#[test]
fn terminal_duplicate_step2_handoff_refuses_before_effect() {
    let (sandbox, _a) = completed_handoff();
    let mut handoff = parse_handoff(&sandbox.checkpoint_path());
    let mut state = handoff.portable_state.clone();
    let duplicate = state
        .steps
        .iter()
        .find(|step| step.step_id == STEP2)
        .cloned()
        .expect("pending STEP2 exists");
    state.steps.push(duplicate);
    reseal_handoff_with_unverified_state(&mut handoff, state);
    let path = sandbox.checkpoint_dir().join("duplicate_step2.json");
    std::fs::write(&path, serde_json::to_string_pretty(&handoff).unwrap()).unwrap();
    let (code, b) = run_worker_b(
        &sandbox,
        &[(ENV_CHECKPOINT, path.to_string_lossy().into_owned())],
    );
    assert_eq!(code, 3, "{b}");
    assert_eq!(b["outcome"], "corrupted-checkpoint", "{b}");
    assert_eq!(b["workspaceCreated"], false);
    assert_eq!(b["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), 0);
}

/// `build_after_state` records the ACTUAL supplied execution start, never the
/// completion time, and rejects unparseable timestamps.
#[test]
fn after_state_records_actual_start_timestamp() {
    let (sandbox, _a) = completed_handoff();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let supplied_start = "2020-01-01T00:00:00Z";
    let after = build_after_state(
        &handoff.portable_state,
        &"a".repeat(64),
        &[],
        supplied_start,
        &handoff.portable_state.authority,
    )
    .expect("after-state builds");
    let step2: Vec<&WorkStep> = after.steps.iter().filter(|s| s.step_id == STEP2).collect();
    assert_eq!(step2.len(), 1);
    assert_eq!(step2[0].started_at.as_deref(), Some(supplied_start));
    assert_ne!(
        step2[0].started_at, step2[0].completed_at,
        "start must not be substituted with completion time"
    );
    assert!(step2[0].completed_at.is_some());
    let b_execution = after
        .execution_history
        .iter()
        .find(|e| e.harness.as_deref() == Some(PROTOCOL_HARNESS_ID))
        .expect("B execution provenance");
    assert_eq!(b_execution.started_at.as_deref(), Some(supplied_start));
    assert!(
        build_after_state(
            &handoff.portable_state,
            &"a".repeat(64),
            &[],
            "not-a-timestamp",
            &handoff.portable_state.authority,
        )
        .is_err()
    );
}

fn assert_uncertain_terminal_replay(sandbox: &Sandbox) {
    let (code, replay) = run_worker_b_to(sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 3, "{replay}");
    assert_eq!(replay["outcome"], "terminal-evidence-uncertain", "{replay}");
    assert_eq!(replay["effectOutcomeUncertain"], true);
    assert_eq!(replay["adapterExecutions"], 0);
    assert_eq!(replay["childExecutions"], 0);
}

/// Rewrite the persisted evidence bundle and re-bind the durable terminal claim
/// to the rewritten bundle digest, so a replay reaches the semantic checks
/// instead of stopping at the claim/bundle binding.
fn rewrite_terminal_bundle(
    sandbox: &Sandbox,
    mutate: impl FnOnce(&mut SliceBEvidenceBundle),
) -> SliceBEvidenceBundle {
    let bundle_path = sandbox.checkpoint_dir().join(EVIDENCE_BUNDLE_FILE);
    let mut bundle: SliceBEvidenceBundle =
        serde_json::from_str(&std::fs::read_to_string(&bundle_path).expect("bundle readable"))
            .expect("bundle parses");
    mutate(&mut bundle);
    bundle.bundle_digest = bundle.compute_digest().expect("bundle digest");
    atomic_write_json(&bundle_path, &bundle).expect("bundle persisted");
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let key = claim_key_for(&handoff);
    let mut registry = continuation::load_registry(&sandbox.source()).expect("registry readable");
    registry
        .entries
        .get_mut(&key)
        .expect("claim entry exists")
        .proposal_id = Some(format!("outcome:completed:{}", bundle.bundle_digest));
    continuation::save_registry(&sandbox.source(), &registry).expect("registry saved");
    bundle
}

/// Rewrite one persisted evidence artifact, updating its bundle digest, the
/// exact after-state reference and the durable terminal claim so the verifier
/// reaches the semantic checks under test.
fn rewrite_evidence_artifact(sandbox: &Sandbox, relative: &str, bytes: &[u8]) {
    std::fs::write(sandbox.checkpoint_dir().join(relative), bytes).expect("artifact rewritten");
    let digest = sha256_hex(bytes);
    let after_path = sandbox.checkpoint_dir().join(AFTER_STATE_FILE);
    let mut after: PortableWorkState =
        portable_state::from_json(&std::fs::read_to_string(&after_path).expect("after readable"))
            .expect("after-state imports");
    for reference in &mut after.artifact_refs {
        if reference.uri == relative {
            reference.digest = Some(digest.clone());
        }
    }
    portable_state::export_portable_state(&after, &after_path).expect("after-state rewritten");
    let after_digest = portable_state::state_digest(&after).expect("after digest");
    rewrite_terminal_bundle(sandbox, |bundle| {
        let artifact = bundle
            .artifacts
            .iter_mut()
            .find(|artifact| artifact.path == relative)
            .expect("artifact exists");
        artifact.digest = digest;
        bundle.after_state_digest = after_digest;
    });
}

/// Strict workspace-manifest parsing on replay: an unsupported schema, an
/// invalid content digest, or a base revision that disagrees with the ref is
/// refused even when every byte digest and the terminal claim are re-bound.
#[test]
fn terminal_workspace_manifest_tampering_fails_closed() {
    let (sandbox, _a, _b) = completed_continuation();
    let manifest_path = sandbox
        .checkpoint_dir()
        .join(WORKSPACE_MANIFEST_EVIDENCE_FILE);
    let original_manifest: WorkspaceManifestV1 =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("manifest readable"))
            .expect("manifest parses");

    // Unsupported schema.
    let mut unsupported = original_manifest.clone();
    unsupported.schema_version = "9.9.9".to_string();
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_MANIFEST_EVIDENCE_FILE,
        &serde_json::to_vec(&unsupported).unwrap(),
    );
    assert_uncertain_terminal_replay(&sandbox);

    // Invalid contentDigest.
    let mut bad_digest = original_manifest.clone();
    bad_digest.content_digest = Some("0".repeat(64));
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_MANIFEST_EVIDENCE_FILE,
        &serde_json::to_vec(&bad_digest).unwrap(),
    );
    assert_uncertain_terminal_replay(&sandbox);

    // baseRevision disagrees with the ref: re-seal the manifest and re-attest
    // the ref so the ONLY failing check is the base-revision binding.
    let ref_path = sandbox.checkpoint_dir().join(WORKSPACE_REF_EVIDENCE_FILE);
    let original_ref: WorkspaceRefV1 =
        serde_json::from_slice(&std::fs::read(&ref_path).expect("ref readable"))
            .expect("ref parses");
    let mut moved = original_manifest.clone();
    moved.base_revision = "1".repeat(40);
    let moved = moved.sealed();
    let mut reattested_ref = original_ref.clone();
    reattested_ref.content_digest = moved.compute_digest();
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_MANIFEST_EVIDENCE_FILE,
        &serde_json::to_vec(&moved).unwrap(),
    );
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_REF_EVIDENCE_FILE,
        &serde_json::to_vec(&reattested_ref).unwrap(),
    );
    assert_uncertain_terminal_replay(&sandbox);

    // Restore the exact original provenance for the ref-tampering case.
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_MANIFEST_EVIDENCE_FILE,
        &serde_json::to_vec(&original_manifest).unwrap(),
    );
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_REF_EVIDENCE_FILE,
        &serde_json::to_vec(&original_ref).unwrap(),
    );
}

/// A ref whose headRevision is not the actually acquired/pinned revision is
/// refused on replay.
#[test]
fn terminal_workspace_ref_head_mismatch_fails_closed() {
    let (sandbox, _a, _b) = completed_continuation();
    let ref_path = sandbox.checkpoint_dir().join(WORKSPACE_REF_EVIDENCE_FILE);
    let mut persisted_ref: WorkspaceRefV1 =
        serde_json::from_slice(&std::fs::read(&ref_path).expect("ref readable"))
            .expect("ref parses");
    persisted_ref.head_revision = Some("2".repeat(40));
    rewrite_evidence_artifact(
        &sandbox,
        WORKSPACE_REF_EVIDENCE_FILE,
        &serde_json::to_vec(&persisted_ref).unwrap(),
    );
    assert_uncertain_terminal_replay(&sandbox);
}

/// Wrong/missing bundle kind or path, and a missing after-state reference, are
/// refused even after the bundle and terminal claim are re-sealed.
#[test]
fn terminal_bundle_inventory_tampering_fails_closed() {
    let (sandbox, _a, _b) = completed_continuation();

    // Missing after-state reference: the after-state is rewritten and the
    // bundle's after-state digest re-bound, so only the reference check fails.
    let after_path = sandbox.checkpoint_dir().join(AFTER_STATE_FILE);
    let mut after: PortableWorkState =
        portable_state::from_json(&std::fs::read_to_string(&after_path).expect("after readable"))
            .expect("after-state imports");
    after
        .artifact_refs
        .retain(|reference| reference.uri != WORKSPACE_REF_EVIDENCE_FILE);
    portable_state::export_portable_state(&after, &after_path).expect("after-state rewritten");
    let new_after_digest = portable_state::state_digest(&after).expect("after digest");
    rewrite_terminal_bundle(&sandbox, |bundle| {
        bundle.after_state_digest = new_after_digest;
    });
    assert_uncertain_terminal_replay(&sandbox);

    // Wrong artifact kind.
    rewrite_terminal_bundle(&sandbox, |bundle| {
        bundle.artifacts[0].kind = "not-a-required-kind".to_string();
    });
    assert_uncertain_terminal_replay(&sandbox);

    // Wrong artifact path.
    rewrite_terminal_bundle(&sandbox, |bundle| {
        bundle.artifacts[0].path = "evidence/not-the-canonical-path.json".to_string();
    });
    assert_uncertain_terminal_replay(&sandbox);
}

/// A typed pre-spawn refusal still leaves a created workspace behind, so the
/// durable classification is uncertain (never laundered into known-no-effect)
/// and survives a restart without repeating the adapter.
#[test]
fn adversarial_15b_pre_spawn_failure_is_preserved_as_uncertain_across_restart() {
    let (sandbox, _a) = completed_handoff();
    let wrong_exe = std::env::current_exe()
        .expect("test exe")
        .to_string_lossy()
        .into_owned();
    let (code, first) = run_worker_b(&sandbox, &[(ENV_PROTOCOL_EXE, wrong_exe)]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(first["outcome"], "adapter-failed", "{first}");
    assert_eq!(first["adapterExecutions"], 1);
    assert_eq!(
        first["childExecutions"], 0,
        "the allowlist refusal precedes any spawn"
    );
    assert_eq!(first["effectClass"], "effect-outcome-uncertain");
    assert_eq!(first["effectOutcomeUncertain"], true);
    assert_eq!(
        first["priorFailure"]["effectClass"], "post-start-uncertain",
        "a created workspace is an effect that remains"
    );

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(second["effectClass"], "effect-outcome-uncertain");
    assert_eq!(second["effectOutcomeUncertain"], true);
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(second["priorFailure"]["childStarts"], 0);
}

/// A durable failure whose evidence is missing cannot be classified; it fails
/// closed as uncertain instead of being retried or reported as success.
#[test]
fn adversarial_15c_corrupt_failure_evidence_is_uncertain() {
    let (sandbox, _a) = completed_handoff();
    let (code, first) = run_worker_b(&sandbox, &[(ENV_WORKER_MODE, "exit-nonzero".to_string())]);
    assert_eq!(code, 3, "{first}");
    std::fs::remove_file(sandbox.checkpoint_dir().join(FAILURE_EVIDENCE_FILE))
        .expect("remove failure evidence");
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "outcome-uncertain", "{second}");
    assert_eq!(second["effectOutcomeUncertain"], true);
    assert_eq!(second["adapterExecutions"], 0);
}

/// A post-claim/pre-child failure (workspace acquisition) is finalized as
/// uncertain, never refusal-before-execution, and replay reads the durable
/// failure evidence without repeating any effect.
#[test]
fn post_claim_acquisition_failure_is_finalized_uncertain() {
    let (sandbox, _a) = completed_handoff();
    std::fs::create_dir_all(sandbox.workspaces_b()).expect("workspaces dir");
    std::fs::write(sandbox.workspaces_b().join(WORK_ID), b"obstruct").expect("obstruct workspace");
    let (code, first) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(first["outcome"], "workspace-acquisition-failed", "{first}");
    assert_eq!(first["effectClass"], "effect-outcome-uncertain", "{first}");
    assert_eq!(first["effectOutcomeUncertain"], true, "{first}");
    assert_eq!(first["childExecutions"], 0, "{first}");
    assert!(first["priorFailure"].is_object(), "{first}");
    assert_eq!(first["priorFailure"]["effectClass"], "post-start-uncertain");
    assert!(
        !remap_workspace_root(&sandbox).exists(),
        "no worktree may exist after the failed acquisition"
    );

    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let entry = claim_entry(&sandbox.source(), &claim_key_for(&handoff))
        .expect("registry readable")
        .expect("claim is durable");
    assert!(
        entry
            .proposal_id
            .as_deref()
            .is_some_and(|p| p.starts_with("outcome:failed:post-start-uncertain:")),
        "durable failure must preserve uncertainty: {:?}",
        entry.proposal_id
    );

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(second["effectOutcomeUncertain"], true, "{second}");
    assert_eq!(second["adapterExecutions"], 0);
    assert!(!remap_workspace_root(&sandbox).exists());
}

/// A failure whose evidence cannot be persisted must not be laundered into a
/// terminal known-no-effect record: the claim stays in-progress/uncertain and
/// a retry is impossible.
#[test]
fn failure_evidence_persistence_failure_stays_in_progress() {
    let (sandbox, _a) = completed_handoff();
    std::fs::create_dir_all(sandbox.checkpoint_dir().join(FAILURE_EVIDENCE_FILE))
        .expect("obstruct failure evidence");
    let (code, first) = run_worker_b(&sandbox, &[(ENV_WORKER_MODE, "exit-nonzero".to_string())]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(first["outcome"], "failure-record-uncertain", "{first}");
    assert_eq!(first["effectOutcomeUncertain"], true, "{first}");
    assert!(first["failureRecordError"].is_string(), "{first}");
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["effectOutcomeUncertain"], true, "{second}");
    assert_eq!(second["adapterExecutions"], 0);
}

/// The executing-mark step is itself post-claim: its failure is finalized with
/// durable failure evidence (no workspace or child effect) and replay performs
/// no repeated effect.
#[test]
fn post_claim_mark_failure_is_finalized() {
    let (sandbox, _a) = completed_handoff();
    let (code, first) = run_worker_b(&sandbox, &[(continuation::FAIL_MARK_ENV, "1".to_string())]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(first["outcome"], "claimed-step-failed", "{first}");
    assert_eq!(first["effectClass"], "refusal-before-execution", "{first}");
    assert_eq!(first["effectOutcomeUncertain"], false, "{first}");
    assert_eq!(first["adapterExecutions"], 0, "{first}");
    assert!(
        !remap_workspace_root(&sandbox).exists(),
        "a mark failure must not create a workspace"
    );
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let entry = claim_entry(&sandbox.source(), &claim_key_for(&handoff))
        .expect("registry readable")
        .expect("claim is durable");
    assert!(
        entry
            .proposal_id
            .as_deref()
            .is_some_and(|p| p.starts_with("outcome:failed:refusal-before-execution:0:")),
        "durable failure evidence must be recorded: {:?}",
        entry.proposal_id
    );
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(
        second["effectClass"], "refusal-before-execution",
        "{second}"
    );
    assert_eq!(second["effectOutcomeUncertain"], false, "{second}");
    assert_eq!(second["adapterExecutions"], 0);
}

/// A post-child verification failure is finalized as uncertain and replay
/// performs zero repeated effects.
#[test]
fn post_child_authority_violation_is_finalized_and_not_retried() {
    let (sandbox, _a) = completed_handoff();
    let (code, first) = run_worker_b(&sandbox, &[(ENV_WORKER_MODE, "write-extra".to_string())]);
    assert_eq!(code, 3, "{first}");
    assert_eq!(
        first["outcome"], "authority-post-effect-violation",
        "{first}"
    );
    assert_eq!(first["effectClass"], "effect-outcome-uncertain", "{first}");
    assert_eq!(first["effectOutcomeUncertain"], true, "{first}");
    assert_eq!(first["adapterExecutions"], 1);
    assert_eq!(first["childExecutions"], 1);
    assert!(first["priorFailure"].is_object(), "{first}");
    let marker_after = marker_lines(&remap_marker(&sandbox));
    assert_eq!(marker_after, 1);

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(second["effectOutcomeUncertain"], true, "{second}");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), marker_after);
}

#[test]
fn adversarial_16_replay_after_durable_completion_is_already_complete() {
    let (sandbox, _a, first) = completed_continuation();
    let handoff = parse_handoff(&sandbox.checkpoint_path());
    let key = claim_key_for(&handoff);
    let terminal_before = claim_entry(&sandbox.source(), &key)
        .expect("registry readable")
        .and_then(|entry| entry.proposal_id);
    assert_eq!(
        first["terminalEvidence"],
        json!(terminal_before.clone().unwrap())
    );
    let marker_before = marker_lines(&remap_marker(&sandbox));
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 0, "{replay}");
    assert_eq!(replay["outcome"], "already-complete");
    assert_eq!(replay["adapterExecutions"], 0);
    assert_eq!(replay["childExecutions"], 0);
    assert_eq!(marker_lines(&remap_marker(&sandbox)), marker_before);
    let terminal_after = claim_entry(&sandbox.source(), &key)
        .expect("registry readable")
        .and_then(|entry| entry.proposal_id);
    assert_eq!(
        terminal_before, terminal_after,
        "terminal evidence preserved"
    );
}
