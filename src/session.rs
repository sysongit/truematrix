//! A logged-in client, restored from (and kept in sync with) the account dir.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use matrix_sdk::authentication::AuthSession;
use matrix_sdk::encryption::{BackupDownloadStrategy, EncryptionSettings};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client, ClientBuilder, SessionChange};
use tokio::sync::broadcast::error::RecvError;
use tracing::{error, warn};
use url::Url;

use crate::account::{Account, SessionKey, StoredAuth, StoredSession};

pub struct Session {
    pub client: Client,
    pub account: Arc<Account>,
    pub homeserver: Url,
}

/// The one place clients are configured, for login and restore alike.
pub fn client_builder(account: &Account, passphrase: &str) -> ClientBuilder {
    Client::builder()
        .sqlite_store(account.store_dir(), Some(passphrase))
        .handle_refresh_tokens()
        .with_encryption_settings(EncryptionSettings {
            // Set up explicitly (`encryption setup`), with the user's consent.
            auto_enable_cross_signing: false,
            // Fetch keys from the backup for messages we can't decrypt.
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
            // A backup is only useful with a recovery key; `setup` makes both.
            auto_enable_backups: false,
        })
}

impl Session {
    /// Restore the saved session. Fails on a wrong passphrase.
    pub async fn restore(account: Account, passphrase: &str) -> Result<Self> {
        if !account.has_session() {
            bail!("not logged in (run `truematrix login <server>`)");
        }
        let (key, stored) = account.load_session(passphrase)?;
        let client = client_builder(&account, passphrase)
            .homeserver_url(&stored.homeserver)
            .build()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "can't open the local data in {} ({e}). If it's damaged, start \
                     over: truematrix logout, then truematrix login",
                    account.store_dir().display()
                )
            })?;

        match stored.auth {
            StoredAuth::OAuth(s) => client
                .oauth()
                .restore_session(s, RoomLoadSettings::default())
                .await
                .context("restoring OAuth session")?,
            StoredAuth::Matrix(s) => client
                .matrix_auth()
                .restore_session(s, RoomLoadSettings::default())
                .await
                .context("restoring session")?,
        }

        Ok(Self::attach(
            client,
            Arc::new(account),
            key,
            stored.homeserver,
        ))
    }

    /// Wrap a freshly logged-in client: save its session right away.
    pub fn from_login(client: Client, account: Account, key: SessionKey) -> Result<Self> {
        let homeserver = client.homeserver();
        let stored =
            stored_session(&client, &homeserver).context("login finished without a session")?;
        account
            .save_session(&key, &stored)
            .context("saving session")?;
        Ok(Self::attach(client, Arc::new(account), key, homeserver))
    }

    /// Persist rotated tokens. With refresh tokens, the server invalidates
    /// the old ones: a refresh we fail to save logs us out at next start.
    fn attach(client: Client, account: Arc<Account>, key: SessionKey, homeserver: Url) -> Self {
        let mut changes = client.subscribe_to_session_changes();
        let (c, a, hs) = (client.clone(), account.clone(), homeserver.clone());
        tokio::spawn(async move {
            loop {
                match changes.recv().await {
                    Ok(SessionChange::TokensRefreshed) => match stored_session(&c, &hs) {
                        Some(s) => {
                            if let Err(e) = a.save_session(&key, &s) {
                                error!("could not save refreshed session: {e:#}");
                            }
                        }
                        None => error!("tokens refreshed but no session to save"),
                    },
                    Ok(SessionChange::UnknownToken(data)) => {
                        warn!(
                            soft_logout = data.soft_logout,
                            "the server rejected our access token"
                        );
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });
        Self {
            client,
            account,
            homeserver,
        }
    }

    pub fn auth_kind(&self) -> &'static str {
        match self.client.session() {
            Some(AuthSession::OAuth(_)) => "OAuth 2.0",
            Some(AuthSession::Matrix(_)) => "password (legacy)",
            _ => "unknown",
        }
    }
}

fn stored_session(client: &Client, homeserver: &Url) -> Option<StoredSession> {
    let auth = match client.session()? {
        AuthSession::OAuth(s) => StoredAuth::OAuth(*s),
        AuthSession::Matrix(s) => StoredAuth::Matrix(s),
        _ => return None,
    };
    Some(StoredSession {
        homeserver: homeserver.clone(),
        auth,
    })
}
