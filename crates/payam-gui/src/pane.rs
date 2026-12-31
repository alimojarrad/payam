//! One half of the window: chooses a location and browses its folders.

mod changes;
mod drag;
mod edit_host;
mod hosts;
mod search;

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::prelude::*;
use chrono::{DateTime, Local};
use gtk::{gio, glib};
use payam_core::{Entry, Error, FileKind};

pub use self::drag::Dropped;
use self::hosts::Hosts;
use self::search::{Search, simplify};
use crate::location::{Context, Location, Remote};

const CHOOSE: &str = "choose";
const CONNECTING: &str = "connecting";
const BROWSE: &str = "browse";
/// The side buttons of a mouse that go back and forward in other apps.
const BACK_BUTTON: u32 = 8;
const FORWARD_BUTTON: u32 = 9;

type DropHandler = Box<dyn Fn(Dropped)>;

pub struct Pane {
    context: Rc<Context>,

    pub widget: adw::ToastOverlay,
    pages: gtk::Stack,
    host: adw::EntryRow,
    /// What the last login was for, also if it failed.
    last_host: RefCell<String>,
    hosts: Hosts,
    connect: gtk::Button,
    failure: gtk::Label,
    name: gtk::Label,
    leave: gtk::Button,
    /// Pressed to open a terminal. Only shown for servers.
    pub terminal: gtk::Button,
    /// Pressed to show how busy the server is. Only shown for servers.
    pub resources: gtk::Button,
    /// Only shown for servers that have Docker.
    pub docker: gtk::Button,
    path: gtk::Entry,
    up: gtk::Button,
    /// Pressed to copy the selected file to the other pane.
    pub copy: gtk::Button,
    busy: gtk::Spinner,
    rows: gio::ListStore,
    selection: gtk::SingleSelection,
    list: gtk::ColumnView,
    empty: gtk::Label,
    search: Search,

    /// `None` until one is chosen.
    location: RefCell<Option<Location>>,
    folder: RefCell<PathBuf>,
    /// The folders that were left for their parents, to go forward to.
    left: RefCell<Vec<PathBuf>>,
    /// Everything in the folder, also what is hidden or does not match the
    /// search, with the names to search in. Kept to be quick while typing.
    entries: RefCell<Vec<(glib::BoxedAnyObject, String)>>,
    show_hidden: Cell<bool>,
    /// The login or listing under way. A new one replaces it.
    task: RefCell<Option<glib::JoinHandle<()>>>,
    loading: Cell<bool>,
    /// Offers to connect again, while the connection is lost.
    lost: RefCell<Option<adw::Toast>>,
    /// Whether files are being renamed, deleted and so on.
    changing: Cell<bool>,
    other: RefCell<Weak<Pane>>,
    /// Whether something from this pane is being dragged.
    dragging: Cell<bool>,
    on_drop: RefCell<Option<DropHandler>>,
}

impl Pane {
    /// `copy_icon` points to the other pane.
    pub fn new(context: Rc<Context>, copy_icon: &str) -> Rc<Self> {
        let hosts = Hosts::new();
        let (choose_page, host, connect, this_computer, failure) =
            choose_page(&hosts.widget, &context.settings.timeout);
        let (connecting_page, cancel) = connecting_page();

        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        let busy = gtk::Spinner::builder()
            .spinning(true)
            .visible(false)
            .build();
        let leave = icon_button("network-server-symbolic", "");
        let terminal = icon_button("utilities-terminal-symbolic", "Open Terminal (F4)");
        let resources = icon_button("payam-resources-symbolic", "System Resources (F7)");
        let docker = icon_button("payam-docker-symbolic", "Docker Containers (F6)");
        let copy = icon_button(copy_icon, "Copy to the Other Pane (Ctrl+Enter)");
        let up = icon_button(
            "go-up-symbolic",
            "Parent Folder (Alt+Up, or Back Button of the Mouse)",
        );
        let refresh = icon_button("view-refresh-symbolic", "Refresh (F5)");
        let menu = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Change Files")
            .menu_model(&changes::menu())
            .build();
        let path = gtk::Entry::builder().hexpand(true).build();
        path.update_property(&[gtk::accessible::Property::Label("Folder")]);

        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(rows.clone()));
        let list = file_list(&selection);
        let empty = gtk::Label::builder()
            .css_classes(["dim-label"])
            .can_target(false)
            .visible(false)
            .build();
        let search = Search::new();
        let top = bar(&[
            name.upcast_ref(),
            busy.upcast_ref(),
            menu.upcast_ref(),
            docker.upcast_ref(),
            resources.upcast_ref(),
            terminal.upcast_ref(),
            leave.upcast_ref(),
        ]);
        let bottom = bar(&[
            up.upcast_ref(),
            refresh.upcast_ref(),
            path.upcast_ref(),
            search.button.upcast_ref(),
            copy.upcast_ref(),
        ]);
        let browse_page = browse_page(&[&top, &bottom], &search.bar, &list, &empty);

