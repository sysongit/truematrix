//! Drawing. Everything shown here is already sanitized (see `render`), so
//! it's only about layout and style.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::images::{Images, Slot};

use matrix_sdk_ui::eyeball_im::Vector;

use matrix_sdk::RoomState;
use matrix_sdk::ruma::UserId;
use matrix_sdk_ui::timeline::{
    TimelineItem, TimelineItemContent, TimelineItemKind, VirtualTimelineItem,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::app::{App, Connection, Level, room_name};
use super::wrap::{truncate, wrap};
use crate::render::{self, Kind, SendState};
use crate::sanitize;

const MAX_COMPOSER_ROWS: usize = 8;
/// Colours. Backgrounds are dark greys from the 256-colour palette (made
/// for dark terminal themes); text colours use the terminal's own palette
/// so they follow its theme.
pub mod theme {
    use ratatui::style::{Color, Modifier, Style};

    pub const BAR_BG: Color = Color::Indexed(236);
    pub const LIST_BG: Color = Color::Indexed(234);
    pub const SELECTED_BG: Color = Color::Indexed(24);
    pub const DIM: Color = Color::Indexed(244);
    pub const FAINT: Color = Color::Indexed(240);

    pub fn bar() -> Style {
        Style::new().bg(BAR_BG).fg(Color::Indexed(252))
    }
    pub fn dim() -> Style {
        Style::new().fg(DIM)
    }
    pub fn faint() -> Style {
        Style::new().fg(FAINT)
    }
    pub fn key() -> Style {
        Style::new()
            .fg(Color::LightCyan)
            .add_modifier(Modifier::BOLD)
    }
    /// An unread count: red for mentions, else accent.
    pub fn badge(highlight: bool) -> Style {
        let bg = if highlight {
            Color::Red
        } else {
            Color::Indexed(31)
        };
        Style::new()
            .bg(bg)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    }
}

/// Messages from the same sender this close together share one name label.
const GROUP_WINDOW_MS: u64 = 5 * 60 * 1000;

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let [main, status] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);

    // Narrow terminals: no room list (C-x b still works).
    let right = if main.width >= 60 {
        let list_w = (main.width / 4).clamp(18, 32);
        let [list, sep, right] = Layout::horizontal([
            Constraint::Length(list_w),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(main);
        draw_room_list(f, app, list);
        draw_vertical_rule(f, sep);
        right
    } else {
        main
    };

    // Composer: a rule, then the text.
    let text_w = right.width as usize;
    let (rows, cursor) = app.composer.layout(text_w.saturating_sub(1));
    let visible = rows.len().min(MAX_COMPOSER_ROWS);
    let [header, timeline, rule, composer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(visible as u16),
    ])
    .areas(right);

    draw_header(f, app, header);
    app.timeline_height = timeline.height as usize;
    draw_timeline(f, app, timeline);
    draw_rule(f, app, rule);
    let first = cursor.0.saturating_sub(visible - 1);
    let lines: Vec<Line> = rows[first..first + visible]
        .iter()
        .map(|r| Line::raw(r.clone()))
        .collect();
    f.render_widget(Paragraph::new(lines), composer);
    if app.switcher.is_none() && !app.show_help && app.modal.is_none() {
        f.set_cursor_position(Position::new(
            composer.x + cursor.1 as u16,
            composer.y + (cursor.0 - first) as u16,
        ));
    }

    draw_status(f, app, status);
    if app.switcher.is_some() {
        draw_switcher(f, app, right);
    }
    super::modal::draw(f, app, area);
    if app.show_help {
        draw_help(f, area);
    }
}

