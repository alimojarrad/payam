//! The Docker containers of a server, as a list in a tab below the panes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::{gio, glib, pango};
use payam_core::{Container, ContainerAction, ContainerState, Error};
use tokio::runtime::Handle;

use crate::location::{Context, Login, in_background};
use crate::pane::{describe, icon_button};
use crate::prompts::choose;
use crate::terminals::Program;

const LOADING: &str = "loading";
const LIST: &str = "list";
const EMPTY: &str = "empty";
const FAILED: &str = "failed";

const CANCEL: &str = "cancel";
const DELETE: &str = "delete";
/// Seconds that a message is shown.
const MESSAGE_TIME: u32 = 2;

/// What a row shows.
#[derive(Clone, PartialEq)]
struct Row {
    container: Container,
    /// What is being done to it.
    change: Option<ContainerAction>,
}

pub struct ContainersView {
    pub widget: adw::ToastOverlay,
    /// Pressed to connect again after a failure.
    pub retry: gtk::Button,
    runtime: Handle,
    login: Arc<Login>,
    open: Box<dyn Fn(Program)>,
    pages: gtk::Stack,
    failure: adw::StatusPage,
    summary: gtk::Label,
    show_stopped: gtk::CheckButton,
    refresh: gtk::Button,
    rows: gio::ListStore,
    /// Also those that are not shown.
    containers: RefCell<Vec<Container>>,
    /// What is being done, by the identifier of the container.
    changes: RefCell<HashMap<String, ContainerAction>>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
    has_failed: Cell<bool>,
}

impl ContainersView {
    /// Calls `open` for programs that need a terminal.
    pub fn new(context: &Context, login: Arc<Login>, open: impl Fn(Program) + 'static) -> Rc<Self> {
        let summary = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["dim-label", "numeric"])
            .build();
        let show_stopped = gtk::CheckButton::builder()
            .label("Show Stopped")
            .active(true)
            .build();
        let refresh = icon_button("view-refresh-symbolic", "Refresh (F5)");
        refresh.add_css_class("flat");
        let bar = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        bar.append(&summary);
        bar.append(&show_stopped);
        bar.append(&refresh);

        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let list = gtk::ColumnView::new(Some(gtk::NoSelection::new(Some(rows.clone()))));
        list.update_property(&[gtk::accessible::Property::Label("Containers")]);
        list.add_css_class("data-table");
        for column in [
            text_column("Name", 200, true, |container| {
                (container.name.clone(), container.name.clone())
            }),
            text_column("Image", 200, false, |container| {
                (container.image.clone(), container.image.clone())
            }),
            column("Status", 240, fill_status),
            text_column("Ports", 160, false, |container| {
                (short_ports(&container.ports), container.ports.clone())
            }),
            column("", 170, fill_actions),
        ] {
            list.append_column(&column);
        }
        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();
        let list_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list_page.append(&bar);
        list_page.append(&scroller);

        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(32)
            .height_request(32)
            .build();
        let again = gtk::Button::builder()
            .label("Refresh")
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let empty = adw::StatusPage::builder()
            .title("No Containers")
            .css_classes(["compact"])
            .child(&again)
            .build();
        let retry = gtk::Button::builder()
            .label("Try Again")
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let failure = adw::StatusPage::builder()
            .title("Containers Unavailable")
            .css_classes(["compact"])
            .child(&retry)
            .build();
        let pages = gtk::Stack::new();
        pages.add_named(&spinner, Some(LOADING));
        pages.add_named(&list_page, Some(LIST));
        pages.add_named(&empty, Some(EMPTY));
        pages.add_named(&failure, Some(FAILED));
        let widget = adw::ToastOverlay::new();
        widget.set_child(Some(&pages));

