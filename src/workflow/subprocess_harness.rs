//! Governed subprocess execution adapter (issue #154, slice E).
//!
//! [`SubprocessHarness`] is the first real execution adapter conforming to
//! [`ExecutionHarness`]: it runs an allowlisted executable inside an
//! explicitly governed workspace and records the result as evidence. It is
//! NOT a declaration-only registry entry and NOT a mock.
//!
//! Effect discipline (no bypass around #117/#118):
//!
//! - The adapter never spawns a process itself. Its `run` invokes the
//!   declared `harness.subprocess.exec` capability through
//!   [`HarnessDispatch::call`], the only sanctioned effect path, so every
//!   subprocess execution passes the NodeRunner nine-gate pipeline
//!   (capability resolution, argument validation, authorization, retry
//!   budget, redaction, journaled evidence) before any child exists.
//! - The capability handler runs the child with an owned process-tree
//!   containment and a memory-bounded capture: on timeout, cancellation,
//!   output overflow, or normal completion the entire owned tree is
//!   terminated (grandchildren included) and the direct child is reaped
//!   before the handler returns, so no unmanaged descendants survive.
//! - Strict argument validation, an exact-match executable allowlist, a
//!   workspace-contained working directory (escapes refuse; no fallback to
//!   the process cwd), an explicit deadline, cancellation, and a hard
//!   output budget enforced on the bytes actually written (not just the
//!   bytes retained). Exceeding the budget is a typed refusal and never
//!   reports success.
//!
//! Output capture (R3.3): child stdout/stderr flow through OS pipes drained
//! concurrently into bounded in-memory buffers. No file ever touches disk,
//! so disk usage is zero by construction, pathname replacement is
//! structurally impossible, and fast writers cannot consume unbounded
//! memory: retained bytes saturate at the budget and their total is
//! counted continuously.
//!
//! Structured redaction (R3.2): the shared redaction policy — known
//! secrets first (exact replacement), then credential-shaped patterns —
//! runs on the captured stream values. The redacted values are
//! hex-encoded into the result document, so gate-7's patterns cannot
//! match the text and cannot corrupt the JSON grammar on the way to
//! durable evidence, while known secrets (including opaque ones that
//! match no pattern) never reach persisted output.
//!
//! Portable continuity (E2): the adapter owns no durable work state. Its
//! `checkpoint`/`resume` bind the harness identity + revision to a digest
//! of the canonical [`PortableWorkState`](crate::workflow::portable_state::PortableWorkState),
//! which lives outside the subprocess. Resume re-verifies the checkpoint
//! and refuses incompatible harness/revision/digest bindings.
//! Live-session resume is not claimed: continuation means re-running
//! subsequent governed steps against the same portable state.
//! Evidence correlation: every outcome carries the journaled evidence
//! digest; evidence survives adapter process termination.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt as _;

use anyhow::{Context as _, Result};

use crate::workflow::artifact_integrity::sha256_hex;
use crate::workflow::execution_harness::{
    ExecutionHarness, HARNESS_SCHEMA_VERSION, HarnessCheckpointV1, HarnessContinuation,
    HarnessDeclarationV1, HarnessDispatch, HarnessEvent, HarnessFamily, HarnessOutcome,
    HarnessStep,
};
use crate::workflow::node_runner::Capability;
use crate::workflow::redaction::Redactor;
use crate::workflow::soma::capability::{
    AdapterFamily, Identity, Locality, RuntimeCapabilitySet, SUPPORTED_CAPABILITY_SCHEMA_VERSION,
};
use crate::workflow::soma::profile::Boundaries;
use crate::workflow::workspace::ADAPTER_REVISION;

/// Implementation-owned harness id.
pub const SUBPROCESS_HARNESS_ID: &str = "lite.harness.subprocess";
/// The single declared capability (registry key + declared capability).
pub const SUBPROCESS_EXEC_CAPABILITY: &str = "harness.subprocess.exec";
/// Identity name/revision of the implementation.
pub const SUBPROCESS_IDENTITY_NAME: &str = "lite-subprocess";
pub const SUBPROCESS_REVISION: &str = "v1";

/// Poll interval for the child wait loop.
pub(crate) const POLL: Duration = Duration::from_millis(5);
/// Settle time for tree quiescence after termination / group sweeps.
#[cfg(unix)]
const SETTLE: Duration = Duration::from_millis(100);
/// Buffer retain cap per stream equals the output budget; streams are
/// counted independently and the sum enforces the total.
const DRAIN_READ_CHUNK: usize = 8192;

/// Configuration for the governed subprocess handler.
///
/// All bounds are enforced by the handler on every invocation; there is no
/// unbounded mode.
#[derive(Clone)]
pub struct SubprocessConfig {
    /// Exact-match executable allowlist (e.g. `cargo`, `rustc`). A requested
    /// `exe` must equal one of these strings; path separators are matched
    /// literally, never normalized away.
    pub allowed_executables: Vec<String>,
    /// Default invocation deadline when the step omits `timeoutMs`.
    pub default_timeout_ms: u64,
    /// Hard ceiling for any invocation deadline (1 h).
    pub max_timeout_ms: u64,
    /// Hard budget, in bytes, of stdout+stderr the child may write during
    /// one invocation. Exceeding it kills the tree and refuses.
    pub max_output_bytes: usize,
    /// Bytes of serialized arguments accepted per invocation.
    pub max_args_bytes: usize,
    /// Known secret values, redacted verbatim (before any encoding) from
    /// captured output. The caller supplies these from the same trusted
    /// source as the governed request's `known_secrets`.
    pub known_secrets: Vec<String>,
    /// Cooperative cancellation source; setting it aborts the running tree.
    pub cancel: Arc<AtomicBool>,
}