/// The line above the composer: reply/edit mode, or who's typing.
fn draw_rule(f: &mut Frame, app: &App, area: Rect) {
    let w = area.width as usize;
    let (text, style) = if let Some(hint) = app.compose_hint() {
        (format!("{hint} (C-g cancels)"), Style::new().yellow())
    } else if app.selecting() {
        (
            "message: r reply, t thread, e edit, d delete, + 👍, a react, i info, s save, o open, Esc".to_owned(),
            Style::new().yellow(),
        )
    } else {
        let typing = app
            .selected
            .as_ref()
            .and(app.view())
            .map(|v| v.typing.clone())
            .unwrap_or_default();
        match typing.len() {
            0 => (String::new(), Style::new()),
            1 => (
                format!("{} is typing…", typing[0]),
                Style::new().dark_gray(),
            ),
            2 => (
                format!("{} and {} are typing…", typing[0], typing[1]),
                Style::new().dark_gray(),
            ),
            n => (format!("{n} people are typing…"), Style::new().dark_gray()),
        }
    };
    let line = if text.is_empty() {
        Line::styled("─".repeat(w), Style::new().dark_gray())
    } else {
        let text = truncate(&text, w.saturating_sub(4));
        let rest = w.saturating_sub(text.width() + 4);
        Line::from(vec![
            Span::styled("── ", Style::new().dark_gray()),
            Span::styled(text, style),
            Span::styled(format!(" {}", "─".repeat(rest)), Style::new().dark_gray()),
        ])
    };
    f.render_widget(Paragraph::new(line), area);
}

fn draw_vertical_rule(f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = (0..area.height).map(|_| Line::raw("│")).collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::new().fg(theme::FAINT).bg(theme::LIST_BG)),
        area,
    );
}

