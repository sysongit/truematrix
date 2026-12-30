//! Acting on messages (select, reply, edit, react, delete) and rooms
//! (invite, DM, create, leave).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use matrix_sdk::RoomState;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::ruma::api::client::room::create_room;
use matrix_sdk::ruma::events::InitialStateEvent;
use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
use matrix_sdk::ruma::events::room::message::{
    MessageType, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
};
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedUserId};
use matrix_sdk_ui::timeline::{AttachmentConfig, EventTimelineItem, Timeline, TimelineEventItemId};

use super::app::{App, Level, Msg};
use super::modal::{Modal, Purpose};
use std::path::PathBuf;

use crate::{media, names, render};

/// What Enter does with the composer text.
#[derive(Clone, Default)]
pub enum Compose {
    #[default]
    New,
    Reply {
        event_id: OwnedEventId,
        /// "sender: first line", for the hint above the composer.
        preview: String,
    },
    Edit {
        item: TimelineEventItemId,
    },
}

/// Something that needs a y/n first.
pub enum Confirm {
    Delete(TimelineEventItemId),
    Leave(OwnedRoomId),
    /// Open a downloaded file of a type that might run code.
    Open(PathBuf),
}

/// Shortcodes for the reaction prompt; anything else is sent as typed.
const SHORTCODES: &[(&str, &str)] = &[
    ("+1", "👍"),
    ("thumbsup", "👍"),
    ("-1", "👎"),
    ("thumbsdown", "👎"),
    ("heart", "❤️"),
    ("joy", "😂"),
    ("laughing", "😆"),
    ("smile", "😄"),
    ("tada", "🎉"),
    ("eyes", "👀"),
    ("fire", "🔥"),
    ("rocket", "🚀"),
    ("thinking", "🤔"),
    ("pray", "🙏"),
    ("ok", "👌"),
    ("cry", "😢"),
    ("check", "✅"),
    ("x", "❌"),
    ("100", "💯"),
    ("wave", "👋"),
];

pub fn reaction_key(input: &str) -> String {
    let t = input.trim();
    let code = t.trim_matches(':');
    SHORTCODES
        .iter()
        .find(|(name, _)| *name == code)
        .map(|(_, e)| (*e).to_owned())
        .unwrap_or_else(|| t.to_owned())
}

/// Markdown text without a relation (for replies and edits).
fn text(body: &str) -> RoomMessageEventContentWithoutRelation {
    RoomMessageEventContentWithoutRelation::new(MessageType::text_markdown(body))
}

impl App {
    fn timeline(&self) -> Option<Arc<Timeline>> {
        self.view()?.timeline.clone()
    }

    /// The selected message, if any.
    pub fn selected_event(&self) -> Option<EventTimelineItem> {
        let v = self.view()?;
        let uid = v.selected.as_ref()?;
        v.items
            .iter()
            .find(|i| &i.unique_id().0 == uid)
            .and_then(|i| i.as_event().cloned())
    }

    /// Move the message selection; `up` toward older. Starting a selection
    /// picks the newest message.
    pub fn move_selection(&mut self, up: bool) {
        let Some(v) = self.view_mut() else {
            return;
        };
        let events: Vec<String> = v
            .items
            .iter()
            .filter(|i| i.as_event().is_some())
            .map(|i| i.unique_id().0.clone())
            .collect();
        if events.is_empty() {
            return;
        }
        let pos = v
            .selected
            .as_ref()
            .and_then(|s| events.iter().position(|e| e == s));
        v.selected = match (pos, up) {
            (None, _) => events.last().cloned(),
            (Some(0), true) => events.first().cloned(),
            (Some(p), true) => Some(events[p - 1].clone()),
            // Past the newest message: back to typing.
            (Some(p), false) if p + 1 >= events.len() => None,
            (Some(p), false) => Some(events[p + 1].clone()),
        };
        if v.selected.is_none() {
            v.scroll = 0;
        }
    }

