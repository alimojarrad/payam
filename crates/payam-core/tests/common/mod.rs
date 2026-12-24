//! A private OpenSSH server for tests. It listens on this machine only, uses
//! its own keys, and never reads or changes the user's SSH files.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use payam_core::ConnectOptions;
use tempfile::TempDir;

pub struct TestServer {
    dir: TempDir,
    process: Child,
}

impl TestServer {
    pub fn start() -> Self {
        Self::start_with("Subsystem sftp internal-sftp")
    }

    /// Starts a server with an extra line in its configuration.
    pub fn start_with(extra: &str) -> Self {
        // Another process can take the free port before sshd does, so retry.
        for _ in 0..5 {
            if let Some(server) = Self::try_start(extra) {
                return server;
            }
        }
        panic!("the test SSH server did not start");
    }

    fn try_start(extra: &str) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        for key in ["host_key", "user_key", "wrong_key"] {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.path().join(key))
                .status()
                .expect("ssh-keygen is needed to run the tests");
            assert!(status.success());
        }
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        fs::copy(dir.path().join("user_key.pub"), dir.path().join("allowed")).unwrap();
        let host_key = fs::read_to_string(dir.path().join("host_key.pub")).unwrap();
        fs::write(
            dir.path().join("known_hosts"),
            format!("[127.0.0.1]:{port} {host_key}"),
        )
        .unwrap();
        fs::write(
            dir.path().join("sshd_config"),
            format!(
                "ListenAddress 127.0.0.1:{port}\n\
                 HostKey {root}/host_key\n\
                 AuthorizedKeysFile {root}/allowed\n\
                 PidFile none\n\
                 StrictModes no\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 LogLevel VERBOSE\n\
                 {extra}\n"
            ),
        )
        .unwrap();
        let common = format!(
            "HostName 127.0.0.1\n\
             Port {port}\n\
             IdentitiesOnly yes\n\
             IdentityAgent none\n\
             BatchMode yes\n"
        );
        fs::write(
            dir.path().join("ssh_config"),
            format!(
                "Host good\n\
                 IdentityFile {root}/user_key\n\
                 UserKnownHostsFile {root}/known_hosts\n\
                 Host wrong-key\n\
                 IdentityFile {root}/wrong_key\n\
                 UserKnownHostsFile {root}/known_hosts\n\
                 Host unknown-host\n\
                 IdentityFile {root}/user_key\n\
                 UserKnownHostsFile {root}/empty\n\
                 Host *\n\
                 GlobalKnownHostsFile /dev/null\n\
                 {common}"
            ),
        )
        .unwrap();

        let sshd = ["/usr/sbin/sshd", "/usr/bin/sshd"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("sshd is needed to run the tests");
        let process = Command::new(sshd)
            .args(["-D", "-f"])
            .arg(dir.path().join("sshd_config"))
            .arg("-E")
            .arg(dir.path().join("sshd.log"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self { dir, process };

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if server.process.try_wait().unwrap().is_some() {
                eprintln!("sshd stopped: {}", server.log());
                return None;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(server);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn options(&self) -> ConnectOptions {
        ConnectOptions {
            config_file: Some(self.dir.path().join("ssh_config")),
        }
    }

    /// An empty folder that the server can read.
    pub fn folder(&self) -> PathBuf {
        let path = self.dir.path().join("files");
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// How many times someone has logged in.
    #[allow(dead_code)] // Not every test file uses it.
    pub fn logins(&self) -> usize {
        self.log().matches("Accepted publickey").count()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("sshd.log")).unwrap_or_default()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
