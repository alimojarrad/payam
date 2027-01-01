mod common;

use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use common::TestServer;
use payam_core::{
    Connection, Direction, Error, JobId, JobState, JobStatus, OnConflict, Queue, TransferOptions,
};
use tempfile::TempDir;
use tokio::runtime::Handle;

const MIB: usize = 1024 * 1024;

struct Setup {
    server: TestServer,
    connection: Arc<Connection>,
    queue: Queue,
    local: TempDir,
}

impl Setup {
    async fn new() -> Self {
        Self::with(TestServer::start()).await
    }

    async fn with(server: TestServer) -> Self {
        let connection = Connection::open("good", server.options()).await.unwrap();
        Self {
            server,
            connection: Arc::new(connection),
            queue: Queue::new(&Handle::current()),
            local: tempfile::tempdir().unwrap(),
        }
    }

    fn upload(&self) -> Direction {
        Direction::Upload(self.connection.clone())
    }

    fn download(&self) -> Direction {
        Direction::Download(self.connection.clone())
    }

    fn add(&self, direction: Direction, source: &Path, target: &Path) -> JobId {
        let options = TransferOptions::default();
        let (source, target) = (source.to_owned(), target.to_owned());
        self.queue.add(direction, source, target, options)
    }

    async fn finish(&self, id: JobId) -> JobStatus {
        let status = tokio::time::timeout(Duration::from_secs(60), self.queue.wait(id)).await;
        let status = status.expect("the job ends").unwrap();
        assert!(matches!(status.state, JobState::Finished), "{status:?}");
        status
    }

    /// Finishes without failures.
    async fn succeed(&self, id: JobId) -> JobStatus {
        let status = self.finish(id).await;
        assert_eq!(status.failures, 0, "{:?}", self.queue.failures(id));
        assert_eq!(status.files_done + status.files_skipped, status.files_total);
        assert_eq!(status.bytes_done, status.bytes_total);
        status
    }

