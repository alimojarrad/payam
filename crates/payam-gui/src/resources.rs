//! How busy a server is, as cards in a tab below the panes.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{self, Rc};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{glib, pango};
use payam_core::{Disk, Error, Process, Resources, Space};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::location::{Context, Login, in_background};
use crate::pane::describe;

const INTERVAL: Duration = Duration::from_secs(1);
/// While nobody is looking.
const HIDDEN_INTERVAL: Duration = Duration::from_secs(5);
/// How much time the graphs show.
const HISTORY: Duration = Duration::from_secs(120);
/// How far from a value its tooltip is shown.
const TOOLTIP_REACH: Duration = Duration::from_secs(10);
/// From this share on, a disk is almost full.
const ALMOST_FULL: f64 = 0.9;
/// Disks and swap together.
const TILES: usize = 3;
/// Below this many bytes per second, a network graph stays low.
const QUIET_NETWORK: f64 = 100_000.0;
const SPACING: i32 = 12;

const LOADING: &str = "loading";
const CARDS: &str = "cards";
const FAILED: &str = "failed";

/// Measures how busy one server is, from when its tab is first opened until the
/// login ends. Outlives the tab, so that the graphs have no gaps.
#[derive(Default)]
pub struct Watch {
    cpu: Values,
    memory: Values,
    network: Values,
    /// Of the current login.
    latest: RefCell<Option<Resources>>,
    /// The login that is measured, which this does not keep open.
    login: RefCell<Weak<Login>>,
    is_running: Cell<bool>,
    view: RefCell<rc::Weak<ResourcesView>>,
    /// Wakes the task when the tab becomes visible.
    shown: Notify,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Watch {
    /// Shows the numbers in `view` from now on.
    fn show_in(self: &Rc<Self>, view: &Rc<ResourcesView>, runtime: &Handle, login: &Arc<Login>) {
        self.view.replace(Rc::downgrade(view));
        let is_same = self.login.borrow().as_ptr() == Arc::as_ptr(login);
        if !(self.is_running.get() && is_same) {
            self.start(runtime.clone(), login.clone());
        } else if let Some(latest) = &*self.latest.borrow() {
            view.show(latest);
        }
    }

    fn view(&self) -> Option<Rc<ResourcesView>> {
        self.view.borrow().upgrade()
    }

    fn start(self: &Rc<Self>, runtime: Handle, login: Arc<Login>) {
        self.login.replace(Arc::downgrade(&login));
        self.is_running.set(true);
        self.latest.take();
        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let error = measure(&weak, &runtime, login).await;
            let Some(this) = weak.upgrade() else { return };
            this.is_running.set(false);
            if let (Err(error), Some(view)) = (error, this.view()) {
                view.fail(&error);
            }
        });
        if let Some(old) = self.task.replace(Some(task)) {
            old.abort();
        }
    }

    fn add(&self, resources: &Resources) {
        let follows = self.latest.replace(Some(resources.clone())).is_some();
        add_value(&self.cpu, resources.cpu, follows);
        add_value(&self.memory, resources.memory.share(), follows);
        add_value(&self.network, resources.received + resources.sent, follows);
        if let Some(view) = self.view() {
            view.show(resources);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Asks the server again and again, until that fails.
async fn measure(
    watch: &rc::Weak<Watch>,
    runtime: &Handle,
    login: Arc<Login>,
) -> Result<(), Error> {
    let start = async move { login.connection().resources().await };
    let mut monitor = in_background(runtime, start).await?;
    loop {
        let sample = async move { (monitor.sample().await, monitor) };
        let (sample, returned) = in_background(runtime, sample).await;
        monitor = returned;
        let Some(watch) = watch.upgrade() else {
            return Ok(());
        };
        watch.add(&sample?);
        let is_visible = || watch.view().is_some_and(|view| view.widget.is_mapped());
        if is_visible() {
            glib::timeout_future(INTERVAL).await;
        } else {
            tokio::select! {
                () = glib::timeout_future(HIDDEN_INTERVAL) => {}
                () = watch.shown.notified() => {}
            }
        }
    }
}

pub struct ResourcesView {
    pub widget: gtk::Stack,
    /// Pressed to connect again after a failure.
    pub retry: gtk::Button,
    failure: adw::StatusPage,
    cpu: GraphCard,
    memory: GraphCard,
    network: GraphCard,
    tiles: gtk::Box,
    processes: gtk::Box,
    /// What the cards show now.
    shown: RefCell<Option<Resources>>,
    has_failed: Cell<bool>,
}

impl ResourcesView {
    pub fn new(context: &Context, login: &Arc<Login>) -> Rc<Self> {
        let percent = |share: f64| format!("{:.0}%", share * 100.0);
        let watch = context.watch(login.host());
        let cpu = GraphCard::new("CPU", Some(1.0), percent, watch.cpu.clone());
        let memory = GraphCard::new("Memory", Some(1.0), percent, watch.memory.clone());
        let network = GraphCard::new("Network", None, speed, watch.network.clone());
        let graphs = gtk::Box::builder()
            .spacing(SPACING)
            .homogeneous(true)
            .vexpand(true)
            .build();
        for card in [&cpu, &memory, &network] {
            graphs.append(&card.widget);
        }
        let tiles = gtk::Box::builder()
            .spacing(SPACING)
            .homogeneous(true)
            .build();
        let left = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(SPACING)
            .hexpand(true)
            .build();
        left.append(&graphs);
        left.append(&tiles);

        let processes = gtk::Box::new(gtk::Orientation::Vertical, 0);
        processes.set_vexpand(true);
        let title = gtk::Label::builder()
            .label("Busiest Processes")
            .xalign(0.0)
            .css_classes(["heading"])
            .margin_bottom(4)
            .build();
        let right = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["card", "resource-tile"])
            .build();
        right.append(&title);
        right.append(&processes);

        let cards = gtk::Box::builder()
            .spacing(SPACING)
            .margin_start(SPACING)
            .margin_end(SPACING)
            .margin_top(SPACING)
            .margin_bottom(SPACING)
            .build();
        cards.append(&left);
        cards.append(&right);

        let retry = gtk::Button::builder()
            .label("Try Again")
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let failure = adw::StatusPage::builder()
            .title("Resources Unavailable")
            .css_classes(["compact"])
            .child(&retry)
            .build();
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(32)
            .height_request(32)
            .build();
        let widget = gtk::Stack::new();
        widget.add_named(&spinner, Some(LOADING));
        // The panel can be made smaller than the cards.
        let scroller = gtk::ScrolledWindow::builder().child(&cards).build();
        widget.add_named(&scroller, Some(CARDS));
        widget.add_named(&failure, Some(FAILED));

        let this = Rc::new(Self {
            widget,
            retry,
            failure,
            cpu,
            memory,
            network,
            tiles,
            processes,
            shown: RefCell::default(),
            has_failed: Cell::new(false),
        });
        let shown = Rc::downgrade(&watch);
        this.widget.connect_map(move |_| {
            if let Some(watch) = shown.upgrade() {
                watch.shown.notify_waiters();
            }
        });
        watch.show_in(&this, &context.runtime, login);
        this
    }

    pub fn has_failed(&self) -> bool {
        self.has_failed.get()
    }

    pub fn fail(&self, error: &Error) {
        self.has_failed.set(true);
        self.failure
            .set_description(Some(&glib::markup_escape_text(&describe(error))));
        // Trying again would not help.
        self.retry
            .set_visible(!matches!(error, Error::NotLinux { .. }));
        self.retry.set_sensitive(true);
        self.widget.set_visible_child_name(FAILED);
    }

    fn show(&self, resources: &Resources) {
        let cores = match resources.cores {
            1 => "1 core".to_owned(),
            cores => format!("{cores} cores"),
        };
        self.cpu.show(resources.cpu, &cores);
        let memory = &resources.memory;
        let [used, total] = [memory.used as f64, memory.total as f64];
        let (scale, unit) = unit(total);
        let detail = format!("{} of {} {unit}", short(used / scale), short(total / scale));
        self.memory.show(memory.share(), &detail);
        let (received, sent) = (resources.received, resources.sent);
        // One unit for both, because there is little space.
        let (scale, unit) = self::unit(received.max(sent));
        let detail = format!(
            "↓ {} ↑ {} {unit}",
            short(received / scale),
            short(sent / scale)
        );
        self.network.show(received + sent, &detail);

        let last = self.shown.replace(Some(resources.clone()));
        let is_new = |changed: fn(&Resources, &Resources) -> bool| {
            last.as_ref().is_none_or(|last| changed(last, resources))
        };
        // Otherwise kept, so that tooltips stay open.
        if is_new(|a, b| (&a.disks, a.swap) != (&b.disks, b.swap)) {
            self.show_tiles(resources);
        }
        if is_new(|a, b| a.processes != b.processes) {
            remove_children(&self.processes);
            for process in &resources.processes {
                self.processes.append(&process_row(process));
            }
        }
        self.widget.set_visible_child_name(CARDS);
    }

    fn show_tiles(&self, resources: &Resources) {
        remove_children(&self.tiles);
        let disks = TILES - usize::from(resources.swap.is_some());
        let all = (resources.disks.len() > disks).then(|| list_disks(&resources.disks));
        for disk in resources.disks.iter().take(disks) {
            let tile = tile(&format!("Disk {}", disk.folder), &disk.space, true);
            tile.set_tooltip_text(all.as_deref());
            self.tiles.append(&tile);
        }
        if let Some(swap) = &resources.swap {
            // Full swap is common, and not a problem by itself.
            self.tiles.append(&tile("Swap", swap, false));
        }
    }
}

type Values = Rc<RefCell<VecDeque<Value>>>;

#[derive(Clone, Copy)]
struct Value {
    time: Instant,
    value: f64,
    /// Whether it was measured without a break since the one before. An answer
    /// that came late is no break, because it covers all the time until then.
    follows: bool,
}

/// A name, one large number, and how it changed lately.
struct GraphCard {
    widget: gtk::Box,
    detail: gtk::Label,
    value: gtk::Label,
    graph: gtk::DrawingArea,
    describe: fn(f64) -> String,
}

impl GraphCard {
    /// Without a `top`, the graph is scaled to its largest value.
    fn new(name: &str, top: Option<f64>, describe: fn(f64) -> String, values: Values) -> Self {
        let title = gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let detail = gtk::Label::builder()
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption", "numeric"])
            .build();
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        line.append(&title);
        line.append(&detail);
        let value = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["resource-value", "numeric"])
            .build();
        let head = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(12)
            .margin_end(12)
            .margin_top(8)
            .build();
        head.append(&line);
        head.append(&value);

        let graph = gtk::DrawingArea::builder()
            .height_request(40)
            .vexpand(true)
            .has_tooltip(true)
            .css_classes(["resource-graph"])
            .build();
        let drawn = values.clone();
        graph.set_draw_func(move |graph, context, width, height| {
            let size = (f64::from(width), f64::from(height));
            // Nothing can be done if drawing fails, and the number is still there.
            let _ = draw(context, &graph.color(), size, &drawn.borrow(), top);
        });
        let hovered = values.clone();
        graph.connect_query_tooltip(move |graph, x, _, keyboard, tooltip| {
            let values = hovered.borrow();
            let Some(newest) = values.back().filter(|_| !keyboard) else {
                return false;
            };
            let from_right = 1.0 - f64::from(x) / f64::from(graph.width().max(1));
            let wanted = HISTORY.mul_f64(from_right.clamp(0.0, 1.0));
            let age = |value: &Value| newest.time - value.time;
            let nearest = values
                .iter()
                .min_by_key(|value| age(value).abs_diff(wanted))
                .filter(|value| age(value).abs_diff(wanted) < TOOLTIP_REACH);
            let Some(nearest) = nearest else {
                return false;
            };
            let ago = match age(nearest).as_secs_f64().round() as u64 {
                0 => "now".to_owned(),
                seconds => format!("{seconds} s ago"),
            };
            tooltip.set_text(Some(&format!("{}, {ago}", describe(nearest.value))));
            true
        });

        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["card"])
            // Keeps the graph inside the round corners.
            .overflow(gtk::Overflow::Hidden)
            .build();
        widget.append(&head);
        widget.append(&graph);
        Self {
            widget,
            detail,
            value,
            graph,
            describe,
        }
    }

    /// The value has to be in the graph already.
    fn show(&self, value: f64, detail: &str) {
        self.detail.set_label(detail);
        self.value.set_label(&(self.describe)(value));
        self.graph.queue_draw();
    }
}

