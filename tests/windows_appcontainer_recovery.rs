//! Real Windows durable-recovery tests (issue #388, F06).
//!
//! These tests use a real AppContainer profile SID, a real file DACL and the
//! on-disk recovery store. They cover recovery after owner/process loss,
//! idempotent replay, corruption, tampering, wrong object identity, wrong SID,
//! repeated failure and a genuine child-process restart. Windows-only.
#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use prometheos_lite::workflow::appcontainer::AppContainerSandbox;
use prometheos_lite::workflow::appcontainer::ObjectId;
use prometheos_lite::workflow::appcontainer_recovery::{
    RECOVERY_SCHEMA_VERSION, RecoveryOutcome, RecoveryRecord, RecoveryStore,
};

use winapi::shared::minwindef::DWORD;
use winapi::shared::sddl::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSidToSidW, SDDL_REVISION_1,
};
use winapi::um::accctrl::{
    EXPLICIT_ACCESS_W, NO_INHERITANCE, SE_FILE_OBJECT, SET_ACCESS, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN,
};
use winapi::um::aclapi::{GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW};
use winapi::um::winbase::LocalFree;
use winapi::um::winnt::PSID;
use winapi::um::winnt::{ACL, DACL_SECURITY_INFORMATION, FILE_GENERIC_READ, PSECURITY_DESCRIPTOR};

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn sddl(path: &Path) -> String {
    let mut path_w = wide(&path.to_string_lossy());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let error = unsafe {
        GetNamedSecurityInfoW(
            path_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut acl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(error, 0, "GetNamedSecurityInfoW: {error}");
    let mut text: *mut u16 = std::ptr::null_mut();
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1 as DWORD,
            DACL_SECURITY_INFORMATION,
            &mut text,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "SDDL conversion failed");
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).unwrap();
    unsafe {
        LocalFree(text as *mut _);
        LocalFree(sd as *mut _);
    }
    result
}