    async fn until(&self, id: JobId, condition: impl Fn(&JobStatus) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !condition(&self.queue.status(id).unwrap()) {
            assert!(Instant::now() < deadline, "{:?}", self.queue.status(id));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

fn overwrite() -> TransferOptions {
    TransferOptions {
        on_conflict: OnConflict::Overwrite,
        ..Default::default()
    }
}

fn content(len: usize) -> Vec<u8> {
    (0..len / 4)
        .flat_map(|n| (n as u32).to_le_bytes())
        .collect()
}

/// Partial files as new as their source count as complete, so they would not
/// be resumed.
fn write_large_file(path: &Path) {
    fs::write(path, content(200 * MIB)).unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(hour_ago).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Everything in a folder: relative paths with contents or link targets.
fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, folder: &Path, found: &mut Vec<(PathBuf, Vec<u8>)>) {
        for item in fs::read_dir(folder).unwrap() {
            let path = item.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            let content = if kind.is_symlink() {
                let link = fs::read_link(&path).unwrap();
                [b"link to ", link.as_os_str().as_bytes()].concat()
            } else if kind.is_dir() {
                visit(root, &path, found);
                b"folder".to_vec()
            } else {
                fs::read(&path).unwrap()
            };
            found.push((path.strip_prefix(root).unwrap().to_owned(), content));
        }
    }
    let mut found = Vec::new();
    visit(root, root, &mut found);
    found.sort();
    found
}

fn make_small_files(folder: &Path, count: usize) {
    fs::create_dir_all(folder).unwrap();
    for number in 0..count {
        fs::write(folder.join(format!("{number}.txt")), number.to_string()).unwrap();
    }
}

fn make_varied_folder(folder: &Path) {
    make_small_files(&folder.join("many"), 500);
    fs::create_dir_all(folder.join("deep/er/est")).unwrap();
    fs::create_dir(folder.join("empty")).unwrap();
    fs::write(folder.join("deep/er/nothing"), "").unwrap();
    fs::write(folder.join("large.bin"), content(9 * MIB + 12)).unwrap();
    fs::write(folder.join(OsStr::from_bytes(b"odd \xff\n name")), "odd").unwrap();
    symlink("large.bin", folder.join("link")).unwrap();
    symlink("nowhere", folder.join("deep/broken")).unwrap();
    // Would never end if links to folders were followed.
    symlink("..", folder.join("deep/loop")).unwrap();
    fs::create_dir(folder.join("private")).unwrap();
    fs::set_permissions(folder.join("private"), Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(folder.join("read-only")).unwrap();
    fs::write(folder.join("read-only/file"), "kept").unwrap();
    fs::set_permissions(folder.join("read-only"), Permissions::from_mode(0o500)).unwrap();
}

#[tokio::test]
async fn copies_whole_folders_in_every_direction() {
    let setup = Setup::new().await;
    let source = setup.local.path().join("source");
    make_varied_folder(&source);
    let remote = setup.server.folder().join("remote");
    let back = setup.local.path().join("back");
    let again = setup.local.path().join("again");

    // All in the queue at once: each needs the one before it.
    let jobs = [
        setup.add(setup.upload(), &source, &remote),
        setup.add(setup.download(), &remote, &back),
        setup.add(Direction::Local, &back, &again),
    ];
    for (id, copy) in jobs.into_iter().zip([&remote, &back, &again]) {
        let status = setup.succeed(id).await;
        assert_eq!(status.files_total, 500 + 7);
        assert!(tree(copy) == tree(&source), "{}", copy.display());
        assert_eq!(mode(&copy.join("private")), 0o700);
        assert_eq!(mode(&copy.join("read-only")), 0o500);
    }
    for folder in [&source, &remote, &back, &again] {
        // So that the temporary folders can be deleted.
        fs::set_permissions(folder.join("read-only"), Permissions::from_mode(0o700)).unwrap();
    }
}

#[tokio::test]
async fn existing_files_wait_for_a_decision() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 20);
    symlink("0.txt", source.join("link")).unwrap();
    fs::create_dir(&target).unwrap();
    for name in ["3.txt", "7.txt", "link", "extra"] {
        fs::write(target.join(name), "old").unwrap();
    }

    let id = setup.add(setup.upload(), &source, &target);
    let status = setup.finish(id).await;
    assert_eq!((status.files_done, status.failures), (18, 3));
    for failure in setup.queue.failures(id) {
        assert!(matches!(*failure.error, Error::AlreadyExists { .. }));
        assert_eq!(fs::read(&failure.target).unwrap(), b"old");
    }

    let is = |name: &'static str| move |f: &payam_core::Failure| f.source.ends_with(name);
    setup.queue.skip(id, is("3.txt"));
    setup.queue.retry(id, Some(&overwrite()), |_| true);
    let status = setup.succeed(id).await;
    assert_eq!((status.files_done, status.files_skipped), (20, 1));
    assert_eq!(fs::read(target.join("3.txt")).unwrap(), b"old");
    assert_eq!(fs::read(target.join("7.txt")).unwrap(), b"7");
    assert_eq!(
        fs::read_link(target.join("link")).unwrap(),
        Path::new("0.txt")
    );
    assert_eq!(fs::read(target.join("extra")).unwrap(), b"old", "merged");
}

#[tokio::test]
async fn failures_have_a_reason_and_can_be_tried_again() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 50);
    make_small_files(&source.join("locked"), 5);
    make_small_files(&source.join("blocked"), 5);
    let secret = source.join("4.txt");
    fs::set_permissions(&secret, Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(source.join("locked"), Permissions::from_mode(0o000)).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("blocked"), "a file").unwrap();

    let id = setup.add(setup.upload(), &source, &target);
    let status = setup.finish(id).await;
    assert_eq!((status.files_done, status.failures), (49, 3));
    let failures = setup.queue.failures(id);
    let reason = |name: &str| {
        let failure = failures.iter().find(|f| f.source.ends_with(name));
        &*failure.unwrap().error
    };
    assert!(matches!(reason("4.txt"), Error::Read { .. }));
    assert!(matches!(reason("locked"), Error::List { .. }));
    assert!(matches!(reason("blocked"), Error::NotAFolder { .. }));

    fs::set_permissions(&secret, Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(source.join("locked"), Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(target.join("blocked")).unwrap();
    setup.queue.retry(id, None, |_| true);
    assert_eq!(setup.succeed(id).await.files_done, 60);
    assert_eq!(tree(&target), tree(&source));
}

#[tokio::test]
async fn paused_jobs_let_others_go_first_and_continue_later() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 1000);
    write_large_file(&source.join("large.bin"));
    let other = setup.local.path().join("other");
    fs::write(&other, "other").unwrap();

    let id = setup.add(setup.upload(), &source, &target);
    let next = setup.add(setup.upload(), &other, &setup.server.folder().join("other"));
    setup.until(id, |s| s.bytes_done > 20 * MIB as u64).await;
    setup.queue.pause(id);
    let status = setup.queue.wait(id).await.unwrap();
    assert!(matches!(status.state, JobState::Paused), "{status:?}");
    assert!(status.bytes_done > 20 * MIB as u64, "still shown as done");
    assert!(!target.join("large.bin").exists());
    setup.succeed(next).await;

    setup.queue.resume(id);
    let status = setup.succeed(id).await;
    // Less than all of it, because it did not start again.
    assert!(status.bytes_transferred < status.bytes_total + 20 * MIB as u64);
    assert!(tree(&target) == tree(&source));
}

