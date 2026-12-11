//! End-to-end encryption management: cross-signing identity, recovery
//! (secret storage + key backup), and interactive emoji verification.
//!
//! Shared by the `encryption`/`verify` commands and the TUI. User interaction
//! (passwords, approval links, emoji confirmation) goes through channels so
//! both front ends can drive the same code.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::Client;
use matrix_sdk::encryption::backups::BackupState;
use matrix_sdk::encryption::recovery::{IdentityResetHandle, RecoveryError, RecoveryState};
use matrix_sdk::encryption::verification::{
    SasState, SasVerification, Verification, VerificationRequest, VerificationRequestState,
};
use matrix_sdk::encryption::{CrossSigningResetAuthType, CrossSigningResetHandle};
use matrix_sdk::ruma::api::client::uiaa::{AuthData, MatrixUserIdentifier, UserIdentifier};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use crate::sanitize;

/// What the account and this device look like, encryption-wise.
#[derive(Clone, Debug)]
pub struct Status {
    /// The account has a cross-signing identity on the server.
    pub identity: bool,
    /// This device is signed by that identity.
    pub device_verified: bool,
    pub recovery: RecoveryState,
    pub backup: BackupState,
    /// Other verified-capable devices of ours exist (for emoji verification).
    pub other_devices: bool,
}

impl Status {
    /// One line for a status bar, or None when all is well.
    pub fn warning(&self) -> Option<&'static str> {
        if !self.identity {
            Some("encryption not set up (C-x e)")
        } else if !self.device_verified {
            Some("this device is not verified (C-x e)")
        } else if self.recovery != RecoveryState::Enabled {
            Some("no recovery key (C-x e)")
        } else {
            None
        }
    }
}

pub async fn status(client: &Client) -> Result<Status> {
    let enc = client.encryption();
    enc.wait_for_e2ee_initialization_tasks().await;
    let user = client.user_id().context("not logged in")?;
    let identity = enc
        .request_user_identity(user)
        .await
        .context("querying our cross-signing identity")?
        .is_some();
    let device_verified = enc
        .get_own_device()
        .await?
        .is_some_and(|d| d.is_cross_signed_by_owner());
    Ok(Status {
        identity,
        device_verified,
        recovery: enc.recovery().state(),
        backup: enc.backups().state(),
        other_devices: enc.has_devices_to_verify_against().await.unwrap_or(false),
    })
}

/// How the server wants an identity change confirmed.
pub enum AuthRequest {
    /// Re-enter the account password. Answer with the password, or None to
    /// abort.
    Password(oneshot::Sender<Option<String>>),
    /// Approve in a browser (OAuth servers). We poll for up to two minutes.
    Approve(url::Url),
}

enum ResetHandle {
    CrossSigning(CrossSigningResetHandle),
    Identity(IdentityResetHandle),
}

impl ResetHandle {
    fn auth_type(&self) -> &CrossSigningResetAuthType {
        match self {
            Self::CrossSigning(h) => h.auth_type(),
            Self::Identity(h) => h.auth_type(),
        }
    }

    async fn finish(&self, auth: AuthData) -> matrix_sdk::Result<()> {
        match self {
            Self::CrossSigning(h) => h.auth(auth).await,
            Self::Identity(h) => h.reset(auth).await.map_err(|e| match e {
                RecoveryError::Sdk(e) => e,
                other => matrix_sdk::Error::UnknownError(Box::new(other)),
            }),
        }
    }

    async fn cancel(&self) {
        match self {
            Self::CrossSigning(h) => h.cancel().await,
            Self::Identity(h) => h.cancel().await,
        }
    }
}

