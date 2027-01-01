use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Local};
use clap::{Args, Parser, Subcommand, ValueEnum};
use payam_core::{
    ConnectOptions, Connection, Direction, Entry, Error, FileKind, JobState, JobStatus, OnConflict,
    Outcome, Progress, Queue, TransferOptions, Warning,
};

/// Test Payam's transfer engine from the command line.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Use this SSH configuration file
    #[arg(short = 'F', long, global = true, value_name = "FILE")]
    ssh_config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List a remote folder
    Ls {
        /// HOST or HOST:PATH; without a path, lists your home folder
        target: String,

        /// Also show hidden entries, whose names start with a dot
        #[arg(short, long)]
        all: bool,
    },
    /// Download a file or folder; run it again to resume an interrupted download
    Get {
        /// HOST:PATH
        source: String,

        /// File or folder to download to
        #[arg(default_value = ".")]
        target: PathBuf,

        #[command(flatten)]
        options: CopyOptions,
    },
    /// Upload a file or folder; run it again to resume an interrupted upload
    Put {
        source: PathBuf,

        /// HOST or HOST:PATH; without a path, uploads to your home folder
        target: String,

        #[command(flatten)]
        options: CopyOptions,
    },
    /// Copy a file or folder from one server to another, through this computer
    Copy {
        /// HOST:PATH
        source: String,

        /// HOST or HOST:PATH; without a path, copies to your home folder
        target: String,

        #[command(flatten)]
        options: CopyOptions,
    },
}

#[derive(Args)]
struct CopyOptions {
    /// What to do if the file already exists
    #[arg(long, value_enum, default_value = "fail", value_name = "ACTION")]
    if_exists: IfExists,

    /// If the folder allows no new files, write directly into the existing
    /// file; an interruption then leaves it damaged
    #[arg(long)]
    in_place: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum IfExists {
    Fail,
    Overwrite,
    Skip,
    /// Keep both, adding a number to the new name
    Rename,
    /// Overwrite only if the source is newer
    Newer,
}

impl From<CopyOptions> for TransferOptions {
    fn from(options: CopyOptions) -> Self {
        Self {
            on_conflict: match options.if_exists {
                IfExists::Fail => OnConflict::Fail,
                IfExists::Overwrite => OnConflict::Overwrite,
                IfExists::Skip => OnConflict::Skip,
                IfExists::Rename => OnConflict::Rename,
                IfExists::Newer => OnConflict::KeepNewer,
            },
            allow_in_place: options.in_place,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Returning on Ctrl+C, instead of being killed, lets the login close.
    tokio::select! {
        result = run(cli) => result,
        _ = tokio::signal::ctrl_c() => anyhow::bail!("cancelled"),
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let connect = ConnectOptions {
        config_file: cli.ssh_config,
        prompt_handler: None,
        timeout: None,
        password: None,
    };
    match cli.command {
        Command::Ls { target, all } => {
            let (host, path) = split_target(&target);
            let connection = Connection::open(host, connect).await?;
            let mut entries = connection.sftp().await?.list(Path::new(path)).await?;
            if !all {
                entries.retain(|entry| !entry.is_hidden());
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));

            let mut out = std::io::stdout().lock();
            for entry in &entries {
                match writeln!(out, "{}", format_entry(entry)) {
                    // The reader, such as `head`, has seen enough.
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
                    result => result?,
                }
            }
            Ok(())
        }
        Command::Get {
            source,
            mut target,
            options,
        } => {
            let (host, path) = split_target(&source);
            let remote = Path::new(path);
            let name = remote.file_name().context("name a file to download")?;
            if target.is_dir() || ends_with_slash(target.as_os_str()) {
                target.push(name);
            }
            let connection = Connection::open(host, connect).await?;
            let sftp = connection.sftp().await?;
            if sftp.is_folder(remote).await? {
                drop(sftp);
                let direction = Direction::Download(Arc::new(connection));
                return copy_in_queue(direction, remote, &target, options).await;
            }
            let mut meter = Meter::new();
            let result = sftp
                .download(remote, &target, &options.into(), |p| meter.show(p))
                .await;
            meter.clear();
            report(result)
        }
        Command::Put {
            source,
            target,
            options,
        } => {
            let (host, path) = split_target(&target);
            let mut remote = PathBuf::from(path);
            let name = source.file_name().context("name a file to upload")?;
            let connection = Connection::open(host, connect).await?;
            let sftp = connection.sftp().await?;
            if ends_with_slash(remote.as_os_str()) || sftp.is_folder(&remote).await? {
                remote.push(name);
            }
            if source.is_dir() {
                drop(sftp);
                let direction = Direction::Upload(Arc::new(connection));
                return copy_in_queue(direction, &source, &remote, options).await;
            }
            let mut meter = Meter::new();
            let result = sftp
                .upload(&source, &remote, &options.into(), |p| meter.show(p))
                .await;
            meter.clear();
            report(result)
        }
        Command::Copy {
            source,
            target,
            options,
        } => {
            let (from_host, path) = split_target(&source);
            let source = Path::new(path);
            let name = source.file_name().context("name a file to copy")?;
            let (to_host, path) = split_target(&target);
            let mut target = PathBuf::from(path);
            // One after the other, because both may ask for a password.
            let from = Connection::open(from_host, connect.clone()).await?;
            let to = Connection::open(to_host, connect).await?;
            if ends_with_slash(target.as_os_str()) || to.sftp().await?.is_folder(&target).await? {
                target.push(name);
            }
            let direction = Direction::Between {
                from: Arc::new(from),
                to: Arc::new(to),
            };
            copy_in_queue(direction, source, &target, options).await
        }
    }
}

async fn copy_in_queue(
    direction: Direction,
    source: &Path,
    target: &Path,
    options: CopyOptions,
) -> anyhow::Result<()> {
    let queue = Queue::new(&tokio::runtime::Handle::current());
    let id = queue.add(direction, source.into(), target.into(), options.into());
    let mut meter = Meter::new();
    let show_progress = async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(status) = queue.status(id) {
                meter.show_job(&status);
            }
        }
    };
    let status = tokio::select! {
        status = queue.wait(id) => status.expect("the job is not removed"),
        () = show_progress => unreachable!("runs until the job ends"),
    };
    meter.clear();

