//! Non-interactive subcommands: scripting and debugging without the TUI.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::Room;
use matrix_sdk::ruma::api::client::keys::get_keys;
use matrix_sdk::ruma::events::room::message::{MessageType, RoomMessageEventContent};
use matrix_sdk::ruma::{OwnedRoomAliasId, OwnedRoomId, OwnedRoomOrAliasId};
use matrix_sdk_ui::room_list_service::{self, RoomListLoadingState};
use matrix_sdk_ui::sync_service::{self, SyncService};
use matrix_sdk_ui::timeline::{
    EventTimelineItem, MsgLikeKind, RoomExt, TimelineDetails, TimelineItemContent,
};

use crate::sanitize;
use crate::session::Session;

/// How long to wait for the first sliding sync responses.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn whoami(session: &Session) -> Result<()> {
    let c = &session.client;
    println!("user:       {}", c.user_id().context("no user")?);
    println!("device:     {}", c.device_id().context("no device")?);
    println!("homeserver: {}", session.homeserver);
    println!("auth:       {}", session.auth_kind());
    Ok(())
}

pub async fn logout(session: Session) -> Result<()> {
    let c = &session.client;
    let res = match c.session() {
        Some(matrix_sdk::AuthSession::OAuth(_)) => c.oauth().logout().await.map_err(|e| anyhow!(e)),
        _ => c
            .matrix_auth()
            .logout()
            .await
            .map(|_| ())
            .map_err(|e| anyhow!(e)),
    };
    if let Err(e) = &res {
        eprintln!("warning: server-side logout failed ({e}); removing local data anyway");
    }
    drop(session.client);
    session.account.wipe()?;
    eprintln!("Logged out; local session and stores removed.");
    Ok(())
}

