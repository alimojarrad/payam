//! The folder last open on each host, to start there the next time.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use gtk::glib;

/// The hosts used longest ago are forgotten first.
const MAX_HOSTS: usize = 200;

pub struct Folders {
    /// A line for each host, last used at the end: the host and the folder,
    /// both escaped as in a URL, because folder names can contain anything.
    file: PathBuf,
}

impl Folders {
    pub fn new() -> Self {
        Self {
            file: glib::user_state_dir().join("payam/folders"),
        }
    }

    pub fn last(&self, host: &str) -> Option<PathBuf> {
        let hosts = self.read().ok()?;
        let (_, folder) = hosts.into_iter().find(|(name, _)| name == host)?;
        Some(folder)
    }

    pub fn remember(&self, host: &str, folder: &Path) {
        self.change(host, Some(folder));
    }

    pub fn forget(&self, host: &str) {
        self.change(host, None);
    }

    fn change(&self, host: &str, folder: Option<&Path>) {
        // Read each time, because another window may have changed it.
        let result = self.read().and_then(|mut hosts| {
            hosts.retain(|(name, _)| name != host);
            hosts.extend(folder.map(|folder| (host.to_owned(), folder.to_owned())));
            hosts.drain(..hosts.len().saturating_sub(MAX_HOSTS));
            self.write(&hosts)
        });
        if let Err(error) = result {
            eprintln!("could not save the last folder: {error}");
        }
    }

    fn read(&self) -> io::Result<Vec<(String, PathBuf)>> {
        let text = match std::fs::read_to_string(&self.file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            text => text?,
        };
        let parse = |line: &str| {
            let (host, folder) = line.split_once(' ')?;
            let host = String::from_utf8(unescape(host)?).ok()?;
            Some((host, OsString::from_vec(unescape(folder)?).into()))
        };
        Ok(text.lines().filter_map(parse).collect())
    }

    fn write(&self, hosts: &[(String, PathBuf)]) -> io::Result<()> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let line = |(host, folder): &(String, PathBuf)| {
            let folder = folder.as_os_str().as_bytes();
            format!("{} {}\n", escape(host.as_bytes()), escape(folder))
        };
        let text: String = hosts.iter().map(line).collect();
        // Replaces the file in one step.
        glib::file_set_contents(&self.file, text.as_bytes()).map_err(io::Error::other)
    }
}

fn escape(bytes: &[u8]) -> glib::GString {
    glib::Uri::escape_bytes(bytes, Some("/@"))
}

fn unescape(text: &str) -> Option<Vec<u8>> {
    let bytes = glib::Uri::unescape_bytes(text, None).ok()?;
    Some(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_folder_of_each_host_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let folders = Folders {
            file: dir.path().join("payam/folders"),
        };
        assert_eq!(folders.last("web"), None);
        let odd = PathBuf::from(OsString::from_vec(b"/a b/%20\n\xff".to_vec()));
        folders.remember("web", Path::new("/srv"));
        folders.remember("me@[::1]", &odd);
        folders.remember("web", Path::new("/srv/www"));
        assert_eq!(folders.last("web").unwrap(), Path::new("/srv/www"));
        assert_eq!(folders.last("me@[::1]").unwrap(), odd);

        folders.forget("web");
        assert_eq!(folders.last("web"), None);
        for n in 0..MAX_HOSTS {
            folders.remember(&format!("host{n}"), Path::new("/"));
        }
        assert_eq!(folders.last("me@[::1]"), None);
        assert!(folders.last("host0").is_some());
    }
}
