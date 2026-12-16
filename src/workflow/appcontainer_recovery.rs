//! Durable recovery for AppContainer ACL restoration (issue #388).
//!
//! A failed restoration is persisted BEFORE its in-memory owner is destroyed.
//! Records are schema-versioned and bound to the original object identity
//! (volume serial + file index), the original security descriptor, the SID and
//! profile identity, and the policy digest. Records live in a directory whose
//! DACL is restricted to the current owner and SYSTEM.
//!
//! Integrity: each record carries an unkeyed SHA-256 over its fields. That
//! detects accidental corruption and naive edits, but it does NOT provide
//! authenticity: anyone able to write the record can recompute it. The real
//! protection is the restrictive Windows ACL on the record directory.
//!
//! Recovery is explicit and bounded: `RecoveryStore::recover` revalidates the
//! object identity and profile SID before restoring, and rejects malformed,
//! tampered, stale or substituted records.
#![cfg(windows)]

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use winapi::shared::minwindef::{BOOL, FALSE};
use winapi::shared::sddl::ConvertStringSidToSidW;
use winapi::um::accctrl::{
    EXPLICIT_ACCESS_W, SE_FILE_OBJECT, SET_ACCESS, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use winapi::um::aclapi::{GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo};
use winapi::um::securitybaseapi::GetSecurityDescriptorDacl;
use winapi::um::userenv::DeleteAppContainerProfile;
use winapi::um::winbase::LocalFree;
use winapi::um::winnt::{
    ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};

use crate::workflow::appcontainer::{
    ObjectHandle, ObjectId, bounded_retry, derive_profile_sid_string, wide,
};

/// Schema of the persisted record. Unknown versions are rejected as stale.
pub const RECOVERY_SCHEMA_VERSION: u32 = 2;

/// One unresolved ACL restoration, durable across process restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub schema_version: u32,
    pub record_id: String,
    pub created_at: String,
    pub policy_digest: String,
    pub sid_string: String,
    pub profile_name: String,
    /// True only when the profile was created by the recovering owner, so
    /// recovery may finalize it after the last record is retired.
    pub profile_created_by_owner: bool,
    pub object_path: String,
    pub volume_serial: u32,
    pub file_index: u64,
    pub access_mask: u32,
    pub inheritance: u32,
    pub protected: bool,
    /// Self-relative security descriptor captured through the retained handle.
    pub original_sd: Vec<u8>,
    /// Unkeyed SHA-256 of the fields above: corruption detection, not authenticity.
    pub integrity: String,
}

impl RecoveryRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy_digest: String,
        sid_string: String,
        profile_name: String,
        profile_created_by_owner: bool,
        object_path: PathBuf,
        object: ObjectId,
        access_mask: u32,
        inheritance: u32,
        protected: bool,
        original_sd: Vec<u8>,
    ) -> Result<Self> {
        ensure!(
            !original_sd.is_empty(),
            "recovery record requires a security descriptor"
        );
        let mut record = Self {
            schema_version: RECOVERY_SCHEMA_VERSION,
            record_id: uuid::Uuid::new_v4().to_string(),
            created_at: crate::workflow::now_iso(),
            policy_digest,
            sid_string,
            profile_name,
            profile_created_by_owner,
            object_path: object_path.to_string_lossy().to_string(),
            volume_serial: object.volume_serial,
            file_index: object.file_index,
            access_mask,
            inheritance,
            protected,
            original_sd,
            integrity: String::new(),
        };
        record.integrity = record.compute_integrity();
        Ok(record)
    }

    fn compute_integrity(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                self.schema_version,
                self.record_id,
                self.created_at,
                self.policy_digest,
                self.sid_string,
                self.profile_name,
                self.profile_created_by_owner,
                self.object_path,
                self.volume_serial,
                self.file_index,
                self.access_mask,
                self.inheritance,
                self.protected,
                self.original_sd
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
            .as_bytes(),
        );
        format!("{:x}", hasher.finalize())
    }

    /// Reject malformed, tampered or stale records. Schema is checked first so
    /// a future record is refused as stale rather than misread.
    pub fn verify(&self) -> Result<()> {
        ensure!(
            self.schema_version == RECOVERY_SCHEMA_VERSION,
            "unsupported recovery schema version {}",
            self.schema_version
        );
        ensure!(!self.record_id.is_empty(), "recovery record has no id");
        ensure!(
            self.record_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "recovery record id is not path-safe"
        );
        ensure!(
            self.integrity == self.compute_integrity(),
            "recovery record integrity mismatch (corrupted or edited)"
        );
        Ok(())
    }
}

