//! Buttons and the colours the applications share.

use crate::canvas::{glyph_w, Canvas, GLYPH_H};

pub const BACK: u32 = 0x23262d;
pub const FIELD: u32 = 0x16181d;
pub const BAR: u32 = 0x2f333c;
pub const BUTTON: u32 = 0x434956;
pub const ACCENT: u32 = 0x3f7a35;
pub const TEXT: u32 = 0xe6e6e6;
pub const DIM: u32 = 0x8f96a3;
pub const WARN: u32 = 0xc0504d;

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
    c.fill(r.x, r.y, r.w, r.h, colour);
    let width = label.chars().count() as i32 * glyph_w();
    c.text(r.x + (r.w - width) / 2, r.y + (r.h - GLYPH_H) / 2, label, TEXT);
}

/// Buttons side by side from (x, y), each as wide as its label needs.
pub fn row(x: i32, y: i32, labels: &[&str]) -> Vec<Rect> {
    let mut at = x;
    labels
        .iter()
        .map(|l| {
            let r = Rect { x: at, y, w: l.chars().count() as i32 * glyph_w() + 18, h: 24 };
            at += r.w + 6;
            r
        })
        .collect()
}

/// At most `room` characters, saying so when some are left out.
pub fn clip(text: &str, room: usize) -> String {
    if text.chars().count() <= room {
        return text.to_string();
    }
    text.chars().take(room.saturating_sub(1)).chain(['~']).collect()
}
