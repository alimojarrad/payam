//! Copies one file so that its final name never holds incomplete data.
//!
//! Data goes to a partial file next to the destination, which is renamed only
//! once it is complete. The partial file's name is derived from the source's
//! path, size and modification time, so a later attempt finds it again only if
//! the source is unchanged.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::sync::{Semaphore, watch};

use crate::place::{Info, Local, PARTIAL_MODE, Place, whole_seconds};
use crate::{Error, FileKind, SftpSession};

pub(crate) const CHUNK: usize = 128 * 1024;
const CHUNKS_IN_FLIGHT: usize = 64;
/// Chunks can be written out of order, so the last part of a partial file may
/// have holes. Never more than this, because a chunk only starts once all but
/// the previous `CHUNKS_IN_FLIGHT` are done.
const UNCERTAIN_TAIL: u64 = (CHUNK * CHUNKS_IN_FLIGHT) as u64;
/// Part of the partial file's name. Change it if the values above change.
const FORMAT: &[u8] = b"1";

const MAX_LINKS: usize = 40;

/// What to do when the destination already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnConflict {
    /// Stop with [`Error::AlreadyExists`].
    #[default]
    Fail,
    Overwrite,
    Skip,
    /// Keep both, by adding a number to the new file's name.
    Rename,
    /// Overwrite only if the source was modified later than the destination.
    KeepNewer,
}

#[derive(Debug, Clone, Default)]
pub struct TransferOptions {
    pub on_conflict: OnConflict,
    /// Write directly into an existing file if its folder does not allow new
    /// ones. An interruption then leaves that file damaged, so ask first.
    pub allow_in_place: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    No,
    /// Partial files are needed again soon.
    Pause,
    /// Only large partial files are worth keeping.
    Cancel,
}

/// Files up to this size start again after they were cancelled.
const NOT_WORTH_KEEPING: u64 = 4 * 1024 * 1024;

/// Lets a queue limit and stop the files it copies at the same time.
#[derive(Clone)]
pub(crate) struct Control {
    /// Chunks that may be in memory at once, over all files.
    pub chunks: Arc<Semaphore>,
    pub stop: watch::Receiver<Stop>,
    /// The connection was lost during an earlier attempt, so the file may be
    /// complete without us knowing.
    pub may_be_done: bool,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            chunks: Arc::new(Semaphore::new(CHUNKS_IN_FLIGHT)),
            stop: watch::channel(Stop::No).1,
            may_be_done: false,
        }
    }
}

impl Control {
    async fn stopped(&self) {
        if self
            .stop
            .clone()
            .wait_for(|stop| *stop != Stop::No)
            .await
            .is_err()
        {
            // Nobody is left who could stop it.
            std::future::pending().await
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Includes what an earlier, interrupted attempt already copied.
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Copied {
        /// Where the file ended up, after renaming and following links.
        path: PathBuf,
        /// How much of an earlier attempt was reused.
        resumed_from: u64,
        warnings: Vec<Warning>,
    },
    Skipped,
}

/// The content was copied, but something about the file is different.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Warning {
    /// The replaced file belonged to another user or group.
    OwnerChanged,
    PermissionsNotSet,
    ModifiedTimeNotSet,
}

impl SftpSession {
    /// Copies a remote file to this computer. `local` is the new file's name,
    /// not a folder.
    ///
    /// To cancel, drop the future. Calling this again continues where an
    /// interrupted transfer stopped, if the source has not changed.
    pub async fn download(
        &self,
        remote: &Path,
        local: &Path,
        options: &TransferOptions,
        progress: impl FnMut(Progress),
    ) -> Result<Outcome, Error> {
        copy_file(
            (&self.sftp, self.host.as_bytes(), remote),
            (&Local, local),
            options,
            &Control::default(),
            progress,
        )
        .await
    }

    /// Copies a file from this computer to the server. `remote` is the new
    /// file's name, not a folder. Works like [`download`](Self::download).
    pub async fn upload(
        &self,
        local: &Path,
        remote: &Path,
        options: &TransferOptions,
        progress: impl FnMut(Progress),
    ) -> Result<Outcome, Error> {
        let source = std::path::absolute(local).map_err(|e| read_error(local, e))?;
        copy_file(
            (&Local, b"", &source),
            (&self.sftp, remote),
            options,
            &Control::default(),
            progress,
        )
        .await
    }

