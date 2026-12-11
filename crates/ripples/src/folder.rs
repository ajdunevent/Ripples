use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use ripples_ipc::config::{SyncConnection, SyncDirection, DEFAULT_EXCLUDE_PATTERNS};

use crate::app::Ui;
use crate::picker::{self, Location};
use crate::util::{self, spawn};

const DIRECTIONS: [(SyncDirection, &str, &str); 3] = [
    (SyncDirection::Bidirectional, "Bidirectional", "Changes sync in both directions. Conflicting edits ask which to keep."),
    (
        SyncDirection::UploadOnly,
        "Upload only",
        "Only local changes are sent. Synced files changed or deleted remotely are restored from the local copy. Remote-only files are ignored.",
    ),
    (
        SyncDirection::DownloadOnly,
        "Download only",
        "Only remote changes are received. Synced files changed or deleted locally are restored from the remote copy. Local-only files are ignored.",
    ),
];

/// Splits connection patterns into folders the tree can show unchecked (`/a/b` or `/a/b/`)
/// and everything else, which is kept as is.
fn split_patterns(patterns: &[String]) -> (HashSet<String>, Vec<String>) {
    let mut folders = HashSet::new();
    let mut other = Vec::new();
    for p in patterns {
        match p.strip_prefix('/').map(|r| r.trim_end_matches('/')) {
            Some(r) if !r.is_empty() && !r.contains(['*', '?']) => {
                folders.insert(r.to_string());
            }
            _ => other.push(p.clone()),
        }
    }
    (folders, other)
}

fn remote_display(subpath: &str) -> String {
    util::remote_display(subpath)
}

