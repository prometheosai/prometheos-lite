//! Real Windows AppContainer boundary tests (issue #388, F05).
//!
//! These tests use disposable filesystem objects and a real AppContainer
//! profile/SID. They verify the installed ACE, exact access masks, inheritance
//! flags, preservation of unrelated ACEs, exact DACL restoration, handle-bound
//! restoration after path substitution, reparse rejection and terminal
//! lifecycle. They are Windows-only; on other platforms the file is empty and
//! no result is claimed.
#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use prometheos_lite::workflow::AuthorityLevel;
use prometheos_lite::workflow::appcontainer::{
    AppContainerLaunchContext, AppContainerSandbox, FsAccess, LifecycleState, authority_digest,
};
use prometheos_lite::workflow::appcontainer_recovery::RecoveryStore;
use prometheos_lite::workflow::portable_state::AuthoritySnapshot;

use winapi::shared::minwindef::DWORD;
use winapi::shared::sddl::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW, SDDL_REVISION_1,
};
use winapi::um::accctrl::SE_FILE_OBJECT;
use winapi::um::aclapi::GetNamedSecurityInfoW;
use winapi::um::securitybaseapi::{GetAce, GetAclInformation};
use winapi::um::userenv::{CreateAppContainerProfile, DeleteAppContainerProfile};
use winapi::um::winbase::LocalFree;
use winapi::um::winnt::PSID;
use winapi::um::winnt::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CONTAINER_INHERIT_ACE,
    DACL_SECURITY_INFORMATION, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OBJECT_INHERIT_ACE,
    PSECURITY_DESCRIPTOR,
};

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn authority(allowed: &[&str], forbidden: &[&str]) -> AuthoritySnapshot {
    let mut snapshot = AuthoritySnapshot {
        authority: AuthorityLevel::Execute,
        allowed_paths: allowed.iter().map(|s| s.to_string()).collect(),
        forbidden_paths: forbidden.iter().map(|s| s.to_string()).collect(),
        allow_dependency_changes: false,
        max_files_changed: None,
        max_lines_changed: None,
        policy_digest: None,
    };
    snapshot.policy_digest = Some(authority_digest(&snapshot));
    snapshot
}

fn context(
    workspace: &Path,
    recovery: &Path,
    authority: &AuthoritySnapshot,
) -> AppContainerLaunchContext {
    let store = RecoveryStore::open(&recovery.join("records")).expect("recovery store");
    // A short prefix: the context appends a UUID for per-invocation identity.
    AppContainerLaunchContext::install_with_recovery("p388", authority, workspace, store)
        .expect("install AppContainer boundary")
}

/// One ACE rendered as a comparable string (mask, flags, SID, type).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Ace {
    ace_type: u8,
    flags: u8,
    mask: DWORD,
    sid: String,
}

fn dacl(path: &Path) -> Vec<Ace> {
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
    assert_eq!(
        error,
        0,
        "GetNamedSecurityInfoW failed for {}: {error}",
        path.display()
    );
    assert!(!acl.is_null(), "DACL is null for {}", path.display());
    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetAclInformation(
            acl,
            &mut size as *mut _ as *mut _,
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as DWORD,
            AclSizeInformation,
        )
    };
    assert_ne!(ok, 0, "GetAclInformation failed");
    let mut aces = Vec::new();
    for index in 0..size.AceCount {
        let mut raw: winapi::shared::minwindef::LPVOID = std::ptr::null_mut();
        let ok = unsafe { GetAce(acl, index, &mut raw) };
        assert_ne!(ok, 0, "GetAce failed");
        let header = unsafe { &*(raw as *const winapi::um::winnt::ACE_HEADER) };
        if header.AceType != 0 && header.AceType != 1 {
            continue;
        }
        let allowed = raw as *const ACCESS_ALLOWED_ACE;
        let mask = unsafe { (*allowed).Mask };
        let sid: PSID = unsafe { &(*allowed).SidStart as *const DWORD as *mut _ };
        let mut sid_w: *mut u16 = std::ptr::null_mut();
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut sid_w) };
        assert_ne!(ok, 0, "ConvertSidToStringSidW failed");
        let len = (0..).take_while(|&i| unsafe { *sid_w.add(i) } != 0).count();
        let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(sid_w, len) }).unwrap();
        unsafe { LocalFree(sid_w as *mut _) };
        aces.push(Ace {
            ace_type: header.AceType,
            flags: header.AceFlags,
            mask,
            sid,
        });
    }
    unsafe { LocalFree(sd as *mut _) };
    aces.sort();
    aces
}

