//! Window key events, as the terminal interface's key events: the same
//! bindings then work in both interfaces.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use winit::event::KeyEvent as WinitKey;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

pub fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: mods,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

pub fn ch(c: char) -> KeyEvent {
    key(KeyCode::Char(c), KeyModifiers::NONE)
}

pub fn ctrl(c: char) -> KeyEvent {
    key(KeyCode::Char(c), KeyModifiers::CONTROL)
}

pub fn plain(code: KeyCode) -> KeyEvent {
    key(code, KeyModifiers::NONE)
}

/// What a key press means.
pub enum Input {
    Keys(Vec<KeyEvent>),
    /// Paste from the clipboard (C-S-v, S-Insert).
    Paste,
    /// Everything bigger (1), smaller (-1), or back to the setting (0).
    Zoom(i8),
}

pub fn translate(ev: &WinitKey, m: ModifiersState) -> Option<Input> {
    if !ev.state.is_pressed() {
        return None;
    }
    // C-+ (or C-=), C--, C-0: as in browsers.
    if m.control_key() && !m.alt_key() {
        let zoom = |k: &Key| match k {
            Key::Character(c) => match c.as_str() {
                "+" | "=" => Some(1),
                "-" | "_" => Some(-1),
                "0" => Some(0),
                _ => None,
            },
            _ => None,
        };
        if let Some(z) = zoom(&ev.logical_key).or_else(|| zoom(&ev.key_without_modifiers())) {
            return Some(Input::Zoom(z));
        }
    }
    let mut mods = KeyModifiers::NONE;
    if m.control_key() {
        mods |= KeyModifiers::CONTROL;
    }
    if m.alt_key() {
        mods |= KeyModifiers::ALT;
    }
    if m.shift_key() {
        mods |= KeyModifiers::SHIFT;
    }
    let code = match &ev.logical_key {
        Key::Named(n) => match n {
            NamedKey::Enter => KeyCode::Enter,
            NamedKey::Escape => KeyCode::Esc,
            NamedKey::Backspace => KeyCode::Backspace,
            NamedKey::Tab if m.shift_key() => KeyCode::BackTab,
            NamedKey::Tab => KeyCode::Tab,
            NamedKey::Delete => KeyCode::Delete,
            NamedKey::Insert if m.shift_key() => return Some(Input::Paste),
            NamedKey::Insert => KeyCode::Insert,
            NamedKey::Home => KeyCode::Home,
            NamedKey::End => KeyCode::End,
            NamedKey::PageUp => KeyCode::PageUp,
            NamedKey::PageDown => KeyCode::PageDown,
            NamedKey::ArrowUp => KeyCode::Up,
            NamedKey::ArrowDown => KeyCode::Down,
            NamedKey::ArrowLeft => KeyCode::Left,
            NamedKey::ArrowRight => KeyCode::Right,
            NamedKey::Space => KeyCode::Char(' '),
            NamedKey::F1 => KeyCode::F(1),
            NamedKey::F2 => KeyCode::F(2),
            NamedKey::F3 => KeyCode::F(3),
            NamedKey::F4 => KeyCode::F(4),
            NamedKey::F5 => KeyCode::F(5),
            NamedKey::F6 => KeyCode::F(6),
            NamedKey::F7 => KeyCode::F(7),
            NamedKey::F8 => KeyCode::F(8),
            NamedKey::F9 => KeyCode::F(9),
            NamedKey::F10 => KeyCode::F(10),
            NamedKey::F11 => KeyCode::F(11),
            NamedKey::F12 => KeyCode::F(12),
            _ => return None,
        },
        Key::Character(s) => {
            if m.control_key() || m.alt_key() {
                // C-S-v pastes, like terminals.
                let base = ev.key_without_modifiers();
                let base_char = match &base {
                    Key::Character(b) => b.chars().next(),
                    _ => None,
                };
                if m.control_key() && m.shift_key() && base_char == Some('v') {
                    return Some(Input::Paste);
                }
                // Prefer the character as typed (M-< is M-S-,), unless
                // Control turned it into a control code.
                let c = s.chars().next().filter(|c| !c.is_control()).or(base_char)?;
                let c = if m.control_key() {
                    c.to_ascii_lowercase()
                } else {
                    c
                };
                KeyCode::Char(c)
            } else {
                // Plain typing: the text it makes (dead keys, compose).
                let text = ev.text.as_ref().map(|t| t.as_str()).unwrap_or(s.as_str());
                let keys = text
                    .chars()
                    .filter(|c| !c.is_control())
                    .map(|c| key(KeyCode::Char(c), mods))
                    .collect::<Vec<_>>();
                return (!keys.is_empty()).then_some(Input::Keys(keys));
            }
        }
        _ => return None,
    };
    Some(Input::Keys(vec![key(code, mods)]))
}
