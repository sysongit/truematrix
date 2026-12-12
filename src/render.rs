//! Turn timeline events into sanitized, display-ready text.
//!
//! Shared by the TUI and the `tail` command. Everything that comes from other
//! users (bodies, display names, room names) goes through `sanitize` here, so
//! callers only ever handle safe strings.

use jiff::Zoned;
use matrix_sdk::deserialized_responses::{DeviceLinkProblem, VerificationLevel, VerificationState};
use matrix_sdk::ruma::events::StateEventContentChange;
use matrix_sdk::ruma::events::room::message::MessageType;
use matrix_sdk::ruma::{OwnedUserId, UserId};
use matrix_sdk_crypto::types::events::UtdCause;
use matrix_sdk_ui::timeline::{
    AnyOtherStateEventContentChange, EventSendState, EventTimelineItem, MembershipChange,
    MsgLikeKind, Profile, TimelineDetails, TimelineItemContent,
};

use crate::sanitize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A normal text message.
    Text,
    /// A bot / automated notice.
    Notice,
    /// `/me` action: shown as "* sender body".
    Emote,
    /// Image, file, audio, video, location: body is a short description.
    Media,
    /// Room events (membership, name, topic...): body is a full sentence.
    Info,
    /// Something we can't show (deleted, undecryptable, unsupported).
    Placeholder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendState {
    Sent,
    Sending,
    Failed,
}

pub struct Event {
    pub time: Option<Zoned>,
    pub sender_id: OwnedUserId,
    /// Display name, with the user ID added when the name is ambiguous.
    pub sender: String,
    pub kind: Kind,
    /// Sanitized; may contain newlines.
    pub body: String,
    pub edited: bool,
    pub state: SendState,
    /// Set when we can't vouch for the device that sent this message.
    pub warning: Option<Warning>,
    /// The message this one answers: (sender, one-line body).
    pub reply_to: Option<(String, String)>,
    /// (key, count, whether we reacted), in the order they were first used.
    pub reactions: Vec<(String, usize, bool)>,
    /// Who has read up to here (other than us and the sender).
    pub seen_by: Vec<OwnedUserId>,
    /// If a thread starts here: its reply count and latest (sender, line).
    pub thread: Option<(u32, Option<(String, String)>)>,
    /// For our own messages: whether someone else has read them (filled in
    /// by the interface, which sees the whole timeline).
    pub read: Option<bool>,
    /// The formatted version of a text, notice or emote, when it has one.
    pub rich: Option<std::sync::Arc<Vec<crate::html::Line>>>,
}

