//! Renaming, deleting, creating folders and changing permissions.

use std::cell::Cell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use payam_core::{Entry, Error, FileKind};

use super::{Pane, describe};
use crate::location::Location;
use crate::prompts::choose;

const CANCEL: &str = "cancel";
pub(super) const ACCEPT: &str = "accept";

pub fn menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append(Some("New Folder…"), Some("pane.new-folder"));
    let selected = gio::Menu::new();
    selected.append(Some("Rename…"), Some("pane.rename"));
    selected.append(Some("Permissions…"), Some("pane.permissions"));
    selected.append(Some("Delete…"), Some("pane.delete"));
    menu.append_section(None, &selected);
    menu
}

/// The file or folder a dialog is about, whatever is selected later.
struct Target {
    location: Location,
    folder: PathBuf,
    entry: Entry,
}

impl Target {
    fn path(&self) -> PathBuf {
        self.folder.join(&self.entry.name)
    }

    fn name(&self) -> String {
        self.entry.name.to_string_lossy().into_owned()
    }
}

impl Pane {
    pub(super) fn add_actions(self: &Rc<Self>) {
        let actions = gio::SimpleActionGroup::new();
        let add = |name, start: fn(Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    start(this);
                }
            });
            actions.add_action(&action);
        };
        add("new-folder", |this| {
            glib::spawn_future_local(async move { this.create_folder().await });
        });
        add("rename", |this| {
            glib::spawn_future_local(async move { this.rename().await });
        });
        add("permissions", |this| {
            glib::spawn_future_local(async move { this.change_permissions().await });
        });
        add("delete", |this| {
            glib::spawn_future_local(async move { this.delete().await });
        });

        // Sent by the buttons of a host.
        let add_for_host = |name, start: fn(Rc<Self>, String)| {
            let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, host| {
                let host = host.and_then(|host| host.get::<String>());
                if let (Some(this), Some(host)) = (weak.upgrade(), host) {
                    start(this, host);
                }
            });
            actions.add_action(&action);
        };
        add_for_host("edit-host", |this, host| {
            glib::spawn_future_local(this.change_host(host));
        });
        add_for_host("remove-host", |this, host| {
            glib::spawn_future_local(this.remove_host(host));
        });

        // Sent by a row that was clicked with the right button.
        let kind = glib::VariantTy::new("(udd)").expect("the type is valid");
        let open_menu = gio::SimpleAction::new("menu", Some(kind));
        let weak = Rc::downgrade(self);
        open_menu.connect_activate(move |_, row| {
            let row = row.and_then(|row| row.get::<(u32, f64, f64)>());
            if let (Some(this), Some((position, x, y))) = (weak.upgrade(), row) {
                this.open_menu(position, x, y);
            }
        });
        actions.add_action(&open_menu);
        self.widget.insert_action_group("pane", Some(&actions));

        // Only for the list, because Delete also edits text.
        let keys = gtk::ShortcutController::new();
        for (key, action) in [
            ("F2", "pane.rename"),
            ("Delete", "pane.delete"),
            ("<Control><Shift>n", "pane.new-folder"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(key),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        self.list.add_controller(keys);
    }

    /// `x` and `y` are relative to the window.
    fn open_menu(&self, position: u32, x: f64, y: f64) {
        self.selection.set_selected(position);
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let root = self.list.root();
        let Some(point) = root.and_then(|root| root.compute_point(&self.list, &point)) else {
            return;
        };
        let popover = gtk::PopoverMenu::from_model(Some(&menu()));
        popover.set_parent(&self.list);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            point.x() as i32,
            point.y() as i32,
            1,
            1,
        )));
        popover.connect_closed(|popover| {
            // The chosen action still needs the menu's place in the window.
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
        popover.popup();
    }

    fn target(&self) -> Option<Target> {
        let (location, folder) = self.place()?;
        let Some(entry) = self.selected() else {
            self.tell("Select a file or folder first");
            return None;
        };
        Some(Target {
            location,
            folder,
            entry,
        })
    }

    async fn create_folder(self: Rc<Self>) {
        let Some((location, folder)) = self.place() else {
            return;
        };
        let name = self.ask_for_name("New Folder", "Create", "").await;
        let Some(name) = name else { return };
        let path = folder.join(&name);
        let place = location.clone();
        let work = async move { place.create_folder(&path).await };
        self.change(&location, &folder, Some(name), work).await;
    }

    async fn rename(self: Rc<Self>) {
        let Some(target) = self.target() else { return };
        let old = target.name();
        let new = self.ask_for_name("Rename", "Rename", &old).await;
        let Some(new) = new.filter(|new| *new != *old) else {
            return;
        };
        let (from, to) = (target.path(), target.folder.join(&new));
        let place = target.location.clone();
        let work = async move { place.rename(&from, &to).await };
        self.change(&target.location, &target.folder, Some(new), work)
            .await;
    }

    async fn delete(self: Rc<Self>) {
        let Some(target) = self.target() else { return };
        let name = target.name();
        let is_folder = target.entry.kind == FileKind::Directory;
        if let Location::Local = target.location {
            let text = match is_folder {
                true => format!("“{name}” and everything in it will be moved to the trash."),
                false => format!("“{name}” will be moved to the trash."),
            };
            if !self.confirm("Move to Trash?", &text, "Move to Trash").await {
                return;
            }
            let trashed = gio::File::for_path(target.path())
                .trash_future(glib::Priority::DEFAULT)
                .await;
            match trashed {
                Ok(()) => return self.folder_changed(&target.location, &target.folder, None),
                Err(e) if e.matches(gio::IOErrorEnum::NotSupported) => {}
                Err(e) => return self.tell(&format!("{name} was not deleted: {}", e.message())),
            }
        }
        let mut text = match is_folder {
            true => format!("“{name}” and everything in it will be deleted"),
            false => format!("“{name}” will be deleted"),
        };
        text += &match target.location {
            Location::Local => ". This drive has no trash, so this can't be undone.".to_owned(),
            Location::Remote(_) => {
                let host = target.location.name();
                format!(" from {host}. This can't be undone.")
            }
        };
        if !self.confirm("Delete Permanently?", &text, "Delete").await {
            return;
        }
        let (place, path) = (target.location.clone(), target.path());
        let work = async move { place.delete(&path).await };
        self.change(&target.location, &target.folder, None, work)
            .await;
    }

    async fn change_permissions(self: Rc<Self>) {
        let Some(target) = self.target() else { return };
        if target.entry.kind == FileKind::Symlink {
            return self.tell("A link has no permissions of its own");
        }
        let Some(old) = target.entry.mode else {
            return self.tell("The server does not say what the permissions are");
        };
        let mode = Rc::new(Cell::new(old));
        let grid = permissions_grid(&mode);
        let mut text = format!("“{}”", target.name());
        if target.entry.kind == FileKind::Directory {
            text += "\n\nFiles inside the folder keep their permissions.";
        }
        let dialog = question("Permissions", &text, "Apply");
        dialog.set_response_appearance(ACCEPT, adw::ResponseAppearance::Suggested);
        dialog.set_extra_child(Some(&grid));
        if choose(dialog, &self.widget).await != ACCEPT || mode.get() == old {
            return;
        }
        let (place, path, mode) = (target.location.clone(), target.path(), mode.get());
        let work = async move { place.set_mode(&path, mode).await };
        self.change(&target.location, &target.folder, None, work)
            .await;
    }

    /// Makes a change that browsing elsewhere does not cancel, then updates
    /// the panes that show the folder.
    async fn change(
        self: &Rc<Self>,
        location: &Location,
        folder: &Path,
        select: Option<OsString>,
        work: impl Future<Output = Result<(), Error>> + Send + 'static,
    ) {
        if self.changing.replace(true) {
            return self.tell("Wait until the current change is finished");
        }
        self.update_busy();
        let result = self.context.in_background(work).await;
        self.changing.set(false);
        self.update_busy();
        if let Err(error) = &result {
            self.tell(&describe(error));
        }
        // A failure can still have changed something, such as half a folder.
        self.folder_changed(location, folder, select.filter(|_| result.is_ok()));
    }

    /// Updates this pane, and the other one if it shows the same folder.
    fn folder_changed(
        self: &Rc<Self>,
        location: &Location,
        folder: &Path,
        select: Option<OsString>,
    ) {
        self.refresh_if_showing(location, folder, select);
        if let Some(other) = self.other.borrow().upgrade() {
            other.refresh_if_showing(location, folder, None);
        }
    }

    pub(super) async fn confirm(&self, heading: &str, text: &str, accept: &str) -> bool {
        let dialog = question(heading, text, accept);
        dialog.set_response_appearance(ACCEPT, adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some(CANCEL));
        choose(dialog, &self.widget).await == ACCEPT
    }

    async fn ask_for_name(&self, heading: &str, accept: &str, old: &str) -> Option<OsString> {
        let entry = gtk::Entry::builder()
            .text(old)
            .activates_default(true)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label("Name")]);
        let dialog = question(heading, "", accept);
        dialog.set_response_appearance(ACCEPT, adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some(ACCEPT));
        dialog.set_response_enabled(ACCEPT, is_valid_name(old));
        dialog.set_extra_child(Some(&entry));
        dialog.set_focus(Some(&entry));
        let weak = dialog.downgrade();
        entry.connect_changed(move |entry| {
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_enabled(ACCEPT, is_valid_name(&entry.text()));
            }
        });
        let accepted = choose(dialog, &self.widget).await == ACCEPT;
        accepted.then(|| entry.text().as_str().into())
    }
}

