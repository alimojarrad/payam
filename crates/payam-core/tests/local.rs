use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use payam_core::{Error, FileKind, OnConflict, Outcome, TransferOptions, local};

#[tokio::test]
async fn lists_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), "12345").unwrap();
    fs::create_dir(dir.path().join("folder")).unwrap();
    symlink("folder", dir.path().join("link")).unwrap();
    symlink("missing", dir.path().join("broken")).unwrap();

    let mut entries = local::list(dir.path()).await.unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let found: Vec<_> = entries
        .iter()
        .map(|e| (e.name.to_str().unwrap(), e.kind))
        .collect();
    assert_eq!(
        found,
        [
            ("broken", FileKind::Symlink),
            ("file", FileKind::File),
            ("folder", FileKind::Directory),
            ("link", FileKind::Symlink),
        ]
    );
    assert_eq!(entries[1].size, Some(5));
    assert!(entries[1].modified.is_some());

    assert!(local::is_folder(&dir.path().join("link")).await.unwrap());
    assert!(!local::is_folder(&dir.path().join("broken")).await.unwrap());
    let resolved = local::full_path(&dir.path().join("link")).await.unwrap();
    assert_eq!(resolved.file_name(), Some(OsStr::new("folder")));
}

#[tokio::test]
async fn missing_folders_are_reported() {
    let error = local::list(Path::new("/does/not/exist")).await.unwrap_err();
    assert!(matches!(error, Error::List { .. }), "{error:?}");
}

#[tokio::test]
async fn copies_a_file_and_respects_an_existing_one() {
    let dir = tempfile::tempdir().unwrap();
    let (source, target) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    fs::write(&source, "new").unwrap();
    fs::write(&target, "old").unwrap();

    let result = local::copy(&source, &target, &TransferOptions::default(), |_| {}).await;
    assert!(matches!(result, Err(Error::AlreadyExists { .. })));
    assert_eq!(fs::read(&target).unwrap(), b"old");

    let overwrite = TransferOptions {
        on_conflict: OnConflict::Overwrite,
        ..Default::default()
    };
    let result = local::copy(&source, &target, &overwrite, |_| {}).await;
    assert!(matches!(result, Ok(Outcome::Copied { .. })), "{result:?}");
    assert_eq!(fs::read(&target).unwrap(), b"new");

    // Replacing a file with itself must not lose it.
    local::copy(&source, &source, &overwrite, |_| {})
        .await
        .unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"new");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
