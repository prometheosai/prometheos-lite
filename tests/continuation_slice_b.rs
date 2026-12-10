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
//!    exact state digest and records durable completion. A second invocation
//!    must observe `AlreadyComplete` with zero new adapter executions.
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

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use prometheos_lite::workflow::AuthorityLevel;
use prometheos_lite::workflow::artifact_integrity::sha256_hex;
use prometheos_lite::workflow::durable::atomic_write_json;
use prometheos_lite::workflow::evaluate::ProposalState;
use prometheos_lite::workflow::execution_harness::{
    ExecutionHarness, HarnessCheckpointV1, HarnessDispatch, HarnessOutcome, HarnessStep,
};
use prometheos_lite::workflow::native_harness::{
    NATIVE_HARNESS_ID, NATIVE_INSPECT_CAPABILITY, NATIVE_REVISION, NativeHarness,
    NativeInspectConfig, native_capability,
};
use prometheos_lite::workflow::node_contracts::NodeManifestV1;
use prometheos_lite::workflow::node_runner::{CapabilityRegistry, JournalEntryV1, NodeRunner};
use prometheos_lite::workflow::policy::LocalRestrictions;
use prometheos_lite::workflow::portable_state::{
    self, AuthoritySnapshot, CompatibilityMetadata, DecisionProvenance, DecisionRecord,
    DecisionStatus, ExecutionProvenance, Plan, PortableRef, PortableRefKind, PortableWorkState,
    ProvenanceKind, RepositorySnapshot, WorkIdentity, WorkStep, WorkStepStatus,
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
    ClaimOutcome, check_authority_narrowing, claim_entry, claim_key, mark_executing,
    record_completed, record_failed, resolve_within_allowed, try_claim,
    verify_journal_entry_digest,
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
    assert!(
        runner.journal().is_empty(),
        "no governed adapter call may occur before the refusal"
    );
    assert_eq!(
        dispatch.calls(),
        1,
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
const CONTINUATION_REF: &str = "refs/continuation/continuation-slice-b-tokenbucket";

const ENV_ROLE: &str = "PROMETHEOS_SLICE_B_ROLE";
const ENV_SANDBOX: &str = "PROMETHEOS_SLICE_B_SANDBOX";
const ENV_RESULT: &str = "PROMETHEOS_SLICE_B_RESULT";
const ENV_CHECKPOINT: &str = "PROMETHEOS_SLICE_B_CHECKPOINT";
const ENV_CHECKPOINT_DIR: &str = "PROMETHEOS_SLICE_B_CHECKPOINT_DIR";
const ENV_SOURCE: &str = "PROMETHEOS_SLICE_B_SOURCE";
const ENV_REMAP_ROOT: &str = "PROMETHEOS_SLICE_B_WORKSPACES";
const ENV_MARKER: &str = "PROMETHEOS_SLICE_B_MARKER";
const ENV_RESUME_AUTHORITY: &str = "PROMETHEOS_SLICE_B_RESUME_AUTHORITY_JSON";
const ENV_CRASH_AFTER_CLAIM: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_CLAIM";
const ENV_CRASH_AFTER_MARK: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_MARK";
const ENV_CRASH_AFTER_ADAPTER: &str = "PROMETHEOS_SLICE_B_CRASH_AFTER_ADAPTER";
const ENV_WORKER_MODE: &str = "PROMETHEOS_SLICE_B_PROTOCOL_MODE";
const ROLE_A: &str = "worker-a";
const ROLE_B: &str = "worker-b";

fn fixture_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_ROOT)
}

fn marker_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// A marker location whose parent directory outlives the test body.
fn fresh_marker() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("marker tempdir");
    let path = dir.path().join("effects.log");
    (dir, path)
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

