// truematrix: a terminal Matrix client.
// Copyright (C) 2026 the truematrix contributors
// SPDX-License-Identifier: GPL-3.0-or-later

mod account;
mod clipboard;
mod commands;
mod config;
mod e2ee;
mod export;
mod gui;
mod html;
mod keyring;
mod login;
mod media;
mod names;
mod render;
mod sanitize;
mod session;
mod sync;
mod tui;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use matrix_sdk::Client;

use crate::account::Account;
use crate::session::Session;

// musl's allocator is slow under contention; the SDK is very allocation-heavy.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
    name = "truematrix",
    version,
    about = "A Matrix client, in a window or in the terminal"
)]
struct Cli {
    /// Account data directory [default: $XDG_DATA_HOME/truematrix]
    #[arg(long, env = "TRUEMATRIX_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,

    /// Settings file [default: $XDG_CONFIG_HOME/truematrix/config.toml]
    #[arg(long, env = "TRUEMATRIX_CONFIG", global = true)]
    config: Option<PathBuf>,

    /// Image previews in the full-screen interface [default: auto]
    #[arg(long, env = "TRUEMATRIX_IMAGES", value_enum)]
    images: Option<tui::ImageMode>,

    /// Don't use the mouse in the interface (leaves text selection to the
    /// terminal without holding Shift).
    #[arg(long, env = "TRUEMATRIX_NO_MOUSE")]
    no_mouse: bool,

    /// Open the graphical interface (default when there's a display).
    #[arg(long, global = true, conflicts_with = "tui")]
    gui: bool,

    /// Open the terminal interface, even when there's a display.
    #[arg(long, global = true)]
    tui: bool,

    /// Without a command: open the interface.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show what a homeserver supports (spec versions, sliding sync, login methods).
    ServerInfo {
        /// Server name (example.org) or homeserver URL (https://matrix.example.org).
        server: String,
    },
    /// Log in to a homeserver.
    Login {
        /// Server name (example.org) or homeserver URL.
        server: String,
        /// Login method.
        #[arg(long, value_enum, default_value_t = login::Method::Auto)]
        method: login::Method,
        /// Username, for password login (asked if missing).
        #[arg(long)]
        user: Option<String>,
        /// Use a passphrase even if a system keyring is available.
        #[arg(long)]
        no_keyring: bool,
        /// Just log in; don't open the interface afterwards.
        #[arg(long)]
        no_open: bool,
    },
    /// Log out: delete this device on the server and all local data.
    Logout,
    /// Where the key to your local data is kept: the system keyring or a
    /// passphrase you type.
    Keyring {
        #[command(subcommand)]
        action: Option<KeyringAction>,
    },
    /// Show the settings file and what's in effect (writes a commented
    /// example when there's no file yet).
    Config,
    /// Join a room (or accept an invite).
    Join {
        /// Room ID (!...) or alias (#...).
        room: String,
    },
    /// Show the logged-in account.
    Whoami,
    /// Encryption status and setup (cross-signing, recovery key, key backup).
    Encryption {
        #[command(subcommand)]
        action: Option<EncryptionAction>,
    },
    /// Verify this device with another of your devices (emoji comparison).
    Verify {
        /// Wait for a request from another device instead of sending one.
        #[arg(long)]
        wait: bool,
    },
    /// List rooms.
    Rooms,
    /// Send a message (markdown) to a room.
    Send {
        /// Room ID (!...), alias (#...) or exact name.
        room: String,
        /// The message; markdown is converted to formatted text.
        message: String,
    },
    /// Export a room's history as markdown: "(14:32) Jane: message".
    Export {
        /// Room ID (!...), alias (#...) or exact name.
        room: String,
        /// Write to this file instead of the terminal.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Only from this day on (YYYY-MM-DD).
        #[arg(long)]
        since: Option<jiff::civil::Date>,
        /// Include room events (joins, renames…).
        #[arg(long)]
        events: bool,
    },
    /// Print a room's recent messages, then follow new ones.
    Tail {
        /// Room ID (!...), alias (#...) or exact name.
        room: String,
        /// How many past events to load first.
        #[arg(short = 'n', long, default_value_t = 20)]
        history: u16,
        /// Print the messages and exit instead of following new ones.
        #[arg(long)]
        no_follow: bool,
    },
}

