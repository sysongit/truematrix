//! Logging in: OAuth 2.0 device authorization grant, or legacy password.
//!
//! The device grant (RFC 8628) is the preferred method: truematrix shows a URL
//! and a code, the user approves on any browser (another machine works too),
//! and the password never passes through the client. matrix-sdk implements
//! this grant only internally (for QR login), so the two HTTP exchanges are
//! done here and the resulting tokens handed to the SDK.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::authentication::oauth::registration::{
    ApplicationType, ClientMetadata, Localized, OAuthGrantType,
};
use matrix_sdk::authentication::oauth::{ClientId, OAuthSession, UserSession};
use matrix_sdk::ruma::api::client::device::update_device;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{DeviceId, OwnedDeviceId, OwnedUserId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client, SessionMeta, SessionTokens};
use serde::Deserialize;
use url::Url;
use zeroize::Zeroizing;

use crate::account::{Account, SessionKey, prompt_passphrase};
use crate::sanitize;
use crate::session::{Session, client_builder};

/// Home page shown by the server on the consent page. Required by MSC2966.
const CLIENT_URI: &str = "https://matrix.fraisefraise.fr";
const CLIENT_NAME: &str = "truematrix";
const LOOPBACK_REDIRECT_URI: &str = "http://127.0.0.1/callback";

/// Set this to skip the password prompt (tests, scripts).
pub const PASSWORD_ENV: &str = "TRUEMATRIX_INSECURE_PASSWORD";

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Method {
    /// OAuth if the server offers the device grant, else password.
    Auto,
    /// OAuth 2.0 device authorization grant.
    Device,
    /// Legacy `/login` with a password.
    Password,
}

