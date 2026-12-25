//! One large file over several sessions.
//!
//! `ssh` lets only about 2 MiB per session be on its way, which on a slow
//! network limits the speed more than the network does. Spreading the chunks
//! over several sessions of the same login raises that limit.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bytes::BytesMut;
use futures_util::future::join_all;
use openssh_sftp_client::Sftp;
use openssh_sftp_client::file::File;

use crate::place::{Info, Place};
use crate::{Entry, SftpSession};

/// A server reached through at least one session. Only data is spread; the
/// first session does everything else.
pub(crate) struct Striped {
    sessions: Vec<Arc<SftpSession>>,
    /// The size of the parts that are spread.
    part: u64,
}

impl Striped {
    pub fn new(sessions: Vec<Arc<SftpSession>>, part: u64) -> Self {
        assert!(!sessions.is_empty());
        Self { sessions, part }
    }

    fn first(&self) -> &Sftp {
        &self.sessions[0].sftp
    }

    /// Opens the file in the other sessions too. Those that fail are left out.
    async fn spread<F: Future<Output = io::Result<File>>>(
        &self,
        first: File,
        open: impl Fn(Arc<SftpSession>) -> F,
    ) -> Vec<File> {
        let others = join_all(self.sessions[1..].iter().cloned().map(open)).await;
        [first]
            .into_iter()
            .chain(others.into_iter().flatten())
            .collect()
    }

    fn pick<'a>(&self, files: &'a [File], offset: u64) -> &'a File {
        &files[(offset / self.part) as usize % files.len()]
    }
}

impl Place for Striped {
    type File = Arc<Vec<File>>;

    async fn open(&self, path: &Path) -> io::Result<Self::File> {
        let first = Place::open(self.first(), path).await?;
        let open = async |session: Arc<SftpSession>| Place::open(&session.sftp, path).await;
        Ok(Arc::new(self.spread(first, open).await))
    }

    async fn open_writable(&self, path: &Path) -> io::Result<Self::File> {
        let first = self.first().open_writable(path).await?;
        let open = async |session: Arc<SftpSession>| session.sftp.open_writable(path).await;
        Ok(Arc::new(self.spread(first, open).await))
    }

    async fn create(&self, path: &Path) -> io::Result<Self::File> {
        let first = Place::create(self.first(), path).await?;
        let open = async |session: Arc<SftpSession>| session.sftp.open_writable(path).await;
        Ok(Arc::new(self.spread(first, open).await))
    }

    async fn read_at(&self, file: &Self::File, offset: u64, len: usize) -> io::Result<BytesMut> {
        let file = self.pick(file, offset);
        self.first().read_at(file, offset, len).await
    }

    async fn write_at(&self, file: &Self::File, offset: u64, data: BytesMut) -> io::Result<()> {
        let file = self.pick(file, offset);
        self.first().write_at(file, offset, data).await
    }

    async fn info(&self, path: &Path, follow_links: bool) -> io::Result<Option<Info>> {
        self.first().info(path, follow_links).await
    }

    async fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        Place::read_link(self.first(), path).await
    }

    async fn file_info(&self, file: &Self::File) -> io::Result<Info> {
        self.first().file_info(&file[0]).await
    }

    async fn set_len(&self, file: &Self::File, len: u64) -> io::Result<()> {
        Place::set_len(self.first(), &file[0], len).await
    }

    async fn set_owner(&self, file: &Self::File, owner: (u32, u32)) -> io::Result<()> {
        self.first().set_owner(&file[0], owner).await
    }

    async fn set_mode(&self, file: &Self::File, mode: u32) -> io::Result<()> {
        self.first().set_mode(&file[0], mode).await
    }

    async fn set_modified(&self, file: &Self::File, time: SystemTime) -> io::Result<()> {
        self.first().set_modified(&file[0], time).await
    }

    async fn sync(&self, file: &Self::File) -> io::Result<()> {
        self.first().sync(&file[0]).await
    }

    async fn remove(&self, path: &Path) -> io::Result<()> {
        self.first().remove(path).await
    }

    async fn replace(&self, from: &Path, to: &Path, backup: &Path) -> io::Result<()> {
        self.first().replace(from, to, backup).await
    }

    async fn move_to_new(&self, from: &Path, to: &Path) -> io::Result<bool> {
        self.first().move_to_new(from, to).await
    }

    async fn recover(&self, path: &Path, backup: &Path) -> io::Result<bool> {
        self.first().recover(path, backup).await
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        self.first().list(path).await
    }

    async fn create_folder(&self, path: &Path) -> io::Result<()> {
        self.first().create_folder(path).await
    }

    async fn set_path_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        self.first().set_path_mode(path, mode).await
    }

    async fn create_link(&self, content: &Path, path: &Path) -> io::Result<()> {
        self.first().create_link(content, path).await
    }
}
