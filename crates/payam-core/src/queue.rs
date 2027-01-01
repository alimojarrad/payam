//! Copies files and whole folders, one job after another.
//!
//! Within a job, many files are copied at the same time, because each one
//! mostly waits for the server. A file that fails does not stop the others; it
//! is kept with its reason and can be tried again.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::changes::change_error;
use crate::place::{Local, Place};
use crate::shell::new_marker;
use crate::striped::Striped;
use crate::transfer::{CHUNK, Control, Stop, copy_file, copy_link, read_error};
use crate::{Connection, Error, FileKind, Outcome, SftpSession, TransferOptions};

/// Servers allow 10 sessions per login by default, and the panes need some.
const SESSIONS: usize = 4;
/// Files at once. High, because with a slow network almost all of them wait.
const FILES_AT_ONCE: usize = 256;
/// Larger files are spread over all sessions. Only a few are copied at once,
/// so that few are left half done.
const LARGE_FILE: u64 = 4 * 1024 * 1024;
const LARGE_FILES_AT_ONCE: usize = 4;
const FOLDERS_AT_ONCE: usize = 16;
/// Chunks of 128 KiB in memory at once.
const CHUNKS_AT_ONCE: usize = 128;
/// How long a cancelled job may take to finish the small files it has started.
/// Otherwise their hidden partial files would stay behind.
const CANCEL_TIME: Duration = Duration::from_secs(2);

/// A login that others may use as well.
pub type SharedConnection = Arc<dyn AsRef<Connection> + Send + Sync>;

/// Where a job copies from and to.
#[derive(Clone)]
pub enum Direction {
    /// From one folder on this computer to another.
    Local,
    Download(SharedConnection),
    Upload(SharedConnection),
    /// From one server to another, or within one if both logins are the same.
    /// The data passes through this computer, so the servers need not reach
    /// each other.
    Between {
        from: SharedConnection,
        to: SharedConnection,
    },
}

