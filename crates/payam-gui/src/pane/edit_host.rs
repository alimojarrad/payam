//! Adding, changing and removing hosts of the SSH configuration.

use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use payam_core::{HostSettings, Password};

use super::changes::{ACCEPT, question};
use super::{Pane, describe};
use crate::prompts::choose;

impl Pane {
    pub(super) async fn add_host(self: Rc<Self>) {
        let text = "Added to your SSH configuration. The password goes to your keyring.";
        self.edit(None, HostSettings::default(), text).await;
    }

    pub(super) async fn change_host(self: Rc<Self>, name: String) {
        if self.is_in_use(&name) {
            return;
        }
        match self.context.read_host(name.clone()).await {
            Ok((settings, file)) => {
                let text = format!(
                    "Saved in {}. Other options there stay as they are. \
                     The password goes to your keyring.",
                    short(&file)
                );
                self.edit(Some(name), settings, &text).await;
            }
            Err(error) => self.tell(&describe(&error)),
        }
    }

    /// Asks again until the settings are accepted or the user cancels.
    async fn edit(&self, old: Option<String>, mut settings: HostSettings, text: &str) {
        let (heading, accept) = match &old {
            Some(name) => (format!("Edit {name}"), "Save"),
            None => ("Add a Host".to_owned(), "Add"),
        };
        let old_password = match &old {
            Some(name) => self
                .context
                .password(name.clone())
                .await
                .unwrap_or_default(),
            None => Password::default(),
        };
        let mut password = old_password.clone();
        let mut problem = None;
        loop {
            let dialog = question(&heading, problem.as_deref().unwrap_or(text), accept);
            let form = Form::new(&settings, &password, &dialog);
            if choose(dialog, &self.widget).await != ACCEPT {
                return;
            }
            settings = form.settings();
            password = Password::new(form.password.text().into());
            // A login may have started while the dialog was open.
            if old.as_ref().is_some_and(|old| self.is_in_use(old)) {
                return;
            }
            let saved = self.context.save_host(old.clone(), settings.clone()).await;
            match saved {
                Ok(()) => {
                    self.hosts_changed().await;
                    let new = settings.name.trim().to_owned();
                    return self
                        .change_password(old, new, &old_password, password)
                        .await;
                }
                Err(error) => problem = Some(describe(&error)),
            }
        }
    }

    /// Keeps the saved password in step with a host that was changed.
    async fn change_password(
        &self,
        old: Option<String>,
        new: String,
        before: &Password,
        password: Password,
    ) {
        let is_renamed = old.as_ref() != Some(&new);
        if !is_renamed && *before == password {
            return;
        }
        // Also if it is empty: an earlier host of this name may have left one.
        let mut result = self.context.save_password(new, password.clone()).await;
        if let (Some(old), true, true) = (old, is_renamed, result.is_ok()) {
            result = self.context.save_password(old, Password::default()).await;
        }
        // Without a keyring there was nothing to change.
        let nothing_lost = before.is_empty() && password.is_empty();
        if let Err(error) = result.or_else(|error| if nothing_lost { Ok(()) } else { Err(error) }) {
            self.tell(&format!("The host is saved, but not its password: {error}"));
        }
    }

    pub(super) async fn remove_host(self: Rc<Self>, name: String) {
        if self.is_in_use(&name) {
            return;
        }
        let text = format!(
            "“{name}” and its settings will be removed from your SSH configuration, \
             also for other programs. This can't be undone. Nothing changes on the server."
        );
        if !self.confirm("Remove Host?", &text, "Remove").await || self.is_in_use(&name) {
            return;
        }
        match self.context.remove_host(name.clone()).await {
            Ok(()) => {
                self.context.folders.forget(&name);
                // Fails if there is no keyring, and so no password.
                let _ = self.context.save_password(name, Password::default()).await;
            }
            Err(error) => self.tell(&describe(&error)),
        }
        self.hosts_changed().await;
    }

    /// Panes and copies know a server by its name, which has to keep meaning
    /// the same server while they use it.
    fn is_in_use(&self, name: &str) -> bool {
        let in_use = self.context.is_in_use(name);
        if in_use {
            self.tell(&format!(
                "{name} is in use. Disconnect and finish its copies first."
            ));
        }
        in_use
    }

    async fn hosts_changed(&self) {
        self.show_hosts().await;
        let other = self.other.borrow().upgrade();
        if let Some(other) = other {
            other.show_hosts().await;
        }
    }
}

struct Form {
    name: adw::EntryRow,
    address: adw::EntryRow,
    user: adw::EntryRow,
    password: adw::PasswordEntryRow,
    port: adw::EntryRow,
    key_file: adw::EntryRow,
    jump_host: adw::EntryRow,
    timeout: adw::EntryRow,
}

impl Form {
    fn new(settings: &HostSettings, password: &Password, dialog: &adw::AlertDialog) -> Self {
        let group = adw::PreferencesGroup::new();
        let row = |title: &str, value: &str| {
            let row = adw::EntryRow::builder()
                .title(title)
                .text(value)
                .input_hints(gtk::InputHints::NO_SPELLCHECK)
                .activates_default(true)
                .build();
            group.add(&row);
            row
        };
        let form = Self {
            name: row("Name", &settings.name),
            address: row("Address, if Not the Name", &settings.address),
            user: row("User", &settings.user),
            password: {
                let row = adw::PasswordEntryRow::builder()
                    .title("Password")
                    .text(password.reveal())
                    .activates_default(true)
                    .build();
                group.add(&row);
                row
            },
            port: row("Port", &settings.port),
            key_file: row("Key File", &settings.key_file),
            jump_host: row("Jump Host", &settings.jump_host),
            timeout: row("Timeout in Seconds", &settings.timeout),
        };
        dialog.set_extra_child(Some(&group));
        dialog.set_response_appearance(ACCEPT, adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some(ACCEPT));
        dialog.set_response_enabled(ACCEPT, !settings.name.is_empty());
        dialog.set_focus(Some(&form.name));
        let weak = dialog.downgrade();
        form.name.connect_changed(move |name| {
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_enabled(ACCEPT, !name.text().trim().is_empty());
            }
        });
        form
    }

    fn settings(&self) -> HostSettings {
        HostSettings {
            name: self.name.text().into(),
            address: self.address.text().into(),
            user: self.user.text().into(),
            port: self.port.text().into(),
            key_file: self.key_file.text().into(),
            jump_host: self.jump_host.text().into(),
            timeout: self.timeout.text().into(),
        }
    }
}

/// The path with `~` for the home folder.
fn short(file: &Path) -> String {
    match file.strip_prefix(glib::home_dir()) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => file.display().to_string(),
    }
}
