//! Drawing the editor into screen rows. Long lines scroll sideways (vim's `nowrap`).
//!
//! Only plain sequences are used (cursor position, erase to end of line, SGR colours) so
//! the output works on the Linux console, over SSH and in the desk terminal.

use super::editor::{Editor, Mode};
use super::file::raw_byte;
use crate::term::{char_width, str_width, truncate_width};

const SEL: &str = "\x1b[7m";
const HL: &str = "\x1b[30;43m";
const TILDE: &str = "\x1b[1;34m";
const NUM: &str = "\x1b[33m";
const ERR: &str = "\x1b[1;37;41m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

/// Screen cells taken by `c` at display column `col`.
pub fn cell_width(c: char, col: usize, ts: usize) -> usize {
    match c {
        '\t' => ts - col % ts,
        c if raw_byte(c).is_some() => 4,
        c if (c as u32) < 0x20 || c == '\x7f' => 2,
        c => char_width(c),
    }
}

/// Display column of character index `cx`.
pub fn column(line: &[char], cx: usize, ts: usize) -> usize {
    line.iter().take(cx).fold(0, |col, &c| col + cell_width(c, col, ts))
}

/// Character index at display column `want` (or the last one before it).
pub fn index_at(line: &[char], want: usize, ts: usize) -> usize {
    let mut col = 0;
    for (i, &c) in line.iter().enumerate() {
        col += cell_width(c, col, ts);
        if col > want {
            return i;
        }
    }
    line.len()
}

/// How a character is shown: tabs as spaces, controls as ^X, raw bytes as <xx>.
fn shown(c: char, w: usize, list: bool) -> String {
    match c {
        '\t' if list => "^I".chars().take(w.max(1)).collect(),
        '\t' => " ".repeat(w),
        c if raw_byte(c).is_some() => format!("<{:02x}>", raw_byte(c).unwrap_or(0)),
        c if (c as u32) < 0x20 => format!("^{}", ((c as u8) ^ 0x40) as char),
        '\x7f' => "^?".into(),
        c => c.to_string(),
    }
}

impl Editor {
    pub fn gutter(&self) -> usize {
        if self.opts.number {
            self.nlines().to_string().len().max(3) + 1
        } else {
            0
        }
    }

    /// Scroll so the cursor is visible.
    pub fn scroll_to_cursor(&mut self) {
        let rows = self.rows.max(1);
        self.top = self.top.min(self.last());
        if self.cy < self.top {
            self.top = self.cy;
        }
        if self.cy >= self.top + rows {
            self.top = self.cy + 1 - rows;
        }
        let width = self.cols.saturating_sub(self.gutter()).max(1);
        let col = column(self.line(self.cy), self.cx, self.opts.tabstop);
        let cw = self
            .line(self.cy)
            .get(self.cx)
            .map(|&c| cell_width(c, col, self.opts.tabstop).max(1))
            .unwrap_or(1);
        if col < self.left {
            self.left = col.saturating_sub(width / 2);
        }
        if col + cw > self.left + width {
            self.left = (col + cw).saturating_sub(width / 2);
        }
    }

