//! Non-interactive subcommands: scripting and debugging without the TUI.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::Room;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use matrix_sdk::ruma::{OwnedRoomAliasId, OwnedRoomId, OwnedRoomOrAliasId};
use matrix_sdk_ui::timeline::RoomExt;

use std::time::Duration;

use matrix_sdk::encryption::recovery::RecoveryState;
use tokio::sync::mpsc::UnboundedSender;

use crate::e2ee;
use crate::session::Session;
use crate::sync::{start_sync, stop_sync};
use crate::{render, sanitize};

pub async fn whoami(session: &Session) -> Result<()> {
    let c = &session.client;
    println!("user:       {}", c.user_id().context("no user")?);
    println!("device:     {}", c.device_id().context("no device")?);
    println!("homeserver: {}", session.homeserver);
    println!("auth:       {}", session.auth_kind());
    Ok(())
}

pub async fn logout(session: Session) -> Result<()> {
    let c = &session.client;
    let res = match c.session() {
        Some(matrix_sdk::AuthSession::OAuth(_)) => c.oauth().logout().await.map_err(|e| anyhow!(e)),
        _ => c
            .matrix_auth()
            .logout()
            .await
            .map(|_| ())
            .map_err(|e| anyhow!(e)),
    };
    if let Err(e) = &res {
        eprintln!("warning: server-side logout failed ({e}); removing local data anyway");
    }
    drop(session.client);
    session.account.wipe()?;
    if crate::keyring::kind(session.account.dir()).is_some()
        && let Err(e) = crate::keyring::forget(session.account.dir()).await
    {
        eprintln!("warning: couldn't remove the key from the system keyring ({e:#})");
    }
    eprintln!("Logged out; local session and stores removed.");
    Ok(())
}

pub async fn join(session: &Session, room: &str) -> Result<()> {
    let id: OwnedRoomOrAliasId = room
        .try_into()
        .context("expected a room ID (!...) or alias (#...)")?;
    let sync = start_sync(session).await?;
    let joined = session
        .client
        .join_room_by_id_or_alias(&id, &[])
        .await
        .context("joining room")?;
    println!("{}", joined.room_id());
    stop_sync(&sync).await;
    Ok(())
}

pub async fn rooms(session: &Session) -> Result<()> {
    let sync = start_sync(session).await?;
    let mut rows = Vec::new();
    for room in session.client.rooms() {
        let name = room
            .display_name()
            .await
            .map(|n| n.to_string())
            .unwrap_or_default();
        let encrypted = room
            .latest_encryption_state()
            .await
            .map(|s| s.is_encrypted())
            .unwrap_or(false);
        rows.push((
            format!("{:?}", room.state()).to_lowercase(),
            room.room_id().to_owned(),
            sanitize::line(&name),
            encrypted,
            room.num_unread_messages(),
        ));
    }
    if rows.is_empty() {
        eprintln!("(no rooms)");
    }
    rows.sort_by_key(|a| a.2.to_lowercase());
    for (state, id, name, enc, unread) in rows {
        println!(
            "{:<8} {} {:<40} {}{}",
            state,
            if enc { "🔒" } else { "  " },
            name,
            id,
            if unread > 0 {
                format!("  ({unread} unread)")
            } else {
                String::new()
            }
        );
    }
    stop_sync(&sync).await;
    Ok(())
}

/// Find a room by ID (`!...`), alias (`#...`) or exact display name.
async fn find_room(session: &Session, query: &str) -> Result<Room> {
    let client = &session.client;
    if query.starts_with('!') {
        let id: OwnedRoomId = query.try_into().context("invalid room ID")?;
        return client
            .get_room(&id)
            .ok_or_else(|| anyhow!("not in room {id}"));
    }
    if query.starts_with('#') {
        let alias: OwnedRoomAliasId = query.try_into().context("invalid room alias")?;
        let resp = client
            .resolve_room_alias(&alias)
            .await
            .context("resolving alias")?;
        return client
            .get_room(&resp.room_id)
            .ok_or_else(|| anyhow!("{alias} is {}, which you haven't joined", resp.room_id));
    }
    let mut matches = Vec::new();
    for room in client.joined_rooms() {
        if let Ok(name) = room.display_name().await
            && name.to_string().eq_ignore_ascii_case(query)
        {
            matches.push(room);
        }
    }
    match matches.len() {
        0 => bail!("no joined room named {query:?}"),
        1 => Ok(matches.pop().expect("one match")),
        n => bail!("{n} rooms are named {query:?}; use the room ID"),
    }
}

pub async fn send(session: &Session, room: &str, message: &str) -> Result<()> {
    let sync = start_sync(session).await?;
    let room = find_room(session, room).await?;
    let content = RoomMessageEventContent::text_markdown(message);
    let resp = room.send(content).await.context("sending message")?;
    println!("{}", resp.response.event_id);
    stop_sync(&sync).await;
    Ok(())
}

