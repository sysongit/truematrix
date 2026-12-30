//! Text: system fonts, shaping and wrapping (cosmic-text), glyphs put
//! on the canvas. Laid-out text is cached between frames, since
//! nearly everything on screen stays the same from one frame to the next.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use cosmic_text::{
    Attrs, Buffer, CacheKey, Cursor, Family, FontSystem, Metrics, Shaping, Style as FontStyle,
    SwashCache, SwashImage, Weight,
};

use super::paint::{Canvas, Rgba};

/// How a piece of text looks. Sizes are logical pixels (at scale 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub color: Rgba,
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub underline: bool,
    pub strike: bool,
    /// A box behind the text (inline code, spoilers).
    pub bg: Option<Rgba>,
    /// Not drawn (a spoiler): only its box shows.
    pub hidden: bool,
}

impl Style {
    pub const fn new(color: Rgba, size: f32) -> Self {
        Style {
            color,
            size,
            bold: false,
            italic: false,
            // The interface is monospaced; message text is `sans`.
            mono: true,
            underline: false,
            strike: false,
            bg: None,
            hidden: false,
        }
    }
    pub const fn sans(mut self) -> Self {
        self.mono = false;
        self
    }
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }
    pub const fn color(mut self, c: Rgba) -> Self {
        self.color = c;
        self
    }

    fn hash_into(&self, h: &mut impl Hasher) {
        (self.color.0, self.color.1, self.color.2, self.color.3).hash(h);
        self.size.to_bits().hash(h);
        (
            self.bold,
            self.italic,
            self.mono,
            self.underline,
            self.strike,
            self.hidden,
        )
            .hash(h);
        self.bg.map(|c| (c.0, c.1, c.2, c.3)).hash(h);
    }
}

/// Laid-out text, ready to draw. Sizes are device pixels.
pub struct Text {
    buf: Buffer,
    styles: Vec<Style>,
    pub w: f32,
    pub h: f32,
}

impl Text {
    /// The top of each visual line.
    pub fn line_tops(&self) -> Vec<f32> {
        self.buf.layout_runs().map(|r| r.line_top).collect()
    }

    /// The character offset nearest to (x, y) (relative to the text's
    /// top-left), counting a newline as one character.
    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        let c = self.buf.hit(x, y)?;
        Some(self.char_index(c))
    }

    fn char_index(&self, c: Cursor) -> usize {
        let mut n = 0;
        for (i, line) in self.buf.lines.iter().enumerate() {
            if i == c.line {
                return n + line.text()[..c.index.min(line.text().len())]
                    .chars()
                    .count();
            }
            n += line.text().chars().count() + 1;
        }
        n
    }

    /// Where the character at `at` (counted as in `hit`) starts: (x, top
    /// of its line, line height).
    pub fn caret(&self, at: usize) -> (f32, f32, f32) {
        // Which source line, and the byte offset in it.
        let mut left = at;
        let mut line_i = 0;
        let mut byte = 0;
        for (i, line) in self.buf.lines.iter().enumerate() {
            let len = line.text().chars().count();
            if left <= len {
                line_i = i;
                byte = line
                    .text()
                    .char_indices()
                    .nth(left)
                    .map_or(line.text().len(), |(b, _)| b);
                break;
            }
            left -= len + 1;
            line_i = i + 1;
        }
        let mut last = None;
        for run in self.buf.layout_runs() {
            if run.line_i != line_i {
                if run.line_i > line_i {
                    break;
                }
                continue;
            }
            last = Some((run.line_w, run.line_top, run.line_height));
            for g in run.glyphs {
                if byte >= g.start && byte < g.end {
                    return (g.x, run.line_top, run.line_height);
                }
            }
            // At the end of this visual line, if the next one doesn't
            // start here.
            if let Some(g) = run.glyphs.last()
                && byte == g.end
                && byte == run.text.len()
            {
                return (g.x + g.w, run.line_top, run.line_height);
            }
        }
        match last {
            Some((w, top, h)) => (w, top, h),
            None => (0.0, 0.0, self.buf.metrics().line_height),
        }
    }
}

