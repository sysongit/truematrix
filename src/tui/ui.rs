//! Drawing. Everything shown here is already sanitized (see `render`), so
//! it's only about layout and style.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::images::{Images, Preview, Slot};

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
pub(crate) const GROUP_WINDOW_MS: u64 = 5 * 60 * 1000;

pub fn draw(f: &mut Frame, app: &mut App) {
    draw_all(f, app);
    if crate::config::high_contrast() {
        high_contrast(f.buffer_mut());
    }
}

/// Black and white only: a coloured background becomes inverted text,
/// coloured text bold, dim text italic. Image cells stay as they are.
// Image widgets still mark their cells with the old `skip`.
#[allow(deprecated)]
fn high_contrast(buf: &mut ratatui::buffer::Buffer) {
    let plain = |c: Color| matches!(c, Color::Reset | Color::Black);
    let light = |c: Color| matches!(c, Color::Reset | Color::White | Color::Gray);
    for cell in buf.content.iter_mut() {
        let skipped =
            cell.skip || matches!(cell.diff_option, ratatui::buffer::CellDiffOption::Skip);
        if skipped || matches!(cell.symbol(), "▀" | "▄") {
            continue;
        }
        let mut m = cell.modifier;
        if !plain(cell.bg) {
            m.toggle(Modifier::REVERSED);
        }
        if !light(cell.fg) && !plain(cell.fg) {
            m.insert(Modifier::BOLD);
        }
        if m.contains(Modifier::DIM) || cell.fg == Color::DarkGray {
            m.remove(Modifier::DIM);
            m.insert(Modifier::ITALIC);
        }
        cell.modifier = m;
        cell.fg = Color::White;
        cell.bg = Color::Black;
    }
}

fn draw_all(f: &mut Frame, app: &mut App) {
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
    let mut lines: Vec<Line> = rows[first..first + visible]
        .iter()
        .map(|r| Line::raw(r.clone()))
        .collect();
    // Faded hints after the cursor: a placeholder, or command help.
    let text = app.composer.text();
    let at_end = cursor.0 + 1 == rows.len() && cursor.1 == rows[cursor.0].width();
    if at_end && let Some(last) = lines.last_mut() {
        let room = text_w.saturating_sub(last.width() + 1);
        for span in composer_hint(&text, app) {
            last.spans.push(span);
        }
        // Don't run past the edge.
        let mut used = 0;
        let mut kept = Vec::new();
        for (i, s) in last.spans.drain(..).enumerate() {
            if i == 0 {
                kept.push(s);
                continue;
            }
            let w = s.width();
            if used + w > room {
                let t = truncate(&s.content, room.saturating_sub(used));
                kept.push(Span::styled(t, s.style));
                break;
            }
            used += w;
            kept.push(s);
        }
        last.spans = kept;
    }
    f.render_widget(Paragraph::new(lines), composer);
    if app.switcher.is_none() && !app.show_help && app.modal.is_none() {
        f.set_cursor_position(Position::new(
            composer.x + cursor.1 as u16,
            composer.y + (cursor.0 - first) as u16,
        ));
    }

    draw_status(f, app, status);
    if let Some(p) = app.emoji_picker() {
        // Under the colon (the query is ASCII: one column a character).
        let col = cursor
            .1
            .saturating_sub(app.composer.before_cursor().len() - p.colon);
        let space = Rect::new(right.x, header.y + 1, right.width, rule.y - header.y - 1);
        draw_emoji_picker(f, space, col, &p.found, p.selected);
    }
    if app.switcher.is_some() {
        draw_switcher(f, app, right);
    }
    super::modal::draw(f, app, area);
    if app.show_help {
        draw_help(f, app, area);
    }
}

