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