fn overlaps_local(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn overlaps_remote(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_matches('/'), b.trim_matches('/'));
    a.is_empty() || b.is_empty() || a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

pub fn show(ui: &Rc<Ui>, editing: Option<SyncConnection>) {
    let chosen_local: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(editing.as_ref().map(|c| c.local_path.clone())));
    let chosen_remote: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(editing.as_ref().map(|c| c.remote_subpath.trim_matches('/').to_string())));
    let (unchecked, other_patterns) = split_patterns(editing.as_ref().map(|c| c.excluded_subpaths.as_slice()).unwrap_or(&[]));
    let unchecked = Rc::new(RefCell::new(unchecked));

    let label = |text: String| gtk::Label::builder().label(text).css_classes(["dim-label"]).wrap(true).xalign(0.0).build();
    let local_label = label(chosen_local.borrow().as_ref().map(|p| util::tilde(p)).unwrap_or_else(|| "No folder chosen yet".into()));
    let remote_label = label(chosen_remote.borrow().as_ref().map(|s| remote_display(s)).unwrap_or_else(|| "No folder chosen yet".into()));
    let choose_local = gtk::Button::builder().label("Choose Local Folder\u{2026}").build();
    let choose_remote = gtk::Button::builder().label("Choose Remote Folder\u{2026}").build();
    let overlap = gtk::Label::builder().css_classes(["error"]).wrap(true).xalign(0.0).visible(false).build();
    let next = gtk::Button::builder().label("Next").css_classes(["suggested-action"]).sensitive(false).build();
    let cancel1 = gtk::Button::builder().label("Cancel").build();

    let fields = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(24).margin_bottom(24).margin_start(24).margin_end(24).vexpand(true).build();
    let heading = |t: &str| gtk::Label::builder().label(t).xalign(0.0).css_classes(["heading"]).build();
    fields.append(&heading("Local folder"));
    fields.append(&choose_local);
    fields.append(&local_label);
    fields.append(&heading("Remote folder"));
    fields.append(&choose_remote);
    fields.append(&remote_label);
    fields.append(&heading("Sync direction"));
    let first = gtk::CheckButton::builder().label(DIRECTIONS[0].1).build();
    let checks: Vec<gtk::CheckButton> = DIRECTIONS
        .iter()
        .enumerate()
        .map(|(i, d)| if i == 0 { first.clone() } else { gtk::CheckButton::builder().label(d.1).group(&first).build() })
        .collect();
    let direction_text = label(String::new());
    let selected = Rc::new(std::cell::Cell::new(editing.as_ref().and_then(|c| DIRECTIONS.iter().position(|d| d.0 == c.direction)).unwrap_or(0)));
    for (i, c) in checks.iter().enumerate() {
        fields.append(c);
        let (t, selected) = (direction_text.clone(), selected.clone());
        c.connect_toggled(move |c| {
            if c.is_active() {
                selected.set(i);
                t.set_label(DIRECTIONS[i].2);
            }
        });
    }
    checks[selected.get()].set_active(true);
    direction_text.set_label(DIRECTIONS[selected.get()].2);
    fields.append(&direction_text);
    fields.append(&overlap);

    let row1 = gtk::Box::builder().spacing(12).halign(gtk::Align::End).margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    row1.append(&cancel1);
    row1.append(&next);
    let page1 = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    page1.append(&gtk::ScrolledWindow::builder().child(&fields).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
    page1.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    page1.append(&row1);

    let cancel2 = gtk::Button::builder().label("Cancel").build();
    let save = gtk::Button::builder().label("Save").css_classes(["suggested-action"]).build();
    let tree_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let tree_scroller = gtk::ScrolledWindow::builder().child(&tree_list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    let content2 = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(24).margin_bottom(12).margin_start(24).margin_end(24).build();
    content2.append(&heading("Choose What to Sync"));
    content2.append(&label("Uncheck any folders you don't want included. Everything is included by default.".into()));
    content2.append(&tree_scroller);
    let row2 = gtk::Box::builder().spacing(12).halign(gtk::Align::End).margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    row2.append(&cancel2);
    row2.append(&save);
    let page2 = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    page2.append(&content2);
    page2.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    page2.append(&row2);

    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::SlideLeftRight).vexpand(true).build();
    stack.add_named(&page1, Some("page1"));
    stack.add_named(&page2, Some("page2"));
    let tv = adw::ToolbarView::builder().content(&stack).build();
    tv.add_top_bar(&adw::HeaderBar::builder().show_start_title_buttons(false).show_end_title_buttons(false).build());
    let dialog = adw::Dialog::builder()
        .title(if editing.is_some() { "Edit Folder" } else { "Add Folder to Sync" })
        .content_width(420)
        .content_height(560)
        .child(&tv)
        .build();

    let editing_id = editing.as_ref().map(|c| c.id.clone());
    let revalidate = {
        let (ui, chosen_local, chosen_remote, overlap, next, editing_id) = (ui.clone(), chosen_local.clone(), chosen_remote.clone(), overlap.clone(), next.clone(), editing_id.clone());
        Rc::new(move || {
            let cfg = ui.config.borrow();
            let account = cfg.active_account_id.clone().unwrap_or_default();
            let (l, r) = (chosen_local.borrow().clone(), chosen_remote.borrow().clone());
            let clash = cfg.connections.iter().filter(|c| c.account_id == account && Some(&c.id) != editing_id.as_ref()).find(|c| {
                l.as_deref().is_some_and(|l| overlaps_local(l, &c.local_path)) || r.as_deref().is_some_and(|r| overlaps_remote(r, &c.remote_subpath))
            });
            match clash {
                Some(c) => {
                    overlap.set_label(&format!("This overlaps with the existing \u{201c}{}\u{201d} connection -- one folder can't be synced by two connections at once.", c.name));
                    overlap.set_visible(true);
                    next.set_sensitive(false);
                }
                None => {
                    overlap.set_visible(false);
                    next.set_sensitive(l.is_some() && r.is_some());
                }
            }
        })
    };
    revalidate();

    let load_tree = {
        let (ui, tree_list, unchecked) = (ui.clone(), tree_list.clone(), unchecked.clone());
        Rc::new(move |local: PathBuf, remote: String, direction: SyncDirection| {
            tree_list.remove_all();
            let (ui, tree_list, unchecked) = (ui.clone(), tree_list.clone(), unchecked.clone());
            spawn(async move {
                let p = ui.daemon.exclude_patterns().await.unwrap_or_default();
                let globals: Vec<String> = DEFAULT_EXCLUDE_PATTERNS
                    .iter()
                    .filter(|(d, _)| !p.removed_defaults.iter().any(|r| r == d))
                    .map(|(d, _)| d.to_string())
                    .chain(p.added.iter().map(|x| x.pattern.clone()))
                    .collect();
                let local = (direction != SyncDirection::DownloadOnly).then_some(local);
                let remote = (direction != SyncDirection::UploadOnly).then_some(remote);
                picker::merged_tree(&ui, &tree_list, local, remote, globals, unchecked);
            });
        })
    };
    if let Some(c) = &editing {
        load_tree(c.local_path.clone(), c.remote_subpath.trim_matches('/').to_string(), c.direction);
        stack.set_visible_child_name("page2");
    }

    {
        let (ui, dialog, chosen_local, local_label, revalidate) = (ui.clone(), dialog.clone(), chosen_local.clone(), local_label.clone(), revalidate.clone());
        choose_local.connect_clicked(move |_| {
            let (chosen_local, local_label, revalidate) = (chosen_local.clone(), local_label.clone(), revalidate.clone());
            picker::choose(&ui, &dialog, Location::Local(PathBuf::from("/")), "Filesystem", picker::home_segments(), move |loc| {
                if let Location::Local(p) = loc {
                    local_label.set_label(&util::tilde(&p));
                    *chosen_local.borrow_mut() = Some(p);
                    revalidate();
                }
            });
        });
    }
    {
        let (ui, dialog, chosen_remote, remote_label, revalidate) = (ui.clone(), dialog.clone(), chosen_remote.clone(), remote_label.clone(), revalidate.clone());
        choose_remote.connect_clicked(move |_| {
            let (chosen_remote, remote_label, revalidate) = (chosen_remote.clone(), remote_label.clone(), revalidate.clone());
            let root_label = ui.status.borrow().account.clone().unwrap_or_default();
            picker::choose(&ui, &dialog, Location::Remote(String::new()), &root_label, Vec::new(), move |loc| {
                if let Location::Remote(r) = loc {
                    remote_label.set_label(&remote_display(&r));
                    *chosen_remote.borrow_mut() = Some(r);
                    revalidate();
                }
            });
        });
    }
    {
        let (stack, chosen_local, chosen_remote, selected, unchecked) = (stack.clone(), chosen_local.clone(), chosen_remote.clone(), selected.clone(), unchecked.clone());
        next.connect_clicked(move |_| {
            let (Some(l), Some(r)) = (chosen_local.borrow().clone(), chosen_remote.borrow().clone()) else { return };
            unchecked.borrow_mut().clear();
            load_tree(l, r, DIRECTIONS[selected.get()].0);
            stack.set_visible_child_name("page2");
        });
    }
    for b in [&cancel1, &cancel2] {
        let dialog = dialog.clone();
        b.connect_clicked(move |_| {
            dialog.close();
        });
    }
    {
        let (ui, dialog) = (ui.clone(), dialog.clone());
        save.connect_clicked(move |b| {
            let mut cfg = ui.config.borrow().clone();
            let Some(account) = cfg.active_account_id.clone() else { return };
            let mut patterns = other_patterns.clone();
            let mut folders: Vec<String> = unchecked.borrow().iter().cloned().collect();
            folders.sort();
            patterns.extend(folders.iter().filter(|f| !folders.iter().any(|g| f.starts_with(&format!("{g}/")))).map(|f| format!("/{f}")));
            let direction = DIRECTIONS[selected.get()].0;
            match &editing {
                Some(c) => {
                    let Some(x) = cfg.connections.iter_mut().find(|x| x.id == c.id) else { return };
                    x.direction = direction;
                    x.excluded_subpaths = patterns;
                }
                None => {
                    let (Some(local_path), Some(remote_subpath)) = (chosen_local.borrow().clone(), chosen_remote.borrow().clone()) else { return };
                    let name = local_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Sync".into());
                    cfg.connections.push(SyncConnection {
                        id: format!("conn-{:x}", glib::real_time()),
                        account_id: account,
                        name,
                        local_path,
                        remote_subpath,
                        enabled: true,
                        direction,
                        excluded_subpaths: patterns,
                    });
                }
            }
            b.set_sensitive(false);
            let (ui, dialog, b) = (ui.clone(), dialog.clone(), b.clone());
            spawn(async move {
                match ui.daemon.set_config(&cfg).await {
                    Ok(()) => {
                        *ui.config.borrow_mut() = cfg;
                        ui.connections.refresh(&ui);
                        dialog.close();
                    }
                    Err(e) => {
                        util::error(&dialog, "Couldn't Save", &e);
                        b.set_sensitive(true);
                    }
                }
            });
        });
    }
    dialog.present(Some(&ui.window));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let (f, o) = split_patterns(&["/a".into(), "/a/b/".into(), "*.iso".into(), "/x*/".into()]);
        let mut f: Vec<_> = f.into_iter().collect();
        f.sort();
        assert_eq!(f, ["a", "a/b"]);
        assert_eq!(o, ["*.iso", "/x*/"]);
        assert!(overlaps_remote("a", "a/b") && overlaps_remote("", "x") && !overlaps_remote("ab", "a"));
    }
}
