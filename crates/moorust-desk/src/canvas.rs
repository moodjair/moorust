//! A rectangle of XRGB pixels and the little drawing the desktop needs.

use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

use crate::unicode::char_width;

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

    /// Draw one character with its top left corner at (x, y). Wide characters (CJK,
    /// emoji) take two cells.
    pub fn glyph(&mut self, x: i32, y: i32, c: char, fg: u32, bold: bool) {
        self.glyph_cells(x, y, c, fg, bold, char_width(c).max(1) as i32);
    }

    /// As `glyph`, in `cells` cells: a terminal gives a wide character one cell
    /// when its right half has been written over.
    pub fn glyph_cells(&mut self, x: i32, y: i32, c: char, fg: u32, bold: bool, cells: i32) {
        if self.line_art(x, y, c, fg) {
            return;
        }
        let weight = if bold { FontWeight::Bold } else { FontWeight::Regular };
        if let Some(r) = get_raster(c, weight, RasterHeight::Size16) {
            for (dy, line) in r.raster().iter().enumerate() {
                for (dx, &a) in line.iter().enumerate() {
                    self.blend(x + dx as i32, y + dy as i32, fg, a as u32);
                }
            }
            return;
        }
        if let Some(i) = extra_glyph(c) {
            // These have no bold drawing; a second copy one pixel over stands in.
            for shift in 0..=bold as i32 {
                for p in 0..GLYPH_H * 7 {
                    let byte = EXTRA[extra_offset(i) + p as usize / 2];
                    let a = if p % 2 == 0 { byte >> 4 } else { byte & 15 } as u32 * 17;
                    self.blend(x + shift + p % 7, y + p / 7, fg, a);
                }
            }
            return;
        }
        // Marks that command line programs use, not in any font here: the nearest plain character.
        let near = match c {
            '❯' | '›' | '▶' | '►' | '▸' | '➜' | '→' => '>',
            '❮' | '‹' | '◀' | '◂' | '←' => '<',
            '•' | '●' | '◉' | '⏺' | '∙' => '*',
            '✓' | '✔' | '↓' => 'v',
            '↑' => '^',
            '✗' | '✘' | '✕' => 'x',
            '…' => '~',
            _ => return self.missing(x, y, fg, cells),
        };
        self.glyph_cells(x, y, near, fg, bold, 1);
    }

    /// A character no font here has (CJK, emoji, rare scripts): a hollow box as wide
    /// as the character, so the text around it keeps its place.
    fn missing(&mut self, x: i32, y: i32, fg: u32, cells: i32) {
        let colour = mix(fg, 0, 96);
        let (w, top, bottom) = (cells * glyph_w() - 2, y + 3, y + GLYPH_H - 3);
        self.fill(x + 1, top, w, 1, colour);
        self.fill(x + 1, bottom - 1, w, 1, colour);
        self.fill(x + 1, top, 1, bottom - top, colour);
        self.fill(x + w, top, 1, bottom - top, colour);
    }

    /// The font has no box drawing, block or braille characters, which mc, top and
    /// graphs use; draw them so that they join up from cell to cell.
    fn line_art(&mut self, x: i32, y: i32, c: char, fg: u32) -> bool {
        let (w, h) = (glyph_w(), GLYPH_H);
        let u = c as u32;
        match c {
            '░' | '▒' | '▓' => {
                // A dot pattern, denser for each step.
                let keep = match c {
                    '░' => 1,
                    '▒' => 2,
                    _ => 3,
                };
                for dy in 0..h {
                    for dx in 0..w {
                        if (dx + dy * 3) % 4 < keep {
                            self.blend(x + dx, y + dy, fg, 255);
                        }
                    }
                }
            }
            // Lower eighths, then left eighths.
            '\u{2581}'..='\u{2588}' => {
                let n = (u - 0x2580) as i32;
                self.fill(x, y + h - h * n / 8, w, h * n / 8, fg);
            }
            '\u{2589}'..='\u{258f}' => {
                let n = (0x2590 - u) as i32;
                self.fill(x, y, (w * n + 4) / 8, h, fg);
            }
            '▀' => self.fill(x, y, w, h / 2, fg),
            '▐' => self.fill(x + w / 2, y, w - w / 2, h, fg),
            '▔' => self.fill(x, y, w, h / 8, fg),
            '▕' => self.fill(x + w - w / 8 - 1, y, w / 8 + 1, h, fg),
            // Quadrants: which of upper left, upper right, lower left, lower right are lit.
            '\u{2596}'..='\u{259f}' => {
                let bits = [0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111][(u - 0x2596) as usize];
                let (hw, hh) = (w / 2, h / 2);
                for (i, (qx, qy, qw, qh)) in [(0, 0, hw, hh), (hw, 0, w - hw, hh), (0, hh, hw, h - hh), (hw, hh, w - hw, h - hh)].into_iter().enumerate() {
                    if bits & (8 >> i) != 0 {
                        self.fill(x + qx, y + qy, qw, qh, fg);
                    }
                }
            }
            // Braille: eight dots, two columns of four; bit n is dot n+1.
            '\u{2800}'..='\u{28ff}' => {
                let bits = u - 0x2800;
                const DOTS: [(i32, i32); 8] = [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (0, 3), (1, 3)];
                for (i, (col, row)) in DOTS.iter().enumerate() {
                    if bits & (1 << i) != 0 {
                        self.fill(x + 1 + col * 3, y + 2 + row * 4, 2, 2, fg);
                    }
                }
            }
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

    /// Draw a line of text. Wide characters take two cells; a combining accent is
    /// joined to the letter before it where Unicode has the pair as one character
    /// (decomposed "café" from a Mac), and left out where it has not.
    pub fn text(&mut self, mut x: i32, y: i32, text: &str, fg: u32) {
        for c in composed(text) {
            self.glyph(x, y, c, fg, false);
            x += char_width(c) as i32 * glyph_w();
        }
    }
}

/// Width in pixels of a line drawn by `Canvas::text`.
pub fn text_width(text: &str) -> i32 {
    composed(text).map(|c| char_width(c) as i32).sum::<i32>() * glyph_w()
}

/// `text` with letter + accent pairs composed and other zero-width characters dropped.
fn composed(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut chars = text.chars().peekable();
    std::iter::from_fn(move || loop {
        let mut c = chars.next()?;
        if char_width(c) == 0 && !c.is_control() {
            continue;
        }
        while let Some(&m) = chars.peek().filter(|&&m| char_width(m) == 0 && !m.is_control()) {
            chars.next();
            c = compose(c, m).unwrap_or(c);
        }
        return Some(c);
    })
}

mod table {
    include!("compose_table.rs");
}

/// The single character for `base` followed by the combining mark `mark`, if any.
pub fn compose(base: char, mark: char) -> Option<char> {
    let key = (u16::try_from(base as u32).ok()?, u16::try_from(mark as u32).ok()?);
    let i = table::COMPOSE.binary_search_by(|e| (e.0, e.1).cmp(&key)).ok()?;
    char::from_u32(table::COMPOSE[i].2 as u32)
}

/// Glyphs the font crate lacks (Greek, Cyrillic, symbols...), made by
/// scripts/gen-glyphs.py: a count, the code points, then 7x16 pixels at 4 bits each.
static EXTRA: &[u8] = include_bytes!("../assets/glyphs.bin");

fn extra_count() -> usize {
    u16::from_le_bytes([EXTRA[0], EXTRA[1]]) as usize
}

fn extra_offset(i: usize) -> usize {
    2 + 4 * extra_count() + i * GLYPH_H as usize * 7 / 2
}

fn extra_glyph(c: char) -> Option<usize> {
    let at = |i: usize| u32::from_le_bytes(EXTRA[2 + 4 * i..6 + 4 * i].try_into().unwrap_or_default());
    let (mut lo, mut hi) = (0, extra_count());
    while lo < hi {
        let mid = (lo + hi) / 2;
        match at(mid).cmp(&(c as u32)) {
            std::cmp::Ordering::Equal => return Some(mid),
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    None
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
