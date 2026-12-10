//! The screen of a terminal: what the escape sequences of nano, mc and top do to it.

use std::collections::VecDeque;

use moorust_desk::canvas::compose;
use moorust_desk::unicode::char_width;
use vte::{Params, Perform};

const HISTORY: usize = 2000;

pub const FG: u32 = 0xdadada;
pub const BG: u32 = 0x262626;
const BASE: [u32; 16] = [
    0x262626, 0xcc4c4c, 0x8fa876, 0xc7a23a, 0x3b6fd1, 0xa458b8, 0x2fa3a3, 0xc0c2c6,
    0x5c6068, 0xff6e6e, 0xa9c48c, 0xf4d35e, 0x6c9bff, 0xd07fe6, 0x52d6d6, 0xffffff,
];

/// The right half of a wide (CJK, emoji) character, which takes two cells, has
/// this in place of a character.
pub const RIGHT_HALF: char = '\0';

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    pub c: char,
    pub fg: u32,
    pub bg: u32,
    pub bold: bool,
}

#[derive(Clone, Copy)]
struct Pen {
    fg: Option<u8>,
    rgb_fg: Option<u32>,
    bg: Option<u32>,
    bold: bool,
    reverse: bool,
}

const PLAIN: Pen = Pen { fg: None, rgb_fg: None, bg: None, bold: false, reverse: false };

pub fn colour(n: u16) -> u32 {
    match n {
        0..=15 => BASE[n as usize],
        16..=231 => {
            let v = |x: u32| if x == 0 { 0 } else { 55 + 40 * x };
            let n = n as u32 - 16;
            (v(n / 36) << 16) | (v(n / 6 % 6) << 8) | v(n % 6)
        }
        _ => {
            let g = 8 + 10 * (n.min(255) as u32 - 232);
            (g << 16) | (g << 8) | g
        }
    }
}

pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    other: Option<(Vec<Cell>, usize, usize)>,
    pub x: usize,
    pub y: usize,
    saved: (usize, usize),
    top: usize,
    bottom: usize,
    wrap: bool,
    pen: Pen,
    pub cursor: bool,
    pub app_cursor: bool,
    /// Lines that have scrolled off the top of the normal screen.
    pub history: VecDeque<Vec<Cell>>,
    pub title: Option<String>,
    /// Answers to questions from the program, to be written back to it.
    pub reply: Vec<u8>,
    /// Whether G0 and G1 hold the DEC line drawing set (`ESC ( 0`), which mc,
    /// dialog and ncurses programs use for boxes, and which of the two is in use.
    line_drawing: [bool; 2],
    shifted: bool,
}

impl Grid {
    pub fn new(cols: usize, rows: usize) -> Grid {
        let blank = Cell { c: ' ', fg: FG, bg: BG, bold: false };
        Grid { cols, rows, cells: vec![blank; cols * rows], other: None, x: 0, y: 0, saved: (0, 0), top: 0, bottom: rows - 1, wrap: false, pen: PLAIN, cursor: true, app_cursor: false, history: VecDeque::new(), title: None, reply: Vec::new(), line_drawing: [false; 2], shifted: false }
    }

    fn cell(&self, c: char) -> Cell {
        let p = &self.pen;
        let fg = p.rgb_fg.or_else(|| p.fg.map(|n| colour(if p.bold && n < 8 { n as u16 + 8 } else { n as u16 }))).unwrap_or(FG);
        let bg = p.bg.unwrap_or(BG);
        let (fg, bg) = if p.reverse { (bg, fg) } else { (fg, bg) };
        Cell { c, fg, bg, bold: p.bold }
    }

    /// Before cell `i` is written over: if it is one half of a wide character, blank
    /// the other half so that no half character is left on the screen.
    fn unpair(&mut self, i: usize) {
        let col = i % self.cols;
        if self.cells[i].c == RIGHT_HALF && col > 0 {
            self.cells[i - 1].c = ' ';
        } else if char_width(self.cells[i].c) == 2 && col + 1 < self.cols && self.cells[i + 1].c == RIGHT_HALF {
            self.cells[i + 1].c = ' ';
        }
    }

    fn erase(&mut self, from: usize, to: usize) {
        let blank = self.cell(' ');
        let to = to.min(self.cells.len());
        if from < to {
            self.cells[from..to].fill(blank);
        }
    }

