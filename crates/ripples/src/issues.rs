//! Sync issues: a deck of cards, one per issue, ending with a summary.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use ripples_ipc::{ConflictInfo, SideInfo};

use crate::app::Ui;
use crate::daemon::{Applied, Event};
use crate::util::{self, spawn};

fn kind_text(kind: &str) -> &'static str {
    match kind {
        "both-changed" => "Changed on this device and on the server since the last sync.",
        "both-new" => "Created on both sides with different contents.",
        "type-mismatch" => "A file on one side and a folder on the other.",
        "read-only" => "Edited here, but it's read-only on the server.",
        "local-read-only" => "Changed on the server, but read-only on this device.",
        _ => "Needs your decision.",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Deletions,
    Conflict,
    Error,
    Summary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The daemon is carrying out the choice.
    Pending,
    /// Waits for syncing to resume.
    Paused,
    Resolved,
    Failed,
}

struct Card {
    kind: Kind,
    state: Cell<State>,
    note: RefCell<Option<gtk::Label>>,
    /// Runs when the card comes into view.
    on_show: RefCell<Option<Box<dyn Fn()>>>,
}

struct Deck {
    ui: Rc<Ui>,
    dialog: adw::Dialog,
    carousel: adw::Carousel,
    title: adw::WindowTitle,
    back: gtk::Button,
    next: gtk::Button,
    position: gtk::Label,
    cards: RefCell<Vec<Rc<Card>>>,
    /// Deletion pages applied in part; their cards reopen with what is left.
    partly_resolved: Cell<usize>,
    summary: RefCell<Option<SummaryWidgets>>,
}

struct SummaryWidgets {
    icon: gtk::Image,
    spinner: gtk::Spinner,
    counts: gtk::Label,
    note: gtk::Label,
}

pub async fn show(ui: &Rc<Ui>) {
    if !ui.wait_ready().await {
        util::error(&ui.window, "Couldn't show sync issues", "The background service isn't responding.");
        return;
    }
    let carousel = adw::Carousel::builder().vexpand(true).hexpand(true).allow_scroll_wheel(false).build();
    let back = gtk::Button::builder().label("Back").build();
    let next = gtk::Button::builder().label("Next").build();
    let title = adw::WindowTitle::new("Sync issues", "");
    let header = adw::HeaderBar::builder().title_widget(&title).show_start_title_buttons(false).show_end_title_buttons(false).build();
    header.pack_start(&back);
    header.pack_end(&next);
    let position = gtk::Label::builder().css_classes(["dim-label"]).build();
    let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Check for new issues").build();
    let close = gtk::Button::builder().label("Close").build();
    let bottom = gtk::Box::builder().spacing(6).margin_start(24).margin_end(24).margin_bottom(24).margin_top(6).build();
    bottom.append(&position);
    bottom.append(&gtk::Box::builder().hexpand(true).build());
    bottom.append(&refresh);
    bottom.append(&close);
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    content.append(&carousel);
    content.append(&bottom);
    let tv = adw::ToolbarView::builder().content(&content).build();
    tv.add_top_bar(&header);
    let dialog = adw::Dialog::builder().title("Sync issues").content_width(460).content_height(680).child(&tv).build();

    let deck = Rc::new(Deck {
        ui: ui.clone(),
        dialog: dialog.clone(),
        carousel: carousel.clone(),
        title,
        back: back.clone(),
        next: next.clone(),
        position,
        cards: RefCell::default(),
        partly_resolved: Cell::new(0),
        summary: RefCell::default(),
    });
    {
        let d = Rc::downgrade(&deck);
        carousel.connect_page_changed(move |_, _| {
            if let Some(d) = d.upgrade() {
                d.update_chrome();
            }
        });
    }
    {
        let d = Rc::downgrade(&deck);
        ui.daemon.connect(move |e| {
            if let (Event::Status(_), Some(d)) = (e, d.upgrade()) {
                d.update_summary();
            }
        });
    }
    for (b, step) in [(&back, -1i32), (&next, 1)] {
        let d = Rc::downgrade(&deck);
        b.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.go(d.current() as i32 + step);
            }
        });
    }
    {
        let d = Rc::downgrade(&deck);
        refresh.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                spawn(async move { d.fill().await });
            }
        });
    }
    {
        let dlg = dialog.clone();
        close.connect_clicked(move |_| {
            dlg.close();
        });
    }
    // Every callback holds the deck weakly; the dialog keeps it alive until closed.
    let keep = RefCell::new(Some(deck.clone()));
    dialog.connect_closed(move |_| {
        keep.borrow_mut().take();
    });
    dialog.present(Some(&ui.window));
    deck.fill().await;
}