/// Outcome of an explicit recovery request. Replay is idempotent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    Recovered,
    AlreadyRecovered,
}

/// Durable record store rooted at a directory with a restrictive DACL.
pub struct RecoveryStore {
    root: PathBuf,
}

impl RecoveryStore {
    /// Default durable location: `%LOCALAPPDATA%\Prometheos\appcontainer-recovery`.
    pub fn default_root() -> Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Ok(base.join("Prometheos").join("appcontainer-recovery"))
    }

    /// Open (creating if needed) the store and restrict its DACL to the current
    /// owner and SYSTEM, protected from inheritance.
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)
            .with_context(|| format!("cannot create recovery directory {}", root.display()))?;
        restrict_acl(root)?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn staged_path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.pending"))
    }

    /// Publish one record through the batch protocol (compatibility helper).
    pub fn persist(&self, record: &RecoveryRecord) -> Result<()> {
        let publication = self.publish_batch(std::slice::from_ref(record))?;
        ensure!(
            publication.complete(),
            "recovery record staged but not committed: {publication:?}"
        );
        Ok(())
    }

    /// Crash-safe batch publication. Every record is first staged as a
    /// flushed `.pending` file; only when all are staged are they renamed to
    /// their final `.json` names. A partial result leaves each staged record
    /// durable and recoverable and is never reported as success.
    pub fn publish_batch(&self, records: &[RecoveryRecord]) -> Result<BatchPublication> {
        for record in records {
            record.verify()?;
        }
        let mut publication = BatchPublication {
            durable: 0,
            committed: 0,
            total: records.len(),
        };
        for (index, record) in records.iter().enumerate() {
            if injected_failure(false, index) || self.stage(record).is_err() {
                return Ok(publication);
            }
            publication.durable += 1;
        }
        for (index, record) in records.iter().enumerate() {
            if injected_failure(true, index) || self.commit(record).is_err() {
                return Ok(publication);
            }
            publication.committed += 1;
        }
        Ok(publication)
    }

    fn stage(&self, record: &RecoveryRecord) -> Result<()> {
        let staged = self.staged_path_for(&record.record_id);
        let tmp = self.root.join(format!(
            ".{}.{}.tmp",
            record.record_id,
            uuid::Uuid::new_v4()
        ));
        let bytes =
            serde_json::to_vec_pretty(record).context("cannot serialize recovery record")?;
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .context("cannot create recovery record")?;
            file.write_all(&bytes)
                .context("cannot write recovery record")?;
            file.sync_all().context("cannot flush recovery record")?;
            drop(file);
            std::fs::rename(&tmp, &staged).context("cannot stage recovery record")
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn commit(&self, record: &RecoveryRecord) -> Result<()> {
        std::fs::rename(
            self.staged_path_for(&record.record_id),
            self.path_for(&record.record_id),
        )
        .context("cannot commit recovery record")
    }

    /// Load a record from its committed or staged form.
    pub fn load(&self, id: &str) -> Result<RecoveryRecord> {
        ensure!(valid_record_id(id), "recovery record id is not path-safe");
        let path = if self.path_for(id).exists() {
            self.path_for(id)
        } else {
            self.staged_path_for(id)
        };
        let bytes = std::fs::read(&path)
            .with_context(|| format!("cannot read recovery record {}", path.display()))?;
        let record: RecoveryRecord =
            serde_json::from_slice(&bytes).context("malformed recovery record")?;
        ensure!(
            record.record_id == id,
            "recovery record id does not match its file"
        );
        record.verify()?;
        Ok(record)
    }

    /// Every durable record, committed or staged, deduplicated by id.
    pub fn pending(&self) -> Result<Vec<RecoveryRecord>> {
        let mut ids = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(&self.root).context("cannot list recovery directory")? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|ext| ext == "json" || ext == "pending")
                && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
            {
                ids.insert(id.to_string());
            }
        }
        ids.iter().map(|id| self.load(id)).collect()
    }

    /// Retire a record in either publication state.
    pub fn retire(&self, id: &str) -> Result<()> {
        ensure!(valid_record_id(id), "recovery record id is not path-safe");
        for path in [self.path_for(id), self.staged_path_for(id)] {
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("cannot retire recovery record {}", path.display()))?;
            }
        }
        Ok(())
    }

    /// Records still bound to one profile identity.
    fn pending_for_profile(&self, profile_name: &str) -> Result<usize> {
        Ok(self
            .pending()?
            .iter()
            .filter(|record| record.profile_name == profile_name)
            .count())
    }

    /// Exclusive advisory lock over one recovery store, held across
    /// restore/finalize/retire so live cleanup and recovery cannot interleave.
    pub fn lock(&self) -> Result<StoreLock> {
        use winapi::um::fileapi::{CreateFileW, OPEN_ALWAYS};
        use winapi::um::handleapi::INVALID_HANDLE_VALUE;
        use winapi::um::winnt::{FILE_ATTRIBUTE_NORMAL, GENERIC_READ, GENERIC_WRITE};

        let mut path_w = wide(&self.root.join(".recovery.lock").to_string_lossy());
        let handle = unsafe {
            CreateFileW(
                path_w.as_mut_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0, // no sharing: a competing cleanup/recovery fails closed
                std::ptr::null_mut(),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        ensure!(
            !handle.is_null() && handle != INVALID_HANDLE_VALUE,
            "competing recovery or cleanup is active on {}: {}",
            self.root.display(),
            std::io::Error::last_os_error()
        );
        Ok(StoreLock { handle })
    }

    /// Explicit bounded recovery. The object identity and the profile-derived
    /// SID must still match the record before any DACL is touched. The record
    /// is retired only after restoration AND creator-owned profile deletion
    /// succeed, so an incomplete finalization is never reported as recovered.
    pub fn recover(&self, id: &str, max_attempts: usize) -> Result<RecoveryOutcome> {
        let _lock = self.lock()?;
        if !self.path_for(id).exists() && !self.staged_path_for(id).exists() {
            // A record disappears only at terminal retirement, after both
            // restoration and finalization succeeded.
            return Ok(RecoveryOutcome::AlreadyRecovered);
        }
        let record = self.load(id)?;
        let expected_sid = derive_profile_sid_string(&record.profile_name)
            .context("recovery profile identity is unavailable")?;
        ensure!(
            expected_sid == record.sid_string,
            "recovery record SID does not match its profile"
        );
        let object = ObjectHandle::open(Path::new(&record.object_path))?;
        ensure!(
            object.id()
                == ObjectId {
                    volume_serial: record.volume_serial,
                    file_index: record.file_index
                },
            "recovery object identity changed since the record was written"
        );
        let code = bounded_retry(
            || restore_dacl(object.handle(), &record),
            max_attempts.max(1),
        );
        ensure!(
            code == 0,
            "cannot restore recovered DACL: Win32 error {code}"
        );
        drop(object);
        // Finalize first: the record is the only durable proof that the
        // creator-owned profile still needs deletion.
        self.finalize_profile(&record)?;
        self.retire(id)?;
        Ok(RecoveryOutcome::Recovered)
    }

    /// Delete a profile only when the record proves this owner created it and
    /// no other record for the profile remains. A still-missing profile is
    /// final; every other failure is returned so the record is retained.
    fn finalize_profile(&self, record: &RecoveryRecord) -> Result<()> {
        if !record.profile_created_by_owner || self.pending_for_profile(&record.profile_name)? > 1 {
            return Ok(());
        }
        let name_w = wide(&record.profile_name);
        #[cfg(test)]
        if FORCE_FINALIZE_FAILURE.with(|cell| cell.get()) {
            anyhow::bail!("forced profile finalization failure (test injection)");
        }
        let code = bounded_retry(|| unsafe { DeleteAppContainerProfile(name_w.as_ptr()) }, 2);
        // ERROR_FILE_NOT_FOUND / PATH_NOT_FOUND / NOT_FOUND: already final.
        let already_gone = matches!(code as u32, 0x8007_0002 | 0x8007_0003 | 0x8007_0490);
        ensure!(
            code == 0 || already_gone,
            "cannot finalize AppContainer profile {}: HRESULT {code:#010x}",
            record.profile_name
        );
        Ok(())
    }
}

/// Exclusive lock token; released on drop.
pub struct StoreLock {
    handle: winapi::shared::ntdef::HANDLE,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { winapi::um::handleapi::CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Result of a batch publication: how many records are durable (staged or
/// committed) and how many reached their final committed name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchPublication {
    pub durable: usize,
    pub committed: usize,
    pub total: usize,
}

impl BatchPublication {
    /// True only when every record reached its committed name.
    pub fn complete(&self) -> bool {
        self.total > 0 && self.committed == self.total
    }

    /// True when every record is at least durably staged.
    pub fn all_durable(&self) -> bool {
        self.total > 0 && self.durable == self.total
    }
}

fn valid_record_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[cfg(test)]
std::thread_local! {
    static STAGE_FAIL_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    static COMMIT_FAIL_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    static FORCE_FINALIZE_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only fault injection for profile finalization.
#[cfg(test)]
pub(crate) fn force_finalize_failure(force: bool) {
    FORCE_FINALIZE_FAILURE.with(|cell| cell.set(force));
}

/// Test-only fault injection for publication phases.
fn injected_failure(commit: bool, index: usize) -> bool {
    #[cfg(test)]
    {
        if commit {
            COMMIT_FAIL_AT.with(|cell| cell.get() == index)
        } else {
            STAGE_FAIL_AT.with(|cell| cell.get() == index)
        }
    }
    #[cfg(not(test))]
    {
        let _ = (commit, index);
        false
    }
}

#[cfg(test)]
#[cfg(test)]
pub(crate) fn inject_publication_failure(stage_at: Option<usize>, commit_at: Option<usize>) {
    STAGE_FAIL_AT.with(|cell| cell.set(stage_at.unwrap_or(usize::MAX)));
    COMMIT_FAIL_AT.with(|cell| cell.set(commit_at.unwrap_or(usize::MAX)));
}

fn restore_dacl(handle: winapi::shared::ntdef::HANDLE, record: &RecoveryRecord) -> i32 {
    let sd = record.original_sd.as_ptr() as PSECURITY_DESCRIPTOR;
    let mut present: BOOL = FALSE;
    let mut defaulted: BOOL = FALSE;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let ok = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
    if ok == 0 {
        return -1;
    }
    let flags = DACL_SECURITY_INFORMATION
        | if record.protected {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
    unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            if present != 0 {
                dacl
            } else {
                std::ptr::null_mut()
            },
            std::ptr::null_mut(),
        ) as i32
    }
}

/// Protect `dir` with a DACL granting full control only to its owner and
/// SYSTEM. Done through a retained handle, like every security-critical write.
fn restrict_acl(dir: &Path) -> Result<()> {
    let object = ObjectHandle::open(dir)?;
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let error = unsafe {
        GetSecurityInfo(
            object.handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    ensure!(
        error == 0,
        "cannot read recovery directory security: Win32 error {error}"
    );
    let mut system: PSID = std::ptr::null_mut();
    let mut system_w = wide("S-1-5-18");
    let converted = unsafe { ConvertStringSidToSidW(system_w.as_mut_ptr(), &mut system) };
    if converted == 0 {
        unsafe { LocalFree(sd as *mut _) };
    }
    ensure!(
        converted != 0,
        "cannot resolve SYSTEM SID: {}",
        std::io::Error::last_os_error()
    );
    let mut explicit: [EXPLICIT_ACCESS_W; 2] = unsafe { std::mem::zeroed() };
    for (entry, trustee) in explicit.iter_mut().zip([owner, system]) {
        entry.grfAccessPermissions = winapi::um::winnt::FILE_ALL_ACCESS;
        entry.grfAccessMode = SET_ACCESS;
        entry.grfInheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
        entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
        entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
        entry.Trustee.ptstrName = trustee as *mut u16;
    }
    let mut merged: *mut ACL = std::ptr::null_mut();
    let error =
        unsafe { SetEntriesInAclW(2, explicit.as_mut_ptr(), std::ptr::null_mut(), &mut merged) };
    if error != 0 {
        unsafe {
            LocalFree(system as *mut _);
            LocalFree(sd as *mut _);
        }
    }
    ensure!(
        error == 0,
        "cannot build recovery directory ACL: Win32 error {error}"
    );
    let error = unsafe {
        SetSecurityInfo(
            object.handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            merged,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        LocalFree(merged as *mut _);
        LocalFree(system as *mut _);
        LocalFree(sd as *mut _);
    }
    ensure!(
        error == 0,
        "cannot protect recovery directory: Win32 error {error}"
    );
    Ok(())
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn integrity_detects_field_edits_but_is_explicitly_not_authenticity() {
        let record = RecoveryRecord::new(
            "d".repeat(64),
            "S-1-15-2-1".to_string(),
            "probe".to_string(),
            false,
            PathBuf::from(r"C:\probe"),
            ObjectId {
                volume_serial: 1,
                file_index: 2,
            },
            winapi::um::winnt::FILE_GENERIC_READ,
            0,
            false,
            vec![1, 2, 3],
        )
        .expect("record");
        record.verify().expect("fresh record verifies");
        let mut edited = record.clone();
        edited.access_mask = 0;
        assert!(
            edited.verify().is_err(),
            "an edited field must fail verification"
        );
        let mut stale = record.clone();
        stale.schema_version = RECOVERY_SCHEMA_VERSION + 1;
        assert!(
            stale.verify().is_err(),
            "an unknown schema must be rejected"
        );
    }

    fn sample(index: u8) -> RecoveryRecord {
        RecoveryRecord::new(
            "d".repeat(64),
            "S-1-15-2-1".to_string(),
            "p388-unit".to_string(),
            false,
            PathBuf::from(format!(r"C:\probe\{index}")),
            ObjectId {
                volume_serial: 1,
                file_index: index as u64,
            },
            winapi::um::winnt::FILE_GENERIC_READ,
            0,
            false,
            vec![1, 2, 3, 4],
        )
        .expect("record")
    }

    fn store() -> (tempfile::TempDir, RecoveryStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");
        (dir, store)
    }

    #[test]
    fn first_record_stage_failure_publishes_nothing() {
        let (_dir, store) = store();
        inject_publication_failure(Some(0), None);
        let publication = store.publish_batch(&[sample(1), sample(2)]).expect("batch");
        inject_publication_failure(None, None);
        assert!(!publication.complete());
        assert_eq!((publication.durable, publication.committed), (0, 0));
        assert!(store.pending().expect("pending").is_empty());
    }

    #[test]
    fn mid_batch_stage_failure_keeps_staged_records_recoverable() {
        let (_dir, store) = store();
        inject_publication_failure(Some(1), None);
        let publication = store.publish_batch(&[sample(1), sample(2)]).expect("batch");
        inject_publication_failure(None, None);
        assert_eq!(
            (
                publication.durable,
                publication.committed,
                publication.total
            ),
            (1, 0, 2)
        );
        assert_eq!(
            store.pending().expect("pending").len(),
            1,
            "the staged record is durable and loadable"
        );
    }

    #[test]
    fn commit_failure_leaves_every_record_durable() {
        let (_dir, store) = store();
        let records = [sample(1), sample(2)];
        inject_publication_failure(None, Some(1));
        let publication = store.publish_batch(&records).expect("batch");
        inject_publication_failure(None, None);
        assert_eq!((publication.durable, publication.committed), (2, 1));
        assert_eq!(store.pending().expect("pending").len(), 2);
        assert!(store.path_for(&records[0].record_id).exists());
        assert!(store.staged_path_for(&records[1].record_id).exists());
    }

    #[test]
    fn successful_batch_is_complete_and_retirement_removes_records() {
        let (_dir, store) = store();
        let records = [sample(1), sample(2)];
        let publication = store.publish_batch(&records).expect("batch");
        assert!(publication.complete() && publication.all_durable());
        assert_eq!(store.pending().expect("pending").len(), 2);
        for record in &records {
            store.retire(&record.record_id).expect("retire");
        }
        assert!(store.pending().expect("pending").is_empty());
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

    fn file_sd(path: &Path) -> Vec<u8> {
        use winapi::um::aclapi::GetNamedSecurityInfoW;
        use winapi::um::securitybaseapi::GetSecurityDescriptorLength;
        use winapi::um::winbase::LocalFree;
        use winapi::um::winnt::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

        let mut path_w = wide(&path.to_string_lossy());
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let mut acl: *mut winapi::um::winnt::ACL = std::ptr::null_mut();
        let error = unsafe {
            GetNamedSecurityInfoW(
                path_w.as_mut_ptr(),
                winapi::um::accctrl::SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut acl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(error, 0, "GetNamedSecurityInfoW");
        let len = unsafe { GetSecurityDescriptorLength(sd) } as usize;
        let bytes = unsafe { std::slice::from_raw_parts(sd as *const u8, len) }.to_vec();
        unsafe { LocalFree(sd as *mut _) };
        bytes
    }

    fn record(file: &Path, profile: &str, sid: &str, created: bool) -> RecoveryRecord {
        RecoveryRecord::new(
            "d".repeat(64),
            sid.to_string(),
            profile.to_string(),
            created,
            file.to_path_buf(),
            ObjectId::of_path(file).expect("identity"),
            winapi::um::winnt::FILE_GENERIC_READ,
            0,
            false,
            file_sd(file),
        )
        .expect("record")
    }

    fn real_profile() -> crate::workflow::appcontainer::AppContainerSandbox {
        crate::workflow::appcontainer::AppContainerSandbox::create(&format!(
            "p388-unit-{}",
            uuid::Uuid::new_v4()
        ))
        .expect("profile")
    }

    #[test]
    fn multi_grant_recovery_finalizes_only_after_the_last_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");
        let sandbox = real_profile();
        let profile = sandbox.name().to_string();
        let sid = sandbox.sid_string().to_string();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        std::fs::write(&first, b"x").expect("first");
        std::fs::write(&second, b"x").expect("second");
        let first_record = record(&first, &profile, &sid, true);
        let second_record = record(&second, &profile, &sid, true);
        store.persist(&first_record).expect("persist");
        store.persist(&second_record).expect("persist");
        assert_eq!(
            store.recover(&first_record.record_id, 2).expect("first"),
            RecoveryOutcome::Recovered
        );
        assert!(
            profile_exists(&profile),
            "profile kept while another record remains"
        );
        assert_eq!(
            store.recover(&second_record.record_id, 2).expect("second"),
            RecoveryOutcome::Recovered
        );
        assert!(
            !profile_exists(&profile),
            "the last record finalizes the creator-owned profile"
        );
    }

    #[test]
    fn recovery_never_deletes_a_non_owner_profile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");
        let sandbox = real_profile();
        let profile = sandbox.name().to_string();
        let file = dir.path().join("subject.txt");
        std::fs::write(&file, b"x").expect("file");
        let record = record(&file, &profile, sandbox.sid_string(), false);
        store.persist(&record).expect("persist");
        assert_eq!(
            store.recover(&record.record_id, 2).expect("recover"),
            RecoveryOutcome::Recovered
        );
        assert!(
            profile_exists(&profile),
            "a non-owner profile must never be deleted by recovery"
        );
    }

    #[test]
    fn finalization_failure_is_explicit_and_retryable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");
        let sandbox = real_profile();
        let profile = sandbox.name().to_string();
        let file = dir.path().join("subject.txt");
        std::fs::write(&file, b"x").expect("file");
        let record = record(&file, &profile, sandbox.sid_string(), true);
        store.persist(&record).expect("persist");
        force_finalize_failure(true);
        assert!(
            store.recover(&record.record_id, 2).is_err(),
            "finalization failure is explicit, never AlreadyRecovered"
        );
        force_finalize_failure(false);
        assert!(
            store.load(&record.record_id).is_ok(),
            "the durable record is retained after a failed finalization"
        );
        assert_eq!(
            store.recover(&record.record_id, 2).expect("retry"),
            RecoveryOutcome::Recovered
        );
        assert!(!profile_exists(&profile), "the retry finalizes the profile");
    }

    #[test]
    fn recovery_after_profile_deletion_before_record_retirement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");
        let sandbox = real_profile();
        let profile = sandbox.name().to_string();
        let file = dir.path().join("subject.txt");
        std::fs::write(&file, b"x").expect("file");
        let record = record(&file, &profile, sandbox.sid_string(), true);
        store.persist(&record).expect("persist");
        // Simulate a crash after profile deletion but before record retirement.
        drop(sandbox);
        assert!(
            !profile_exists(&profile),
            "the profile is gone before the record is retired"
        );
        assert_eq!(
            store.recover(&record.record_id, 2).expect("recover"),
            RecoveryOutcome::Recovered,
            "a missing profile is final, not an error and not AlreadyRecovered"
        );
        assert!(store.pending().expect("pending").is_empty());
    }
}
