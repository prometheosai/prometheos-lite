//! Shared test-only continuation primitives for issue #155 Slice B.
//!
//! These are the durable-claim, authority-narrowing and workspace-remap
//! mechanisms the Slice A continuation experiment (`tests/continuation_slice_a.rs`)
//! already proved. They live here as test-only code so Slice B reuses them
//! instead of reconstructing them, WITHOUT moving or editing the Slice A suite
//! (its historical evidence stays byte-for-byte where it was).
//!
//! This module is compiled only into the integration tests that declare it
//! (`#[path = "common/continuation.rs"] mod continuation;`), never into the
//! production library.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;

use prometheos_lite::workflow::AuthorityLevel;
use prometheos_lite::workflow::durable::atomic_write_json;
use prometheos_lite::workflow::evaluate::{
    LeaseConfig, ProposalRegistry, ProposalState, RegistryEntry, WorkflowFileLock,
    is_entry_stale_at, now_iso,
};
use prometheos_lite::workflow::node_runner::JournalEntryV1;
use prometheos_lite::workflow::portable_state::AuthoritySnapshot;

/// Recompute a journal entry digest the way `NodeRunner` produced it: the
/// `entryDigest` field is EMPTY while the canonical digest is computed, then
/// the digest is written into the entry. Hashing the final entry (with the
/// digest already present) would never verify.
pub fn verify_journal_entry_digest(entry: &JournalEntryV1) -> anyhow::Result<()> {
    let mut value = serde_json::to_value(entry)?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "entryDigest".to_string(),
            serde_json::Value::String(String::new()),
        );
    }
    let recomputed = prometheos_lite::workflow::soma::try_canonical_digest(&value)?;
    anyhow::ensure!(
        entry.entry_digest == recomputed,
        "journal entry digest does not verify"
    );
    Ok(())
}

/// Lock file of the shared evaluation registry (same lock domain as
/// `workflow::evaluate`).
pub const CLAIM_LOCK: &str = "proposal_registry.lock";

/// What a prospective executor learns from the durable claim entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// This process is the single winner of the claim.
    Claimed,
    /// A prior attempt recorded a terminal outcome `completed`.
    AlreadyComplete,
    /// A live-looking in-progress attempt exists; a fresh claimer cannot
    /// distinguish it from a concurrent winner.
    InProgress,
    /// A stale or ambiguous in-progress attempt exists; the safe response is
    /// to refuse, never to execute.
    OutcomeUncertain,
    /// A prior attempt recorded a terminal failure; automatic retry is
    /// refused (the failure is preserved, not laundered).
    FailedPreviously(String),
}

/// Deterministic claim key: same checkpoint bytes and step identity produce
/// the same key in every process, so a replay can never look like new work.
pub fn claim_key(checkpoint_digest: &str, step_id: &str) -> String {
    let prefix: String = checkpoint_digest.chars().take(16).collect();
    format!("continuation-{step_id}-{prefix}")
}

pub fn registry_path(repo: &Path) -> PathBuf {
    repo.join(".prometheos")
        .join("workflow")
        .join("proposal_registry.json")
}

pub fn load_registry(repo: &Path) -> anyhow::Result<ProposalRegistry> {
    let path = registry_path(repo);
    if !path.exists() {
        return Ok(ProposalRegistry::default());
    }
    let text = std::fs::read_to_string(&path).context("failed to read proposal registry")?;
    serde_json::from_str(&text).context("corrupt proposal registry")
}

pub fn save_registry(repo: &Path, registry: &ProposalRegistry) -> anyhow::Result<()> {
    atomic_write_json(&registry_path(repo), registry)
}

/// Classify an existing claim entry. The proposal id is the only field the
/// existing contract provides for binding a terminal outcome to an entry.
pub fn interpret_claim_entry(entry: &RegistryEntry) -> ClaimOutcome {
    match entry.state {
        ProposalState::ValidationComplete => ClaimOutcome::AlreadyComplete,
        ProposalState::Reserved
        | ProposalState::Generating
        | ProposalState::ProposalGenerated
        | ProposalState::Validating => {
            if let Some(p) = &entry.proposal_id {
                if p.starts_with("outcome:completed:") {
                    return ClaimOutcome::AlreadyComplete;
                }
                if let Some(rest) = p.strip_prefix("outcome:failed:") {
                    return ClaimOutcome::FailedPreviously(rest.to_string());
                }
            }
            let lease = LeaseConfig {
                stale_reservation_timeout: Duration::from_secs(120),
                generation_lease_timeout: Duration::from_secs(600),
                heartbeat_interval: Duration::from_secs(180),
                tolerated_clock_skew: Duration::from_secs(5),
            };
            match is_entry_stale_at(entry, &lease, chrono::Utc::now()) {
                Ok(true) => ClaimOutcome::OutcomeUncertain,
                Ok(false) => ClaimOutcome::InProgress,
                Err(_) => ClaimOutcome::OutcomeUncertain,
            }
        }
    }
}