fn draw_room_list(f: &mut Frame, app: &App, area: Rect) {
    let width = area.width as usize;
    // When limited to a space, its name goes on top.
    let area = match app.space_name() {
        Some(name) => {
            let title = truncate(&format!(" ◆ {name}"), width);
            f.render_widget(
                Paragraph::new(Line::styled(
                    title,
                    Style::new().fg(Color::LightCyan).bold(),
                ))
                .style(Style::new().bg(theme::LIST_BG)),
                Rect { height: 1, ..area },
            );
            Rect {
                y: area.y + 1,
                height: area.height.saturating_sub(1),
                ..area
            }
        }
        None => area,
    };
    let height = area.height as usize;
    let selected = app
        .selected
        .as_ref()
        .and_then(|id| app.rooms.iter().position(|r| r.room_id() == id));
    // Keep the selection on screen.
    let offset = match selected {
        Some(i) if i >= height => i + 1 - height,
        _ => 0,
    };
    let mut lines = Vec::new();
    for (i, room) in app.rooms.iter().enumerate().skip(offset).take(height) {
        let invited = room.state() == RoomState::Invited;
        let unread = room.num_unread_messages();
        let highlight = room.num_unread_mentions() > 0 || room.num_unread_notifications() > 0;
        let count = if invited {
            "invite".to_owned()
        } else if unread > 0 {
            unread.to_string()
        } else {
            String::new()
        };
        let digit = if i < 10 {
            format!("{}", (i + 1) % 10)
        } else {
            " ".to_owned()
        };
        let count = if count.is_empty() {
            count
        } else {
            format!(" {count} ")
        };
        let name_w = width.saturating_sub(2 + count.width() + 1);
        let name = truncate(&room_name(room), name_w);
        let pad = width.saturating_sub(2 + name.width() + count.width());

        let unread_any = unread > 0 || room.is_marked_unread();
        let name_style = if invited {
            Style::new().fg(Color::LightMagenta).italic()
        } else if unread_any {
            Style::new().fg(Color::White).bold()
        } else {
            Style::new().fg(Color::Indexed(250))
        };
        let count_style = if invited {
            Style::new().fg(Color::LightMagenta)
        } else {
            theme::badge(highlight)
        };
        let mut line = Line::from(vec![
            Span::styled(digit, theme::faint()),
            Span::raw(" "),
            Span::styled(name, name_style),
            Span::raw(" ".repeat(pad)),
            Span::styled(count, count_style),
        ]);
        if Some(i) == selected {
            line = line.style(
                Style::new()
                    .bg(theme::SELECTED_BG)
                    .add_modifier(Modifier::BOLD),
            );
        }
        lines.push(line);
    }
    if app.rooms.is_empty() {
        lines.push(Line::styled("(no rooms yet)", theme::dim()));
    }
    f.render_widget(
        Paragraph::new(lines).style(Style::new().bg(theme::LIST_BG)),
        area,
    );
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let Some(room) = app.selected.as_ref().and_then(|id| app.client.get_room(id)) else {
        return;
    };
    let name = room
        .cached_display_name()
        .map(|n| sanitize::line(&n.to_string()))
        .unwrap_or_else(|| room.room_id().to_string());
    let encrypted = room.encryption_state().is_encrypted();
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(name, Style::new().fg(Color::White).bold()),
    ];
    if app.thread.is_some() {
        spans.push(Span::styled(
            " › thread (C-g: back to the room)",
            Style::new().fg(Color::LightCyan),
        ));
    }
    if encrypted {
        spans.push(Span::styled("  🔒", Style::new().fg(Color::LightGreen)));
    }
    if let Some(topic) = room.topic() {
        let used: usize = spans.iter().map(|s| s.width()).sum();
        let room_for = (area.width as usize).saturating_sub(used + 3);
        let topic = sanitize::line(&topic);
        if room_for > 3 && !topic.trim().is_empty() {
            spans.push(Span::styled(
                format!("  {}", truncate(&topic, room_for)),
                theme::dim(),
            ));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(theme::bar()), area);
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let (conn, dot) = match &app.connection {
        Connection::Connecting => ("connecting…".to_owned(), Color::Yellow),
        Connection::Online => ("online".to_owned(), Color::LightGreen),
        Connection::Offline => ("offline, retrying".to_owned(), Color::LightRed),
        Connection::Error(e) => (format!("sync error: {e}"), Color::LightRed),
    };
    let mut spans = vec![
        Span::styled(" ● ", Style::new().fg(dot)),
        Span::styled(app.own_user.to_string(), Style::new().bold()),
        Span::styled(format!(" {conn}"), theme::dim()),
        Span::raw("   "),
    ];
    if app.prefix {
        spans.push(Span::styled("C-x-", theme::key()));
    } else if let Some((level, text, _)) = &app.status {
        let style = match level {
            Level::Info => Style::new().fg(Color::White).bold(),
            Level::Error => Style::new().fg(Color::LightRed).bold(),
        };
        spans.push(Span::styled(text.clone(), style));
    } else if let Some(w) = app.e2ee.as_ref().and_then(|s| s.warning()) {
        spans.push(Span::styled(w, Style::new().fg(Color::Yellow).bold()));
    } else {
        for (k, what) in [("C-x b", "rooms"), ("F1", "help"), ("C-x C-c", "quit")] {
            spans.push(Span::styled(k, theme::key()));
            spans.push(Span::styled(format!(" {what}   "), theme::dim()));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(theme::bar()), area);
}

fn draw_timeline(f: &mut Frame, app: &mut App, area: Rect) {
    let width = area.width as usize;
    let height = area.height as usize;
    let me = app.own_user.clone();
    let key = app.view_key();
    let Some(view) = key.and_then(|k| app.views.get_mut(&k)) else {
        let msg = if app.rooms.is_empty() {
            "No rooms yet. Join one with /join #room:server"
        } else {
            ""
        };
        f.render_widget(Paragraph::new(msg).dark_gray(), area);
        return;
    };
    if let Some(inviter) = &view.invite {
        let text = vec![
            Line::raw(""),
            Line::from(vec![
                Span::raw("  You've been invited by "),
                Span::styled(inviter.clone(), Style::new().bold()),
                Span::raw("."),
            ]),
            Line::raw(""),
            Line::raw("  /join to accept, /leave to decline."),
        ];
        f.render_widget(Paragraph::new(text), area);
        return;
    }
    if view.timeline.is_none() {
        f.render_widget(Paragraph::new("Loading…").dark_gray(), area);
        return;
    }

    // Render from the newest item up until the screen (plus the scrolled
    // part) is full, and the selected message (if any) is reached. `rows` is
    // bottom-up.
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut idx = view.items.len();
    let mut sel_rows = None;
    let sel = view.selected.clone();
    let images = &mut app.images;
    let in_thread = app.thread.is_some();
    let ctx = DrawCtx {
        width,
        me: &me,
        in_thread,
        read_own: own_messages_read(&view.items, &me),
    };
    // Image previews: (bottom-up index of the image's top row, its item).
    let mut placed: Vec<(usize, Arc<TimelineItem>)> = Vec::new();
    // Adds item `idx` to `rows`; returns its row range if it's the selection.
    let mut render_one =
        |idx: usize, rows: &mut Vec<Line<'static>>, items: &Vector<Arc<TimelineItem>>| {
            let item = &items[idx];
            let prev = idx.checked_sub(1).map(|p| &*items[p]);
            let selected = sel.as_deref() == Some(item.unique_id().0.as_str());
            let (lines, image_at) = item_lines(item, prev, &ctx, selected, images);
            let start = rows.len();
            let n = lines.len();
            rows.extend(lines.into_iter().rev());
            if let Some(a) = image_at {
                placed.push((start + n - 1 - a, item.clone()));
            }
            selected.then_some((start, rows.len()))
        };
    while idx > 0 && (rows.len() < height + view.scroll || (sel.is_some() && sel_rows.is_none())) {
        idx -= 1;
        if let Some(r) = render_one(idx, &mut rows, &view.items) {
            sel_rows = Some(r);
        }
    }
    // Keep the selected message on screen.
    if let Some((a, b)) = sel_rows {
        if b > view.scroll + height {
            view.scroll = b.saturating_sub(height);
        }
        if a < view.scroll {
            view.scroll = a;
        }
        while idx > 0 && rows.len() < height + view.scroll {
            idx -= 1;
            render_one(idx, &mut rows, &view.items);
        }
    }
    let top_reached = idx == 0;
    // Don't scroll past the oldest loaded row.
    if top_reached {
        view.scroll = view.scroll.min(rows.len().saturating_sub(height));
    }
    view.wants_more = top_reached && rows.len() <= height + view.scroll;

    if view.paginating && top_reached {
        rows.push(Line::styled(
            "loading older messages…",
            Style::new().dark_gray(),
        ));
    }
    let start = view.scroll.min(rows.len());
    let end = (start + height).min(rows.len());
    let mut visible: Vec<Line> = rows[start..end].iter().rev().cloned().collect();
    if view.scroll > 0 && !visible.is_empty() {
        let last = visible.len() - 1;
        visible[last] = Line::styled(
            "── more below: PageDown, or C-g to jump to the newest ──",
            Style::new().yellow(),
        );
    }
    // Bottom-align.
    let pad = height.saturating_sub(visible.len());
    let mut lines = vec![Line::raw(""); pad];
    lines.extend(visible);
    f.render_widget(Paragraph::new(lines), area);

    // Image previews go into the rows reserved for them, when they're fully
    // on screen and nothing is drawn on top (graphics would cover popups).
    if app.modal.is_some() || app.show_help || app.switcher.is_some() {
        return;
    }
    let x = area.x + (sender_width(width) + 9) as u16;
    let lowest = if view.scroll > 0 { start + 1 } else { start };
    for (top, item) in placed {
        let Some(msg) = item
            .as_event()
            .and_then(|e| e.content().as_message())
            .map(|m| m.msgtype())
        else {
            continue;
        };
        let Some(proto) = app.images.ready(msg) else {
            continue;
        };
        let size = proto.size();
        let bottom = (top + 1).saturating_sub(size.height as usize);
        if top >= end || bottom < lowest || x + size.width > area.right() {
            continue;
        }
        let y = area.y + (pad + (end - 1 - top)) as u16;
        let rect = Rect::new(x, y, size.width, size.height);
        f.render_widget(ratatui_image::Image::new(proto), rect);
    }
}

