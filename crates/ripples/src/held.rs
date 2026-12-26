//! Held deletions: one deck page per connection and side, where each line gets Delete or
//! Restore and the choices are applied together.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use ripples_ipc::{ConnStatus, HeldGroup};

use crate::app::Ui;
use crate::util::{self, spawn};

const INDENT_PER_DEPTH: i32 = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Delete,
    Restore,
}

struct Node {
    /// What a choice on this line applies to.
    paths: Vec<String>,
    /// A folder whose children are listed by the daemon when expanded.
    dir: Option<String>,
    files: u64,
    excluded: RefCell<Excluded>,
    choice: Cell<Option<Choice>>,
    /// None until the line is expanded.
    children: RefCell<Option<Vec<Rc<Node>>>>,
    parent: Weak<Node>,
    row: RefCell<Option<adw::PreferencesRow>>,
    delete: gtk::ToggleButton,
    restore: gtk::ToggleButton,
    /// Set while buttons are changed in code.
    quiet: Cell<bool>,
}

impl Node {
    fn show(&self) {
        self.quiet.set(true);
        self.delete.set_active(self.choice.get() == Some(Choice::Delete));
        self.restore.set_active(self.choice.get() == Some(Choice::Restore));
        self.quiet.set(false);
        let detail = match self.excluded.borrow().note() {
            Some(n) => format!("{} \u{b7} {}", files_text(self.files), glib::markup_escape_text(&n)),
            None => files_text(self.files),
        };
        let mixed = self.is_mixed();
        if let Some(r) = self.row.borrow().as_ref().and_then(|r| r.downcast_ref::<adw::ExpanderRow>().cloned()) {
            r.set_subtitle(&if mixed { format!("Mixed \u{b7} {detail}") } else { detail });
        }
    }

    fn is_mixed(&self) -> bool {
        self.choice.get().is_none() && self.children.borrow().iter().flatten().any(|k| k.choice.get().is_some() || k.is_mixed())
    }

    fn set_down(&self, c: Option<Choice>) {
        self.choice.set(c);
        for k in self.children.borrow().iter().flatten() {
            k.set_down(c);
        }
        self.show();
    }

    /// A folder whose children all agree takes their choice; otherwise it has none.
    fn settle_up(&self) {
        let Some(p) = self.parent.upgrade() else { return };
        let agreed = {
            let kids = p.children.borrow();
            let kids = kids.as_deref().unwrap_or_default();
            let first = kids.first().and_then(|k| k.choice.get());
            if kids.iter().all(|k| k.choice.get() == first) { first } else { None }
        };
        p.choice.set(agreed);
        p.show();
        p.settle_up();
    }

    /// Paths to send: a decided line stands for everything under it.
    fn collect(&self, delete: &mut Vec<String>, restore: &mut Vec<String>, excluded: &mut Vec<Excluded>) {
        match self.choice.get() {
            Some(Choice::Delete) => {
                delete.extend(self.paths.iter().cloned());
                excluded.push(self.excluded.borrow().clone());
            }
            Some(Choice::Restore) => restore.extend(self.paths.iter().cloned()),
            None => {
                for k in self.children.borrow().iter().flatten() {
                    k.collect(delete, restore, excluded);
                }
            }
        }
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn files_text(n: u64) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// Entries on the server that this device excludes and a delete would take along.
#[derive(Clone, Default)]
struct Excluded {
    /// Folders holding them.
    folders: Vec<String>,
    /// Some of them, relative to their folder.
    names: Vec<String>,
    total: u64,
}

impl Excluded {
    fn of(folder: &str, paths: &[String], total: u64) -> Self {
        if total == 0 {
            return Self::default();
        }
        let names = paths.iter().take(3).map(|x| x.strip_prefix(folder).unwrap_or(x).trim_matches('/').to_string()).collect();
        Excluded { folders: vec![name_of(folder).to_string()], names, total }
    }

    fn sum<'a>(parts: impl IntoIterator<Item = &'a Excluded>) -> Self {
        let mut out = Self::default();
        for p in parts {
            out.folders.extend(p.folders.iter().cloned());
            out.names.extend(p.names.iter().cloned());
            out.total += p.total;
        }
        out.names.truncate(3);
        out
    }

    /// "Raw", "Raw and Old", or "Raw, Old, and 4 more".
    fn list(&self) -> String {
        let mut names = self.names.clone();
        let more = self.total.saturating_sub(names.len() as u64);
        if more > 0 {
            names.push(format!("{more} more"));
        }
        util::list(&names)
    }

    fn note(&self) -> Option<String> {
        (self.total > 0).then(|| format!("Also holds {}, which this device doesn't sync", self.list()))
    }
}

/// A connection-relative path with dim separators and a bold last part.
fn path_markup(path: &str) -> String {
    let parts: Vec<String> = path.split('/').map(|p| glib::markup_escape_text(p).to_string()).collect();
    let n = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| if i + 1 == n { format!("<b>{p}</b>") } else { p })
        .collect::<Vec<_>>()
        .join("<span alpha=\"55%\"> / </span>")
}

