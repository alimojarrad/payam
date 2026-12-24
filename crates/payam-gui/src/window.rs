use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use chrono::{DateTime, Local};
use gtk::{gio, glib};
use payam_core::{ConnectOptions, Connection, Entry, Error, FileKind, PromptHandler, SftpSession};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::prompts;

const CONNECT: &str = "connect";
const CONNECTING: &str = "connecting";
const BROWSE: &str = "browse";

/// An open login. Fields are dropped in order, so the session goes first.
struct Session {
    sftp: SftpSession,
    _connection: Connection,
}

struct Window {
    runtime: Handle,
    ssh_config: Option<PathBuf>,

    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    pages: gtk::Stack,
    folder_buttons: [gtk::Widget; 3],
    disconnect: gtk::Button,
    host: adw::EntryRow,
    connect: gtk::Button,
    failure: gtk::Label,
    path: gtk::Entry,
    up: gtk::Button,
    busy: gtk::Spinner,
    rows: gio::ListStore,
    list: gtk::ColumnView,
    empty: gtk::Label,

    session: RefCell<Option<Arc<Session>>>,
    folder: RefCell<PathBuf>,
    entries: RefCell<Vec<Entry>>,
    show_hidden: Cell<bool>,
    /// The login or listing under way. A new one replaces it.
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

pub fn open(
    app: &adw::Application,
    runtime: Handle,
    ssh_config: Option<PathBuf>,
    host: Option<&str>,
) {
    let window = Window::build(app, runtime, ssh_config);
    window.window.present();
    if let Some(host) = host {
        window.host.set_text(host);
        window.log_in();
    }
}

impl Window {
    fn build(app: &adw::Application, runtime: Handle, ssh_config: Option<PathBuf>) -> Rc<Self> {
        let title = adw::WindowTitle::new("Payam", "");
        let up = icon_button("go-up-symbolic", "Parent Folder (Alt+Up)");
        let refresh = icon_button("view-refresh-symbolic", "Refresh (F5)");
        let hidden = gtk::ToggleButton::builder()
            .icon_name("view-reveal-symbolic")
            .tooltip_text("Show Hidden Files (Ctrl+H)")
            .build();
        let disconnect = gtk::Button::builder()
            .label("Disconnect")
            .visible(false)
            .build();
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        header.pack_start(&up);
        header.pack_start(&refresh);
        header.pack_start(&hidden);
        header.pack_end(&disconnect);

        let (connect_page, host, connect, failure) = connect_page();
        let (connecting_page, cancel) = connecting_page();
        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let list = file_list(&rows);
        let path = gtk::Entry::builder().hexpand(true).build();
        path.update_property(&[gtk::accessible::Property::Label("Folder")]);
        let busy = gtk::Spinner::new();
        busy.set_spinning(true);
        busy.set_visible(false);
        let empty = gtk::Label::builder()
            .label("This folder is empty")
            .css_classes(["dim-label"])
            .can_target(false)
            .visible(false)
            .build();
        let browse_page = browse_page(&path, &busy, &list, &empty);

        let pages = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        pages.add_named(&connect_page, Some(CONNECT));
        pages.add_named(&connecting_page, Some(CONNECTING));
        pages.add_named(&browse_page, Some(BROWSE));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&pages));
        let content = adw::ToolbarView::new();
        content.add_top_bar(&header);
        content.set_content(Some(&toasts));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Payam")
            .default_width(800)
            .default_height(600)
            .content(&content)
            .build();