fn card_box() -> gtk::Box {
    gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build()
}

fn heading(path: &str, conn: &str, text: &str) -> gtk::Box {
    let b = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
    b.append(&gtk::Label::builder().label(path).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).css_classes(["title-4"]).build());
    b.append(&gtk::Label::builder().label(conn).xalign(0.0).css_classes(["dim-label"]).build());
    if !text.is_empty() {
        b.append(&gtk::Label::builder().label(text).xalign(0.0).wrap(true).build());
    }
    b
}

fn scroll(child: &impl IsA<gtk::Widget>) -> gtk::Widget {
    let clamp = adw::Clamp::builder().maximum_size(600).child(child).build();
    gtk::ScrolledWindow::builder().child(&clamp).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).hexpand(true).build().upcast()
}

fn side_text(s: &SideInfo) -> String {
    if !s.exists {
        return "Deleted".into();
    }
    let what = if s.is_dir { "Folder".to_string() } else { util::bytes(s.size) };
    match s.mtime {
        Some(t) => format!("{what}\nmodified {}", util::local_time(t)),
        None => what,
    }
}

impl Deck {
    fn current(&self) -> u32 {
        self.carousel.position().round().max(0.0) as u32
    }

    fn go(&self, i: i32) {
        let n = self.carousel.n_pages() as i32;
        if n == 0 {
            return;
        }
        let i = i.clamp(0, n - 1) as u32;
        self.carousel.scroll_to(&self.carousel.nth_page(i), true);
    }

    /// Moves to the next open card after `from`, or the summary.
    fn advance(&self, from: usize) {
        let cards = self.cards.borrow();
        let to = cards.iter().enumerate().skip(from + 1).find(|(_, c)| c.state.get() == State::Open && c.kind != Kind::Summary).map(|(i, _)| i).unwrap_or(cards.len().saturating_sub(1));
        drop(cards);
        self.go(to as i32);
    }

    fn update_chrome(&self) {
        let i = self.current() as usize;
        let cards = self.cards.borrow();
        let n = cards.len();
        let issues = cards.iter().filter(|c| c.kind != Kind::Summary).count();
        let on_summary = cards.get(i).is_some_and(|c| c.kind == Kind::Summary);
        self.position.set_label(&if on_summary { String::new() } else { format!("{} of {issues}", i + 1) });
        self.back.set_sensitive(i > 0);
        self.next.set_sensitive(i + 1 < n);
        let kind = cards.get(i).map(|c| c.kind);
        self.title.set_title(if kind == Some(Kind::Conflict) { "Resolve conflicts" } else { "Sync issues" });
        if let Some(f) = cards.get(i).and_then(|c| c.on_show.borrow_mut().take()) {
            drop(cards);
            f();
        } else {
            drop(cards);
        }
        self.update_summary();
    }

    fn update_summary(&self) {
        let Some((icon, spinner, counts, note)) = self.summary.borrow().as_ref().map(|s| (s.icon.clone(), s.spinner.clone(), s.counts.clone(), s.note.clone())) else { return };
        let cards = self.cards.borrow();
        let open = |k: Kind| cards.iter().filter(|c| c.kind == k && c.state.get() == State::Open).count();
        let state = |st: State| cards.iter().filter(|c| c.state.get() == st).count();
        let (conflicts, deletions, errors) = (open(Kind::Conflict), open(Kind::Deletions), open(Kind::Error));
        // Choices still being carried out whose issue is already gone have no card here.
        let waiting: usize = self.ui.status.borrow().connections.iter().map(|c| c.waiting.len()).sum();
        let (pending, paused, failed) = (state(State::Pending).max(waiting), state(State::Paused), state(State::Failed));
        let resolved = state(State::Resolved) + self.partly_resolved.get();
        counts.set_label(&format!("Conflicts: {conflicts}\nDeletions: {deletions}\nErrors: {errors}\nPending: {pending}\nPaused: {paused}\nResolved: {resolved}\nFailed: {failed}"));
        spinner.set_visible(pending > 0);
        spinner.set_spinning(pending > 0);
        icon.set_visible(pending == 0);
        let clear = conflicts + deletions + errors + paused + failed == 0;
        icon.set_icon_name(Some(if clear { "circle-check-cross-symbolic" } else { "dialog-warning-symbolic" }));
        note.set_visible(pending + paused > 0);
    }

