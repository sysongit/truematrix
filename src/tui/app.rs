//! TUI state, input handling and the event loop.

use std::collections::HashMap;
use std::io::Stdout;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_util::StreamExt;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId, OwnedUserId};
use matrix_sdk::{Client, RoomState};
use matrix_sdk_ui::eyeball_im::{Vector, VectorDiff};
use matrix_sdk_ui::room_list_service::RoomListItem;
use matrix_sdk_ui::spaces::SpaceFilter;
use matrix_sdk_ui::sync_service;
use matrix_sdk_ui::timeline::{RoomExt, Timeline, TimelineFocus, TimelineItem};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Color;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use matrix_sdk::encryption::verification::VerificationRequest;

use super::actions::Compose;
use super::bridges::Network;
use super::composer::{Composer, Vertical};
use super::images::Images;
use super::modal::{E2eeMsg, Modal, Purpose};
use super::ui;
use crate::e2ee;
use crate::sanitize;

/// How many events to ask for per back-pagination.
const PAGE_EVENTS: u16 = 40;
/// How long a status message stays up.
const STATUS_TTL: Duration = Duration::from_secs(6);

/// What the room list can be limited to.
#[derive(Clone, Debug, PartialEq)]
pub enum ListFilter {
    Space(OwnedRoomId),
    /// Rooms bridged to this network (by protocol ID).
    Network(String),
    NotBridged,
}

/// For the room list task: only these rooms, or all but these.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomSet {
    Only(Vec<OwnedRoomId>),
    Except(Vec<OwnedRoomId>),
}

/// Screen positions from the last draw.
#[derive(Default)]
pub struct HitMap {
    pub list: Option<ratatui::layout::Rect>,
    /// (screen row, room) for each visible room-list entry.
    pub list_rows: Vec<(u16, OwnedRoomId)>,
    pub timeline: Option<ratatui::layout::Rect>,
    /// (screen row, timeline item ID) for each visible message row.
    pub timeline_rows: Vec<(u16, String)>,
}

/// A timeline on screen: a room, or a thread in it (by its root event).
pub type ViewKey = (OwnedRoomId, Option<OwnedEventId>);

pub enum Msg {
    Rooms(Vec<VectorDiff<RoomListItem>>),
    SyncState(sync_service::State),
    ListRunning(bool),
    TimelineReady {
        key: ViewKey,
        timeline: Arc<Timeline>,
        items: Vector<Arc<TimelineItem>>,
    },
    TimelineDiffs {
        key: ViewKey,
        diffs: Vec<VectorDiff<Arc<TimelineItem>>>,
    },
    Invite {
        room: OwnedRoomId,
        inviter: String,
    },
    Paginated {
        key: ViewKey,
        result: Result<bool, String>,
    },
    Status(Level, String),
    E2ee(E2eeMsg),
    /// Our own outgoing verification request is ready to be driven.
    StartVerification(VerificationRequest),
    Typing {
        room: OwnedRoomId,
        names: Vec<String>,
    },
    /// Switch to this room (e.g. one we just created).
    SelectRoom(OwnedRoomId),
    /// The spaces we're in, each with the rooms in it.
    Spaces(Vec<SpaceFilter>),
    /// The server ended this session.
    SignedOut,
    /// A room turned out to be bridged to this network.
    Network {
        room: OwnedRoomId,
        network: Network,
    },
    /// Something shown changed (e.g. your names for people): redraw.
    Redraw,
    /// A line for the open info popup, looked up in the background.
    AppendInfo(String),
    /// A downloaded attachment, ready to hand to its application.
    OpenFile(std::path::PathBuf),
    /// An image ready for cacaview (removed after viewing).
    ViewImage(super::caca::TempFile),
    ImageLoaded {
        key: String,
        res: Result<super::images::Preview, String>,
    },
    /// An image to show over everything (graphical interface).
    Lightbox(Arc<tiny_skia::Pixmap>),
    /// A file to send, picked in a file chooser.
    Upload(std::path::PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Online,
    Offline,
    Error(String),
    /// The server ended this session; nothing more will happen.
    SignedOut,
}

/// One room's timeline, kept while the app runs so switching back is instant.
pub struct RoomView {
    pub timeline: Option<Arc<Timeline>>,
    pub items: Vector<Arc<TimelineItem>>,
    /// Set for rooms we're invited to: who invited us.
    pub invite: Option<String>,
    /// Rows scrolled up from the bottom.
    pub scroll: usize,
    /// Set while drawing when the top of the loaded history is on screen.
    pub wants_more: bool,
    pub paginating: bool,
    pub at_start: bool,
    retry_pagination_at: Option<Instant>,
    last_receipt: Option<OwnedEventId>,
    /// The selected message (its timeline unique ID), in selection mode.
    pub selected: Option<String>,
    /// Who's typing right now (display names).
    pub typing: Vec<String>,
    task: JoinHandle<()>,
}

impl Drop for RoomView {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Switcher {
    pub query: String,
    pub selected: usize,
}

pub struct App {
    pub client: Client,
    pub(crate) tx: UnboundedSender<Msg>,
    pub own_user: OwnedUserId,
    pub rooms: Vector<RoomListItem>,
    pub selected: Option<OwnedRoomId>,
    pub views: HashMap<ViewKey, RoomView>,
    /// The thread open in the selected room, if any.
    pub thread: Option<OwnedEventId>,
    pub spaces: Vec<SpaceFilter>,
    /// What the room list is limited to (None: all rooms).
    pub filter: Option<ListFilter>,
    /// The room set last sent to the room list, to send only changes.
    filter_sent: Option<RoomSet>,
    room_filter: UnboundedSender<Option<RoomSet>>,
    /// Bridged rooms and their network.
    pub networks: HashMap<OwnedRoomId, Network>,
    bridge_check: UnboundedSender<OwnedRoomId>,
    bridge_asked: std::collections::HashSet<OwnedRoomId>,
    pub composer: Composer,
    pub connection: Connection,
    list_running: bool,
    pub status: Option<(Level, String, Instant)>,
    /// A C-x was typed; waiting for the second key.
    pub prefix: bool,
    pub switcher: Option<Switcher>,
    /// Emoji picker: the query the selection belongs to, and the selection.
    pub emoji_sel: (String, usize),
    /// A query the picker was closed for (Esc), until it changes.
    emoji_dismissed: Option<String>,
    pub show_help: bool,
    pub modal: Option<Modal>,
    pub e2ee: Option<e2ee::Status>,
    pub compose: Compose,
    /// An image to show in cacaview, which takes over the terminal.
    pub view_external: Option<super::caca::TempFile>,
    /// Whether the mouse is captured (to restore it after cacaview).
    pub mouse: bool,
    /// Where things were last drawn, for the mouse.
    pub hit: std::cell::RefCell<HitMap>,
    pub help_scroll: usize,
    pub images: Images,
    pub(super) last_typing: Option<Instant>,
    focused: bool,
    clear_screen: bool,
    quit: bool,
    /// Height of the timeline area at the last draw (for paging).
    pub timeline_height: usize,
    /// Driven by the graphical interface (no terminal to hand over).
    pub gui: bool,
    /// An image shown over everything, in the graphical interface.
    pub lightbox: Option<Arc<tiny_skia::Pixmap>>,
}

impl App {
    pub fn new(
        client: Client,
        tx: UnboundedSender<Msg>,
        images: Images,
        room_filter: UnboundedSender<Option<RoomSet>>,
        bridge_check: UnboundedSender<OwnedRoomId>,
    ) -> Self {
        let own_user = client.user_id().expect("logged in").to_owned();
        Self {
            client,
            tx,
            own_user,
            rooms: Vector::new(),
            selected: None,
            views: HashMap::new(),
            thread: None,
            spaces: Vec::new(),
            filter: None,
            filter_sent: None,
            room_filter,
            networks: HashMap::new(),
            bridge_check,
            bridge_asked: Default::default(),
            composer: Composer::default(),
            connection: Connection::Connecting,
            list_running: false,
            status: None,
            prefix: false,
            switcher: None,
            emoji_sel: (String::new(), 0),
            emoji_dismissed: None,
            show_help: false,
            modal: None,
            e2ee: None,
            compose: Compose::New,
            hit: Default::default(),
            view_external: None,
            mouse: false,
            help_scroll: 0,
            images,
            last_typing: None,
            focused: true,
            clear_screen: false,
            quit: false,
            timeline_height: 10,
            gui: false,
            lightbox: None,
        }
    }

