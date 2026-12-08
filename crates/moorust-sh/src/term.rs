use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::stdio::{stdin, stdout};
use rustix::termios::{isatty, tcgetattr, tcgetwinsize, tcsetattr, OptionalActions, Termios};

pub struct RawModeGuard {
    orig: Option<Termios>,
}

impl RawModeGuard {
    pub fn acquire() -> io::Result<Self> {
        let fd = stdin();
        if !isatty(fd) {
            return Ok(Self { orig: None });
        }
        let orig = tcgetattr(fd).map_err(io::Error::from)?;
        let mut raw = orig.clone();
        raw.make_raw();
        tcsetattr(fd, OptionalActions::Now, &raw).map_err(io::Error::from)?;
        Ok(Self { orig: Some(orig) })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Some(ref orig) = self.orig {
            let _ = tcsetattr(stdin(), OptionalActions::Now, orig);
        }
    }
}

pub fn is_tty_stdin() -> bool {
    isatty(stdin())
}

pub fn term_size() -> (usize, usize) {
    if let Ok(ws) = tcgetwinsize(stdout()).or_else(|_| tcgetwinsize(stdin())) {
        let cols = if ws.ws_col > 10 { ws.ws_col as usize } else { 80 };
        let rows = if ws.ws_row > 5 { ws.ws_row as usize } else { 24 };
        (cols, rows)
    } else {
        (80, 24)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Key {
    Char(char),
    Ctrl(char), // lowercase 'a'..='z'
    Alt(char),
    CtrlSpace,      // Ctrl+Space / Ctrl+@  (0x00)
    CtrlBackslash,  // 0x1c
    CtrlRBracket,   // 0x1d
    CtrlCaret,      // Ctrl+^ / Ctrl+6 (0x1e)
    CtrlUnderscore, // Ctrl+_ / Ctrl+/ (0x1f)
    Enter,
    AltEnter,
    Backspace,
    Delete,
    Insert,
    Tab,
    ShiftTab,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    ShiftUp,
    ShiftDown,
    ShiftLeft,
    ShiftRight,
    CtrlUp,
    CtrlDown,
    CtrlLeft,
    CtrlRight,
    CtrlHome,
    CtrlEnd,
    CtrlDelete,
    AltUp,
    AltDown,
    AltLeft,
    AltRight,
    AltHome,
    AltEnd,
    AltPageUp,
    AltPageDown,
    F(u8),
    ShiftF(u8),
    CtrlF(u8),
    AltF(u8),
    /// SGR mouse event: (button code, 1-based column, 1-based row). Press only.
    Mouse(u8, u16, u16),
    Unknown,
}

static EOF_SEEN: AtomicBool = AtomicBool::new(false);

/// True once stdin reported end-of-file / hangup (e.g. SSH session closed).
pub fn eof() -> bool {
    EOF_SEEN.load(Ordering::Relaxed)
}

fn poll_stdin(timeout_ms: i32) -> bool {
    let fd = stdin();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, timeout_ms) {
        Ok(n) => {
            if n > 0 {
                let r = fds[0].revents();
                if r.contains(PollFlags::IN) {
                    return true;
                }
                if r.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
                    EOF_SEEN.store(true, Ordering::Relaxed);
                }
            }
            false
        }
        Err(_) => false,
    }
}

fn read_byte_timeout(timeout_ms: i32) -> Option<u8> {
    if !poll_stdin(timeout_ms) {
        return None;
    }
    let mut b = [0u8; 1];
    match rustix::io::read(stdin(), &mut b) {
        Ok(1) => Some(b[0]),
        Ok(0) => {
            EOF_SEEN.store(true, Ordering::Relaxed);
            None
        }
        _ => None,
    }
}

/// Block until a key arrives. Returns `Key::Esc` on EOF (callers should also check `eof()`).
pub fn wait_key() -> Key {
    loop {
        if let Some(k) = read_key_timeout(250) {
            if k != Key::Unknown {
                return k;
            }
        }
        if eof() {
            return Key::Esc;
        }
    }
}

/// Discard pending input.
pub fn flush_input() {
    while poll_stdin(0) {
        if read_byte_timeout(0).is_none() {
            break;
        }
    }
}

fn read_utf8(b0: u8) -> Option<char> {
    let width = if b0 & 0xe0 == 0xc0 {
        2
    } else if b0 & 0xf0 == 0xe0 {
        3
    } else {
        4
    };
    let mut utf = vec![b0];
    for _ in 1..width {
        if let Some(nb) = read_byte_timeout(20) {
            utf.push(nb);
        }
    }
    std::str::from_utf8(&utf).ok().and_then(|s| s.chars().next())
}

