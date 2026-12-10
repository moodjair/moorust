//! Drag and drop in the file explorer, as in Nemo. Selected items dragged out of the folder
//! offer `text/uri-list` (and the paths as plain text), so they can go to another Files
//! window, the browser's upload fields, or a folder or place in this same window. Dropped
//! file lists are copied into the folder under the pointer (a folder icon, a place at the
//! side, else the folder shown); with Shift they are moved; onto Trash they are trashed.

use std::path::{Path, PathBuf};

use moorust_desk::uri;

use super::{paste, trash, Files, Kind, Side, SIDE, SIDE_ROW, STATUS_H};
use crate::canvas::Canvas;
use crate::ui::{self, Rect};

/// How far the pointer moves with the button held before a press becomes a drag.
const START: i32 = 8;

#[derive(Default)]
pub struct DragState {
    /// Where the button went down on a selected item.
    from: Option<(i32, i32)>,
    /// What to hand to the desktop when it asks.
    out: Option<Vec<(String, Vec<u8>)>>,
    /// Where a drop would go now, to light it.
    at: Option<Rect>,
}

/// Copy (or move) dropped paths into a folder. Items already in that folder, and a folder
/// dropped onto itself, are left alone, as Nemo does. Returns how many went and the last
/// failure.
pub fn drop_files(paths: &[PathBuf], into: &Path, moving: bool) -> (usize, Option<String>) {
    let (mut done, mut failed) = (0, None);
    for p in paths {
        if p.parent() == Some(into) || p == into {
            continue;
        }
        let name = p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
        match paste(p, into, moving) {
            Ok(()) => done += 1,
            Err(e) => failed = Some(format!("{}: {}", name, e)),
        }
    }
    (done, failed)
}

impl Files {
    /// A press on an item of the folder: it may become a drag.
    pub(super) fn drag_press(&mut self, x: i32, y: i32) {
        self.drag.from = self.at(x, y).filter(|i| self.chosen.contains(i)).map(|_| (x, y));
    }

    pub(super) fn drag_release(&mut self) {
        self.drag.from = None;
    }

    pub(super) fn drag_motion(&mut self, x: i32, y: i32) {
        let Some((fx, fy)) = self.drag.from else { return };
        if (x - fx).abs() < START && (y - fy).abs() < START {
            return;
        }
        self.drag.from = None;
        let paths = self.paths();
        if paths.is_empty() {
            return;
        }
        let plain: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        self.drag.out = Some(vec![
            (uri::URI_LIST.to_string(), uri::encode(&paths).into_bytes()),
            ("text/plain;charset=utf-8".to_string(), plain.join("\n").into_bytes()),
        ]);
        self.message = format!("dragging {} item(s): Shift moves", paths.len());
    }

    pub(super) fn take_drag(&mut self) -> Option<Vec<(String, Vec<u8>)>> {
        self.drag.out.take()
    }

    /// The folder a drop at (x, y) goes into, and the part of the window to light.
    fn drop_target(&self, x: i32, y: i32) -> Option<(PathBuf, Rect)> {
        let top = self.top();
        if y < top || y >= self.size.1 - STATUS_H {
            return None;
        }
        if x < SIDE {
            let row = self.side_at(y)?;
            if matches!(row, Side::Heading(_)) {
                return None;
            }
            let k = (y - top - 6) / SIDE_ROW;
            return Some((Self::side_path(&row)?, Rect { x: 4, y: top + 6 + k * SIDE_ROW, w: SIDE - 9, h: SIDE_ROW }));
        }
        if let Some(i) = self.at(x, y).filter(|&i| self.entries[i].kind == Kind::Folder) {
            return Some((self.dir().join(&self.entries[i].name), self.cell(i)?));
        }
        let area = Rect { x: SIDE, y: self.content_top(), w: self.size.0 - SIDE, h: self.size.1 - STATUS_H - self.content_top() };
        Some((self.dir(), area))
    }

