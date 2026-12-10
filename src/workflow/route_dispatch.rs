//! Governed route dispatch binding (issue #133, Slice B).
//!
//! Slice A resolved an eligible route before any effect and emitted a sealed
//! [`EffectiveExecutionSnapshotV1`]. Slice B connects that preflight to one
//! actual governed dispatch seam: it re-validates the resolved route against
//! the *dispatch-time* reality and then executes through the existing
//! [`HarnessDispatch`] boundary — the only adapter-effect path.
//!
//! Design rules (fail closed, no new runtime, no new authorization):
//!
//! * **The snapshot authorizes preflight, not eternity.** Trust freshness is
//!   re-checked at the injected dispatch instant, not the resolution instant.
//! * **Registry and manifest may not have moved.** The selected harness's
//!   declaration digest, published identity/revision, capability-set digest
//!   and family must match the sealed snapshot exactly.
//! * **Candidates may not have been swapped.** The candidate that the
//!   resolution selected is re-identified by value against the operator-owned
//!   set carried in the original request.
//! * **No fallback, ever.** A pinned or uniformly-selected route either
//!   executes exactly as resolved or the dispatch refuses; nothing here
//!   substitutes a different provider, model, harness or workspace.
//! * **Evidence is bound to the attempt.** The sealed [`RoutedAttemptV1`]
//!   carries the snapshot/decision/evidence/manifest digests and the exact
//!   final journal entry produced by the governed run, so a reader can bind
//!   the durable attempt to the exact route that authorized it.
//! * **Typed failures are preserved; no replay happens.** A failing effect
//!   returns [`RoutedDispatchFailure::ExecutionFailed`] with the journal
//!   state up to the failure; it is never re-executed from inside this
//!   seam, and the partial evidence is carried forward.
//!
//! Scope: bind, preflight-revalidate, dispatch, bind evidence. No Slice C
//! accounting, no provider integrations, no new dispatch machinery for
//! unrouted callers.

use serde::{Deserialize, Serialize};

use crate::workflow::execution_harness::{
    HarnessDispatch, HarnessOutcome, HarnessRegistry, HarnessStep,
};
use crate::workflow::node_runner::{JournalEntryV1, NodeRunner};
use crate::workflow::policy::LocalRestrictions;
use crate::workflow::route_resolution::{
    EffectiveExecutionSnapshotV1, RouteResolution, RouteResolutionRequest, candidate_set_digest,
    canonical_value_digest, is_hex64,
};
use crate::workflow::soma;
use crate::workflow::soma::capability::is_rfc3339_z;

pub const ROUTED_ATTEMPT_SCHEMA_VERSION: &str = "2.0.0";

/// Sealed, digest-bound record of one resolved route's attempt.
///
/// It binds the durable journal evidence of the attempt to the exact route
/// that authorized it (snapshot/decision/evidence digests, manifest digest,
/// harness revision, provider/model identity). It is produced *after* the
/// governed effect settles; it is never a pre-effect authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutedAttemptV1 {
    pub schema_version: String,
    pub snapshot_digest: String,
    pub route_evidence_digest: String,
    pub decision_digest: String,
    /// Digest of the redacted decision-evidence projection the route was
    /// sealed with. Must equal `RouteEvidenceV1::decision_evidence_digest`.
    /// `default` keeps archival v1 receipts readable; verification still
    /// requires a non-empty lower-hex sha256, so old or missing values fail.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision_evidence_digest: String,
    pub manifest_digest: String,
    /// The idempotency identity of the governed attempt (the step id).
    pub idempotency_key: String,
    pub harness_id: String,
    pub provider_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_manifest_digest: Option<String>,
    /// Governor-dispatch call count for this attempt.
    pub governed_calls: u64,
    /// Outcome class (`completed`, or refused before any effect on failure
    /// paths that still produced evidence).
    pub outcome_kind: String,
    /// The terminal journal entry of the attempt, bound by its digest. On
    /// successful completion it always exists and verifies.
    pub journal_entry: JournalEntryV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<String>,
}

impl RoutedAttemptV1 {
    fn try_sealed(mut self) -> anyhow::Result<Self> {
        self.content_digest = None;
        self.content_digest = Some(self.try_compute_digest()?);
        Ok(self)
    }

