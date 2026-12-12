//! On-disk account state.
//!
//! ```text
//! $XDG_DATA_HOME/truematrix/        (0700)
//! ├── lock                          exclusive lock, one process per account
//! ├── session                       encrypted login session (0600)
//! └── store/                        matrix-sdk SQLite stores, encrypted
//! ```
//!
//! Everything secret is encrypted with a key derived from the passphrase the
//! user types at every start. The session file uses the SDK's own
//! `StoreCipher` (PBKDF2-SHA256 200k rounds → key-wrapping with
//! XChaCha20-Poly1305), the same code that protects the SQLite stores.
//!
//! Only one truematrix process may use an account at a time: two processes
//! syncing the same crypto store create duplicate Olm sessions (messages that
//! can't be decrypted), and racing refresh-token rotations log you out.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::authentication::oauth::OAuthSession;
use matrix_sdk_store_encryption::StoreCipher;
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

/// Format version of the session file.
const SESSION_VERSION: u32 = 1;

/// Set this to skip the passphrase prompt (tests, scripts). The passphrase is
/// then visible to anything that can read this process' environment.
pub const PASSPHRASE_ENV: &str = "TRUEMATRIX_INSECURE_PASSPHRASE";

/// How the session authenticates.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoredAuth {
    /// OAuth 2.0 (next-gen auth).
    OAuth(OAuthSession),
    /// Legacy `/login` (password).
    Matrix(MatrixSession),
}

/// Everything needed to restore a logged-in client.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredSession {
    pub homeserver: Url,
    pub auth: StoredAuth,
}

#[derive(Serialize, Deserialize)]
struct SessionFile {
    version: u32,
    /// The `StoreCipher` key, wrapped with the passphrase.
    cipher: Vec<u8>,
    /// `StoredSession`, encrypted with the cipher.
    session: Vec<u8>,
}

/// An account directory we hold the exclusive lock on.
pub struct Account {
    dir: PathBuf,
    _lock: File,
}

impl Account {
    /// The default account directory: `$XDG_DATA_HOME/truematrix`.
    pub fn default_dir() -> Result<PathBuf> {
        let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => {
                let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("$HOME is not set"))?;
                PathBuf::from(home).join(".local/share")
            }
        };
        Ok(base.join("truematrix"))
    }

    /// Create the directory if needed and take the exclusive lock.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;

        let lock_path = dir.join("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => bail!(
                "another truematrix process is using {} (only one at a time per account)",
                dir.display()
            ),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", lock_path.display()));
            }
        }

        Ok(Self {
            dir: dir.to_owned(),
            _lock: lock,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The secret that unlocks this account: from the environment, the
    /// system keyring, or typed (when the keyring holds only a remembered
    /// passphrase and can't be reached, typing it still works).
    pub async fn secret(&self) -> Result<Zeroizing<String>> {
        if let Ok(p) = std::env::var(PASSPHRASE_ENV) {
            return Ok(Zeroizing::new(p));
        }
        let Some(kind) = crate::keyring::kind(&self.dir) else {
            return prompt_passphrase(false);
        };
        match crate::keyring::get(&self.dir).await {
            Ok(Some(s)) => Ok(s),
            Ok(None) if kind == crate::keyring::Kind::Generated => bail!(
                "this account's key is missing from the system keyring. Log in again: \
                 truematrix logout, then truematrix login"
            ),
            Err(e) if kind == crate::keyring::Kind::Generated => {
                Err(crate::keyring::unreachable_error(&self.dir, &e))
            }
            Ok(None) => {
                eprintln!("The keyring no longer remembers your passphrase.");
                prompt_passphrase(false)
            }
            Err(e) => {
                eprintln!("{e:#}; type your passphrase instead.");
                prompt_passphrase(false)
            }
        }
    }

    pub fn store_dir(&self) -> PathBuf {
        self.dir.join("store")
    }

    fn session_path(&self) -> PathBuf {
        self.dir.join("session")
    }

    pub fn has_session(&self) -> bool {
        self.session_path().exists()
    }

    /// Decrypt the session file. A wrong passphrase is reported as such.
    pub fn load_session(&self, passphrase: &str) -> Result<(SessionKey, StoredSession)> {
        let path = self.session_path();
        let raw = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let file: SessionFile =
            serde_json::from_slice(&raw).context("session file is corrupted")?;
        if file.version != SESSION_VERSION {
            bail!("session file version {} is not supported", file.version);
        }
        let cipher = StoreCipher::import(passphrase, &file.cipher)
            .map_err(|_| anyhow!("wrong passphrase"))?;
        let session: StoredSession = cipher
            .decrypt_value(&file.session)
            .context("session file is corrupted")?;
        Ok((
            SessionKey {
                cipher,
                wrapped: file.cipher,
            },
            session,
        ))
    }

    /// Write the session file atomically (temp file + rename).
    pub fn save_session(&self, key: &SessionKey, session: &StoredSession) -> Result<()> {
        let file = SessionFile {
            version: SESSION_VERSION,
            cipher: key.wrapped.clone(),
            session: key
                .cipher
                .encrypt_value(session)
                .context("encrypting session")?,
        };
        let data = serde_json::to_vec(&file)?;

        let path = self.session_path();
        let tmp = self.dir.join("session.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(&data)?;
        f.sync_all()?;
        fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Remove the session and every store: after a logout, nothing in them is
    /// usable anymore (the device is gone from the server).
    pub fn wipe(&self) -> Result<()> {
        let _ = fs::remove_file(self.session_path());
        let store = self.store_dir();
        if store.exists() {
            fs::remove_dir_all(&store).with_context(|| format!("removing {}", store.display()))?;
        }
        Ok(())
    }
}

/// The unwrapped session-file key, kept in memory to re-encrypt the session
/// when tokens are refreshed without re-deriving from the passphrase.
pub struct SessionKey {
    cipher: StoreCipher,
    wrapped: Vec<u8>,
}

impl SessionKey {
    pub fn new(passphrase: &str) -> Result<Self> {
        let cipher = StoreCipher::new().context("creating session cipher")?;
        let wrapped = cipher.export(passphrase).context("wrapping session key")?;
        Ok(Self { cipher, wrapped })
    }
}

/// Ask for the passphrase on the terminal (no echo).
///
/// `confirm`: ask twice, for a new account.
pub fn prompt_passphrase(confirm: bool) -> Result<Zeroizing<String>> {
    if let Ok(p) = std::env::var(PASSPHRASE_ENV) {
        return Ok(Zeroizing::new(p));
    }
    loop {
        let first = Zeroizing::new(
            rpassword::prompt_password("Passphrase: ").context("reading passphrase")?,
        );
        if !confirm {
            return Ok(first);
        }
        if first.chars().count() < 8 {
            eprintln!("Use at least 8 characters.");
            continue;
        }
        let second = Zeroizing::new(
            rpassword::prompt_password("Repeat passphrase: ").context("reading passphrase")?,
        );
        if *first == *second {
            return Ok(first);
        }
        eprintln!("Passphrases don't match, try again.");
    }
}
