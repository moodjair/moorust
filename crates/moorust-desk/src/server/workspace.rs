//! Four virtual desktops, as in Cinnamon. Every window lives on one workspace; only the
//! windows of the current one are drawn, take clicks, show in the panel's window list and
//! are walked by Alt+Tab. Ctrl+Alt+Left/Right switch, with Shift the focused window comes
//! along, Super+1..4 jump; the panel has a small switcher with a square per workspace.

use std::time::Instant;

use super::{State, PANEL_H};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ui;

pub const COUNT: usize = 4;
/// How long "Workspace N" stays in the middle of the screen after a switch.
const LABEL_MS: u128 = 900;
/// One square of the panel's switcher, and the room the whole switcher takes.
const CELL_W: i32 = 26;
const CELL_GAP: i32 = 4;
pub const SWITCH_W: i32 = COUNT as i32 * (CELL_W + CELL_GAP) + 8;

#[derive(Default)]
pub struct Desks {
    /// The workspace shown, 0 to COUNT - 1.
    pub current: usize,
    /// When the label of the last switch went up.
    label: Option<Instant>,
}

/// The workspace `by` steps away; like Cinnamon's default it does not wrap round, so that
/// holding the keys stops at the last one instead of circling.
pub fn step(current: usize, by: i32) -> usize {
    (current as i32 + by).clamp(0, COUNT as i32 - 1) as usize
}

/// Which windows the panel lists: those on the current workspace, in the order given.
pub fn listed(desks: &[usize], current: usize) -> Vec<usize> {
    (0..desks.len()).filter(|&i| desks[i] == current).collect()
}

/// The window that gets the keyboard on workspace `on`: the topmost one shown there.
/// `desks` and `minimized` are per window, bottom of the stack first.
pub fn focus_after(desks: &[usize], minimized: &[bool], on: usize) -> Option<usize> {
    (0..desks.len()).rev().find(|&i| desks[i] == on && !minimized[i])
}

/// Go to workspace `to`, taking window `carry` along; returns the window to focus there.
/// A carried window keeps the keyboard, as it is the one the user is working with.
pub fn go(desks: &mut [usize], minimized: &[bool], to: usize, carry: Option<usize>) -> Option<usize> {
    if let Some(i) = carry {
        desks[i] = to;
    }
    carry.filter(|&i| !minimized[i]).or_else(|| focus_after(desks, minimized, to))
}

/// Alt+Tab: the window brought up next, the bottom-most one of the current workspace, so
/// that pressing it again and again walks through all of them.
pub fn next_in_turn(desks: &[usize], current: usize) -> Option<usize> {
    desks.iter().position(|&d| d == current)
}

impl State {
    /// Whether a window is on the workspace shown (minimized or not).
    pub(super) fn on_current(&self, i: usize) -> bool {
        self.windows[i].desk == self.ext.desks.current
    }

    /// Show workspace `to`; `carry`: the window that comes along.
    pub(super) fn switch_desk(&mut self, to: usize, carry: Option<usize>) {
        let to = to.min(COUNT - 1);
        if to == self.ext.desks.current && carry.is_none() {
            return;
        }
        let mut desks: Vec<usize> = self.windows.iter().map(|w| w.desk).collect();
        let minimized: Vec<bool> = self.windows.iter().map(|w| w.minimized).collect();
        let focus = go(&mut desks, &minimized, to, carry);
        for (w, d) in self.windows.iter_mut().zip(desks) {
            w.desk = d;
        }
        self.ext.desks.current = to;
        self.ext.desks.label = Some(Instant::now());
        // Menus of applications belong to windows that may be gone from view now.
        for p in &self.ext.popups {
            p.popup.popup_done();
        }
        (self.menu, self.popup, self.drag, self.resize, self.snap) = (false, None, None, None, None);
        let surface = focus.map(|i| self.windows[i].surface.clone());
        self.focus_on(surface);
        // The pointer may be over another window now.
        self.pointer_moved();
        self.dirty = true;
    }

    /// The workspace keys; true when the key was one of them.
    pub(super) fn desk_key(&mut self, code: u32) -> bool {
        let mods = self.mods;
        // Ctrl+Alt (+Shift) with Left or Right.
        if mods & 12 == 12 && (code == 105 || code == 106) {
            let to = step(self.ext.desks.current, if code == 105 { -1 } else { 1 });
            let carry = if mods & 1 != 0 { self.focused_window() } else { None };
            if to != self.ext.desks.current {
                self.switch_desk(to, carry);
            }
            return true;
        }
        // Super+1..4 (the digits' codes are 2 to 5).
        if mods & 64 != 0 && (2..2 + COUNT as u32).contains(&code) {
            // Super alone opens the menu as it goes down; a shortcut with it does not.
            self.menu = false;
            let carry = if mods & 1 != 0 { self.focused_window() } else { None };
            self.switch_desk(code as usize - 2, carry);
            return true;
        }
        false
    }

    pub(super) fn focused_window(&self) -> Option<usize> {
        let f = self.focus.as_ref()?;
        self.windows.iter().position(|w| &w.surface == f)
    }

    /// Where the switcher is on the panel: left of the status area at the right end.
    fn switcher_left(&self) -> i32 {
        self.screen.0 - self.right_w() - 6 - SWITCH_W
    }

    /// A click on the panel at `x`: true if it was on the switcher.
    pub(super) fn switcher_click(&mut self, x: i32) -> bool {
        let left = self.switcher_left() + 4;
        if x < left - 4 || x >= left + SWITCH_W - 4 {
            return false;
        }
        let k = ((x - left).max(0) / (CELL_W + CELL_GAP)) as usize;
        self.switch_desk(k.min(COUNT - 1), None);
        true
    }