    fn try_compute_digest(&self) -> anyhow::Result<String> {
        let mut value = serde_json::to_value(self).context("routed attempt serializes")?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("contentDigest");
        }
        soma::try_canonical_digest(&value)
            .map_err(|error| anyhow::anyhow!("canonical digest failed: {error}"))
    }

    /// Fail-closed re-verification of the attempt. The journal entry digest
    /// is rebuilt from a zeroed entry and must match, and the entry's
    /// identity key must equal the attempt's idempotency key.
    pub fn verify(&self) -> anyhow::Result<()> {
        use anyhow::{bail, ensure};
        ensure!(
            self.schema_version == ROUTED_ATTEMPT_SCHEMA_VERSION,
            "unsupported routed attempt schema version {} (supported {ROUTED_ATTEMPT_SCHEMA_VERSION})",
            self.schema_version
        );
        for (label, value) in [
            ("snapshotDigest", &self.snapshot_digest),
            ("routeEvidenceDigest", &self.route_evidence_digest),
            ("decisionDigest", &self.decision_digest),
            ("decisionEvidenceDigest", &self.decision_evidence_digest),
            ("manifestDigest", &self.manifest_digest),
        ] {
            ensure!(is_hex64(value), "{label} is not a lower hex sha256 digest");
        }
        ensure!(
            is_hex64(&self.journal_entry.entry_digest),
            "journalEntry.entryDigest is not a lower hex sha256 digest"
        );
        verify_journal_entry(&self.journal_entry)?;
        ensure!(
            self.journal_entry.identity_key == self.idempotency_key,
            "journal identity key {:?} does not match attempt idempotency key {:?}",
            self.journal_entry.identity_key,
            self.idempotency_key
        );
        let expected = self.try_compute_digest()?;
        match &self.content_digest {
            Some(actual) if *actual == expected => Ok(()),
            _ => bail!("routed attempt contentDigest does not verify"),
        }
    }
}

/// The outcome of a routed dispatch: the governed harness outcome plus the
/// sealed, evidence-bound attempt record.
#[derive(Debug)]
pub struct RoutedDispatchOutcome {
    pub outcome: HarnessOutcome,
    pub attempt: RoutedAttemptV1,
    /// Wall-clock ms measured at the dispatch boundary (provenance:
    /// `measured-by-route-dispatch`, not provider-claimed).
    pub latency_ms: u64,
}

/// The failure detail of a failed governed effect: typed error, call count
/// and whatever journal state existed when it failed.
#[derive(Debug)]
pub struct ExecutionFailure {
    pub source: anyhow::Error,
    pub calls: u64,
    pub journal_entry: Option<JournalEntryV1>,
}

/// Why a routed dispatch did or did not happen.
#[derive(Debug)]
pub enum RoutedDispatchFailure {
    /// Refused before any effect. The deterministic reason; no adapter ran,
    /// no capability handler ran.
    Refused(anyhow::Error),
    /// The governed effect itself failed. The typed error is preserved, the
    /// call count and whatever journal state exists are attached, and the
    /// seam does not retry.
    ExecutionFailed(Box<ExecutionFailure>),
}

impl RoutedDispatchFailure {
    fn refused(reason: impl Into<String>) -> Self {
        RoutedDispatchFailure::Refused(anyhow::anyhow!("{}", reason.into()))
    }

    fn failed(source: anyhow::Error, calls: u64, journal_entry: Option<JournalEntryV1>) -> Self {
        RoutedDispatchFailure::ExecutionFailed(Box::new(ExecutionFailure {
            source,
            calls,
            journal_entry,
        }))
    }
}

impl std::fmt::Display for RoutedDispatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoutedDispatchFailure::Refused(error) => write!(f, "routed dispatch refused: {error}"),
            RoutedDispatchFailure::ExecutionFailed(failure) => {
                write!(f, "governed effect failed: {}", failure.source)
            }
        }
    }
}

impl std::error::Error for RoutedDispatchFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RoutedDispatchFailure::Refused(error) => Some(error.as_ref()),
            RoutedDispatchFailure::ExecutionFailed(failure) => Some(failure.source.as_ref()),
        }
    }
}

