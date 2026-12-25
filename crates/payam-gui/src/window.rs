//! The window: two panes, and the copy between them.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;
use payam_core::{Error, FileKind, OnConflict, Outcome, Progress, TransferOptions, Warning};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::location::{Context, Location, Route};
use crate::pane::{Pane, describe};
use crate::prompts::choose;

struct Window {
    context: Rc<Context>,
    window: adw::ApplicationWindow,
    panes: [Rc<Pane>; 2],
    bar: CopyBar,
    /// The copy under way.
    copy: RefCell<Option<glib::JoinHandle<()>>>,
    /// Whether the question about closing the window is on screen.
    asking_to_close: Cell<bool>,
}

/// One file to copy.
struct Job {
    route: Route,
    source: PathBuf,
    /// The new file's name, not a folder.
    target: PathBuf,
    target_location: Location,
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
        content.set_content(Some(&split));
        let bar = CopyBar::new(&content);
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
        window.add_controller(shortcuts);

        let this = Rc::new(Self {
            context,
            window,
            panes,
            bar,
            copy: RefCell::default(),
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
                    this.start_copy(from);
                }
            });
        }
        let weak = Rc::downgrade(&this);
        this.bar.button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.bar.hide();
                if this.stop_copy() {
                    this.panes[0].tell("Cancelled. Copy the file again to continue");
                }
            }
        });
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
        hosts.dedup();
        let connected = match hosts.is_empty() {
            true => None,
            false => Some(format!(
                "You are still connected to {}. Quitting closes the connection.",
                hosts.join(" and ")
            )),
        };
        let copying = self.copy.borrow().is_some().then(|| {
            "A file is still being copied. If you stop now, you can copy it again later to continue."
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
    fn shut_down(&self) {
        self.stop_copy();
        for pane in &self.panes {
            pane.close();
        }
        self.window.destroy();
    }

    /// Copies the file selected in one pane to the folder open in the other.
    fn start_copy(self: &Rc<Self>, from: usize) {
        let pane = &self.panes[from];
        if self.copy.borrow().is_some() {
            return pane.tell("Wait until the current copy is finished");
        }
        let job = match self.plan_copy(from) {
            Ok(job) => job,
            Err(reason) => return pane.tell(reason),
        };
        let this = self.clone();
        let target_pane = self.panes[1 - from].clone();
        let task = glib::spawn_future_local(async move {
            let result = this.run(&job).await;
            this.copy.take();
            match result {
                Ok(Outcome::Skipped) => {
                    this.bar.hide();
                    target_pane.tell(&format!("Skipped {}", name(&job.target)));
                }
                Ok(Outcome::Copied { path, warnings, .. }) => {
                    this.bar.hide();
                    target_pane.tell(&copied(&path, &warnings));
                    let folder = path.parent().unwrap_or(Path::new(""));
                    for pane in &this.panes {
                        // Leave the selection alone where the user is working.
                        let is_target = Rc::ptr_eq(pane, &target_pane);
                        let select = path.file_name().filter(|_| is_target && !pane.has_focus());
                        let select = select.map(|name| name.to_owned());
                        pane.refresh_if_showing(&job.target_location, folder, select);
                    }
                }
                Err(error) => {
                    let name = name(&job.source);
                    let reason = describe(&error);
                    this.bar.fail(&format!("{name} was not copied. {reason}"));
                }
            }
        });
        self.copy.replace(Some(task));
    }

    fn plan_copy(&self, from: usize) -> Result<Job, &'static str> {
        let (source, target) = (self.panes[from].place(), self.panes[1 - from].place());
        let (from_location, folder) = source.ok_or("Open a folder first")?;
        let entry = self.panes[from].selected();
        let entry = entry.ok_or("Select a file to copy")?;
        if entry.kind == FileKind::Directory {
            return Err("Whole folders can't be copied yet");
        }
        let (target_location, target) = target.ok_or("Open a folder in the other pane first")?;
        let route = Route::between(&from_location, &target_location);
        Ok(Job {
            route: route.ok_or("Files can't be copied between two servers yet")?,
            source: folder.join(&entry.name),
            target: target.join(&entry.name),
            target_location,
        })
    }

    /// Cancels the copy. Returns `false` if there is none.
    fn stop_copy(&self) -> bool {
        let task = self.copy.take();
        if let Some(task) = &task {
            task.abort();
        }
        task.is_some()
    }

    /// Copies the file, asking what to do when something is in the way.
    async fn run(&self, job: &Job) -> Result<Outcome, Error> {
        let mut options = TransferOptions::default();
        loop {
            let error = match self.attempt(job, options.clone()).await {
                Ok(outcome) => return Ok(outcome),
                Err(error) => error,
            };
            let replaces = matches!(
                options.on_conflict,
                OnConflict::Overwrite | OnConflict::KeepNewer
            );
            match &error {
                Error::AlreadyExists { path } => match self.ask_about_existing(path).await {
                    Some(choice) => options.on_conflict = choice,
                    None => return Ok(Outcome::Skipped),
                },
                Error::FolderNotWritable { .. } if replaces && !options.allow_in_place => {
                    if !self.ask_about_writing_in_place(&job.target).await {
                        return Ok(Outcome::Skipped);
                    }
                    options.allow_in_place = true;
                }
                _ => return Err(error),
            }
        }
    }

    async fn attempt(&self, job: &Job, options: TransferOptions) -> Result<Outcome, Error> {
        let (sender, progress) = watch::channel(None);
        let (route, source, target) = (job.route.clone(), job.source.clone(), job.target.clone());
        let copy = self.context.in_background(async move {
            let report = |progress| {
                sender.send_replace(Some(progress));
            };
            route.copy(&source, &target, &options, report).await
        });
        self.bar.start(&format!("Copying {}", name(&job.source)));
        let show_progress = async {
            let mut start = None;
            loop {
                glib::timeout_future(Duration::from_millis(100)).await;
                let now = *progress.borrow();
                if let Some(now) = now {
                    // What an earlier attempt copied says nothing about speed.
                    let (since, already) = *start.get_or_insert((Instant::now(), now.done));
                    self.bar.show(now, now.done - already, since.elapsed());
                }
            }
        };
        tokio::select! {
            result = copy => result,
            () = show_progress => unreachable!("runs until the copy ends"),
        }
    }

    /// `None` leaves the existing file alone.
    async fn ask_about_existing(&self, path: &Path) -> Option<OnConflict> {
        let dialog = adw::AlertDialog::new(
            Some("Replace the Existing File?"),
            Some(&format!("{} already exists.", path.display())),
        );
        dialog.add_responses(&[
            ("skip", "Skip"),
            ("rename", "Keep Both"),
            ("newer", "Replace Only If Older"),
            ("overwrite", "Replace"),
        ]);
        dialog.set_response_appearance("overwrite", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("skip"));
        dialog.set_close_response("skip");
        match choose(dialog, &self.window).await.as_str() {
            "rename" => Some(OnConflict::Rename),
            "newer" => Some(OnConflict::KeepNewer),
            "overwrite" => Some(OnConflict::Overwrite),
            _ => None,
        }
    }

    async fn ask_about_writing_in_place(&self, path: &Path) -> bool {
        let dialog = adw::AlertDialog::new(
            Some("Write Directly Into the File?"),
            Some(&format!(
                "The folder of {} does not allow new files, so the file can't be replaced \
                 safely. If writing into it is interrupted, the file will be damaged.",
                path.display()
            )),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("write", "Write Directly")]);
        dialog.set_response_appearance("write", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        choose(dialog, &self.window).await == "write"
    }
}