type Child = (String, bool, u64, Excluded);

struct Line {
    title: String,
    subtitle: Option<String>,
    paths: Vec<String>,
    dir: Option<String>,
    files: u64,
    excluded: Excluded,
    /// Children known up front: (path, is_dir, files, excluded).
    members: Option<Vec<Child>>,
}

fn line_for(g: &HeldGroup, conn_name: &str) -> Line {
    let members: Vec<Child> = g.members.iter().map(|m| (m.path.clone(), m.is_dir, m.files, Excluded::of(&m.path, &m.excluded, m.excluded_total))).collect();
    let excluded = Excluded::sum(members.iter().map(|m| &m.3));
    let paths = g.members.iter().map(|m| m.path.clone()).collect();
    match g.kind.as_str() {
        "contents" => Line { title: format!("Contents of {}", path_markup(&g.path)), subtitle: None, paths, dir: None, files: g.files, excluded, members: Some(members) },
        "everything" => Line {
            title: format!("Everything in {}", glib::markup_escape_text(conn_name)),
            subtitle: None,
            paths,
            dir: None,
            files: g.files,
            excluded,
            members: Some(members),
        },
        "files" => {
            let mut names: Vec<String> = g.members.iter().map(|m| name_of(&m.path).to_string()).collect();
            if names.len() > 4 {
                let more = format!("{} more", names.len() - 3);
                names.splice(3.., [more]);
            }
            let shown = util::list(&names);
            Line { title: format!("{} in {}", files_text(g.files), path_markup(&g.path)), subtitle: Some(shown), paths, dir: None, files: g.files, excluded, members: None }
        }
        _ => {
            let is_dir = g.members.first().is_some_and(|m| m.is_dir);
            Line {
                title: path_markup(&g.path),
                subtitle: (!is_dir).then(String::new),
                paths,
                dir: is_dir.then(|| g.path.clone()),
                files: g.files,
                excluded,
                members: None,
            }
        }
    }
}

