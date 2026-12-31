use std::ffi::OsString;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use openssh_sftp_client::{Sftp, SftpOptions};
use tempfile::TempDir;
use tokio::process::Command;

use crate::prompt::{Password, PromptServer, SavedPassword};
use crate::shell::Shell;
use crate::{
    Container, ContainerAction, Error, PromptHandler, ResourceMonitor, SftpSession, docker,
};

/// If Payam is killed, the login closes by itself after this many idle seconds.
const ORPHAN_TIMEOUT_SECS: u32 = 15;

/// How often to ask a silent server for a sign of life. After three questions
/// without an answer, `ssh` gives up; by default it would wait forever.
const KEEP_ALIVE_SECS: u32 = 15;

/// See [`ConnectOptions::timeout`].
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// Use this SSH configuration file instead of the default ones.
    pub config_file: Option<PathBuf>,
    /// Who answers questions; without one, `ssh` asks on the terminal.
    pub prompt_handler: Option<PromptHandler>,
    /// How long a server may take to answer, in whole seconds; without one,
    /// [`DEFAULT_CONNECT_TIMEOUT`]. A `ConnectTimeout` in the SSH configuration
    /// comes first, and there is no limit through a proxy. The time to answer
    /// questions, such as for a password, is extra.
    pub timeout: Option<Duration>,
    /// Tried once if the host asks for it, before the prompt handler. Not used
    /// without one.
    pub password: Option<Password>,
}

/// A login to one host. Every session opened from it shares that login.
///
/// The login ends when this is dropped, which also ends its sessions.
#[derive(Debug)]
pub struct Connection {
    host: String,
    options: ConnectOptions,
    dir: TempDir,
}

impl Connection {
    /// Logs in to `host`, which can be anything `ssh` accepts as a destination.
    ///
    /// Passwords and new host keys are asked for as set in the options. Fails if
    /// the server does not answer in time. To cancel, drop the future.
    pub async fn open(host: &str, options: ConnectOptions) -> Result<Self, Error> {
        let connection = Self {
            host: host.to_owned(),
            options,
            dir: control_dir().map_err(Error::ControlDir)?,
        };
        let log = connection.dir.path().join("login.log");

        let settings = connection.settings().await?;
        let handler = connection.options.prompt_handler.as_ref();
        let prompts = handler
            .map(|handler| {
                let password = connection.options.password.clone();
                let saved = password.and_then(|password| SavedPassword::new(password, &settings));
                PromptServer::start(handler, connection.dir.path(), saved)
            })
            .transpose()
            .map_err(Error::ControlDir)?;

        // With -f, ssh goes to the background only after logging in, so its
        // exit status tells us whether the login worked.
        let mut login = Command::from(connection.ssh());
        login
            .args(["-M", "-N", "-f", "-E"])
            .arg(&log)
            .arg("-o")
            .arg(format!("ControlPersist={ORPHAN_TIMEOUT_SECS}"));
        if lacks_timeout(&settings) {
            let timeout = connection.options.timeout;
            // To ssh, zero means no limit.
            let seconds = timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT).as_secs().max(1);
            login.arg("-o").arg(format!("ConnectTimeout={seconds}"));
        }
        if lacks_keep_alive(&settings) {
            let option = format!("ServerAliveInterval={KEEP_ALIVE_SECS}");
            login.arg("-o").arg(option);
        }
        login
            .arg("--")
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        let status = match &prompts {
            None => login.status().await,
            Some(prompts) => {
                login.envs(prompts.environment());
                tokio::select! {
                    status = login.status() => status,
                    // Without an answer ssh would only ask again.
                    () = prompts.run() => return Err(Error::Cancelled),
                }
            }
        }
        .map_err(Error::SshNotRunnable)?;