pub fn read_key_timeout(timeout_ms: i32) -> Option<Key> {
    let b0 = read_byte_timeout(timeout_ms)?;
    match b0 {
        b'\r' | b'\n' => Some(Key::Enter),
        b'\t' => Some(Key::Tab),
        0x7f | 0x08 => Some(Key::Backspace),
        0x00 => Some(Key::CtrlSpace),
        0x1c => Some(Key::CtrlBackslash),
        0x1d => Some(Key::CtrlRBracket),
        0x1e => Some(Key::CtrlCaret),
        0x1f => Some(Key::CtrlUnderscore),
        0x1b => {
            let Some(b1) = read_byte_timeout(40) else {
                return Some(Key::Esc);
            };
            match b1 {
                b'[' => parse_csi(),
                b'O' => match read_byte_timeout(40) {
                    Some(b'A') => Some(Key::Up),
                    Some(b'B') => Some(Key::Down),
                    Some(b'C') => Some(Key::Right),
                    Some(b'D') => Some(Key::Left),
                    Some(b'H') => Some(Key::Home),
                    Some(b'F') => Some(Key::End),
                    Some(b'P') => Some(Key::F(1)),
                    Some(b'Q') => Some(Key::F(2)),
                    Some(b'R') => Some(Key::F(3)),
                    Some(b'S') => Some(Key::F(4)),
                    // Alt+Shift+O (rare) or garbage
                    Some(_) => Some(Key::Unknown),
                    None => Some(Key::Alt('O')),
                },
                b'\r' | b'\n' => Some(Key::AltEnter),
                0x7f | 0x08 => Some(Key::Alt('\u{8}')),
                0x20..=0x7e => Some(Key::Alt(b1 as char)),
                0xc0..=0xf7 => read_utf8(b1).map(Key::Alt),
                0x1b => Some(Key::Esc),
                _ => Some(Key::Unknown),
            }
        }
        1..=26 => {
            let ch = (b'a' + (b0 - 1)) as char;
            Some(Key::Ctrl(ch))
        }
        0x20..=0x7e => Some(Key::Char(b0 as char)),
        0xc0..=0xf7 => read_utf8(b0).map(Key::Char).or(Some(Key::Unknown)),
        _ => Some(Key::Unknown),
    }
}

fn apply_mod(base: Key, m: u32) -> Key {
    // xterm modifier: 1 + (shift=1, alt=2, ctrl=4)
    let bits = m.saturating_sub(1);
    let shift = bits & 1 != 0;
    let alt = bits & 2 != 0;
    let ctrl = bits & 4 != 0;
    if !(shift || alt || ctrl) {
        return base;
    }
    match base {
        Key::Up => if ctrl { Key::CtrlUp } else if alt { Key::AltUp } else { Key::ShiftUp },
        Key::Down => if ctrl { Key::CtrlDown } else if alt { Key::AltDown } else { Key::ShiftDown },
        Key::Left => if ctrl { Key::CtrlLeft } else if alt { Key::AltLeft } else { Key::ShiftLeft },
        Key::Right => if ctrl { Key::CtrlRight } else if alt { Key::AltRight } else { Key::ShiftRight },
        Key::Home => if ctrl { Key::CtrlHome } else if alt { Key::AltHome } else { Key::Home },
        Key::End => if ctrl { Key::CtrlEnd } else if alt { Key::AltEnd } else { Key::End },
        Key::PageUp => if alt { Key::AltPageUp } else { Key::PageUp },
        Key::PageDown => if alt { Key::AltPageDown } else { Key::PageDown },
        Key::Delete => if ctrl { Key::CtrlDelete } else { Key::Delete },
        Key::F(n) => if ctrl { Key::CtrlF(n) } else if alt { Key::AltF(n) } else { Key::ShiftF(n) },
        k => k,
    }
}

fn tilde_key(num: u32) -> Key {
    match num {
        1 | 7 => Key::Home,
        2 => Key::Insert,
        3 => Key::Delete,
        4 | 8 => Key::End,
        5 => Key::PageUp,
        6 => Key::PageDown,
        11 => Key::F(1),
        12 => Key::F(2),
        13 => Key::F(3),
        14 => Key::F(4),
        15 => Key::F(5),
        17 => Key::F(6),
        18 => Key::F(7),
        19 => Key::F(8),
        20 => Key::F(9),
        21 => Key::F(10),
        23 => Key::F(11),
        24 => Key::F(12),
        _ => Key::Unknown,
    }
}

