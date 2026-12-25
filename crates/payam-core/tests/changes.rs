//! The same changes, made on a server and on this computer.

mod common;

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::TestServer;
use payam_core::{Error, SftpSession, local};

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn is_there(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

enum Files {
    Local,
    Remote(Box<SftpSession>),
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $type:ty),*);)*) => {
        impl Files {
            $(async fn $name(&self, $($arg: $type),*) -> Result<(), Error> {
                match self {
                    Self::Local => local::$name($($arg),*).await,
                    Self::Remote(sftp) => sftp.$name($($arg),*).await,
                }
            })*
        }
    };
}

forward! {
    rename(from: &Path, to: &Path);
    create_folder(path: &Path);
    set_mode(path: &Path, mode: u32);
    delete(path: &Path);
}

async fn on_both(test: impl AsyncFn(Files, PathBuf)) {
    let server = TestServer::start();
    let (_connection, sftp) = server.session().await;
    test(Files::Remote(Box::new(sftp)), server.folder()).await;
    let dir = tempfile::tempdir().unwrap();
    test(Files::Local, dir.path().to_owned()).await;
}

#[tokio::test]
async fn renaming_never_replaces_anything() {
    on_both(async |files, dir| {
        let path = |name: &str| dir.join(name);
        fs::write(path("a"), "a").unwrap();
        fs::write(path("b"), "b").unwrap();
        fs::create_dir(path("folder")).unwrap();
        fs::create_dir(path("empty")).unwrap();
        symlink("missing", path("link")).unwrap();

        for (from, to) in [
            ("a", "b"),
            ("a", "empty"),
            ("folder", "empty"),
            ("folder", "b"),
            ("a", "link"),
        ] {
            let result = files.rename(&path(from), &path(to)).await;
            assert!(
                matches!(result, Err(Error::AlreadyExists { .. })),
                "{from} {to}: {result:?}"
            );
            assert!(is_there(&path(from)));
        }
        assert_eq!(fs::read(path("b")).unwrap(), b"b");

        for (from, to) in [("a", "a2"), ("folder", "folder2"), ("link", "link2")] {
            files.rename(&path(from), &path(to)).await.unwrap();
            assert!(!is_there(&path(from)) && is_there(&path(to)), "{from}");
        }
        assert_eq!(fs::read_link(path("link2")).unwrap(), Path::new("missing"));
        let result = files.rename(&path("gone"), &path("new")).await;
        assert!(matches!(result, Err(Error::Change { .. })), "{result:?}");
    })
    .await;
}

#[tokio::test]
async fn creates_folders_and_sets_permissions() {
    on_both(async |files, dir| {
        let folder = dir.join("new");
        files.create_folder(&folder).await.unwrap();
        assert!(folder.is_dir());
        let result = files.create_folder(&folder).await;
        assert!(
            matches!(result, Err(Error::AlreadyExists { .. })),
            "{result:?}"
        );

        files.set_mode(&folder, 0o1750).await.unwrap();
        assert_eq!(mode(&folder), 0o1750);
    })
    .await;
}

#[tokio::test]
async fn deleting_a_folder_does_not_follow_links() {
    on_both(async |files, dir| {
        let (outside, folder) = (dir.join("outside"), dir.join("folder"));
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), "").unwrap();
        fs::create_dir_all(folder.join("deep/deeper")).unwrap();
        for number in 0..100 {
            fs::write(folder.join(format!("deep/{number}")), "").unwrap();
        }
        symlink(&outside, folder.join("deep/link")).unwrap();
        symlink(&outside, dir.join("link")).unwrap();

        files.delete(&folder).await.unwrap();
        files.delete(&dir.join("link")).await.unwrap();
        assert!(!is_there(&folder) && !is_there(&dir.join("link")));
        assert!(is_there(&outside.join("precious")));

        let result = files.delete(&folder).await;
        assert!(matches!(result, Err(Error::Change { .. })), "{result:?}");
    })
    .await;
}

#[tokio::test]
async fn a_failed_deletion_is_reported() {
    on_both(async |files, dir| {
        let locked = dir.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("file"), "").unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
        let result = files.delete(&locked).await;
        fs::set_permissions(&locked, Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(Error::Change { .. })), "{result:?}");
        assert!(is_there(&locked.join("file")));
    })
    .await;
}
