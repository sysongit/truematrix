//! What a frame is made of: the interface draws rectangles, lines, images
//! and glyphs on a `Canvas`, which only writes them down. `gl` (the GPU) or
//! `soft` (the processor) then puts them on screen. Coordinates are device
//! pixels.

use std::sync::Arc;

use anyhow::{Context, Result};
use cosmic_text::CacheKey;
use tiny_skia::{Pixmap, PremultipliedColorU8};

/// How round corners are, from 0 (square) to 1 (as asked for).
pub const ROUNDNESS: f32 = 0.0;

/// A colour, not premultiplied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const fn hex(v: u32) -> Self {
        Rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, 255)
    }

    /// This colour with its alpha multiplied by `a` (0..1).
    pub fn alpha(self, a: f32) -> Self {
        Rgba(
            self.0,
            self.1,
            self.2,
            (self.3 as f32 * a.clamp(0.0, 1.0)).round() as u8,
        )
    }

    /// Mix toward `other` by `t` (0..1).
    pub fn mix(self, other: Rgba, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let m = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Rgba(
            m(self.0, other.0),
            m(self.1, other.1),
            m(self.2, other.2),
            m(self.3, other.3),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, p: (f32, f32)) -> bool {
        p.0 >= self.x && p.0 < self.right() && p.1 >= self.y && p.1 < self.bottom()
    }
    /// Smaller by `d` on every side.
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(
            self.x + d,
            self.y + d,
            (self.w - 2.0 * d).max(0.0),
            (self.h - 2.0 * d).max(0.0),
        )
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
}

/// One thing to draw.
pub enum Cmd {
    /// A plain rectangle, already clipped.
    Fill(Rect, Rgba),
    /// A rectangle with round corners; only its outline (inside it, this
    /// thick) if `stroke` isn't 0.
    Round {
        r: Rect,
        radius: f32,
        stroke: f32,
        c: Rgba,
    },
    /// A straight line with round ends.
    Line {
        a: (f32, f32),
        b: (f32, f32),
        width: f32,
        c: Rgba,
    },
    /// An image scaled into `r`.
    Image {
        img: Arc<Pixmap>,
        r: Rect,
        radius: f32,
        alpha: f32,
        clip: Rect,
    },
    /// A glyph with its origin at (x, y).
    Glyph {
        key: CacheKey,
        x: i32,
        y: i32,
        c: Rgba,
        clip: Rect,
    },
}

/// A frame being drawn: opaque `background`, then `cmds` in order.
pub struct Canvas {
    size: (u32, u32),
    pub background: Rgba,
    pub cmds: Vec<Cmd>,
    /// Drawing outside this is dropped (fills, text and images; other
    /// shapes are drawn in an order that covers what spills).
    pub clip: Rect,
}

impl Canvas {
    pub fn new() -> Self {
        Canvas {
            size: (1, 1),
            background: Rgba(0, 0, 0, 255),
            cmds: Vec::new(),
            clip: Rect::default(),
        }
    }

    /// Start a new frame.
    pub fn begin(&mut self, w: u32, h: u32) {
        self.size = (w, h);
        self.cmds.clear();
        self.reset_clip();
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn width(&self) -> f32 {
        self.size.0 as f32
    }

    pub fn height(&self) -> f32 {
        self.size.1 as f32
    }

    pub fn reset_clip(&mut self) {
        self.clip = Rect::new(0.0, 0.0, self.width(), self.height());
    }

    pub fn clear(&mut self, c: Rgba) {
        self.cmds.clear();
        self.background = c;
    }

    pub fn fill(&mut self, r: Rect, c: Rgba) {
        let r = r.intersect(&self.clip);
        if c.3 > 0 && r.w > 0.0 && r.h > 0.0 {
            self.cmds.push(Cmd::Fill(r, c));
        }
    }

    pub fn rrect(&mut self, r: Rect, radius: f32, c: Rgba) {
        if c.3 > 0 && r.w > 0.0 && r.h > 0.0 {
            self.cmds.push(Cmd::Round {
                r,
                radius: round(r, radius),
                stroke: 0.0,
                c,
            });
        }
    }

    /// A rounded outline `width` thick, inside `r`.
    pub fn rrect_stroke(&mut self, r: Rect, radius: f32, width: f32, c: Rgba) {
        if c.3 > 0 && r.w > 0.0 && r.h > 0.0 {
            self.cmds.push(Cmd::Round {
                r,
                radius: round(r, radius),
                stroke: width,
                c,
            });
        }
    }

    /// A straight line, `width` thick.
    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), width: f32, c: Rgba) {
        if c.3 > 0 {
            self.cmds.push(Cmd::Line { a, b, width, c });
        }
    }

    /// An image scaled into `r`, with rounded corners, faded by `alpha`.
    pub fn image(&mut self, img: &Arc<Pixmap>, r: Rect, radius: f32, alpha: f32) {
        let clip = r.intersect(&self.clip);
        if alpha > 0.0 && clip.w > 0.0 && clip.h > 0.0 {
            self.cmds.push(Cmd::Image {
                img: img.clone(),
                r,
                radius: round(r, radius),
                alpha: alpha.min(1.0),
                clip,
            });
        }
    }

    pub fn glyph(&mut self, key: CacheKey, x: i32, y: i32, c: Rgba) {
        if c.3 > 0 {
            let clip = self.clip;
            self.cmds.push(Cmd::Glyph { key, x, y, c, clip });
        }
    }
}

/// The corner radius to use for a rectangle.
fn round(r: Rect, radius: f32) -> f32 {
    let rad = (radius * ROUNDNESS).min(r.w / 2.0).min(r.h / 2.0);
    if rad < 0.5 { 0.0 } else { rad }
}

/// A decoded image as a premultiplied pixmap, scaled down to fit
/// `max_w` × `max_h`.
pub fn pixmap_from_image(img: &image::DynamicImage, max_w: u32, max_h: u32) -> Result<Pixmap> {
    let img = if img.width() > max_w || img.height() > max_h {
        img.resize(max_w, max_h, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut pm = Pixmap::new(w.max(1), h.max(1)).context("empty image")?;
    for (dst, src) in pm.pixels_mut().iter_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = src.0;
        let p = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
        *dst = PremultipliedColorU8::from_rgba(p(r), p(g), p(b), a)
            .unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
    Ok(pm)
}