pub async fn login(
    account: Account,
    server: &str,
    method: Method,
    username: Option<String>,
    use_keyring: bool,
) -> Result<Session> {
    if account.has_session() {
        bail!("already logged in; run `truematrix logout` first");
    }

    // Discovery and OAuth client registration go through a throwaway,
    // store-less client: the SDK panics if a client registered on one Client
    // later gets a full session restored on that same Client.
    let probe = Client::builder()
        .server_name_or_homeserver_url(server)
        .build()
        .await
        .with_context(|| format!("could not find a homeserver for {server:?}"))?;
    let homeserver = probe.homeserver();
    eprintln!("Homeserver: {homeserver}");

    if probe.available_sliding_sync_versions().await.is_empty() {
        bail!("{homeserver} does not support sliding sync (MSC4186), which truematrix requires");
    }

    let oauth_meta = probe.oauth().server_metadata().await.ok();
    let device_endpoint = oauth_meta
        .as_ref()
        .and_then(|m| m.device_authorization_endpoint.clone());
    let method = match (method, &device_endpoint) {
        (Method::Auto, Some(_)) => Method::Device,
        (Method::Auto, None) => Method::Password,
        (Method::Device, None) => bail!("{homeserver} does not offer the OAuth 2.0 device grant"),
        (m, _) => m,
    };

    // Ask for the passphrase before creating anything on the server, so that
    // aborting here leaves no orphan device behind.
    // Leftovers from an earlier, unfinished login would be encrypted with
    // another passphrase.
    account.wipe()?;
    let passphrase = if std::env::var(crate::account::PASSPHRASE_ENV).is_err()
        && use_keyring
        && crate::keyring::available().await
    {
        let secret = crate::keyring::generate()?;
        crate::keyring::store(account.dir(), &secret, crate::keyring::Kind::Generated).await?;
        eprintln!(
            "Your local data is encrypted with a key kept in the system keyring: \
             no passphrase to type."
        );
        secret
    } else {
        if use_keyring && std::env::var(crate::account::PASSPHRASE_ENV).is_err() {
            eprintln!("(No system keyring here.)");
        }
        eprintln!("Choose a passphrase to encrypt your local data. You'll type it at every start.");
        let p = prompt_passphrase(true)?;
        // An old keyring entry for this directory would shadow it.
        if crate::keyring::kind(account.dir()).is_some() {
            let _ = crate::keyring::forget(account.dir()).await;
        }
        p
    };
    let key = SessionKey::new(&passphrase)?;
    let client = client_builder(&account, &passphrase)
        .homeserver_url(&homeserver)
        .build()
        .await
        .context("creating the local store")?;

    match method {
        Method::Device => {
            let meta = oauth_meta.expect("checked above");
            let device_endpoint = device_endpoint.expect("checked above");
            device_login(
                &probe,
                &client,
                &homeserver,
                device_endpoint,
                meta.token_endpoint,
            )
            .await?;
        }
        Method::Password => password_login(&client, username).await?,
        Method::Auto => unreachable!(),
    }

    let session = Session::from_login(client, account, key)?;
    name_device(&session.client).await;
    eprintln!(
        "Logged in as {} (device {}).",
        session.client.user_id().map(|u| u.as_str()).unwrap_or("?"),
        session
            .client
            .device_id()
            .map(|d| d.as_str())
            .unwrap_or("?"),
    );
    Ok(session)
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: Url,
    verification_uri_complete: Option<Url>,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct OAuthErrorResponse {
    error: String,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct WhoAmI {
    user_id: OwnedUserId,
    device_id: Option<OwnedDeviceId>,
}

async fn device_login(
    probe: &Client,
    client: &Client,
    homeserver: &Url,
    device_endpoint: Url,
    token_endpoint: Url,
) -> Result<()> {
    let client_uri = Url::parse(CLIENT_URI).expect("valid URL");
    let mut metadata = ClientMetadata::new(
        ApplicationType::Native,
        vec![
            // Some servers (tuwunel) refuse registrations without a redirect
            // URI, even for device-grant-only clients. A loopback URI (RFC
            // 8252) is the native-app convention, and lets us add a
            // browser-redirect login later.
            OAuthGrantType::AuthorizationCode {
                redirect_uris: vec![Url::parse(LOOPBACK_REDIRECT_URI).expect("valid URL")],
            },
            OAuthGrantType::DeviceCode,
        ],
        Localized::new(client_uri, []),
    );
    metadata.client_name = Some(Localized::new(CLIENT_NAME.to_owned(), []));
    let registration = probe
        .oauth()
        .register_client(&Raw::new(&metadata)?)
        .await
        .context("registering truematrix with the authorization server")?;
    let client_id = registration.client_id;

    // We pick the device ID and bind the token to it (MSC2967 scope).
    let device_id: OwnedDeviceId = DeviceId::new();
    let scope = format!("urn:matrix:client:api:* urn:matrix:client:device:{device_id}");

    let http = http_client()?;
    let resp = http
        .post(device_endpoint)
        .form(&[("client_id", client_id.as_str()), ("scope", scope.as_str())])
        .send()
        .await
        .context("device authorization request failed")?;
    if !resp.status().is_success() {
        bail!("device authorization refused: {}", oauth_error(resp).await);
    }
    let auth: DeviceAuthorization = resp
        .json()
        .await
        .context("invalid device authorization response")?;

    show_device_prompt(&auth);

    let tokens = poll_for_token(&http, &token_endpoint, &client_id, &auth).await?;

    // Ask the homeserver who this token belongs to.
    let whoami: WhoAmI = http
        .get(homeserver.join("_matrix/client/v3/account/whoami")?)
        .bearer_auth(&tokens.access_token)
        .send()
        .await
        .context("whoami request failed")?
        .error_for_status()
        .context("the homeserver rejected the new access token")?
        .json()
        .await
        .context("invalid whoami response")?;
    if let Some(d) = &whoami.device_id
        && *d != device_id
    {
        bail!("the server bound the token to device {d}, not the requested {device_id}");
    }

    client
        .oauth()
        .restore_session(
            OAuthSession {
                client_id,
                user: UserSession {
                    meta: SessionMeta {
                        user_id: whoami.user_id,
                        device_id,
                    },
                    tokens: SessionTokens {
                        access_token: tokens.access_token,
                        refresh_token: tokens.refresh_token,
                    },
                },
            },
            RoomLoadSettings::default(),
        )
        .await
        .context("activating the session")?;
    Ok(())
}

fn show_device_prompt(auth: &DeviceAuthorization) {
    let url = auth
        .verification_uri_complete
        .as_ref()
        .unwrap_or(&auth.verification_uri);
    eprintln!();
    eprintln!("To log in, open this URL in any browser and approve the request:");
    eprintln!();
    eprintln!("    {}", sanitize::line(url.as_str()));
    eprintln!();
    eprintln!("Code: {}", sanitize::line(&auth.user_code));
    if let Ok(qr) = qrcode::QrCode::new(url.as_str()) {
        let art = qr
            .render::<qrcode::render::unicode::Dense1x2>()
            .dark_color(qrcode::render::unicode::Dense1x2::Light)
            .light_color(qrcode::render::unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        eprintln!("\nOr scan it:\n{art}");
    }
    eprintln!("Waiting for approval (Ctrl-C to cancel)...");
}

async fn poll_for_token(
    http: &reqwest::Client,
    token_endpoint: &Url,
    client_id: &ClientId,
    auth: &DeviceAuthorization,
) -> Result<TokenResponse> {
    let deadline = Instant::now() + Duration::from_secs(auth.expires_in);
    let mut interval = Duration::from_secs(auth.interval.max(1));
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => bail!("login cancelled"),
        }
        if Instant::now() > deadline {
            bail!("the code expired before it was approved");
        }
        let resp = http
            .post(token_endpoint.clone())
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", auth.device_code.as_str()),
                ("client_id", client_id.as_str()),
            ])
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            // Network hiccup: keep polling until the deadline.
            Err(e) => {
                tracing::warn!("token poll failed: {e}");
                continue;
            }
        };
        if resp.status().is_success() {
            return resp.json().await.context("invalid token response");
        }
        let err: OAuthErrorResponse = resp.json().await.context("invalid token error response")?;
        match err.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += Duration::from_secs(5),
            "access_denied" => bail!("the login request was denied"),
            "expired_token" => bail!("the code expired before it was approved"),
            other => bail!(
                "login failed: {}{}",
                sanitize::line(other),
                err.error_description
                    .map(|d| format!(" ({})", sanitize::line(&d)))
                    .unwrap_or_default()
            ),
        }
    }
}

