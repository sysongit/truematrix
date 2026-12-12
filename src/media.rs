//! Attachments: describing, downloading, saving and uploading files.
//!
//! Everything about a received file (its name, size and type) comes from the
//! sender and is untrusted: names are reduced to a safe base name, and files
//! are never overwritten.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use matrix_sdk::Client;
use matrix_sdk::ruma::events::room::message::MessageType;

use crate::sanitize;

/// What we know about an attachment, for display.
pub struct Info {
    /// "image", "file", "audio", "video".
    pub what: &'static str,
    /// Safe to display; not necessarily safe as a file name (see
    /// [`safe_filename`]).
    pub name: String,
    pub caption: Option<String>,
    pub size: Option<u64>,
    pub dimensions: Option<(u64, u64)>,
}

impl Info {
    /// One-line description: `[image: cat.png, 800×600, 120 KB]`.
    pub fn describe(&self) -> String {
        let mut parts = vec![self.name.clone()];
        if let Some((w, h)) = self.dimensions {
            parts.push(format!("{w}×{h}"));
        }
        if let Some(s) = self.size {
            parts.push(human_size(s));
        }
        let mut s = format!("[{}: {}]", self.what, parts.join(", "));
        if let Some(c) = &self.caption {
            s.push('\n');
            s.push_str(c);
        }
        s
    }
}

/// The attachment in a message, if it has one.
pub fn info(msg: &MessageType) -> Option<Info> {
    let u = |v: Option<matrix_sdk::ruma::UInt>| v.map(u64::from);
    let (what, name, caption, size, dims) = match msg {
        MessageType::Image(c) => {
            let i = c.info.as_deref();
            (
                "image",
                c.filename(),
                c.caption(),
                i.and_then(|i| u(i.size)),
                i.and_then(|i| Some((u(i.width)?, u(i.height)?))),
            )
        }
        MessageType::Video(c) => {
            let i = c.info.as_deref();
            (
                "video",
                c.filename(),
                c.caption(),
                i.and_then(|i| u(i.size)),
                i.and_then(|i| Some((u(i.width)?, u(i.height)?))),
            )
        }
        MessageType::Audio(c) => (
            "audio",
            c.filename(),
            c.caption(),
            c.info.as_deref().and_then(|i| u(i.size)),
            None,
        ),
        MessageType::File(c) => (
            "file",
            c.filename(),
            c.caption(),
            c.info.as_deref().and_then(|i| u(i.size)),
            None,
        ),
        _ => return None,
    };
    Some(Info {
        what,
        name: sanitize::line(name),
        caption: caption.map(sanitize::multiline),
        size,
        dimensions: dims,
    })
}

/// Download (and decrypt) an attachment.
pub async fn download(client: &Client, msg: &MessageType) -> Result<Vec<u8>> {
    let media = client.media();
    let data = match msg {
        MessageType::Image(c) => media.get_file(c, true).await,
        MessageType::Video(c) => media.get_file(c, true).await,
        MessageType::Audio(c) => media.get_file(c, true).await,
        MessageType::File(c) => media.get_file(c, true).await,
        _ => bail!("this message has no attachment"),
    };
    data.context("downloading")?
        .context("the attachment has no content")
}

pub fn human_size(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.0} {}", UNITS[i])
    }
}

/// A file name that is safe to create: a plain base name without path
/// separators, control characters or leading dots, of reasonable length.
pub fn safe_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    // Keep the extension when shortening.
    const MAX: usize = 120;
    let cleaned = if cleaned.chars().count() > MAX {
        let (stem, ext) = split_ext(cleaned);
        let keep = MAX.saturating_sub(ext.chars().count());
        format!("{}{ext}", stem.chars().take(keep).collect::<String>())
    } else {
        cleaned.to_owned()
    };
    if cleaned.is_empty() {
        "attachment".into()
    } else {
        cleaned
    }
}

/// ("name", ".ext"); ext is empty when there is none.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 10 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Write `data` to a new file named after `name` in `dir`, adding " (1)",
/// " (2)"… instead of overwriting. Returns the path.
pub fn write_new(dir: &Path, name: &str, data: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = safe_filename(name);
    let (stem, ext) = split_ext(&name);
    for n in 0..1000 {
        let candidate = if n == 0 {
            dir.join(&name)
        } else {
            dir.join(format!("{stem} ({n}){ext}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(mut f) => {
                f.write_all(data)
                    .with_context(|| format!("writing {}", candidate.display()))?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", candidate.display())),
        }
    }
    bail!("too many files named {name} in {}", dir.display())
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Where "save" puts files: $XDG_DOWNLOAD_DIR, the Downloads entry of
/// user-dirs.dirs, ~/Downloads, or the home directory.
pub fn downloads_dir() -> PathBuf {
    if let Some(d) = &crate::config::get().downloads {
        return d.clone();
    }
    if let Some(d) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        return PathBuf::from(d);
    }
    let home = home().unwrap_or_else(|| PathBuf::from("."));
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(dirs) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
        for line in dirs.lines() {
            if let Some(v) = line.strip_prefix("XDG_DOWNLOAD_DIR=") {
                let v = v.trim().trim_matches('"');
                let path = match v.strip_prefix("$HOME") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(v),
                };
                if path.is_absolute() {
                    return path;
                }
            }
        }
    }
    let dl = home.join("Downloads");
    if dl.is_dir() { dl } else { home }
}