        let this = Rc::new(Self {
            widget,
            retry,
            runtime: context.runtime.clone(),
            login,
            open: Box::new(open),
            pages,
            failure,
            summary,
            show_stopped,
            refresh,
            rows,
            containers: RefCell::default(),
            changes: RefCell::default(),
            task: RefCell::default(),
            has_failed: Cell::new(false),
        });
        for button in [&this.refresh, &again] {
            let weak = Rc::downgrade(&this);
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.refresh();
                }
            });
        }
        let weak = Rc::downgrade(&this);
        this.show_stopped.connect_toggled(move |_| {
            if let Some(this) = weak.upgrade() {
                this.fill();
            }
        });
        // At the start, and when the user returns from another tab.
        let weak = Rc::downgrade(&this);
        this.widget.connect_map(move |_| {
            if let Some(this) = weak.upgrade().filter(|this| !this.has_failed()) {
                this.refresh();
            }
        });
        this.add_actions();
        this
    }

    /// What the buttons and menus in the rows do.
    fn add_actions(self: &Rc<Self>) {
        let actions = gio::SimpleActionGroup::new();
        let add = |name, run: fn(&Rc<Self>, Container)| {
            let weak = Rc::downgrade(self);
            let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            action.connect_activate(move |_, id| {
                let id = id.and_then(|id| id.str());
                if let (Some(this), Some(id)) = (weak.upgrade(), id) {
                    let found = this
                        .containers
                        .borrow()
                        .iter()
                        .find(|c| c.id() == id)
                        .cloned();
                    if let Some(container) = found {
                        run(&this, container);
                    }
                }
            });
            actions.add_action(&action);
        };
        add("start", |this, c| this.change(c, ContainerAction::Start));
        add("resume", |this, c| this.change(c, ContainerAction::Resume));
        add("stop", |this, c| this.change(c, ContainerAction::Stop));
        add("restart", |this, c| {
            this.change(c, ContainerAction::Restart)
        });
        add("delete", Self::ask_to_delete);
        add("logs", |this, c| (this.open)(Program::ContainerLogs(c)));
        add("shell", |this, c| (this.open)(Program::ContainerShell(c)));
        self.widget.insert_action_group("container", Some(&actions));

        let keys = gtk::ShortcutController::new();
        let weak = Rc::downgrade(self);
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("F5"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(this) = weak.upgrade().filter(|this| !this.has_failed()) {
                    this.refresh();
                }
                glib::Propagation::Stop
            })),
        ));
        self.widget.add_controller(keys);
    }

    pub fn has_failed(&self) -> bool {
        self.has_failed.get()
    }

    pub fn fail(&self, error: &Error) {
        self.has_failed.set(true);
        let mut text = describe(error);
        if let Error::DockerNotAllowed { .. } = error {
            text.push_str(
                ". An administrator can add the user to the “docker” group, which gives it \
                 full control over the server. Afterwards, close all tabs and panes of this \
                 server and connect again.",
            );
        }
        self.failure
            .set_description(Some(&glib::markup_escape_text(&text)));
        self.retry.set_sensitive(true);
        self.pages.set_visible_child_name(FAILED);
    }

    /// Asks the server for the containers, in place of an earlier question.
    pub fn refresh(self: &Rc<Self>) {
        let login = self.login.clone();
        let list = async move { login.connection().containers().await };
        let list = in_background(&self.runtime, list);
        self.refresh.set_sensitive(false);
        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let result = list.await;
            let Some(this) = weak.upgrade() else { return };
            this.refresh.set_sensitive(true);
            match result {
                Ok(containers) => {
                    this.containers.replace(containers);
                    this.fill();
                }
                Err(error) => this.fail(&error),
            }
        });
        if let Some(old) = self.task.replace(Some(task)) {
            old.abort();
        }
    }

    fn fill(&self) {
        let containers = self.containers.borrow();
        let changes = self.changes.borrow();
        let show_stopped = self.show_stopped.is_active();
        let rows: Vec<Row> = containers
            .iter()
            .map(|container| Row {
                container: container.clone(),
                change: changes.get(container.id()).copied(),
            })
            .filter(|row| {
                show_stopped
                    || row.change.is_some()
                    || row.container.state != ContainerState::Stopped
            })
            .collect();
        // Only what is different, so that menus and the focus elsewhere stay.
        for (position, row) in (0..).zip(&rows) {
            let old = self.rows.item(position);
            let old = old.and_downcast::<glib::BoxedAnyObject>();
            if old.is_none_or(|old| *old.borrow::<Row>() != *row) {
                let removed = u32::from(position < self.rows.n_items());
                let new = glib::BoxedAnyObject::new(row.clone());
                self.rows.splice(position, removed, &[new]);
            }
        }
        let extra = self.rows.n_items() - rows.len() as u32;
        self.rows
            .splice(rows.len() as u32, extra, &[] as &[glib::Object]);

        let running = containers.iter().filter(|c| c.state.is_running()).count();
        self.summary
            .set_label(&format!("{running} of {} running", containers.len()));
        if self.has_failed() {
            return;
        }
        self.pages.set_visible_child_name(match containers.len() {
            0 => EMPTY,
            _ => LIST,
        });
    }

    fn change(self: &Rc<Self>, container: Container, action: ContainerAction) {
        let id = container.id().to_owned();
        if self.changes.borrow().contains_key(&id) {
            return;
        }
        self.changes.borrow_mut().insert(id.clone(), action);
        self.fill();
        // Continues when the tab is closed, so that nothing is left half done.
        let this = self.clone();
        glib::spawn_future_local(async move {
            let (login, name) = (this.login.clone(), container.name.clone());
            let change = async move {
                login
                    .connection()
                    .change_container(&container, action)
                    .await
            };
            let result = in_background(&this.runtime, change).await;
            this.changes.borrow_mut().remove(&id);
            this.fill();
            let is_open = this.widget.root().is_some();
            if is_open && !this.has_failed() {
                this.refresh();
            }
            let (verb, done) = match action {
                ContainerAction::Start => ("Start", "Started"),
                ContainerAction::Resume => ("Resume", "Resumed"),
                ContainerAction::Stop => ("Stop", "Stopped"),
                ContainerAction::Restart => ("Restart", "Restarted"),
                ContainerAction::Delete => ("Delete", "Deleted"),
            };
            match result {
                Ok(()) => {
                    let message = glib::markup_escape_text(&format!("{done} {name}"));
                    let toast = adw::Toast::builder().title(message).timeout(MESSAGE_TIME);
                    this.widget.add_toast(toast.build());
                }
                Err(error) if is_open => {
                    let heading = format!("Could Not {verb} “{name}”");
                    let reason = match &error {
                        Error::Docker { reason, .. } => reason.clone(),
                        error => describe(error),
                    };
                    let dialog = adw::AlertDialog::new(Some(&heading), Some(&reason));
                    dialog.add_response(CANCEL, "Close");
                    dialog.set_close_response(CANCEL);
                    choose(dialog, &this.widget).await;
                }
                Err(_) => {}
            }
        });
    }

    fn ask_to_delete(self: &Rc<Self>, container: Container) {
        let mut text = "Data stored only inside the container is lost. \
                        Its image and named volumes are kept."
            .to_owned();
        if container.state != ContainerState::Stopped {
            text.push_str("\n\nIt is still in use and will be stopped first.");
        }
        let heading = format!("Delete “{}” from {}?", container.name, self.login.host());
        let dialog = adw::AlertDialog::new(Some(&heading), Some(&text));
        dialog.add_responses(&[(CANCEL, "Cancel"), (DELETE, "Delete")]);
        dialog.set_response_appearance(DELETE, adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some(CANCEL));
        dialog.set_close_response(CANCEL);
        let this = self.clone();
        glib::spawn_future_local(async move {
            if choose(dialog, &this.widget).await == DELETE {
                this.change(container, ContainerAction::Delete);
            }
        });
    }
}

