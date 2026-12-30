//! What opens on top of the main screen: dialogs, the room switcher, the
//! help, the emoji picker, an image. They fade and grow in quickly, over a
//! dimmed screen.

use crossterm::event::{KeyCode, KeyEvent};
use matrix_sdk::encryption::recovery::RecoveryState;

use super::anim::id;
use super::keys::{ch, plain};
use super::paint::{Rect, Rgba};
use super::text::Style;
use super::theme::{self as t, lower};
use super::view::{Action, Frame, body_style};
use crate::e2ee::{self, VerifyEvent};
use crate::sanitize;
use crate::tui::app::{App, room_name};
use crate::tui::modal::{Modal, Purpose};

/// How fast things open.
const OPEN: f32 = 22.0;

pub fn draw(fr: &mut Frame, app: &mut App, main: Rect) {
    if let Some(p) = app.emoji_picker() {
        draw_emoji_picker(fr, &p, main);
    }
    let full = Rect::new(0.0, 0.0, fr.c.width(), fr.c.height());
    // The screen dims under whatever is open.
    let open = app.modal.is_some() || app.switcher.is_some() || app.show_help;
    let dim = fr.an.get(id("dim"), if open { 1.0 } else { 0.0 }, OPEN);
    if dim > 0.0 {
        fr.c.fill(full, Rgba(10, 10, 9, 255).alpha(0.6 * dim));
    }
    if app.switcher.is_some() {
        draw_switcher(fr, app, full);
    } else {
        fr.an.reset(id("switcher"));
    }
    if app.modal.is_some() {
        draw_modal(fr, app, full);
    } else {
        fr.an.reset(id("modal"));
    }
    if app.show_help {
        draw_help(fr, app, full);
    } else {
        fr.an.reset(id("help"));
    }
    match app.lightbox.clone() {
        Some(img) => {
            let k = fr.an.get_from(id("lightbox"), 0.0, 1.0, OPEN);
            fr.c.fill(full, Rgba(0, 0, 0, 255).alpha(0.88 * k));
            let max_w = full.w * 0.92;
            let max_h = full.h * 0.9;
            let (w, h) = (img.width() as f32, img.height() as f32);
            let s = (max_w / w).min(max_h / h).min(fr.s * 2.0);
            let grow = 0.96 + 0.04 * k;
            let (iw, ih) = (w * s * grow, h * s * grow);
            let r = Rect::new((full.w - iw) / 2.0, (full.h - ih) / 2.0, iw, ih);
            fr.c.image(&img, r, fr.px(6.0), k);
            fr.hit(full, Action::CloseLightbox);
        }
        None => fr.an.reset(id("lightbox")),
    }
}

/// A flat slab that fades in: returns its rectangle and opacity.
fn card(fr: &mut Frame, anim: &str, r: Rect) -> (Rect, f32) {
    let k = fr.an.get_from(id(anim), 0.0, 1.0, OPEN);
    let rr = Rect::new(r.x.round(), r.y.round(), r.w.round(), r.h.round());
    fr.c.fill(rr, t::SLAB.alpha(k));
    (rr, k)
}

fn title(fr: &mut Frame, text: &str, x: f32, y: f32, k: f32) -> f32 {
    let tx = fr.f.line(text, Style::new(t::DIM, t::LABEL).bold());
    fr.text_a(&tx, x, y, k);
    tx.h
}

