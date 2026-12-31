//! Docker containers on a server, through its own `docker` program.

use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::Error;
use crate::shell::new_marker;

/// How long a server may take to answer a question.
const TIMEOUT: Duration = Duration::from_secs(15);
/// Programs have 10 seconds to stop by default, but some are given minutes.
const CHANGE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// What a shell returns for a program that does not exist.
const NOT_FOUND: i32 = 127;
/// What `ssh` returns if it failed itself.
const SSH_FAILED: i32 = 255;
/// How many older lines of output are shown.
const LOG_LINES: u32 = 1000;

/// Folders that are often only searched after a full login.
const ADD_PATHS: &str = "PATH=$PATH:/usr/local/bin:/snap/bin";
/// Separated by tabs. The state has its own field only since Docker 20.10.
const LIST: &str =
    "docker ps -a --format '{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}'";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    /// Only letters and digits, so that it is safe in a command.
    id: String,
    pub name: String,
    pub image: String,
    pub state: ContainerState,
    /// In Docker's words, such as "Up 6 days (healthy)".
    pub status: String,
    /// In Docker's words, such as "0.0.0.0:80->80/tcp, 5432/tcp".
    pub ports: String,
}

impl Container {
    /// Stays the same for as long as the container exists.
    pub fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    /// Running, but its own check says that something is wrong.
    Unhealthy,
    Paused,
    /// It ended, and Docker starts it again and again.
    Restarting,
    Stopped,
}

impl ContainerState {
    fn from_status(status: &str) -> Self {
        if status.starts_with("Restarting") {
            Self::Restarting
        } else if !status.starts_with("Up") {
            Self::Stopped
        } else if status.ends_with("(Paused)") {
            Self::Paused
        } else if status.ends_with("(unhealthy)") {
            Self::Unhealthy
        } else {
            Self::Running
        }
    }

    /// Whether its programs are there and can be talked to.
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Unhealthy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    /// Continues one that is paused.
    Resume,
    Stop,
    Restart,
    /// Stops it first. Its image and volumes are kept.
    Delete,
}

pub(crate) async fn is_installed(host: &str, ssh: &[OsString]) -> bool {
    run(host, ssh, "command -v docker", TIMEOUT).await.is_ok()
}

pub(crate) async fn list(host: &str, ssh: &[OsString]) -> Result<Vec<Container>, Error> {
    let output = run(host, ssh, LIST, TIMEOUT).await?;
    Ok(output.lines().filter_map(read_container).collect())
}

pub(crate) async fn change(
    host: &str,
    ssh: &[OsString],
    container: &Container,
    action: ContainerAction,
) -> Result<(), Error> {
    let script = change_script(&container.id, action);
    run(host, ssh, &script, CHANGE_TIMEOUT).await.map(drop)
}

fn change_script(id: &str, action: ContainerAction) -> String {
    match action {
        ContainerAction::Start => format!("docker start {id}"),
        ContainerAction::Resume => format!("docker unpause {id}"),
        ContainerAction::Stop => format!("docker stop {id}"),
        ContainerAction::Restart => format!("docker restart {id}"),
        // `rm --force` would not let the programs end properly, which matters
        // for databases. Containers made with `--rm` delete themselves.
        ContainerAction::Delete => format!(
            "itself=$(docker inspect -f '{{{{.HostConfig.AutoRemove}}}}' {id}) || exit
docker stop {id} || exit
[ \"$itself\" = true ] || docker rm {id}"
        ),
    }
}

/// For the user's own shell on the server, which may not be `sh`. All of them
/// leave text in single quotes alone.
pub(crate) fn shell_command(container: &Container) -> String {
    let id = &container.id;
    let shell = "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi";
    format!("sh -c '{ADD_PATHS}; exec docker exec -it {id} sh -c \"{shell}\"'")
}

/// See [`shell_command`].
pub(crate) fn logs_command(container: &Container) -> String {
    let id = &container.id;
    format!("sh -c '{ADD_PATHS}; exec docker logs -f --tail {LOG_LINES} {id}'")
}

/// Runs a script that uses `docker`, and returns its output.
async fn run(
    host: &str,
    ssh: &[OsString],
    script: &str,
    timeout: Duration,
) -> Result<String, Error> {
    let not_run = |reason: &str| Error::DockerNotRun {
        host: host.to_owned(),
        reason: reason.to_owned(),
    };
    let marker = new_marker();
    // Startup files of the user's shell may print something first. The braces
    // make the shell read everything before `docker` could take it as input.
    let script = format!(
        "{{
export LC_ALL=C; {ADD_PATHS}
echo; echo {marker}; echo >&2; echo {marker} >&2
command -v docker >/dev/null 2>&1 || exit {NOT_FOUND}
{script}
exit
}} </dev/null
"
    );
    let mut child = Command::new("ssh")
        .args(ssh)
        // See `Shell` for why the script is sent as input.
        .arg("sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(Error::SshNotRunnable)?;
    let mut input = child.stdin.take().expect("stdin is piped");
    let work = async {
        // If this fails, the output says more about the reason.
        let _ = input.write_all(script.as_bytes()).await;
        drop(input);
        child.wait_with_output().await
    };
    let output = match tokio::time::timeout(timeout, work).await {
        Ok(output) => output.map_err(Error::SshNotRunnable)?,
        Err(_) => return Err(not_run("the server does not answer")),
    };
    let Some(answer) = after_marker(&output.stdout, &marker) else {
        return Err(not_run(match output.status.code() {
            Some(SSH_FAILED) | None => "the connection has ended",
            _ => "it may not allow commands",
        }));
    };
    match output.status.code() {
        Some(0) => Ok(answer),
        Some(NOT_FOUND) => Err(Error::NoDocker {
            host: host.to_owned(),
        }),
        Some(SSH_FAILED) | None => Err(not_run("the connection has ended")),
        Some(_) => {
            let problem = after_marker(&output.stderr, &marker).unwrap_or_default();
            Err(explain(host, problem.trim()))
        }
    }
}