impl Direction {
    /// The logins to copy from and to; `None` is this computer.
    fn ends(&self) -> (Option<&SharedConnection>, Option<&SharedConnection>) {
        match self {
            Self::Local => (None, None),
            Self::Download(from) => (Some(from), None),
            Self::Upload(to) => (None, Some(to)),
            Self::Between { from, to } => (Some(from), Some(to)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(u64);

#[derive(Debug, Clone)]
pub enum JobState {
    /// Another job goes first.
    Waiting,
    Running,
    Paused,
    /// Something stopped the whole job, such as a lost connection. It can be
    /// resumed.
    Interrupted(Arc<Error>),
    /// Nothing is left to do, but some files may have failed.
    Finished,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct JobStatus {
    pub id: JobId,
    /// The first one, if there are several.
    pub source: PathBuf,
    pub target: PathBuf,
    pub state: JobState,
    /// Whether folders are still being read, so that the totals will grow.
    pub is_scanning: bool,
    /// Files and links found so far. Folders are not counted.
    pub files_total: u64,
    pub files_done: u64,
    pub files_skipped: u64,
    /// Files and folders that failed and were not tried again.
    pub failures: usize,
    pub bytes_total: u64,
    /// Includes skipped files and what an earlier attempt already copied.
    pub bytes_done: u64,
    /// What was really sent, to calculate the speed.
    pub bytes_transferred: u64,
    /// Files that were copied without some of their details.
    pub warnings: u64,
}

/// A file or folder that was not copied, and why.
#[derive(Debug, Clone)]
pub struct Failure {
    pub source: PathBuf,
    pub target: PathBuf,
    pub error: Arc<Error>,
    /// How it was tried.
    pub options: TransferOptions,
    what: What,
}

/// Runs jobs in the order they were added. Clones share the same queue, and
/// dropping the last one stops it.
#[derive(Clone)]
pub struct Queue(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    runner: JoinHandle<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.runner.abort();
    }
}

struct Shared {
    jobs: Mutex<Jobs>,
    /// There is something new to do.
    wake: Notify,
    /// A job changed its state.
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct Jobs {
    list: Vec<Job>,
    last_id: u64,
}

struct Job {
    id: JobId,
    direction: Direction,
    source: PathBuf,
    target: PathBuf,
    state: JobState,

    /// Folders go first, so that the totals are known early.
    folders: Vec<Task>,
    small_files: VecDeque<Task>,
    large_files: VecDeque<Task>,
    folders_running: usize,
    /// Folders the owner cannot use get their permissions at the end.
    final_modes: Vec<(PathBuf, u32)>,
    failures: Vec<Failure>,

    files_total: u64,
    files_done: u64,
    files_skipped: u64,
    bytes_total: u64,
    warnings: u64,
    bytes: Arc<Bytes>,

    /// Stops files between two chunks.
    stop: watch::Sender<Stop>,
    cancel: Arc<Notify>,
    is_cancelled: bool,
    /// Only here until the job has stopped.
    is_removed: bool,
}

#[derive(Default)]
struct Bytes {
    done: AtomicU64,
    transferred: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
enum What {
    /// What the job was asked to copy. Links are followed only here.
    Root,
    Folder,
    File {
        size: u64,
    },
    Link,
}

#[derive(Debug, Clone)]
struct Task {
    what: What,
    source: PathBuf,
    target: PathBuf,
    options: TransferOptions,
    /// How much of the file is counted as done. Stays when the job is paused,
    /// because the partial file does too.
    counted: Arc<AtomicU64>,
    /// The connection was lost while this was under way.
    was_interrupted: bool,
}

enum Done {
    Copied(Outcome),
    /// The root turned out to be this.
    Root(What),
    Folder {
        children: Vec<Task>,
        final_mode: Option<u32>,
    },
}

impl Queue {
    /// Starts an empty queue that does its work on `runtime`.
    pub fn new(runtime: &Handle) -> Self {
        let shared = Arc::new(Shared {
            jobs: Mutex::default(),
            wake: Notify::new(),
            changed: watch::Sender::new(()),
        });
        let runner = runtime.spawn(run(shared.clone()));
        Self(Arc::new(Inner { shared, runner }))
    }

    /// Adds a file, or a folder with everything in it. `target` is the new
    /// name, not the folder to put it in. Existing folders are merged.
    ///
    /// The options decide what happens to existing files. With
    /// [`OnConflict::Fail`](crate::OnConflict::Fail) they end up among the
    /// failures, to be decided with [`retry`](Self::retry).
    pub fn add(
        &self,
        direction: Direction,
        source: PathBuf,
        target: PathBuf,
        options: TransferOptions,
    ) -> JobId {
        self.add_all(direction, vec![(source, target)], options)
    }

    /// Adds several files and folders as one job. Each comes with its new
    /// name, as in [`add`](Self::add).
    pub fn add_all(
        &self,
        direction: Direction,
        items: Vec<(PathBuf, PathBuf)>,
        options: TransferOptions,
    ) -> JobId {
        let (source, target) = items.first().cloned().unwrap_or_default();
        // The last one is taken first.
        let roots = items.into_iter().rev().map(|(source, target)| Task {
            what: What::Root,
            source,
            target,
            options: options.clone(),
            counted: Arc::default(),
            was_interrupted: false,
        });
        let mut jobs = self.0.shared.lock();
        jobs.last_id += 1;
        let id = JobId(jobs.last_id);
        jobs.list.push(Job {
            id,
            direction,
            source,
            target,
            state: JobState::Waiting,
            folders: roots.collect(),
            small_files: VecDeque::new(),
            large_files: VecDeque::new(),
            folders_running: 0,
            final_modes: Vec::new(),
            failures: Vec::new(),
            files_total: 0,
            files_done: 0,
            files_skipped: 0,
            bytes_total: 0,
            warnings: 0,
            bytes: Arc::default(),
            stop: watch::Sender::new(Stop::No),
            cancel: Arc::default(),
            is_cancelled: false,
            is_removed: false,
        });
        drop(jobs);
        self.0.shared.announce();
        id
    }

    pub fn jobs(&self) -> Vec<JobStatus> {
        let jobs = self.0.shared.lock();
        let visible = jobs.list.iter().filter(|job| !job.is_removed);
        visible.map(Job::status).collect()
    }

    pub fn status(&self, id: JobId) -> Option<JobStatus> {
        self.with_job(id, |job| job.status())
    }

    pub fn failures(&self, id: JobId) -> Vec<Failure> {
        let failures = self.with_job(id, |job| job.failures.clone());
        failures.unwrap_or_default()
    }

    /// Stops a job so that it can continue later. Other jobs go on. Files that
    /// are almost complete are finished first.
    pub fn pause(&self, id: JobId) {
        self.with_job(id, |job| match job.state {
            JobState::Waiting => job.state = JobState::Paused,
            JobState::Running if !job.is_cancelled => {
                job.stop.send_replace(Stop::Pause);
            }
            _ => {}
        });
        self.0.shared.announce();
    }

    /// Continues a job that was paused or interrupted.
    pub fn resume(&self, id: JobId) {
        self.with_job(id, |job| {
            if job.is_cancelled {
                return;
            }
            // Also takes back a pause that has not taken effect yet.
            job.stop.send_replace(Stop::No);
            if matches!(job.state, JobState::Paused | JobState::Interrupted(_)) {
                job.state = JobState::Waiting;
            }
        });
        self.0.shared.announce();
    }

    /// Continues a job over new logins, after an old one was lost. `direction`
    /// must lead to the same places as before.
    pub fn resume_with(&self, id: JobId, direction: Direction) {
        self.with_job(id, |job| job.direction = direction);
        self.resume(id);
    }

    /// Stops a job for good, within a few seconds. Complete files stay, and so
    /// do the partial files of large ones, in case they are copied again.
    pub fn cancel(&self, id: JobId) {
        self.with_job(id, |job| match job.state {
            JobState::Running => {
                job.is_cancelled = true;
                job.stop.send_replace(Stop::Cancel);
                job.cancel.notify_one();
            }
            JobState::Finished => {}
            _ => job.set_cancelled(),
        });
        self.0.shared.announce();
    }

    /// Tries failed files again: all those for which `which` returns `true`,
    /// with new options if there are any.
    pub fn retry(
        &self,
        id: JobId,
        options: Option<&TransferOptions>,
        which: impl Fn(&Failure) -> bool,
    ) {
        self.with_job(id, |job| {
            if job.is_cancelled {
                return;
            }
            let (again, keep) = job.failures.drain(..).partition(which);
            job.failures = keep;
            let again: Vec<Failure> = again;
            if again.is_empty() {
                return;
            }
            for failure in again {
                job.push(Task {
                    what: failure.what,
                    source: failure.source,
                    target: failure.target,
                    options: options.cloned().unwrap_or(failure.options),
                    counted: Arc::default(),
                    was_interrupted: false,
                });
            }
            if matches!(job.state, JobState::Finished) {
                job.state = JobState::Waiting;
            }
        });
        self.0.shared.announce();
    }

    /// Gives up on failed files; they count as skipped.
    pub fn skip(&self, id: JobId, which: impl Fn(&Failure) -> bool) {
        self.with_job(id, |job| {
            let (skipped, keep): (Vec<_>, _) = job.failures.drain(..).partition(which);
            job.failures = keep;
            for failure in skipped {
                match failure.what {
                    What::File { size } => {
                        job.files_skipped += 1;
                        job.bytes.done.fetch_add(size, Relaxed);
                    }
                    What::Link => job.files_skipped += 1,
                    What::Root | What::Folder => {}
                }
            }
        });
        self.0.shared.announce();
    }

    /// Forgets a job, cancelling it if necessary.
    pub fn remove(&self, id: JobId) {
        self.cancel(id);
        let mut jobs = self.0.shared.lock();
        jobs.list
            .retain(|job| job.id != id || matches!(job.state, JobState::Running));
        if let Some(job) = jobs.find(id) {
            job.is_removed = true;
        }
        drop(jobs);
        self.0.shared.announce();
    }

    /// Waits until a job has stopped, for whatever reason. `None` if it was
    /// removed.
    pub async fn wait(&self, id: JobId) -> Option<JobStatus> {
        let mut changed = self.0.shared.changed.subscribe();
        loop {
            let status = self.status(id)?;
            if !matches!(status.state, JobState::Waiting | JobState::Running) {
                return Some(status);
            }
            changed.changed().await.ok()?;
        }
    }

    fn with_job<T>(&self, id: JobId, action: impl FnOnce(&mut Job) -> T) -> Option<T> {
        let mut jobs = self.0.shared.lock();
        jobs.find(id).filter(|job| !job.is_removed).map(action)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().expect("no code panics while it has this")
    }

    fn announce(&self) {
        self.wake.notify_one();
        self.changed.send_replace(());
    }
}

impl Jobs {
    fn find(&mut self, id: JobId) -> Option<&mut Job> {
        self.list.iter_mut().find(|job| job.id == id)
    }

    fn running(&mut self, id: JobId) -> &mut Job {
        self.find(id).expect("running jobs stay in the list")
    }
}

impl Job {
    fn status(&self) -> JobStatus {
        JobStatus {
            id: self.id,
            source: self.source.clone(),
            target: self.target.clone(),
            state: self.state.clone(),
            is_scanning: self.folders_running > 0 || !self.folders.is_empty(),
            files_total: self.files_total,
            files_done: self.files_done,
            files_skipped: self.files_skipped,
            failures: self.failures.len(),
            bytes_total: self.bytes_total,
            bytes_done: self.bytes.done.load(Relaxed),
            bytes_transferred: self.bytes.transferred.load(Relaxed),
            warnings: self.warnings,
        }
    }

    fn push(&mut self, task: Task) {
        match task.what {
            What::Root | What::Folder => self.folders.push(task),
            What::File { size } if size > LARGE_FILE => self.large_files.push_back(task),
            What::File { .. } | What::Link => self.small_files.push_back(task),
        }
    }

    /// Adds a file or folder that was not known before.
    fn discover(&mut self, task: Task) {
        match task.what {
            What::File { size } => {
                self.files_total += 1;
                self.bytes_total += size;
            }
            What::Link => self.files_total += 1,
            What::Root | What::Folder => {}
        }
        self.push(task);
    }

    /// The next task, if `running` leaves room for it.
    fn next(&mut self, running: &Running, all_links_open: bool) -> Option<Task> {
        if running.folders < FOLDERS_AT_ONCE {
            if let Some(folder) = self.folders.pop() {
                return Some(folder);
            }
        }
        if running.files >= FILES_AT_ONCE {
            return None;
        }
        if all_links_open && running.large_files < LARGE_FILES_AT_ONCE {
            if let Some(file) = self.large_files.pop_front() {
                return Some(file);
            }
        }
        self.small_files.pop_front()
    }

    fn finish(&mut self, task: Task, result: Result<Done, Error>) {
        match result {
            Ok(Done::Copied(outcome)) => match outcome {
                Outcome::Copied { warnings, .. } => {
                    self.files_done += 1;
                    self.warnings += u64::from(!warnings.is_empty());
                }
                Outcome::Skipped => self.files_skipped += 1,
            },
            Ok(Done::Root(what)) => self.discover(Task { what, ..task }),
            Ok(Done::Folder {
                children,
                final_mode,
            }) => {
                if let Some(mode) = final_mode {
                    self.final_modes.push((task.target, mode));
                }
                for child in children {
                    self.discover(child);
                }
            }
            Err(error) => self.failures.push(Failure {
                source: task.source,
                target: task.target,
                error: Arc::new(error),
                options: task.options,
                what: task.what,
            }),
        }
    }

    fn set_cancelled(&mut self) {
        self.is_cancelled = true;
        self.state = JobState::Cancelled;
        self.folders.clear();
        self.small_files.clear();
        self.large_files.clear();
        self.folders_running = 0;
    }
}

/// How many tasks of each kind are under way.
#[derive(Default)]
struct Running {
    folders: usize,
    files: usize,
    large_files: usize,
}

impl Running {
    fn count(&mut self, what: What, change: fn(usize) -> usize) {
        match what {
            What::Root | What::Folder => self.folders = change(self.folders),
            What::File { size } => {
                self.files = change(self.files);
                if size > LARGE_FILE {
                    self.large_files = change(self.large_files);
                }
            }
            What::Link => self.files = change(self.files),
        }
    }
}

async fn run(shared: Arc<Shared>) {
    loop {
        let next = {
            let mut jobs = shared.lock();
            let next = jobs
                .list
                .iter_mut()
                .find(|job| matches!(job.state, JobState::Waiting));
            next.map(|job| {
                job.state = JobState::Running;
                (job.id, job.cancel.clone())
            })
        };
        let Some((id, cancel)) = next else {
            shared.wake.notified().await;
            continue;
        };
        shared.changed.send_replace(());

        let cancelled = async {
            cancel.notified().await;
            tokio::time::sleep(CANCEL_TIME).await;
        };
        // Dropping the job's work stops what is still under way.
        let end = tokio::select! {
            end = run_job(&shared, id) => end,
            () = cancelled => JobState::Cancelled,
        };
        if let Some(job) = shared.lock().find(id) {
            job.folders_running = 0;
            let still_paused = job.stop.send_replace(Stop::No) != Stop::No;
            match end {
                JobState::Finished => job.state = JobState::Finished,
                _ if job.is_cancelled => job.set_cancelled(),
                // Resumed just before the pause took effect.
                JobState::Paused if !still_paused => job.state = JobState::Waiting,
                state => job.state = state,
            }
            // Something may have been added at the last moment.
            let has_work = !job.folders.is_empty()
                || !job.small_files.is_empty()
                || !job.large_files.is_empty();
            if has_work && !job.is_cancelled && matches!(job.state, JobState::Finished) {
                job.state = JobState::Waiting;
            }
        }
        shared.lock().list.retain(|job| !job.is_removed);
        shared.changed.send_replace(());
    }
}

/// Works on a job until nothing is left or something stops it.
async fn run_job(shared: &Arc<Shared>, id: JobId) -> JobState {
    let (direction, control, bytes) = {
        let mut jobs = shared.lock();
        let job = jobs.running(id);
        let control = Control {
            chunks: Arc::new(Semaphore::new(CHUNKS_AT_ONCE)),
            stop: job.stop.subscribe(),
            may_be_done: false,
        };
        (job.direction.clone(), control, job.bytes.clone())
    };
    let mut links = match Link::open(&direction).await {
        Ok(link) => vec![link],
        Err(error) => return JobState::Interrupted(Arc::new(error)),
    };
    let mut more_links = JoinSet::new();
    let mut asked_for_links = matches!(direction, Direction::Local);

    let mut tasks = JoinSet::new();
    let mut running = Running::default();
    let mut started = 0;
    let mut interrupted = None;
    loop {
        let is_paused = *control.stop.borrow() != Stop::No;
        let has_large_files = {
            let mut jobs = shared.lock();
            let job = jobs.running(id);
            let all_links_open = asked_for_links && more_links.is_empty();
            while interrupted.is_none() && !is_paused {
                let Some(task) = job.next(&running, all_links_open) else {
                    break;
                };
                running.count(task.what, |n| n + 1);
                // Large files start with a different session each, too.
                let mut links = links.clone();
                let first = started % links.len();
                links.rotate_left(first);
                started += 1;
                let (mut control, bytes) = (control.clone(), bytes.clone());
                control.may_be_done = task.was_interrupted;
                tasks.spawn(async move {
                    let result = run_on(&links, &task, &control, &bytes).await;
                    (task, result)
                });
            }
            job.folders_running = running.folders;
            !job.large_files.is_empty()
        };
        // One session is enough for a few small files.
        if !asked_for_links && !is_paused && (has_large_files || started > SESSIONS) {
            asked_for_links = true;
            for _ in 1..SESSIONS {
                let direction = direction.clone();
                more_links.spawn(async move { Link::open(&direction).await });
            }
        }

        // Large files may still be waiting for the other sessions.
        let is_stopping = is_paused || interrupted.is_some();
        if tasks.is_empty() && (more_links.is_empty() || is_stopping || !has_large_files) {
            if let Some(error) = interrupted {
                return JobState::Interrupted(error);
            }
            if is_paused {
                return JobState::Paused;
            }
            let modes = std::mem::take(&mut shared.lock().running(id).final_modes);
            links[0].set_final_modes(modes).await;
            return JobState::Finished;
        }

        tokio::select! {
            Some(finished) = tasks.join_next() => {
                let (task, result) = finished.expect("copying does not panic");
                running.count(task.what, |n| n - 1);
                let mut jobs = shared.lock();
                let job = jobs.running(id);
                job.folders_running = running.folders;
                match result {
                    Err(Error::Paused) => job.push(task),
                    Err(error) if error.affects_everything() => {
                        job.push(Task {
                            was_interrupted: true,
                            ..task
                        });
                        interrupted.get_or_insert(Arc::new(error));
                    }
                    result => job.finish(task, result),
                }
            }
            Some(link) = more_links.join_next() => {
                // Without more sessions, such as when the server allows only
                // one, the job is slower but still works.
                if let Ok(Ok(link)) = link {
                    links.push(link);
                }
            }
            // Failed files to try again, or a change of plans.
            () = shared.wake.notified() => {}
        }
    }
}

/// A session on each server that is involved; `None` is this computer.
#[derive(Clone)]
struct Link {
    from: Option<Arc<SftpSession>>,
    to: Option<Arc<SftpSession>>,
}

impl Link {
    async fn open(direction: &Direction) -> Result<Self, Error> {
        let session = async |login: Option<&SharedConnection>| match login {
            Some(login) => (**login).as_ref().sftp().await.map(Arc::new).map(Some),
            None => Ok(None),
        };
        let (from, to) = direction.ends();
        if let (Some(login), Some(other)) = (from, to) {
            if Arc::ptr_eq(login, other) {
                // Twice as many sessions could be more than a login allows.
                let both = session(from).await?;
                return Ok(Self {
                    from: both.clone(),
                    to: both,
                });
            }
        }
        let (from, to) = tokio::try_join!(session(from), session(to))?;
        Ok(Self { from, to })
    }

    /// Failures only leave folders with fewer restrictions for their owner.
    async fn set_final_modes(&self, modes: Vec<(PathBuf, u32)>) {
        // Inner folders come later and must be set while they are reachable.
        for (path, mode) in modes.into_iter().rev() {
            let _ = match &self.to {
                None => Local.set_path_mode(&path, mode).await,
                Some(session) => session.sftp.set_path_mode(&path, mode).await,
            };
        }
    }
}

/// Runs a task in the first session, or in all if it is a large file.
async fn run_on(
    links: &[Link],
    task: &Task,
    control: &Control,
    bytes: &Bytes,
) -> Result<Done, Error> {
    let is_large = matches!(task.what, What::File { size } if size > LARGE_FILE);
    let links = if is_large { links } else { &links[..1] };
    let striped = |end: fn(&Link) -> Option<&Arc<SftpSession>>| {
        let sessions: Vec<_> = links.iter().filter_map(end).cloned().collect();
        (!sessions.is_empty()).then(|| Striped::new(sessions, CHUNK as u64))
    };
    let from = striped(|link| link.from.as_ref());
    let to = striped(|link| link.to.as_ref());
    if let What::Root = task.what {
        match (&links[0].from, &links[0].to) {
            (None, None) => refuse_copy_into_itself(task).await?,
            (Some(from), Some(to)) => refuse_copy_into_same_server(from, to, task).await?,
            _ => {}
        }
    }
    let host = links[0].from.as_ref();
    let host = host.map_or(&b""[..], |session| session.host.as_bytes());
    match (&from, &to) {
        (None, None) => run_task((&Local, host), &Local, task, control, bytes).await,
        (Some(from), None) => run_task((from, host), &Local, task, control, bytes).await,
        (None, Some(to)) => run_task((&Local, host), to, task, control, bytes).await,
        (Some(from), Some(to)) => run_task((from, host), to, task, control, bytes).await,
    }
}

async fn run_task<S: Place, D: Place>(
    (from, host): (&S, &[u8]),
    to: &D,
    task: &Task,
    control: &Control,
    bytes: &Bytes,
) -> Result<Done, Error> {
    let (source, target) = (task.source.as_path(), task.target.as_path());
    match task.what {
        What::Root => {
            let info = from.info(source, true).await;
            let info = info.map_err(|e| read_error(source, e))?;
            let info = info.ok_or_else(|| read_error(source, io::ErrorKind::NotFound.into()))?;
            Ok(Done::Root(match info.kind {
                FileKind::Directory => What::Folder,
                _ => What::File { size: info.size },
            }))
        }
        What::Folder => copy_folder((from, source), (to, target), task).await,
        What::Link => {
            let copied = copy_link((from, source), (to, target), &task.options).await;
            copied.map(Done::Copied)
        }
        What::File { size } => {
            let mut last = None;
            let count = |progress: crate::Progress| {
                let before = task.counted.swap(progress.done, Relaxed);
                // Wraps around if less is there than expected.
                let new = progress.done.wrapping_sub(before);
                bytes.done.fetch_add(new, Relaxed);
                // The first report is what an earlier attempt copied.
                if let Some(last) = last {
                    bytes.transferred.fetch_add(progress.done - last, Relaxed);
                }
                last = Some(progress.done);
            };
            let (from, to) = ((from, host, source), (to, target));
            let result = copy_file(from, to, &task.options, control, count).await;
            let will_continue =
                |error: &Error| matches!(error, Error::Paused) || error.affects_everything();
            match &result {
                // The file may have changed size since it was listed.
                Ok(_) => {
                    let counted = task.counted.load(Relaxed);
                    bytes.done.fetch_add(size.wrapping_sub(counted), Relaxed);
                }
                Err(error) if will_continue(error) => {}
                Err(_) => {
                    let counted = task.counted.swap(0, Relaxed);
                    bytes.done.fetch_sub(counted, Relaxed);
                }
            }
            result.map(Done::Copied)
        }
    }
}

async fn copy_folder<S: Place, D: Place>(
    (from, source): (&S, &Path),
    (to, target): (&D, &Path),
    task: &Task,
) -> Result<Done, Error> {
    let entries = from.list(source).await.map_err(|e| Error::List {
        path: source.to_owned(),
        source: e,
    })?;

    let mut final_mode = None;
    let mut is_new = true;
    if let Err(error) = to.create_folder(target).await {
        // Servers don't say clearly that the name is taken.
        match to.info(target, true).await {
            Ok(Some(info)) if info.kind == FileKind::Directory => {
                // An empty one may be ours, created just before the
                // connection was lost.
                let is_empty =
                    async || matches!(to.list(target).await, Ok(found) if found.is_empty());
                is_new = task.was_interrupted && is_empty().await;
            }
            Ok(Some(_)) => {
                return Err(Error::NotAFolder {
                    path: target.to_owned(),
                });
            }
            _ => return Err(change_error("create", target, error)),
        }
    }
    if is_new {
        let info = from.info(source, true).await;
        let info = info.map_err(|e| read_error(source, e))?;
        if let Some(mode) = info.and_then(|info| info.mode) {
            let mode = mode & 0o777;
            // Private folders must be private before anything is put in.
            match to.set_path_mode(target, mode | 0o700).await {
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                    return Err(change_error("create", target, e));
                }
                _ => final_mode = (mode & 0o700 != 0o700).then_some(mode),
            }
        }
    }

    let children = entries.into_iter().map(|entry| Task {
        what: match entry.kind {
            FileKind::Directory => What::Folder,
            FileKind::Symlink => What::Link,
            // Anything that is not a file is reported when it is its turn.
            FileKind::File | FileKind::Other => What::File {
                size: entry.size.unwrap_or(0),
            },
        },
        source: source.join(&entry.name),
        target: target.join(&entry.name),
        options: task.options.clone(),
        counted: Arc::default(),
        was_interrupted: false,
    });
    Ok(Done::Folder {
        children: children.collect(),
        final_mode,
    })
}

/// Otherwise the copy would find itself in the source, and never end.
async fn refuse_copy_into_itself(task: &Task) -> Result<(), Error> {
    let source = crate::local::full_path(&task.source).await?;
    if !crate::local::is_folder(&source).await? {
        return Ok(());
    }
    // The target itself may not exist yet.
    let parent = match task.target.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => return Ok(()),
    };
    let parent = crate::local::full_path(parent).await?;
    let target = parent.join(task.target.file_name().unwrap_or_default());
    if target.starts_with(&source) {
        return Err(Error::IntoItself { path: source });
    }
    Ok(())
}

/// Like [`refuse_copy_into_itself`], for two logins that may lead to the same
/// server under different names.
async fn refuse_copy_into_same_server(
    from: &Arc<SftpSession>,
    to: &Arc<SftpSession>,
    task: &Task,
) -> Result<(), Error> {
    if !from.is_folder(&task.source).await? {
        return Ok(());
    }
    let source = from.full_path(&task.source).await?;
    // The target itself may not exist yet.
    let (folder, target) = if to.is_folder(&task.target).await? {
        let target = to.full_path(&task.target).await?;
        (target.clone(), target)
    } else {
        let parent = match task.target.parent() {
            Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
            Some(parent) => parent,
            None => return Ok(()),
        };
        let parent = to.full_path(parent).await?;
        let target = parent.join(task.target.file_name().unwrap_or_default());
        (parent, target)
    };
    if !target.starts_with(&source) {
        return Ok(());
    }

    if Arc::ptr_eq(from, to) {
        return Err(Error::IntoItself { path: source });
    }

    // Different servers often have the same paths, so see whether something
    // created on one appears on the other.
    let probe = folder.join(new_marker());
    let created = to.sftp.create_folder(&probe).await;
    created.map_err(|e| change_error("create a folder in", &folder, e))?;
    let seen = from.sftp.info(&probe, false).await;
    let _ = to.sftp.fs().remove_dir(&probe).await;
    match seen {
        Ok(Some(_)) => Err(Error::IntoItself { path: source }),
        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Err(read_error(&source, e)),
        _ => Ok(()),
    }
}
