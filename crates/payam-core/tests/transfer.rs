mod common;

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::TestServer;
use payam_core::{Error, OnConflict, Outcome, Progress, SftpSession, TransferOptions};
use tempfile::TempDir;

/// Larger than what is in flight at once, so it can be interrupted halfway.
const BIG: usize = 40_000_000;
const HALF: u64 = BIG as u64 / 2;

#[derive(Clone, Copy, Debug)]
enum Direction {
    Upload,
    Download,
}
use Direction::*;

/// A server, a source file and a destination folder.
struct Setup {
    server: TestServer,
    direction: Direction,
    _local: TempDir,
    source: PathBuf,
    target: PathBuf,
}

impl Setup {
    fn new(direction: Direction, content: &[u8]) -> Self {
        Self::with_server(TestServer::start(), direction, content)
    }

    fn with_server(server: TestServer, direction: Direction, content: &[u8]) -> Self {
        let local = tempfile::tempdir().unwrap();
        let (from, to) = match direction {
            Upload => (local.path().to_owned(), server.folder()),
            Download => (server.folder(), local.path().to_owned()),
        };
        // Links in tests need a folder of their own on each side.
        fs::create_dir(to.join("target")).unwrap();
        let setup = Self {
            source: from.join("source.bin"),
            target: to.join("target/file.bin"),
            server,
            direction,
            _local: local,
        };
        fs::write(&setup.source, content).unwrap();
        set_modified(&setup.source, 1_700_000_000);
        setup
    }

    async fn copy(
        &self,
        sftp: &SftpSession,
        on_conflict: OnConflict,
        progress: impl FnMut(Progress),
    ) -> Result<Outcome, Error> {
        let options = TransferOptions {
            on_conflict,
            ..Default::default()
        };
        self.copy_with(sftp, &options, progress).await
    }

    async fn copy_with(
        &self,
        sftp: &SftpSession,
        options: &TransferOptions,
        progress: impl FnMut(Progress),
    ) -> Result<Outcome, Error> {
        let (from, to) = (&self.source, &self.target);
        match self.direction {
            Upload => sftp.upload(from, to, options, progress).await,
            Download => sftp.download(from, to, options, progress).await,
        }
    }

    /// Runs a transfer that loses its connection halfway.
    async fn interrupt(&self) {
        let (_connection, sftp) = self.server.session().await;
        let mut cut = false;
        let result = self
            .copy(&sftp, OnConflict::Overwrite, |progress| {
                if progress.done > HALF && !cut {
                    self.server.cut_connections();
                    cut = true;
                }
            })
            .await;
        assert!(cut);
        assert!(result.is_err(), "{result:?}");
    }

    /// The names in the destination folder.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn partial(&self) -> PathBuf {
        let names = self.names();
        let mut partials = names.iter().filter(|name| name.ends_with(".part"));
        let name = partials.next().expect("there is a partial file");
        assert!(partials.next().is_none());
        self.target.with_file_name(name)
    }
}

/// Differs in every chunk, so that data in the wrong place is noticed.
fn content(len: usize) -> Vec<u8> {
    let mut state = 1_u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..len).map(|_| next()).collect()
}

