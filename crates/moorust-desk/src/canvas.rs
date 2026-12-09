//! A rectangle of XRGB pixels and the little drawing the desktop needs.

use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

pub const GLYPH_H: i32 = 16;

pub fn glyph_w() -> i32 {
    get_raster_width(FontWeight::Regular, RasterHeight::Size16) as i32
}

pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
}

impl Canvas<'_> {
    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, colour: u32) {
        let (x0, x1) = (x.clamp(0, self.w), (x + w).clamp(0, self.w));
        for row in y.clamp(0, self.h)..(y + h).clamp(0, self.h) {
            self.px[(row * self.w + x0) as usize..(row * self.w + x1) as usize].fill(colour);
        }
    }

    /// Copy a picture (`sw` pixels wide) with its top left corner at (x, y).
    pub fn blit(&mut self, x: i32, y: i32, src: &[u32], sw: i32, sh: i32) {
        let (x0, x1) = (x.max(0), (x + sw).min(self.w));
        if x1 <= x0 {
            return;
        }
        for row in y.max(0)..(y + sh).min(self.h) {
            let from = ((row - y) * sw + (x0 - x)) as usize;
            let to = (row * self.w + x0) as usize;
            let n = (x1 - x0) as usize;
            self.px[to..to + n].copy_from_slice(&src[from..from + n]);
        }
    }

    pub fn glyph(&mut self, x: i32, y: i32, c: char, fg: u32, bold: bool) {
        if self.line_art(x, y, c, fg) {
            return;
        }
        let weight = if bold { FontWeight::Bold } else { FontWeight::Regular };
        let Some(r) = get_raster(c, weight, RasterHeight::Size16).or_else(|| get_raster('?', weight, RasterHeight::Size16)) else {
            return;
        };
        for (dy, line) in r.raster().iter().enumerate() {
            for (dx, &a) in line.iter().enumerate() {
                let (px, py) = (x + dx as i32, y + dy as i32);
                if a == 0 || px < 0 || py < 0 || px >= self.w || py >= self.h {
                    continue;
                }
                let at = (py * self.w + px) as usize;
                self.px[at] = mix(self.px[at], fg, a as u32);
            }
        }
    }

    /// The font has no box drawing characters, which mc and top use; draw them as lines.
    fn line_art(&mut self, x: i32, y: i32, c: char, fg: u32) -> bool {
        let (w, h) = (glyph_w(), GLYPH_H);
        match c {
            '█' => self.fill(x, y, w, h, fg),
            '▀' => self.fill(x, y, w, h / 2, fg),
            '▄' => self.fill(x, y + h / 2, w, h / 2, fg),
            '░' | '▒' | '▓' => self.fill(x + 1, y + 2, w - 2, h - 4, mix(fg, 0, 128)),
            _ => {
                let Some(sides) = box_sides(c) else { return false };
                let (mx, my) = (x + w / 2, y + h / 2);
                if sides & 1 != 0 {
                    self.fill(mx, y, 1, h / 2 + 1, fg);
                }
                if sides & 2 != 0 {
                    self.fill(mx, my, 1, h - h / 2, fg);
                }
                if sides & 4 != 0 {
                    self.fill(x, my, w / 2 + 1, 1, fg);
                }
                if sides & 8 != 0 {
                    self.fill(mx, my, w - w / 2, 1, fg);
                }
            }
        }
        true
    }

    pub fn text(&mut self, mut x: i32, y: i32, text: &str, fg: u32) {
        for c in text.chars() {
            self.glyph(x, y, c, fg, false);
            x += glyph_w();
        }
    }
}

fn mix(back: u32, front: u32, a: u32) -> u32 {
    [16, 8, 0].iter().fold(0, |out, s| {
        let (b, f) = ((back >> s) & 255, (front >> s) & 255);
        out | (((b * (255 - a) + f * a) / 255) << s)
    })
}

/// Which sides of the cell a box drawing character reaches: up 1, down 2, left 4, right 8.
fn box_sides(c: char) -> Option<u8> {
    Some(match c {
        '─' | '━' | '═' => 12,
        '│' | '┃' | '║' => 3,
        '┌' | '╔' | '╒' | '╓' | '╭' => 10,
        '┐' | '╗' | '╕' | '╖' | '╮' => 6,
        '└' | '╚' | '╘' | '╙' | '╰' => 9,
        '┘' | '╝' | '╛' | '╜' | '╯' => 5,
        '├' | '╠' | '╟' | '╞' => 11,
        '┤' | '╣' | '╢' | '╡' => 7,
        '┬' | '╦' | '╤' | '╥' => 14,
        '┴' | '╩' | '╧' | '╨' => 13,
        '┼' | '╬' | '╪' | '╫' => 15,
        _ => return None,
    })
}