        let this = Rc::new(Self {
            runtime,
            ssh_config,
            window,
            title,
            toasts,
            pages,
            folder_buttons: [
                up.clone().upcast(),
                refresh.clone().upcast(),
                hidden.clone().upcast(),
            ],
            disconnect: disconnect.clone(),
            host,
            connect,
            failure,
            path,
            up: up.clone(),
            busy,
            rows,
            list,
            empty,
            session: RefCell::default(),
            folder: RefCell::default(),
            entries: RefCell::default(),
            show_hidden: Cell::new(false),
            task: RefCell::default(),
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
        on_click(&cancel, |this| this.log_out());
        on_click(&disconnect, |this| this.log_out());
        on_click(&up, Self::go_up);
        on_click(&refresh, |this| {
            let folder = this.folder.borrow().clone();
            this.go_to(folder);
        });

        let weak = Rc::downgrade(&this);
        hidden.connect_toggled(move |button| {
            if let Some(this) = weak.upgrade() {
                this.show_hidden.set(button.is_active());
                this.fill_list();
            }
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
            ("<Alt>Up", up.upcast_ref()),
            ("F5", refresh.upcast_ref()),
            ("<Control>h", hidden.upcast_ref()),
        ]);
        // The window holds the last strong reference to its own state.
        let state = this.clone();
        this.window.connect_close_request(move |_| {
            state.log_out();
            glib::Propagation::Proceed
        });

        this.show_page(CONNECT);
        this
    }

    /// Keys that press a button or, for the path, start editing. They only
    /// work while a folder is shown.
    fn add_shortcuts(&self, shortcuts: &[(&str, &gtk::Widget)]) {
        let controller = gtk::ShortcutController::new();
        controller.set_scope(gtk::ShortcutScope::Managed);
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
        self.window.add_controller(controller);
    }

    fn show_page(&self, page: &str) {
        self.pages.set_visible_child_name(page);
        for button in &self.folder_buttons {
            button.set_visible(page == BROWSE);
        }
        self.disconnect.set_visible(page == BROWSE);
        if page == CONNECT {
            self.host.grab_focus();
        }
    }

    /// Runs `work` in place of whatever is still under way.
    fn start(&self, work: impl Future<Output = ()> + 'static) {
        let task = glib::spawn_future_local(work);
        if let Some(old) = self.task.replace(Some(task)) {
            old.abort();
        }
    }

    /// Runs `work` on the other threads. Dropping the result cancels it.
    fn in_background<T, F>(&self, work: F) -> impl Future<Output = T> + use<T, F>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        // Not started before it is awaited, which would escape the guard.
        let runtime = self.runtime.clone();
        async move {
            let task = runtime.spawn(work);
            let _guard = AbortOnDrop(task.abort_handle());
            task.await.expect("background work does not panic")
        }
    }

    fn log_in(self: &Rc<Self>) {
        let host = self.host.text().trim().to_owned();
        if host.is_empty() {
            return;
        }
        self.failure.set_visible(false);
        self.title.set_subtitle(&host);
        self.show_page(CONNECTING);

        let this = self.clone();
        self.start(async move {
            match this.connect_to(&host).await {
                Ok((session, home)) => {
                    this.session.replace(Some(Arc::new(session)));
                    this.show_page(BROWSE);
                    this.list.grab_focus();
                    this.go_to(home);
                }
                Err(error) => {
                    this.log_out();
                    if !matches!(error, Error::Cancelled) {
                        this.failure.set_label(&describe(&error));
                        this.failure.set_visible(true);
                    }
                }
            }
        });
    }

    async fn connect_to(&self, host: &str) -> Result<(Session, PathBuf), Error> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let options = ConnectOptions {
            config_file: self.ssh_config.clone(),
            prompt_handler: Some(PromptHandler {
                helper: std::env::current_exe().map_err(Error::SshNotRunnable)?,
                prompts: sender,
            }),
        };
        let prompts = prompts::show_all(self.window.clone(), host.to_owned(), receiver);
        let host = host.to_owned();
        let login = self.in_background(async move {
            let connection = Connection::open(&host, options).await?;
            let sftp = connection.sftp().await?;
            let home = sftp.full_path(Path::new(".")).await?;
            let session = Session {
                sftp,
                _connection: connection,
            };
            Ok((session, home))
        });
        tokio::pin!(login);
        tokio::select! {
            result = &mut login => result,
            // The questions are over, but the login may not be.
            () = prompts => login.await,
        }
    }

    /// Ends the login or the attempt to log in.
    fn log_out(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(session) = self.session.take() {
            // Closing waits for ssh, so it must not happen on this thread.
            self.runtime.spawn_blocking(move || drop(session));
        }
        self.entries.take();
        self.rows.remove_all();
        self.title.set_subtitle("");
        self.show_page(CONNECT);
    }

    fn go_up(self: &Rc<Self>) {
        let parent = self.folder.borrow().parent().map(Path::to_owned);
        if let Some(parent) = parent {
            self.go_to(parent);
        }
    }

    fn go_to_typed_path(self: &Rc<Self>) {
        let typed = self.path.text();
        let current = self.folder.borrow().clone();
        // Names that are not valid text only survive if they are not typed.
        if *typed == *current.to_string_lossy() {
            return self.go_to(current);
        }
        let target = match typed.starts_with('~') {
            true => PathBuf::from(typed),
            false => current.join(typed),
        };
        self.go_to(target);
    }

    fn go_to(self: &Rc<Self>, folder: PathBuf) {
        let Some(session) = self.session.borrow().clone() else {
            return;
        };
        self.busy.set_visible(true);
        let this = self.clone();
        self.start(async move {
            let listing = this.in_background(async move {
                let folder = session.sftp.full_path(&folder).await?;
                let mut entries = session.sftp.list(&folder).await?;
                // Creating the sort keys once keeps large folders quick.
                entries.sort_by_cached_key(sort_key);
                Ok((folder, entries))
            });
            match listing.await {
                Ok((folder, entries)) => this.show_folder(folder, entries),
                Err(error) => this.report(&error),
            }
            this.busy.set_visible(false);
        });
    }

    fn show_folder(&self, folder: PathBuf, entries: Vec<Entry>) {
        self.path.set_text(&folder.to_string_lossy());
        self.up.set_sensitive(folder.parent().is_some());
        self.folder.replace(folder);
        self.entries.replace(entries);
        self.fill_list();
        if self.rows.n_items() > 0 {
            self.list
                .scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        }
    }

    /// Shows an error without leaving the current folder.
    fn report(&self, error: &Error) {
        self.path.set_text(&self.folder.borrow().to_string_lossy());
        let toast = adw::Toast::builder()
            .title(describe(error))
            .use_markup(false)
            .build();
        self.toasts.add_toast(toast);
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
            FileKind::Directory => self.go_to(path),
            FileKind::Symlink => self.open_link(path),
            FileKind::File | FileKind::Other => {}
        }
    }

    /// Only the server knows whether a link points to a folder.
    fn open_link(self: &Rc<Self>, path: PathBuf) {
        let Some(session) = self.session.borrow().clone() else {
            return;
        };
        let this = self.clone();
        self.start(async move {
            let link = path.clone();
            let check = this.in_background(async move { session.sftp.is_folder(&link).await });
            match check.await {
                Ok(true) => this.go_to(path),
                Ok(false) => {}
                Err(error) => this.report(&error),
            }
        });
    }

    fn fill_list(&self) {
        let entries = self.entries.borrow();
        let rows: Vec<_> = entries
            .iter()
            .filter(|entry| self.show_hidden.get() || !entry.is_hidden())
            .map(|entry| glib::BoxedAnyObject::new(entry.clone()))
            .collect();
        self.empty.set_label(match entries.len() {
            0 => "This folder is empty",
            _ => "This folder only has hidden files",
        });
        self.empty.set_visible(rows.is_empty());
        self.rows.splice(0, self.rows.n_items(), &rows);
    }
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .build()
}