/// Inputs for one routed dispatch. Everything here is caller-held; the seam
/// re-derives what it needs to trust.
pub struct RoutedDispatchRequest<'a> {
    /// The sealed resolution from [`resolve_route`](crate::workflow::route_resolution::resolve_route).
    pub resolution: &'a RouteResolution,
    /// The original resolution inputs (route set, candidates, requirements,
    /// authority, pin, workspace). They are re-checked, not re-run.
    pub original_request: &'a RouteResolutionRequest<'a>,
    /// The governed capability registry to execute through.
    pub registry: &'a HarnessRegistry,
    /// The permit-bound governed runner.
    pub runner: &'a mut NodeRunner,
    /// The node manifest under the reviewed permit.
    pub manifest: &'a crate::workflow::node_contracts::NodeManifestV1,
    /// The local policy restrictions for the runner's gate-3 decision.
    pub local_restrictions: &'a LocalRestrictions,
    /// Known secrets for gate-7 redaction.
    pub known_secrets: Vec<String>,
    /// Trusted dispatch instant source (RFC 3339 UTC-Z), injected by the
    /// execution authority. Task-controlled arguments never reach it.
    pub clock: &'a dyn TrustedTimeSource,
    /// The governed step to execute.
    pub step: HarnessStep,
}

/// The trusted time source for the effectful dispatch boundary.
///
/// Production execution binds [`SystemTrustedTimeSource`] (the executing
/// process's own clock). Task-controlled arguments never reach this trait;
/// only the execution authority injects an implementation. Tests inject a
/// fixed source for determinism — that is the whole provenance contract.
pub trait TrustedTimeSource {
    /// RFC 3339 UTC-Z instant at the actual effectful dispatch boundary.
    fn now_rfc3339_z(&self) -> String;
}

/// Production trusted time source: the wall clock of the executing process.
pub struct SystemTrustedTimeSource;

impl TrustedTimeSource for SystemTrustedTimeSource {
    fn now_rfc3339_z(&self) -> String {
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
    }
}

/// Deterministic trusted time source for tests and test fixtures. It is not
/// a substitute for the system clock in production dispatch.
pub struct FixedTrustedTimeSource(String);

impl FixedTrustedTimeSource {
    pub fn new(now: &str) -> Self {
        Self(now.to_string())
    }
}

impl TrustedTimeSource for FixedTrustedTimeSource {
    fn now_rfc3339_z(&self) -> String {
        self.0.clone()
    }
}

pub(crate) fn verify_journal_entry(entry: &JournalEntryV1) -> anyhow::Result<()> {
    let mut clone = entry.clone();
    clone.entry_digest = String::new();
    let value = serde_json::to_value(&clone).context("journal entry serializes")?;
    let expected = soma::try_canonical_digest(&value)
        .map_err(|error| anyhow::anyhow!("journal entry canonical digest failed: {error}"))?;
    if expected != entry.entry_digest {
        anyhow::bail!("journal entry digest does not verify");
    }
    Ok(())
}

use anyhow::{Context, anyhow};

fn recompute_candidate_set_digest(
    candidates: &[crate::workflow::route_resolution::RouteCandidateV1],
) -> anyhow::Result<String> {
    candidate_set_digest(candidates)
}

