use std::{
    fs as std_fs,
    os::unix::fs::{PermissionsExt, symlink},
    time::{Duration, SystemTime},
};

use super::*;

fn fixture() -> tempfile::TempDir {
    let root = tempfile::Builder::new()
        .permissions(std_fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    for directory in [REQUEST_DIR, RESPONSE_DIR] {
        let path = root.path().join(directory);
        std_fs::create_dir(&path).unwrap();
        std_fs::set_permissions(path, std_fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

fn write_at(root: &Path, directory: &str, name: &str, content: &[u8]) -> std::path::PathBuf {
    let path = root.join(directory).join(name);
    std_fs::write(&path, content).unwrap();
    std_fs::set_permissions(&path, std_fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[test]
fn request_read_is_confined_to_private_spool_and_consumed_once() {
    let root = fixture();
    let spool = Spool { root: root.path() };
    let name = format!("req_{}.json", Uuid::now_v7());
    let request = format!("{BRIDGE_REQUEST_DIR}/{name}");
    let stored = write_at(root.path(), REQUEST_DIR, &name, b"{}");
    let alias = format!("{BRIDGE_REQUEST_DIR}/./{name}");
    assert!(matches!(
        spool.read_request(&alias, true),
        Err(SpoolError::InvalidRequestPath)
    ));
    assert_eq!(spool.read_request(&request, true).unwrap(), b"{}");
    assert!(!stored.exists());
    assert!(matches!(
        spool.read_request(&request, true),
        Err(SpoolError::Filesystem(Errno::NOENT))
    ));

    let outside_spool = write_at(root.path(), "", "sentinel.json", b"\"unchanged\"");
    symlink(&outside_spool, &stored).unwrap();
    assert!(spool.read_request(&request, true).is_err());
    assert_eq!(std_fs::read(outside_spool).unwrap(), b"\"unchanged\"");
}

#[test]
fn spilled_reply_receipt_commits_to_exact_private_bytes() {
    let root = fixture();
    let spool = Spool { root: root.path() };
    let content = vec![b'z'; 80 * 1024];
    let receipt = spool.store_response(&content).unwrap();
    let id = bridge_file_id(&receipt.response_file, BridgeFileKind::Response).unwrap();
    let path = root
        .path()
        .join(RESPONSE_DIR)
        .join(format!("resp_{id}.json"));
    let stored = std_fs::read(&path).unwrap();
    assert_eq!(
        std_fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(receipt.size_bytes, stored.len());
    assert_eq!(receipt.sha256, hex::encode(Sha256::digest(&stored)));
    assert_eq!(stored, content);
    assert!(matches!(
        spool.store_response(&vec![0; BRIDGE_MAX_BYTES + 1]),
        Err(SpoolError::TooLarge)
    ));
}

#[test]
fn prune_only_removes_expired_regular_spool_entries() {
    let root = fixture();
    let spool = Spool { root: root.path() };
    let old = write_at(
        root.path(),
        REQUEST_DIR,
        &format!("req_{}.json", Uuid::now_v7()),
        b"{}",
    );
    let fresh = write_at(
        root.path(),
        RESPONSE_DIR,
        &format!("resp_{}.json", Uuid::now_v7()),
        b"{}",
    );
    let unrelated = write_at(root.path(), REQUEST_DIR, "unrelated.json", b"{}");
    let linked = root
        .path()
        .join(RESPONSE_DIR)
        .join(format!("resp_{}.json", Uuid::now_v7()));
    symlink(&unrelated, &linked).unwrap();
    for path in [&old, &unrelated] {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
    }
    File::open(&fresh)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1200))
        .unwrap();

    spool.prune(1500).unwrap();
    assert!(!old.exists());
    assert!(fresh.exists());
    assert!(unrelated.exists());
    assert!(linked.is_symlink());
}