    fn push(self: &Rc<Self>, kind: Kind, page: gtk::Widget) -> Rc<Card> {
        let card = Rc::new(Card { kind, state: Cell::new(State::Open), note: RefCell::default(), on_show: RefCell::default() });
        self.carousel.append(&page);
        self.cards.borrow_mut().push(card.clone());
        card
    }

    fn index_of(&self, card: &Rc<Card>) -> usize {
        self.cards.borrow().iter().position(|c| Rc::ptr_eq(c, card)).unwrap_or(0)
    }

    fn set_note(&self, card: &Rc<Card>, body: &gtk::Box, text: &str, class: Option<&str>) {
        let existing = card.note.borrow().clone();
        let label = existing.unwrap_or_else(|| {
            let l = gtk::Label::builder().xalign(0.0).wrap(true).build();
            if let Some(parent) = body.parent().and_downcast::<gtk::Box>() {
                parent.append(&l);
            }
            *card.note.borrow_mut() = Some(l.clone());
            l
        });
        label.set_label(text);
        for c in ["success", "error", "dim-label"] {
            label.remove_css_class(c);
        }
        if let Some(c) = class {
            label.add_css_class(c);
        }
    }

    /// Marks `card` pending, moves on, and records what the daemon reports once done.
    fn act(self: &Rc<Self>, card: &Rc<Card>, body: &gtk::Box, conn: &str, work: impl std::future::Future<Output = Result<Applied, String>> + 'static) {
        body.set_sensitive(false);
        card.state.set(State::Pending);
        let busy = self.ui.status.borrow().connections.iter().any(|c| c.id == conn && c.syncing);
        self.set_note(card, body, if busy { "Waiting for the current sync to finish\u{2026}" } else { "Pending\u{2026}" }, Some("dim-label"));
        self.update_summary();
        self.advance(self.index_of(card));
        let (d, card, body) = (Rc::downgrade(self), card.clone(), body.clone());
        spawn(async move {
            let r = work.await;
            let Some(d) = d.upgrade() else { return };
            match r {
                Ok(Applied::Done) => {
                    card.state.set(State::Resolved);
                    d.set_note(&card, &body, "Resolved", Some("success"));
                }
                Ok(Applied::Paused) => {
                    card.state.set(State::Paused);
                    d.set_note(&card, &body, "Paused. This runs when syncing resumes.", Some("dim-label"));
                }
                Err(e) => {
                    card.state.set(State::Failed);
                    d.set_note(&card, &body, &format!("Failed: {}", util::sentence(&e)), Some("error"));
                }
            }
            d.update_summary();
        });
    }

    /// A deletion page for one connection and side; after Apply it is rebuilt with whatever
    /// is still held.
    fn deletion_card(self: &Rc<Self>, conn: &str, side: &str) {
        let Some(c) = self.ui.status.borrow().connections.iter().find(|c| c.id == conn).cloned() else { return };
        let card = Rc::new(Card { kind: Kind::Deletions, state: Cell::new(State::Open), note: RefCell::default(), on_show: RefCell::default() });
        let holder = gtk::Box::builder().orientation(gtk::Orientation::Vertical).vexpand(true).build();
        let on_apply = self.deletion_apply(&card, &holder, conn, side);
        let Some(page) = crate::held::page(&self.ui, &c, side, on_apply) else { return };
        holder.append(&page);
        self.carousel.append(&holder);
        self.cards.borrow_mut().push(card);
    }