async fn complete_auth(
    client: &Client,
    handle: ResetHandle,
    ask: &UnboundedSender<AuthRequest>,
) -> Result<()> {
    let auth = match handle.auth_type() {
        CrossSigningResetAuthType::Uiaa(uiaa) => {
            let (tx, rx) = oneshot::channel();
            ask.send(AuthRequest::Password(tx))
                .map_err(|_| anyhow!("cancelled"))?;
            let Some(password) = rx.await.ok().flatten() else {
                handle.cancel().await;
                bail!("cancelled");
            };
            let user = client.user_id().context("not logged in")?;
            let id = UserIdentifier::Matrix(MatrixUserIdentifier::new(user.to_string()));
            uiaa.as_password_auth_data(id, password)
        }
        CrossSigningResetAuthType::OAuth(oauth) => {
            ask.send(AuthRequest::Approve(oauth.approval_url.clone()))
                .map_err(|_| anyhow!("cancelled"))?;
            oauth.as_auth_data()
        }
    };
    match handle.finish(auth).await {
        Ok(()) => Ok(()),
        // Asked again: the confirmation we gave wasn't accepted.
        Err(e) if e.as_uiaa_response().is_some() => {
            bail!("the server didn't accept the confirmation (wrong password?)")
        }
        Err(e) => Err(e).context("the server refused the new encryption identity"),
    }
}

/// First-time setup: create the cross-signing identity (this device becomes
/// its first verified device), then secret storage and key backup.
/// Returns the recovery key, to be shown to the user once.
pub async fn setup(client: &Client, ask: &UnboundedSender<AuthRequest>) -> Result<String> {
    let st = status(client).await?;
    if st.identity {
        bail!(
            "this account already has an encryption identity: verify this device \
             or enter your recovery key instead"
        );
    }
    if let Some(handle) = client
        .encryption()
        .reset_cross_signing()
        .await
        .context("creating cross-signing keys")?
    {
        complete_auth(client, ResetHandle::CrossSigning(handle), ask).await?;
    }
    enable_recovery(client).await
}

/// Create a recovery key and turn key backup on (device must be verified).
pub async fn enable_recovery(client: &Client) -> Result<String> {
    let recovery = client.encryption().recovery();
    let key = if recovery.state() == RecoveryState::Enabled {
        recovery
            .reset_key()
            .await
            .context("creating a new recovery key")?
    } else {
        recovery
            .enable()
            .wait_for_backups_to_upload()
            .await
            .context("setting up recovery")?
    };
    Ok(key)
}

/// Unlock secret storage with the recovery key: this device becomes verified
/// and can read old messages from the key backup.
pub async fn recover(client: &Client, key: &str) -> Result<()> {
    let key = key.trim();
    client
        .encryption()
        .recovery()
        .recover(key)
        .await
        .context("wrong recovery key, or recovery isn't set up")?;
    Ok(())
}

/// Last resort: throw away the identity, backup and secret storage, and start
/// over. Other people will see that your identity changed; messages only
/// readable with the old keys are lost. Returns the new recovery key.
pub async fn reset(client: &Client, ask: &UnboundedSender<AuthRequest>) -> Result<String> {
    if let Some(handle) = client
        .encryption()
        .recovery()
        .reset_identity()
        .await
        .context("resetting encryption identity")?
    {
        complete_auth(client, ResetHandle::Identity(handle), ask).await?;
    }
    enable_recovery(client).await
}

// ---- emoji verification ----

