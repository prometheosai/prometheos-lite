//! Issue #155 Slice B (bounded adapter-boundary core).
//!
//! Drives the REAL `ProtocolBridgeHarness` through the generic
//! `ExecutionHarness::run` + `HarnessDispatch::call` boundary with the
//! deterministic `protocol_test_worker`, captures an actual
//! `HarnessCheckpointV1`, and resumes against the exact portable-state digest.
//!
//! This is a bounded proof of generic adapter execution. It is NOT the full
//! multi-process continuation (worker A checkpoint -> fresh workspace ->
//! worker B) and does not establish live-model or provider-to-provider
//! continuation.

use prometheos_lite::workflow::execution_harness::{
    ExecutionHarness, HarnessDispatch, HarnessStep,
};
use prometheos_lite::workflow::node_contracts::NodeManifestV1;
use prometheos_lite::workflow::node_runner::{CapabilityRegistry, NodeRunner};
use prometheos_lite::workflow::policy::LocalRestrictions;
use prometheos_lite::workflow::portable_state;
use prometheos_lite::workflow::protocol_harness::{
    PROTOCOL_BRIDGE_CAPABILITY, PROTOCOL_HARNESS_ID, PROTOCOL_REVISION, ProtocolBridgeConfig,
    ProtocolBridgeHarness, protocol_bridge_capability,
};

mod common;

const NODE_ID: &str = "protocol-bridge-step";
const STEP_ID: &str = "step-1";

fn worker_exe() -> String {
    env!("CARGO_BIN_EXE_protocol_test_worker").to_string()
}

fn manifest() -> NodeManifestV1 {
    NodeManifestV1::parse_json(
        &serde_json::json!({
            "schemaVersion": "1.0.0",
            "nodeId": NODE_ID,
            "purpose": "governed protocol bridge fixture",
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
    let entry_value = serde_json::to_value(entry).expect("journal entry serializes");
    assert_eq!(
        entry.entry_digest,
        prometheos_lite::workflow::soma::try_canonical_digest(&entry_value)
            .expect("journal entry digest recomputes"),
        "the journal entry digest verifies from its canonical content"
    );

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