#[tokio::test]
async fn pausing_and_resuming_at_any_moment_loses_nothing() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 2000);
    fs::write(source.join("large.bin"), content(20 * MIB)).unwrap();
    let id = setup.add(setup.upload(), &source, &target);
    for step in 0..40 {
        tokio::time::sleep(Duration::from_millis(step % 7)).await;
        setup.queue.pause(id);
        tokio::time::sleep(Duration::from_millis(step % 3)).await;
        setup.queue.resume(id);
    }
    setup.succeed(id).await;
    assert!(tree(&target) == tree(&source));
}

#[tokio::test]
async fn cancelling_leaves_only_complete_files() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 3000);
    let id = setup.add(setup.upload(), &source, &target);
    let next = setup.add(setup.upload(), &source, &setup.server.folder().join("b"));
    setup.until(id, |s| s.files_done > 100).await;
    setup.queue.cancel(id);
    let status = setup.queue.wait(id).await.unwrap();
    assert!(matches!(status.state, JobState::Cancelled), "{status:?}");
    assert!(status.files_done < 3000);
    for (path, content) in tree(&target) {
        // Nothing else, such as partial files, is left behind.
        assert_eq!(path.extension(), Some(OsStr::new("txt")));
        assert_eq!(content, path.file_stem().unwrap().as_bytes());
    }
    setup.succeed(next).await;

    // The files that are there already are not an obstacle.
    let skip = TransferOptions {
        on_conflict: OnConflict::Skip,
        ..Default::default()
    };
    let id = setup.queue.add(setup.upload(), source, target, skip);
    assert!(setup.succeed(id).await.files_skipped >= status.files_done);
}

#[tokio::test]
async fn a_lost_connection_interrupts_the_job_until_there_is_a_new_one() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.server.folder().join("a"),
        setup.local.path().join("a"),
    );
    make_small_files(&source, 1000);
    write_large_file(&source.join("large.bin"));
    let id = setup.add(setup.download(), &source, &target);
    setup.until(id, |s| s.bytes_done > 20 * MIB as u64).await;
    setup.server.cut_connections();
    let status = setup.queue.wait(id).await.unwrap();
    let JobState::Interrupted(reason) = &status.state else {
        panic!("{status:?}");
    };
    assert!(reason.affects_everything());
    // One lost connection is not a thousand failed files.
    assert_eq!(status.failures, 0);
    assert!(!target.join("large.bin").exists());

    let connection = Connection::open("good", setup.server.options()).await;
    let direction = Direction::Download(Arc::new(connection.unwrap()));
    setup.queue.resume_with(id, direction);
    let status = setup.succeed(id).await;
    assert!(status.bytes_transferred < status.bytes_total + 20 * MIB as u64);
    assert!(tree(&target) == tree(&source));
}

#[tokio::test]
async fn files_finished_while_the_connection_broke_are_not_conflicts() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    for number in 0..100 {
        let folder = source.join(number.to_string());
        make_small_files(&folder, 60);
        fs::set_permissions(&folder, Permissions::from_mode(0o700)).unwrap();
    }
    let id = setup.add(setup.upload(), &source, &target);
    let mut before = 0;
    for round in 0..8 {
        // The first round hits the folders, later ones the files.
        setup
            .until(id, |s| match round {
                0 => s.files_total > 0,
                _ => s.files_done >= before + 200,
            })
            .await;
        setup.server.cut_connections();
        let status = setup.queue.wait(id).await.unwrap();
        if round > 3 && matches!(status.state, JobState::Finished) {
            break; // Faster than the cut.
        }
        assert!(
            matches!(status.state, JobState::Interrupted(_)),
            "{status:?}"
        );
        assert_eq!(status.failures, 0, "{:?}", setup.queue.failures(id));
        before = status.files_done;
        let connection = Connection::open("good", setup.server.options()).await;
        let direction = Direction::Upload(Arc::new(connection.unwrap()));
        setup.queue.resume_with(id, direction);
    }
    setup.succeed(id).await;
    // Also no partial files.
    assert!(tree(&target) == tree(&source));
    for number in 0..100 {
        assert_eq!(mode(&target.join(number.to_string())), 0o700);
    }
}