/// Our own messages that someone else has read. A read receipt marks a
/// message and everything before it as read.
fn own_messages_read(items: &Vector<Arc<TimelineItem>>, me: &UserId) -> HashSet<String> {
    let mut read = HashSet::new();
    let mut seen = false;
    for item in items.iter().rev() {
        let Some(ev) = item.as_event() else { continue };
        if !seen && ev.read_receipts().keys().any(|u| u != me) {
            seen = true;
        }
        if seen && ev.sender() == me {
            read.insert(item.unique_id().0.clone());
        }
    }
    read
}

/// Width of the sender column.
fn sender_width(width: usize) -> usize {
    (width / 6).clamp(8, 20)
}

fn is_info(c: &TimelineItemContent) -> bool {
    matches!(
        c,
        TimelineItemContent::MembershipChange(_)
            | TimelineItemContent::ProfileChange(_)
            | TimelineItemContent::OtherState(_)
    )
}

/// What every timeline item needs to know to draw itself.
struct DrawCtx<'a> {
    width: usize,
    me: &'a UserId,
    in_thread: bool,
    /// Our messages someone has read (see `own_messages_read`).
    read_own: HashSet<String>,
}

fn item_lines(
    item: &TimelineItem,
    prev: Option<&TimelineItem>,
    ctx: &DrawCtx,
    selected: bool,
    images: &mut Images,
) -> (Vec<Line<'static>>, Option<usize>) {
    let (width, me, in_thread) = (ctx.width, ctx.me, ctx.in_thread);
    let lines = match item.kind() {
        TimelineItemKind::Virtual(VirtualTimelineItem::DateDivider(ts)) => {
            let label = jiff::Timestamp::from_millisecond(ts.get().into())
                .map(|t| {
                    t.to_zoned(jiff::tz::TimeZone::system())
                        .strftime("%A %-d %B %Y")
                        .to_string()
                })
                .unwrap_or_default();
            vec![divider(&label, width, Style::new().dark_gray())]
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::ReadMarker) => {
            vec![divider("new", width, Style::new().red())]
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::TimelineStart) => {
            vec![divider(
                "beginning of the room",
                width,
                Style::new().dark_gray(),
            )]
        }
        TimelineItemKind::Event(ev) => {
            let mut e = render::event(ev, me);
            if ev.sender() == me {
                e.read = Some(ctx.read_own.contains(&item.unique_id().0));
            }
            if in_thread {
                // We're looking at the thread itself.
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
            // Room for an image preview, once it's loaded and if it fits.
            let image_rows = ev
                .content()
                .as_message()
                .and_then(|m| match images.get_or_want(m.msgtype())? {
                    Slot::Ready(p) => Some(p.size()),
                    _ => None,
                })
                .filter(|a| (a.width as usize) + sender_width(width) + 9 <= width)
                .map_or(0, |a| a.height);
            return event_lines(&e, grouped, width, selected, image_rows);
        }
    };
    (lines, None)
}

fn divider(label: &str, width: usize, style: Style) -> Line<'static> {
    let label = format!(" {label} ");
    let side = width.saturating_sub(label.width()) / 2;
    let rest = width.saturating_sub(side + label.width());
    Line::styled(
        format!("{}{}{}", "─".repeat(side), label, "─".repeat(rest)),
        style,
    )
}