fn connect_page() -> (gtk::Widget, adw::EntryRow, gtk::Button, gtk::Label) {
    let host = adw::EntryRow::builder()
        .title("Host")
        .input_hints(gtk::InputHints::NO_SPELLCHECK)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&host);
    let connect = gtk::Button::builder()
        .label("Connect")
        .halign(gtk::Align::Center)
        .sensitive(false)
        .css_classes(["pill", "suggested-action"])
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
    content.append(&connect);
    let page = adw::StatusPage::builder()
        .icon_name("network-server-symbolic")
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
    (page.upcast(), host, connect, failure)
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

fn browse_page(
    path: &gtk::Entry,
    busy: &gtk::Spinner,
    list: &gtk::ColumnView,
    empty: &gtk::Label,
) -> gtk::Widget {
    let bar = gtk::Box::builder()
        .spacing(6)
        .margin_start(6)
        .margin_end(6)
        .margin_bottom(6)
        .build();
    bar.append(path);
    bar.append(busy);
    let scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(list)
        .build();
    let content = gtk::Overlay::builder().child(&scroller).build();
    content.add_overlay(empty);
    let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    page.append(&bar);
    page.append(&content);
    page.upcast()
}

fn file_list(rows: &gio::ListStore) -> gtk::ColumnView {
    let list = gtk::ColumnView::builder()
        .model(&gtk::SingleSelection::new(Some(rows.clone())))
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Files")]);
    let name = column("Name", true, |entry| {
        entry.name.to_string_lossy().into_owned()
    });
    name.set_expand(true);
    list.append_column(&name);
    list.append_column(&column("Size", false, |entry| match entry.kind {
        FileKind::File => entry
            .size
            .map_or(String::new(), |size| glib::format_size(size).into()),
        _ => String::new(),
    }));
    list.append_column(&column("Modified", false, |entry| {
        entry.modified.map_or(String::new(), |time| {
            DateTime::<Local>::from(time)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
    }));
    list
}

fn column(title: &str, with_icon: bool, text: fn(&Entry) -> String) -> gtk::ColumnViewColumn {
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
            icon.set_icon_name(Some(match entry.kind {
                FileKind::Directory => "folder-symbolic",
                FileKind::Symlink => "emblem-symbolic-link",
                FileKind::File | FileKind::Other => "text-x-generic-symbolic",
            }));
        }
    });
    gtk::ColumnViewColumn::new(Some(title), Some(factory))
}

fn list_item(item: &glib::Object) -> &gtk::ListItem {
    item.downcast_ref().expect("column views use list items")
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
fn describe(error: &Error) -> String {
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