fn build_portable_state(
    base_revision: &str,
    artifact_digest: &str,
    native_output_digest: &str,
    native_outcome: &HarnessOutcome,
    journal_entry: &JournalEntryV1,
    worktree_root: &Path,
) -> PortableWorkState {
    let t = FIXED_TIME.to_string();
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
            local_path: Some(worktree_root.to_string_lossy().into_owned()),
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
        authority: AuthoritySnapshot {
            authority: AuthorityLevel::Execute,
            allowed_paths: vec![INSPECTED_FILE.to_string()],
            forbidden_paths: vec![
                "Cargo.toml".to_string(),
                "Cargo.lock".to_string(),
                ".github/".to_string(),
            ],
            allow_dependency_changes: false,
            max_files_changed: Some(0),
            max_lines_changed: Some(0),
            policy_digest: Some(sha256_hex(b"lite.continuation.slice-b.policy.v1")),
        },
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
        &worktree_root,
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
    marker: PathBuf,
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
        marker: PathBuf::from(var(ENV_MARKER)?),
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

fn refusal(mut result: Value, outcome: &str, diagnostics: Vec<String>) -> (i32, Value) {
    result["outcome"] = json!(outcome);
    result["effectClass"] = json!("refusal-before-execution");
    result["effectOutcomeUncertain"] = json!(false);
    result["adapterExecutions"] = json!(0);
    result["childExecutions"] = json!(0);
    result["diagnostics"] = json!(diagnostics);
    (3, result)
}

async fn worker_b_main() -> anyhow::Result<(i32, Value)> {
    let inputs = worker_b_inputs()?;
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
        "stepClaim": "unclaimed",
        "terminalEvidence": null,
        "compatibility": null,
        "negotiatedEffectClasses": null,
        "coveredCapabilities": null,
        "invocationPermit": null,
        "resumeAuthority": "equal",
        "protocolCheckpointDigest": null,
        "continuationDigest": null,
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

    // ---- 5. SPEC 007 compatibility for THIS protocol declaration. ----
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
    let authority_profile: AuthorityProfile =
        serde_json::from_str(r#"{"executionClass":"deterministic","mutation":"explicit"}"#)?;
    let decision = match resolve(&NegotiationInputs {
        id: "continuation-slice-b-resume".to_string(),
        requirements: &requirements,
        capabilities: &declaration.capabilities,
        authority_declared: &authority_profile,
        authority_effective: &authority_profile,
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
    result["coveredCapabilities"] = json!(decision.capabilities_covered);
    result["invocationPermit"] = json!(PROTOCOL_BRIDGE_CAPABILITY);
    if decision.status != CompatDecisionStatus::Compatible {
        let codes: Vec<String> = decision
            .diagnostics
            .iter()
            .map(|d| format!("{} {}", d.code, d.message))
            .collect();
        return Ok(refusal(result, "incompatible-harness", codes));
    }

    // ---- 6. Authority may only narrow. ----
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

    // ---- 7. Remap authorization is resolved (nothing created) BEFORE the
    // durable claim, so an unapproved remap consumes no execution right. ----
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

    // ---- 8. Durable claim BEFORE any adapter effect. ----
    let key = claim_key(&handoff.checkpoint_digest, STEP2);
    match try_claim(&inputs.source, &key, &run_id)? {
        ClaimOutcome::AlreadyComplete => {
            result["outcome"] = json!("already-complete");
            result["stepClaim"] = json!("already-complete");
            result["effectClass"] = json!("durable-completed");
            result["effectOutcomeUncertain"] = json!(false);
            result["adapterExecutions"] = json!(0);
            result["childExecutions"] = json!(0);
            result["workspaceCreated"] = json!(false);
            let terminal = claim_entry(&inputs.source, &key)?.and_then(|entry| entry.proposal_id);
            result["terminalEvidence"] = json!(terminal);
            return Ok((0, result));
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
            result["outcome"] = json!("failed-previously");
            result["stepClaim"] = json!("failed-previously");
            result["effectClass"] = json!("effect-outcome-uncertain");
            result["effectOutcomeUncertain"] = json!(true);
            result["diagnostics"] = json!([format!("prior attempt recorded failure: {detail}")]);
            return Ok((3, result));
        }
        ClaimOutcome::Claimed => {
            result["stepClaim"] = json!("claimed");
            if std::env::var(ENV_CRASH_AFTER_CLAIM).as_deref() == Ok("1") {
                // Claim is durable (Reserved), the executing mark is not.
                std::process::exit(42);
            }
            mark_executing(&inputs.source, &key, &run_id)?;
        }
    }
    if std::env::var(ENV_CRASH_AFTER_MARK).as_deref() == Ok("1") {
        // Executing mark is durable, the adapter has not run.
        std::process::exit(44);
    }

    // ---- 9. Recreate the authorized workspace environment. ----
    std::fs::create_dir_all(&resolved_remap)?;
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
        parent_dir: resolved_remap.clone(),
        source_repo: inputs.source.clone(),
    };
    let acquired = WorkspaceAdapter::acquire(&adapter, &manifest_b)?;
    anyhow::ensure!(
        acquired.revision == handoff.workspace_remap.allowed_head_revision,
        "resumed workspace revision {} != pinned {}",
        acquired.revision,
        handoff.workspace_remap.allowed_head_revision
    );
    acquired.ensure_writable()?;
    WorkspaceAdapter::validate(&adapter, &acquired)?;
    let worktree_root = acquired.root.clone();
    match std::fs::canonicalize(&worktree_root) {
        Ok(canonical) if continuation::path_within(&canonical, &resolved_remap) => {}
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
            return Ok(refusal(
                result,
                "workspace-remap-escape",
                vec!["created workspace escapes the approved root; it was removed".to_string()],
            ));
        }
    }
    result["workspaceCreated"] = json!(true);
    result["workspaceRoot"] = json!(worktree_root.to_string_lossy());
    result["workspaceRevision"] = json!(acquired.revision);
    result["workspaceManifestDigest"] = json!(manifest_b.compute_digest());

    // ---- 10. The durable artifact must be intact in the fresh workspace. ----
    let workspace_file = std::fs::read(worktree_root.join(INSPECTED_FILE))?;
    if sha256_hex(&workspace_file) != artifact_digest {
        return Ok(refusal(
            result,
            "artifact-mismatch",
            vec!["fresh workspace does not carry the recorded artifact bytes".to_string()],
        ));
    }

    // ---- 11. Execute the pending step through the REAL protocol adapter. ----
    let protocol_harness = ProtocolBridgeHarness::new();
    let node_manifest = node_manifest(PROTOCOL_NODE_ID);
    let local_restrictions = restrictions();
    let mut registry = CapabilityRegistry::new();
    registry.declare(
        PROTOCOL_BRIDGE_CAPABILITY,
        protocol_bridge_capability(config(), worktree_root.clone()),
    );
    let mut runner = NodeRunner::new(
        registry,
        common::permit_for(&[PROTOCOL_NODE_ID], &[PROTOCOL_BRIDGE_CAPABILITY]),
    );
    let pending_step = HarnessStep {
        step_id: STEP2.to_string(),
        capability: PROTOCOL_BRIDGE_CAPABILITY.to_string(),
        args: json!({
            "exe": worker_exe(),
            "argv": [],
            "input": {
                "mode": inputs.worker_mode.clone(),
                "payload": artifact_digest.clone(),
                "marker": inputs.marker.to_string_lossy(),
            }
        }),
    };
    let marker_before = marker_lines(&inputs.marker);
    let (run_result, adapter_executions) = {
        let mut dispatch = HarnessDispatch::new(
            &protocol_harness,
            &node_manifest,
            &local_restrictions,
            vec![],
            &mut runner,
        );
        let outcome = protocol_harness.run(pending_step, &mut dispatch).await;
        (outcome, dispatch.calls())
    };
    let child_executions = marker_lines(&inputs.marker).saturating_sub(marker_before);
    result["adapterExecutions"] = json!(adapter_executions);
    result["childExecutions"] = json!(child_executions);
    let outcome = match run_result {
        Ok(outcome) => outcome,
        Err(error) => {
            record_failed(&inputs.source, &key, &run_id, "adapter-error")?;
            result["outcome"] = json!("adapter-failed");
            // Only a started child can have produced an uncertain effect. An
            // empty journal alone proves nothing; the marker does.
            result["effectClass"] = json!(if child_executions > 0 {
                "child-executed-response-rejected"
            } else {
                "refusal-before-execution"
            });
            result["effectOutcomeUncertain"] = json!(child_executions > 0);
            result["diagnostics"] = json!([format!("{error:#}")]);
            let terminal = claim_entry(&inputs.source, &key)?.and_then(|entry| entry.proposal_id);
            result["terminalEvidence"] = json!(terminal);
            return Ok((3, result));
        }
    };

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
    result["protocolCheckpointDigest"] = json!(protocol_checkpoint.content_digest);
    result["continuationDigest"] = json!(continuation.portable_state_digest);

    // ---- 14. Durable completion. ----
    record_completed(
        &inputs.source,
        &key,
        &run_id,
        &outcome.evidence_entry_digest,
    )?;
    let terminal = claim_entry(&inputs.source, &key)?.and_then(|entry| entry.proposal_id);
    result["terminalEvidence"] = json!(terminal);
    result["outcome"] = json!("completed");
    result["effectClass"] = json!("durable-completed");
    result["effectOutcomeUncertain"] = json!(false);
    Ok((0, result))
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
    fn marker(&self) -> PathBuf {
        self.root().join("protocol_effects.log")
    }
}

fn current_test_exe() -> PathBuf {
    std::env::current_exe().expect("current test executable")
}

fn run_child(test_name: &str, envs: &[(&str, String)]) -> Output {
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn continuation child")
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
        output.status.code(),
        Some(0),
        "worker A failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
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
        (ENV_MARKER, sandbox.marker().to_string_lossy().into_owned()),
    ];
    envs.extend(extra_env.iter().cloned());
    let output = run_child("slice_b_worker_b_child", &envs);
    let code = output.status.code().unwrap_or(-1);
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
    claim_key(&handoff.checkpoint_digest, STEP2)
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
    let marker_before = marker_lines(&sandbox.marker());
    assert_eq!(marker_before, 1, "one protocol child ran in the first B");
    let (code2, b2) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code2, 0, "second worker B: {b2}");
    assert_eq!(b2["outcome"], "already-complete", "second worker B: {b2}");
    assert_eq!(b2["stepClaim"], "already-complete");
    assert_eq!(b2["adapterExecutions"], 0);
    assert_eq!(b2["childExecutions"], 0);
    assert_eq!(b2["workspaceCreated"], false);
    assert_eq!(
        marker_lines(&sandbox.marker()),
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
    child_starts: usize,
}

async fn run_protocol_case(
    mode: &str,
    capability: &str,
    exe: Option<String>,
    marker: &Path,
) -> AdapterCaseResult {
    let root = tempfile::tempdir().expect("tempdir");
    let mut runner = runner_for(
        config(),
        root.path().to_path_buf(),
        &[PROTOCOL_BRIDGE_CAPABILITY],
    );
    let harness = ProtocolBridgeHarness::new();
    let manifest = manifest();
    let restrictions = restrictions();
    let step = HarnessStep {
        step_id: STEP_ID.to_string(),
        capability: capability.to_string(),
        args: json!({
            "exe": exe.unwrap_or_else(worker_exe),
            "argv": [],
            "input": {"mode": mode, "marker": marker.to_string_lossy()},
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
        child_starts: marker_lines(marker),
    }
}

#[tokio::test]
async fn adversarial_01_unsupported_capability_refuses_before_execution() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case("echo", "harness.native.inspect", None, &marker).await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("outside its declaration"), "{error}");
    assert_eq!(case.calls, 0, "no governed call may be issued");
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 0, "no child may start");
}

