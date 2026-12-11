//! The start menu: groups on the left, the chosen group's entries on the right, and "Lock
//! screen" and "Log out" below the groups. Typing finds entries of every group. It works
//! with the mouse, the arrow keys and Enter, and by touch; a list too long for the screen
//! has a "More" row.

use super::{State, ITEM_H, PANEL_H};
use crate::apps;
use crate::canvas::{Canvas, GLYPH_H};
use crate::chromium::Browser;
use crate::panel;
use crate::ui;

const CAT_W: i32 = 130;
const LIST_W: i32 = 220;
pub const MENU_W: i32 = CAT_W + LIST_W;
/// Above the entries: the user's name and the search field.
const HEAD: i32 = 66;

/// The groups, in the order shown; empty ones are left out.
const GROUPS: [&str; 5] = ["Internet", "Office", "Programming", "Media", "System"];

/// Menu entries: label, group (none for the two below the groups) and the arguments `desk`
/// is started with.
pub const MENU: [(&str, &str, &[&str]); 21] = [
    ("Web browser", "Internet", &["browser"]),
    // Only listed when their add-ons are installed.
    ("Chromium", "Internet", &["chromium"]),
    ("Google Chrome", "Internet", &["chrome"]),
    ("File explorer", "System", &["files"]),
    ("Text editor", "Office", &["edit"]),
    ("Image viewer", "Media", &["view"]),
    ("Media player", "Media", &["play"]),
    ("Document viewer", "Office", &["pdf"]),
    ("Terminal", "System", &["term"]),
    ("Calculator", "Office", &["calc"]),
    ("Network", "System", &["network"]),
    ("Software", "System", &["store"]),
    ("Task manager", "System", &["tasks"]),
    ("Disks", "System", &["disks"]),
    ("System logs", "System", &["logs"]),
    ("Settings", "System", &["settings"]),
    // Only in the live session (see `entries`).
    ("Install MooRust", "System", &["install"]),
    ("System monitor", "System", &["term", "top"]),
    ("Midnight Commander", "System", &["term", "mc"]),
    ("Lock screen", "", &["lock"]),
    ("Log out", "", &["logout"]),
];

#[derive(Clone)]
pub struct Entry {
    pub label: String,
    group: &'static str,
    args: Vec<String>,
}

/// What an open menu holds.
#[derive(Default)]
pub struct Menu {
    entries: Vec<Entry>,
    /// The group shown, the entry the keys are on, and the page of a long list.
    group: &'static str,
    chosen: usize,
    page: usize,
}

/// Where things are for the entries now listed.
struct Layout {
    groups: Vec<&'static str>,
    list: Vec<Entry>,
    rows: usize,
    /// Entries on a page; with more than one page the last row turns them.
    page_size: usize,
    pages: usize,
    top: i32,
}

fn icon(args: &[String]) -> &str {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        ["term", "top"] => "tasks",
        ["term", "mc"] => "mc",
        ["chromium" | "chrome", ..] => "browser",
        ["app", "remmina", ..] => "network",
        ["app", "vlc", ..] => "play",
        ["app", ..] => "edit",
        [] => "logout",
        _ => args[0].as_str(),
    }
}

/// What the menu lists now: the programs of the system and the add-ons installed, and what
/// ArtCraft Launcher put in the user's own menu.
fn entries(home: &str) -> Vec<Entry> {
    let mut all: Vec<Entry> = MENU
        .iter()
        .filter(|m| [Browser::Chromium, Browser::Chrome].iter().all(|b| m.2 != [b.command()] || b.installed()))
        // A system that is installed has nothing to install.
        .filter(|m| m.2 != ["install"] || crate::installer::live())
        .map(|&(label, group, args)| Entry { label: label.into(), group, args: args.iter().map(|a| a.to_string()).collect() })
        .collect();
    for app in apps::APPS.iter().filter(|a| apps::version(a.id).is_some()) {
        all.push(Entry { label: app.name.into(), group: app.group, args: vec!["app".into(), app.id.into()] });
    }
    for (label, file) in apps::user_entries(home) {
        all.push(Entry { label, group: "Office", args: vec!["app".into(), "artcraft".into(), "--entry".into(), file.to_string_lossy().into_owned()] });
    }
    all
}

impl State {
    pub(super) fn open_menu(&mut self) {
        self.menu = true;
        self.search.clear();
        let home = self.session.as_ref().map_or_else(String::new, |s| s.user.home.clone());
        self.start_menu = Menu { entries: entries(&home), group: GROUPS[0], chosen: 0, page: 0 };
    }

