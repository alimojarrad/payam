//! The list of copies at the bottom of the window.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;
use payam_core::{
    Direction, Error, Failure, JobId, JobState, JobStatus, OnConflict, Queue, TransferOptions,
};

use crate::location::{Context, Location};
use crate::pane::{Pane, describe};
use crate::prompts::choose;

const UPDATE_TIME: Duration = Duration::from_millis(150);
/// The speed is the average over this time.
const SPEED_TIME: Duration = Duration::from_secs(3);
/// Three and a half rows, so that it is clear that there are more.
const SCROLLED_HEIGHT: i32 = 260;
/// More rows would make the dialog slow, and nobody reads them all.
const FAILURES_SHOWN: usize = 200;

pub struct Transfers {
    context: Rc<Context>,
    queue: Queue,
    view: adw::ToolbarView,
    scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    rows: RefCell<Vec<Rc<Row>>>,
    /// Only one question at a time.
    is_asking: Cell<bool>,
}

/// What to copy, and which panes show it.
pub struct Request {
    pub direction: Direction,
    pub sources: Vec<PathBuf>,
    /// Where to put them.
    pub folder: PathBuf,
    pub from: Location,
    pub to: Location,
    pub target_pane: Rc<Pane>,
    pub other_pane: Rc<Pane>,
}

struct Row {
    id: JobId,
    request: Request,
    /// The server to log in to if the connection is lost.
    host: Option<String>,

    widget: gtk::ListBoxRow,
    details: gtk::Label,
    progress: gtk::ProgressBar,
    problems: gtk::Button,
    pause: gtk::Button,
    stop: gtk::Button,

    samples: RefCell<VecDeque<(Instant, u64)>>,
    /// Shown until the queue has done what was asked.
    waiting_for: Cell<Option<&'static str>>,
    /// Whether the end of the job was dealt with.
    is_settled: Cell<bool>,
    /// What still has to be asked.
    question: Cell<bool>,
}