fn original_sd(path: &Path) -> Vec<u8> {
    let mut path_w = wide(&path.to_string_lossy());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let error = unsafe {
        GetNamedSecurityInfoW(
            path_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut acl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(error, 0);
    let len = unsafe { winapi::um::securitybaseapi::GetSecurityDescriptorLength(sd) } as usize;
    let bytes = unsafe { std::slice::from_raw_parts(sd as *const u8, len) }.to_vec();
    unsafe { LocalFree(sd as *mut _) };
    bytes
}

/// Install a real allow ACE for `sid_string` on `path`.
fn install_ace(path: &Path, sid_string: &str) {
    let mut sid: PSID = std::ptr::null_mut();
    let mut sid_w = wide(sid_string);
    assert_ne!(
        unsafe { ConvertStringSidToSidW(sid_w.as_mut_ptr(), &mut sid) },
        0
    );
    let mut path_w = wide(&path.to_string_lossy());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let error = unsafe {
        GetNamedSecurityInfoW(
            path_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut acl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(error, 0);
    let mut explicit: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
    explicit.grfAccessPermissions = FILE_GENERIC_READ;
    explicit.grfAccessMode = SET_ACCESS;
    explicit.grfInheritance = NO_INHERITANCE;
    explicit.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    explicit.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    explicit.Trustee.ptstrName = sid as *mut u16;
    let mut merged: *mut ACL = std::ptr::null_mut();
    let error = unsafe { SetEntriesInAclW(1, &mut explicit, acl, &mut merged) };
    assert_eq!(error, 0);
    let error = unsafe {
        SetNamedSecurityInfoW(
            path_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            merged,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        LocalFree(merged as *mut _);
        LocalFree(sd as *mut _);
        LocalFree(sid as *mut _);
    }
    assert_eq!(error, 0);
}

fn record_for(path: &Path, sandbox: &AppContainerSandbox) -> RecoveryRecord {
    RecoveryRecord::new(
        "d".repeat(64),
        sandbox.sid_string().to_string(),
        sandbox.name().to_string(),
        true,
        path.to_path_buf(),
        ObjectId::of_path(path).expect("identity"),
        FILE_GENERIC_READ,
        0,
        false,
        original_sd(path),
    )
    .expect("record")
}

fn sandbox() -> AppContainerSandbox {
    AppContainerSandbox::create(&format!("p388-rec-{}", uuid::Uuid::new_v4())).expect("profile")
}

#[test]
fn recovers_original_dacl_after_owner_loss_and_replays_idempotently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("subject.txt");
    std::fs::write(&file, b"x").expect("file");
    let baseline = sddl(&file);
    let sandbox = sandbox();
    let record = record_for(&file, &sandbox);
    install_ace(&file, sandbox.sid_string());
    assert!(
        sddl(&file).contains(sandbox.sid_string()),
        "real ACE installed"
    );

    let store_path = dir.path().join("recovery");
    {
        let store = RecoveryStore::open(&store_path).expect("store");
        store.persist(&record).expect("persist");
        assert!(
            !sddl(&store_path).contains(";;;BU)") && !sddl(&store_path).contains(";;;WD)"),
            "recovery directory must not grant Users or Everyone: {}",
            sddl(&store_path)
        );
    }
    // Fresh owner after the in-memory store is gone: recovery is from disk.
    let store = RecoveryStore::open(&store_path).expect("reopen");
    assert_eq!(
        store.recover(&record.record_id, 3).expect("recover"),
        RecoveryOutcome::Recovered
    );
    assert_eq!(sddl(&file), baseline, "exact original DACL restored");
    assert_eq!(
        store.recover(&record.record_id, 3).expect("replay"),
        RecoveryOutcome::AlreadyRecovered
    );
}

#[test]
fn rejects_tampered_malformed_and_stale_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("subject.txt");
    std::fs::write(&file, b"x").expect("file");
    let sandbox = sandbox();
    let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");

    let record = record_for(&file, &sandbox);
    store.persist(&record).expect("persist");
    let record_path = store.root().join(format!("{}.json", record.record_id));
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    value["access_mask"] = serde_json::json!(0);
    std::fs::write(&record_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(
        store.load(&record.record_id).is_err(),
        "tampered record rejected"
    );

    std::fs::write(&record_path, b"not json").unwrap();
    assert!(
        store.load(&record.record_id).is_err(),
        "malformed record rejected"
    );

    let mut stale = record.clone();
    stale.schema_version = RECOVERY_SCHEMA_VERSION + 1;
    std::fs::write(&record_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(
        store.load(&record.record_id).is_err(),
        "stale schema rejected"
    );
}

#[test]
fn rejects_substituted_object_and_wrong_sid() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("subject.txt");
    std::fs::write(&file, b"x").expect("file");
    let sandbox = sandbox();
    let store = RecoveryStore::open(&dir.path().join("recovery")).expect("store");

    let record = record_for(&file, &sandbox);
    std::fs::remove_file(&file).expect("remove");
    std::fs::write(&file, b"replacement").expect("recreate");
    store.persist(&record).expect("persist");
    assert!(
        store.recover(&record.record_id, 1).is_err(),
        "a substituted object identity must be rejected"
    );
    assert!(
        store.recover(&record.record_id, 1).is_err(),
        "repeated failure stays honest"
    );
    assert!(
        store.load(&record.record_id).is_ok(),
        "failed recovery keeps the record"
    );

    std::fs::remove_file(&file).expect("remove");
    std::fs::write(&file, b"x").expect("recreate");
    let wrong_sid = RecoveryRecord::new(
        "d".repeat(64),
        "S-1-15-2-999-999".to_string(),
        sandbox.name().to_string(),
        true,
        file.clone(),
        ObjectId::of_path(&file).expect("identity"),
        FILE_GENERIC_READ,
        0,
        false,
        original_sd(&file),
    )
    .expect("wrong-sid record");
    store.persist(&wrong_sid).expect("persist wrong-sid record");
    assert!(
        store.recover(&wrong_sid.record_id, 1).is_err(),
        "a SID that does not match the profile identity must be rejected"
    );
}

#[test]
fn recovery_after_process_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("subject.txt");
    std::fs::write(&file, b"x").expect("file");
    let baseline = sddl(&file);
    let sandbox = sandbox();
    let record = record_for(&file, &sandbox);
    install_ace(&file, sandbox.sid_string());
    let store_path = dir.path().join("recovery");
    let store = RecoveryStore::open(&store_path).expect("store");
    store.persist(&record).expect("persist");
    drop(store);

    let exe = std::env::current_exe().expect("test executable");
    let status = std::process::Command::new(exe)
        .args(["--exact", "recovery_child_helper", "--nocapture"])
        .env("PR388_RECOVERY_ROOT", &store_path)
        .env("PR388_RECORD_ID", &record.record_id)
        .status()
        .expect("spawn child");
    assert!(status.success(), "child process recovery must succeed");
    let outcome = std::fs::read_to_string(store_path.join("outcome.txt")).expect("child outcome");
    assert_eq!(outcome, "Recovered");
    assert_eq!(
        sddl(&file),
        baseline,
        "child process restored the original DACL"
    );
}

/// Child half of `recovery_after_process_restart`; a no-op in normal runs.
#[test]
fn recovery_child_helper() {
    let Ok(root) = std::env::var("PR388_RECOVERY_ROOT") else {
        return;
    };
    let id = std::env::var("PR388_RECORD_ID").expect("record id");
    let store = RecoveryStore::open(Path::new(&root)).expect("store");
    let outcome = store.recover(&id, 3).expect("recover in child");
    std::fs::write(Path::new(&root).join("outcome.txt"), format!("{outcome:?}")).expect("outcome");
}
