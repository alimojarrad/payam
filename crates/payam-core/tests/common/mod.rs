//! A private OpenSSH server for tests. It listens on this machine only, uses
//! its own keys, and never reads or changes the user's SSH files.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use payam_core::{ConnectOptions, Connection, SftpSession};
use tempfile::TempDir;

/// Protects the key of the host `asks-everything`.
pub const PASSPHRASE: &str = "open sesame";

pub struct TestServer {
    dir: TempDir,
    process: Child,
}

impl TestServer {
    #[allow(dead_code)]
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
        for (key, passphrase) in [
            ("host_key", ""),
            ("user_key", ""),
            ("wrong_key", ""),
            ("locked_key", PASSPHRASE),
        ] {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", passphrase, "-f"])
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

        let public = |key: &str| fs::read_to_string(dir.path().join(key)).unwrap();
        let allowed = public("user_key.pub") + &public("locked_key.pub");
        fs::write(dir.path().join("allowed"), allowed).unwrap();
        let host_key = fs::read_to_string(dir.path().join("host_key.pub")).unwrap();
        fs::write(
            dir.path().join("known_hosts"),
            format!("[127.0.0.1]:{port} {host_key}"),
        )
        .unwrap();
        fs::write(
            dir.path().join("sshd_config"),
            format!(
                "{extra}\n\
                 ListenAddress 127.0.0.1:{port}\n\
                 HostKey {root}/host_key\n\
                 AuthorizedKeysFile {root}/allowed\n\
                 PidFile none\n\
                 StrictModes no\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 LogLevel VERBOSE\n\
"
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
                 Host asks-everything\n\
                 IdentityFile {root}/locked_key\n\
                 UserKnownHostsFile {root}/new_hosts\n\
                 StrictHostKeyChecking ask\n\
                 BatchMode no\n\
                 Host wants-password\n\
                 User somebody\n\
                 PubkeyAuthentication no\n\
                 UserKnownHostsFile {root}/known_hosts\n\
                 BatchMode no\n\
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
            prompt_handler: None,
            timeout: None,
            password: None,
        }
    }

    /// An empty folder that the server can read.
    #[allow(dead_code)]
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

    #[allow(dead_code)]
    pub async fn session(&self) -> (Connection, SftpSession) {
        let connection = Connection::open("good", self.options()).await.unwrap();
        let sftp = connection.sftp().await.unwrap();
        (connection, sftp)
    }

    /// Breaks every connection, as a network failure would. The server keeps
    /// accepting new ones.
    #[allow(dead_code)]
    pub fn cut_connections(&self) {
        self.signal_connections("-KILL");
    }

    /// Sends a signal to the processes that serve the open connections.
    #[allow(dead_code)]
    pub fn signal_connections(&self, signal: &str) {
        let parents: Vec<(u32, u32)> = fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let id = entry.file_name().to_str()?.parse().ok()?;
                let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
                // The program name, in brackets, may itself contain spaces.
                let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?;
                Some((id, parent.parse().ok()?))
            })
            .collect();
        let mut family = vec![self.process.id()];
        let mut next = 0;
        while next < family.len() {
            let parent = family[next];
            family.extend(parents.iter().filter(|p| p.1 == parent).map(|p| p.0));
            next += 1;
        }
        assert!(family.len() > 1, "there is no connection to cut");
        let ids = family[1..].iter().map(u32::to_string);
        Command::new("kill").arg(signal).args(ids).status().unwrap();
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