impl Transfers {
    pub fn new(context: Rc<Context>, view: &adw::ToolbarView) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["background"])
            .build();
        list.update_property(&[gtk::accessible::Property::Label("Copies")]);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&list)
            .build();
        view.add_bottom_bar(&scroller);
        view.set_reveal_bottom_bars(false);
        Rc::new(Self {
            queue: Queue::new(&context.runtime),
            context,
            view: view.clone(),
            scroller,
            list,
            rows: RefCell::default(),
            is_asking: Cell::new(false),
        })
    }

    pub fn add(self: &Rc<Self>, request: Request) {
        let items = request.sources.iter().filter_map(|source| {
            let target = request.folder.join(source.file_name()?);
            Some((source.clone(), target))
        });
        let id = self.queue.add_all(
            request.direction.clone(),
            items.collect(),
            TransferOptions::default(),
        );
        let row = Row::new(id, request);
        let on_click = |button: &gtk::Button, action: fn(&Rc<Self>, &Rc<Row>)| {
            let (this, row) = (Rc::downgrade(self), Rc::downgrade(&row));
            button.connect_clicked(move |_| {
                if let (Some(this), Some(row)) = (this.upgrade(), row.upgrade()) {
                    action(&this, &row);
                }
            });
        };
        on_click(&row.pause, Self::pause_or_resume);
        on_click(&row.stop, Self::stop);
        on_click(&row.problems, |this, row| {
            let failures = this.queue.failures(row.id);
            match failures.iter().any(needs_decision) {
                true => row.question.set(true),
                false => this.show_failures(row, failures),
            }
        });
        self.list.append(&row.widget);
        self.rows.borrow_mut().push(row);
        self.fit();
        if self.rows.borrow().len() == 1 {
            self.keep_updating();
        }
    }

    /// Whether quitting now would leave something half done.
    pub fn is_busy(&self) -> bool {
        let is_open = |job: &JobStatus| !matches!(job.state, JobState::Finished);
        self.queue.jobs().iter().any(is_open)
    }

    /// Cancels everything and waits until it has stopped.
    pub async fn shut_down(&self) {
        let jobs = self.queue.jobs();
        for job in &jobs {
            self.queue.cancel(job.id);
        }
        for job in &jobs {
            let queue = self.queue.clone();
            let id = job.id;
            let stopped = async move {
                queue.wait(id).await;
            };
            self.context.in_background(stopped).await;
            self.queue.remove(id);
        }
        // They hold on to the logins, which must be closed before the app ends.
        self.rows.take();
    }

    fn keep_updating(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                glib::timeout_future(UPDATE_TIME).await;
                let Some(this) = weak.upgrade() else { return };
                let rows = this.rows.borrow().clone();
                for row in &rows {
                    this.update(row);
                }
                if this.rows.borrow().is_empty() {
                    return;
                }
            }
        });
    }

    fn update(self: &Rc<Self>, row: &Rc<Row>) {
        let Some(status) = self.queue.status(row.id) else {
            return self.forget(row);
        };
        let is_active = matches!(status.state, JobState::Waiting | JobState::Running);
        if is_active {
            row.is_settled.set(false);
        } else if !row.is_settled.replace(true) {
            row.waiting_for.set(None);
            self.settle(row, &status);
        }
        row.show(&status, || self.queue.failures(row.id));
        if row.question.get() && !self.is_asking.get() {
            row.question.set(false);
            self.ask(row);
        }
    }

    /// Called once each time a job stops.
    fn settle(&self, row: &Rc<Row>, status: &JobStatus) {
        row.refresh_panes();
        let tell = |text: &str| row.request.target_pane.tell(text);
        match &status.state {
            JobState::Finished if status.failures > 0 => {
                let failures = self.queue.failures(row.id);
                row.question.set(failures.iter().any(needs_decision));
            }
            JobState::Finished => {
                tell(&summary(&row.request.sources, status));
                self.queue.remove(row.id);
            }
            JobState::Cancelled => {
                tell("Cancelled. What was already copied is still there");
                self.queue.remove(row.id);
            }
            _ => {}
        }
    }

    fn forget(&self, row: &Rc<Row>) {
        self.list.remove(&row.widget);
        self.rows.borrow_mut().retain(|other| other.id != row.id);
        self.fit();
    }

    /// Shows all copies if there are only a few; otherwise they scroll.
    fn fit(&self) {
        let count = self.rows.borrow().len();
        let (policy, height) = match count {
            0..=3 => (gtk::PolicyType::Never, -1),
            _ => (gtk::PolicyType::Automatic, SCROLLED_HEIGHT),
        };
        self.scroller.set_vscrollbar_policy(policy);
        self.scroller.set_min_content_height(-1);
        self.scroller.set_max_content_height(height);
        self.scroller.set_min_content_height(height);
        self.view.set_reveal_bottom_bars(count > 0);
    }

    fn pause_or_resume(self: &Rc<Self>, row: &Rc<Row>) {
        let Some(status) = self.queue.status(row.id) else {
            return;
        };
        match status.state {
            JobState::Waiting | JobState::Running => {
                row.waiting_for.set(Some("Pausing…"));
                self.queue.pause(row.id);
            }
            JobState::Paused => self.queue.resume(row.id),
            JobState::Interrupted(_) => match &row.host {
                Some(host) => self.reconnect(row, host.clone()),
                None => self.queue.resume(row.id),
            },
            JobState::Finished | JobState::Cancelled => {}
        }
    }

    /// Continues over a login that works, asking for a password if needed.
    fn reconnect(self: &Rc<Self>, row: &Rc<Row>, host: String) {
        row.waiting_for.set(Some("Connecting…"));
        let (this, row) = (self.clone(), row.clone());
        glib::spawn_future_local(async move {
            let opened = this.context.connect(&host, &this.view).await;
            row.waiting_for.set(None);
            match opened {
                Ok((remote, _)) => {
                    this.queue.resume_with(row.id, remote.login.clone());
                    let location = Location::Remote(remote);
                    row.request.target_pane.renew(&location);
                    row.request.other_pane.renew(&location);
                }
                Err(Error::Cancelled) => {}
                Err(error) => row.request.target_pane.tell(&describe(&error)),
            }
        });
    }

    /// Cancels a job, or removes one that is over.
    fn stop(self: &Rc<Self>, row: &Rc<Row>) {
        match self.queue.status(row.id).map(|status| status.state) {
            Some(JobState::Finished) | None => self.queue.remove(row.id),
            Some(_) => {
                row.waiting_for.set(Some("Cancelling…"));
                self.queue.cancel(row.id);
            }
        }
    }

    /// Asks what to do about files that need a decision, all at once.
    fn ask(self: &Rc<Self>, row: &Rc<Row>) {
        self.is_asking.set(true);
        let (this, row) = (self.clone(), row.clone());
        glib::spawn_future_local(async move {
            let failures = this.queue.failures(row.id);
            let conflicts: Vec<_> = failures.iter().filter(|f| exists_already(f)).collect();
            if let Some(first) = conflicts.first() {
                this.ask_about_existing(&row, &first.error, conflicts.len())
                    .await;
            } else {
                let locked: Vec<_> = failures.iter().filter(|f| needs_in_place(f)).collect();
                if let Some(first) = locked.first() {
                    this.ask_about_writing_in_place(&row, &first.target, locked.len())
                        .await;
                }
            }
            this.is_asking.set(false);
        });
    }

    fn skip(&self, row: &Row, which: fn(&Failure) -> bool) {
        self.queue.skip(row.id, which);
        // Perhaps nothing is left to decide.
        row.is_settled.set(false);
    }

    async fn ask_about_existing(&self, row: &Row, first: &Error, count: usize) {
        let (heading, text) = match count {
            1 => ("Replace the Existing File?", format!("{first}.")),
            _ => (
                "Replace the Existing Files?",
                format!(
                    "{count} files already exist in {}.",
                    match row.request.sources.as_slice() {
                        // They are all in this folder.
                        [folder] => row.request.folder.join(name(folder)),
                        _ => row.request.folder.clone(),
                    }
                    .display()
                ),
            ),
        };
        let dialog = adw::AlertDialog::new(Some(heading), Some(&text));
        dialog.add_responses(&[
            ("skip", "Skip"),
            ("rename", "Keep Both"),
            ("newer", "Replace Only If Older"),
            ("overwrite", "Replace"),
        ]);
        dialog.set_response_appearance("overwrite", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("skip"));
        // The copy stays in the list, to be decided later.
        dialog.set_close_response("later");
        let on_conflict = match choose(dialog, &self.view).await.as_str() {
            "skip" => return self.skip(row, exists_already),
            "rename" => OnConflict::Rename,
            "newer" => OnConflict::KeepNewer,
            "overwrite" => OnConflict::Overwrite,
            _ => return,
        };
        let options = TransferOptions {
            on_conflict,
            allow_in_place: false,
        };
        self.queue.retry(row.id, Some(&options), exists_already);
    }

    async fn ask_about_writing_in_place(&self, row: &Row, first: &Path, count: usize) {
        let text = match count {
            1 => format!(
                "The folder of {} does not allow new files, so the file can't be replaced \
                 safely. If writing into it is interrupted, the file will be damaged.",
                first.display()
            ),
            _ => format!(
                "{count} files are in folders that do not allow new files, so they can't be \
                 replaced safely. If writing into one is interrupted, that file will be damaged."
            ),
        };
        let dialog = adw::AlertDialog::new(Some("Write Directly Into the File?"), Some(&text));
        dialog.add_responses(&[("skip", "Skip"), ("write", "Write Directly")]);
        dialog.set_response_appearance("write", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("skip"));
        dialog.set_close_response("later");
        match choose(dialog, &self.view).await.as_str() {
            "skip" => self.skip(row, needs_in_place),
            "write" => {
                // Each file keeps the earlier decision about replacing it.
                for on_conflict in [OnConflict::Overwrite, OnConflict::KeepNewer] {
                    let options = TransferOptions {
                        on_conflict,
                        allow_in_place: true,
                    };
                    self.queue.retry(row.id, Some(&options), |failure| {
                        needs_in_place(failure) && failure.options.on_conflict == on_conflict
                    });
                }
            }
            _ => {}
        }
    }

    fn show_failures(self: &Rc<Self>, row: &Rc<Row>, failures: Vec<Failure>) {
        if failures.is_empty() {
            return;
        }
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let dialog = adw::Dialog::builder()
            .title("Not Copied")
            .content_width(560)
            .content_height(420)
            .build();
        for failure in failures.iter().take(FAILURES_SHOWN) {
            let item = adw::ActionRow::builder()
                .use_markup(false)
                .title(name(&failure.source))
                .subtitle(describe(&failure.error))
                .subtitle_selectable(true)
                .build();
            let retry = gtk::Button::builder()
                .label("Retry")
                .valign(gtk::Align::Center)
                .build();
            item.add_suffix(&retry);
            list.append(&item);
            let (queue, id, source) = (self.queue.clone(), row.id, failure.source.clone());
            let (list, item, dialog) = (list.downgrade(), item.downgrade(), dialog.downgrade());
            retry.connect_clicked(move |_| {
                queue.retry(id, None, |failure| failure.source == source);
                if let (Some(list), Some(item)) = (list.upgrade(), item.upgrade()) {
                    list.remove(&item);
                    if list.first_child().is_none() {
                        dialog.upgrade().inspect(|dialog| {
                            dialog.close();
                        });
                    }
                }
            });
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&list);
        if let Some(more @ 1..) = failures.len().checked_sub(FAILURES_SHOWN) {
            content.append(&gtk::Label::new(Some(&format!("And {more} more"))));
        }

        let all = gtk::Button::builder()
            .label("Retry All")
            .css_classes(["suggested-action"])
            .build();
        let (queue, id, weak) = (self.queue.clone(), row.id, dialog.downgrade());
        all.connect_clicked(move |_| {
            queue.retry(id, None, |_| true);
            weak.upgrade().inspect(|dialog| {
                dialog.close();
            });
        });
        let header = adw::HeaderBar::new();
        header.pack_start(&all);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();
        view.set_content(Some(&scroller));
        dialog.set_child(Some(&view));
        dialog.present(Some(&self.view));
    }
}

