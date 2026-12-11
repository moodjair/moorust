//! Buttons and the colours the applications share.

use crate::canvas::{glyph_w, Canvas, GLYPH_H};

// Mint-Y-Darker.
pub const BACK: u32 = 0x383838;
pub const FIELD: u32 = 0x2a2a2a;
pub const BAR: u32 = 0x2f2f2f;
pub const BUTTON: u32 = 0x474747;
pub const ACCENT: u32 = 0x6f8f57;
pub const TEXT: u32 = 0xdadada;
pub const DIM: u32 = 0x9d9d9d;
pub const WARN: u32 = 0xd25454;
/// Selected text and rows.
pub const SELECT: u32 = 0x5f7550;
/// Messages to the user, below a form.
pub const NOTE: u32 = 0xd8c27e;
pub const BORDER: u32 = 0x1e1e1e;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn has(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

pub fn button(c: &mut Canvas, r: Rect, label: &str, colour: u32) {
    c.round(r.x, r.y, r.w, r.h, 4, BORDER);
    c.round(r.x + 1, r.y + 1, r.w - 2, r.h - 2, 3, colour);
    let width = crate::canvas::text_width(label);
    c.text(r.x + (r.w - width) / 2, r.y + (r.h - GLYPH_H) / 2, label, TEXT);
}

/// Buttons side by side from (x, y), each as wide as its label needs.
pub fn row(x: i32, y: i32, labels: &[&str]) -> Vec<Rect> {
    let mut at = x;
    labels
        .iter()
        .map(|l| {
            let r = Rect { x: at, y, w: crate::canvas::text_width(l) + 18, h: 24 };
            at += r.w + 6;
            r
        })
        .collect()
}

/// At most `room` cells of text (CJK characters take two), saying so when some
/// are left out.
pub fn clip(text: &str, room: usize) -> String {
    let cells = |s: &str| (crate::canvas::text_width(s) / glyph_w()) as usize;
    if cells(text) <= room {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if cells(&out) + 1 > room {
            out.pop();
            break;
        }
    }
    out.push('~');
    out
}

/// A small picture for an application or place, `s` pixels square, by name:
/// folder, home, computer, browser, term, trash, settings, edit, view, calc, store,
/// tasks, network, logs, lock, logout, monitor, mc.
pub fn icon(c: &mut Canvas, kind: &str, x: i32, y: i32, s: i32) {
    let p = |v: i32| v * s / 40;
    let folder = |c: &mut Canvas| {
        c.round(x + p(2), y + p(6), p(16), p(8), p(2), 0x6f8a5a);
        c.round(x + p(2), y + p(10), p(36), p(26), p(3), 0x8fa876);
        c.fill(x + p(2), y + p(12), p(36), p(2), 0xa6be8d);
    };
    match kind {
        "folder" | "files" | "mc" => folder(c),
        "home" => {
            folder(c);
            // A house on it.
            c.fill(x + p(15), y + p(22), p(10), p(9), 0xf2f2f2);
            for k in 0..p(7) {
                c.fill(x + p(20) - k, y + p(16) + k, 2 * k + 1, 1, 0xf2f2f2);
            }
            c.fill(x + p(19), y + p(26), p(3), p(5), 0x6f8a5a);
        }
        "computer" | "monitor" | "tasks" => {
            c.round(x + p(3), y + p(5), p(34), p(23), p(3), 0x5a5a5a);
            c.fill(x + p(5), y + p(7), p(30), p(19), if kind == "computer" { 0x3a6ea5 } else { 0x1f1f1f });
            if kind != "computer" {
                // A small graph.
                for (i, h) in [6, 11, 8, 14, 10].iter().enumerate() {
                    c.fill(x + p(8 + i as i32 * 5), y + p(24) - p(*h), p(3), p(*h), 0x8fa876);
                }
            }
            c.fill(x + p(17), y + p(28), p(6), p(4), 0x5a5a5a);
            c.round(x + p(11), y + p(32), p(18), p(3), p(1), 0x6a6a6a);
        }
        "browser" | "network" => {
            c.circle(x + p(20), y + p(20), p(16), 0x3b78c4);
            c.circle(x + p(20), y + p(20), p(13), 0x5294de);
            c.fill(x + p(5), y + p(19), p(30), p(2).max(1), 0xd8e8f8);
            c.fill(x + p(19), y + p(5), p(2).max(1), p(30), 0xd8e8f8);
            c.round(x + p(13), y + p(6), p(14), p(28), p(7), 0x3b78c4);
            c.round(x + p(15), y + p(8), p(10), p(24), p(5), 0x5294de);
        }
        "term" => {
            c.round(x + p(3), y + p(6), p(34), p(28), p(4), 0x6a6a6a);
            c.round(x + p(4), y + p(7), p(32), p(26), p(3), 0x262626);
            if s >= 30 {
                c.text(x + p(8), y + p(12), ">_", 0x8fa876);
            } else {
                c.fill(x + p(9), y + p(14), p(6), p(3).max(1), 0x8fa876);
                c.fill(x + p(18), y + p(24), p(10), p(3).max(1), 0x8fa876);
            }
        }
        "trash" => {
            c.round(x + p(9), y + p(8), p(22), p(4), p(1), 0x9a9a9a);
            c.fill(x + p(16), y + p(5), p(8), p(3), 0x9a9a9a);
            c.round(x + p(11), y + p(13), p(18), p(23), p(2), 0xb5b5b5);
            for k in [15, 19, 23] {
                c.fill(x + p(k), y + p(16), p(2).max(1), p(17), 0x8a8a8a);
            }
        }
        "settings" => {
            c.circle(x + p(20), y + p(20), p(15), 0x7d7d7d);
            for (dx, dy) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
                c.round(x + p(17) + dx * p(14), y + p(17) + dy * p(14), p(6), p(6), p(1), 0x7d7d7d);
            }
            c.circle(x + p(20), y + p(20), p(6), 0x383838);
        }
        "play" => {
            c.round(x + p(4), y + p(4), p(32), p(32), p(6), 0xd25454);
            c.circle(x + p(16), y + p(28), p(5), 0xffffff);
            c.fill(x + p(19), y + p(10), p(3).max(1), p(18), 0xffffff);
            c.fill(x + p(19), y + p(10), p(10), p(3).max(1), 0xffffff);
            c.fill(x + p(27), y + p(10), p(3).max(1), p(14), 0xffffff);
            c.circle(x + p(25), y + p(24), p(4), 0xffffff);
        }
        "pdf" => {
            c.round(x + p(7), y + p(3), p(26), p(34), p(3), 0xf0f0f0);
            c.round(x + p(4), y + p(20), p(24), p(11), p(2), 0xd25454);
            if s >= 30 {
                c.text(x + p(5), y + p(18), "PDF", 0xffffff);
            }
            for k in [8, 13] {
                c.fill(x + p(11), y + p(k), p(18), p(2).max(1), 0x9a9a9a);
            }
        }
        "edit" | "view" | "store" | "calc" => {
            let (back, mark) = match kind {
                "edit" => (0xf0f0f0, 0x8a8a8a),
                "view" => (0x5294de, 0xf4d35e),
                "store" => (0xd27b3e, 0xffffff),
                _ => (0x5a5a5a, 0xdadada),
            };
            c.round(x + p(6), y + p(4), p(28), p(32), p(3), back);
            match kind {
                "edit" => {
                    for k in [10, 15, 20, 25] {
                        c.fill(x + p(10), y + p(k), p(20), p(2).max(1), mark);
                    }
                    // A pencil across the page.
                    for k in 0..p(18) {
                        c.fill(x + p(16) + k, y + p(32) - k, p(4).max(2), p(4).max(2), 0xd8a03a);
                    }
                    c.fill(x + p(15), y + p(33), p(3).max(1), p(3).max(1), 0x3a3a3a);
                }
                "view" => {
                    c.circle(x + p(25), y + p(12), p(4), mark);
                    for k in 0..p(10) {
                        c.fill(x + p(18) - k, y + p(22) + k, 2 * k + 1, 1, 0x4e8a3e);
                    }
                }
                "store" => {
                    c.fill(x + p(12), y + p(14), p(16), p(14), mark);
                    c.fill(x + p(15), y + p(10), p(10), p(4), mark);
                }
                _ => {
                    for r in 0..3 {
                        for k in 0..3 {
                            c.fill(x + p(10 + k * 7), y + p(14 + r * 7), p(5), p(5), mark);
                        }
                    }
                    c.fill(x + p(10), y + p(7), p(20), p(5), 0x8fa876);
                }
            }
        }
        "disks" => {
            c.round(x + p(4), y + p(10), p(32), p(22), p(4), 0x6a6a6a);
            c.round(x + p(6), y + p(12), p(28), p(18), p(3), 0x8a8a8a);
            c.circle(x + p(28), y + p(25), p(2).max(1), 0x8fd16f);
            c.fill(x + p(9), y + p(16), p(14), p(2).max(1), 0x5a5a5a);
        }
        "install" => {
            // A disk with an arrow into it.
            c.round(x + p(5), y + p(22), p(30), p(14), p(3), 0x6a6a6a);
            c.fill(x + p(9), y + p(30), p(8), p(2).max(1), 0x8fd16f);
            c.fill(x + p(18), y + p(5), p(4), p(12), 0x6f8f57);
            for k in 0..p(8) {
                c.fill(x + p(20) - k, y + p(17) + k, 2 * k + 1, 1, 0x6f8f57);
            }
        }
        "logs" => {
            // A page of lines, one of them red: something to read through.
            c.round(x + p(7), y + p(3), p(26), p(34), p(3), 0xf0f0f0);
            for (k, colour) in [(9, 0x8a8a8a), (14, 0x8a8a8a), (19, 0xd25454), (24, 0x8a8a8a), (29, 0x6f8f57)] {
                c.fill(x + p(11), y + p(k), p(18), p(2).max(1), colour);
            }
        }
        "keyboard" => {
            // A keyboard seen from above: three rows of keys and a space bar.
            c.round(x + p(2), y + p(9), p(36), p(23), p(3), 0xb5b5b5);
            c.round(x + p(3), y + p(10), p(34), p(21), p(2), 0x3a3a3a);
            for r in 0..3 {
                for k in 0..7 {
                    c.fill(x + p(6 + k * 4), y + p(13 + r * 4), p(3).max(1), p(3).max(1), 0xdadada);
                }
            }
            c.fill(x + p(11), y + p(26), p(18), p(3).max(1), 0xdadada);
        }
        "lock" => {
            c.round(x + p(13), y + p(6), p(14), p(18), p(7), 0xb5b5b5);
            c.round(x + p(16), y + p(9), p(8), p(15), p(4), 0x2f2f2f);
            c.round(x + p(9), y + p(18), p(22), p(17), p(3), 0xd8c27e);
        }
        _ => {
            // Log out: a power sign.
            c.circle(x + p(20), y + p(21), p(14), 0xd25454);
            c.circle(x + p(20), y + p(21), p(10), 0x2f2f2f);
            c.fill(x + p(18), y + p(4), p(4), p(16), 0x2f2f2f);
            c.fill(x + p(19), y + p(6), p(2).max(1), p(14), 0xd25454);
        }
    }
}
