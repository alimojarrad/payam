//! Terminals on servers, how busy those are, and their containers, as tabs below
//! the panes.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use payam_core::{Container, Error};

use vte::prelude::*;

use crate::containers::ContainersView;
use crate::location::{Context, Login};
use crate::pane::describe;
use crate::resources::ResourcesView;

/// Space between lines, as a factor of their height.
const LINE_HEIGHT: f64 = 1.1;
const SCROLLBACK_LINES: i64 = 10_000;
/// What `ssh` returns if it failed itself. Otherwise it returns what the last
/// command in the terminal did.
const SSH_FAILED: i32 = 255;
/// A shell that fails this quickly was probably never there.
const TOO_SHORT: Duration = Duration::from_secs(2);

struct Tab {
    page: adw::TabPage,
    /// Keeps the login open, also after the pane was disconnected.
    login: Arc<Login>,
    /// `None` for terminals.
    panel: Option<Panel>,
}

/// What runs in a terminal.
#[derive(Clone)]
pub enum Program {
    Shell,
    ContainerShell(Container),
    ContainerLogs(Container),
}

impl Program {
    fn command(&self, login: &Login) -> Vec<OsString> {
        let connection = login.connection();
        match self {
            Self::Shell => connection.terminal_command(),
            Self::ContainerShell(container) => connection.container_shell_command(container),
            Self::ContainerLogs(container) => connection.container_logs_command(container),
        }
    }

    fn title(&self, host: &str) -> String {
        match self {
            Self::Shell => host.to_owned(),
            Self::ContainerShell(container) => format!("Shell in {}", container.name),
            Self::ContainerLogs(container) => format!("Logs of {}", container.name),
        }
    }

    /// Why the terminal does nothing anymore.
    fn end(&self, status: ExitStatus) -> &'static str {
        match self {
            _ if status.code() == Some(SSH_FAILED) => "The connection has ended.",
            Self::Shell => "The connection has ended.",
            Self::ContainerShell(_) => "The shell has ended.",
            Self::ContainerLogs(_) => "The logs have ended.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelKind {
    Resources,
    Containers,
}

/// A tab about a server that is not a terminal.
#[derive(Clone)]
enum Panel {
    Resources(Rc<ResourcesView>),
    Containers(Rc<ContainersView>),
}

impl Panel {
    fn kind(&self) -> PanelKind {
        match self {
            Self::Resources(_) => PanelKind::Resources,
            Self::Containers(_) => PanelKind::Containers,
        }
    }

    fn widget(&self) -> &gtk::Widget {
        match self {
            Self::Resources(view) => view.widget.upcast_ref(),
            Self::Containers(view) => view.widget.upcast_ref(),
        }
    }

    /// Pressed to connect again after a failure.
    fn retry(&self) -> &gtk::Button {
        match self {
            Self::Resources(view) => &view.retry,
            Self::Containers(view) => &view.retry,
        }
    }

    fn has_failed(&self) -> bool {
        match self {
            Self::Resources(view) => view.has_failed(),
            Self::Containers(view) => view.has_failed(),
        }
    }

