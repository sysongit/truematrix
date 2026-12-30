//! The main screen: room list, top bar, conversation, composer, status bar.
//!
//! Drawn from scratch at every frame from the app's state (like the
//! terminal interface); what can be clicked is recorded as it's drawn.

use std::rc::Rc;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use matrix_sdk::RoomState;
use matrix_sdk::ruma::OwnedRoomId;
use matrix_sdk::ruma::events::room::message::MessageType;
use matrix_sdk_ui::timeline::{TimelineItem, TimelineItemKind, VirtualTimelineItem};
use tiny_skia::Pixmap;

use super::anim::{Anims, id};
use super::keys::{ch, ctrl, key, plain};
use super::paint::{Canvas, Rect, Rgba};
use super::text::{Fonts, Style, Text};
use super::theme::{self as t, lower};
use crate::render::{self, Kind, SendState};
use crate::sanitize;
use crate::tui::app::{App, Connection, Level, room_name};
use crate::tui::images::{Preview, Slot};
use crate::tui::ui::{GROUP_WINDOW_MS, is_info, own_messages_read, user_color};

/// Something that can be clicked.
#[derive(Clone, Debug)]
pub enum Action {
    /// Move the window (the top bar).
    Drag,
    Minimize,
    Maximize,
    Close,
    Room(OwnedRoomId),
    /// Type these keys.
    Keys(Vec<KeyEvent>),
    /// Select this message (by timeline unique ID), or unselect it.
    Message(String),
    /// Select this message and type these keys.
    MessageKeys(String, Vec<KeyEvent>),
    /// Toggle this reaction on a message.
    React(String, String),
    /// Put the composer's cursor where the mouse is.
    Composer,
    /// Pick a file to send.
    Attach,
    /// The n-th match in the room switcher.
    Switch(usize),
    /// The n-th emoji in the picker.
    Emoji(usize),
    /// The n-th choice in the "show rooms from" dialog.
    SpaceChoice(usize),
    Copy(String),
    CloseLightbox,
    /// Back to the newest messages.
    ScrollBottom,
    Command(String),
    /// Catches clicks (a card's background).
    Nothing,
}

impl Action {
    /// Whether it looks clickable (a hand pointer).
    pub fn pointer(&self) -> bool {
        !matches!(
            self,
            Action::Drag | Action::Nothing | Action::Composer | Action::Message(_)
        )
    }
}

/// What's kept between frames.
#[derive(Default)]
pub struct ViewState {
    pub list_scroll: f32,
    last_room: Option<OwnedRoomId>,
    /// The composer's text as last drawn, and where.
    pub composer: Option<(Rc<Text>, f32, f32)>,
    /// Where the caret was drawn (for the emoji picker).
    pub caret: (f32, f32),
    pub maximized: bool,
    /// Something moves by itself (a spinner): draw again soon.
    pub animating: bool,
    /// The room list's area, for the wheel.
    pub list_area: Rect,
    pub timeline_area: Rect,
    /// Height of a line of message text (device pixels).
    pub line_h: f32,
}

pub struct Frame<'a> {
    pub c: &'a mut Canvas,
    pub f: &'a mut Fonts,
    pub an: &'a mut Anims,
    /// The pointer, when it's over this layer (None under a dialog).
    pub mouse: Option<(f32, f32)>,
    pub real_mouse: Option<(f32, f32)>,
    pub hits: Vec<(Rect, Action)>,
    pub st: &'a mut ViewState,
    /// Device pixels per logical pixel.
    pub s: f32,
}

impl Frame<'_> {
    pub fn px(&self, v: f32) -> f32 {
        (v * self.s).round()
    }

    pub fn hover(&self, r: Rect) -> bool {
        self.mouse.is_some_and(|m| r.contains(m))
    }

    pub fn hit(&mut self, r: Rect, a: Action) {
        self.hits.push((r, a));
    }

    /// A clickable area that lights up under the pointer.
    pub fn button(&mut self, r: Rect, a: Action) -> bool {
        let h = self.hover(r);
        let k = self.an.get(
            id(("btn", r.x as i32, r.y as i32, r.w as i32)),
            if h { 1.0 } else { 0.0 },
            30.0,
        );
        if k > 0.0 {
            self.c.fill(r, t::HOVER.alpha(k));
        }
        self.hit(r, a);
        h
    }

    pub fn text(&mut self, tx: &Text, x: f32, y: f32) {
        self.f.draw(self.c, tx, x.round(), y.round(), 1.0)
    }

    pub fn text_a(&mut self, tx: &Text, x: f32, y: f32, alpha: f32) {
        self.f.draw(self.c, tx, x.round(), y.round(), alpha)
    }

    /// One line of text; returns its width.
    pub fn label(&mut self, s: &str, style: Style, x: f32, y: f32) -> f32 {
        let tx = self.f.line(s, style);
        self.text(&tx, x, y);
        tx.w
    }

    /// Key hints like the terminal's: the key in the accent colour, then
    /// what it does. Returns the width.
    pub fn hint_w(&mut self, k: &str, what: &str) -> f32 {
        let a = self.f.line(k, Style::new(t::ACCENT, t::SMALL).bold());
        let b = self.f.line(what, Style::new(t::DIM, t::SMALL));
        a.w + self.px(5.0) + b.w
    }

    pub fn hint(&mut self, k: &str, what: &str, x: f32, cy: f32) -> f32 {
        let a = self.f.line(k, Style::new(t::DIM, t::TINY));
        let b = self.f.line(what, Style::new(t::FAINT, t::TINY));
        self.text(&a, x, cy - a.h / 2.0);
        let gap = self.px(4.0);
        self.text(&b, x + a.w + gap, cy - b.h / 2.0);
        a.w + gap + b.w
    }
}

/// The interface's text.
pub fn body_style() -> Style {
    Style::new(t::TEXT, t::BODY)
}

/// Messages' text (and what you write).
pub fn message_style() -> Style {
    Style::new(t::TEXT, t::BODY).sans()
}

/// The whole window.
pub fn draw(fr: &mut Frame, app: &mut App) {
    let (w, h) = (fr.c.width(), fr.c.height());
    fr.c.clear(t::BG);
    fr.st.animating = false;
    fr.st.line_h = fr.f.line("Ag", message_style()).h;
    let top_h = fr.px(34.0);
    let status_h = fr.px(22.0);
    let side_w = if w / fr.s >= 640.0 {
        (w * 0.2).clamp(fr.px(190.0), fr.px(260.0)).round()
    } else {
        0.0
    };
    let overlay =
        app.modal.is_some() || app.switcher.is_some() || app.show_help || app.lightbox.is_some();
    if overlay {
        fr.mouse = None;
    }

    let main = Rect::new(side_w, top_h, w - side_w, h - top_h - status_h);
    draw_main(fr, app, main);
    if side_w > 0.0 {
        draw_room_list(fr, app, Rect::new(0.0, 0.0, side_w, h - status_h), top_h);
    }
    draw_top_bar(fr, app, Rect::new(side_w, 0.0, w - side_w, top_h));
    draw_status_bar(fr, app, Rect::new(0.0, h - status_h, w, status_h));

    fr.mouse = fr.real_mouse;
    super::overlay::draw(fr, app, main);
}

// ---- top bar ----