/// Faded text after what's typed: what to do when empty, or the command
/// being typed.
fn composer_hint(text: &str, app: &App) -> Vec<Span<'static>> {
    use super::cmds::{Hint, hint};
    let faint = theme::faint();
    if text.is_empty() {
        if app.selected.is_none() {
            return vec![];
        }
        let what = if app.thread.is_some() {
            "Reply in the thread"
        } else {
            "Write a message"
        };
        return vec![Span::styled(
            format!("{what} · / for commands · F1 for help"),
            faint.italic(),
        )];
    }
    match hint(text) {
        Some(Hint::Name { rest, cmd, others }) => {
            let mut v = vec![Span::styled(rest, theme::dim())];
            if !cmd.args.is_empty() {
                v.push(Span::styled(format!(" {}", cmd.args), faint));
            }
            v.push(Span::styled(format!("  {}", cmd.help), faint.italic()));
            if !others.is_empty() {
                let list: Vec<String> = others.iter().map(|o| format!("/{o}")).collect();
                v.push(Span::styled(
                    format!("  (also {}; Tab)", list.join(" ")),
                    faint,
                ));
            } else {
                v.push(Span::styled("  (Tab)", faint));
            }
            v
        }
        Some(Hint::Args(cmd)) => vec![
            Span::styled(cmd.args.to_owned(), faint),
            Span::styled(format!("  {}", cmd.help), faint.italic()),
        ],
        None => vec![],
    }
}