        let pages = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        pages.add_named(&choose_page, Some(CHOOSE));
        pages.add_named(&connecting_page, Some(CONNECTING));
        pages.add_named(&browse_page, Some(BROWSE));
        let widget = adw::ToastOverlay::new();
        widget.set_child(Some(&pages));

        let this = Rc::new(Self {
            context,
            widget,
            pages,
            host,
            last_host: RefCell::default(),
            hosts,
            connect,
            failure,
            name,
            leave,
            terminal,
            resources,
            docker,
            path,
            up,
            copy,
            busy,
            rows,
            selection,
            list,
            empty,
            search,
            location: RefCell::default(),
            folder: RefCell::default(),
            left: RefCell::default(),
            entries: RefCell::default(),
            show_hidden: Cell::new(false),
            task: RefCell::default(),
            loading: Cell::new(false),
            lost: RefCell::default(),
            changing: Cell::new(false),
            other: RefCell::default(),
            dragging: Cell::new(false),
            on_drop: RefCell::default(),
        });

        let on_click = |button: &gtk::Button, action: fn(&Rc<Self>)| {
            let this = Rc::downgrade(&this);
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    action(&this);
                }
            });
        };
        on_click(&this.connect, Self::log_in);
        on_click(&this_computer, Self::open_this_computer);
        on_click(&cancel, |this| this.leave());
        on_click(&this.leave, |this| this.leave());
        on_click(&this.up, Self::go_up);
        on_click(&refresh, |this| {
            this.refresh(None);
        });

        let weak = Rc::downgrade(&this);
        this.host.connect_entry_activated(move |_| {
            if let Some(this) = weak.upgrade() {
                this.log_in();
            }
        });
        let connect = this.connect.clone();
        this.host.connect_changed(move |host| {
            connect.set_sensitive(!host.text().trim().is_empty());
        });
        let weak = Rc::downgrade(&this);
        this.path.connect_activate(move |_| {
            if let Some(this) = weak.upgrade() {
                this.go_to_typed_path();
            }
        });
        let weak = Rc::downgrade(&this);
        this.list.connect_activate(move |_, position| {
            if let Some(this) = weak.upgrade() {
                this.open_row(position);
            }
        });
        this.add_shortcuts(&[
            ("<Control>l", this.path.upcast_ref()),
            ("<Alt>Up", this.up.upcast_ref()),
            ("F5", refresh.upcast_ref()),
            ("F4", this.terminal.upcast_ref()),
            ("F6", this.docker.upcast_ref()),
            ("F7", this.resources.upcast_ref()),
            ("<Control>Return", this.copy.upcast_ref()),
            ("<Control>KP_Enter", this.copy.upcast_ref()),
        ]);
        this.add_mouse_button(BACK_BUTTON, Self::go_up);
        this.add_mouse_button(FORWARD_BUTTON, Self::go_forward);
        this.add_actions();
        this.add_columns();
        this.add_search();
        this.add_hosts();
        drag::add_to_page(&this, &browse_page);
        this
    }

    /// Works anywhere in the pane while a folder is shown.
    fn add_mouse_button(self: &Rc<Self>, button: u32, action: fn(&Rc<Self>)) {
        let click = gtk::GestureClick::builder()
            .button(button)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |_, _, _, _| {
            if let Some(this) = weak.upgrade().filter(|this| this.list.is_mapped()) {
                action(&this);
            }
        });
        self.widget.add_controller(click);
    }

    /// Keys that press a button or, for the path, start editing. They work
    /// while the focus is in this pane and a folder is shown.
    fn add_shortcuts(&self, shortcuts: &[(&str, &gtk::Widget)]) {
        let controller = gtk::ShortcutController::new();
        // Before the file list, which would treat Ctrl+Enter as Enter.
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        for (keys, widget) in shortcuts {
            let widget = widget.downgrade();
            let action = gtk::CallbackAction::new(move |_, _| {
                let widget = widget.upgrade().filter(|widget| widget.is_mapped());
                let Some(widget) = widget else {
                    return glib::Propagation::Proceed;
                };
                match widget.is::<gtk::Entry>() {
                    true => widget.grab_focus(),
                    false => widget.activate(),
                };
                glib::Propagation::Stop
            });
            let trigger = gtk::ShortcutTrigger::parse_string(keys);
            controller.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
        }
        self.widget.add_controller(controller);
    }

    pub fn set_other(&self, other: &Rc<Self>) {
        self.other.replace(Rc::downgrade(other));
    }

    /// Called when files were dropped on this pane.
    pub fn connect_drop(&self, action: impl Fn(Dropped) + 'static) {
        self.on_drop.replace(Some(Box::new(action)));
    }

    pub fn is_changing(&self) -> bool {
        self.changing.get()
    }

    pub fn has_focus(&self) -> bool {
        let focus = self.widget.root().and_then(|root| root.focus());
        focus.is_some_and(|focus| focus.is_ancestor(&self.widget))
    }

    fn set_loading(&self, loading: bool) {
        self.loading.set(loading);
        self.update_busy();
    }

    fn update_busy(&self) {
        self.busy
            .set_visible(self.loading.get() || self.changing.get());
    }

    /// Moves the focus here, unless the user is busy in the other pane.
    fn focus(&self, widget: &impl IsA<gtk::Widget>) {
        let focus = self.widget.root().and_then(|root| root.focus());
        let elsewhere = |focus: gtk::Widget| focus.is_mapped() && !focus.is_ancestor(&self.widget);
        if !focus.is_some_and(elsewhere) {
            widget.grab_focus();
        }
    }

    /// Runs `work` in place of whatever is still under way.
    fn start(&self, work: impl Future<Output = ()> + 'static) {
        let task = glib::spawn_future_local(work);
        if let Some(old) = self.task.replace(Some(task)) {
            old.abort();
        }
    }

    pub fn open_this_computer(self: &Rc<Self>) {
        self.show_location(Location::Local, glib::home_dir());
    }

    fn show_location(self: &Rc<Self>, location: Location, folder: PathBuf) {
        self.name.set_label(location.name());
        let (icon, tooltip) = match location {
            Location::Local => ("network-server-symbolic", "Connect to a Server"),
            Location::Remote(_) => ("media-eject-symbolic", "Disconnect"),
        };
        let is_remote = matches!(location, Location::Remote(_));
        self.terminal.set_visible(is_remote);
        self.resources.set_visible(is_remote);
        self.docker.set_visible(false);
        if let Location::Remote(remote) = &location {
            self.look_for_docker(remote);
        }
        self.leave.set_icon_name(icon);
        self.leave.set_tooltip_text(Some(tooltip));
        self.path.set_text(&folder.to_string_lossy());
        self.folder.replace(folder.clone());
        self.left.take();
        self.location.replace(Some(location));
        self.pages.set_visible_child_name(BROWSE);
        self.focus(&self.list);
        self.go_to(folder, None);
    }

    /// Shows the button for containers once it is known to be useful.
    fn look_for_docker(self: &Rc<Self>, remote: &Arc<Remote>) {
        let login = remote.login.clone();
        let search = async move { login.connection().has_docker().await };
        let search = self.context.in_background(search);
        let (weak, remote) = (Rc::downgrade(self), Arc::downgrade(remote));
        glib::spawn_future_local(async move {
            let found = search.await;
            let Some(this) = weak.upgrade() else { return };
            // The pane may show something else by now.
            let is_shown = matches!(
                &*this.location.borrow(),
                Some(Location::Remote(shown)) if Arc::as_ptr(shown) == remote.as_ptr()
            );
            if is_shown {
                this.docker.set_visible(found);
            }
        });
    }

    pub fn connect_to(self: &Rc<Self>, host: &str) {
        self.host.set_text(host);
        self.log_in();
    }

    fn log_in(self: &Rc<Self>) {
        let host = self.host.text().trim().to_owned();
        if host.is_empty() {
            return;
        }
        self.last_host.replace(host.clone());
        self.filter_hosts();
        self.failure.set_visible(false);
        self.pages.set_visible_child_name(CONNECTING);

        let this = self.clone();
        self.start(async move {
            match this.context.connect(&host, &this.widget).await {
                Ok((remote, home)) => {
                    let location = Location::Remote(remote);
                    let folder = this.last_folder(&host, &location).await;
                    this.show_location(location, folder.unwrap_or(home));
                }
                Err(error) => {
                    this.leave();
                    if !matches!(error, Error::Cancelled) {
                        this.failure.set_label(&describe(&error));
                        this.failure.set_visible(true);
                    }
                }
            }
        });
    }

    /// The folder that was last open on a host, if it is still there.
    async fn last_folder(&self, host: &str, location: &Location) -> Option<PathBuf> {
        let folder = self.context.folders.last(host)?;
        let (location, path) = (location.clone(), folder.clone());
        let check = async move { location.is_folder(&path).await };
        let exists = self.context.in_background(check).await;
        exists.unwrap_or(false).then_some(folder)
    }

    /// Leaves the location, or stops connecting, to choose another one.
    fn leave(&self) {
        self.close();
        self.pages.set_visible_child_name(CHOOSE);
        self.focus(&self.host);
    }

    /// Stops all work and closes the session.
    pub fn close(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.set_loading(false);
        self.hide_lost();
        self.location.take();
        self.entries.take();
        self.search.close();
        self.rows.remove_all();
    }

    fn go_up(self: &Rc<Self>) {
        let parent = self.folder.borrow().parent().map(Path::to_owned);
        if let Some(parent) = parent {
            self.go_to(parent, None);
        }
    }

    /// Returns to the folder that was open before going up.
    fn go_forward(self: &Rc<Self>) {
        let folder = self.left.borrow().last().cloned();
        if let Some(folder) = folder {
            self.go_to(folder, None);
        }
    }

    fn go_to_typed_path(self: &Rc<Self>) {
        let typed = self.path.text();
        let current = self.folder.borrow().clone();
        // Names that are not valid text only survive if they are not typed.
        if *typed == *current.to_string_lossy() {
            return self.go_to(current, None);
        }
        let is_local = matches!(*self.location.borrow(), Some(Location::Local));
        let target = match Path::new(&typed).strip_prefix("~") {
            Ok(rest) if is_local => glib::home_dir().join(rest),
            // Servers know their own home folders.
            _ if !is_local && typed.starts_with('~') => PathBuf::from(typed),
            _ => current.join(typed),
        };
        self.go_to(target, None);
    }

    /// Reads the folder again. Selects `select`, or else keeps the selection.
    fn refresh(self: &Rc<Self>, select: Option<OsString>) {
        let folder = self.folder.borrow().clone();
        let select = select.or_else(|| Some(self.selected()?.name));
        self.go_to(folder, select);
    }

    /// Shows a folder and selects the file called `select`, if it is there.
    fn go_to(self: &Rc<Self>, folder: PathBuf, select: Option<OsString>) {
        let Some(location) = self.location.borrow().clone() else {
            return;
        };
        self.set_loading(true);
        let this = self.clone();
        self.start(async move {
            let (wanted, wanted_file) = (folder.clone(), select.clone());
            let listing = this.context.in_background(async move {
                let folder = location.full_path(&folder).await?;
                let mut entries = location.list(&folder).await?;
                // Creating the sort keys once keeps large folders quick.
                entries.sort_by_cached_key(sort_key);
                let with_name = |entry: Entry| {
                    let name = simplify(&entry.name.to_string_lossy());
                    (entry, name)
                };
                let entries: Vec<_> = entries.into_iter().map(with_name).collect();
                Ok::<_, Error>((folder, entries))
            });
            match listing.await {
                Ok((folder, entries)) => {
                    this.hide_lost();
                    this.show_folder(folder, entries, select.as_deref());
                }
                Err(error) if error.is_connection_lost() => {
                    this.report_lost(&describe(&error), wanted, wanted_file);
                }
                Err(error) => this.report(&error),
            }
            this.set_loading(false);
        });
    }

    fn show_folder(&self, folder: PathBuf, entries: Vec<(Entry, String)>, select: Option<&OsStr>) {
        self.path.set_text(&folder.to_string_lossy());
        self.up.set_sensitive(folder.parent().is_some());
        let old_folder = self.folder.replace(folder);
        let entries = entries.into_iter();
        let entries = entries.map(|(entry, name)| (glib::BoxedAnyObject::new(entry), name));
        self.entries.replace(entries.collect());
        if old_folder != *self.folder.borrow() {
            let mut left = self.left.borrow_mut();
            remember_folder(&mut left, &old_folder, &self.folder.borrow());
            drop(left);
            self.search.close();
            if let Some(Location::Remote(remote)) = &*self.location.borrow() {
                let folders = &self.context.folders;
                folders.remember(remote.login.host(), &self.folder.borrow());
            }
        }
        // If the selected file is gone, its neighbour takes its place.
        let fallback = match old_folder == *self.folder.borrow() {
            true => self.selection.selected(),
            false => 0,
        };
        let focus = self.list.root().and_then(|root| root.focus());
        let had_focus = focus.is_some_and(|focus| focus.is_ancestor(&self.list));
        self.fill_list();
        let selected = select.and_then(|name| self.find_row(|entry| entry.name == name));
        if let Some(last) = self.rows.n_items().checked_sub(1) {
            let position = selected.unwrap_or(fallback).min(last);
            let mut flags = gtk::ListScrollFlags::SELECT;
            if had_focus {
                flags |= gtk::ListScrollFlags::FOCUS;
            }
            self.list.scroll_to(position, None, flags, None);
        }
    }

    fn find_row(&self, matches: impl Fn(&Entry) -> bool) -> Option<u32> {
        (0..self.rows.n_items()).find(|position| {
            let row = self.rows.item(*position);
            let row = row.and_downcast::<glib::BoxedAnyObject>();
            row.is_some_and(|row| matches(&row.borrow::<Entry>()))
        })
    }

    /// Goes on with a new session, if this pane shows the same server. The old
    /// one may have been lost.
    pub fn renew(&self, new: &Location) {
        if let Some(location) = &mut *self.location.borrow_mut() {
            if location.is_same_as(new) {
                *location = new.clone();
            }
        }
    }

    /// Where this pane is, if it shows a folder.
    pub fn place(&self) -> Option<(Location, PathBuf)> {
        let location = self.location.borrow().clone()?;
        Some((location, self.folder.borrow().clone()))
    }

    pub fn selected(&self) -> Option<Entry> {
        let row = self.selection.selected_item();
        let row = row.and_downcast::<glib::BoxedAnyObject>()?;
        let entry = row.borrow::<Entry>().clone();
        Some(entry)
    }

    /// Shows changes made to `folder`, if it is open here.
    pub fn refresh_if_showing(
        self: &Rc<Self>,
        location: &Location,
        folder: &Path,
        select: Option<OsString>,
    ) {
        let Some((here, open)) = self.place() else {
            return;
        };
        // Don't replace a folder change that the user is waiting for.
        if !self.loading.get() && here.is_same_as(location) && open == folder {
            self.refresh(select);
        }
    }

    /// Shows an error without leaving the current folder.
    fn report(&self, error: &Error) {
        self.path.set_text(&self.folder.borrow().to_string_lossy());
        self.tell(&describe(error));
    }

    /// Offers to connect again and go on to `folder`.
    fn report_lost(self: &Rc<Self>, message: &str, folder: PathBuf, select: Option<OsString>) {
        self.path.set_text(&self.folder.borrow().to_string_lossy());
        let toast = adw::Toast::builder()
            .title(message)
            .use_markup(false)
            .button_label("Reconnect")
            .timeout(0)
            .build();
        let weak = Rc::downgrade(self);
        toast.connect_button_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.reconnect(folder.clone(), select.clone());
            }
        });
        self.hide_lost();
        self.lost.replace(Some(toast.clone()));
        self.widget.add_toast(toast);
    }

    fn hide_lost(&self) {
        // Not borrowed any more when the toast reacts.
        let toast = self.lost.take();
        if let Some(toast) = toast {
            toast.dismiss();
        }
    }

    /// Logs in again if needed, and goes on where the connection was lost.
    fn reconnect(self: &Rc<Self>, folder: PathBuf, select: Option<OsString>) {
        let host = match &*self.location.borrow() {
            Some(Location::Remote(remote)) => remote.login.host().to_owned(),
            _ => return,
        };
        self.set_loading(true);
        let this = self.clone();
        self.start(async move {
            let opened = this.context.connect(&host, &this.widget).await;
            this.set_loading(false);
            match opened {
                Ok((remote, _)) => {
                    this.renew(&Location::Remote(remote));
                    this.go_to(folder, select);
                }
                Err(error) => {
                    let message = match error {
                        Error::Cancelled => "Not connected".to_owned(),
                        error => describe(&error),
                    };
                    this.report_lost(&message, folder, select);
                }
            }
        });
    }

    pub fn tell(&self, message: &str) {
        let toast = adw::Toast::builder()
            .title(message)
            .use_markup(false)
            .build();
        self.widget.add_toast(toast);
    }

    pub fn set_show_hidden(&self, show: bool) {
        self.show_hidden.set(show);
        self.fill_list();
    }

    fn open_row(self: &Rc<Self>, position: u32) {
        let row = self.rows.item(position);
        let Some(row) = row.and_downcast::<glib::BoxedAnyObject>() else {
            return;
        };
        let (kind, path) = {
            let entry = row.borrow::<Entry>();
            (entry.kind, self.folder.borrow().join(&entry.name))
        };
        match kind {
            FileKind::Directory => self.go_to(path, None),
            FileKind::Symlink => self.open_link(path),
            FileKind::File | FileKind::Other => {}
        }
    }

    /// Links have to be followed to know whether they point to a folder.
    fn open_link(self: &Rc<Self>, path: PathBuf) {
        let Some(location) = self.location.borrow().clone() else {
            return;
        };
        self.set_loading(true);
        let this = self.clone();
        self.start(async move {
            let link = path.clone();
            let check = async move { location.is_folder(&link).await };
            let result = this.context.in_background(check).await;
            this.set_loading(false);
            match result {
                Ok(true) => this.go_to(path, None),
                Ok(false) => {}
                Err(error) if error.is_connection_lost() => {
                    let folder = this.folder.borrow().clone();
                    let link = path.file_name().map(ToOwned::to_owned);
                    this.report_lost(&describe(&error), folder, link);
                }
                Err(error) => this.report(&error),
            }
        });
    }

    fn add_columns(self: &Rc<Self>) {
        let pane = Rc::downgrade(self);
        let name = column(&pane, "Name", true, |entry| {
            entry.name.to_string_lossy().into_owned()
        });
        name.set_expand(true);
        self.list.append_column(&name);
        self.list
            .append_column(&column(&pane, "Size", false, |entry| match entry.kind {
                FileKind::File => entry
                    .size
                    .map_or(String::new(), |size| glib::format_size(size).into()),
                _ => String::new(),
            }));
        self.list
            .append_column(&column(&pane, "Modified", false, |entry| {
                entry.modified.map_or(String::new(), |time| {
                    DateTime::<Local>::from(time)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
            }));
    }

    /// Shows what is not hidden and matches the search. Returns the position
    /// of the best match.
    fn fill_list(&self) -> Option<u32> {
        let entries = self.entries.borrow();
        let query = self.search.query();
        let show_hidden = self.show_hidden.get();
        let mut best = None;
        let mut rows = Vec::new();
        for (row, name) in &*entries {
            if !show_hidden && row.borrow::<Entry>().is_hidden() {
                continue;
            }
            if let Some(query) = &query {
                if !name.contains(query) {
                    continue;
                }
                // More likely to be meant than a match further inside.
                if best.is_none() && name.starts_with(query) {
                    best = Some(rows.len() as u32);
                }
            }
            rows.push(row.clone());
        }
        self.empty.set_label(match entries.len() {
            0 => "This folder is empty",
            _ if query.is_some() => "Nothing found in this folder",
            _ => "This folder only has hidden files",
        });
        self.empty.set_visible(rows.is_empty());
        self.rows.splice(0, self.rows.n_items(), &rows);
        best.or((query.is_some() && !rows.is_empty()).then_some(0))
    }
}

pub fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .build()
}