/// Where "open" puts files before handing them to another program: a
/// private directory, in memory when possible ($XDG_RUNTIME_DIR).
pub fn open_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .or_else(|| home().map(|h| h.join(".cache")))
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("truematrix-open")
}

/// Make sure the "open" directory exists and only we can read it.
pub fn prepare_open_dir() -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = open_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// File types that are fine to hand to the default application without
/// asking: documents and media. Anything else (scripts, archives, desktop
/// entries…) asks first. Judged by the extension, since that's what
/// decides which application runs.
pub fn opens_without_asking(path: &Path) -> bool {
    const SAFE: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "heic", "svg", "mp3", "ogg", "oga",
        "opus", "flac", "m4a", "wav", "mp4", "webm", "mkv", "mov", "pdf", "txt",
    ];
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SAFE.contains(&e.to_ascii_lowercase().as_str()))
}

/// Open a file with the desktop's default application, detached.
pub fn open_with_default_app(path: &Path) -> Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("running xdg-open")?;
    Ok(())
}

/// Expand a leading `~/` in a path the user typed.
pub fn expand_tilde(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ if p == "~" => home().unwrap_or_else(|| PathBuf::from(p)),
        _ => PathBuf::from(p),
    }
}

/// Decode an image with limits on dimensions and memory: images come from
/// other people.
pub fn decode_image(bytes: &[u8]) -> Result<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("reading the image")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(10_000);
    limits.max_image_height = Some(10_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().context("decoding the image")
}

/// For an image we send: its dimensions, and a JPEG thumbnail when it's
/// big (clients show that instead of downloading the original).
pub fn image_details(
    data: &[u8],
) -> Result<((u32, u32), Option<matrix_sdk::attachment::Thumbnail>)> {
    use matrix_sdk::ruma::UInt;
    const THUMB: u32 = 800;
    let img = decode_image(data)?;
    let dims = (img.width(), img.height());
    if dims.0 <= THUMB && dims.1 <= THUMB * 3 / 4 && data.len() <= 500_000 {
        return Ok((dims, None));
    }
    let small = img.thumbnail(THUMB, THUMB * 3 / 4).into_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&small)
        .context("making a thumbnail")?;
    let thumb = matrix_sdk::attachment::Thumbnail {
        width: UInt::from(small.width()),
        height: UInt::from(small.height()),
        size: UInt::new(out.len() as u64).unwrap_or_default(),
        content_type: mime::IMAGE_JPEG,
        data: out,
    };
    Ok((dims, Some(thumb)))
}

/// Metadata to send along with a file; the SDK doesn't fill in the size.
pub fn attachment_info(
    mime: &mime::Mime,
    size: u64,
    dims: Option<(u32, u32)>,
) -> matrix_sdk::attachment::AttachmentInfo {
    use matrix_sdk::attachment::{
        AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
    };
    let size = matrix_sdk::ruma::UInt::new(size);
    match mime.type_() {
        mime::IMAGE => AttachmentInfo::Image(BaseImageInfo {
            size,
            width: dims.map(|d| d.0.into()),
            height: dims.map(|d| d.1.into()),
            ..Default::default()
        }),
        mime::VIDEO => AttachmentInfo::Video(BaseVideoInfo {
            size,
            ..Default::default()
        }),
        mime::AUDIO => AttachmentInfo::Audio(BaseAudioInfo {
            size,
            ..Default::default()
        }),
        _ => AttachmentInfo::File(BaseFileInfo { size }),
    }
}

/// The MIME type to announce for a file we upload, from its extension.
pub fn guess_mime(path: &Path) -> mime::Mime {
    mime_guess::from_path(path).first_or_octet_stream()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames() {
        assert_eq!(safe_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_filename("..\\..\\x.exe"), "x.exe");
        assert_eq!(safe_filename(".bashrc"), "bashrc");
        assert_eq!(safe_filename("a\nb\u{1b}[31m.txt"), "a_b_[31m.txt");
        assert_eq!(safe_filename(""), "attachment");
        assert_eq!(safe_filename("/"), "attachment");
        assert_eq!(safe_filename("..."), "attachment");
        let long = format!("{}.png", "x".repeat(300));
        let s = safe_filename(&long);
        assert!(s.ends_with(".png") && s.chars().count() == 120);
    }

    #[test]
    fn no_overwrite() {
        let dir = std::env::temp_dir().join(format!("tm-test-{}", std::process::id()));
        let a = write_new(&dir, "f.txt", b"1").unwrap();
        let b = write_new(&dir, "f.txt", b"2").unwrap();
        let c = write_new(&dir, "noext", b"3").unwrap();
        let d = write_new(&dir, "noext", b"4").unwrap();
        assert_eq!(a.file_name().unwrap(), "f.txt");
        assert_eq!(b.file_name().unwrap(), "f (1).txt");
        assert_eq!(d.file_name().unwrap(), "noext (1)");
        assert_eq!(std::fs::read(&a).unwrap(), b"1");
        let _ = c;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1500), "1.5 KB");
        assert_eq!(human_size(120_000), "120 KB");
        assert_eq!(human_size(3_400_000), "3.4 MB");
    }
}
