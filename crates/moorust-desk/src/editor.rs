//! The text editor.

use std::fs;
use std::path::Path;

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::term::bytes_for;
use crate::ui::{self, Rect};

const COLS: usize = 84;
const ROWS: usize = 28;
const BAR_H: i32 = 32;
const LIMIT: u64 = 2 << 20;

pub struct Editor {
    path: String,
    lines: Vec<Vec<char>>,
    /// Cursor: line and character.
    at: (usize, usize),
    top: usize,
    left: usize,
    changed: bool,
    /// The name being typed for "save as".
    naming: Option<String>,
    message: String,
    close_warned: bool,
    /// A file that could not be read must not be written over.
    locked: bool,
}

fn buttons() -> Vec<Rect> {
    ui::row(8, 4, &["Save", "Save as", "New"])
}

impl Editor {
    pub fn new(path: Option<&str>) -> Editor {
        let mut e = Editor { path: path.unwrap_or("").into(), lines: vec![Vec::new()], at: (0, 0), top: 0, left: 0, changed: false, naming: None, message: "Ctrl+S saves".into(), close_warned: false, locked: false };
        if let Some(p) = path {
            match fs::metadata(p) {
                Ok(m) if !m.is_file() || m.len() > LIMIT => (e.locked, e.message) = (true, "not a text file, or over 2 MiB".into()),
                Ok(_) => match fs::read_to_string(p) {
                    Ok(text) if !text.contains('\0') => e.lines = text.split('\n').map(|l| l.chars().collect()).collect(),
                    _ => (e.locked, e.message) = (true, "not a text file".into()),
                },
                Err(_) => e.message = "new file".into(),
            }
        }
        e
    }