fn add_line(ui: &Rc<Ui>, conn: &str, line: Line, parent: Weak<Node>, depth: u32, add: &dyn Fn(&gtk::Widget)) -> Rc<Node> {
    let delete = gtk::ToggleButton::builder().label("Delete").valign(gtk::Align::Center).build();
    let restore = gtk::ToggleButton::builder().label("Restore").valign(gtk::Align::Center).build();
    let linked = gtk::Box::builder().css_classes(["linked"]).valign(gtk::Align::Center).build();
    linked.append(&delete);
    linked.append(&restore);
    let inherited = parent.upgrade().and_then(|p| p.choice.get());
    let node = Rc::new(Node {
        paths: line.paths,
        dir: line.dir,
        files: line.files,
        excluded: RefCell::new(line.excluded),
        choice: Cell::new(inherited),
        children: RefCell::new(None),
        parent,
        row: RefCell::default(),
        delete: delete.clone(),
        restore: restore.clone(),
        quiet: Cell::new(false),
    });
    for (b, c) in [(&delete, Choice::Delete), (&restore, Choice::Restore)] {
        let w = Rc::downgrade(&node);
        b.connect_toggled(move |b| {
            let Some(n) = w.upgrade() else { return };
            if n.quiet.get() {
                return;
            }
            n.set_down(if b.is_active() { Some(c) } else { None });
            n.settle_up();
        });
    }
    let indent = gtk::Box::builder().width_request(depth as i32 * INDENT_PER_DEPTH).build();
    let expandable = node.dir.is_some() || line.members.is_some();
    let row: adw::PreferencesRow = if expandable {
        let row = adw::ExpanderRow::builder().title(line.title.as_str()).subtitle(files_text(node.files)).use_markup(true).build();
        row.add_prefix(&indent);
        row.add_suffix(&linked);
        let (ui, conn, w) = (ui.clone(), conn.to_string(), Rc::downgrade(&node));
        let members = RefCell::new(line.members);
        row.connect_expanded_notify(move |r| {
            let Some(n) = w.upgrade() else { return };
            if !r.is_expanded() || n.children.borrow().is_some() {
                return;
            }
            *n.children.borrow_mut() = Some(Vec::new());
            let (ui, conn, r, members) = (ui.clone(), conn.clone(), r.clone(), members.borrow_mut().take());
            spawn(async move {
                let kids = match (members, &n.dir) {
                    (Some(m), _) => m,
                    (None, Some(dir)) => match ui.daemon.synced_children(&conn, dir).await {
                        Ok(k) => {
                            let excluded = if n.excluded.borrow().total > 0 { ui.daemon.excluded_under(&conn, dir).await } else { Vec::new() };
                            let under = |p: &str| excluded.iter().filter(|x| x.strip_prefix(p).is_some_and(|r| r.starts_with('/'))).cloned().collect::<Vec<_>>();
                            k.into_iter()
                                .map(|(p, d, f)| {
                                    let x = under(&p);
                                    let e = Excluded::of(&p, &x, x.len() as u64);
                                    (p, d, f, e)
                                })
                                .collect()
                        }
                        Err(e) => {
                            r.add_row(&adw::ActionRow::builder().title(e.as_str()).use_markup(false).sensitive(false).build());
                            return;
                        }
                    },
                    (None, None) => Vec::new(),
                };
                let mut nodes = Vec::new();
                for (p, d, f, excluded) in kids {
                    let line = Line {
                        title: format!("<b>{}</b>", glib::markup_escape_text(name_of(&p))),
                        subtitle: (!d).then(String::new),
                        paths: vec![p.clone()],
                        dir: d.then(|| p.clone()),
                        files: f,
                        excluded,
                        members: None,
                    };
                    let add_row = |w: &gtk::Widget| r.add_row(w);
                    nodes.push(add_line(&ui, &conn, line, Rc::downgrade(&n), depth + 1, &add_row));
                }
                *n.children.borrow_mut() = Some(nodes);
            });
        });
        row.upcast()
    } else {
        let row = adw::ActionRow::builder().title(line.title.as_str()).use_markup(true).build();
        if let Some(s) = line.subtitle.filter(|s| !s.is_empty()) {
            row.set_subtitle(&glib::markup_escape_text(&s));
        }
        row.add_prefix(&indent);
        row.add_suffix(&linked);
        row.upcast()
    };
    add(row.upcast_ref());
    *node.row.borrow_mut() = Some(row);
    node.show();
    node
}

pub const SIDES: [&str; 2] = ["local", "remote"];

/// Chosen paths to delete, to restore, and to delete except for what this device excludes.
pub type OnApply = Rc<dyn Fn(Vec<String>, Vec<String>, Vec<String>)>;

