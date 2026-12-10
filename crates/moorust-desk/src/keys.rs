//! The keyboard: from key codes to what programs read. US, Dvorak or Colemak.

use std::sync::atomic::{AtomicUsize, Ordering};

pub const LAYOUTS: [&str; 3] = ["us", "dvorak", "colemak"];
static LAYOUT: AtomicUsize = AtomicUsize::new(0);

pub fn set_layout(name: &str) {
    LAYOUT.store(LAYOUTS.iter().position(|&l| l == name).unwrap_or(0), Ordering::Relaxed);
}

type Rows = [(u32, &'static str, &'static str); 5];

/// Rows of the keyboard by key code, plain and shifted, for each layout.
const ROWS: [Rows; 3] = [
    [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        (57, " ", " "),
    ],
    [
        (2, "1234567890[]", "!@#$%^&*(){}"),
        (16, "',.pyfgcrl/=", "\"<>PYFGCRL?+"),
        (30, "aoeuidhtns-`", "AOEUIDHTNS_~"),
        (43, "\\;qjkxbmwvz", "|:QJKXBMWVZ"),
        (57, " ", " "),
    ],
    [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwfpgjluy;[]", "QWFPGJLUY:{}"),
        (30, "arstdhneio'`", "ARSTDHNEIO\"~"),
        (43, "\\zxcvbkm,./", "|ZXCVBKM<>?"),
        (57, " ", " "),
    ],
];

/// The layout in use now, as an index into `LAYOUTS`.
pub fn layout() -> usize {
    LAYOUT.load(Ordering::Relaxed)
}

/// The character a key of the main block types in a layout, plain or with Shift.
pub fn label_in(layout: usize, code: u32, shift: bool) -> Option<char> {
    let rows = ROWS.get(layout)?;
    rows.iter().find_map(|&(first, plain, shifted)| {
        let i = code.checked_sub(first)? as usize;
        if shift { shifted.chars().nth(i) } else { plain.chars().nth(i) }
    })
}

/// The key that types a character in a layout, and whether it takes Shift.
pub fn find_in(layout: usize, c: char) -> Option<(u32, bool)> {
    let rows = ROWS.get(layout)?;
    rows.iter().find_map(|&(first, plain, shifted)| {
        let at = |s: &str| s.chars().position(|k| k == c).map(|i| first + i as u32);
        at(plain).map(|code| (code, false)).or_else(|| at(shifted).map(|code| (code, true)))
    })
}

/// What a key sends to the program.
pub fn bytes_for(code: u32, mods: u32, locked: u32, app_cursor: bool) -> Vec<u8> {
    let (shift, ctrl, alt) = (mods & 1 != 0, mods & 4 != 0, mods & 8 != 0);
    let special: Option<&str> = match code {
        1 => Some("\x1b"),
        14 => Some("\x7f"),
        15 => Some(if shift { "\x1b[Z" } else { "\t" }),
        28 | 96 => Some("\r"),
        103 => Some(if app_cursor { "\x1bOA" } else { "\x1b[A" }),
        108 => Some(if app_cursor { "\x1bOB" } else { "\x1b[B" }),
        106 => Some(if app_cursor { "\x1bOC" } else { "\x1b[C" }),
        105 => Some(if app_cursor { "\x1bOD" } else { "\x1b[D" }),
        102 => Some("\x1b[H"),
        107 => Some("\x1b[F"),
        104 => Some("\x1b[5~"),
        109 => Some("\x1b[6~"),
        110 => Some("\x1b[2~"),
        111 => Some("\x1b[3~"),
        59 => Some("\x1bOP"),
        60 => Some("\x1bOQ"),
        61 => Some("\x1bOR"),
        62 => Some("\x1bOS"),
        63 => Some("\x1b[15~"),
        64 => Some("\x1b[17~"),
        65 => Some("\x1b[18~"),
        66 => Some("\x1b[19~"),
        67 => Some("\x1b[20~"),
        68 => Some("\x1b[21~"),
        _ => None,
    };
    if let Some(s) = special {
        return s.as_bytes().to_vec();
    }
    // The keypad: digits with Num Lock on, otherwise the keys printed below them.
    let keypad = match code {
        55 => Some("*"),
        74 => Some("-"),
        78 => Some("+"),
        98 => Some("/"),
        71..=83 if locked & 16 != 0 => ["7", "8", "9", "", "4", "5", "6", "", "1", "2", "3", "0", "."].get((code - 71) as usize).copied().filter(|k| !k.is_empty()),
        71..=83 => ["\x1b[H", if app_cursor { "\x1bOA" } else { "\x1b[A" }, "\x1b[5~", "", if app_cursor { "\x1bOD" } else { "\x1b[D" }, "", if app_cursor { "\x1bOC" } else { "\x1b[C" }, "", "\x1b[F", if app_cursor { "\x1bOB" } else { "\x1b[B" }, "\x1b[6~", "\x1b[2~", "\x1b[3~"]
            .get((code - 71) as usize)
            .copied()
            .filter(|k| !k.is_empty()),
        _ => None,
    };
    if let Some(k) = keypad {
        return k.as_bytes().to_vec();
    }
    let rows = ROWS[LAYOUT.load(Ordering::Relaxed)];
    for (first, plain, shifted) in rows {
        let Some(mut c) = code.checked_sub(first).and_then(|i| plain.chars().nth(i as usize)) else { continue };
        let upper = shift != (locked & 2 != 0 && c.is_ascii_lowercase());
        if upper {
            c = shifted.chars().nth((code - first) as usize).unwrap_or(c);
        }
        let mut out = if alt { vec![0x1b] } else { Vec::new() };
        match c {
            'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' if ctrl => out.push(c as u8 & 0x1f),
            ' ' if ctrl => out.push(0),
            _ => out.push(c as u8),
        }
        return out;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{bytes_for, find_in, label_in};

    #[test]
    fn labels_and_finding() {
        assert_eq!(label_in(0, 16, false), Some('q'));
        assert_eq!(label_in(0, 2, true), Some('!'));
        assert_eq!(label_in(1, 16, false), Some('\''));
        assert_eq!(find_in(0, '!'), Some((2, true)));
        assert_eq!(find_in(0, 'h'), Some((35, false)));
        assert_eq!(find_in(1, 'h'), Some((36, false)));
        assert_eq!(find_in(0, ' '), Some((57, false)));
    }

    #[test]
    fn keys() {
        assert_eq!(bytes_for(30, 0, 0, false), b"a");
        assert_eq!(bytes_for(30, 1, 0, false), b"A");
        assert_eq!(bytes_for(30, 0, 2, false), b"A");
        assert_eq!(bytes_for(46, 4, 0, false), [3]);
        assert_eq!(bytes_for(3, 1, 0, false), b"@");
        assert_eq!(bytes_for(53, 0, 0, false), b"/");
        assert_eq!(bytes_for(103, 0, 0, true), b"\x1bOA");
        // Keypad: digits with Num Lock (16), arrows without.
        assert_eq!(bytes_for(79, 0, 16, false), b"1");
        assert_eq!(bytes_for(83, 0, 16, false), b".");
        assert_eq!(bytes_for(72, 0, 0, false), b"\x1b[A");
        assert_eq!(bytes_for(78, 0, 0, false), b"+");
    }
}
