//! Compares Payam with `sftp` and `rsync`, using a private server on this
//! computer. Latency is added by a small proxy, so no special rights are needed.
//!
//! Every time includes logging in. The tools run one after another, and the
//! copies are compared with the original.

#[path = "../tests/common/mod.rs"]
mod common;

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::TestServer;
use payam_core::{ConnectOptions, Connection, Direction, JobState, Queue, TransferOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const HELP: &str = "\
Options:
  --latency MS   added to every round trip (default 0)
  --big MIB      size of the single file, 0 to leave it out (default 1024)
  --files N      number of 4 KiB files, 0 to leave them out (default 10000)
  --runs N       repetitions, of which the median is shown (default 3)
  --tools LIST   default payam,sftp,rsync
  --dir FOLDER   where to put the data (default: the temporary folder)";

struct Settings {
    latency: u64,
    big: usize,
    files: usize,
    runs: usize,
    tools: Vec<String>,
    dir: PathBuf,
}

fn settings() -> Settings {
    let mut settings = Settings {
        latency: 0,
        big: 1024,
        files: 10_000,
        runs: 3,
        tools: ["payam", "sftp", "rsync"].map(String::from).to_vec(),
        dir: std::env::temp_dir(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--bench" {
            continue; // Added by cargo.
        }
        let value = args.next().unwrap_or_default();
        let number = || value.parse().unwrap_or_else(|_| usage());
        match arg.as_str() {
            "--latency" => settings.latency = number() as u64,
            "--big" => settings.big = number(),
            "--files" => settings.files = number(),
            "--runs" => settings.runs = number().max(1),
            "--tools" => settings.tools = value.split(',').map(String::from).collect(),
            "--dir" => settings.dir = value.into(),
            _ => usage(),
        }
    }
    settings
}

fn usage() -> ! {
    println!("{HELP}");
    std::process::exit(2)
}

fn main() {
    let settings = settings();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = TestServer::start();
    let data = tempfile::tempdir_in(&settings.dir).unwrap();
    let config = runtime.block_on(slow_config(&server, data.path(), settings.latency));

    println!(
        "{} ms latency, median of {}",
        settings.latency, settings.runs
    );
    if settings.big > 0 {
        let source = data.path().join("big");
        write_noise(&source, settings.big);
        let label = format!("one file of {} MiB", settings.big);
        let speed = |seconds: f64| format!("{:7.0} MiB/s", settings.big as f64 / seconds);
        compare(&settings, &runtime, &config, &source, &label, speed);
        fs::remove_file(source).unwrap();
    }
    if settings.files > 0 {
        let source = data.path().join("many");
        for number in 0..settings.files {
            let folder = source.join(format!("{:03}", number / 100));
            if number % 100 == 0 {
                fs::create_dir_all(&folder).unwrap();
            }
            let text = format!("{number:08}").repeat(512);
            fs::write(folder.join(format!("{number}.txt")), text).unwrap();
        }
        let label = format!("{} files of 4 KiB", settings.files);
        let speed = |seconds: f64| format!("{:7.0} files/s", settings.files as f64 / seconds);
        compare(&settings, &runtime, &config, &source, &label, speed);
    }
}

fn compare(
    settings: &Settings,
    runtime: &tokio::runtime::Runtime,
    config: &Path,
    source: &Path,
    label: &str,
    speed: impl Fn(f64) -> String,
) {
    for upload in [true, false] {
        let direction = if upload { "upload" } else { "download" };
        println!("\n{direction}, {label}");
        for tool in &settings.tools {
            let mut times: Vec<f64> = (0..settings.runs)
                .map(|_| {
                    let target = source.with_file_name("copy");
                    let start = Instant::now();
                    match tool.as_str() {
                        "payam" => runtime.block_on(payam(config, source, &target, upload)),
                        "sftp" => sftp(config, source, &target, upload),
                        "rsync" => rsync(config, source, &target, upload),
                        _ => usage(),
                    }
                    let time = start.elapsed().as_secs_f64();
                    let same = Command::new("diff")
                        .arg("-rq")
                        .args([source, &target])
                        .status()
                        .unwrap();
                    assert!(same.success(), "{tool} made a wrong copy");
                    match target.is_dir() {
                        true => fs::remove_dir_all(target).unwrap(),
                        false => fs::remove_file(target).unwrap(),
                    }
                    time
                })
                .collect();
            times.sort_by(f64::total_cmp);
            let time = times[times.len() / 2];
            println!("  {tool:6} {time:7.2} s  {}", speed(time));
        }
    }
}

async fn payam(config: &Path, source: &Path, target: &Path, upload: bool) {
    let options = ConnectOptions {
        config_file: Some(config.to_owned()),
        prompt_handler: None,
        timeout: None,
        password: None,
    };
    let connection = Arc::new(Connection::open("good", options).await.unwrap());
    let direction = match upload {
        true => Direction::Upload(connection),
        false => Direction::Download(connection),
    };
    let queue = Queue::new(&tokio::runtime::Handle::current());
    let options = TransferOptions::default();
    let id = queue.add(direction, source.to_owned(), target.to_owned(), options);
    let status = queue.wait(id).await.unwrap();
    assert!(
        matches!(status.state, JobState::Finished) && status.failures == 0,
        "{status:?} {:?}",
        queue.failures(id).first()
    );
}

fn sftp(config: &Path, source: &Path, target: &Path, upload: bool) {
    let mut sftp = Command::new("sftp")
        .arg("-qF")
        .arg(config)
        .args(["-b", "-", "good"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let (command, recursive) = (
        if upload { "put" } else { "get" },
        if source.is_dir() { "-r" } else { "" },
    );
    let line = format!(
        "{command} {recursive} {} {}\n",
        source.display(),
        target.display()
    );
    sftp.stdin
        .take()
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
    assert!(sftp.wait().unwrap().success());
}

fn rsync(config: &Path, source: &Path, target: &Path, upload: bool) {
    // With the slash, rsync copies the content into the new folder.
    let slash = if source.is_dir() { "/" } else { "" };
    let (from, to) = match upload {
        true => (
            format!("{}{slash}", source.display()),
            format!("good:{}", target.display()),
        ),
        false => (
            format!("good:{}{slash}", source.display()),
            target.display().to_string(),
        ),
    };
    let status = Command::new("rsync")
        .args(["-a", "-e", &format!("ssh -F {}", config.display())])
        .args([from, to])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Data that cannot be compressed or stored as a hole.
fn write_noise(path: &Path, mebibytes: usize) {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut file = File::create(path).unwrap();
    for _ in 0..mebibytes {
        let block: Vec<u8> = (0..(1 << 20) / 8)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .collect();
        file.write_all(&block).unwrap();
    }
}

/// A copy of the server's SSH configuration that goes through a slow proxy.
async fn slow_config(server: &TestServer, dir: &Path, latency: u64) -> PathBuf {
    let config = fs::read_to_string(server.options().config_file.unwrap()).unwrap();
    let port = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("Port "))
        .unwrap()
        .to_owned();
    let path = dir.join("ssh_config");
    if latency == 0 {
        fs::write(&path, config).unwrap();
        return path;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap().port();
    let config = config.replace(
        &format!("Port {port}"),
        &format!("Port {proxy}\nHostKeyAlias [127.0.0.1]:{port}"),
    );
    fs::write(&path, config).unwrap();
    let one_way = Duration::from_micros(latency * 500);
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(format!("127.0.0.1:{port}")).await;
            let server = server.unwrap();
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            let (client_in, client_out) = client.into_split();
            let (server_in, server_out) = server.into_split();
            tokio::spawn(delay(client_in, server_out, one_way));
            tokio::spawn(delay(server_in, client_out, one_way));
        }
    });
    path
}

/// Passes on data after a while, without limiting how much is on its way.
async fn delay(
    mut from: impl AsyncReadExt + Unpin + Send + 'static,
    mut to: impl AsyncWriteExt + Unpin,
    time: Duration,
) {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut buffer = vec![0; 256 * 1024];
        while let Ok(len @ 1..) = from.read(&mut buffer).await {
            let data = (Instant::now() + time, buffer[..len].to_vec());
            if sender.send(data).is_err() {
                break;
            }
        }
    });
    while let Some((due, data)) = receiver.recv().await {
        tokio::time::sleep_until(due.into()).await;
        if to.write_all(&data).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}
