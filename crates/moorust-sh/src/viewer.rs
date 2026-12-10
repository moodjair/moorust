//! The `mc` file viewer: text (wrapped or not) and hex modes.

use std::fs::File;
use std::io::{self, Read};

use crate::term::{self, char_width, term_size, truncate_pad, write_out, Key};
use crate::ui::{LineInput, RESET};

const LIMIT: u64 = 8 << 20;
const BAR: &str = "\x1b[0;30;46m";

struct Viewer {
    data: Vec<u8>,
    /// Byte offset where each text line starts.
    lines: Vec<usize>,
    /// First visible row: a text line, or a 16-byte row in hex mode.
    top: usize,
    left: usize,
    wrap: bool,
    hex: bool,
    needle: String,
    found: Option<usize>,
    message: String,
}

fn line_starts(data: &[u8]) -> Vec<usize> {
    let mut v = vec![0];
    v.extend(
        data.iter()
            .enumerate()
            .filter(|(i, b)| **b == b'\n' && i + 1 < data.len())
            .map(|(i, _)| i + 1),
    );
    v
}

/// Case-insensitive (ASCII) byte search starting at `from`, wrapping around.
fn search(data: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > data.len() {
        return None;
    }
    let starts = data.len() - needle.len() + 1;
    (0..starts)
        .map(|i| (from + i) % starts)
        .find(|&i| data[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

fn hex_row(data: &[u8], offset: usize) -> String {
    let chunk = &data[offset.min(data.len())..(offset + 16).min(data.len())];
    let mut s = format!("{:08x}  ", offset);
    for i in 0..16 {
        match chunk.get(i) {
            Some(b) => s.push_str(&format!("{:02x} ", b)),
            None => s.push_str("   "),
        }
        if i == 7 {
            s.push(' ');
        }
    }
    s.push(' ');
    s.extend(chunk.iter().map(|&b| {
        if (32..127).contains(&b) {
            b as char
        } else {
            '.'
        }
    }));
    s
}

impl Viewer {
    fn line_text(&self, i: usize) -> Vec<char> {
        let start = self.lines[i];
        let end = self.lines.get(i + 1).copied().unwrap_or(self.data.len());
        let mut out = Vec::new();
        let mut col = 0;
        let text = String::from_utf8_lossy(&self.data[start..end]);
        for c in text.trim_end_matches(['\n', '\r']).chars() {
            match c {
                '\t' => {
                    let n = 8 - col % 8;
                    out.extend(std::iter::repeat_n(' ', n));
                    col += n;
                }
                c if c.is_control() => {
                    out.push('.');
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

    fn rows(&self) -> usize {
        if self.hex {
            self.data.len().div_ceil(16).max(1)
        } else {
            self.lines.len()
        }
    }

    /// Byte offset of the first visible row.
    fn offset(&self) -> usize {
        if self.hex {
            self.top * 16
        } else {
            self.lines[self.top]
        }
    }

    fn show_offset(&mut self, offset: usize) {
        self.top = if self.hex {
            offset / 16
        } else {
            self.lines.partition_point(|&s| s <= offset).saturating_sub(1)
        };
        self.top = self.top.min(self.rows() - 1);
    }

    fn draw(&self, name: &str, prompt: Option<(&str, &LineInput)>) {
        let (cols, rows) = term_size();
        let height = rows.saturating_sub(2).max(1);
        let percent = (self.offset() * 100).checked_div(self.data.len()).unwrap_or(100);
        let head = format!(
            " {}   {} bytes   {}%   {}",
            name.rsplit('/').next().unwrap_or(name),
            self.data.len(),
            percent,
            self.message
        );
        let mut f = format!("\x1b[?25l\x1b[H{}{}{}", BAR, truncate_pad(&head, cols), RESET);

        let mut row = 0;
        let mut i = self.top;
        while row < height && i < self.rows() {
            if self.hex {
                f.push_str(&format!("\r\n\x1b[2K{}", truncate_pad(&hex_row(&self.data, i * 16), cols)));
                row += 1;
            } else {
                let line = self.line_text(i);
                let mut from = if self.wrap { 0 } else { self.left.min(line.len()) };
                loop {
                    let mut width = 0;
                    let mut to = from;
                    while to < line.len() && width + char_width(line[to]) <= cols {
                        width += char_width(line[to]);
                        to += 1;
                    }
                    let part: String = line[from..to].iter().collect();
                    f.push_str(&format!("\r\n\x1b[2K{}", part));
                    row += 1;
                    from = to;
                    if !self.wrap || from >= line.len() || row >= height {
                        break;
                    }
                }
            }
            i += 1;
        }
        for _ in row..height {
            f.push_str("\r\n\x1b[2K");
        }

        f.push_str("\r\n\x1b[2K");
        match prompt {
            Some((label, input)) => {
                let (view, at) = input.view(cols.saturating_sub(label.len() + 2).max(1));
                f.push_str(&format!("{}: {}", label, view));
                f.push_str(&format!("\x1b[{};{}H\x1b[?25h", rows, label.len() + 3 + at));
            }
            None => {
                let wrap = if self.wrap { "Unwrap" } else { "Wrap" };
                let hex = if self.hex { "Ascii" } else { "Hex" };
                let keys = [
                    ("1", "Help"),
                    ("2", wrap),
                    ("3", "Quit"),
                    ("4", hex),
                    ("5", "Goto"),
                    ("7", "Search"),
                    ("10", "Quit"),
                ];
                let cell = (cols / keys.len()).max(8);
                for (k, label) in keys.iter().take(cols / cell) {
                    f.push_str(&format!(
                        "{}{:>2}{}{}",
                        RESET,
                        k,
                        BAR,
                        truncate_pad(label, cell - 2)
                    ));
                }
                f.push_str(RESET);
            }
        }
        write_out(&f);
    }

    fn ask(&self, name: &str, label: &str) -> Option<String> {
        let mut input = LineInput::default();
        loop {
            self.draw(name, Some((label, &input)));
            match term::wait_key() {
                Key::Enter => return Some(input.text()),
                Key::Esc | Key::Ctrl('c') => return None,
                k => {
                    input.handle(k);
                }
            }
        }
    }

    fn find(&mut self, again: bool) {
        let from = match self.found {
            Some(p) if again => p + 1,
            _ => self.offset(),
        };
        self.found = search(&self.data, self.needle.as_bytes(), from);
        match self.found {
            Some(p) => {
                self.show_offset(p);
                self.message = format!("found \"{}\" at byte {}", self.needle, p);
            }
            None => self.message = format!("\"{}\" not found", self.needle),
        }
    }
}

/// Show a regular file until the user quits. The terminal must already be raw.
pub fn view(path: &str) -> io::Result<()> {
    let mut data = Vec::new();
    File::open(crate::unicode::to_os(path))?.take(LIMIT + 1).read_to_end(&mut data)?;
    let truncated = data.len() as u64 > LIMIT;
    data.truncate(LIMIT as usize);
    let mut v = Viewer {
        hex: data.iter().take(4096).any(|&b| b == 0),
        lines: line_starts(&data),
        data,
        top: 0,
        left: 0,
        wrap: true,
        needle: String::new(),
        found: None,
        message: if truncated {
            "(only the first 8 MiB)".into()
        } else {
            String::new()
        },
    };
    write_out("\x1b[0m\x1b[2J");
    loop {
        v.draw(path, None);
        let page = term_size().1.saturating_sub(3).max(1);
        let last = v.rows() - 1;
        let key = term::wait_key();
        if term::eof() {
            break;
        }
        v.message.clear();
        match key {
            Key::F(3 | 10) | Key::Esc | Key::Char('q') | Key::Alt('3' | '0') => break,
            Key::Up | Key::Char('k') => v.top = v.top.saturating_sub(1),
            Key::Down | Key::Char('j') | Key::Enter => v.top = (v.top + 1).min(last),
            Key::PageUp | Key::Char('b') => v.top = v.top.saturating_sub(page),
            Key::PageDown | Key::Char(' ') => v.top = (v.top + page).min(last),
            Key::Home => (v.top, v.left) = (0, 0),
            Key::End => v.top = last.saturating_sub(page),
            Key::Left => v.left = v.left.saturating_sub(10),
            Key::Right if !v.wrap => v.left += 10,
            Key::F(2) | Key::Alt('2') => (v.wrap, v.left) = (!v.wrap, 0),
            Key::F(4) | Key::Alt('4') => {
                let at = v.offset();
                v.hex = !v.hex;
                v.show_offset(at);
            }
            Key::F(5) | Key::Alt('5') => {
                let label = if v.hex { "Goto offset (hex)" } else { "Goto line" };
                if let Some(s) = v.ask(path, label) {
                    let radix = if v.hex { 16 } else { 10 };
                    match usize::from_str_radix(s.trim().trim_start_matches("0x"), radix) {
                        Ok(n) if v.hex => v.show_offset(n),
                        Ok(n) => v.top = n.saturating_sub(1).min(last),
                        Err(_) => v.message = "invalid number".into(),
                    }
                }
            }
            Key::F(7) | Key::Alt('7') | Key::Char('/') => {
                if let Some(s) = v.ask(path, "Search") {
                    if !s.is_empty() {
                        v.needle = s;
                    }
                    v.found = None;
                    v.find(false);
                }
            }
            Key::Char('n') => v.find(true),
            Key::F(1) => v.message = "F2 wrap, F4 hex, F5 goto, F7 or / search, n next, q quit".into(),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_search_hex() {
        assert_eq!(line_starts(b"a\nbb\n"), [0, 2]);
        assert_eq!(line_starts(b""), [0]);
        assert_eq!(search(b"xxAbc", b"abc", 0), Some(2));
        assert_eq!(search(b"abc..", b"abc", 1), Some(0));
        assert_eq!(search(b"ab", b"abc", 0), None);
        assert!(hex_row(b"Hi\0", 0).starts_with("00000000  48 69 00"));
    }
}