    /// Move the lines of the scroll region up (`up`) or down by `n`.
    fn scroll(&mut self, from: usize, n: usize, up: bool) {
        let (a, b) = (from * self.cols, (self.bottom + 1) * self.cols);
        if a >= b {
            return;
        }
        let n = n.min(self.bottom + 1 - from) * self.cols;
        if up {
            if from == 0 && self.other.is_none() {
                for line in self.cells[..n].chunks(self.cols) {
                    if self.history.len() == HISTORY {
                        self.history.pop_front();
                    }
                    self.history.push_back(line.to_vec());
                }
            }
            self.cells[a..b].rotate_left(n);
            self.erase(b - n, b);
        } else {
            self.cells[a..b].rotate_right(n);
            self.erase(a, a + n);
        }
    }

    fn line_feed(&mut self) {
        if self.y == self.bottom {
            self.scroll(self.top, 1, true);
        } else if self.y + 1 < self.rows {
            self.y += 1;
        }
    }

    fn goto(&mut self, x: usize, y: usize) {
        (self.x, self.y, self.wrap) = (x.min(self.cols - 1), y.min(self.rows - 1), false);
    }

    /// A new size: what is on screen stays, from the bottom of what was used.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let blank = Cell { c: ' ', fg: FG, bg: BG, bold: false };
        let drop = (self.y + 1).saturating_sub(rows);
        let fit = |old: &[Cell], was: usize, skip: usize| {
            let mut new = vec![blank; cols * rows];
            for (to, from) in new.chunks_mut(cols).zip(old.chunks(was).skip(skip)) {
                let n = cols.min(was);
                to[..n].copy_from_slice(&from[..n]);
            }
            new
        };
        if self.other.is_none() {
            for line in self.cells.chunks(self.cols).take(drop) {
                self.history.push_back(line.to_vec());
            }
        }
        self.cells = fit(&self.cells, self.cols, drop);
        if let Some((cells, x, y)) = &mut self.other {
            *cells = fit(cells, self.cols, 0);
            (*x, *y) = ((*x).min(cols - 1), (*y).min(rows - 1));
        }
        (self.cols, self.rows, self.top, self.bottom) = (cols, rows, 0, rows - 1);
        self.goto(self.x, self.y - drop);
    }

    /// The cell shown at (x, y) when the view is `back` lines up in the history.
    pub fn seen(&self, x: usize, y: usize, back: usize) -> Cell {
        let back = back.min(self.history.len());
        let line = self.history.len() - back + y;
        match self.history.get(line) {
            Some(l) => l.get(x).copied().unwrap_or(Cell { c: ' ', fg: FG, bg: BG, bold: false }),
            None => self.cells[(line - self.history.len()) * self.cols + x],
        }
    }

    fn sgr(&mut self, params: &Params) {
        let all: Vec<u16> = params.iter().flat_map(|p| p.iter().copied()).collect();
        let mut i = 0;
        while i < all.len() {
            let n = all[i];
            match n {
                0 => self.pen = PLAIN,
                1 => self.pen.bold = true,
                22 => self.pen.bold = false,
                7 => self.pen.reverse = true,
                27 => self.pen.reverse = false,
                30..=37 => (self.pen.fg, self.pen.rgb_fg) = (Some((n - 30) as u8), None),
                90..=97 => (self.pen.fg, self.pen.rgb_fg) = (Some((n - 90 + 8) as u8), None),
                39 => (self.pen.fg, self.pen.rgb_fg) = (None, None),
                40..=47 => self.pen.bg = Some(colour(n - 40)),
                100..=107 => self.pen.bg = Some(colour(n - 100 + 8)),
                49 => self.pen.bg = None,
                38 | 48 => {
                    let value = match all.get(i + 1) {
                        Some(5) => {
                            let v = all.get(i + 2).map(|&c| colour(c));
                            i += 2;
                            v
                        }
                        Some(2) => {
                            let v = all.get(i + 2..i + 5).map(|c| ((c[0] as u32 & 255) << 16) | ((c[1] as u32 & 255) << 8) | (c[2] as u32 & 255));
                            i += 4;
                            v
                        }
                        _ => None,
                    };
                    if n == 38 {
                        self.pen.rgb_fg = value;
                    } else {
                        self.pen.bg = value;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn alternate(&mut self, on: bool) {
        if on && self.other.is_none() {
            let blank = self.cell(' ');
            let main = std::mem::replace(&mut self.cells, vec![blank; self.cols * self.rows]);
            self.other = Some((main, self.x, self.y));
        } else if !on {
            if let Some((cells, x, y)) = self.other.take() {
                self.cells = cells;
                self.goto(x, y);
            }
        }
        (self.top, self.bottom) = (0, self.rows - 1);
    }
}

impl Perform for Grid {
    fn print(&mut self, c: char) {
        let c = if self.line_drawing[self.shifted as usize] { dec_graphics(c) } else { c };
        let width = char_width(c);
        if width == 0 {
            // A combining accent belongs to the character before it: join the two
            // where Unicode has one character for the pair, otherwise leave it out
            // rather than let it take a cell of its own.
            let x = if self.wrap { self.x } else if self.x > 0 { self.x - 1 } else { return };
            let mut i = self.y * self.cols + x;
            if self.cells[i].c == RIGHT_HALF && x > 0 {
                i -= 1;
            }
            if let Some(joined) = compose(self.cells[i].c, c) {
                self.cells[i].c = joined;
            }
            return;
        }
        if self.wrap {
            self.x = 0;
            self.line_feed();
            self.wrap = false;
        }
        if width == 2 && self.x + 1 == self.cols {
            // No room for both halves on this line: it goes on the next, as in xterm.
            let i = self.y * self.cols + self.x;
            self.unpair(i);
            self.cells[i] = self.cell(' ');
            self.x = 0;
            self.line_feed();
        }
        let i = self.y * self.cols + self.x;
        self.unpair(i);
        self.cells[i] = self.cell(c);
        if width == 2 {
            self.unpair(i + 1);
            self.cells[i + 1] = self.cell(RIGHT_HALF);
        }
        if self.x + width >= self.cols {
            self.x = self.cols - 1;
            self.wrap = true;
        } else {
            self.x += width;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | 11 | 12 => self.line_feed(),
            b'\r' => self.goto(0, self.y),
            8 => self.goto(self.x.saturating_sub(1), self.y),
            b'\t' => self.goto((self.x / 8 + 1) * 8, self.y),
            // Shift Out and Shift In: use G1 or G0.
            0x0e => self.shifted = true,
            0x0f => self.shifted = false,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, extra: &[u8], _: bool, action: char) {
        let arg = |i: usize| params.iter().nth(i).and_then(|p| p.first().copied()).unwrap_or(0) as usize;
        let n = arg(0).max(1);
        let here = self.y * self.cols + self.x;
        let (line, end) = (self.y * self.cols, (self.y + 1) * self.cols);
        if extra == b"?" {
            if action == 'h' || action == 'l' {
                let on = action == 'h';
                for p in params.iter().flat_map(|p| p.iter()) {
                    match p {
                        1 => self.app_cursor = on,
                        25 => self.cursor = on,
                        47 | 1047 | 1049 => self.alternate(on),
                        _ => {}
                    }
                }
            }
            return;
        }
        if !extra.is_empty() {
            return;
        }
        match action {
            'A' => self.goto(self.x, self.y.saturating_sub(n)),
            'B' | 'e' => self.goto(self.x, self.y + n),
            'C' | 'a' => self.goto(self.x + n, self.y),
            'D' => self.goto(self.x.saturating_sub(n), self.y),
            'E' => self.goto(0, self.y + n),
            'F' => self.goto(0, self.y.saturating_sub(n)),
            'G' | '`' => self.goto(n - 1, self.y),
            'd' => self.goto(self.x, n - 1),
            'H' | 'f' => self.goto(arg(1).max(1) - 1, n - 1),
            'J' => match arg(0) {
                0 => self.erase(here, self.cells.len()),
                1 => self.erase(0, here + 1),
                _ => self.erase(0, self.cells.len()),
            },
            'K' => match arg(0) {
                0 => self.erase(here, end),
                1 => self.erase(line, here + 1),
                _ => self.erase(line, end),
            },
            'X' => self.erase(here, (here + n).min(end)),
            'P' => {
                let n = n.min(end - here);
                self.cells[here..end].rotate_left(n);
                self.erase(end - n, end);
            }
            '@' => {
                let n = n.min(end - here);
                self.cells[here..end].rotate_right(n);
                self.erase(here, here + n);
            }
            'L' if self.y >= self.top && self.y <= self.bottom => self.scroll(self.y, n, false),
            'M' if self.y >= self.top && self.y <= self.bottom => self.scroll(self.y, n, true),
            'S' => self.scroll(self.top, n, true),
            'T' => self.scroll(self.top, n, false),
            'r' => {
                let top = n - 1;
                let bottom = if arg(1) == 0 { self.rows } else { arg(1).min(self.rows) } - 1;
                if top < bottom {
                    (self.top, self.bottom) = (top, bottom);
                    self.goto(0, 0);
                }
            }
            'm' => self.sgr(params),
            's' => self.saved = (self.x, self.y),
            'u' => self.goto(self.saved.0, self.saved.1),
            'n' if arg(0) == 6 => self.reply.extend(format!("\x1b[{};{}R", self.y + 1, self.x + 1).bytes()),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, extra: &[u8], _: bool, byte: u8) {
        // ESC ( 0 and ESC ) 0: line drawing in G0 or G1; ESC ( B: back to ASCII.
        if let [set @ (b'(' | b')')] = extra {
            self.line_drawing[(*set == b')') as usize] = byte == b'0';
            return;
        }
        if !extra.is_empty() {
            return;
        }
        match byte {
            b'7' => self.saved = (self.x, self.y),
            b'8' => self.goto(self.saved.0, self.saved.1),
            b'M' => {
                if self.y == self.top {
                    self.scroll(self.top, 1, false);
                } else {
                    self.y = self.y.saturating_sub(1);
                }
            }
            b'D' => self.line_feed(),
            b'c' => {
                let title = self.title.take();
                *self = Grid::new(self.cols, self.rows);
                self.title = title;
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        if let [b"0" | b"2", title, ..] = params {
            self.title = Some(String::from_utf8_lossy(title).into_owned());
        }
    }
}

/// The DEC special graphics set: what `ESC ( 0` turns the letters into.
fn dec_graphics(c: char) -> char {
    const SET: &str = " ◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·";
    match c {
        '_'..='~' => SET.chars().nth(c as usize - '_' as usize).unwrap_or(c),
        c => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(g: &mut Grid, s: &str) {
        let mut p = vte::Parser::new();
        for b in s.bytes() {
            p.advance(g, b);
        }
    }

    fn line(g: &Grid, y: usize) -> String {
        g.cells[y * g.cols..(y + 1) * g.cols].iter().map(|c| c.c).filter(|&c| c != RIGHT_HALF).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn utf8_split_across_reads() {
        // One parser for the whole session: a character cut in two by read() still
        // comes out whole.
        let mut g = Grid::new(10, 2);
        let mut p = vte::Parser::new();
        let text = "caf\u{e9} \u{65e5}".as_bytes();
        let (a, b) = text.split_at(4);
        assert_eq!(a.last(), Some(&0xc3));
        for chunk in [a, b] {
            for &byte in chunk {
                p.advance(&mut g, byte);
            }
        }
        assert_eq!(line(&g, 0), "café 日");
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut g = Grid::new(5, 3);
        feed(&mut g, "a日本");
        assert_eq!((g.cells[1].c, g.cells[2].c, g.cells[3].c, g.cells[4].c), ('日', RIGHT_HALF, '本', RIGHT_HALF));
        // The next one does not fit in the last column: it starts the next line.
        let mut g = Grid::new(4, 3);
        feed(&mut g, "abc日x");
        assert_eq!((line(&g, 0), line(&g, 1)), ("abc".into(), "日x".into()));
        // Writing over half of one leaves no half character behind.
        feed(&mut g, "\x1b[2;2Hz");
        assert_eq!(line(&g, 1), " zx");
    }

    #[test]
    fn combining_marks_join_the_letter() {
        let mut g = Grid::new(10, 2);
        feed(&mut g, "cafe\u{301}!\u{20d7}");
        assert_eq!(line(&g, 0), "café!");
        assert_eq!(g.x, 5);
    }

    #[test]
    fn dec_line_drawing() {
        let mut g = Grid::new(10, 2);
        feed(&mut g, "\x1b(0lqk\x1b(Bx\x1b)0\x0emj\x0fq");
        assert_eq!(line(&g, 0), "┌─┐x└┘q");
    }

    #[test]
    fn text_wraps_and_scrolls() {
        let mut g = Grid::new(4, 2);
        feed(&mut g, "abcdef\r\ngh");
        assert_eq!((line(&g, 0), line(&g, 1)), ("ef".into(), "gh".into()));
    }

    #[test]
    fn history_and_resizing() {
        let mut g = Grid::new(4, 2);
        feed(&mut g, "a\r\nb\r\nc");
        assert_eq!(g.history.len(), 1);
        assert_eq!((g.seen(0, 0, 1).c, g.seen(0, 1, 1).c), ('a', 'b'));
        g.resize(6, 1);
        assert_eq!((line(&g, 0), g.history.len()), ("c".into(), 2));
        g.resize(6, 3);
        feed(&mut g, "d");
        assert_eq!(line(&g, 0), "cd");
    }

    #[test]
    fn colours_positions_and_the_other_screen() {
        let mut g = Grid::new(10, 3);
        feed(&mut g, "main\x1b[?1049h\x1b[2J\x1b[2;3H\x1b[31;7mX\x1b[0m");
        assert_eq!(g.cells[12], Cell { c: 'X', fg: BG, bg: colour(1), bold: false });
        feed(&mut g, "\x1b[?1049l");
        assert_eq!(line(&g, 0), "main");
    }
}
