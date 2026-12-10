//! Clipboard history: the last texts copied, in memory only (never written to disk), shown
//! by Super+V. Choosing one makes the desktop itself hold the clipboard with that text, so
//! that Ctrl+V pastes it in any application.
//!
//! Texts come two ways: an outside application's selection, read as it is made (beside the
//! copy that goes to the shared clipboard file), and the desktop's own applications, which
//! write that file. Selections marked as passwords are left out, and so is everything while
//! the login screen or the lock is up.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use wayland_server::Resource;

use super::{Popup, State, PANEL_H};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ui;

/// How many texts are kept, and the largest one.
pub const KEEP: usize = 20;
pub const LIMIT: usize = 1 << 20;
/// Rows of the popup: tall enough for a finger.
const ROW: i32 = 44;
const ROWS: usize = 8;
const HEAD: i32 = 40;
const FOOT: i32 = 52;

#[derive(Default)]
pub struct History {
    /// Newest first.
    items: VecDeque<String>,
    /// Texts read by helper threads from outside applications, waiting to be added.
    inbox: Arc<Mutex<Vec<String>>>,
    /// The shared clipboard file's time when last looked at, and when that was.
    seen: Option<SystemTime>,
    looked: Option<Instant>,
    /// The first row shown in the popup, and the row the arrow keys are on.
    top: usize,
    cursor: usize,
}

impl History {
    /// Remember a text as the newest; an old copy of it moves to the front rather than
    /// being kept twice. Empty and oversized texts are not kept.
    pub fn add(&mut self, text: &str) -> bool {
        if text.trim().is_empty() || text.len() > LIMIT {
            return false;
        }
        self.items.retain(|t| t != text);
        self.items.push_front(text.to_string());
        self.items.truncate(KEEP);
        true
    }

    pub fn clear(&mut self) {
        self.items.clear();
        (self.top, self.cursor) = (0, 0);
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.clear();
        }
    }

    #[cfg(test)]
    pub fn items(&self) -> &VecDeque<String> {
        &self.items
    }

    /// Where a helper thread puts what it read.
    pub fn inbox(&self) -> Arc<Mutex<Vec<String>>> {
        self.inbox.clone()
    }

    fn take_inbox(&mut self) {
        let texts = self.inbox.lock().map(|mut i| std::mem::take(&mut *i)).unwrap_or_default();
        for t in texts {
            self.add(&t);
        }
    }

    fn scroll(&mut self, steps: i32) {
        let most = self.items.len().saturating_sub(ROWS) as i64;
        self.top = (self.top as i64 + steps as i64).clamp(0, most) as usize;
    }

    /// Keep the row of the arrow keys in view.
    fn follow(&mut self) {
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
        self.top = self.top.clamp(self.cursor.saturating_sub(ROWS - 1), self.cursor);
    }
}

/// Whether the program that made a selection marked it as a password. KeePassXC and KDE
/// programs add the type `x-kde-passwordManagerHint` for that; no other hint is in use.
pub fn secret(mimes: &[String]) -> bool {
    mimes.iter().any(|m| m.to_ascii_lowercase().contains("passwordmanagerhint"))
}

/// One line for a row: the first non-empty line, with how many more there are.
pub fn preview(text: &str, room: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let first = lines.first().map_or("", |l| l.trim()).replace('\t', " ");
    let more = if lines.len() > 1 { format!("  (+{} lines)", lines.len() - 1) } else { String::new() };
    let keep = room.saturating_sub(more.chars().count()).max(4);
    format!("{}{}", ui::clip(&first, keep), more)
}

impl State {
    /// Bring in what was copied since the last look: helper threads' texts, and the shared
    /// file when one of the desktop's own applications wrote it.
    pub(super) fn clip_tick(&mut self) {
        if self.greeting() {
            // Whatever comes in while nobody is logged in, or behind the lock, is dropped.
            if let Ok(mut inbox) = self.ext.clips.inbox.lock() {
                inbox.clear();
            }
            return;
        }
        self.ext.clips.take_inbox();
        if self.ext.clips.looked.is_some_and(|t| t.elapsed().as_millis() < 500) {
            return;
        }
        self.ext.clips.looked = Some(Instant::now());
        let Some((path, ..)) = self.clip_path() else { return };
        // The lock keeps a helper from writing the file between our look at its time and
        // at the time it set: what it wrote came from a client and was handled above.
        let lock = self.ext.bridged.clone();
        let Ok(bridged) = lock.lock() else { return };
        let Ok(meta) = std::fs::metadata(&path) else { return };
        let when = meta.modified().ok();
        if when == self.ext.clips.seen {
            return;
        }
        self.ext.clips.seen = when;
        if when == *bridged || !meta.is_file() || meta.len() as usize > LIMIT {
            return;
        }
        drop(bridged);
        if let Ok(text) = std::fs::read_to_string(&path) {
            self.ext.clips.add(&text);
        }
    }