/// Print the last `history` messages of a room, then follow it.
///
/// Lines whose event later changes (edit, decryption, redaction, local echo
/// confirmed) are printed again, marked with `~`.
pub async fn tail(session: &Session, room: &str, history: u16, follow: bool) -> Result<()> {
    let sync = start_sync(session).await?;
    let room = find_room(session, room).await?;
    let timeline = room.timeline().await.context("opening timeline")?;
    // Senders' names for older messages come from the member list.
    timeline.fetch_members().await;
    if history > 0 {
        timeline
            .paginate_backwards(history)
            .await
            .context("loading history")?;
    }

    let (mut items, mut stream) = timeline.subscribe().await;
    let me = session
        .client
        .user_id()
        .context("not logged in")?
        .to_owned();
    if !follow {
        // Print once things have settled (late decryptions, edits): after
        // 2 s without changes, 15 s at most.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let quiet = tokio::time::sleep(std::time::Duration::from_secs(2));
            tokio::select! {
                diffs = stream.next() => {
                    let Some(diffs) = diffs else { break };
                    for diff in diffs {
                        diff.apply(&mut items);
                    }
                }
                _ = quiet => break,
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        for item in items.iter() {
            if let Some(ev) = item.as_event() {
                println!("  {}", render::plain_line(&render::event(ev, &me)));
            }
        }
        stop_sync(&sync).await;
        return Ok(());
    }
    let mut printed: HashMap<String, String> = HashMap::new();
    let mut print_new = |items: &matrix_sdk_ui::eyeball_im::Vector<_>| {
        for item in items.iter() {
            let item: &std::sync::Arc<matrix_sdk_ui::timeline::TimelineItem> = item;
            let Some(ev) = item.as_event() else { continue };
            let key = item.unique_id().0.clone();
            let line = render::plain_line(&render::event(ev, &me));
            match printed.get(&key) {
                None => println!("  {line}"),
                Some(old) if *old != line => println!("~ {line}"),
                Some(_) => continue,
            }
            printed.insert(key, line);
        }
    };
    print_new(&items);

    loop {
        tokio::select! {
            diffs = stream.next() => {
                let Some(diffs) = diffs else { break };
                for diff in diffs {
                    diff.apply(&mut items);
                }
                print_new(&items);
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    stop_sync(&sync).await;
    Ok(())
}

pub async fn export(
    session: &Session,
    room: &str,
    output: Option<&std::path::Path>,
    opts: crate::export::Options,
) -> Result<()> {
    let sync = start_sync(session).await?;
    let room = find_room(session, room).await?;
    let me = session
        .client
        .user_id()
        .context("not logged in")?
        .to_owned();
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let res = crate::export::export(&room, &me, &opts, |n| {
        if tty {
            eprint!("\rLoading history… {n} events");
        }
    })
    .await;
    if tty {
        eprintln!();
    }
    stop_sync(&sync).await;
    let text = res?;
    match output {
        Some(path) => {
            std::fs::write(path, &text).with_context(|| format!("writing {}", path.display()))?;
            eprintln!("Exported to {}", path.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

/// Answer the server's identity-change confirmations from the terminal.
fn terminal_auth() -> UnboundedSender<e2ee::AuthRequest> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            match req {
                e2ee::AuthRequest::Password(answer) => {
                    let pw = tokio::task::spawn_blocking(|| {
                        if let Ok(p) = std::env::var(crate::login::PASSWORD_ENV) {
                            return Some(p);
                        }
                        rpassword::prompt_password("Account password (to confirm): ").ok()
                    })
                    .await
                    .ok()
                    .flatten();
                    let _ = answer.send(pw);
                }
                e2ee::AuthRequest::Approve(url) => {
                    eprintln!("Approve this change in your browser (waiting up to 2 minutes):");
                    eprintln!("  {url}");
                }
            }
        }
    });
    tx
}

fn print_recovery_key(key: &str) {
    println!();
    println!("Your recovery key:");
    println!();
    println!("    {key}");
    println!();
    println!("Store it somewhere safe (a password manager). It's the only way to read");
    println!("your encrypted history on a new device when no other device is around.");
}

pub async fn encryption(session: &Session, action: Option<crate::EncryptionAction>) -> Result<()> {
    use crate::EncryptionAction as A;
    let sync = start_sync(session).await?;
    let client = &session.client;
    let res = async {
        match action.unwrap_or(A::Status) {
            A::Status => {
                let st = e2ee::status(client).await?;
                println!(
                    "identity:       {}",
                    if st.identity { "set up" } else { "not set up" }
                );
                println!(
                    "this device:    {}",
                    if st.device_verified {
                        "verified"
                    } else {
                        "NOT verified"
                    }
                );
                println!("recovery:       {}", e2ee::recovery_label(st.recovery));
                println!("key backup:     {}", e2ee::backup_label(st.backup));
                println!(
                    "other devices:  {}",
                    if st.other_devices {
                        "yes (can verify with them)"
                    } else {
                        "none"
                    }
                );
                if let Some(w) = st.warning() {
                    println!();
                    let hint = match (st.identity, st.device_verified) {
                        (false, _) => "run `truematrix encryption setup`",
                        (true, false) => {
                            "run `truematrix encryption recover` or `truematrix verify`"
                        }
                        _ => "run `truematrix encryption new-recovery-key`",
                    };
                    println!("{}: {hint}", w.trim_end_matches(" (C-x e)"));
                }
            }
            A::Setup => {
                let key = e2ee::setup(client, &terminal_auth()).await?;
                eprintln!("Encryption is set up; this device is verified.");
                print_recovery_key(&key);
            }
            A::Recover => {
                let key = match std::env::var("TRUEMATRIX_INSECURE_RECOVERY_KEY") {
                    Ok(k) => k,
                    Err(_) => rpassword::prompt_password("Recovery key: ")?,
                };
                e2ee::recover(client, &key).await?;
                eprintln!(
                    "This device is now verified; old messages will be decrypted from the backup."
                );
            }
            A::NewRecoveryKey => {
                let st = e2ee::status(client).await?;
                if !st.device_verified {
                    bail!("verify this device first (`encryption recover` or `verify`)");
                }
                let key = e2ee::enable_recovery(client).await?;
                print_recovery_key(&key);
            }
            A::Reset { yes } => {
                if !yes {
                    eprintln!(
                        "This creates a new encryption identity. Your contacts will see it\n\
                         changed, other devices must be verified again, and messages you\n\
                         can't already read are lost for good."
                    );
                    let answer = tokio::task::spawn_blocking(|| {
                        rpassword::prompt_password("Type \"reset\" to continue: ")
                    })
                    .await??;
                    if answer.trim() != "reset" {
                        bail!("cancelled");
                    }
                }
                let key = e2ee::reset(client, &terminal_auth()).await?;
                eprintln!("New identity created; this device is verified.");
                print_recovery_key(&key);
            }
        }
        anyhow::Ok(())
    }
    .await;
    stop_sync(&sync).await;
    res
}

/// Read one line from the terminal without blocking the runtime.
async fn read_line(prompt: &str) -> String {
    eprint!("{prompt}");
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
        s.trim().to_lowercase()
    })
    .await
    .unwrap_or_default()
}

pub async fn verify(session: &Session, wait: bool) -> Result<()> {
    let sync = start_sync(session).await?;
    let client = &session.client;
    let res = async {
        let (req, incoming) = if wait {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            e2ee::watch_incoming_requests(client, tx);
            eprintln!("Waiting for a verification request (Ctrl-C to stop)…");
            let req = tokio::select! {
                r = rx.recv() => r.context("stopped")?,
                _ = tokio::signal::ctrl_c() => bail!("stopped"),
            };
            (req, true)
        } else {
            (e2ee::request_self_verification(client).await?, false)
        };

        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let (act_tx, act_rx) = tokio::sync::mpsc::unbounded_channel();
        let driver = tokio::spawn(e2ee::run_verification(
            client.clone(),
            req,
            incoming,
            ev_tx,
            act_rx,
        ));
        let mut ok = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                e2ee::VerifyEvent::Incoming { from } => {
                    let a = read_line(&format!("{from} wants to verify. Accept? [y/N] ")).await;
                    let _ = act_tx.send(if a == "y" {
                        e2ee::VerifyAction::Accept
                    } else {
                        e2ee::VerifyAction::Decline
                    });
                }
                e2ee::VerifyEvent::Waiting(text) => eprintln!("{text}"),
                e2ee::VerifyEvent::Emojis(list) => {
                    println!("\nCompare with the other device:\n");
                    println!(
                        "  {}",
                        list.iter()
                            .map(|(s, _)| format!("{s:<10}"))
                            .collect::<String>()
                    );
                    println!(
                        "  {}\n",
                        list.iter()
                            .map(|(_, d)| format!("{d:<10}"))
                            .collect::<String>()
                    );
                    let a = read_line("Do they match? [y/N] ").await;
                    let _ = act_tx.send(if a == "y" {
                        e2ee::VerifyAction::Match
                    } else {
                        e2ee::VerifyAction::Mismatch
                    });
                }
                e2ee::VerifyEvent::Done => {
                    eprintln!("Verified.");
                    ok = true;
                }
                e2ee::VerifyEvent::Cancelled(why) => eprintln!("Verification cancelled: {why}"),
            }
        }
        let _ = driver.await;
        if !ok {
            bail!("not verified");
        }
        // After a self-verification the devices exchange secrets (signing
        // and backup keys): stay online for that, and until we see this
        // device signed.
        eprintln!("Exchanging keys…");
        let start = std::time::Instant::now();
        loop {
            let st = e2ee::status(client).await?;
            let settled = st.device_verified && st.recovery != RecoveryState::Incomplete;
            if (settled && start.elapsed() > Duration::from_secs(5))
                || start.elapsed() > Duration::from_secs(30)
            {
                eprintln!(
                    "This device: {}; recovery: {}.",
                    if st.device_verified {
                        "verified"
                    } else {
                        "NOT verified"
                    },
                    e2ee::recovery_label(st.recovery)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        anyhow::Ok(())
    }
    .await;
    stop_sync(&sync).await;
    res
}
