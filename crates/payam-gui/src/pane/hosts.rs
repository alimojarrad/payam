//! The hosts from the SSH configuration, to choose one without typing it.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::search::simplify;
use super::{Pane, icon_button};

pub struct Hosts {
    pub widget: adw::PreferencesGroup,
    add: gtk::Button,
    list: gtk::ListBox,
    /// Shown now, each with its name to search in.
    rows: RefCell<Vec<(adw::ActionRow, String)>>,
    names: RefCell<Vec<String>>,
}

impl Hosts {
    pub fn new() -> Self {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let widget = adw::PreferencesGroup::builder()
            .title("From Your SSH Configuration")
            .build();
        let add = icon_button("list-add-symbolic", "Add a Host");
        add.add_css_class("flat");
        widget.set_header_suffix(Some(&add));
        list.set_visible(false);
        widget.add(&list);
        Self {
            widget,
            add,
            list,
            rows: RefCell::default(),
            names: RefCell::default(),
        }
    }

    /// Buttons in the rows send the actions `pane.edit-host` and
    /// `pane.remove-host`.
    fn show(&self, names: Vec<String>) {
        // Keeps the focus where it is if nothing changed.
        if *self.names.borrow() == names {
            return;
        }
        self.list.remove_all();
        let rows = names.iter().map(|name| {
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .activatable(true)
                .build();
            // Not in the builder, which could set it before `use_markup`.
            row.set_title(name);
            for (icon, tooltip, action) in [
                ("document-edit-symbolic", "Edit", "pane.edit-host"),
                ("user-trash-symbolic", "Remove", "pane.remove-host"),
            ] {
                let button = icon_button(icon, &format!("{tooltip} {name}"));
                button.add_css_class("flat");
                button.set_valign(gtk::Align::Center);
                button.set_action_name(Some(action));
                button.set_action_target_value(Some(&name.to_variant()));
                row.add_suffix(&button);
            }
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            self.list.append(&row);
            (row, simplify(name))
        });
        self.rows.replace(rows.collect());
        self.names.replace(names);
    }

    /// Hides the hosts that do not contain `text`.
    fn filter(&self, text: &str) {
        let query = simplify(text.trim());
        let mut any = false;
        for (row, name) in &*self.rows.borrow() {
            let matches = name.contains(&query);
            row.set_visible(matches);
            any |= matches;
        }
        self.list.set_visible(any);
    }
}

impl Pane {
    pub(super) fn add_hosts(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.hosts.list.connect_row_activated(move |_, row| {
            if let (Some(this), Some(row)) = (weak.upgrade(), row.downcast_ref::<adw::ActionRow>())
            {
                this.connect_to(&row.title());
            }
        });
        let weak = Rc::downgrade(self);
        self.hosts.add.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                glib::spawn_future_local(this.add_host());
            }
        });
        let weak = Rc::downgrade(self);
        self.host.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.filter_hosts();
            }
        });
        // Read again each time, because the configuration may have changed.
        let weak = Rc::downgrade(self);
        self.host.connect_map(move |_| {
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                let Some(this) = weak.upgrade() else { return };
                this.show_hosts().await;
            });
        });
    }

    pub(super) async fn show_hosts(&self) {
        let names = self.context.hosts().await;
        self.hosts.show(names);
        self.filter_hosts();
    }

    pub(super) fn filter_hosts(&self) {
        let text = self.host.text();
        // What is left from the last login was not typed to search.
        let is_old = *text.trim() == *self.last_host.borrow();
        self.hosts.filter(if is_old { "" } else { &text });
    }
}