fn add_value(values: &Values, value: f64, follows: bool) {
    let mut values = values.borrow_mut();
    let time = Instant::now();
    values.push_back(Value {
        time,
        value,
        follows,
    });
    // One older value is kept, to draw up to the edge.
    while values.get(1).is_some_and(|old| time - old.time > HISTORY) {
        values.pop_front();
    }
}

/// Draws a line and the area below it, with the newest value at the right.
fn draw(
    context: &gtk::cairo::Context,
    color: &gtk::gdk::RGBA,
    (width, height): (f64, f64),
    values: &VecDeque<Value>,
    top: Option<f64>,
) -> Result<(), gtk::cairo::Error> {
    let Some(newest) = values.back() else {
        return Ok(());
    };
    let largest = values.iter().map(|value| value.value).fold(0.0, f64::max);
    let top = top.unwrap_or_else(|| (largest * 1.2).max(QUIET_NETWORK));
    let point = |value: &Value| {
        let age = (newest.time - value.time).as_secs_f64() / HISTORY.as_secs_f64();
        // Leaves space for the width of the line.
        let y = height - 1.0 - (value.value / top).min(1.0) * (height - 3.0).max(0.0);
        (width * (1.0 - age), y)
    };
    let values: Vec<_> = values.iter().copied().collect();
    let (red, green, blue) = (color.red(), color.green(), color.blue());
    context.set_line_width(2.0);
    context.set_line_join(gtk::cairo::LineJoin::Round);
    // Where the login had ended, a faint dashed line shows that this is on purpose.
    context.set_dash(&[3.0, 5.0], 0.0);
    context.set_source_rgba(red.into(), green.into(), blue.into(), 0.4);
    for pair in values.windows(2).filter(|pair| !pair[1].follows) {
        let ((x1, y1), (x2, y2)) = (point(&pair[0]), point(&pair[1]));
        context.move_to(x1, y1);
        context.line_to(x2, y2);
        context.stroke()?;
    }
    context.set_dash(&[], 0.0);
    for part in values.chunk_by(|_, next| next.follows) {
        let points: Vec<_> = part.iter().map(point).collect();
        let (first, last) = (points[0], points[points.len() - 1]);
        for (x, y) in &points {
            context.line_to(*x, *y);
        }
        context.set_source_rgba(red.into(), green.into(), blue.into(), 1.0);
        context.stroke_preserve()?;
        context.line_to(last.0, height);
        context.line_to(first.0, height);
        context.close_path();
        context.set_source_rgba(red.into(), green.into(), blue.into(), 0.16);
        context.fill()?;
    }
    Ok(())
}

