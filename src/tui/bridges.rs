//! Which network a room is bridged to (Instagram, WhatsApp, …), from the
//! `m.bridge` state event bridges put in their rooms.
//!
//! The room list's sync doesn't include that event, so each room's state is
//! fetched once, in the background, a few rooms at a time.

use std::collections::HashSet;
use std::sync::Arc;

use matrix_sdk::Client;
use matrix_sdk::ruma::OwnedRoomId;
use matrix_sdk::ruma::api::client::state::get_state_events;
use matrix_sdk::ruma::events::StateEventType;
use ratatui::style::Color;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::app::Msg;
use crate::sanitize;

/// Event types bridges use (the second is the older, unstable name).
const TYPES: &[&str] = &["m.bridge", "uk.half-shot.bridge"];
/// Rooms bigger than this aren't checked: their full state is large, and
/// bridged chats are rarely that big.
const MAX_MEMBERS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    /// Protocol ID, e.g. "instagram".
    pub id: String,
    /// For display, e.g. "Instagram".
    pub name: String,
}

impl Network {
    pub fn color(&self) -> Color {
        match self.id.to_ascii_lowercase().as_str() {
            "instagram" => Color::Indexed(205),
            "whatsapp" => Color::Indexed(41),
            "telegram" => Color::Indexed(39),
            "signal" => Color::Indexed(69),
            "discord" => Color::Indexed(105),
            "facebook" | "messenger" | "facebook-messenger" => Color::Indexed(33),
            "slack" => Color::Indexed(171),
            "gmessages" | "googlechat" | "sms" => Color::Indexed(78),
            "irc" => Color::Indexed(250),
            "twitter" | "x" => Color::Indexed(75),
            "linkedin" => Color::Indexed(32),
            "bluesky" => Color::Indexed(38),
            _ => Color::Indexed(180),
        }
    }
}

/// Start the checker; send room IDs to the returned sender to have them
/// checked (each only once). Results come back as `Msg::Network`.
pub fn spawn(client: Client, tx: UnboundedSender<Msg>) -> UnboundedSender<OwnedRoomId> {
    let (check_tx, check_rx) = unbounded_channel();
    tokio::spawn(run(client, tx, check_rx));
    check_tx
}

async fn run(client: Client, tx: UnboundedSender<Msg>, mut rx: UnboundedReceiver<OwnedRoomId>) {
    let limit = Arc::new(Semaphore::new(3));
    let mut seen = HashSet::new();
    while let Some(room_id) = rx.recv().await {
        if !seen.insert(room_id.clone()) {
            continue;
        }
        let Ok(permit) = limit.clone().acquire_owned().await else {
            return;
        };
        let (client, tx) = (client.clone(), tx.clone());
        tokio::spawn(async move {
            let network = find(&client, &room_id).await;
            drop(permit);
            if let Some(network) = network {
                let _ = tx.send(Msg::Network {
                    room: room_id,
                    network,
                });
            }
        });
    }
}

async fn find(client: &Client, room_id: &OwnedRoomId) -> Option<Network> {
    let room = client.get_room(room_id)?;
    // Already known locally?
    for t in TYPES {
        if let Ok(events) = room.get_state_events(StateEventType::from(*t)).await {
            for ev in events {
                let json = match &ev {
                    matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Sync(r) => {
                        r.json().get()
                    }
                    matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Stripped(r) => {
                        r.json().get()
                    }
                };
                if let Some(n) = parse(json) {
                    return Some(n);
                }
            }
        }
    }
    if room.state() != matrix_sdk::RoomState::Joined || room.joined_members_count() > MAX_MEMBERS {
        return None;
    }
    let state = client
        .send(get_state_events::v3::Request::new(room_id.clone()))
        .await
        .map_err(|e| tracing::debug!("room state for {room_id}: {e}"))
        .ok()?;
    state.room_state.iter().find_map(|raw| {
        let json = raw.json().get();
        let v: serde_json::Value = serde_json::from_str(json).ok()?;
        let t = v.get("type")?.as_str()?;
        TYPES.contains(&t).then(|| parse(json)).flatten()
    })
}

/// The network in an `m.bridge` event (its JSON).
fn parse(json: &str) -> Option<Network> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let p = v.get("content")?.get("protocol")?;
    let id = p.get("id")?.as_str()?.to_owned();
    let name = p
        .get("displayname")
        .and_then(|d| d.as_str())
        .map(sanitize::line)
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| sanitize::line(&id));
    Some(Network {
        id: sanitize::line(&id),
        name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let j = r#"{"type":"m.bridge","state_key":"x","content":{"bridgebot":"@b:x",
            "protocol":{"id":"instagram","displayname":"Instagram"}}}"#;
        assert_eq!(
            parse(j),
            Some(Network {
                id: "instagram".into(),
                name: "Instagram".into()
            })
        );
        let j = r#"{"content":{"protocol":{"id":"irc"}}}"#;
        assert_eq!(parse(j).map(|n| n.name), Some("irc".into()));
        assert_eq!(parse(r#"{"content":{}}"#), None);
    }
}
