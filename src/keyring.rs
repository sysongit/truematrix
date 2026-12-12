//! The account's secret in the system keyring (Secret Service over D-Bus:
//! GNOME Keyring, KWallet, KeePassXC…), so there's no passphrase to type.
//!
//! The secret is the same string a typed passphrase would be: it unlocks the
//! session file and the SQLite stores. Two kinds:
//! - generated at login (random, 256 bits): only the keyring knows it;
//! - a passphrase the user chose and asked to remember: typing it still
//!   works when the keyring can't be reached (over SSH, say).
//!
//! A small marker file in the account directory records which, so a missing
//! keyring can be told apart from an account that never used one.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use zeroize::Zeroizing;

/// Name of the marker file in the account directory.
const MARKER: &str = "keyring";
/// Unlocking can show a desktop prompt; don't wait on it forever.
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Random, made by truematrix; no passphrase exists.
    Generated,
    /// The user's own passphrase, remembered.
    Passphrase,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Generated => "generated",
            Kind::Passphrase => "passphrase",
        }
    }
}

/// What the marker says about this account (None: keyring not used).
pub fn kind(dir: &Path) -> Option<Kind> {
    match std::fs::read_to_string(dir.join(MARKER)).ok()?.trim() {
        "generated" => Some(Kind::Generated),
        "passphrase" => Some(Kind::Passphrase),
        _ => None,
    }
}

/// Entries are per account directory (absolute, so `--data-dir` spelled
/// differently still finds it).
fn attributes(dir: &Path) -> HashMap<&'static str, String> {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    HashMap::from([
        ("application", "truematrix".to_owned()),
        ("account-dir", dir.display().to_string()),
    ])
}

async fn connect() -> Result<oo7::Keyring> {
    let keyring = tokio::time::timeout(TIMEOUT, oo7::Keyring::new())
        .await
        .map_err(|_| anyhow!("the system keyring didn't answer"))?
        .map_err(|e| anyhow!("no system keyring reachable ({e})"))?;
    tokio::time::timeout(TIMEOUT, keyring.unlock())
        .await
        .map_err(|_| anyhow!("the system keyring stayed locked"))?
        .map_err(|e| anyhow!("couldn't unlock the system keyring ({e})"))?;
    Ok(keyring)
}

/// Whether a keyring can be used here (D-Bus session with a Secret Service).
pub async fn available() -> bool {
    match connect().await {
        Ok(_) => true,
        Err(e) => {
            tracing::info!("keyring: {e:#}");
            false
        }
    }
}

/// The account's secret, if the keyring has it.
pub async fn get(dir: &Path) -> Result<Option<Zeroizing<String>>> {
    let keyring = connect().await?;
    let attrs = attributes(dir);
    let attrs: HashMap<&str, &str> = attrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let items = keyring
        .search_items(&attrs)
        .await
        .context("searching the keyring")?;
    let Some(item) = items.first() else {
        return Ok(None);
    };
    let secret = item.secret().await.context("reading from the keyring")?;
    let text = std::str::from_utf8(&secret).context("keyring entry isn't text")?;
    Ok(Some(Zeroizing::new(text.to_owned())))
}

/// Save the account's secret (replacing any earlier one) and the marker.
pub async fn store(dir: &Path, secret: &str, kind: Kind) -> Result<()> {
    let keyring = connect().await?;
    let mut attrs = attributes(dir);
    attrs.insert("kind", kind.as_str().to_owned());
    let lookup: HashMap<&str, &str> = attrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // Replace whatever was there (`kind` may differ, so delete by account).
    delete_items(&keyring, dir).await?;
    keyring
        .create_item(
            &format!("truematrix ({})", dir.display()),
            &lookup,
            secret.as_bytes(),
            true,
        )
        .await
        .context("saving to the keyring")?;
    write_marker(dir, Some(kind))
}

/// Remove the marker, and the account's secret from the keyring.
pub async fn forget(dir: &Path) -> Result<()> {
    write_marker(dir, None)?;
    let keyring = connect().await?;
    delete_items(&keyring, dir).await
}

async fn delete_items(keyring: &oo7::Keyring, dir: &Path) -> Result<()> {
    let attrs = attributes(dir);
    let attrs: HashMap<&str, &str> = attrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    keyring
        .delete(&attrs)
        .await
        .context("removing from the keyring")
}

fn write_marker(dir: &Path, kind: Option<Kind>) -> Result<()> {
    let path = dir.join(MARKER);
    match kind {
        Some(k) => std::fs::write(&path, k.as_str()),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
    .with_context(|| format!("writing {}", path.display()))
}

/// A new random secret: 256 bits, hex.
pub fn generate() -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|e| anyhow!("no randomness: {e}"))?;
    let mut s = Zeroizing::new(String::with_capacity(64));
    for b in bytes.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    Ok(s)
}

/// Explain why a generated-key account can't start without the keyring.
pub fn unreachable_error(dir: &Path, why: &anyhow::Error) -> anyhow::Error {
    anyhow!(
        "this account's key is kept in the system keyring, which isn't available here: {why:#}.\n\
         Run truematrix from your desktop session, or log in again in {} with a passphrase \
         (truematrix logout, then truematrix login --no-keyring)",
        dir.display()
    )
}