/// The line above the composer: reply/edit mode, or who's typing.
fn draw_rule(f: &mut Frame, app: &App, area: Rect) {
    let w = area.width as usize;
    let (text, style) = if let Some(hint) = app.compose_hint() {
        (format!("{hint} (C-g cancels)"), Style::new().yellow())
    } else if app.selecting() {
        (
            format!(
                "message: r reply, t thread, e edit, d delete, + {}, a react, i info, s save, o open, Esc",
                crate::config::reaction()
            ),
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
    // When limited to a space or network, its name goes on top.
    let area = match app.filter_title() {
        Some((name, color)) => {
            let title = truncate(&format!(" {name}"), width);
            f.render_widget(
                Paragraph::new(Line::styled(title, Style::new().fg(color).bold()))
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
    let mut hit = app.hit.borrow_mut();
    hit.list = Some(area);
    hit.list_rows.clear();
    for (i, room) in app.rooms.iter().enumerate().skip(offset).take(height) {
        hit.list_rows
            .push((area.y + (i - offset) as u16, room.room_id().to_owned()));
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
        // A coloured dot for bridged rooms, in their network's colour.
        let net = app.networks.get(room.room_id());
        let dot = match net {
            Some(n) => Span::styled("● ", Style::new().fg(n.color())),
            None => Span::raw("  "),
        };
        let name_w = width.saturating_sub(4 + count.width() + 1);
        let name = truncate(&room_name(room), name_w);
        let pad = width.saturating_sub(4 + name.width() + count.width());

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
            dot,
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
    let name = super::app::display_room_name(&room);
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
    if let Some(n) = app.networks.get(room.room_id()) {
        spans.push(Span::styled(
            format!("  ● via {}", n.name),
            Style::new().fg(n.color()),
        ));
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
        Connection::SignedOut => (
            "signed out: log in again (truematrix logout, then login)".to_owned(),
            Color::LightRed,
        ),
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
    let bridge = key
        .as_ref()
        .and_then(|(room, _)| app.networks.get(room))
        .map(|n| n.color());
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
    // Which message each row belongs to (for mouse clicks).
    let mut row_ids: Vec<Option<String>> = Vec::new();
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
        bridge,
    };
    // Image previews: (bottom-up index of the image's top row, its item).
    let mut placed: Vec<(usize, Arc<TimelineItem>)> = Vec::new();
    // Adds item `idx` to `rows`; returns its row range if it's the selection.
    let mut render_one = |idx: usize,
                          rows: &mut Vec<Line<'static>>,
                          row_ids: &mut Vec<Option<String>>,
                          items: &Vector<Arc<TimelineItem>>| {
        let item = &items[idx];
        let prev = idx.checked_sub(1).map(|p| &*items[p]);
        let selected = sel.as_deref() == Some(item.unique_id().0.as_str());
        let (lines, image_at) = item_lines(item, prev, &ctx, selected, images);
        let start = rows.len();
        let n = lines.len();
        rows.extend(lines.into_iter().rev());
        let id = item.as_event().map(|_| item.unique_id().0.clone());
        row_ids.extend(std::iter::repeat_n(id, n));
        if let Some(a) = image_at {
            placed.push((start + n - 1 - a, item.clone()));
        }
        selected.then_some((start, rows.len()))
    };
    while idx > 0 && (rows.len() < height + view.scroll || (sel.is_some() && sel_rows.is_none())) {
        idx -= 1;
        if let Some(r) = render_one(idx, &mut rows, &mut row_ids, &view.items) {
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
            render_one(idx, &mut rows, &mut row_ids, &view.items);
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
        row_ids.push(None);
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
    {
        let mut hit = app.hit.borrow_mut();
        hit.timeline = Some(area);
        hit.timeline_rows.clear();
        let shown = visible.len() - usize::from(view.scroll > 0 && !visible.is_empty());
        for k in 0..shown {
            if let Some(Some(id)) = row_ids.get(end - 1 - k) {
                hit.timeline_rows
                    .push((area.y + (pad + k) as u16, id.clone()));
            }
        }
    }
    let mut lines = vec![Line::raw(""); pad];
    lines.extend(visible);
    f.render_widget(Paragraph::new(lines), area);

    // Image previews go into the rows reserved for them, when they're fully
    // on screen and nothing is drawn on top (graphics would cover popups).
    if app.modal.is_some() || app.show_help || app.switcher.is_some() {
        return;
    }
    let x = area.x + (sender_width(width) + PREFIX) as u16;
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
        match proto {
            Preview::Graphics(p) => f.render_widget(ratatui_image::Image::new(p), rect),
            Preview::Text(lines) => f.render_widget(Paragraph::new(lines.clone()), rect),
            Preview::Pixels(_) => {}
        }
    }
}

/// Our own messages that someone else has read. A read receipt marks a
/// message and everything before it as read.
pub(crate) fn own_messages_read(items: &Vector<Arc<TimelineItem>>, me: &UserId) -> HashSet<String> {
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
/// Columns left of a message's text besides the sender: "HH:MM " before
/// it, then the gutter after it: two cells of marks (bridge, trust, sent
/// and read), the bar and a space.
const PREFIX: usize = 6 + 4;

fn sender_width(width: usize) -> usize {
    (width / 6).clamp(8, 20)
}

pub(crate) fn is_info(c: &TimelineItemContent) -> bool {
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
    /// The network's colour, when the room is bridged.
    bridge: Option<Color>,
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
            // Read marks are for messages, not "you joined" and such.
            if ev.sender() == me && e.kind != Kind::Info {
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
                .filter(|a| (a.width as usize) + sender_width(width) + PREFIX <= width)
                .map_or(0, |a| a.height);
            return event_lines(&e, grouped, width, selected, image_rows, ctx.bridge);
        }
    };
    (lines, None)
}

/// Formatted message lines, wrapped to `width`, as styled rows.
fn rich_rows(
    lines: &[crate::html::Line],
    lead: Option<String>,
    width: usize,
    base: Style,
) -> Vec<Vec<Span<'static>>> {
    use crate::html::Fmt;
    let mut rows = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        let mut spans: Vec<(String, Fmt)> = Vec::new();
        if n == 0
            && let Some(l) = &lead
        {
            spans.push((l.clone(), Fmt::default()));
        }
        for (text, fmt) in &line.spans {
            // Spoilers: hidden behind shading of the same width.
            let text = if fmt.spoiler {
                "▒".repeat(text.width())
            } else {
                text.clone()
            };
            spans.push((text, *fmt));
        }
        let first = line.first.as_ref().unwrap_or(&line.prefix);
        let indent = |p: &[(String, Fmt)]| p.iter().map(|(t, _)| t.width()).sum::<usize>();
        let pw = indent(first).max(indent(&line.prefix));
        let wrapped = if spans.iter().all(|(t, _)| t.is_empty()) {
            vec![Vec::new()]
        } else {
            super::wrap::wrap_styled(&spans, width.saturating_sub(pw).max(4))
        };
        for (i, row) in wrapped.into_iter().enumerate() {
            let prefix = if i == 0 { first } else { &line.prefix };
            let mut out: Vec<Span<'static>> = prefix
                .iter()
                .map(|(t, f)| Span::styled(t.clone(), fmt_style(*f, base)))
                .collect();
            out.extend(
                row.into_iter()
                    .map(|(t, f)| Span::styled(t, fmt_style(f, base))),
            );
            rows.push(out);
        }
    }
    rows
}

fn fmt_style(f: crate::html::Fmt, base: Style) -> Style {
    use ratatui::style::Modifier;
    if f.faint {
        return theme::faint();
    }
    let mut s = base;
    if f.bold {
        s = s.add_modifier(Modifier::BOLD);
    }
    if f.italic {
        s = s.add_modifier(Modifier::ITALIC);
    }
    if f.underline || f.heading {
        s = s.add_modifier(Modifier::UNDERLINED);
    }
    if f.strike {
        s = s.add_modifier(Modifier::CROSSED_OUT);
    }
    if let Some([r, g, b]) = f.color {
        s = s.fg(Color::Rgb(r, g, b));
    }
    if f.code {
        s = s.fg(Color::Indexed(216)).bg(Color::Indexed(236));
    }
    if f.link {
        s = s.fg(Color::LightBlue).add_modifier(Modifier::UNDERLINED);
    }
    if f.spoiler {
        s = s.fg(Color::DarkGray);
    }
    s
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
    bridge: Option<Color>,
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
    // Marks in the gutter, so the text stays clean: where it came from or
    // how far to trust it, then sent / read. `i` explains them.
    let trust = e.warning.map(|w| match bridge {
        // In a bridged room, the bridge encrypting is expected.
        Some(color) if w.bridge => ("b", Style::new().fg(color)),
        _ if w.serious => ("!", Style::new().fg(Color::LightRed).bold()),
        // Common (history restored from backup) and not alarming.
        _ => ("?", theme::faint()),
    });
    if let Some(w) = e
        .warning
        .filter(|w| w.serious && !(w.bridge && bridge.is_some()))
    {
        suffix.push(Span::styled(
            format!(" [{}]", w.text),
            Style::new().fg(Color::LightRed),
        ));
    }
    if e.edited {
        suffix.push(Span::styled(" (edited)", Style::new().dark_gray()));
    }
    let read = Style::new().cyan();
    let unread = Style::new().dark_gray();
    let state = match (e.state, e.read) {
        (SendState::Sent, Some(true)) => Some(("✓✓", "✓", read)),
        (SendState::Sent, Some(false)) => Some((" ✓", "✓", unread)),
        (SendState::Sent, None) => None,
        (SendState::Sending, _) => Some((" …", "…", unread)),
        (SendState::Failed, _) => {
            suffix.push(Span::styled(" (failed to send)", Style::new().red().bold()));
            Some((" ✗", "✗", Style::new().red().bold()))
        }
    };
    let marks: Vec<Span<'static>> = match (trust, state) {
        (None, None) => vec![Span::raw("  ")],
        (None, Some((two, _, style))) => vec![Span::styled(two, style)],
        (Some((t, ts)), None) => vec![Span::raw(" "), Span::styled(t, ts)],
        (Some((t, ts)), Some((_, one, style))) => {
            vec![Span::styled(t, ts), Span::styled(one, style)]
        }
    };
    if body.is_empty() {
        body.push(' ');
    }

    let body_w = width.saturating_sub(PREFIX + sw).max(10);
    let formatted = matches!(e.kind, Kind::Text | Kind::Notice | Kind::Emote)
        .then_some(e.rich.as_ref())
        .flatten();
    let wrapped: Vec<Vec<Span<'static>>> = match formatted {
        Some(rich) => {
            // An emote starts with the sender, like its plain form.
            let lead = (e.kind == Kind::Emote).then(|| format!("{} ", e.sender));
            rich_rows(rich, lead, body_w, body_style)
        }
        None => wrap(&body, body_w)
            .into_iter()
            .map(|r| vec![Span::styled(r, body_style)])
            .collect(),
    };
    // A space keeps the name off the marks.
    let label = truncate(&label, sw - 1);
    let label = format!(
        "{}{} ",
        " ".repeat((sw - 1).saturating_sub(label.width())),
        label
    );
    // The selected message gets a bright gutter.
    let (gutter, gutter_style) = if selected {
        ("┃ ", Style::new().yellow().bold())
    } else {
        ("│ ", Style::new().dark_gray())
    };
    let blank = || Span::raw(" ".repeat(6 + sw + 2));
    let row = |spans: Vec<Span<'static>>| {
        let mut v = vec![blank(), Span::styled(gutter, gutter_style)];
        v.extend(spans);
        Line::from(v)
    };

    let mut lines = Vec::with_capacity(wrapped.len() + 3);
    let mut first = true;
    let head = |first: &mut bool| -> Vec<Span<'static>> {
        if std::mem::take(first) {
            let mut v = vec![
                Span::styled(format!("{time} "), theme::faint()),
                Span::styled(label.clone(), label_style),
            ];
            v.extend(marks.iter().cloned());
            v.push(Span::styled(gutter, gutter_style));
            v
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
        .is_some_and(|r| r.iter().map(Span::width).sum::<usize>() + suffix_w <= body_w);
    for (i, row) in wrapped.into_iter().enumerate() {
        let mut spans = head(&mut first);
        spans.extend(row);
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
            // Only a count when there's more than one.
            let text = if *count > 1 {
                format!("{key} {count}")
            } else {
                key.clone()
            };
            spans.push(Span::styled(text, style));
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
pub(crate) fn user_color(user: &UserId) -> Color {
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

/// Matching emoji, in a box whose bottom sits on `area`'s, from column `col`.
fn draw_emoji_picker(f: &mut Frame, area: Rect, col: usize, found: &[(&str, &str)], sel: usize) {
    let rows: Vec<String> = found
        .iter()
        .map(|(code, e)| format!(" {e} :{code}: "))
        .collect();
    let title = " Tab inserts · Esc ";
    let w = rows
        .iter()
        .map(|r| r.width())
        .chain([title.width()])
        .max()
        .unwrap_or(0)
        + 2;
    let h = (found.len() + 2).min(area.height as usize);
    if h < 3 || area.width < 12 {
        return;
    }
    let w = w.min(area.width as usize);
    let x = area.x + col.min(area.width as usize - w) as u16;
    let popup = Rect::new(x, area.bottom() - h as u16, w as u16, h as u16);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::faint())
        .title(Span::styled(title, theme::faint()));
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    // Keep the selection in view when the box is short.
    let shown = inner.height as usize;
    let first = sel.saturating_sub(shown.saturating_sub(1));
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(first)
        .take(shown)
        .map(|(i, r)| {
            let line = Line::raw(truncate(r, inner.width as usize));
            if i == sel {
                line.style(Style::new().reversed())
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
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

/// The help screen: sections of (keys, what they do).
pub(crate) const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "Rooms",
        &[
            ("C-x b", "switch room: type to filter, Enter to go"),
            ("M-p / M-n", "previous / next room in the list"),
            ("M-1 … M-0", "rooms 1 to 10"),
            ("C-x s", "show only a space's rooms, or one network's"),
            ("C-x k", "leave this room (asks first)"),
            ("click", "a room in the list opens it"),
        ],
    ),
    (
        "Reading",
        &[
            (
                "PageUp / PageDown",
                "scroll the conversation (also M-v / C-v)",
            ),
            ("mouse wheel", "scroll"),
            ("C-g, Esc", "back to the newest messages"),
            ("", "older messages load by themselves at the top"),
        ],
    ),
    (
        "A message",
        &[
            ("M-↑ / M-↓", "select a message (or click one), then:"),
            ("  ↑ ↓", "move the selection"),
            ("  r, Enter", "reply"),
            ("  t", "thread: open it, or start one"),
            ("  e / d", "edit / delete (your messages)"),
            ("  + / a", "react with 👍 / with another emoji"),
            ("  s / o", "save / open its file"),
            ("  i", "details: sender, time, encryption, who read it"),
            ("  c, y, M-w", "copy its text"),
            ("  v", "view an image full screen (cacaview)"),
            ("  n", "your own name for the sender"),
            ("  Esc", "done"),
        ],
    ),
    (
        "Marks left of the bar",
        &[
            ("✓ / ✓✓", "your message is sent / someone read it"),
            ("… / ✗", "sending / failed to send"),
            ("b", "encrypted by the bridge (normal in bridged rooms)"),
            ("?", "sender can't be proven (key from backup)"),
            ("!", "possible impersonation: the reason follows the text"),
        ],
    ),
    (
        "Writing",
        &[
            ("Enter", "send (messages are markdown)"),
            ("M-Enter, C-j", "new line"),
            ("↑ / ↓", "lines, then your sent messages"),
            ("Tab", "complete a /command"),
            (
                ":ta",
                "pick an emoji (↑ ↓, Tab or Enter; :tada: + the colon converts)",
            ),
            ("C-x C-f", "send a file"),
            ("C-a C-e C-b C-f M-b M-f", "move (emacs keys)"),
            ("C-d C-k C-u C-w M-d C-y", "delete, kill, yank"),
            ("C-/", "undo"),
            ("C-g", "stop replying or editing"),
        ],
    ),
    (
        "Other",
        &[
            ("C-x e", "encryption: set up, recovery key, verify"),
            ("F1, M-?", "this help"),
            ("C-l", "redraw the screen"),
            ("C-x C-c", "quit"),
        ],
    ),
];

fn help_lines() -> Vec<Line<'static>> {
    const KEY_W: usize = 26;
    let mut lines = Vec::new();
    let mut section = |title: &str, rows: Vec<(String, String)>| {
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        lines.push(Line::styled(
            title.to_owned(),
            Style::new().fg(Color::White).bold().underlined(),
        ));
        for (k, d) in rows {
            lines.push(Line::from(vec![
                Span::styled(format!(" {k:<KEY_W$}"), theme::key()),
                Span::raw(d),
            ]));
        }
    };
    for (title, rows) in HELP {
        section(
            title,
            rows.iter()
                .map(|(k, d)| (k.to_string(), d.replace("👍", crate::config::reaction())))
                .collect(),
        );
    }
    let mut cmds: Vec<(String, String)> = super::cmds::COMMANDS
        .iter()
        .map(|c| {
            let mut k = format!("/{}", c.name);
            if !c.args.is_empty() {
                k = format!("{k} {}", c.args);
            }
            (k, c.help.to_owned())
        })
        .collect();
    cmds.push(("//text".into(), "send text that starts with /".into()));
    section("Commands", cmds);
    lines
}

fn draw_help(f: &mut Frame, app: &mut App, area: Rect) {
    let lines = help_lines();
    let h = (lines.len() as u16 + 2).min(area.height);
    let popup = centered(area, 84, h);
    f.render_widget(Clear, popup);
    let inner_h = h.saturating_sub(2) as usize;
    let max_scroll = lines.len().saturating_sub(inner_h);
    app.help_scroll = app.help_scroll.min(max_scroll);
    let title = if max_scroll > 0 {
        " Help: ↑ ↓ PageUp PageDown to scroll, any other key closes "
    } else {
        " Help: any key closes "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::LightCyan))
        .title(title);
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    f.render_widget(
        Paragraph::new(lines).scroll((app.help_scroll as u16, 0)),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_contrast_is_black_and_white() {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 4, 1));
        buf[(0, 0)].set_symbol("a").set_fg(Color::Cyan);
        buf[(1, 0)].set_symbol("b").set_bg(Color::Indexed(236));
        buf[(2, 0)].set_symbol("c").set_fg(Color::DarkGray);
        buf[(3, 0)]
            .set_symbol("▀")
            .set_fg(Color::Red)
            .set_bg(Color::Blue);
        high_contrast(&mut buf);
        let c = |x: u16| &buf[(x, 0)];
        assert!(c(0).modifier.contains(Modifier::BOLD));
        assert!(c(1).modifier.contains(Modifier::REVERSED));
        assert!(c(2).modifier.contains(Modifier::ITALIC));
        for x in 0..3 {
            assert_eq!((c(x).fg, c(x).bg), (Color::White, Color::Black));
        }
        // An image's half block keeps its colours.
        assert_eq!((c(3).fg, c(3).bg), (Color::Red, Color::Blue));
    }
    use crate::render::{Event, Warning};

    fn ev(warning: Option<Warning>, read: Option<bool>) -> Event {
        Event {
            time: None,
            sender_id: "@instagram_1:x".try_into().unwrap(),
            sender: "Jane".into(),
            kind: Kind::Text,
            body: "hi".into(),
            edited: false,
            state: SendState::Sent,
            warning,
            reply_to: None,
            reactions: vec![],
            seen_by: vec![],
            thread: None,
            read,
            rich: None,
        }
    }

    fn first_row(e: &Event, bridge: Option<Color>) -> String {
        let (lines, _) = event_lines(e, false, 60, false, 0, bridge);
        lines[0].spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn gutter_marks() {
        let mismatch = Warning {
            text: "sender could not be authenticated",
            serious: true,
            bridge: true,
        };
        // Bridged room: a quiet "b", nothing after the text.
        let row = first_row(&ev(Some(mismatch), None), Some(Color::Red));
        assert!(row.ends_with("Jane  b│ hi"), "{row:?}");
        // Elsewhere the same thing is a warning.
        let row = first_row(&ev(Some(mismatch), None), None);
        assert!(
            row.ends_with("Jane  !│ hi [sender could not be authenticated]"),
            "{row:?}"
        );
        // Read marks moved out of the text.
        assert!(first_row(&ev(None, Some(true)), None).ends_with("Jane ✓✓│ hi"));
        assert!(first_row(&ev(None, Some(false)), None).ends_with("Jane  ✓│ hi"));
        assert!(first_row(&ev(None, None), None).ends_with("Jane   │ hi"));
    }
}