fn dacl_sddl(path: &Path) -> String {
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
    assert_ne!(
        ok, 0,
        "ConvertSecurityDescriptorToStringSecurityDescriptorW failed"
    );
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    let sddl = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).unwrap();
    unsafe {
        LocalFree(text as *mut _);
        LocalFree(sd as *mut _);
    }
    sddl
}

/// True when the profile no longer exists: creating it again succeeds, and the
/// probe profile is deleted immediately.
fn profile_absent(name: &str) -> bool {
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
    if hr == 0 {
        unsafe {
            DeleteAppContainerProfile(name_w.as_ptr());
            winapi::um::securitybaseapi::FreeSid(sid);
        }
        true
    } else {
        false
    }
}

#[test]
fn installs_exact_ace_preserves_unrelated_aces_and_restores_exact_dacl() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    let file = workspace.path().join("target.txt");
    std::fs::write(&file, b"probe").expect("file");
    let baseline = dacl(&file);
    let baseline_sddl = dacl_sddl(&file);
    let authority = authority(&[], &[]);
    let mut context = context(workspace.path(), recovery.path(), &authority);
    let sid = context.sid_string().to_string();
    let profile = context.profile_name().to_string();

    context
        .grant(&authority, &file, FsAccess::Read, false)
        .expect("grant");

    let installed = dacl(&file);
    let ours: Vec<&Ace> = installed.iter().filter(|ace| ace.sid == sid).collect();
    assert_eq!(ours.len(), 1, "exactly one AppContainer ACE");
    assert_eq!(ours[0].ace_type, 0, "allow ACE");
    assert_eq!(
        ours[0].mask, FILE_GENERIC_READ,
        "exact least-privilege mask"
    );
    assert_eq!(
        ours[0].flags & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE),
        0,
        "file grant must not be inheritable"
    );
    let others: Vec<Ace> = installed.into_iter().filter(|ace| ace.sid != sid).collect();
    assert_eq!(others, baseline, "unrelated ACEs preserved");

    context.cleanup().expect("cleanup");
    assert_eq!(context.state(), LifecycleState::Complete);
    assert_eq!(
        dacl_sddl(&file),
        baseline_sddl,
        "exact original DACL restored"
    );
    assert!(
        dacl(&file).iter().all(|ace| ace.sid != sid),
        "no residual ACE"
    );
    assert!(
        context.capabilities().is_err(),
        "capabilities closed after cleanup"
    );
    assert!(
        context
            .grant(&authority, &file, FsAccess::Read, false)
            .is_err(),
        "grants closed after cleanup"
    );
    context
        .cleanup()
        .expect("cleanup is idempotent once Complete");
    assert!(
        profile_absent(&profile),
        "AppContainer profile must not survive cleanup"
    );
}

#[test]
fn directory_grant_carries_inheritance_flags_and_restores_exactly() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    let dir = workspace.path().join("sandbox");
    std::fs::create_dir(&dir).expect("dir");
    let baseline_sddl = dacl_sddl(&dir);
    let authority = authority(&[], &[]);
    let mut context = context(workspace.path(), recovery.path(), &authority);
    let sid = context.sid_string().to_string();

    context
        .grant(&authority, &dir, FsAccess::ReadWrite, true)
        .expect("inheritable grant");
    let ours: Vec<Ace> = dacl(&dir)
        .into_iter()
        .filter(|ace| ace.sid == sid)
        .collect();
    assert_eq!(ours.len(), 1);
    assert_eq!(ours[0].mask, FILE_GENERIC_READ | FILE_GENERIC_WRITE);
    assert_eq!(
        ours[0].flags & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE),
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    );

    context.cleanup().expect("cleanup");
    assert_eq!(dacl_sddl(&dir), baseline_sddl);
}