/// A button with a label and its key: (label, key, what it types, colour).
type Button = (String, &'static str, Vec<KeyEvent>, Rgba);

fn button_w(fr: &mut Frame, b: &Button) -> f32 {
    let a = fr.f.line(&b.0, Style::new(b.3, t::LABEL).bold());
    let k = fr.f.line(b.1, Style::new(t::FAINT, t::SMALL));
    a.w + k.w + fr.px(30.0)
}

/// A row of buttons, right-aligned at `right`.
fn buttons(fr: &mut Frame, list: Vec<Button>, right: f32, y: f32, k: f32) -> f32 {
    let h = fr.px(32.0);
    let gap = fr.px(8.0);
    let widths: Vec<f32> = list.iter().map(|b| button_w(fr, b)).collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * (list.len().saturating_sub(1)) as f32;
    let mut x = right - total;
    for (b, w) in list.into_iter().zip(widths) {
        let r = Rect::new(x, y, w, h);
        fr.c.fill(r, t::SLAB_HI.alpha(k));
        fr.button(r, Action::Keys(b.2));
        let a = fr.f.line(&b.0, Style::new(b.3, t::LABEL).bold());
        let kt = fr.f.line(b.1, Style::new(t::FAINT, t::SMALL));
        let cy = y + h / 2.0;
        fr.text_a(&a, x + fr.px(12.0), cy - a.h / 2.0, k);
        fr.text_a(&kt, x + fr.px(18.0) + a.w, cy - kt.h / 2.0, k);
        x += w + gap;
    }
    h
}

/// Wrapped text in a card; returns its height.
fn para(fr: &mut Frame, spans: &[(String, Style)], x: f32, y: f32, w: f32, k: f32) -> f32 {
    let tx = fr.f.layout(spans, Some(w));
    fr.text_a(&tx, x, y, k);
    tx.h
}

fn esc() -> Vec<KeyEvent> {
    vec![plain(KeyCode::Esc)]
}

fn enter() -> Vec<KeyEvent> {
    vec![plain(KeyCode::Enter)]
}

/// What a dialog shows, whatever it is.
#[derive(Default)]
struct Dialog {
    title: String,
    /// Paragraphs.
    body: Vec<Vec<(String, Style)>>,
    /// (label, value, value colour) rows.
    table: Vec<(String, String, Rgba)>,
    /// An input field: (shown text, placeholder).
    input: Option<(String, String)>,
    /// Large emoji with their names (verification).
    emojis: Vec<(String, String)>,
    /// Choices (the "show rooms from" list): (label, indent, colour, ticked).
    choices: Vec<(String, u8, Option<Rgba>, bool)>,
    chosen: usize,
    /// Shown big, to copy (a recovery key).
    secret: Option<String>,
    /// Action buttons stacked as a list (the encryption panel), or in a row.
    list: Vec<Button>,
    buttons: Vec<Button>,
    width: f32,
    busy: bool,
}

fn plain_text(s: &str) -> Vec<(String, Style)> {
    vec![(lower(s), body_style())]
}

fn dialog(app: &App) -> Option<Dialog> {
    let modal = app.modal.as_ref()?;
    let mut d = Dialog {
        width: 520.0,
        ..Default::default()
    };
    let close = || ("close".to_owned(), "esc", esc(), t::TEXT);
    match modal {
        Modal::Encryption => {
            d.title = "encryption".into();
            d.width = 560.0;
            match &app.e2ee {
                None => d.body.push(plain_text("checking…")),
                Some(st) => {
                    let yn = |b: bool, y: &str, n: &str| {
                        if b {
                            (y.to_owned(), t::GREEN)
                        } else {
                            (n.to_owned(), t::YELLOW)
                        }
                    };
                    let rows = [
                        (
                            "encryption identity",
                            yn(st.identity, "set up", "not set up"),
                        ),
                        (
                            "this device",
                            yn(st.device_verified, "verified", "not verified"),
                        ),
                        (
                            "recovery key",
                            yn(
                                st.recovery == RecoveryState::Enabled,
                                e2ee::recovery_label(st.recovery),
                                e2ee::recovery_label(st.recovery),
                            ),
                        ),
                        (
                            "key backup",
                            (e2ee::backup_label(st.backup).to_owned(), t::TEXT),
                        ),
                    ];
                    for (label, (value, c)) in rows {
                        d.table.push((label.into(), lower(&value), c));
                    }
                    if !st.identity {
                        d.body.push(plain_text(
                            "Set up encryption to verify your devices and keep a backup of \
                             your message keys.",
                        ));
                        d.list
                            .push(("set up encryption".into(), "s", vec![ch('s')], t::GREEN));
                    } else {
                        if !st.device_verified {
                            d.body.push(plain_text(
                                "Verify this device to read your message history and be \
                                 trusted by others.",
                            ));
                        }
                        d.list.push((
                            "enter your recovery key".into(),
                            "r",
                            vec![ch('r')],
                            t::TEXT,
                        ));
                        if st.other_devices || !st.device_verified {
                            d.list.push((
                                "verify with another device".into(),
                                "v",
                                vec![ch('v')],
                                t::TEXT,
                            ));
                        }
                        if st.device_verified {
                            let what = if st.recovery == RecoveryState::Enabled {
                                "create a new recovery key"
                            } else {
                                "create a recovery key"
                            };
                            d.list.push((what.into(), "k", vec![ch('k')], t::TEXT));
                        }
                        d.list.push((
                            "reset everything (lost all devices and key)".into(),
                            "R",
                            vec![ch('R')],
                            t::RED,
                        ));
                    }
                }
            }
            d.buttons.push(close());
        }
        Modal::Input { purpose, text } => {
            d.title = lower(purpose_title(purpose));
            let shown = if matches!(purpose, Purpose::RecoveryKey | Purpose::Password(_)) {
                "•".repeat(text.chars().count())
            } else {
                text.clone()
            };
            let hint = match purpose {
                Purpose::RecoveryKey => "Type or paste it (spaces don't matter).",
                Purpose::Password(_) => "Your account password.",
                Purpose::React(_) => "An emoji, or a shortcode like :+1: :heart: :tada: :eyes:",
                Purpose::Upload => "Path of the file (~ for your home folder).",
                Purpose::Nick(_) => "Only you see it. Empty: back to their own name.",
                Purpose::ConfirmReset => {
                    "Creates a new identity: contacts see it changed, your other devices \
                     must be verified again, and messages you can't read now are lost. \
                     Type \"reset\" to go on."
                }
            };
            d.body.push(plain_text(hint));
            d.input = Some((shown, String::new()));
            d.buttons.push(("cancel".into(), "esc", esc(), t::TEXT));
            d.buttons.push(("ok".into(), "enter", enter(), t::ACCENT));
        }
        Modal::Info { title, lines } => {
            d.title = lower(title.trim());
            d.width = 580.0;
            for l in lines {
                d.body
                    .push(if l.is_empty() { vec![] } else { plain_text(l) });
            }
            d.buttons.push(close());
        }
        Modal::RecoveryKey(key) => {
            d.title = "recovery key".into();
            d.width = 580.0;
            d.body.push(plain_text("This is your recovery key:"));
            d.secret = Some(key.clone());
            d.body.push(plain_text(
                "Save it in a password manager now. You'll need it to read your messages \
                 on a new device when no other device is around.",
            ));
            d.buttons
                .push(("it's saved".into(), "enter", enter(), t::ACCENT));
        }
        Modal::Busy(text) => {
            d.title = "please wait".into();
            d.width = 420.0;
            d.body.push(plain_text(text));
            d.busy = true;
        }
        Modal::Spaces { selected } => {
            d.title = "show rooms from".into();
            d.width = 440.0;
            for (label, level, f, color) in app.filter_choices() {
                d.choices.push((
                    lower(&label),
                    level,
                    color.map(|c| t::soft(t::rgb(c))),
                    f == app.filter,
                ));
            }
            d.chosen = *selected;
            if d.choices.len() == 1 {
                d.body
                    .push(plain_text("(no spaces or bridged chats found yet)"));
            }
            d.buttons.push(close());
        }
        Modal::Confirm { text, .. } => {
            d.title = "confirm".into();
            let text = text.trim_end_matches(" [y/n]");
            d.body.push(plain_text(text));
            d.buttons.push(("no".into(), "n", vec![ch('n')], t::TEXT));
            d.buttons
                .push(("yes".into(), "y", vec![ch('y')], t::ACCENT));
        }
        Modal::Verify { state, .. } => {
            d.title = "verification".into();
            d.width = 600.0;
            match state {
                VerifyEvent::Incoming { from } => {
                    d.body.push(vec![
                        (from.clone(), body_style().bold()),
                        (" wants to verify with you.".into(), body_style()),
                    ]);
                    d.buttons
                        .push(("decline".into(), "d", vec![ch('d')], t::TEXT));
                    d.buttons
                        .push(("accept".into(), "a", vec![ch('a')], t::ACCENT));
                }
                VerifyEvent::Waiting(text) => {
                    d.body.push(plain_text(text));
                    d.busy = true;
                    d.buttons.push(("cancel".into(), "esc", esc(), t::TEXT));
                }
                VerifyEvent::Emojis(list) => {
                    d.body.push(plain_text(
                        "Check that the other side shows the same emojis, in the same order:",
                    ));
                    d.emojis = list
                        .iter()
                        .map(|(s, n)| (s.clone(), sanitize::line(n).to_lowercase()))
                        .collect();
                    d.buttons
                        .push(("they don't match".into(), "n", vec![ch('n')], t::RED));
                    d.buttons
                        .push(("they match".into(), "y", vec![ch('y')], t::GREEN));
                }
                VerifyEvent::Done => {
                    d.body.push(vec![(
                        "verified.".into(),
                        body_style().color(t::GREEN).bold(),
                    )]);
                    d.buttons.push(close());
                }
                VerifyEvent::Cancelled(why) => {
                    d.body
                        .push(plain_text(&format!("Verification stopped: {why}")));
                    d.buttons.push(close());
                }
            }
        }
    }
    Some(d)
}

fn purpose_title(p: &Purpose) -> &'static str {
    match p {
        Purpose::RecoveryKey => "Enter your recovery key",
        Purpose::Password(_) => "Confirm with your account password",
        Purpose::ConfirmReset => "Reset encryption identity",
        Purpose::React(_) => "React",
        Purpose::Upload => "Send a file",
        Purpose::Nick(_) => "Your name for them",
    }
}