fn set_modified(path: &Path, seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// Avoids printing megabytes when the content is wrong.
#[track_caller]
fn assert_content(path: &Path, expected: &[u8]) {
    let actual = fs::read(path).unwrap();
    assert_eq!(actual.len(), expected.len());
    assert!(actual == expected, "{} is damaged", path.display());
}

fn resumed_from(outcome: Outcome) -> u64 {
    match outcome {
        Outcome::Copied { resumed_from, .. } => resumed_from,
        Outcome::Skipped => panic!("skipped"),
    }
}

#[tokio::test]
async fn copies_content_permissions_and_time() {
    for direction in [Upload, Download] {
        for len in [0, 1, 128 * 1024, 128 * 1024 + 1, 10_000_000] {
            let data = content(len);
            let setup = Setup::new(direction, &data);
            fs::set_permissions(&setup.source, Permissions::from_mode(0o750)).unwrap();
            let (_connection, sftp) = setup.server.session().await;

            let mut last = None;
            let outcome = setup
                .copy(&sftp, OnConflict::Fail, |progress| last = Some(progress))
                .await
                .unwrap();

            let path = setup.target.clone();
            assert_eq!(
                outcome,
                Outcome::Copied {
                    path,
                    resumed_from: 0,
                    warnings: vec![]
                }
            );
            let len = len as u64;
            assert_eq!(
                last,
                Some(Progress {
                    done: len,
                    total: len
                })
            );
            assert_content(&setup.target, &data);
            let metadata = fs::metadata(&setup.target).unwrap();
            assert_eq!(metadata.mode() & 0o7777, 0o750);
            assert_eq!(metadata.mtime(), 1_700_000_000);
            assert_eq!(setup.names(), ["file.bin"]);
        }
    }
}

#[tokio::test]
async fn transfers_can_run_in_a_background_task() {
    let setup = Setup::new(Upload, b"new");
    let (_connection, sftp) = setup.server.session().await;
    let target = setup.target.clone();
    tokio::spawn(async move {
        let options = TransferOptions::default();
        sftp.upload(&setup.source, &setup.target, &options, |_| {})
            .await
            .unwrap();
        assert_content(&target, b"new");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn existing_files_are_handled_as_asked() {
    // Without these extensions, replacing a file takes several steps.
    let basic = "Subsystem sftp internal-sftp -P posix-rename,hardlink";
    for config in ["Subsystem sftp internal-sftp", basic] {
        for direction in [Upload, Download] {
            let setup = Setup::with_server(TestServer::start_with(config), direction, b"new");
            let (_connection, sftp) = setup.server.session().await;
            fs::write(&setup.target, "old").unwrap();
            fs::set_permissions(&setup.target, Permissions::from_mode(0o604)).unwrap();

            let result = setup.copy(&sftp, OnConflict::Fail, |_| {}).await;
            assert!(matches!(result, Err(Error::AlreadyExists { .. })));
            let result = setup.copy(&sftp, OnConflict::Skip, |_| {}).await;
            assert_eq!(result.unwrap(), Outcome::Skipped);
            // The existing file was written just now, after the source.
            let result = setup.copy(&sftp, OnConflict::KeepNewer, |_| {}).await;
            assert_eq!(result.unwrap(), Outcome::Skipped);
            assert_content(&setup.target, b"old");

            for name in ["file (1).bin", "file (2).bin"] {
                setup.copy(&sftp, OnConflict::Rename, |_| {}).await.unwrap();
                assert_content(&setup.target.with_file_name(name), b"new");
            }
            assert_content(&setup.target, b"old");

            set_modified(&setup.target, 1_600_000_000);
            setup
                .copy(&sftp, OnConflict::KeepNewer, |_| {})
                .await
                .unwrap();
            assert_content(&setup.target, b"new");

            fs::write(&setup.target, "old").unwrap();
            setup
                .copy(&sftp, OnConflict::Overwrite, |_| {})
                .await
                .unwrap();
            assert_content(&setup.target, b"new");
            let mode = fs::metadata(&setup.target).unwrap().mode();
            assert_eq!(mode & 0o7777, 0o604, "a replaced file keeps its mode");
            assert_eq!(setup.names(), ["file (1).bin", "file (2).bin", "file.bin"]);
        }
    }
}

#[tokio::test]
async fn a_file_created_meanwhile_is_not_replaced() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, b"new");
        let (_connection, sftp) = setup.server.session().await;
        let create = |_| fs::write(&setup.target, "theirs").unwrap();
        let result = setup.copy(&sftp, OnConflict::Fail, create).await;
        assert!(matches!(result, Err(Error::AlreadyExists { .. })));
        assert_content(&setup.target, b"theirs");
        assert_eq!(setup.names(), ["file.bin"]);
    }
}

#[tokio::test]
async fn symbolic_links_are_followed_and_kept() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, b"new");
        let (_connection, sftp) = setup.server.session().await;
        // Replace the source by a link to it.
        let real_source = setup.source.with_file_name("real.bin");
        fs::rename(&setup.source, &real_source).unwrap();
        symlink("real.bin", &setup.source).unwrap();

        let folder = setup.target.parent().unwrap().parent().unwrap();
        for existing in [true, false] {
            let real = folder.join(format!("exists-{existing}"));
            if existing {
                fs::write(&real, "old").unwrap();
            }
            let _ = fs::remove_file(&setup.target);
            symlink(
                Path::new("..").join(real.file_name().unwrap()),
                &setup.target,
            )
            .unwrap();

            setup
                .copy(&sftp, OnConflict::Overwrite, |_| {})
                .await
                .unwrap();
            assert!(setup.target.is_symlink());
            assert!(!real.is_symlink());
            assert_content(&real, b"new");
        }
    }
}

