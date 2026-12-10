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
        // Marks that command line programs use, not in the font: the nearest plain character.
        let near = match c {
            '❯' | '›' | '▶' | '►' | '▸' | '➜' | '→' => '>',
            '❮' | '‹' | '◀' | '◂' | '←' => '<',
            '•' | '●' | '◉' | '⏺' | '∙' => '*',
            '✓' | '✔' | '↓' => 'v',
            '↑' => '^',
            '✗' | '✘' | '✕' => 'x',
            '…' => '~',
            c => c,
        };
        let Some(r) = get_raster(c, weight, RasterHeight::Size16).or_else(|| get_raster(near, weight, RasterHeight::Size16)).or_else(|| get_raster('?', weight, RasterHeight::Size16)) else {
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

impl Canvas<'_> {
    /// A rectangle with rounded corners of radius `r`, edges smoothed.
    pub fn round(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, colour: u32) {
        let r = r.min(w / 2).min(h / 2).max(0);
        if r == 0 {
            return self.fill(x, y, w, h, colour);
        }
        self.fill(x, y + r, w, h - 2 * r, colour);
        self.fill(x + r, y, w - 2 * r, r, colour);
        self.fill(x + r, y + h - r, w - 2 * r, r, colour);
        for dy in 0..r {
            for dx in 0..r {
                // Coverage of this corner pixel, from its distance to the corner's centre.
                let (fx, fy) = (r as f32 - dx as f32 - 0.5, r as f32 - dy as f32 - 0.5);
                let a = ((r as f32 + 0.5 - (fx * fx + fy * fy).sqrt()).clamp(0.0, 1.0) * 255.0) as u32;
                for (px, py) in [(x + dx, y + dy), (x + w - 1 - dx, y + dy), (x + dx, y + h - 1 - dy), (x + w - 1 - dx, y + h - 1 - dy)] {
                    self.blend(px, py, colour, a);
                }
            }
        }
    }

    /// A smooth filled circle.
    pub fn circle(&mut self, cx: i32, cy: i32, r: i32, colour: u32) {
        self.round(cx - r, cy - r, 2 * r, 2 * r, r, colour);
    }

    fn blend(&mut self, x: i32, y: i32, colour: u32, a: u32) {
        if a > 0 && x >= 0 && y >= 0 && x < self.w && y < self.h {
            let at = (y * self.w + x) as usize;
            self.px[at] = mix(self.px[at], colour, a);
        }
    }

    /// Darken a rectangle by `a` out of 255: shadows and see-through panels.
    pub fn shade(&mut self, x: i32, y: i32, w: i32, h: i32, a: u32) {
        let (x0, x1) = (x.clamp(0, self.w), (x + w).clamp(0, self.w));
        for row in y.clamp(0, self.h)..(y + h).clamp(0, self.h) {
            for p in &mut self.px[(row * self.w + x0) as usize..(row * self.w + x1) as usize] {
                *p = mix(*p, 0, a);
            }
        }
    }

    /// A soft shadow around a box, fading out over `size` pixels.
    pub fn shadow(&mut self, x: i32, y: i32, w: i32, h: i32, size: i32) {
        for k in 1..=size {
            let a = (70 * (size - k + 1) / size / size).max(1) as u32;
            let (x, y, w, h) = (x - k, y - k + 2, w + 2 * k, h + 2 * k);
            self.shade(x, y, w, 1, a);
            self.shade(x, y + h - 1, w, 1, a);
            self.shade(x, y + 1, 1, h - 2, a);
            self.shade(x + w - 1, y + 1, 1, h - 2, a);
        }
    }
}

pub fn mix(back: u32, front: u32, a: u32) -> u32 {
    [16, 8, 0].iter().fold(0, |out, s| {
        let (b, f) = ((back >> s) & 255, (front >> s) & 255);
        out | (((b * (255 - a) + f * a) / 255) << s)
    })
}

/// Which sides of the cell a box drawing character reaches: up 1, down 2, left 4, right 8.
fn box_sides(c: char) -> Option<u8> {
    Some(match c {
        '─' | '━' | '═' | '╌' | '╍' | '┄' | '┅' | '┈' | '┉' | '╴' | '╶' => 12,
        '│' | '┃' | '║' | '╎' | '╏' | '┆' | '┇' | '┊' | '┋' => 3,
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