    /// Super+V: the history, or closed again.
    pub(super) fn toggle_clips(&mut self) {
        self.menu = false;
        if self.popup == Some(Popup::Clips) {
            self.popup = None;
        } else {
            self.clip_tick();
            let h = &mut self.ext.clips;
            (h.top, h.cursor) = (0, 0);
            self.popup = Some(Popup::Clips);
        }
        self.dirty = true;
    }

    /// Make the desktop hold the clipboard with entry `k`: the client that held it lets go,
    /// the text goes into the shared file, and the focused application is offered it.
    pub(super) fn use_clip(&mut self, k: usize) {
        let Some(text) = self.ext.clips.items.get(k).cloned() else { return };
        let Some((path, uid, gid)) = self.clip_path() else { return };
        if let Some((source, _)) = self.ext.selection.take() {
            if source.is_alive() {
                source.cancelled();
            }
        }
        if std::fs::write(&path, &text).is_ok() {
            let _ = std::os::unix::fs::chown(&path, Some(uid), Some(gid));
            self.ext.clips.seen = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        }
        self.ext.clips.add(&text);
        self.offer_selection();
        self.popup = None;
        self.dirty = true;
    }

    /// Keys while the history is open; true when the key was taken.
    pub(super) fn clips_key(&mut self, code: u32) -> bool {
        // Super+V opens and closes it.
        if code == 47 && self.mods & 64 != 0 {
            self.toggle_clips();
            return true;
        }
        if self.popup != Some(Popup::Clips) {
            return false;
        }
        let h = &mut self.ext.clips;
        match code {
            103 => h.cursor = h.cursor.saturating_sub(1),
            108 => h.cursor += 1,
            28 | 96 => {
                let k = h.cursor;
                self.use_clip(k);
                return true;
            }
            // Delete takes one entry away.
            111 => {
                if h.cursor < h.items.len() {
                    h.items.remove(h.cursor);
                }
            }
            1 => self.popup = None,
            // Super does not open the menu over the history, so that Super+V closes it.
            125 | 126 => return true,
            // Other modifiers pass, so that they do not get stuck in the application.
            29 | 97 | 42 | 54 | 56 | 100 => return false,
            _ => {}
        }
        self.ext.clips.follow();
        self.dirty = true;
        true
    }

    pub(super) fn clips_wheel(&mut self, steps: i32) {
        self.ext.clips.scroll(steps);
    }

    pub(super) fn clips_rect(&self) -> ui::Rect {
        let (w, h) = self.screen;
        let rows = self.ext.clips.items.len().clamp(1, ROWS) as i32;
        let pw = 560.min(w - 20);
        let ph = HEAD + rows * ROW + FOOT;
        ui::Rect { x: (w - pw) / 2, y: ((h - PANEL_H - ph) / 2).max(0), w: pw, h: ph }
    }

    fn clear_rect(r: ui::Rect) -> ui::Rect {
        ui::Rect { x: r.x + 14, y: r.y + r.h - FOOT + 10, w: 150, h: FOOT - 20 }
    }

    pub(super) fn clips_click(&mut self, x: i32, y: i32) {
        let r = self.clips_rect();
        self.popup = Some(Popup::Clips);
        if Self::clear_rect(r).has(x, y) {
            self.ext.clips.clear();
            return;
        }
        let list = r.y + HEAD;
        if y >= list && y < r.y + r.h - FOOT {
            let k = self.ext.clips.top + ((y - list) / ROW) as usize;
            self.use_clip(k);
        }
    }

