use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::term::{
    is_tty_stdin, read_key_timeout, term_size, truncate_pad, AltScreenGuard, Key, RawModeGuard,
};

struct Editor {
    filename: Option<String>,
    lines: Vec<String>,
    cy: usize,
    cx: usize, // character index (not byte index)
    row_off: usize,
    col_off: usize,
    dirty: bool,
    status: String,
    clipboard: Option<String>,
    last_search: String,
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

impl Editor {
    fn open(path: Option<&str>) -> Self {
        let mut lines = Vec::new();
        let mut status = String::from("Ctrl+S Save | Ctrl+X Exit | Ctrl+W Search | Ctrl+K Cut");
        if let Some(p) = path {
            match fs::read_to_string(p) {
                Ok(content) => {
                    for line in content.split('\n') {
                        lines.push(line.trim_end_matches('\r').to_string());
                    }
                    if lines.last().map(|l| l.is_empty()).unwrap_or(false) && lines.len() > 1 {
                        lines.pop();
                    }
                    status = format!("Read {} line(s) from {}", lines.len(), p);
                }
                Err(_) => {
                    status = format!("New file: {}", p);
                }
            }
        }
        if lines.is_empty() {
            lines.push(String::new());
        }

        Self {
            filename: path.map(|s| s.to_string()),
            lines,
            cy: 0,
            cx: 0,
            row_off: 0,
            col_off: 0,
            dirty: false,
            status,
            clipboard: None,
            last_search: String::new(),
        }
    }

    fn clamp_cursor(&mut self) {
        if self.cy >= self.lines.len() {
            self.cy = self.lines.len().saturating_sub(1);
        }
        let max_cx = char_len(&self.lines[self.cy]);
        if self.cx > max_cx {
            self.cx = max_cx;
        }
    }

    fn scroll(&mut self, view_rows: usize, view_cols: usize) {
        if self.cy < self.row_off {
            self.row_off = self.cy;
        }
        if self.cy >= self.row_off + view_rows {
            self.row_off = self.cy - view_rows + 1;
        }
        if self.cx < self.col_off {
            self.col_off = self.cx;
        }
        if self.cx >= self.col_off + view_cols {
            self.col_off = self.cx - view_cols + 1;
        }
    }

    fn draw(&mut self) {
        let (cols, rows) = term_size();
        let view_rows = rows.saturating_sub(3).max(1);
        let gutter = 5usize; // "1234 "
        let text_cols = cols.saturating_sub(gutter).max(1);
        self.clamp_cursor();
        self.scroll(view_rows, text_cols);

        let mut buf = String::with_capacity(cols * rows + 256);
        buf.push_str("\x1b[?25l\x1b[H");

        // Header bar (inverted)
        let title_name = self.filename.as_deref().unwrap_or("[New Buffer]");
        let mod_tag = if self.dirty { " [Modified]" } else { "" };
        let pos_info = format!("Ln {}, Col {} ", self.cy + 1, self.cx + 1);
        let left = format!("  MooRust Nano 0.4  |  {}{}", title_name, mod_tag);
        let pad_w = cols.saturating_sub(pos_info.len());
        buf.push_str("\x1b[7m");
        buf.push_str(&truncate_pad(&left, pad_w));
        buf.push_str(&truncate_pad(&pos_info, cols - pad_w));
        buf.push_str("\x1b[0m\r\n");

        // Text viewport
        for r in 0..view_rows {
            let file_row = self.row_off + r;
            buf.push_str("\x1b[2K");
            if file_row < self.lines.len() {
                buf.push_str(&format!("\x1b[90m{:>4}\x1b[0m ", file_row + 1));
                let line = &self.lines[file_row];
                let visible: String = line
                    .chars()
                    .skip(self.col_off)
                    .take(text_cols)
                    .collect();
                buf.push_str(&visible);
            } else {
                buf.push_str("\x1b[90m   ~\x1b[0m");
            }
            buf.push_str("\r\n");
        }

        // Status message row
        buf.push_str("\x1b[2K\x1b[33m ");
        buf.push_str(&truncate_pad(&self.status, cols.saturating_sub(1)));
        buf.push_str("\x1b[0m\r\n");

        // Bottom shortcut bar
        let help = " ^S Save   ^X Exit   ^W WhereIs   ^K CutLine   ^U Paste   ^G Help";
        buf.push_str("\x1b[2K\x1b[7m");
        buf.push_str(&truncate_pad(help, cols));
        buf.push_str("\x1b[0m");

        // Position cursor
        let screen_y = (self.cy - self.row_off) + 2;
        let screen_x = gutter + (self.cx - self.col_off) + 1;
        buf.push_str(&format!("\x1b[{};{}H\x1b[?25h", screen_y, screen_x));

        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();
    }