    fn fail(&self, error: &Error) {
        match self {
            Self::Resources(view) => view.fail(error),
            Self::Containers(view) => view.fail(error),
        }
    }
}

pub struct Terminals {
    context: Rc<Context>,
    /// Hidden while there are no tabs.
    pub widget: gtk::Box,
    view: adw::TabView,
    tabs: RefCell<Vec<Tab>>,
}

impl Terminals {
    pub fn new(context: Rc<Context>) -> Rc<Self> {
        let view = adw::TabView::builder().vexpand(true).build();
        // Programs in the terminal need the other ones.
        view.set_shortcuts(
            adw::TabViewShortcuts::CONTROL_TAB | adw::TabViewShortcuts::CONTROL_SHIFT_TAB,
        );
        let bar = adw::TabBar::builder().view(&view).autohide(false).build();
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .visible(false)
            .build();
        widget.append(&bar);
        widget.append(&view);

        let this = Rc::new(Self {
            context,
            widget,
            view,
            tabs: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        this.view.connect_page_detached(move |_, page, _| {
            if let Some(this) = weak.upgrade() {
                this.tabs.borrow_mut().retain(|tab| tab.page != *page);
                this.widget.set_visible(!this.tabs.borrow().is_empty());
            }
        });
        this.view.connect_selected_page_notify(|view| {
            if let Some(page) = view.selected_page() {
                page.child().grab_focus();
            }
        });
        this
    }

    /// The hosts that tabs are open for.
    pub fn hosts(&self) -> Vec<String> {
        let tabs = self.tabs.borrow();
        tabs.iter().map(|tab| tab.login.host().to_owned()).collect()
    }

    pub fn close_all(&self) {
        while self.view.n_pages() > 0 {
            self.view.close_page(&self.view.nth_page(0));
        }
    }

    /// Starts a program on the server, over the open login.
    pub fn open(self: &Rc<Self>, login: Arc<Login>, program: Program) {
        let terminal = vte::Terminal::builder()
            .scrollback_lines(SCROLLBACK_LINES as u32)
            .scroll_on_keystroke(true)
            .cell_height_scale(LINE_HEIGHT)
            .hexpand(true)
            .vexpand(true)
            .build();
        terminal.update_property(&[gtk::accessible::Property::Label("Terminal")]);
        add_clipboard(&terminal);
        follow_color_scheme(&terminal);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&terminal)
            .build();

        let host = login.host().to_owned();
        let command = program.command(&login);
        let page = self.view.append(&scroller);
        page.set_title(&program.title(&host));
        page.set_tooltip(&glib::markup_escape_text(&host));
        self.tabs.borrow_mut().push(Tab {
            page: page.clone(),
            login,
            panel: None,
        });
        self.widget.set_visible(true);
        self.view.set_selected_page(&page);
        terminal.grab_focus();

        // The name of the container says more than what its shell calls itself.
        if matches!(program, Program::Shell) {
            let weak = page.downgrade();
            terminal.connect_window_title_changed(move |terminal| {
                if let Some(page) = weak.upgrade() {
                    let title = terminal.window_title().filter(|title| !title.is_empty());
                    page.set_title(title.as_deref().unwrap_or(&host));
                }
            });
        }

        let started = Instant::now();
        let (view, weak) = (self.view.downgrade(), page.downgrade());
        let this = Rc::downgrade(self);
        terminal.connect_child_exited(move |terminal, status| {
            let (Some(view), Some(page)) = (view.upgrade(), weak.upgrade()) else {
                return;
            };
            let status = ExitStatus::from_raw(status);
            // Logs also end when the container stops, but are still of use.
            let is_shell = !matches!(program, Program::ContainerLogs(_));
            if is_shell && ended_normally(status, started.elapsed()) {
                // Not while the terminal is still busy with this signal.
                glib::idle_add_local_once(move || {
                    if view.page_position(&page) >= 0 {
                        view.close_page(&page);
                    }
                });
            } else {
                // Leaves the reason on screen, which ssh wrote there.
                show_end(terminal, &page, program.end(status));
                if let Some(this) = this.upgrade() {
                    this.offer_to_reconnect(terminal, &page, &program);
                }
            }
        });

        let Some(command) = command
            .iter()
            .map(|part| part.to_str())
            .collect::<Option<Vec<_>>>()
        else {
            return show_end(
                &terminal,
                &page,
                "The path of the SSH configuration file is not valid text.",
            );
        };
        let weak = terminal.downgrade();
        terminal.spawn_async(
            vte::PtyFlags::DEFAULT,
            None,
            &command,
            &[],
            glib::SpawnFlags::SEARCH_PATH,
            || {},
            -1,
            gio::Cancellable::NONE,
            move |result| {
                if let (Err(error), Some(terminal)) = (result, weak.upgrade()) {
                    show_end(&terminal, &page, error.message());
                }
            },
        );
    }
}

impl Terminals {
    /// Shows how busy a server is.
    pub fn open_resources(self: &Rc<Self>, login: Arc<Login>) {
        self.open_panel(login, PanelKind::Resources);
    }

    /// Shows the Docker containers of a server.
    pub fn open_containers(self: &Rc<Self>, login: Arc<Login>) {
        self.open_panel(login, PanelKind::Containers);
    }

    /// Each server needs only one tab of each kind.
    fn open_panel(self: &Rc<Self>, login: Arc<Login>, kind: PanelKind) {
        let open = self.tabs.borrow().iter().find_map(|tab| {
            let panel = tab.panel.clone().filter(|panel| panel.kind() == kind)?;
            (tab.login.host() == login.host()).then(|| (tab.page.clone(), panel))
        });
        match open {
            Some((page, panel)) if panel.has_failed() => self.replace_panel(&page, login, kind),
            Some((page, panel)) => {
                self.view.set_selected_page(&page);
                if let Panel::Containers(view) = panel {
                    view.refresh();
                }
            }
            None => self.add_panel(login, kind),
        }
    }

