//! The full-screen interface, and the state and logic it shares with the
//! graphical one (`crate::gui`): `App` holds everything on screen and does
//! everything the keys do; each frontend draws it and feeds it input.

pub(crate) mod actions;
pub(crate) mod app;
pub(crate) mod bridges;
pub(crate) mod caca;
pub(crate) mod cmds;
pub(crate) mod images;

pub use app::display_room_name;
pub use images::Mode as ImageMode;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub images: ImageMode,
    pub mouse: bool,
}
pub(crate) mod composer;
pub(crate) mod emoji;
pub(crate) mod modal;
pub(crate) mod ui;
pub(crate) mod wrap;

use std::io::{Stdout, stdout};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use futures_util::{Stream, StreamExt};
use matrix_sdk::Client;
use matrix_sdk_ui::eyeball_im::Vector;
use matrix_sdk_ui::room_list_service::{self, RoomListService, filters};
use matrix_sdk_ui::spaces::{SpaceFilter, SpaceService};
use matrix_sdk_ui::sync_service::{self, SyncService};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::e2ee;
use crate::session::Session;
use crate::sync;
use app::{App, Level, Msg};
use modal::E2eeMsg;

/// What runs behind either interface: the sync, and the tasks that feed
/// the app with rooms, spaces, connection and encryption state.
pub(crate) struct Core {
    pub sync: Arc<SyncService>,
    client: Client,
    tx: UnboundedSender<Msg>,
    pub rx: UnboundedReceiver<Msg>,
    filter_tx: UnboundedSender<Option<app::RoomSet>>,
    _session: Session,
}

pub(crate) async fn start(session: Session) -> Result<Core> {
    let client = session.client.clone();
    // Offline mode: on network errors the sync service waits for the server
    // to come back and restarts by itself, instead of stopping for good.
    let sync = Arc::new(
        SyncService::builder(client.clone())
            .with_offline_mode()
            .build()
            .await
            .context("creating sync service")?,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let (filter_tx, filter_rx) = mpsc::unbounded_channel();
    spawn_room_list(sync.room_list_service(), tx.clone(), filter_rx);
    spawn_spaces(client.clone(), tx.clone());
    let redraw = tx.clone();
    crate::names::start(&client, move || {
        let _ = redraw.send(Msg::Redraw);
    })
    .await;
    spawn_sync_watch(sync.clone(), client.clone(), tx.clone());
    spawn_key_check(sync.room_list_service(), client.clone(), tx.clone());
    spawn_e2ee_watch(sync.room_list_service(), client.clone(), tx.clone());
    sync.start().await;
    Ok(Core {
        sync,
        client,
        tx,
        rx,
        filter_tx,
        _session: session,
    })
}

impl Core {
    /// The app on top of these services, showing images with `images`.
    pub fn app(&self, images: images::Images) -> App {
        let bridge_check = bridges::spawn(self.client.clone(), self.tx.clone());
        App::new(
            self.client.clone(),
            self.tx.clone(),
            images,
            self.filter_tx.clone(),
            bridge_check,
        )
    }

    pub async fn stop(self) {
        sync::stop_sync(&self.sync).await;
    }
}

pub async fn run(session: Session, opts: Options) -> Result<()> {
    let mut core = start(session).await?;
    let mut term = Term::enter(opts.mouse).context("setting up the terminal")?;
    // Asks the terminal about graphics: before reading any key events.
    let images = images::Images::new(opts.images);
    let mut app = core.app(images);
    app.mouse = opts.mouse;
    let rx = std::mem::replace(&mut core.rx, mpsc::unbounded_channel().1);
    let res = app.run(&mut term.terminal, rx).await;
    drop(term);
    drop(app);
    core.stop().await;
    res
}

/// Feed the room list (non-left rooms, newest activity first) to the app.
/// The room list's filter: rooms we're in, not spaces themselves (except
/// invites to them, to accept), and when a space is picked, only its rooms.
fn room_filter(only: Option<app::RoomSet>) -> Box<dyn filters::Filter + Send + Sync> {
    let mut all: Vec<Box<dyn filters::Filter + Send + Sync>> = vec![
        Box::new(filters::new_filter_non_left()),
        Box::new(filters::new_filter_deduplicate_versions()),
        Box::new(filters::new_filter_any(vec![
            Box::new(filters::new_filter_not(Box::new(
                filters::new_filter_space(),
            ))),
            Box::new(filters::new_filter_invite()),
        ])),
    ];
    match only {
        Some(app::RoomSet::Only(ids)) => all.push(Box::new(filters::new_filter_identifiers(ids))),
        Some(app::RoomSet::Except(ids)) => all.push(Box::new(filters::new_filter_not(Box::new(
            filters::new_filter_identifiers(ids),
        )))),
        None => {}
    }
    Box::new(filters::new_filter_all(all))
}

/// Keep the app's list of joined spaces (with the rooms in each) current.
fn spawn_spaces(client: matrix_sdk::Client, tx: UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let service = SpaceService::new(client).await;
        let (_, mut stream) = service.subscribe_to_space_filters().await;
        let mut spaces: Vector<SpaceFilter> = service.space_filters().await.into();
        if tx
            .send(Msg::Spaces(spaces.iter().cloned().collect()))
            .is_err()
        {
            return;
        }
        while let Some(diffs) = stream.next().await {
            for d in diffs {
                d.apply(&mut spaces);
            }
            if tx
                .send(Msg::Spaces(spaces.iter().cloned().collect()))
                .is_err()
            {
                break;
            }
        }
    });
}