    /// Whether `path` is a folder, or a link to one.
    pub async fn is_folder(&self, path: &Path) -> Result<bool, Error> {
        let info = self.sftp.info(path, true).await;
        let info = info.map_err(|e| read_error(path, e))?;
        Ok(info.is_some_and(|info| info.kind == FileKind::Directory))
    }
}

pub(crate) fn read_error(path: &Path, source: io::Error) -> Error {
    Error::Read {
        path: path.to_owned(),
        source,
    }
}

fn write_error(path: &Path, source: io::Error) -> Error {
    Error::Write {
        path: path.to_owned(),
        source,
    }
}

pub(crate) async fn copy_file<S: Place, D: Place>(
    (from, host, source): (&S, &[u8], &Path),
    (to, requested): (&D, &Path),
    options: &TransferOptions,
    control: &Control,
    progress: impl FnMut(Progress),
) -> Result<Outcome, Error> {
    let reading = |e| read_error(source, e);
    let writing = |e| write_error(requested, e);
    let not_a_file = |path: &Path| Error::NotAFile {
        path: path.to_owned(),
    };

    // Opening a pipe would block, so look before opening.
    let info = from.info(source, true).await.map_err(reading)?;
    let info = info.ok_or_else(|| reading(io::ErrorKind::NotFound.into()))?;
    if info.kind != FileKind::File {
        return Err(not_a_file(source));
    }
    let file = from.open(source).await.map_err(reading)?;
    let info = from.file_info(&file).await.map_err(reading)?;
    let input = Source {
        place: from,
        path: source,
        file,
        info,
    };

    let (mut target, mut existing) = follow_links(to, requested).await.map_err(writing)?;
    let name = target.file_name().ok_or_else(|| not_a_file(requested))?;
    let backup = target.with_file_name(format!(".payam-{:032x}.old", hash(&[name.as_bytes()])));
    let partial = target.with_file_name(partial_name(host, source, &info, name));
    if existing.is_none() {
        let recovered = to.recover(&target, &backup).await.map_err(writing)?;
        if recovered {
            existing = to.info(&target, false).await.map_err(writing)?;
        }
    }

    if let Some(old) = existing {
        if old.kind != FileKind::File {
            return Err(not_a_file(&target));
        }
        if control.may_be_done && looks_the_same(&info, &old) {
            // The partial file can be left if only its deletion was missing.
            match to.remove(&partial).await {
                // Lost the connection again, so it may still be there.
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => return Err(writing(e)),
                _ => {}
            }
            return Ok(Outcome::Copied {
                path: target,
                resumed_from: info.size,
                warnings: Vec::new(),
            });
        }
        match options.on_conflict {
            OnConflict::Fail => return Err(Error::AlreadyExists { path: target }),
            OnConflict::Skip => return Ok(Outcome::Skipped),
            OnConflict::KeepNewer if !is_newer(&info, &old) => return Ok(Outcome::Skipped),
            OnConflict::Overwrite | OnConflict::KeepNewer => {}
            OnConflict::Rename => {
                target = unused_name(to, &target).await.map_err(writing)?;
                existing = None;
            }
        }
    }

    let (output, start) = match open_partial(to, &partial, &info).await {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if !options.allow_in_place || existing.is_none() {
                return Err(Error::FolderNotWritable {
                    path: target.parent().unwrap_or(Path::new("")).to_owned(),
                });
            }
            let output = to.open_writable(&target).await.map_err(writing)?;
            input
                .copy_data(to, &output, &target, 0, control, progress)
                .await?;
            to.set_len(&output, info.size).await.map_err(writing)?;
            input.check_unchanged().await?;
            let warnings = finish(to, &output, &info, None, true)
                .await
                .map_err(writing)?;
            return Ok(Outcome::Copied {
                path: target,
                resumed_from: 0,
                warnings,
            });
        }
        Err(e) => return Err(writing(e)),
    };