    fn prompt(&mut self, label: &str, initial: &str) -> Option<String> {
        let (cols, rows) = term_size();
        let mut input = initial.to_string();
        loop {
            let mut out = io::stdout();
            let line = format!(" {}: {}", label, input);
            let _ = write!(
                out,
                "\x1b[{};1H\x1b[2K\x1b[7m{}\x1b[0m\x1b[{};{}H\x1b[?25h",
                rows - 1,
                truncate_pad(&line, cols),
                rows - 1,
                (label.len() + 3 + input.chars().count()).min(cols) + 1
            );
            let _ = out.flush();

            let Some(key) = read_key_timeout(-1) else {
                continue;
            };
            match key {
                Key::Enter => return Some(input),
                Key::Esc | Key::Ctrl('c') => {
                    self.status = "Cancelled.".to_string();
                    return None;
                }
                Key::Backspace => {
                    input.pop();
                }
                Key::Char(c) => input.push(c),
                _ => {}
            }
        }
    }

    fn save(&mut self) -> bool {
        if self.filename.is_none() {
            match self.prompt("File Name to Write", "") {
                Some(name) if !name.trim().is_empty() => {
                    self.filename = Some(name.trim().to_string());
                }
                _ => return false,
            }
        }
        let Some(ref path) = self.filename else {
            return false;
        };
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let mut content = self.lines.join("\n");
        content.push('\n');
        match fs::write(path, content.as_bytes()) {
            Ok(()) => {
                self.dirty = false;
                self.status = format!("Wrote {} line(s) to {}", self.lines.len(), path);
                true
            }
            Err(e) => {
                self.status = format!("Error saving {}: {}", path, e);
                false
            }
        }
    }

    fn search(&mut self) {
        let init = self.last_search.clone();
        let Some(query) = self.prompt("Search", &init) else {
            return;
        };
        if query.is_empty() {
            return;
        }
        self.last_search = query.clone();
        let q_low = query.to_lowercase();

        let total = self.lines.len();
        for offset in 0..=total {
            let row = (self.cy + offset) % total;
            let line_low = self.lines[row].to_lowercase();
            let start_char = if offset == 0 { self.cx + 1 } else { 0 };
            let start_byte = char_to_byte(&line_low, start_char);
            if start_byte <= line_low.len() {
                if let Some(rel_b) = line_low[start_byte..].find(&q_low) {
                    let match_b = start_byte + rel_b;
                    self.cy = row;
                    self.cx = line_low[..match_b].chars().count();
                    self.status = format!("Found '{}'", query);
                    return;
                }
            }
        }
        self.status = format!("'{}' not found", query);
    }

    fn insert_char(&mut self, ch: char) {
        let b = char_to_byte(&self.lines[self.cy], self.cx);
        self.lines[self.cy].insert(b, ch);
        self.cx += 1;
        self.dirty = true;
    }

    fn insert_newline(&mut self) {
        let b = char_to_byte(&self.lines[self.cy], self.cx);
        let rest = self.lines[self.cy].split_off(b);
        self.cy += 1;
        self.cx = 0;
        self.lines.insert(self.cy, rest);
        self.dirty = true;
    }

    fn backspace(&mut self) {
        if self.cx > 0 {
            let b_end = char_to_byte(&self.lines[self.cy], self.cx);
            let b_start = char_to_byte(&self.lines[self.cy], self.cx - 1);
            self.lines[self.cy].drain(b_start..b_end);
            self.cx -= 1;
            self.dirty = true;
        } else if self.cy > 0 {
            let current = self.lines.remove(self.cy);
            self.cy -= 1;
            self.cx = char_len(&self.lines[self.cy]);
            self.lines[self.cy].push_str(&current);
            self.dirty = true;
        }
    }

    fn delete_char(&mut self) {
        let len = char_len(&self.lines[self.cy]);
        if self.cx < len {
            let b_start = char_to_byte(&self.lines[self.cy], self.cx);
            let b_end = char_to_byte(&self.lines[self.cy], self.cx + 1);
            self.lines[self.cy].drain(b_start..b_end);
            self.dirty = true;
        } else if self.cy + 1 < self.lines.len() {
            let next = self.lines.remove(self.cy + 1);
            self.lines[self.cy].push_str(&next);
            self.dirty = true;
        }
    }

