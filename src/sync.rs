//! Starting and stopping sliding sync, shared by the commands and the TUI.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::Client;
use matrix_sdk::ruma::api::client::keys::get_keys;
use matrix_sdk_ui::room_list_service::{self, RoomListLoadingState};
use matrix_sdk_ui::sync_service::{self, SyncService};

use crate::session::Session;

/// How long to wait for the first sliding sync responses.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);

/// Shown when the server no longer accepts this device.
pub const SIGNED_OUT: &str = "this device was signed out (removed from your account \
    elsewhere, or the server ended the session). To log in again: truematrix logout, \
    then truematrix login";

/// Whether the server has ended this session. False when it still accepts
/// it, or can't be reached (that's being offline, not signed out).
pub async fn signed_out(client: &Client) -> bool {
    match client.whoami().await {
        Ok(_) => false,
        Err(e) => is_signed_out(&e),
    }
}

fn is_signed_out(e: &matrix_sdk::HttpError) -> bool {
    use matrix_sdk::ruma::api::error::ErrorKind;
    use matrix_sdk::{HttpError, RefreshTokenError};
    if matches!(e.client_api_error_kind(), Some(ErrorKind::UnknownToken(_))) {
        return true;
    }
    match e {
        HttpError::RefreshToken(RefreshTokenError::RefreshTokenRequired) => true,
        // The spec says 401 M_UNKNOWN_TOKEN for a refresh token that's no
        // longer valid; tuwunel answers 403 M_FORBIDDEN.
        HttpError::RefreshToken(RefreshTokenError::MatrixAuth(inner)) => inner
            .as_client_api_error()
            .is_some_and(|a| matches!(a.status_code.as_u16(), 401 | 403)),
        // OAuth: the grant is gone (the SDK's own test, which isn't public).
        HttpError::RefreshToken(RefreshTokenError::OAuth(o)) => {
            format!("{o:?}").contains("InvalidGrant")
        }
        _ => false,
    }
}

/// Start sliding sync and wait until the room list has been loaded.
pub async fn start_sync(session: &Session) -> Result<SyncService> {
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
    let started = tokio::time::timeout(SYNC_TIMEOUT, wait)
        .await
        .map_err(|_| anyhow!("timed out waiting for the server"))
        .and_then(|r| r);
    if let Err(e) = started {
        sync.stop().await;
        if signed_out(&session.client).await {
            bail!(SIGNED_OUT);
        }
        return Err(e);
    }
    ensure_keys_uploaded(&session.client).await?;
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
pub async fn ensure_keys_uploaded(client: &Client) -> Result<()> {
    const MARKER: &[u8] = b"truematrix.device_keys_uploaded";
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
pub async fn stop_sync(sync: &SyncService) {
    if tokio::time::timeout(Duration::from_secs(3), sync.stop())
        .await
        .is_err()
    {
        tracing::debug!("sync did not stop within 3s; exiting anyway");
    }
}