impl Default for SubprocessConfig {
    fn default() -> Self {
        Self {
            allowed_executables: vec!["cargo".to_string()],
            default_timeout_ms: 30_000,
            max_timeout_ms: 3_600_000,
            max_output_bytes: 1024 * 1024,
            max_args_bytes: 64 * 1024,
            known_secrets: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl SubprocessConfig {
    pub fn allowed_executables(mut self, executables: Vec<String>) -> Self {
        self.allowed_executables = executables;
        self
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.default_timeout_ms = timeout_ms;
        self
    }

    pub fn max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn known_secrets(mut self, known_secrets: Vec<String>) -> Self {
        self.known_secrets = known_secrets;
        self
    }

    pub fn cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }
}

/// The implementation-owned, sealed declaration for the subprocess harness.
/// Shared by [`SubprocessHarness`] and the canonical catalog inventory so
/// the two cannot diverge.
pub fn subprocess_declaration() -> HarnessDeclarationV1 {
    HarnessDeclarationV1 {
        schema_version: HARNESS_SCHEMA_VERSION.to_string(),
        harness_id: SUBPROCESS_HARNESS_ID.to_string(),
        identity: Identity {
            name: SUBPROCESS_IDENTITY_NAME.to_string(),
            revision: SUBPROCESS_REVISION.to_string(),
        },
        family: HarnessFamily::Subprocess,
        declared_capabilities: vec![SUBPROCESS_EXEC_CAPABILITY.to_string()],
        claimed_capabilities: vec![SUBPROCESS_EXEC_CAPABILITY.to_string()],
        capabilities: RuntimeCapabilitySet {
            id: "lite.harness.subprocess.caps".to_string(),
            schema_version: SUPPORTED_CAPABILITY_SCHEMA_VERSION.to_string(),
            version: SUPPORTED_CAPABILITY_SCHEMA_VERSION.to_string(),
            identity: Identity {
                name: SUBPROCESS_IDENTITY_NAME.to_string(),
                revision: SUBPROCESS_REVISION.to_string(),
            },
            declared_at: "2026-10-26T00:00:00Z".to_string(),
            spec_versions: vec![SUPPORTED_CAPABILITY_SCHEMA_VERSION.to_string()],
            adapter_families: vec![
                AdapterFamily {
                    family: "git-worktree".to_string(),
                    revision: ADAPTER_REVISION.to_string(),
                },
                AdapterFamily {
                    family: "existing-read-only".to_string(),
                    revision: ADAPTER_REVISION.to_string(),
                },
            ],
            effect_classes: vec!["process-exec".to_string()],
            workspace: Some(Boundaries {
                workspace: Some(crate::workflow::soma::profile::Boundary::Write),
                filesystem: None,
                git: None,
                process: None,
                network: None,
                secret: None,
            }),
            checkpoint_import: Some(true),
            checkpoint_export: Some(true),
            resume_support: Some(true),
            // The child output is one terminal evidence document; nothing is
            // streamed incrementally, so streaming is not claimed.
            event_streaming: Some(false),
            read_projection: Some(false),
            locality: Some(Locality::Local),
            privacy_classes: Vec::new(),
            max_structured_input: None,
            max_structured_output: None,
            budget_ceilings: None,
            evidence_attachment: Some(true),
            validation: Some(true),
            approval_escalation: Some(false),
        },
        content_digest: None,
    }
    .sealed()
}

/// The governed subprocess adapter.
///
/// The adapter itself never spawns a process: `run` invokes the declared
/// capability through the governed dispatch. The subprocess handler
/// ([`subprocess_capability`]) is registered by the caller in the
/// [`crate::workflow::node_runner::CapabilityRegistry`] alongside the
/// reviewed governance permit that authorizes it.
pub struct SubprocessHarness {
    declaration: HarnessDeclarationV1,
}

impl Default for SubprocessHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl SubprocessHarness {
    pub fn new() -> Self {
        Self {
            declaration: subprocess_declaration(),
        }
    }
}

#[async_trait::async_trait]
impl ExecutionHarness for SubprocessHarness {
    fn declaration(&self) -> &HarnessDeclarationV1 {
        &self.declaration
    }

    async fn run(
        &self,
        step: HarnessStep,
        dispatch: &mut HarnessDispatch<'_>,
    ) -> Result<HarnessOutcome> {
        // The ONLY effect path: `call` refuses capabilities outside this
        // harness's declaration before any process can exist. The governed
        // request's known secrets ride along so the handler redacts them
        // verbatim — the redaction boundary is authoritative, not config
        // folklore.
        let mut args = step.args.clone();
        if let Some(map) = args.as_object_mut() {
            map.insert(
                "knownSecrets".to_string(),
                serde_json::json!(dispatch.known_secrets()),
            );
        }
        let run_outcome = dispatch.call(&step.capability, args, &step.step_id)?;
        let output = run_outcome.output.clone();

        // The child result is machine-readable JSON produced by the handler.
        let parsed: serde_json::Value = serde_json::from_str(&output)
            .context("subprocess capability output must be a JSON result document")?;
        let exit_code = parsed.get("exitCode").and_then(serde_json::Value::as_i64);
        if exit_code != Some(0) {
            let stderr_bytes = parsed
                .get("stderrHex")
                .and_then(serde_json::Value::as_str)
                .and_then(decode_hex)
                .unwrap_or_default();
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let stderr = stderr.trim();
            let stderr_suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            };
            match exit_code {
                Some(code) => anyhow::bail!("subprocess exited with code {code}{stderr_suffix}"),
                None => anyhow::bail!("subprocess terminated by signal{stderr_suffix}"),
            }
        }

        let events = vec![
            HarnessEvent {
                sequence: 0,
                correlation_id: step.step_id.clone(),
                kind: "started".to_string(),
                detail_digest: sha256_hex(format!("{}:started", step.step_id).as_bytes()),
            },
            HarnessEvent {
                sequence: 1,
                correlation_id: step.step_id.clone(),
                kind: "completed".to_string(),
                detail_digest: sha256_hex(format!("{}:completed", step.step_id).as_bytes()),
            },
        ];
        Ok(HarnessOutcome {
            harness_id: SUBPROCESS_HARNESS_ID.to_string(),
            output,
            evidence_entry_digest: run_outcome.evidence_entry.entry_digest.clone(),
            events,
            content_digest: None,
        }
        .sealed())
    }

    async fn checkpoint(
        &self,
        _outcome: &HarnessOutcome,
        portable_state_digest: &str,
    ) -> Result<HarnessCheckpointV1> {
        // Bind this implementation to the digest of the portable work state
        // that lives in the store — process memory carries no durable truth.
        Ok(HarnessCheckpointV1 {
            schema_version: HARNESS_SCHEMA_VERSION.to_string(),
            harness_id: SUBPROCESS_HARNESS_ID.to_string(),
            harness_revision: SUBPROCESS_REVISION.to_string(),
            portable_state_digest: portable_state_digest.to_string(),
            resume_step: None,
            content_digest: None,
        }
        .sealed())
    }

    async fn resume(
        &self,
        checkpoint: &HarnessCheckpointV1,
        portable_state_digest: &str,
    ) -> Result<HarnessContinuation> {
        // Re-verify the sealed binding, then require exact identity,
        // revision, and portable-state agreement.
        checkpoint.verify()?;
        if checkpoint.harness_id != SUBPROCESS_HARNESS_ID {
            anyhow::bail!(
                "harness checkpoint was exported by {:?}, not by {SUBPROCESS_HARNESS_ID:?}",
                checkpoint.harness_id
            );
        }
        if checkpoint.harness_revision != SUBPROCESS_REVISION {
            anyhow::bail!(
                "harness checkpoint revision {:?} is incompatible with this implementation ({SUBPROCESS_REVISION:?})",
                checkpoint.harness_revision
            );
        }
        if checkpoint.portable_state_digest != portable_state_digest {
            anyhow::bail!(
                "harness checkpoint portable state digest does not match the supplied state"
            );
        }
        Ok(HarnessContinuation {
            harness_id: SUBPROCESS_HARNESS_ID.to_string(),
            harness_revision: SUBPROCESS_REVISION.to_string(),
            portable_state_digest: portable_state_digest.to_string(),
            resume_step: checkpoint.resume_step.clone(),
        })
    }
}

/// Build the governed `harness.subprocess.exec` capability for a runner's
/// registry, bound to an acquired workspace root.
///
/// The handler is `Fn` (reusable across invocations); each invocation is
/// independently bounded and validated. `workspace_root` must be the
/// GovernedWorkspace root for the work — the subprocess cwd is always this
/// root or a validated sub-directory; there is no fallback.
pub fn subprocess_capability(config: SubprocessConfig, workspace_root: PathBuf) -> Capability {
    Capability::deterministic(&["exe", "argv"], move |args| {
        run_subprocess_guarded(&config, &workspace_root, args)
    })
}

// ---------------------------------------------------------------------------
// Memory-bounded pipe capture (R3.3)
// ---------------------------------------------------------------------------

/// Drain state behind one pipe: bounded retention, total byte count.
#[derive(Clone)]
pub(crate) struct DrainState {
    pub(crate) retained: Vec<u8>,
    pub(crate) total: u64,
    pub(crate) done: bool,
}

/// A bounded in-memory drain of one child pipe.
///
/// `retain_cap` bounds retained bytes; `total` counts every byte read so
/// budget checks see the true write volume. The reader blocks on the OS
/// pipe (no file ever exists), so disk usage is zero by construction and
/// fast writers cannot allocate unbounded memory: retention saturates at
/// `retain_cap` and excess is dropped after counting.
pub(crate) fn spawn_drain<R: Read + Send + 'static>(
    mut reader: R,
    retain_cap: usize,
) -> DrainHandle {
    let state = Arc::new(Mutex::new(DrainState {
        retained: Vec::new(),
        total: 0,
        done: false,
    }));
    let thread_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        let mut chunk = vec![0u8; DRAIN_READ_CHUNK];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut state = thread_state.lock().expect("drain state");
                    state.total = state.total.saturating_add(n as u64);
                    let room = retain_cap.saturating_sub(state.retained.len());
                    if room > 0 {
                        state.retained.extend_from_slice(&chunk[..room.min(n)]);
                    }
                }
                Err(_) => break,
            }
        }
        thread_state.lock().expect("drain state").done = true;
    });
    DrainHandle {
        state,
        handle,
        joined: false,
    }
}

pub(crate) struct DrainHandle {
    state: Arc<Mutex<DrainState>>,
    handle: std::thread::JoinHandle<()>,
    joined: bool,
}

impl DrainHandle {
    /// Snapshot (retained text, total bytes, drain done).
    pub(crate) fn snapshot(&self) -> (Vec<u8>, u64, bool) {
        let state = self.state.lock().expect("drain state");
        (state.retained.clone(), state.total, state.done)
    }

    pub(crate) fn total(&self) -> u64 {
        self.state.lock().expect("drain state").total
    }

    /// Wait for EOF (all writers died with the contained tree), then
    /// return the final drain state — retained bytes, total, done. The
    /// caller must verify `done` before sealing evidence; an unfinished
    /// drain is a failure, never a silent success.
    pub(crate) fn finish(mut self) -> DrainState {
        self.joined = true;
        let started = Instant::now();
        loop {
            if self.snapshot().2 || started.elapsed() > Duration::from_millis(2000) {
                break;
            }
            std::thread::sleep(POLL);
        }
        if self.snapshot().2 {
            let _ = self.handle.join();
        }
        self.state.lock().expect("drain state").clone()
    }
}

// ---------------------------------------------------------------------------
// Process-tree containment (R1)
// ---------------------------------------------------------------------------

/// Owned process-tree containment for one child invocation (shared primitive
/// reused by the protocol-bridged harness; see slice G).
///
/// - Windows: a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
///   created before spawn and assigned to the SUSPENDED child process
///   (created with `CREATE_SUSPENDED`), which is then resumed — no
///   executable code runs before containment is installed.
/// - Unix: the child is launched in its own session via `setsid` at spawn
///   time (pre_exec), so its process group id is the child's pid; the
///   group is SIGKILLed on termination and swept on normal completion.
///
/// If containment cannot be established, the caller kills and reaps the
/// child and fails closed — never proceeds uncontained.
pub(crate) struct Containment {
    #[cfg(windows)]
    job: Option<winapi::shared::ntdef::HANDLE>,
    /// Authoritative termination state: a missing job handle is never proof
    /// of termination.
    #[cfg(windows)]
    termination_unproven: bool,
    /// Process group id once spawned (Unix only): equals the child's pid
    /// because `setsid` made it a session/group leader.
    #[cfg(unix)]
    pgid: Option<i32>,
}

/// Bounded budget for proving a Job Object has no active processes.
#[cfg(windows)]
const JOB_TERMINATION_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(windows)]
const JOB_POLL: Duration = Duration::from_millis(10);

/// Kernel wait primitive (`synchapi` is not vendored in this crate).
#[cfg(windows)]
mod win_wait {
    use winapi::shared::minwindef::DWORD;
    use winapi::shared::ntdef::HANDLE;
    pub const WAIT_OBJECT_0: DWORD = 0;
    pub const WAIT_TIMEOUT: DWORD = 258;
    unsafe extern "system" {
        pub fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: DWORD) -> DWORD;
    }
}

