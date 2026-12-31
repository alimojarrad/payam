//! With a stand-in for `docker`, which keeps a list of containers in a file.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::TestServer;
use payam_core::{Connection, ContainerAction, ContainerState, Error};
use tempfile::TempDir;

const DOCKER: &str = r#"#!/bin/sh
cd "${0%/*}" || exit
echo "$*" >>calls
echo "WARNING: something harmless" >&2
[ -e problem ] && { cat problem >&2; exit 1; }
case $1 in
ps) cat containers ;;
inspect) cat removes-itself ;;
# Takes its input, as some commands of the real one do.
*) cat; echo "$2" ;;
esac
"#;

struct FakeDocker(TempDir);

impl FakeDocker {
    fn new() -> Self {
        let this = Self(tempfile::tempdir().unwrap());
        let program = this.path("docker");
        fs::write(&program, DOCKER).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        this.write(
            "containers",
            "0a1b\tshop-web\tnginx:1.27\tUp 6 days\t0.0.0.0:80->80/tcp\n\
             2c3d\told-api\tshop/api:2.3.0\tExited (0) 6 days ago\t\n",
        );
        this.write("removes-itself", "false\n");
        this
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    /// What it was asked to do since the last call.
    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("calls")).unwrap_or_default();
        let _ = fs::remove_file(self.path("calls"));
        calls.lines().map(ToOwned::to_owned).collect()
    }

    fn server(&self) -> TestServer {
        server_with_path(self.0.path())
    }
}

fn server_with_path(first: &Path) -> TestServer {
    TestServer::start_with(&format!(
        "Subsystem sftp internal-sftp\nSetEnv PATH={}:/usr/bin:/bin",
        first.display()
    ))
}

#[tokio::test]
async fn lists_and_changes_containers() {
    let docker = FakeDocker::new();
    let server = docker.server();
    let connection = Connection::open("good", server.options()).await.unwrap();
    assert!(connection.has_docker().await);

    let containers = connection.containers().await.unwrap();
    let names: Vec<_> = containers.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["shop-web", "old-api"]);
    assert_eq!(containers[0].state, ContainerState::Running);
    assert_eq!(containers[1].state, ContainerState::Stopped);

    docker.calls();
    for (action, expected) in [
        (ContainerAction::Start, "start 0a1b"),
        (ContainerAction::Resume, "unpause 0a1b"),
        (ContainerAction::Stop, "stop 0a1b"),
        (ContainerAction::Restart, "restart 0a1b"),
    ] {
        let changed = connection.change_container(&containers[0], action).await;
        changed.unwrap();
        assert_eq!(docker.calls(), [expected]);
    }
    assert_eq!(server.logins(), 1);
}

#[tokio::test]
async fn deletes_after_stopping() {
    let docker = FakeDocker::new();
    let server = docker.server();
    let connection = Connection::open("good", server.options()).await.unwrap();
    let container = connection.containers().await.unwrap().remove(0);

    docker.calls();
    let delete = || connection.change_container(&container, ContainerAction::Delete);
    delete().await.unwrap();
    assert_eq!(docker.calls()[1..], ["stop 0a1b", "rm 0a1b"]);
    // Deleting it twice would fail.
    docker.write("removes-itself", "true\n");
    delete().await.unwrap();
    assert_eq!(docker.calls()[1..], ["stop 0a1b"]);
    // Nothing is deleted if something goes wrong.
    docker.write("problem", "no such container\n");
    delete().await.unwrap_err();
    assert_eq!(docker.calls().len(), 1);
}

#[tokio::test]
async fn explains_what_went_wrong() {
    let docker = FakeDocker::new();
    let server = docker.server();
    let connection = Connection::open("good", server.options()).await.unwrap();

    docker.write("problem", "port is already allocated\n");
    match connection.containers().await {
        Err(Error::Docker { reason, .. }) => {
            assert!(reason.contains("already allocated"), "{reason}")
        }
        other => panic!("unexpected result: {other:?}"),
    }
    // Without a server, because ssh could log in again with a key.
    server.cut_connections();
    drop(server);
    match connection.containers().await {
        Err(Error::DockerNotRun { reason, .. }) => assert!(reason.contains("ended"), "{reason}"),
        other => panic!("unexpected result: {other:?}"),
    }
    assert!(!connection.has_docker().await);
}