    pub(super) fn draw_clips(&self, c: &mut Canvas, r: ui::Rect) {
        let h = &self.ext.clips;
        let hover = |rx: i32, ry: i32, rw: i32, rh: i32| self.pointer.0 >= rx && self.pointer.0 < rx + rw && self.pointer.1 >= ry && self.pointer.1 < ry + rh;
        c.text(r.x + 16, r.y + 12, "Clipboard history", ui::TEXT);
        let hint = "Super+V";
        c.text(r.x + r.w - 16 - hint.len() as i32 * glyph_w(), r.y + 12, hint, ui::DIM);
        c.fill(r.x + 10, r.y + HEAD - 4, r.w - 20, 1, 0x454545);
        let list = r.y + HEAD;
        if h.items.is_empty() {
            c.text(r.x + 16, list + (ROW - GLYPH_H) / 2, "Nothing copied yet", ui::DIM);
        }
        let room = ((r.w - 40) / glyph_w()).max(4) as usize;
        for (k, text) in h.items.iter().enumerate().skip(h.top).take(ROWS) {
            let y = list + (k - h.top) as i32 * ROW;
            if k == h.cursor || hover(r.x, y, r.w, ROW) {
                c.round(r.x + 4, y + 2, r.w - 8, ROW - 4, 4, ui::SELECT);
            } else if k > h.top {
                c.fill(r.x + 14, y, r.w - 28, 1, 0x3a3a3a);
            }
            c.text(r.x + 18, y + (ROW - GLYPH_H) / 2, &preview(text, room), ui::TEXT);
        }
        if h.items.len() > ROWS {
            let track = ROWS as i32 * ROW;
            let all = h.items.len() as i32;
            c.fill(r.x + r.w - 6, list + track * h.top as i32 / all, 3, track * ROWS as i32 / all, 0x5a5a5a);
        }
        let foot = r.y + r.h - FOOT;
        c.fill(r.x + 10, foot + 2, r.w - 20, 1, 0x454545);
        let clear = Self::clear_rect(r);
        ui::button(c, clear, "Clear history", if hover(clear.x, clear.y, clear.w, clear.h) { 0x5a5a5a } else { ui::BUTTON });
        let tip = "pick one, then Ctrl+V";
        c.text(r.x + r.w - 16 - tip.len() as i32 * glyph_w(), clear.y + (clear.h - GLYPH_H) / 2, tip, ui::DIM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_without_doubles() {
        let mut h = History::default();
        assert!(h.add("one"));
        assert!(h.add("two"));
        assert!(h.add("one"));
        assert_eq!(h.items().iter().map(String::as_str).collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn keeps_twenty_and_skips_empty_and_huge() {
        let mut h = History::default();
        for i in 0..25 {
            h.add(&format!("text {}", i));
        }
        assert_eq!(h.items().len(), KEEP);
        assert_eq!(h.items()[0], "text 24");
        assert_eq!(h.items()[KEEP - 1], "text 5");
        assert!(!h.add("   \n"));
        assert!(!h.add(&"x".repeat(LIMIT + 1)));
        assert!(h.add(&"x".repeat(LIMIT)));
        h.clear();
        assert!(h.items().is_empty());
    }

    #[test]
    fn helper_texts_arrive_through_the_inbox() {
        let mut h = History::default();
        h.inbox().lock().unwrap().extend(["a".to_string(), "b".to_string()]);
        h.take_inbox();
        assert_eq!(h.items().iter().map(String::as_str).collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn password_hints_are_secret() {
        let m = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(secret(&m(&["text/plain;charset=utf-8", "x-kde-passwordManagerHint"])));
        assert!(!secret(&m(&["text/plain;charset=utf-8", "UTF8_STRING"])));
    }

    #[test]
    fn previews_are_one_line() {
        assert_eq!(preview("\n  hello\tworld\nsecond\nthird", 40), "hello world  (+2 lines)");
        assert_eq!(preview("abcdefghij", 6), "abcde~");
    }

    #[test]
    fn arrow_keys_scroll_the_list() {
        let mut h = History::default();
        for i in 0..12 {
            h.add(&i.to_string());
        }
        h.cursor = 10;
        h.follow();
        assert_eq!(h.top, 10 - (ROWS - 1));
        h.cursor = 50;
        h.follow();
        assert_eq!(h.cursor, 11);
    }
}
