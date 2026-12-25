//! Finds files in the open folder while the user types.

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};

use super::Pane;

pub struct Search {
    pub bar: gtk::SearchBar,
    pub button: gtk::ToggleButton,
    entry: gtk::SearchEntry,
}

impl Search {
    pub fn new() -> Self {
        let entry = gtk::SearchEntry::builder()
            .placeholder_text("Search This Folder")
            .hexpand(true)
            .build();
        let bar = gtk::SearchBar::builder().child(&entry).build();
        bar.connect_entry(&entry);
        let button = gtk::ToggleButton::builder()
            .icon_name("edit-find-symbolic")
            .tooltip_text("Search This Folder (Ctrl+F, or Just Type)")
            .build();
        button
            .bind_property("active", &bar, "search-mode-enabled")
            .bidirectional()
            .build();
        Self { bar, button, entry }
    }

    /// What to look for in simplified names, if anything.
    pub fn query(&self) -> Option<String> {
        let query = simplify(self.entry.text().trim());
        (self.bar.is_search_mode() && !query.is_empty()).then_some(query)
    }

    pub fn close(&self) {
        self.bar.set_search_mode(false);
    }
}

impl Pane {
    pub(super) fn add_search(self: &Rc<Self>) {
        let search = &self.search;
        // Typing in the list starts a search.
        search.bar.set_key_capture_widget(Some(&self.list));

        let weak = Rc::downgrade(self);
        search.entry.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.show_matches();
            }
        });
        let weak = Rc::downgrade(self);
        search.bar.connect_search_mode_enabled_notify(move |bar| {
            let Some(this) = weak.upgrade() else { return };
            if !bar.is_search_mode() && this.has_focus() {
                this.focus_selected();
            }
        });
        let weak = Rc::downgrade(self);
        search.entry.connect_activate(move |_| {
            if let Some(this) = weak.upgrade() {
                // Files can't be opened, but the keys for changing them work
                // in the list.
                this.focus_selected();
                this.open_row(this.selection.selected());
            }
        });

        let keys = gtk::EventControllerKey::new();
        // Before the text field, which would move its cursor.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            let step = match key {
                gdk::Key::Up | gdk::Key::KP_Up => -1,
                gdk::Key::Down | gdk::Key::KP_Down => 1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(this) = weak.upgrade() {
                let position = this.selection.selected().checked_add_signed(step);
                if let Some(position) = position.filter(|p| *p < this.rows.n_items()) {
                    this.select(position);
                }
            }
            glib::Propagation::Stop
        });
        search.entry.add_controller(keys);

        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let this = weak.upgrade().filter(|this| this.list.is_mapped());
            let Some(this) = this else {
                return glib::Propagation::Proceed;
            };
            let search = &this.search;
            let ctrl = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
            match key {
                gdk::Key::f | gdk::Key::F if ctrl => {
                    search.bar.set_search_mode(true);
                    search.entry.grab_focus();
                    search.entry.select_region(0, -1);
                }
                // The text field does this itself, but not the list.
                gdk::Key::Escape if search.bar.is_search_mode() => search.close(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.widget.add_controller(keys);
    }

    /// Updates the list after the search text has changed.
    fn show_matches(&self) {
        let selected = self.selected().map(|entry| entry.name);
        let focus = self.list.root().and_then(|root| root.focus());
        let had_focus = focus.is_some_and(|focus| focus.is_ancestor(&self.list));
        let best = self.fill_list();
        // After the search, stay at what was found.
        let position = best.or_else(|| {
            let selected = selected?;
            self.find_row(|entry| entry.name == selected)
        });
        if let Some(position) = position {
            self.select(position);
        }
        if had_focus {
            self.focus_selected();
        }
    }

    /// Moves the focus to the selected row, not just to the list, because the
    /// arrow keys start at the focus.
    fn focus_selected(&self) {
        self.list.grab_focus();
        let position = self.selection.selected();
        if position < self.rows.n_items() {
            let flags = gtk::ListScrollFlags::FOCUS;
            self.list.scroll_to(position, None, flags, None);
        }
    }

    fn select(&self, position: u32) {
        let flags = gtk::ListScrollFlags::SELECT;
        self.list.scroll_to(position, None, flags, None);
    }
}

/// Without upper case and accents, so that "resume" finds "Résumé" and
/// "istanbul" finds "İstanbul".
pub fn simplify(text: &str) -> String {
    let decomposed = glib::normalize(text, glib::NormalizeMode::Default);
    decomposed
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| if c == 'ı' { 'i' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::simplify;

    #[test]
    fn case_and_accents_do_not_matter() {
        assert_eq!(simplify("Résumé.PDF"), "resume.pdf");
        assert_eq!(simplify("İstanbul IŞIK ığdır"), "istanbul isik igdir");
        assert_eq!(simplify("日本 ñ_1"), "日本 n_1");
    }
}