    pub(super) fn drop_over(&mut self, x: i32, y: i32, mimes: &[String]) -> Option<String> {
        let target = mimes.iter().any(|m| m == uri::URI_LIST).then(|| self.drop_target(x, y)).flatten();
        self.drag.at = target.as_ref().map(|t| t.1);
        target.map(|_| uri::URI_LIST.to_string())
    }

    pub(super) fn drop_left(&mut self) {
        self.drag.at = None;
    }

    pub(super) fn drop_in(&mut self, x: i32, y: i32, data: &[u8], moving: bool) {
        self.drag.at = None;
        let Some((into, _)) = self.drop_target(x, y) else { return };
        let paths = uri::decode(&String::from_utf8_lossy(data));
        if paths.is_empty() {
            self.message = "nothing to copy: only files can be dropped here".into();
            return;
        }
        let bin = self.home.join(".Trash");
        let (done, failed) = if into == bin {
            let mut failed = None;
            let list: Vec<&PathBuf> = paths.iter().filter(|p| !p.starts_with(&bin)).collect();
            for p in &list {
                if let Err(e) = trash(&self.home, p) {
                    failed = Some(e.to_string());
                }
            }
            (list.len(), failed)
        } else {
            drop_files(&paths, &into, moving)
        };
        self.reload();
        let verb = if into == bin { "moved to the trash" } else if moving { "moved" } else { "copied" };
        self.message = failed.unwrap_or_else(|| format!("{} item(s) {}", done, verb));
    }

    /// The drag this window started is over: files may have moved away.
    pub(super) fn drag_done(&mut self) {
        let message = std::mem::take(&mut self.message);
        self.reload();
        // Keep what a drop into this same window said.
        if !message.starts_with("dragging") {
            self.message = message;
        }
    }

    /// A frame around where a drop would go.
    pub(super) fn draw_drop(&self, c: &mut Canvas) {
        let Some(r) = self.drag.at else { return };
        for (x, y, w, h) in [(r.x, r.y, r.w, 2), (r.x, r.y + r.h - 2, r.w, 2), (r.x, r.y, 2, r.h), (r.x + r.w - 2, r.y, 2, r.h)] {
            c.fill(x, y, w, h, ui::ACCENT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("desk-drop-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn a_drop_copies_and_shift_moves() {
        let base = scratch("act");
        fs::create_dir_all(base.join("from/sub")).unwrap();
        fs::create_dir_all(base.join("to")).unwrap();
        fs::write(base.join("from/My Notes.txt"), "1").unwrap();
        fs::write(base.join("from/sub/x"), "2").unwrap();
        // The list as it arrives from another window.
        let list = uri::encode(&[base.join("from/My Notes.txt"), base.join("from/sub")]);
        let paths = uri::decode(&list);
        assert_eq!(drop_files(&paths, &base.join("to"), false), (2, None));
        assert!(base.join("from/My Notes.txt").exists());
        assert_eq!(fs::read_to_string(base.join("to/sub/x")).unwrap(), "2");
        fs::remove_dir_all(base.join("to")).unwrap();
        fs::create_dir_all(base.join("to")).unwrap();
        assert_eq!(drop_files(&paths, &base.join("to"), true), (2, None));
        assert!(!base.join("from/My Notes.txt").exists());
        assert!(!base.join("from/sub").exists());
        assert_eq!(fs::read_to_string(base.join("to/My Notes.txt")).unwrap(), "1");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_drop_where_it_already_is_does_nothing() {
        let base = scratch("same");
        fs::create_dir_all(base.join("d")).unwrap();
        fs::write(base.join("a.txt"), "1").unwrap();
        assert_eq!(drop_files(&[base.join("a.txt")], &base, false), (0, None));
        assert!(!base.join("a (2).txt").exists());
        // A folder onto itself, or into its own inside, is not done.
        assert_eq!(drop_files(&[base.join("d")], &base.join("d"), true), (0, None));
        fs::create_dir_all(base.join("d/in")).unwrap();
        let (done, failed) = drop_files(&[base.join("d")], &base.join("d/in"), true);
        assert_eq!(done, 0);
        assert!(failed.is_some());
        assert!(base.join("d").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
