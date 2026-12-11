// truematrix: a terminal Matrix client.
// Copyright (C) 2026 the truematrix contributors
// SPDX-License-Identifier: GPL-3.0-or-later

mod account;
mod commands;
mod login;
mod sanitize;
mod session;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use matrix_sdk::Client;

use crate::account::{Account, prompt_passphrase};
use crate::session::Session;

// musl's allocator is slow under contention; the SDK is very allocation-heavy.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "truematrix", version, about = "A terminal Matrix client")]
struct Cli {
    /// Account data directory [default: $XDG_DATA_HOME/truematrix]
    #[arg(long, env = "TRUEMATRIX_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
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
    },
    /// Log out: delete this device on the server and all local data.
    Logout,
    /// Join a room (or accept an invite).
    Join {
        /// Room ID (!...) or alias (#...).
        room: String,
    },
    /// Show the logged-in account.
    Whoami,
    /// List rooms.
    Rooms,
    /// Send a message (markdown) to a room.
    Send {
        /// Room ID (!...), alias (#...) or exact name.
        room: String,
        /// The message; markdown is converted to formatted text.
        message: String,
    },
    /// Print a room's recent messages, then follow new ones.
    Tail {
        /// Room ID (!...), alias (#...) or exact name.
        room: String,
        /// How many past events to load first.
        #[arg(short = 'n', long, default_value_t = 20)]
        history: u16,
    },
}

/// Default log filter. The SDK logs every non-2xx response at ERROR level,
/// including expected ones (e.g. 404 when secret storage isn't set up yet);
/// real failures reach us as errors anyway. `RUST_LOG` overrides this.
const DEFAULT_LOG_FILTER: &str = "warn,matrix_sdk::http_client=off";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| DEFAULT_LOG_FILTER.into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let code = match run(Cli::parse()).await {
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
    let data_dir = match cli.data_dir {
        Some(d) => d,
        None => Account::default_dir()?,
    };

    match cli.command {
        Command::ServerInfo { server } => server_info(&server).await,
        Command::Login {
            server,
            method,
            user,
        } => {
            let account = Account::open(&data_dir)?;
            login::login(account, &server, method, user)
                .await
                .map(|_| ())
        }
        command => {
            let account = Account::open(&data_dir)?;
            let passphrase = prompt_passphrase(false)?;
            let session = Session::restore(account, &passphrase).await?;
            drop(passphrase);
            match command {
                Command::Logout => commands::logout(session).await,
                Command::Whoami => commands::whoami(&session).await,
                Command::Rooms => commands::rooms(&session).await,
                Command::Join { room } => commands::join(&session, &room).await,
                Command::Send { room, message } => commands::send(&session, &room, &message).await,
                Command::Tail { room, history } => commands::tail(&session, &room, history).await,
                Command::ServerInfo { .. } | Command::Login { .. } => unreachable!(),
            }
        }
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
