use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use clap::{Parser, Subcommand};
use payam_core::{ConnectOptions, Connection, Entry, FileKind};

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
    let options = ConnectOptions {
        config_file: cli.ssh_config,
    };
    match cli.command {
        Command::Ls { target, all } => {
            let (host, path) = split_target(&target);
            let connection = Connection::open(host, options).await?;
            let mut entries = connection.sftp().await?.list(Path::new(path)).await?;
            if !all {
                entries.retain(|entry| !is_hidden(&entry.name));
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
    }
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

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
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
    fn names_starting_with_a_dot_are_hidden() {
        assert!(is_hidden(OsStr::new(".env")));
        assert!(!is_hidden(OsStr::new("notes.txt")));
    }

    #[test]
    fn control_characters_are_not_printed() {
        assert_eq!(
            printable(OsStr::new("a\x1b[2Jb\n")),
            "a\u{fffd}[2Jb\u{fffd}"
        );
    }
}