pub(super) fn question(heading: &str, text: &str, accept: &str) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(heading), Some(text));
    dialog.add_responses(&[(CANCEL, "Cancel"), (ACCEPT, accept)]);
    dialog.set_close_response(CANCEL);
    dialog
}

fn is_valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// Check boxes that change `mode`. Other bits, such as setuid, stay as they are.
fn permissions_grid(mode: &Rc<Cell<u32>>) -> gtk::Grid {
    let grid = gtk::Grid::builder()
        .row_spacing(6)
        .column_spacing(18)
        .halign(gtk::Align::Center)
        .build();
    let octal = gtk::Label::builder()
        .css_classes(["dim-label", "numeric"])
        .label(format!("{:04o}", mode.get()))
        .build();
    let rights = ["Read", "Write", "Execute"];
    for (column, right) in (1..).zip(rights) {
        grid.attach(&gtk::Label::new(Some(right)), column, 0, 1, 1);
    }
    for (row, who) in (0..).zip(["Owner", "Group", "Others"]) {
        let label = gtk::Label::builder().label(who).xalign(0.0).build();
        grid.attach(&label, 0, row + 1, 1, 1);
        for (column, right) in (0..).zip(rights) {
            let bit = 0o400 >> (row * 3 + column);
            let check = gtk::CheckButton::builder()
                .active(mode.get() & bit != 0)
                .halign(gtk::Align::Center)
                .build();
            let label = format!("{who}: {right}");
            check.update_property(&[gtk::accessible::Property::Label(&label)]);
            let (mode, octal) = (mode.clone(), octal.clone());
            check.connect_toggled(move |_| {
                mode.set(mode.get() ^ bit);
                octal.set_label(&format!("{:04o}", mode.get()));
            });
            grid.attach(&check, column + 1, row + 1, 1, 1);
        }
    }
    grid.attach(&octal, 0, 4, 4, 1);
    grid
}

#[cfg(test)]
mod tests {
    use super::is_valid_name;

    #[test]
    fn names_cannot_be_paths() {
        assert!(is_valid_name("notes.txt") && is_valid_name("..."));
        for name in ["", ".", "..", "a/b", "/"] {
            assert!(!is_valid_name(name), "{name}");
        }
    }
}
