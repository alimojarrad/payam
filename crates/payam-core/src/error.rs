use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("could not run ssh; is the OpenSSH client installed?")]
    SshNotRunnable(#[source] std::io::Error),

    #[error("could not create a private folder for the connection")]
    ControlDir(#[source] std::io::Error),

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
        source: openssh_sftp_client::Error,
    },
}
