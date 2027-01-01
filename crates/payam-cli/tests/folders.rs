//! Copies folders with the program itself.

#[path = "../../payam-core/tests/common/mod.rs"]
mod common;

use std::fs;
use std::process::{Command, Output};

use common::TestServer;

fn payam(server: &TestServer, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_payam-cli"))
        .arg("-F")
        .arg(server.options().config_file.unwrap())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn uploads_and_downloads_folders() {
    let server = TestServer::start();
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("photos");
    fs::create_dir_all(source.join("2026/may")).unwrap();
    for number in 0..30 {
        fs::write(source.join(format!("2026/may/{number}")), "photo").unwrap();
    }
    let source = source.to_str().unwrap();
    let remote = server.folder();
    let into = format!("good:{}", remote.display());

    let output = payam(&server, &["put", source, &into]);
    assert!(output.status.success(), "{output:?}");
    assert!(remote.join("photos/2026/may/29").is_file());

    // Again: nothing is replaced without being asked.
    fs::write(remote.join("photos/2026/may/7"), "changed").unwrap();
    let output = payam(&server, &["put", source, &into]);
    assert!(!output.status.success());
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(errors.contains("--if-exists"), "{errors}");
    assert!(errors.contains("failed 30"), "{errors}");
    let output = payam(&server, &["put", "--if-exists", "skip", source, &into]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read(remote.join("photos/2026/may/7")).unwrap(),
        b"changed"
    );

    let back = local.path().join("back");
    fs::create_dir(&back).unwrap();
    let from = format!("good:{}/photos", remote.display());
    let output = payam(&server, &["get", &from, back.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read(back.join("photos/2026/may/7")).unwrap(),
        b"changed"
    );
}

#[test]
fn copies_from_one_server_to_another() {
    let (first, second) = (TestServer::start(), TestServer::start());
    let local = tempfile::tempdir().unwrap();
    // Both call themselves the same, so give them names of their own.
    let mut config = String::new();
    for (server, name) in [(&first, "first"), (&second, "second")] {
        let text = fs::read_to_string(server.options().config_file.unwrap()).unwrap();
        for old in ["Host good\n", "Host *\n"] {
            assert!(text.contains(old));
        }
        config += &text
            .replace("Host good\n", &format!("Host {name}\n"))
            .replace("Host *\n", &format!("Host {name}\n"));
    }
    let config_file = local.path().join("ssh_config");
    fs::write(&config_file, config).unwrap();
    let copy = |source: &str, options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_payam-cli"))
            .arg("-F")
            .arg(&config_file)
            .args([
                "copy",
                &format!("first:{}/{source}", first.folder().display()),
            ])
            .arg(format!("second:{}", second.folder().display()))
            .args(options)
            .output()
            .unwrap()
    };

    fs::create_dir_all(first.folder().join("photos/may")).unwrap();
    fs::write(first.folder().join("photos/may/1"), "photo").unwrap();
    fs::write(first.folder().join("notes"), "new").unwrap();
    fs::write(second.folder().join("notes"), "old").unwrap();

    let output = copy("photos", &[]);
    assert!(output.status.success(), "{output:?}");
    let copied = fs::read(second.folder().join("photos/may/1")).unwrap();
    assert_eq!(copied, b"photo");

    let notes = || fs::read(second.folder().join("notes")).unwrap();
    assert!(!copy("notes", &[]).status.success());
    assert_eq!(notes(), b"old");
    let output = copy("notes", &["--if-exists", "overwrite"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(notes(), b"new");
}