#[tokio::test]
async fn one_session_is_enough() {
    let server = TestServer::start_with("Subsystem sftp internal-sftp\nMaxSessions 1");
    let setup = Setup::with(server).await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    make_small_files(&source, 300);
    fs::write(source.join("large.bin"), content(9 * MIB)).unwrap();
    let id = setup.add(setup.upload(), &source, &target);
    setup.succeed(id).await;
    assert!(tree(&target) == tree(&source));
}

#[tokio::test]
async fn a_folder_is_not_copied_into_itself() {
    let setup = Setup::new().await;
    let source = setup.local.path().join("a");
    make_small_files(&source, 3);
    symlink(&source, setup.local.path().join("alias")).unwrap();
    for target in [source.join("copy"), setup.local.path().join("alias/copy")] {
        let id = setup.add(Direction::Local, &source, &target);
        assert_eq!(setup.finish(id).await.failures, 1);
        let failures = setup.queue.failures(id);
        assert!(matches!(*failures[0].error, Error::IntoItself { .. }));
        assert!(!target.exists());
    }
    // Only the name starts the same.
    let id = setup.add(Direction::Local, &source, &setup.local.path().join("ab"));
    setup.succeed(id).await;
}

#[tokio::test]
async fn jobs_can_be_removed_and_missing_sources_are_reported() {
    let setup = Setup::new().await;
    let (source, target) = (
        setup.local.path().join("a"),
        setup.server.folder().join("a"),
    );
    let id = setup.add(setup.upload(), &source, &target);
    assert_eq!(setup.finish(id).await.failures, 1);

    make_small_files(&source, 2000);
    let running = setup.add(setup.upload(), &source, &target);
    setup.until(running, |s| s.files_done > 10).await;
    setup.queue.remove(running);
    assert!(setup.queue.wait(running).await.is_none());
    setup.queue.remove(id);
    assert!(setup.queue.jobs().is_empty());

    // The queue still works.
    let id = setup.add(setup.upload(), &source, &setup.server.folder().join("b"));
    setup.succeed(id).await;
}

#[tokio::test]
async fn several_items_are_one_job() {
    let setup = Setup::new().await;
    let (local, remote) = (setup.local.path(), setup.server.folder());
    make_small_files(&local.join("a"), 20);
    fs::write(local.join("b"), "new").unwrap();
    fs::write(local.join("c"), "c").unwrap();
    fs::write(remote.join("b"), "old").unwrap();

    let names = ["a", "b", "missing", "c"];
    let items = names.map(|name| (local.join(name), remote.join(name)));
    let options = TransferOptions::default();
    let id = setup.queue.add_all(setup.upload(), items.into(), options);
    let status = setup.finish(id).await;
    assert_eq!(status.files_done, 21);
    let mut failed: Vec<_> = setup.queue.failures(id);
    failed.sort_by_key(|failure| failure.source.clone());
    let failed: Vec<_> = failed.iter().map(|f| f.source.clone()).collect();
    assert_eq!(failed, [local.join("b"), local.join("missing")]);
    assert_eq!(fs::read(remote.join("b")).unwrap(), b"old");

    fs::write(local.join("missing"), "found").unwrap();
    setup.queue.retry(id, Some(&overwrite()), |_| true);
    setup.succeed(id).await;
    for name in ["b", "missing", "c"] {
        let copied = fs::read(remote.join(name)).unwrap();
        assert_eq!(copied, fs::read(local.join(name)).unwrap());
    }
    assert!(tree(&remote.join("a")) == tree(&local.join("a")));
}

/// From the server of `setup` to another one.
async fn between(setup: &Setup, other: &TestServer) -> Direction {
    let to = Connection::open("good", other.options()).await.unwrap();
    Direction::Between {
        from: setup.connection.clone(),
        to: Arc::new(to),
    }
}

