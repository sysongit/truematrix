//! Drawing. Everything shown here is already sanitized (see `render`), so
//! it's only about layout and style.

use std::hash::{Hash, Hasher};

use matrix_sdk::RoomState;
use matrix_sdk::ruma::UserId;
use matrix_sdk_ui::timeline::{TimelineItem, TimelineItemKind, VirtualTimelineItem};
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
    f.render_widget(
        Paragraph::new("─".repeat(rule.width as usize)).style(Style::new().dark_gray()),
        rule,
    );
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

fn draw_vertical_rule(f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = (0..area.height).map(|_| Line::raw("│")).collect();
    f.render_widget(Paragraph::new(lines).style(Style::new().dark_gray()), area);
}

fn draw_room_list(f: &mut Frame, app: &App, area: Rect) {
    let width = area.width as usize;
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
        let name_w = width.saturating_sub(2 + count.width() + 1);
        let name = truncate(&room_name(room), name_w);
        let pad = width.saturating_sub(2 + name.width() + count.width());

        let mut name_style = Style::new();
        if invited {
            name_style = name_style.italic().magenta();
        } else if unread > 0 || room.is_marked_unread() {
            name_style = name_style.bold();
        }
        let count_style = if invited {
            Style::new().magenta()
        } else if highlight {
            Style::new().red().bold()
        } else {
            Style::new().dark_gray()
        };
        let mut line = Line::from(vec![
            Span::styled(digit, Style::new().dark_gray()),
            Span::raw(" "),
            Span::styled(name, name_style),
            Span::raw(" ".repeat(pad)),
            Span::styled(count, count_style),
        ]);
        if Some(i) == selected {
            line = line.style(Style::new().add_modifier(Modifier::REVERSED));
        }
        lines.push(line);
    }
    if app.rooms.is_empty() {
        lines.push(Line::styled("(no rooms yet)", Style::new().dark_gray()));
    }
    f.render_widget(Paragraph::new(lines), area);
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
    let mut spans = vec![Span::styled(name, Style::new().bold())];
    if encrypted {
        spans.push(Span::styled("  encrypted", Style::new().green()));
    }
    if let Some(topic) = room.topic() {
        let used: usize = spans.iter().map(|s| s.width()).sum();
        let room_for = (area.width as usize).saturating_sub(used + 3);
        let topic = sanitize::line(&topic);
        if room_for > 3 && !topic.trim().is_empty() {
            spans.push(Span::styled(
                format!("  {}", truncate(&topic, room_for)),
                Style::new().dark_gray(),
            ));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let (conn, conn_style) = match &app.connection {
        Connection::Connecting => ("connecting…".to_owned(), Style::new().yellow()),
        Connection::Online => ("online".to_owned(), Style::new().green()),
        Connection::Offline => ("offline, retrying".to_owned(), Style::new().red()),
        Connection::Error(e) => (format!("sync error: {e}"), Style::new().red()),
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::raw(app.own_user.to_string()),
        Span::raw("  "),
        Span::styled(conn, conn_style),
        Span::raw("  "),
    ];
    if app.prefix {
        spans.push(Span::styled("C-x-", Style::new().bold()));
    } else if let Some((level, text, _)) = &app.status {
        let style = match level {
            Level::Info => Style::new().bold(),
            Level::Error => Style::new().red().bold(),
        };
        spans.push(Span::styled(text.clone(), style));
    } else if let Some(w) = app.e2ee.as_ref().and_then(|s| s.warning()) {
        spans.push(Span::styled(w, Style::new().yellow().bold()));
    } else {
        spans.push(Span::styled(
            "C-x b: rooms  F1: help  C-x C-c: quit",
            Style::new().dark_gray(),
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::new().reversed()),
        area,
    );
}

fn draw_timeline(f: &mut Frame, app: &mut App, area: Rect) {
    let width = area.width as usize;
    let height = area.height as usize;
    let Some(view) = app.selected.clone().and_then(|id| app.views.get_mut(&id)) else {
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
    // part) is full. `rows` is bottom-up.
    let need = height + view.scroll;
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut idx = view.items.len();
    while idx > 0 && rows.len() < need {
        idx -= 1;
        let prev = idx.checked_sub(1).map(|p| &*view.items[p]);
        let lines = item_lines(&view.items[idx], prev, width);
        rows.extend(lines.into_iter().rev());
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
}

/// Width of the sender column.
fn sender_width(width: usize) -> usize {
    (width / 6).clamp(8, 20)
}

fn item_lines(
    item: &TimelineItem,
    prev: Option<&TimelineItem>,
    width: usize,
) -> Vec<Line<'static>> {
    match item.kind() {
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
            let e = render::event(ev);
            let grouped = prev.and_then(|p| p.as_event()).is_some_and(|p| {
                p.sender() == ev.sender()
                    && ev.timestamp().get() >= p.timestamp().get()
                    && u64::from(ev.timestamp().get()) - u64::from(p.timestamp().get())
                        < GROUP_WINDOW_MS
                    && !matches!(render::event(p).kind, Kind::Info)
            });
            event_lines(&e, grouped, width)
        }
    }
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

fn event_lines(e: &render::Event, grouped: bool, width: usize) -> Vec<Line<'static>> {
    let sw = sender_width(width);
    let time = e
        .time
        .as_ref()
        .map(|t| t.strftime("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".into());
    let name_style = Style::new().fg(user_color(&e.sender_id)).bold();

    let (label, label_style, mut body, body_style) = match e.kind {
        Kind::Info => (
            "--".to_owned(),
            Style::new().dark_gray(),
            e.body.clone(),
            Style::new().dark_gray(),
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
        let style = if w.serious {
            Style::new().red()
        } else {
            Style::new().dark_gray()
        };
        let mark = if w.serious { "!" } else { "?" };
        suffix.push(Span::styled(format!(" [{mark} {}]", w.text), style));
    }
    if e.edited {
        suffix.push(Span::styled(" (edited)", Style::new().dark_gray()));
    }
    match e.state {
        SendState::Sent => {}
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
    let n = wrapped.len();
    // Markers go after the text, or on a row of their own if they don't fit.
    let suffix_w: usize = suffix.iter().map(|s| s.width()).sum();
    let suffix_fits = wrapped
        .last()
        .is_some_and(|r| r.width() + suffix_w <= body_w);
    let mut lines = Vec::with_capacity(n + 1);
    for (i, row) in wrapped.into_iter().enumerate() {
        let mut spans = if i == 0 {
            vec![
                Span::styled(format!("{time} "), Style::new().dark_gray()),
                Span::styled(label.clone(), label_style),
            ]
        } else {
            vec![Span::raw(" ".repeat(6 + sw))]
        };
        spans.push(Span::styled(" │ ", Style::new().dark_gray()));
        spans.push(Span::styled(row, body_style));
        if i == n - 1 && suffix_fits {
            spans.extend(suffix.iter().cloned());
        }
        lines.push(Line::from(spans));
    }
    if !suffix_fits && !suffix.is_empty() {
        let mut spans = vec![
            Span::raw(" ".repeat(6 + sw)),
            Span::styled(" │", Style::new().dark_gray()),
        ];
        spans.extend(suffix);
        lines.push(Line::from(spans));
    }
    lines
}

/// A stable colour per user, from the terminal's own palette.
fn user_color(user: &UserId) -> Color {
    const PALETTE: [Color; 10] = [
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Blue,
        Color::Magenta,
        Color::Cyan,
        Color::LightRed,
        Color::LightGreen,
        Color::LightBlue,
        Color::LightMagenta,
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
    ("M-p / M-n, M-↑ / M-↓", "previous / next room"),
    ("M-1 … M-0", "rooms 1 to 10"),
    ("PageUp / PageDown, M-v / C-v", "scroll"),
    ("C-g, Esc", "back to newest messages"),
    ("C-a C-e C-b C-f M-b M-f", "move"),
    ("C-d C-k C-u C-w M-d C-y", "delete, kill, yank"),
    ("C-/ (C-_)", "undo"),
    ("↑ / ↓ (C-p / C-n)", "lines, then sent-message history"),
    ("C-x e", "encryption: set up, recovery key, verify"),
    ("C-l", "redraw"),
    ("C-x C-c", "quit"),
    ("", ""),
    ("/me <text>", "action"),
    ("/join [#room:server]", "join a room, or accept the invite"),
    ("/leave", "leave the room, or decline the invite"),
    ("/verify", "verify this device with another of yours"),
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