/// Start sliding sync and wait until the room list has been loaded.
async fn start_sync(session: &Session) -> Result<SyncService> {
    let sync = SyncService::builder(session.client.clone())
        .build()
        .await
        .context("creating sync service")?;
    let room_list = sync.room_list_service();
    let all_rooms = room_list.all_rooms().await?;
    let loading = all_rooms.loading_state();
    let mut list_state = room_list.state();
    let mut state = sync.state();
    sync.start().await;

    // A room list restored from the local cache counts as "loaded" before
    // any request is made. `Running` is only reached after the server
    // answered, whether we started from scratch or recovered from cache.
    let wait = async {
        loop {
            if list_state.get() == room_list_service::State::Running {
                break;
            }
            tokio::select! {
                s = list_state.next() => match s {
                    Some(room_list_service::State::Error { .. }) => {
                        bail!("sync failed: {}", sync_error(&sync))
                    }
                    Some(room_list_service::State::Terminated { .. }) | None => {
                        bail!("sync stopped unexpectedly")
                    }
                    Some(_) => {}
                },
                s = state.next() => match s {
                    Some(sync_service::State::Error(e)) => bail!("sync failed: {e}"),
                    Some(sync_service::State::Terminated) | None => bail!("sync stopped unexpectedly"),
                    Some(_) => {}
                },
            }
        }
        // The first responses may announce more rooms than they carry; give
        // the next batches a moment to land.
        if let RoomListLoadingState::Loaded {
            maximum_number_of_rooms: Some(want),
        } = loading.get()
        {
            for _ in 0..50 {
                if session.client.rooms().len() >= want as usize {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        Ok(())
    };
    tokio::time::timeout(SYNC_TIMEOUT, wait)
        .await
        .map_err(|_| anyhow!("timed out waiting for the server"))??;
    ensure_keys_uploaded(session).await?;
    Ok(sync)
}

fn sync_error(sync: &SyncService) -> String {
    match sync.state().get() {
        sync_service::State::Error(e) => e.to_string(),
        _ => "room list sync error".to_owned(),
    }
}

/// Wait until this device's identity keys are on the server.
///
/// The SDK uploads them from the encryption sync loop, after login. A short
/// command that exits before that leaves a device nobody can encrypt for, and
/// other clients see it as deleted. Checked against the server once per
/// account; the result is remembered in the (encrypted) state store.
async fn ensure_keys_uploaded(session: &Session) -> Result<()> {
    const MARKER: &[u8] = b"truematrix.device_keys_uploaded";
    let client = &session.client;
    let store = client.state_store();
    if store.get_custom_value(MARKER).await?.is_some() {
        return Ok(());
    }
    let user_id = client.user_id().context("not logged in")?.to_owned();
    let device_id = client.device_id().context("not logged in")?.to_owned();
    for _ in 0..75 {
        let mut req = get_keys::v3::Request::new();
        req.device_keys
            .insert(user_id.clone(), vec![device_id.clone()]);
        let resp = client.send(req).await.context("querying our device keys")?;
        if resp
            .device_keys
            .get(&user_id)
            .is_some_and(|d| d.contains_key(&device_id))
        {
            store.set_custom_value(MARKER, vec![1]).await?;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!("timed out uploading this device's encryption keys")
}

/// Stop syncing. Bounded: `SyncService::stop` can wait for an in-flight
/// long-poll to finish.
async fn stop_sync(sync: SyncService) {
    if tokio::time::timeout(Duration::from_secs(3), sync.stop())
        .await
        .is_err()
    {
        tracing::debug!("sync did not stop within 3s; exiting anyway");
    }
}

pub async fn join(session: &Session, room: &str) -> Result<()> {
    let id: OwnedRoomOrAliasId = room
        .try_into()
        .context("expected a room ID (!...) or alias (#...)")?;
    let sync = start_sync(session).await?;
    let joined = session
        .client
        .join_room_by_id_or_alias(&id, &[])
        .await
        .context("joining room")?;
    println!("{}", joined.room_id());
    stop_sync(sync).await;
    Ok(())
}

pub async fn rooms(session: &Session) -> Result<()> {
    let sync = start_sync(session).await?;
    let mut rows = Vec::new();
    for room in session.client.rooms() {
        let name = room
            .display_name()
            .await
            .map(|n| n.to_string())
            .unwrap_or_default();
        let encrypted = room
            .latest_encryption_state()
            .await
            .map(|s| s.is_encrypted())
            .unwrap_or(false);
        rows.push((
            format!("{:?}", room.state()).to_lowercase(),
            room.room_id().to_owned(),
            sanitize::line(&name),
            encrypted,
            room.num_unread_messages(),
        ));
    }
    if rows.is_empty() {
        eprintln!("(no rooms)");
    }
    rows.sort_by_key(|a| a.2.to_lowercase());
    for (state, id, name, enc, unread) in rows {
        println!(
            "{:<8} {} {:<40} {}{}",
            state,
            if enc { "🔒" } else { "  " },
            name,
            id,
            if unread > 0 {
                format!("  ({unread} unread)")
            } else {
                String::new()
            }
        );
    }
    stop_sync(sync).await;
    Ok(())
}

/// Find a room by ID (`!...`), alias (`#...`) or exact display name.
async fn find_room(session: &Session, query: &str) -> Result<Room> {
    let client = &session.client;
    if query.starts_with('!') {
        let id: OwnedRoomId = query.try_into().context("invalid room ID")?;
        return client
            .get_room(&id)
            .ok_or_else(|| anyhow!("not in room {id}"));
    }
    if query.starts_with('#') {
        let alias: OwnedRoomAliasId = query.try_into().context("invalid room alias")?;
        let resp = client
            .resolve_room_alias(&alias)
            .await
            .context("resolving alias")?;
        return client
            .get_room(&resp.room_id)
            .ok_or_else(|| anyhow!("{alias} is {}, which you haven't joined", resp.room_id));
    }
    let mut matches = Vec::new();
    for room in client.joined_rooms() {
        if let Ok(name) = room.display_name().await
            && name.to_string().eq_ignore_ascii_case(query)
        {
            matches.push(room);
        }
    }
    match matches.len() {
        0 => bail!("no joined room named {query:?}"),
        1 => Ok(matches.pop().expect("one match")),
        n => bail!("{n} rooms are named {query:?}; use the room ID"),
    }
}

pub async fn send(session: &Session, room: &str, message: &str) -> Result<()> {
    let sync = start_sync(session).await?;
    let room = find_room(session, room).await?;
    let content = RoomMessageEventContent::text_markdown(message);
    let resp = room.send(content).await.context("sending message")?;
    println!("{}", resp.response.event_id);
    stop_sync(sync).await;
    Ok(())
}

/// Print the last `history` messages of a room, then follow it.
///
/// Lines whose event later changes (edit, decryption, redaction, local echo
/// confirmed) are printed again, marked with `~`.
pub async fn tail(session: &Session, room: &str, history: u16) -> Result<()> {
    let sync = start_sync(session).await?;
    let room = find_room(session, room).await?;
    let timeline = room.timeline().await.context("opening timeline")?;
    if history > 0 {
        timeline
            .paginate_backwards(history)
            .await
            .context("loading history")?;
    }

    let (mut items, mut stream) = timeline.subscribe().await;
    let mut printed: HashMap<String, String> = HashMap::new();
    let mut print_new = |items: &matrix_sdk_ui::eyeball_im::Vector<_>| {
        for item in items.iter() {
            let item: &std::sync::Arc<matrix_sdk_ui::timeline::TimelineItem> = item;
            let Some(ev) = item.as_event() else { continue };
            let key = item.unique_id().0.clone();
            let line = render_event(ev);
            match printed.get(&key) {
                None => println!("  {line}"),
                Some(old) if *old != line => println!("~ {line}"),
                Some(_) => continue,
            }
            printed.insert(key, line);
        }
    };
    print_new(&items);

    loop {
        tokio::select! {
            diffs = stream.next() => {
                let Some(diffs) = diffs else { break };
                for diff in diffs {
                    diff.apply(&mut items);
                }
                print_new(&items);
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    stop_sync(sync).await;
    Ok(())
}

fn render_event(ev: &EventTimelineItem) -> String {
    let time = jiff::Timestamp::from_millisecond(ev.timestamp().get().into())
        .map(|t| {
            t.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| "????-??-?? ??:??".to_owned());
    let sender = match ev.sender_profile() {
        TimelineDetails::Ready(p) => p
            .display_name
            .clone()
            .unwrap_or_else(|| ev.sender().to_string()),
        _ => ev.sender().to_string(),
    };
    let sender = sanitize::line(&sender);
    let status = if ev.is_local_echo() { " (sending)" } else { "" };

    let body = match ev.content() {
        TimelineItemContent::MsgLike(ml) => match &ml.kind {
            MsgLikeKind::Message(m) => {
                let edited = if m.is_edited() { " (edited)" } else { "" };
                let text = match m.msgtype() {
                    MessageType::Text(t) => sanitize::multiline(&t.body),
                    MessageType::Notice(t) => sanitize::multiline(&t.body),
                    MessageType::Emote(t) => {
                        return format!(
                            "{time} * {sender} {}{edited}{status}",
                            sanitize::multiline(&t.body)
                        );
                    }
                    MessageType::Image(i) => format!("[image: {}]", sanitize::line(&i.body)),
                    MessageType::File(f) => format!("[file: {}]", sanitize::line(&f.body)),
                    MessageType::Audio(a) => format!("[audio: {}]", sanitize::line(&a.body)),
                    MessageType::Video(v) => format!("[video: {}]", sanitize::line(&v.body)),
                    MessageType::Location(l) => format!("[location: {}]", sanitize::line(&l.body)),
                    other => format!("[{}]", sanitize::line(other.msgtype())),
                };
                format!("{text}{edited}")
            }
            MsgLikeKind::Redacted => "[message deleted]".to_owned(),
            MsgLikeKind::UnableToDecrypt(_) => {
                "[encrypted: waiting for the decryption key]".to_owned()
            }
            MsgLikeKind::Sticker(_) => "[sticker]".to_owned(),
            MsgLikeKind::Poll(_) => "[poll]".to_owned(),
            _ => "[unsupported message]".to_owned(),
        },
        TimelineItemContent::MembershipChange(m) => {
            let who = sanitize::line(m.display_name().as_deref().unwrap_or(m.user_id().as_str()));
            let change = m
                .change()
                .map(|c| format!("{c:?}").to_lowercase())
                .unwrap_or_else(|| "membership changed".to_owned());
            return format!("{time} -- {who}: {change}");
        }
        TimelineItemContent::ProfileChange(_) => {
            return format!("{time} -- {sender} changed their profile");
        }
        TimelineItemContent::OtherState(s) => {
            return format!(
                "{time} -- {sender} changed the room ({})",
                s.content().event_type()
            );
        }
        _ => return format!("{time} -- [unsupported event from {sender}]"),
    };
    // Indent continuation lines under the message.
    let body = body.replace('\n', "\n                     ");
    format!("{time} <{sender}> {body}{status}")
}