        if status.success() {
            Ok(connection)
        } else {
            Err(Error::Connect {
                host: host.to_owned(),
                reason: read_log(&log).unwrap_or_else(|| "ssh gave no reason".to_owned()),
            })
        }
    }

    /// Whether the login is still open. A network failure is only noticed after
    /// a while, so this can be wrong for a moment.
    pub async fn is_open(&self) -> bool {
        let status = Command::from(self.ssh())
            .args(["-O", "check", "--", &self.host])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await;
        status.is_ok_and(|status| status.success())
    }

    /// The settings for this host, as printed by `ssh`. Does not connect.
    async fn settings(&self) -> Result<String, Error> {
        let output = Command::from(self.ssh())
            .args(["-G", "--", &self.host])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(Error::SshNotRunnable)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Opens an SFTP session without logging in again.
    pub async fn sftp(&self) -> Result<SftpSession, Error> {
        let log = tempfile::Builder::new()
            .prefix("sftp-")
            .tempfile_in(self.dir.path())
            .map_err(Error::ControlDir)?;

        let mut child = Command::from(self.shared_ssh())
            .arg("-E")
            .arg(log.path())
            .args(["-s", "--", &self.host, "sftp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::SshNotRunnable)?;

        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        // By default the library holds requests back for a moment, which adds
        // up when many small files each need several.
        let options = SftpOptions::new().flush_interval(std::time::Duration::ZERO);
        match Sftp::new(stdin, stdout, options).await {
            Ok(sftp) => {
                let ssh = self.shell_args();
                Ok(SftpSession::new(
                    sftp,
                    self.host.clone(),
                    Shell { ssh },
                    child,
                ))
            }
            Err(error) => {
                // Let ssh finish writing its own, more useful, explanation.
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
                let reason = read_log(log.path()).unwrap_or_else(|| {
                    // ssh says nothing when a server refuses SFTP on a shared
                    // login; the session just ends.
                    format!("the server ended the session; it may not support SFTP ({error})")
                });
                Err(Error::SftpStart {
                    host: self.host.clone(),
                    reason,
                })
            }
        }
    }

    /// Starts to watch how busy the server is, without logging in again.
    pub async fn resources(&self) -> Result<ResourceMonitor, Error> {
        ResourceMonitor::start(&self.host, &self.shell_args()).await
    }

    /// Whether the server has the `docker` program. The user may still not be
    /// allowed to use it.
    pub async fn has_docker(&self) -> bool {
        docker::is_installed(&self.host, &self.shell_args()).await
    }

    /// All Docker containers on the server, also the stopped ones.
    pub async fn containers(&self) -> Result<Vec<Container>, Error> {
        docker::list(&self.host, &self.shell_args()).await
    }

    /// Returns when it is done, which takes a while for programs that are slow
    /// to stop.
    pub async fn change_container(
        &self,
        container: &Container,
        action: ContainerAction,
    ) -> Result<(), Error> {
        docker::change(&self.host, &self.shell_args(), container, action).await
    }

    /// Arguments for `ssh` to run a command, up to and including the host.
    fn shell_args(&self) -> Vec<OsString> {
        let mut ssh = self.shared_ssh();
        ssh.args(["--", &self.host]);
        ssh.get_args().map(ToOwned::to_owned).collect()
    }

    /// The program and arguments that show a shell on the server, over the open
    /// login. Has to run in a terminal.
    pub fn terminal_command(&self) -> Vec<OsString> {
        self.in_terminal(None)
    }

    /// Like [`Self::terminal_command`], but inside a container.
    pub fn container_shell_command(&self, container: &Container) -> Vec<OsString> {
        self.in_terminal(Some(&docker::shell_command(container)))
    }

    /// Like [`Self::terminal_command`], but shows the latest output of a
    /// container and then what is new, until the container stops.
    pub fn container_logs_command(&self, container: &Container) -> Vec<OsString> {
        self.in_terminal(Some(&docker::logs_command(container)))
    }

    fn in_terminal(&self, remote_command: Option<&str>) -> Vec<OsString> {
        let mut command = self.any_ssh();
        only_shared(&mut command);
        if remote_command.is_some() {
            // ssh refuses to run two commands.
            command.args(["-o", "RemoteCommand=none"]);
        }
        command
            .args(["-o", "RequestTTY=force", "--"])
            .arg(&self.host)
            .args(remote_command);
        let program = command.get_program().to_owned();
        let args = command.get_args().map(ToOwned::to_owned);
        std::iter::once(program).chain(args).collect()
    }

    /// For sessions that use the open login.
    fn shared_ssh(&self) -> std::process::Command {
        let mut command = self.ssh();
        only_shared(&mut command);
        command
    }

    /// For everything but terminals.
    fn ssh(&self) -> std::process::Command {
        let mut command = self.any_ssh();
        // Settings meant for terminal logins would break or slow down ours.
        for option in ["ForwardX11=no", "RemoteCommand=none", "RequestTTY=no"] {
            command.args(["-o", option]);
        }
        command
    }

    /// The parts of the command line shared by every `ssh` we start.
    fn any_ssh(&self) -> std::process::Command {
        let mut command = std::process::Command::new("ssh");
        if let Some(file) = &self.options.config_file {
            command.arg("-F").arg(file);
        }
        command.arg("-S").arg(self.dir.path().join("ctl"));
        // Port forwards may already be in use by another login.
        command.args(["-o", "ClearAllForwardings=yes"]);
        command
    }
}

impl AsRef<Self> for Connection {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // This only talks to the local ssh process, so it returns quickly.
        let _ = self
            .ssh()
            .args(["-O", "exit", "--", &self.host])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// If the shared login is gone, fail instead of asking for a password at an
/// unexpected moment.
fn only_shared(ssh: &mut std::process::Command) {
    ssh.args(["-o", "ControlMaster=no", "-o", "BatchMode=yes"]);
}

/// Whether the settings printed by `ssh -G` need a timeout from us, which would
/// replace a configured one.
///
/// Through a proxy they don't: there `ssh` also counts the time the user takes
/// to log in to the jump host.
fn lacks_timeout(settings: &str) -> bool {
    let has_proxy = settings
        .lines()
        .any(|line| line.starts_with("proxyjump ") || line.starts_with("proxycommand "));
    !has_proxy && settings.lines().any(|line| line == "connecttimeout none")
}

/// Whether `ssh` would not notice that the server is gone.
fn lacks_keep_alive(settings: &str) -> bool {
    settings.lines().any(|line| line == "serveraliveinterval 0")
}

/// Creates a folder only this user can open. Its path must be short, because
/// Unix socket paths are limited to about 100 bytes.
fn control_dir() -> std::io::Result<TempDir> {
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    tempfile::Builder::new()
        .prefix("payam-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

/// What `ssh` wrote to its log, if anything.
fn read_log(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(bytes.trim_ascii()).into_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::{lacks_keep_alive, lacks_timeout};

    #[test]
    fn configured_keep_alive_is_kept() {
        assert!(lacks_keep_alive("port 22\nserveraliveinterval 0\n"));
        assert!(!lacks_keep_alive("port 22\nserveraliveinterval 60\n"));
    }

    #[test]
    fn timeout_is_only_added_where_it_is_safe() {
        assert!(lacks_timeout("port 22\nconnecttimeout none\n"));
        assert!(!lacks_timeout("port 22\nconnecttimeout 40\n"));
        assert!(!lacks_timeout("connecttimeout none\nproxyjump gate\n"));
        assert!(!lacks_timeout(
            "connecttimeout none\nproxycommand nc %h %p\n"
        ));
    }
}