/// The formatted (HTML) body of a text message, converted; cached, since
/// the interface renders visible messages at every redraw.
fn rich(content: &TimelineItemContent) -> Option<std::sync::Arc<Vec<crate::html::Line>>> {
    use matrix_sdk::ruma::events::room::message::MessageFormat;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    type Lines = Option<Arc<Vec<crate::html::Line>>>;
    static CACHE: Mutex<Option<HashMap<String, Lines>>> = Mutex::new(None);
    let formatted = match content.as_message()?.msgtype() {
        MessageType::Text(t) => t.formatted.as_ref(),
        MessageType::Notice(t) => t.formatted.as_ref(),
        MessageType::Emote(t) => t.formatted.as_ref(),
        _ => None,
    }?;
    if formatted.format != MessageFormat::Html {
        return None;
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(hit) = cache.get(&formatted.body) {
        return hit.clone();
    }
    if cache.len() > 5000 {
        cache.clear();
    }
    let lines = crate::html::to_lines(&formatted.body).map(Arc::new);
    cache.insert(formatted.body.clone(), lines.clone());
    lines
}

/// `me`: the logged-in user (for "you reacted", and not listing ourselves).
pub fn event(ev: &EventTimelineItem, me: &UserId) -> Event {
    let time = jiff::Timestamp::from_millisecond(ev.timestamp().get().into())
        .ok()
        .map(|t| t.to_zoned(jiff::tz::TimeZone::system()));
    let sender = sender_name(ev);
    let state = match ev.send_state() {
        None | Some(EventSendState::Sent { .. }) => SendState::Sent,
        Some(EventSendState::NotSentYet { .. }) => SendState::Sending,
        Some(EventSendState::SendingFailed { .. }) => SendState::Failed,
    };
    let (kind, body, edited) = content(ev.content(), &sender, ev.sender());
    let rich = rich(ev.content());
    let warning = ev
        .encryption_info()
        .and_then(|i| trust_warning(&i.verification_state));
    let reply_to = ev.content().in_reply_to().map(|r| match r.event {
        TimelineDetails::Ready(e) => {
            let who = profile_name(&e.sender_profile, &e.sender);
            let (_, body, _) = content(&e.content, &who, &e.sender);
            (who, body.lines().next().unwrap_or("").to_owned())
        }
        TimelineDetails::Error(_) => (String::new(), "(message not found)".into()),
        _ => (String::new(), "…".into()),
    });
    let reactions = ev
        .reactions()
        .iter()
        .map(|(key, senders)| (sanitize::line(key), senders.len(), senders.contains_key(me)))
        .collect();
    let thread = ev
        .content()
        .as_msglike()
        .and_then(|m| m.thread_summary.as_ref())
        .map(|t| {
            let latest = match &t.latest_event {
                TimelineDetails::Ready(e) => {
                    let who = profile_name(&e.sender_profile, &e.sender);
                    let (_, body, _) = content(&e.content, &who, &e.sender);
                    Some((who, body.lines().next().unwrap_or("").to_owned()))
                }
                _ => None,
            };
            (t.num_replies, latest)
        });
    let seen_by = ev
        .read_receipts()
        .keys()
        .filter(|u| *u != ev.sender() && *u != me)
        .cloned()
        .collect();
    Event {
        time,
        sender_id: ev.sender().to_owned(),
        sender,
        kind,
        body,
        edited,
        state,
        warning,
        reply_to,
        reactions,
        seen_by,
        thread,
        read: None,
        rich,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Warning {
    pub text: &'static str,
    /// Could be an impersonation, rather than just a weaker guarantee.
    pub serious: bool,
    /// Encrypted by a device of another account: what bridges do (they
    /// encrypt everyone's messages with their bot's device).
    pub bridge: bool,
}

/// Only the states that mean "this might not be who it claims to be".
/// An identity we never verified is the normal trust-on-first-use case and
/// isn't flagged.
fn trust_warning(state: &VerificationState) -> Option<Warning> {
    let (text, serious) = match state {
        VerificationState::Verified => return None,
        VerificationState::Unverified(level) => match level {
            VerificationLevel::UnverifiedIdentity => return None,
            VerificationLevel::VerificationViolation => {
                ("sender's verified identity changed", true)
            }
            VerificationLevel::UnsignedDevice => {
                ("sent from a device its owner didn't verify", true)
            }
            VerificationLevel::None(DeviceLinkProblem::MissingDevice) => {
                ("sent from an unknown or deleted device", true)
            }
            // Keys restored from backup (or forwarded) don't prove who sent
            // the message; the content is fine, authenticity is unknown.
            VerificationLevel::None(DeviceLinkProblem::InsecureSource) => {
                ("authenticity can't be guaranteed", false)
            }
            VerificationLevel::MismatchedSender => ("sender could not be authenticated", true),
        },
    };
    let bridge = matches!(
        state,
        VerificationState::Unverified(VerificationLevel::MismatchedSender)
    );
    Some(Warning {
        text,
        serious,
        bridge,
    })
}

fn utd_reason(cause: Option<UtdCause>) -> &'static str {
    match cause.unwrap_or_default() {
        UtdCause::SentBeforeWeJoined => "encrypted: sent before you joined",
        UtdCause::HistoricalMessageAndBackupIsDisabled => {
            "encrypted: sent before this device existed; key backup isn't set up"
        }
        UtdCause::HistoricalMessageAndDeviceIsUnverified => {
            "encrypted: sent before this device existed; verify this device to read it"
        }
        UtdCause::WithheldForUnverifiedOrInsecureDevice => {
            "encrypted: the sender only shares keys with verified devices"
        }
        UtdCause::WithheldBySender => "encrypted: the sender withheld the key",
        UtdCause::VerificationViolation => {
            "encrypted: the sender's identity changed; not decrypted"
        }
        UtdCause::UnsignedDevice | UtdCause::UnknownDevice => {
            "encrypted: sent from an unverified device; not decrypted"
        }
        _ => "encrypted: waiting for the decryption key",
    }
}

/// Display names are chosen by users, so two people can pick the same one:
/// the SDK flags that, and we show the user ID next to it.
fn sender_name(ev: &EventTimelineItem) -> String {
    profile_name(ev.sender_profile(), ev.sender())
}

fn profile_name(profile: &TimelineDetails<Profile>, user: &UserId) -> String {
    if let Some(n) = crate::names::user(user) {
        return n;
    }
    match profile {
        TimelineDetails::Ready(p) => match &p.display_name {
            Some(name) if p.display_name_ambiguous => {
                format!("{} ({})", sanitize::line(name), user)
            }
            Some(name) if !name.trim().is_empty() => sanitize::line(name),
            _ => user.to_string(),
        },
        _ => user.to_string(),
    }
}

/// `sender`: the sender's name, `sender_id` their ID.
fn content(
    content: &TimelineItemContent,
    sender: &str,
    sender_id: &UserId,
) -> (Kind, String, bool) {
    match content {
        TimelineItemContent::MsgLike(ml) => match &ml.kind {
            MsgLikeKind::Message(m) => {
                let (kind, body) = match m.msgtype() {
                    MessageType::Text(t) => (Kind::Text, sanitize::multiline(&t.body)),
                    MessageType::Notice(t) => (Kind::Notice, sanitize::multiline(&t.body)),
                    MessageType::Emote(t) => (Kind::Emote, sanitize::multiline(&t.body)),
                    MessageType::Location(l) => (Kind::Media, media("location", &l.body)),
                    other if crate::media::info(other).is_some() => (
                        Kind::Media,
                        crate::media::info(other)
                            .map(|i| i.describe())
                            .unwrap_or_default(),
                    ),
                    other => (
                        Kind::Placeholder,
                        format!("[{}]", sanitize::line(other.msgtype())),
                    ),
                };
                (kind, body, m.is_edited())
            }
            MsgLikeKind::Redacted => (Kind::Placeholder, "message deleted".into(), false),
            MsgLikeKind::UnableToDecrypt(m) => {
                (Kind::Placeholder, utd_reason(m.utd_cause()).into(), false)
            }
            MsgLikeKind::Sticker(s) => (Kind::Media, media("sticker", &s.content().body), false),
            MsgLikeKind::Poll(_) => (Kind::Placeholder, "poll (not supported yet)".into(), false),
            _ => (Kind::Placeholder, "unsupported message".into(), false),
        },
        TimelineItemContent::MembershipChange(m) => {
            let who = m
                .display_name()
                .map(|n| sanitize::line(&n))
                .filter(|n| !n.trim().is_empty())
                // "X accepted the invite" carries no name: the sender's
                // current one is theirs (bridged users often have no other).
                .unwrap_or_else(|| {
                    if m.user_id() == sender_id {
                        sender.to_owned()
                    } else {
                        m.user_id().to_string()
                    }
                });
            let text = match m.change() {
                Some(MembershipChange::Joined) => format!("{who} joined"),
                Some(MembershipChange::Left) => format!("{who} left"),
                Some(MembershipChange::Invited) => format!("{sender} invited {who}"),
                Some(MembershipChange::InvitationAccepted) => format!("{who} accepted the invite"),
                Some(MembershipChange::InvitationRejected) => format!("{who} declined the invite"),
                Some(MembershipChange::InvitationRevoked) => {
                    format!("{sender} withdrew {who}'s invite")
                }
                Some(MembershipChange::Kicked) => format!("{sender} removed {who}"),
                Some(MembershipChange::Banned | MembershipChange::KickedAndBanned) => {
                    format!("{sender} banned {who}")
                }
                Some(MembershipChange::Unbanned) => format!("{sender} unbanned {who}"),
                Some(MembershipChange::Knocked) => format!("{who} asked to join"),
                Some(MembershipChange::KnockAccepted) => format!("{sender} let {who} in"),
                Some(MembershipChange::KnockRetracted) => {
                    format!("{who} no longer asks to join")
                }
                Some(MembershipChange::KnockDenied) => format!("{sender} refused {who}"),
                _ => format!("{who}'s membership changed"),
            };
            (Kind::Info, text, false)
        }
        TimelineItemContent::ProfileChange(p) => {
            let text = match p.displayname_change() {
                Some(c) => match (&c.old, &c.new) {
                    (_, Some(new)) => {
                        format!("{} is now known as {}", p.user_id(), sanitize::line(new))
                    }
                    (_, None) => format!("{} removed their display name", p.user_id()),
                },
                None => format!("{sender} changed their avatar"),
            };
            (Kind::Info, text, false)
        }
        TimelineItemContent::OtherState(s) => {
            (Kind::Info, state_change(sender, s.content()), false)
        }
        _ => (Kind::Placeholder, "unsupported event".into(), false),
    }
}

fn media(what: &str, body: &str) -> String {
    format!("[{what}: {}]", sanitize::line(body))
}

fn state_change(sender: &str, c: &AnyOtherStateEventContentChange) -> String {
    use AnyOtherStateEventContentChange as C;
    match c {
        C::RoomCreate(_) => format!("{sender} created the room"),
        C::RoomName(StateEventContentChange::Original { content, .. }) => {
            format!(
                "{sender} renamed the room to \"{}\"",
                sanitize::line(&content.name)
            )
        }
        C::RoomTopic(StateEventContentChange::Original { content, .. }) => {
            format!(
                "{sender} set the topic to \"{}\"",
                sanitize::line(&content.topic)
            )
        }
        C::RoomEncryption(_) => format!("{sender} turned on end-to-end encryption"),
        C::RoomAvatar(_) => format!("{sender} changed the room avatar"),
        C::RoomJoinRules(_) => format!("{sender} changed who can join"),
        C::RoomHistoryVisibility(_) => format!("{sender} changed who can read history"),
        C::RoomPowerLevels(_) => format!("{sender} changed permissions"),
        C::RoomCanonicalAlias(_) => format!("{sender} changed the room address"),
        C::RoomTombstone(_) => format!("{sender} upgraded this room"),
        C::RoomPinnedEvents(_) => format!("{sender} changed the pinned messages"),
        other => format!("{sender} changed the room ({})", other.event_type()),
    }
}

/// "1 reply", "3 replies".
pub fn replies(n: u32) -> String {
    if n == 1 {
        "1 reply".into()
    } else {
        format!("{n} replies")
    }
}

/// One line for `tail`: `2026-01-02 13:37 <sender> body`.
pub fn plain_line(ev: &Event) -> String {
    let time = ev
        .time
        .as_ref()
        .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "????-??-?? ??:??".to_owned());
    let reply = match &ev.reply_to {
        Some((who, body)) => format!("(re {who}: {body}) "),
        None => String::new(),
    };
    let mut out = match ev.kind {
        Kind::Info => format!("{time} -- {}", ev.body),
        Kind::Emote => format!("{time} * {} {}", ev.sender, ev.body),
        Kind::Placeholder => format!("{time} <{}> [{}]", ev.sender, ev.body),
        _ => format!("{time} <{}> {reply}{}", ev.sender, ev.body),
    };
    if ev.edited {
        out.push_str(" (edited)");
    }
    if !ev.reactions.is_empty() {
        let r: Vec<String> = ev
            .reactions
            .iter()
            .map(|(k, n, _)| format!("{k} {n}"))
            .collect();
        out.push_str(&format!(" [{}]", r.join(", ")));
    }
    if let Some((n, _)) = ev.thread {
        out.push_str(&format!(" [thread: {}]", replies(n)));
    }
    if let Some(w) = ev.warning {
        let mark = if w.serious { "!" } else { "?" };
        out.push_str(&format!(" [{mark} {}]", w.text));
    }
    match ev.state {
        SendState::Sent => {}
        SendState::Sending => out.push_str(" (sending)"),
        SendState::Failed => out.push_str(" (failed to send)"),
    }
    // Indent continuation lines under the message.
    out.replace('\n', "\n                     ")
}