    pub async fn run(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
        mut rx: UnboundedReceiver<Msg>,
    ) -> Result<()> {
        let mut events = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut dirty = true;
        loop {
            if dirty {
                if std::mem::take(&mut self.clear_screen) {
                    terminal.clear()?;
                }
                terminal.draw(|f| ui::draw(f, self))?;
                self.after_draw();
                dirty = false;
            }
            tokio::select! {
                ev = events.next() => match ev {
                    Some(Ok(ev)) => {
                        self.on_event(ev);
                        dirty = true;
                    }
                    Some(Err(e)) => return Err(e).context("reading terminal input"),
                    None => return Ok(()),
                },
                msg = rx.recv() => {
                    let Some(msg) = msg else { return Ok(()) };
                    self.on_msg(msg);
                    // Apply everything that queued up before redrawing once.
                    while let Ok(msg) = rx.try_recv() {
                        self.on_msg(msg);
                    }
                    dirty = true;
                }
                _ = tick.tick() => dirty |= self.tick(),
            }
            if let Some(file) = self.view_external.take() {
                // cacaview needs the terminal, and its keys: stop reading
                // events (crossterm would take them), hand it over, take it
                // back, redraw everything.
                drop(events);
                super::leave_screen();
                let status = tokio::task::block_in_place(|| {
                    let mut cmd = std::process::Command::new("cacaview");
                    cmd.arg(&file.0);
                    if std::env::var_os("CACA_DRIVER").is_none() {
                        cmd.env("CACA_DRIVER", "ncurses");
                    }
                    cmd.status()
                });
                drop(file);
                super::enter_screen(self.mouse)?;
                terminal.clear()?;
                events = EventStream::new();
                if let Err(e) = status {
                    self.error(format!("running cacaview: {e}"));
                }
                dirty = true;
            }
            if self.quit {
                return Ok(());
            }
        }
    }

    /// Once a second: expire the status message. Returns whether anything
    /// changed.
    pub(crate) fn tick(&mut self) -> bool {
        if self
            .status
            .as_ref()
            .is_some_and(|s| s.2.elapsed() > STATUS_TTL)
        {
            self.status = None;
            return true;
        }
        false
    }

    /// When the status message goes away by itself.
    pub(crate) fn status_expires(&self) -> Option<Instant> {
        self.status.as_ref().map(|s| s.2 + STATUS_TTL)
    }

    pub(crate) fn quitting(&self) -> bool {
        self.quit
    }

    pub(crate) fn quit(&mut self) {
        self.quit = true;
    }

    pub(super) fn info(&mut self, text: impl Into<String>) {
        self.status = Some((Level::Info, text.into(), Instant::now()));
    }

    pub(super) fn error(&mut self, text: impl Into<String>) {
        self.status = Some((Level::Error, text.into(), Instant::now()));
    }