fn draw_modal(fr: &mut Frame, app: &mut App, full: Rect) {
    let Some(d) = dialog(app) else { return };
    let w = fr.px(d.width).min(full.w - fr.px(32.0));
    let pad = fr.px(22.0);
    let inner_w = w - 2.0 * pad;
    let lh = fr.st.line_h;

    // Measure: lay everything out once to know the height.
    let mut h = pad + fr.px(26.0);
    for p in &d.body {
        h += if p.is_empty() {
            lh * 0.6
        } else {
            fr.f.layout(p, Some(inner_w)).h + fr.px(6.0)
        };
    }
    let row_h = fr.px(28.0);
    if !d.table.is_empty() {
        h += d.table.len() as f32 * row_h + fr.px(10.0);
    }
    if d.secret.is_some() {
        h += fr.px(64.0);
    }
    if !d.emojis.is_empty() {
        h += fr.px(84.0);
    }
    if d.input.is_some() {
        h += fr.px(50.0);
    }
    if d.busy {
        h += fr.px(18.0);
    }
    h += d.choices.len() as f32 * row_h;
    if !d.list.is_empty() {
        h += fr.px(6.0) + d.list.len() as f32 * fr.px(34.0);
    }
    if !d.buttons.is_empty() {
        h += fr.px(50.0);
    }
    h += pad - fr.px(8.0);
    let h = h.min(full.h - fr.px(32.0));
    let r = Rect::new((full.w - w) / 2.0, (full.h - h) / 2.0, w, h);

    // Clicking outside closes it (like Esc), except while waiting.
    if !d.busy || matches!(app.modal, Some(Modal::Verify { .. })) {
        fr.hit(full, Action::Keys(esc()));
    } else {
        fr.hit(full, Action::Nothing);
    }
    let (r, k) = card(fr, "modal", r);
    fr.hit(r, Action::Nothing);
    let x = r.x + pad;
    let mut y = r.y + pad - fr.px(4.0);
    y += title(fr, &d.title, x, y, k) + fr.px(10.0);

    if !d.table.is_empty() {
        for (label, value, c) in &d.table {
            let a = fr.f.line(label, Style::new(t::DIM, t::BODY));
            let b = fr.f.line(value, Style::new(*c, t::BODY));
            fr.text_a(&a, x, y + (row_h - a.h) / 2.0, k);
            fr.text_a(&b, x + fr.px(190.0), y + (row_h - b.h) / 2.0, k);
            y += row_h;
        }
        y += fr.px(10.0);
    }
    for p in &d.body {
        if p.is_empty() {
            y += lh * 0.6;
            continue;
        }
        y += para(fr, p, x, y, inner_w, k) + fr.px(6.0);
    }
    if let Some(secret) = &d.secret {
        let tx = fr.f.line(secret, Style::new(t::BRIGHT, t::TITLE).bold());
        let box_r = Rect::new(x, y + fr.px(6.0), inner_w, fr.px(44.0));
        fr.c.fill(box_r, t::BG.alpha(k));
        fr.text_a(
            &tx,
            box_r.x + fr.px(14.0),
            box_r.y + (box_r.h - tx.h) / 2.0,
            k,
        );
        let ct = fr.f.line("copy", Style::new(t::ACCENT, t::LABEL).bold());
        let b = Rect::new(
            box_r.right() - ct.w - fr.px(28.0),
            box_r.y + fr.px(6.0),
            ct.w + fr.px(20.0),
            box_r.h - fr.px(12.0),
        );
        fr.button(b, Action::Copy(secret.clone()));
        fr.text_a(&ct, b.x + fr.px(10.0), b.y + (b.h - ct.h) / 2.0, k);
        y += fr.px(64.0);
    }
    if !d.emojis.is_empty() {
        let n = d.emojis.len() as f32;
        let cell = inner_w / n;
        for (i, (sym, name)) in d.emojis.iter().enumerate() {
            let cx = x + cell * (i as f32 + 0.5);
            let e = fr.f.line(sym, Style::new(t::TEXT, 30.0));
            fr.text_a(&e, cx - e.w / 2.0, y + fr.px(6.0), k);
            let nt =
                fr.f.line_fit(name, Style::new(t::DIM, t::SMALL), cell - fr.px(4.0));
            fr.text_a(&nt, cx - nt.w / 2.0, y + fr.px(56.0), k);
        }
        y += fr.px(84.0);
    }
    if let Some((shown, _)) = &d.input {
        let box_r = Rect::new(x, y + fr.px(6.0), inner_w, fr.px(38.0));
        fr.c.fill(box_r, t::BG.alpha(k));
        let tx =
            fr.f.line_fit(shown, Style::new(t::BRIGHT, t::BODY), box_r.w - fr.px(30.0));
        let ty = box_r.y + (box_r.h - lh) / 2.0;
        fr.text_a(&tx, box_r.x + fr.px(12.0), ty, k);
        fr.c.fill(
            Rect::new(
                (box_r.x + fr.px(13.0) + tx.w).round(),
                ty + fr.px(2.0),
                fr.px(2.0).max(1.0),
                lh - fr.px(4.0),
            ),
            t::ACCENT.alpha(k),
        );
        y += fr.px(50.0);
    }
    if d.busy {
        // An indeterminate bar.
        let bar = Rect::new(x, y + fr.px(8.0), inner_w, fr.px(3.0));
        fr.c.fill(bar, t::BG.alpha(k));
        let phase = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 1400) as f32
            / 1400.0;
        let seg = inner_w * 0.3;
        let sx = x - seg + (inner_w + seg) * phase;
        let s0 = sx.max(x);
        let s1 = (sx + seg).min(x + inner_w);
        if s1 > s0 {
            fr.c.fill(Rect::new(s0, bar.y, s1 - s0, bar.h), t::ACCENT.alpha(k));
        }
        fr.st.animating = true;
        y += fr.px(18.0);
    }
    for (i, (label, level, color, ticked)) in d.choices.iter().enumerate() {
        let row = Rect::new(x - fr.px(8.0), y, inner_w + fr.px(16.0), row_h);
        if i == d.chosen {
            fr.c.fill(row, t::SELECTED.alpha(k));
        }
        fr.button(row, Action::SpaceChoice(i));
        let indent = fr.px(16.0) * *level as f32;
        if *ticked {
            let tk = fr.f.line("✓", Style::new(t::ACCENT, t::LABEL));
            fr.text_a(&tk, x, y + (row_h - tk.h) / 2.0, k);
        }
        let tx = fr.f.line_fit(
            label,
            Style::new(color.unwrap_or(t::TEXT), t::BODY),
            inner_w - indent - fr.px(22.0),
        );
        fr.text_a(&tx, x + fr.px(22.0) + indent, y + (row_h - tx.h) / 2.0, k);
        y += row_h;
    }
    if !d.list.is_empty() {
        y += fr.px(6.0);
        for (label, key, keys, color) in d.list {
            let row = Rect::new(x - fr.px(8.0), y, inner_w + fr.px(16.0), fr.px(32.0));
            fr.button(row, Action::Keys(keys));
            let tx = fr.f.line(&label, Style::new(color, t::BODY));
            fr.text_a(&tx, x + fr.px(2.0), y + (row.h - tx.h) / 2.0, k);
            let kt = fr.f.line(key, Style::new(t::ACCENT, t::SMALL).bold());
            fr.text_a(
                &kt,
                row.right() - fr.px(12.0) - kt.w,
                y + (row.h - kt.h) / 2.0,
                k,
            );
            y += fr.px(34.0);
        }
    }
    if !d.buttons.is_empty() {
        let by = (r.bottom() - pad - fr.px(32.0)).max(y + fr.px(10.0));
        buttons(fr, d.buttons, r.right() - pad, by, k);
    }
}