    fn menu_layout(&self) -> Layout {
        let all = &self.start_menu.entries;
        let groups: Vec<&str> = GROUPS.into_iter().filter(|g| all.iter().any(|e| e.group == *g)).collect();
        let list: Vec<Entry> = if self.search.is_empty() {
            all.iter().filter(|e| e.group == self.start_menu.group).cloned().collect()
        } else {
            let labels: Vec<&str> = all.iter().map(|e| e.label.as_str()).collect();
            panel::find_entries(&labels, &self.search).into_iter().map(|i| all[i].clone()).collect()
        };
        // As tall as the fullest group needs, so that choosing another one moves nothing.
        let fullest = GROUPS.iter().map(|g| all.iter().filter(|e| e.group == *g).count()).max().unwrap_or(0);
        let room = ((self.screen.1 - PANEL_H - HEAD) / ITEM_H).max(4) as usize;
        let rows = fullest.max(groups.len() + 2).min(room);
        let page_size = if list.len() > rows { rows - 1 } else { rows };
        let pages = list.len().div_ceil(page_size).max(1);
        Layout { groups, list, rows, page_size, pages, top: self.screen.1 - PANEL_H - ITEM_H * rows as i32 }
    }

    /// Whether a point is on the open menu.
    pub(super) fn on_menu(&self, x: i32, y: i32) -> bool {
        x >= 0 && x < MENU_W && y >= self.menu_layout().top - HEAD && y < self.screen.1 - PANEL_H
    }

    fn start(&mut self, entry: &Entry) {
        self.menu = false;
        let args: Vec<&str> = entry.args.iter().map(String::as_str).collect();
        self.launch(&args);
    }

    fn special(&mut self, label: &str) {
        if let Some(e) = self.start_menu.entries.iter().find(|e| e.label == label).cloned() {
            self.start(&e);
        }
    }

    /// A click or tap on the menu (see `on_menu`).
    pub(super) fn menu_click(&mut self, x: i32, y: i32) {
        let l = self.menu_layout();
        if y < l.top {
            return;
        }
        let row = ((y - l.top) / ITEM_H) as usize;
        if x < CAT_W {
            if row + 1 == l.rows {
                self.special("Log out");
            } else if row + 2 == l.rows {
                self.special("Lock screen");
            } else if let Some(&g) = l.groups.get(row) {
                self.search.clear();
                (self.start_menu.group, self.start_menu.chosen, self.start_menu.page) = (g, 0, 0);
            }
        } else if l.pages > 1 && row == l.page_size {
            self.start_menu.page = (self.start_menu.page + 1) % l.pages;
            self.start_menu.chosen = self.start_menu.page * l.page_size;
        } else if row < l.page_size {
            if let Some(e) = l.list.get(self.start_menu.page * l.page_size + row) {
                self.start(&e.clone());
            }
        }
    }

    /// The mouse over a group shows it.
    pub(super) fn menu_hover(&mut self) {
        let (x, y) = self.pointer;
        if !self.search.is_empty() || x >= CAT_W || !self.on_menu(x, y) {
            return;
        }
        let l = self.menu_layout();
        if y >= l.top {
            if let Some(&g) = l.groups.get(((y - l.top) / ITEM_H) as usize) {
                if g != self.start_menu.group {
                    (self.start_menu.group, self.start_menu.chosen, self.start_menu.page) = (g, 0, 0);
                }
            }
        }
    }

    /// A key while the menu is open: Linux key codes for arrows, Enter and Backspace;
    /// anything typed searches.
    pub(super) fn menu_key(&mut self, code: u32, typed: &str) {
        let l = self.menu_layout();
        let count = l.list.len();
        match code {
            14 => {
                self.search.pop();
                (self.start_menu.chosen, self.start_menu.page) = (0, 0);
            }
            28 | 96 => {
                if let Some(e) = l.list.get(self.start_menu.chosen) {
                    self.start(&e.clone());
                }
            }
            // Up and down.
            103 | 108 if count > 0 => {
                self.start_menu.chosen = (self.start_menu.chosen + if code == 103 { count - 1 } else { 1 }) % count;
                self.start_menu.page = self.start_menu.chosen / l.page_size;
            }
            // Left and right: the group before or after.
            105 | 106 if self.search.is_empty() && !l.groups.is_empty() => {
                let at = l.groups.iter().position(|g| *g == self.start_menu.group).unwrap_or(0);
                let n = l.groups.len();
                self.start_menu.group = l.groups[(at + if code == 105 { n - 1 } else { 1 }) % n];
                (self.start_menu.chosen, self.start_menu.page) = (0, 0);
            }
            _ => {
                if !typed.is_empty() && typed.chars().all(|c| !c.is_control()) && self.search.chars().count() < 24 {
                    self.search.push_str(typed);
                    (self.start_menu.chosen, self.start_menu.page) = (0, 0);
                }
            }
        }
    }