/// What a verification shows the user.
#[derive(Clone, Debug)]
pub enum VerifyEvent {
    /// Someone asks to verify; answer Accept or Decline.
    Incoming {
        from: String,
    },
    /// Waiting for the other side (text says for what).
    Waiting(String),
    /// Compare these; answer Match or Mismatch.
    Emojis(Vec<(String, String)>),
    Done,
    Cancelled(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyAction {
    Accept,
    Decline,
    Match,
    Mismatch,
    Cancel,
}

/// Ask our other devices to verify this one.
pub async fn request_self_verification(client: &Client) -> Result<VerificationRequest> {
    let user = client.user_id().context("not logged in")?;
    // Ask the server: the local list of our devices can miss one that was
    // just logged in (it would never get the request).
    let identity = client
        .encryption()
        .request_user_identity(user)
        .await?
        .context("encryption isn't set up for this account yet")?;
    // The request only goes to devices that are already verified, and the
    // new device is the one that asks. Say so instead of waiting forever.
    let me = client.device_id().context("not logged in")?;
    let devices = client.encryption().get_user_devices(user).await?;
    let this_verified = devices
        .get(me)
        .is_some_and(|d| d.is_cross_signed_by_owner());
    let others_verified = devices
        .devices()
        .filter(|d| d.device_id() != me && d.is_cross_signed_by_owner())
        .count();
    if this_verified {
        anyhow::bail!(
            "this device is already verified. Start the verification on the new \
             device; here, wait for its request (truematrix verify --wait, or \
             just keep the interface open)"
        );
    }
    if others_verified == 0 {
        anyhow::bail!(
            "none of your other devices is verified, so none can confirm this one. \
             Use your recovery key instead (truematrix encryption recover, or C-x e)"
        );
    }
    identity
        .request_verification()
        .await
        .context("sending verification request")
}

fn describe(req: &VerificationRequest) -> String {
    if req.is_self_verification() {
        "another of your devices".to_owned()
    } else {
        req.other_user_id().to_string()
    }
}

/// Drive one verification to its end. `incoming`: they asked, we must accept.
pub async fn run_verification(
    client: Client,
    req: VerificationRequest,
    incoming: bool,
    events: UnboundedSender<VerifyEvent>,
    mut actions: UnboundedReceiver<VerifyAction>,
) {
    let nudger = req
        .room_id()
        .is_some()
        .then(|| tokio::spawn(nudge_on_changes(client, req.clone())));
    let res = drive_request(&req, incoming, &events, &mut actions).await;
    if let Some(n) = nudger {
        n.abort();
    }
    let last = match res {
        Ok(ev) => ev,
        Err(e) => {
            let _ = req.cancel().await;
            VerifyEvent::Cancelled(format!("{e:#}"))
        }
    };
    let _ = events.send(last);
}

/// In-room verification (with another person) works around a gap in the
/// SDK's two-connection sync: its steps arrive on the room-list connection,
/// which never sends the replies they queue; only the encryption connection
/// does, and that one may be in a 30-second long-poll. After every step,
/// wake it up with an empty to-device message to ourselves.
async fn nudge_on_changes(client: Client, req: VerificationRequest) {
    let mut req_changes = req.changes();
    let mut sas_changes = None;
    let watch_sas = |state: &VerificationRequestState| match state {
        VerificationRequestState::Transitioned {
            verification: Verification::SasV1(sas),
            ..
        } => Some(sas.changes()),
        _ => None,
    };
    if let Some(c) = watch_sas(&req.state()) {
        sas_changes = Some(c);
    }
    loop {
        tokio::select! {
            s = req_changes.next() => match s {
                Some(state) => {
                    if let Some(c) = watch_sas(&state) {
                        sas_changes = Some(c);
                    }
                }
                None => return,
            },
            s = async {
                match sas_changes.as_mut() {
                    Some(c) => c.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if s.is_none() {
                    sas_changes = None;
                    continue;
                }
            }
        }
        if let Err(e) = wake_encryption_sync(&client).await {
            tracing::debug!("couldn't wake the encryption sync: {e:#}");
        }
    }
}

async fn wake_encryption_sync(client: &Client) -> Result<()> {
    use matrix_sdk::ruma::TransactionId;
    use matrix_sdk::ruma::api::client::to_device::send_event_to_device::v3::Request;
    use matrix_sdk::ruma::events::ToDeviceEventType;
    use matrix_sdk::ruma::serde::Raw;
    use matrix_sdk::ruma::to_device::DeviceIdOrAllDevices;
    use std::collections::BTreeMap;

    let user = client.user_id().context("not logged in")?.to_owned();
    let device = client.device_id().context("not logged in")?.to_owned();
    let content = Raw::from_json(serde_json::value::to_raw_value(&serde_json::json!({}))?);
    let messages = BTreeMap::from([(
        user,
        BTreeMap::from([(DeviceIdOrAllDevices::DeviceId(device), content)]),
    )]);
    let req = Request::new_raw(
        ToDeviceEventType::from("fr.fraisefraise.truematrix.wake"),
        TransactionId::new(),
        messages,
    );
    client.send(req).await?;
    Ok(())
}

async fn drive_request(
    req: &VerificationRequest,
    incoming: bool,
    events: &UnboundedSender<VerifyEvent>,
    actions: &mut UnboundedReceiver<VerifyAction>,
) -> Result<VerifyEvent> {
    let send = |e: VerifyEvent| {
        let _ = events.send(e);
    };
    if incoming {
        send(VerifyEvent::Incoming {
            from: describe(req),
        });
        let mut changes = req.changes();
        loop {
            tokio::select! {
                a = actions.recv() => match a {
                    Some(VerifyAction::Accept) => break,
                    _ => {
                        req.cancel().await?;
                        return Ok(VerifyEvent::Cancelled("declined".into()));
                    }
                },
                s = changes.next() => {
                    if let Some(VerificationRequestState::Cancelled(info)) = s {
                        return Ok(VerifyEvent::Cancelled(sanitize::line(info.reason())));
                    }
                }
            }
        }
        req.accept().await.context("accepting")?;
        send(VerifyEvent::Waiting(
            "Waiting for the other device to start…".into(),
        ));
    } else {
        send(VerifyEvent::Waiting(format!(
            "Waiting for {} to accept…",
            describe(req)
        )));
    }

    let mut changes = req.changes();
    let mut state = req.state();
    loop {
        match state {
            VerificationRequestState::Ready { .. } if !incoming => {
                let sas = req
                    .start_sas()
                    .await
                    .context("starting emoji verification")?
                    .context("the other device doesn't support emoji verification")?;
                return drive_sas(sas, events, actions).await;
            }
            VerificationRequestState::Transitioned {
                verification: Verification::SasV1(sas),
                ..
            } => return drive_sas(sas, events, actions).await,
            VerificationRequestState::Transitioned { .. } => {
                bail!("the other device chose a method we don't support (QR code)")
            }
            VerificationRequestState::Done => return Ok(VerifyEvent::Done),
            VerificationRequestState::Cancelled(info) => {
                return Ok(VerifyEvent::Cancelled(sanitize::line(info.reason())));
            }
            _ => {}
        }
        state = tokio::select! {
            s = changes.next() => s.context("verification ended")?,
            a = actions.recv() => {
                if matches!(a, Some(VerifyAction::Cancel | VerifyAction::Decline) | None) {
                    req.cancel().await?;
                    return Ok(VerifyEvent::Cancelled("cancelled".into()));
                }
                continue;
            }
        };
    }
}

async fn drive_sas(
    sas: SasVerification,
    events: &UnboundedSender<VerifyEvent>,
    actions: &mut UnboundedReceiver<VerifyAction>,
) -> Result<VerifyEvent> {
    if !sas.we_started() {
        sas.accept().await.context("accepting emoji verification")?;
    }
    let _ = events.send(VerifyEvent::Waiting("Exchanging keys…".into()));
    let mut changes = sas.changes();
    let mut state = sas.state();
    loop {
        match &state {
            SasState::KeysExchanged { emojis, .. } => {
                let Some(emojis) = emojis else {
                    sas.cancel().await?;
                    bail!("the other device can't show emojis");
                };
                let list = emojis
                    .emojis
                    .iter()
                    .map(|e| (e.symbol.to_owned(), e.description.to_owned()))
                    .collect();
                let _ = events.send(VerifyEvent::Emojis(list));
                // Wait for the user's answer, unless the other side cancels.
                loop {
                    tokio::select! {
                        a = actions.recv() => match a {
                            Some(VerifyAction::Match) => {
                                sas.confirm().await?;
                                let _ = events.send(VerifyEvent::Waiting(
                                    "Waiting for the other device to confirm…".into(),
                                ));
                                break;
                            }
                            Some(VerifyAction::Mismatch) => {
                                sas.mismatch().await?;
                                return Ok(VerifyEvent::Cancelled(
                                    "the emojis didn't match: verification cancelled".into(),
                                ));
                            }
                            Some(_) | None => {
                                sas.cancel().await?;
                                return Ok(VerifyEvent::Cancelled("cancelled".into()));
                            }
                        },
                        s = changes.next() => match s {
                            Some(SasState::Cancelled(info)) => {
                                return Ok(VerifyEvent::Cancelled(sanitize::line(info.reason())));
                            }
                            Some(_) => {}
                            None => bail!("verification ended"),
                        }
                    }
                }
            }
            SasState::Done { .. } => return Ok(VerifyEvent::Done),
            SasState::Cancelled(info) => {
                return Ok(VerifyEvent::Cancelled(sanitize::line(info.reason())));
            }
            _ => {}
        }
        state = tokio::select! {
            s = changes.next() => s.context("verification ended")?,
            a = actions.recv() => {
                if matches!(a, Some(VerifyAction::Cancel | VerifyAction::Decline) | None) {
                    sas.cancel().await?;
                    return Ok(VerifyEvent::Cancelled("cancelled".into()));
                }
                continue;
            }
        };
    }
}

/// Forward verification requests sent to us to `tx`: to-device ones (from
/// our own devices) and in-room ones (other people, in a DM).
pub fn watch_incoming_requests(client: &Client, tx: UnboundedSender<VerificationRequest>) {
    use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent};
    let tx2 = tx.clone();
    client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent, client: Client| {
        let tx = tx2.clone();
        async move {
            let MessageType::VerificationRequest(_) = &ev.content.msgtype else {
                return;
            };
            if Some(ev.sender.as_ref()) == client.user_id() {
                return;
            }
            // Requests expire after 10 minutes; older ones come from history.
            let age = matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now()
                .get()
                .saturating_sub(ev.origin_server_ts.get());
            if u64::from(age) > 10 * 60 * 1000 {
                return;
            }
            if let Some(req) = client
                .encryption()
                .get_verification_request(&ev.sender, &ev.event_id)
                .await
                && !(req.is_passive() || req.is_cancelled() || req.is_done())
            {
                let _ = tx.send(req);
            }
        }
    });
    use matrix_sdk::ruma::events::key::verification::request::ToDeviceKeyVerificationRequestEvent;
    client.add_event_handler(
        move |ev: ToDeviceKeyVerificationRequestEvent, client: Client| {
            let tx = tx.clone();
            async move {
                // Requests queue up while we're offline; by the time we see
                // one it may have been answered by another device already.
                if let Some(req) = client
                    .encryption()
                    .get_verification_request(&ev.sender, &ev.content.transaction_id)
                    .await
                    && !(req.is_passive() || req.is_cancelled() || req.is_done())
                {
                    let _ = tx.send(req);
                }
            }
        },
    );
}

pub fn recovery_label(s: RecoveryState) -> &'static str {
    match s {
        RecoveryState::Enabled => "set up",
        RecoveryState::Incomplete => "incomplete on this device",
        RecoveryState::Disabled => "not set up",
        RecoveryState::Unknown => "unknown",
    }
}

pub fn backup_label(s: BackupState) -> &'static str {
    match s {
        BackupState::Enabled => "on",
        BackupState::Unknown => "off",
        BackupState::Creating | BackupState::Enabling | BackupState::Resuming => "starting",
        BackupState::Downloading => "downloading",
        BackupState::Disabling => "turning off",
    }
}