    fn add_panel(self: &Rc<Self>, login: Arc<Login>, kind: PanelKind) {
        let (panel, name, icon) = match kind {
            PanelKind::Resources => {
                let view = ResourcesView::new(&self.context, &login);
                let icon = "payam-resources-symbolic";
                (Panel::Resources(view), "Resources", icon)
            }
            PanelKind::Containers => {
                let (this, login) = (Rc::downgrade(self), login.clone());
                let view = ContainersView::new(&self.context, login.clone(), move |program| {
                    if let Some(this) = this.upgrade() {
                        this.open(login.clone(), program);
                    }
                });
                let icon = "payam-docker-symbolic";
                (Panel::Containers(view), "Containers", icon)
            }
        };
        let page = self.view.append(panel.widget());
        page.set_title(&format!("{name} on {}", login.host()));
        page.set_icon(Some(&gio::ThemedIcon::new(icon)));
        let (this, weak) = (Rc::downgrade(self), page.downgrade());
        panel.retry().connect_clicked(move |button| {
            if let (Some(this), Some(page)) = (this.upgrade(), weak.upgrade()) {
                button.set_sensitive(false);
                glib::spawn_future_local(this.retry_panel(page));
            }
        });
        self.tabs.borrow_mut().push(Tab {
            page: page.clone(),
            login,
            panel: Some(panel),
        });
        self.widget.set_visible(true);
        self.view.set_selected_page(&page);
    }

    /// Puts a new tab in the place of one that has failed.
    fn replace_panel(self: &Rc<Self>, page: &adw::TabPage, login: Arc<Login>, kind: PanelKind) {
        let position = self.view.page_position(page);
        self.add_panel(login, kind);
        self.view.close_page(page);
        if let Some(new) = self.view.selected_page() {
            self.view.reorder_page(&new, position);
        }
    }

    /// Logs in again if that is needed.
    async fn retry_panel(self: Rc<Self>, page: adw::TabPage) {
        let Some(host) = self.host_of(&page) else {
            return;
        };
        let opened = self.context.connect(&host, &self.widget).await;
        // The tab may have been closed in the meantime.
        let panel = self.tabs.borrow().iter().find_map(|tab| {
            let panel = tab.panel.clone()?;
            (tab.page == page).then_some(panel)
        });
        match (opened, panel) {
            (Ok((remote, _)), Some(panel)) => {
                self.replace_panel(&page, remote.login.clone(), panel.kind());
            }
            (Err(error), Some(panel)) => panel.fail(&error),
            (_, None) => {}
        }
    }

