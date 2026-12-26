//! Choices that are remembered until the next start.

use std::path::Path;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use payam_core::DEFAULT_CONNECT_TIMEOUT;

const GROUP: &str = "Connection";
const TIMEOUT: &str = "TimeoutSeconds";
const LONGEST_TIMEOUT_SECS: f64 = 300.0;

pub struct Settings {
    /// Shared by the fields of both panes, so that they always agree.
    pub timeout: gtk::Adjustment,
}

impl Settings {
    pub fn load() -> Self {
        let file = glib::user_config_dir().join("payam/settings.ini");
        let timeout = gtk::Adjustment::new(
            saved_timeout(&file),
            1.0,
            LONGEST_TIMEOUT_SECS,
            1.0,
            10.0,
            0.0,
        );
        timeout.connect_value_changed(move |timeout| {
            if let Err(error) = save(&file, timeout.value() as i32) {
                eprintln!("could not save the settings: {error}");
            }
        });
        Self { timeout }
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout.value() as u64)
    }
}

/// In seconds.
fn saved_timeout(file: &Path) -> f64 {
    let settings = glib::KeyFile::new();
    // There is no file until something is changed.
    let _ = settings.load_from_file(file, glib::KeyFileFlags::NONE);
    settings
        .integer(GROUP, TIMEOUT)
        .map_or(DEFAULT_CONNECT_TIMEOUT.as_secs_f64(), f64::from)
        .clamp(1.0, LONGEST_TIMEOUT_SECS)
}

fn save(file: &Path, timeout: i32) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let settings = glib::KeyFile::new();
    settings.set_integer(GROUP, TIMEOUT, timeout);
    settings.save_to_file(file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("payam/settings.ini");
        assert_eq!(saved_timeout(&file), DEFAULT_CONNECT_TIMEOUT.as_secs_f64());
        save(&file, 25).unwrap();
        assert_eq!(saved_timeout(&file), 25.0);

        // Zero would mean no limit to ssh.
        save(&file, 0).unwrap();
        assert_eq!(saved_timeout(&file), 1.0);
    }
}