fn parse_csi() -> Option<Key> {
    let first = read_byte_timeout(40)?;
    if first == b'[' {
        // Linux console F1..F5: ESC [ [ A..E
        return Some(match read_byte_timeout(40) {
            Some(b'A') => Key::F(1),
            Some(b'B') => Key::F(2),
            Some(b'C') => Key::F(3),
            Some(b'D') => Key::F(4),
            Some(b'E') => Key::F(5),
            _ => Key::Unknown,
        });
    }
    // Collect parameter bytes (0x30..=0x3f), intermediate (0x20..=0x2f), then final (0x40..=0x7e).
    let mut params = String::new();
    let mut b = first;
    let mut guard = 0;
    while !(0x40..=0x7e).contains(&b) {
        if b.is_ascii() && params.len() < 40 {
            params.push(b as char);
        }
        guard += 1;
        if guard > 48 {
            return Some(Key::Unknown);
        }
        b = read_byte_timeout(40)?;
    }
    if let Some(rest) = params.strip_prefix('<') {
        // SGR mouse: <btn;x;y then M (press) / m (release)
        let mut it = rest.split(';').map(|x| x.parse::<u32>().unwrap_or(0));
        let btn = it.next().unwrap_or(0);
        let x = it.next().unwrap_or(1);
        let y = it.next().unwrap_or(1);
        if b == b'M' {
            return Some(Key::Mouse(btn.min(255) as u8, x.min(65535) as u16, y.min(65535) as u16));
        }
        return Some(Key::Unknown);
    }
    let nums: Vec<u32> = params.split(';').map(|x| x.parse::<u32>().unwrap_or(0)).collect();
    let n0 = nums.first().copied().unwrap_or(0);
    let modifier = nums.get(1).copied().unwrap_or(1);
    let base = match b {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'Z' => return Some(Key::ShiftTab),
        b'P' => Key::F(1),
        b'Q' => Key::F(2),
        b'R' => Key::F(3),
        b'S' => Key::F(4),
        b'~' => tilde_key(n0),
        _ => return Some(Key::Unknown),
    };
    Some(apply_mod(base, modifier))
}

pub struct AltScreenGuard;

impl AltScreenGuard {
    pub fn enter() -> Self {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[?1049h\x1b[2J\x1b[H");
        let _ = out.flush();
        Self
    }

    /// Enable SGR mouse reporting (disabled automatically on drop).
    #[allow(dead_code)]
    pub fn enable_mouse(&self) {
        write_out("\x1b[?1000h\x1b[?1006h");
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = write!(
            out,
            "\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l"
        );
        let _ = out.flush();
    }
}

/// Write a whole frame with a single write + flush.
pub fn write_out(s: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

/// Display width of a single char (0 for combining, 2 for wide CJK/emoji).
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x20 || (0x7f..0xa0).contains(&u) {
        return 0;
    }
    if u < 0x300 {
        return 1;
    }
    if (0x300..=0x36f).contains(&u)
        || (0x200b..=0x200f).contains(&u)
        || (0xfe00..=0xfe0f).contains(&u)
        || u == 0xfeff
    {
        return 0;
    }
    if (0x1100..=0x115f).contains(&u)
        || (0x2e80..=0xa4cf).contains(&u)
        || (0xac00..=0xd7a3).contains(&u)
        || (0xf900..=0xfaff).contains(&u)
        || (0xfe30..=0xfe6f).contains(&u)
        || (0xff00..=0xff60).contains(&u)
        || (0xffe0..=0xffe6).contains(&u)
        || (0x1f300..=0x1f64f).contains(&u)
        || (0x1f900..=0x1f9ff).contains(&u)
        || (0x20000..=0x3fffd).contains(&u)
    {
        return 2;
    }
    1
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Truncate to at most `width` display columns (no padding).
pub fn truncate_width(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = char_width(ch);
        if w + cw > width {
            break;
        }
        out.push(if ch.is_control() { '?' } else { ch });
        w += cw;
    }
    out
}

pub fn truncate_pad(s: &str, width: usize) -> String {
    let mut out = truncate_width(s, width);
    let mut w = str_width(&out);
    while w < width {
        out.push(' ');
        w += 1;
    }
    out
}

/// Center `s` within `width` columns.
#[allow(dead_code)]
pub fn center(s: &str, width: usize) -> String {
    let t = truncate_width(s, width);
    let w = str_width(&t);
    let left = (width - w) / 2;
    let mut out = " ".repeat(left);
    out.push_str(&t);
    out.push_str(&" ".repeat(width - w - left));
    out
}

/// Lossy convert bytes to a String.
#[allow(dead_code)]
pub fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Size re-query + tiny helper so TUIs can detect resize.
#[allow(dead_code)]
pub fn size_changed(prev: (usize, usize)) -> bool {
    term_size() != prev
}
