//! The text editor.

use std::fs;

use crate::app::{App, Press};
use crate::canvas::{glyph_w, text_width, Canvas, GLYPH_H};
use crate::clip;
use crate::dialog::{Dialog, Outcome};
use crate::keys::bytes_for;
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
    /// The Open or Save dialog, while it is shown; true when saving.
    dialog: Option<(Dialog, bool)>,
    message: String,
    close_warned: bool,
    /// A file that could not be read must not be written over.
    locked: bool,
    cols: usize,
    rows: usize,
    /// The other end of the selection; the cursor is one end.
    mark: Option<(usize, usize)>,
    dragging: bool,
    undo: Vec<(Vec<Vec<char>>, (usize, usize))>,
    /// The last change was typing a letter: more letters belong to the same step.
    typing: bool,
    /// The words being typed to search for, and the last searched for.
    finding: Option<String>,
    sought: String,
}

const BUTTONS: [&str; 5] = ["Open", "Save", "Save as", "New", "Print"];

fn buttons() -> Vec<Rect> {
    ui::row(8, 4, &BUTTONS)
}

impl Editor {
    pub fn new(path: Option<&str>) -> Editor {
        let mut e = Editor { path: path.unwrap_or("").into(), lines: vec![Vec::new()], at: (0, 0), top: 0, left: 0, changed: false, dialog: None, message: "Ctrl+O opens, Ctrl+S saves, Ctrl+P prints".into(), close_warned: false, locked: false, cols: COLS, rows: ROWS, mark: None, dragging: false, undo: Vec::new(), typing: false, finding: None, sought: String::new() };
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
            return self.save_as();
        }
        match fs::write(&self.path, self.text()) {
            Ok(()) => (self.changed, self.close_warned, self.message) = (false, false, "saved".into()),
            Err(e) => self.message = format!("not saved: {}", e),
        }
    }

    fn here(&self) -> std::path::PathBuf {
        if self.path.is_empty() {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
        } else {
            std::path::PathBuf::from(&self.path)
        }
    }

    fn save_as(&mut self) {
        let name = self.path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("untitled.txt").to_string();
        self.dialog = Some((Dialog::save(&self.here(), &name, &[]), true));
    }

    fn open(&mut self) {
        self.dialog = Some((Dialog::open(&self.here(), &[]), false));
    }

    /// Ctrl+P: the saved file as it is, or the text on screen through a temporary copy
    /// (which the print dialog removes when it closes).
    fn print(&mut self) {
        let title = self.path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("untitled").to_string();
        let file = if !self.path.is_empty() && !self.changed && !self.locked {
            self.path.clone()
        } else {
            let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
            let copy = format!("{}/print-{}-{}.txt", dir, std::process::id(), self.undo.len());
            if let Err(e) = fs::write(&copy, self.text()) {
                self.message = format!("cannot print: {}", e);
                return;
            }
            copy
        };
        let temp = file != self.path;
        if let Err(e) = crate::printdlg::launch(&file, &title, temp) {
            self.message = e;
        }
    }

    /// What the dialog ended with.
    fn finished(&mut self, outcome: Outcome) {
        let Outcome::Pick(path) = outcome else {
            if outcome == Outcome::Cancel {
                self.dialog = None;
            }
            return;
        };
        let Some((_, saving)) = self.dialog.take() else { return };
        let path = path.to_string_lossy().into_owned();
        if saving {
            (self.path, self.locked) = (path, false);
            self.save();
        } else if self.changed {
            // This window keeps its own text; the file opens in another.
            self.message = match crate::ipc::open(&["edit", &path]) {
                Ok(()) => "opened in a new window".into(),
                Err(e) => e,
            };
        } else {
            let (cols, rows) = (self.cols, self.rows);
            *self = Editor::new(Some(&path));
            (self.cols, self.rows) = (cols, rows);
        }
    }

    /// Put the cursor where the mouse is.
    fn point(&mut self, x: i32, y: i32) {
        let line = self.top + ((y - BAR_H - 4).max(0) / GLYPH_H) as usize;
        // Characters are not all one cell wide (CJK takes two, accents none).
        let chars = self.lines.get(line.min(self.lines.len() - 1)).map(|l| &l[self.left.min(l.len())..]).unwrap_or(&[]);
        let col = (0..=chars.len()).take_while(|&n| n == 0 || 8 + span(&chars[..n]) - glyph_w() / 2 <= x).last().unwrap_or(0);
        self.move_to(line, self.left + col);
    }

    fn follow(&mut self) {
        let (line, col) = self.at;
        self.top = self.top.clamp(line.saturating_sub(self.rows - 1), line);
        self.left = self.left.clamp(col.saturating_sub(self.cols - 1), col);
    }

    fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        self.mark.filter(|&m| m != self.at).map(|m| (m.min(self.at), m.max(self.at)))
    }

    fn selected_text(&self) -> String {
        let Some((from, to)) = self.selection() else { return String::new() };
        (from.0..=to.0)
            .map(|l| {
                let line = &self.lines[l];
                let (a, b) = (if l == from.0 { from.1 } else { 0 }, if l == to.0 { to.1 } else { line.len() });
                line[a..b].iter().collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Remember the text before a change.
    fn remember(&mut self) {
        if self.undo.len() == 200 {
            self.undo.remove(0);
        }
        self.undo.push((self.lines.clone(), self.at));
    }

    fn delete_selection(&mut self) -> bool {
        let Some((from, to)) = self.selection() else { return false };
        let tail = self.lines[to.0].split_off(to.1);
        self.lines[from.0].truncate(from.1);
        self.lines[from.0].extend(tail);
        self.lines.drain(from.0 + 1..=to.0);
        (self.at, self.mark, self.changed) = (from, None, true);
        true
    }

    fn paste(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.remember();
        self.delete_selection();
        for c in text.chars().filter(|&c| c != '\r') {
            self.insert(c);
        }
    }

    /// Select the next place the words are, after the cursor and around.
    fn find(&mut self) {
        let want: Vec<char> = self.sought.chars().collect();
        if want.is_empty() {
            return;
        }
        let n = self.lines.len();
        for step in 0..=n {
            let l = (self.at.0 + step) % n;
            let from = if step == 0 { self.at.1 } else { 0 };
            if let Some(c) = self.lines[l].windows(want.len()).enumerate().skip(from).find(|(_, w)| *w == want).map(|(c, _)| c) {
                self.mark = Some((l, c));
                self.at = (l, c + want.len());
                self.follow();
                return;
            }
        }
        self.message = format!("not found: {}", self.sought);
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
        if let Some(words) = &mut self.finding {
            match bytes {
                [b'\r'] => {
                    self.sought = std::mem::take(words);
                    self.finding = None;
                    self.find();
                }
                [0x1b] => self.finding = None,
                [0x7f] => {
                    words.pop();
                }
                [b] if (32..127).contains(b) => words.push(*b as char),
                _ => {}
            }
            return;
        }
        match bytes {
            // Ctrl+C, X, V, A, Z, F and G.
            [3] => return clip::copy(&self.selected_text()),
            [24] => {
                if self.selection().is_some() {
                    clip::copy(&self.selected_text());
                    self.remember();
                    self.delete_selection();
                    self.follow();
                }
                return;
            }
            [22] => {
                self.paste(&clip::paste());
                return self.follow();
            }
            [1] => {
                let end = self.lines.len() - 1;
                (self.mark, self.at) = (Some((0, 0)), (end, self.lines[end].len()));
                return;
            }
            [26] => {
                if let Some((lines, at)) = self.undo.pop() {
                    (self.lines, self.at, self.mark, self.changed, self.typing) = (lines, at, None, true, false);
                    self.follow();
                }
                return;
            }
            [6] => return self.finding = Some(self.sought.clone()),
            [15] => return self.open(),
            [16] => return self.print(),
            [7] => return self.find(),
            _ => {}
        }
        // Anything that changes the text replaces the selection and can be undone.
        let letter = matches!(bytes, [b] if (32..127).contains(b));
        if letter || matches!(bytes, [b'\r'] | [b'\t'] | [0x7f] | b"\x1b[3~") {
            if !(letter && self.typing && self.selection().is_none()) {
                self.remember();
            }
            if self.delete_selection() && matches!(bytes, [0x7f] | b"\x1b[3~") {
                self.typing = false;
                return self.follow();
            }
        }
        self.typing = letter;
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
            b"\x1b[5~" => self.move_to(l.saturating_sub(self.rows), col),
            b"\x1b[6~" => self.move_to(l + self.rows, col),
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

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        (self.cols, self.rows) = ((((w - 16) / glyph_w()).max(20)) as usize, (((h - BAR_H - 32) / GLYPH_H).max(3)) as usize);
        self.follow();
    }

    /// The caret, kept within the lines shown (the Open/Save dialog lies above it).
    fn typing(&self) -> Option<Rect> {
        let row = self.at.0.saturating_sub(self.top).min(self.rows.saturating_sub(1)) as i32;
        let col = self.at.1.saturating_sub(self.left).min(self.cols) as i32;
        Some(Rect { x: 8 + col * glyph_w(), y: BAR_H + 4 + row * GLYPH_H, w: 2, h: GLYPH_H })
    }

    fn title(&self) -> String {
        let name = if self.path.is_empty() { "untitled" } else { self.path.rsplit('/').next().unwrap_or("") };
        format!("{}{} - Text editor", if self.changed { "*" } else { "" }, name)
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::FIELD);
        c.fill(0, 0, c.w, BAR_H, ui::BAR);
        for (r, label) in buttons().into_iter().zip(BUTTONS) {
            ui::button(c, r, label, ui::BUTTON);
        }
        if let Some((from, to)) = self.selection() {
            for row in 0..self.rows {
                let l = self.top + row;
                if l < from.0 || l > to.0 || l >= self.lines.len() {
                    continue;
                }
                let a = if l == from.0 { from.1 } else { 0 };
                let b = if l == to.0 { to.1 } else { self.lines[l].len() + 1 };
                let line = &self.lines[l][self.left.min(self.lines[l].len())..];
                let at = |n: usize| span(&line[..n.saturating_sub(self.left).min(line.len())]) + if n > self.left + line.len() { glyph_w() } else { 0 };
                let (a, b) = (at(a), at(b));
                c.fill(8 + a, BAR_H + 4 + row as i32 * GLYPH_H, (b - a).min(self.cols as i32 * glyph_w() - a), GLYPH_H, ui::SELECT);
            }
        }
        for (i, line) in self.lines.iter().skip(self.top).take(self.rows).enumerate() {
            let mut room = self.cols as i32 * glyph_w();
            let shown: String = line
                .iter()
                .skip(self.left)
                .map(|&ch| if ch.is_control() { ' ' } else { ch })
                .take_while(|&ch| {
                    room -= text_width(ch.encode_utf8(&mut [0; 4]));
                    room >= 0
                })
                .collect();
            c.text(8, BAR_H + 4 + i as i32 * GLYPH_H, &shown, ui::TEXT);
        }
        if self.dialog.is_none() && self.at.0 >= self.top && self.at.0 < self.top + self.rows {
            let line = &self.lines[self.at.0];
            let x = span(&line[self.left.min(line.len())..self.at.1.max(self.left).min(line.len())]);
            let y = (self.at.0 - self.top) as i32;
            c.fill(8 + x, BAR_H + 4 + y * GLYPH_H, 2, GLYPH_H, ui::ACCENT);
        }
        let bottom = c.h - 24;
        c.fill(0, bottom, c.w, 24, ui::BAR);
        let status = match &self.finding {
            Some(words) => format!("Find: {}_   (Enter, Esc; Ctrl+G next)", words),
            None => format!("Line {}, column {}   {}", self.at.0 + 1, self.at.1 + 1, self.message),
        };
        c.text(8, bottom + 4, &ui::clip(&status, self.cols), ui::TEXT);
        if let Some((d, _)) = &mut self.dialog {
            d.draw(c);
        }
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        if bytes.is_empty() {
            return;
        }
        if let Some((d, _)) = &mut self.dialog {
            let outcome = d.key(&bytes);
            return self.finished(outcome);
        }
        self.message.clear();
        // Ctrl+Shift+S: save under another name.
        if p.code == 31 && p.mods & 5 == 5 {
            return self.save_as();
        }
        // Shift with a movement key stretches the selection; without it, lets it go.
        if [102, 103, 104, 105, 106, 107, 108, 109].contains(&p.code) {
            if p.mods & 1 == 0 {
                self.mark = None;
            } else if self.mark.is_none() {
                self.mark = Some(self.at);
            }
            self.typing = false;
        }
        self.edit(&bytes);
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        if let Some((d, _)) = &mut self.dialog {
            let outcome = d.click(x, y, double);
            return self.finished(outcome);
        }
        if let Some(i) = buttons().iter().position(|r| r.has(x, y)) {
            match i {
                0 => self.open(),
                1 => self.save(),
                2 => self.save_as(),
                4 => self.print(),
                _ if self.changed => self.message = "save first".into(),
                _ => *self = Editor::new(None),
            }
        } else if y >= BAR_H + 4 {
            self.point(x, y);
            (self.mark, self.dragging, self.typing) = (Some(self.at), true, false);
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        if self.dragging && self.dialog.is_none() {
            self.point(x, y);
        }
    }

    fn release(&mut self, _: i32, _: i32) {
        self.dragging = false;
    }

    fn scroll(&mut self, steps: i32) {
        if let Some((d, _)) = &mut self.dialog {
            return d.scroll(steps);
        }
        self.top = (self.top as i64 + steps as i64 * 3).clamp(0, self.lines.len() as i64 - 1) as usize;
        // The cursor stays on screen.
        // (The cursor itself stays where it is, so that a selection is not changed.)
    }

    fn may_close(&mut self) -> bool {
        if !self.changed || self.close_warned {
            return true;
        }
        (self.close_warned, self.message) = (true, "not saved! close again to throw the changes away".into());
        false
    }
}

/// Pixels that `chars` take when drawn: CJK takes two cells, accents none.
fn span(chars: &[char]) -> i32 {
    // Control characters (tabs) are drawn as one blank cell.
    text_width(&chars.iter().map(|&c| if c.is_control() { ' ' } else { c }).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_undo_and_find() {
        let mut e = Editor::new(None);
        for b in b"one two" {
            e.edit(&[*b]);
        }
        e.edit(&[1]);
        assert_eq!(e.selected_text(), "one two");
        e.edit(b"x");
        assert_eq!(e.text(), "x");
        e.edit(&[26]);
        assert_eq!(e.text(), "one two");
        e.at = (0, 0);
        e.sought = "two".into();
        e.find();
        assert_eq!(e.selected_text(), "two");
        e.paste("2\n3");
        assert_eq!(e.text(), "one 2\n3");
    }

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
