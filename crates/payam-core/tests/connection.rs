mod common;

use common::TestServer;
use payam_core::{Connection, Error};

async fn connect_error(server: &TestServer, host: &str) -> String {
    match Connection::open(host, server.options()).await {
        Err(Error::Connect { reason, .. }) => reason,
        other => panic!("unexpected result: {other:?}"),
    }
}

#[tokio::test]
async fn sessions_share_one_login() {
    let server = TestServer::start();
    let folder = server.folder();
    let connection = Connection::open("good", server.options()).await.unwrap();
    let first = connection.sftp().await.unwrap();
    let second = connection.sftp().await.unwrap();

    let (a, b) = tokio::join!(first.list(&folder), second.list(&folder));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(server.logins(), 1);

    // Closing one session must not end the login for the others.
    drop(first);
    assert!(second.list(&folder).await.is_ok());
}

#[tokio::test]
async fn dropping_the_connection_ends_the_login() {
    let server = TestServer::start();
    let folder = server.folder();
    let connection = Connection::open("good", server.options()).await.unwrap();
    let sftp = connection.sftp().await.unwrap();

    drop(connection);
    assert!(sftp.list(&folder).await.is_err());
}

#[tokio::test]
async fn rejected_key_is_explained() {
    let server = TestServer::start();
    let reason = connect_error(&server, "wrong-key").await;
    assert!(reason.contains("Permission denied"), "{reason}");
}

#[tokio::test]
async fn unknown_host_key_is_refused() {
    let server = TestServer::start();
    let reason = connect_error(&server, "unknown-host").await;
    assert!(reason.contains("Host key verification failed"), "{reason}");
    assert_eq!(server.logins(), 0);
}

#[tokio::test]
async fn host_cannot_be_used_to_pass_options() {
    let server = TestServer::start();
    let marker = server.folder().join("marker");
    let host = format!("-oProxyCommand=touch {}", marker.display());
    connect_error(&server, &host).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn server_without_sftp_is_explained() {
    let server = TestServer::start_with("");
    let connection = Connection::open("good", server.options()).await.unwrap();
    match connection.sftp().await {
        Err(Error::SftpStart { reason, .. }) => {
            assert!(reason.contains("may not support SFTP"), "{reason}");
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[tokio::test]
async fn a_terminal_uses_the_open_login() {
    let server = TestServer::start();
    let connection = Connection::open("good", server.options()).await.unwrap();
    let command = connection.terminal_command();
    let mut shell = std::process::Command::new(&command[0])
        .args(&command[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let input = b"test -t 0 && echo answer $((6 * 7))\nexit 3\n";
    std::io::Write::write_all(shell.stdin.as_mut().unwrap(), input).unwrap();
    let output = shell.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("answer 42"), "{text}");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(server.logins(), 1);
}