    pub fn selecting(&self) -> bool {
        self.selected
            .as_ref()
            .and(self.view())
            .is_some_and(|v| v.selected.is_some())
    }

    fn clear_selection(&mut self) {
        if let Some(v) = self.view_mut() {
            v.selected = None;
        }
    }

    /// Keys while a message is selected. Returns whether the key was used;
    /// anything else ends the selection and is handled normally.
    pub fn on_selection_key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(true),
            KeyCode::Char('p') if ctrl || alt => self.move_selection(true),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(false),
            KeyCode::Char('n') if ctrl || alt => self.move_selection(false),
            KeyCode::Esc | KeyCode::Char('q') => self.clear_selection(),
            KeyCode::Char('g') if ctrl => self.clear_selection(),
            KeyCode::Char('r') | KeyCode::Enter => self.start_reply(),
            KeyCode::Char('e') => self.start_edit(),
            KeyCode::Char('d') => self.ask_delete(),
            KeyCode::Char('+') => self.react_selected(crate::config::reaction()),
            KeyCode::Char('a') => {
                if let Some(ev) = self.selected_event() {
                    self.modal = Some(Modal::Input {
                        purpose: Purpose::React(ev.identifier()),
                        text: String::new(),
                    });
                }
            }
            KeyCode::Char('i') => self.show_details(),
            KeyCode::Char('c') | KeyCode::Char('y') => self.copy_selected(),
            KeyCode::Char('v') => self.view_image(),
            KeyCode::Char('w') if alt => self.copy_selected(),
            KeyCode::Char('s') => self.save_attachment(),
            KeyCode::Char('t') => self.thread_selected(),
            KeyCode::Char('n') if !ctrl && !alt => {
                if let Some(ev) = self.selected_event() {
                    let user = ev.sender().to_owned();
                    let text = crate::names::user(&user).unwrap_or_default();
                    self.modal = Some(Modal::Input {
                        purpose: Purpose::Nick(user),
                        text,
                    });
                }
            }
            KeyCode::Char('o') => self.open_attachment(),
            _ => {
                self.clear_selection();
                return false;
            }
        }
        true
    }

    pub fn start_reply(&mut self) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        let (Some(event_id), true) = (ev.event_id(), ev.can_be_replied_to()) else {
            self.error("Can't reply to this message");
            return;
        };
        let me = self.own_user.clone();
        let r = render::event(&ev, &me);
        let first = r.body.lines().next().unwrap_or("").to_owned();
        self.compose = Compose::Reply {
            event_id: event_id.to_owned(),
            preview: format!("{}: {first}", r.sender),
        };
        self.clear_selection();
    }

    fn start_edit(&mut self) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        if !ev.is_own() || !ev.is_editable() {
            self.error("Only your own text messages can be edited");
            return;
        }
        let body = ev
            .content()
            .as_message()
            .map(|m| m.body().to_owned())
            .unwrap_or_default();
        self.composer.set_text(&body);
        self.compose = Compose::Edit {
            item: ev.identifier(),
        };
        self.clear_selection();
    }

    fn ask_delete(&mut self) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        let me = self.own_user.clone();
        let r = render::event(&ev, &me);
        let whose = if ev.is_own() {
            "your message".to_owned()
        } else {
            format!("{}'s message", r.sender)
        };
        self.modal = Some(Modal::Confirm {
            text: format!("Delete {whose}? It's removed for everyone. [y/n]"),
            action: Confirm::Delete(ev.identifier()),
        });
    }

    pub fn react_selected(&mut self, key: &str) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        self.react(ev.identifier(), key);
    }

    pub fn react(&mut self, item: TimelineEventItemId, key: &str) {
        let Some(tl) = self.timeline() else { return };
        let key = reaction_key(key);
        if key.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(e) = tl.toggle_reaction(&item, &key).await {
                let _ = tx.send(Msg::Status(Level::Error, format!("reacting: {e}")));
            }
        });
    }

    pub fn confirmed(&mut self, action: Confirm) {
        match action {
            Confirm::Delete(item) => {
                let Some(tl) = self.timeline() else { return };
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = tl.redact(&item, None).await {
                        let _ = tx.send(Msg::Status(Level::Error, format!("deleting: {e}")));
                    }
                });
                self.clear_selection();
            }
            Confirm::Leave(id) => self.leave_room(id),
            Confirm::Open(path) => {
                if let Err(e) = media::open_with_default_app(&path) {
                    self.error(format!("{e:#}"));
                }
            }
        }
    }

    /// `t`: open the selected message's thread, or start one from it.
    fn thread_selected(&mut self) {
        if self.thread.is_some() {
            self.error("Already in a thread (C-g goes back to the room)");
            return;
        }
        let Some(ev) = self.selected_event() else {
            return;
        };
        let root = ev
            .content()
            .as_msglike()
            .and_then(|m| m.thread_root.clone())
            .or_else(|| ev.event_id().map(ToOwned::to_owned));
        match root {
            Some(root) => self.open_thread(root),
            None => self.error("This message isn't sent yet"),
        }
    }

    // ---- your own names ----

    /// `/nick @user:server [name]`.
    pub fn nick(&mut self, arg: &str) {
        let (user, name) = match arg.split_once(char::is_whitespace) {
            Some((u, n)) => (u, n.trim()),
            None => (arg, ""),
        };
        let Some(user) = self.parse_user(
            user,
            "Usage: /nick @user:server [name] (or n on a selected message)",
        ) else {
            return;
        };
        self.set_name(names::Target::User(user), name);
    }

    /// `/label [name]`: for the room on screen.
    /// `/export`: the room's whole history as markdown, in the downloads
    /// folder.
    pub fn export_room(&mut self) {
        let Some(room) = self.selected.clone().and_then(|r| self.client.get_room(&r)) else {
            self.error("No room selected");
            return;
        };
        let (tx, me) = (self.tx.clone(), self.own_user.clone());
        self.info("Exporting…");
        tokio::spawn(async move {
            let progress = {
                let tx = tx.clone();
                move |n: usize| {
                    let _ = tx.send(Msg::Status(
                        Level::Info,
                        format!("Exporting… {n} events loaded"),
                    ));
                }
            };
            let opts = crate::export::Options {
                since: None,
                events: false,
            };
            let res = async {
                let text = crate::export::export(&room, &me, &opts, progress).await?;
                let name = crate::export::file_name(&super::app::display_room_name(&room));
                tokio::task::spawn_blocking(move || {
                    media::write_new(&media::downloads_dir(), &name, text.as_bytes())
                })
                .await?
            }
            .await;
            let _ = tx.send(match res {
                Ok(path) => Msg::Status(Level::Info, format!("Exported to {}", path.display())),
                Err(e) => Msg::Status(Level::Error, format!("export: {e:#}")),
            });
        });
    }

    pub fn label(&mut self, name: &str) {
        let Some(room) = self.selected.clone() else {
            self.error("No room selected");
            return;
        };
        self.set_name(names::Target::Room(room), name);
    }

    pub fn set_name(&mut self, target: names::Target, name: &str) {
        let (client, tx) = (self.client.clone(), self.tx.clone());
        let name = Some(name.to_owned()).filter(|n| !n.trim().is_empty());
        let done = if name.is_some() {
            "Name saved"
        } else {
            "Name removed"
        };
        tokio::spawn(async move {
            let _ = tx.send(match names::set(&client, target, name).await {
                Ok(()) => Msg::Status(Level::Info, done.into()),
                Err(e) => Msg::Status(Level::Error, format!("{e:#}")),
            });
        });
    }

    // ---- attachments ----

    /// The attachment of the selected message.
    fn selected_attachment(&mut self) -> Option<(MessageType, String)> {
        let ev = self.selected_event()?;
        let msg = ev.content().as_message()?.msgtype().clone();
        match media::info(&msg) {
            Some(info) => Some((msg, info.name)),
            None => {
                self.error("This message has no attachment");
                None
            }
        }
    }

    /// `v`: show the selected image full screen in cacaview.
    fn view_image(&mut self) {
        let Some((msg, name)) = self.selected_attachment() else {
            return;
        };
        if !matches!(msg, MessageType::Image(_)) {
            self.error("Not an image");
            return;
        }
        if self.gui {
            let (client, tx) = (self.client.clone(), self.tx.clone());
            self.info(format!("Downloading {name}…"));
            tokio::spawn(async move {
                let res = async {
                    let data = media::download(&client, &msg).await?;
                    tokio::task::spawn_blocking(move || {
                        let img = media::decode_image(&data)?;
                        crate::gui::paint::pixmap_from_image(&img, 4096, 4096)
                    })
                    .await?
                }
                .await;
                let _ = tx.send(match res {
                    Ok(p) => Msg::Lightbox(Arc::new(p)),
                    Err(e) => Msg::Status(Level::Error, format!("viewing: {e:#}")),
                });
            });
            return;
        }
        if !super::caca::has("cacaview") {
            self.error("cacaview isn't installed (it comes with libcaca)");
            return;
        }
        let (client, tx) = (self.client.clone(), self.tx.clone());
        self.info(format!("Downloading {name}…"));
        tokio::spawn(async move {
            let res = async {
                let data = media::download(&client, &msg).await?;
                tokio::task::spawn_blocking(move || {
                    let img = media::decode_image(&data)?;
                    super::caca::write_bmp(&img)
                })
                .await?
            }
            .await;
            let _ = tx.send(match res {
                Ok(file) => Msg::ViewImage(file),
                Err(e) => Msg::Status(Level::Error, format!("viewing: {e:#}")),
            });
        });
    }

    /// `s`: save the attachment to the downloads directory.
    fn save_attachment(&mut self) {
        let Some((msg, name)) = self.selected_attachment() else {
            return;
        };
        let (client, tx) = (self.client.clone(), self.tx.clone());
        self.info(format!("Downloading {name}…"));
        tokio::spawn(async move {
            let res = async {
                let data = media::download(&client, &msg).await?;
                let dir = media::downloads_dir();
                tokio::task::spawn_blocking(move || media::write_new(&dir, &name, &data)).await?
            }
            .await;
            let _ = tx.send(match res {
                Ok(path) => Msg::Status(Level::Info, format!("Saved {}", path.display())),
                Err(e) => Msg::Status(Level::Error, format!("saving: {e:#}")),
            });
        });
    }

    /// `o`: open the attachment with the default application.
    fn open_attachment(&mut self) {
        let Some((msg, name)) = self.selected_attachment() else {
            return;
        };
        let (client, tx) = (self.client.clone(), self.tx.clone());
        self.info(format!("Downloading {name}…"));
        tokio::spawn(async move {
            let res = async {
                let data = media::download(&client, &msg).await?;
                tokio::task::spawn_blocking(move || {
                    let dir = media::prepare_open_dir()?;
                    media::write_new(&dir, &name, &data)
                })
                .await?
            }
            .await;
            let _ = tx.send(match res {
                Ok(path) => Msg::OpenFile(path),
                Err(e) => Msg::Status(Level::Error, format!("opening: {e:#}")),
            });
        });
    }

    /// A downloaded file is ready to open.
    pub fn on_open_file(&mut self, path: PathBuf) {
        if media::opens_without_asking(&path) {
            self.status = None;
            if let Err(e) = media::open_with_default_app(&path) {
                self.error(format!("{e:#}"));
            }
        } else {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.status = None;
            self.modal = Some(Modal::Confirm {
                text: format!(
                    "Open {name} with its default application? Files like this \
                     can run programs: only open it if you trust the sender. [y/n]"
                ),
                action: Confirm::Open(path),
            });
        }
    }

    /// `/upload path`: send a file (as a reply, when replying).
    pub fn upload(&mut self, arg: &str) {
        if arg.is_empty() {
            self.error("Usage: /upload <path>");
            return;
        }
        let path = media::expand_tilde(arg);
        let size = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            Ok(_) => return self.error(format!("{} is not a file", path.display())),
            Err(e) => return self.error(format!("{}: {e}", path.display())),
        };
        let Some(tl) = self.timeline() else { return };
        let mut config = AttachmentConfig::default();
        if let Compose::Reply { event_id, .. } = std::mem::replace(&mut self.compose, Compose::New)
        {
            config.in_reply_to = Some(event_id);
        }
        let mime = media::guess_mime(&path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tx = self.tx.clone();
        self.info(format!("Sending {name}…"));
        tokio::spawn(async move {
            // Images: dimensions and a thumbnail, when we can decode them.
            let mut dims = None;
            if mime.type_() == mime::IMAGE {
                let p = path.clone();
                let details =
                    tokio::task::spawn_blocking(move || media::image_details(&std::fs::read(p)?))
                        .await;
                match details {
                    Ok(Ok((d, thumb))) => {
                        dims = Some(d);
                        config.thumbnail = thumb;
                    }
                    Ok(Err(e)) => tracing::info!("not describing the image: {e:#}"),
                    Err(e) => tracing::info!("not describing the image: {e}"),
                }
            }
            config.info = Some(media::attachment_info(&mime, size, dims));
            let res = tl.send_attachment(path, mime, config).await;
            let _ = tx.send(match res {
                Ok(()) => Msg::Status(Level::Info, format!("Sent {name}")),
                Err(e) => Msg::Status(Level::Error, format!("sending {name}: {e}")),
            });
        });
    }

    /// Copy the selected message's text (spoilers included, unformatted).
    fn copy_selected(&mut self) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        let r = render::event(&ev, &self.own_user);
        let how = match crate::clipboard::copy(&r.body) {
            crate::clipboard::Via::Tool(_) => "Copied",
            crate::clipboard::Via::Terminal => "Copied (through the terminal)",
        };
        self.status = Some((
            super::app::Level::Info,
            how.into(),
            std::time::Instant::now(),
        ));
        self.clear_selection();
    }

    fn show_details(&mut self) {
        let Some(ev) = self.selected_event() else {
            return;
        };
        let me = self.own_user.clone();
        let r = render::event(&ev, &me);
        let mut lines = vec![
            format!("From:    {} ({})", r.sender, ev.sender()),
            format!(
                "Sent:    {}",
                r.time
                    .as_ref()
                    .map(|t| t.strftime("%Y-%m-%d %H:%M:%S %Z").to_string())
                    .unwrap_or_default()
            ),
            format!(
                "Event:   {}",
                ev.event_id()
                    .map(|e| e.to_string())
                    .unwrap_or("(not sent yet)".into())
            ),
        ];
        match ev.encryption_info() {
            Some(info) => {
                lines.push(format!(
                    "Device:  {}",
                    info.sender_device
                        .as_ref()
                        .map(|d| d.to_string())
                        .unwrap_or("unknown".into())
                ));
                let trust = match &info.verification_state {
                    matrix_sdk::deserialized_responses::VerificationState::Verified => {
                        "verified".to_owned()
                    }
                    matrix_sdk::deserialized_responses::VerificationState::Unverified(
                        matrix_sdk::deserialized_responses::VerificationLevel::MismatchedSender,
                    ) => "encrypted by another account's device: in a bridged room, the \
                          bridge's (bridges encrypt every message they relay with their \
                          bot's device)"
                        .to_owned(),
                    matrix_sdk::deserialized_responses::VerificationState::Unverified(l) => {
                        l.to_string()
                    }
                };
                lines.push(format!("Trust:   {trust} (when its key arrived)"));
            }
            None => lines.push("Encrypted: no".into()),
        }
        if !r.seen_by.is_empty() {
            let who: Vec<String> = r.seen_by.iter().map(|u| u.to_string()).collect();
            lines.push(format!("Read by: {}", who.join(", ")));
        }
        self.modal = Some(Modal::Info {
            title: " Message ".into(),
            lines,
        });
        // The sender's identity as we trust it now (the "Trust" line is
        // what was known when the message was decrypted).
        let client = self.client.clone();
        let tx = self.tx.clone();
        let sender = ev.sender().to_owned();
        tokio::spawn(async move {
            let line = match client.encryption().get_user_identity(&sender).await {
                Ok(Some(id)) if id.is_verified() => "verified".to_owned(),
                Ok(Some(_)) if Some(sender.as_ref()) == client.user_id() => {
                    "not verified: verify this device (C-x e)".to_owned()
                }
                Ok(Some(_)) => format!("not verified: /verify {sender}"),
                Ok(None) => "no encryption identity".to_owned(),
                Err(e) => format!("unknown ({e})"),
            };
            let _ = tx.send(Msg::AppendInfo(format!("Identity: {line}")));
        });
    }

    // ---- composer ----

    /// The line above the composer while replying or editing.
    pub fn compose_hint(&self) -> Option<String> {
        match &self.compose {
            Compose::New => None,
            Compose::Reply { preview, .. } => Some(format!("replying to {preview}")),
            Compose::Edit { .. } => Some("editing your message".into()),
        }
    }

    pub fn cancel_compose(&mut self) -> bool {
        match std::mem::take(&mut self.compose) {
            Compose::New => false,
            Compose::Reply { .. } => true,
            Compose::Edit { .. } => {
                self.composer.take_silently();
                true
            }
        }
    }

    /// Send the composer text according to the mode. False if not sent.
    pub fn send_text(&mut self, body: &str) -> bool {
        match self.compose.clone() {
            Compose::New => self.send(RoomMessageEventContent::text_markdown(body)),
            Compose::Reply { event_id, .. } => {
                let Some(tl) = self.timeline() else {
                    return false;
                };
                let content = text(body);
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = tl.send_reply(content, event_id).await {
                        let _ = tx.send(Msg::Status(Level::Error, format!("replying: {e}")));
                    }
                });
                self.compose = Compose::New;
                true
            }
            Compose::Edit { item } => {
                let Some(tl) = self.timeline() else {
                    return false;
                };
                let content = EditedContent::RoomMessage(text(body));
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = tl.edit(&item, content).await {
                        let _ = tx.send(Msg::Status(Level::Error, format!("editing: {e}")));
                    }
                });
                self.compose = Compose::New;
                true
            }
        }
    }

    /// Tell the room we're typing (the SDK skips redundant requests). Not
    /// sent for empty input or while editing.
    pub fn typing_notice(&mut self) {
        let typing = !self.composer.text().trim().is_empty()
            && !self.composer.text().starts_with('/')
            && !matches!(self.compose, Compose::Edit { .. });
        let now = Instant::now();
        if typing
            && self
                .last_typing
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(3))
        {
            return;
        }
        if !typing && self.last_typing.is_none() {
            return;
        }
        self.last_typing = typing.then_some(now);
        let Some(room) = self
            .selected
            .as_ref()
            .and_then(|id| self.client.get_room(id))
        else {
            return;
        };
        if room.state() != RoomState::Joined {
            return;
        }
        tokio::spawn(async move {
            let _ = room.typing_notice(typing).await;
        });
    }

    // ---- rooms ----

    pub fn ask_leave(&mut self) {
        let Some(room) = self
            .selected
            .as_ref()
            .and_then(|id| self.client.get_room(id))
        else {
            self.error("No room selected");
            return;
        };
        let name = super::app::display_room_name(&room);
        let what = if room.state() == RoomState::Invited {
            format!("Decline the invite to {name}? [y/n]")
        } else {
            format!("Leave {name}? [y/n]")
        };
        self.modal = Some(Modal::Confirm {
            text: what,
            action: Confirm::Leave(room.room_id().to_owned()),
        });
    }

    fn leave_room(&mut self, id: OwnedRoomId) {
        let Some(room) = self.client.get_room(&id) else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match room.leave().await {
                Ok(()) => Msg::Status(Level::Info, "Left the room".into()),
                Err(e) => Msg::Status(Level::Error, format!("leaving: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn parse_user(&mut self, arg: &str, usage: &str) -> Option<OwnedUserId> {
        match OwnedUserId::try_from(arg.trim()) {
            Ok(u) => Some(u),
            Err(_) => {
                self.error(usage.to_owned());
                None
            }
        }
    }

    pub fn invite(&mut self, arg: &str) {
        let Some(user) = self.parse_user(arg, "Usage: /invite @user:server") else {
            return;
        };
        let Some(room) = self
            .selected
            .as_ref()
            .and_then(|id| self.client.get_room(id))
        else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match room.invite_user_by_id(&user).await {
                Ok(()) => Msg::Status(Level::Info, format!("Invited {user}")),
                Err(e) => Msg::Status(Level::Error, format!("inviting {user}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    /// Open the DM with someone, creating it (encrypted) if needed.
    pub fn dm(&mut self, arg: &str) {
        let Some(user) = self.parse_user(arg, "Usage: /dm @user:server") else {
            return;
        };
        if let Some(room) = self.client.get_dm_room(&user) {
            self.select(room.room_id().to_owned());
            return;
        }
        self.info(format!("Creating a conversation with {user}…"));
        let client = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match client.create_dm(&user).await {
                Ok(room) => Msg::SelectRoom(room.room_id().to_owned()),
                Err(e) => Msg::Status(Level::Error, format!("creating DM: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    /// `/create name`: a private, encrypted room.
    pub fn create_room(&mut self, name: &str) {
        if name.trim().is_empty() {
            self.error("Usage: /create <room name>");
            return;
        }
        let mut req = create_room::v3::Request::new();
        req.name = Some(name.trim().to_owned());
        req.preset = Some(create_room::v3::RoomPreset::PrivateChat);
        req.initial_state = vec![
            InitialStateEvent::with_empty_state_key(
                RoomEncryptionEventContent::with_recommended_defaults(),
            )
            .to_raw_any(),
        ];
        let client = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match client.create_room(req).await {
                Ok(room) => Msg::SelectRoom(room.room_id().to_owned()),
                Err(e) => Msg::Status(Level::Error, format!("creating room: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    /// `/verify @user`: emoji verification with someone else (via a DM).
    pub fn verify_user(&mut self, arg: &str) {
        let Some(user) = self.parse_user(arg, "Usage: /verify [@user:server]") else {
            return;
        };
        if user == self.own_user {
            self.request_verification();
            return;
        }
        // The request goes into a DM. If they haven't joined one with us,
        // they couldn't decrypt it in time to see it: set that up first.
        let joined_dm = self.client.get_dm_rooms(&user).find(|r| {
            r.state() == RoomState::Joined
                && r.active_members_count() >= 2
                && r.invited_members_count() == 0
        });
        if joined_dm.is_none() {
            self.dm(user.as_ref());
            self.info(format!(
                "Verification happens in a direct conversation: once {user} has joined it, \
                 run /verify {user} again"
            ));
            return;
        }
        let client = self.client.clone();
        let tx = self.tx.clone();
        self.modal = Some(Modal::Busy(format!("Asking {user} to verify…")));
        tokio::spawn(async move {
            let res = async {
                let identity = client
                    .encryption()
                    .request_user_identity(&user)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("{user} hasn't set up encryption"))?;
                anyhow::Ok(identity.request_verification().await?)
            }
            .await;
            let msg = match res {
                Ok(req) => Msg::StartVerification(req),
                Err(e) => Msg::E2ee(super::modal::E2eeMsg::Done(Err(format!("{e:#}")))),
            };
            let _ = tx.send(msg);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::reaction_key;

    #[test]
    fn shortcodes() {
        assert_eq!(reaction_key(":+1:"), "👍");
        assert_eq!(reaction_key("tada"), "🎉");
        assert_eq!(reaction_key(" 🦀 "), "🦀");
    }
}