#[test]
fn rejects_unauthorized_paths_and_stale_authority_before_mutating_acls() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    std::fs::create_dir_all(workspace.path().join("src/secret")).expect("dirs");
    std::fs::create_dir_all(workspace.path().join("other")).expect("dirs");
    let allowed_file = workspace.path().join("src/allowed.txt");
    let secret_file = workspace.path().join("src/secret/key.txt");
    let outside_file = workspace.path().join("other/outside.txt");
    for file in [&allowed_file, &secret_file, &outside_file] {
        std::fs::write(file, b"x").expect("file");
    }
    let authority = authority(&["src/**"], &["src/secret"]);
    let mut context = context(workspace.path(), recovery.path(), &authority);

    let before = dacl(&secret_file);
    assert!(
        context
            .grant(&authority, &secret_file, FsAccess::Read, false)
            .is_err(),
        "forbidden path"
    );
    assert_eq!(
        dacl(&secret_file),
        before,
        "rejected grant must not mutate the ACL"
    );
    assert!(
        context
            .grant(&authority, &outside_file, FsAccess::Read, false)
            .is_err(),
        "outside scope"
    );

    let mut stale = authority.clone();
    stale.allowed_paths.push("other/**".to_string());
    let before = dacl(&allowed_file);
    assert!(
        context
            .grant(&stale, &allowed_file, FsAccess::Read, false)
            .is_err(),
        "stale policy"
    );
    assert_eq!(
        dacl(&allowed_file),
        before,
        "stale policy must be rejected before mutation"
    );
    assert!(context.verify_policy(&stale).is_err());

    context
        .grant(&authority, &allowed_file, FsAccess::Read, false)
        .expect("authorized grant");
    context.cleanup().expect("cleanup");
}

#[test]
fn rejects_reparse_point_target_and_ancestor() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    let real = workspace.path().join("real");
    std::fs::create_dir(&real).expect("dir");
    let file = real.join("inside.txt");
    std::fs::write(&file, b"x").expect("file");
    let link = workspace.path().join("link");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .status()
        .expect("mklink");
    assert!(
        status.success(),
        "junction creation must succeed for this test to be meaningful"
    );
    let authority = authority(&[], &[]);
    let mut context = context(workspace.path(), recovery.path(), &authority);
    assert!(
        context
            .grant(&authority, &link.join("inside.txt"), FsAccess::Read, false)
            .is_err(),
        "a reparse-point ancestor must be rejected"
    );
    assert!(
        context
            .grant(&authority, &link, FsAccess::Read, false)
            .is_err(),
        "a reparse-point target must be rejected"
    );
    context.cleanup().expect("cleanup");
    let _ = std::fs::remove_dir(&link);
}

#[test]
fn profile_ownership_is_exclusive_and_standalone_drop_cleans_up() {
    let name = format!("p388-own-{}", uuid::Uuid::new_v4());
    let creator = AppContainerSandbox::create(&name).expect("creator");
    assert!(creator.profile_created(), "first creation is owned");
    let derived = AppContainerSandbox::create(&name).expect("derive");
    assert!(!derived.profile_created(), "a derived profile is not owned");
    drop(derived);
    assert!(
        !profile_absent(&name),
        "a derived owner must never delete the profile"
    );
    drop(creator);
    assert!(
        profile_absent(&name),
        "the creating owner deletes a standalone profile on drop"
    );
}

#[test]
fn inheritable_grant_requires_an_empty_directory() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    let dir = workspace.path().join("sandbox");
    std::fs::create_dir(&dir).expect("dir");
    std::fs::write(dir.join("child.txt"), b"x").expect("child");
    let baseline = dacl_sddl(&dir);
    let authority = authority(&[], &[]);
    let mut context = context(workspace.path(), recovery.path(), &authority);
    assert!(
        context
            .grant(&authority, &dir, FsAccess::ReadWrite, true)
            .is_err(),
        "a non-empty directory must be refused for an inheritable grant"
    );
    assert_eq!(
        dacl_sddl(&dir),
        baseline,
        "the refusal happens before any ACL mutation"
    );
    context.cleanup().expect("cleanup");
}

#[test]
fn restore_targets_the_retained_handle_after_path_substitution() {
    let workspace = tempfile::tempdir().expect("workspace");
    let recovery = tempfile::tempdir().expect("recovery");
    let file = workspace.path().join("subject.txt");
    std::fs::write(&file, b"original").expect("file");
    let original_baseline = dacl_sddl(&file);
    let authority = authority(&[], &[]);
    let mut context = context(workspace.path(), recovery.path(), &authority);
    let sid = context.sid_string().to_string();
    context
        .grant(&authority, &file, FsAccess::Read, false)
        .expect("grant");

    let moved = workspace.path().join("moved.txt");
    std::fs::rename(&file, &moved).expect("rename");
    std::fs::write(&file, b"substitute").expect("substitute");
    let substitute_baseline = dacl_sddl(&file);

    context.cleanup().expect("cleanup");
    assert_eq!(
        dacl_sddl(&moved),
        original_baseline,
        "the retained handle restores the original object, not the path"
    );
    assert_eq!(
        dacl_sddl(&file),
        substitute_baseline,
        "the substituted object is never touched"
    );
    assert!(dacl(&moved).iter().all(|ace| ace.sid != sid));
}
