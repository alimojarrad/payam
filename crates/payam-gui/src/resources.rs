//! How busy a server is, as cards in a tab below the panes.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{glib, pango};
use payam_core::{Disk, Error, Process, Resources, Space};
use tokio::sync::Notify;

use crate::location::{Context, Login};
use crate::pane::describe;

const INTERVAL: Duration = Duration::from_secs(1);
/// How much time the graphs show.
const HISTORY: Duration = Duration::from_secs(120);
/// Values further apart are not joined, such as when the tab was hidden.
const GAP: Duration = Duration::from_secs(10);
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

/// What the graphs of one server show. Outlives the tab, so that they are still
/// there when it is opened again.
#[derive(Clone, Default)]
pub struct History {
    cpu: Values,
    memory: Values,
    network: Values,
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
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl ResourcesView {
    pub fn new(context: Rc<Context>, login: Arc<Login>) -> Rc<Self> {
        let percent = |share: f64| format!("{:.0}%", share * 100.0);
        let history = context.history(login.host());
        let cpu = GraphCard::new("CPU", Some(1.0), percent, history.cpu);
        let memory = GraphCard::new("Memory", Some(1.0), percent, history.memory);
        let network = GraphCard::new("Network", None, speed, history.network);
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
            task: RefCell::default(),
        });
        this.watch(context, login);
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

    /// Asks the server again and again, but only while the tab is visible.
    fn watch(self: &Rc<Self>, context: Rc<Context>, login: Arc<Login>) {
        let shown = Rc::new(Notify::new());
        let on_map = shown.clone();
        self.widget.connect_map(move |_| on_map.notify_one());

        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let start = async move { login.connection().resources().await };
            let mut monitor = match context.in_background(start).await {
                Ok(monitor) => monitor,
                Err(error) => {
                    if let Some(this) = weak.upgrade() {
                        this.fail(&error);
                    }
                    return;
                }
            };
            loop {
                while weak.upgrade().is_some_and(|this| !this.widget.is_mapped()) {
                    shown.notified().await;
                }
                let sample = async move { (monitor.sample().await, monitor) };
                let (sample, returned) = context.in_background(sample).await;
                monitor = returned;
                let Some(this) = weak.upgrade() else { return };
                match sample {
                    Ok(resources) => this.show(&resources),
                    Err(error) => return this.fail(&error),
                }
                drop(this);
                glib::timeout_future(INTERVAL).await;
            }
        });
        self.task.replace(Some(task));
    }

    fn show(&self, resources: &Resources) {
        let cores = match resources.cores {
            1 => "1 core".to_owned(),
            cores => format!("{cores} cores"),
        };
        self.cpu.add(resources.cpu, &cores);
        let memory = &resources.memory;
        let detail = format!("{} of {}", size(memory.used), size(memory.total));
        self.memory.add(memory.share(), &detail);
        let (received, sent) = (resources.received, resources.sent);
        let detail = format!("↓ {}  ↑ {}", short_size(received), short_size(sent));
        self.network.add(received + sent, &detail);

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

impl Drop for ResourcesView {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

type Values = Rc<RefCell<VecDeque<(Instant, f64)>>>;

/// A name, one large number, and how it changed lately.
struct GraphCard {
    widget: gtk::Box,
    detail: gtk::Label,
    value: gtk::Label,
    graph: gtk::DrawingArea,
    values: Values,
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
            let Some((newest, _)) = values.back().filter(|_| !keyboard) else {
                return false;
            };
            let from_right = 1.0 - f64::from(x) / f64::from(graph.width().max(1));
            let wanted = HISTORY.mul_f64(from_right.clamp(0.0, 1.0));
            let age = |time: &Instant| newest.duration_since(*time);
            let nearest = values
                .iter()
                .min_by_key(|(time, _)| age(time).abs_diff(wanted))
                .filter(|(time, _)| age(time).abs_diff(wanted) < GAP);
            let Some((time, value)) = nearest else {
                return false;
            };
            let ago = match age(time).as_secs_f64().round() as u64 {
                0 => "now".to_owned(),
                seconds => format!("{seconds} s ago"),
            };
            tooltip.set_text(Some(&format!("{}, {ago}", describe(*value))));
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
            values,
            describe,
        }
    }

    fn add(&self, value: f64, detail: &str) {
        self.detail.set_label(detail);
        self.value.set_label(&(self.describe)(value));
        let mut values = self.values.borrow_mut();
        let now = Instant::now();
        values.push_back((now, value));
        // One older value is kept, to draw up to the edge.
        while values.get(1).is_some_and(|(time, _)| now - *time > HISTORY) {
            values.pop_front();
        }
        self.graph.queue_draw();
    }
}

/// Draws a line and the area below it, with the newest value at the right.
fn draw(
    context: &gtk::cairo::Context,
    color: &gtk::gdk::RGBA,
    (width, height): (f64, f64),
    values: &VecDeque<(Instant, f64)>,
    top: Option<f64>,
) -> Result<(), gtk::cairo::Error> {
    let Some((newest, _)) = values.back() else {
        return Ok(());
    };
    let largest = values.iter().map(|(_, value)| *value).fold(0.0, f64::max);
    let top = top.unwrap_or_else(|| (largest * 1.2).max(QUIET_NETWORK));
    let point = |(time, value): &(Instant, f64)| {
        let age = newest.duration_since(*time).as_secs_f64() / HISTORY.as_secs_f64();
        // Leaves space for the width of the line.
        let y = height - 1.0 - (value / top).min(1.0) * (height - 3.0).max(0.0);
        (width * (1.0 - age), y)
    };
    let values: Vec<_> = values.iter().copied().collect();
    let (red, green, blue) = (color.red(), color.green(), color.blue());
    context.set_line_width(2.0);
    context.set_line_join(gtk::cairo::LineJoin::Round);
    for part in values.chunk_by(|a, b| b.0 - a.0 <= GAP) {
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
    let (unit, name) = match bytes {
        ..999_500.0 => (1e3, "kB"),
        ..999_500_000.0 => (1e6, "MB"),
        _ => (1e9, "GB"),
    };
    let value = bytes / unit;
    let decimals = usize::from(value < 9.95);
    format!("{value:.decimals$} {name}")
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
