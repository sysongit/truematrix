//! Drawing a frame with the processor: where OpenGL isn't available, or only
//! emulated.

use std::num::NonZeroU32;
use std::rc::Rc;

use anyhow::{Context, Result};
use cosmic_text::SwashContent;
use tiny_skia::{
    FillRule, FilterQuality, Paint, Path, PathBuilder, Pattern, Pixmap, PremultipliedColorU8,
    Rect as SkRect, SpreadMode, Stroke, Transform,
};
use winit::raw_window_handle::HasWindowHandle;
use winit::window::Window;

use super::paint::{Canvas, Cmd, Rect, Rgba};
use super::text::Fonts;

pub struct Painter {
    /// On Wayland, winit waits for the compositor before the next frame.
    pub paced: bool,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    pm: Pixmap,
}

impl Painter {
    pub fn new(window: Rc<Window>) -> Result<Self> {
        let ctx = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("drawing in the window")?;
        let paced = matches!(
            window.window_handle().map(|h| h.as_raw()),
            Ok(winit::raw_window_handle::RawWindowHandle::Wayland(_))
        );
        let surface = softbuffer::Surface::new(&ctx, window)
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("drawing in the window")?;
        let pm = Pixmap::new(1, 1).context("a pixel buffer")?;
        Ok(Painter { paced, surface, pm })
    }

    pub fn draw(&mut self, c: &Canvas, fonts: &mut Fonts, window: &Window) -> Result<()> {
        let (w, h) = c.size();
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return Ok(());
        };
        if self.pm.width() != w || self.pm.height() != h {
            self.surface
                .resize(nw, nh)
                .map_err(|e| anyhow::anyhow!("resizing: {e}"))?;
            self.pm = Pixmap::new(w, h).context("a pixel buffer")?;
        }
        render(&mut self.pm, c, fonts);
        let mut buf = self
            .surface
            .buffer_mut()
            .map_err(|e| anyhow::anyhow!("drawing: {e}"))?;
        for (d, p) in buf.iter_mut().zip(self.pm.pixels()) {
            *d = (p.red() as u32) << 16 | (p.green() as u32) << 8 | p.blue() as u32;
        }
        window.pre_present_notify();
        buf.present().map_err(|e| anyhow::anyhow!("drawing: {e}"))
    }
}

fn color(c: Rgba) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.0, c.1, c.2, c.3)
}

fn paint(c: Rgba, anti_alias: bool) -> Paint<'static> {
    let mut p = Paint {
        anti_alias,
        ..Default::default()
    };
    p.set_color(color(c));
    p
}

fn sk(r: &Rect) -> Option<SkRect> {
    SkRect::from_xywh(r.x, r.y, r.w, r.h)
}

fn render(pm: &mut Pixmap, c: &Canvas, fonts: &mut Fonts) {
    let id = Transform::identity();
    pm.fill(color(c.background));
    for cmd in &c.cmds {
        match cmd {
            Cmd::Fill(r, c) => {
                if let Some(r) = sk(r) {
                    pm.fill_rect(r, &paint(*c, false), id, None);
                }
            }
            Cmd::Round {
                r,
                radius,
                stroke,
                c,
            } => {
                if *stroke > 0.0 {
                    let stroke = Stroke {
                        width: *stroke,
                        ..Default::default()
                    };
                    if let Some(p) = rounded(r.inset(stroke.width / 2.0), *radius) {
                        pm.stroke_path(&p, &paint(*c, true), &stroke, id, None);
                    }
                } else if let Some(p) = rounded(*r, *radius) {
                    pm.fill_path(&p, &paint(*c, true), FillRule::Winding, id, None);
                }
            }
            Cmd::Line { a, b, width, c } => {
                let mut pb = PathBuilder::new();
                pb.move_to(a.0, a.1);
                pb.line_to(b.0, b.1);
                let stroke = Stroke {
                    width: *width,
                    line_cap: tiny_skia::LineCap::Round,
                    ..Default::default()
                };
                if let Some(p) = pb.finish() {
                    pm.stroke_path(&p, &paint(*c, true), &stroke, id, None);
                }
            }
            Cmd::Image {
                img,
                r,
                radius,
                alpha,
                clip,
            } => image(pm, img, *r, *radius, *alpha, *clip),
            Cmd::Glyph { key, x, y, c, clip } => {
                let Some(img) = fonts.glyph(*key) else {
                    continue;
                };
                let (ox, oy) = (x + img.placement.left, y - img.placement.top);
                let (w, h) = (img.placement.width as i32, img.placement.height as i32);
                for yy in 0..h {
                    for xx in 0..w {
                        let i = (yy * w + xx) as usize;
                        let (px, a) = match img.content {
                            SwashContent::Mask => (*c, img.data[i]),
                            SwashContent::Color => {
                                let d = &img.data[i * 4..i * 4 + 4];
                                (Rgba(d[0], d[1], d[2], d[3]), c.3)
                            }
                            SwashContent::SubpixelMask => continue,
                        };
                        blend(pm, clip, ox + xx, oy + yy, px, a);
                    }
                }
            }
        }
    }
}

