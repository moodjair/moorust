use std::io::{self, Write};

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
pub enum Key {
    Char(char),
    Ctrl(char), // lowercase 'a'..='z'
    Enter,
    Backspace,
    Delete,
    Tab,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

fn poll_stdin(timeout_ms: i32) -> bool {
    let fd = stdin();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, timeout_ms) {
        Ok(n) => n > 0 && fds[0].revents().contains(PollFlags::IN),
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
        _ => None,
    }
}

pub fn read_key_timeout(timeout_ms: i32) -> Option<Key> {
    let b0 = read_byte_timeout(timeout_ms)?;
    match b0 {
        b'\r' | b'\n' => Some(Key::Enter),
        b'\t' => Some(Key::Tab),
        0x7f | 0x08 => Some(Key::Backspace),
        0x1b => {
            // Disambiguate bare Esc from escape sequences
            let Some(b1) = read_byte_timeout(40) else {
                return Some(Key::Esc);
            };
            match b1 {
                b'[' => parse_csi(),
                b'O' => match read_byte_timeout(40)? {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    b'P' => Some(Key::F(1)),
                    b'Q' => Some(Key::F(2)),
                    b'R' => Some(Key::F(3)),
                    b'S' => Some(Key::F(4)),
                    _ => Some(Key::Esc),
                },
                _ => Some(Key::Esc),
            }
        }
        1..=26 => {
            let ch = (b'a' + (b0 - 1)) as char;
            Some(Key::Ctrl(ch))
        }
        0x20..=0x7e => Some(Key::Char(b0 as char)),
        0xc0..=0xf7 => {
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
            std::str::from_utf8(&utf)
                .ok()
                .and_then(|s| s.chars().next())
                .map(Key::Char)
        }
        _ => None,
    }
}

fn parse_csi() -> Option<Key> {
    let first = read_byte_timeout(40)?;
    match first {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'[' => {
            // Linux console F1..F5: ESC [ [ A..E
            match read_byte_timeout(40)? {
                b'A' => Some(Key::F(1)),
                b'B' => Some(Key::F(2)),
                b'C' => Some(Key::F(3)),
                b'D' => Some(Key::F(4)),
                b'E' => Some(Key::F(5)),
                _ => Some(Key::Esc),
            }
        }
        b'0'..=b'9' => {
            let mut num: u32 = (first - b'0') as u32;
            loop {
                let b = read_byte_timeout(40)?;
                match b {
                    b'0'..=b'9' => num = num.saturating_mul(10) + (b - b'0') as u32,
                    b';' => {
                        // Consume modifier digits until final byte
                        while let Some(mb) = read_byte_timeout(40) {
                            if !(b'0'..=b'9').contains(&mb) {
                                return match mb {
                                    b'A' => Some(Key::Up),
                                    b'B' => Some(Key::Down),
                                    b'C' => Some(Key::Right),
                                    b'D' => Some(Key::Left),
                                    b'H' => Some(Key::Home),
                                    b'F' => Some(Key::End),
                                    _ => Some(Key::Esc),
                                };
                            }
                        }
                        return Some(Key::Esc);
                    }
                    b'~' => {
                        return match num {
                            1 | 7 => Some(Key::Home),
                            2 => None, // Insert
                            3 => Some(Key::Delete),
                            4 | 8 => Some(Key::End),
                            5 => Some(Key::PageUp),
                            6 => Some(Key::PageDown),
                            11 => Some(Key::F(1)),
                            12 => Some(Key::F(2)),
                            13 => Some(Key::F(3)),
                            14 => Some(Key::F(4)),
                            15 => Some(Key::F(5)),
                            17 => Some(Key::F(6)),
                            18 => Some(Key::F(7)),
                            19 => Some(Key::F(8)),
                            20 => Some(Key::F(9)),
                            21 => Some(Key::F(10)),
                            _ => Some(Key::Esc),
                        };
                    }
                    _ => return Some(Key::Esc),
                }
            }
        }
        _ => Some(Key::Esc),
    }
}

pub struct AltScreenGuard;

impl AltScreenGuard {
    pub fn enter() -> Self {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[?1049h\x1b[2J\x1b[H");
        let _ = out.flush();
        Self
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
    }
}

pub fn truncate_pad(s: &str, width: usize) -> String {
    let mut out = String::with_capacity(width);
    let mut count = 0;
    for ch in s.chars() {
        if count >= width {
            break;
        }
        out.push(ch);
        count += 1;
    }
    while count < width {
        out.push(' ');
        count += 1;
    }
    out
}