    fn confirm_quit(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        let (cols, rows) = term_size();
        let mut out = io::stdout();
        let msg = " Save modified buffer before exit? (Y = Yes, N = No, Esc = Cancel) ";
        let _ = write!(
            out,
            "\x1b[{};1H\x1b[2K\x1b[7m{}\x1b[0m",
            rows - 1,
            truncate_pad(msg, cols)
        );
        let _ = out.flush();
        loop {
            if let Some(k) = read_key_timeout(-1) {
                match k {
                    Key::Char('y') | Key::Char('Y') => return self.save(),
                    Key::Char('n') | Key::Char('N') => return true,
                    Key::Esc | Key::Ctrl('c') => {
                        self.status = "Exit cancelled.".to_string();
                        return false;
                    }
                    _ => {}
                }
            }
        }
    }
}

pub fn run_nano(path: Option<&str>) -> i32 {
    if !is_tty_stdin() {
        eprintln!("nano: standard input is not a TTY");
        return 1;
    }
    let Ok(_raw) = RawModeGuard::acquire() else {
        eprintln!("nano: failed to enter raw terminal mode");
        return 1;
    };
    let _alt = AltScreenGuard::enter();
    let mut ed = Editor::open(path);

    loop {
        ed.draw();
        let Some(key) = read_key_timeout(-1) else {
            continue;
        };
        let (_, rows) = term_size();
        let page = rows.saturating_sub(4).max(1);

        match key {
            Key::Ctrl('s') | Key::Ctrl('o') => {
                ed.save();
            }
            Key::Ctrl('x') | Key::Ctrl('q') => {
                if ed.confirm_quit() {
                    break;
                }
            }
            Key::Ctrl('g') | Key::F(1) => {
                ed.status =
                    "Help: ^S Save | ^X Exit | ^W Search | ^K Cut | ^U Paste | ^A Home | ^E End"
                        .to_string();
            }
            Key::Ctrl('w') => ed.search(),
            Key::Ctrl('k') => {
                let cut = if ed.lines.len() > 1 {
                    ed.lines.remove(ed.cy)
                } else {
                    std::mem::take(&mut ed.lines[0])
                };
                ed.clipboard = Some(cut);
                ed.clamp_cursor();
                ed.dirty = true;
                ed.status = "Cut 1 line.".to_string();
            }
            Key::Ctrl('u') => {
                if let Some(ref clip) = ed.clipboard.clone() {
                    ed.lines.insert(ed.cy, clip.clone());
                    ed.cy += 1;
                    ed.dirty = true;
                    ed.status = "Pasted 1 line.".to_string();
                }
            }
            Key::Up => {
                if ed.cy > 0 {
                    ed.cy -= 1;
                    ed.clamp_cursor();
                }
            }
            Key::Down => {
                if ed.cy + 1 < ed.lines.len() {
                    ed.cy += 1;
                    ed.clamp_cursor();
                }
            }
            Key::Left => {
                if ed.cx > 0 {
                    ed.cx -= 1;
                } else if ed.cy > 0 {
                    ed.cy -= 1;
                    ed.cx = char_len(&ed.lines[ed.cy]);
                }
            }
            Key::Right => {
                let len = char_len(&ed.lines[ed.cy]);
                if ed.cx < len {
                    ed.cx += 1;
                } else if ed.cy + 1 < ed.lines.len() {
                    ed.cy += 1;
                    ed.cx = 0;
                }
            }
            Key::Home | Key::Ctrl('a') => ed.cx = 0,
            Key::End | Key::Ctrl('e') => ed.cx = char_len(&ed.lines[ed.cy]),
            Key::PageUp => {
                ed.cy = ed.cy.saturating_sub(page);
                ed.clamp_cursor();
            }
            Key::PageDown => {
                ed.cy = (ed.cy + page).min(ed.lines.len().saturating_sub(1));
                ed.clamp_cursor();
            }
            Key::Enter => ed.insert_newline(),
            Key::Tab => {
                for _ in 0..4 {
                    ed.insert_char(' ');
                }
            }
            Key::Backspace => ed.backspace(),
            Key::Delete => ed.delete_char(),
            Key::Char(ch) => ed.insert_char(ch),
            _ => {}
        }
    }
    0
}