    // ---- background updates ----

    pub(crate) fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Rooms(diffs) => {
                for diff in diffs {
                    diff.apply(&mut self.rooms);
                }
                for r in &self.rooms {
                    if self.bridge_asked.insert(r.room_id().to_owned()) {
                        let _ = self.bridge_check.send(r.room_id().to_owned());
                    }
                }
                self.after_rooms_changed();
            }
            Msg::Network { room, network } => {
                self.networks.insert(room, network);
                self.refresh_filter();
            }
            Msg::SyncState(_) if self.connection == Connection::SignedOut => {}
            Msg::SyncState(s) => {
                self.connection = match s {
                    sync_service::State::Running if self.list_running => Connection::Online,
                    sync_service::State::Running | sync_service::State::Idle => {
                        Connection::Connecting
                    }
                    sync_service::State::Offline => Connection::Offline,
                    sync_service::State::Error(e) => Connection::Error(e.to_string()),
                    sync_service::State::Terminated => Connection::Offline,
                };
            }
            Msg::SignedOut => {
                self.connection = Connection::SignedOut;
                self.modal = Some(Modal::Info {
                    title: " Signed out ".into(),
                    lines: vec![
                        "The server no longer accepts this device: it was removed".into(),
                        "from your account elsewhere, or the session ended.".into(),
                        String::new(),
                        "Quit (C-x C-c), then to log in again:".into(),
                        "    truematrix logout".into(),
                        "    truematrix login".into(),
                    ],
                });
            }
            Msg::ListRunning(running) => {
                self.list_running = running;
                if running && self.connection == Connection::Connecting {
                    self.connection = Connection::Online;
                }
            }
            Msg::TimelineReady {
                key,
                timeline,
                items,
            } => {
                if let Some(v) = self.views.get_mut(&key) {
                    v.timeline = Some(timeline);
                    v.items = items;
                }
            }
            Msg::TimelineDiffs { key, diffs } => {
                if let Some(v) = self.views.get_mut(&key) {
                    for diff in diffs {
                        diff.apply(&mut v.items);
                    }
                }
            }
            Msg::Invite { room, inviter } => {
                if let Some(v) = self.views.get_mut(&(room, None)) {
                    v.invite = Some(inviter);
                }
            }
            Msg::Paginated { key, result } => {
                let mut failed = None;
                if let Some(v) = self.views.get_mut(&key) {
                    v.paginating = false;
                    match result {
                        Ok(at_start) => v.at_start = at_start,
                        Err(e) => {
                            v.retry_pagination_at = Some(Instant::now() + Duration::from_secs(5));
                            failed = Some(e);
                        }
                    }
                }
                if let Some(e) = failed {
                    self.error(format!("loading history: {e}"));
                }
            }
            Msg::Status(level, text) => self.status = Some((level, text, Instant::now())),
            Msg::E2ee(m) => self.on_e2ee(m),
            Msg::StartVerification(req) => self.on_start_verification(req),
            Msg::Typing { room, names } => {
                if let Some(v) = self.views.get_mut(&(room, None)) {
                    v.typing = names;
                }
            }
            Msg::SelectRoom(id) => self.select(id),
            Msg::OpenFile(path) => self.on_open_file(path),
            Msg::ViewImage(file) => {
                self.status = None;
                self.view_external = Some(file);
            }
            Msg::ImageLoaded { key, res } => self.images.loaded(key, res),
            Msg::Lightbox(img) => {
                self.status = None;
                self.lightbox = Some(img);
            }
            Msg::Upload(path) => self.upload(&path.to_string_lossy()),
            Msg::Spaces(spaces) => self.on_spaces(spaces),
            Msg::Redraw => {}
            Msg::AppendInfo(line) => {
                if let Some(Modal::Info { lines, .. }) = &mut self.modal {
                    lines.push(line);
                }
            }
        }
    }