#[derive(Subcommand)]
pub enum KeyringAction {
    /// Show where the key is kept (default).
    Status,
    /// Save your passphrase in the system keyring, so you don't type it.
    Remember,
    /// Remove your passphrase from the system keyring; type it again.
    Forget,
}

#[derive(Subcommand)]
pub enum EncryptionAction {
    /// Show the encryption state of the account and this device (default).
    Status,
    /// First-time setup: create the encryption identity and a recovery key.
    Setup,
    /// Verify this device and restore message history with the recovery key.
    Recover,
    /// Create a new recovery key (the old one stops working).
    NewRecoveryKey,
    /// Last resort: start over with a new identity. Old encrypted messages
    /// you can't otherwise decrypt are lost, and others see a changed identity.
    Reset {
        /// Don't ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

/// Default log filter. `RUST_LOG` overrides this. Silenced, because they're
/// expected and shown to the user in a better way anyway:
/// - every non-2xx response (e.g. 404 while secret storage isn't set up);
/// - undecryptable messages (the timeline says why);
/// - rooms whose version we haven't learned yet, latest-event bookkeeping;
/// - "own device might have been deleted": a new device looking itself up
///   before its keys reach the server; "no avatar changes": bookkeeping.
const DEFAULT_LOG_FILTER: &str = "warn,matrix_sdk::http_client=off,\
    matrix_sdk_crypto::machine=error,matrix_sdk::event_cache=error,\
    matrix_sdk_base::room::room_info=error,matrix_sdk::latest_events=off,\
    matrix_sdk_crypto::identities::manager=error,matrix_sdk_ui::timeline::tasks=error";

fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| DEFAULT_LOG_FILTER.into())
}

/// Log to `truematrix.log` in the account dir (the TUI owns the screen).
/// Replaced at each start; private to the user like the rest of the dir.
async fn keyring_command(account: &Account, action: KeyringAction) -> Result<()> {
    use keyring::Kind;
    let kind = keyring::kind(account.dir());
    match action {
        KeyringAction::Status => {
            println!(
                "{}",
                match kind {
                    Some(Kind::Generated) =>
                        "key: generated, kept in the system keyring (there is no passphrase)",
                    Some(Kind::Passphrase) =>
                        "key: your passphrase, remembered by the system keyring",
                    None => "key: your passphrase, typed at every start",
                }
            );
            let reachable = keyring::available().await;
            println!(
                "system keyring: {}",
                if reachable {
                    "available"
                } else {
                    "not available here"
                }
            );
            Ok(())
        }
        KeyringAction::Remember => {
            if kind.is_some() {
                anyhow::bail!("the system keyring already holds this account's key");
            }
            if !account.has_session() {
                anyhow::bail!("not logged in");
            }
            if !keyring::available().await {
                anyhow::bail!("no system keyring is available here");
            }
            let passphrase = account::prompt_passphrase(false)?;
            // Check it before saving it.
            account.load_session(&passphrase)?;
            keyring::store(account.dir(), &passphrase, Kind::Passphrase).await?;
            eprintln!("Saved: truematrix won't ask for your passphrase anymore.");
            Ok(())
        }
        KeyringAction::Forget => match kind {
            None => anyhow::bail!("the system keyring doesn't hold this account's key"),
            Some(Kind::Generated) => anyhow::bail!(
                "this account's key was generated and only the keyring has it; there is \
                 no passphrase to fall back to. To use one: truematrix logout, then \
                 truematrix login --no-keyring"
            ),
            Some(Kind::Passphrase) => {
                keyring::forget(account.dir()).await?;
                eprintln!("Removed: you'll type your passphrase at every start again.");
                Ok(())
            }
        },
    }
}

