//! The look: dark greys, off-white text, colour only where it means
//! something (who wrote, unread, warnings, networks).

use ratatui::style::Color;

use super::paint::Rgba;

/// Flat slabs of grey, darkest at the edges of the window.
/// The conversation.
pub const BG: Rgba = Rgba::hex(0x1f1f1e);
/// The room list.
pub const SIDE: Rgba = Rgba::hex(0x191918);
/// Top and bottom bars.
pub const BAR: Rgba = Rgba::hex(0x141413);
/// The composer, and what opens on top: dialogs, popups.
pub const SLAB: Rgba = Rgba::hex(0x262625);
pub const SLAB_HI: Rgba = Rgba::hex(0x2e2e2c);
/// The room list's selected room.
pub const SIDE_SEL: Rgba = Rgba::hex(0x252524);

pub const TEXT: Rgba = Rgba::hex(0xd8d5cf);
pub const BRIGHT: Rgba = Rgba::hex(0xf0ede7);
pub const DIM: Rgba = Rgba::hex(0x8a8781);
pub const FAINT: Rgba = Rgba::hex(0x575550);

/// Key hints: almost neutral, a little cool.
pub const ACCENT: Rgba = Rgba::hex(0xb4c0c2);
pub const LINK: Rgba = Rgba::hex(0x9fb0cf);
/// Colours are few and quiet.
pub const RED: Rgba = Rgba::hex(0xc9867f);
pub const GREEN: Rgba = Rgba::hex(0x9bb594);
pub const YELLOW: Rgba = Rgba::hex(0xc9b386);
pub const MAGENTA: Rgba = Rgba::hex(0xb69cbd);
pub const CYAN: Rgba = Rgba::hex(0x8eaeb3);

pub const HOVER: Rgba = Rgba(255, 255, 255, 9);
/// Under a message the pointer is on (not shown in high contrast).
pub const ROW_HOVER: Rgba = Rgba(254, 254, 254, 9);
pub const PRESSED: Rgba = Rgba(255, 255, 255, 18);
pub const SELECTED: Rgba = Rgba(255, 255, 255, 14);
/// A selected message: a warm slab.
pub const SELECTED_MSG: Rgba = Rgba::hex(0x282622);

/// Text sizes (logical pixels).
pub const TITLE: f32 = 13.5;
pub const BODY: f32 = 13.0;
pub const LABEL: f32 = 12.0;
pub const SMALL: f32 = 11.0;
pub const TINY: f32 = 10.0;

/// A colour toned down to sit with the greys (names, networks).
pub fn soft(c: Rgba) -> Rgba {
    c.mix(TEXT, 0.45)
}

/// A terminal colour (as the terminal interface uses them) in RGB.
pub fn rgb(c: Color) -> Rgba {
    match c {
        Color::Rgb(r, g, b) => Rgba(r, g, b, 255),
        Color::Indexed(i) => indexed(i),
        Color::Black => Rgba::hex(0x000000),
        Color::Red => RED,
        Color::Green => GREEN,
        Color::Yellow => YELLOW,
        Color::Blue => Rgba::hex(0x5f87d7),
        Color::Magenta => MAGENTA,
        Color::Cyan => CYAN,
        Color::Gray => Rgba::hex(0xc0c0c0),
        Color::DarkGray => FAINT,
        Color::LightRed => Rgba::hex(0xff8a80),
        Color::LightGreen => Rgba::hex(0x9be39b),
        Color::LightYellow => Rgba::hex(0xf2dc8c),
        Color::LightBlue => Rgba::hex(0x8fb4ff),
        Color::LightMagenta => Rgba::hex(0xe8a8f0),
        Color::LightCyan => ACCENT,
        Color::White => BRIGHT,
        Color::Reset => TEXT,
    }
}

/// The xterm 256-colour palette.
fn indexed(i: u8) -> Rgba {
    match i {
        0..=15 => rgb([
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ][i as usize]),
        16..=231 => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Rgba(level(i / 36), level((i / 6) % 6), level(i % 6), 255)
        }
        232..=255 => {
            let v = 8 + (i - 232) * 10;
            Rgba(v, v, v, 255)
        }
    }
}

/// Interface text in lowercase. Only words of plain prose: names, IDs,
/// paths and the like (anything with a capital past the first letter, or
/// digits and punctuation inside) keep their case.
pub fn lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let core = word.trim_matches(|c: char| !c.is_alphanumeric());
        let plain = !core.is_empty()
            && core
                .chars()
                .all(|c| c.is_alphabetic() || c == '\'' || c == '’' || c == '-')
            && core.chars().skip(1).all(|c| !c.is_uppercase())
            && !word.contains(['/', '@', '#', '!', ':', '.'][..].as_ref())
            || word == "C-x"
            || word.starts_with("C-")
            || word.starts_with("M-");
        if plain {
            out.push_str(&word.to_lowercase());
        } else {
            out.push_str(word);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::lower;

    #[test]
    fn lowercase_keeps_identifiers() {
        assert_eq!(lower("Joined #Rust:matrix.org"), "joined #Rust:matrix.org");
        assert_eq!(
            lower("Saved /home/Alex/Downloads/A.png"),
            "saved /home/Alex/Downloads/A.png"
        );
        assert_eq!(lower("Quit with C-x C-c"), "quit with c-x c-c");
        assert_eq!(
            lower("Invited @Bob:example.org"),
            "invited @Bob:example.org"
        );
        assert_eq!(
            lower("Can't reply to this message"),
            "can't reply to this message"
        );
        assert_eq!(lower("Verify with DM, OK?"), "verify with DM, OK?");
    }
}