    let copied = input
        .copy_data(to, &output, &target, start, control, progress)
        .await;
    if let Err(error) = copied {
        let is_cancelled = *control.stop.borrow() == Stop::Cancel;
        if is_cancelled && info.size <= NOT_WORTH_KEEPING {
            let _ = to.remove(&partial).await;
        }
        return Err(error);
    }
    if let Err(error) = input.check_unchanged().await {
        if matches!(error, Error::SourceChanged { .. }) {
            let _ = to.remove(&partial).await;
        }
        return Err(error);
    }

    // A replaced file keeps its permissions; a new one gets the source's.
    let mode = existing.map_or(info.mode, |old| old.mode);
    let attributes = Attributes {
        mode: mode.map(|mode| mode & 0o777),
        owner: existing.and_then(|old| old.owner),
    };
    let warnings = finish(to, &output, &info, Some(attributes), existing.is_some())
        .await
        .map_err(writing)?;

    if existing.is_some() {
        let replaced = to.replace(&partial, &target, &backup).await;
        replaced.map_err(writing)?;
    } else {
        // Someone else may have created the file in the meantime.
        while !to.move_to_new(&partial, &target).await.map_err(writing)? {
            if options.on_conflict == OnConflict::Rename {
                target = unused_name(to, &target).await.map_err(writing)?;
                continue;
            }
            let _ = to.remove(&partial).await;
            return match options.on_conflict {
                OnConflict::Skip => Ok(Outcome::Skipped),
                _ => Err(Error::AlreadyExists { path: target }),
            };
        }
    }
    Ok(Outcome::Copied {
        path: target,
        resumed_from: start,
        warnings,
    })
}

/// Copies a link itself, not what it points to.
pub(crate) async fn copy_link<S: Place, D: Place>(
    (from, source): (&S, &Path),
    (to, requested): (&D, &Path),
    options: &TransferOptions,
) -> Result<Outcome, Error> {
    let reading = |e| read_error(source, e);
    let writing = |e| write_error(requested, e);
    let content = from.read_link(source).await.map_err(reading)?;
    let mut target = requested.to_owned();
    let copied = |path| {
        Ok(Outcome::Copied {
            path,
            resumed_from: 0,
            warnings: Vec::new(),
        })
    };

    if let Some(old) = to.info(&target, false).await.map_err(writing)? {
        if old.kind == FileKind::Symlink && to.read_link(&target).await.map_err(writing)? == content
        {
            return copied(target);
        }
        if old.kind != FileKind::Symlink && old.kind != FileKind::File {
            return Err(Error::NotAFile { path: target });
        }
        let replace = match options.on_conflict {
            OnConflict::Fail => return Err(Error::AlreadyExists { path: target }),
            OnConflict::Skip => return Ok(Outcome::Skipped),
            OnConflict::Rename => {
                target = unused_name(to, &target).await.map_err(writing)?;
                false
            }
            OnConflict::Overwrite => true,
            OnConflict::KeepNewer => {
                let info = from.info(source, false).await.map_err(reading)?;
                if !info.is_some_and(|info| is_newer(&info, &old)) {
                    return Ok(Outcome::Skipped);
                }
                true
            }
        };
        if replace {
            let id = hash(&[target.as_os_str().as_bytes()]);
            let new = target.with_file_name(format!(".payam-{id:032x}.link"));
            let backup = target.with_file_name(format!(".payam-{id:032x}.old"));
            // Left by an attempt that was interrupted.
            let _ = to.remove(&new).await;
            to.create_link(&content, &new).await.map_err(writing)?;
            let replaced = to.replace(&new, &target, &backup).await;
            replaced.map_err(writing)?;
            return copied(target);
        }
    }
    let created = to.create_link(&content, &target).await;
    created.map_err(writing)?;
    copied(target)
}

struct Source<'a, S: Place> {
    place: &'a S,
    path: &'a Path,
    file: S::File,
    info: Info,
}