fn explain(host: &str, problem: &str) -> Error {
    let host = host.to_owned();
    let lower = problem.to_lowercase();
    // Not just any missing permission: starting a container can fail with one.
    let is_denied = lower.contains("permission denied")
        && (lower.contains("docker daemon socket") || lower.contains("docker api"));
    if is_denied {
        return Error::DockerNotAllowed { host };
    }
    let reason = match problem {
        "" => "it gave no reason",
        problem => problem,
    };
    Error::Docker {
        host,
        reason: reason.to_owned(),
    }
}

/// What follows the line with the marker.
fn after_marker(output: &[u8], marker: &str) -> Option<String> {
    let output = String::from_utf8_lossy(output);
    let (_, answer) = output.split_once(&format!("\n{marker}\n"))?;
    Some(answer.to_owned())
}

fn read_container(line: &str) -> Option<Container> {
    let mut fields = line.split('\t');
    let mut next = || fields.next().map(ToOwned::to_owned);
    let (id, names, image, status, ports) = (next()?, next()?, next()?, next()?, next()?);
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    // Names with a slash are what other, linked containers call it.
    let name = names.split(',').find(|name| !name.contains('/'));
    Some(Container {
        name: name.unwrap_or(&names).to_owned(),
        id,
        image,
        state: ContainerState::from_status(&status),
        status,
        ports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_containers() {
        let line = "0a1b2c\tapi/db,shop-db\tpostgres:17\tUp 3 weeks (healthy)\t5432/tcp";
        let container = read_container(line).unwrap();
        assert_eq!(container.id(), "0a1b2c");
        assert_eq!(container.name, "shop-db");
        assert_eq!(container.image, "postgres:17");
        assert_eq!(container.state, ContainerState::Running);
        assert_eq!(container.ports, "5432/tcp");
        assert!(read_container("0a1b2c\tdb\tpostgres\tCreated\t").is_some());
        for line in ["", "a warning", "$(reboot)\ta\tb\tUp\t", "\ta\tb\tUp\t"] {
            assert_eq!(read_container(line), None, "{line}");
        }
    }

    #[test]
    fn finds_the_state() {
        use ContainerState::*;
        for (status, state) in [
            ("Up 6 days", Running),
            ("Up 2 seconds (health: starting)", Running),
            ("Up 6 days (unhealthy)", Unhealthy),
            ("Up 6 days (Paused)", Paused),
            ("Restarting (1) 8 seconds ago", Restarting),
            ("Exited (0) 6 days ago", Stopped),
            ("Created", Stopped),
            ("Dead", Stopped),
        ] {
            assert_eq!(ContainerState::from_status(status), state, "{status}");
        }
    }

    #[test]
    fn tells_a_missing_permission_from_other_problems() {
        for problem in [
            "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock",
            "Got permission denied while trying to connect to the Docker daemon socket",
            "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock",
        ] {
            let error = explain("web", problem);
            assert!(matches!(error, Error::DockerNotAllowed { .. }), "{error}");
        }
        let other = "Error response from daemon: exec: \"/run.sh\": permission denied";
        assert!(matches!(explain("web", other), Error::Docker { .. }));
    }
}