fn choose_page(
    hosts: &adw::PreferencesGroup,
    timeout: &gtk::Adjustment,
) -> (
    gtk::Widget,
    adw::EntryRow,
    gtk::Button,
    gtk::Button,
    gtk::Label,
) {
    let host = adw::EntryRow::builder()
        .title("Host")
        .input_hints(gtk::InputHints::NO_SPELLCHECK)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&host);
    let timeout = adw::SpinRow::builder()
        .title("Timeout in Seconds")
        .subtitle("Unless set in your SSH configuration")
        .adjustment(timeout)
        .build();
    group.add(&timeout);
    let connect = gtk::Button::builder()
        .label("Connect")
        .sensitive(false)
        .css_classes(["pill", "suggested-action"])
        .build();
    let this_computer = gtk::Button::builder()
        .label("Browse This Computer")
        .css_classes(["pill"])
        .build();
    let failure = gtk::Label::builder()
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .visible(false)
        .css_classes(["error"])
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 24);
    content.append(&group);
    content.append(&failure);
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    buttons.append(&connect);
    buttons.append(&this_computer);
    content.append(&buttons);
    content.append(hosts);
    let page = adw::StatusPage::builder()
        .css_classes(["compact"])
        .title("Connect to a Server")
        .description("A name from your SSH configuration, or user@host")
        .child(
            &adw::Clamp::builder()
                .maximum_size(420)
                .child(&content)
                .build(),
        )
        .build();
    (page.upcast(), host, connect, this_computer, failure)
}