    fn text(&self) -> String {
        self.lines.iter().map(|l| l.iter().collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    fn save(&mut self) {
        if self.locked {
            self.message = "this file was not opened, so it is not written".into();
            return;
        }
        if self.path.is_empty() {
            self.naming = Some(std::env::var("HOME").map(|h| h + "/").unwrap_or_default());
            return;
        }
        match fs::write(&self.path, self.text()) {
            Ok(()) => (self.changed, self.close_warned, self.message) = (false, false, "saved".into()),
            Err(e) => self.message = format!("not saved: {}", e),
        }
    }

    fn follow(&mut self) {
        let (line, col) = self.at;
        self.top = self.top.clamp(line.saturating_sub(ROWS - 1), line);
        self.left = self.left.clamp(col.saturating_sub(COLS - 1), col);
    }

    fn insert(&mut self, c: char) {
        let (l, col) = self.at;
        if c == '\n' {
            let rest = self.lines[l].split_off(col);
            self.lines.insert(l + 1, rest);
            self.at = (l + 1, 0);
        } else {
            self.lines[l].insert(col, c);
            self.at.1 += 1;
        }
        self.changed = true;
    }

    fn delete_back(&mut self) {
        let (l, col) = self.at;
        if col > 0 {
            self.lines[l].remove(col - 1);
            self.at.1 -= 1;
        } else if l > 0 {
            let line = self.lines.remove(l);
            self.at = (l - 1, self.lines[l - 1].len());
            self.lines[l - 1].extend(line);
        } else {
            return;
        }
        self.changed = true;
    }

    fn move_to(&mut self, line: usize, col: usize) {
        let line = line.min(self.lines.len() - 1);
        self.at = (line, col.min(self.lines[line].len()));
    }

    fn edit(&mut self, bytes: &[u8]) {
        if let Some(name) = &mut self.naming {
            match bytes {
                [b'\r'] if !name.is_empty() => {
                    let name = std::mem::take(name);
                    self.naming = None;
                    if Path::new(&name).exists() && name != self.path {
                        self.message = "that file exists; open it instead".into();
                    } else {
                        (self.path, self.locked) = (name, false);
                        self.save();
                    }
                }
                [0x1b] => self.naming = None,
                [0x7f] => {
                    name.pop();
                }
                [b] if (32..127).contains(b) => name.push(*b as char),
                _ => {}
            }
            return;
        }
        let (l, col) = self.at;
        match bytes {
            [19] => self.save(),
            [b'\r'] => self.insert('\n'),
            [b'\t'] => (0..4).for_each(|_| self.insert(' ')),
            [0x7f] => self.delete_back(),
            b"\x1b[3~" => {
                if col < self.lines[l].len() || l + 1 < self.lines.len() {
                    let (nl, nc) = if col < self.lines[l].len() { (l, col + 1) } else { (l + 1, 0) };
                    self.at = (nl, nc);
                    self.delete_back();
                }
            }
            b"\x1b[A" => self.move_to(l.saturating_sub(1), col),
            b"\x1b[B" => self.move_to(l + 1, col),
            b"\x1b[C" if col == self.lines[l].len() && l + 1 < self.lines.len() => self.at = (l + 1, 0),
            b"\x1b[C" => self.move_to(l, col + 1),
            b"\x1b[D" if col == 0 && l > 0 => self.at = (l - 1, self.lines[l - 1].len()),
            b"\x1b[D" => self.move_to(l, col.saturating_sub(1)),
            b"\x1b[H" => self.at.1 = 0,
            b"\x1b[F" => self.at.1 = self.lines[l].len(),
            b"\x1b[5~" => self.move_to(l.saturating_sub(ROWS), col),
            b"\x1b[6~" => self.move_to(l + ROWS, col),
            [b] if (32..127).contains(b) => self.insert(*b as char),
            _ => {}
        }
        self.follow();
    }
}

impl App for Editor {
    fn size(&self) -> (i32, i32) {
        (COLS as i32 * glyph_w() + 16, BAR_H + ROWS as i32 * GLYPH_H + 32)
    }

    fn title(&self) -> String {
        let name = if self.path.is_empty() { "untitled" } else { self.path.rsplit('/').next().unwrap_or("") };
        format!("{}{} - Text editor", if self.changed { "*" } else { "" }, name)
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::FIELD);
        c.fill(0, 0, c.w, BAR_H, ui::BAR);
        for (r, label) in buttons().into_iter().zip(["Save", "Save as", "New"]) {
            ui::button(c, r, label, ui::BUTTON);
        }
        for (i, line) in self.lines.iter().skip(self.top).take(ROWS).enumerate() {
            let shown: String = line.iter().skip(self.left).take(COLS).map(|&ch| if ch.is_control() { ' ' } else { ch }).collect();
            c.text(8, BAR_H + 4 + i as i32 * GLYPH_H, &shown, ui::TEXT);
        }
        if self.naming.is_none() {
            let (x, y) = ((self.at.1 - self.left) as i32, (self.at.0 - self.top) as i32);
            c.fill(8 + x * glyph_w(), BAR_H + 4 + y * GLYPH_H, 2, GLYPH_H, 0x6fd86f);
        }
        let bottom = c.h - 24;
        c.fill(0, bottom, c.w, 24, ui::BAR);
        let status = match &self.naming {
            Some(n) => format!("Save as: {}_   (Enter, Esc)", n),
            None => format!("Line {}, column {}   {}", self.at.0 + 1, self.at.1 + 1, self.message),
        };
        c.text(8, bottom + 4, &ui::clip(&status, COLS), ui::TEXT);
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        if !bytes.is_empty() {
            self.message.clear();
            self.edit(&bytes);
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if let Some(i) = buttons().iter().position(|r| r.has(x, y)) {
            match i {
                0 => self.save(),
                1 => self.naming = Some(self.path.clone()),
                _ if self.changed => self.message = "save first".into(),
                _ => *self = Editor::new(None),
            }
        } else if y >= BAR_H + 4 {
            let line = self.top + ((y - BAR_H - 4) / GLYPH_H) as usize;
            self.move_to(line, self.left + ((x - 8 + glyph_w() / 2).max(0) / glyph_w()) as usize);
        }
    }

    fn scroll(&mut self, steps: i32) {
        self.top = (self.top as i64 + steps as i64 * 3).clamp(0, self.lines.len() as i64 - 1) as usize;
        // The cursor stays on screen.
        self.move_to(self.at.0.clamp(self.top, self.top + ROWS - 1), self.at.1);
    }

    fn may_close(&mut self) -> bool {
        if !self.changed || self.close_warned {
            return true;
        }
        (self.close_warned, self.message) = (true, "not saved! close again to throw the changes away".into());
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_joining_and_saving() {
        let path = std::env::temp_dir().join(format!("desk-edit-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let _ = fs::remove_file(path);
        let mut e = Editor::new(Some(path));
        for b in [b"a", b"b", b"\r", b"c"] {
            e.edit(b);
        }
        assert_eq!(e.text(), "ab\nc");
        e.edit(b"\x1b[H");
        e.edit(b"\x7f");
        assert_eq!(e.text(), "abc");
        assert!(!e.may_close());
        e.edit(&[19]);
        assert_eq!(fs::read_to_string(path).unwrap(), "abc");
        assert!(e.may_close());
        let _ = fs::remove_file(path);
    }
}
