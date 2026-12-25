use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use super::*;

fn make_dir(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    std::fs::create_dir(&path).expect("workspace");
    path
}

fn key_of(workspace: &Path) -> String {
    let canonical = workspace.canonicalize().expect("canonical");
    blake3::hash(canonical.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string()
}

fn record_path(root: &Path, workspace: &Path) -> PathBuf {
    root.join("scopes").join(key_of(workspace))
}

#[test]
fn a_workspace_keeps_its_scope_across_reopening_and_a_symlinked_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let workspace = make_dir(tmp.path(), "ws");
    let link = tmp.path().join("ws-link");
    symlink(&workspace, &link).unwrap();

    let first = SessionScope::open(&root, &workspace).unwrap();
    assert_eq!(first, SessionScope::open(&root, &workspace).unwrap());
    assert_eq!(first, SessionScope::open(&root, &link).unwrap());

    assert_eq!(first.hex().len(), 32);
    assert!(
        first
            .hex()
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_eq!(
        first.principal().as_str(),
        format!("session-{}", first.hex())
    );

    let file = record_path(&root, &workspace);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), first.hex());
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o7777, 0o600);
    let scopes = std::fs::metadata(root.join("scopes")).unwrap();
    assert_eq!(scopes.mode() & 0o7777, 0o700);
    assert_eq!(
        std::fs::read_dir(root.join("scopes")).unwrap().count(),
        1,
        "no temporary file is left behind"
    );
}

#[test]
fn two_workspaces_have_two_scopes_and_the_key_is_the_full_path_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let a = make_dir(tmp.path(), "a");
    let b = make_dir(tmp.path(), "b");
    assert_ne!(
        SessionScope::open(&root, &a).unwrap(),
        SessionScope::open(&root, &b).unwrap()
    );
    assert_eq!(key_of(&a).len(), 64);
    assert!(record_path(&root, &a).is_file());
    assert!(record_path(&root, &b).is_file());
}

#[test]
fn a_workspace_that_cannot_be_canonicalized_is_refused_and_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let error = SessionScope::open(&root, &tmp.path().join("missing")).unwrap_err();
    assert!(matches!(error, ScopeError::Workspace(_)), "{error:?}");
    assert!(!root.exists());
}

#[test]
fn sixteen_threads_racing_on_the_first_creation_agree_on_one_scope() {
    for _ in 0..10 {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("conversation");
        let workspace = make_dir(tmp.path(), "ws");
        let barrier = Arc::new(Barrier::new(16));
        let opens: Vec<_> = (0..16)
            .map(|_| {
                let (root, workspace, barrier) =
                    (root.clone(), workspace.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    SessionScope::open(&root, &workspace)
                })
            })
            .collect();
        let scopes: Vec<_> = opens
            .into_iter()
            .map(|open| open.join().unwrap().expect("every racer opens a scope"))
            .collect();
        assert!(scopes.iter().all(|scope| *scope == scopes[0]));
        assert_eq!(
            std::fs::read_to_string(record_path(&root, &workspace)).unwrap(),
            scopes[0].hex()
        );
        assert_eq!(std::fs::read_dir(root.join("scopes")).unwrap().count(), 1);
    }
}

/// The bytes, mode and kind of a path, without following a link.
fn snapshot(path: &Path) -> (Vec<u8>, u32, bool) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    let bytes = if meta.is_file() {
        std::fs::read(path).unwrap()
    } else if meta.is_symlink() {
        std::fs::read_link(path)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()
    } else {
        Vec::new()
    };
    (bytes, meta.mode(), meta.is_symlink())
}

/// A record the scope refuses is never replaced, repaired or removed.
fn assert_refused_unchanged(root: &Path, workspace: &Path, expect: fn(&ScopeError) -> bool) {
    let path = record_path(root, workspace);
    let before = snapshot(&path);
    let error = SessionScope::open(root, workspace).unwrap_err();
    assert!(expect(&error), "{error:?}");
    assert_eq!(snapshot(&path), before);
    let again = SessionScope::open(root, workspace).unwrap_err();
    assert!(expect(&again), "{again:?}");
    assert_eq!(snapshot(&path), before);
}