/// Resolve → revalidate → dispatch → bind.
///
/// Returns [`RoutedDispatchOutcome`] on success; [`RoutedDispatchFailure`]
/// otherwise. No adapter effect happens before every check passes.
pub async fn dispatch_resolved_route(
    req: RoutedDispatchRequest<'_>,
) -> Result<RoutedDispatchOutcome, RoutedDispatchFailure> {
    // ---- Trusted dispatch instant: the execution authority's clock, never
    // a task-controlled string.
    let now = req.clock.now_rfc3339_z();
    if !is_rfc3339_z(&now) {
        return Err(RoutedDispatchFailure::refused(format!(
            "trusted clock produced {:?}, which is not a genuine RFC 3339 UTC-Z timestamp",
            now
        )));
    }
    if now.as_str() < req.resolution.snapshot.evaluated_at.as_str() {
        return Err(RoutedDispatchFailure::refused(format!(
            "trusted clock {now} precedes the snapshot's evaluatedAt {}; refusing a non-monotonic dispatch",
            req.resolution.snapshot.evaluated_at
        )));
    }

    // ---- The snapshot and its evidence are the authorization. Both must
    // verify before anything else is considered.
    req.resolution.evidence.verify().map_err(|error| {
        RoutedDispatchFailure::refused(format!("route evidence does not verify: {error}"))
    })?;
    req.resolution.snapshot.verify().map_err(|error| {
        RoutedDispatchFailure::refused(format!("execution snapshot does not verify: {error}"))
    })?;

    let snapshot: &EffectiveExecutionSnapshotV1 = &req.resolution.snapshot;

    // ---- Complete policy inputs are re-bound, not spot-checked: an altered
    // candidate, a stale-but-valid-looking set, a swapped pin or profile, a
    // broadened authority, a changed requirement or privacy class — none of
    // these can ride the sealed resolution.
    if req.original_request.route_set_id != snapshot.route_set_id {
        return Err(RoutedDispatchFailure::refused(format!(
            "route set id {:?} does not match the sealed snapshot {:?}",
            req.original_request.route_set_id, snapshot.route_set_id
        )));
    }
    // Cross-artifact binding: two independently valid digests do not prove
    // that the route evidence and the snapshot belong together.
    crate::workflow::route_resolution::verify_route_evidence_binding(
        &req.resolution.evidence,
        &req.resolution.snapshot,
    )
    .map_err(|error| {
        RoutedDispatchFailure::refused(format!(
            "route evidence and execution snapshot are not mutually bound: {error}"
        ))
    })?;

    if req.original_request.route_set_version != snapshot.route_set_version {
        return Err(RoutedDispatchFailure::refused(format!(
            "route set version {:?} does not match the sealed snapshot {:?}",
            req.original_request.route_set_version, snapshot.route_set_version
        )));
    }
    if req.original_request.profile != snapshot.profile {
        return Err(RoutedDispatchFailure::refused(format!(
            "route request policy profile {:?} does not match the sealed snapshot {:?}",
            req.original_request.profile, snapshot.profile
        )));
    }
    if req.original_request.pinned_candidate_id.map(str::to_string)
        != req.resolution.evidence.pinned_candidate_id
    {
        return Err(RoutedDispatchFailure::refused(format!(
            "route request pin {:?} does not match the sealed resolution pin {:?}",
            req.original_request.pinned_candidate_id, req.resolution.evidence.pinned_candidate_id
        )));
    }
    let requirements_digest = req
        .original_request
        .requirements
        .canonical_digest()
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!("work requirements digest failed: {error}"))
        })?;
    if requirements_digest != snapshot.requirements_digest {
        return Err(RoutedDispatchFailure::refused(
            "work requirements changed since resolution; the sealed decision does not authorize these inputs"
                .to_string(),
        ));
    }
    let authority_declared_digest = canonical_value_digest(req.original_request.authority_declared)
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!("declared authority digest failed: {error}"))
        })?;
    if authority_declared_digest != snapshot.authority_declared_digest {
        return Err(RoutedDispatchFailure::refused(
            "declared authority changed since resolution; the sealed decision does not authorize it"
                .to_string(),
        ));
    }
    let authority_effective_digest =
        canonical_value_digest(req.original_request.authority_effective).map_err(|error| {
            RoutedDispatchFailure::refused(format!("effective authority digest failed: {error}"))
        })?;
    if authority_effective_digest != snapshot.authority_effective_digest {
        return Err(RoutedDispatchFailure::refused(
            "effective authority changed since resolution; the sealed decision does not authorize it"
                .to_string(),
        ));
    }
    let candidate_set_digest = recompute_candidate_set_digest(&req.original_request.candidates)
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!(
                "route candidate set canonical digest failed: {error}"
            ))
        })?;
    if candidate_set_digest != req.resolution.evidence.candidate_set_digest {
        return Err(RoutedDispatchFailure::refused(
            "route candidate set changed since resolution (fields, membership, or ordering); the sealed decision authorizes no such input"
                .to_string(),
        ));
    }

    // ---- Registry identity: the harness must be present, sealed, and
    // exactly the declaration the snapshot attests to.
    let harness = req
        .registry
        .get(&snapshot.selected.harness_id)
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!(
                "registry no longer serves the selected harness {:?}: {error}",
                snapshot.selected.harness_id
            ))
        })?;
    let declaration = harness.declaration();
    if declaration.harness_id != snapshot.selected.harness_id {
        return Err(RoutedDispatchFailure::refused(format!(
            "registry serves {:?} for selected id {:?}",
            declaration.harness_id, snapshot.selected.harness_id
        )));
    }
    if declaration.identity.revision != snapshot.selected.harness_revision {
        return Err(RoutedDispatchFailure::refused(format!(
            "selected harness {:?} published revision {:?} does not match snapshot revision {:?}; registry may have been mutated",
            declaration.harness_id,
            declaration.identity.revision,
            snapshot.selected.harness_revision
        )));
    }
    if declaration.family.as_str() != snapshot.selected.family {
        return Err(RoutedDispatchFailure::refused(format!(
            "selected harness family {:?} does not match snapshot family {:?}",
            declaration.family.as_str(),
            snapshot.selected.family
        )));
    }
    let declaration_digest = declaration.try_compute_digest().map_err(|error| {
        RoutedDispatchFailure::refused(format!("declaration digest failure: {error}"))
    })?;
    if declaration_digest != snapshot.declaration_digest {
        return Err(RoutedDispatchFailure::refused("selected harness declaration digest does not match the snapshot; registry may have been mutated".to_string()));
    }
    let capability_set_digest = declaration
        .capabilities
        .canonical_digest()
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!("capability set digest failure: {error}"))
        })?;
    if capability_set_digest != snapshot.capability_set_digest {
        return Err(RoutedDispatchFailure::refused("selected harness capability set digest does not match the snapshot; registry may have been mutated".to_string()));
    }

    // ---- SOMA decision revalidation at the TRUSTED dispatch instant: the
    // entire operator-owned set is re-resolved with `now` as the evaluation
    // instant. A stale or ineligible candidate fails here — the resolution
    // clock time is not recycled as permission.
    let refreshed_request = RouteResolutionRequest {
        route_set_id: req.original_request.route_set_id.clone(),
        route_set_version: req.original_request.route_set_version.clone(),
        candidates: req.original_request.candidates.clone(),
        pinned_candidate_id: req.original_request.pinned_candidate_id,
        requirements: req.original_request.requirements,
        authority_declared: req.original_request.authority_declared,
        authority_effective: req.original_request.authority_effective,
        profile: req.original_request.profile,
        evaluated_at: now.clone(),
        workspace: req.original_request.workspace,
    };
    let refreshed =
        crate::workflow::route_resolution::resolve_route(&refreshed_request, req.registry)
            .map_err(|error| {
                RoutedDispatchFailure::refused(format!(
                    "route set no longer resolves at the dispatch instant: {error:#}"
                ))
            })?;
    if refreshed.snapshot.selected != snapshot.selected {
        return Err(RoutedDispatchFailure::refused(format!(
            "route set no longer resolves to the sealed selected route {:?}; the sealed decision does not authorize {:?}",
            snapshot.selected.candidate_id, refreshed.snapshot.selected.candidate_id
        )));
    }

    // Stable decision semantics must not drift between the sealed resolution
    // and the refreshed one. The full decision digest includes `evaluatedAt`,
    // so it is deliberately not compared byte-for-byte across instants; the
    // semantic digest excludes only that time-bound field. The refreshed
    // decision's audit is enforced inside `resolve_route` before it returns.
    if refreshed.evidence.evaluated_at != now {
        return Err(RoutedDispatchFailure::refused(format!(
            "refreshed decision evaluatedAt {:?} does not equal the trusted dispatch instant {now:?}",
            refreshed.evidence.evaluated_at
        )));
    }
    req.resolution
        .evidence
        .decision_evidence
        .verify()
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!(
                "sealed decision evidence does not verify: {error}"
            ))
        })?;
    refreshed
        .evidence
        .decision_evidence
        .verify()
        .map_err(|error| {
            RoutedDispatchFailure::refused(format!(
                "refreshed decision evidence does not verify: {error}"
            ))
        })?;
    if refreshed
        .evidence
        .decision_evidence
        .content_digest
        .as_deref()
        != Some(refreshed.evidence.decision_evidence_digest.as_str())
    {
        return Err(RoutedDispatchFailure::refused(
            "refreshed decision evidence digest does not match its projection".to_string(),
        ));
    }
    let sealed_evidence = &req.resolution.evidence.decision_evidence;
    let refreshed_evidence = &refreshed.evidence.decision_evidence;
    let sealed_semantic = sealed_evidence.semantic_digest().map_err(|error| {
        RoutedDispatchFailure::refused(format!("sealed semantic digest failed: {error}"))
    })?;
    let refreshed_semantic = refreshed_evidence.semantic_digest().map_err(|error| {
        RoutedDispatchFailure::refused(format!("refreshed semantic digest failed: {error}"))
    })?;
    let stable_semantics_drifted = sealed_semantic != refreshed_semantic
        || refreshed_evidence.status != sealed_evidence.status
        || refreshed_evidence.omissions != sealed_evidence.omissions
        || refreshed_evidence.capabilities_covered != sealed_evidence.capabilities_covered
        || refreshed_evidence.required_capabilities != sealed_evidence.required_capabilities
        || refreshed_evidence.optional_capabilities != sealed_evidence.optional_capabilities
        || refreshed_evidence.selected_adapters != sealed_evidence.selected_adapters
        || refreshed_evidence.declarations != sealed_evidence.declarations
        || refreshed_evidence.degradation_permitted != sealed_evidence.degradation_permitted
        || refreshed_evidence.substitution_permitted != sealed_evidence.substitution_permitted
        || refreshed_evidence.authority_declared_digest
            != sealed_evidence.authority_declared_digest
        || refreshed_evidence.authority_effective_digest
            != sealed_evidence.authority_effective_digest
        || refreshed_evidence.requirement_constraints != sealed_evidence.requirement_constraints
        || refreshed_evidence.workspace_required != sealed_evidence.workspace_required
        || refreshed_evidence.workspace_declared != sealed_evidence.workspace_declared
        || refreshed_evidence.diagnostics != sealed_evidence.diagnostics;
    if stable_semantics_drifted {
        return Err(RoutedDispatchFailure::refused(
            "refreshed decision semantics drifted from the sealed decision evidence".to_string(),
        ));
    }
    // The complete effective profile must be identical, field for field, and
    // its invocation capabilities must be exactly the claimed capabilities
    // minus the exact decision omissions.
    if refreshed.snapshot.effective_profile != snapshot.effective_profile {
        return Err(RoutedDispatchFailure::refused(
            "refreshed effective execution profile drifted from the sealed profile".to_string(),
        ));
    }
    crate::workflow::route_resolution::verify_effective_invocation_capabilities(
        &declaration.claimed_capabilities,
        &refreshed.evidence.decision_evidence.omissions,
        &refreshed.snapshot.effective_profile.effective.capabilities,
    )
    .map_err(|error| {
        RoutedDispatchFailure::refused(format!(
            "refreshed effective invocation capabilities are invalid: {error}"
        ))
    })?;
    crate::workflow::route_resolution::verify_effective_invocation_capabilities(
        &declaration.claimed_capabilities,
        &req.resolution.evidence.decision_evidence.omissions,
        &snapshot.effective_profile.effective.capabilities,
    )
    .map_err(|error| {
        RoutedDispatchFailure::refused(format!(
            "sealed effective invocation capabilities are invalid: {error}"
        ))
    })?;
    if refreshed.snapshot.requirements_digest != snapshot.requirements_digest
        || refreshed.snapshot.capability_set_digest != snapshot.capability_set_digest
        || refreshed.snapshot.declaration_digest != snapshot.declaration_digest
        || refreshed.snapshot.authority_declared_digest != snapshot.authority_declared_digest
        || refreshed.snapshot.authority_effective_digest != snapshot.authority_effective_digest
    {
        return Err(RoutedDispatchFailure::refused(
            "refreshed snapshot bindings drifted from the sealed snapshot".to_string(),
        ));
    }
    crate::workflow::route_resolution::verify_route_evidence_binding(
        &refreshed.evidence,
        &refreshed.snapshot,
    )
    .map_err(|error| {
        RoutedDispatchFailure::refused(format!(
            "refreshed route evidence and execution snapshot are not mutually bound: {error}"
        ))
    })?;

    // ---- Workspace re-verification: the route binds an exact workspace
    // manifest; the dispatch must see exactly that manifest.
    match (&req.original_request.workspace, &snapshot.workspace) {
        (None, None) => {}
        (Some(manifest), Some(evidence)) => {
            let digest = manifest.compute_digest();
            if digest != evidence.manifest_digest {
                return Err(RoutedDispatchFailure::refused(format!(
                    "workspace manifest changed since resolution (digest {digest} vs bound {})",
                    evidence.manifest_digest
                )));
            }
        }
        (None, Some(_)) => {
            return Err(RoutedDispatchFailure::refused(
                "route binds a workspace, but none was provided at dispatch".to_string(),
            ));
        }
        (Some(_), None) => {}
    }

    // ---- Step eligibility before the adapter runs.
    if !declaration
        .declared_capabilities
        .contains(&req.step.capability)
    {
        return Err(RoutedDispatchFailure::refused(format!(
            "step capability {:?} is not declared by selected harness {:?}; refusing before effects",
            req.step.capability, declaration.harness_id
        )));
    }

    // ---- Execute through the existing governed boundary.
    let dispatch_started = std::time::Instant::now();
    let mut dispatch = HarnessDispatch::new(
        harness,
        req.manifest,
        req.local_restrictions,
        req.known_secrets,
        req.runner,
    );
    let step_id = req.step.step_id.clone();
    let outcome = harness.run(req.step, &mut dispatch).await;
    let calls = dispatch.calls() as u64;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(source) => {
            let journal_entry = req.runner.journal().last().cloned();
            return Err(RoutedDispatchFailure::failed(source, calls, journal_entry));
        }
    };
    drop(dispatch);

    // ---- Bind the attempt to the durable journal evidence.
    let expected_digest = outcome.evidence_entry_digest.clone();
    let journal_entry = req
        .runner
        .journal()
        .iter()
        .rev()
        .find(|entry| entry.entry_digest == expected_digest)
        .cloned()
        .ok_or_else(|| RoutedDispatchFailure::failed(
            anyhow!(
                "governed dispatch returned evidence digest {expected_digest} but no journal entry matches it"
            ),
            calls,
            None,
        ))?;
    let manifest_value = serde_json::to_value(req.manifest).map_err(|error| {
        RoutedDispatchFailure::failed(
            anyhow::anyhow!("node manifest does not serialize: {error}"),
            calls,
            Some(journal_entry.clone()),
        )
    })?;
    let manifest_digest = soma::try_canonical_digest(&manifest_value).map_err(|error| {
        RoutedDispatchFailure::failed(
            anyhow::anyhow!("node manifest canonical digest failed: {error}"),
            calls,
            Some(journal_entry.clone()),
        )
    })?;
    let snapshot_digest = snapshot.content_digest.clone().ok_or_else(|| {
        RoutedDispatchFailure::failed(
            anyhow!("sealed snapshot is missing its contentDigest"),
            calls,
            Some(journal_entry.clone()),
        )
    })?;
    let attempt =
        RoutedAttemptV1 {
            schema_version: ROUTED_ATTEMPT_SCHEMA_VERSION.to_string(),
            snapshot_digest,
            route_evidence_digest: req.resolution.evidence.content_digest.clone().ok_or_else(
                || {
                    RoutedDispatchFailure::failed(
                        anyhow!("sealed route evidence is missing its contentDigest"),
                        calls,
                        Some(journal_entry.clone()),
                    )
                },
            )?,
            decision_digest: snapshot.decision_digest.clone(),
            decision_evidence_digest: req.resolution.evidence.decision_evidence_digest.clone(),
            manifest_digest,
            idempotency_key: step_id,
            harness_id: snapshot.selected.harness_id.clone(),
            provider_identity: snapshot.selected.provider_identity.clone(),
            model: snapshot.selected.model.clone(),
            workspace_manifest_digest: snapshot
                .workspace
                .as_ref()
                .map(|w| w.manifest_digest.clone()),
            governed_calls: calls,
            outcome_kind: "completed".to_string(),
            journal_entry,
            content_digest: None,
        }
        .try_sealed()
        .map_err(|error| RoutedDispatchFailure::failed(error, calls, None))?;

    let dispatch_latency_ms = dispatch_started.elapsed().as_millis() as u64;

    Ok(RoutedDispatchOutcome {
        outcome,
        attempt,
        latency_ms: dispatch_latency_ms,
    })
}