/// Bounded wait on a kernel handle. A timeout is an explicit failure, never a
/// silent success. Test injection can force it so the failure path is real.
#[cfg(windows)]
fn wait_handle(handle: winapi::shared::ntdef::HANDLE, timeout: Duration) -> Result<()> {
    #[cfg(test)]
    if FORCE_WAIT_TIMEOUT.with(|forced| forced.get()) {
        anyhow::bail!("forced wait timeout (test injection)");
    }
    let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
    let wait = unsafe { win_wait::WaitForSingleObject(handle, millis) };
    if wait != win_wait::WAIT_OBJECT_0 {
        anyhow::bail!("bounded wait failed or timed out (wait={wait})");
    }
    Ok(())
}

#[cfg(all(test, windows))]
std::thread_local! {
    static FORCE_WAIT_TIMEOUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FORCE_ARM_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FORCE_RESUME_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FORCE_JOB_QUERY_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, windows))]
fn force_job_query_failure(force: bool) {
    FORCE_JOB_QUERY_FAILURE.with(|cell| cell.set(force));
}

#[cfg(all(test, windows))]
fn force_wait_timeout(force: bool) {
    FORCE_WAIT_TIMEOUT.with(|cell| cell.set(force));
}

#[cfg(all(test, windows))]
fn force_arm_failure(force: bool) {
    FORCE_ARM_FAILURE.with(|cell| cell.set(force));
}

#[cfg(all(test, windows))]
fn force_resume_failure(force: bool) {
    FORCE_RESUME_FAILURE.with(|cell| cell.set(force));
}

/// Active process count of a Job Object, queried from the kernel.
#[cfg(windows)]
fn job_active_processes(job: winapi::shared::ntdef::HANDLE) -> Result<u32> {
    use winapi::um::jobapi2::QueryInformationJobObject;
    use winapi::um::winnt::{
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
    };
    #[cfg(test)]
    if FORCE_JOB_QUERY_FAILURE.with(|cell| cell.get()) {
        anyhow::bail!("forced Job Object query failure (test injection)");
    }
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            &mut info as *mut _ as *mut _,
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        anyhow::bail!(
            "cannot query Job Object accounting: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(info.ActiveProcesses)
}

/// Wait until the Job Object reports zero active processes. A timeout is a
/// failure, never a silent success.
#[cfg(windows)]
fn wait_for_job_empty(job: winapi::shared::ntdef::HANDLE, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let active = job_active_processes(job)?;
        if active == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("Job Object still has {active} active process(es) after {timeout:?}");
        }
        std::thread::sleep(JOB_POLL);
    }
}

/// Terminate a suspended child and wait (bounded) for the kernel to report it
/// exited. Returns an explicit failure on timeout; the caller preserves handle
/// ownership when termination is unconfirmed.
#[cfg(windows)]
fn terminate_process_and_wait(process: winapi::shared::ntdef::HANDLE) -> Result<()> {
    use winapi::um::processthreadsapi::TerminateProcess;
    let terminated = unsafe { TerminateProcess(process, 1) };
    if terminated == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "TerminateProcess failed; waiting for an authoritative exit"
        );
    }
    wait_handle(process, JOB_TERMINATION_TIMEOUT)
        .context("suspended child termination unconfirmed")?;
    log_order("suspended_child_terminated");
    Ok(())
}

impl Containment {
    /// Create the Windows job / arm the Unix group install hook. Called
    /// before any process is spawned.
    fn new() -> Self {
        Self {
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            termination_unproven: false,
            #[cfg(unix)]
            pgid: None,
        }
    }

