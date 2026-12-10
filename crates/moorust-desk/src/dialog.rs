//! The Open and Save dialog the desktop's applications share, drawn inside their own window.
//!
//! An application keeps an `Option<Dialog>`; while it is `Some`, it draws the dialog over
//! itself and gives it keys, clicks and the wheel, until one of them returns
//! `Outcome::Cancel` or `Outcome::Pick`. The browser's "Save as" for downloads can use it
//! the same way: `Dialog::save(&downloads, &suggested_name, &[])`, and on `Pick` move the
//! finished file there.

use std::fs;
use std::path::{Path, PathBuf};

use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ui::{self, Rect};

const ROW: i32 = 22;
const SIDE: i32 = 150;
const MARGIN: i32 = 14;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Still open.
    Stay,
    Cancel,
    Pick(PathBuf),
}

struct Entry {
    name: String,
    dir: bool,
}

pub struct Dialog {
    saving: bool,
    dir: PathBuf,
    entries: Vec<Entry>,
    selected: Option<usize>,
    top: usize,
    /// The file name typed (Save), or a name or path typed to go to (Open).
    name: String,
    /// Typing the name of a new folder instead.
    new_folder: bool,
    /// Lower-case extensions to show; empty shows everything.
    filter: Vec<String>,
    /// The user asked to see all files despite the filter.
    all: bool,
    /// A file of that name exists: the next Save replaces it.
    replace: Option<PathBuf>,
    message: String,
    /// The area drawn last, for clicks.
    area: Rect,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

/// Whether a directory entry is listed: no hidden files, folders always, files by extension.
pub fn visible(name: &str, dir: bool, filter: &[String]) -> bool {
    if name.starts_with('.') {
        return false;
    }
    if dir || filter.is_empty() {
        return true;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    filter.iter().any(|f| *f == ext)
}

/// Where a typed name leads: absolute as it is, `~/` from home, otherwise inside `dir`.
pub fn resolve(dir: &Path, typed: &str) -> PathBuf {
    let typed = typed.trim();
    if let Some(rest) = typed.strip_prefix("~/") {
        home().join(rest)
    } else if typed == "~" {
        home()
    } else if typed.starts_with('/') {
        PathBuf::from(typed)
    } else {
        dir.join(typed)
    }
}

/// The places of the sidebar: the usual folders that exist, then sticks under /media.
fn places() -> Vec<(String, PathBuf)> {
    let h = home();
    let mut out = vec![("Home".to_string(), h.clone())];
    for name in ["Desktop", "Documents", "Downloads", "Pictures", "Music"] {
        if h.join(name).is_dir() {
            out.push((name.to_string(), h.join(name)));
        }
    }
    let mut sticks: Vec<PathBuf> = fs::read_dir("/media").into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    sticks.sort();
    for s in sticks {
        let name = s.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        out.push((format!("USB {}", name), s));
    }
    out.push(("Computer".to_string(), PathBuf::from("/")));
    out
}

impl Dialog {
    /// Pick an existing file, starting in `start` (a folder, or a file whose folder is used).
    pub fn open(start: &Path, filter: &[&str]) -> Dialog {
        Dialog::new(false, start, "", filter)
    }

    /// Choose where to write, suggesting `name`.
    pub fn save(start: &Path, name: &str, filter: &[&str]) -> Dialog {
        Dialog::new(true, start, name, filter)
    }

    fn new(saving: bool, start: &Path, name: &str, filter: &[&str]) -> Dialog {
        let dir = if start.is_dir() { start.to_path_buf() } else { start.parent().filter(|p| p.is_dir()).map_or_else(home, Path::to_path_buf) };
        let mut d = Dialog { saving, dir, entries: Vec::new(), selected: None, top: 0, name: name.to_string(), new_folder: false, filter: filter.iter().map(|f| f.to_ascii_lowercase()).collect(), all: false, replace: None, message: String::new(), area: Rect::default() };
        d.list();
        d
    }

    fn list(&mut self) {
        let filter = if self.all { Vec::new() } else { self.filter.clone() };
        let mut entries: Vec<Entry> = match fs::read_dir(&self.dir) {
            Ok(read) => read
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let dir = e.path().is_dir();
                    visible(&name, dir, &filter).then_some(Entry { name, dir })
                })
                .collect(),
            Err(e) => {
                self.message = format!("cannot open this folder: {}", e);
                Vec::new()
            }
        };
        entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        self.entries = entries;
        (self.selected, self.top, self.replace) = (None, 0, None);
    }