#[tokio::test]
async fn adversarial_02_wrong_executable_refuses_before_execution() {
    let (_marker_dir, marker) = fresh_marker();
    let other = std::env::current_exe()
        .expect("test exe")
        .to_string_lossy()
        .into_owned();
    let case = run_protocol_case("echo", PROTOCOL_BRIDGE_CAPABILITY, Some(other), &marker).await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("not allowlisted"), "{error}");
    assert_eq!(case.calls, 1, "the governed call was attempted");
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 0, "the executable never started");
}

#[tokio::test]
async fn adversarial_03_malformed_response_is_rejected_after_child_execution() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case("malformed", PROTOCOL_BRIDGE_CAPABILITY, None, &marker).await;
    let error = case.error.expect("must refuse");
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
        case.child_starts, 1,
        "the child DID execute; an empty journal is not proof of zero effects"
    );
}

#[tokio::test]
async fn adversarial_04_wrong_request_identity_is_rejected() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case("wrong-id", PROTOCOL_BRIDGE_CAPABILITY, None, &marker).await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("requestId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 1);
}

#[tokio::test]
async fn adversarial_05_wrong_correlation_identity_is_rejected() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case(
        "wrong-correlation",
        PROTOCOL_BRIDGE_CAPABILITY,
        None,
        &marker,
    )
    .await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("correlationId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 1);
}