fn draw_top_bar(fr: &mut Frame, app: &App, r: Rect) {
    fr.c.fill(r, t::BAR);
    fr.hit(r, Action::Drag);
    let cy = r.y + r.h / 2.0;

    // Window buttons, on the right.
    let bw = fr.px(38.0);
    let mut right = r.right();
    for (i, action) in [Action::Close, Action::Maximize, Action::Minimize]
        .into_iter()
        .enumerate()
    {
        let b = Rect::new(right - bw, r.y, bw, r.h);
        right -= bw;
        let hov = fr.hover(b);
        let k = fr
            .an
            .get(id(("winbtn", i)), if hov { 1.0 } else { 0.0 }, 30.0);
        let close = matches!(action, Action::Close);
        if k > 0.0 {
            let bg = if close {
                super::paint::CLOSE.alpha(k)
            } else {
                t::PRESSED.alpha(k)
            };
            fr.c.fill(b, bg);
        }
        let col = t::DIM.mix(t::BRIGHT, k);
        let (mx, my) = (b.x + b.w / 2.0, cy);
        let d = fr.px(4.0);
        let lw = fr.s.max(1.0);
        match action {
            Action::Close => {
                fr.c.line((mx - d, my - d), (mx + d, my + d), lw * 1.2, col);
                fr.c.line((mx - d, my + d), (mx + d, my - d), lw * 1.2, col);
            }
            Action::Maximize => {
                if fr.st.maximized {
                    let o = fr.px(2.0);
                    fr.c.rrect_stroke(
                        Rect::new(mx - d + o, my - d - o + o, 2.0 * d - o, 2.0 * d - o),
                        fr.px(1.5),
                        lw,
                        col,
                    );
                    fr.c.line(
                        (mx - d + 2.0 * o, my - d - o),
                        (mx + d + o, my - d - o),
                        lw,
                        col,
                    );
                    fr.c.line(
                        (mx + d + o, my - d - o),
                        (mx + d + o, my + d - 2.0 * o),
                        lw,
                        col,
                    );
                } else {
                    fr.c.rrect_stroke(
                        Rect::new(mx - d, my - d, 2.0 * d, 2.0 * d),
                        fr.px(1.5),
                        lw,
                        col,
                    );
                }
            }
            _ => fr.c.line((mx - d, my), (mx + d, my), lw * 1.2, col),
        }
        fr.hit(b, action);
    }

    let pad = fr.px(14.0);
    // The room.
    let Some(room) = app.selected.as_ref().and_then(|id| app.client.get_room(id)) else {
        return;
    };
    let mut x = r.x + pad;
    let limit = right - pad;
    let name = crate::tui::display_room_name(&room);
    let name_t = fr.f.line_fit(
        &name,
        Style::new(t::BRIGHT, t::TITLE).bold(),
        (limit - x) * 0.6,
    );
    fr.text(&name_t, x, cy - name_t.h / 2.0);
    x += name_t.w + fr.px(10.0);
    if app.thread.is_some() {
        let tx = fr.f.line("› thread", Style::new(t::ACCENT, t::LABEL));
        let k = fr.f.line("c-g back", Style::new(t::FAINT, t::SMALL));
        let b = Rect::new(
            x - fr.px(6.0),
            cy - fr.px(12.0),
            tx.w + k.w + fr.px(20.0),
            fr.px(24.0),
        );
        fr.button(b, Action::Keys(vec![ctrl('g')]));
        fr.text(&tx, x, cy - tx.h / 2.0);
        fr.text(&k, x + tx.w + fr.px(8.0), cy - k.h / 2.0);
        x = b.right() + fr.px(8.0);
    }
    if room.encryption_state().is_encrypted() {
        let tx =
            fr.f.line("encrypted", Style::new(t::GREEN.alpha(0.8), t::SMALL));
        fr.text(&tx, x, cy - tx.h / 2.0);
        x += tx.w + fr.px(12.0);
    }
    if let Some(n) = app.networks.get(room.room_id()) {
        let c = t::soft(t::rgb(n.color()));
        fr.c.fill(Rect::new(x, cy - fr.px(3.0), fr.px(6.0), fr.px(6.0)), c);
        x += fr.px(12.0);
        let tx = fr.f.line(
            &format!("via {}", n.name.to_lowercase()),
            Style::new(c, t::SMALL),
        );
        fr.text(&tx, x, cy - tx.h / 2.0);
        x += tx.w + fr.px(12.0);
    }
    // Leave, at the right.
    let leave = fr.f.line("leave", Style::new(t::FAINT, t::SMALL));
    let lk = fr.f.line("c-x k", Style::new(t::FAINT, t::TINY));
    let lw = leave.w + lk.w + fr.px(22.0);
    let lb = Rect::new(limit - lw, cy - fr.px(12.0), lw, fr.px(24.0));
    if lb.x > x + fr.px(40.0) {
        fr.button(lb, Action::Keys(vec![ctrl('x'), ch('k')]));
        fr.text(&leave, lb.x + fr.px(8.0), cy - leave.h / 2.0);
        fr.text(&lk, lb.x + fr.px(14.0) + leave.w, cy - lk.h / 2.0);
    }
    if let Some(topic) = room.topic() {
        let topic = sanitize::line(&topic);
        let room_for = lb.x - x - fr.px(12.0);
        if room_for > fr.px(40.0) && !topic.trim().is_empty() {
            let tx =
                fr.f.line_fit(&topic, Style::new(t::FAINT, t::SMALL), room_for);
            fr.text(&tx, x, cy - tx.h / 2.0);
        }
    }
}

// ---- status bar ----