fn connecting_page() -> (gtk::Widget, gtk::Button) {
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(48)
        .height_request(48)
        .build();
    let cancel = gtk::Button::builder()
        .label("Cancel")
        .css_classes(["pill"])
        .build();
    let page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(24)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    page.append(&spinner);
    page.append(&gtk::Label::new(Some("Connecting…")));
    page.append(&cancel);
    (page.upcast(), cancel)
}

fn bar(widgets: &[&gtk::Widget]) -> gtk::Box {
    let bar = gtk::Box::builder()
        .spacing(6)
        .margin_start(6)
        .margin_end(6)
        .margin_bottom(6)
        .build();
    for widget in widgets {
        bar.append(*widget);
    }
    bar
}

fn browse_page(
    bars: &[&gtk::Box],
    search: &gtk::SearchBar,
    list: &gtk::ColumnView,
    empty: &gtk::Label,
) -> gtk::Widget {
    let scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(list)
        .build();
    let content = gtk::Overlay::builder().child(&scroller).build();
    content.add_overlay(empty);
    let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    page.add_css_class("drop-pane");
    for bar in bars {
        page.append(*bar);
    }
    page.append(search);
    page.append(&content);
    page.upcast()
}

fn file_list(selection: &gtk::SingleSelection) -> gtk::ColumnView {
    let list = gtk::ColumnView::builder().model(selection).build();
    list.update_property(&[gtk::accessible::Property::Label("Files")]);
    list
}

