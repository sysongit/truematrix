//! Non-interactive subcommands: scripting and debugging without the TUI.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::Room;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use matrix_sdk::ruma::{OwnedRoomAliasId, OwnedRoomId, OwnedRoomOrAliasId};
use matrix_sdk_ui::timeline::RoomExt;

use crate::session::Session;
use crate::sync::{start_sync, stop_sync};
use crate::{render, sanitize};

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
    stop_sync(&sync).await;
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
    stop_sync(&sync).await;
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
    stop_sync(&sync).await;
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
            let line = render::plain_line(&render::event(ev));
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
    stop_sync(&sync).await;
    Ok(())
}