fn draw_status_bar(fr: &mut Frame, app: &App, r: Rect) {
    fr.c.fill(r, t::BAR);
    let cy = r.y + r.h / 2.0;
    let pad = fr.px(12.0);
    let (conn, dot) = match &app.connection {
        Connection::Connecting => ("connecting…".to_owned(), t::YELLOW),
        Connection::Online => ("online".to_owned(), t::GREEN),
        Connection::Offline => ("offline, retrying".to_owned(), t::RED),
        Connection::Error(e) => (format!("sync error: {}", lower(e)), t::RED),
        Connection::SignedOut => ("signed out".to_owned(), t::RED),
    };
    let mut x = pad;
    let d = fr.px(4.0);
    fr.c.fill(Rect::new(x, cy - d / 2.0, d, d), dot.mix(t::BAR, 0.3));
    x += fr.px(10.0);
    let me =
        fr.f.line(app.own_user.as_str(), Style::new(t::DIM, t::TINY));
    fr.text(&me, x, cy - me.h / 2.0);
    x += me.w + fr.px(6.0);
    let ct = fr.f.line(&conn, Style::new(t::FAINT, t::TINY));
    fr.text(&ct, x, cy - ct.h / 2.0);
    x += ct.w + fr.px(20.0);

    // Hints on the right, as many as fit.
    let hints = hints(app);
    let gap = fr.px(12.0);
    let widths: Vec<f32> = hints.iter().map(|(k, w, _)| fr.hint_w(k, w)).collect();
    let mut message_w = 0.0;
    let message: Option<(String, Style, Option<Action>)> = if app.prefix {
        Some(("c-x-".into(), Style::new(t::TEXT, t::TINY).bold(), None))
    } else if let Some((level, text, _)) = &app.status {
        let style = match level {
            Level::Info => Style::new(t::TEXT, t::TINY),
            Level::Error => Style::new(t::RED, t::TINY),
        };
        Some((lower(text), style, None))
    } else {
        app.e2ee.as_ref().and_then(|s| s.warning()).map(|w| {
            (
                lower(w),
                Style::new(t::YELLOW.mix(t::BAR, 0.25), t::TINY),
                Some(Action::Keys(vec![ctrl('x'), ch('e')])),
            )
        })
    };
    if let Some((m, style, _)) = &message {
        message_w = fr.f.line(m, *style).w;
    }
    // Drop hints from the end until the message fits.
    let mut n = hints.len();
    let total = |n: usize| -> f32 { widths[..n].iter().sum::<f32>() + gap * n as f32 };
    while n > 0 && x + message_w + gap + total(n) > r.right() - pad {
        n -= 1;
    }
    if let Some((m, style, action)) = message {
        let avail = r.right() - pad - total(n) - x;
        let tx = fr.f.line_fit(&m, style, avail.max(0.0));
        if let Some(a) = action {
            let b = Rect::new(x - fr.px(6.0), r.y, tx.w + fr.px(12.0), r.h);
            fr.button(b, a);
        }
        fr.text(&tx, x, cy - tx.h / 2.0);
    }
    let mut hx = r.right() - pad - total(n) + gap;
    for (i, (k, what, keys)) in hints.into_iter().take(n).enumerate() {
        let b = Rect::new(hx - fr.px(6.0), r.y, widths[i] + fr.px(12.0), r.h);
        fr.button(b, Action::Keys(keys));
        fr.hint(k, what, hx, cy);
        hx += widths[i] + gap;
    }
}

/// The keys that matter right now: (key, what it does, the key events).
fn hints(app: &App) -> Vec<(&'static str, &'static str, Vec<KeyEvent>)> {
    let esc = || vec![plain(KeyCode::Esc)];
    if app.show_help {
        return vec![("esc", "close", esc())];
    }
    if app.lightbox.is_some() {
        return vec![("esc", "close", esc())];
    }
    if app.modal.is_some() {
        return vec![("esc", "close", esc())];
    }
    if app.switcher.is_some() {
        return vec![
            ("↑ ↓", "choose", vec![]),
            ("enter", "open", vec![plain(KeyCode::Enter)]),
            ("esc", "cancel", esc()),
        ];
    }
    if app.selecting() {
        return vec![
            ("r", "reply", vec![ch('r')]),
            ("t", "thread", vec![ch('t')]),
            ("e", "edit", vec![ch('e')]),
            ("d", "delete", vec![ch('d')]),
            ("+", crate::config::reaction(), vec![ch('+')]),
            ("a", "react", vec![ch('a')]),
            ("c", "copy", vec![ch('c')]),
            ("i", "info", vec![ch('i')]),
            ("esc", "done", esc()),
        ];
    }
    vec![
        ("c-x b", "rooms", vec![ctrl('x'), ch('b')]),
        (
            "m-↑",
            "select a message",
            vec![key(KeyCode::Up, KeyModifiers::ALT)],
        ),
        ("c-x c-f", "send a file", vec![ctrl('x'), ctrl('f')]),
        ("f1", "help", vec![plain(KeyCode::F(1))]),
        ("c-x c-c", "quit", vec![ctrl('x'), ctrl('c')]),
    ]
}

// ---- room list ----

fn draw_room_list(fr: &mut Frame, app: &App, r: Rect, top_h: f32) {
    fr.c.fill(r, t::SIDE);
    // On top: the app, or what the list is limited to; it moves the window.
    let head = Rect::new(r.x, r.y, r.w, top_h);
    fr.hit(head, Action::Drag);
    let hpad = fr.px(14.0);
    let (title, style) = match app.filter_title() {
        Some((name, color)) => (name, Style::new(t::soft(t::rgb(color)), t::LABEL).bold()),
        None => (
            "truematrix".to_owned(),
            Style::new(t::FAINT, t::LABEL).bold(),
        ),
    };
    let tx = fr.f.line_fit(&title, style, r.w - 2.0 * hpad);
    fr.text(&tx, hpad, head.y + (top_h - tx.h) / 2.0);

    let r = Rect::new(r.x, r.y + top_h, r.w, r.h - top_h);
    let row_h = fr.px(25.0);
    let pad = 0.0;
    let footer_h = fr.px(56.0);
    let list = Rect::new(r.x, r.y, r.w, r.h - footer_h);
    fr.st.list_area = list;

    let selected = app
        .selected
        .as_ref()
        .and_then(|id| app.rooms.iter().position(|r| r.room_id() == id));
    // Keep a newly selected room in view.
    if app.selected != fr.st.last_room {
        fr.st.last_room = app.selected.clone();
        if let Some(i) = selected {
            let top = i as f32 * row_h;
            if top < fr.st.list_scroll {
                fr.st.list_scroll = top;
            } else if top + row_h > fr.st.list_scroll + list.h {
                fr.st.list_scroll = top + row_h - list.h;
            }
        }
    }
    let max_scroll = (app.rooms.len() as f32 * row_h - list.h).max(0.0);
    fr.st.list_scroll = fr.st.list_scroll.clamp(0.0, max_scroll);
    let scroll = fr.an.get(id("list-scroll"), fr.st.list_scroll, 25.0);

    fr.c.clip = list;
    // The selection: a soft highlight that glides between rooms.
    if let Some(i) = selected {
        let target = list.y + i as f32 * row_h;
        let y = fr.an.get(id("list-sel"), target, 28.0) - scroll;
        fr.c.fill(Rect::new(r.x, y, r.w, row_h), t::SIDE_SEL);
    }
    if app.rooms.is_empty() {
        fr.label(
            "no rooms yet",
            Style::new(t::FAINT, t::LABEL),
            r.x + fr.px(18.0),
            list.y + fr.px(6.0),
        );
    }
    let first = (scroll / row_h).floor().max(0.0) as usize;
    let count = (list.h / row_h).ceil() as usize + 2;
    for (i, room) in app.rooms.iter().enumerate().skip(first).take(count) {
        let y = list.y + i as f32 * row_h - scroll;
        let row = Rect::new(r.x + pad, y, r.w - 2.0 * pad, row_h);
        let cy = y + row_h / 2.0;
        if Some(i) != selected {
            fr.button(row, Action::Room(room.room_id().to_owned()));
        } else {
            fr.hit(row, Action::Room(room.room_id().to_owned()));
        }
        let invited = room.state() == RoomState::Invited;
        let unread = room.num_unread_messages();
        let highlight = room.num_unread_mentions() > 0 || room.num_unread_notifications() > 0;
        let mut x = row.x + fr.px(12.0);
        if i < 10 {
            let d =
                fr.f.line(&format!("{}", (i + 1) % 10), Style::new(t::FAINT, t::TINY));
            fr.text(&d, x, cy - d.h / 2.0);
        }
        x += fr.px(14.0);
        if let Some(n) = app.networks.get(room.room_id()) {
            fr.c.fill(
                Rect::new(x, cy - fr.px(3.0), fr.px(6.0), fr.px(6.0)),
                t::soft(t::rgb(n.color())),
            );
        }
        x += fr.px(12.0);
        // The count on the right.
        let mut right = row.right() - fr.px(12.0);
        if invited {
            let tx = fr.f.line("invite", Style::new(t::MAGENTA, t::TINY));
            right -= tx.w;
            fr.text(&tx, right, cy - tx.h / 2.0);
            right -= fr.px(8.0);
        } else if unread > 0 {
            // A plain number; in colour when it's for you.
            let c = if highlight { t::RED } else { t::DIM };
            let tx =
                fr.f.line(&unread.to_string(), Style::new(c, t::LABEL).bold());
            right -= tx.w;
            fr.text(&tx, right, cy - tx.h / 2.0);
            right -= fr.px(10.0);
        }
        let unread_any = unread > 0 || room.is_marked_unread();
        let style = if invited {
            Style::new(t::MAGENTA, t::BODY).italic()
        } else if unread_any || Some(i) == selected {
            Style::new(t::BRIGHT, t::BODY).bold()
        } else {
            Style::new(t::DIM.mix(t::TEXT, 0.5), t::BODY)
        };
        let name = fr.f.line_fit(&room_name(room), style, right - x);
        fr.text(&name, x, cy - name.h / 2.0);
    }
    fr.c.reset_clip();

    // Footer: what the list shows, and encryption.
    let fy = r.bottom() - footer_h + fr.px(4.0);
    let warn = app.e2ee.as_ref().and_then(|s| s.warning()).is_some();
    let rows: [(&str, &str, Vec<KeyEvent>, Option<Rgba>); 2] = [
        ("show rooms from…", "c-x s", vec![ctrl('x'), ch('s')], None),
        (
            "encryption",
            "c-x e",
            vec![ctrl('x'), ch('e')],
            warn.then_some(t::YELLOW),
        ),
    ];
    for (n, (label, k, keys, dot)) in rows.into_iter().enumerate() {
        let row = Rect::new(r.x, fy + n as f32 * fr.px(24.0), r.w, fr.px(24.0));
        let cy = row.y + row.h / 2.0;
        fr.button(row, Action::Keys(keys));
        let tx = fr.f.line(label, Style::new(t::FAINT, t::SMALL));
        fr.text(&tx, row.x + fr.px(14.0), cy - tx.h / 2.0);
        if let Some(c) = dot {
            let d = fr.px(5.0);
            fr.c.fill(Rect::new(row.x + fr.px(28.0) + tx.w, cy - d / 2.0, d, d), c);
        }
        let kt = fr.f.line(k, Style::new(t::FAINT, t::TINY));
        fr.text(&kt, row.right() - fr.px(12.0) - kt.w, cy - kt.h / 2.0);
    }
}