#[tokio::test]
async fn adversarial_06_wrong_step_identity_is_rejected() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case("wrong-step", PROTOCOL_BRIDGE_CAPABILITY, None, &marker).await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("stepId"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 1);
}

#[tokio::test]
async fn adversarial_07_wrong_harness_revision_is_rejected() {
    let (_marker_dir, marker) = fresh_marker();
    let case = run_protocol_case("wrong-revision", PROTOCOL_BRIDGE_CAPABILITY, None, &marker).await;
    let error = case.error.expect("must refuse");
    assert!(error.contains("harnessRevision"), "{error}");
    assert_eq!(case.calls, 1);
    assert_eq!(case.journal_entries, 0);
    assert_eq!(case.child_starts, 1);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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

    let marker_before = marker_lines(&sandbox.marker());
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 0, "{replay}");
    assert_eq!(replay["outcome"], "already-complete", "{replay}");
    assert_eq!(replay["adapterExecutions"], 0);
    assert_eq!(replay["childExecutions"], 0);
    assert_eq!(replay["workspaceCreated"], false);
    assert_eq!(replay["terminalEvidence"], json!(terminal));
    assert_eq!(marker_lines(&sandbox.marker()), marker_before);
}

#[test]
fn adversarial_13_interruption_before_adapter_effect_is_uncertain() {
    let (sandbox, _a) = completed_handoff();
    // Claim is durable, the adapter has not run.
    let (code, _first) = run_worker_b(&sandbox, &[(ENV_CRASH_AFTER_MARK, "1".to_string())]);
    assert_eq!(code, 44, "crash injection must fire after the durable mark");
    assert_eq!(marker_lines(&sandbox.marker()), 0, "no adapter effect yet");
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
    assert_eq!(marker_lines(&sandbox.marker()), 0);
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
        marker_lines(&sandbox.marker()),
        1,
        "the adapter child really executed"
    );
    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "in-progress", "{second}");
    assert_eq!(second["effectClass"], "effect-outcome-uncertain");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(
        marker_lines(&sandbox.marker()),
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
    assert_eq!(first["effectClass"], "child-executed-response-rejected");
    assert_eq!(first["effectOutcomeUncertain"], true);
    let marker_after = marker_lines(&sandbox.marker());
    assert_eq!(marker_after, 1);

    let (code, second) = run_worker_b(&sandbox, &[]);
    assert_eq!(code, 3, "{second}");
    assert_eq!(second["outcome"], "failed-previously", "{second}");
    assert_eq!(second["adapterExecutions"], 0);
    assert_eq!(marker_lines(&sandbox.marker()), marker_after);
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
    let marker_before = marker_lines(&sandbox.marker());
    let (code, replay) = run_worker_b_to(&sandbox, &[], &sandbox.result_b_second());
    assert_eq!(code, 0, "{replay}");
    assert_eq!(replay["outcome"], "already-complete");
    assert_eq!(replay["adapterExecutions"], 0);
    assert_eq!(replay["childExecutions"], 0);
    assert_eq!(marker_lines(&sandbox.marker()), marker_before);
    let terminal_after = claim_entry(&sandbox.source(), &key)
        .expect("registry readable")
        .and_then(|entry| entry.proposal_id);
    assert_eq!(
        terminal_before, terminal_after,
        "terminal evidence preserved"
    );
}
