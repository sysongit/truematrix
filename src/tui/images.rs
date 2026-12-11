//! Inline image previews in the timeline.
//!
//! Images are fetched as small as possible (a server thumbnail for
//! unencrypted rooms, the sender's thumbnail or a small original for
//! encrypted ones), decoded with size limits (a hostile image must not eat
//! all memory), and encoded for the terminal's graphics protocol (kitty,
//! sixel, iTerm2, or unicode half blocks) off the UI thread.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use matrix_sdk::Client;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings};
use matrix_sdk::ruma::UInt;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::message::MessageType;
use ratatui::layout::Size;
use ratatui_image::Resize;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use tokio::sync::mpsc::UnboundedSender;

use super::app::Msg;

/// The largest preview, in terminal cells.
pub const MAX_COLS: u16 = 48;
pub const MAX_ROWS: u16 = 14;
/// Don't download originals bigger than this just for a preview.
const MAX_ORIGINAL: u64 = 20_000_000;
/// Previews kept in memory.
const MAX_CACHED: usize = 200;

/// How to show images, from `--images`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// The terminal's graphics protocol if it has one, else half blocks.
    Auto,
    /// Unicode half blocks (works everywhere, low resolution).
    Halfblocks,
    /// No previews.
    Off,
}

pub enum Slot {
    Loading,
    Ready(Box<Protocol>),
    Failed,
}

pub struct Images {
    picker: Option<Picker>,
    slots: HashMap<String, Slot>,
    order: Vec<String>,
    wanted: Vec<(String, MessageType)>,
}

impl Images {
    /// Must run after entering the alternate screen and before reading
    /// terminal events: it asks the terminal what it supports.
    pub fn new(mode: Mode) -> Self {
        let picker = match mode {
            Mode::Off => None,
            Mode::Halfblocks => Some(Picker::halfblocks()),
            Mode::Auto => Some(match Picker::from_query_stdio() {
                Ok(p) => p,
                Err(e) => {
                    tracing::info!("terminal graphics detection failed: {e}");
                    Picker::halfblocks()
                }
            }),
        };
        if let Some(p) = &picker {
            tracing::info!("image previews: {:?}", p.protocol_type());
        }
        Self {
            picker,
            slots: HashMap::new(),
            order: Vec::new(),
            wanted: Vec::new(),
        }
    }

    /// The preview for this message, asking for it if it isn't known yet.
    pub fn get_or_want(&mut self, msg: &MessageType) -> Option<&Slot> {
        self.picker.as_ref()?;
        let key = key(msg)?;
        if !self.slots.contains_key(&key) {
            self.slots.insert(key.clone(), Slot::Loading);
            self.order.push(key.clone());
            self.wanted.push((key.clone(), msg.clone()));
        }
        self.slots.get(&key)
    }

    pub fn loaded(&mut self, key: String, res: Result<Protocol, String>) {
        let slot = match res {
            Ok(p) => Slot::Ready(Box::new(p)),
            Err(e) => {
                tracing::info!("image preview failed: {e}");
                Slot::Failed
            }
        };
        if let Some(s) = self.slots.get_mut(&key) {
            *s = slot;
        }
        // Forget the oldest previews; they're fetched again if needed.
        while self.order.len() > MAX_CACHED {
            let old = self.order.remove(0);
            self.slots.remove(&old);
        }
    }

    /// Start fetching what the last draw asked for.
    pub fn spawn_loads(&mut self, client: &Client, tx: &UnboundedSender<Msg>) {
        let Some(picker) = &self.picker else { return };
        for (key, msg) in self.wanted.drain(..) {
            let (client, tx, picker) = (client.clone(), tx.clone(), picker.clone());
            tokio::spawn(async move {
                let res = load(&client, &msg, picker)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::ImageLoaded { key, res });
            });
        }
    }
}

impl Images {
    /// The ready preview for an image message, if any.
    pub fn ready(&self, msg: &MessageType) -> Option<&Protocol> {
        match self.slots.get(&key(msg)?)? {
            Slot::Ready(p) => Some(p),
            _ => None,
        }
    }
}

/// Identifies an image by its media URL.
fn key(msg: &MessageType) -> Option<String> {
    let MessageType::Image(c) = msg else {
        return None;
    };
    Some(match &c.source {
        MediaSource::Plain(uri) => uri.to_string(),
        MediaSource::Encrypted(f) => f.url.to_string(),
    })
}

async fn load(client: &Client, msg: &MessageType, picker: Picker) -> Result<Protocol> {
    let bytes = fetch(client, msg).await?;
    tokio::task::spawn_blocking(move || {
        let img = crate::media::decode_image(&bytes)?;
        picker
            .new_protocol(img, Size::new(MAX_COLS, MAX_ROWS), Resize::Fit(None))
            .context("encoding for the terminal")
    })
    .await?
}

async fn fetch(client: &Client, msg: &MessageType) -> Result<Vec<u8>> {
    let MessageType::Image(c) = msg else {
        bail!("not an image");
    };
    let media = client.media();
    let settings = || MediaThumbnailSettings::new(UInt::from(800u32), UInt::from(600u32));
    // Unencrypted: the server can make a thumbnail of the original.
    if let MediaSource::Plain(_) = &c.source {
        let req = MediaRequestParameters {
            source: c.source.clone(),
            format: MediaFormat::Thumbnail(settings()),
        };
        match media.get_media_content(&req, true).await {
            Ok(data) => {
                tracing::debug!("preview: server thumbnail, {} bytes", data.len());
                return Ok(data);
            }
            Err(e) => tracing::debug!("server thumbnail failed, trying the original: {e}"),
        }
    }
    // The sender's own thumbnail.
    if c.info
        .as_ref()
        .and_then(|i| i.thumbnail_source.as_ref())
        .is_some()
        && let Ok(Some(data)) = media.get_thumbnail(c, settings(), true).await
    {
        tracing::debug!("preview: sender's thumbnail, {} bytes", data.len());
        return Ok(data);
    }
    // The original, if it isn't huge (or says it isn't).
    let size = c.info.as_ref().and_then(|i| i.size).map(u64::from);
    if size.is_some_and(|s| s > MAX_ORIGINAL) {
        bail!("too large for a preview");
    }
    let data = media
        .get_file(c, true)
        .await?
        .context("the image has no content")?;
    if data.len() as u64 > MAX_ORIGINAL {
        bail!("too large for a preview");
    }
    tracing::debug!("preview: original, {} bytes", data.len());
    Ok(data)
}
