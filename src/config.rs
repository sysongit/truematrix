//! The settings file: `$XDG_CONFIG_HOME/truematrix/config.toml`.
//!
//! Every setting is optional. Command-line options and environment
//! variables win over the file, which wins over the defaults. `truematrix
//! config` shows where it is and what's in effect, and writes a commented
//! example when there's no file yet.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::tui::ImageMode;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Settings {
    /// Account data directory.
    pub data_dir: Option<PathBuf>,
    /// Image previews: auto, caca, graphics, halfblocks, off.
    pub images: Option<ImageMode>,
    /// Use the mouse in the interface.
    pub mouse: Option<bool>,
    /// Where `s` saves attachments.
    pub downloads: Option<PathBuf>,
    /// Keep the local data's key in the system keyring at login.
    pub keyring: Option<bool>,
    /// Which interface: auto, gui, tui.
    pub interface: Option<Interface>,
    /// The graphical interface's font for messages (default: the
    /// desktop's sans-serif font).
    pub font: Option<String>,
    /// Its font for everything else (default: the desktop's monospace).
    pub font_mono: Option<String>,
    /// The graphical interface's text size, in points at scale 1.
    pub font_size: Option<f32>,
    /// The window's scale (2 for a HiDPI screen; default: what the screen
    /// says).
    pub scale: Option<f32>,
    /// Draw the window with the GPU (default: when there's a real one).
    pub gpu: Option<bool>,
    /// The reaction `+` adds (an emoji or a `:shortcode:`).
    pub reaction: Option<String>,
    /// Black and white only: emphasis by bold, italics and inverted
    /// colours.
    pub high_contrast: Option<bool>,
}

/// Which interface to open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interface {
    /// The graphical one when there's a display ($WAYLAND_DISPLAY or
    /// $DISPLAY), else the terminal one.
    #[default]
    Auto,
    Gui,
    Tui,
}

impl Interface {
    /// Auto, decided.
    pub fn resolve(self) -> Interface {
        match self {
            Interface::Auto => {
                let set = |v| std::env::var_os(v).is_some_and(|v| !v.is_empty());
                if set("WAYLAND_DISPLAY") || set("DISPLAY") {
                    Interface::Gui
                } else {
                    Interface::Tui
                }
            }
            other => other,
        }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// The reaction `+` adds.
pub fn reaction() -> &'static str {
    get().reaction.as_deref().unwrap_or("👍")
}

/// Black and white only.
pub fn high_contrast() -> bool {
    get().high_contrast.unwrap_or(false)
}

/// The loaded settings (defaults until `load` ran).
pub fn get() -> &'static Settings {
    SETTINGS.get_or_init(Settings::default)
}

/// `$XDG_CONFIG_HOME/truematrix/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("truematrix").join("config.toml"))
}

/// Read the file (a missing one is fine) and make it the settings.
pub fn load(path: Option<&Path>) -> Result<()> {
    let settings = match path {
        Some(p) => read(p)?,
        None => Settings::default(),
    };
    let _ = SETTINGS.set(settings);
    Ok(())
}

fn read(path: &Path) -> Result<Settings> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut s: Settings =
        toml::from_str(&text).with_context(|| format!("in {}", path.display()))?;
    s.data_dir = s.data_dir.map(expand_home);
    s.downloads = s.downloads.map(expand_home);
    s.reaction = s
        .reaction
        .map(|r| crate::tui::actions::reaction_key(&r))
        .filter(|r| !r.is_empty());
    Ok(s)
}

/// `~/x` means in the home directory.
fn expand_home(p: PathBuf) -> PathBuf {
    match (p.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => p,
    }
}

/// Written by `truematrix config` when there's no file yet.
pub const EXAMPLE: &str = r#"# truematrix settings. Everything is optional; remove the # to use a line.
# Command-line options and TRUEMATRIX_* environment variables win over this.

# Where the account's data lives (default: ~/.local/share/truematrix).
# data-dir = "~/.local/share/truematrix"

# Image previews: "auto" (libcaca character art if img2txt is installed,
# else the terminal's graphics, else half blocks), "caca", "graphics",
# "halfblocks" or "off".
# images = "auto"

# Use the mouse (wheel scrolls, click selects). Without it, the terminal
# selects text without holding Shift.
# mouse = true

# Where `s` saves attachments (default: your downloads folder).
# downloads = "~/Downloads"

# Which interface: "auto" (a window when there's a display, else the
# terminal), "gui" or "tui". --gui / --tui choose for one run.
# interface = "auto"

# The window's fonts: for messages, for everything else, and the size
# (default: the desktop's sans-serif and monospace fonts, 14).
# font = "Inter"
# font-mono = "JetBrains Mono"
# font-size = 14

# How big the window draws everything: 2 on a HiDPI screen, 1.5 in
# between (default: what the desktop says). In the window, C-+ C-- C-0
# (or Ctrl and the wheel) change it until the next start.
# scale = 2

# The reaction + adds to a message: an emoji or a :shortcode:.
# reaction = "👍"

# Black and white only, in the terminal and the window: what colours set
# apart is bold, italic or inverted instead.
# high-contrast = true

# Draw the window with the GPU (OpenGL). Default: when there is one; false:
# never; true: even if OpenGL is emulated by the processor.
# gpu = true

# At login, keep the local data's key in the system keyring (no passphrase)
# when there is one. false: always choose a passphrase.
# keyring = true
"#;

/// Write the example if there's no file; returns whether it did.
pub fn write_example(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, EXAMPLE).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let s: Settings = toml::from_str("images = \"caca\"\nmouse = false\n").unwrap();
        assert_eq!(s.images, Some(ImageMode::Caca));
        assert_eq!(s.mouse, Some(false));
        // The example is all comments: valid, and sets nothing.
        let e: Settings = toml::from_str(EXAMPLE).unwrap();
        assert!(e.images.is_none() && e.mouse.is_none() && e.keyring.is_none());
        // Typos are errors, not silently ignored.
        assert!(toml::from_str::<Settings>("imagse = \"off\"").is_err());
    }
}