#[tokio::test]
async fn folders_that_allow_no_new_files_need_permission() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, b"new");
        let (_connection, sftp) = setup.server.session().await;
        fs::write(&setup.target, "old and longer").unwrap();
        let folder = setup.target.parent().unwrap();
        fs::set_permissions(folder, Permissions::from_mode(0o555)).unwrap();

        let refused = setup.copy(&sftp, OnConflict::Overwrite, |_| {}).await;
        let before = fs::read(&setup.target).unwrap();
        let options = TransferOptions {
            on_conflict: OnConflict::Overwrite,
            allow_in_place: true,
        };
        let allowed = setup.copy_with(&sftp, &options, |_| {}).await;
        // Otherwise the folder could not be cleaned up.
        fs::set_permissions(folder, Permissions::from_mode(0o755)).unwrap();

        assert!(matches!(refused, Err(Error::FolderNotWritable { .. })));
        assert_eq!(before, b"old and longer");
        allowed.unwrap();
        assert_content(&setup.target, b"new");
    }
}

#[tokio::test]
async fn resumes_after_a_lost_connection() {
    for direction in [Upload, Download] {
        let data = content(BIG);
        let setup = Setup::new(direction, &data);
        fs::write(&setup.target, "old").unwrap();

        setup.interrupt().await;
        assert_content(&setup.target, b"old");
        // The end may have holes. Fill it with nonsense to prove it is redone.
        let partial = setup.partial();
        let mut bytes = fs::read(&partial).unwrap();
        let len = bytes.len();
        bytes[len - 8 * 1024 * 1024..].fill(0);
        fs::write(&partial, bytes).unwrap();

        let (_connection, sftp) = setup.server.session().await;
        let outcome = setup
            .copy(&sftp, OnConflict::Overwrite, |_| {})
            .await
            .unwrap();
        assert!(resumed_from(outcome) > 0);
        assert_content(&setup.target, &data);
        assert_eq!(setup.names(), ["file.bin"]);
    }
}

#[tokio::test]
async fn does_not_resume_if_the_source_changed() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, &content(BIG));
        setup.interrupt().await;

        let mut data = content(BIG);
        data.reverse();
        fs::write(&setup.source, &data).unwrap();
        let (_connection, sftp) = setup.server.session().await;
        let outcome = setup
            .copy(&sftp, OnConflict::Overwrite, |_| {})
            .await
            .unwrap();
        assert_eq!(resumed_from(outcome), 0);
        assert_content(&setup.target, &data);
    }
}

#[tokio::test]
async fn does_not_write_through_a_link_in_place_of_the_partial_file() {
    for direction in [Upload, Download] {
        let data = content(BIG);
        let setup = Setup::new(direction, &data);
        setup.interrupt().await;

        let partial = setup.partial();
        let victim = setup.target.with_file_name("victim");
        fs::write(&victim, "precious").unwrap();
        fs::remove_file(&partial).unwrap();
        symlink("victim", &partial).unwrap();

        let (_connection, sftp) = setup.server.session().await;
        setup
            .copy(&sftp, OnConflict::Overwrite, |_| {})
            .await
            .unwrap();
        assert_content(&victim, b"precious");
        assert_content(&setup.target, &data);
        assert!(!setup.target.is_symlink());
    }
}

#[tokio::test]
async fn a_source_that_changes_during_the_copy_is_an_error() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, &content(BIG));
        fs::write(&setup.target, "old").unwrap();
        let (_connection, sftp) = setup.server.session().await;

        let mut changed = false;
        let result = setup
            .copy(&sftp, OnConflict::Overwrite, |progress| {
                if progress.done > HALF && !changed {
                    set_modified(&setup.source, 1_700_000_001);
                    changed = true;
                }
            })
            .await;
        assert!(matches!(result, Err(Error::SourceChanged { .. })));
        assert_content(&setup.target, b"old");
        assert_eq!(setup.names(), ["file.bin"]);
    }
}

