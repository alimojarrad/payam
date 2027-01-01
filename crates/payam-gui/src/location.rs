//! Where a pane's files are: on this computer or on a server.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use gtk::prelude::*;
use payam_core::{
    ConnectOptions, Connection, Direction, Entry, Error, HostSettings, Password, PromptHandler,
    SftpSession, configured_hosts, local, read_host, remove_host, save_host,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::folders::Folders;
use crate::keyring;
use crate::prompts;
use crate::resources::Watch;
use crate::settings::Settings;

/// What all panes share.
pub struct Context {
    pub runtime: Handle,
    pub settings: Settings,
    pub folders: Folders,
    ssh_config: Option<PathBuf>,
    /// Open logins by host, so that a second pane need not log in again.
    logins: RefCell<HashMap<String, Weak<Login>>>,
    /// How busy each host is and was lately.
    watches: RefCell<HashMap<String, Rc<Watch>>>,
}

impl Context {
    pub fn new(runtime: Handle, ssh_config: Option<PathBuf>) -> Self {
        Self {
            runtime,
            settings: Settings::load(),
            folders: Folders::new(),
            ssh_config,
            logins: RefCell::default(),
            watches: RefCell::default(),
        }
    }

    /// The names of hosts in the SSH configuration.
    pub async fn hosts(&self) -> Vec<String> {
        self.in_background(configured_hosts(self.ssh_config.clone()))
            .await
    }

    /// The settings of a host, and the file they are in.
    pub async fn read_host(&self, name: String) -> Result<(HostSettings, PathBuf), Error> {
        self.in_background(read_host(self.ssh_config.clone(), name))
            .await
    }

    /// Changes the host called `old`, or adds one.
    pub async fn save_host(&self, old: Option<String>, new: HostSettings) -> Result<(), Error> {
        self.in_background(save_host(self.ssh_config.clone(), old, new))
            .await
    }

    pub async fn remove_host(&self, name: String) -> Result<(), Error> {
        self.in_background(remove_host(self.ssh_config.clone(), name))
            .await
    }

    /// The saved password of a host. Empty if there is none.
    pub async fn password(&self, host: String) -> oo7::Result<Password> {
        self.in_background(async move { Ok(keyring::load(&host).await?.unwrap_or_default()) })
            .await
    }

    /// Saves the password of a host, or removes it if it is empty.
    pub async fn save_password(&self, host: String, password: Password) -> oo7::Result<()> {
        self.in_background(async move { keyring::save(&host, &password).await })
            .await
    }

    /// Whether anything still uses a login to this host, as any user.
    pub fn is_in_use(&self, name: &str) -> bool {
        self.logins.borrow().iter().any(|(host, login)| {
            let host = host
                .rsplit_once('@')
                .map_or(host.as_str(), |(_, host)| host);
            host == name && login.strong_count() > 0
        })
    }

    /// Shared by all tabs for this host, also later ones.
    pub fn watch(&self, host: &str) -> Rc<Watch> {
        let mut watches = self.watches.borrow_mut();
        watches.entry(host.to_owned()).or_default().clone()
    }

    fn login(&self, host: &str) -> Option<Arc<Login>> {
        self.logins.borrow().get(host)?.upgrade()
    }

    fn remember(&self, login: &Arc<Login>) {
        let mut logins = self.logins.borrow_mut();
        logins.retain(|_, login| login.strong_count() > 0);
        logins.insert(login.host.clone(), Arc::downgrade(login));
    }

    /// Opens a session on `host` and finds the home folder. Uses an open login
    /// if there is one that works; otherwise asks for passwords over `parent`.
    pub async fn connect(
        &self,
        host: &str,
        parent: &impl IsA<gtk::Widget>,
    ) -> Result<(Arc<Remote>, PathBuf), Error> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut options = ConnectOptions {
            config_file: self.ssh_config.clone(),
            prompt_handler: Some(PromptHandler {
                helper: std::env::current_exe().map_err(Error::SshNotRunnable)?,
                prompts: sender,
            }),
            timeout: Some(self.settings.timeout()),
            password: None,
        };
        let prompts = prompts::show_all(parent.clone(), host.to_owned(), receiver);
        let shared = self.login(host);
        let host = host.to_owned();
        let login = self.in_background(async move {
            if let Some(login) = shared {
                // If that login no longer works, start a new one. Without the
                // check, ssh could log in again for each session.
                if login.connection.is_open().await {
                    if let Ok(opened) = Location::remote(login).await {
                        return Ok(opened);
                    }
                }
            }
            // Without a keyring, the question is asked as usual.
            options.password = keyring::load(&host).await.ok().flatten();
            Location::remote(Login::open(&host, options).await?).await
        });
        tokio::pin!(login);
        let (remote, home) = tokio::select! {
            result = &mut login => result,
            // The questions are over, but the login may not be.
            () = prompts => login.await,
        }?;
        self.remember(&remote.login);
        Ok((remote, home))
    }

    /// Runs `work` on the other threads. Dropping the result cancels it.
    pub fn in_background<T, F>(&self, work: F) -> impl Future<Output = T> + use<T, F>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        in_background(&self.runtime, work)
    }
}

