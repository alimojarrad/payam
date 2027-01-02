//! The window: two panes, the list of copies between them, and terminals.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use tokio::runtime::Handle;

use crate::location::{Context, Location};
use crate::pane::{Dropped, Pane};
use crate::prompts::choose;
use crate::terminals::{Program, Terminals};
use crate::transfers::{Request, Transfers};

struct Window {
    window: adw::ApplicationWindow,
    panes: [Rc<Pane>; 2],
    transfers: Rc<Transfers>,
    terminals: Rc<Terminals>,
    /// Whether the question about closing the window is on screen.
    asking_to_close: Cell<bool>,
}

pub fn open(
    app: &adw::Application,
    runtime: Handle,
    ssh_config: Option<PathBuf>,
    host: Option<&str>,
) {
    let window = Window::build(app, Context::new(runtime, ssh_config));
    window.window.present();
    let [left, right] = &window.panes;
    left.open_this_computer();
    if let Some(host) = host {
        right.connect_to(host);
    }
}

impl Window {
    fn build(app: &adw::Application, context: Context) -> Rc<Self> {
        let context = Rc::new(context);
        let panes = [
            Pane::new(context.clone(), "go-next-symbolic"),
            Pane::new(context.clone(), "go-previous-symbolic"),
        ];
        panes[0].set_other(&panes[1]);
        panes[1].set_other(&panes[0]);
        let hidden = gtk::ToggleButton::builder()
            .icon_name("view-reveal-symbolic")
            .tooltip_text("Show Hidden Files (Ctrl+H)")
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&hidden);
        let split = gtk::Paned::builder()
            .start_child(&panes[0].widget)
            .end_child(&panes[1].widget)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(550)
            .build();
        let content = adw::ToolbarView::new();
        content.add_top_bar(&header);
        let terminals = Terminals::new(context.clone());
        let rows = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&split)
            .end_child(&terminals.widget)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(330)
            .build();
        content.set_content(Some(&rows));
        let transfers = Transfers::new(context, &content);
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Payam")
            .default_width(1100)
            .default_height(650)
            .content(&content)
            .build();

        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Managed);
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>h"),
            Some(gtk::CallbackAction::new({
                let hidden = hidden.downgrade();
                move |_, _| {
                    if let Some(hidden) = hidden.upgrade() {
                        hidden.set_active(!hidden.is_active());
                    }
                    glib::Propagation::Stop
                }
            })),
        ));
        // Asks first if something would be interrupted, like the close button.
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>q"),
            Some(gtk::NamedAction::new("window.close")),
        ));
        window.add_controller(shortcuts);

        let this = Rc::new(Self {
            window,
            panes,
            transfers,
            terminals,
            asking_to_close: Cell::new(false),
        });
        let weak = Rc::downgrade(&this);
        hidden.connect_toggled(move |button| {
            if let Some(this) = weak.upgrade() {
                for pane in &this.panes {
                    pane.set_show_hidden(button.is_active());
                }
            }
        });
        for from in 0..2 {
            let weak = Rc::downgrade(&this);
            this.panes[from].copy.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.copy_selected(from);
                }
            });
        }
        for pane in &this.panes {
            let (weak, from) = (Rc::downgrade(&this), Rc::downgrade(pane));
            pane.terminal.connect_clicked(move |_| {
                let place = from.upgrade().and_then(|pane| pane.place());
                if let (Some(this), Some((Location::Remote(remote), _))) = (weak.upgrade(), place) {
                    this.terminals.open(remote.login.clone(), Program::Shell);
                }
            });
            let (weak, from) = (Rc::downgrade(&this), Rc::downgrade(pane));
            pane.resources.connect_clicked(move |_| {
                let place = from.upgrade().and_then(|pane| pane.place());
                if let (Some(this), Some((Location::Remote(remote), _))) = (weak.upgrade(), place) {
                    this.terminals.open_resources(remote.login.clone());
                }
            });
            let (weak, from) = (Rc::downgrade(&this), Rc::downgrade(pane));
            pane.docker.connect_clicked(move |_| {
                let place = from.upgrade().and_then(|pane| pane.place());
                if let (Some(this), Some((Location::Remote(remote), _))) = (weak.upgrade(), place) {
                    this.terminals.open_containers(remote.login.clone());
                }
            });
        }
        for to in 0..2 {
            let weak = Rc::downgrade(&this);
            this.panes[to].connect_drop(move |files| {
                let Some(this) = weak.upgrade() else { return };
                if let Err(reason) = this.copy(files, to) {
                    this.panes[to].tell(reason);
                }
            });
        }
        // The window holds the last strong reference to its own state.
        let state = this.clone();
        this.window.connect_close_request(move |_| {
            match state.reason_to_stay() {
                Some(reason) => state.ask_to_close(reason),
                None => state.shut_down(),
            }
            glib::Propagation::Stop
        });
        this
    }

    /// What closing the window would interrupt, if anything.
    fn reason_to_stay(&self) -> Option<String> {
        let mut hosts: Vec<String> = Vec::new();
        for pane in &self.panes {
            if let Some((location @ Location::Remote(_), _)) = pane.place() {
                hosts.push(location.name().to_owned());
            }
        }
        hosts.extend(self.terminals.hosts());
        hosts.sort();
        hosts.dedup();
        let connected = match hosts.is_empty() {
            true => None,
            false => Some(format!(
                "You are still connected to {}. Quitting closes the connection.",
                hosts.join(" and ")
            )),
        };
        let copying = self.transfers.is_busy().then(|| {
            "Not everything is copied yet. If you quit now, you can copy it again later to continue."
                .to_owned()
        });
        let changing = self.panes.iter().any(|pane| pane.is_changing());
        let changing = changing.then(|| "Files are still being changed.".to_owned());
        let reasons: Vec<_> = connected
            .into_iter()
            .chain(copying)
            .chain(changing)
            .collect();
        (!reasons.is_empty()).then(|| reasons.join("\n\n"))
    }

    fn ask_to_close(self: &Rc<Self>, reason: String) {
        if self.asking_to_close.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let dialog = adw::AlertDialog::new(Some("Quit Payam?"), Some(&reason));
            dialog.add_responses(&[("cancel", "Cancel"), ("quit", "Quit")]);
            dialog.set_response_appearance("quit", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");
            let response = choose(dialog, &this.window).await;
            this.asking_to_close.set(false);
            if response == "quit" {
                this.shut_down();
            }
        });
    }

    /// Ends all work and closes the window, without asking.
    fn shut_down(self: &Rc<Self>) {
        // Files that were just started need a moment to end cleanly.
        self.window.set_visible(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            this.transfers.shut_down().await;
            this.terminals.close_all();
            for pane in &this.panes {
                pane.close();
            }
            this.window.destroy();
        });
    }

    /// Copies what is selected in one pane to the folder open in the other.
    fn copy_selected(&self, from: usize) {
        let result = self.selected_files(from);
        if let Err(reason) = result.and_then(|files| self.copy(files, 1 - from)) {
            self.panes[from].tell(reason);
        }
    }

    fn selected_files(&self, from: usize) -> Result<Dropped, &'static str> {
        let pane = &self.panes[from];
        let (location, folder) = pane.place().ok_or("Open a folder first")?;
        let entry = pane.selected().ok_or("Select a file or folder to copy")?;
        let target = self.panes[1 - from].place();
        let (_, target) = target.ok_or("Open a folder in the other pane first")?;
        Ok(Dropped {
            from: location,
            sources: vec![folder.join(&entry.name)],
            folder: target,
        })
    }

    /// Copies files into a folder of the pane `to`.
    fn copy(&self, files: Dropped, to: usize) -> Result<(), &'static str> {
        let (target_pane, other_pane) = (&self.panes[to], &self.panes[1 - to]);
        let (location, _) = target_pane.place().ok_or("Open a folder first")?;
        self.transfers.add(Request {
            direction: files.from.direction_to(&location),
            sources: files.sources,
            folder: files.folder,
            from: files.from,
            to: location,
            target_pane: target_pane.clone(),
            other_pane: other_pane.clone(),
        });
        Ok(())
    }
}
