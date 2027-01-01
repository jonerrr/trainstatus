use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use super::support::TempDir;
use crate::storage::format::LOCK_FILE_NAME;
use crate::storage::store::Storage;

#[test]
fn storage_open_creates_root_and_owner_directories() {
    let root = TempDir::new();
    let storage = Storage::open(root.path()).unwrap();
    assert_eq!(storage.root(), root.path());

    let ops = storage.directory("operations").unwrap();
    assert_eq!(ops, root.path().join("operations"));
    assert!(ops.is_dir());
    assert!(root.path().join(LOCK_FILE_NAME).is_file());
}

#[test]
fn storage_rejects_unsafe_owner_names() {
    let root = TempDir::new();
    let storage = Storage::open(root.path()).unwrap();
    assert!(storage.directory("").is_err());
    assert!(storage.directory("../escape").is_err());
    assert!(storage.directory("ops/extra").is_err());
}

#[test]
fn reopen_removes_only_recognized_abandoned_publications() {
    let root = TempDir::new();
    let external = TempDir::new();
    let storage = Storage::open(root.path()).unwrap();
    let hash = "a".repeat(64);
    let abandoned = [
        format!("operations/mta_bus/blocks/.{hash}.trsb.12-0.trst-part"),
        "operations/mta_bus/.journal.12-1.trst-part".into(),
        "operations/mta_bus/checkpoint/.manifest.trst.12-2.trst-part".into(),
        "operations/mta_bus/archive/.manifest.trst.12-4.trst-part".into(),
        format!("alerts/mta_bus/blocks/.{hash}.trsb.12-5.trst-part"),
        "alerts/mta_bus/.manifest.trst.12-6.trst-part".into(),
        "network/.current.trst.12-10.trst-part".into(),
        format!("network/blobs/.{hash}.trst.12-11.trst-part"),
        format!("network/shapes/mta_bus/.{hash}.trsb.12-12.trst-part"),
        "network/shapes/mta_bus/.index.trst.12-15.trst-part".into(),
        "native/mta_bus/2026-06-01/.manifest.trst.12-18.trst-part".into(),
        format!("native/mta_bus/2026-06-01/blocks/.{hash}.trsb.12-19.trst-part"),
    ];
    for path in &abandoned {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"abandoned").unwrap();
    }
    let preserved = [
        format!("operations/mta_bus/blocks/{hash}.trsb"),
        "operations/mta_bus/blocks/.unknown.12-1.part".into(),
        "operations/mta_bus/blocks/.aaaaaaaa.12-1.part".into(),
        "network/.current.trst.x-1.trst-part".into(),
        "network/.unrelated.12-1.part".into(),
        "network/..12-1.trst-part".into(),
        "other/.journal.12-1.trst-part".into(),
        "alerts/mta_bus/manifest.trst".into(),
    ];
    for path in &preserved {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"keep").unwrap();
    }
    let outside_temp = external.path().join(".journal.12-1.trst-part");
    fs::write(&outside_temp, b"outside").unwrap();
    symlink(external.path(), root.path().join("operations/njt_bus")).unwrap();
    let link = root
        .path()
        .join("alerts/mta_bus/.manifest.trst.12-20.trst-part");
    symlink(&outside_temp, &link).unwrap();
    drop(storage);

    let _reopened = Storage::open(root.path()).unwrap();
    for path in &abandoned {
        assert!(!root.path().join(path).exists(), "{path}");
    }
    for path in &preserved {
        assert_eq!(fs::read(root.path().join(path)).unwrap(), b"keep", "{path}");
    }
    assert_eq!(fs::read(&outside_temp).unwrap(), b"outside");
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
}

#[test]
fn rejected_second_open_preserves_active_publication() {
    let root = TempDir::new();
    let storage = Storage::open(root.path()).unwrap();
    let dir = storage.directory("alerts").unwrap().join("mta_bus");
    fs::create_dir_all(&dir).unwrap();
    let temp = dir.join(".manifest.trst.123-4.trst-part");
    std::fs::write(&temp, b"active").unwrap();

    assert!(Storage::open(root.path()).is_err());
    assert_eq!(std::fs::read(temp).unwrap(), b"active");
}

#[test]
fn pairing_resumes_after_interruption_but_never_claims_unmarked_history() {
    let data = TempDir::new();
    let archive = TempDir::new();
    let storage = Storage::open(data.path()).unwrap();
    let native = archive.path().join("native");
    fs::create_dir(&native).unwrap();
    let temp = native.join(".archive-id.42-1.trst-part");
    fs::write(&temp, b"incomplete").unwrap();
    let local = storage.directory("operations").unwrap().join("archive-id");
    let id = uuid::Uuid::now_v7().to_string();
    fs::write(local, &id).unwrap();
    drop(storage.open_archive(archive.path()).unwrap());
    assert_eq!(
        fs::read_to_string(native.join("archive-id"))
            .unwrap()
            .trim(),
        id
    );
    assert!(!temp.exists());

    let unpaired = TempDir::new();
    let day = unpaired.path().join("native/njt_bus/2026-06-01");
    fs::create_dir_all(&day).unwrap();
    let pending = day.join(".manifest.trst.42-1.trst-part");
    fs::write(&pending, b"other writer").unwrap();
    assert!(storage.open_archive(unpaired.path()).is_err());
    assert_eq!(fs::read(pending).unwrap(), b"other writer");
    assert!(!unpaired.path().join("native/archive-id").exists());
}