impl Row {
    fn new(id: JobId, request: Request) -> Rc<Self> {
        let title = gtk::Label::builder()
            .label(format!(
                "{} → {}",
                title(&request.sources),
                request.to.name()
            ))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let progress = gtk::ProgressBar::new();
        let details = gtk::Label::builder()
            .label("Starting…")
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["dim-label", "numeric"])
            .build();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .hexpand(true)
            .build();
        column.append(&title);
        column.append(&progress);
        column.append(&details);

        let button = |icon: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .valign(gtk::Align::Center)
                // It can disappear when clicked, which would lose the focus.
                .focus_on_click(false)
                .build()
        };
        let problems = gtk::Button::builder()
            .valign(gtk::Align::Center)
            .focus_on_click(false)
            .visible(false)
            .build();
        let pause = button("media-playback-pause-symbolic");
        let stop = button("process-stop-symbolic");
        let content = gtk::Box::builder()
            .spacing(6)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();
        content.append(&column);
        content.append(&problems);
        content.append(&pause);
        content.append(&stop);
        let widget = gtk::ListBoxRow::builder()
            .activatable(false)
            .focusable(false)
            .child(&content)
            .build();
        let host = [&request.from, &request.to]
            .into_iter()
            .find(|location| matches!(location, Location::Remote(_)))
            .map(|location| location.name().to_owned());
        Rc::new(Self {
            id,
            request,
            host,
            widget,
            details,
            progress,
            problems,
            pause,
            stop,
            samples: RefCell::default(),
            waiting_for: Cell::new(None),
            is_settled: Cell::new(false),
            question: Cell::new(false),
        })
    }

    fn show(&self, status: &JobStatus, failures: impl Fn() -> Vec<Failure>) {
        let speed = self.speed(status);
        let fraction = match (status.bytes_total, status.files_total) {
            (0, 0) => 0.0,
            (0, files) => (status.files_done + status.files_skipped) as f64 / files as f64,
            (bytes, _) => status.bytes_done as f64 / bytes as f64,
        };
        self.progress.set_fraction(fraction.min(1.0));

        let amount = amount(status);
        let is_over = matches!(status.state, JobState::Finished);
        let (text, is_error) = match (&status.state, self.waiting_for.get()) {
            (_, Some(waiting)) => (waiting.to_owned(), false),
            (JobState::Waiting, _) => ("Waiting for the copies before it".to_owned(), false),
            (JobState::Running, _) if status.files_total == 0 => ("Starting…".to_owned(), false),
            (JobState::Running, _) => match speed {
                Some(speed) => (format!("{amount}, {}/s", glib::format_size(speed)), false),
                None => (amount, false),
            },
            (JobState::Paused, _) => (format!("Paused, {amount}"), false),
            (JobState::Interrupted(error), _) => (describe(error), true),
            (JobState::Finished | JobState::Cancelled, _) => {
                (result(status, failures().first()), status.failures > 0)
            }
        };
        self.details.set_label(&text);
        if is_error {
            self.details.add_css_class("error");
            self.details.remove_css_class("dim-label");
        } else {
            self.details.remove_css_class("error");
            self.details.add_css_class("dim-label");
        }

        self.progress.set_visible(!is_over);
        self.problems.set_visible(status.failures > 0);
        let problems = format!("{} Not Copied…", status.failures);
        self.problems.set_label(&problems);
        let is_stopped = matches!(status.state, JobState::Paused | JobState::Interrupted(_));
        let (icon, tooltip) = match is_stopped {
            true => ("media-playback-start-symbolic", "Continue"),
            false => ("media-playback-pause-symbolic", "Pause"),
        };
        self.pause.set_icon_name(icon);
        self.pause.set_tooltip_text(Some(tooltip));
        self.pause.set_visible(!is_over);
        self.pause.set_sensitive(self.waiting_for.get().is_none());
        let (icon, tooltip) = match is_over {
            true => ("window-close-symbolic", "Remove From the List"),
            false => ("process-stop-symbolic", "Cancel"),
        };
        self.stop.set_icon_name(icon);
        self.stop.set_tooltip_text(Some(tooltip));
    }

    /// Bytes per second, once there is enough to tell.
    fn speed(&self, status: &JobStatus) -> Option<u64> {
        let mut samples = self.samples.borrow_mut();
        if !matches!(status.state, JobState::Running) {
            samples.clear();
            return None;
        }
        let now = Instant::now();
        samples.push_back((now, status.bytes_transferred));
        while samples.len() > 2 && now - samples[1].0 > SPEED_TIME {
            samples.pop_front();
        }
        let (start, bytes) = *samples.front()?;
        let elapsed = (now - start).as_secs_f64();
        let copied = status.bytes_transferred - bytes;
        (elapsed >= 0.5).then_some((copied as f64 / elapsed) as u64)
    }

    fn refresh_panes(&self) {
        let request = &self.request;
        let folder = &request.folder;
        let first = request.sources.first().and_then(|path| path.file_name());
        let target = &request.target_pane;
        // Leave the selection alone where the user is working.
        let select = first.filter(|_| !target.has_focus());
        target.refresh_if_showing(&request.to, folder, select.map(ToOwned::to_owned));
        request
            .other_pane
            .refresh_if_showing(&request.to, folder, None);
    }
}