/// How much of a disk or of swap is used.
fn tile(name: &str, space: &Space, warn: bool) -> gtk::Box {
    let share = space.share();
    let warn = warn && share >= ALMOST_FULL;
    let title = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::Middle)
        .css_classes(["heading"])
        .build();
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    line.append(&title);
    if warn {
        let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
        icon.add_css_class("warning");
        line.append(&icon);
        let label = gtk::Label::new(Some("Almost full"));
        label.set_css_classes(&["caption", "warning"]);
        line.append(&label);
    }
    let percent = gtk::Label::builder()
        // Rounded down, so that only a full disk is at 100%.
        .label(format!("{:.0}%", (share * 100.0).floor()))
        .xalign(1.0)
        .hexpand(true)
        .css_classes(["numeric"])
        .build();
    line.append(&percent);
    let bar = bar(name, share);
    if warn {
        bar.add_css_class("almost-full");
    }
    let free = gtk::Label::builder()
        .label(format!(
            "{} free of {}",
            size(space.free),
            size(space.total)
        ))
        .xalign(0.0)
        .css_classes(["dim-label", "caption", "numeric"])
        .build();
    let tile = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["card", "resource-tile"])
        .build();
    tile.append(&line);
    tile.append(&bar);
    tile.append(&free);
    tile
}