/// See [`Context::in_background`].
pub fn in_background<T, F>(runtime: &Handle, work: F) -> impl Future<Output = T> + use<T, F>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    struct AbortOnDrop(tokio::task::AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    // Not started before it is awaited, which would escape the guard.
    let runtime = runtime.clone();
    async move {
        let task = runtime.spawn(work);
        let _guard = AbortOnDrop(task.abort_handle());
        task.await.expect("background work does not panic")
    }
}

/// Closing a login or session waits for ssh, so wherever this is dropped, the
/// value inside is dropped on a thread that may block.
struct ClosedElsewhere<T: Send + 'static> {
    value: Option<T>,
    runtime: Handle,
}

impl<T: Send + 'static> ClosedElsewhere<T> {
    /// Must be called on the runtime.
    fn new(value: T) -> Self {
        Self {
            value: Some(value),
            runtime: Handle::current(),
        }
    }
}

impl<T: Send + 'static> Deref for ClosedElsewhere<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect("only taken when dropped")
    }
}

impl<T: Send + 'static> Drop for ClosedElsewhere<T> {
    fn drop(&mut self) {
        let value = self.value.take();
        self.runtime.spawn_blocking(move || drop(value));
    }
}

/// Stays open for as long as a pane or a copy uses it.
pub struct Login {
    host: String,
    connection: ClosedElsewhere<Connection>,
}

impl AsRef<Connection> for Login {
    fn as_ref(&self) -> &Connection {
        &self.connection
    }
}

impl Login {
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Must be called on the runtime.
    pub async fn open(host: &str, options: ConnectOptions) -> Result<Arc<Self>, Error> {
        let connection = Connection::open(host, options).await?;
        Ok(Arc::new(Self {
            host: host.to_owned(),
            connection: ClosedElsewhere::new(connection),
        }))
    }
}

/// One pane's session on a server.
pub struct Remote {
    sftp: ClosedElsewhere<SftpSession>,
    pub login: Arc<Login>,
}

#[derive(Clone)]
pub enum Location {
    Local,
    Remote(Arc<Remote>),
}

impl Location {
    /// Opens a session and finds the home folder. Must be called on the
    /// runtime.
    pub async fn remote(login: Arc<Login>) -> Result<(Arc<Remote>, PathBuf), Error> {
        let sftp = ClosedElsewhere::new(login.connection.sftp().await?);
        let home = sftp.full_path(Path::new(".")).await?;
        Ok((Arc::new(Remote { sftp, login }), home))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Local => "This Computer",
            Self::Remote(remote) => &remote.login.host,
        }
    }

    /// Whether both show the same files.
    pub fn is_same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local, Self::Local) => true,
            // Also after logging in again.
            (Self::Remote(a), Self::Remote(b)) => a.login.host == b.login.host,
            _ => false,
        }
    }

    pub fn direction_to(&self, other: &Self) -> Direction {
        match (self, other) {
            (Self::Local, Self::Local) => Direction::Local,
            (Self::Remote(from), Self::Local) => Direction::Download(from.login.clone()),
            (Self::Local, Self::Remote(to)) => Direction::Upload(to.login.clone()),
            (Self::Remote(from), Self::Remote(to)) => Direction::Between {
                from: from.login.clone(),
                to: to.login.clone(),
            },
        }
    }

    pub async fn full_path(&self, path: &Path) -> Result<PathBuf, Error> {
        match self {
            Self::Local => local::full_path(path).await,
            Self::Remote(remote) => remote.sftp.full_path(path).await,
        }
    }

    pub async fn list(&self, path: &Path) -> Result<Vec<Entry>, Error> {
        match self {
            Self::Local => local::list(path).await,
            Self::Remote(remote) => remote.sftp.list(path).await,
        }
    }

    pub async fn is_folder(&self, path: &Path) -> Result<bool, Error> {
        match self {
            Self::Local => local::is_folder(path).await,
            Self::Remote(remote) => remote.sftp.is_folder(path).await,
        }
    }

    pub async fn rename(&self, from: &Path, to: &Path) -> Result<(), Error> {
        match self {
            Self::Local => local::rename(from, to).await,
            Self::Remote(remote) => remote.sftp.rename(from, to).await,
        }
    }

    pub async fn create_folder(&self, path: &Path) -> Result<(), Error> {
        match self {
            Self::Local => local::create_folder(path).await,
            Self::Remote(remote) => remote.sftp.create_folder(path).await,
        }
    }

    pub async fn set_mode(&self, path: &Path, mode: u32) -> Result<(), Error> {
        match self {
            Self::Local => local::set_mode(path, mode).await,
            Self::Remote(remote) => remote.sftp.set_mode(path, mode).await,
        }
    }

    pub async fn delete(&self, path: &Path) -> Result<(), Error> {
        match self {
            Self::Local => local::delete(path).await,
            Self::Remote(remote) => remote.sftp.delete(path).await,
        }
    }
}
