//! Your own names for people and rooms ("nicknames" and "labels").
//!
//! Kept in your account data, so they follow you to your other devices and
//! nobody else sees them. Drawing code looks them up here; the interface
//! keeps this copy in step with the server.

use std::collections::BTreeMap;
use std::sync::RwLock;

use anyhow::{Context, Result};
use matrix_sdk::Client;
use matrix_sdk::ruma::events::GlobalAccountDataEvent;
use matrix_sdk::ruma::events::macros::EventContent;
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize, EventContent)]
#[ruma_event(type = "fr.fraisefraise.truematrix.names", kind = GlobalAccountData)]
pub struct NamesEventContent {
    #[serde(default)]
    pub users: BTreeMap<OwnedUserId, String>,
    #[serde(default)]
    pub rooms: BTreeMap<OwnedRoomId, String>,
}

static NAMES: RwLock<Option<NamesEventContent>> = RwLock::new(None);

fn with<T>(f: impl FnOnce(&NamesEventContent) -> Option<T>) -> Option<T> {
    NAMES.read().ok()?.as_ref().and_then(f)
}

/// Your name for this person, if you gave one.
pub fn user(id: &UserId) -> Option<String> {
    with(|n| n.users.get(id).cloned())
}

/// Your name for this room, if you gave one.
pub fn room(id: &RoomId) -> Option<String> {
    with(|n| n.rooms.get(id).cloned())
}

fn replace(content: NamesEventContent) {
    if let Ok(mut n) = NAMES.write() {
        *n = Some(content);
    }
}

/// Load the names from the local copy of the account data, and keep them
/// updated as changes arrive (from this or another device). `changed` is
/// called after each update, to redraw.
pub async fn start(client: &Client, changed: impl Fn() + Send + Sync + 'static) {
    if let Ok(Some(raw)) = client.account().account_data::<NamesEventContent>().await
        && let Ok(c) = raw.deserialize()
    {
        replace(c);
    }
    let changed = std::sync::Arc::new(changed);
    client.add_event_handler(move |ev: GlobalAccountDataEvent<NamesEventContent>| {
        let changed = changed.clone();
        async move {
            replace(ev.content);
            changed();
        }
    });
}

/// Set (Some) or remove (None) a name, then save all names.
pub async fn set(client: &Client, target: Target, name: Option<String>) -> Result<()> {
    let mut content = NAMES
        .read()
        .ok()
        .and_then(|n| n.clone())
        .unwrap_or_default();
    let name = name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
    match (target, name) {
        (Target::User(u), Some(n)) => {
            content.users.insert(u, n);
        }
        (Target::User(u), None) => {
            content.users.remove(&u);
        }
        (Target::Room(r), Some(n)) => {
            content.rooms.insert(r, n);
        }
        (Target::Room(r), None) => {
            content.rooms.remove(&r);
        }
    }
    client
        .account()
        .set_account_data(content.clone())
        .await
        .context("saving names")?;
    // Show it right away; the sync will confirm.
    replace(content);
    Ok(())
}

pub enum Target {
    User(OwnedUserId),
    Room(OwnedRoomId),
}
