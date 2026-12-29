mod common;

use std::net::TcpListener;
use std::time::{Duration, Instant};

use common::TestServer;
use payam_core::{ConnectOptions, Connection, Error};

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
async fn a_lost_connection_is_noticed() {
    let server = TestServer::start();
    let folder = server.folder();
    let (connection, sftp) = server.session().await;
    assert!(connection.is_open().await);

    server.cut_connections();
    let error = sftp.list(&folder).await.unwrap_err();
    assert!(error.is_connection_lost(), "{error:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while connection.is_open().await {
        assert!(Instant::now() < deadline, "the login still looks open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (_connection, sftp) = server.session().await;
    let error = sftp.list(&folder.join("missing")).await.unwrap_err();
    assert!(!error.is_connection_lost(), "{error:?}");
}

/// As when the network is gone: nothing is closed, but nothing answers.
#[tokio::test]
#[ignore = "takes about a minute"]
async fn a_server_that_falls_silent_is_noticed() {
    let server = TestServer::start();
    let folder = server.folder();
    let (_connection, sftp) = server.session().await;
    server.signal_connections("-STOP");
    let listing = tokio::time::timeout(Duration::from_secs(75), sftp.list(&folder)).await;
    server.signal_connections("-KILL");
    let error = listing.expect("ssh gives up").unwrap_err();
    assert!(error.is_connection_lost(), "{error:?}");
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

/// How long it takes to give up on a server that never says anything.
async fn time_to_give_up(extra: &str, timeout: Option<Duration>) -> Duration {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("ssh_config");
    let text = format!("Host silent\nHostName 127.0.0.1\nPort {port}\nBatchMode yes\n{extra}\n");
    std::fs::write(&config, text).unwrap();
    let options = ConnectOptions {
        config_file: Some(config),
        prompt_handler: None,
        timeout,
        password: None,
    };

    let start = Instant::now();
    let login = Connection::open("silent", options);
    match tokio::time::timeout(Duration::from_secs(30), login).await {
        Ok(Err(Error::Connect { reason, .. })) => {
            assert!(reason.contains("timed out"), "{reason}");
        }
        other => panic!("unexpected result: {other:?}"),
    }
    start.elapsed()
}

#[tokio::test]
async fn silent_server_times_out() {
    let time = time_to_give_up("", None).await;
    assert!(time >= Duration::from_secs(9), "{time:?}");
}

#[tokio::test]
async fn chosen_timeout_is_used() {
    let time = time_to_give_up("", Some(Duration::from_secs(1))).await;
    assert!(time < Duration::from_secs(8), "{time:?}");
}

#[tokio::test]
async fn configured_timeout_is_kept() {
    let time = time_to_give_up("ConnectTimeout 1", Some(Duration::from_secs(20))).await;
    assert!(time < Duration::from_secs(8), "{time:?}");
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