impl<S: Place> Source<'_, S> {
    fn changed(&self) -> Error {
        Error::SourceChanged {
            path: self.path.to_owned(),
        }
    }

    async fn copy_data<D: Place>(
        &self,
        to: &D,
        output: &D::File,
        target: &Path,
        start: u64,
        control: &Control,
        mut progress: impl FnMut(Progress),
    ) -> Result<(), Error> {
        let total = self.info.size;
        let mut done = start;
        progress(Progress { done, total });

        // Finishing chunks in order is what keeps UNCERTAIN_TAIL true.
        let chunks = stream::iter((start..total).step_by(CHUNK))
            .map(|offset| async move {
                let _permit = control.chunks.acquire().await.expect("never closed");
                let len = (total - offset).min(CHUNK as u64) as usize;
                let data = self.place.read_at(&self.file, offset, len).await;
                let data = data.map_err(|e| read_error(self.path, e))?;
                if data.len() < len {
                    return Err(self.changed());
                }
                let written = to.write_at(output, offset, data).await;
                written.map_err(|e| write_error(target, e))?;
                Ok(len as u64)
            })
            .buffered(CHUNKS_IN_FLIGHT);
        let mut chunks = pin!(chunks);
        let mut stopped = pin!(control.stopped());
        // A single chunk is faster to finish than to start again.
        let can_stop = total - start > CHUNK as u64;
        loop {
            let copied = tokio::select! {
                biased;
                () = &mut stopped, if can_stop => return Err(Error::Paused),
                copied = chunks.try_next() => copied?,
            };
            let Some(copied) = copied else { break };
            done += copied;
            progress(Progress { done, total });
        }
        Ok(())
    }

    /// A file that changed while it was read may be a mix of two versions.
    async fn check_unchanged(&self) -> Result<(), Error> {
        let reading = |e| read_error(self.path, e);
        let now = self.place.file_info(&self.file).await.map_err(reading)?;
        // Special files, such as those in /proc, claim to be empty.
        let beyond = self.place.read_at(&self.file, self.info.size, 1).await;
        let beyond = beyond.map_err(reading)?;
        if (now.size, now.modified) != (self.info.size, self.info.modified) || !beyond.is_empty() {
            return Err(self.changed());
        }
        Ok(())
    }
}

struct Attributes {
    mode: Option<u32>,
    owner: Option<(u32, u32)>,
}

/// Checks and saves a complete file. Files written in place keep their
/// attributes, except for the modification time.
async fn finish<D: Place>(
    to: &D,
    output: &D::File,
    source: &Info,
    attributes: Option<Attributes>,
    sync: bool,
) -> io::Result<Vec<Warning>> {
    let written = to.file_info(output).await?;
    if written.size != source.size {
        return Err(io::Error::other(format!(
            "expected {} bytes but found {}",
            source.size, written.size
        )));
    }

    let mut warnings = Vec::new();
    let mut warn_if_failed = |result: io::Result<()>, warning| match result {
        // Without a connection this is a failed transfer, not a detail.
        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Err(e),
        Err(_) => {
            warnings.push(warning);
            Ok(())
        }
        Ok(()) => Ok(()),
    };
    if let Some(attributes) = attributes {
        // Changing the owner can reset permissions, so it goes first.
        let owner = attributes.owner.filter(|&o| written.owner != Some(o));
        if let Some(owner) = owner {
            warn_if_failed(to.set_owner(output, owner).await, Warning::OwnerChanged)?;
        }
        if let Some(mode) = attributes.mode {
            warn_if_failed(to.set_mode(output, mode).await, Warning::PermissionsNotSet)?;
        }
    }
    if let Some(time) = source.modified {
        let result = to.set_modified(output, time).await;
        warn_if_failed(result, Warning::ModifiedTimeNotSet)?;
    }
    // If the power fails, a file that was not saved to the disk can be empty
    // despite its final name. That must not happen to a file that had content
    // before. For new files it would cost too much: many disks save only a few
    // hundred files per second, and the source is still there.
    if sync {
        to.sync(output).await?;
    }
    Ok(warnings)
}