fn image(pm: &mut Pixmap, img: &Pixmap, r: Rect, radius: f32, alpha: f32, clip: Rect) {
    let id = Transform::identity();
    let (sx, sy) = (r.w / img.width() as f32, r.h / img.height() as f32);
    let p = Paint {
        shader: Pattern::new(
            img.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Bilinear,
            alpha,
            Transform::from_row(sx, 0.0, 0.0, sy, r.x, r.y),
        ),
        anti_alias: true,
        ..Default::default()
    };
    let mask = (clip != r).then(|| {
        let mut m =
            tiny_skia::Mask::new(pm.width(), pm.height()).expect("a mask the buffer's size");
        if let Some(cp) = sk(&clip).map(PathBuilder::from_rect) {
            m.fill_path(&cp, FillRule::Winding, false, id);
        }
        m
    });
    if let Some(path) = rounded(r, radius) {
        pm.fill_path(&path, &p, FillRule::Winding, id, mask.as_ref());
    }
}

/// Blend one pixel of colour `c` with coverage `a` (0..255).
#[inline]
fn blend(pm: &mut Pixmap, clip: &Rect, x: i32, y: i32, c: Rgba, a: u8) {
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    if a == 0 || x < 0 || y < 0 || x >= w || y >= h || !clip.contains((x as f32, y as f32)) {
        return;
    }
    let dst = &mut pm.pixels_mut()[(y * w + x) as usize];
    let sa = (a as u32 * c.3 as u32 + 127) / 255;
    let inv = 255 - sa;
    let mix = |s: u8, d: u8| ((s as u32 * sa + d as u32 * inv + 127) / 255) as u8;
    let out_a = (sa + (dst.alpha() as u32 * inv + 127) / 255) as u8;
    *dst = PremultipliedColorU8::from_rgba(
        mix(c.0, dst.red()),
        mix(c.1, dst.green()),
        mix(c.2, dst.blue()),
        out_a,
    )
    .unwrap_or(*dst);
}

fn rounded(r: Rect, rad: f32) -> Option<Path> {
    if rad <= 0.0 {
        return sk(&r).map(PathBuilder::from_rect);
    }
    // A cubic's control points at this distance make a near-circular arc.
    let k = rad * 0.447_715;
    let (x, y, rr, b) = (r.x, r.y, r.right(), r.bottom());
    let mut pb = PathBuilder::new();
    pb.move_to(x + rad, y);
    pb.line_to(rr - rad, y);
    pb.cubic_to(rr - k, y, rr, y + k, rr, y + rad);
    pb.line_to(rr, b - rad);
    pb.cubic_to(rr, b - k, rr - k, b, rr - rad, b);
    pb.line_to(x + rad, b);
    pb.cubic_to(x + k, b, x, b - k, x, b - rad);
    pb.line_to(x, y + rad);
    pb.cubic_to(x, y + k, x + k, y, x + rad, y);
    pb.close();
    pb.finish()
}
