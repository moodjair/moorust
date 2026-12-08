//! Shared tiny UI helpers for the full-screen tools (nano, mc, top, pager).
use crate::term::{char_width, Key};

/// Single-line text editor used by prompts and dialogs.
#[derive(Clone, Default)]
pub struct LineInput {
    pub buf: Vec<char>,
    pub pos: usize,
}

impl LineInput {
    pub fn new(s: &str) -> Self {
        let buf: Vec<char> = s.chars().collect();
        let pos = buf.len();
        Self { buf, pos }
    }

    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    /// Returns true if the key was consumed by the editor.
    pub fn handle(&mut self, k: Key) -> bool {
        match k {
            Key::Char(c) => {
                self.buf.insert(self.pos, c);
                self.pos += 1;
            }
            Key::Tab => {
                self.buf.insert(self.pos, '\t');
                self.pos += 1;
            }
            Key::Backspace | Key::Ctrl('h') => {
                if self.pos > 0 {
                    self.pos -= 1;
                    self.buf.remove(self.pos);
                }
            }
            Key::Delete | Key::Ctrl('d') => {
                if self.pos < self.buf.len() {
                    self.buf.remove(self.pos);
                }
            }
            Key::Left | Key::Ctrl('b') => self.pos = self.pos.saturating_sub(1),
            Key::Right | Key::Ctrl('f') => self.pos = (self.pos + 1).min(self.buf.len()),
            Key::Home | Key::Ctrl('a') => self.pos = 0,
            Key::End | Key::Ctrl('e') => self.pos = self.buf.len(),
            Key::Ctrl('k') => self.buf.truncate(self.pos),
            Key::Ctrl('u') => {
                self.buf.drain(..self.pos);
                self.pos = 0;
            }
            Key::Ctrl('w') | Key::Alt('\u{8}') => {
                while self.pos > 0 && self.buf[self.pos - 1] == ' ' {
                    self.pos -= 1;
                    self.buf.remove(self.pos);
                }
                while self.pos > 0 && self.buf[self.pos - 1] != ' ' {
                    self.pos -= 1;
                    self.buf.remove(self.pos);
                }
            }
            Key::CtrlLeft | Key::AltLeft | Key::Alt('b') => {
                while self.pos > 0 && self.buf[self.pos - 1] == ' ' {
                    self.pos -= 1;
                }
                while self.pos > 0 && self.buf[self.pos - 1] != ' ' {
                    self.pos -= 1;
                }
            }
            Key::CtrlRight | Key::AltRight | Key::Alt('f') => {
                while self.pos < self.buf.len() && self.buf[self.pos] != ' ' {
                    self.pos += 1;
                }
                while self.pos < self.buf.len() && self.buf[self.pos] == ' ' {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        true
    }

    /// Visible slice fitting in `width` columns and the cursor column inside it.
    pub fn view(&self, width: usize) -> (String, usize) {
        let width = width.max(1);
        let mut start = 0;
        // cursor column from start must be < width
        loop {
            let cw: usize = self.buf[start..self.pos].iter().map(|c| char_width(*c).max(1)).sum();
            if cw < width || start >= self.pos {
                break;
            }
            start += 1;
        }
        let mut out = String::new();
        let mut w = 0;
        for &c in &self.buf[start..] {
            let cw = char_width(c).max(1);
            if w + cw > width {
                break;
            }
            out.push(if c.is_control() { '?' } else { c });
            w += cw;
        }
        let col: usize = self.buf[start..self.pos].iter().map(|c| char_width(*c).max(1)).sum();
        (out, col)
    }
}

pub const RESET: &str = "\x1b[0m";
pub const REV: &str = "\x1b[7m";

/// Move cursor (1-based row/col).
pub fn goto(row: usize, col: usize) -> String {
    format!("\x1b[{};{}H", row, col)
}

/// Human readable size like htop/nano: 1.2M.
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{}", n)
    } else if v < 10.0 {
        format!("{:.1}{}", v, U[i])
    } else {
        format!("{:.0}{}", v, U[i])
    }
}

/// Civil date from unix seconds (UTC): (year, month, day, hour, min, sec).
pub fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32)
}

pub const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Expand tabs (tabsize) and sanitize control characters for display.
pub fn expand_tabs(s: &str, tabsize: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for c in s.chars() {
        match c {
            '\t' => {
                let n = tabsize - (col % tabsize);
                out.extend(std::iter::repeat(' ').take(n));
                col += n;
            }
            '\r' => {}
            c if c.is_control() => {
                out.push('?');
                col += 1;
            }
            c => {
                out.push(c);
                col += char_width(c);
            }
        }
    }
    out
}