// ---- conversation and composer ----

fn draw_main(fr: &mut Frame, app: &mut App, r: Rect) {
    // The composer: a slab along the bottom, sized to its text.
    let card_x = r.x;
    let card_w = r.w;
    let btn = fr.st.line_h + fr.px(8.0);
    let text_x = card_x + btn + fr.px(8.0);
    let text_w = (card_x + card_w - fr.px(20.0) - text_x).max(fr.px(40.0));
    let text = app.composer.text();
    let mut spans: Vec<(String, Style)> = vec![(text.clone(), message_style())];
    spans.extend(composer_hint(app, &text));
    let laid = fr.f.layout(&spans, Some(text_w));
    let lh = fr.st.line_h;
    let max_h = lh * 8.0;
    let shown_h = laid.h.clamp(lh, max_h);
    let vpad = fr.px(8.0);
    let card_h = shown_h + 2.0 * vpad;
    let card = Rect::new(card_x, r.bottom() - card_h, card_w, card_h);

    // The line above it: replying/editing, or who's typing.
    let ctx_h = fr.px(20.0);
    let ctx_y = card.y - ctx_h;
    let timeline = Rect::new(r.x, r.y, r.w, ctx_y - r.y);
    draw_timeline(fr, app, timeline);
    draw_context_line(
        fr,
        app,
        Rect::new(card_x + fr.px(12.0), ctx_y, card_w, ctx_h),
    );
    fr.c.fill(card, t::SLAB);
    fr.hit(card, Action::Composer);
    // Attach: a square at the slab's left end.
    let b = Rect::new(
        card.x,
        card.bottom() - vpad - lh / 2.0 - btn / 2.0,
        btn,
        btn,
    );
    let hov = fr.button(b, Action::Attach);
    let c = if hov { t::TEXT } else { t::DIM };
    let (mx, my, d) = (b.x + btn / 2.0, b.y + btn / 2.0, fr.px(6.0));
    let lw = fr.px(1.5).max(1.0);
    fr.c.line((mx - d, my), (mx + d, my), lw, c);
    fr.c.line((mx, my - d), (mx, my + d), lw, c);

    // The text, scrolled to keep the caret in view.
    let cursor = app.composer.cursor();
    let (cx, cy_top, ch_h) = laid.caret(cursor);
    let offset = (cy_top + ch_h - shown_h).max(0.0);
    let ty = card.y + vpad - offset;
    fr.c.clip = Rect::new(card.x, card.y + fr.px(4.0), card.w, card.h - fr.px(8.0));
    fr.text(&laid, text_x, ty);
    let focused = app.modal.is_none() && app.switcher.is_none() && !app.show_help;
    if focused && !app.selecting() {
        let caret = Rect::new(
            (text_x + cx).round(),
            (ty + cy_top + fr.px(2.0)).round(),
            fr.px(2.0).max(1.0),
            ch_h - fr.px(4.0),
        );
        fr.c.fill(caret, t::BRIGHT);
    }
    fr.c.reset_clip();
    fr.st.composer = Some((laid, text_x, ty));
    fr.st.caret = (text_x + cx, card.y);
}

/// Faded text after what's typed: what to do when empty, or the command
/// being typed.
fn composer_hint(app: &App, text: &str) -> Vec<(String, Style)> {
    use crate::tui::cmds::{Hint, hint};
    let faint = Style::new(t::FAINT, t::BODY);
    if text.is_empty() {
        if app.selected.is_none() {
            return vec![];
        }
        let what = if app.thread.is_some() {
            "reply in the thread"
        } else {
            "write a message"
        };
        return vec![(
            format!("{what} · / for commands · f1 for help"),
            faint.italic(),
        )];
    }
    match hint(text) {
        Some(Hint::Name { rest, cmd, others }) => {
            let mut v = vec![(rest.to_owned(), Style::new(t::DIM, t::BODY))];
            if !cmd.args.is_empty() {
                v.push((format!(" {}", cmd.args), faint));
            }
            v.push((format!("  {}", lower(cmd.help)), faint.italic()));
            if !others.is_empty() {
                let list: Vec<String> = others.iter().map(|o| format!("/{o}")).collect();
                v.push((format!("  (also {}; tab)", list.join(" ")), faint));
            } else {
                v.push(("  (tab)".into(), faint));
            }
            v
        }
        Some(Hint::Args(cmd)) => vec![
            (cmd.args.to_owned(), faint),
            (format!("  {}", lower(cmd.help)), faint.italic()),
        ],
        None => vec![],
    }
}