fn plant(root: &Path, workspace: &Path, text: &[u8], mode: u32) -> PathBuf {
    let dir = root.join("scopes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = record_path(root, workspace);
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

const VALID: &[u8] = b"0123456789abcdef0123456789abcdef";

fn is_unsafe(error: &ScopeError) -> bool {
    matches!(error, ScopeError::Unsafe(_))
}

fn is_malformed(error: &ScopeError) -> bool {
    matches!(error, ScopeError::Malformed)
}

#[test]
fn a_record_with_a_wrong_mode_is_refused_and_left_unchanged() {
    for mode in [0o644, 0o640, 0o660, 0o604, 0o400, 0o700] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("conversation");
        let workspace = make_dir(tmp.path(), "ws");
        plant(&root, &workspace, VALID, mode);
        assert_refused_unchanged(&root, &workspace, is_unsafe);
    }
}

#[test]
fn a_record_that_is_a_link_is_refused_and_neither_it_nor_its_target_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let workspace = make_dir(tmp.path(), "ws");
    let target = tmp.path().join("target");
    std::fs::write(&target, VALID).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let scopes = root.join("scopes");
    std::fs::create_dir_all(&scopes).unwrap();
    std::fs::set_permissions(&scopes, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&target, record_path(&root, &workspace)).unwrap();

    let target_before = snapshot(&target);
    assert_refused_unchanged(&root, &workspace, is_unsafe);
    assert_eq!(snapshot(&target), target_before);
}

#[test]
fn a_record_that_is_a_directory_is_refused_and_left_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let workspace = make_dir(tmp.path(), "ws");
    let scopes = root.join("scopes");
    std::fs::create_dir_all(&scopes).unwrap();
    std::fs::set_permissions(&scopes, std::fs::Permissions::from_mode(0o700)).unwrap();
    let record = record_path(&root, &workspace);
    std::fs::create_dir(&record).unwrap();
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_refused_unchanged(&root, &workspace, is_unsafe);
    assert!(record.is_dir());
}

#[test]
fn a_malformed_record_is_refused_and_left_unchanged() {
    let texts: [&[u8]; 8] = [
        b"",
        b"0123456789abcdef",
        b"0123456789abcdef0123456789abcdef\n",
        b"0123456789abcdef0123456789abcdef0",
        b"0123456789ABCDEF0123456789ABCDEF",
        b"0123456789abcdef0123456789abcdeg",
        b"not an identifier at all, really",
        b"\xff\xfe0123456789abcdef0123456789ab",
    ];
    for text in texts {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("conversation");
        let workspace = make_dir(tmp.path(), "ws");
        plant(&root, &workspace, text, 0o600);
        assert_refused_unchanged(&root, &workspace, is_malformed);
    }
}

#[test]
fn a_scopes_directory_that_is_open_to_others_or_a_link_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = make_dir(tmp.path(), "ws");

    let open_root = tmp.path().join("open");
    let open_scopes = open_root.join("scopes");
    std::fs::create_dir_all(&open_scopes).unwrap();
    std::fs::set_permissions(&open_scopes, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = SessionScope::open(&open_root, &workspace).unwrap_err();
    assert!(is_unsafe(&error), "{error:?}");
    assert_eq!(std::fs::read_dir(&open_scopes).unwrap().count(), 0);

    let linked_root = tmp.path().join("linked");
    let elsewhere = make_dir(tmp.path(), "elsewhere");
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(&linked_root).unwrap();
    symlink(&elsewhere, linked_root.join("scopes")).unwrap();
    let error = SessionScope::open(&linked_root, &workspace).unwrap_err();
    assert!(is_unsafe(&error), "{error:?}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn an_unsafe_record_directory_is_refused_and_left_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = make_dir(tmp.path(), "ws");

    // A link: refused, and nothing is written at its target.
    let root = tmp.path().join("linked");
    let scope = SessionScope::open(&root, &workspace).unwrap();
    let target = make_dir(tmp.path(), "target");
    symlink(&target, root.join(scope.hex())).unwrap();
    let error = scope.record_dir(&root).unwrap_err();
    assert!(is_unsafe(&error), "{error:?}");
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    assert_eq!(std::fs::read_link(root.join(scope.hex())).unwrap(), target);

    // Another mode: refused, not repaired.
    let root = tmp.path().join("open");
    let scope = SessionScope::open(&root, &workspace).unwrap();
    let dir = root.join(scope.hex());
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
    let error = scope.record_dir(&root).unwrap_err();
    assert!(is_unsafe(&error), "{error:?}");
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o750);

    // A file: refused, not replaced.
    let root = tmp.path().join("file");
    let scope = SessionScope::open(&root, &workspace).unwrap();
    let file = root.join(scope.hex());
    std::fs::write(&file, b"keep").unwrap();
    assert!(scope.record_dir(&root).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");
}

#[test]
fn the_record_directory_is_private_and_named_by_the_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("conversation");
    let workspace = make_dir(tmp.path(), "ws");
    let scope = SessionScope::open(&root, &workspace).unwrap();
    let dir = scope.record_dir(&root).unwrap();
    assert_eq!(dir, root.join(scope.hex()));
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(scope.record_dir(&root).unwrap(), dir, "reusing it is fine");
}