fn column(
    pane: &Weak<Pane>,
    title: &str,
    with_icon: bool,
    text: fn(&Entry) -> String,
) -> gtk::ColumnViewColumn {
    let pane = pane.clone();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let label = gtk::Label::builder()
            .xalign(0.0)
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let cell = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if with_icon {
            cell.append(&gtk::Image::new());
        } else {
            label.add_css_class("dim-label");
            label.add_css_class("numeric");
            label.set_ellipsize(gtk::pango::EllipsizeMode::None);
        }
        cell.append(&label);
        list_item(item).set_child(Some(&cell));
        drag::add_to_cell(&pane, &cell, list_item(item));
        let click = gtk::GestureClick::builder().button(3).build();
        let item = list_item(item).downgrade();
        click.connect_pressed(move |click, _, x, y| {
            let (Some(cell), Some(item)) = (click.widget(), item.upgrade()) else {
                return;
            };
            let point = gtk::graphene::Point::new(x as f32, y as f32);
            let root = cell.root();
            if let Some(point) = root.and_then(|root| cell.compute_point(&root, &point)) {
                let row = (item.position(), f64::from(point.x()), f64::from(point.y()));
                let _ = cell.activate_action("pane.menu", Some(&row.to_variant()));
            }
        });
        cell.add_controller(click);
    });
    factory.connect_bind(move |_, item| {
        let item = list_item(item);
        let row = item.item().and_downcast::<glib::BoxedAnyObject>();
        let row = row.expect("rows are boxed entries");
        let entry = row.borrow::<Entry>();
        let cell = item.child().expect("setup added a child");
        let label = cell.last_child().and_downcast::<gtk::Label>();
        label.expect("setup added a label").set_label(&text(&entry));
        if with_icon {
            let icon = cell.first_child().and_downcast::<gtk::Image>();
            let icon = icon.expect("setup added an icon");
            icon.set_icon_name(Some(icon_name(&entry)));
        }
    });
    gtk::ColumnViewColumn::new(Some(title), Some(factory))
}