fn event_lines(
    e: &render::Event,
    grouped: bool,
    width: usize,
    selected: bool,
    image_rows: u16,
) -> (Vec<Line<'static>>, Option<usize>) {
    let sw = sender_width(width);
    let time = e
        .time
        .as_ref()
        .map(|t| t.strftime("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".into());
    let name_style = Style::new().fg(user_color(&e.sender_id)).bold();

    let (label, label_style, mut body, body_style) = match e.kind {
        Kind::Info => (
            "·".to_owned(),
            theme::faint(),
            e.body.clone(),
            theme::dim().italic(),
        ),
        Kind::Emote => (
            "*".to_owned(),
            Style::new().bold(),
            format!("{} {}", e.sender, e.body),
            Style::new().italic(),
        ),
        Kind::Notice => (
            if grouped {
                String::new()
            } else {
                e.sender.clone()
            },
            name_style,
            e.body.clone(),
            Style::new().dark_gray(),
        ),
        Kind::Media => (
            if grouped {
                String::new()
            } else {
                e.sender.clone()
            },
            name_style,
            e.body.clone(),
            Style::new().cyan(),
        ),
        Kind::Placeholder => (
            if grouped {
                String::new()
            } else {
                e.sender.clone()
            },
            name_style,
            format!("[{}]", e.body),
            Style::new().dark_gray().italic(),
        ),
        Kind::Text => (
            if grouped {
                String::new()
            } else {
                e.sender.clone()
            },
            name_style,
            e.body.clone(),
            Style::new(),
        ),
    };
    let body_style = match e.state {
        SendState::Sending => body_style.dark_gray(),
        _ => body_style,
    };
    let mut suffix = Vec::new();
    if let Some(w) = e.warning {
        if w.serious {
            suffix.push(Span::styled(
                format!(" [! {}]", w.text),
                Style::new().fg(Color::LightRed),
            ));
        } else {
            // Common (history restored from backup) and not alarming: a
            // faint mark; `i` explains it.
            suffix.push(Span::styled(" ?", theme::faint()));
        }
    }
    if e.edited {
        suffix.push(Span::styled(" (edited)", Style::new().dark_gray()));
    }
    match e.state {
        SendState::Sent => match e.read {
            Some(true) => suffix.push(Span::styled(" ✓✓", Style::new().cyan())),
            Some(false) => suffix.push(Span::styled(" ✓", Style::new().dark_gray())),
            None => {}
        },
        SendState::Sending => suffix.push(Span::styled(" (sending)", Style::new().dark_gray())),
        SendState::Failed => {
            suffix.push(Span::styled(" (failed to send)", Style::new().red().bold()))
        }
    }
    if body.is_empty() {
        body.push(' ');
    }

    let body_w = width.saturating_sub(6 + sw + 3).max(10);
    let wrapped = wrap(&body, body_w);
    let label = truncate(&label, sw);
    let label = format!("{}{}", " ".repeat(sw.saturating_sub(label.width())), label);
    // The selected message gets a bright gutter.
    let (gutter, gutter_style) = if selected {
        (" ┃ ", Style::new().yellow().bold())
    } else {
        (" │ ", Style::new().dark_gray())
    };
    let blank = || Span::raw(" ".repeat(6 + sw));
    let row = |spans: Vec<Span<'static>>| {
        let mut v = vec![blank(), Span::styled(gutter, gutter_style)];
        v.extend(spans);
        Line::from(v)
    };

    let mut lines = Vec::with_capacity(wrapped.len() + 3);
    let mut first = true;
    let head = |first: &mut bool| -> Vec<Span<'static>> {
        if std::mem::take(first) {
            vec![
                Span::styled(format!("{time} "), theme::faint()),
                Span::styled(label.clone(), label_style),
                Span::styled(gutter, gutter_style),
            ]
        } else {
            vec![blank(), Span::styled(gutter, gutter_style)]
        }
    };
    if let Some((who, text)) = &e.reply_to {
        let quote = truncate(&format!("↳ {who}: {text}"), body_w);
        let mut spans = head(&mut first);
        spans.push(Span::styled(quote, Style::new().dark_gray().italic()));
        lines.push(Line::from(spans));
    }
    // Markers go after the text, or on a row of their own if they don't fit.
    let n = wrapped.len();
    let suffix_w: usize = suffix.iter().map(|s| s.width()).sum();
    let suffix_fits = wrapped
        .last()
        .is_some_and(|r| r.width() + suffix_w <= body_w);
    for (i, text) in wrapped.into_iter().enumerate() {
        let mut spans = head(&mut first);
        spans.push(Span::styled(text, body_style));
        if i == n - 1 && suffix_fits {
            spans.extend(suffix.iter().cloned());
        }
        lines.push(Line::from(spans));
    }
    if !suffix_fits && !suffix.is_empty() {
        lines.push(row(suffix));
    }
    let image_at = (image_rows > 0).then(|| {
        let at = lines.len();
        for _ in 0..image_rows {
            lines.push(row(vec![]));
        }
        at
    });
    if !e.reactions.is_empty() {
        let mut spans = Vec::new();
        for (key, count, mine) in &e.reactions {
            let style = if *mine {
                Style::new().cyan().bold()
            } else {
                Style::new()
            };
            spans.push(Span::styled(format!("{key} {count}"), style));
            spans.push(Span::raw("  "));
        }
        lines.push(row(spans));
    }
    if let Some((n, latest)) = &e.thread {
        let mut text = format!("💬 {}", render::replies(*n));
        if let Some((who, line)) = latest {
            text.push_str(&format!(" · {who}: {line}"));
        }
        text.push_str("  (t opens)");
        let text = truncate(&text, body_w);
        lines.push(row(vec![Span::styled(text, Style::new().cyan())]));
    }
    (lines, image_at)
}