fn process_row(process: &Process) -> gtk::Box {
    let name = gtk::Label::builder()
        .label(&process.name)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    let container = gtk::Label::builder()
        .label(process.container.as_deref().unwrap_or_default())
        .ellipsize(pango::EllipsizeMode::End)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let names = gtk::Box::builder().spacing(8).width_request(150).build();
    names.append(&name);
    names.append(&container);
    let bar = bar(&process.name, process.cpu);
    bar.set_width_request(100);
    let number = |text: &str, width| {
        gtk::Label::builder()
            .label(text)
            .xalign(1.0)
            .width_chars(width)
            .css_classes(["numeric"])
            .build()
    };
    let row = gtk::Box::builder().spacing(8).vexpand(true).build();
    row.append(&names);
    row.append(&bar);
    let cpu = format!("{:.1}%", process.cpu * 100.0);
    row.append(&number(&cpu, 6));
    let memory = number(&size(process.memory), 8);
    memory.add_css_class("dim-label");
    row.append(&memory);
    row
}

fn bar(name: &str, share: f64) -> gtk::ProgressBar {
    let bar = gtk::ProgressBar::builder()
        .fraction(share)
        .valign(gtk::Align::Center)
        .css_classes(["resource-bar"])
        .build();
    bar.update_property(&[gtk::accessible::Property::Label(name)]);
    bar
}