/// Ask for one line on the terminal.
fn prompt_line(prompt: &str) -> Result<String> {
    use std::io::Write;
    loop {
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            anyhow::bail!("no input");
        }
        let line = line.trim();
        if !line.is_empty() {
            return Ok(line.to_owned());
        }
    }
}

fn log_to_file(dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join("truematrix.log");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file))
        .init();
    Ok(path)
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    // Logging in continues into the interface: log to the file then.
    let opens_tui = matches!(cli.command, Some(Command::Login { no_open: false, .. }));
    if cli.command.is_some() && !opens_tui {
        // On the terminal, only our own warnings: the SDK's internals would
        // bury the one error line that matters (RUST_LOG shows them).
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "off,truematrix=warn".into());
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }

    let code = match run(cli).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    };
    // Exit right here instead of returning: dropping the tokio runtime
    // cancels the SDK's in-flight background store tasks, which then panic.
    // Everything that must be persisted has been awaited by now.
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<()> {
    let config_path = cli.config.clone().or_else(config::default_path);
    config::load(config_path.as_deref())?;
    let settings = config::get();
    let data_dir = match cli.data_dir.clone().or_else(|| settings.data_dir.clone()) {
        Some(d) => d,
        None => Account::default_dir()?,
    };
    let tui_opts = tui::Options {
        images: cli
            .images
            .or(settings.images)
            .unwrap_or(tui::ImageMode::Auto),
        mouse: !cli.no_mouse && settings.mouse.unwrap_or(true),
    };
    let interface = if cli.gui {
        config::Interface::Gui
    } else if cli.tui {
        config::Interface::Tui
    } else {
        std::env::var("TRUEMATRIX_INTERFACE")
            .ok()
            .and_then(|v| clap::ValueEnum::from_str(&v, true).ok())
            .or(settings.interface)
            .unwrap_or_default()
    }
    .resolve();
    let open = |session: Session| interface_run(session, interface, tui_opts);
    let keyring_default = settings.keyring.unwrap_or(true);

    let Some(command) = cli.command else {
        let account = Account::open(&data_dir)?;
        log_to_file(&data_dir)?;
        if !account.has_session() {
            if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                anyhow::bail!("not logged in yet: run `truematrix login <server>` in a terminal");
            }
            // First run: log in, then straight into the interface.
            println!("Welcome to truematrix. Let's log in.");
            let server = prompt_line("Homeserver (for example matrix.org): ")?;
            let session =
                login::login(account, &server, login::Method::Auto, None, keyring_default).await?;
            return open(session).await;
        }
        let passphrase = account.secret().await?;
        let session = Session::restore(account, &passphrase).await?;
        drop(passphrase);
        return open(session).await;
    };

    match command {
        Command::ServerInfo { server } => server_info(&server).await,
        Command::Login {
            server,
            method,
            user,
            no_keyring,
            no_open,
        } => {
            let account = Account::open(&data_dir)?;
            if !no_open {
                log_to_file(&data_dir)?;
            }
            let session = login::login(
                account,
                &server,
                method,
                user,
                !no_keyring && keyring_default,
            )
            .await?;
            let tui = interface == config::Interface::Tui;
            if no_open || (tui && !std::io::IsTerminal::is_terminal(&std::io::stdout())) {
                return Ok(());
            }
            open(session).await
        }
        Command::Config => {
            let Some(path) = config_path else {
                anyhow::bail!("no settings file location ($HOME isn't set; use --config)");
            };
            if config::write_example(&path)? {
                println!("Wrote an example (all commented out): {}", path.display());
            } else {
                println!("Settings file: {}", path.display());
            }
            println!();
            println!("In effect:");
            println!("  data-dir   {}", data_dir.display());
            println!(
                "  images     {}",
                format!("{:?}", tui_opts.images).to_lowercase()
            );
            println!("  mouse      {}", tui_opts.mouse);
            println!("  interface  {}", format!("{interface:?}").to_lowercase());
            println!("  downloads  {}", media::downloads_dir().display());
            println!("  keyring    {}", keyring_default);
            Ok(())
        }
        Command::Keyring { action } => {
            let account = Account::open(&data_dir)?;
            keyring_command(&account, action.unwrap_or(KeyringAction::Status)).await
        }
        Command::Logout => {
            let account = Account::open(&data_dir)?;
            let passphrase = account.secret().await?;
            // Checks the passphrase before anything is removed.
            account.load_session(&passphrase)?;
            match Session::restore(account, &passphrase).await {
                Ok(session) => commands::logout(session).await,
                Err(e) => {
                    // Local data that can't be opened (damaged): remove it
                    // anyway, or there'd be no way to log in again.
                    let account = Account::open(&data_dir)?;
                    eprintln!("warning: {e:#}");
                    account.wipe()?;
                    if keyring::kind(account.dir()).is_some() {
                        let _ = keyring::forget(account.dir()).await;
                    }
                    eprintln!(
                        "Local data removed. This device couldn't sign out on the server: \
                         remove it from another client (it's listed with your devices)."
                    );
                    Ok(())
                }
            }
        }
        command => {
            let account = Account::open(&data_dir)?;
            let passphrase = account.secret().await?;
            let session = Session::restore(account, &passphrase).await?;
            drop(passphrase);
            match command {
                Command::Whoami => commands::whoami(&session).await,
                Command::Encryption { action } => commands::encryption(&session, action).await,
                Command::Verify { wait } => commands::verify(&session, wait).await,
                Command::Rooms => commands::rooms(&session).await,
                Command::Join { room } => commands::join(&session, &room).await,
                Command::Send { room, message } => commands::send(&session, &room, &message).await,
                Command::Tail {
                    room,
                    history,
                    no_follow,
                } => commands::tail(&session, &room, history, !no_follow).await,
                Command::Export {
                    room,
                    output,
                    since,
                    events,
                } => {
                    commands::export(
                        &session,
                        &room,
                        output.as_deref(),
                        export::Options { since, events },
                    )
                    .await
                }
                Command::ServerInfo { .. }
                | Command::Login { .. }
                | Command::Keyring { .. }
                | Command::Config
                | Command::Logout => {
                    unreachable!()
                }
            }
        }
    }
}

