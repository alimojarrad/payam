//! Dragging files between the panes, and from and to other apps.

use std::path::PathBuf;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use payam_core::{Entry, FileKind};

use super::{Pane, icon_name};
use crate::location::Location;

/// Files dragged from a pane. Other apps only understand files on this
/// computer, so those are offered as a [`gdk::FileList`] as well.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "PayamDragged")]
struct Dragged {
    from: Location,
    sources: Vec<PathBuf>,
}

/// Files to copy into a folder of the pane they were dropped on.
pub struct Dropped {
    pub from: Location,
    pub sources: Vec<PathBuf>,
    pub folder: PathBuf,
}

/// Lets the user drag the file in `cell`, and drop others on it if it is a
/// folder.
pub fn add_to_cell(pane: &Weak<Pane>, cell: &gtk::Box, item: &gtk::ListItem) {
    let entry = {
        let item = item.downgrade();
        move || {
            let row = item.upgrade()?.item();
            let row = row.and_downcast::<glib::BoxedAnyObject>()?;
            let entry = row.borrow::<Entry>().clone();
            Some(entry)
        }
    };

    let source = gtk::DragSource::new();
    let (weak, dragged) = (pane.clone(), entry.clone());
    source.connect_prepare(move |_, _, _| {
        let (from, folder) = weak.upgrade()?.place()?;
        Some(content(from, folder.join(dragged()?.name)))
    });
    let (weak, dragged) = (pane.clone(), entry.clone());
    source.connect_drag_begin(move |_, drag| {
        if let Some(pane) = weak.upgrade() {
            pane.dragging.set(true);
        }
        if let Some(entry) = dragged() {
            gtk::DragIcon::for_drag(drag)
                .downcast::<gtk::DragIcon>()
                .expect("it is one")
                .set_child(Some(&icon(&entry)));
        }
    });
    let weak = pane.clone();
    source.connect_drag_end(move |_, _, _| {
        if let Some(pane) = weak.upgrade() {
            pane.dragging.set(false);
        }
    });
    cell.add_controller(source);

    let target = drop_target();
    let folder = move || entry().filter(|entry| entry.kind == FileKind::Directory);
    let hovered = folder.clone();
    // Otherwise the pane behind it takes the files.
    target.connect_accept(move |_, drop| has_files(drop) && hovered().is_some());
    target.connect_enter(|target, _, _| {
        highlight_row(target, true);
        gdk::DragAction::COPY
    });
    target.connect_leave(|target| highlight_row(target, false));
    let weak = pane.clone();
    target.connect_drop(move |target, value, _, _| {
        highlight_row(target, false);
        let place = weak.upgrade().zip(folder());
        place.is_some_and(|(pane, folder)| {
            let folder = pane.folder.borrow().join(folder.name);
            pane.receive(value, folder)
        })
    });
    cell.add_controller(target);
}

/// Lets the user drop files anywhere else in the pane, for the open folder.
pub fn add_to_page(pane: &Rc<Pane>, page: &gtk::Widget) {
    let target = drop_target();
    let weak = Rc::downgrade(pane);
    target.connect_accept(move |_, drop| {
        // Its own files are already in this folder.
        let is_own = weak.upgrade().is_none_or(|pane| pane.dragging.get());
        has_files(drop) && !is_own
    });
    let weak = Rc::downgrade(pane);
    target.connect_drop(move |_, value, _, _| {
        weak.upgrade().is_some_and(|pane| {
            let folder = pane.folder.borrow().clone();
            pane.receive(value, folder)
        })
    });
    page.add_controller(target);
}

impl Pane {
    /// Returns `false` if there is nothing to do.
    fn receive(&self, value: &glib::Value, folder: PathBuf) -> bool {
        let Some((here, _)) = self.place() else {
            return false;
        };
        let (from, mut sources) = if let Ok(dragged) = value.get::<Dragged>() {
            (dragged.from, dragged.sources)
        } else if let Ok(list) = value.get::<gdk::FileList>() {
            let files = list.files();
            let paths: Vec<_> = files.iter().filter_map(|file| file.path()).collect();
            if paths.len() < files.len() {
                self.tell("Only files on this computer can be dropped here");
            }
            (Location::Local, paths)
        } else {
            return false;
        };
        if from.is_same_as(&here) {
            // Dropped where they already are, or a folder on itself.
            sources.retain(|path| path.parent() != Some(&folder) && *path != folder);
        }
        if sources.is_empty() {
            return false;
        }
        if let Some(on_drop) = &*self.on_drop.borrow() {
            on_drop(Dropped {
                from,
                sources,
                folder,
            });
        }
        true
    }
}

fn drop_target() -> gtk::DropTarget {
    let target = gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY);
    // The first one that fits is used.
    target.set_types(&[Dragged::static_type(), gdk::FileList::static_type()]);
    target
}

fn has_files(drop: &gdk::Drop) -> bool {
    let formats = drop.formats().union_deserialize_types();
    formats.contains_type(Dragged::static_type())
        || formats.contains_type(gdk::FileList::static_type())
}

fn content(from: Location, path: PathBuf) -> gdk::ContentProvider {
    let files = matches!(from, Location::Local)
        .then(|| gdk::FileList::from_array(&[gio::File::for_path(&path)]))
        .map(|files| gdk::ContentProvider::for_value(&files.to_value()));
    let dragged = Dragged {
        from,
        sources: vec![path],
    };
    let dragged = gdk::ContentProvider::for_value(&dragged.to_value());
    match files {
        Some(files) => gdk::ContentProvider::new_union(&[dragged, files]),
        None => dragged,
    }
}

/// What is shown at the pointer.
fn icon(entry: &Entry) -> gtk::Box {
    let icon = gtk::Box::builder()
        .spacing(8)
        .css_classes(["dragged-file"])
        .build();
    icon.append(&gtk::Image::from_icon_name(icon_name(entry)));
    let name = gtk::Label::builder()
        .label(entry.name.to_string_lossy())
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .max_width_chars(40)
        .build();
    icon.append(&name);
    icon
}

/// The target is only one cell, but the whole row is the folder.
fn highlight_row(target: &gtk::DropTarget, on: bool) {
    let cell = target.widget().and_then(|cell| cell.parent());
    if let Some(row) = cell.and_then(|cell| cell.parent()) {
        match on {
            true => row.add_css_class("drop-folder"),
            false => row.remove_css_class("drop-folder"),
        }
    }
}
