//! Kills the program during a transfer, which no cleanup code can survive.

#[path = "../../payam-core/tests/common/mod.rs"]
mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use common::TestServer;

/// Large enough that the program is still busy when it is killed.
const SIZE: usize = 200_000_000;
const KILL_AT: u64 = 40_000_000;

fn partial_size(folder: &Path) -> u64 {
    fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name().to_str().unwrap().ends_with(".part"))
        .filter_map(|entry| Some(entry.metadata().ok()?.len()))
        .sum()
}

fn kill_and_resume(upload: bool) {
    let server = TestServer::start();
    let local = tempfile::tempdir().unwrap();
    let (from, to) = match upload {
        true => (local.path().to_owned(), server.folder()),
        false => (server.folder(), local.path().to_owned()),
    };
    let (source, target) = (from.join("source.bin"), to.join("target.bin"));
    let data: Vec<u8> = (0..SIZE / 4)
        .flat_map(|n| (n as u32).to_le_bytes())
        .collect();
    fs::write(&source, &data).unwrap();
    // A partial file as new as its source would count as already complete.
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(&source).unwrap();
    file.set_modified(hour_ago).unwrap();
    fs::write(&target, "old").unwrap();

    // A killed program cannot remove its login folder, so keep it out of the
    // user's own.
    let runtime = tempfile::tempdir().unwrap();
    let command = || {
        let (source, target) = (source.to_str().unwrap(), target.to_str().unwrap());
        let mut command = Command::new(env!("CARGO_BIN_EXE_payam-cli"));
        command.env("XDG_RUNTIME_DIR", runtime.path());
        command.arg("-F").arg(server.options().config_file.unwrap());
        match upload {
            true => command.args(["put", source, &format!("good:{target}")]),
            false => command.args(["get", &format!("good:{source}"), target]),
        };
        command.args(["--if-exists", "overwrite"]);
        command
    };

    let mut child = command().stderr(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while partial_size(&to) < KILL_AT {
        assert!(child.try_wait().unwrap().is_none(), "finished too early");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"old");

    let output = command().output().unwrap();
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{message}");
    assert!(message.contains("resumed from"), "{message}");
    assert!(fs::read(&target).unwrap() == data, "the file is damaged");
    assert_eq!(partial_size(&to), 0);
}

#[test]
fn killed_upload_keeps_the_old_file_and_resumes() {
    kill_and_resume(true);
}

#[test]
fn killed_download_keeps_the_old_file_and_resumes() {
    kill_and_resume(false);
}