async fn interface_run(
    session: Session,
    interface: config::Interface,
    opts: tui::Options,
) -> Result<()> {
    match interface {
        config::Interface::Gui => gui::run(session, opts).await,
        _ => tui::run(session, opts).await,
    }
}

async fn server_info(server: &str) -> Result<()> {
    let client = Client::builder()
        .server_name_or_homeserver_url(server)
        .build()
        .await
        .with_context(|| format!("could not discover a homeserver for {server:?}"))?;

    println!("homeserver:    {}", client.homeserver());

    let versions = client
        .server_versions()
        .await
        .context("GET /_matrix/client/versions failed")?;
    let versions: Vec<String> = versions.iter().map(|v| format!("{v:?}")).collect();
    println!("spec versions: {}", versions.join(", "));

    let sliding = client.available_sliding_sync_versions().await;
    if sliding.is_empty() {
        println!("sliding sync:  NOT available (truematrix requires it)");
    } else {
        println!("sliding sync:  {sliding:?}");
    }

    match client.oauth().server_metadata().await {
        Ok(meta) => {
            println!("oauth 2.0:     yes (issuer {})", meta.issuer);
            println!(
                "device grant:  {}",
                if meta.device_authorization_endpoint.is_some() {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        Err(e) => println!("oauth 2.0:     no ({e})"),
    }

    match client.matrix_auth().get_login_types().await {
        Ok(resp) => {
            let flows: Vec<&str> = resp.flows.iter().map(|f| f.login_type()).collect();
            println!("legacy login:  {}", flows.join(", "));
        }
        Err(e) => println!("legacy login:  unavailable ({e})"),
    }

    Ok(())
}