/// A stable colour per user, from the terminal's own palette.
fn user_color(user: &UserId) -> Color {
    // Bright enough to read on a dark background; no plain blue/red, which
    // are dim in many themes.
    const PALETTE: [Color; 10] = [
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::Indexed(214),
        Color::Indexed(141),
        Color::Indexed(43),
        Color::Indexed(211),
    ];
    let mut h = std::hash::DefaultHasher::new();
    user.as_str().hash(&mut h);
    PALETTE[(h.finish() % PALETTE.len() as u64) as usize]
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn draw_switcher(f: &mut Frame, app: &App, area: Rect) {
    let Some(sw) = &app.switcher else { return };
    let matches = app.switcher_matches();
    let popup = centered(area, 60, 16);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Switch to room (Enter, C-g to cancel) ");
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    let mut lines = vec![Line::from(vec![
        Span::styled("> ", Style::new().bold()),
        Span::raw(sw.query.clone()),
    ])];
    let room_rows = (inner.height as usize).saturating_sub(1);
    let offset = sw.selected.saturating_sub(room_rows.saturating_sub(1));
    for (n, &i) in matches.iter().enumerate().skip(offset).take(room_rows) {
        let name = truncate(&room_name(&app.rooms[i]), inner.width as usize - 2);
        let mut line = Line::raw(format!("  {name}"));
        if n == sw.selected {
            line = line.style(Style::new().reversed());
        }
        lines.push(line);
    }
    if matches.is_empty() {
        lines.push(Line::styled("  no match", Style::new().dark_gray()));
    }
    f.render_widget(Paragraph::new(lines), inner);
    f.set_cursor_position(Position::new(
        inner.x + 2 + sw.query.width() as u16,
        inner.y,
    ));
}

const HELP: &[(&str, &str)] = &[
    ("Enter", "send"),
    ("M-Enter, C-j", "new line (also S-Enter where supported)"),
    ("C-x b", "switch room (type to filter)"),
    ("M-p / M-n", "previous / next room"),
    (
        "M-↑ / M-↓",
        "select a message: then r reply, e edit, d delete,",
    ),
    ("", "+ 👍, a react, i details, s save, o open,"),
    ("", "t thread (open, or start one)"),
    ("M-1 … M-0", "rooms 1 to 10"),
    ("PageUp / PageDown, M-v / C-v", "scroll"),
    ("C-g, Esc", "stop replying/editing; back to newest"),
    ("C-a C-e C-b C-f M-b M-f", "move"),
    ("C-d C-k C-u C-w M-d C-y", "delete, kill, yank"),
    ("C-/ (C-_)", "undo"),
    ("↑ / ↓ (C-p / C-n)", "lines, then sent-message history"),
    ("C-x s", "spaces: limit the room list to one"),
    ("C-x e", "encryption: set up, recovery key, verify"),
    ("C-l", "redraw"),
    ("C-x C-c", "quit"),
    ("", ""),
    ("/me <text>", "action"),
    ("/join [#room:server]", "join a room, or accept the invite"),
    ("/leave", "leave the room, or decline the invite"),
    ("/verify [@user]", "verify this device, or someone else"),
    ("/dm @user, /invite @user", "direct message; invite here"),
    ("/create <name>", "new private encrypted room"),
    ("/upload <path>", "send a file"),
    ("//text", "send text starting with /"),
    ("", "messages are markdown"),
];

fn draw_help(f: &mut Frame, area: Rect) {
    let popup = centered(area, 76, HELP.len() as u16 + 3);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" truematrix keys (any key closes) ");
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!(" {k:<30}"), Style::new().bold()),
                Span::raw(*d),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}