    fn after_rooms_changed(&mut self) {
        let selected_present = self
            .selected
            .as_ref()
            .is_some_and(|id| self.rooms.iter().any(|r| r.room_id() == id));
        if !selected_present && let Some(first) = self.rooms.front() {
            let id = first.room_id().to_owned();
            self.select(id);
        }
        // An invite we accepted (here or elsewhere): reopen as a real timeline.
        let stale: Vec<ViewKey> = self
            .views
            .iter()
            .filter(|((id, _), v)| {
                v.invite.is_some()
                    && self
                        .client
                        .get_room(id)
                        .is_some_and(|r| r.state() == RoomState::Joined)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.views.remove(&key);
            if self.view_key().as_ref() == Some(&key) {
                self.open_view(key);
            }
        }
    }

    pub fn select(&mut self, id: OwnedRoomId) {
        if self.selected.as_ref() != Some(&id) {
            self.left_room_view();
            self.compose = Compose::New;
            self.thread = None;
        }
        self.open_view((id.clone(), None));
        self.selected = Some(id);
    }

    fn on_spaces(&mut self, spaces: Vec<SpaceFilter>) {
        self.spaces = spaces;
        self.refresh_filter();
    }

    /// The rooms a filter stands for, if it still applies.
    fn filter_rooms(&self, f: &ListFilter) -> Option<RoomSet> {
        match f {
            ListFilter::Space(id) => {
                let s = self.spaces.iter().find(|s| &s.space_room.room_id == id)?;
                Some(RoomSet::Only(s.descendants.clone()))
            }
            ListFilter::Network(nid) => Some(RoomSet::Only(
                self.networks
                    .iter()
                    .filter(|(_, n)| &n.id == nid)
                    .map(|(r, _)| r.clone())
                    .collect(),
            )),
            ListFilter::NotBridged => {
                Some(RoomSet::Except(self.networks.keys().cloned().collect()))
            }
        }
    }

    /// Limit the room list (None: all rooms).
    pub fn set_filter(&mut self, f: Option<ListFilter>) {
        self.filter = f;
        self.refresh_filter();
    }

    /// Keep the room list's filter in step with spaces and networks.
    fn refresh_filter(&mut self) {
        let mut set = None;
        if let Some(f) = &self.filter {
            set = self.filter_rooms(f);
            if set.is_none() {
                // The space is gone.
                self.filter = None;
            }
        }
        if let Some(RoomSet::Only(v) | RoomSet::Except(v)) = &mut set {
            v.sort();
        }
        if set != self.filter_sent {
            self.filter_sent = set.clone();
            let _ = self.room_filter.send(set);
        }
    }

    /// What the room list is limited to, for its title.
    pub fn filter_title(&self) -> Option<(String, Color)> {
        match self.filter.as_ref()? {
            ListFilter::Space(id) => {
                let s = self.spaces.iter().find(|s| &s.space_room.room_id == id)?;
                Some((
                    format!("◆ {}", sanitize::line(&s.space_room.display_name)),
                    Color::LightCyan,
                ))
            }
            ListFilter::Network(nid) => {
                let n = self.networks.values().find(|n| &n.id == nid)?;
                Some((format!("● {}", n.name), n.color()))
            }
            ListFilter::NotBridged => Some(("Matrix rooms (not bridged)".into(), Color::LightCyan)),
        }
    }

    /// The choices in the C-x s picker: (label, indent, its filter, colour).
    pub fn filter_choices(&self) -> Vec<(String, u8, Option<ListFilter>, Option<Color>)> {
        let mut v = vec![("All rooms".to_owned(), 0, None, None)];
        for s in &self.spaces {
            v.push((
                format!(
                    "◆ {} ({})",
                    sanitize::line(&s.space_room.display_name),
                    s.descendants.len()
                ),
                s.level,
                Some(ListFilter::Space(s.space_room.room_id.clone())),
                None,
            ));
        }
        let mut nets: Vec<(&Network, usize)> = Vec::new();
        for n in self.networks.values() {
            match nets.iter_mut().find(|(m, _)| m.id == n.id) {
                Some((_, c)) => *c += 1,
                None => nets.push((n, 1)),
            }
        }
        nets.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        for (n, count) in &nets {
            v.push((
                format!("● {} ({count})", n.name),
                0,
                Some(ListFilter::Network(n.id.clone())),
                Some(n.color()),
            ));
        }
        if !nets.is_empty() {
            v.push((
                "Matrix rooms (not bridged)".into(),
                0,
                Some(ListFilter::NotBridged),
                None,
            ));
        }
        v
    }

    /// The timeline on screen.
    pub fn view_key(&self) -> Option<ViewKey> {
        Some((self.selected.clone()?, self.thread.clone()))
    }

    pub fn view(&self) -> Option<&RoomView> {
        self.views.get(&self.view_key()?)
    }

    pub fn view_mut(&mut self) -> Option<&mut RoomView> {
        let key = self.view_key()?;
        self.views.get_mut(&key)
    }

    /// Show the thread starting at `root` in the selected room.
    pub fn open_thread(&mut self, root: OwnedEventId) {
        let Some(room) = self.selected.clone() else {
            return;
        };
        if let Some(v) = self.view_mut() {
            v.selected = None;
        }
        self.compose = Compose::New;
        self.thread = Some(root.clone());
        self.open_view((room, Some(root)));
    }

    /// Back from a thread to its room. Returns whether a thread was open.
    pub fn close_thread(&mut self) -> bool {
        if self.thread.is_none() {
            return false;
        }
        self.left_room_view();
        self.compose = Compose::New;
        self.thread = None;
        true
    }

    /// Leaving a room's view: everything in it counts as seen now, so the
    /// "new" marker moves (it stays put while we look, as a landmark).
    fn left_room_view(&mut self) {
        self.typing_notice_off();
        let Some(v) = self.view_mut() else {
            return;
        };
        v.selected = None;
        if v.scroll == 0
            && let Some(tl) = v.timeline.clone()
        {
            tokio::spawn(async move {
                let _ = tl.mark_as_read(ReceiptType::FullyRead).await;
            });
        }
    }

    fn typing_notice_off(&mut self) {
        if self.last_typing.take().is_some()
            && let Some(room) = self
                .selected
                .as_ref()
                .and_then(|id| self.client.get_room(id))
        {
            tokio::spawn(async move {
                let _ = room.typing_notice(false).await;
            });
        }
    }

    fn open_view(&mut self, key: ViewKey) {
        if self.views.contains_key(&key) {
            return;
        }
        let Some(room) = self.client.get_room(&key.0) else {
            return;
        };
        let tx = self.tx.clone();
        let rid = key.0.clone();
        let vkey = key.clone();
        let task = tokio::spawn(async move {
            if let (_, Some(root)) = &vkey {
                let focus = TimelineFocus::Thread {
                    thread_id: root.clone(),
                };
                let timeline = match room.timeline_builder().with_focus(focus).build().await {
                    Ok(t) => Arc::new(t),
                    Err(e) => {
                        let _ = tx.send(Msg::Status(Level::Error, format!("opening thread: {e}")));
                        return;
                    }
                };
                let (items, mut stream) = timeline.subscribe().await;
                spawn_fetch_members(&timeline);
                let _ = tx.send(Msg::TimelineReady {
                    key: vkey.clone(),
                    timeline,
                    items,
                });
                while let Some(diffs) = stream.next().await {
                    let msg = Msg::TimelineDiffs {
                        key: vkey.clone(),
                        diffs,
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
                return;
            }
            if room.state() == RoomState::Invited {
                let inviter = match room.invite_details().await {
                    Ok(d) => match d.inviter {
                        Some(m) => match m.display_name() {
                            Some(n) => format!("{} ({})", sanitize::line(n), m.user_id()),
                            None => m.user_id().to_string(),
                        },
                        None => d.inviter_id.to_string(),
                    },
                    Err(_) => "someone".to_owned(),
                };
                let _ = tx.send(Msg::Invite { room: rid, inviter });
                return;
            }
            // Thread replies are shown in their thread, not here.
            let focus = TimelineFocus::Live {
                hide_threaded_events: true,
            };
            let timeline = match room.timeline_builder().with_focus(focus).build().await {
                Ok(t) => Arc::new(t),
                Err(e) => {
                    let _ = tx.send(Msg::Status(Level::Error, format!("opening room: {e}")));
                    return;
                }
            };
            let (items, mut stream) = timeline.subscribe().await;
            spawn_fetch_members(&timeline);
            let _ = tx.send(Msg::TimelineReady {
                key: vkey.clone(),
                timeline,
                items,
            });
            let (_typing_guard, mut typing) = room.subscribe_to_typing_notifications();
            loop {
                let msg = tokio::select! {
                    diffs = stream.next() => match diffs {
                        Some(diffs) => Msg::TimelineDiffs { key: vkey.clone(), diffs },
                        None => break,
                    },
                    users = typing.recv() => match users {
                        Ok(users) => {
                            let mut names = Vec::new();
                            for u in users {
                                if let Some(n) = crate::names::user(&u) {
                                    names.push(n);
                                    continue;
                                }
                                let name = match room.get_member(&u).await {
                                    Ok(Some(m)) => m
                                        .display_name()
                                        .map(sanitize::line)
                                        .unwrap_or_else(|| u.to_string()),
                                    _ => u.to_string(),
                                };
                                names.push(name);
                            }
                            Msg::Typing { room: rid.clone(), names }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    },
                };
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        self.views.insert(
            key,
            RoomView {
                timeline: None,
                items: Vector::new(),
                invite: None,
                scroll: 0,
                wants_more: false,
                paginating: false,
                at_start: false,
                retry_pagination_at: None,
                last_receipt: None,
                selected: None,
                typing: Vec::new(),
                task,
            },
        );
    }

    fn selected_index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.rooms.iter().position(|r| r.room_id() == id)
    }

    fn select_offset(&mut self, delta: isize) {
        let n = self.rooms.len();
        if n == 0 {
            return;
        }
        let i = self.selected_index().unwrap_or(0) as isize;
        let j = (i + delta).rem_euclid(n as isize) as usize;
        let id = self.rooms[j].room_id().to_owned();
        self.select(id);
    }

    pub fn select_index(&mut self, i: usize) {
        if let Some(r) = self.rooms.get(i) {
            let id = r.room_id().to_owned();
            self.select(id);
        }
    }

    fn selected_view_mut(&mut self) -> Option<&mut RoomView> {
        self.view_mut()
    }

    /// Work that depends on what the last draw showed: load older messages
    /// when their top is on screen; mark the room read when its bottom is.
    pub(crate) fn after_draw(&mut self) {
        self.images.spawn_loads(&self.client, &self.tx);
        let focused = self.focused;
        let tx = self.tx.clone();
        let Some(key) = self.view_key() else {
            return;
        };
        let Some(v) = self.views.get_mut(&key) else {
            return;
        };
        let Some(timeline) = v.timeline.clone() else {
            return;
        };
        let retry_ok = v.retry_pagination_at.is_none_or(|t| Instant::now() >= t);
        if v.wants_more && !v.paginating && !v.at_start && retry_ok {
            v.paginating = true;
            v.retry_pagination_at = None;
            let tl = timeline.clone();
            let tx = tx.clone();
            let key = key.clone();
            tokio::spawn(async move {
                let result = tl
                    .paginate_backwards(PAGE_EVENTS)
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx.send(Msg::Paginated { key, result });
            });
        }
        if focused && v.scroll == 0 {
            let latest = v
                .items
                .iter()
                .rev()
                .filter_map(|i| i.as_event())
                .find_map(|e| e.event_id().map(ToOwned::to_owned));
            if latest.is_some() && latest != v.last_receipt {
                v.last_receipt = latest;
                tokio::spawn(async move {
                    if let Err(e) = timeline.mark_as_read(ReceiptType::Read).await {
                        tracing::warn!("sending read receipt: {e}");
                    }
                });
            }
        }
    }

    // ---- input ----

    pub(crate) fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            Event::Paste(s) => {
                if self.modal.is_some() {
                    self.on_modal_paste(&s);
                } else if let Some(sw) = &mut self.switcher {
                    sw.query.push_str(&sanitize::line(&s));
                    sw.selected = 0;
                } else {
                    self.composer.insert_str(&s);
                }
            }
            Event::Mouse(m) => self.on_mouse(m),
            Event::FocusGained => self.focused = true,
            Event::FocusLost => self.focused = false,
            _ => {}
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        const WHEEL_ROWS: usize = 3;
        let inside = |r: Option<ratatui::layout::Rect>| {
            r.is_some_and(|r| {
                m.column >= r.x && m.column < r.right() && m.row >= r.y && m.row < r.bottom()
            })
        };
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if self.show_help {
                    self.help_scroll = if up {
                        self.help_scroll.saturating_sub(WHEEL_ROWS)
                    } else {
                        self.help_scroll + WHEEL_ROWS
                    };
                } else if self.modal.is_none()
                    && self.switcher.is_none()
                    && let Some(v) = self.view_mut()
                {
                    v.scroll = if up {
                        v.scroll + WHEEL_ROWS
                    } else {
                        v.scroll.saturating_sub(WHEEL_ROWS)
                    };
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.show_help {
                    self.show_help = false;
                    self.help_scroll = 0;
                    return;
                }
                if self.modal.is_some() || self.switcher.is_some() {
                    return;
                }
                let (list, timeline) = {
                    let hit = self.hit.borrow();
                    (
                        inside(hit.list).then(|| {
                            hit.list_rows
                                .iter()
                                .find(|(y, _)| *y == m.row)
                                .map(|(_, id)| id.clone())
                        }),
                        inside(hit.timeline).then(|| {
                            hit.timeline_rows
                                .iter()
                                .find(|(y, _)| *y == m.row)
                                .map(|(_, id)| id.clone())
                        }),
                    )
                };
                if let Some(Some(room)) = list {
                    self.select(room);
                } else if let Some(clicked) = timeline {
                    // Click a message to select it; again (or elsewhere) to stop.
                    if let Some(v) = self.view_mut() {
                        v.selected = match clicked {
                            Some(id) if v.selected.as_ref() != Some(&id) => Some(id),
                            _ => None,
                        };
                    }
                } else if let Some(v) = self.view_mut() {
                    v.selected = None;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);

        if self.show_help {
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => self.help_scroll += 1,
                KeyCode::Char('p') if ctrl => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::Char('n') if ctrl => self.help_scroll += 1,
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Char('v') if alt => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => self.help_scroll += 10,
                KeyCode::Char('v') if ctrl => self.help_scroll += 10,
                _ => {
                    self.show_help = false;
                    self.help_scroll = 0;
                }
            }
            return;
        }
        if std::mem::take(&mut self.prefix) {
            match k.code {
                KeyCode::Char('c') if ctrl => self.quit = true,
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    self.switcher = Some(Switcher {
                        query: String::new(),
                        selected: 0,
                    })
                }
                KeyCode::Char('e') | KeyCode::Char('E') => self.open_encryption(),
                KeyCode::Char('s') | KeyCode::Char('S') => self.open_spaces(),
                KeyCode::Char('k') | KeyCode::Char('K') => self.ask_leave(),
                KeyCode::Char('f') if ctrl => {
                    self.modal = Some(Modal::Input {
                        purpose: Purpose::Upload,
                        text: String::new(),
                    })
                }
                KeyCode::Char('g') if ctrl => {}
                _ => self.error("C-x: undefined key (C-x b: switch room, C-x C-c: quit)"),
            }
            return;
        }
        if self.modal.is_some() {
            self.on_modal_key(k);
            return;
        }
        if self.switcher.is_some() {
            self.on_switcher_key(k);
            return;
        }
        if self.selecting() && self.on_selection_key(k) {
            return;
        }
        if self.on_emoji_key(k) {
            return;
        }

        match k.code {
            // ---- global ----
            KeyCode::Char('x') if ctrl => self.prefix = true,
            KeyCode::Char('c') if ctrl => self.info("Quit with C-x C-c"),
            KeyCode::Char('g') if ctrl => self.cancel(),
            KeyCode::Esc => self.cancel(),
            KeyCode::Char('l') if ctrl => self.clear_screen = true,
            KeyCode::F(1) => self.show_help = true,
            KeyCode::Char('?') if alt => self.show_help = true,
            KeyCode::Char('p') if alt => self.select_offset(-1),
            KeyCode::Char('n') if alt => self.select_offset(1),
            KeyCode::Up if alt => self.move_selection(true),
            KeyCode::Down if alt => self.move_selection(false),
            KeyCode::Char(c @ '0'..='9') if alt => {
                let n = c.to_digit(10).expect("digit") as usize;
                self.select_index(if n == 0 { 9 } else { n - 1 });
            }
            KeyCode::PageUp => self.scroll(true),
            KeyCode::Char('v') if alt => self.scroll(true),
            KeyCode::PageDown => self.scroll(false),
            KeyCode::Char('v') if ctrl => self.scroll(false),

            // ---- sending ----
            KeyCode::Enter if alt || shift => self.composer.insert_char('\n'),
            KeyCode::Char('j') if ctrl => self.composer.insert_char('\n'),
            KeyCode::Enter => self.submit(),

            // ---- editing ----
            KeyCode::Char('a') if ctrl => self.composer.line_start(),
            KeyCode::Home => self.composer.line_start(),
            KeyCode::Char('e') if ctrl => self.composer.line_end(),
            KeyCode::End => self.composer.line_end(),
            KeyCode::Char('b') if ctrl => self.composer.left(),
            KeyCode::Char('f') if ctrl => self.composer.right(),
            KeyCode::Left if ctrl || alt => self.composer.word_left(),
            KeyCode::Right if ctrl || alt => self.composer.word_right(),
            KeyCode::Left => self.composer.left(),
            KeyCode::Right => self.composer.right(),
            KeyCode::Char('b') if alt => self.composer.word_left(),
            KeyCode::Char('f') if alt => self.composer.word_right(),
            KeyCode::Char('<') if alt => self.composer.buffer_start(),
            KeyCode::Char('>') if alt => self.composer.buffer_end(),
            KeyCode::Char('p') if ctrl => self.composer_up(),
            KeyCode::Up => self.composer_up(),
            KeyCode::Char('n') if ctrl => self.composer_down(),
            KeyCode::Down => self.composer_down(),
            KeyCode::Char('d') if ctrl => self.composer.delete(),
            KeyCode::Delete => self.composer.delete(),
            KeyCode::Backspace if alt || ctrl => self.composer.kill_word_backward(),
            KeyCode::Char('h') if ctrl => self.composer.backspace(),
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Char('w') if ctrl => self.composer.kill_word_backward(),
            KeyCode::Char('d') if alt => self.composer.kill_word(),
            KeyCode::Char('k') if ctrl => self.composer.kill_line(),
            KeyCode::Char('u') if ctrl => self.composer.kill_line_backward(),
            KeyCode::Char('y') if ctrl => self.composer.yank(),
            KeyCode::Char('t') if ctrl => self.composer.transpose(),
            // C-/ and C-_ (sent as C-7 by most terminals).
            KeyCode::Char('/' | '_' | '7') if ctrl => self.composer.undo(),
            KeyCode::Tab => match super::cmds::complete(&self.composer.text()) {
                Some(rest) => self.composer.insert_str(&rest),
                None if self.composer.text().starts_with('/') => {}
                None => self.composer.insert_str("    "),
            },
            KeyCode::Char(c) if !ctrl && !alt => self.type_char(c),
            _ => {}
        }
        self.typing_notice();
    }

    /// A typed character; a closing colon turns `:shortcode:` into its emoji.
    fn type_char(&mut self, c: char) {
        if c == ':'
            && let Some((colon, q)) = super::emoji::query(self.composer.before_cursor())
            && let Some(e) = super::emoji::exact(&q)
        {
            self.composer.replace_before_cursor(colon, e);
            return;
        }
        self.composer.insert_char(c);
    }

    /// The emoji picker, when a `:query` is being typed and has matches.
    pub fn emoji_picker(&self) -> Option<super::emoji::Picker> {
        if self.modal.is_some() || self.switcher.is_some() || self.selecting() {
            return None;
        }
        let (colon, q) = super::emoji::query(self.composer.before_cursor())?;
        if self.emoji_dismissed.as_ref() == Some(&q) {
            return None;
        }
        let found = super::emoji::search(&q);
        if found.is_empty() {
            return None;
        }
        let sel = if self.emoji_sel.0 == q {
            self.emoji_sel.1.min(found.len() - 1)
        } else {
            0
        };
        Some(super::emoji::Picker {
            colon,
            query: q,
            found,
            selected: sel,
        })
    }

    /// Keys while the emoji picker is open; false for the others.
    fn on_emoji_key(&mut self, k: KeyEvent) -> bool {
        let Some(super::emoji::Picker {
            colon,
            query: q,
            found,
            selected: sel,
        }) = self.emoji_picker()
        else {
            return false;
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !k
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
        let last = found.len() - 1;
        let sel = match k.code {
            KeyCode::Tab | KeyCode::Enter if plain && !ctrl => {
                self.composer.replace_before_cursor(colon, found[sel].1);
                self.typing_notice();
                return true;
            }
            KeyCode::Up | KeyCode::BackTab => sel.checked_sub(1).unwrap_or(last),
            KeyCode::Char('p') if ctrl => sel.checked_sub(1).unwrap_or(last),
            KeyCode::Down => (sel + 1) % found.len(),
            KeyCode::Char('n') if ctrl => (sel + 1) % found.len(),
            KeyCode::Esc => {
                self.emoji_dismissed = Some(q);
                return true;
            }
            KeyCode::Char('g') if ctrl => {
                self.emoji_dismissed = Some(q);
                return true;
            }
            _ => return false,
        };
        self.emoji_sel = (q, sel);
        true
    }

    fn composer_up(&mut self) {
        if let Vertical::AtEdge = self.composer.up() {
            self.composer.history_prev();
        }
    }

    fn composer_down(&mut self) {
        if let Vertical::AtEdge = self.composer.down() {
            self.composer.history_next();
        }
    }

    /// C-g: stop replying/editing, drop the status message, and jump back
    /// to the newest messages.
    fn cancel(&mut self) {
        if self.cancel_compose() {
            return;
        }
        // In a thread at its newest messages: back to the room.
        if self.view().is_some_and(|v| v.scroll == 0) && self.close_thread() {
            return;
        }
        self.status = None;
        if let Some(v) = self.selected_view_mut() {
            v.scroll = 0;
        }
    }

    fn scroll(&mut self, up: bool) {
        let page = self.timeline_height.saturating_sub(2).max(1);
        if let Some(v) = self.selected_view_mut() {
            v.scroll = if up {
                v.scroll + page
            } else {
                v.scroll.saturating_sub(page)
            };
        }
    }

    pub fn switcher_matches(&self) -> Vec<usize> {
        let Some(sw) = &self.switcher else {
            return Vec::new();
        };
        let terms: Vec<String> = sw.query.split_whitespace().map(str::to_lowercase).collect();
        self.rooms
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                let name = room_name(r).to_lowercase();
                terms.iter().all(|t| name.contains(t.as_str()))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn on_switcher_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let n = self.switcher_matches().len();
        let Some(sw) = &mut self.switcher else { return };
        match k.code {
            KeyCode::Esc => self.switcher = None,
            KeyCode::Char('g') if ctrl => self.switcher = None,
            KeyCode::Enter => {
                let matches = self.switcher_matches();
                let pick = self
                    .switcher
                    .as_ref()
                    .and_then(|sw| matches.get(sw.selected).copied());
                self.switcher = None;
                if let Some(i) = pick {
                    self.select_index(i);
                }
            }
            KeyCode::Down | KeyCode::Tab => {
                sw.selected = (sw.selected + 1).min(n.saturating_sub(1))
            }
            KeyCode::Char('n') if ctrl => sw.selected = (sw.selected + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::BackTab => sw.selected = sw.selected.saturating_sub(1),
            KeyCode::Char('p') if ctrl => sw.selected = sw.selected.saturating_sub(1),
            KeyCode::Backspace => {
                sw.query.pop();
                sw.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                sw.query.clear();
                sw.selected = 0;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                sw.query.push(c);
                sw.selected = 0;
            }
            _ => {}
        }
    }

    // ---- sending and commands ----

    fn submit(&mut self) {
        let text = self.composer.text();
        if text.trim().is_empty() {
            return;
        }
        if let Some(cmd) = text.strip_prefix('/')
            && !cmd.starts_with('/')
        {
            let cmd = cmd.to_owned();
            if self.command(&cmd) {
                self.composer.take();
            }
            return;
        }
        // "//text" sends "/text".
        let body = text.strip_prefix('/').unwrap_or(&text).to_owned();
        if self.send_text(&body) {
            self.composer.take();
            self.typing_notice();
        }
    }

    /// Send to the selected room; false (and the text stays) if we can't.
    pub(super) fn send(&mut self, content: RoomMessageEventContent) -> bool {
        let Some(v) = self.selected_view_mut() else {
            self.error("No room selected");
            return false;
        };
        if v.invite.is_some() {
            self.error("You're invited to this room: /join to accept, /leave to decline");
            return false;
        }
        let Some(timeline) = v.timeline.clone() else {
            self.error("This room is still loading");
            return false;
        };
        v.scroll = 0;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Failures also show on the message itself (local echo).
            if let Err(e) = timeline.send(content.into()).await {
                let _ = tx.send(Msg::Status(Level::Error, format!("sending: {e}")));
            }
        });
        true
    }

    /// Run a `/command`. Returns whether the input should be cleared.
    pub(crate) fn command(&mut self, line: &str) -> bool {
        let (name, arg) = match line.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (line, ""),
        };
        match name {
            "me" if !arg.is_empty() => self.send(RoomMessageEventContent::emote_markdown(arg)),
            "join" => {
                self.join(arg);
                true
            }
            "leave" | "part" => {
                self.ask_leave();
                true
            }
            "invite" => {
                self.invite(arg);
                true
            }
            "dm" | "query" => {
                self.dm(arg);
                true
            }
            "upload" | "attach" | "file" => {
                self.upload(arg);
                true
            }
            "nick" => {
                self.nick(arg);
                true
            }
            "export" => {
                self.export_room();
                true
            }
            "label" => {
                self.label(arg);
                true
            }
            "create" => {
                self.create_room(arg);
                true
            }
            "quit" => {
                self.quit = true;
                true
            }
            "encryption" | "e2ee" => {
                self.open_encryption();
                true
            }
            "verify" if arg.is_empty() => {
                self.request_verification();
                true
            }
            "verify" => {
                self.verify_user(arg);
                true
            }
            "help" => {
                self.show_help = true;
                true
            }
            _ => {
                self.error(format!(
                    "Unknown command /{name} (F1 for help; // to send a leading /)"
                ));
                false
            }
        }
    }

    pub fn open_encryption(&mut self) {
        self.modal = Some(Modal::Encryption);
        self.refresh_e2ee();
    }

    /// `/join`: accept the selected invite; `/join #room:server`: join that.
    fn join(&mut self, arg: &str) {
        let client = self.client.clone();
        let tx = self.tx.clone();
        if arg.is_empty() {
            let Some(room) = self.selected.as_ref().and_then(|id| client.get_room(id)) else {
                self.error("Usage: /join #room:server");
                return;
            };
            if room.state() != RoomState::Invited {
                self.error("Usage: /join #room:server");
                return;
            }
            self.info("Joining…");
            tokio::spawn(async move {
                if let Err(e) = room.join().await {
                    let _ = tx.send(Msg::Status(Level::Error, format!("joining: {e}")));
                }
            });
            return;
        }
        let Ok(id) = OwnedRoomOrAliasId::try_from(arg) else {
            self.error("Expected a room address (#room:server) or ID (!id:server)");
            return;
        };
        self.info(format!("Joining {id}…"));
        tokio::spawn(async move {
            let msg = match client.join_room_by_id_or_alias(&id, &[]).await {
                Ok(_) => Msg::Status(Level::Info, format!("Joined {id}")),
                Err(e) => Msg::Status(Level::Error, format!("joining {id}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }
}

/// A room's name for display: sanitized, falling back to its ID.
pub fn room_name(room: &RoomListItem) -> String {
    display_room_name(room)
}

/// A room's name for display: your label for it, or its own name.
pub fn display_room_name(room: &matrix_sdk::Room) -> String {
    if let Some(n) = crate::names::room(room.room_id()) {
        return n;
    }
    // A direct chat with one person you named: their name.
    let targets = room.direct_targets();
    if targets.len() == 1
        && let Some(n) = targets
            .iter()
            .next()
            .and_then(|t| t.as_user_id())
            .and_then(crate::names::user)
    {
        return n;
    }
    match room.cached_display_name() {
        Some(n) => sanitize::line(&n.to_string()),
        None => room.room_id().to_string(),
    }
}

/// Load the room's member list in the background. With lazy loading, senders
/// of older messages (fetched by scrolling up) have no profile until then,
/// and show as their user ID; bridged users often have no name except their
/// per-room one, which only the member list carries.
fn spawn_fetch_members(timeline: &Arc<matrix_sdk_ui::timeline::Timeline>) {
    let timeline = timeline.clone();
    tokio::spawn(async move { timeline.fetch_members().await });
}