fn draw_switcher(fr: &mut Frame, app: &mut App, full: Rect) {
    let matches = app.switcher_matches();
    let Some(sw) = &app.switcher else { return };
    let w = fr.px(520.0).min(full.w - fr.px(32.0));
    let row_h = fr.px(32.0);
    let shown = matches.len().clamp(1, 10);
    let pad = fr.px(10.0);
    let field_h = fr.px(44.0);
    let h = field_h + pad + shown as f32 * row_h + pad;
    let r = Rect::new((full.w - w) / 2.0, full.h * 0.16, w, h);
    fr.hit(full, Action::Keys(esc()));
    let (r, k) = card(fr, "switcher", r);
    fr.hit(r, Action::Nothing);

    let x = r.x + fr.px(18.0);
    let cy = r.y + field_h / 2.0 + fr.px(4.0);
    let q = fr.f.line(&sw.query, Style::new(t::BRIGHT, t::TITLE));
    let qx = x;
    if sw.query.is_empty() {
        let p =
            fr.f.line("switch to a room…", Style::new(t::FAINT, t::TITLE));
        fr.text_a(&p, qx, cy - p.h / 2.0, k);
    }
    fr.text_a(&q, qx, cy - q.h / 2.0, k);
    fr.c.fill(
        Rect::new(
            (qx + q.w + fr.px(1.0)).round(),
            cy - fr.px(9.0),
            fr.px(2.0).max(1.0),
            fr.px(18.0),
        ),
        t::ACCENT.alpha(k),
    );
    let line_y = r.y + field_h + fr.px(4.0);
    fr.c.fill(
        Rect::new(r.x + fr.px(12.0), line_y, r.w - fr.px(24.0), fr.s.max(1.0)),
        Rgba(255, 255, 255, 14),
    );
    let first = sw.selected.saturating_sub(shown - 1);
    let mut y = line_y + pad / 2.0;
    if matches.is_empty() {
        let tx = fr.f.line("no match", Style::new(t::FAINT, t::BODY));
        fr.text_a(&tx, x, y + (row_h - tx.h) / 2.0, k);
    }
    let selected = sw.selected;
    for (n, &i) in matches.iter().enumerate().skip(first).take(shown) {
        let row = Rect::new(r.x, y, r.w, row_h);
        if n == selected {
            let sy = fr.an.get(id("switch-sel"), row.y, 30.0);
            fr.c.fill(Rect::new(row.x, sy, row.w, row_h), t::SELECTED.alpha(k));
        }
        fr.button(row, Action::Switch(n));
        let room = &app.rooms[i];
        let mut tx_x = x;
        if let Some(net) = app.networks.get(room.room_id()) {
            fr.c.fill(
                Rect::new(x, y + row_h / 2.0 - fr.px(3.0), fr.px(6.0), fr.px(6.0)),
                t::soft(t::rgb(net.color())),
            );
            tx_x += fr.px(14.0);
        }
        let unread = room.num_unread_messages() > 0;
        let style = if unread {
            Style::new(t::BRIGHT, t::BODY).bold()
        } else {
            Style::new(t::TEXT, t::BODY)
        };
        let tx =
            fr.f.line_fit(&room_name(room), style, row.right() - tx_x - fr.px(10.0));
        fr.text_a(&tx, tx_x, y + (row_h - tx.h) / 2.0, k);
        y += row_h;
    }
}