/// The deck page for `c`'s held deletions on `side`, if any. `on_apply` gets the choices
/// once confirmed.
pub fn page(ui: &Rc<Ui>, c: &ConnStatus, side: &str, on_apply: OnApply) -> Option<gtk::Widget> {
    let heading = if side == "local" { "Deleted on this device" } else { "Deleted on the server" };
    {
        let groups: Vec<&HeldGroup> = c.held.iter().filter(|g| g.deleted_on == side).collect();
        if groups.is_empty() {
            return None;
        }
        let total: u64 = groups.iter().map(|g| g.files).sum();
        let (here, other) = if side == "local" { ("this device", "the server") } else { ("the server", "this device") };
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build();
        content.append(&gtk::Label::builder().label(heading).xalign(0.0).wrap(true).css_classes(["title-2"]).build());
        content.append(&gtk::Label::builder().label(c.name.as_str()).xalign(0.0).css_classes(["dim-label"]).build());
        content.append(
            &gtk::Label::builder()
                .label(format!(
                    "{} {} deleted on {here}. <b>Delete</b> removes {them} from {other} too. <b>Restore</b> copies {them} back to {here}.",
                    if total == 0 { "Folders".to_string() } else { files_text(total) },
                    if total == 1 { "was" } else { "were" },
                    them = if total == 1 { "it" } else { "them" }
                ))
                .use_markup(true)
                .wrap(true)
                .xalign(0.0)
                .build(),
        );
        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let mut roots = Vec::new();
        for g in groups {
            let add = |w: &gtk::Widget| list.append(w);
            roots.push(add_line(ui, &c.id, line_for(g, &c.name), Weak::new(), 0, &add));
        }
        content.append(&list);
        content.append(&gtk::Label::builder().label("Items without a choice stay waiting.").xalign(0.0).wrap(true).css_classes(["dim-label"]).build());
        let roots = Rc::new(roots);
        let all_delete = gtk::Button::builder().label("Delete all").build();
        let all_restore = gtk::Button::builder().label("Restore all").build();
        let apply = gtk::Button::builder().label("Apply").css_classes(["suggested-action"]).build();
        let bar = gtk::Box::builder().spacing(12).halign(gtk::Align::End).build();
        bar.append(&all_delete);
        bar.append(&all_restore);
        bar.append(&apply);
        content.append(&bar);
        for (b, choice) in [(&all_delete, Choice::Delete), (&all_restore, Choice::Restore)] {
            let roots = roots.clone();
            b.connect_clicked(move |_| {
                for r in roots.iter() {
                    r.set_down(Some(choice));
                }
            });
        }
        apply.connect_clicked(move |b| {
            let (mut delete, mut restore, mut excluded) = (Vec::new(), Vec::new(), Vec::new());
            for r in roots.iter() {
                r.collect(&mut delete, &mut restore, &mut excluded);
            }
            if delete.is_empty() && restore.is_empty() {
                return;
            }
            let excluded = Excluded::sum(&excluded);
            let (on_apply, b) = (on_apply.clone(), b.clone());
            spawn(async move {
                if excluded.total > 0 {
                    let list = excluded.list();
                    let (heading, keep) = match excluded.total {
                        1 => (format!("Delete {list} too?"), format!("Keep {list}")),
                        _ => ("Delete unsynced items too?".to_string(), "Keep unsynced items".to_string()),
                    };
                    let body = match excluded.folders.as_slice() {
                        [one] => format!("{one} also holds {list}, which this device doesn't sync."),
                        _ => format!("The chosen folders also hold {list}, which this device doesn't sync."),
                    };
                    match util::keep_or_delete(&b, &heading, &body, &keep).await.as_str() {
                        "keep" => on_apply(Vec::new(), restore, delete),
                        "delete" => on_apply(delete, restore, Vec::new()),
                        _ => {}
                    }
                    return;
                }
                if !delete.is_empty() && !util::confirm(&b, "Delete files?", &format!("The chosen items are removed from {other} too."), "Delete").await {
                    return;
                }
                on_apply(delete, restore, Vec::new());
            });
        });
        let clamp = adw::Clamp::builder().maximum_size(600).child(&content).build();
        Some(gtk::ScrolledWindow::builder().child(&clamp).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).hexpand(true).build().upcast())
    }
}
