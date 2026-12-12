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
///
/// The COMPLETE validated 64-character lowercase SHA-256 digest is used. A
/// truncated prefix would let two different checkpoints collide onto one
/// durable claim and be mistaken for the same completed work.
pub fn claim_key(checkpoint_digest: &str, step_id: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        checkpoint_digest.len() == 64,
        "checkpoint digest must be a 64-character SHA-256 hex digest, got {} characters",
        checkpoint_digest.len()
    );
    anyhow::ensure!(
        checkpoint_digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "checkpoint digest must be lowercase SHA-256 hex"
    );
    anyhow::ensure!(!step_id.trim().is_empty(), "step id must not be empty");
    Ok(format!("continuation-{step_id}-{checkpoint_digest}"))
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

fn components_equal(a: std::path::Component<'_>, b: std::path::Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::path::Component;
        match (a, b) {
            (Component::Prefix(x), Component::Prefix(y)) => {
                x.as_os_str().eq_ignore_ascii_case(y.as_os_str())
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(x), Component::Normal(y)) => x.eq_ignore_ascii_case(y),
            (Component::CurDir, Component::CurDir) => true,
            (Component::ParentDir, Component::ParentDir) => true,
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Strip `prefix` from `path` with platform path semantics (case-insensitive
/// on Windows, case-sensitive elsewhere). Returns the remaining components.
fn strip_prefix_portable<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    let mut rest = path.components();
    for expected in prefix.components() {
        let actual = rest.next()?;
        if !components_equal(expected, actual) {
            return None;
        }
    }
    Some(rest.as_path())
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

/// Whether metadata describes a link-like entry: a symlink, or on Windows a
/// reparse point such as a junction. A junction must never be treated as an
/// ordinary directory: descending through one escapes the approved root.
fn is_link_like(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // FILE_ATTRIBUTE_REPARSE_POINT
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Resolve `requested` under `allowed_prefix` WITHOUT following symlinks.
///
/// Every existing component is inspected with `symlink_metadata`, so a
/// symlink is rejected even when it is dangling (`Path::exists` reports false
/// for a dangling link and a later create would follow it). The returned path
/// is the canonical existing prefix plus the still-missing tail. The tail is
/// NOT canonical and must be created through
/// [`create_and_validate_remap_root`] before it is trusted.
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

    let mut prefix = PathBuf::new();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut components = resolved.components();
    while let Some(component) = components.next() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                prefix.push(component.as_os_str());
            }
            _ => {
                let mut candidate = prefix.clone();
                candidate.push(component.as_os_str());
                match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) => {
                        if is_link_like(&meta) {
                            anyhow::bail!(
                                "remap path component is a symlink or reparse point \
                                 (including dangling): {}",
                                candidate.display()
                            );
                        }
                        prefix = candidate;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tail.push(component.as_os_str().to_os_string());
                        for rest in components {
                            tail.push(rest.as_os_str().to_os_string());
                        }
                        break;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!(
                                "cannot inspect remap path component {}",
                                candidate.display()
                            )
                        });
                    }
                }
            }
        }
    }
    let canon_prefix = std::fs::canonicalize(&prefix).with_context(|| {
        format!(
            "existing remap prefix cannot be canonicalized: {}",
            prefix.display()
        )
    })?;
    anyhow::ensure!(
        path_within(&canon_prefix, &canon_allowed),
        "existing remap prefix escapes the approved root"
    );
    let mut full = canon_prefix;
    for part in tail {
        full.push(part);
    }
    anyhow::ensure!(
        path_within(&full, &canon_allowed),
        "remap root escapes the approved root"
    );
    Ok(strip_verbatim(full))
}

/// Create every missing component of `resolved` one at a time and return the
/// canonical created root.
///
/// Creation is directory-handle-relative: on Unix through `openat`/
/// `mkdirat` with `O_NOFOLLOW`, on Windows through handles pinned with a
/// share mode that denies rename/delete. A pathname substitution of an
/// ancestor therefore cannot redirect creation outside the approved root.
/// Other platforms fail closed.
pub fn create_and_validate_remap_root(
    resolved: &Path,
    allowed_prefix: &str,
) -> anyhow::Result<PathBuf> {
    create_and_validate_remap_root_with_hook(resolved, allowed_prefix, || {})
}

/// Same as [`create_and_validate_remap_root`], with a hook invoked at the
/// exact vulnerable boundary: after the parent is pinned/opened and before the
/// first missing component is created. Tests use it to inject a deterministic
/// ancestor substitution.
pub fn create_and_validate_remap_root_with_hook<F: FnOnce()>(
    resolved: &Path,
    allowed_prefix: &str,
    hook: F,
) -> anyhow::Result<PathBuf> {
    let canon_allowed = std::fs::canonicalize(allowed_prefix)
        .map_err(|e| anyhow::anyhow!("approved remap root cannot be canonicalized: {e}"))?;
    create_components_no_follow(resolved, allowed_prefix, hook)?;
    let canonical = std::fs::canonicalize(resolved).with_context(|| {
        format!(
            "created remap root cannot be canonicalized: {}",
            resolved.display()
        )
    })?;
    anyhow::ensure!(
        path_within(&canonical, &canon_allowed),
        "created remap root is not inside the approved root"
    );
    Ok(strip_verbatim(canonical))
}

