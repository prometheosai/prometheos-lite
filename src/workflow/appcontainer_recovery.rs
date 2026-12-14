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
pub const RECOVERY_SCHEMA_VERSION: u32 = 1;

/// One unresolved ACL restoration, durable across process restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub schema_version: u32,
    pub record_id: String,
    pub created_at: String,
    pub policy_digest: String,
    pub sid_string: String,
    pub profile_name: String,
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
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                self.schema_version,
                self.record_id,
                self.created_at,
                self.policy_digest,
                self.sid_string,
                self.profile_name,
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

    /// Atomically publish a record: unique temporary file, flushed to disk,
    /// then renamed over the final name.
    pub fn persist(&self, record: &RecoveryRecord) -> Result<()> {
        record.verify()?;
        let final_path = self.path_for(&record.record_id);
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
            std::fs::rename(&tmp, &final_path).context("cannot publish recovery record")
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn load(&self, id: &str) -> Result<RecoveryRecord> {
        ensure!(
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "recovery record id is not path-safe"
        );
        let path = self.path_for(id);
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

    pub fn pending(&self) -> Result<Vec<RecoveryRecord>> {
        let mut records = Vec::new();
        for entry in std::fs::read_dir(&self.root).context("cannot list recovery directory")? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
            {
                records.push(self.load(id)?);
            }
        }
        records.sort_by(|left, right| left.record_id.cmp(&right.record_id));
        Ok(records)
    }

    /// Explicit bounded recovery. The object identity and the profile-derived
    /// SID must still match the record before any DACL is touched.
    pub fn recover(&self, id: &str, max_attempts: usize) -> Result<RecoveryOutcome> {
        let path = self.path_for(id);
        if !path.exists() {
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
        std::fs::remove_file(&path).context("cannot retire recovered record")?;
        Ok(RecoveryOutcome::Recovered)
    }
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
}
