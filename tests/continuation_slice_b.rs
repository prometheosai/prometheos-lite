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
use prometheos_lite::workflow::protocol_harness::{
    PROTOCOL_BRIDGE_CAPABILITY, PROTOCOL_HARNESS_ID, PROTOCOL_REVISION, ProtocolBridgeConfig,
    ProtocolBridgeHarness, protocol_bridge_capability,
};

mod common;

const NODE_ID: &str = "protocol-bridge-step";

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
        step_id: "step-1".to_string(),
        capability: PROTOCOL_BRIDGE_CAPABILITY.to_string(),
        args: serde_json::json!({"exe": worker_exe(), "argv": [], "input": input}),
    }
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
    assert_eq!(outcome.harness_id, PROTOCOL_HARNESS_ID);
    assert_eq!(outcome.harness_revision, PROTOCOL_REVISION);
    assert_eq!(
        runner.journal().len(),
        1,
        "exactly one governed adapter call"
    );
    let digest = outcome.evidence_entry_digest.clone();
    let checkpoint = futures::executor::block_on(harness.checkpoint(&outcome, &digest))
        .expect("checkpoint exports");
    checkpoint.verify().expect("checkpoint verifies");
    let continuation = futures::executor::block_on(harness.resume(&checkpoint, &digest))
        .expect("resume succeeds on the exact digest");
    assert_eq!(continuation.harness_id, PROTOCOL_HARNESS_ID);
    assert_eq!(continuation.harness_revision, PROTOCOL_REVISION);
    assert_eq!(continuation.portable_state_digest, digest);
}

/// Negative control: without the governed capability permit the adapter is
/// never called and the journal stays empty.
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
}