    /// Windows: create and configure the job now (pre-spawn). Fails closed
    /// when the job cannot be established.
    #[cfg(windows)]
    fn create_job() -> Result<winapi::shared::ntdef::HANDLE> {
        use winapi::shared::minwindef::{DWORD, LPVOID};
        use winapi::um::handleapi::CloseHandle;
        use winapi::um::jobapi2::{CreateJobObjectW, SetInformationJobObject};
        use winapi::um::winnt::{
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation,
        };

        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null_mut()) };
        if job.is_null() {
            anyhow::bail!(
                "subprocess containment unavailable: CreateJobObjectW failed ({})",
                std::io::Error::last_os_error()
            );
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set_ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as LPVOID,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
            )
        };
        if set_ok == 0 {
            unsafe {
                CloseHandle(job);
            };
            anyhow::bail!(
                "subprocess containment unavailable: SetInformationJobObject failed ({})",
                std::io::Error::last_os_error()
            );
        }
        Ok(job)
    }

    /// Assign a suspended child to the job, then resume it. Only reached
    /// with a process that has not run any user code yet.
    #[cfg(windows)]
    fn arm(&mut self, process: winapi::shared::ntdef::HANDLE) -> Result<()> {
        use winapi::um::jobapi2::AssignProcessToJobObject;
        let job = Self::create_job()
            .with_context(|| "containment job initialization failed".to_string())?;
        #[cfg(all(test, windows))]
        if FORCE_ARM_FAILURE.with(|cell| cell.get()) {
            unsafe {
                winapi::um::handleapi::CloseHandle(job);
            }
            anyhow::bail!("forced Job Object assignment failure (test injection)");
        }
        let assigned = unsafe { AssignProcessToJobObject(job, process) };
        if assigned == 0 {
            unsafe {
                winapi::um::handleapi::CloseHandle(job);
            }
            anyhow::bail!(
                "subprocess containment unavailable: AssignProcessToJobObject failed ({})",
                std::io::Error::last_os_error()
            );
        }
        self.job = Some(job);
        Ok(())
    }

    #[cfg(unix)]
    fn arm(&mut self, child: &std::process::Child) -> Result<()> {
        self.pgid = Some(child.id() as i32);
        Ok(())
    }

    /// Terminate the entire owned tree and prove it is empty before releasing
    /// the Job Object handle. On failure the handle and the unproven state are
    /// retained: a missing handle is never treated as proof.
    fn terminate(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            std::thread::sleep(SETTLE);
            Ok(())
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job {
                let terminated = unsafe { winapi::um::jobapi2::TerminateJobObject(job, 1) };
                match wait_for_job_empty(job, JOB_TERMINATION_TIMEOUT) {
                    Ok(()) => {
                        unsafe {
                            winapi::um::handleapi::CloseHandle(job);
                        }
                        self.job = None;
                        self.termination_unproven = false;
                        if terminated == 0 {
                            tracing::warn!(
                                error = %std::io::Error::last_os_error(),
                                "TerminateJobObject failed; relying on verified exit"
                            );
                        }
                        Ok(())
                    }
                    Err(error) => {
                        self.termination_unproven = true;
                        Err(error.context("Job Object termination unproven"))
                    }
                }
            } else if self.termination_unproven {
                Err(anyhow::anyhow!(
                    "process termination remains unproven; no authoritative handle"
                ))
            } else {
                Ok(())
            }
        }
    }

    /// Terminate stragglers after normal direct-child exit, then prove the Job
    /// Object is empty before closing it.
    fn sweep_on_normal(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid.take() {
                let rc = unsafe { libc::kill(-pgid, 0) };
                if rc == 0 {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                    std::thread::sleep(SETTLE);
                }
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job {
                let mut wait = wait_for_job_empty(job, Duration::from_millis(250));
                if wait.is_err() {
                    let _ = unsafe { winapi::um::jobapi2::TerminateJobObject(job, 1) };
                    wait = wait_for_job_empty(job, JOB_TERMINATION_TIMEOUT);
                }
                match wait {
                    Ok(()) => {
                        unsafe {
                            winapi::um::handleapi::CloseHandle(job);
                        }
                        self.job = None;
                        self.termination_unproven = false;
                        Ok(())
                    }
                    Err(error) => {
                        self.termination_unproven = true;
                        Err(error.context("Job Object sweep unproven"))
                    }
                }
            } else if self.termination_unproven {
                Err(anyhow::anyhow!(
                    "process termination remains unproven; no authoritative handle"
                ))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(windows)]
impl Drop for Containment {
    fn drop(&mut self) {
        // Last-resort sweep on any forgotten path: terminate, prove empty,
        // then close (kill-on-job-close remains the final backstop).
        if let Some(job) = self.job.take() {
            let _ = unsafe { winapi::um::jobapi2::TerminateJobObject(job, 1) };
            if let Err(error) = wait_for_job_empty(job, JOB_TERMINATION_TIMEOUT) {
                tracing::error!(error = %error, "Job Object termination unproven at drop");
            }
            unsafe {
                winapi::um::handleapi::CloseHandle(job);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Child process handle (platform spawn + wait)
// ---------------------------------------------------------------------------

/// Windows AppContainer lease retained for the whole child lifetime. On other
/// platforms it is a placeholder so both spawn call sites stay uniform.
#[cfg(windows)]
pub(crate) type AppContainerLease = crate::workflow::appcontainer::AppContainerLaunchContext;
#[cfg(not(windows))]
pub(crate) struct AppContainerLease;

/// A running governed child + its tree containment (shared primitive reused
/// by the protocol-bridged harness).
pub(crate) enum SpawnedChild {
    #[cfg(unix)]
    Unix {
        child: std::process::Child,
        containment: Containment,
    },
    #[cfg(windows)]
    Windows {
        process: WinProcess,
        containment: Containment,
        /// The AppContainer context (profile, capabilities, ACL grants) is
        /// retained until the child has been terminated and reaped, then
        /// cleaned up. Dropping it early would release the profile while the
        /// child still runs under it.
        appcontainer: Option<AppContainerLease>,
    },
}

/// Parent-side writer for the child's stdin pipe (protocol bridge only).
///
/// The subprocess harness never needs this (its child stdin is NUL); the
/// protocol bridge writes one bounded request envelope and then closes the
/// write end so the worker sees EOF framing. The writer is not inheritable
/// by the child: only the pipe's read end is handed to the worker.
pub(crate) enum BridgeStdinWriter {
    #[cfg(unix)]
    Unix(std::fs::File),
    #[cfg(windows)]
    Windows(winapi::shared::ntdef::HANDLE),
}

// The stdin write end is an OS handle owned exclusively by this wrapper
// and used from exactly one thread at a time (the supervised writer
// thread). Moving it across the spawn boundary is safe: the main thread
// never touches it concurrently, and the writer thread closes it before
// exiting.
#[cfg(windows)]
unsafe impl Send for BridgeStdinWriter {}

impl BridgeStdinWriter {
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        #[cfg(unix)]
        use std::io::Write as _;
        match self {
            #[cfg(unix)]
            BridgeStdinWriter::Unix(file) => file
                .write_all(bytes)
                .map_err(|e| anyhow::anyhow!("stdin write failed: {e}")),
            #[cfg(windows)]
            BridgeStdinWriter::Windows(handle) => {
                use winapi::shared::minwindef::DWORD;
                use winapi::um::fileapi::WriteFile;
                let mut written_total = 0usize;
                while written_total < bytes.len() {
                    let mut written: DWORD = 0;
                    let ok = unsafe {
                        WriteFile(
                            *handle,
                            bytes[written_total..].as_ptr() as *const _,
                            (bytes.len() - written_total) as DWORD,
                            &mut written,
                            std::ptr::null_mut(),
                        )
                    };
                    if ok == 0 {
                        return Err(anyhow::anyhow!(
                            "stdin write failed: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                    if written == 0 {
                        anyhow::bail!("stdin write made no progress");
                    }
                    written_total += written as usize;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn close(self) {
        match self {
            #[cfg(unix)]
            BridgeStdinWriter::Unix(file) => drop(file),
            #[cfg(windows)]
            BridgeStdinWriter::Windows(handle) => unsafe {
                winapi::um::handleapi::CloseHandle(handle);
            },
        }
    }
}

#[cfg(windows)]
pub(crate) struct WinProcess {
    process: winapi::shared::ntdef::HANDLE,
}

impl SpawnedChild {
    /// Poll once: `None` = still running, `Some(exit code)` = exited.
    pub(crate) fn try_wait(&mut self) -> Option<i32> {
        #[cfg(unix)]
        {
            match self {
                SpawnedChild::Unix { child, .. } => child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| status.code().unwrap_or(-1)),
                #[cfg(windows)]
                SpawnedChild::Windows { .. } => unreachable!(),
            }
        }
        #[cfg(windows)]
        {
            match self {
                SpawnedChild::Windows { process, .. } => process.try_wait(),
                #[cfg(unix)]
                SpawnedChild::Unix { .. } => unreachable!(),
            }
        }
    }

    /// Terminate the tree (containment), reap the direct child, then release
    /// the AppContainer context: profile, capabilities and ACL grants must
    /// outlive the running child, so cleanup happens only after a proven empty
    /// Job Object.
    pub(crate) fn terminate_and_reap(&mut self) {
        match self {
            #[cfg(unix)]
            SpawnedChild::Unix { child, containment } => {
                let _ = containment.terminate();
                let _ = child.kill();
                let _ = child.wait();
            }
            #[cfg(windows)]
            SpawnedChild::Windows {
                process,
                containment,
                appcontainer,
            } => {
                let termination = containment.terminate();
                let exit = process.finish();
                log_order("child_reaped");
                finish_appcontainer(appcontainer, termination.and(exit));
            }
        }
    }

    /// Sweep descendants after normal direct-child exit.
    pub(crate) fn sweep_on_normal(&mut self) {
        match self {
            #[cfg(unix)]
            SpawnedChild::Unix { containment, .. } => {
                let _ = containment.sweep_on_normal();
            }
            #[cfg(windows)]
            SpawnedChild::Windows {
                containment,
                process,
                appcontainer,
            } => {
                let termination = containment.sweep_on_normal();
                let exit = process.finish();
                log_order("child_reaped");
                finish_appcontainer(appcontainer, termination.and(exit));
            }
        }
    }

    /// Test-only observation that the retained context reached its terminal
    /// state after the child was reaped.
    #[cfg(all(test, windows))]
    pub(crate) fn appcontainer_state(
        &self,
    ) -> Option<crate::workflow::appcontainer::LifecycleState> {
        match self {
            SpawnedChild::Windows { appcontainer, .. } => appcontainer.as_ref().map(|c| c.state()),
            #[cfg(unix)]
            SpawnedChild::Unix { .. } => None,
        }
    }
}

/// Cleanup is idempotent (`Complete` is terminal). It runs only after the Job
/// Object was proven empty; an unproven termination retains the profile for
/// durable recovery instead of deleting it.
#[cfg(windows)]
fn finish_appcontainer(appcontainer: &mut Option<AppContainerLease>, termination: Result<()>) {
    match termination {
        Ok(()) => {
            log_order("termination_verified");
            if let Some(context) = appcontainer.as_mut() {
                context.clear_termination_hold();
                if let Err(error) = context.cleanup() {
                    tracing::error!(error = %error, "AppContainer cleanup unresolved after child reap");
                }
            }
            log_order("appcontainer_cleanup");
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                "process tree termination unproven; blocking AppContainer ACL restoration"
            );
            if let Some(context) = appcontainer.as_mut() {
                context.hold_for_unproven_termination();
            }
            log_order("termination_unproven");
        }
    }
}

/// Test-only ordering trace proving ACL restoration happens after the tree is
/// proven dead. A no-op outside unit tests.
fn log_order(event: &'static str) {
    #[cfg(all(test, windows))]
    ORDER_LOG.with(|log| log.borrow_mut().push(event));
    #[cfg(not(all(test, windows)))]
    let _ = event;
}

#[cfg(all(test, windows))]
std::thread_local! {
    static ORDER_LOG: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl Drop for SpawnedChild {
    /// Last-resort ownership: a forgotten child is terminated, reaped and its
    /// AppContainer context released. Each step is idempotent.
    fn drop(&mut self) {
        self.terminate_and_reap();
    }
}

#[cfg(windows)]
impl WinProcess {
    /// Poll once: `None` = still running, `Some(exit code)` = exited.
    ///
    /// Liveness comes from a zero-time wait on the process object, not from
    /// the exit-code value: exit code 259 (`STILL_ACTIVE`) is also a legitimate
    /// exit status and must not be confused with a running process.
    fn try_wait(&self) -> Option<i32> {
        use winapi::um::processthreadsapi::GetExitCodeProcess;

        if self.process.is_null() {
            return Some(0);
        }
        let wait = unsafe { win_wait::WaitForSingleObject(self.process, 0) };
        if wait == win_wait::WAIT_TIMEOUT {
            return None;
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.process, &mut code) };
        if ok == 0 {
            return None;
        }
        Some(code as i32)
    }

    /// Wait (bounded) for the process object to signal, read its exit status,
    /// then release the handle exactly once. On timeout the handle is kept.
    fn finish(&mut self) -> Result<()> {
        use winapi::um::processthreadsapi::GetExitCodeProcess;

        if self.process.is_null() {
            return Ok(());
        }
        wait_handle(self.process, JOB_TERMINATION_TIMEOUT)
            .context("direct child did not exit within the deadline")?;
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.process, &mut code) };
        anyhow::ensure!(
            ok != 0,
            "cannot read direct child exit status: {}",
            std::io::Error::last_os_error()
        );
        unsafe {
            winapi::um::handleapi::CloseHandle(self.process);
        }
        self.process = std::ptr::null_mut();
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for WinProcess {
    fn drop(&mut self) {
        if !self.process.is_null() {
            unsafe {
                winapi::um::handleapi::CloseHandle(self.process);
            }
            self.process = std::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Windows pipe creation for the drain threads (CreatePipe is in the
// `namedpipeapi` feature, which is not vendored in this crate; a narrow
// local extern covers exactly the one call needed).
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win_pipe {
    use super::PixReader;
    use winapi::shared::minwindef::{BOOL, DWORD};
    use winapi::shared::ntdef::HANDLE;
    use winapi::um::minwinbase::SECURITY_ATTRIBUTES;

    unsafe extern "system" {
        /// Mirrors `CreatePipe`'s call shape in the Win32 API.
        pub fn CreatePipe(
            hReadPipe: *mut HANDLE,
            hWritePipe: *mut HANDLE,
            lpSecurityAttributes: *mut SECURITY_ATTRIBUTES,
            dwSize: DWORD,
        ) -> BOOL;
    }

    /// Create a real OS pipe (read end, write end). The write end is marked
    /// inheritable so the child process can inherit it; the read end is
    /// explicitly made non-inheritable so the child's execution can never
    /// block EOF on the drain thread.
    pub fn create_pipe() -> Option<(PixReader, HANDLE)> {
        use winapi::shared::minwindef::TRUE;
        use winapi::um::handleapi::{CloseHandle, SetHandleInformation};
        use winapi::um::minwinbase::SECURITY_ATTRIBUTES;
        use winapi::um::winbase::HANDLE_FLAG_INHERIT;

        let mut sa: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
        sa.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
        sa.bInheritHandle = TRUE;
        let mut read = std::ptr::null_mut();
        let mut write = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut read, &mut write, &mut sa as *mut _, 0) };
        if ok == 0 || read.is_null() || write.is_null() {
            if !read.is_null() {
                unsafe { CloseHandle(read) };
            }
            if !write.is_null() {
                unsafe { CloseHandle(write) };
            }
            return None;
        }
        // The parent never spawns children of its own from the read end;
        // keep it out of the child process entirely.
        let _ = unsafe { SetHandleInformation(read, HANDLE_FLAG_INHERIT, 0) };
        Some((PixReader::new(read), write))
    }

    /// Create a stdin pipe for the protocol bridge: (child read end,
    /// parent write end). The child read end is inheritable so
    /// CreateProcessW can hand it to the worker; the parent write end is
    /// explicitly non-inheritable so the worker can never hold a duplicate
    /// write end that would break EOF semantics.
    pub fn create_stdin_pipe() -> Option<(HANDLE, HANDLE)> {
        use winapi::shared::minwindef::TRUE;
        use winapi::um::handleapi::{CloseHandle, SetHandleInformation};
        use winapi::um::minwinbase::SECURITY_ATTRIBUTES;
        use winapi::um::winbase::HANDLE_FLAG_INHERIT;

        let mut sa: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
        sa.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
        sa.bInheritHandle = TRUE;
        let mut read = std::ptr::null_mut();
        let mut write = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut read, &mut write, &mut sa as *mut _, 0) };
        if ok == 0 || read.is_null() || write.is_null() {
            if !read.is_null() {
                unsafe { CloseHandle(read) };
            }
            if !write.is_null() {
                unsafe { CloseHandle(write) };
            }
            return None;
        }
        // Parent-only write end: never inherited by the child.
        let _ = unsafe { SetHandleInformation(write, HANDLE_FLAG_INHERIT, 0) };
        Some((read, write))
    }
}

/// Windows HANDLE-backed pipe reader for the drain threads.
#[cfg(windows)]
pub(crate) struct PixReader(winapi::shared::ntdef::HANDLE);

#[cfg(windows)]
impl PixReader {
    pub(crate) fn new(handle: winapi::shared::ntdef::HANDLE) -> Self {
        Self(handle)
    }
}

// The pipe read end is an OS handle owned exclusively by this wrapper and
// used from exactly one thread at a time (the drain thread).
#[cfg(windows)]
unsafe impl Send for PixReader {}

#[cfg(windows)]
impl std::io::Read for PixReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use winapi::shared::minwindef::DWORD;
        use winapi::um::fileapi::ReadFile;

        let mut read: DWORD = 0;
        let ok = unsafe {
            ReadFile(
                self.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as DWORD,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // Includes ERROR_BROKEN_PIPE (all writers died): that is EOF.
            return Err(std::io::Error::last_os_error());
        }
        Ok(read as usize)
    }
}

#[cfg(windows)]
impl Drop for PixReader {
    fn drop(&mut self) {
        unsafe {
            winapi::um::handleapi::CloseHandle(self.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Governed workspace binding (no fallbacks)
// ---------------------------------------------------------------------------

/// Resolve the governed workspace root or refuse. The root must exist on
/// every invocation: workspaces are ephemeral, and a missing root must
/// never silently fall back to any other directory.
///
/// Shared by the subprocess and protocol-bridged harnesses.
pub(crate) fn governed_root(workspace_root: &Path) -> Result<PathBuf> {
    if !workspace_root.is_dir() {
        anyhow::bail!(
            "governed workspace root {} is missing; refusing to fall back to another directory",
            workspace_root.display()
        );
    }
    workspace_root.canonicalize().with_context(|| {
        format!(
            "cannot canonicalize governed workspace root {}",
            workspace_root.display()
        )
    })
}

/// Resolve the child working directory inside the governed root. Relative
/// sub-directories are joined and canonicalized; the result must remain
/// within the canonical root and must exist. Anything else refuses.
///
/// Shared by the subprocess and protocol-bridged harnesses.
pub(crate) fn child_cwd(canonical_root: &Path, cwd: Option<&str>) -> Result<PathBuf> {
    let Some(cwd) = cwd else {
        return Ok(canonical_root.to_path_buf());
    };
    let requested = Path::new(cwd);
    if requested.is_absolute() {
        anyhow::bail!(
            "subprocess cwd {cwd:?} is absolute; only paths inside the governed workspace are permitted"
        );
    }
    let joined = canonical_root.join(requested);
    let resolved = joined.canonicalize().map_err(|_| {
        anyhow::anyhow!(
            "subprocess cwd {cwd:?} does not exist inside the governed workspace; refusing"
        )
    })?;
    if !resolved.starts_with(canonical_root) {
        anyhow::bail!("subprocess cwd {cwd:?} escapes the governed workspace root; refusing");
    }
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Spawn with containment
// ---------------------------------------------------------------------------

/// Pipe endpoints created for one invocation. Readers feed the drain
/// threads; writers are handed to the child and its copies are closed by
/// the parent immediately after a successful spawn so EOF is exact.
///
/// Shared by the subprocess and protocol-bridged harnesses.
#[cfg(unix)]
pub(crate) fn make_pipe() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::io::FromRawFd as _;
    let mut fds = [0i32; 2];
    // The pipe fds must carry FD_CLOEXEC: without it the child inherits the
    // PARENT-side copies (e.g. the bridge's stdin write end) across exec, so
    // the worker never sees EOF on stdin and the supervised exchange hangs
    // until the deadline. Stdio::from hand-off only dup2s the fd destined
    // for the child; sibling ends stay open in the child without CLOEXEC.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        anyhow::bail!(
            "cannot create subprocess pipe: {}",
            std::io::Error::last_os_error()
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let failed = unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC) == -1
                || libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC) == -1
        };
        if failed {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            anyhow::bail!("cannot set FD_CLOEXEC on subprocess pipe: {err}");
        }
    }
    Ok(unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    })
}

#[cfg(windows)]
pub(crate) fn make_pipe() -> Result<(PixReader, winapi::shared::ntdef::HANDLE)> {
    win_pipe::create_pipe().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot create subprocess pipe: {}",
            std::io::Error::last_os_error()
        )
    })
}

/// Spawn a contained child. `want_stdin_pipe` selects the protocol-bridge
/// stdin exchange (piped stdin with a parent-side writer) versus the
/// subprocess harness's null stdin. The containment primitive (session +
/// process group on Unix, Job Object on Windows) is shared; only the
/// stdin channel differs.
#[cfg(unix)]
pub(crate) fn spawn_contained(
    exe: &str,
    argv: &[String],
    cwd: &Path,
    stdout_w: std::fs::File,
    stderr_w: std::fs::File,
    want_stdin_pipe: bool,
    _appcontainer: Option<AppContainerLease>,
) -> Result<(SpawnedChild, Option<BridgeStdinWriter>)> {
    use std::os::unix::process::CommandExt as _;
    let (stdin_stdio, stdin_writer) = if want_stdin_pipe {
        let (stdin_r, stdin_w) = make_pipe()?;
        (
            std::process::Stdio::from(stdin_r),
            Some(BridgeStdinWriter::Unix(stdin_w)),
        )
    } else {
        (std::process::Stdio::null(), None)
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(argv)
        .current_dir(cwd)
        .stdin(stdin_stdio)
        .stdout(std::process::Stdio::from(stdout_w))
        .stderr(std::process::Stdio::from(stderr_w));
    // New session + process group: the child's pid becomes the group id so
    // the group contains every descendant (except those that re-setpgid,
    // which process-group containment fundamentally cannot govern).
    // SAFETY: `pre_exec` became an unsafe fn in Rust 1.99 (the closure
    // runs in the forked child and must maintain async-signal-safety).
    // `libc::setsid()` is async-signal-safe and touches no shared state,
    // so the call upholds the safety contract.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            anyhow::bail!("subprocess spawn failed for executable {exe:?}: {error}")
        }
    };
    let mut containment = Containment::new();
    containment.arm(&child)?;
    Ok((SpawnedChild::Unix { child, containment }, stdin_writer))
}

#[cfg(windows)]
pub(crate) fn spawn_contained(
    exe: &str,
    argv: &[String],
    cwd: &Path,
    stdout_w: winapi::shared::ntdef::HANDLE,
    stderr_w: winapi::shared::ntdef::HANDLE,
    want_stdin_pipe: bool,
    mut appcontainer: Option<AppContainerLease>,
) -> Result<(SpawnedChild, Option<BridgeStdinWriter>)> {
    use winapi::shared::ntdef::HANDLE;
    use winapi::um::fileapi::CreateFileW;
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::minwinbase::SECURITY_ATTRIBUTES;
    use winapi::um::processthreadsapi::{
        CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
        ResumeThread, UpdateProcThreadAttribute,
    };
    use winapi::um::winbase::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT, STARTF_USESTDHANDLES,
        STARTUPINFOEXW,
    };
    /// The `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` value (Win32
    /// PROC_THREAD_ATTRIBUTE_NUMBER 0x00020000 | 2); not named in winapi 0.3.
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    /// The `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` value (0x00020000 | 9).
    const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;

    // AppContainer capabilities borrow the context that is retained in
    // SpawnedChild; the pointer must stay valid until CreateProcessW returns.
    let mut capabilities = match appcontainer.as_mut() {
        Some(context) => Some(
            context
                .capabilities()
                .context("AppContainer capabilities unavailable")?,
        ),
        None => None,
    };
    let attribute_count: u32 = if capabilities.is_some() { 2 } else { 1 };

    // Child stdin: either a null device (subprocess harness — keeps the
    // child from blocking on inherited input) or a protocol pipe read end
    // (bridge harness — the parent holds the non-inheritable write end and
    // sends one bounded request). The child handle is inheritable so
    // CreateProcessW can hand it to the child; the parent's own copy is
    // closed right after a successful create, exactly as the stdout/stderr
    // write ends are.
    let (stdin_child, stdin_parent_write): (HANDLE, Option<HANDLE>) = if want_stdin_pipe {
        match win_pipe::create_stdin_pipe() {
            Some((read_handle, write_handle)) => (read_handle, Some(write_handle)),
            None => {
                unsafe {
                    CloseHandle(stdout_w);
                    CloseHandle(stderr_w);
                }
                anyhow::bail!(
                    "cannot create protocol stdin pipe: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    } else {
        let nul_name: Vec<u16> = std::ffi::OsStr::new("NUL")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut nul_sa: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
        nul_sa.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
        nul_sa.bInheritHandle = 1;
        let nul = unsafe {
            CreateFileW(
                nul_name.as_ptr(),
                0x80000000, // GENERIC_READ
                0x00000003, // FILE_SHARE_READ | FILE_SHARE_WRITE
                &mut nul_sa as *mut _,
                3,    // OPEN_EXISTING
                0x80, // FILE_ATTRIBUTE_NORMAL
                std::ptr::null_mut(),
            )
        };
        if nul.is_null() || nul == INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(stdout_w);
                CloseHandle(stderr_w);
            }
            anyhow::bail!("cannot open NUL device for subprocess stdin");
        }
        (nul, None)
    };

    // Explicit handle allowlist for the child process: exactly stdin
    // (NUL or protocol pipe read end), stdout (pipe write), stderr (pipe
    // write) — nothing else, even if the parent holds other inheritable
    // handles. The protocol parent write end is deliberately NOT listed.
    let mut size: usize = 0;
    let _ = unsafe {
        InitializeProcThreadAttributeList(
            std::ptr::null_mut(),
            attribute_count,
            0,
            &mut size as *mut _,
        )
    };
    let mut attr_bytes = vec![0u8; size];
    let attr_ok = unsafe {
        InitializeProcThreadAttributeList(
            attr_bytes.as_mut_ptr() as *mut _,
            attribute_count,
            0,
            &mut size as *mut _,
        )
    };
    if attr_ok == 0 {
        unsafe {
            CloseHandle(stdout_w);
            CloseHandle(stderr_w);
            CloseHandle(stdin_child);
            if let Some(w) = stdin_parent_write {
                CloseHandle(w);
            }
        }
        anyhow::bail!(
            "subprocess containment unavailable: InitializeProcThreadAttributeList failed ({})",
            std::io::Error::last_os_error()
        );
    }
    let inherited = [stdin_child, stdout_w, stderr_w];
    let list_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_bytes.as_mut_ptr() as *mut _,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            inherited.as_ptr() as *mut _,
            std::mem::size_of::<[HANDLE; 3]>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if list_ok == 0 {
        unsafe {
            DeleteProcThreadAttributeList(attr_bytes.as_mut_ptr() as *mut _);
            CloseHandle(stdout_w);
            CloseHandle(stderr_w);
            CloseHandle(stdin_child);
            if let Some(w) = stdin_parent_write {
                CloseHandle(w);
            }
        }
        anyhow::bail!(
            "subprocess containment unavailable: UpdateProcThreadAttribute failed ({})",
            std::io::Error::last_os_error()
        );
    }
    if let Some(capabilities) = capabilities.as_mut() {
        let caps_ok = unsafe {
            UpdateProcThreadAttribute(
                attr_bytes.as_mut_ptr() as *mut _,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                capabilities.as_mut_ptr() as *mut _,
                std::mem::size_of::<winapi::um::winnt::SECURITY_CAPABILITIES>(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if caps_ok == 0 {
            unsafe {
                DeleteProcThreadAttributeList(attr_bytes.as_mut_ptr() as *mut _);
                CloseHandle(stdout_w);
                CloseHandle(stderr_w);
                CloseHandle(stdin_child);
                if let Some(w) = stdin_parent_write {
                    CloseHandle(w);
                }
            }
            anyhow::bail!(
                "subprocess containment unavailable: UpdateProcThreadAttribute(security capabilities) failed ({})",
                std::io::Error::last_os_error()
            );
        }
    }

    let mut startup_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_ex.StartupInfo.hStdInput = stdin_child;
    startup_ex.StartupInfo.hStdOutput = stdout_w;
    startup_ex.StartupInfo.hStdError = stderr_w;
    startup_ex.lpAttributeList = attr_bytes.as_mut_ptr() as *mut _;

    let mut command_line = build_command_line(exe, argv);
    let cwd_wide: Vec<u16> = std::ffi::OsStr::new(cwd)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut process_info: winapi::um::processthreadsapi::PROCESS_INFORMATION =
        unsafe { std::mem::zeroed() };

    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            command_line.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1, // inherit handles (attribute list restricts to stdin/stdout/stderr only)
            CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null_mut(),
            cwd_wide.as_ptr(),
            &mut startup_ex as *mut STARTUPINFOEXW as *mut _,
            &mut process_info,
        )
    };
    unsafe {
        DeleteProcThreadAttributeList(attr_bytes.as_mut_ptr() as *mut _);
    };
    // CreateProcessW has consumed the attribute values; ending this borrow
    // lets the context move into SpawnedChild. The wrapper has no Drop impl,
    // so `drop` only ends the borrow.
    #[allow(clippy::drop_non_drop)]
    drop(capabilities);
    if created == 0 {
        let error = std::io::Error::last_os_error();
        if !stdin_child.is_null() {
            unsafe {
                CloseHandle(stdin_child);
            };
        }
        unsafe {
            CloseHandle(stdout_w);
            CloseHandle(stderr_w);
            if let Some(w) = stdin_parent_write {
                CloseHandle(w);
            }
        };
        anyhow::bail!("subprocess spawn failed for executable {exe:?}: {error}");
    }

    // Parent's own copies of the stdio handles can go now: the child holds
    // its inherited copies, and keeping ours open would block EOF forever.
    // The protocol stdin parent write end is the exception — it stays open
    // so the bridge can send its request, and is returned to the caller.
    unsafe {
        CloseHandle(stdout_w);
        CloseHandle(stderr_w);
        CloseHandle(stdin_child);
    }
    // Copy the (out, err) finished captures.
    let process_handle = process_info.hProcess;
    let thread_handle = process_info.hThread;
    // Parent's own write-end copies can go now: the child already holds its
    // inherited copies, and keeping ours would block EOF for our drains.
    // (The handles are also closed by process exit in the child.)
    let mut containment = Containment::new();
    // Assign the job while the child is still suspended (no code ran yet);
    // only then resume. On failure the suspended process never ran, so
    // terminate it immediately and fail closed.
    let armed = containment.arm(process_handle).is_ok();
    if !armed {
        match terminate_process_and_wait(process_handle) {
            Ok(()) => unsafe {
                CloseHandle(process_handle);
            },
            Err(error) => tracing::error!(
                error = %error,
                "preserving suspended process handle: termination unconfirmed"
            ),
        }
        unsafe {
            CloseHandle(thread_handle);
            if let Some(w) = stdin_parent_write {
                CloseHandle(w);
            }
        }
        return Err(anyhow::anyhow!(
            "subprocess containment unavailable: job assignment failed; process never ran"
        ));
    }
    #[cfg(all(test, windows))]
    let resumed = if FORCE_RESUME_FAILURE.with(|cell| cell.get()) {
        u32::MAX
    } else {
        unsafe { ResumeThread(thread_handle) }
    };
    #[cfg(not(all(test, windows)))]
    let resumed = unsafe { ResumeThread(thread_handle) };
    unsafe {
        CloseHandle(thread_handle);
    };
    if resumed == u32::MAX {
        let error = std::io::Error::last_os_error();
        // The thread is still suspended and the child never ran: terminate it
        // and wait for exit, then return. Dropping `containment` below also
        // kills the tree via JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        match terminate_process_and_wait(process_handle) {
            Ok(()) => unsafe {
                CloseHandle(process_handle);
            },
            Err(error) => tracing::error!(
                error = %error,
                "preserving suspended process handle: termination unconfirmed"
            ),
        }
        unsafe {
            if let Some(w) = stdin_parent_write {
                CloseHandle(w);
            }
        }
        anyhow::bail!("subprocess resume failed: {error}");
    }
    let stdin_writer = stdin_parent_write.map(BridgeStdinWriter::Windows);
    Ok((
        SpawnedChild::Windows {
            process: WinProcess {
                process: process_handle,
            },
            containment,
            appcontainer,
        },
        stdin_writer,
    ))
}

/// Build the Windows command line (exe + argv) with MSVC C-runtime
/// quoting. `CreateProcessW` parses the first token as the program path,
/// so space/tab/quote characters force quoting with backslash escapes.
#[cfg(windows)]
fn quote_cmd_arg(arg: &str) -> String {
    if arg.is_empty() || arg.contains([' ', '\t', '"']) {
        let mut out = String::from("\"");
        let mut backslashes = 0usize;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(backslashes + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.push_str(&"\\".repeat(backslashes));
                    backslashes = 0;
                    out.push(c);
                }
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    } else {
        arg.to_string()
    }
}

#[cfg(windows)]
fn build_command_line(exe: &str, argv: &[String]) -> Vec<u16> {
    let mut line = quote_cmd_arg(exe);
    for arg in argv {
        line.push(' ');
        line.push_str(&quote_cmd_arg(arg));
    }
    std::ffi::OsStr::new(&line)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

// ---------------------------------------------------------------------------
// Guarded handler (the capability body)
// ---------------------------------------------------------------------------

/// One governed subprocess invocation behind gates 1-4; gate 6-9 seal its
/// JSON result document.
fn run_subprocess_guarded(
    config: &SubprocessConfig,
    workspace_root: &Path,
    args: &serde_json::Value,
) -> Result<String> {
    // ---- Argument validation (fail closed, no coercion). ----
    let obj = args
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("subprocess arguments must be an object"))?;
    let total_args_bytes: usize = obj.values().map(|v| v.to_string().len()).sum();
    if total_args_bytes > config.max_args_bytes {
        anyhow::bail!(
            "subprocess arguments exceed the configured limit of {} bytes",
            config.max_args_bytes
        );
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "exe" | "argv" | "cwd" | "timeoutMs" | "knownSecrets"
        ) {
            anyhow::bail!("subprocess argument {key:?} is not supported");
        }
    }
    let exe = obj
        .get("exe")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("subprocess argument \"exe\" must be a non-empty string"))?;
    let argv: Vec<String> = obj
        .get("argv")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| {
            anyhow::anyhow!("subprocess argument \"argv\" must be an array of strings")
        })?;
    // The filter_map above silently drops non-string items; ensure length
    // equality so a non-string argv member is a refusal, not a silent drop.
    if argv.len() != obj["argv"].as_array().map(Vec::len).unwrap_or(0) {
        anyhow::bail!("subprocess argument \"argv\" must be an array of strings");
    }
    let cwd = obj
        .get("cwd")
        .map(|v| {
            v.as_str()
                .ok_or_else(|| anyhow::anyhow!("subprocess argument \"cwd\" must be a string"))
        })
        .transpose()?;
    let request_known_secrets: Vec<String> = obj
        .get("knownSecrets")
        .map(|v| {
            let arr = v.as_array().ok_or_else(|| {
                anyhow::anyhow!("subprocess argument \"knownSecrets\" must be an array of strings")
            })?;
            if arr.len() > 256 {
                anyhow::bail!("subprocess argument \"knownSecrets\" exceeds the entry limit");
            }
            let mut out = Vec::with_capacity(arr.len());
            let mut total = 0usize;
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "subprocess argument \"knownSecrets\" must be an array of strings"
                    )
                })?;
                total += s.len();
                if total > 128 * 1024 {
                    anyhow::bail!("subprocess argument \"knownSecrets\" exceeds the size limit");
                }
                out.push(s.to_string());
            }
            Ok(out)
        })
        .transpose()?
        .unwrap_or_default();
    let timeout_ms = obj
        .get("timeoutMs")
        .map(|v| {
            v.as_u64()
                .filter(|ms| *ms >= 1 && *ms <= config.max_timeout_ms)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "subprocess argument \"timeoutMs\" must be a positive number of milliseconds up to {}",
                        config.max_timeout_ms
                    )
                })
        })
        .transpose()?
        .unwrap_or(config.default_timeout_ms);

    // ---- Executable allowlist (exact match). ----
    if !config.allowed_executables.iter().any(|a| a == exe) {
        anyhow::bail!("subprocess executable {exe:?} is not allowlisted");
    }

    // ---- Workspace binding (no fallback). ----
    let canonical_root = governed_root(workspace_root)?;
    let cwd = child_cwd(&canonical_root, cwd)?;
    let cwd_path = cwd;

    // ---- Pipes + contained spawn. ----
    let (out_r, out_w) = make_pipe()?;
    let (err_r, err_w) = make_pipe()?;
    let (mut child, stdin_writer) = spawn_contained(
        exe, &argv, &cwd_path, out_w, err_w, /*want_stdin_pipe=*/ false,
        /*appcontainer=*/ None,
    )?;
    // The subprocess harness never needs a stdin channel; its child stdin
    // is NUL (spawned without a pipe).
    assert!(stdin_writer.is_none());

    let stdout_drain = spawn_drain(out_r, config.max_output_bytes);
    let stderr_drain = spawn_drain(err_r, config.max_output_bytes);

    // ---- Deadline / cancellation / budget loop. ----
    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);
    let status = loop {
        if let Some(status) = child.try_wait() {
            break status;
        }
        if config.cancel.load(Ordering::Relaxed) {
            child.terminate_and_reap();
            anyhow::bail!("subprocess cancelled");
        }
        if Instant::now() >= deadline {
            child.terminate_and_reap();
            anyhow::bail!("subprocess timed out after {timeout_ms}ms");
        }
        if stdout_drain.total() + stderr_drain.total() > config.max_output_bytes as u64 {
            child.terminate_and_reap();
            anyhow::bail!(
                "subprocess output exceeded the configured budget of {} bytes",
                config.max_output_bytes
            );
        }
        std::thread::sleep(POLL);
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    // The direct child exited: sweep any stragglers it left behind, then
    // verify capture completion BEFORE taking the evidence snapshot. Every
    // writer died with the contained tree, so EOF is guaranteed-measurable:
    // a drain that did not finish within the grace is a failure, never a
    // silent empty or partial capture.
    child.sweep_on_normal();
    let stdout_state = stdout_drain.finish();
    let stderr_state = stderr_drain.finish();
    if !stdout_state.done || !stderr_state.done {
        anyhow::bail!("subprocess output capture did not complete");
    }
    if stdout_state.total + stderr_state.total > config.max_output_bytes as u64 {
        anyhow::bail!(
            "subprocess output exceeded the configured budget of {} bytes",
            config.max_output_bytes
        );
    }

    // Structured redaction before encoding (R3.2): the shared policy —
    // known secrets verbatim first, then credential patterns — runs on the
    // captured VALUES, which are then hex-encoded into the document. Gate-7
    // patterns cannot match hex text, so the JSON grammar survives
    // redaction and only redacted data is persisted. The effective secret
    // list binds the governed request's secrets (passed through the args)
    // with the registration-time ones, so the boundary is authoritative.
    let mut secrets = config.known_secrets.clone();
    for secret in &request_known_secrets {
        if !secrets.contains(secret) {
            secrets.push(secret.clone());
        }
    }
    let redactor = Redactor::with_known_secrets(Redactor::new(), &secrets);
    let stdout_text = redactor.redact(&String::from_utf8_lossy(&stdout_state.retained));
    let stderr_text = redactor.redact(&String::from_utf8_lossy(&stderr_state.retained));
    let exit_code = Some(status);

    Ok(serde_json::json!({
        "exitCode": exit_code,
        "success": exit_code == Some(0),
        "stdoutHex": encode_hex(stdout_text.as_bytes()),
        "stderrHex": encode_hex(stderr_text.as_bytes()),
        "durationMs": duration_ms,
    })
    .to_string())
}