fn draw_context_line(fr: &mut Frame, app: &App, r: Rect) {
    let cy = r.y + r.h / 2.0;
    let x = r.x + fr.px(6.0);
    if let Some(h) = app.compose_hint() {
        let tx =
            fr.f.line_fit(&lower(&h), Style::new(t::YELLOW, t::LABEL), r.w * 0.8);
        fr.text(&tx, x, cy - tx.h / 2.0);
        let bx = x + tx.w + fr.px(12.0);
        let w = fr.hint_w("c-g", "cancel");
        let b = Rect::new(bx - fr.px(6.0), r.y, w + fr.px(12.0), r.h);
        fr.button(b, Action::Keys(vec![ctrl('g')]));
        fr.hint("c-g", "cancel", bx, cy);
        return;
    }
    let typing = app
        .selected
        .as_ref()
        .and(app.view())
        .map(|v| v.typing.clone())
        .unwrap_or_default();
    let text = match typing.len() {
        0 => return,
        1 => format!("{} is typing…", typing[0]),
        2 => format!("{} and {} are typing…", typing[0], typing[1]),
        n => format!("{n} people are typing…"),
    };
    let tx =
        fr.f.line_fit(&text, Style::new(t::DIM, t::LABEL).italic(), r.w);
    fr.text(&tx, x, cy - tx.h / 2.0);
}

/// A piece of a laid-out message, relative to the message's top.
enum Part {
    Text(Rc<Text>, f32, f32),
    Fill(Rect, Rgba, f32),
    Image(Arc<Pixmap>, Rect),
    Button(Rect, Action),
    /// Clickable, without a highlight (an image).
    Hit(Rect, Action),
}

