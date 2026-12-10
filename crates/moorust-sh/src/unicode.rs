//! Text the way a terminal shows it, and file names that are not valid UTF-8.
//!
//! The desktop includes this file too (`#[path]` in moorust-desk), so its terminal
//! and the shell agree on how many columns every character takes.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

include!("width_table.rs");

fn within(table: &[(u32, u32)], u: u32) -> bool {
    table
        .binary_search_by(|&(a, b)| {
            if b < u {
                std::cmp::Ordering::Less
            } else if a > u {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Columns a character takes on a terminal: 0 for control characters and marks that
/// combine with the one before, 2 for CJK and emoji, 1 for the rest.
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x20 || (0x7f..0xa0).contains(&u) {
        return 0;
    }
    if u < 0x300 {
        return 1;
    }
    if within(ZERO, u) {
        0
    } else if within(WIDE, u) {
        2
    } else {
        1
    }
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// File names may hold any bytes. To keep the shell's `String`s and still reach such
/// files, a byte that is not part of valid UTF-8 is carried as one of the last 128
/// private use characters (U+10FF80 + byte - 0x80) and turned back on the way out.
const RAW: u32 = 0x10FF00;

fn raw_byte(c: char) -> Option<u8> {
    let u = c as u32;
    (u >= RAW + 0x80).then(|| (u - RAW) as u8)
}

/// True for a stand-in for a byte that was not valid UTF-8.
pub fn is_raw(c: char) -> bool {
    raw_byte(c).is_some()
}

/// Bytes (a name, an argument) to a `String`, keeping invalid bytes as stand-ins.
pub fn from_bytes(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    for chunk in b.utf8_chunks() {
        out.push_str(chunk.valid());
        for &x in chunk.invalid() {
            out.push(char::from_u32(RAW + x as u32).unwrap_or('\u{fffd}'));
        }
    }
    out
}

pub fn from_os(s: &OsStr) -> String {
    from_bytes(s.as_bytes())
}

/// The bytes a `String` from `from_bytes` came from.
pub fn to_bytes(s: &str) -> Vec<u8> {
    if !s.chars().any(|c| raw_byte(c).is_some()) {
        return s.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out
}

pub fn to_os(s: &str) -> OsString {
    OsString::from_vec(to_bytes(s))
}

/// A name made safe to show on a terminal: a stand-in for an invalid byte becomes
/// U+FFFD and a control character (a newline in a file name, say) becomes '?'.
pub fn shown(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() || raw_byte(c).is_some()) {
        return s.into();
    }
    s.chars()
        .map(|c| {
            if raw_byte(c).is_some() {
                '\u{fffd}'
            } else if c.is_control() {
                '?'
            } else {
                c
            }
        })
        .collect::<String>()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('é'), 1);
        assert_eq!(char_width('Ж'), 1);
        assert_eq!(char_width('─'), 1);
        assert_eq!(char_width('日'), 2);
        assert_eq!(char_width('한'), 2);
        assert_eq!(char_width('Ａ'), 2);
        assert_eq!(char_width('😀'), 2);
        assert_eq!(char_width('\u{301}'), 0);
        assert_eq!(char_width('\u{200d}'), 0);
        assert_eq!(char_width('\n'), 0);
        assert_eq!(str_width("café-日本.txt"), 13);
        assert_eq!(str_width("cafe\u{301}"), 4);
    }

    #[test]
    fn invalid_bytes_survive() {
        let name = b"bad\xff\xfe-\xc3\xa9.txt";
        let s = from_bytes(name);
        assert!(s.ends_with("-é.txt"));
        assert_eq!(to_bytes(&s), name);
        assert_eq!(shown(&s), "bad\u{fffd}\u{fffd}-é.txt");
        assert_eq!(shown("a\nb"), "a?b");
        assert_eq!(to_bytes("plain é"), "plain é".as_bytes());
    }
}
