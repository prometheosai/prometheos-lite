//! Windows AppContainer boundary for the process launcher (issue #388).
//!
//! Scope: create/derive the AppContainer profile SID, install least-privilege
//! filesystem ACLs for that SID through a retained object handle, own the launch
//! lifetime, expose `SECURITY_CAPABILITIES` for
//! `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, and clean up.
//!
//! This module does not spawn anything and does not claim isolation by itself.
//! The launcher installs the boundary on a suspended child before resume; the
//! guarantees are only those proven by the real-process probe and the real
//! Windows ACL tests.
//!
//! Security-critical ACL operations use one retained handle per object for
//! capture, install and restore. Identity (volume serial + file index) is read
//! from that handle. Reparse points are rejected before use, and the opened
//! handle's final path is compared with the canonicalized parent: that
//! comparison is a rejection check, NOT a proof of race freedom.
//!
//! Compiled on Windows only; an empty module elsewhere.
#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use winapi::shared::minwindef::{BOOL, DWORD, FALSE};
use winapi::shared::ntdef::HANDLE;
use winapi::shared::sddl::ConvertSidToStringSidW;
use winapi::um::accctrl::{
    EXPLICIT_ACCESS_W, NO_INHERITANCE, SE_FILE_OBJECT, SET_ACCESS,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use winapi::um::aclapi::{GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo};
use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
use winapi::um::securitybaseapi::{
    FreeSid, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorLength,
};
use winapi::um::userenv::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use winapi::um::winbase::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, LocalFree, VOLUME_NAME_DOS,
};
use winapi::um::winnt::{
    ACL, DACL_SECURITY_INFORMATION, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, READ_CONTROL,
    SE_DACL_PROTECTED, SECURITY_CAPABILITIES, SECURITY_DESCRIPTOR_CONTROL,
    UNPROTECTED_DACL_SECURITY_INFORMATION, WRITE_DAC,
};