struct Laid {
    /// The message's timeline unique ID (events only).
    uid: Option<String>,
    h: f32,
    /// Space above it.
    gap: f32,
    parts: Vec<Part>,
    /// What can be done with it (for the bar shown on hover).
    actions: Vec<(&'static str, char)>,
    /// Shown only on hover: the time of grouped messages.
    hover_parts: Vec<Part>,
}

struct Cols {
    x: f32,
    time_w: f32,
    sender_w: f32,
    marks_w: f32,
    body_x: f32,
    body_w: f32,
    right: f32,
}

fn draw_timeline(fr: &mut Frame, app: &mut App, area: Rect) {
    fr.st.timeline_area = area;
    let pad = fr.px(16.0);
    let lh = fr.st.line_h;
    let Some(key) = app.view_key() else {
        if app.rooms.is_empty() {
            centered_note(fr, area, "no rooms yet: join one with /join #room:server");
        }
        return;
    };
    let Some(view) = app.views.get(&key) else {
        return;
    };
    if let Some(inviter) = view.invite.clone() {
        draw_invite(fr, area, &inviter);
        return;
    }
    if view.timeline.is_none() {
        centered_note(fr, area, "loading…");
        return;
    }
    let items = view.items.clone();
    let sel = view.selected.clone();
    let paginating = view.paginating;
    let scroll_rows = view.scroll;
    let me = app.own_user.clone();
    let in_thread = app.thread.is_some();
    let bridge = app.networks.get(&key.0).map(|n| t::soft(t::rgb(n.color())));
    let read_own = own_messages_read(&items, &me);

    let sender_w = (area.w / 7.0).clamp(fr.px(80.0), fr.px(140.0));
    let time_w = fr.px(38.0);
    let marks_w = fr.px(28.0);
    let x = area.x + pad;
    let body_x = x + time_w + sender_w + marks_w;
    let cols = Cols {
        x,
        time_w,
        sender_w,
        marks_w,
        body_x,
        body_w: (area.right() - pad - body_x).max(fr.px(80.0)),
        right: area.right() - pad,
    };

    let avail = area.h - fr.px(8.0);
    let target = scroll_rows as f32 * lh;
    let scroll_id = id(("scroll", &key));
    let disp = fr.an.get(scroll_id, target, 20.0);
    let need = avail + target.max(disp) + lh;

    // Lay out from the newest message up, until the screen (and the
    // scrolled part, and the selection) is covered.
    let mut laid: Vec<Laid> = Vec::new();
    let mut total = 0.0;
    let mut idx = items.len();
    let mut sel_span = None;
    while idx > 0 && (total < need || (sel.is_some() && sel_span.is_none())) {
        idx -= 1;
        let item = &items[idx];
        let prev = idx.checked_sub(1).map(|p| &*items[p]);
        let l = layout_item(
            fr, app, item, prev, &cols, &me, in_thread, bridge, &read_own,
        );
        if l.uid.is_some() && l.uid == sel {
            sel_span = Some((total, total + l.h + l.gap));
        }
        total += l.h + l.gap;
        laid.push(l);
    }
    let top_reached = idx == 0;

    // Scroll limits, and the selection kept in view (in whole lines, as
    // the keys scroll).
    let mut rows = scroll_rows;
    if let Some((a, b)) = sel_span {
        if b > rows as f32 * lh + avail {
            rows = ((b - avail) / lh).ceil() as usize;
        }
        if a < rows as f32 * lh {
            rows = (a / lh).floor() as usize;
        }
    }
    if top_reached {
        let max = ((total - avail).max(0.0) / lh).ceil() as usize;
        rows = rows.min(max);
    }
    let wants_more = top_reached && total <= avail + rows as f32 * lh + lh;
    if let Some(v) = app.views.get_mut(&key) {
        v.scroll = rows;
        v.wants_more = wants_more;
    }
    app.timeline_height = (avail / lh).max(1.0) as usize;
    let mut disp = disp;
    if rows != scroll_rows {
        disp = fr.an.get(scroll_id, rows as f32 * lh, 20.0);
    }
    if top_reached {
        disp = disp.min((total - avail).max(0.0));
    }

    // Draw, bottom-up.
    fr.c.clip = area;
    let bottom = area.bottom() - fr.px(4.0) + disp;
    let mut y = bottom;
    let mut bar: Option<(f32, f32, String, Actions)> = None;
    for l in &laid {
        let top = y - l.h;
        y = top - l.gap;
        if top > area.bottom() || top + l.h < area.y {
            continue;
        }
        let row = Rect::new(area.x, top - l.gap / 2.0, area.w, l.h + l.gap);
        let hovered = fr.hover(row) && l.uid.is_some();
        let selected = l.uid.is_some() && l.uid == sel;
        if let Some(uid) = &l.uid {
            let k = fr.an.get(
                id(("msg-hover", uid)),
                if hovered { 1.0 } else { 0.0 },
                25.0,
            );
            if selected {
                fr.c.fill(row, t::SELECTED_MSG);
            } else if k > 0.0 {
                fr.c.fill(row, t::ROW_HOVER.alpha(k));
            }
            fr.hit(row, Action::Message(uid.clone()));
            if (hovered || selected) && !l.actions.is_empty() {
                bar = Some((row.y, row.right(), uid.clone(), l.actions.clone()));
            }
        }
        draw_parts(fr, &l.parts, top);
        if hovered || selected {
            draw_parts(fr, &l.hover_parts, top);
        }
    }
    if paginating && top_reached {
        let tx =
            fr.f.line("loading older messages…", Style::new(t::FAINT, t::SMALL));
        fr.text(&tx, cols.body_x, y - tx.h - fr.px(6.0));
    }
    if let Some((top, right, uid, actions)) = bar {
        draw_action_bar(fr, area, top, right, &uid, &actions);
    }
    fr.c.reset_clip();

    // Scrolled up: a way back down.
    if rows > 0 {
        let tx = fr.f.line("newest messages", Style::new(t::TEXT, t::LABEL));
        let kt = fr.f.line("c-g", Style::new(t::ACCENT, t::SMALL).bold());
        let w = tx.w + kt.w + fr.px(44.0);
        let h = fr.px(30.0);
        let b = Rect::new(area.right() - w, area.bottom() - h, w, h);
        fr.c.fill(b, t::SLAB_HI);
        fr.button(b, Action::ScrollBottom);
        let cy = b.y + h / 2.0;
        let ax = b.x + fr.px(16.0);
        let d = fr.px(4.0);
        let lw = fr.px(1.5).max(1.0);
        fr.c.line((ax - d, cy - d / 2.0), (ax, cy + d / 2.0), lw, t::TEXT);
        fr.c.line((ax, cy + d / 2.0), (ax + d, cy - d / 2.0), lw, t::TEXT);
        fr.text(&tx, ax + fr.px(12.0), cy - tx.h / 2.0);
        fr.text(&kt, ax + fr.px(20.0) + tx.w, cy - kt.h / 2.0);
    }
}

fn centered_note(fr: &mut Frame, area: Rect, text: &str) {
    let tx = fr.f.line(text, Style::new(t::FAINT, t::BODY));
    fr.text(
        &tx,
        area.x + (area.w - tx.w) / 2.0,
        area.y + (area.h - tx.h) / 2.0,
    );
}

fn draw_invite(fr: &mut Frame, area: Rect, inviter: &str) {
    let a = fr.f.layout(
        &[
            ("you've been invited by ", Style::new(t::TEXT, t::TITLE)),
            (inviter, Style::new(t::BRIGHT, t::TITLE).bold()),
        ],
        Some(area.w - fr.px(80.0)),
    );
    let cy = area.y + area.h / 2.0;
    fr.text(&a, area.x + (area.w - a.w) / 2.0, cy - a.h - fr.px(16.0));
    let bw = fr.px(110.0);
    let bh = fr.px(34.0);
    let gap = fr.px(12.0);
    let x0 = area.x + (area.w - 2.0 * bw - gap) / 2.0;
    for (i, (label, k, action, color)) in [
        ("join", "/join", Action::Command("join".into()), t::GREEN),
        (
            "decline",
            "/leave",
            Action::Keys(vec![ctrl('x'), ch('k')]),
            t::DIM,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let b = Rect::new(x0 + i as f32 * (bw + gap), cy, bw, bh);
        fr.c.fill(b, t::SLAB);
        fr.button(b, action);
        let tx = fr.f.line(label, Style::new(color, t::BODY).bold());
        let kt = fr.f.line(k, Style::new(t::FAINT, t::SMALL));
        let w = tx.w + kt.w + fr.px(8.0);
        fr.text(&tx, b.x + (bw - w) / 2.0, b.y + (bh - tx.h) / 2.0);
        fr.text(
            &kt,
            b.x + (bw - w) / 2.0 + tx.w + fr.px(8.0),
            b.y + (bh - kt.h) / 2.0,
        );
    }
}

fn draw_parts(fr: &mut Frame, parts: &[Part], top: f32) {
    for p in parts {
        match p {
            Part::Text(tx, x, y) => {
                let tx = tx.clone();
                fr.text(&tx, *x, top + y);
            }
            Part::Fill(r, c, radius) => {
                fr.c.rrect(Rect::new(r.x, top + r.y, r.w, r.h), *radius, *c);
            }
            Part::Image(pm, r) => {
                let rr = Rect::new(r.x, top + r.y, r.w, r.h);
                let a = fr
                    .an
                    .get_from(id(("img", Arc::as_ptr(pm) as usize)), 0.0, 1.0, 12.0);
                fr.c.image(pm, rr, fr.px(6.0), a);
            }
            Part::Button(r, a) => {
                let rr = Rect::new(r.x, top + r.y, r.w, r.h);
                fr.button(rr, a.clone());
            }
            Part::Hit(r, a) => fr.hit(Rect::new(r.x, top + r.y, r.w, r.h), a.clone()),
        }
    }
}

/// What can be done with a message: (label, its key).
type Actions = Vec<(&'static str, char)>;

/// A small floating bar of what can be done with a message.
fn draw_action_bar(
    fr: &mut Frame,
    area: Rect,
    top: f32,
    right: f32,
    uid: &str,
    actions: &[(&'static str, char)],
) {
    let h = fr.px(22.0);
    let gap = 0.0;
    let pieces: Vec<(Rc<Text>, Rc<Text>, char)> = actions
        .iter()
        .map(|(label, k)| {
            (
                fr.f.line(label, Style::new(t::TEXT, t::SMALL)),
                fr.f.line(&k.to_string(), Style::new(t::FAINT, t::TINY)),
                *k,
            )
        })
        .collect();
    let inner = fr.px(5.0);
    let widths: Vec<f32> = pieces
        .iter()
        .map(|(a, b, _)| a.w + inner + b.w + fr.px(14.0))
        .collect();
    let w = widths.iter().sum::<f32>() + gap * (pieces.len() + 1) as f32;
    // In the message's top-right corner (where its first line rarely
    // reaches), kept on screen.
    let x = (right - w).max(area.x);
    let y = top.max(area.y);
    let bar = Rect::new(x, y, w, h);
    fr.c.fill(bar, t::SLAB_HI);
    fr.hit(bar, Action::Nothing);
    let mut bx = x + gap;
    for ((a, b, k), bw) in pieces.into_iter().zip(widths) {
        let r = Rect::new(bx, y, bw, h);
        fr.button(r, Action::MessageKeys(uid.to_owned(), vec![ch(k)]));
        let cy = r.y + r.h / 2.0;
        fr.text(&a, r.x + fr.px(7.0), cy - a.h / 2.0);
        fr.text(&b, r.x + fr.px(7.0) + a.w + inner, cy - b.h / 2.0);
        bx += bw;
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_item(
    fr: &mut Frame,
    app: &mut App,
    item: &TimelineItem,
    prev: Option<&TimelineItem>,
    cols: &Cols,
    me: &matrix_sdk::ruma::UserId,
    in_thread: bool,
    bridge: Option<Rgba>,
    read_own: &std::collections::HashSet<String>,
) -> Laid {
    let mut l = Laid {
        uid: None,
        h: 0.0,
        gap: fr.px(5.0),
        parts: Vec::new(),
        actions: Vec::new(),
        hover_parts: Vec::new(),
    };
    let divider = |fr: &mut Frame, l: &mut Laid, label: &str, color: Rgba| {
        let tx = fr.f.line(label, Style::new(color, t::SMALL));
        let h = tx.h + fr.px(8.0);
        let cx = cols.x + (cols.right - cols.x) / 2.0;
        let lx = cx - tx.w / 2.0;
        let line_c = color.alpha(0.25);
        let gap = fr.px(12.0);
        let y = h / 2.0;
        let one = fr.s.max(1.0);
        l.parts.push(Part::Fill(
            Rect::new(cols.body_x, y, (lx - gap - cols.body_x).max(0.0), one),
            line_c,
            0.0,
        ));
        l.parts.push(Part::Fill(
            Rect::new(
                lx + tx.w + gap,
                y,
                (cols.right - lx - tx.w - gap).max(0.0),
                one,
            ),
            line_c,
            0.0,
        ));
        l.parts.push(Part::Text(tx.clone(), lx, (h - tx.h) / 2.0));
        l.h = h;
        l.gap = fr.px(9.0);
    };
    let ev = match item.kind() {
        TimelineItemKind::Virtual(VirtualTimelineItem::DateDivider(ts)) => {
            let label = jiff::Timestamp::from_millisecond(ts.get().into())
                .map(|t| {
                    t.to_zoned(jiff::tz::TimeZone::system())
                        .strftime("%A %-d %B %Y")
                        .to_string()
                        .to_lowercase()
                })
                .unwrap_or_default();
            divider(fr, &mut l, &label, t::DIM);
            return l;
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::ReadMarker) => {
            divider(fr, &mut l, "new", t::RED);
            return l;
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::TimelineStart) => {
            divider(fr, &mut l, "beginning of the room", t::FAINT);
            return l;
        }
        TimelineItemKind::Event(ev) => ev,
    };
    let uid = item.unique_id().0.clone();
    l.uid = Some(uid.clone());
    let mut e = render::event(ev, me);
    if ev.sender() == me && e.kind != Kind::Info {
        e.read = Some(read_own.contains(&uid));
    }
    if in_thread {
        e.thread = None;
    }
    let grouped = e.reply_to.is_none()
        && prev.and_then(|p| p.as_event()).is_some_and(|p| {
            p.sender() == ev.sender()
                && ev.timestamp().get() >= p.timestamp().get()
                && u64::from(ev.timestamp().get()) - u64::from(p.timestamp().get())
                    < GROUP_WINDOW_MS
                && !is_info(p.content())
        });
    l.gap = if grouped { fr.px(2.0) } else { fr.px(10.0) };
    let lh = fr.st.line_h;

    // The time: always for a new group, on hover for the rest.
    let time = e
        .time
        .as_ref()
        .map(|t| t.strftime("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".into());
    let tt = fr.f.line(&time, Style::new(t::FAINT, t::TINY));
    let tpart = Part::Text(tt.clone(), cols.x, (lh - tt.h) / 2.0);
    if grouped || e.kind == Kind::Info {
        l.hover_parts.push(tpart);
    } else {
        l.parts.push(tpart);
    }

    let base = message_style();
    let (label, label_style, body, body_style) = match e.kind {
        Kind::Info => (
            String::new(),
            body_style(),
            e.body.clone(),
            Style::new(t::DIM, t::LABEL).italic(),
        ),
        Kind::Emote => (
            "*".to_owned(),
            Style::new(t::DIM, t::BODY).bold(),
            format!("{} {}", e.sender, e.body),
            base.italic(),
        ),
        Kind::Notice => (e.sender.clone(), base, e.body.clone(), base.color(t::DIM)),
        // Files and placeholders are technical: monospaced.
        Kind::Media => (
            e.sender.clone(),
            base,
            e.body.clone(),
            body_style().color(t::CYAN),
        ),
        Kind::Placeholder => (
            e.sender.clone(),
            base,
            format!("[{}]", e.body),
            body_style().color(t::FAINT).italic(),
        ),
        Kind::Text => (e.sender.clone(), base, e.body.clone(), base),
    };
    let body_style = match e.state {
        SendState::Sending => body_style.color(t::FAINT),
        _ => body_style,
    };
    if !grouped && !label.is_empty() {
        let style = if e.kind == Kind::Emote {
            label_style
        } else {
            Style::new(t::soft(t::rgb(user_color(&e.sender_id))), t::BODY).bold()
        };
        let tx = fr.f.line_fit(&label, style, cols.sender_w - fr.px(8.0));
        let sx = cols.x + cols.time_w + cols.sender_w - tx.w;
        l.parts.push(Part::Text(tx.clone(), sx, (lh - tx.h) / 2.0));
    }

    // Marks: where it came from or how far to trust it; sent / read.
    let mut marks: Vec<(String, Rgba)> = Vec::new();
    let mut suffix: Vec<(String, Style)> = Vec::new();
    let small_s = |c: Rgba| Style::new(c, t::LABEL);
    if let Some(w) = e.warning {
        match bridge {
            Some(c) if w.bridge => marks.push(("b".into(), c)),
            _ if w.serious => marks.push(("!".into(), t::RED)),
            _ => marks.push(("?".into(), t::FAINT)),
        }
        if w.serious && !(w.bridge && bridge.is_some()) {
            suffix.push((format!("  {}", lower(w.text)), small_s(t::RED)));
        }
    }
    if e.edited {
        suffix.push(("  (edited)".into(), small_s(t::FAINT)));
    }
    match (e.state, e.read) {
        (SendState::Sent, Some(true)) => marks.push(("✓✓".into(), t::CYAN)),
        (SendState::Sent, Some(false)) => marks.push(("✓".into(), t::FAINT)),
        (SendState::Sent, None) => {}
        (SendState::Sending, _) => marks.push(("…".into(), t::FAINT)),
        (SendState::Failed, _) => {
            marks.push(("✗".into(), t::RED));
            suffix.push(("  (failed to send)".into(), small_s(t::RED).bold()));
        }
    }
    if !marks.is_empty() {
        let spans: Vec<(String, Style)> = marks
            .into_iter()
            .map(|(m, c)| (m, Style::new(c, t::LABEL).bold()))
            .collect();
        let tx = fr.f.layout(&spans, None);
        let mx = cols.x + cols.time_w + cols.sender_w + (cols.marks_w - tx.w) / 2.0;
        let ty = (lh - tx.h) / 2.0;
        l.parts.push(Part::Text(tx, mx, ty));
    }

    let mut y = 0.0;
    if let Some((who, text)) = &e.reply_to {
        let tx = fr.f.line_fit(
            &format!("↳ {who}: {text}"),
            Style::new(t::DIM, t::LABEL).sans().italic(),
            cols.body_w,
        );
        l.parts.push(Part::Text(tx.clone(), cols.body_x, y));
        y += tx.h.max(lh * 0.9);
    }

    // The text.
    let formatted = matches!(e.kind, Kind::Text | Kind::Notice | Kind::Emote)
        .then_some(e.rich.as_ref())
        .flatten();
    let body_top = y;
    match formatted {
        Some(rich) => {
            let n = rich.len();
            for (i, line) in rich.iter().enumerate() {
                let mut spans: Vec<(String, Style)> = Vec::new();
                if i == 0 && e.kind == Kind::Emote {
                    spans.push((format!("{} ", e.sender), body_style));
                }
                for (text, fmt) in &line.spans {
                    spans.push((text.clone(), fmt_style(*fmt, body_style)));
                }
                if i + 1 == n {
                    spans.append(&mut suffix);
                }
                let pre = |p: &[crate::html::Span]| -> Vec<(String, Style)> {
                    p.iter()
                        .map(|(t, f)| (t.clone(), fmt_style(*f, body_style)))
                        .collect()
                };
                let first = pre(line.first.as_ref().unwrap_or(&line.prefix));
                let rest = pre(&line.prefix);
                let first_t = fr.f.layout(&first, None);
                let rest_t = fr.f.layout(&rest, None);
                let pw = if first.is_empty() && rest.is_empty() {
                    0.0
                } else {
                    first_t.w.max(rest_t.w)
                };
                if spans.iter().all(|(t, _)| t.is_empty()) {
                    y += lh;
                    continue;
                }
                let tx =
                    fr.f.layout(&spans, Some((cols.body_w - pw).max(fr.px(40.0))));
                let tops = tx.line_tops();
                for (k, top) in tops.iter().enumerate() {
                    let p = if k == 0 { &first_t } else { &rest_t };
                    if p.w > 0.0 {
                        l.parts.push(Part::Text(p.clone(), cols.body_x, y + top));
                    }
                }
                l.parts.push(Part::Text(tx.clone(), cols.body_x + pw, y));
                y += tx.h;
            }
        }
        None => {
            let mut spans = vec![(body, body_style)];
            spans.append(&mut suffix);
            let tx = fr.f.layout(&spans, Some(cols.body_w));
            l.parts.push(Part::Text(tx.clone(), cols.body_x, y));
            if e.kind == Kind::Media {
                l.parts.push(Part::Button(
                    Rect::new(cols.body_x - fr.px(4.0), y, tx.w + fr.px(8.0), tx.h),
                    Action::MessageKeys(uid.clone(), vec![ch('o')]),
                ));
            }
            y += tx.h.max(lh);
        }
    }
    let _ = body_top;

    // An image preview.
    let msg = ev.content().as_message().map(|m| m.msgtype().clone());
    if let Some(m @ MessageType::Image(c)) = &msg {
        let max_w = fr.px(360.0).min(cols.body_w);
        let max_h = fr.px(270.0);
        // Fit the box, never larger than one image pixel per logical pixel.
        let s = fr.s;
        let fit = |w: f32, h: f32| -> (f32, f32) {
            let k = (max_w / w).min(max_h / h).min(s);
            ((w * k).round().max(1.0), (h * k).round().max(1.0))
        };
        let dims = c
            .info
            .as_ref()
            .and_then(|i| Some((u64::from(i.width?) as f32, u64::from(i.height?) as f32)));
        match app.images.get_or_want(m) {
            Some(Slot::Ready(Preview::Pixels(pm))) => {
                // The sender's size when known: the preview may be a
                // smaller thumbnail of it.
                let (w, h) = (pm.width() as f32, pm.height() as f32);
                let (iw, ih) = match dims {
                    Some((dw, dh)) if ((dw / dh) - (w / h)).abs() < 0.05 => fit(dw, dh),
                    _ => fit(w, h),
                };
                y += fr.px(6.0);
                let r = Rect::new(cols.body_x, y, iw, ih);
                l.parts.push(Part::Image(pm.clone(), r));
                l.parts.push(Part::Hit(
                    r,
                    Action::MessageKeys(uid.clone(), vec![ch('v')]),
                ));
                y += ih + fr.px(4.0);
            }
            Some(Slot::Loading) => {
                if let Some((w, h)) = dims {
                    let (iw, ih) = fit(w.max(1.0), h.max(1.0));
                    y += fr.px(6.0);
                    l.parts.push(Part::Fill(
                        Rect::new(cols.body_x, y, iw, ih),
                        t::SLAB,
                        fr.px(6.0),
                    ));
                    y += ih + fr.px(4.0);
                }
            }
            _ => {}
        }
    }

    // Reactions: chips that toggle yours.
    if !e.reactions.is_empty() {
        y += fr.px(4.0);
        let mut x = cols.body_x;
        let ch_h = fr.px(24.0);
        for (k, count, mine) in &e.reactions {
            // Only a count when there's more than one.
            let n = if *count > 1 {
                format!(" {count}")
            } else {
                String::new()
            };
            let tx = fr.f.layout(
                &[
                    (k.as_str(), Style::new(t::TEXT, t::LABEL)),
                    (
                        n.as_str(),
                        Style::new(if *mine { t::ACCENT } else { t::DIM }, t::LABEL).bold(),
                    ),
                ],
                None,
            );
            let w = tx.w + fr.px(16.0);
            if x + w > cols.right && x > cols.body_x {
                x = cols.body_x;
                y += ch_h + fr.px(4.0);
            }
            let r = Rect::new(x, y, w, ch_h);
            let bg = if *mine { t::SLAB_HI } else { t::SLAB };
            l.parts.push(Part::Fill(r, bg, ch_h / 2.0));
            l.parts
                .push(Part::Button(r, Action::React(uid.clone(), k.clone())));
            l.parts.push(Part::Text(
                tx.clone(),
                x + fr.px(8.0),
                y + (ch_h - tx.h) / 2.0,
            ));
            x += w + fr.px(6.0);
        }
        y += ch_h + fr.px(2.0);
    }
    if let Some((n, latest)) = &e.thread {
        let mut text = format!("💬 {}", render::replies(*n));
        if let Some((who, line)) = latest {
            text.push_str(&format!(" · {who}: {line}"));
        }
        y += fr.px(2.0);
        let tx =
            fr.f.line_fit(&text, Style::new(t::CYAN, t::LABEL), cols.body_w);
        l.parts.push(Part::Button(
            Rect::new(cols.body_x - fr.px(4.0), y, tx.w + fr.px(8.0), tx.h),
            Action::MessageKeys(uid.clone(), vec![ch('t')]),
        ));
        l.parts.push(Part::Text(tx.clone(), cols.body_x, y));
        y += tx.h;
    }
    l.h = y.max(lh);

    // What the bar on hover offers.
    if e.kind != Kind::Info && ev.event_id().is_some() {
        l.actions.push(("reply", 'r'));
        if !in_thread {
            l.actions.push(("thread", 't'));
        }
        l.actions.push((crate::config::reaction(), '+'));
        l.actions.push(("react", 'a'));
        if ev.is_own() && ev.is_editable() {
            l.actions.push(("edit", 'e'));
        }
        if ev.is_own() {
            l.actions.push(("delete", 'd'));
        }
        if let Some(m) = &msg
            && crate::media::info(m).is_some()
        {
            if matches!(m, MessageType::Image(_)) {
                l.actions.push(("view", 'v'));
            }
            l.actions.push(("open", 'o'));
            l.actions.push(("save", 's'));
        }
        l.actions.push(("copy", 'c'));
        l.actions.push(("info", 'i'));
    }
    l
}

fn fmt_style(f: crate::html::Fmt, base: Style) -> Style {
    if f.faint {
        return Style::new(t::FAINT, base.size);
    }
    let mut s = base;
    s.bold |= f.bold || f.heading;
    s.italic |= f.italic;
    s.underline |= f.underline;
    s.strike |= f.strike;
    if f.heading {
        s.size = base.size * 1.15;
    }
    if let Some([r, g, b]) = f.color {
        s.color = Rgba(r, g, b, 255);
    }
    if f.code {
        s.mono = true;
        s.color = Rgba::hex(0xf0b78a);
        s.bg = Some(Rgba::hex(0x2c2c2c));
    }
    if f.link {
        s.color = t::LINK;
        s.underline = true;
    }
    if f.spoiler {
        s.hidden = true;
        s.bg = Some(Rgba::hex(0x3a3a3a));
    }
    s
}