    pub(super) fn draw_menu(&self, c: &mut Canvas) {
        let l = self.menu_layout();
        let (top, panel) = (l.top, self.screen.1 - PANEL_H);
        c.shadow(0, top - HEAD, MENU_W, panel - top + HEAD, 10);
        c.round(0, top - HEAD, MENU_W, panel - top + HEAD + 6, 6, 0x2f2f2f);
        let who = self.session.as_ref().map_or("", |s| s.user.name.as_str());
        let hy = top - HEAD + 6;
        c.circle(18, hy + 11, 10, ui::ACCENT);
        c.glyph(15, hy + 3, who.chars().next().unwrap_or('?').to_ascii_uppercase(), 0xffffff, true);
        c.text(36, hy + 3, who, 0xdadada);
        // The search field: what was typed, or a hint.
        let field = ui::Rect { x: 8, y: top - 34, w: MENU_W - 16, h: 26 };
        c.round(field.x, field.y, field.w, field.h, 4, if self.search.is_empty() { 0x454545 } else { ui::ACCENT });
        c.round(field.x + 1, field.y + 1, field.w - 2, field.h - 2, 3, ui::FIELD);
        // A magnifier.
        c.circle(field.x + 13, field.y + 11, 5, 0x9d9d9d);
        c.circle(field.x + 13, field.y + 11, 3, ui::FIELD);
        for k in 0..4 {
            c.fill(field.x + 16 + k, field.y + 15 + k, 2, 2, 0x9d9d9d);
        }
        if self.search.is_empty() {
            c.text(field.x + 26, field.y + 5, "Type to search", ui::DIM);
        } else {
            c.text(field.x + 26, field.y + 5, &format!("{}_", self.search), ui::TEXT);
        }
        c.fill(CAT_W, top, 1, panel - top, 0x454545);
        let (px, py) = self.pointer;
        let over = |x: i32, w: i32, y: i32| px >= x && px < x + w && py >= y && py < y + ITEM_H;
        let text_y = (ITEM_H - GLYPH_H) / 2;
        for (row, &group) in l.groups.iter().enumerate() {
            let y = top + row as i32 * ITEM_H;
            if self.search.is_empty() && group == self.start_menu.group {
                c.round(4, y + 1, CAT_W - 8, ITEM_H - 2, 4, ui::SELECT);
            }
            c.text(12, y + text_y, group, 0xdadada);
        }
        for (row, label, kind) in [(l.rows - 2, "Lock screen", "lock"), (l.rows - 1, "Log out", "logout")] {
            let y = top + row as i32 * ITEM_H;
            if row + 2 == l.rows {
                c.fill(8, y, CAT_W - 16, 1, 0x454545);
            }
            if over(0, CAT_W, y) {
                c.round(4, y + 1, CAT_W - 8, ITEM_H - 2, 4, ui::SELECT);
            }
            ui::icon(c, kind, 8, y + 4, 20);
            c.text(32, y + text_y, label, 0xdadada);
        }
        if l.list.is_empty() {
            c.text(CAT_W + 14, top + text_y, "Nothing found", ui::DIM);
        }
        let first = self.start_menu.page * l.page_size;
        for (row, e) in l.list.iter().skip(first).take(l.page_size).enumerate() {
            let y = top + row as i32 * ITEM_H;
            if first + row == self.start_menu.chosen || over(CAT_W, LIST_W, y) {
                c.round(CAT_W + 4, y + 1, LIST_W - 8, ITEM_H - 2, 4, ui::SELECT);
            }
            ui::icon(c, icon(&e.args), CAT_W + 10, y + 4, 20);
            c.text(CAT_W + 40, y + text_y, &ui::clip(&e.label, ((LIST_W - 48) / crate::canvas::glyph_w()) as usize), 0xdadada);
        }
        if l.pages > 1 {
            let y = top + l.page_size as i32 * ITEM_H;
            if over(CAT_W, LIST_W, y) {
                c.round(CAT_W + 4, y + 1, LIST_W - 8, ITEM_H - 2, 4, ui::SELECT);
            }
            c.text(CAT_W + 40, y + text_y, &format!("More ({}/{})...", self.start_menu.page + 1, l.pages), ui::DIM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_words_name_menu_entries() {
        // A renamed entry would quietly lose its other words.
        for (label, _) in panel::MENU_WORDS {
            assert!(MENU.iter().any(|m| m.0 == label) || apps::APPS.iter().any(|a| a.name == label), "{} is not in the menu", label);
        }
        for (label, group, _) in MENU {
            assert!(group.is_empty() || GROUPS.contains(&group), "{} is in no group", label);
        }
        let labels: Vec<&str> = MENU.iter().map(|m| m.0).collect();
        for (typed, wanted) in [("konsol", "Terminal"), ("berkas", "File explorer"), ("files", "File explorer"), ("pengaturan", "Settings"), ("terminal", "Terminal")] {
            let first = panel::find_entries(&labels, typed).first().map(|&i| MENU[i].0);
            assert_eq!(first, Some(wanted), "typed {}", typed);
        }
    }
}