async fn oauth_error(resp: reqwest::Response) -> String {
    let status = resp.status();
    match resp.json::<OAuthErrorResponse>().await {
        Ok(e) => format!(
            "{status}: {}{}",
            sanitize::line(&e.error),
            e.error_description
                .map(|d| format!(" ({})", sanitize::line(&d)))
                .unwrap_or_default()
        ),
        Err(_) => status.to_string(),
    }
}

async fn password_login(client: &Client, username: Option<String>) -> Result<()> {
    let username = match username {
        Some(u) => u,
        None => {
            eprint!("Username: ");
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .context("reading username")?;
            line.trim().to_owned()
        }
    };
    if username.is_empty() {
        bail!("no username given");
    }
    let password = match std::env::var(PASSWORD_ENV) {
        Ok(p) => Zeroizing::new(p),
        Err(_) => {
            Zeroizing::new(rpassword::prompt_password("Password: ").context("reading password")?)
        }
    };
    client
        .matrix_auth()
        .login_username(&username, &password)
        .initial_device_display_name(&device_name())
        .request_refresh_token()
        .send()
        .await
        .map_err(|e| anyhow!("login failed: {e}"))?;
    Ok(())
}

/// "truematrix (hostname)", so the device is recognizable in other clients.
fn device_name() -> String {
    match std::fs::read_to_string("/etc/hostname") {
        Ok(h) if !h.trim().is_empty() => format!("truematrix ({})", h.trim()),
        _ => "truematrix".to_owned(),
    }
}

/// OAuth logins can't pass a device name; set it afterwards. Best effort.
async fn name_device(client: &Client) {
    let Some(device_id) = client.device_id().map(ToOwned::to_owned) else {
        return;
    };
    let mut req = update_device::v3::Request::new(device_id);
    req.display_name = Some(device_name());
    if let Err(e) = client.send(req).await {
        tracing::warn!("could not set the device name: {e}");
    }
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("truematrix/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("creating HTTP client")
}