fn create_components_no_follow<F: FnOnce()>(
    resolved: &Path,
    allowed_prefix: &str,
    hook: F,
) -> anyhow::Result<()> {
    let canon_allowed = std::fs::canonicalize(allowed_prefix)
        .map_err(|e| anyhow::anyhow!("approved remap root cannot be canonicalized: {e}"))?;
    let allowed_display = strip_verbatim(canon_allowed.clone());
    let relative = strip_prefix_portable(resolved, &allowed_display)
        .or_else(|| strip_prefix_portable(resolved, &canon_allowed))
        .ok_or_else(|| anyhow::anyhow!("remap root is not lexically under the approved root"))?
        .to_path_buf();
    #[cfg(windows)]
    {
        windows_create_components(&canon_allowed, &relative, hook)
    }
    #[cfg(unix)]
    {
        unix_create_components(&canon_allowed, &relative, hook)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (canon_allowed, relative, hook);
        anyhow::bail!("no no-follow directory-creation primitive on this platform")
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt as _;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Open one component with a handle that denies rename/delete sharing and
/// never follows a reparse point.
#[cfg(windows)]
fn windows_open_pinned(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle as _;
    use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
    use winapi::um::handleapi::INVALID_HANDLE_VALUE;
    use winapi::um::winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
    use winapi::um::winnt::{FILE_SHARE_READ, FILE_SHARE_WRITE, GENERIC_READ};

    let path_wide = wide(path);
    let handle = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_READ,
            // Deliberately NO FILE_SHARE_DELETE: while this handle lives the
            // component cannot be renamed or removed.
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("cannot open remap component {}", path.display()));
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) })
}

/// Identity of a pinned handle; refuses reparse points and non-directories.
#[cfg(windows)]
fn windows_identity(file: &std::fs::File) -> anyhow::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle as _;
    use winapi::shared::ntdef::HANDLE;
    use winapi::um::fileapi::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    use winapi::um::winnt::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    let ok =
        unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, info.as_mut_ptr()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot inspect remap handle");
    }
    let info = unsafe { info.assume_init() };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        anyhow::bail!("remap path component is a reparse point (symlink or junction)");
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        anyhow::bail!("remap path component is not a directory");
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// Pin every existing component with a handle that denies rename/delete
/// sharing, then create missing components one at a time and pin each one.
/// A component that is a reparse point is refused, never followed.
#[cfg(windows)]
fn windows_create_components<F: FnOnce()>(
    root: &Path,
    relative: &Path,
    hook: F,
) -> anyhow::Result<()> {
    use winapi::um::fileapi::CreateDirectoryW;

    let mut pinned: Vec<(PathBuf, std::fs::File)> = Vec::new();
    let root_handle = windows_open_pinned(root)?;
    let _ = windows_identity(&root_handle)?;
    pinned.push((root.to_path_buf(), root_handle));
    let mut hook = Some(hook);
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("unexpected remap component {component:?}");
        };
        current.push(name);
        if std::fs::symlink_metadata(&current).is_err() {
            if let Some(run) = hook.take() {
                run();
                // Defense in depth even if pinning were bypassed: the parent
                // pathname must still resolve to the pinned directory before
                // anything is created.
                let (parent_path, parent_handle) = pinned.last().expect("root pinned");
                let fresh = windows_open_pinned(parent_path)?;
                anyhow::ensure!(
                    windows_identity(&fresh)? == windows_identity(parent_handle)?,
                    "remap parent was substituted between validation and creation"
                );
            }
            let current_wide = wide(&current);
            let created = unsafe { CreateDirectoryW(current_wide.as_ptr(), std::ptr::null_mut()) };
            if created == 0 {
                let error = std::io::Error::last_os_error();
                if !current.is_dir() {
                    return Err(error).with_context(|| {
                        format!("cannot create remap directory {}", current.display())
                    });
                }
            }
        }
        let handle = windows_open_pinned(&current)?;
        let _ = windows_identity(&handle)?;
        pinned.push((current.clone(), handle));
    }
    if let Some(run) = hook.take() {
        run();
    }
    Ok(())
}

/// Walk the relative tail with `openat`/`mkdirat` from a pinned root
/// descriptor. `O_NOFOLLOW` means a swapped component can only refuse.
#[cfg(unix)]
fn unix_create_components<F: FnOnce()>(
    root: &Path,
    relative: &Path,
    hook: F,
) -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};

    let mut directory = std::fs::File::open(root)
        .with_context(|| format!("cannot open remap root {}", root.display()))?;
    let mut hook = Some(hook);
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("unexpected remap component {component:?}");
        };
        let name_c =
            std::ffi::CString::new(name.as_bytes()).context("remap component contains NUL")?;
        let mut fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                if let Some(run) = hook.take() {
                    run();
                }
                let created =
                    unsafe { libc::mkdirat(directory.as_raw_fd(), name_c.as_ptr(), 0o755) };
                if created != 0 {
                    let create_error = std::io::Error::last_os_error();
                    if create_error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(create_error).with_context(|| {
                            format!("cannot create remap directory {}", name.to_string_lossy())
                        });
                    }
                }
                fd = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        name_c.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error()).with_context(|| {
                        format!("cannot reopen remap directory {}", name.to_string_lossy())
                    });
                }
            } else {
                return Err(error).with_context(|| {
                    format!("cannot open remap component {}", name.to_string_lossy())
                });
            }
        }
        directory = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    if let Some(run) = hook.take() {
        run();
    }
    Ok(())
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
