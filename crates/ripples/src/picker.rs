//! One folder browser for both sides, and the merged tree for choosing what to sync.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use ripples_ipc::pattern::{matches_pattern, parse_no_sync};

use crate::app::Ui;
use crate::util::{self, spawn};

#[derive(Clone)]
pub enum Location {
    Local(PathBuf),
    /// Relative to the account's files root.
    Remote(String),
}

impl Location {
    fn child(&self, name: &str) -> Location {
        match self {
            Location::Local(p) => Location::Local(p.join(name)),
            Location::Remote(r) if r.is_empty() => Location::Remote(name.to_string()),
            Location::Remote(r) => Location::Remote(format!("{r}/{name}")),
        }
    }

    fn resolve(&self, segments: &[String]) -> Location {
        segments.iter().fold(self.clone(), |l, s| l.child(s))
    }
}

fn local_subdirs(path: &Path) -> Vec<String> {
    std::fs::read_dir(path)
        .map(|rd| rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

async fn subdirs(ui: &Ui, at: &Location) -> Result<Vec<String>, String> {
    let mut names = match at {
        Location::Local(p) => {
            let p = p.clone();
            gio::spawn_blocking(move || local_subdirs(&p)).await.map_err(|_| "listing failed".to_string())?
        }
        Location::Remote(r) => ui.daemon.remote_folders(r).await?,
    };
    names.sort_by_key(|n| n.to_lowercase());
    Ok(names)
}

/// Opens the browser at `root` + `start`; `on_selected` gets the chosen location.
pub fn choose(ui: &Rc<Ui>, parent: &impl IsA<gtk::Widget>, root: Location, root_label: &str, start: Vec<String>, on_selected: impl Fn(Location) + 'static) {
    let path_label = gtk::Label::builder().css_classes(["heading"]).xalign(0.0).wrap(true).hexpand(true).valign(gtk::Align::Start).build();
    let path_scroller = gtk::ScrolledWindow::builder()
        .child(&path_label)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(80)
        .propagate_natural_height(true)
        .hexpand(true)
        .build();
    let up = gtk::Button::builder().icon_name("go-up-symbolic").valign(gtk::Align::Start).build();
    let new_folder = gtk::Button::builder().icon_name("folder-new-symbolic").valign(gtk::Align::Start).tooltip_text("New folder").build();
    let spinner = gtk::Spinner::builder().visible(false).valign(gtk::Align::Start).build();
    let header_row = gtk::Box::builder().spacing(6).build();
    header_row.append(&up);
    header_row.append(&new_folder);
    header_row.append(&path_scroller);
    header_row.append(&spinner);
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let scroller = gtk::ScrolledWindow::builder().child(&list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    let select = gtk::Button::builder().css_classes(["suggested-action"]).build();
    let cancel = gtk::Button::builder().label("Cancel").build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    content.append(&header_row);
    content.append(&scroller);
    let buttons = gtk::Box::builder().spacing(12).halign(gtk::Align::End).margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&select);
    let outer = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    outer.append(&content);
    outer.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    outer.append(&buttons);
    let tv = adw::ToolbarView::builder().content(&outer).build();
    tv.add_top_bar(&adw::HeaderBar::builder().show_start_title_buttons(false).show_end_title_buttons(false).build());
    let dialog = adw::Dialog::builder().title("Choose folder").content_width(420).content_height(560).child(&tv).build();

    struct State {
        ui: Rc<Ui>,
        root: Location,
        root_label: String,
        segments: RefCell<Vec<String>>,
        generation: Cell<u64>,
        list: gtk::ListBox,
        path_label: gtk::Label,
        up: gtk::Button,
        select: gtk::Button,
        spinner: gtk::Spinner,
    }
    let st = Rc::new(State {
        ui: ui.clone(),
        root,
        root_label: root_label.to_string(),
        segments: RefCell::new(start),
        generation: Cell::new(0),
        list,
        path_label,
        up: up.clone(),
        select: select.clone(),
        spinner,
    });
    fn current(st: &State) -> Location {
        st.root.resolve(&st.segments.borrow())
    }
    fn refresh(st: Rc<State>) {
        st.list.remove_all();
        let segs = st.segments.borrow().clone();
        st.path_label.set_label(&match current(&st) {
            Location::Local(p) => util::tilde(&p),
            Location::Remote(_) if segs.is_empty() => format!("{}/", st.root_label),
            Location::Remote(_) => format!("{}/{}/", st.root_label, segs.join("/")),
        });
        st.up.set_sensitive(!segs.is_empty());
        let name = segs.last().cloned().unwrap_or_else(|| st.root_label.clone());
        st.select.set_label(&format!("Select \u{201c}{name}\u{201d}"));
        st.spinner.set_visible(true);
        st.spinner.start();
        st.generation.set(st.generation.get() + 1);
        let generation = st.generation.get();
        spawn(async move {
            let at = current(&st);
            let result = subdirs(&st.ui, &at).await;
            if st.generation.get() != generation {
                return;
            }
            st.spinner.stop();
            st.spinner.set_visible(false);
            let names = match result {
                Ok(n) => n,
                Err(e) => {
                    st.list.append(&adw::ActionRow::builder().title(glib::markup_escape_text(&e).as_str()).sensitive(false).build());
                    return;
                }
            };
            if names.is_empty() {
                st.list.append(&adw::ActionRow::builder().title("No subfolders here").sensitive(false).build());
                return;
            }
            for n in names {
                let row = adw::ActionRow::builder().title(n.as_str()).use_markup(false).activatable(true).build();
                row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                let st2 = st.clone();
                row.connect_activated(move |_| {
                    st2.segments.borrow_mut().push(n.clone());
                    refresh(st2.clone());
                });
                st.list.append(&row);
            }
        });
    }
    {
        let st = st.clone();
        up.connect_clicked(move |_| {
            st.segments.borrow_mut().pop();
            refresh(st.clone());
        });
    }
    {
        let (st, dialog) = (st.clone(), dialog.clone());
        new_folder.connect_clicked(move |_| {
            let entry = gtk::Entry::builder().placeholder_text("Folder name").activates_default(true).build();
            let d = adw::AlertDialog::builder().heading("New folder").extra_child(&entry).build();
            d.add_response("cancel", "Cancel");
            d.add_response("create", "Create");
            d.set_response_appearance("create", adw::ResponseAppearance::Suggested);
            d.set_default_response(Some("create"));
            d.set_close_response("cancel");
            let (st, dialog) = (st.clone(), dialog.clone());
            spawn(async move {
                if d.choose_future(Some(&dialog)).await != "create" {
                    return;
                }
                let name = entry.text().trim().to_string();
                if name.is_empty() {
                    return;
                }
                let r = match current(&st).child(&name) {
                    Location::Local(p) => std::fs::create_dir(&p).map_err(|e| e.to_string()),
                    Location::Remote(r) => st.ui.daemon.create_remote_folder(&r).await,
                };
                match r {
                    Ok(()) => refresh(st.clone()),
                    Err(e) => util::error(&dialog, "Couldn't create folder", &e),
                }
            });
        });
    }
    {
        let (st, dialog) = (st.clone(), dialog.clone());
        select.connect_clicked(move |_| {
            on_selected(current(&st));
            dialog.close();
        });
    }
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    refresh(st);
    dialog.present(Some(parent));
}

/// Segments of the home folder, where the local browser starts.
pub fn home_segments() -> Vec<String> {
    glib::home_dir()
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

const CHECK_CONCURRENCY: usize = 4;
const INDENT_PER_DEPTH: i32 = 20;

struct Entry {
    name: String,
    /// Connection-relative, without slashes at either end.
    rel: String,
    local: Option<PathBuf>,
    remote: Option<String>,
    excluded_globally: bool,
}

/// Shared by every node of one tree.
struct Tree {
    ui: Rc<Ui>,
    globals: Vec<String>,
    own: Vec<String>,
    /// Connection-relative folders the user unchecked.
    unchecked: Rc<RefCell<HashSet<String>>>,
    checks_running: Cell<usize>,
}

async fn merged_children(tree: &Tree, local: Option<&Path>, remote: Option<&str>, rel: &str) -> Vec<Entry> {
    let local_names = match local {
        Some(p) => subdirs(&tree.ui, &Location::Local(p.to_path_buf())).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let remote_names = match remote {
        Some(r) => subdirs(&tree.ui, &Location::Remote(r.to_string())).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let no_sync = local.map(|p| std::fs::read_to_string(p.join(".no-sync")).map(|c| parse_no_sync(&c)).unwrap_or_default()).unwrap_or_default();
    let mut by_name: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for n in local_names {
        by_name.entry(n).or_default().0 = true;
    }
    for n in remote_names {
        by_name.entry(n).or_default().1 = true;
    }
    let mut out: Vec<Entry> = by_name
        .into_iter()
        .map(|(name, (l, r))| {
            let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let excluded_globally = no_sync.contains(&name) || tree.own.contains(&child_rel) || tree.globals.iter().any(|g| matches_pattern(g, &child_rel, &name, true));
            Entry {
                local: l.then(|| local.unwrap().join(&name)),
                remote: r.then(|| if remote.unwrap().is_empty() { name.clone() } else { format!("{}/{name}", remote.unwrap()) }),
                rel: child_rel,
                excluded_globally,
                name,
            }
        })
        .collect();
    out.sort_by_key(|e| e.name.to_lowercase());
    out
}

fn node(tree: Rc<Tree>, e: Entry, depth: u32) -> gtk::Widget {
    let check = gtk::CheckButton::new();
    check.set_margin_start(depth as i32 * INDENT_PER_DEPTH);
    let chosen_out = tree.unchecked.borrow().contains(&e.rel);
    check.set_active(!e.excluded_globally && !chosen_out);
    check.set_sensitive(!e.excluded_globally);
    if e.excluded_globally {
        let row = adw::ActionRow::builder().title(e.name.as_str()).use_markup(false).build();
        row.add_prefix(&check);
        return row.upcast();
    }
    let row = adw::ExpanderRow::builder().title(e.name.as_str()).use_markup(false).enable_expansion(false).build();
    row.add_prefix(&check);
    let spinner = gtk::Spinner::builder().spinning(true).build();
    row.add_suffix(&spinner);
    let e = Rc::new(e);
    let children: Rc<RefCell<Option<Vec<Entry>>>> = Rc::default();
    let child_widgets: Rc<RefCell<Vec<gtk::Widget>>> = Rc::default();
    let has_children = Rc::new(Cell::new(false));
    // Turning expansion on also emits notify::expanded; that one isn't the user's.
    let quiet = Rc::new(Cell::new(false));
    let enable = {
        let (row, quiet) = (row.clone(), quiet.clone());
        move || {
            quiet.set(true);
            row.set_enable_expansion(true);
            row.set_expanded(false);
            quiet.set(false);
        }
    };
    {
        let (tree, e, row, spinner, check, children, has_children, enable) = (tree.clone(), e.clone(), row.clone(), spinner, check.clone(), children.clone(), has_children.clone(), enable.clone());
        spawn(async move {
            while tree.checks_running.get() >= CHECK_CONCURRENCY {
                glib::timeout_future(Duration::from_millis(25)).await;
            }
            tree.checks_running.set(tree.checks_running.get() + 1);
            let found = merged_children(&tree, e.local.as_deref(), e.remote.as_deref(), &e.rel).await;
            tree.checks_running.set(tree.checks_running.get() - 1);
            row.remove(&spinner);
            if !found.is_empty() {
                *children.borrow_mut() = Some(found);
                has_children.set(true);
                if check.is_active() {
                    enable();
                }
            }
        });
    }
    {
        let (tree, children, child_widgets, quiet) = (tree.clone(), children.clone(), child_widgets.clone(), quiet.clone());
        row.connect_expanded_notify(move |r| {
            if quiet.get() || !r.is_expanded() {
                return;
            }
            let Some(found) = children.borrow_mut().take() else { return };
            for c in found {
                let w = node(tree.clone(), c, depth + 1);
                r.add_row(&w);
                child_widgets.borrow_mut().push(w);
            }
        });
    }
    {
        let (tree, e, row) = (tree.clone(), e.clone(), row.clone());
        check.connect_toggled(move |cb| {
            if cb.is_active() {
                tree.unchecked.borrow_mut().remove(&e.rel);
                for w in child_widgets.borrow().iter() {
                    w.set_sensitive(true);
                }
                if has_children.get() {
                    enable();
                }
            } else {
                tree.unchecked.borrow_mut().insert(e.rel.clone());
                for w in child_widgets.borrow().iter() {
                    w.set_sensitive(false);
                }
                row.set_expanded(false);
                row.set_enable_expansion(false);
            }
        });
    }
    row.upcast()
}

/// Fills `list` with the folders of both sides; `unchecked` collects the folders to exclude.
pub fn merged_tree(ui: &Rc<Ui>, list: &gtk::ListBox, local: Option<PathBuf>, remote: Option<String>, globals: Vec<String>, unchecked: Rc<RefCell<HashSet<String>>>) {
    let own = local.as_deref().map(ripples_ipc::config::own_dirs_in).unwrap_or_default();
    let tree = Rc::new(Tree { ui: ui.clone(), globals, own, unchecked, checks_running: Cell::new(0) });
    let list = list.clone();
    spawn(async move {
        let found = merged_children(&tree, local.as_deref(), remote.as_deref(), "").await;
        if found.is_empty() {
            list.append(&adw::ActionRow::builder().title("No subfolders here").sensitive(false).build());
            return;
        }
        for e in found {
            list.append(&node(tree.clone(), e, 0));
        }
    });
}
