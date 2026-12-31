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

    /// The SSH configuration was not changed, because of `reason`.
    #[error("{reason}")]
    HostSettings { reason: String },

    /// `reason` is what ssh itself reported.
    #[error("could not connect to {host}: {reason}")]
    Connect { host: String, reason: String },

    /// `reason` is what ssh reported, or our best explanation if it was silent.
    #[error("could not start SFTP on {host}: {reason}")]
    SftpStart { host: String, reason: String },

    #[error("could not read how busy {host} is: {reason}")]
    Resources { host: String, reason: String },

    #[error("{host} does not seem to run Linux, so its resources cannot be shown")]
    NotLinux { host: String },

    /// `reason` is what Docker reported.
    #[error("Docker on {host} reported a problem: {reason}")]
    Docker { host: String, reason: String },

    #[error("could not use Docker on {host}: {reason}")]
    DockerNotRun { host: String, reason: String },

    #[error("{host} does not seem to have Docker")]
    NoDocker { host: String },

    #[error("your user on {host} is not allowed to use Docker")]
    DockerNotAllowed { host: String },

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

    #[error("{} is in the way of a folder", path.display())]
    NotAFolder { path: PathBuf },

    #[error("{} cannot be copied into itself", path.display())]
    IntoItself { path: PathBuf },

    /// The queue stopped this file on request; it can continue later.
    #[error("the transfer was paused")]
    Paused,
}

impl Error {
    /// Whether the connection to the server was lost during the operation.
    pub fn is_connection_lost(&self) -> bool {
        match self {
            Self::List { source, .. }
            | Self::Read { source, .. }
            | Self::Write { source, .. }
            | Self::Change { source, .. } => source.kind() == std::io::ErrorKind::ConnectionAborted,
            _ => false,
        }
    }

    /// Whether every other file would fail too, because the connection is lost
    /// or this computer's disk is full.
    pub fn affects_everything(&self) -> bool {
        use std::io::ErrorKind;
        match self {
            Self::SshNotRunnable(_) | Self::ControlDir(_) | Self::SftpStart { .. } => true,
            Self::List { source, .. }
            | Self::Read { source, .. }
            | Self::Write { source, .. }
            | Self::Change { source, .. } => matches!(
                source.kind(),
                ErrorKind::ConnectionAborted | ErrorKind::StorageFull | ErrorKind::QuotaExceeded
            ),
            _ => false,
        }
    }
}

/// Relative paths can have an empty parent.
fn folder_name(path: &std::path::Path) -> String {
    if path.as_os_str().is_empty() {
        "the starting folder".to_owned()
    } else {
        path.display().to_string()
    }
}