/// Lowercase hex encode: keeps the result document inert to the gate-7
/// credential patterns (hex digits cannot spell any trigger word, and no
/// structural quote/backslash can be consumed).
fn encode_hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 2);
    for byte in data {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Decode lowercase hex; `None` on any malformed input.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let high = hex_digit(pair[0])?;
        let low = hex_digit(pair[1])?;
        out.push(high * 16 + low);
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(all(test, windows))]
mod appcontainer_child_tests {
    use super::*;
    use crate::workflow::AuthorityLevel;
    use crate::workflow::appcontainer::{
        AppContainerLaunchContext, FsAccess, LifecycleState, authority_digest,
    };
    use crate::workflow::appcontainer_recovery::RecoveryStore;
    use crate::workflow::portable_state::AuthoritySnapshot;

    fn authority() -> AuthoritySnapshot {
        let mut snapshot = AuthoritySnapshot {
            authority: AuthorityLevel::Execute,
            allowed_paths: Vec::new(),
            forbidden_paths: Vec::new(),
            allow_dependency_changes: false,
            max_files_changed: None,
            max_lines_changed: None,
            policy_digest: None,
        };
        snapshot.policy_digest = Some(authority_digest(&snapshot));
        snapshot
    }

    /// Context rooted at `dir`; only that directory is granted, so the child
    /// reaches the probe through its current-directory handle.
    fn context(dir: &Path, recovery: &Path) -> AppContainerLaunchContext {
        let authority = authority();
        let store = RecoveryStore::open(&recovery.join("records")).expect("store");
        let mut context =
            AppContainerLaunchContext::install_with_recovery("p388-spawn", &authority, dir, store)
                .expect("context");
        context
            .grant(&authority, dir, FsAccess::Execute, false)
            .expect("traverse grant");
        context
    }