    let failures = queue.failures(id);
    for failure in &failures {
        let source = std::error::Error::source(&*failure.error);
        let reason = source.map_or(String::new(), |reason| format!(": {reason}"));
        let text = format!("Not copied: {}{reason}", failure.error);
        eprintln!("{}", printable(OsStr::new(&text)));
    }
    let target = printable(target.as_os_str());
    eprintln!(
        "Copied {} files to {target}, skipped {}, failed {}",
        status.files_done,
        status.files_skipped,
        failures.len()
    );
    if status.warnings > 0 {
        let count = status.warnings;
        eprintln!("Warning: {count} files could not keep their owner, permissions or time");
    }
    if let JobState::Interrupted(error) = &status.state {
        anyhow::bail!("{error}; to continue, run this again with --if-exists skip");
    }
    if failures
        .iter()
        .any(|f| matches!(*f.error, Error::AlreadyExists { .. }))
    {
        anyhow::bail!("some files already exist; choose what to do with --if-exists");
    }
    anyhow::ensure!(failures.is_empty(), "some files were not copied");
    Ok(())
}

/// `new/` names a folder even if it does not exist.
fn ends_with_slash(path: &OsStr) -> bool {
    path.as_encoded_bytes().ends_with(b"/")
}

fn report(result: Result<Outcome, Error>) -> anyhow::Result<()> {
    let hint = match &result {
        Err(Error::AlreadyExists { .. }) => "choose what to do with --if-exists",
        Err(Error::FolderNotWritable { .. }) => {
            "to replace an existing file anyway, use --if-exists overwrite --in-place"
        }
        _ => "",
    };
    let outcome = match result {
        Err(error) if !hint.is_empty() => anyhow::bail!("{error}; {hint}"),
        result => result?,
    };
    match outcome {
        Outcome::Skipped => eprintln!("Skipped: the file already exists"),
        Outcome::Copied {
            path,
            resumed_from,
            warnings,
        } => {
            let path = printable(path.as_os_str());
            if resumed_from > 0 {
                eprintln!("Copied to {path}, resumed from {}", size(resumed_from));
            } else {
                eprintln!("Copied to {path}");
            }
            for warning in warnings {
                let text = match warning {
                    Warning::OwnerChanged => "the file now has a different owner or group",
                    Warning::PermissionsNotSet => "the permissions could not be set",
                    Warning::ModifiedTimeNotSet => "the modification time could not be set",
                    _ => "some details of the file could not be kept",
                };
                eprintln!("Warning: {text}");
            }
        }
    }
    Ok(())
}

/// Shows progress on the terminal, if there is one.
struct Meter {
    enabled: bool,
    /// When the transfer started, and how much was already there.
    start: Option<(Instant, u64)>,
    last: Option<Instant>,
}

impl Meter {
    fn new() -> Self {
        Self {
            enabled: std::io::stderr().is_terminal(),
            start: None,
            last: None,
        }
    }