    /// Starts the program again when Enter is pressed in a terminal that has
    /// ended.
    fn offer_to_reconnect(
        self: &Rc<Self>,
        terminal: &vte::Terminal,
        page: &adw::TabPage,
        program: &Program,
    ) {
        terminal.feed(match program {
            Program::Shell => b"Press Enter to connect again.\r\n".as_slice(),
            _ => b"Press Enter to try again.\r\n",
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (this, page) = (Rc::downgrade(self), page.downgrade());
        let program = program.clone();
        keys.connect_key_pressed(move |keys, key, _, _| {
            if !matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter) {
                return glib::Propagation::Proceed;
            }
            let terminal = keys.widget().and_downcast::<vte::Terminal>();
            if let (Some(this), Some(terminal), Some(page)) =
                (this.upgrade(), terminal, page.upgrade())
            {
                // Pressing it again must not connect twice.
                let (keys, program) = (keys.clone(), program.clone());
                glib::idle_add_local_once(move || {
                    if keys.widget().is_some() {
                        terminal.remove_controller(&keys);
                        glib::spawn_future_local(this.reconnect(terminal, page, program));
                    }
                });
            }
            glib::Propagation::Stop
        });
        terminal.add_controller(keys);
    }

    /// Replaces a tab that has ended with one on a login that works.
    async fn reconnect(
        self: Rc<Self>,
        terminal: vte::Terminal,
        page: adw::TabPage,
        program: Program,
    ) {
        let Some(host) = self.host_of(&page) else {
            return;
        };
        terminal.feed(b"Connecting...\r\n");
        let opened = self.context.connect(&host, &terminal).await;
        // The tab may have been closed in the meantime.
        if self.host_of(&page).is_none() {
            return;
        }
        match opened {
            Ok((remote, _)) => {
                let position = self.view.page_position(&page);
                self.open(remote.login.clone(), program);
                self.view.close_page(&page);
                if let Some(new) = self.view.selected_page() {
                    self.view.reorder_page(&new, position);
                }
            }
            Err(error) => {
                let reason = describe(&error).replace('\n', "\r\n");
                terminal.feed(format!("{reason}\r\n").as_bytes());
                self.offer_to_reconnect(&terminal, &page, &program);
            }
        }
    }

    /// `None` if the tab was closed.
    fn host_of(&self, page: &adw::TabPage) -> Option<String> {
        let tabs = self.tabs.borrow();
        let tab = tabs.iter().find(|tab| tab.page == *page)?;
        Some(tab.login.host().to_owned())
    }
}

/// Whether the user ended the shell, rather than something going wrong.
fn ended_normally(status: ExitStatus, after: Duration) -> bool {
    match status.code() {
        Some(0) => true,
        Some(SSH_FAILED) | None => false,
        Some(_) => after >= TOO_SHORT,
    }
}

fn show_end(terminal: &vte::Terminal, page: &adw::TabPage, reason: &str) {
    terminal.feed(format!("\r\n\x1b[0;1m{reason}\x1b[0m\r\n").as_bytes());
    terminal.set_input_enabled(false);
    page.set_icon(Some(&gio::ThemedIcon::new("network-offline-symbolic")));
}

/// The text, the background, and the 16 colors that programs choose from.
struct Colors {
    text: &'static str,
    background: &'static str,
    palette: [&'static str; 16],
}

/// Dark enough to read on white, also where programs ask for bright colors.
const LIGHT: Colors = Colors {
    text: "#2e2e33",
    background: "#ffffff",
    palette: [
        "#241f31", "#c01c28", "#1b7f4f", "#8f5f00", "#1a5fb4", "#813d9c", "#0b7285", "#6f6e73",
        "#5e5c64", "#d32f3a", "#1f8a58", "#a06a00", "#1c71d8", "#9141ac", "#0c7f96", "#3d3846",
    ],
};

const DARK: Colors = Colors {
    text: "#deddda",
    background: "#1d1d20",
    palette: [
        "#3d3846", "#ed4a52", "#2ec27e", "#e5b80b", "#4a90e8", "#b765d3", "#2ab8d4", "#c0bfbc",
        "#7a7880", "#ff6b72", "#57e389", "#f8e45c", "#78b4ff", "#d58be0", "#6fdcf5", "#f6f5f4",
    ],
};

/// Uses light or dark colors like the rest of the window, also when that changes.
fn follow_color_scheme(terminal: &vte::Terminal) {
    let style = adw::StyleManager::default();
    set_colors(terminal, style.is_dark());
    let weak = terminal.downgrade();
    let handler = style.connect_dark_notify(move |style| {
        if let Some(terminal) = weak.upgrade() {
            set_colors(&terminal, style.is_dark());
        }
    });
    let handler = Cell::new(Some(handler));
    terminal.connect_destroy(move |_| {
        if let Some(handler) = handler.take() {
            style.disconnect(handler);
        }
    });
}

fn set_colors(terminal: &vte::Terminal, dark: bool) {
    let colors = if dark { &DARK } else { &LIGHT };
    let parse = |color: &str| gdk::RGBA::parse(color).expect("the color is valid");
    let palette = colors.palette.map(parse);
    terminal.set_colors(
        Some(&parse(colors.text)),
        Some(&parse(colors.background)),
        &palette.each_ref(),
    );
}

/// Copying and pasting, with the keys other terminals use and a menu.
fn add_clipboard(terminal: &vte::Terminal) {
    let actions = gio::SimpleActionGroup::new();
    let add = |name, action: fn(&vte::Terminal)| {
        let weak = terminal.downgrade();
        let entry = gio::SimpleAction::new(name, None);
        entry.connect_activate(move |_, _| {
            if let Some(terminal) = weak.upgrade() {
                action(&terminal);
            }
        });
        actions.add_action(&entry);
    };
    add("copy", |terminal| {
        if terminal.has_selection() {
            terminal.copy_clipboard_format(vte::Format::Text);
        }
    });
    add("paste", |terminal| terminal.paste_clipboard());
    terminal.insert_action_group("terminal", Some(&actions));

    let menu = gio::Menu::new();
    menu.append(Some("Copy"), Some("terminal.copy"));
    menu.append(Some("Paste"), Some("terminal.paste"));
    terminal.set_context_menu_model(Some(&menu));

    let keys = gtk::ShortcutController::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    for (key, action) in [
        ("<Control><Shift>c", "terminal.copy"),
        ("<Control><Shift>v", "terminal.paste"),
    ] {
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(key),
            Some(gtk::NamedAction::new(action)),
        ));
    }
    terminal.add_controller(keys);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_valid() {
        for colors in [&LIGHT, &DARK] {
            for color in colors
                .palette
                .iter()
                .chain([&colors.text, &colors.background])
            {
                assert!(gdk::RGBA::parse(*color).is_ok(), "{color}");
            }
        }
    }

    #[test]
    fn only_a_shell_that_ran_closes_its_tab() {
        let exit = |code: i32| ExitStatus::from_raw(code << 8);
        let (short, long) = (Duration::from_millis(100), Duration::from_secs(60));
        assert!(ended_normally(exit(0), short));
        // The last command failed, but the user still left on purpose.
        assert!(ended_normally(exit(1), long));
        assert!(!ended_normally(exit(1), short));
        assert!(!ended_normally(exit(255), long));
        assert!(!ended_normally(ExitStatus::from_raw(9), long));
    }
}
