//! Adds, changes and removes hosts in the user's SSH configuration.
//!
//! Only the lines that have to change are touched. Comments, options that are
//! not known here and other hosts stay as they are.

use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{Reader, is_name, parse};
use crate::Error;

/// What can be set for one host. Empty means not set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostSettings {
    pub name: String,
    pub address: String,
    pub user: String,
    pub port: String,
    pub key_file: String,
    pub jump_host: String,
    /// In seconds.
    pub timeout: String,
}

impl HostSettings {
    fn options(&mut self) -> [(&'static str, &mut String); 6] {
        [
            ("HostName", &mut self.address),
            ("User", &mut self.user),
            ("Port", &mut self.port),
            ("IdentityFile", &mut self.key_file),
            ("ProxyJump", &mut self.jump_host),
            ("ConnectTimeout", &mut self.timeout),
        ]
    }

    fn trimmed(mut self) -> Self {
        self.name = self.name.trim().to_owned();
        for (_, value) in self.options() {
            *value = value.trim().to_owned();
        }
        self
    }
}

/// Reads what the configuration sets for `name` itself, and the file it is in.
/// Settings from patterns such as `Host *` are not included.
pub async fn read_host(
    config_file: Option<PathBuf>,
    name: String,
) -> Result<(HostSettings, PathBuf), Error> {
    blocking(move || {
        let file = files_with(config_file, &name).into_iter().next();
        let file = file.ok_or_else(|| gone(&name))?;
        let settings = Config::load(&file)?.settings(&name);
        Ok((settings.ok_or_else(|| gone(&name))?, file))
    })
    .await
}

/// Adds a host, or changes the one that was called `old`.
///
/// Nothing is written if `ssh` does not accept the result.
pub async fn save_host(
    config_file: Option<PathBuf>,
    old: Option<String>,
    new: HostSettings,
) -> Result<(), Error> {
    blocking(move || {
        let new = new.trimmed();
        if old.as_ref() != Some(&new.name) {
            check_name(&new.name)?;
            if !files_with(config_file.clone(), &new.name).is_empty() {
                return Err(refused(format!(
                    "There already is a host named {}",
                    new.name
                )));
            }
        }
        let Some(old) = old else {
            let file = config_file.unwrap_or_else(|| super::user_dir().join("config"));
            let mut config = Config::load(&file)?;
            config.add(new.clone())?;
            return config.save(&file, Some(&new.name));
        };
        let files = files_with(config_file, &old);
        if files.is_empty() {
            return Err(gone(&old));
        }
        for (index, file) in files.iter().enumerate() {
            let mut config = Config::load(file)?;
            // ssh uses the first value it finds, so only that place changes.
            if index == 0 {
                config.change(&old, new.clone())?;
            }
            config.rename(&old, &new.name);
            config.save(file, Some(&new.name))?;
        }
        Ok(())
    })
    .await
}

/// Removes a host from every file that names it. Hosts that share its settings
/// keep them.
pub async fn remove_host(config_file: Option<PathBuf>, name: String) -> Result<(), Error> {
    blocking(move || {
        let mut changed = Vec::new();
        for file in files_with(config_file, &name) {
            let mut config = Config::load(&file)?;
            config.remove(&name)?;
            changed.push((config, file));
        }
        for (config, file) in changed {
            config.save(&file, None)?;
        }
        Ok(())
    })
    .await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let done = tokio::task::spawn_blocking(work).await;
    done.unwrap_or_else(|error| Err(refused(error.to_string())))
}

fn refused(reason: impl Into<String>) -> Error {
    Error::HostSettings {
        reason: reason.into(),
    }
}

fn gone(name: &str) -> Error {
    refused(format!("{name} is no longer in the SSH configuration"))
}

fn check_name(name: &str) -> Result<(), Error> {
    let special = |c: char| c.is_whitespace() || c.is_control() || "\"'\\#=,@/%".contains(c);
    match is_name(name) && !name.contains(special) {
        true => Ok(()),
        false => Err(refused(
            "The name must be one word without special characters",
        )),
    }
}

/// The files that name this host, in the order `ssh` reads them.
fn files_with(config_file: Option<PathBuf>, name: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for (host, file) in Reader::read_all(config_file).found {
        if host == name && !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// One configuration file. Lines keep their line endings.
struct Config {
    lines: Vec<String>,
    line_end: &'static str,
}

impl Config {
    /// A missing file is an empty one.
    fn load(file: &Path) -> Result<Self, Error> {
        match std::fs::read_to_string(file) {
            Ok(text) => Ok(Self::new(&text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::new("")),
            Err(source) => Err(Error::Read {
                path: file.to_owned(),
                source,
            }),
        }
    }

    fn new(text: &str) -> Self {
        let line_end = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut lines: Vec<_> = text.split_inclusive('\n').map(str::to_owned).collect();
        if let Some(last) = lines.last_mut().filter(|line| !line.ends_with('\n')) {
            last.push_str(line_end);
        }
        Self { lines, line_end }
    }

    /// Replaces the file at once, so that it is never incomplete. If there is a
    /// host to `check`, `ssh` has to accept the new file first.
    fn save(&self, file: &Path, check: Option<&str>) -> Result<(), Error> {
        let write = || {
            // The file itself may be a link, for example into a dotfiles folder.
            let target = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_owned());
            let dir = target.parent().unwrap_or(Path::new("."));
            if !dir.exists() {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700).create(dir)?;
            }
            // Only this user can read it, unless the old file allowed more.
            let mut new = tempfile::NamedTempFile::new_in(dir)?;
            new.write_all(self.lines.concat().as_bytes())?;
            if let Ok(old) = std::fs::metadata(&target) {
                // Renaming would get around a file that was made read-only.
                std::fs::OpenOptions::new().write(true).open(&target)?;
                new.as_file().set_permissions(old.permissions())?;
            }
            new.as_file().sync_all()?;
            Ok((new, target))
        };
        let failed = |source| Error::Write {
            path: file.to_owned(),
            source,
        };
        let (new, target) = write().map_err(failed)?;
        if let Some(name) = check {
            check_with_ssh(new.path(), file, name)?;
        }
        new.persist(target).map_err(|error| failed(error.error))?;
        Ok(())
    }

    /// The `Host` sections that contain `name`, each from its `Host` line on.
    fn sections(&self, name: &str) -> Vec<Range<usize>> {
        let mut sections = Vec::new();
        let mut start = None;
        for (index, line) in self.lines.iter().enumerate() {
            let (keyword, values) = parse(line);
            let is_host = keyword.eq_ignore_ascii_case("host");
            if is_host || keyword.eq_ignore_ascii_case("match") {
                sections.extend(start.take().map(|start| start..index));
                start = (is_host && values.iter().any(|value| value == name)).then_some(index);
            }
        }
        sections.extend(start.map(|start| start..self.lines.len()));
        for section in &mut sections {
            section.end = self.without_comments_after(section.start + 1, section.end);
        }
        sections
    }

    /// Where the lines before `end` stop being about the next section.
    fn without_comments_after(&self, start: usize, mut end: usize) -> usize {
        while end > start {
            let line = &self.lines[end - 1];
            if !line.trim().is_empty() && !line.starts_with('#') {
                break;
            }
            end -= 1;
        }
        end
    }

    fn settings(&self, name: &str) -> Option<HostSettings> {
        let section = self.sections(name).into_iter().next()?;
        let mut settings = HostSettings {
            name: name.to_owned(),
            ..HostSettings::default()
        };
        for (keyword, value) in settings.options() {
            if let Some(line) = self.find(&section, keyword) {
                let values = parse(&self.lines[line]).1;
                *value = values.into_iter().next().unwrap_or_default();
            }
        }
        Some(settings)
    }

    fn find(&self, section: &Range<usize>, keyword: &str) -> Option<usize> {
        let mut lines = section.start + 1..section.end;
        lines.find(|&line| parse(&self.lines[line]).0.eq_ignore_ascii_case(keyword))
    }

    fn add(&mut self, mut new: HostSettings) -> Result<(), Error> {
        // ssh uses the first value it finds, so defaults have to stay last.
        let defaults = self.lines.iter().position(|line| {
            let (keyword, values) = parse(line);
            keyword.eq_ignore_ascii_case("match")
                || keyword.eq_ignore_ascii_case("host") && !values.iter().any(|v| is_name(v))
        });
        let at = match defaults {
            Some(line) => self.without_comments_after(0, line),
            None => self.lines.len(),
        };
        let mut section = vec![self.line("", "Host", std::slice::from_ref(&new.name))];
        for (keyword, value) in new.options() {
            check_value(value)?;
            if !value.is_empty() {
                section.push(self.line("    ", keyword, std::slice::from_ref(value)));
            }
        }
        if at > 0 && !self.lines[at - 1].trim().is_empty() {
            section.insert(0, self.line_end.to_owned());
        }
        if self
            .lines
            .get(at)
            .is_some_and(|line| !line.trim().is_empty())
        {
            section.push(self.line_end.to_owned());
        }
        self.lines.splice(at..at, section);
        Ok(())
    }

    /// Changes the first section with the host called `old`.
    fn change(&mut self, old: &str, mut new: HostSettings) -> Result<(), Error> {
        let mut before = self.settings(old).ok_or_else(|| gone(old))?;
        let mut section = self.sections(old).swap_remove(0);
        let others = self.other_names(section.start, old);
        if others.iter().any(|name| !name.starts_with('!')) && before != new {
            // Other hosts share these settings, so this one gets its own copy.
            self.refuse_include(&section)?;
            let mut copy = self.lines[section.clone()].to_vec();
            copy[0] = self.line(indent(&copy[0]), "Host", &[old.to_owned()]);
            copy.push(self.line_end.to_owned());
            self.set_names(section.start, &others);
            self.lines.splice(section.start..section.start, copy);
        }

        let mut added = section.start + 1;
        for ((keyword, new), (_, before)) in new.options().into_iter().zip(before.options()) {
            // Also leaves alone how the value was written.
            if new == before {
                continue;
            }
            check_value(new)?;
            let found = self.find(&section, keyword);
            match found {
                Some(line) if new.is_empty() => {
                    self.lines.remove(line);
                    section.end -= 1;
                    added -= usize::from(line < added);
                }
                Some(line) => {
                    let indent = indent(&self.lines[line]);
                    self.lines[line] = self.line(indent, keyword, std::slice::from_ref(new));
                }
                None => {
                    let line = self.line("    ", keyword, std::slice::from_ref(new));
                    self.lines.insert(added, line);
                    section.end += 1;
                    added += 1;
                }
            }
        }
        Ok(())
    }

    fn rename(&mut self, old: &str, new: &str) {
        if old == new {
            return;
        }
        for section in self.sections(old) {
            let mut names = parse(&self.lines[section.start]).1;
            for name in names.iter_mut().filter(|name| *name == old) {
                new.clone_into(name);
            }
            self.set_names(section.start, &names);
        }
    }

    fn remove(&mut self, name: &str) -> Result<(), Error> {
        for section in self.sections(name).into_iter().rev() {
            let others = self.other_names(section.start, name);
            if others.iter().any(|name| !name.starts_with('!')) {
                self.set_names(section.start, &others);
                continue;
            }
            self.refuse_include(&section)?;
            let start = section.start;
            self.lines.drain(section);
            // Does not leave a double gap.
            while (start == 0 || self.lines[start - 1].trim().is_empty())
                && self.lines.get(start).is_some_and(|l| l.trim().is_empty())
            {
                self.lines.remove(start);
            }
        }
        Ok(())
    }

    /// An included file can contain other hosts, which should not get lost or
    /// be read twice.
    fn refuse_include(&self, section: &Range<usize>) -> Result<(), Error> {
        match self.find(section, "Include") {
            Some(_) => Err(refused(
                "This host includes another file. Change it in a text editor.",
            )),
            None => Ok(()),
        }
    }

    fn other_names(&self, line: usize, name: &str) -> Vec<String> {
        let mut names = parse(&self.lines[line]).1;
        names.retain(|other| other != name);
        names
    }

    fn set_names(&mut self, line: usize, names: &[String]) {
        self.lines[line] = self.line(indent(&self.lines[line]), "Host", names);
    }

    fn line(&self, indent: &str, keyword: &str, values: &[String]) -> String {
        let values: Vec<_> = values.iter().map(|value| quoted(value)).collect();
        format!("{indent}{keyword} {}{}", values.join(" "), self.line_end)
    }
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// A line break would let a value add options of its own.
fn check_value(value: &str) -> Result<(), Error> {
    match value.contains(char::is_control) {
        true => Err(refused("The settings must not contain special characters")),
        false => Ok(()),
    }
}

fn quoted(value: &str) -> String {
    if !value.contains(|c: char| c.is_whitespace() || "\"'\\#=".contains(c)) {
        return value.to_owned();
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// One bad line would make `ssh` refuse every host.
fn check_with_ssh(new: &Path, file: &Path, name: &str) -> Result<(), Error> {
    let output = Command::new("ssh")
        .arg("-F")
        .arg(new)
        .args(["-T", "-G", "--", name])
        .stdin(Stdio::null())
        .output()
        .map_err(Error::SshNotRunnable)?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    let reason = reason.replace(&*new.to_string_lossy(), &file.to_string_lossy());
    Err(refused(format!(
        "ssh does not accept this: {}",
        reason.lines().next().unwrap_or("it gave no reason").trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "\
# My servers
Host web
  HostName 10.0.0.1 # office
  user=me
  ForwardAgent yes

# Shared
Host a b
\tUser shared
\tCompression yes

# Defaults
Host *
  User nobody
";

    fn changed(text: &str, name: &str, edit: impl Fn(&mut HostSettings)) -> String {
        let mut config = Config::new(text);
        let mut settings = config.settings(name).unwrap();
        edit(&mut settings);
        config.change(name, settings.clone()).unwrap();
        config.rename(name, &settings.name);
        config.lines.concat()
    }

    fn removed(text: &str, name: &str) -> String {
        let mut config = Config::new(text);
        config.remove(name).unwrap();
        config.lines.concat()
    }

    #[test]
    fn changes_only_what_is_needed() {
        assert_eq!(changed(FILE, "web", |_| {}), FILE);
        assert_eq!(changed(FILE, "a", |_| {}), FILE);
        let new = changed(FILE, "web", |host| {
            host.name = "site".into();
            host.user = "you".into();
            host.key_file = "~/my keys/id".into();
        });
        let expected = FILE.replace(
            "Host web\n",
            "Host site\n    IdentityFile \"~/my keys/id\"\n",
        );
        assert_eq!(new, expected.replace("user=me", "User you"));
        let new = changed(FILE, "web", |host| {
            host.address.clear();
            host.port = "22".into();
        });
        let expected = FILE.replace("  HostName 10.0.0.1 # office\n", "    Port 22\n");
        assert_eq!(new, expected);
    }

    #[test]
    fn hosts_that_share_settings_are_separated() {
        let new = changed(FILE, "b", |host| host.user = "own".into());
        let own = "Host b\n\tUser own\n\tCompression yes\n\nHost a\n";
        assert_eq!(new, FILE.replace("Host a b\n", own));
        assert_eq!(removed(FILE, "a"), FILE.replace("Host a b", "Host b"));
    }

    #[test]
    fn removes_the_section_but_not_what_follows() {
        let start = FILE.find("Host web").unwrap();
        let end = FILE.find("# Shared").unwrap();
        let expected = FILE[..start].to_owned() + "\n" + &FILE[end..];
        assert_eq!(removed(FILE, "web"), expected);
        assert_eq!(removed("Host x !y\nPort 1\n\nHost z", "x"), "Host z\n");
        let mut config = Config::new("Host x\nInclude other\n");
        assert!(config.remove("x").is_err());
    }

    #[test]
    fn new_hosts_come_before_the_defaults() {
        let new = HostSettings {
            name: "new".into(),
            port: "2222".into(),
            ..HostSettings::default()
        };
        let mut config = Config::new(FILE);
        config.add(new.clone()).unwrap();
        let added = "Host new\n    Port 2222\n\n# Defaults";
        assert_eq!(config.lines.concat(), FILE.replace("# Defaults", added));

        let mut config = Config::new("Host x\r\n  Port 1");
        config.add(new).unwrap();
        let expected = "Host x\r\n  Port 1\r\n\r\nHost new\r\n    Port 2222\r\n";
        assert_eq!(config.lines.concat(), expected);
    }

    #[test]
    fn values_survive_quoting() {
        for value in ["plain", "a b", "a#b", r#"it"s"#, r"a\b", "x=y", "it's"] {
            let line = format!("User {}", quoted(value));
            assert_eq!(parse(&line).1, [value], "{line}");
        }
    }
}