/// Atomically claim execution rights under the shared registry lock. Exactly
/// one process can insert the entry; everyone else observes it and refuses.
pub fn try_claim(repo: &Path, key: &str, run_id: &str) -> anyhow::Result<ClaimOutcome> {
    let Some(_lock) = WorkflowFileLock::try_acquire(repo, CLAIM_LOCK)? else {
        return Ok(ClaimOutcome::InProgress);
    };
    let mut registry = load_registry(repo)?;
    match registry.entries.get(key) {
        None => {
            let now = now_iso();
            registry.entries.insert(
                key.to_string(),
                RegistryEntry {
                    state: ProposalState::Reserved,
                    proposal_id: None,
                    owner_run_id: run_id.to_string(),
                    lease_epoch: 1,
                    reserved_at: now.clone(),
                    updated_at: now.clone(),
                    heartbeat_at: now,
                    evidence_dir: None,
                },
            );
            save_registry(repo, &registry)?;
            Ok(ClaimOutcome::Claimed)
        }
        Some(entry) => Ok(interpret_claim_entry(entry)),
    }
}

fn fenced_entry<'a>(
    registry: &'a mut ProposalRegistry,
    key: &str,
    run_id: &str,
) -> anyhow::Result<&'a mut RegistryEntry> {
    let entry = registry
        .entries
        .get_mut(key)
        .ok_or_else(|| anyhow::anyhow!("claim entry {key:?} vanished"))?;
    anyhow::ensure!(
        entry.owner_run_id == run_id,
        "claim fence mismatch: entry owner {:?} != this run {run_id:?}",
        entry.owner_run_id
    );
    Ok(entry)
}

/// Mark the claimed entry as executing: the durable boundary immediately
/// before any adapter effect.
pub fn mark_executing(repo: &Path, key: &str, run_id: &str) -> anyhow::Result<()> {
    let Some(_lock) = WorkflowFileLock::try_acquire(repo, CLAIM_LOCK)? else {
        anyhow::bail!("registry contended while marking the step in progress");
    };
    let mut registry = load_registry(repo)?;
    let entry = fenced_entry(&mut registry, key, run_id)?;
    let now = now_iso();
    entry.state = ProposalState::Validating;
    entry.updated_at = now.clone();
    entry.heartbeat_at = now;
    save_registry(repo, &registry)
}

/// Record a durable terminal completion. Must run BEFORE publishing any
/// after-state so a later invocation observes completion and never re-runs.
pub fn record_completed(
    repo: &Path,
    key: &str,
    run_id: &str,
    outcome_digest: &str,
) -> anyhow::Result<()> {
    let Some(_lock) = WorkflowFileLock::try_acquire(repo, CLAIM_LOCK)? else {
        anyhow::bail!("registry contended while recording completion");
    };
    let mut registry = load_registry(repo)?;
    let entry = fenced_entry(&mut registry, key, run_id)?;
    let now = now_iso();
    entry.state = ProposalState::ValidationComplete;
    entry.proposal_id = Some(format!("outcome:completed:{outcome_digest}"));
    entry.updated_at = now.clone();
    entry.heartbeat_at = now;
    save_registry(repo, &registry)
}

/// Record a durable failure without laundering it into completion and
/// without making the attempt automatically reclaimable.
pub fn record_failed(repo: &Path, key: &str, run_id: &str, detail: &str) -> anyhow::Result<()> {
    let Some(_lock) = WorkflowFileLock::try_acquire(repo, CLAIM_LOCK)? else {
        anyhow::bail!("registry contended while recording failure");
    };
    let mut registry = load_registry(repo)?;
    let entry = fenced_entry(&mut registry, key, run_id)?;
    // State stays Validating: the failure is preserved, never auto-retried.
    entry.proposal_id = Some(format!("outcome:failed:{detail}"));
    let now = now_iso();
    entry.updated_at = now.clone();
    entry.heartbeat_at = now;
    save_registry(repo, &registry)
}

pub fn claim_entry(repo: &Path, key: &str) -> anyhow::Result<Option<RegistryEntry>> {
    Ok(load_registry(repo)?.entries.get(key).cloned())
}

// ---------------------------------------------------------------------------
// Lexical / filesystem-aware path containment (same policy as Slice A)
// ---------------------------------------------------------------------------

/// Lexical normalization for prefix comparison: strips Windows verbatim
/// prefixes, unifies separators, collapses duplicates, lowercases on Windows.
pub fn lexical_normalize(path: &Path) -> String {
    let s = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        let mut s = s;
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_string();
        }
        if let Some(rest) = s.strip_prefix(r"\\.\") {
            s = rest.to_string();
        }
        let mut out = String::with_capacity(s.len());
        let mut prev_sep = false;
        for raw in s.chars() {
            let c = if raw == '/' { '\\' } else { raw };
            if c == '\\' {
                if prev_sep {
                    continue;
                }
                prev_sep = true;
            } else {
                prev_sep = false;
            }
            out.push(c);
        }
        out.trim_end_matches('\\').to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let mut out = String::with_capacity(s.len());
        let mut prev_sep = false;
        for raw in s.chars() {
            if raw == '/' {
                if prev_sep {
                    continue;
                }
                prev_sep = true;
            } else {
                prev_sep = false;
            }
            out.push(raw);
        }
        out.trim_end_matches('/').to_string()
    }
}

