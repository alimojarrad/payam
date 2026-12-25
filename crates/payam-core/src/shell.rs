//! Deleting whole folders with the server's own `rm`, which is much faster
//! than SFTP because nothing inside has to be asked for one by one.

use std::ffi::OsString;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// How long a server may take to start the script, but not to finish it.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs scripts on a server, over a login that is already open.
#[derive(Debug)]
pub(crate) struct Shell {
    /// Arguments for `ssh`, up to and including the host.
    pub ssh: Vec<OsString>,
}

impl Shell {
    /// Deletes `folder` if it contains the folder `marker`, and returns whether
    /// that seems to have worked. Many servers have no shell or no `rm`.
    pub async fn delete_marked(&self, folder: &Path, marker: &str) -> bool {
        let Ok(mut child) = Command::new("ssh")
            .args(&self.ssh)
            // The script is sent as input, because the user's own shell, which
            // may have other rules for quoting, reads the command.
            .arg("sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return false;
        };
        let mut input = child.stdin.take().expect("stdin is piped");
        let mut output = BufReader::new(child.stdout.take().expect("stdout is piped"));

        let started = async {
            input.write_all(&script(folder, marker)).await.ok()?;
            drop(input);
            // Startup files of the user's shell may print something first.
            let mut line = Vec::new();
            while output.read_until(b'\n', &mut line).await.ok()? > 0 {
                if line.trim_ascii() == marker.as_bytes() {
                    return Some(());
                }
                line.clear();
            }
            None
        };
        match tokio::time::timeout(START_TIMEOUT, started).await {
            Ok(Some(())) => child.wait().await.is_ok_and(|status| status.success()),
            _ => false,
        }
    }
}

/// Whether the path means the same wherever the shell starts, and is safe to
/// give to `rm`.
pub(crate) fn is_plain(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && !path.as_os_str().as_bytes().ends_with(b"/")
        && !path.components().any(|part| part == Component::ParentDir)
}

/// A name that no other folder contains.
pub(crate) fn new_marker() -> String {
    // Randomly seeded each time.
    let random = || RandomState::new().hash_one(std::process::id());
    format!(".payam-delete-{:016x}{:016x}", random(), random())
}

fn script(folder: &Path, marker: &str) -> Vec<u8> {
    let folder = quote(folder.as_os_str().as_bytes());
    let mut script = b"[ -d ".to_vec();
    script.extend(&folder);
    script.extend(format!("/{marker} ] && echo {marker} && rm -rf -- ").bytes());
    script.extend(&folder);
    script.push(b'\n');
    script
}

/// In single quotes, only the single quote itself is special to `sh`.
fn quote(text: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for &byte in text {
        match byte {
            b'\'' => quoted.extend(br"'\''"),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_paths_are_given_to_rm() {
        for path in ["/a", "/a/b c", "/a/-rf", "/a/..b"] {
            assert!(is_plain(Path::new(path)), "{path}");
        }
        for path in ["", "/", "a", "~", "/a/", "/a/..", "/a/../b", "//"] {
            assert!(!is_plain(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn quotes_everything() {
        assert_eq!(
            script(Path::new("/it's $HOME"), "m"),
            br"[ -d '/it'\''s $HOME'/m ] && echo m && rm -rf -- '/it'\''s $HOME'
"
        );
    }
}