    fn profile_exists(name: &str) -> bool {
        use winapi::um::securitybaseapi::FreeSid;
        use winapi::um::userenv::{CreateAppContainerProfile, DeleteAppContainerProfile};
        let name_w: Vec<u16> = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sid = std::ptr::null_mut();
        let hr = unsafe {
            CreateAppContainerProfile(
                name_w.as_ptr(),
                name_w.as_ptr(),
                name_w.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut sid,
            )
        };
        if hr == 0 {
            unsafe {
                DeleteAppContainerProfile(name_w.as_ptr());
                FreeSid(sid);
            }
            false
        } else {
            true
        }
    }

    fn system32(name: &str) -> String {
        format!(
            "{}\\System32\\{name}",
            std::env::var("SystemRoot").expect("SystemRoot")
        )
    }

    fn wait_exit(child: &mut SpawnedChild) -> i32 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if let Some(code) = child.try_wait() {
                return code;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child did not exit within 60s; its Drop terminates the tree"
            );
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn lease_is_retained_while_the_child_runs_and_released_after_reap() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let profile = context.profile_name().to_string();
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        let argv = vec![
            "/C".to_string(),
            "ping".to_string(),
            "-n".to_string(),
            "30".to_string(),
            "127.0.0.1".to_string(),
        ];
        let (mut child, stdin) = spawn_contained(
            &system32("cmd.exe"),
            &argv,
            workspace.path(),
            out_w,
            err_w,
            false,
            Some(context),
        )
        .expect("spawn under AppContainer");
        assert!(stdin.is_none());
        let out = spawn_drain(out_r, 64 * 1024);
        let err = spawn_drain(err_r, 64 * 1024);
        assert!(
            profile_exists(&profile),
            "the profile must outlive the running child"
        );
        assert_eq!(child.appcontainer_state(), Some(LifecycleState::Active));
        child.terminate_and_reap();
        assert_eq!(child.appcontainer_state(), Some(LifecycleState::Complete));
        assert!(
            !profile_exists(&profile),
            "the profile is released only after termination and reaping"
        );
        let _ = out.finish();
        let _ = err.finish();
    }

    /// Run `exe` inside a real AppContainer whose context grants traversal on
    /// the probe directory; return its exit code and captured stderr.
    fn run_with(
        exe: &str,
        argv: &[String],
        cwd: &Path,
        context: AppContainerLaunchContext,
    ) -> (i32, String) {
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        let (mut child, _) = spawn_contained(exe, argv, cwd, out_w, err_w, false, Some(context))
            .expect("spawn under AppContainer");
        let out = spawn_drain(out_r, 64 * 1024);
        let err = spawn_drain(err_r, 64 * 1024);
        let code = wait_exit(&mut child);
        child.sweep_on_normal();
        let _ = out.finish();
        let stderr = err.finish();
        (code, String::from_utf8_lossy(&stderr.retained).to_string())
    }

    fn run_child(exe: &str, argv: &[String]) -> (i32, String) {
        let probe = tempfile::tempdir().expect("probe");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(probe.path(), recovery.path());
        run_with(exe, argv, probe.path(), context)
    }

    #[test]
    fn appcontainer_child_runs_but_cannot_read_ungranted_files() {
        let readable = tempfile::tempdir().expect("readable");
        let target = readable.path().join("target.txt");
        std::fs::write(&target, b"PR388 PROBE").expect("target");
        // The parent can read it...
        assert_eq!(std::fs::read(&target).expect("parent read"), b"PR388 PROBE");
        // ...but the AppContainer child has no SID ACE for it.
        let argv = vec![
            "PR388 PROBE".to_string(),
            target.to_string_lossy().to_string(),
        ];
        assert_ne!(
            run_child(&system32("find.exe"), &argv).0,
            0,
            "the AppContainer child cannot read a file the parent can"
        );
        // Positive control: the same child machinery executes successfully.
        let argv = vec!["/C".to_string(), "exit".to_string(), "0".to_string()];
        assert_eq!(
            run_child(&system32("cmd.exe"), &argv).0,
            0,
            "the AppContainer child runs and exits successfully"
        );
    }

    #[test]
    fn job_tree_is_proven_empty_before_appcontainer_cleanup() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        // `start /b` leaves a grandchild running after cmd exits.
        let argv = vec![
            "/C".to_string(),
            "start".to_string(),
            "/b".to_string(),
            "ping".to_string(),
            "-n".to_string(),
            "30".to_string(),
            "127.0.0.1".to_string(),
        ];
        ORDER_LOG.with(|log| log.borrow_mut().clear());
        let (mut child, _) = spawn_contained(
            &system32("cmd.exe"),
            &argv,
            workspace.path(),
            out_w,
            err_w,
            false,
            Some(context),
        )
        .expect("spawn tree");
        let out = spawn_drain(out_r, 64 * 1024);
        let err = spawn_drain(err_r, 64 * 1024);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while child.try_wait().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "cmd did not exit within the deadline"
            );
            std::thread::sleep(POLL);
        }
        let active = match &child {
            SpawnedChild::Windows { containment, .. } => containment
                .job
                .map(job_active_processes)
                .transpose()
                .expect("job query")
                .unwrap_or(0),
        };
        assert!(
            active >= 1,
            "the grandchild must still be in the Job Object: {active}"
        );
        child.sweep_on_normal();
        let order = ORDER_LOG.with(|log| log.borrow().clone());
        let position = |event: &str| order.iter().position(|entry| *entry == event);
        assert!(
            position("termination_verified").is_some(),
            "termination is proven: {order:?}"
        );
        assert!(
            position("child_reaped").unwrap() < position("appcontainer_cleanup").unwrap(),
            "AppContainer cleanup strictly after reap: {order:?}"
        );
        let _ = out.finish();
        let _ = err.finish();
    }

    fn spawn_cmd(
        argv: &[String],
        workspace: &Path,
        context: AppContainerLaunchContext,
    ) -> (SpawnedChild, DrainHandle, DrainHandle) {
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        let (child, _) = spawn_contained(
            &system32("cmd.exe"),
            argv,
            workspace,
            out_w,
            err_w,
            false,
            Some(context),
        )
        .expect("spawn contained child");
        (
            child,
            spawn_drain(out_r, 64 * 1024),
            spawn_drain(err_r, 64 * 1024),
        )
    }

    fn long_running() -> Vec<String> {
        vec![
            "/C".to_string(),
            "ping".to_string(),
            "-n".to_string(),
            "30".to_string(),
            "127.0.0.1".to_string(),
        ]
    }

    #[test]
    fn unproven_job_termination_is_retried_and_blocks_cleanup() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let (mut child, out, err) = spawn_cmd(&long_running(), workspace.path(), context);
        force_job_query_failure(true);
        child.terminate_and_reap();
        assert_eq!(
            child.appcontainer_state(),
            Some(LifecycleState::Active),
            "cleanup is blocked while termination is unproven"
        );
        force_job_query_failure(false);
        child.terminate_and_reap();
        assert_eq!(
            child.appcontainer_state(),
            Some(LifecycleState::Complete),
            "a verified retry releases the context"
        );
        let _ = out.finish();
        let _ = err.finish();
    }

    #[test]
    fn unconfirmed_child_exit_is_retried_and_blocks_cleanup() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let (mut child, out, err) = spawn_cmd(&long_running(), workspace.path(), context);
        force_wait_timeout(true);
        child.terminate_and_reap();
        assert_eq!(
            child.appcontainer_state(),
            Some(LifecycleState::Active),
            "an unconfirmed direct-child exit blocks cleanup"
        );
        force_wait_timeout(false);
        child.terminate_and_reap();
        assert_eq!(child.appcontainer_state(), Some(LifecycleState::Complete));
        let _ = out.finish();
        let _ = err.finish();
    }

    #[test]
    fn unproven_termination_at_drop_keeps_acl_and_recovery_restores() {
        use crate::workflow::appcontainer_recovery::RecoveryOutcome;

        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let profile = context.profile_name().to_string();
        let record_id = context.recovery_record_ids()[0].clone();
        let (child, out, err) = spawn_cmd(&long_running(), workspace.path(), context);
        force_wait_timeout(true);
        drop(child);
        force_wait_timeout(false);
        assert!(
            profile_exists(&profile),
            "an unproven termination must keep the profile"
        );
        let store = RecoveryStore::open(&recovery.path().join("records")).expect("store");
        assert_eq!(
            store.recover(&record_id, 3).expect("durable recovery"),
            RecoveryOutcome::Recovered
        );
        assert!(
            !profile_exists(&profile),
            "recovery finalizes the creator-owned profile"
        );
        let _ = out.finish();
        let _ = err.finish();
    }

    #[test]
    fn failed_job_assignment_terminates_the_suspended_child() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        ORDER_LOG.with(|log| log.borrow_mut().clear());
        force_arm_failure(true);
        let result = spawn_contained(
            &system32("cmd.exe"),
            &["/C".to_string(), "exit".to_string(), "0".to_string()],
            workspace.path(),
            out_w,
            err_w,
            false,
            Some(context),
        );
        force_arm_failure(false);
        assert!(result.is_err(), "failed job assignment fails closed");
        let order = ORDER_LOG.with(|log| log.borrow().clone());
        assert!(
            order.contains(&"suspended_child_terminated"),
            "the suspended child is terminated before handles are released: {order:?}"
        );
        let out = spawn_drain(out_r, 64 * 1024);
        let err = spawn_drain(err_r, 64 * 1024);
        let _ = out.finish();
        let _ = err.finish();
    }

    #[test]
    fn failed_resume_terminates_the_suspended_child() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let (out_r, out_w) = make_pipe().expect("pipe");
        let (err_r, err_w) = make_pipe().expect("pipe");
        ORDER_LOG.with(|log| log.borrow_mut().clear());
        force_resume_failure(true);
        let result = spawn_contained(
            &system32("cmd.exe"),
            &["/C".to_string(), "exit".to_string(), "0".to_string()],
            workspace.path(),
            out_w,
            err_w,
            false,
            Some(context),
        );
        force_resume_failure(false);
        assert!(result.is_err(), "failed resume fails closed");
        let order = ORDER_LOG.with(|log| log.borrow().clone());
        assert!(
            order.contains(&"suspended_child_terminated"),
            "the suspended child is terminated before handles are released: {order:?}"
        );
        let out = spawn_drain(out_r, 64 * 1024);
        let err = spawn_drain(err_r, 64 * 1024);
        let _ = out.finish();
        let _ = err.finish();
    }

    #[test]
    fn exit_status_259_is_not_mistaken_for_liveness() {
        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let context = context(workspace.path(), recovery.path());
        let argv = vec!["/C".to_string(), "exit".to_string(), "259".to_string()];
        let (mut child, out, err) = spawn_cmd(&argv, workspace.path(), context);
        assert_eq!(
            wait_exit(&mut child),
            259,
            "exit code 259 is a status, not a sign of a running process"
        );
        child.sweep_on_normal();
        assert_eq!(child.appcontainer_state(), Some(LifecycleState::Complete));
        let _ = out.finish();
        let _ = err.finish();
    }
}
