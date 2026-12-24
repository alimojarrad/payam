mod common;

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, SystemTime};

use common::TestServer;
use payam_core::{Connection, Entry, Error, FileKind, SftpSession};

async fn session(server: &TestServer) -> (Connection, SftpSession) {
    let connection = Connection::open("good", server.options()).await.unwrap();
    let sftp = connection.sftp().await.unwrap();
    (connection, sftp)
}

fn find<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
    entries.iter().find(|entry| entry.name == name).unwrap()
}

#[tokio::test]
async fn lists_files_with_their_details() {
    let server = TestServer::start();
    let folder = server.folder();
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::write(folder.join("report.txt"), "hello").unwrap();
    let file = File::options()
        .write(true)
        .open(folder.join("report.txt"))
        .unwrap();
    file.set_modified(modified).unwrap();
    file.set_permissions(Permissions::from_mode(0o640)).unwrap();
    fs::create_dir(folder.join("photos")).unwrap();
    symlink("missing", folder.join("link")).unwrap();
    fs::write(folder.join(".hidden"), "").unwrap();

    let (_connection, sftp) = session(&server).await;
    let entries = sftp.list(&folder).await.unwrap();

    assert_eq!(entries.len(), 4);
    assert_eq!(
        find(&entries, "report.txt"),
        &Entry {
            name: "report.txt".into(),
            kind: FileKind::File,
            size: Some(5),
            mode: Some(0o640),
            modified: Some(modified),
        }
    );
    assert_eq!(find(&entries, "photos").kind, FileKind::Directory);
    assert_eq!(find(&entries, "link").kind, FileKind::Symlink);
    assert_eq!(find(&entries, ".hidden").size, Some(0));
}

#[tokio::test]
async fn keeps_unusual_names_intact() {
    let server = TestServer::start();
    let folder = server.folder();
    let names: [&[u8]; 4] = [
        "پیام.txt".as_bytes(),
        b"two\nlines",
        b" spaces ",
        b"not-utf8-\xff",
    ];
    for name in names {
        fs::write(folder.join(OsStr::from_bytes(name)), "").unwrap();
    }

    let (_connection, sftp) = session(&server).await;
    let entries = sftp.list(&folder).await.unwrap();

    assert_eq!(entries.len(), names.len());
    for name in names {
        assert!(entries.iter().any(|e| e.name.as_bytes() == name));
    }
}

#[tokio::test]
async fn lists_folders_larger_than_one_reply() {
    let server = TestServer::start();
    let folder = server.folder();
    for number in 0..2_000 {
        fs::write(folder.join(number.to_string()), "").unwrap();
    }

    let (_connection, sftp) = session(&server).await;
    assert_eq!(sftp.list(&folder).await.unwrap().len(), 2_000);
}

#[tokio::test]
async fn missing_folder_is_an_error_and_the_session_survives() {
    let server = TestServer::start();
    let folder = server.folder();
    let (_connection, sftp) = session(&server).await;

    let missing = folder.join("missing");
    match sftp.list(&missing).await {
        Err(Error::List { path, .. }) => assert_eq!(path, missing),
        other => panic!("unexpected result: {other:?}"),
    }
    assert!(sftp.list(&folder).await.unwrap().is_empty());
}