#[tokio::test]
async fn can_be_cancelled_and_resumed_on_the_same_session() {
    for direction in [Upload, Download] {
        let data = content(BIG);
        let setup = Setup::new(direction, &data);
        fs::write(&setup.target, "old").unwrap();
        let (_connection, sftp) = setup.server.session().await;

        let cancel = tokio::sync::Notify::new();
        tokio::select! {
            biased;
            () = cancel.notified() => {}
            result = setup.copy(&sftp, OnConflict::Overwrite, |progress| {
                if progress.done > HALF {
                    cancel.notify_one();
                }
            }) => panic!("not cancelled: {result:?}"),
        }
        assert_content(&setup.target, b"old");

        let outcome = setup
            .copy(&sftp, OnConflict::Overwrite, |_| {})
            .await
            .unwrap();
        assert!(resumed_from(outcome) > 0);
        assert_content(&setup.target, &data);
        assert_eq!(setup.names(), ["file.bin"]);
    }
}

/// Stops at many different moments, including while files are being renamed.
#[tokio::test]
async fn cancelling_at_any_moment_leaves_the_old_or_the_new_file() {
    let basic = "Subsystem sftp internal-sftp -P posix-rename,hardlink";
    for config in ["Subsystem sftp internal-sftp", basic] {
        let setup = Setup::with_server(TestServer::start_with(config), Upload, b"new");
        let (_connection, sftp) = setup.server.session().await;
        for delay in (0..4_000).step_by(100) {
            fs::write(&setup.target, "old").unwrap();
            let copy = setup.copy(&sftp, OnConflict::Overwrite, |_| {});
            let _ = tokio::time::timeout(Duration::from_micros(delay), copy).await;
            // Lets the server finish what was already sent.
            sftp.list(Path::new(".")).await.unwrap();

            match fs::read(&setup.target) {
                Ok(content) => assert!(content == b"old" || content == b"new"),
                // Only without posix-rename; the old file then has another name.
                Err(_) => assert_eq!(config, basic),
            }
            setup
                .copy(&sftp, OnConflict::Overwrite, |_| {})
                .await
                .unwrap();
            assert_content(&setup.target, b"new");
        }
        assert_eq!(setup.names(), ["file.bin"]);
    }
}

#[tokio::test]
async fn an_interrupted_replacement_is_undone_first() {
    let basic = "Subsystem sftp internal-sftp -P posix-rename,hardlink";
    let setup = Setup::with_server(TestServer::start_with(basic), Upload, b"new");
    // The state after the old file stepped aside and before the new one came.
    let backup = ".payam-6288b7c4d6812a6ea2c574155bfe7814.old";
    fs::write(setup.target.with_file_name(backup), "old").unwrap();

    let (_connection, sftp) = setup.server.session().await;
    let result = setup.copy(&sftp, OnConflict::Fail, |_| {}).await;
    assert!(matches!(result, Err(Error::AlreadyExists { .. })));
    assert_content(&setup.target, b"old");
    assert_eq!(setup.names(), ["file.bin"]);
}

#[tokio::test]
async fn only_regular_files_are_copied_or_replaced() {
    for direction in [Upload, Download] {
        let setup = Setup::new(direction, b"new");
        let (_connection, sftp) = setup.server.session().await;
        fs::create_dir(&setup.target).unwrap();
        let result = setup.copy(&sftp, OnConflict::Overwrite, |_| {}).await;
        assert!(matches!(result, Err(Error::NotAFile { .. })));

        fs::remove_file(&setup.source).unwrap();
        let result = setup.copy(&sftp, OnConflict::Overwrite, |_| {}).await;
        assert!(matches!(result, Err(Error::Read { .. })));
        fs::create_dir(&setup.source).unwrap();
        let result = setup.copy(&sftp, OnConflict::Overwrite, |_| {}).await;
        assert!(matches!(result, Err(Error::NotAFile { .. })));
    }
}
