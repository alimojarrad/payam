mod common;

use common::TestServer;
use payam_core::{Connection, Error};

#[tokio::test]
async fn shows_how_busy_a_server_is() {
    let server = TestServer::start();
    let connection = Connection::open("good", server.options()).await.unwrap();
    // Something to find.
    let mut busy = std::process::Command::new("sh")
        .args(["-c", "while :; do :; done"])
        .spawn()
        .unwrap();
    let mut monitor = connection.resources().await.unwrap();
    let first = monitor.sample().await;
    let second = monitor.sample().await;
    let third = monitor.sample().await;
    busy.kill().unwrap();
    busy.wait().unwrap();

    let resources = first.unwrap();
    assert!(resources.cpu > 0.0 && resources.cpu <= 1.0, "{resources:?}");
    assert!(resources.cores > 0);
    assert!(resources.memory.used > 0 && resources.memory.used < resources.memory.total);
    assert_eq!(resources.processes.len(), 5, "{resources:?}");
    assert!(resources.processes[0].cpu > 0.0, "{resources:?}");
    assert!(resources.processes.is_sorted_by(|a, b| a.cpu >= b.cpu));
    // The second one is quicker, but still has everything.
    assert_eq!(second.unwrap().disks, resources.disks);
    assert_eq!(third.unwrap().processes.len(), 5);
    assert_eq!(server.logins(), 1);
}

#[tokio::test]
async fn a_lost_connection_ends_the_monitor() {
    let server = TestServer::start();
    let connection = Connection::open("good", server.options()).await.unwrap();
    let mut monitor = connection.resources().await.unwrap();
    server.cut_connections();
    match monitor.sample().await {
        Err(Error::Resources { reason, .. }) => assert!(reason.contains("ended"), "{reason}"),
        other => panic!("unexpected result: {other:?}"),
    }
}
