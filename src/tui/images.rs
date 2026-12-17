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
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Character art if img2txt (libcaca) is installed, else the terminal's
    /// graphics, else half blocks.
    Auto,
    /// Coloured character art drawn by img2txt (libcaca).
    Caca,
    /// The terminal's graphics protocol (kitty, sixel, iTerm2) if it has one,
    /// else half blocks.
    Graphics,
    /// Unicode half blocks (works everywhere, low resolution).
    Halfblocks,
    /// No previews.
    Off,
}

pub enum Slot {
    Loading,
    Ready(Preview),
    Failed,
}

pub enum Preview {
    /// Encoded for the terminal's graphics protocol.
    Graphics(Box<Protocol>),
    /// Character art.
    Text(Vec<ratatui::text::Line<'static>>),
    /// Pixels, for the graphical interface (up to `PIXELS_W` × `PIXELS_H`).
    Pixels(std::sync::Arc<tiny_skia::Pixmap>),
}

/// The largest preview kept for the graphical interface, in pixels (twice
/// what it shows at scale 1, for HiDPI screens).
pub const PIXELS_W: u32 = 800;
pub const PIXELS_H: u32 = 600;

impl Preview {
    /// Size in cells.
    pub fn size(&self) -> Size {
        match self {
            Preview::Graphics(p) => {
                let a = p.size();
                Size::new(a.width, a.height)
            }
            Preview::Text(lines) => Size::new(
                lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16,
                lines.len() as u16,
            ),
            // Not for the terminal.
            Preview::Pixels(_) => Size::new(u16::MAX, u16::MAX),
        }
    }
}

#[derive(Clone)]
enum Renderer {
    Graphics(Picker),
    Caca,
    Pixels,
}

pub struct Images {
    renderer: Option<Renderer>,
    slots: HashMap<String, Slot>,
    order: Vec<String>,
    wanted: Vec<(String, MessageType)>,
}

impl Images {
    /// Must run after entering the alternate screen and before reading
    /// terminal events: it asks the terminal what it supports.
    pub fn new(mode: Mode) -> Self {
        let graphics = || {
            Renderer::Graphics(match Picker::from_query_stdio() {
                Ok(p) => p,
                Err(e) => {
                    tracing::info!("terminal graphics detection failed: {e}");
                    Picker::halfblocks()
                }
            })
        };
        let renderer = match mode {
            Mode::Off => None,
            Mode::Halfblocks => Some(Renderer::Graphics(Picker::halfblocks())),
            Mode::Graphics => Some(graphics()),
            Mode::Caca if super::caca::has("img2txt") => Some(Renderer::Caca),
            Mode::Caca => {
                tracing::warn!("img2txt (libcaca) isn't installed; using the terminal's graphics");
                Some(graphics())
            }
            Mode::Auto if super::caca::has("img2txt") => Some(Renderer::Caca),
            Mode::Auto => Some(graphics()),
        };
        match &renderer {
            Some(Renderer::Graphics(p)) => {
                tracing::info!("image previews: {:?}", p.protocol_type())
            }
            Some(Renderer::Caca) => tracing::info!("image previews: img2txt"),
            Some(Renderer::Pixels) => {}
            None => {}
        }
        Self {
            renderer,
            slots: HashMap::new(),
            order: Vec::new(),
            wanted: Vec::new(),
        }
    }

    /// Previews as pixels, for the graphical interface.
    pub fn pixels(on: bool) -> Self {
        Self {
            renderer: on.then_some(Renderer::Pixels),
            slots: HashMap::new(),
            order: Vec::new(),
            wanted: Vec::new(),
        }
    }

    /// The preview for this message, asking for it if it isn't known yet.
    pub fn get_or_want(&mut self, msg: &MessageType) -> Option<&Slot> {
        self.renderer.as_ref()?;
        let key = key(msg)?;
        if !self.slots.contains_key(&key) {
            self.slots.insert(key.clone(), Slot::Loading);
            self.order.push(key.clone());
            self.wanted.push((key.clone(), msg.clone()));
        }
        self.slots.get(&key)
    }

    pub fn loaded(&mut self, key: String, res: Result<Preview, String>) {
        let slot = match res {
            Ok(p) => Slot::Ready(p),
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
        let Some(renderer) = &self.renderer else {
            return;
        };
        for (key, msg) in self.wanted.drain(..) {
            let (client, tx, renderer) = (client.clone(), tx.clone(), renderer.clone());
            tokio::spawn(async move {
                let res = load(&client, &msg, renderer)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::ImageLoaded { key, res });
            });
        }
    }
}

impl Images {
    /// The ready preview for an image message, if any.
    pub fn ready(&self, msg: &MessageType) -> Option<&Preview> {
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

async fn load(client: &Client, msg: &MessageType, renderer: Renderer) -> Result<Preview> {
    let bytes = fetch(client, msg).await?;
    tokio::task::spawn_blocking(move || {
        let img = crate::media::decode_image(&bytes)?;
        match renderer {
            Renderer::Graphics(picker) => picker
                .new_protocol(img, Size::new(MAX_COLS, MAX_ROWS), Resize::Fit(None))
                .map(|p| Preview::Graphics(Box::new(p)))
                .context("encoding for the terminal"),
            Renderer::Pixels => crate::gui::paint::pixmap_from_image(&img, PIXELS_W, PIXELS_H)
                .map(|p| Preview::Pixels(std::sync::Arc::new(p))),
            Renderer::Caca => {
                let (cols, rows) =
                    super::caca::cells(img.width(), img.height(), MAX_COLS, MAX_ROWS);
                super::caca::render(&img, cols, rows).map(Preview::Text)
            }
        }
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
