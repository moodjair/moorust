//! The file explorer.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::ui::{self, Rect};

const W: i32 = 640;
const ROWS: usize = 18;
const ROW_H: i32 = 20;
const LIST_Y: i32 = 86;
const TOOLS: [&str; 7] = ["Up", "Home", "New folder", "Copy", "Cut", "Paste", "Delete"];

struct Entry {
    name: String,
    dir: bool,
    size: u64,
}

pub struct Files {
    dir: PathBuf,
    entries: Vec<Entry>,
    chosen: usize,
    top: usize,
    /// What Paste will put here, and whether it is moved.
    clipboard: Option<(PathBuf, bool)>,
    /// A second press of Delete is needed for this path.
    deleting: Option<PathBuf>,
    naming: Option<String>,
    message: String,
    hidden: bool,
    children: Vec<Child>,
    width: i32,
    rows: usize,
}

fn human(n: u64) -> String {
    match n {
        0..=1023 => format!("{} B", n),
        1024..=1_048_575 => format!("{} KB", n / 1024),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// Copy a file, link or directory tree. Nothing that exists is replaced.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::other("a file of that name is already there"));
    }
    let meta = fs::symlink_metadata(from)?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)
    } else if meta.is_dir() {
        fs::create_dir(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        fs::copy(from, to).map(drop)
    } else {
        Err(io::Error::other("devices and pipes are not copied"))
    }
}