    /// Per character highlight for line `y`: 0 none, 1 selection, 2 search match.
    fn marks_for(&self, y: usize, re: Option<&crate::regex::Regex>) -> Vec<u8> {
        let len = self.len(y);
        let mut m = vec![0u8; len];
        if let Some(re) = re {
            let line = self.line(y);
            let mut pos = 0;
            while pos <= len {
                let Some(c) = re.find_at(line, pos) else { break };
                let (s, e) = c[0].unwrap_or((pos, pos));
                for v in &mut m[s..e.min(len)] {
                    *v = 2;
                }
                pos = if e > s { e } else { s + 1 };
            }
        }
        if let Some(st) = &self.sub {
            if let Some((cy, s, e)) = st.current {
                if cy == y {
                    for v in &mut m[s.min(len)..e.min(len)] {
                        *v = 1;
                    }
                }
            }
        }
        if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            let cur = (self.cy, self.cx);
            let (a, b) = if self.anchor <= cur { (self.anchor, cur) } else { (cur, self.anchor) };
            if y >= a.0 && y <= b.0 {
                let line_mode = self.mode == Mode::VisualLine;
                let s = if line_mode || y > a.0 { 0 } else { a.1 };
                let e = if line_mode || y < b.0 { len } else { (b.1 + 1).min(len) };
                for v in &mut m[s.min(len)..e.max(s.min(len))] {
                    *v = 1;
                }
            }
        }
        m
    }

    fn render_line(&self, y: usize, width: usize, re: Option<&crate::regex::Regex>) -> String {
        let ts = self.opts.tabstop;
        let marks = self.marks_for(y, re);
        let mut out = String::new();
        let mut col = 0;
        let mut style = 0u8;
        let left = self.left;
        let mut used = 0;
        for (x, &c) in self.line(y).iter().enumerate() {
            let w = cell_width(c, col, ts);
            if col >= left + width {
                break;
            }
            if col >= left {
                let m = marks[x];
                if m != style {
                    out.push_str(RESET);
                    out.push_str(match m {
                        1 => SEL,
                        2 => HL,
                        _ => "",
                    });
                    style = m;
                }
                if col + w > left + width {
                    // A wide character cut by the right edge.
                    out.push_str(&" ".repeat(left + width - col));
                    used += left + width - col;
                    break;
                }
                out.push_str(&shown(c, w, self.opts.list));
                used += w;
            } else if col + w > left {
                // Partly scrolled off to the left.
                let vis = (col + w - left).min(width);
                out.push_str(&" ".repeat(vis));
                used += vis;
            }
            col += w;
        }
        if style != 0 {
            out.push_str(RESET);
        }
        let selected_eol = matches!(self.mode, Mode::Visual | Mode::VisualLine) && {
            let cur = (self.cy, self.cx);
            let (a, b) = if self.anchor <= cur { (self.anchor, cur) } else { (cur, self.anchor) };
            y >= a.0 && y <= b.0 && (self.mode == Mode::VisualLine || y < b.0 || b.1 >= self.len(y)) && self.len(y) == 0
        };
        if selected_eol && used < width {
            out.push_str(SEL);
            out.push(' ');
            out.push_str(RESET);
        } else if self.opts.list && col >= left && col < left + width {
            out.push('$');
        }
        out
    }

    /// Render the screen: one string per row and the cursor position (1-based row, col).
    pub fn render(&mut self, cols: usize, rows: usize) -> (Vec<String>, (usize, usize)) {
        self.cols = cols.max(2);
        self.rows = rows.saturating_sub(1).max(1);
        self.cy = self.cy.min(self.last());
        let len = self.len(self.cy);
        let max = match self.mode {
            Mode::Insert | Mode::Replace => len,
            Mode::Visual if self.want == usize::MAX => len,
            _ => len.saturating_sub(1),
        };
        self.cx = self.cx.min(max);
        self.scroll_to_cursor();
        let gutter = self.gutter();
        let width = self.cols.saturating_sub(gutter).max(1);
        let re = if self.opts.hlsearch {
            self.last_search.as_ref().and_then(|(p, _)| self.compile(p).ok())
        } else {
            None
        };
        let mut out = Vec::with_capacity(rows);
        for r in 0..self.rows {
            let y = self.top + r;
            if y < self.nlines() {
                let mut s = String::new();
                if gutter > 0 {
                    s.push_str(&format!("{}{:>w$}{} ", NUM, y + 1, RESET, w = gutter - 1));
                }
                s.push_str(&self.render_line(y, width, re.as_ref()));
                out.push(s);
            } else {
                out.push(format!("{}~{}", TILDE, RESET));
            }
        }
        let col = column(self.line(self.cy), self.cx, self.opts.tabstop);
        let mut cursor = (self.cy - self.top + 1, gutter + col.saturating_sub(self.left) + 1);
        let (status, cmd_cursor) = self.status_line();
        if let Some(c) = cmd_cursor {
            cursor = (rows.max(2), c);
        }
        out.push(status);
        (out, cursor)
    }

    /// The bottom line: command line, or message / mode on the left and position on the right.
    fn status_line(&self) -> (String, Option<usize>) {
        let cols = self.cols;
        // Never fill the last column of the last row: some terminals scroll when we do.
        let avail = cols.saturating_sub(1);
        if let Some(cl) = &self.cmdline {
            let (view, at) = cl.input.view(avail.saturating_sub(1).max(1));
            return (format!("{}{}", cl.kind, view), Some(at + 2));
        }
        let name = self.name.clone().unwrap_or_else(|| "[No Name]".into());
        let mut flags = String::new();
        if self.modified() {
            flags.push_str(" [+]");
        }
        if self.readonly {
            flags.push_str(" [RO]");
        }
        let n = self.nlines();
        let pct = if self.top == 0 && self.top + self.rows >= n {
            "All".to_string()
        } else if self.top == 0 {
            "Top".to_string()
        } else if self.top + self.rows >= n {
            "Bot".to_string()
        } else {
            format!("{}%", self.top * 100 / n.saturating_sub(self.rows).max(1))
        };
        let vcol = column(self.line(self.cy), self.cx, self.opts.tabstop) + 1;
        let ccol = if self.len(self.cy) == 0 { "0-1".to_string() } else if vcol != self.cx + 1 {
            format!("{}-{}", self.cx + 1, vcol)
        } else {
            (self.cx + 1).to_string()
        };
        let pending: String = self
            .pending
            .iter()
            .map(|k| match k {
                crate::term::Key::Char(c) => c.to_string(),
                crate::term::Key::Ctrl(c) => format!("^{}", c.to_ascii_uppercase()),
                _ => String::new(),
            })
            .collect();
        let pos = format!("{},{}", self.cy + 1, ccol);
        let fixed = format!("{:<10} {:<13} {:>3}", pending, pos, pct);
        let (left, left_style) = if self.mode == Mode::Confirm {
            let rep = self.sub.as_ref().map(|s| s.rep_text.clone()).unwrap_or_default();
            (format!("replace with {} (y/n/a/q/l)?", rep), "")
        } else if !self.msg.is_empty() {
            (self.msg.clone(), if self.msg_err { ERR } else { "" })
        } else {
            let m = match self.mode {
                Mode::Insert => "-- INSERT --",
                Mode::Replace => "-- REPLACE --",
                Mode::Visual => "-- VISUAL --",
                Mode::VisualLine => "-- VISUAL LINE --",
                _ => "",
            };
            (m.to_string(), BOLD)
        };
        let left_w = str_width(&left);
        let fixed_w = str_width(&fixed);
        // The file name gets whatever room is left between the message and the position.
        let room = avail.saturating_sub(left_w + fixed_w + 3);
        let mut right = String::new();
        if room >= 4 {
            let label = format!("{}{}", name, flags);
            let label = if str_width(&label) > room {
                let keep = room.saturating_sub(1);
                let chars: Vec<char> = label.chars().collect();
                let mut tail = String::new();
                let mut w = 0;
                for &c in chars.iter().rev() {
                    let cw = char_width(c);
                    if w + cw > keep {
                        break;
                    }
                    tail.insert(0, c);
                    w += cw;
                }
                format!("<{}", tail)
            } else {
                label
            };
            right = format!("{}  {}", label, fixed);
        } else if avail > left_w + fixed_w {
            right = fixed;
        }
        let right_w = str_width(&right);
        let left = truncate_width(&left, avail.saturating_sub(right_w + 1).max(if right.is_empty() { avail } else { 0 }));
        let gap = avail.saturating_sub(str_width(&left) + right_w);
        let mut s = String::new();
        if !left_style.is_empty() && !left.is_empty() {
            s.push_str(left_style);
            s.push_str(&left);
            s.push_str(RESET);
        } else {
            s.push_str(&left);
        }
        s.push_str(&" ".repeat(gap));
        s.push_str(&right);
        (s, None)
    }
}