    fn deletion_apply(self: &Rc<Self>, card: &Rc<Card>, holder: &gtk::Box, conn: &str, side: &str) -> crate::held::OnApply {
        let (d, card, holder, conn, side) = (Rc::downgrade(self), card.clone(), holder.clone(), conn.to_string(), side.to_string());
        Rc::new(move |delete, restore, keep| {
            let Some(d) = d.upgrade() else { return };
            let Some(page) = holder.first_child() else { return };
            page.set_sensitive(false);
            card.state.set(State::Pending);
            d.update_summary();
            d.advance(d.index_of(&card));
            let (dw, card, holder, conn, side) = (Rc::downgrade(&d), card.clone(), holder.clone(), conn.clone(), side.clone());
            spawn(async move {
                let r = match dw.upgrade() {
                    Some(d) => d.ui.daemon.decide_deletes(&conn, &delete, &restore, &keep).await,
                    None => return,
                };
                let Some(d) = dw.upgrade() else { return };
                let rest = d.ui.status.borrow().connections.iter().find(|c| c.id == conn).filter(|c| c.held.iter().any(|g| crate::held::page_of(g) == side)).cloned();
                match (r, rest) {
                    (Ok(Applied::Done), Some(c)) => {
                        d.partly_resolved.set(d.partly_resolved.get() + 1);
                        card.state.set(State::Open);
                        let on_apply = d.deletion_apply(&card, &holder, &conn, &side);
                        if let Some(fresh) = crate::held::page(&d.ui, &c, &side, on_apply) {
                            while let Some(old) = holder.first_child() {
                                holder.remove(&old);
                            }
                            holder.append(&fresh);
                        }
                    }
                    (Ok(Applied::Done), None) => {
                        card.state.set(State::Resolved);
                        holder.append(&gtk::Label::builder().label("Resolved").xalign(0.0).margin_start(12).css_classes(["success"]).build());
                    }
                    (Ok(Applied::Paused), _) => {
                        card.state.set(State::Paused);
                        holder.append(&gtk::Label::builder().label("Paused. This runs when syncing resumes.").xalign(0.0).margin_start(12).wrap(true).css_classes(["dim-label"]).build());
                    }
                    (Err(e), _) => {
                        card.state.set(State::Failed);
                        holder.append(&gtk::Label::builder().label(format!("Failed: {}", util::sentence(&e))).xalign(0.0).margin_start(12).wrap(true).css_classes(["error"]).build());
                    }
                }
                d.update_summary();
            });
        })
    }

    async fn fill(self: &Rc<Self>) {
        while let Some(p) = self.carousel.last_child() {
            self.carousel.remove(&p);
        }
        self.cards.borrow_mut().clear();
        self.summary.borrow_mut().take();
        self.partly_resolved.set(0);

        let conflicts: Vec<ConflictInfo> = match self.ui.daemon.conflicts().await {
            Ok(c) => c,
            Err(e) => {
                util::error(&self.dialog, "Couldn't load conflicts", &e);
                Vec::new()
            }
        };
        let status = self.ui.status.borrow().clone();
        let name_of = |id: &str| status.connections.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();

        for c in status.connections.iter().filter(|c| !c.held.is_empty()) {
            for side in crate::held::pages(c) {
                self.deletion_card(&c.id, &side);
            }
        }

        for c in &conflicts {
            self.conflict_card(c, &name_of(&c.connection));
        }
        for c in &status.connections {
            for k in c.skipped.iter().filter(|k| k.kind == "name") {
                self.name_card(&c.id, &c.name, &k.path, &k.detail, k.suggestion.as_deref());
            }
        }
        for c in &status.connections {
            for (p, e) in &c.errors {
                self.error_card(&c.id, &c.name, p, e);
            }
        }
        self.summary_card();
        self.update_chrome();
    }

