//! Finds the hosts that are named in the user's SSH configuration.
//!
//! This only collects names to choose from. What a name means is still up to
//! `ssh`, which reads the configuration itself.

mod edit;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub use self::edit::{HostSettings, read_host, remove_host, save_host};
use crate::place::blocking;

/// As many levels of `Include` as `ssh` allows.
const MAX_DEPTH: usize = 16;

/// The names in `Host` lines, in the order of the files. Patterns such as
/// `*.example.com` are left out, and so are files that cannot be read.
///
/// Reads `config_file` if there is one, or else the files that `ssh` uses.
pub async fn configured_hosts(config_file: Option<PathBuf>) -> Vec<String> {
    let work = move || {
        let mut hosts = Vec::new();
        for (host, _) in Reader::read_all(config_file).found {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        Ok(hosts)
    };
    blocking(work).await.unwrap_or_default()
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn user_dir() -> PathBuf {
    home().join(".ssh")
}

struct Reader {
    home: PathBuf,
    /// Reading a file twice finds nothing new, and could go on for very long
    /// if files include each other.
    seen: HashSet<PathBuf>,
    /// Every name in a `Host` line, with the file it is in.
    found: Vec<(String, PathBuf)>,
}

impl Reader {
    fn read_all(config_file: Option<PathBuf>) -> Self {
        let user_dir = user_dir();
        let mut reader = Self {
            home: home(),
            seen: HashSet::new(),
            found: Vec::new(),
        };
        match config_file {
            Some(file) => reader.read(&file, &user_dir, 0),
            None => {
                reader.read(&user_dir.join("config"), &user_dir, 0);
                let system_dir = Path::new("/etc/ssh");
                reader.read(&system_dir.join("ssh_config"), system_dir, 0);
            }
        }
        reader
    }

    /// Relative paths in the file start at `dir`.
    fn read(&mut self, file: &Path, dir: &Path, depth: usize) {
        // Reading a pipe, for example, could take forever.
        let is_file = std::fs::metadata(file).is_ok_and(|info| info.is_file());
        if !is_file || depth > MAX_DEPTH || !self.seen.insert(file.to_owned()) {
            return;
        }
        let Ok(bytes) = std::fs::read(file) else {
            return;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let (keyword, values) = parse(line);
            if keyword.eq_ignore_ascii_case("host") {
                for name in values {
                    if is_name(&name) {
                        self.found.push((name, file.to_owned()));
                    }
                }
            } else if keyword.eq_ignore_ascii_case("include") {
                for pattern in values {
                    for file in self.matching_files(&pattern, dir) {
                        self.read(&file, dir, depth + 1);
                    }
                }
            }
        }
    }

    fn matching_files(&self, pattern: &str, dir: &Path) -> Vec<PathBuf> {
        let Some(pattern) = self.expand(pattern) else {
            return Vec::new();
        };
        // Absolute patterns replace `dir`, whose own name is not a pattern.
        let dir = glob::Pattern::escape(&dir.to_string_lossy());
        let pattern = Path::new(&dir).join(pattern);
        let options = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: true,
        };
        let files = glob::glob_with(&pattern.to_string_lossy(), options);
        files.map_or(Vec::new(), |files| files.flatten().collect())
    }

    /// Fills in `~`, `%d` and `${VARIABLES}`. `None` if there is something else
    /// that only `ssh` knows, such as the host being connected to.
    fn expand(&self, path: &str) -> Option<String> {
        let home = glob::Pattern::escape(&self.home.to_string_lossy());
        let mut expanded = String::new();
        let mut rest = path;
        if let Some(after) = path.strip_prefix('~') {
            if !after.is_empty() && !after.starts_with('/') {
                return None;
            }
            expanded += &home;
            rest = after;
        }
        while let Some(at) = rest.find(['%', '$']) {
            expanded += &rest[..at];
            rest = &rest[at..];
            if let Some(after) = rest.strip_prefix("%d") {
                expanded += &home;
                rest = after;
            } else if let Some(after) = rest.strip_prefix("%%") {
                expanded.push('%');
                rest = after;
            } else if let Some(after) = rest.strip_prefix("${") {
                let (name, after) = after.split_once('}')?;
                expanded += &std::env::var(name).ok()?;
                rest = after;
            } else {
                rest = rest.strip_prefix('$')?;
                expanded.push('$');
            }
        }
        Some(expanded + rest)
    }
}

/// Whether this is one host, and not a pattern for several.
fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with(['!', '-']) && !name.contains(['*', '?'])
}

/// Splits a line into its keyword and values, by the rules of `ssh`.
fn parse(line: &str) -> (&str, Vec<String>) {
    let line = line.trim();
    let end = line.find(|c: char| c.is_whitespace() || c == '=');
    let (keyword, rest) = line.split_at(end.unwrap_or(line.len()));
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);

    let mut values = Vec::new();
    let mut chars = rest.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if matches!(chars.peek(), None | Some('#')) {
            return (keyword, values);
        }
        let mut value = String::new();
        let mut quote = None;
        while let Some(c) = chars.next_if(|c| quote.is_some() || !c.is_whitespace()) {
            let escaped = |next: &char| {
                matches!(next, '"' | '\'' | '\\') || (quote.is_none() && *next == ' ')
            };
            match c {
                '\\' => value.push(chars.next_if(escaped).unwrap_or('\\')),
                _ if quote == Some(c) => quote = None,
                '"' | '\'' if quote.is_none() => quote = Some(c),
                _ => value.push(c),
            }
        }
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines_like_ssh() {
        for (line, keyword, values) in [
            ("Host a b", "Host", vec!["a", "b"]),
            ("  host=a\t b  ", "host", vec!["a", "b"]),
            ("Host = a # b", "Host", vec!["a"]),
            ("Host a#b", "Host", vec!["a#b"]),
            (
                r#"Include "my files/x" 'it"s' a\ b"#,
                "Include",
                vec!["my files/x", "it\"s", "a b"],
            ),
            ("# Host a", "#", vec!["Host", "a"]),
            ("#Host a", "#Host", vec!["a"]),
            ("", "", vec![]),
        ] {
            let expected = values.into_iter().map(str::to_owned).collect();
            assert_eq!(parse(line), (keyword, expected), "{line}");
        }
    }
}