pub struct Fonts {
    pub fs: FontSystem,
    cache: SwashCache,
    family: String,
    mono: String,
    /// A colour emoji font, if there's one.
    emoji: Option<String>,
    pub scale: f32,
    /// Black and white: colour turns into bold or italic.
    pub high_contrast: bool,
    layouts: HashMap<u64, (Rc<Text>, u64)>,
    frame: u64,
}

/// Monospaced text is drawn this much smaller.
const MONO_SCALE: f32 = 0.92;

/// The fonts, loaded on another thread.
pub struct Loaded {
    fs: FontSystem,
    family: String,
    mono: String,
    emoji: Option<String>,
}

impl Fonts {
    /// Loads the system's fonts: slow-ish (a few hundred ms with many
    /// fonts), so it's started early, on its own thread; `Fonts::new` then.
    pub fn load(family: Option<String>, mono: Option<String>) -> Loaded {
        let mut fs = FontSystem::new();
        // The configured one, else the desktop's.
        let family = family
            .filter(|f| has_family(&fs, f))
            .or_else(|| desktop_font("sans-serif").filter(|f| has_family(&fs, f)))
            .or_else(|| {
                [
                    "Noto Sans",
                    "Cantarell",
                    "DejaVu Sans",
                    "Liberation Sans",
                    "Roboto",
                    "Open Sans",
                ]
                .into_iter()
                .find(|f| has_family(&fs, f))
                .map(str::to_owned)
            })
            .unwrap_or_else(|| "sans-serif".to_owned());
        let mono = mono
            .filter(|f| has_family(&fs, f))
            .or_else(|| desktop_font("monospace").filter(|f| has_family(&fs, f)))
            .or_else(|| {
                [
                    "DejaVu Sans Mono",
                    "Noto Sans Mono",
                    "Liberation Mono",
                    "Source Code Pro",
                ]
                .into_iter()
                .find(|f| has_family(&fs, f))
                .map(str::to_owned)
            })
            .unwrap_or_else(|| "monospace".to_owned());
        tracing::info!("fonts: {family}, {mono}");
        fs.db_mut().set_sans_serif_family(family.clone());
        fs.db_mut().set_monospace_family(mono.clone());
        // Fallback may find a plain symbol font first: emoji go to this one.
        let emoji = [
            "Noto Color Emoji",
            "Twemoji",
            "JoyPixels",
            "Apple Color Emoji",
            "EmojiOne Color",
            "Segoe UI Emoji",
        ]
        .into_iter()
        .find(|f| has_family(&fs, f))
        .map(str::to_owned);
        Loaded {
            fs,
            family,
            mono,
            emoji,
        }
    }

    pub fn new(
        Loaded {
            fs,
            family,
            mono,
            emoji,
        }: Loaded,
    ) -> Self {
        Fonts {
            fs,
            cache: SwashCache::new(),
            family,
            mono,
            emoji,
            scale: 1.0,
            high_contrast: false,
            layouts: HashMap::new(),
            frame: 0,
        }
    }

    /// Forget layouts that weren't used for a while.
    pub fn end_frame(&mut self) {
        self.frame += 1;
        let frame = self.frame;
        if self.layouts.len() > 4000 {
            self.layouts.retain(|_, (_, f)| frame - *f < 30);
        }
    }

    /// Lay out styled pieces of text, wrapped at `width` device pixels if
    /// given.
    pub fn layout<S: AsRef<str>>(&mut self, spans: &[(S, Style)], width: Option<f32>) -> Rc<Text> {
        let mut h = std::hash::DefaultHasher::new();
        for (t, s) in spans {
            t.as_ref().hash(&mut h);
            s.hash_into(&mut h);
        }
        width.map(f32::to_bits).hash(&mut h);
        self.scale.to_bits().hash(&mut h);
        let key = h.finish();
        let frame = self.frame;
        if let Some((t, f)) = self.layouts.get_mut(&key) {
            *f = frame;
            return t.clone();
        }
        let t = Rc::new(self.shape(spans, width));
        self.layouts.insert(key, (t.clone(), frame));
        t
    }

