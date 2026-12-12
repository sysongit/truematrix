//! Images through libcaca's tools: `img2txt` draws coloured character art
//! for the timeline, `cacaview` shows an image full screen.
//!
//! Both read a BMP truematrix writes after decoding the image itself (with
//! the usual size limits): every libcaca build reads BMP, and the tools
//! never see the sender's original bytes. The files go in a private
//! directory and are removed right after.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::DynamicImage;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Whether `tool` is on the PATH.
pub fn has(tool: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|d| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(d.join(tool))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// A BMP copy of `img` in the private temporary directory.
pub fn write_bmp(img: &DynamicImage) -> Result<TempFile> {
    let dir = crate::media::prepare_open_dir()?;
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut data = std::io::Cursor::new(Vec::new());
    img.to_rgb8()
        .write_to(&mut data, image::ImageFormat::Bmp)
        .context("converting the image")?;
    let path = crate::media::write_new(&dir, &format!("view-{name}.bmp"), data.get_ref())?;
    Ok(TempFile(path))
}

/// Removed when dropped.
pub struct TempFile(pub PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The preview size in cells: fits `max_cols` × `max_rows`, keeps the
/// aspect ratio (a cell is about twice as tall as wide), never upscales
/// past one pixel per column.
pub fn cells(w: u32, h: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    let mut cols = (max_cols as f64).min(w);
    let mut rows = (h * cols / w / 2.0).ceil();
    if rows > max_rows as f64 {
        rows = max_rows as f64;
        cols = (w * rows * 2.0 / h).round().min(max_cols as f64);
    }
    (cols.max(1.0) as u16, rows.max(1.0) as u16)
}

/// Character art for `img`, `cols` × `rows` cells.
pub fn render(img: &DynamicImage, cols: u16, rows: u16) -> Result<Vec<Line<'static>>> {
    // img2txt resamples anyway; a smaller file is quicker to write and read.
    let small = img.thumbnail(u32::from(cols) * 4, u32::from(rows) * 8);
    let file = write_bmp(&small)?;
    let out = run_img2txt(&file.0, cols, rows)?;
    Ok(parse_ansi(&out, cols as usize))
}

fn run_img2txt(path: &Path, cols: u16, rows: u16) -> Result<String> {
    let mut child = Command::new("img2txt")
        .args([
            "-W",
            &cols.to_string(),
            "-H",
            &rows.to_string(),
            "-f",
            "utf8",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running img2txt")?;
    let mut stdout = child.stdout.take().context("img2txt output")?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.by_ref().take(1 << 20).read_to_end(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            bail!("img2txt took too long");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        bail!("img2txt failed");
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// img2txt's output (SGR colour codes and text) as styled lines, keeping
/// only printable characters, at most `width` per line.
pub fn parse_ansi(s: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for raw in s.lines() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut style = Style::new();
        let mut text = String::new();
        let mut n = 0;
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() != Some(&'[') {
                    continue;
                }
                chars.next();
                let mut params = String::new();
                for p in chars.by_ref() {
                    if p.is_ascii_digit() || p == ';' {
                        params.push(p);
                    } else {
                        if p == 'm' {
                            if !text.is_empty() {
                                spans.push(Span::styled(std::mem::take(&mut text), style));
                            }
                            style = sgr(style, &params);
                        }
                        break;
                    }
                }
                continue;
            }
            if c.is_control() || n >= width {
                continue;
            }
            text.push(c);
            n += 1;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, style));
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn sgr(mut style: Style, params: &str) -> Style {
    const BASE: [Color; 8] = [
        Color::Black,
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Blue,
        Color::Magenta,
        Color::Cyan,
        Color::Gray,
    ];
    const BRIGHT: [Color; 8] = [
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
    ];
    let nums: Vec<u16> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let mut i = 0;
    while i < nums.len() {
        match nums[i] {
            0 => style = Style::new(),
            n @ 30..=37 => style = style.fg(BASE[(n - 30) as usize]),
            n @ 90..=97 => style = style.fg(BRIGHT[(n - 90) as usize]),
            n @ 40..=47 => style = style.bg(BASE[(n - 40) as usize]),
            n @ 100..=107 => style = style.bg(BRIGHT[(n - 100) as usize]),
            39 => style = style.fg(Color::Reset),
            49 => style = style.bg(Color::Reset),
            n @ (38 | 48) if nums.get(i + 1) == Some(&5) => {
                let c = Color::Indexed(nums.get(i + 2).copied().unwrap_or(0).min(255) as u8);
                style = if n == 38 { style.fg(c) } else { style.bg(c) };
                i += 2;
            }
            _ => {}
        }
        i += 1;
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        // Wide image: full width, half the rows of a square-pixel mapping.
        assert_eq!(cells(800, 400, 48, 14), (48, 12));
        // Tall image: limited by rows.
        assert_eq!(cells(400, 800, 48, 14), (14, 14));
        // Tiny image: not upscaled.
        assert_eq!(cells(10, 10, 48, 14), (10, 5));
    }

    #[test]
    fn parses() {
        let l = parse_ansi("\x1b[0;36;44m;\x1b[0;1;30;90;44m%%\x1b[0m\x07x\n", 10);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].spans[0].content, ";");
        assert_eq!(l[0].spans[0].style.fg, Some(Color::Cyan));
        assert_eq!(l[0].spans[1].style.fg, Some(Color::DarkGray));
        assert_eq!(l[0].spans[1].content, "%%");
        assert_eq!(l[0].spans[2].content, "x");
        assert_eq!(parse_ansi("abcdef", 3)[0].spans[0].content, "abc");
    }
}