    /// The switcher: a square per workspace, the current one lit, each with its windows
    /// drawn small so that it shows where things are.
    pub(super) fn draw_switcher(&self, c: &mut Canvas) {
        let top = self.screen.1 - PANEL_H;
        let (sw, sh) = (self.screen.0.max(1), (self.screen.1 - PANEL_H).max(1));
        let cell_h = PANEL_H - 12;
        for k in 0..COUNT {
            let x = self.switcher_left() + 4 + k as i32 * (CELL_W + CELL_GAP);
            let y = top + 6;
            let current = k == self.ext.desks.current;
            let hover = self.pointer.1 >= top && self.pointer.0 >= x && self.pointer.0 < x + CELL_W;
            c.round(x, y, CELL_W, cell_h, 3, if current { ui::ACCENT } else if hover { 0x5a5a5a } else { 0x454545 });
            c.round(x + 1, y + 1, CELL_W - 2, cell_h - 2, 2, if current { 0x3d4a35 } else { 0x262626 });
            for w in self.windows.iter().filter(|w| w.desk == k && !w.minimized) {
                let (ww, wh) = Self::size_of(&w.surface);
                if ww <= 0 {
                    continue;
                }
                let rx = x + 2 + (w.x * (CELL_W - 4) / sw).clamp(0, CELL_W - 5);
                let ry = y + 2 + ((w.y - super::TITLE_H) * (cell_h - 4) / sh).clamp(0, cell_h - 5);
                let rw = (ww * (CELL_W - 4) / sw).clamp(2, x + CELL_W - 2 - rx);
                let rh = ((wh + super::TITLE_H) * (cell_h - 4) / sh).clamp(2, y + cell_h - 2 - ry);
                c.fill(rx, ry, rw, rh, if current { 0xb8c8a8 } else { 0x8a8a8a });
            }
        }
    }

    /// "Workspace N" in the middle of the screen for a moment after a switch.
    pub(super) fn draw_desk_label(&self, c: &mut Canvas) {
        if !self.ext.desks.label.is_some_and(|t| t.elapsed().as_millis() < LABEL_MS) {
            return;
        }
        let text = format!("Workspace {}", self.ext.desks.current + 1);
        let w = text.len() as i32 * glyph_w() + 48;
        let h = GLYPH_H + 28;
        let (x, y) = ((self.screen.0 - w) / 2, (self.screen.1 - PANEL_H - h) / 2);
        c.shadow(x, y, w, h, 10);
        c.round(x - 1, y - 1, w + 2, h + 2, 9, ui::BORDER);
        c.round(x, y, w, h, 8, 0x2f2f2f);
        c.text(x + 24, y + 14, &text, ui::TEXT);
    }

    /// Takes the label away once its time is up.
    pub(super) fn desk_tick(&mut self) {
        if self.ext.desks.label.is_some_and(|t| t.elapsed().as_millis() >= LABEL_MS) {
            self.ext.desks.label = None;
            self.dirty = true;
        }
    }

    /// The main loop wakes in time to take the label away.
    pub(super) fn desk_wait_ms(&self) -> i32 {
        match self.ext.desks.label {
            Some(t) => (LABEL_MS.saturating_sub(t.elapsed().as_millis()) as i32).clamp(1, 1000),
            None => 1000,
        }
    }

    /// Alt+Tab within the current workspace.
    pub(super) fn alt_tab(&mut self) {
        let desks: Vec<usize> = self.windows.iter().map(|w| w.desk).collect();
        if let Some(i) = next_in_turn(&desks, self.ext.desks.current) {
            self.activate(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stop_at_the_ends() {
        assert_eq!(step(0, -1), 0);
        assert_eq!(step(0, 1), 1);
        assert_eq!(step(3, 1), 3);
        assert_eq!(step(2, -1), 1);
    }

    #[test]
    fn the_list_shows_the_current_workspace_only() {
        let desks = [0, 1, 0, 2, 1];
        assert_eq!(listed(&desks, 0), vec![0, 2]);
        assert_eq!(listed(&desks, 1), vec![1, 4]);
        assert!(listed(&desks, 3).is_empty());
    }

    #[test]
    fn focus_goes_to_the_topmost_shown_window() {
        // Bottom of the stack first: window 2 is above window 0, both on workspace 0.
        let desks = [0, 1, 0, 1];
        let minimized = [false, false, false, true];
        assert_eq!(focus_after(&desks, &minimized, 0), Some(2));
        // Window 3 is above 1 but minimized: 1 gets the keyboard.
        assert_eq!(focus_after(&desks, &minimized, 1), Some(1));
        assert_eq!(focus_after(&desks, &minimized, 2), None);
    }

    #[test]
    fn switching_and_carrying_a_window() {
        let mut desks = vec![0, 0, 1];
        let minimized = [false, false, false];
        // Plain switch: nothing moves, the top window there is focused.
        assert_eq!(go(&mut desks, &minimized, 1, None), Some(2));
        assert_eq!(desks, vec![0, 0, 1]);
        // Taking window 0 along to workspace 2: it moves and keeps the keyboard.
        assert_eq!(go(&mut desks, &minimized, 2, Some(0)), Some(0));
        assert_eq!(desks, vec![2, 0, 1]);
        assert_eq!(listed(&desks, 0), vec![1]);
        assert_eq!(listed(&desks, 2), vec![0]);
        // Back on an empty workspace nothing has the keyboard.
        assert_eq!(go(&mut desks, &minimized, 3, None), None);
    }

    #[test]
    fn alt_tab_stays_on_the_workspace() {
        let desks = [1, 0, 1, 0];
        assert_eq!(next_in_turn(&desks, 0), Some(1));
        assert_eq!(next_in_turn(&desks, 1), Some(0));
        assert_eq!(next_in_turn(&desks, 2), None);
    }
}