#[tokio::test]
async fn copies_between_two_servers() {
    let setup = Setup::new().await;
    let other = TestServer::start();
    let (source, target) = (setup.server.folder().join("a"), other.folder().join("a"));
    make_varied_folder(&source);

    let id = setup.add(between(&setup, &other).await, &source, &target);
    let status = setup.succeed(id).await;
    assert_eq!(status.files_total, 500 + 7);
    assert!(tree(&target) == tree(&source));
    assert_eq!(mode(&target.join("private")), 0o700);
    assert_eq!(mode(&target.join("read-only")), 0o500);
    let time = |folder: &Path| {
        let modified = fs::metadata(folder.join("large.bin")).unwrap().modified();
        let since = modified.unwrap().duration_since(SystemTime::UNIX_EPOCH);
        since.unwrap().as_secs()
    };
    assert_eq!(time(&target), time(&source));
    for folder in [&source, &target] {
        fs::set_permissions(folder.join("read-only"), Permissions::from_mode(0o700)).unwrap();
    }
}

#[tokio::test]
async fn losing_either_server_interrupts_a_copy_between_them() {
    let setup = Setup::new().await;
    let other = TestServer::start();
    let (source, target) = (setup.server.folder().join("a"), other.folder().join("a"));
    make_small_files(&source, 500);
    write_large_file(&source.join("large.bin"));

    let id = setup.add(between(&setup, &other).await, &source, &target);
    let mut before = 0;
    for lost in [&setup.server, &other] {
        let enough = before + 20 * MIB as u64;
        setup.until(id, |s| s.bytes_transferred > enough).await;
        lost.cut_connections();
        let status = setup.queue.wait(id).await.unwrap();
        assert!(
            matches!(status.state, JobState::Interrupted(_)),
            "{status:?}"
        );
        assert_eq!(status.failures, 0, "{:?}", setup.queue.failures(id));
        assert!(!target.join("large.bin").exists());
        before = status.bytes_transferred;

        let from = Connection::open("good", setup.server.options()).await;
        let to = Connection::open("good", other.options()).await;
        let direction = Direction::Between {
            from: Arc::new(from.unwrap()),
            to: Arc::new(to.unwrap()),
        };
        setup.queue.resume_with(id, direction);
    }
    let status = setup.succeed(id).await;
    // Less than all of it again, because it did not start over.
    assert!(status.bytes_transferred < status.bytes_total + 40 * MIB as u64);
    assert!(tree(&target) == tree(&source));
}

#[tokio::test]
async fn two_logins_to_one_server_do_not_copy_a_folder_into_itself() {
    let setup = Setup::new().await;
    let source = setup.server.folder().join("a");
    make_small_files(&source, 3);
    fs::create_dir(source.join("existing")).unwrap();
    let before = tree(&source);
    let direction = between(&setup, &setup.server).await;
    for target in [source.join("copy"), source.join("existing"), source.clone()] {
        let id = setup.add(direction.clone(), &source, &target);
        assert_eq!(setup.finish(id).await.failures, 1);
        let failures = setup.queue.failures(id);
        assert!(matches!(*failures[0].error, Error::IntoItself { .. }));
        assert!(tree(&source) == before, "nothing is left behind");
    }
    // Next to it is fine.
    let target = setup.server.folder().join("ab");
    setup.succeed(setup.add(direction, &source, &target)).await;
    assert!(tree(&target) == before);
}

#[tokio::test]
async fn copies_within_a_server_over_one_login() {
    // Only as many sessions as an upload would need.
    let server = TestServer::start_with("Subsystem sftp internal-sftp\nMaxSessions 4");
    let setup = Setup::with(server).await;
    let (source, target) = (
        setup.server.folder().join("a"),
        setup.server.folder().join("b"),
    );
    make_small_files(&source, 300);
    fs::write(source.join("large.bin"), content(9 * MIB)).unwrap();
    let direction = Direction::Between {
        from: setup.connection.clone(),
        to: setup.connection.clone(),
    };
    setup
        .succeed(setup.add(direction.clone(), &source, &target))
        .await;
    assert!(tree(&target) == tree(&source));

    let id = setup.add(direction, &source, &source.join("inside"));
    assert_eq!(setup.finish(id).await.failures, 1);
    let failures = setup.queue.failures(id);
    assert!(matches!(*failures[0].error, Error::IntoItself { .. }));
    assert!(tree(&target) == tree(&source));
}