/// Lexical absolute-path resolution of `.` and `..` WITHOUT touching the
/// filesystem. `..` traversal past the filesystem root is rejected.
pub fn lexical_resolve(p: &Path) -> anyhow::Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                out.push(comp.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    anyhow::bail!("parent traversal escapes the filesystem root");
                }
            }
            std::path::Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

/// `p` is the same path as `allowed`, or strictly inside it, after
/// normalization. Both inputs are already absolute or canonical.
pub fn path_within(p: &Path, allowed: &Path) -> bool {
    let p = lexical_normalize(p);
    let pre = lexical_normalize(allowed);
    #[cfg(windows)]
    let sep = "\\";
    #[cfg(not(windows))]
    let sep = "/";
    !pre.is_empty() && (p == pre || p.starts_with(&format!("{pre}{sep}")))
}

/// Filesystem-aware containment resolution for a remap target. Returns the
/// canonical trusted location or refuses; never creates a directory.
pub fn resolve_within_allowed(requested: &Path, allowed_prefix: &str) -> anyhow::Result<PathBuf> {
    let allowed = Path::new(allowed_prefix);
    let canon_allowed = std::fs::canonicalize(allowed)
        .map_err(|e| anyhow::anyhow!("approved remap root cannot be canonicalized: {e}"))?;
    let abs = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()?.join(requested)
    };
    let resolved = lexical_resolve(&abs)?;
    let mut existing = resolved.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if existing.exists() {
            break;
        }
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                existing = existing
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("path escapes the filesystem root"))?;
            }
            None => anyhow::bail!("path escapes the filesystem root"),
        }
    }
    let canon_existing = std::fs::canonicalize(existing).map_err(|e| {
        anyhow::anyhow!("existing ancestor of the remap root cannot be canonicalized: {e}")
    })?;
    anyhow::ensure!(
        path_within(&canon_existing, &canon_allowed),
        "existing ancestor of the remap root escapes the approved root"
    );
    let mut full = canon_existing;
    for part in tail.into_iter().rev() {
        full.push(part);
    }
    anyhow::ensure!(
        path_within(&full, &canon_allowed),
        "remap root escapes the approved root"
    );
    #[cfg(windows)]
    {
        let s = full.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(full)
}

// ---------------------------------------------------------------------------
// Equal-or-narrower authority
// ---------------------------------------------------------------------------

/// The resumed worker may hold equal or strictly narrower authority than the
/// recorded checkpoint authority — never wider.
pub fn check_authority_narrowing(
    recorded: &AuthoritySnapshot,
    resumed: &AuthoritySnapshot,
) -> anyhow::Result<()> {
    let rank = |l: AuthorityLevel| match l {
        AuthorityLevel::Review => 0,
        AuthorityLevel::Propose => 1,
        AuthorityLevel::Assist => 2,
        AuthorityLevel::Execute => 3,
    };
    anyhow::ensure!(
        rank(resumed.authority) <= rank(recorded.authority),
        "authority level widened: {:?} -> {:?}",
        recorded.authority,
        resumed.authority
    );
    for p in &resumed.allowed_paths {
        anyhow::ensure!(
            recorded.allowed_paths.iter().any(|a| a == p),
            "resumed authority widens allowed_paths: {p}"
        );
    }
    for f in &recorded.forbidden_paths {
        anyhow::ensure!(
            resumed.forbidden_paths.iter().any(|a| a == f),
            "resumed authority narrows forbidden_paths: missing {f}"
        );
    }
    anyhow::ensure!(
        !resumed.allow_dependency_changes || recorded.allow_dependency_changes,
        "resumed authority enables dependency changes not granted before"
    );
    match (resumed.max_files_changed, recorded.max_files_changed) {
        (Some(r), Some(m)) => anyhow::ensure!(
            r <= m,
            "resumed authority widens max_files_changed {m} -> {r}"
        ),
        (None, Some(m)) => {
            anyhow::bail!("resumed authority removes the finite max_files_changed ceiling {m}")
        }
        (Some(_), None) | (None, None) => {}
    }
    match (resumed.max_lines_changed, recorded.max_lines_changed) {
        (Some(r), Some(m)) => anyhow::ensure!(
            r <= m,
            "resumed authority widens max_lines_changed {m} -> {r}"
        ),
        (None, Some(m)) => {
            anyhow::bail!("resumed authority removes the finite max_lines_changed ceiling {m}")
        }
        (Some(_), None) | (None, None) => {}
    }
    anyhow::ensure!(
        resumed.policy_digest == recorded.policy_digest,
        "resumed authority carries a different policy digest"
    );
    Ok(())
}