impl Drop for ContainersView {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// A column with a box in each cell, which `fill` puts something in.
fn column(title: &str, width: i32, fill: fn(&gtk::Box, &Row)) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        item.set_child(Some(&gtk::Box::new(gtk::Orientation::Horizontal, 6)));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        let cell = item.child().and_downcast::<gtk::Box>();
        let row = item.item().and_downcast::<glib::BoxedAnyObject>();
        if let (Some(cell), Some(row)) = (cell, row) {
            while let Some(child) = cell.first_child() {
                cell.remove(&child);
            }
            fill(&cell, &row.borrow::<Row>());
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_fixed_width(width);
    column
}

/// `text` returns what is shown, and the full text for the tooltip.
fn text_column(
    title: &str,
    width: i32,
    is_main: bool,
    text: fn(&Container) -> (String, String),
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        let label = gtk::Label::builder()
            .xalign(0.0)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        if !is_main {
            label.add_css_class("dim-label");
        }
        item.set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
        let label = item.child().and_downcast::<gtk::Label>();
        let row = item.item().and_downcast::<glib::BoxedAnyObject>();
        if let (Some(label), Some(row)) = (label, row) {
            let (short, full) = text(&row.borrow::<Row>().container);
            label.set_label(&short);
            label.set_tooltip_text(
                Some(&full)
                    .filter(|full| !full.is_empty())
                    .map(|x| x.as_str()),
            );
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_fixed_width(width);
    column.set_expand(is_main);
    column
}

fn fill_status(cell: &gtk::Box, row: &Row) {
    let text = match row.change {
        Some(ContainerAction::Start) => "Starting…",
        Some(ContainerAction::Resume) => "Resuming…",
        Some(ContainerAction::Stop) => "Stopping…",
        Some(ContainerAction::Restart) => "Restarting…",
        Some(ContainerAction::Delete) => "Deleting…",
        None => &row.container.status,
    };
    if row.change.is_some() {
        cell.append(&gtk::Spinner::builder().spinning(true).build());
    } else {
        let color = match row.container.state {
            ContainerState::Running => "success",
            ContainerState::Unhealthy | ContainerState::Restarting => "warning",
            ContainerState::Paused | ContainerState::Stopped => "dim-label",
        };
        let dot = gtk::Label::builder()
            .label("●")
            .css_classes(["container-dot", color])
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        cell.append(&dot);
    }
    let label = gtk::Label::builder()
        .label(text)
        .tooltip_text(text)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    cell.append(&label);
}

fn fill_actions(cell: &gtk::Box, row: &Row) {
    let container = &row.container;
    let target = container.id().to_variant();
    let is_idle = row.change.is_none();
    let button = |icon, tooltip: &str, action: &str, is_enabled: bool| {
        let button = icon_button(icon, tooltip);
        button.add_css_class("flat");
        if is_enabled {
            button.set_action_target_value(Some(&target));
            button.set_action_name(Some(action));
        } else {
            // An action would enable it again.
            button.set_sensitive(false);
        }
        cell.append(&button);
    };
    let (start, stop) = (
        "media-playback-start-symbolic",
        "media-playback-stop-symbolic",
    );
    match container.state {
        ContainerState::Stopped => button(start, "Start", "container.start", is_idle),
        ContainerState::Paused => button(start, "Resume", "container.resume", is_idle),
        _ => button(stop, "Stop", "container.stop", is_idle),
    }
    // There is nothing to restart in the others.
    let can_restart = is_idle && container.state != ContainerState::Stopped;
    button(
        "view-refresh-symbolic",
        "Restart",
        "container.restart",
        can_restart,
    );
    button(
        "format-justify-left-symbolic",
        "Show Logs",
        "container.logs",
        true,
    );

    let menu = gio::Menu::new();
    let add = |label, action| {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(action), Some(&target));
        menu.append_item(&item);
    };
    if container.state.is_running() {
        add("Open Shell", "container.shell");
    }
    add("Delete…", "container.delete");
    let more = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("More")
        .menu_model(&menu)
        .css_classes(["flat"])
        .build();
    cell.append(&more);

    more.set_sensitive(is_idle);
}

/// Turns "0.0.0.0:8080->80/tcp, [::]:8080->80/tcp, 5432/tcp" into
/// "8080 → 80, 5432 (internal)".
fn short_ports(ports: &str) -> String {
    let mut found: Vec<String> = Vec::new();
    let ports = || ports.split(", ").filter(|port| !port.is_empty());
    // The ones that can be reached from outside matter more.
    let published = ports().filter(|port| port.contains("->"));
    let internal = ports().filter(|port| !port.contains("->"));
    for port in published.chain(internal) {
        let text = match port.split_once("->") {
            Some((outside, inside)) => {
                let outside = outside.rsplit_once(':').map_or(outside, |(_, port)| port);
                let inside = inside.strip_suffix("/tcp").unwrap_or(inside);
                match inside.strip_prefix(outside) {
                    // The rest is another protocol, if anything.
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => inside.to_owned(),
                    _ => format!("{outside} → {inside}"),
                }
            }
            None => format!("{} (internal)", port.strip_suffix("/tcp").unwrap_or(port)),
        };
        if !found.contains(&text) {
            found.push(text);
        }
    }
    found.join(", ")
}

#[cfg(test)]
mod tests {
    use super::short_ports;

    #[test]
    fn ports_are_short() {
        assert_eq!(short_ports(""), "");
        assert_eq!(
            short_ports("5432/tcp, 0.0.0.0:8080->80/tcp, [::]:8080->80/tcp"),
            "8080 → 80, 5432 (internal)"
        );
        assert_eq!(
            short_ports("127.0.0.1:443->443/tcp, 0.0.0.0:443->443/udp, :::80->8080/tcp"),
            "443, 443/udp, 80 → 8080"
        );
        assert_eq!(short_ports("0.0.0.0:80-81->80-81/tcp"), "80-81");
    }
}