    fn conflict_card(self: &Rc<Self>, c: &ConflictInfo, conn_name: &str) {
        let outer = card_box();
        let body = card_box();
        body.set_margin_top(0);
        body.set_margin_start(0);
        body.set_margin_end(0);
        body.append(&heading(&c.path, conn_name, kind_text(&c.kind)));
        let columns = gtk::Box::builder().spacing(6).homogeneous(true).build();
        let mut details = Vec::new();
        let mut buttons: Vec<(gtk::Button, &str)> = Vec::new();
        for (side, keep, rename, keep_how, rename_how) in [("Local", "Keep local", "Rename local", "keep-local", "keep-both"), ("Remote", "Keep remote", "Rename remote", "keep-remote", "rename-remote")] {
            let col = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).css_classes(["card"]).build();
            let inner = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(12).margin_bottom(12).margin_start(8).margin_end(8).build();
            inner.append(&gtk::Label::builder().label(side).xalign(0.0).css_classes(["heading"]).build());
            let detail = gtk::Label::builder().label("\u{2026}").xalign(0.0).wrap(true).css_classes(["dim-label"]).build();
            inner.append(&detail);
            details.push(detail);
            for (label, how) in [(keep, keep_how), (rename, rename_how)] {
                let b = gtk::Button::builder().label(label).can_shrink(true).build();
                b.set_sensitive(c.resolutions.iter().any(|r| r == how));
                inner.append(&b);
                buttons.push((b, how));
            }
            col.append(&inner);
            columns.append(&col);
        }
        body.append(&columns);
        body.append(&gtk::Label::builder().label("Server details are checked when this card opens.").xalign(0.0).wrap(true).css_classes(["dim-label", "caption"]).build());
        outer.append(&body);
        let card = self.push(Kind::Conflict, scroll(&outer));
        for (b, how) in buttons {
            let (d, card, body, conn, path, how) = (Rc::downgrade(self), card.clone(), body.clone(), c.connection.clone(), c.path.clone(), how.to_string());
            b.connect_clicked(move |_| {
                let Some(d) = d.upgrade() else { return };
                let (ui, conn, path, how) = (d.ui.clone(), conn.clone(), path.clone(), how.clone());
                d.act(&card, &body, &conn.clone(), async move { ui.daemon.resolve(&conn, &path, &how).await });
            });
        }
        self.resume(&card, &body, &c.connection, &c.path);
        let (d, conn, path) = (Rc::downgrade(self), c.connection.clone(), c.path.clone());
        *card.on_show.borrow_mut() = Some(Box::new(move || {
            let Some(d) = d.upgrade() else { return };
            let (details, conn, path) = (details.clone(), conn.clone(), path.clone());
            spawn(async move {
                match d.ui.daemon.conflict_sides(&conn, &path).await {
                    Ok(s) => {
                        details[0].set_label(&side_text(&s.local));
                        details[1].set_label(&side_text(&s.remote));
                    }
                    Err(e) => {
                        for l in &details {
                            l.set_label(&util::sentence(&e));
                        }
                    }
                }
            });
        }));
    }

    fn name_card(self: &Rc<Self>, conn: &str, conn_name: &str, path: &str, why: &str, suggestion: Option<&str>) {
        let outer = card_box();
        let body = card_box();
        body.set_margin_top(0);
        body.set_margin_start(0);
        body.set_margin_end(0);
        body.append(&heading(path, conn_name, &format!("{}.", util::sentence(why))));
        let is_dir = self.ui.config.borrow().connections.iter().find(|c| c.id == conn).is_some_and(|c| c.local_path.join(path).is_dir());
        let actions = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
        let suggested = suggestion.map(|s| (gtk::Button::builder().label(format!("Rename to \u{201c}{s}\u{201d} and sync")).can_shrink(true).css_classes(["suggested-action"]).build(), s.to_string()));
        if let Some((b, _)) = &suggested {
            actions.append(b);
        }
        let rename = gtk::Button::builder().label("Rename\u{2026}").build();
        let ignore = gtk::Button::builder().label(if is_dir { "Don't sync this folder" } else { "Don't sync this file" }).build();
        actions.append(&rename);
        actions.append(&ignore);
        body.append(&actions);
        outer.append(&body);
        let card = self.push(Kind::Conflict, scroll(&outer));
        self.resume(&card, &body, conn, path);

        let run = {
            let (d, card, body, conn, path) = (Rc::downgrade(self), card.clone(), body.clone(), conn.to_string(), path.to_string());
            Rc::new(move |new_name: Option<String>| {
                let Some(d) = d.upgrade() else { return };
                let (ui, conn, path) = (d.ui.clone(), conn.clone(), path.clone());
                d.act(&card, &body, &conn.clone(), async move {
                    match new_name {
                        Some(n) => ui.daemon.rename_local(&conn, &path, &n).await,
                        None => ui.daemon.ignore_local(&conn, &path).await,
                    }
                });
            })
        };
        if let Some((b, name)) = suggested {
            let run = run.clone();
            b.connect_clicked(move |_| run(Some(name.clone())));
        }
        {
            let run = run.clone();
            ignore.connect_clicked(move |_| run(None));
        }
        let current = path.rsplit('/').next().unwrap_or(path).to_string();
        let start = suggestion.unwrap_or(&current).to_string();
        rename.connect_clicked(move |b| {
            let entry = gtk::Entry::builder().text(start.as_str()).activates_default(true).build();
            let dlg = adw::AlertDialog::builder().heading("Rename").extra_child(&entry).build();
            dlg.add_response("cancel", "Cancel");
            dlg.add_response("rename", "Rename and sync");
            dlg.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
            dlg.set_default_response(Some("rename"));
            dlg.set_close_response("cancel");
            let run = run.clone();
            let b = b.clone();
            spawn(async move {
                if dlg.choose_future(Some(&b)).await == "rename" {
                    run(Some(entry.text().trim().to_string()));
                }
            });
        });
    }

    fn error_card(self: &Rc<Self>, conn: &str, conn_name: &str, path: &str, message: &str) {
        let outer = card_box();
        let body = card_box();
        body.set_margin_top(0);
        body.set_margin_start(0);
        body.set_margin_end(0);
        let shown = if path.is_empty() { conn_name } else { path };
        body.append(&heading(shown, conn_name, &util::sentence(message)));
        body.append(&gtk::Label::builder().label("Ripples tries again on the next sync.").xalign(0.0).wrap(true).css_classes(["dim-label"]).build());
        let retry = gtk::Button::builder().label("Retry now").halign(gtk::Align::Start).build();
        body.append(&retry);
        outer.append(&body);
        let card = self.push(Kind::Error, scroll(&outer));
        self.resume(&card, &body, conn, path);
        let (d, conn, path) = (Rc::downgrade(self), conn.to_string(), path.to_string());
        retry.connect_clicked(move |_| {
            let Some(d) = d.upgrade() else { return };
            let (ui, conn, path) = (d.ui.clone(), conn.clone(), path.clone());
            d.act(&card, &body, &conn.clone(), async move { ui.daemon.retry(&conn, &path).await });
        });
    }

    /// A choice made earlier for this path is still being carried out: show it pending.
    fn resume(self: &Rc<Self>, card: &Rc<Card>, body: &gtk::Box, conn: &str, path: &str) {
        if !self.ui.status.borrow().connections.iter().any(|c| c.id == conn && c.waiting.iter().any(|p| p == path)) {
            return;
        }
        let (ui, c, p) = (self.ui.clone(), conn.to_string(), path.to_string());
        self.act(card, body, conn, async move { ui.daemon.await_choice(&c, &p).await });
    }

    fn summary_card(self: &Rc<Self>) {
        let b = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(18).halign(gtk::Align::Center).margin_top(24).margin_bottom(12).margin_start(24).margin_end(24).build();
        b.append(&gtk::Label::builder().label("Summary").css_classes(["title-1"]).build());
        let icon = gtk::Image::builder().pixel_size(48).build();
        let counts = gtk::Label::builder().xalign(0.0).build();
        let note = gtk::Label::builder()
            .label("It's safe to close this window. Resolutions you chose continue in the background.")
            .wrap(true)
            .width_chars(32)
            .max_width_chars(40)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let spinner = gtk::Spinner::builder().width_request(48).height_request(48).visible(false).build();
        b.append(&icon);
        b.append(&spinner);
        b.append(&counts);
        b.append(&note);
        self.push(Kind::Summary, scroll(&b));
        *self.summary.borrow_mut() = Some(SummaryWidgets { icon, spinner, counts, note });
    }
}