    fn show(&mut self, Progress { done, total }: Progress) {
        let now = Instant::now();
        let recently = |last| now - last < Duration::from_millis(100);
        if !self.enabled || self.last.is_some_and(recently) {
            return;
        }
        self.last = Some(now);
        let (start, already) = *self.start.get_or_insert((now, done));
        let speed = (done - already) as f64 / (now - start).as_secs_f64().max(0.001);
        let percent = (done * 100).checked_div(total).unwrap_or(100);
        let (done, total, speed) = (size(done), size(total), size(speed as u64));
        eprint!("\r\x1b[K{percent:>3}%  {done} of {total}  {speed}/s");
    }

    fn show_job(&mut self, job: &JobStatus) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        self.last = Some(now);
        let (start, _) = *self.start.get_or_insert((now, 0));
        let speed = job.bytes_transferred as f64 / (now - start).as_secs_f64().max(0.001);
        let (files, total) = (job.files_done + job.files_skipped, job.files_total);
        let more = if job.is_scanning { "+" } else { "" };
        let (bytes, all) = (size(job.bytes_done), size(job.bytes_total));
        let speed = size(speed as u64);
        eprint!("\r\x1b[K{files} of {total}{more} files  {bytes} of {all}{more}  {speed}/s");
    }

    fn clear(&self) {
        if self.last.is_some() {
            eprint!("\r\x1b[K");
        }
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB"] {
        if value < 1024.0 {
            let decimals = if unit == "B" { 0 } else { 1 };
            return format!("{value:.decimals$} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} GiB")
}

/// Splits `host:path`. IPv6 addresses must be in brackets: `[::1]:path`.
fn split_target(target: &str) -> (&str, &str) {
    let (host, path) = match target.strip_prefix('[').and_then(|t| t.split_once(']')) {
        // ssh itself expects an IPv6 address without the brackets.
        Some((host, rest)) => (host, rest.strip_prefix(':').unwrap_or(rest)),
        None => target.split_once(':').unwrap_or((target, "")),
    };
    (host, if path.is_empty() { "." } else { path })
}

fn format_entry(entry: &Entry) -> String {
    let kind = match entry.kind {
        FileKind::File => '-',
        FileKind::Directory => 'd',
        FileKind::Symlink => 'l',
        FileKind::Other => '?',
    };
    let mode = entry.mode.map_or("?".into(), |mode| format!("{mode:04o}"));
    let size = entry.size.map_or("?".into(), |size| size.to_string());
    let modified = entry.modified.map_or("?".into(), |time| {
        DateTime::<Local>::from(time)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    });
    let name = printable(&entry.name);
    format!("{kind} {mode:>4} {size:>12} {modified:>16} {name}")
}

/// Replaces control characters, which a server could use to manipulate the
/// terminal.
fn printable(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_targets() {
        assert_eq!(split_target("web"), ("web", "."));
        assert_eq!(split_target("web:"), ("web", "."));
        assert_eq!(split_target("me@web:/var/log"), ("me@web", "/var/log"));
        assert_eq!(split_target("web:a:b"), ("web", "a:b"));
        assert_eq!(split_target("[::1]:/tmp"), ("::1", "/tmp"));
        assert_eq!(split_target("web:/a]b:c"), ("web", "/a]b:c"));
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(5 << 30), "5.0 GiB");
    }

    #[test]
    fn control_characters_are_not_printed() {
        assert_eq!(
            printable(OsStr::new("a\x1b[2Jb\n")),
            "a\u{fffd}[2Jb\u{fffd}"
        );
    }
}