fn exists_already(failure: &Failure) -> bool {
    matches!(*failure.error, Error::AlreadyExists { .. })
}

/// Files that were to be replaced, but whose folder allows no new files.
fn needs_in_place(failure: &Failure) -> bool {
    let options = &failure.options;
    matches!(*failure.error, Error::FolderNotWritable { .. })
        && !options.allow_in_place
        && matches!(
            options.on_conflict,
            OnConflict::Overwrite | OnConflict::KeepNewer
        )
}

fn needs_decision(failure: &Failure) -> bool {
    exists_already(failure) || needs_in_place(failure)
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// What a job copies, in a few words.
fn title(sources: &[PathBuf]) -> String {
    match sources {
        [source] => name(source),
        _ => format!("{} items", sources.len()),
    }
}

fn files(count: u64) -> String {
    match count {
        1 => "1 file".to_owned(),
        _ => format!("{count} files"),
    }
}

/// How much was copied so far.
fn amount(status: &JobStatus) -> String {
    let bytes = format!(
        "{} of {}",
        glib::format_size(status.bytes_done),
        glib::format_size(status.bytes_total)
    );
    if status.files_total <= 1 {
        return bytes;
    }
    let done = status.files_done + status.files_skipped;
    let so_far = if status.is_scanning { " so far" } else { "" };
    format!("{done} of {}{so_far}, {bytes}", files(status.files_total))
}

/// The end of a job with failures.
fn result(status: &JobStatus, first: Option<&Failure>) -> String {
    let done = format!("{} copied", files(status.files_done));
    match first {
        Some(first) if status.failures == 1 => describe(&first.error),
        Some(_) => format!("{done}, {} not copied", status.failures),
        None => done,
    }
}

/// The end of a job without failures.
fn summary(sources: &[PathBuf], status: &JobStatus) -> String {
    let name = title(sources);
    let mut text = match (status.files_total, status.files_done, status.files_skipped) {
        (1, 0, 1) => format!("Skipped {name}"),
        (1, ..) => format!("Copied {name}"),
        (_, done, 0) => format!("Copied {name}, {}", files(done)),
        (_, done, skipped) => format!("Copied {name}, {}, {skipped} skipped", files(done)),
    };
    if status.warnings > 0 {
        text += &format!(
            "; {} could not keep all details, such as the owner",
            files(status.warnings)
        );
    }
    text
}