fn spawn_room_list(
    rls: Arc<RoomListService>,
    tx: UnboundedSender<Msg>,
    mut filter_rx: UnboundedReceiver<Option<app::RoomSet>>,
) {
    tokio::spawn(async move {
        let all = match rls.all_rooms().await {
            Ok(all) => all,
            Err(e) => {
                let _ = tx.send(Msg::Status(Level::Error, format!("room list: {e}")));
                return;
            }
        };
        let (stream, controller) = all.entries_with_dynamic_adapters(10_000);
        controller.set_filter(room_filter(None));
        let mut stream = std::pin::pin!(stream);
        loop {
            tokio::select! {
                diffs = stream.next() => {
                    let Some(diffs) = diffs else { break };
                    if tx.send(Msg::Rooms(diffs)).is_err() {
                        break;
                    }
                }
                only = filter_rx.recv() => {
                    let Some(only) = only else { break };
                    controller.set_filter(room_filter(only));
                }
            }
        }
        drop(controller);
    });
}

/// Report connection state; restart sync after an unexpected error.
fn spawn_sync_watch(sync: Arc<SyncService>, client: Client, tx: UnboundedSender<Msg>) {
    let mut list_state = sync.room_list_service().state();
    let tx2 = tx.clone();
    tokio::spawn(async move {
        while let Some(s) = list_state.next().await {
            let running = s == room_list_service::State::Running;
            if tx2.send(Msg::ListRunning(running)).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut state = sync.state();
        while let Some(s) = state.next().await {
            let error = matches!(
                s,
                sync_service::State::Error(_) | sync_service::State::Offline
            );
            if tx.send(Msg::SyncState(s)).is_err() {
                break;
            }
            if error {
                // Not worth retrying if the server ended this session.
                if sync::signed_out(&client).await {
                    sync.stop().await;
                    let _ = tx.send(Msg::SignedOut);
                    break;
                }
                if matches!(sync.state().get(), sync_service::State::Error(_)) {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    sync.start().await;
                }
            }
        }
    });
}

/// Once connected, make sure our device keys reached the server.
fn spawn_key_check(rls: Arc<RoomListService>, client: Client, tx: UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let mut state = rls.state();
        while let Some(s) = state.next().await {
            if s == room_list_service::State::Running {
                break;
            }
        }
        if let Err(e) = sync::ensure_keys_uploaded(&client).await {
            let _ = tx.send(Msg::Status(Level::Error, format!("{e:#}")));
        }
    });
}

/// What a stream yields, without repeats; it never ends.
fn changes<T: PartialEq + Clone>(s: impl Stream<Item = T>) -> impl Stream<Item = T> {
    let mut last = None;
    s.filter(move |v| {
        let new = last.as_ref() != Some(v);
        last = Some(v.clone());
        std::future::ready(new)
    })
    .chain(futures_util::stream::pending())
}

/// Keep the encryption status current, and surface verification requests.
fn spawn_e2ee_watch(rls: Arc<RoomListService>, client: Client, tx: UnboundedSender<Msg>) {
    let (req_tx, mut req_rx) = mpsc::unbounded_channel();
    e2ee::watch_incoming_requests(&client, req_tx);
    let tx2 = tx.clone();
    tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            if tx2.send(Msg::E2ee(E2eeMsg::IncomingRequest(req))).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut state = rls.state();
        while let Some(s) = state.next().await {
            if s == room_list_service::State::Running {
                break;
            }
        }
        let enc = client.encryption();
        // Checking the status makes the SDK announce the same state again:
        // only real changes count, or this would go round and round.
        let mut verification = pin!(changes(enc.verification_state()));
        let mut recovery = pin!(changes(enc.recovery().state_stream()));
        loop {
            match e2ee::status(&client).await {
                Ok(s) => {
                    if tx.send(Msg::E2ee(E2eeMsg::Status(s))).is_err() {
                        break;
                    }
                }
                Err(e) => tracing::warn!("encryption status: {e:#}"),
            }
            tokio::select! {
                _ = verification.next() => {}
                _ = recovery.next() => {}
                _ = tokio::time::sleep(Duration::from_secs(300)) => {}
            }
        }
    });
}

static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);
static MOUSE: AtomicBool = AtomicBool::new(false);

/// Raw mode, alternate screen, bracketed paste, focus events; and, where the
/// terminal supports it (kitty, foot, wezterm...), unambiguous key codes so
/// that e.g. Shift+Enter can be told apart from Enter. Undone on drop and on
/// panic.
struct Term {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl Term {
    fn enter(mouse: bool) -> Result<Self> {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
        enter_screen(mouse)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        Ok(Self { terminal })
    }
}

/// Put the terminal in the interface's mode (raw, alternate screen…).
pub(super) fn enter_screen(mouse: bool) -> Result<()> {
    enable_raw_mode()?;
    let mut out = stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    if mouse {
        execute!(out, EnableMouseCapture)?;
        MOUSE.store(true, Ordering::SeqCst);
    }
    if matches!(supports_keyboard_enhancement(), Ok(true)) {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Give the terminal back as it was (for another program, or at exit).
pub(super) fn leave_screen() {
    restore_terminal();
}

impl Drop for Term {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let mut out = stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    if MOUSE.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, DisableMouseCapture);
    }
    let _ = execute!(
        out,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = disable_raw_mode();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_skips_repeats_and_never_ends() {
        use futures_util::FutureExt;
        let mut s = pin!(changes(futures_util::stream::iter([1, 1, 2, 2, 1])));
        let got: Vec<i32> = std::iter::from_fn(|| s.next().now_or_never().flatten()).collect();
        assert_eq!(got, [1, 2, 1]);
        assert!(s.next().now_or_never().is_none());
    }
}