use crate::workflow::appcontainer_recovery::{BatchPublication, RecoveryRecord, RecoveryStore};
use crate::workflow::portable_state::AuthoritySnapshot;

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`: the profile exists, so derive it.
const HRESULT_ALREADY_EXISTS: i32 = -2147024713; // 0x800700B7

/// Microsoft's documented AppContainer profile name limit (characters).
const MAX_APP_CONTAINER_NAME_CHARS: usize = 64;

/// Bounded attempts for DACL restoration and profile deletion.
const RESTORE_ATTEMPTS: usize = 3;
const DELETE_ATTEMPTS: usize = 2;

/// `FILE_ATTRIBUTE_REPARSE_POINT`; a reparse point can redirect resolution.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub(crate) fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The only name form the Windows profile APIs accept here: non-empty, at
/// most 64 characters, and `[-_. A-Za-z0-9]` only. Invalid input is rejected
/// before any Windows call; names are never truncated or normalized.
pub fn validate_appcontainer_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "AppContainer name must not be empty");
    ensure!(
        name.chars().count() <= MAX_APP_CONTAINER_NAME_CHARS,
        "AppContainer name exceeds {MAX_APP_CONTAINER_NAME_CHARS} characters: {name:?}"
    );
    ensure!(
        name.chars().all(|c| c == '-'
            || c == '_'
            || c == '.'
            || c == ' '
            || c.is_ascii_alphanumeric()),
        "AppContainer name contains a character outside [-_. A-Za-z0-9]: {name:?}"
    );
    Ok(())
}

/// Owns a SID returned by `CreateAppContainerProfile` or
/// `DeriveAppContainerSidFromAppContainerName`. SIDs are released with
/// `FreeSid`, never `LocalFree`.
struct SidOwner(PSID);

impl SidOwner {
    /// Transfer ownership out: the owner is defused and the caller becomes
    /// responsible for `FreeSid`.
    fn into_raw(mut self) -> PSID {
        let sid = self.0;
        self.0 = std::ptr::null_mut();
        sid
    }
}

impl Drop for SidOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { FreeSid(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Owns a buffer returned by `ConvertSidToStringSidW` (`LocalFree`).
struct LocalOwner(*mut u16);

impl Drop for LocalOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0 as *mut _) };
            self.0 = std::ptr::null_mut();
        }
    }
}

fn sid_to_string(sid: PSID) -> Result<String> {
    let mut raw: *mut u16 = std::ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut raw) };
    let owner = LocalOwner(raw);
    ensure!(
        ok != 0,
        "cannot convert AppContainer SID to string: {}",
        std::io::Error::last_os_error()
    );
    let raw = owner.0;
    ensure!(
        !raw.is_null(),
        "ConvertSidToStringSidW reported success but returned null"
    );
    let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
    String::from_utf16(unsafe { std::slice::from_raw_parts(raw, len) })
        .context("AppContainer SID string is not UTF-16")
}

/// Bounded retry shared by restoration and deletion. `attempt` returns 0 on
/// success; the last code is returned when every attempt fails.
pub(crate) fn bounded_retry(mut attempt: impl FnMut() -> i32, attempts: usize) -> i32 {
    let mut last = 0;
    for _ in 0..attempts {
        last = attempt();
        if last == 0 {
            return 0;
        }
    }
    last
}

fn delete_profile_attempt(name: &[u16]) -> i32 {
    unsafe { DeleteAppContainerProfile(name.as_ptr()) }
}

/// Derive the SID string of an existing profile by name. Fails closed when the
/// profile no longer exists or the SID cannot be rendered.
pub(crate) fn derive_profile_sid_string(name: &str) -> Result<String> {
    let name_w = wide(name);
    let mut sid: PSID = std::ptr::null_mut();
    let hr = unsafe { DeriveAppContainerSidFromAppContainerName(name_w.as_ptr(), &mut sid) };
    let owner = SidOwner(sid);
    ensure!(
        hr == 0,
        "cannot derive AppContainer SID: HRESULT {hr:#010x}"
    );
    sid_to_string(owner.0)
}

/// Owns a profile CREATED by this invocation. Deriving an existing profile must
/// never produce this guard, so a derivation failure can never delete it.
struct ProfileOwner {
    name: Vec<u16>,
    armed: bool,
}

impl ProfileOwner {
    /// Bounded deletion with exact HRESULT logging. The owner stays armed on
    /// failure so a later explicit cleanup (or `Drop`) can retry; success
    /// disarms it.
    fn delete(&mut self) -> Result<()> {
        let code = bounded_retry(|| delete_profile_attempt(&self.name), DELETE_ATTEMPTS);
        ensure!(
            code == 0,
            "cannot delete AppContainer profile: HRESULT {code:#010x}"
        );
        self.armed = false;
        Ok(())
    }
}

impl Drop for ProfileOwner {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let code = bounded_retry(|| delete_profile_attempt(&self.name), DELETE_ATTEMPTS);
        if code != 0 {
            tracing::error!(
                hresult = %format!("{code:#010x}"),
                "AppContainer profile deletion failed after bounded retries; status UNDETERMINED"
            );
        }
    }
}

/// An installed AppContainer identity. Dropping frees the SID with `FreeSid`;
/// only a profile CREATED by this invocation is ever deleted, by the owning
/// `ProfileOwner`.
pub struct AppContainerSandbox {
    name: String,
    sid: PSID,
    sid_string: String,
    profile: Option<ProfileOwner>,
}

impl AppContainerSandbox {
    /// Create the profile, or derive the SID of an existing one. The container
    /// gets NO capabilities: every access is an explicit ACL grant.
    pub fn create(name: &str) -> Result<Self> {
        validate_appcontainer_name(name)?;
        let name_w = wide(name);
        let mut sid: PSID = std::ptr::null_mut();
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
        // Own every non-null output immediately, before inspecting the result.
        let mut sid_owner = SidOwner(sid);
        let profile = if hr == 0 {
            Some(ProfileOwner {
                name: name_w.clone(),
                armed: true,
            })
        } else {
            None
        };
        if hr == HRESULT_ALREADY_EXISTS {
            let mut derived: PSID = std::ptr::null_mut();
            let hr =
                unsafe { DeriveAppContainerSidFromAppContainerName(name_w.as_ptr(), &mut derived) };
            // Replace the owner: any unexpected prior output is released now.
            sid_owner = SidOwner(derived);
            ensure!(
                hr == 0,
                "cannot derive AppContainer SID: HRESULT {hr:#010x}"
            );
        } else {
            ensure!(
                hr == 0,
                "cannot create AppContainer profile: HRESULT {hr:#010x}"
            );
        }
        ensure!(!sid_owner.0.is_null(), "AppContainer SID is null");
        let sid_string = sid_to_string(sid_owner.0)?;
        Ok(Self {
            name: name.to_string(),
            sid: sid_owner.into_raw(),
            sid_string,
            profile,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sid_string(&self) -> &str {
        &self.sid_string
    }

    pub fn profile_created(&self) -> bool {
        self.profile.is_some()
    }

    fn sid(&self) -> PSID {
        self.sid
    }

    fn capabilities(&self) -> SECURITY_CAPABILITIES {
        SECURITY_CAPABILITIES {
            AppContainerSid: self.sid,
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        }
    }

    /// Remove the OS profile only when this invocation created it. On failure
    /// the owner is retained for a later bounded retry.
    fn delete_owned_profile(&mut self) -> Result<()> {
        if let Some(owner) = self.profile.as_mut() {
            owner.delete()?;
        }
        self.profile = None;
        Ok(())
    }

    /// Retain the profile for explicit recovery; `Drop` will not delete it.
    /// The inner owner must be disarmed explicitly: dropping an armed owner
    /// would delete the very profile recovery needs.
    fn disarm_profile(&mut self) {
        if let Some(mut owner) = self.profile.take() {
            owner.armed = false;
            drop(owner);
        }
    }
}

impl Drop for AppContainerSandbox {
    fn drop(&mut self) {
        if !self.sid.is_null() {
            unsafe { FreeSid(self.sid) };
            self.sid = std::ptr::null_mut();
        }
        // The profile owner (if still armed) performs bounded deletion here.
        self.profile.take();
    }
}

/// Identity of an opened object, read from its handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectId {
    pub volume_serial: u32,
    pub file_index: u64,
}

impl ObjectId {
    /// Identity of an existing object, pinned through a handle (never a
    /// pathname stat). Reparse points are rejected by the handle open.
    pub fn of_path(path: &Path) -> Result<Self> {
        Ok(ObjectHandle::open(path)?.id())
    }
}

/// One retained handle plus the identity pinned from it. The same handle is
/// used for DACL capture, install and restore; it is never reopened by path.
pub(crate) struct ObjectHandle {
    handle: HANDLE,
    path: PathBuf,
    id: ObjectId,
    is_dir: bool,
}

impl ObjectHandle {
    /// Open `path` without following a final reparse point, reject reparse
    /// points in the target or any ancestor, and verify that the handle's final
    /// path matches the canonicalized parent. Requested access proves
    /// `READ_CONTROL` and `WRITE_DAC`; permissive sharing keeps the object
    /// usable during the retained lifetime.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "ACL target must be absolute: {}",
            path.display()
        );
        for ancestor in path.ancestors() {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            let meta = std::fs::symlink_metadata(ancestor)
                .with_context(|| format!("cannot inspect {}", ancestor.display()))?;
            ensure!(
                meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "reparse point in ACL target path: {}",
                ancestor.display()
            );
        }
        let expected = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => std::fs::canonicalize(parent)?.join(name),
            // A volume root has no parent: its final path is its own canonical form.
            _ => std::fs::canonicalize(path)?,
        };
        let mut path_w = wide_path(path);
        let handle = unsafe {
            CreateFileW(
                path_w.as_mut_ptr(),
                // READ_CONTROL/WRITE_DAC are the ACL rights; FILE_READ_DATA
                // (list for directories) is required to enumerate the pinned
                // object for the inheritance emptiness invariant.
                READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES | FILE_READ_DATA,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        ensure!(
            !handle.is_null() && handle != INVALID_HANDLE_VALUE,
            "cannot open {} for ACL work: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        let mut info: winapi::um::fileapi::BY_HANDLE_FILE_INFORMATION =
            unsafe { std::mem::zeroed() };
        let ok = unsafe { winapi::um::fileapi::GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            unsafe { CloseHandle(handle) };
            bail!(
                "cannot read object identity of {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            unsafe { CloseHandle(handle) };
            bail!("ACL target is a reparse point: {}", path.display());
        }
        let id = ObjectId {
            volume_serial: info.dwVolumeSerialNumber,
            file_index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        };
        let final_path = match final_path(handle) {
            Ok(path) => path,
            Err(error) => {
                unsafe { CloseHandle(handle) };
                return Err(error.context("cannot resolve the opened handle's final path"));
            }
        };
        if !same_path(&final_path, &expected) {
            unsafe { CloseHandle(handle) };
            bail!(
                "opened object path mismatch: handle={} expected={}",
                final_path,
                expected.display()
            );
        }
        Ok(Self {
            handle,
            path: path.to_path_buf(),
            id,
            is_dir: info.dwFileAttributes & winapi::um::winnt::FILE_ATTRIBUTE_DIRECTORY != 0,
        })
    }

    pub(crate) fn handle(&self) -> HANDLE {
        self.handle
    }

    pub(crate) fn id(&self) -> ObjectId {
        self.id
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ObjectHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn final_path(handle: HANDLE) -> Result<String> {
    let mut buffer: Vec<u16> = vec![0; 1024];
    loop {
        let required = unsafe {
            winapi::um::fileapi::GetFinalPathNameByHandleW(
                handle,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                VOLUME_NAME_DOS,
            )
        };
        if required == 0 {
            return Err(std::io::Error::last_os_error())
                .context("GetFinalPathNameByHandleW failed");
        }
        if (required as usize) < buffer.len() {
            buffer.truncate(required as usize);
            return Ok(String::from_utf16_lossy(&buffer));
        }
        buffer.resize((required as usize) + 1, 0);
    }
}

fn comparable(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn same_path(left: &str, right: &Path) -> bool {
    comparable(left) == comparable(&right.to_string_lossy())
}

/// True when the directory behind the retained handle has no entries other
/// than `.` and `..`. Queried on the handle, never by pathname, so a
/// concurrent rename cannot make a non-empty directory look empty.
fn directory_is_empty(handle: HANDLE) -> Result<bool> {
    /// `ERROR_NO_MORE_FILES`: the enumeration returned no entries.
    const ERROR_NO_MORE_FILES: i32 = 18;
    use winapi::um::fileapi::FILE_ID_BOTH_DIR_INFO;
    use winapi::um::minwinbase::FileIdBothDirectoryInfo;
    use winapi::um::winbase::GetFileInformationByHandleEx;

    let mut buffer = vec![0u8; 64 * 1024];
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdBothDirectoryInfo,
            buffer.as_mut_ptr() as *mut _,
            buffer.len() as u32,
        )
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
            return Ok(true);
        }
        return Err(error).context("cannot enumerate directory entries");
    }
    let name_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let mut offset = 0usize;
    loop {
        let base = unsafe { buffer.as_ptr().add(offset) };
        let info = unsafe { &*(base as *const FILE_ID_BOTH_DIR_INFO) };
        let name = unsafe {
            std::slice::from_raw_parts(
                base.add(name_offset) as *const u16,
                info.FileNameLength as usize / 2,
            )
        };
        let name = String::from_utf16_lossy(name);
        if name != "." && name != ".." {
            return Ok(false);
        }
        if info.NextEntryOffset == 0 {
            return Ok(true);
        }
        offset += info.NextEntryOffset as usize;
    }
}

/// Lowercased, backslash-normalized, non-verbatim path text. Both sides of a
/// workspace-containment comparison go through this so `\\?\` forms match.
fn normalized_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    };
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

/// Exact prior DACL plus its protected flag. Restored through the same handle
/// that captured it; released only after a successful restore.
struct OriginalAcl {
    sd: PSECURITY_DESCRIPTOR,
    protected: bool,
}

impl OriginalAcl {
    fn capture(handle: HANDLE) -> Result<Self> {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let error = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        ensure!(error == 0, "cannot read DACL: Win32 error {error}");
        let mut control: SECURITY_DESCRIPTOR_CONTROL = 0;
        let mut revision: DWORD = 0;
        let ok = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) };
        if ok == 0 {
            unsafe { LocalFree(sd as *mut _) };
            bail!(
                "cannot read DACL control flags: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(Self {
            sd,
            protected: control & SE_DACL_PROTECTED != 0,
        })
    }

    fn dacl(&self) -> Result<*mut ACL> {
        let mut present: BOOL = FALSE;
        let mut defaulted: BOOL = FALSE;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let ok =
            unsafe { GetSecurityDescriptorDacl(self.sd, &mut present, &mut dacl, &mut defaulted) };
        ensure!(
            ok != 0,
            "cannot read the preserved DACL: {}",
            std::io::Error::last_os_error()
        );
        Ok(if present != 0 {
            dacl
        } else {
            std::ptr::null_mut()
        })
    }

    fn bytes(&self) -> Vec<u8> {
        let len = unsafe { GetSecurityDescriptorLength(self.sd) } as usize;
        unsafe { std::slice::from_raw_parts(self.sd as *const u8, len) }.to_vec()
    }

    fn release(&mut self) {
        if !self.sd.is_null() {
            unsafe { LocalFree(self.sd as *mut _) };
            self.sd = std::ptr::null_mut();
        }
    }
}

impl Drop for OriginalAcl {
    fn drop(&mut self) {
        self.release();
    }
}

/// One installed ACE and the exact prior DACL. Restoration is explicit and
/// fallible; this type never mutates an ACL from `Drop`.
struct AclGrant {
    object: ObjectHandle,
    original: OriginalAcl,
    access_mask: DWORD,
    inheritance: DWORD,
    /// Stable durable-record identity, reused across publication retries so a
    /// retry never duplicates recovery material.
    record_id: Option<String>,
}

#[cfg(test)]
std::thread_local! {
    static RESTORE_FAILURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only restore fault injection (bounded retries and unresolved recovery).
#[cfg(test)]
fn inject_restore_failures(count: usize) {
    RESTORE_FAILURES.with(|cell| cell.set(count));
}

fn set_security_dacl(handle: HANDLE, dacl: *mut ACL, flags: u32) -> u32 {
    #[cfg(test)]
    {
        if RESTORE_FAILURES.with(|cell| cell.get()) > 0 {
            RESTORE_FAILURES.with(|cell| cell.set(cell.get() - 1));
            return 5;
        }
    }
    unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        )
    }
}

impl AclGrant {
    fn install(path: &Path, sid: PSID, access_mask: DWORD, inherit: bool) -> Result<Self> {
        ensure!(!sid.is_null(), "ACL grant requires a non-null SID");
        let object = ObjectHandle::open(path)?;
        if inherit {
            ensure!(
                object.is_dir(),
                "inheritable grant requires a directory: {}",
                path.display()
            );
            ensure!(
                directory_is_empty(object.handle())?,
                "inheritable grant requires an empty directory: {}",
                path.display()
            );
        }
        let original = OriginalAcl::capture(object.handle())?;
        let old_dacl = original.dacl()?;
        let mut explicit: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
        explicit.grfAccessPermissions = access_mask;
        explicit.grfAccessMode = SET_ACCESS;
        explicit.grfInheritance = if inherit {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        };
        explicit.Trustee.TrusteeForm = TRUSTEE_IS_SID;
        explicit.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
        explicit.Trustee.ptstrName = sid as *mut u16;
        let mut merged: *mut ACL = std::ptr::null_mut();
        let error = unsafe { SetEntriesInAclW(1, &mut explicit, old_dacl, &mut merged) };
        ensure!(
            error == 0,
            "cannot build merged ACL for {}: Win32 error {error}",
            path.display()
        );
        let error = unsafe {
            SetSecurityInfo(
                object.handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                merged,
                std::ptr::null_mut(),
            )
        };
        unsafe { LocalFree(merged as *mut _) };
        ensure!(
            error == 0,
            "cannot install ACL on {}: Win32 error {error}",
            path.display()
        );
        Ok(Self {
            object,
            original,
            access_mask,
            inheritance: explicit.grfInheritance,
            record_id: None,
        })
    }

    /// Restore the exact prior DACL through the retained handle. On failure the
    /// saved descriptor is retained for a bounded retry or durable recovery.
    fn restore(&mut self) -> Result<()> {
        if self.original.sd.is_null() {
            return Ok(());
        }
        let dacl = self.original.dacl()?;
        let flags = DACL_SECURITY_INFORMATION
            | if self.original.protected {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
        let error = set_security_dacl(self.object.handle(), dacl, flags);
        ensure!(
            error == 0,
            "cannot restore DACL of {}: Win32 error {error}",
            self.object.path().display()
        );
        self.original.release();
        Ok(())
    }

    fn restored(&self) -> bool {
        self.original.sd.is_null()
    }

    fn object_id(&self) -> ObjectId {
        self.object.id()
    }

    fn path(&self) -> &Path {
        self.object.path()
    }

    fn original_sd(&self) -> Vec<u8> {
        self.original.bytes()
    }

    fn protected(&self) -> bool {
        self.original.protected
    }
}

/// Borrowed security capabilities. The `&mut` borrow is of a BOXED structure
/// owned by the launch context, so moving this wrapper never moves the
/// `SECURITY_CAPABILITIES`, and the context cannot be dropped while the borrow
/// is alive.
pub struct SecurityCapabilities<'a> {
    capabilities: &'a mut SECURITY_CAPABILITIES,
}

impl SecurityCapabilities<'_> {
    /// The value installed with `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`.
    ///
    /// SAFETY CONTRACT: the returned pointer must not outlive this wrapper, and
    /// the attribute list referencing it must be deleted before the wrapper is
    /// dropped.
    pub fn as_mut_ptr(&mut self) -> *mut SECURITY_CAPABILITIES {
        self.capabilities as *mut _
    }
}

/// Least-privilege filesystem access. No raw mask and no broad right
/// (`WRITE_DAC`, `WRITE_OWNER`, `DELETE`, `GENERIC_ALL`) is ever granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsAccess {
    Read,
    ReadWrite,
    Execute,
}

impl FsAccess {
    fn mask(self) -> DWORD {
        match self {
            FsAccess::Read => FILE_GENERIC_READ,
            FsAccess::ReadWrite => FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FsAccess::Execute => FILE_GENERIC_EXECUTE,
        }
    }
}

/// Monotonic lifecycle. `Active -> CleanupPending -> Complete`; a context never
/// returns to `Active` and a partially cleaned context is never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleState {
    Active,
    CleanupPending,
    Complete,
}

/// Authority actually bound to this boundary: digest derived from the snapshot
/// content (never trusted from the caller), approved path filters, and the
/// canonical workspace root.
struct AuthorityBinding {
    digest: String,
    allowed: Vec<String>,
    forbidden: Vec<String>,
    root: PathBuf,
}

impl AuthorityBinding {
    fn new(authority: &AuthoritySnapshot, root: &Path) -> Result<Self> {
        ensure!(
            authority.authority.can_apply(),
            "authority '{}' cannot install filesystem grants; require assist/execute",
            authority.authority
        );
        for (filter, which) in authority
            .allowed_paths
            .iter()
            .map(|filter| (filter, "allowed_paths"))
            .chain(
                authority
                    .forbidden_paths
                    .iter()
                    .map(|filter| (filter, "forbidden_paths")),
            )
        {
            validate_filter(filter, which)?;
        }
        let computed = authority_digest(authority);
        let declared = authority
            .policy_digest
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("effective authority carries no policy digest"))?;
        ensure!(
            declared == computed,
            "effective authority policy digest does not match its content"
        );
        let root = std::fs::canonicalize(root)
            .with_context(|| format!("cannot resolve workspace root {}", root.display()))?;
        ensure!(
            root.is_dir(),
            "workspace root is not a directory: {}",
            root.display()
        );
        Ok(Self {
            digest: computed,
            allowed: authority.allowed_paths.clone(),
            forbidden: authority.forbidden_paths.clone(),
            root,
        })
    }

    /// Repo-relative, slash-separated, lowercased path; rejects traversal and
    /// paths outside the workspace root. The root is compared in non-verbatim
    /// form because `canonicalize` may return `\\?\`.
    fn relative(&self, path: &Path) -> Result<String> {
        ensure!(
            path.is_absolute(),
            "grant path must be absolute: {}",
            path.display()
        );
        let root = normalized_path(&self.root);
        let path_s = normalized_path(path);
        if path_s == root {
            // The root itself can be granted (e.g. traversal); filters may
            // still refuse it in `authorize`.
            return Ok(String::new());
        }
        ensure!(
            path_s.starts_with(&format!("{root}\\")),
            "grant path is outside the workspace root: {}",
            path.display()
        );
        let mut parts = Vec::new();
        for part in path_s[root.len()..].split('\\') {
            if part.is_empty() {
                continue;
            }
            ensure!(
                part != "." && part != "..",
                "grant path contains traversal: {}",
                path.display()
            );
            parts.push(part);
        }
        ensure!(
            !parts.is_empty(),
            "grant path must be below the workspace root"
        );
        Ok(parts.join("/"))
    }

    /// Reject unauthorized paths BEFORE any ACL mutation. Forbidden wins.
    fn authorize(&self, path: &Path) -> Result<String> {
        let rel = self.relative(path)?;
        for forbidden in &self.forbidden {
            ensure!(
                !matches_filter(&rel, forbidden),
                "grant path is forbidden: {rel} (matches {forbidden})"
            );
        }
        if !self.allowed.is_empty() {
            ensure!(
                self.allowed
                    .iter()
                    .any(|allowed| matches_filter(&rel, allowed)),
                "grant path is outside approved scope: {rel}"
            );
        }
        Ok(rel)
    }

    /// An inheritable ACE may not reach a forbidden path. An empty `rel` is
    /// the workspace root, whose subtree includes every forbidden path.
    fn authorize_inheritance(&self, rel: &str) -> Result<()> {
        for forbidden in &self.forbidden {
            let base = filter_base(forbidden);
            ensure!(
                !(rel == base
                    || base.starts_with(&format!("{rel}/"))
                    || (rel.is_empty() && !base.is_empty())),
                "inheritable grant would reach forbidden path: {forbidden}"
            );
        }
        Ok(())
    }
}

fn filter_base(filter: &str) -> String {
    filter
        .trim_start_matches("./")
        .trim_end_matches("/**")
        .trim_end_matches("**")
        .trim_end_matches('*')
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn matches_filter(path: &str, filter: &str) -> bool {
    let base = filter_base(filter);
    base.is_empty() || path == base || path.starts_with(&format!("{base}/"))
}

/// Validate a path filter before it is bound: relative, slash-separated, and
/// free of traversal or absolute forms.
fn validate_filter(filter: &str, which: &str) -> Result<()> {
    let filter = filter.trim();
    ensure!(
        !filter.is_empty(),
        "authority {which} filter must not be empty"
    );
    ensure!(
        !filter.contains('\\'),
        "authority {which} filter must use '/' separators: {filter}"
    );
    ensure!(
        !filter.starts_with('/') && !(filter.len() >= 2 && filter.as_bytes()[1] == b':'),
        "authority {which} filter must be relative: {filter}"
    );
    ensure!(
        !filter.split('/').any(|component| component == ".."),
        "authority {which} filter escapes the workspace: {filter}"
    );
    Ok(())
}

/// Digest the effective authority from its actual content. This is the value a
/// `policy_digest` must match; the caller's digest is never trusted alone.
/// Path lists are length-prefixed so collection boundaries are unambiguous:
/// `["a,b"]` and `["a","b"]` can never collide.
pub fn authority_digest(authority: &AuthoritySnapshot) -> String {
    let mut allowed = authority.allowed_paths.clone();
    let mut forbidden = authority.forbidden_paths.clone();
    allowed.sort();
    forbidden.sort();
    let encode = |paths: &[String]| {
        paths
            .iter()
            .map(|path| format!("{}:{}", path.len(), path))
            .collect::<Vec<_>>()
            .join(";")
    };
    let canonical = format!(
        "v2|{}|{}|{}|{}|{:?}|{:?}",
        authority.authority,
        encode(&allowed),
        encode(&forbidden),
        authority.allow_dependency_changes,
        authority.max_files_changed,
        authority.max_lines_changed
    );
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Launch-scoped owner of the AppContainer boundary: profile/SID, installed ACL
/// grants, bound authority and durable recovery store. It must outlive the
/// child, including termination and reaping.
pub struct AppContainerLaunchContext {
    sandbox: AppContainerSandbox,
    /// Boxed: stable address for the whole attribute-list lifetime.
    capabilities: Box<SECURITY_CAPABILITIES>,
    grants: Vec<AclGrant>,
    binding: AuthorityBinding,
    recovery: RecoveryStore,
    /// Durable record ids published for this invocation, retired only after
    /// every ACL is restored.
    recovery_records: Vec<String>,
    /// True when every outstanding grant has a verified durable record.
    recovery_durable: bool,
    state: LifecycleState,
}

impl AppContainerLaunchContext {
    /// Install the boundary with the default durable recovery location.
    pub fn install(
        name: &str,
        authority: &AuthoritySnapshot,
        workspace_root: &Path,
    ) -> Result<Self> {
        let recovery = RecoveryStore::open(&RecoveryStore::default_root()?)?;
        Self::install_with_recovery(name, authority, workspace_root, recovery)
    }

    /// Install with an explicit recovery store (used by recovery tests).
    pub fn install_with_recovery(
        name: &str,
        authority: &AuthoritySnapshot,
        workspace_root: &Path,
        recovery: RecoveryStore,
    ) -> Result<Self> {
        let binding = AuthorityBinding::new(authority, workspace_root)?;
        // Per-invocation identity: a caller cannot reuse another invocation's
        // profile. A collision fails closed instead of deriving.
        let unique_name = format!("{name}-{}", uuid::Uuid::new_v4());
        validate_appcontainer_name(&unique_name)?;
        let sandbox = AppContainerSandbox::create(&unique_name)?;
        ensure!(
            sandbox.profile_created(),
            "AppContainer profile identity collided with an existing profile; refusing to reuse it"
        );
        let capabilities = Box::new(sandbox.capabilities());
        Ok(Self {
            sandbox,
            capabilities,
            grants: Vec::new(),
            binding,
            recovery,
            recovery_records: Vec::new(),
            recovery_durable: false,
            state: LifecycleState::Active,
        })
    }

    pub fn sid_string(&self) -> &str {
        self.sandbox.sid_string()
    }

    pub fn profile_name(&self) -> &str {
        self.sandbox.name()
    }

    pub fn state(&self) -> LifecycleState {
        self.state
    }

    /// Keep the profile alive for durable recovery: `Drop` will not delete it.
    pub(crate) fn retain_profile_for_recovery(&mut self) {
        self.sandbox.disarm_profile();
    }

    /// Reject use if the caller's effective policy is not the policy this
    /// boundary was installed for. The digest is recomputed from content.
    pub fn verify_policy(&self, authority: &AuthoritySnapshot) -> Result<()> {
        ensure!(
            authority_digest(authority) == self.binding.digest,
            "effective policy identity changed after the boundary was installed"
        );
        Ok(())
    }

    /// Install one least-privilege ACE for this invocation and own its
    /// restoration. The caller's current authority is re-verified and the path
    /// authorized BEFORE any Windows ACL mutation.
    pub fn grant(
        &mut self,
        authority: &AuthoritySnapshot,
        path: &Path,
        access: FsAccess,
        inherit: bool,
    ) -> Result<()> {
        ensure!(
            self.state == LifecycleState::Active,
            "grants are closed once cleanup begins"
        );
        self.verify_policy(authority)?;
        let rel = self.binding.authorize(path)?;
        if inherit {
            self.binding.authorize_inheritance(&rel)?;
        }
        let grant = AclGrant::install(path, self.sandbox.sid(), access.mask(), inherit)?;
        self.grants.push(grant);
        Ok(())
    }

    /// Capabilities borrowing this context. Rejected once cleanup begins.
    pub fn capabilities(&mut self) -> Result<SecurityCapabilities<'_>> {
        ensure!(
            self.state == LifecycleState::Active,
            "capabilities are closed once cleanup begins"
        );
        Ok(SecurityCapabilities {
            capabilities: &mut self.capabilities,
        })
    }

    /// Explicit, observable cleanup. Restores every DACL in reverse order with
    /// bounded retries, publishes durable recovery for any failure, retires
    /// records after a successful retry, and deletes the profile only when this
    /// invocation created it and no record remains. `Complete` is idempotent.
    pub fn cleanup(&mut self) -> Result<()> {
        if self.state == LifecycleState::Complete {
            return Ok(());
        }
        if self.state == LifecycleState::Active {
            self.state = LifecycleState::CleanupPending;
        }
        let mut first_error: Option<anyhow::Error> = None;
        for grant in self.grants.iter_mut().rev() {
            if grant.restored() {
                continue;
            }
            let mut last: Option<anyhow::Error> = None;
            for _ in 0..RESTORE_ATTEMPTS {
                match grant.restore() {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(error) => last = Some(error),
                }
            }
            if let Some(error) = last {
                first_error.get_or_insert(error);
            }
        }
        self.grants.retain(|grant| !grant.restored());
        if !self.grants.is_empty() {
            // Ownership is not released until every outstanding grant has a
            // verified durable record.
            self.recovery_durable = false;
            match self.publish_recovery() {
                Ok(publication) => {
                    self.recovery_durable = publication.all_durable();
                    if !publication.complete() {
                        first_error.get_or_insert_with(|| {
                            anyhow::anyhow!("recovery publication incomplete: {publication:?}")
                        });
                    }
                }
                Err(error) => {
                    tracing::error!(error = %error, "cannot publish AppContainer recovery records");
                    first_error.get_or_insert(error);
                }
            }
            return Err(
                first_error.unwrap_or_else(|| anyhow::anyhow!("ACL restoration unresolved"))
            );
        }
        // Every DACL is restored: retire this invocation's records before the
        // profile can be deleted (a live record must always keep its profile).
        for id in self.recovery_records.clone() {
            match self.recovery.retire(&id) {
                Ok(()) => self.recovery_records.retain(|kept| kept != &id),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if self.recovery_records.is_empty()
            && let Err(error) = self.sandbox.delete_owned_profile()
        {
            first_error.get_or_insert(error);
        }
        if first_error.is_none() && !self.sandbox.profile_created() {
            self.state = LifecycleState::Complete;
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Build one stable record per outstanding grant and publish the batch.
    /// Stable ids mean a retry never duplicates recovery material.
    fn publish_recovery(&mut self) -> Result<BatchPublication> {
        let profile_created = self.sandbox.profile_created();
        let mut records = Vec::with_capacity(self.grants.len());
        for grant in &mut self.grants {
            let record = match grant
                .record_id
                .as_deref()
                .and_then(|id| self.recovery.load(id).ok())
            {
                Some(existing) => existing,
                None => {
                    let record = RecoveryRecord::new(
                        self.binding.digest.clone(),
                        self.sandbox.sid_string().to_string(),
                        self.sandbox.name().to_string(),
                        profile_created,
                        grant.path().to_path_buf(),
                        grant.object_id(),
                        grant.access_mask,
                        grant.inheritance,
                        grant.protected(),
                        grant.original_sd(),
                    )?;
                    grant.record_id = Some(record.record_id.clone());
                    record
                }
            };
            records.push(record);
        }
        let publication = self.recovery.publish_batch(&records)?;
        for record in records.iter().take(publication.durable) {
            if !self.recovery_records.contains(&record.record_id) {
                self.recovery_records.push(record.record_id.clone());
            }
        }
        Ok(publication)
    }
}

impl Drop for AppContainerLaunchContext {
    fn drop(&mut self) {
        if self.state == LifecycleState::Complete {
            return;
        }
        // Bounded best-effort cleanup; any unresolved restoration is published
        // before the in-memory owner is destroyed.
        if let Err(error) = self.cleanup() {
            tracing::error!(error = %error, "AppContainer cleanup unresolved at drop");
        }
        if !self.grants.is_empty() || !self.recovery_records.is_empty() {
            let retained_grants = self.grants.len();
            let retained_records = self.recovery_records.len();
            // R1: a profile required by unresolved recovery is never deleted
            // by the owner's Drop path.
            self.sandbox.disarm_profile();
            if !self.recovery_durable && !self.grants.is_empty() {
                // No verified durable record for every outstanding grant:
                // preserve ownership instead of freeing the last copy.
                for grant in self.grants.drain(..) {
                    std::mem::forget(grant);
                }
                tracing::error!(
                    "retaining in-memory ACL recovery material; durable publication incomplete"
                );
            }
            tracing::error!(
                retained_grants,
                retained_records,
                "retaining AppContainer profile; ACL recovery is outstanding"
            );
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::workflow::AuthorityLevel;

    fn snapshot(digest: Option<String>) -> AuthoritySnapshot {
        AuthoritySnapshot {
            authority: AuthorityLevel::Execute,
            allowed_paths: vec!["src/**".to_string()],
            forbidden_paths: vec!["src/secret".to_string()],
            allow_dependency_changes: false,
            max_files_changed: None,
            max_lines_changed: None,
            policy_digest: digest,
        }
    }

    #[test]
    fn digest_binds_content_and_is_order_independent() {
        let mut first = snapshot(None);
        let digest = authority_digest(&first);
        first.policy_digest = Some(digest.clone());
        let mut reversed = snapshot(None);
        reversed.allowed_paths = vec!["src/**".to_string()];
        reversed.forbidden_paths = vec!["src/secret".to_string()];
        assert_eq!(
            digest,
            authority_digest(&reversed),
            "same content, same digest"
        );
        let mut ordered = snapshot(None);
        ordered.allowed_paths = vec!["b".to_string(), "a".to_string()];
        let mut reordered = snapshot(None);
        reordered.allowed_paths = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            authority_digest(&ordered),
            authority_digest(&reordered),
            "list order is canonicalized"
        );
        let mut changed = snapshot(None);
        changed.forbidden_paths.clear();
        assert_ne!(
            digest,
            authority_digest(&changed),
            "content changes the digest"
        );
    }

    #[test]
    fn missing_or_mismatched_policy_digest_is_rejected_before_binding() {
        let root = std::env::temp_dir();
        assert!(AuthorityBinding::new(&snapshot(None), &root).is_err());
        let mut wrong = snapshot(Some("a".repeat(64)));
        wrong.authority = AuthorityLevel::Execute;
        assert!(AuthorityBinding::new(&wrong, &root).is_err());
    }

    #[test]
    fn review_authority_cannot_install_grants() {
        let mut authority = snapshot(None);
        authority.authority = AuthorityLevel::Review;
        authority.policy_digest = Some(authority_digest(&authority));
        assert!(AuthorityBinding::new(&authority, &std::env::temp_dir()).is_err());
    }

    #[test]
    fn forbidden_paths_win_and_filters_match_on_component_boundaries() {
        let binding_filters =
            |path: &str| matches_filter(path, "src/**") && !matches_filter(path, "src/secret");
        assert!(binding_filters("src/lib.rs"));
        assert!(!binding_filters("src/secret/key"));
        assert!(!binding_filters("srcs/lib.rs"));
    }

    #[test]
    fn bounded_retry_stops_on_success_and_caps_failures() {
        let mut calls = 0;
        assert_eq!(
            bounded_retry(
                || {
                    calls += 1;
                    if calls == 2 { 0 } else { 5 }
                },
                3
            ),
            0
        );
        assert_eq!(calls, 2);
        let mut failures = 0;
        assert_eq!(
            bounded_retry(
                || {
                    failures += 1;
                    7
                },
                3
            ),
            7
        );
        assert_eq!(failures, 3);
    }

    fn profile_exists(name: &str) -> bool {
        use winapi::um::securitybaseapi::FreeSid;
        use winapi::um::userenv::{CreateAppContainerProfile, DeleteAppContainerProfile};
        let name_w = wide(name);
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

    #[test]
    fn collection_boundaries_cannot_collide_in_the_authority_digest() {
        let mut joined = snapshot(None);
        joined.allowed_paths = vec!["a,b".to_string()];
        joined.forbidden_paths.clear();
        let mut split = snapshot(None);
        split.allowed_paths = vec!["a".to_string(), "b".to_string()];
        split.forbidden_paths.clear();
        assert_ne!(
            authority_digest(&joined),
            authority_digest(&split),
            "collection boundaries must be encoded unambiguously"
        );
    }

    #[test]
    fn invalid_path_filters_are_rejected_before_binding() {
        for filter in ["C:\\abs", "/abs", "../escape", "a\\b", ""] {
            let mut authority = snapshot(None);
            authority.allowed_paths = vec![filter.to_string()];
            authority.policy_digest = Some(authority_digest(&authority));
            assert!(
                AuthorityBinding::new(&authority, &std::env::temp_dir()).is_err(),
                "filter {filter:?} must be rejected"
            );
        }
    }

    #[test]
    fn unresolved_recovery_retains_the_profile_and_recovery_finalizes_it() {
        use crate::workflow::appcontainer_recovery::RecoveryOutcome;

        let workspace = tempfile::tempdir().expect("workspace");
        let recovery = tempfile::tempdir().expect("recovery");
        let file = workspace.path().join("subject.txt");
        std::fs::write(&file, b"x").expect("file");
        let mut authority = snapshot(None);
        authority.allowed_paths.clear();
        authority.forbidden_paths.clear();
        authority.policy_digest = Some(authority_digest(&authority));
        let store = RecoveryStore::open(&recovery.path().join("records")).expect("store");
        let mut context = AppContainerLaunchContext::install_with_recovery(
            "p388-rec",
            &authority,
            workspace.path(),
            store,
        )
        .expect("context");
        let profile = context.profile_name().to_string();
        context
            .grant(&authority, &file, FsAccess::Read, false)
            .expect("grant");
        inject_restore_failures(64);
        assert!(context.cleanup().is_err(), "restoration must fail");
        assert!(
            !context.recovery_records.is_empty(),
            "a durable record is published before ownership is released"
        );
        let record_id = context.recovery_records[0].clone();
        drop(context);
        assert!(
            profile_exists(&profile),
            "R1: unresolved recovery must not delete its profile"
        );
        let store = RecoveryStore::open(&recovery.path().join("records")).expect("store");
        assert_eq!(
            store.recover(&record_id, 3).expect("recover"),
            RecoveryOutcome::Recovered
        );
        assert!(
            !profile_exists(&profile),
            "recovery finalizes the creator-owned profile"
        );
        inject_restore_failures(0);
    }
}