fn draw_help(fr: &mut Frame, app: &mut App, full: Rect) {
    let w = fr.px(760.0).min(full.w - fr.px(40.0));
    let h = (full.h * 0.86).min(fr.px(820.0));
    let r = Rect::new((full.w - w) / 2.0, (full.h - h) / 2.0, w, h);
    fr.hit(full, Action::Keys(esc()));
    let (r, k) = card(fr, "help", r);
    fr.hit(r, Action::Nothing);
    let pad = fr.px(26.0);
    let key_w = fr.px(210.0);
    let x = r.x + pad;
    let lh = fr.st.line_h;
    let tt = title(fr, "help", x, r.y + pad - fr.px(6.0), k);
    let area = Rect::new(r.x, r.y + pad + tt + fr.px(8.0), r.w, r.h - 2.0 * pad - tt);

    let mut sections: Vec<(String, Vec<(String, String)>)> = crate::tui::ui::HELP
        .iter()
        .map(|(title, rows)| {
            (
                title.to_lowercase(),
                rows.iter()
                    .map(|(k, d)| {
                        (
                            k.to_lowercase(),
                            lower(d)
                                .replace(" full screen (cacaview)", "")
                                .replace("👍", crate::config::reaction()),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    let mut cmds: Vec<(String, String)> = crate::tui::cmds::COMMANDS
        .iter()
        .map(|c| {
            let mut k = format!("/{}", c.name);
            if !c.args.is_empty() {
                k = format!("{k} {}", c.args);
            }
            (k, lower(c.help))
        })
        .collect();
    cmds.push(("//text".into(), "send text that starts with /".into()));
    sections.push(("commands".into(), cmds));
    sections.push((
        "mouse".into(),
        vec![
            (
                "click".into(),
                "a room, a message (again to unselect)".into(),
            ),
            ("hover a message".into(), "what you can do with it".into()),
            ("click a reaction".into(), "add or remove yours".into()),
            ("drop a file".into(), "send it to the room".into()),
            ("middle click".into(), "paste the selection".into()),
            ("c-S-v".into(), "paste".into()),
            (
                "c-+ c-- c-0".into(),
                "bigger, smaller, back to the scale setting (or c-wheel)".into(),
            ),
        ],
    ));

    // Lay out, then scroll in lines (like the keys).
    let mut rows: Vec<(
        f32,
        Option<std::rc::Rc<super::text::Text>>,
        std::rc::Rc<super::text::Text>,
    )> = Vec::new();
    for (title, list) in sections {
        if !rows.is_empty() {
            rows.push((lh * 0.6, None, fr.f.line("", body_style())));
        }
        let tt = fr.f.line(&title, Style::new(t::BRIGHT, t::BODY).bold());
        rows.push((tt.h + fr.px(6.0), None, tt));
        for (kk, dd) in list {
            let kt = fr.f.layout(
                &[(kk.as_str(), Style::new(t::ACCENT, t::LABEL).bold())],
                Some(key_w - fr.px(12.0)),
            );
            let dt = fr.f.layout(
                &[(dd.as_str(), Style::new(t::TEXT, t::LABEL))],
                Some(area.w - 2.0 * pad - key_w),
            );
            rows.push((kt.h.max(dt.h) + fr.px(4.0), Some(kt), dt));
        }
    }
    let total: f32 = rows.iter().map(|r| r.0).sum();
    let max_scroll = ((total - area.h) / lh).ceil().max(0.0) as usize;
    app.help_scroll = app.help_scroll.min(max_scroll);
    let off = fr
        .an
        .get(id("help-scroll"), app.help_scroll as f32 * lh, 20.0);
    fr.c.clip = area;
    let mut y = area.y - off;
    for (rh, kt, dt) in rows {
        if y + rh >= area.y && y <= area.bottom() {
            match kt {
                Some(kt) => {
                    fr.text_a(&kt, x, y, k);
                    fr.text_a(&dt, x + key_w, y, k);
                }
                None => fr.text_a(&dt, x, y, k),
            }
        }
        y += rh;
    }
    fr.c.reset_clip();
    if max_scroll > 0 {
        // Where we are, as a thin bar.
        let track = Rect::new(r.right() - fr.px(8.0), area.y, fr.px(3.0), area.h);
        let frac = area.h / total;
        let th = (track.h * frac).max(fr.px(24.0));
        let ty = track.y + (track.h - th) * (off / (max_scroll as f32 * lh)).min(1.0);
        fr.c.fill(
            Rect::new(track.x, ty, track.w, th),
            Rgba(255, 255, 255, 30).alpha(k),
        );
    }
}

fn draw_emoji_picker(fr: &mut Frame, p: &crate::tui::emoji::Picker, main: Rect) {
    let row_h = fr.px(28.0);
    let shown = p.found.len().min(8);
    let pad = fr.px(6.0);
    let rows: Vec<_> = p
        .found
        .iter()
        .map(|(code, e)| {
            (
                fr.f.line(e, Style::new(t::TEXT, 16.0)),
                fr.f.line(&format!(":{code}:"), Style::new(t::DIM, t::LABEL)),
            )
        })
        .collect();
    let w = rows.iter().map(|(a, b)| a.w + b.w).fold(0.0, f32::max) + fr.px(44.0);
    let hint =
        fr.f.line("tab inserts · esc", Style::new(t::FAINT, t::TINY));
    let w = w.max(hint.w + fr.px(24.0));
    let h = shown as f32 * row_h + 2.0 * pad + fr.px(20.0);
    let (cx, cy) = fr.st.caret;
    let x = cx
        .min(main.right() - w - fr.px(8.0))
        .max(main.x + fr.px(8.0));
    let r = Rect::new(x, cy - h - fr.px(8.0), w, h);
    let k = fr.an.get_from(id("emoji"), 0.0, 1.0, OPEN);
    fr.c.fill(r, t::SLAB_HI.alpha(k));
    fr.hit(r, Action::Nothing);
    let first = p.selected.saturating_sub(shown - 1);
    let mut y = r.y + pad;
    for (i, (e, code)) in rows.into_iter().enumerate().skip(first).take(shown) {
        let row = Rect::new(r.x, y, r.w, row_h);
        if i == p.selected {
            fr.c.fill(row, t::SELECTED.alpha(k));
        }
        fr.button(row, Action::Emoji(i));
        fr.text_a(&e, row.x + fr.px(8.0), y + (row_h - e.h) / 2.0, k);
        fr.text_a(
            &code,
            row.x + fr.px(16.0) + e.w,
            y + (row_h - code.h) / 2.0,
            k,
        );
        y += row_h;
    }
    fr.text_a(&hint, r.x + fr.px(14.0), r.bottom() - fr.px(18.0), k);
}