/// Opens or creates the partial file and says where to continue.
async fn open_partial<D: Place>(to: &D, path: &Path, source: &Info) -> io::Result<(D::File, u64)> {
    let taken = match to.create(path).await {
        Ok(file) => return Ok((file, 0)),
        Err(error) => error,
    };
    // Servers don't say clearly that the name is taken.
    let Some(old) = to.info(path, false).await? else {
        return Err(taken);
    };
    if can_resume(&old, source) {
        let start = old.size.saturating_sub(UNCERTAIN_TAIL);
        return Ok((to.open_writable(path).await?, start));
    }
    to.remove(path).await?;
    Ok((to.create(path).await?, 0))
}

fn can_resume(partial: &Info, source: &Info) -> bool {
    // Anything but a private file was not left by us, or was already complete.
    partial.kind == FileKind::File
        && partial.mode == Some(PARTIAL_MODE)
        && partial.size <= source.size
        // Without a time, we cannot tell whether the source changed.
        && source.modified.is_some()
        // Finished files get the source's time. One that still has its partial
        // name may also be linked to the final name, so don't write to it.
        && partial.modified.and_then(whole_seconds) != source.modified.and_then(whole_seconds)
}

/// Finished files have the size and time of their source.
fn looks_the_same(source: &Info, existing: &Info) -> bool {
    let seconds = |info: &Info| info.modified.and_then(whole_seconds);
    source.size == existing.size
        && seconds(source).is_some()
        && seconds(source) == seconds(existing)
}

fn is_newer(source: &Info, existing: &Info) -> bool {
    let seconds = |info: &Info| info.modified.and_then(whole_seconds);
    seconds(source) > seconds(existing)
}

/// Follows links by hand, so that a link to a missing file works too.
async fn follow_links<D: Place>(to: &D, path: &Path) -> io::Result<(PathBuf, Option<Info>)> {
    let mut path = path.to_owned();
    for _ in 0..MAX_LINKS {
        match to.info(&path, false).await? {
            Some(info) if info.kind == FileKind::Symlink => {
                let link = to.read_link(&path).await?;
                path = path.parent().unwrap_or(Path::new("")).join(link);
            }
            info => return Ok((path, info)),
        }
    }
    Err(io::Error::other("too many symbolic links"))
}

/// Turns `report.txt` into `report (1).txt`, or the next free number.
async fn unused_name<D: Place>(to: &D, path: &Path) -> io::Result<PathBuf> {
    let mut number = 1;
    loop {
        let candidate = path.with_file_name(numbered(path, number));
        if to.info(&candidate, false).await?.is_none() {
            return Ok(candidate);
        }
        number += 1;
    }
}

fn numbered(path: &Path, number: u32) -> OsString {
    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(format!(" ({number})"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    name
}

fn partial_name(host: &[u8], source: &Path, info: &Info, target: &OsStr) -> String {
    let modified = info
        .modified
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    let id = hash(&[
        FORMAT,
        host,
        source.as_os_str().as_bytes(),
        &info.size.to_le_bytes(),
        &modified.to_le_bytes(),
        target.as_bytes(),
    ]);
    format!(".payam-{id:032x}.part")
}

/// FNV-1a. Unlike the standard library's hash, it never changes, so partial
/// files are still found after an update.
fn hash(parts: &[&[u8]]) -> u128 {
    let mut hash = 0x6c62272e07bb014262b821756295c58d_u128;
    let mut add = |bytes: &[u8]| {
        for &byte in bytes {
            hash = (hash ^ u128::from(byte)).wrapping_mul(0x0000000001000000000000000000013B);
        }
    };
    for part in parts {
        add(&(part.len() as u64).to_le_bytes());
        add(part);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_go_before_the_extension() {
        let name = |path| numbered(Path::new(path), 1);
        assert_eq!(name("a/report.txt"), "report (1).txt");
        assert_eq!(name("Makefile"), "Makefile (1)");
        assert_eq!(name(".env"), ".env (1)");
    }

    #[test]
    fn hash_never_changes() {
        assert_eq!(hash(&[]), 0x6c62272e07bb014262b821756295c58d);
        assert_ne!(hash(&[b"ab", b"c"]), hash(&[b"a", b"bc"]));
    }
}