    fn go(&mut self, dir: PathBuf) {
        self.dir = dir;
        self.message.clear();
        if !self.saving {
            self.name.clear();
        }
        self.list();
    }

    fn up(&mut self) {
        if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
            self.go(parent);
        }
    }

    /// Enter, the default button or a double click: go into a folder or finish.
    fn accept(&mut self) -> Outcome {
        if self.new_folder {
            let name = std::mem::take(&mut self.name);
            self.new_folder = false;
            if name.trim().is_empty() || name.contains('/') {
                self.message = "folder names cannot be empty or contain /".into();
                return Outcome::Stay;
            }
            let path = self.dir.join(name.trim());
            match fs::create_dir(&path) {
                Ok(()) => self.go(path),
                Err(e) => self.message = format!("cannot create the folder: {}", e),
            }
            return Outcome::Stay;
        }
        let typed = self.name.trim().to_string();
        let target = if !typed.is_empty() {
            resolve(&self.dir, &typed)
        } else if let Some(e) = self.selected.and_then(|i| self.entries.get(i)) {
            self.dir.join(&e.name)
        } else {
            self.message = if self.saving { "type a file name".into() } else { "choose a file".into() };
            return Outcome::Stay;
        };
        if target.is_dir() {
            if self.saving {
                // Keep the typed name only if it was a file name picked from the list.
                if !typed.is_empty() {
                    self.name.clear();
                }
            }
            self.go(target);
            return Outcome::Stay;
        }
        if self.saving {
            if target.parent().is_some_and(|p| !p.is_dir()) {
                self.message = "that folder does not exist".into();
                return Outcome::Stay;
            }
            if target.exists() && self.replace.as_ref() != Some(&target) {
                self.message = format!("{} exists: Save again to replace it", target.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()));
                self.replace = Some(target);
                return Outcome::Stay;
            }
            return Outcome::Pick(target);
        }
        if target.is_file() {
            Outcome::Pick(target)
        } else {
            self.message = "there is no such file".into();
            Outcome::Stay
        }
    }

    fn layout(&self) -> (Rect, Rect, Rect, Vec<Rect>, Rect) {
        let a = self.area;
        let side = Rect { x: a.x + 8, y: a.y + 40, w: SIDE, h: a.h - 116 };
        let list = Rect { x: a.x + SIDE + 16, y: a.y + 40, w: a.w - SIDE - 24, h: a.h - 116 };
        let field = Rect { x: a.x + 96, y: a.y + a.h - 68, w: a.w - 104, h: 26 };
        let labels = ["New folder", if self.all || self.filter.is_empty() { "All files" } else { "Filtered" }, "Cancel", if self.saving { "Save" } else { "Open" }];
        let mut at = a.x + a.w - 8;
        let mut buttons: Vec<Rect> = labels
            .iter()
            .rev()
            .map(|l| {
                let w = crate::canvas::text_width(l) + 22;
                at -= w;
                let r = Rect { x: at, y: a.y + a.h - 34, w, h: 26 };
                at -= 6;
                r
            })
            .collect();
        buttons.reverse();
        let up = Rect { x: a.x + 8, y: a.y + 8, w: 28, h: 24 };
        (side, list, field, buttons, up)
    }

    fn rows(&self) -> usize {
        let (_, list, ..) = self.layout();
        ((list.h - 4) / ROW).max(1) as usize
    }

    pub fn draw(&mut self, c: &mut Canvas) {
        let w = (c.w - 2 * MARGIN).clamp(300, 760);
        let h = (c.h - 2 * MARGIN).clamp(260, 520);
        self.area = Rect { x: (c.w - w) / 2, y: (c.h - h) / 2, w, h };
        c.shade(0, 0, c.w, c.h, 110);
        let a = self.area;
        c.shadow(a.x, a.y, a.w, a.h, 12);
        c.round(a.x - 1, a.y - 1, a.w + 2, a.h + 2, 8, ui::BORDER);
        c.round(a.x, a.y, a.w, a.h, 7, ui::BACK);
        let (side, list, field, buttons, up) = self.layout();
        ui::button(c, up, "^", ui::BUTTON);
        let title = if self.saving { "Save as" } else { "Open" };
        let path = self.dir.to_string_lossy();
        let room = ((a.w - 60) / glyph_w()).max(4) as usize;
        let head = format!("{}  {}", title, path);
        // The end of a long path matters most.
        let head = if head.chars().count() > room { format!("~{}", head.chars().skip(head.chars().count() - room + 1).collect::<String>()) } else { head };
        c.text(up.x + up.w + 10, a.y + 12, &head, ui::TEXT);
        c.round(side.x, side.y, side.w, side.h, 4, ui::BAR);
        for (i, (label, place)) in places().iter().enumerate() {
            let y = side.y + 4 + i as i32 * ROW;
            if y + ROW > side.y + side.h {
                break;
            }
            if *place == self.dir {
                c.round(side.x + 3, y, side.w - 6, ROW - 2, 3, ui::SELECT);
            }
            let kind = match label.as_str() {
                "Home" => "home",
                "Computer" => "computer",
                _ => "folder",
            };
            ui::icon(c, kind, side.x + 6, y + 2, 16);
            c.text(side.x + 28, y + 3, &ui::clip(label, ((side.w - 32) / glyph_w()) as usize), ui::TEXT);
        }
        c.round(list.x, list.y, list.w, list.h, 4, ui::FIELD);
        let rows = self.rows();
        for (row, (i, e)) in self.entries.iter().enumerate().skip(self.top).take(rows).enumerate() {
            let y = list.y + 2 + row as i32 * ROW;
            if self.selected == Some(i) {
                c.round(list.x + 2, y, list.w - 4, ROW - 1, 3, ui::SELECT);
            }
            if e.dir {
                ui::icon(c, "folder", list.x + 6, y + 2, 16);
            } else {
                c.round(list.x + 9, y + 2, 11, 16, 2, 0xd8d8d8);
                c.fill(list.x + 11, y + 7, 7, 1, 0x9a9a9a);
                c.fill(list.x + 11, y + 10, 7, 1, 0x9a9a9a);
                c.fill(list.x + 11, y + 13, 5, 1, 0x9a9a9a);
            }
            c.text(list.x + 28, y + 3, &ui::clip(&e.name, ((list.w - 34) / glyph_w()) as usize), if e.dir { ui::TEXT } else { 0xc8c8c8 });
        }
        if self.entries.is_empty() {
            c.text(list.x + 12, list.y + 10, "(empty)", ui::DIM);
        }
        let label = if self.new_folder { "New folder" } else if self.saving { "File name" } else { "Name" };
        c.text(a.x + 10, field.y + 5, label, ui::DIM);
        c.round(field.x, field.y, field.w, field.h, 4, ui::ACCENT);
        c.round(field.x + 1, field.y + 1, field.w - 2, field.h - 2, 3, ui::FIELD);
        let room = ((field.w - 16) / glyph_w()).max(1) as usize;
        let shown: String = {
            let n: Vec<char> = self.name.chars().collect();
            n[n.len().saturating_sub(room - 1)..].iter().collect()
        };
        c.text(field.x + 6, field.y + 5, &format!("{}_", shown), ui::TEXT);
        let last = buttons.len() - 1;
        for (i, (r, l)) in buttons.iter().zip(["New folder", if self.all || self.filter.is_empty() { "All files" } else { "Filtered" }, "Cancel", if self.saving { "Save" } else { "Open" }]).enumerate() {
            ui::button(c, *r, l, if i == last { ui::ACCENT } else { ui::BUTTON });
        }
        if !self.message.is_empty() {
            let room = ((buttons[0].x - a.x - 16) / glyph_w()).max(4) as usize;
            c.text(a.x + 10, a.y + a.h - 29, &ui::clip(&self.message, room), ui::NOTE);
        } else if !self.filter.is_empty() && !self.all {
            let room = ((buttons[0].x - a.x - 16) / glyph_w()).max(4) as usize;
            c.text(a.x + 10, a.y + a.h - 29, &ui::clip(&format!("Showing: {}", self.filter.join(", ")), room), ui::DIM);
        }
        let _ = GLYPH_H;
    }

    /// The bytes of a key, as `keys::bytes_for` gives them.
    pub fn key(&mut self, bytes: &[u8]) -> Outcome {
        match bytes {
            [0x1b] if self.new_folder => {
                (self.new_folder, self.name) = (false, String::new());
                Outcome::Stay
            }
            [0x1b] => Outcome::Cancel,
            [b'\r'] => self.accept(),
            [0x7f] => {
                if self.name.pop().is_none() && !self.new_folder {
                    self.up();
                }
                self.replace = None;
                Outcome::Stay
            }
            b"\x1b[A" | b"\x1b[B" => {
                if !self.entries.is_empty() {
                    let next = match (self.selected, bytes == b"\x1b[A") {
                        (None, _) => 0,
                        (Some(i), true) => i.saturating_sub(1),
                        (Some(i), false) => (i + 1).min(self.entries.len() - 1),
                    };
                    self.choose(next);
                }
                Outcome::Stay
            }
            [b] if (32..127).contains(b) => {
                self.name.push(*b as char);
                self.replace = None;
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    fn choose(&mut self, i: usize) {
        self.selected = Some(i);
        let rows = self.rows();
        self.top = self.top.clamp(i.saturating_sub(rows - 1), i);
        // Choosing a file fills the name in, so Save writes over it (after asking).
        if let Some(e) = self.entries.get(i) {
            if !e.dir && !self.new_folder {
                self.name = e.name.clone();
            }
        }
    }

    pub fn click(&mut self, x: i32, y: i32, double: bool) -> Outcome {
        let (side, list, _, buttons, up) = self.layout();
        if up.has(x, y) {
            self.up();
        } else if let Some(i) = buttons.iter().position(|r| r.has(x, y)) {
            match i {
                0 => {
                    (self.new_folder, self.name) = (true, String::new());
                    self.message = "type the folder's name, then Enter".into();
                }
                1 => {
                    self.all = !self.all;
                    self.list();
                }
                2 => return Outcome::Cancel,
                _ => return self.accept(),
            }
        } else if side.has(x, y) {
            let i = ((y - side.y - 4) / ROW) as usize;
            if let Some((_, place)) = places().into_iter().nth(i) {
                self.go(place);
            }
        } else if list.has(x, y) {
            let i = self.top + ((y - list.y - 2) / ROW) as usize;
            if i < self.entries.len() {
                self.choose(i);
                if double {
                    if self.entries[i].dir {
                        let next = self.dir.join(&self.entries[i].name);
                        if self.saving {
                            // A folder was opened: the typed file name stays.
                        }
                        self.go(next);
                    } else {
                        return self.accept();
                    }
                }
            } else {
                self.selected = None;
            }
        } else if !self.area.has(x, y) {
            // A click beside the dialog does nothing; Cancel closes it.
        }
        Outcome::Stay
    }

    pub fn scroll(&mut self, steps: i32) {
        let max = self.entries.len().saturating_sub(self.rows());
        self.top = (self.top as i64 + steps as i64 * 3).clamp(0, max as i64) as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering() {
        let f = vec!["png".to_string(), "jpg".to_string()];
        assert!(visible("a.PNG", false, &f));
        assert!(!visible("a.txt", false, &f));
        assert!(visible("Pictures", true, &f));
        assert!(!visible(".hidden.png", false, &f));
        assert!(visible("notes", false, &[]));
        assert!(!visible("noext", false, &f));
    }

    #[test]
    fn typed_names() {
        let dir = Path::new("/data/home/budi");
        assert_eq!(resolve(dir, "a.txt"), PathBuf::from("/data/home/budi/a.txt"));
        assert_eq!(resolve(dir, "/etc/x"), PathBuf::from("/etc/x"));
        assert_eq!(resolve(dir, " sub/b "), PathBuf::from("/data/home/budi/sub/b"));
    }

    #[test]
    fn save_asks_before_replacing_and_creates_folders() {
        let root = std::env::temp_dir().join(format!("desk-dialog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("old.txt"), "x").unwrap();
        let mut d = Dialog::save(&root, "new.txt", &[]);
        assert_eq!(d.key(b"\r"), Outcome::Pick(root.join("new.txt")));
        let mut d = Dialog::save(&root, "old.txt", &[]);
        assert_eq!(d.key(b"\r"), Outcome::Stay);
        assert_eq!(d.key(b"\r"), Outcome::Pick(root.join("old.txt")));
        // A new folder, then the dialog is inside it.
        let mut d = Dialog::open(&root, &["txt"]);
        d.new_folder = true;
        for b in b"sub" {
            d.key(&[*b]);
        }
        d.key(b"\r");
        assert_eq!(d.dir, root.join("sub"));
        d.key(&[0x7f]);
        assert_eq!(d.dir, root);
        // Open: the listed file, by arrow keys.
        d.key(b"\x1b[B");
        d.key(b"\x1b[B");
        assert_eq!(d.key(b"\r"), Outcome::Pick(root.join("old.txt")));
        assert_eq!(d.key(&[0x1b]), Outcome::Cancel);
        let _ = fs::remove_dir_all(&root);
    }
}