fn paste(from: &Path, into: &Path, cut: bool) -> io::Result<()> {
    let name = from.file_name().ok_or_else(|| io::Error::other("nothing to paste"))?;
    // Into itself would never end.
    if into.starts_with(from) {
        return Err(io::Error::other("a folder cannot go into itself"));
    }
    let to = into.join(name);
    if cut && fs::symlink_metadata(&to).is_err() && fs::rename(from, &to).is_ok() {
        return Ok(());
    }
    copy(from, &to)?;
    if cut {
        remove(from)?;
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

impl Files {
    pub fn new(dir: Option<&str>) -> Files {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let mut f = Files { dir: dir.unwrap_or(&home).into(), entries: Vec::new(), chosen: 0, top: 0, clipboard: None, deleting: None, naming: None, message: String::new(), hidden: false, children: Vec::new(), width: W, rows: ROWS };
        f.reload();
        f
    }

    fn reload(&mut self) {
        self.entries = match fs::read_dir(&self.dir) {
            Ok(list) => list
                .flatten()
                .map(|e| {
                    let meta = fs::metadata(e.path()).ok();
                    Entry { name: e.file_name().to_string_lossy().into_owned(), dir: meta.as_ref().is_some_and(|m| m.is_dir()), size: meta.map_or(0, |m| m.len()) }
                })
                .filter(|e| self.hidden || !e.name.starts_with('.'))
                .collect(),
            Err(e) => {
                self.message = e.to_string();
                Vec::new()
            }
        };
        self.entries.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
        self.chosen = self.chosen.min(self.entries.len().saturating_sub(1));
        self.follow();
    }

    fn go(&mut self, dir: PathBuf) {
        (self.dir, self.chosen, self.top) = (dir, 0, 0);
        self.message.clear();
        self.reload();
    }

    fn selected(&self) -> Option<PathBuf> {
        self.entries.get(self.chosen).map(|e| self.dir.join(&e.name))
    }

    fn follow(&mut self) {
        self.top = self.top.clamp(self.chosen.saturating_sub(self.rows - 1), self.chosen);
    }

    fn open(&mut self) {
        let Some(path) = self.selected() else { return };
        if self.entries[self.chosen].dir {
            self.go(path);
            return;
        }
        // Only ordinary files: opening a device or pipe could hang.
        if !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            self.message = "this is not an ordinary file".into();
            return;
        }
        match Command::new("/proc/self/exe").arg("edit").arg(&path).spawn() {
            Ok(c) => self.children.push(c),
            Err(e) => self.message = e.to_string(),
        }
    }

    fn tool(&mut self, i: usize) {
        self.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        if i != 6 {
            self.deleting = None;
        }
        match TOOLS[i] {
            "Up" => {
                if let Some(p) = self.dir.parent() {
                    self.go(p.into());
                }
            }
            "Home" => self.go(std::env::var("HOME").unwrap_or_else(|_| "/".into()).into()),
            "New folder" => self.naming = Some(String::new()),
            "Copy" | "Cut" => {
                if let Some(p) = self.selected() {
                    self.message = format!("{} - now go to a folder and Paste", p.display());
                    self.clipboard = Some((p, TOOLS[i] == "Cut"));
                }
            }
            "Paste" => {
                let Some((from, cut)) = self.clipboard.clone() else {
                    self.message = "nothing copied yet".into();
                    return;
                };
                self.message = match paste(&from, &self.dir, cut) {
                    Ok(()) => {
                        if cut {
                            self.clipboard = None;
                        }
                        "pasted".into()
                    }
                    Err(e) => format!("paste: {}", e),
                };
                self.reload();
            }
            _ => {
                let Some(path) = self.selected() else { return };
                if self.deleting.as_ref() == Some(&path) {
                    self.deleting = None;
                    self.message = remove(&path).map_or_else(|e| format!("delete: {}", e), |()| "deleted".into());
                    self.reload();
                } else {
                    self.message = format!("press Delete again to remove {}", path.display());
                    self.deleting = Some(path);
                }
            }
        }
    }
}

impl App for Files {
    fn size(&self) -> (i32, i32) {
        (W, LIST_Y + ROWS as i32 * ROW_H + 28)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        (self.width, self.rows) = (w.max(360), (((h - LIST_Y - 28) / ROW_H).max(2)) as usize);
        self.follow();
    }

    fn title(&self) -> String {
        "Files".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        let room = ((self.width - 16) / glyph_w()) as usize;
        c.fill(0, 0, c.w, c.h, ui::FIELD);
        c.fill(0, 0, c.w, LIST_Y, ui::BAR);
        for (r, label) in ui::row(8, 6, &TOOLS).into_iter().zip(TOOLS) {
            let armed = label == "Delete" && self.deleting.is_some();
            ui::button(c, r, label, if armed { ui::WARN } else { ui::BUTTON });
        }
        c.fill(8, 38, self.width - 16, 24, ui::FIELD);
        c.text(14, 42, &ui::clip(&self.dir.display().to_string(), room - 2), ui::TEXT);
        c.text(14, 66, "Name", ui::DIM);
        c.text(self.width - 120, 66, "Size", ui::DIM);
        for (row, (i, e)) in self.entries.iter().enumerate().skip(self.top).take(self.rows).enumerate() {
            let y = LIST_Y + row as i32 * ROW_H;
            if i == self.chosen {
                c.fill(0, y, self.width, ROW_H, ui::ACCENT);
            }
            // A small folder or sheet of paper before the name.
            if e.dir {
                c.fill(12, y + 4, 6, 3, 0xd9a93f);
                c.fill(12, y + 6, 14, 10, 0xd9a93f);
            } else {
                c.fill(14, y + 3, 10, 14, 0xc8ccd4);
            }
            c.text(34, y + 2, &ui::clip(&e.name, ((self.width - 180) / glyph_w()) as usize), ui::TEXT);
            let size = if e.dir { "folder".into() } else { human(e.size) };
            c.text(self.width - 120, y + 2, &size, ui::TEXT);
        }
        let bottom = c.h - 24;
        c.fill(0, bottom, self.width, 24, ui::BAR);
        let status = match &self.naming {
            Some(n) => format!("New folder name: {}_   (Enter, Esc)", n),
            None if self.message.is_empty() => format!("{} items   Ctrl+H shows hidden files", self.entries.len()),
            None => self.message.clone(),
        };
        c.text(8, bottom + 4, &ui::clip(&status, room), ui::TEXT);
    }

    fn key(&mut self, p: Press) {
        let bytes = crate::keys::bytes_for(p.code, p.mods, p.locked, false);
        if let Some(name) = &mut self.naming {
            match bytes.as_slice() {
                [b'\r'] => {
                    let name = std::mem::take(name);
                    self.naming = None;
                    if !name.is_empty() && !name.contains('/') {
                        self.message = fs::create_dir(self.dir.join(&name)).map_or_else(|e| e.to_string(), |()| String::new());
                        self.reload();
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
        match bytes.as_slice() {
            b"\x1b[A" => self.chosen = self.chosen.saturating_sub(1),
            b"\x1b[B" => self.chosen = (self.chosen + 1).min(self.entries.len().saturating_sub(1)),
            [b'\r'] => self.open(),
            [0x7f] => self.tool(0),
            b"\x1b[3~" => self.tool(6),
            [3] => self.tool(3),
            [24] => self.tool(4),
            [22] => self.tool(5),
            [8] => {
                self.hidden = !self.hidden;
                self.reload();
            }
            _ => {}
        }
        self.follow();
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        if let Some(i) = ui::row(8, 6, &TOOLS).iter().position(|r: &Rect| r.has(x, y)) {
            self.tool(i);
        } else if y >= LIST_Y {
            let i = self.top + ((y - LIST_Y) / ROW_H) as usize;
            if i < self.entries.len() && y < LIST_Y + self.rows as i32 * ROW_H {
                if self.deleting.is_some() && i != self.chosen {
                    self.deleting = None;
                }
                self.chosen = i;
                if double {
                    self.open();
                }
            }
        }
    }

    fn scroll(&mut self, steps: i32) {
        let last = self.entries.len().saturating_sub(self.rows);
        self.top = (self.top as i64 + steps as i64 * 3).clamp(0, last as i64) as usize;
        self.chosen = self.chosen.clamp(self.top, (self.top + self.rows - 1).min(self.entries.len().saturating_sub(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_and_moves_trees_without_replacing() {
        let base = std::env::temp_dir().join(format!("desk-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/sub")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        fs::write(base.join("a/sub/x"), "1").unwrap();
        paste(&base.join("a"), &base.join("b"), false).unwrap();
        assert_eq!(fs::read_to_string(base.join("b/a/sub/x")).unwrap(), "1");
        assert!(paste(&base.join("a"), &base.join("b"), true).is_err());
        assert!(base.join("a").exists());
        assert!(paste(&base.join("a"), &base.join("a/sub"), false).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
