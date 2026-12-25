use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("could not run ssh; is the OpenSSH client installed?")]
    SshNotRunnable(#[source] std::io::Error),

    #[error("could not create a private folder for the connection")]
    ControlDir(#[source] std::io::Error),

    #[error("the login was cancelled")]
    Cancelled,

    /// `reason` is what ssh itself reported.
    #[error("could not connect to {host}: {reason}")]
    Connect { host: String, reason: String },

    /// `reason` is what ssh reported, or our best explanation if it was silent.
    #[error("could not start SFTP on {host}: {reason}")]
    SftpStart { host: String, reason: String },

    #[error("could not list {}", path.display())]
    List {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not read {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not write {}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// `action` completes the sentence "could not …".
    #[error("could not {action} {}", path.display())]
    Change {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Only regular files can be copied or replaced.
    #[error("{} is not a regular file", path.display())]
    NotAFile { path: PathBuf },

    #[error("{} already exists", path.display())]
    AlreadyExists { path: PathBuf },

    /// See [`TransferOptions::allow_in_place`](crate::TransferOptions).
    #[error("no permission to create files in {}", folder_name(path))]
    FolderNotWritable { path: PathBuf },

    #[error("{} changed while it was being copied", path.display())]
    SourceChanged { path: PathBuf },
}

/// Relative paths can have an empty parent.
fn folder_name(path: &std::path::Path) -> String {
    if path.as_os_str().is_empty() {
        "the starting folder".to_owned()
    } else {
        path.display().to_string()
    }
}