/// Shows the copy at the bottom of the window. A failure stays until closed.
struct CopyBar {
    view: adw::ToolbarView,
    text: gtk::Label,
    progress: gtk::ProgressBar,
    details: gtk::Label,
    button: gtk::Button,
}

impl CopyBar {
    fn new(view: &adw::ToolbarView) -> Self {
        let text = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .build();
        let progress = gtk::ProgressBar::new();
        let details = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label", "numeric"])
            .build();
        let button = gtk::Button::builder()
            .valign(gtk::Align::Center)
            // It disappears when clicked, which would lose the focus.
            .focus_on_click(false)
            .build();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .hexpand(true)
            .build();
        column.append(&text);
        column.append(&progress);
        column.append(&details);
        let content = gtk::Box::builder()
            .spacing(12)
            .margin_top(9)
            .margin_bottom(9)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&column);
        content.append(&button);
        view.add_bottom_bar(&content);
        view.set_reveal_bottom_bars(false);
        Self {
            view: view.clone(),
            text,
            progress,
            details,
            button,
        }
    }

    fn start(&self, text: &str) {
        self.text.set_label(text);
        self.text.remove_css_class("error");
        self.progress.set_fraction(0.0);
        self.details.set_label("Starting…");
        self.set_running(true);
    }

    /// `copied` is what this attempt added in the time `elapsed`.
    fn show(&self, progress: Progress, copied: u64, elapsed: Duration) {
        let Progress { done, total } = progress;
        let fraction = match total {
            0 => 1.0,
            _ => done as f64 / total as f64,
        };
        self.progress.set_fraction(fraction);
        let mut text = format!(
            "{} of {}",
            glib::format_size(done),
            glib::format_size(total)
        );
        if elapsed >= Duration::from_millis(500) {
            let speed = copied as f64 / elapsed.as_secs_f64();
            text += &format!(", {}/s", glib::format_size(speed as u64));
        }
        self.details.set_label(&text);
    }

    fn fail(&self, text: &str) {
        self.text.set_label(text);
        self.text.add_css_class("error");
        self.set_running(false);
    }

    fn set_running(&self, running: bool) {
        self.progress.set_visible(running);
        self.details.set_visible(running);
        self.button
            .set_label(if running { "Cancel" } else { "Close" });
        self.view.set_reveal_bottom_bars(true);
    }

    fn hide(&self) {
        self.view.set_reveal_bottom_bars(false);
    }
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

fn copied(path: &Path, warnings: &[Warning]) -> String {
    let mut text = format!("Copied {}", name(path));
    for warning in warnings {
        text += match warning {
            Warning::OwnerChanged => "; it now has a different owner or group",
            Warning::PermissionsNotSet => "; its permissions could not be set",
            Warning::ModifiedTimeNotSet => "; its modification time could not be set",
            _ => "; some of its details could not be kept",
        };
    }
    text
}
