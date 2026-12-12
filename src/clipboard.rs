//! Copy text to the system clipboard.
//!
//! Tries the desktop's clipboard tools (wl-copy on Wayland, xclip or xsel
//! on X11), then falls back to OSC 52: an escape sequence asking the
//! terminal itself to set the clipboard, which also works over SSH in
//! terminals that allow it (most do; tmux passes it on with
//! `set -g set-clipboard on`).

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;

/// How the text reached the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub enum Via {
    Tool(&'static str),
    Terminal,
}

pub fn copy(text: &str) -> Via {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    let tools: [(&'static str, &[&str], bool); 3] = [
        ("wl-copy", &[], wayland),
        ("xclip", &["-selection", "clipboard"], x11),
        ("xsel", &["--clipboard", "--input"], x11),
    ];
    for (tool, args, usable) in tools {
        if usable && run(tool, args, text) {
            return Via::Tool(tool);
        }
    }
    osc52(text);
    Via::Terminal
}

/// Feed `text` to a clipboard tool. They fork a process that keeps serving
/// the clipboard; the one we start exits once it has read everything.
fn run(tool: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(text.as_bytes()).is_err()
    {
        let _ = child.kill();
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                return false;
            }
        }
    }
}

fn osc52(text: &str) {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    let _ = out.flush();
}