fn icon_name(entry: &Entry) -> &'static str {
    match entry.kind {
        FileKind::Directory => "folder-symbolic",
        FileKind::Symlink => "emblem-symbolic-link",
        FileKind::File | FileKind::Other => "text-x-generic-symbolic",
    }
}

fn list_item(item: &glib::Object) -> &gtk::ListItem {
    item.downcast_ref().expect("column views use list items")
}

/// Updates the folders to go forward to, after `old` was left for `new`.
fn remember_folder(left: &mut Vec<PathBuf>, old: &Path, new: &Path) {
    if old.parent() == Some(new) {
        left.push(old.to_owned());
    } else if left.last().is_some_and(|last| last == new) {
        left.pop();
    } else {
        left.clear();
    }
}

/// Folders first, then by name without regard to case.
fn sort_key(entry: &Entry) -> (bool, String, OsString) {
    (
        entry.kind != FileKind::Directory,
        entry.name.to_string_lossy().to_lowercase(),
        entry.name.clone(),
    )
}

/// Puts the reason first, because long messages are cut off at the end.
pub fn describe(error: &Error) -> String {
    match std::error::Error::source(error) {
        Some(reason) => capitalized(&format!("{reason}: {error}")),
        None => capitalized(&error.to_string()),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|first| first.to_uppercase().to_string());
    first.unwrap_or_default() + chars.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn going_forward_retraces_the_way_up() {
        let mut left = Vec::new();
        let mut go = |old: &str, new: &str| {
            remember_folder(&mut left, Path::new(old), Path::new(new));
            left.last().map(|last| last.to_str().unwrap().to_owned())
        };
        assert_eq!(go("/a/b/c", "/a/b").as_deref(), Some("/a/b/c"));
        assert_eq!(go("/a/b", "/a").as_deref(), Some("/a/b"));
        assert_eq!(go("/a", "/a/b").as_deref(), Some("/a/b/c"));
        assert_eq!(go("/a/b", "/a").as_deref(), Some("/a/b"));
        // Somewhere else, so there is no way forward any more.
        assert_eq!(go("/a", "/a/x"), None);
    }
}