    /// One line of text in one style.
    pub fn line(&mut self, text: &str, style: Style) -> Rc<Text> {
        self.layout(&[(text, style)], None)
    }

    /// One line, cut short with "…" to fit `max` device pixels.
    pub fn line_fit(&mut self, text: &str, style: Style, max: f32) -> Rc<Text> {
        let full = self.line(text, style);
        if full.w <= max || text.is_empty() {
            return full;
        }
        let chars: Vec<char> = text.chars().collect();
        let (mut lo, mut hi) = (0, chars.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let s: String = chars[..mid].iter().collect::<String>() + "…";
            if self.line(&s, style).w <= max {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let s: String = chars[..lo].iter().collect::<String>().trim_end().to_owned() + "…";
        self.line(&s, style)
    }

    fn shape<S: AsRef<str>>(&mut self, spans: &[(S, Style)], width: Option<f32>) -> Text {
        let scale = self.scale;
        let base = spans.first().map_or(14.0, |s| s.1.size) * scale;
        let metrics = |size: f32| Metrics::new(size, (size * 1.36).round());
        let mut buf = Buffer::new_empty(metrics(base));
        buf.set_size(width.map(|w| w.max(1.0)), None);
        let family = self.family.clone();
        let mono = self.mono.clone();
        let emoji_family = self.emoji.clone();
        let hc = self.high_contrast;
        let attrs = |s: &Style, i: usize, emoji: bool| {
            let s = &if hc { contrast(*s) } else { *s };
            let mut a = Attrs::new()
                .family(match &emoji_family {
                    Some(e) if emoji => Family::Name(e),
                    _ if s.mono => Family::Name(&mono),
                    _ => Family::Name(&family),
                })
                .color(cosmic_text::Color::rgba(
                    s.color.0, s.color.1, s.color.2, s.color.3,
                ))
                .metadata(i)
                // Monospace runs large: a step down sits with the rest.
                .metrics(metrics(
                    s.size * scale * if s.mono { MONO_SCALE } else { 1.0 },
                ));
            if s.bold {
                a = a.weight(Weight::SEMIBOLD);
            }
            if s.italic {
                a = a.style(FontStyle::Italic);
            }
            a
        };
        let default = spans
            .first()
            .map(|s| s.1)
            .unwrap_or(Style::new(Rgba(255, 255, 255, 255), 14.0));
        // Each span, cut where it goes in and out of emoji.
        let mut pieces: Vec<(&str, usize, bool)> = Vec::new();
        for (i, (t, _)) in spans.iter().enumerate() {
            let t = t.as_ref();
            let mut start = 0;
            let mut cur: Option<bool> = None;
            for (b, c) in t.char_indices() {
                // Joiners and variation selectors stay with what's before.
                let e = if matches!(c, '\u{200d}' | '\u{fe0f}' | '\u{20e3}') {
                    cur.unwrap_or(false)
                } else {
                    is_emoji(c)
                };
                if cur.is_some_and(|x| x != e) {
                    pieces.push((&t[start..b], i, cur.unwrap_or(false)));
                    start = b;
                }
                cur = Some(e);
            }
            pieces.push((&t[start..], i, cur.unwrap_or(false)));
        }
        buf.set_rich_text(
            pieces
                .iter()
                .map(|&(t, i, e)| (t, attrs(&spans[i].1, i, e))),
            &attrs(&default, 0, false),
            Shaping::Advanced,
            None,
        );
        buf.shape_until_scroll(&mut self.fs, false);
        let mut w: f32 = 0.0;
        let mut h: f32 = 0.0;
        for run in buf.layout_runs() {
            w = w.max(run.line_w);
            h = h.max(run.line_top + run.line_height);
        }
        Text {
            buf,
            styles: spans.iter().map(|s| s.1).collect(),
            w,
            h,
        }
    }

    /// Draw at (x, y), the text's top-left, faded by `alpha`.
    pub fn draw(&self, c: &mut Canvas, t: &Text, x: f32, y: f32, alpha: f32) {
        if y > c.clip.bottom() || y + t.h < c.clip.y {
            return;
        }
        for run in t.buf.layout_runs() {
            let top = y + run.line_top;
            if top > c.clip.bottom() || top + run.line_height < c.clip.y {
                continue;
            }
            // Boxes and lines first, then glyphs over them.
            for g in run.glyphs {
                let Some(s) = t.styles.get(g.metadata) else {
                    continue;
                };
                if let Some(bg) = s.bg {
                    let pad = (g.font_size * 0.08).round();
                    c.fill(
                        super::paint::Rect::new(
                            (x + g.x).floor(),
                            top + pad,
                            (g.w + 1.0).ceil(),
                            run.line_height - 2.0 * pad,
                        ),
                        bg.alpha(alpha),
                    );
                }
                let thick = (g.font_size / 14.0).max(1.0).round();
                if s.underline {
                    c.ink(
                        super::paint::Rect::new(
                            (x + g.x).floor(),
                            (y + run.line_y + g.font_size * 0.14).round(),
                            g.w.ceil(),
                            thick,
                        ),
                        s.color.alpha(alpha),
                    );
                }
                if s.strike {
                    c.ink(
                        super::paint::Rect::new(
                            (x + g.x).floor(),
                            (y + run.line_y - g.font_size * 0.3).round(),
                            g.w.ceil(),
                            thick,
                        ),
                        s.color.alpha(alpha),
                    );
                }
            }
            for g in run.glyphs {
                let Some(s) = t.styles.get(g.metadata) else {
                    continue;
                };
                if s.hidden {
                    continue;
                }
                let color = s.color.alpha(alpha);
                let pg = g.physical((x, y + run.line_y), 1.0);
                c.glyph(pg.cache_key, pg.x, pg.y, color);
            }
        }
    }

    /// A glyph's pixels, kept for the next time.
    pub fn glyph(&mut self, key: CacheKey) -> Option<&SwashImage> {
        self.cache.get_image(&mut self.fs, key).as_ref()
    }

    /// A glyph's pixels, for a caller that keeps them itself.
    pub fn glyph_once(&mut self, key: CacheKey) -> Option<SwashImage> {
        self.cache.get_image_uncached(&mut self.fs, key)
    }
}

/// What colour said, said in black and white: coloured text bold, faint
/// interface text italic.
fn contrast(mut s: Style) -> Style {
    let Rgba(r, g, b, _) = s.color;
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    if hi - lo > 40 {
        s.bold = true;
    }
    if s.mono && super::paint::luma(s.color) < 0.5 {
        s.italic = true;
    }
    s
}

/// Characters drawn as emoji.
fn is_emoji(c: char) -> bool {
    matches!(c as u32,
        0x1F000..=0x1FAFF | 0x2600..=0x26FF | 0x2700..=0x27BF | 0x2B50 | 0x2B55
        | 0x2934 | 0x2935 | 0x3030 | 0x303D | 0x3297 | 0x3299)
        && !matches!(c, '✓' | '✗' | '✔' | '✕' | '✖')
}

fn has_family(fs: &FontSystem, family: &str) -> bool {
    fs.db().faces().any(|f| {
        f.families
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(family))
    })
}

/// The desktop's font for a generic family, as fontconfig resolves it.
fn desktop_font(generic: &str) -> Option<String> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", generic])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!name.is_empty()).then_some(name)
}