/// For servers with more disks than there is space for.
fn list_disks(disks: &[Disk]) -> String {
    let line = |disk: &Disk| {
        let percent = (disk.space.share() * 100.0).floor();
        format!(
            "{}: {percent:.0}%, {} free",
            disk.folder,
            size(disk.space.free)
        )
    };
    disks.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn remove_children(parent: &gtk::Box) {
    while let Some(child) = parent.first_child() {
        parent.remove(&child);
    }
}

fn size(bytes: u64) -> glib::GString {
    glib::format_size(bytes)
}

fn speed(bytes: f64) -> String {
    format!("{}/s", short_size(bytes))
}

/// Never in single bytes, which would take more space and mean less.
fn short_size(bytes: f64) -> String {
    let (scale, unit) = unit(bytes);
    format!("{} {unit}", short(bytes / scale))
}

fn unit(bytes: f64) -> (f64, &'static str) {
    match bytes {
        ..999_500.0 => (1e3, "kB"),
        ..999_500_000.0 => (1e6, "MB"),
        _ => (1e9, "GB"),
    }
}

/// With a decimal only where it matters.
fn short(value: f64) -> String {
    let decimals = usize::from(value < 9.95);
    format!("{value:.decimals$}")
}

#[cfg(test)]
mod tests {
    use super::short_size;

    #[test]
    fn sizes_are_short() {
        assert_eq!(short_size(0.0), "0.0 kB");
        assert_eq!(short_size(903.0), "0.9 kB");
        assert_eq!(short_size(9_960.0), "10 kB");
        assert_eq!(short_size(999_499.0), "999 kB");
        assert_eq!(short_size(999_500.0), "1.0 MB");
        assert_eq!(short_size(2.5e9), "2.5 GB");
    }
}
