//! Export a room's history as markdown:
//!
//! ```text
//! # Room name
//!
//! ## Saturday 12 December 2026
//!
//! (14:32) Jane Doe: the message
//! (14:33) Bob (replying to Jane Doe): another one
//! ```
//!
//! One line per message (each ends with a markdown line break, two spaces,
//! so rendered markdown keeps them apart), a heading per day. Thread
//! replies are included in order. Room events (joins, renames…) only when
//! asked for.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{FutureExt, StreamExt};
use jiff::civil::Date;
use matrix_sdk::Room;
use matrix_sdk::ruma::UserId;
use matrix_sdk_ui::timeline::{RoomExt, TimelineFocus, TimelineItem};

use crate::render::{self, Event, Kind};

pub struct Options {
    /// Only messages from this day on.
    pub since: Option<Date>,
    /// Include room events (joins, renames…).
    pub events: bool,
}

/// Load the room's history (back to `since`, or the beginning) and format
/// it. `progress` gets the number of messages loaded so far.
pub async fn export(
    room: &Room,
    me: &UserId,
    opts: &Options,
    progress: impl Fn(usize),
) -> Result<String> {
    let timeline = room
        .timeline_builder()
        .with_focus(TimelineFocus::Live {
            hide_threaded_events: false,
        })
        .build()
        .await
        .context("opening the room")?;
    timeline.fetch_members().await;
    let (mut items, mut stream) = timeline.subscribe().await;
    loop {
        let reached_start = timeline
            .paginate_backwards(100)
            .await
            .context("loading history")?;
        while let Some(Some(diffs)) = stream.next().now_or_never() {
            for d in diffs {
                d.apply(&mut items);
            }
        }
        let events = items.iter().filter(|i| i.as_event().is_some()).count();
        progress(events);
        let oldest = items
            .iter()
            .find_map(|i| i.as_event())
            .and_then(|e| jiff::Timestamp::from_millisecond(e.timestamp().get().into()).ok())
            .map(|t| t.to_zoned(jiff::tz::TimeZone::system()).date());
        let past_since = matches!((opts.since, oldest), (Some(s), Some(o)) if o < s);
        if reached_start || past_since {
            break;
        }
    }
    // Late decryptions and names: wait until nothing changed for 2 s.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            diffs = stream.next() => {
                let Some(diffs) = diffs else { break };
                for d in diffs {
                    d.apply(&mut items);
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => break,
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    let events: Vec<Event> = items
        .iter()
        .filter_map(|i: &Arc<TimelineItem>| i.as_event())
        .map(|e| render::event(e, me))
        .collect();
    let name = crate::tui::display_room_name(room);
    Ok(markdown(&name, &events, opts))
}

/// Format already rendered events.
pub fn markdown(room_name: &str, events: &[Event], opts: &Options) -> String {
    let mut out = format!("# {room_name}\n");
    let mut day: Option<Date> = None;
    for e in events {
        if e.kind == Kind::Info && !opts.events {
            continue;
        }
        let date = e.time.as_ref().map(|t| t.date());
        if let (Some(since), Some(d)) = (opts.since, date)
            && d < since
        {
            continue;
        }
        if date != day {
            day = date;
            let heading = e
                .time
                .as_ref()
                .map(|t| t.strftime("%A %-d %B %Y").to_string())
                .unwrap_or_else(|| "Unknown date".into());
            out.push_str(&format!("\n## {heading}\n\n"));
        }
        let time = e
            .time
            .as_ref()
            .map(|t| t.strftime("%H:%M").to_string())
            .unwrap_or_else(|| "--:--".into());
        let who = match &e.reply_to {
            Some((to, _)) if !to.is_empty() => format!("{} (replying to {to})", e.sender),
            _ => e.sender.clone(),
        };
        let text = match e.kind {
            Kind::Info => format!("_{}_", e.body),
            Kind::Emote => format!("* {} {}", e.sender, e.body),
            Kind::Placeholder => format!("_[{}]_", e.body),
            _ => e.body.clone(),
        };
        let line = match e.kind {
            Kind::Info | Kind::Emote => format!("({time}) {text}"),
            _ => format!("({time}) {who}: {text}"),
        };
        // Every line ends with a markdown line break; continuation lines of
        // a multi-line message are indented under it.
        for (i, l) in line.lines().enumerate() {
            if i > 0 {
                out.push_str("    ");
            }
            out.push_str(l.trim_end());
            out.push_str("  \n");
        }
    }
    out
}

/// A file name for an export: the room's name and today's date.
pub fn file_name(room_name: &str) -> String {
    let today = jiff::Zoned::now().date();
    format!("{room_name} {today}.md")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::SendState;

    fn ev(sender: &str, at: &str, kind: Kind, body: &str) -> Event {
        Event {
            time: Some(
                at.parse::<jiff::civil::DateTime>()
                    .unwrap()
                    .to_zoned(jiff::tz::TimeZone::UTC)
                    .unwrap(),
            ),
            sender_id: "@x:y".try_into().unwrap(),
            sender: sender.into(),
            kind,
            body: body.into(),
            edited: false,
            state: SendState::Sent,
            warning: None,
            reply_to: None,
            reactions: vec![],
            seen_by: vec![],
            thread: None,
            read: None,
            rich: None,
        }
    }

    #[test]
    fn formats() {
        let mut reply = ev("Bob", "2026-12-12T14:33", Kind::Text, "two\nlines");
        reply.reply_to = Some(("Jane".into(), "hi".into()));
        let events = vec![
            ev("Jane", "2026-12-11T23:59", Kind::Text, "old"),
            ev("Jane", "2026-12-12T14:32", Kind::Info, "Jane joined"),
            ev("Jane", "2026-12-12T14:32", Kind::Text, "hi"),
            reply,
        ];
        let opts = Options {
            since: None,
            events: false,
        };
        assert_eq!(
            markdown("Room", &events, &opts),
            "# Room\n\n## Friday 11 December 2026\n\n(23:59) Jane: old  \n\
             \n## Saturday 12 December 2026\n\n(14:32) Jane: hi  \n\
             (14:33) Bob (replying to Jane): two  \n    lines  \n"
        );
        let opts = Options {
            since: Some("2026-12-12".parse().unwrap()),
            events: true,
        };
        let out = markdown("Room", &events, &opts);
        assert!(!out.contains("old"));
        assert!(out.contains("(14:32) _Jane joined_  \n"));
    }
}
