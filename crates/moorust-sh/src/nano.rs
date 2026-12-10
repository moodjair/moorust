//! A GNU nano work-alike.

use std::fs;
use std::io;

use crate::syntax::{self, Lang};
use crate::term::{
    self, char_width, is_tty_stdin, term_size, truncate_pad, truncate_width, write_out,
    AltScreenGuard, Key, RawModeGuard,
};
use crate::ui::{LineInput, RESET, REV};
use crate::unicode;

const TAB: usize = 8;
// Colours of the screen furniture (the text itself is coloured by `syntax`).
const TITLE: &str = "\x1b[1;37;44m";
const TITLE_FLAG: &str = "\x1b[1;33;44m";
const STATUS: &str = "\x1b[30;42m";
const PROMPT: &str = "\x1b[30;43m";
const HELP_KEY: &str = "\x1b[30;46m";
const HELP_TEXT: &str = "\x1b[36m";
const UNDO_LIMIT: usize = 200;

const HELP: &str = "\
 MooRust nano help

 Control (^) is the Ctrl key, Meta (M-) is Alt (or press Esc first).

 ^G  F1     This help                 ^X  F2     Close (asks to save)
 ^O  F3     Write out (save as)       ^S         Save
 ^R         Insert another file       ^C         Show cursor position
 ^W  F6     Search forward            M-W        Repeat search
 ^\\  M-R    Search and replace        M-B        Search backward
 ^/  M-G    Go to line,column         M-C        Toggle case-sensitive search

 ^6  M-A    Set/unset mark            ^K         Cut line or marked text
 M-6        Copy line or marked text  ^U         Paste
 M-U        Undo                      M-E        Redo

 ^A  Home   Start of line             ^E  End    End of line
 ^Y  PgUp   Page up                   ^V  PgDn   Page down
 M-\\        First line                M-/        Last line
 Ctrl+Left / Ctrl+Right               Previous / next word

 M-#        Toggle line numbers       M-I        Toggle auto-indent
 M-S        Toggle soft wrapping      M-Y        Toggle syntax colours
 M-X        Toggle the shortcut lines

 Press any key to return.";

type Line = Vec<char>;
type Pos = (usize, usize);

#[derive(Clone)]
struct Snapshot {
    lines: Vec<Line>,
    cur: Pos,
    revision: u64,
}

#[derive(PartialEq, Clone, Copy)]
enum Edit {
    None,
    Typing,
    Erasing,
    Cutting,
    Other,
}

struct Editor {
    name: Option<String>,
    lines: Vec<Line>,
    cy: usize,
    cx: usize,
    want: usize,
    top: usize,
    left: usize,
    mark: Option<Pos>,
    cutbuf: Vec<Line>,
    cut_whole_lines: bool,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    revision: u64,
    saved_revision: u64,
    next_revision: u64,
    last_edit: Edit,
    status: String,
    search: String,
    replace: String,
    case_sensitive: bool,
    backward: bool,
    numbers: bool,
    softwrap: bool,
    /// Wrapped row of line `top` shown first.
    top_row: usize,
    colour: bool,
    help_bar: bool,
    autoindent: bool,
    crlf: bool,
    final_newline: bool,
    /// Read-only: for looking at a file, as in the file manager's viewer.
    view: bool,
}

/// Display column of character index `cx`.
fn column(line: &[char], cx: usize) -> usize {
    line.iter().take(cx).fold(0, |col, &c| col + cell_width(c, col))
}

fn cell_width(c: char, col: usize) -> usize {
    match c {
        '\t' => TAB - col % TAB,
        c if c.is_control() => 2,
        c => char_width(c),
    }
}

/// Character index closest to display column `want` without passing it.
fn index_at(line: &[char], want: usize) -> usize {
    let mut col = 0;
    for (i, &c) in line.iter().enumerate() {
        col += cell_width(c, col);
        if col > want {
            return i;
        }
    }
    line.len()
}

fn fold(c: char, case_sensitive: bool) -> char {
    if case_sensitive {
        c
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// Find `needle` in `line` starting at or after `from` (or the last start before `from`).
fn find_in(line: &[char], needle: &[char], from: usize, backward: bool, cs: bool) -> Option<usize> {
    if needle.is_empty() || needle.len() > line.len() {
        return None;
    }
    let matches = |i: &usize| {
        line[*i..*i + needle.len()]
            .iter()
            .zip(needle)
            .all(|(&a, &b)| fold(a, cs) == fold(b, cs))
    };
    let last = line.len() - needle.len();
    if backward {
        (0..from.min(last + 1)).rev().find(matches)
    } else {
        (from..=last).find(matches)
    }
}

impl Editor {
    fn new() -> Editor {
        Editor {
            name: None,
            lines: vec![Vec::new()],
            cy: 0,
            cx: 0,
            want: 0,
            top: 0,
            left: 0,
            mark: None,
            cutbuf: Vec::new(),
            cut_whole_lines: false,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: 0,
            saved_revision: 0,
            next_revision: 1,
            last_edit: Edit::None,
            status: String::new(),
            search: String::new(),
            replace: String::new(),
            case_sensitive: false,
            backward: false,
            numbers: false,
            softwrap: false,
            top_row: 0,
            colour: true,
            help_bar: true,
            autoindent: false,
            crlf: false,
            final_newline: true,
            view: false,
        }
    }

    /// A missing file is a new buffer; any other failure is reported so nothing gets overwritten.
    fn open(&mut self, path: &str) -> Result<(), String> {
        self.name = Some(path.to_string());
        match fs::read(unicode::to_os(path)) {
            Ok(bytes) => {
                if bytes.contains(&0) {
                    return Err(format!("{}: is a binary file", path));
                }
                // Bytes that are not UTF-8 (a Latin-1 file, say) are kept as stand-ins,
                // shown as U+FFFD and written back unchanged.
                let text = unicode::from_bytes(&bytes);
                self.set_text(&text);
                self.status = format!("[ Read {} lines ]", self.lines.len());
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.status = "[ New File ]".into();
                Ok(())
            }
            Err(e) => Err(format!("{}: {}", path, e)),
        }
    }

    fn set_text(&mut self, text: &str) {
        // Treat as DOS format only if every line ends in CRLF, so saving changes nothing else.
        let newlines = text.matches('\n').count();
        self.crlf = newlines > 0 && text.matches("\r\n").count() == newlines;
        self.final_newline = text.is_empty() || text.ends_with('\n');
        self.lines = text
            .split('\n')
            .map(|l| {
                let l = if self.crlf {
                    l.strip_suffix('\r').unwrap_or(l)
                } else {
                    l
                };
                l.chars().collect()
            })
            .collect();
        if text.ends_with('\n') {
            self.lines.pop();
        }
        if self.lines.is_empty() {
            self.lines.push(Vec::new());
        }
    }

    fn text(&self) -> String {
        let eol = if self.crlf { "\r\n" } else { "\n" };
        let mut out = self
            .lines
            .iter()
            .map(|l| l.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(eol);
        let empty = self.lines.len() == 1 && self.lines[0].is_empty();
        if self.final_newline && !empty {
            out.push_str(eol);
        }
        out
    }

    fn modified(&self) -> bool {
        self.revision != self.saved_revision
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            lines: self.lines.clone(),
            cur: (self.cy, self.cx),
            revision: self.revision,
        }
    }

    /// Call before changing the buffer. Runs of the same kind share one undo step.
    fn begin(&mut self, kind: Edit) {
        if kind == Edit::Other || kind != self.last_edit {
            if self.undo.len() == UNDO_LIMIT {
                self.undo.remove(0);
            }
            let s = self.snapshot();
            self.undo.push(s);
        }
        self.last_edit = kind;
        self.redo.clear();
        self.revision = self.next_revision;
        self.next_revision += 1;
    }

    fn history(&mut self, redo: bool) {
        let popped = if redo {
            self.redo.pop()
        } else {
            self.undo.pop()
        };
        let Some(s) = popped else {
            self.status = format!("[ Nothing to {} ]", if redo { "redo" } else { "undo" });
            return;
        };
        let current = self.snapshot();
        if redo {
            self.undo.push(current);
        } else {
            self.redo.push(current);
        }
        self.lines = s.lines;
        (self.cy, self.cx) = s.cur;
        self.revision = s.revision;
        self.mark = None;
        self.last_edit = Edit::None;
        self.status = if redo { "[ Redone ]" } else { "[ Undone ]" }.into();
    }

    fn insert_char(&mut self, c: char) {
        self.begin(Edit::Typing);
        self.lines[self.cy].insert(self.cx, c);
        self.cx += 1;
    }

    fn newline(&mut self) {
        self.begin(Edit::Other);
        let mut rest = self.lines[self.cy].split_off(self.cx);
        let mut indent = 0;
        if self.autoindent {
            let lead: Line = self.lines[self.cy]
                .iter()
                .take_while(|c| **c == ' ' || **c == '\t')
                .copied()
                .collect();
            indent = lead.len();
            rest.splice(0..0, lead);
        }
        self.cy += 1;
        self.cx = indent;
        self.lines.insert(self.cy, rest);
    }

    fn delete_forward(&mut self) {
        if self.cx < self.lines[self.cy].len() {
            self.begin(Edit::Erasing);
            self.lines[self.cy].remove(self.cx);
        } else if self.cy + 1 < self.lines.len() {
            self.begin(Edit::Erasing);
            let next = self.lines.remove(self.cy + 1);
            self.lines[self.cy].extend(next);
        }
    }

    fn backspace(&mut self) {
        if self.cx > 0 {
            self.cx -= 1;
            self.delete_forward();
        } else if self.cy > 0 {
            self.cy -= 1;
            self.cx = self.lines[self.cy].len();
            self.delete_forward();
        }
    }

    /// The marked region as an ordered pair of positions.
    fn region(&self) -> Option<(Pos, Pos)> {
        let m = self.mark?;
        let c = (self.cy, self.cx);
        Some((m.min(c), m.max(c)))
    }

    fn extract(&self, (a, b): (Pos, Pos)) -> Vec<Line> {
        if a.0 == b.0 {
            return vec![self.lines[a.0][a.1..b.1].to_vec()];
        }
        let mut out = vec![self.lines[a.0][a.1..].to_vec()];
        out.extend_from_slice(&self.lines[a.0 + 1..b.0]);
        out.push(self.lines[b.0][..b.1].to_vec());
        out
    }

    fn cut(&mut self) {
        if let Some((a, b)) = self.region() {
            self.cutbuf = self.extract((a, b));
            self.cut_whole_lines = false;
            self.begin(Edit::Other);
            let tail = self.lines[b.0][b.1..].to_vec();
            self.lines[a.0].truncate(a.1);
            self.lines[a.0].extend(tail);
            self.lines.drain(a.0 + 1..=b.0);
            (self.cy, self.cx) = a;
            self.mark = None;
            return;
        }
        // Consecutive ^K collects several lines into one cut buffer.
        if self.last_edit != Edit::Cutting {
            self.cutbuf.clear();
        }
        self.cut_whole_lines = true;
        self.begin(Edit::Cutting);
        if self.cy + 1 < self.lines.len() {
            self.cutbuf.push(self.lines.remove(self.cy));
        } else {
            let last = std::mem::take(&mut self.lines[self.cy]);
            self.cutbuf.push(last);
        }
        self.cx = 0;
    }

    fn copy(&mut self) {
        if let Some(r) = self.region() {
            self.cutbuf = self.extract(r);
            self.cut_whole_lines = false;
            self.mark = None;
        } else {
            self.cutbuf = vec![self.lines[self.cy].clone()];
            self.cut_whole_lines = true;
            self.cy = (self.cy + 1).min(self.lines.len() - 1);
            self.cx = 0;
        }
        self.status = "[ Copied ]".into();
    }

    fn insert_block(&mut self, block: &[Line], whole_lines: bool) {
        if block.is_empty() {
            return;
        }
        self.begin(Edit::Other);
        // Whole lines carry their final newline, so they also land at the cursor.
        let mut block = block.to_vec();
        if whole_lines {
            block.push(Vec::new());
        }
        let tail = self.lines[self.cy].split_off(self.cx);
        self.lines[self.cy].extend_from_slice(&block[0]);
        for (i, l) in block.iter().enumerate().skip(1) {
            self.lines.insert(self.cy + i, l.clone());
        }
        self.cy += block.len() - 1;
        self.cx = self.lines[self.cy].len();
        self.lines[self.cy].extend(tail);
    }

    fn word_move(&mut self, forward: bool) {
        let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
        if forward {
            let line = &self.lines[self.cy];
            while self.cx < line.len() && is_word(&line[self.cx]) {
                self.cx += 1;
            }
            while self.cx < line.len() && !is_word(&line[self.cx]) {
                self.cx += 1;
            }
            if self.cx == line.len() && self.cy + 1 < self.lines.len() {
                self.cy += 1;
                self.cx = 0;
            }
        } else {
            if self.cx == 0 && self.cy > 0 {
                self.cy -= 1;
                self.cx = self.lines[self.cy].len();
            }
            let line = &self.lines[self.cy];
            while self.cx > 0 && !is_word(&line[self.cx - 1]) {
                self.cx -= 1;
            }
            while self.cx > 0 && is_word(&line[self.cx - 1]) {
                self.cx -= 1;
            }
        }
    }

    /// Next occurrence from the cursor, wrapping around. `inclusive` allows a hit at the cursor.
    fn find_next(&self, inclusive: bool) -> Option<(Pos, bool)> {
        let needle: Line = self.search.chars().collect();
        let n = self.lines.len();
        for step in 0..=n {
            let y = if self.backward {
                (self.cy + n - step % n) % n
            } else {
                (self.cy + step) % n
            };
            let from = match (step, self.backward) {
                (0, false) => self.cx + !inclusive as usize,
                (0, true) => self.cx,
                (_, false) => 0,
                (_, true) => usize::MAX,
            };
            if let Some(x) = find_in(&self.lines[y], &needle, from, self.backward, self.case_sensitive)
            {
                let wrapped = if self.backward {
                    (y, x) >= (self.cy, self.cx)
                } else {
                    (y, x) < (self.cy, self.cx)
                };
                return Some(((y, x), wrapped));
            }
        }
        None
    }

    fn repeat_search(&mut self) {
        if self.search.is_empty() {
            self.status = "[ No current search pattern ]".into();
            return;
        }
        match self.find_next(false) {
            Some((p, wrapped)) => {
                (self.cy, self.cx) = p;
                if wrapped {
                    self.status = "[ Search Wrapped ]".into();
                }
            }
            None => self.status = format!("[ \"{}\" not found ]", self.search),
        }
    }

    // ───────────── screen ─────────────

    fn gutter(&self) -> usize {
        if self.numbers {
            self.lines.len().to_string().len() + 1
        } else {
            0
        }
    }

    /// Rows available for text.
    fn text_rows(&self) -> usize {
        let rows = term_size().1;
        rows.saturating_sub(if self.help_bar { 5 } else { 3 }).max(1)
    }

    fn text_width(&self) -> usize {
        term_size().0.saturating_sub(self.gutter()).max(1)
    }

    fn lang(&self) -> Lang {
        // Highlighting rescans from the top, so very large files stay plain.
        if !self.colour || self.lines.len() > 20_000 {
            return Lang::None;
        }
        let first: String = self.lines[0].iter().take(80).collect();
        syntax::detect(self.name.as_deref().unwrap_or(""), &first)
    }

    /// Wrapped rows needed by a line (always at least one).
    fn rows_of(&self, y: usize, width: usize) -> usize {
        column(&self.lines[y], self.lines[y].len()) / width + 1
    }

    /// Move one screen row while soft wrapping.
    fn visual_move(&mut self, down: bool) {
        let width = self.text_width();
        let row = column(&self.lines[self.cy], self.cx) / width;
        let want = self.want % width;
        let (y, row) = if down {
            if row + 1 < self.rows_of(self.cy, width) {
                (self.cy, row + 1)
            } else if self.cy + 1 < self.lines.len() {
                (self.cy + 1, 0)
            } else {
                return;
            }
        } else if row > 0 {
            (self.cy, row - 1)
        } else if self.cy > 0 {
            (self.cy - 1, self.rows_of(self.cy - 1, width) - 1)
        } else {
            return;
        };
        self.cy = y;
        self.cx = index_at(&self.lines[y], row * width + want);
    }

    fn render_line(
        &self,
        y: usize,
        left: usize,
        width: usize,
        region: Option<(Pos, Pos)>,
        classes: &[u8],
    ) -> String {
        let mut out = String::new();
        let mut col = 0;
        let mut style = (false, syntax::PLAIN);
        for (x, &c) in self.lines[y].iter().enumerate() {
            let w = cell_width(c, col);
            let selected = region.is_some_and(|(a, b)| (y, x) >= a && (y, x) < b);
            if col >= left + width {
                break;
            }
            if col + w > left {
                let class = classes.get(x).copied().unwrap_or(syntax::PLAIN);
                if (selected, class) != style {
                    out.push_str(RESET);
                    out.push_str(syntax::color(class));
                    if selected {
                        out.push_str(REV);
                    }
                    style = (selected, class);
                }
                let visible = (col + w).min(left + width) - col.max(left);
                match c {
                    '\t' => out.push_str(&" ".repeat(visible)),
                    c if visible < w => out.push_str(&" ".repeat(visible.min(char_width(c)))),
                    c if c.is_control() => {
                        out.push('^');
                        out.push(((c as u8) ^ 0x40) as char);
                    }
                    c if unicode::is_raw(c) => out.push('\u{fffd}'),
                    c => out.push(c),
                }
            }
            col += w;
        }
        if style != (false, syntax::PLAIN) {
            out.push_str(RESET);
        }
        out
    }

    /// Draw the whole screen; `prompt` replaces the status line while asking something.
    fn draw(&mut self, prompt: Option<(&str, &LineInput)>, keys: &[(&str, &str)]) {
        let (cols, rows) = term_size();
        let height = self.text_rows();
        let gutter = self.gutter();
        let width = cols.saturating_sub(gutter).max(1);
        self.cy = self.cy.min(self.lines.len() - 1);
        self.cx = self.cx.min(self.lines[self.cy].len());
        let col = column(&self.lines[self.cy], self.cx);
        let cursor_row;
        if self.softwrap {
            self.left = 0;
            let row = col / width;
            if (self.cy, row) < (self.top, self.top_row) {
                (self.top, self.top_row) = (self.cy, row);
            }
            self.top_row = self.top_row.min(self.rows_of(self.top, width) - 1);
            // Screen rows between the first visible row and the cursor.
            let mut distance = (self.top..self.cy)
                .map(|y| self.rows_of(y, width))
                .sum::<usize>()
                + row
                - self.top_row;
            while distance >= height {
                self.top_row += 1;
                if self.top_row >= self.rows_of(self.top, width) {
                    self.top += 1;
                    self.top_row = 0;
                }
                distance -= 1;
            }
            cursor_row = distance;
        } else {
            self.top_row = 0;
            if self.cy < self.top {
                self.top = self.cy;
            }
            if self.cy >= self.top + height {
                self.top = self.cy + 1 - height;
            }
            if col < self.left {
                self.left = col.saturating_sub(width / 2);
            }
            if col >= self.left + width {
                self.left = col + 1 - width / 2;
            }
            cursor_row = self.cy - self.top;
        }

        let mut f = String::from("\x1b[?25l\x1b[H");
        let name = self.name.as_deref().unwrap_or("New Buffer");
        let flag = if self.view {
            "  View"
        } else if self.modified() {
            "  Modified"
        } else {
            ""
        };
        let title = truncate_pad(&format!("  MooRust nano    {}", name), cols.saturating_sub(flag.len()));
        f.push_str(TITLE);
        f.push_str(&title);
        f.push_str(TITLE_FLAG);
        f.push_str(&truncate_pad(flag, cols.saturating_sub(term::str_width(&title))));
        f.push_str(RESET);
        f.push_str("\r\n\x1b[2K\r\n");

        let region = self.region();
        let lang = self.lang();
        let mut in_block = false;
        if lang != Lang::None {
            for line in &self.lines[..self.top] {
                syntax::highlight(lang, line, &mut in_block);
            }
        }
        let (mut y, mut row) = (self.top, self.top_row);
        let mut classes = Vec::new();
        let mut done = usize::MAX;
        for _ in 0..height {
            f.push_str("\x1b[2K");
            if y < self.lines.len() {
                if done != y {
                    classes = syntax::highlight(lang, &self.lines[y], &mut in_block);
                    done = y;
                }
                if gutter > 0 {
                    let number = if row == 0 { (y + 1).to_string() } else { String::new() };
                    let tone = if y == self.cy { "\x1b[1;33m" } else { "\x1b[33m" };
                    f.push_str(&format!("{}{:>w$}\x1b[0m ", tone, number, w = gutter - 1));
                }
                // Without wrapping only the cursor line scrolls sideways, as in nano.
                let left = if self.softwrap {
                    row * width
                } else if y == self.cy {
                    self.left
                } else {
                    0
                };
                f.push_str(&self.render_line(y, left, width, region, &classes));
                row += 1;
                if !self.softwrap || row >= self.rows_of(y, width) {
                    y += 1;
                    row = 0;
                }
            }
            f.push_str("\r\n");
        }

        // Row `rows - 2` (or the last one without help): status or prompt.
        f.push_str("\x1b[2K");
        let x = if self.softwrap {
            col % width
        } else {
            col.saturating_sub(self.left)
        };
        let mut cursor = (cursor_row + 3, gutter + x + 1);
        let status_row = if self.help_bar { rows - 2 } else { rows };
        if let Some((label, input)) = prompt {
            let label = truncate_width(label, cols.saturating_sub(12));
            let used = term::str_width(&label) + 2;
            let (view, at) = input.view(cols.saturating_sub(used).max(1));
            f.push_str(PROMPT);
            f.push_str(&truncate_pad(&format!("{}: {}", label, view), cols));
            f.push_str(RESET);
            cursor = (status_row, used + at + 1);
        } else if !self.status.is_empty() {
            let s = truncate_width(&self.status, cols);
            let pad = (cols - term::str_width(&s)) / 2;
            f.push_str(&format!("{}{}{}{}", " ".repeat(pad), STATUS, s, RESET));
        }

        if self.help_bar {
            let per = keys.len().div_ceil(2);
            let cell = (cols / per.max(1)).max(15);
            for row in 0..2 {
                f.push_str("\r\n\x1b[2K");
                let mut used = 0;
                for pair in keys.chunks(2) {
                    if used + cell > cols {
                        break;
                    }
                    let (k, label) = pair.get(row).copied().unwrap_or(("", ""));
                    let rest = cell - k.len().min(cell);
                    f.push_str(&format!(
                        "{}{}{}{}{}",
                        HELP_KEY,
                        k,
                        RESET,
                        HELP_TEXT,
                        truncate_pad(&format!(" {}", label), rest)
                    ));
                    f.push_str(RESET);
                    used += cell;
                }
            }
        }
        f.push_str(&format!("\x1b[{};{}H\x1b[?25h", cursor.0, cursor.1));
        write_out(&f);
    }

    fn view_keys() -> &'static [(&'static str, &'static str)] {
        &[
            ("q", "Quit"),
            ("/", "Search"),
            ("n", "Next"),
            ("?", "Search back"),
            ("Space", "Page down"),
            ("b", "Page up"),
            ("g", "Top"),
            ("G", "Bottom"),
            ("^G", "Help"),
            ("^C", "Location"),
            ("M-N", "Line numbers"),
            ("M-S", "Soft wrap"),
        ]
    }

    /// Keys of read-only mode. `Some(true)` closes the editor, `Some(false)` means handled,
    /// `None` leaves the key to the usual handling (moving, searching, help).
    fn view_key(&mut self, key: Key) -> Option<bool> {
        let page = self.text_rows().saturating_sub(1).max(1);
        let last = self.lines.len() - 1;
        match key {
            Key::Char('q') | Key::Esc | Key::F(10) | Key::Ctrl('x') => return Some(true),
            Key::Char(' ') => self.cy = (self.cy + page).min(last),
            Key::Char('b') => self.cy = self.cy.saturating_sub(page),
            Key::Char('j') => self.cy = (self.cy + 1).min(last),
            Key::Char('k') => self.cy = self.cy.saturating_sub(1),
            Key::Char('g') => self.cy = 0,
            Key::Char('G') => self.cy = last,
            Key::Char('/') => self.search_prompt(),
            Key::Char('?') => {
                self.backward = true;
                self.search_prompt();
                self.backward = false;
            }
            Key::Char('n') => self.repeat_search(),
            // Anything that would change the text.
            Key::Enter
            | Key::Backspace
            | Key::Delete
            | Key::Tab
            | Key::Char(_)
            | Key::Ctrl('d' | 'k' | 'u' | 'o' | 'r' | 's')
            | Key::F(3)
            | Key::F(5)
            | Key::CtrlBackslash
            | Key::Alt('r' | 'u' | 'e' | '6') => {
                self.status = "[ Read-only: this is only for looking ]".into();
                return Some(false);
            }
            _ => return None,
        }
        self.cx = 0;
        self.want = 0;
        Some(false)
    }

    fn main_keys() -> &'static [(&'static str, &'static str)] {
        &[
            ("^G", "Help"),
            ("^X", "Exit"),
            ("^O", "Write Out"),
            ("^R", "Read File"),
            ("^W", "Where Is"),
            ("^\\", "Replace"),
            ("^K", "Cut"),
            ("^U", "Paste"),
            ("^C", "Location"),
            ("^/", "Go To Line"),
            ("M-U", "Undo"),
            ("M-E", "Redo"),
        ]
    }

    /// Ask for a line of text. `None` means the user cancelled.
    fn ask(&mut self, label: &str, initial: &str) -> Option<String> {
        let mut input = LineInput::new(initial);
        loop {
            self.draw(
                Some((label, &input)),
                &[("^C", "Cancel"), ("", ""), ("M-C", "Case Sens"), ("M-B", "Backwards")],
            );
            match term::wait_key() {
                Key::Enter => return Some(input.text()),
                Key::Esc | Key::Ctrl('c') => {
                    self.status = "[ Cancelled ]".into();
                    return None;
                }
                Key::Alt('c') => self.case_sensitive = !self.case_sensitive,
                Key::Alt('b') => self.backward = !self.backward,
                k => {
                    input.handle(k);
                }
            }
        }
    }

    /// Yes/No/(All)/Cancel question. Returns 'y', 'n', 'a' or `None`.
    fn confirm(&mut self, label: &str, all: bool) -> Option<char> {
        let keys: &[(&str, &str)] = if all {
            &[("Y", "Yes"), ("N", "No"), ("A", "All"), ("^C", "Cancel")]
        } else {
            &[("Y", "Yes"), ("N", "No"), ("^C", "Cancel"), ("", "")]
        };
        loop {
            self.draw(Some((label, &LineInput::default())), keys);
            match term::wait_key() {
                Key::Char('y' | 'Y') => return Some('y'),
                Key::Char('n' | 'N') => return Some('n'),
                Key::Char('a' | 'A') if all => return Some('a'),
                Key::Ctrl('c') | Key::Esc => {
                    self.status = "[ Cancelled ]".into();
                    return None;
                }
                _ => {}
            }
        }
    }

    // ───────────── commands ─────────────

    fn write_file(&mut self, path: &str) -> bool {
        match fs::write(unicode::to_os(path), unicode::to_bytes(&self.text())) {
            Ok(()) => {
                self.name = Some(path.to_string());
                self.saved_revision = self.revision;
                self.last_edit = Edit::None;
                self.status = format!("[ Wrote {} lines ]", self.lines.len());
                true
            }
            Err(e) => {
                self.status = format!("[ Error writing {}: {} ]", path, e);
                false
            }
        }
    }

    fn write_out_prompt(&mut self) -> bool {
        let current = self.name.clone().unwrap_or_default();
        let Some(path) = self.ask("File Name to Write", &current) else {
            return false;
        };
        if path.is_empty() {
            self.status = "[ Cancelled ]".into();
            return false;
        }
        if path != current && fs::metadata(&path).is_ok() {
            let q = format!("File \"{}\" exists; OVERWRITE?", path);
            if self.confirm(&q, false) != Some('y') {
                return false;
            }
        }
        self.write_file(&path)
    }

    fn save(&mut self) -> bool {
        match self.name.clone() {
            Some(n) => self.write_file(&n),
            None => self.write_out_prompt(),
        }
    }

    /// True when the editor should close.
    fn exit(&mut self) -> bool {
        if !self.modified() {
            return true;
        }
        match self.confirm("Save modified buffer?", false) {
            Some('y') => self.write_out_prompt(),
            Some('n') => true,
            _ => false,
        }
    }

    fn insert_file(&mut self) {
        let Some(path) = self.ask("File to insert", "") else {
            return;
        };
        match fs::read_to_string(&path) {
            Ok(text) => {
                let block: Vec<Line> = text.lines().map(|l| l.chars().collect()).collect();
                let n = block.len();
                self.insert_block(&block, true);
                self.status = format!("[ Inserted {} lines ]", n);
            }
            Err(e) => self.status = format!("[ Error reading {}: {} ]", path, e),
        }
    }

    fn search_prompt(&mut self) {
        let label = if self.search.is_empty() {
            "Search".to_string()
        } else {
            format!("Search [{}]", self.search)
        };
        let Some(q) = self.ask(&label, "") else {
            return;
        };
        if !q.is_empty() {
            self.search = q;
        }
        self.repeat_search();
    }

    fn replace_prompt(&mut self) {
        let label = if self.search.is_empty() {
            "Search (to replace)".to_string()
        } else {
            format!("Search (to replace) [{}]", self.search)
        };
        let Some(q) = self.ask(&label, "") else {
            return;
        };
        if !q.is_empty() {
            self.search = q;
        }
        if self.search.is_empty() {
            return;
        }
        let Some(with) = self.ask("Replace with", "") else {
            return;
        };
        self.replace = with;
        let with: Line = self.replace.chars().collect();
        let len = self.search.chars().count();
        let backward = std::mem::replace(&mut self.backward, false);
        let start = (self.cy, self.cx);
        let (mut all, mut count, mut inclusive, mut wrapped) = (false, 0, true, false);
        // One pass over the buffer: stop once the search comes back round to the start.
        while let Some((p, w)) = self.find_next(inclusive) {
            wrapped |= w;
            if wrapped && p >= start {
                break;
            }
            (self.cy, self.cx) = p;
            let answer = if all {
                Some('y')
            } else {
                self.mark = Some((p.0, p.1 + len));
                let a = self.confirm("Replace this instance?", true);
                self.mark = None;
                a
            };
            match answer {
                Some(a @ ('y' | 'a')) => {
                    all |= a == 'a';
                    self.begin(Edit::Other);
                    self.lines[p.0].splice(p.1..p.1 + len, with.iter().copied());
                    count += 1;
                    self.cx = p.1 + with.len();
                    inclusive = true;
                }
                Some(_) => inclusive = false,
                None => break,
            }
        }
        self.backward = backward;
        self.status = format!(
            "[ Replaced {} occurrence{} ]",
            count,
            if count == 1 { "" } else { "s" }
        );
    }

    fn goto_prompt(&mut self) {
        let Some(s) = self.ask("Enter line number, column number", "") else {
            return;
        };
        let mut parts = s.split([',', ' ', ':']).filter(|p| !p.is_empty());
        let line = parts.next().and_then(|p| p.parse::<i64>().ok());
        let col = parts.next().and_then(|p| p.parse::<usize>().ok());
        match line {
            Some(l) => self.goto(l, col.unwrap_or(1)),
            None => self.status = "[ Invalid line or column number ]".into(),
        }
    }

    /// 1-based; a negative line counts from the end.
    fn goto(&mut self, line: i64, col: usize) {
        let n = self.lines.len() as i64;
        let l = if line < 0 { n + line + 1 } else { line };
        self.cy = (l.clamp(1, n) - 1) as usize;
        self.cx = col.saturating_sub(1).min(self.lines[self.cy].len());
    }

    fn location(&mut self) {
        let before: usize = self.lines[..self.cy].iter().map(|l| l.len() + 1).sum();
        let total: usize = self.lines.iter().map(|l| l.len() + 1).sum();
        self.status = format!(
            "[ line {}/{} ({}%), col {}/{}, char {}/{} ]",
            self.cy + 1,
            self.lines.len(),
            (self.cy + 1) * 100 / self.lines.len(),
            column(&self.lines[self.cy], self.cx) + 1,
            column(&self.lines[self.cy], self.lines[self.cy].len()) + 1,
            before + self.cx,
            total
        );
    }

    fn show_help(&self) {
        let rows = term_size().1;
        let mut f = String::from("\x1b[?25l\x1b[H\x1b[2J");
        for line in HELP.lines().take(rows) {
            f.push_str(line);
            f.push_str("\r\n");
        }
        write_out(f.trim_end());
        term::wait_key();
    }

    /// Handle one key. Returns true when the editor should close.
    fn key(&mut self, key: Key) -> bool {
        let page = self.text_rows().saturating_sub(1).max(1);
        let vertical = matches!(
            key,
            Key::Up
                | Key::Down
                | Key::PageUp
                | Key::PageDown
                | Key::Ctrl('p' | 'n' | 'y' | 'v')
        );
        self.status.clear();
        if self.view {
            if let Some(done) = self.view_key(key) {
                return done;
            }
        }
        let edit_before = self.revision;
        match key {
            Key::Ctrl('x') | Key::F(2) => return self.exit(),
            Key::Ctrl('g') | Key::F(1) => self.show_help(),
            Key::Ctrl('o') | Key::F(3) => {
                self.write_out_prompt();
            }
            Key::Ctrl('s') => {
                self.save();
            }
            Key::Ctrl('r') | Key::F(5) => self.insert_file(),
            Key::Ctrl('w') | Key::F(6) => self.search_prompt(),
            Key::Alt('w') => self.repeat_search(),
            Key::Ctrl('q') => {
                self.backward = true;
                self.search_prompt();
                self.backward = false;
            }
            Key::CtrlBackslash | Key::Alt('r') => self.replace_prompt(),
            Key::CtrlUnderscore | Key::Alt('g') => self.goto_prompt(),
            Key::Ctrl('c') => self.location(),

            Key::CtrlCaret | Key::CtrlSpace | Key::Alt('a') => {
                if self.mark.take().is_none() {
                    self.mark = Some((self.cy, self.cx));
                    self.status = "[ Mark Set ]".into();
                } else {
                    self.status = "[ Mark Unset ]".into();
                }
            }
            Key::Ctrl('k') => self.cut(),
            Key::Alt('6') => self.copy(),
            Key::Ctrl('u') => {
                let (block, whole) = (self.cutbuf.clone(), self.cut_whole_lines);
                self.insert_block(&block, whole);
                self.mark = None;
            }
            Key::Alt('u') => self.history(false),
            Key::Alt('e') => self.history(true),

            Key::Up | Key::Ctrl('p') if self.softwrap => self.visual_move(false),
            Key::Down | Key::Ctrl('n') if self.softwrap => self.visual_move(true),
            Key::Up | Key::Ctrl('p') => self.cy = self.cy.saturating_sub(1),
            Key::Down | Key::Ctrl('n') => self.cy = (self.cy + 1).min(self.lines.len() - 1),
            Key::PageUp | Key::Ctrl('y') => self.cy = self.cy.saturating_sub(page),
            Key::PageDown | Key::Ctrl('v') => {
                self.cy = (self.cy + page).min(self.lines.len() - 1)
            }
            Key::Left | Key::Ctrl('b') => {
                if self.cx > 0 {
                    self.cx -= 1;
                    // Step over combining marks too: they share the letter's column.
                    while self.cx > 0 && char_width(self.lines[self.cy][self.cx]) == 0 && !self.lines[self.cy][self.cx].is_control() {
                        self.cx -= 1;
                    }
                } else if self.cy > 0 {
                    self.cy -= 1;
                    self.cx = self.lines[self.cy].len();
                }
            }
            Key::Right | Key::Ctrl('f') => {
                if self.cx < self.lines[self.cy].len() {
                    self.cx += 1;
                    let line = &self.lines[self.cy];
                    while self.cx < line.len() && char_width(line[self.cx]) == 0 && !line[self.cx].is_control() {
                        self.cx += 1;
                    }
                } else if self.cy + 1 < self.lines.len() {
                    self.cy += 1;
                    self.cx = 0;
                }
            }
            Key::CtrlLeft => self.word_move(false),
            Key::CtrlRight => self.word_move(true),
            Key::Home | Key::Ctrl('a') => self.cx = 0,
            Key::End | Key::Ctrl('e') => self.cx = self.lines[self.cy].len(),
            Key::Alt('\\') | Key::CtrlHome => (self.cy, self.cx) = (0, 0),
            Key::Alt('/') | Key::CtrlEnd => {
                self.cy = self.lines.len() - 1;
                self.cx = self.lines[self.cy].len();
            }

            Key::Enter => self.newline(),
            Key::Backspace => self.backspace(),
            Key::Delete | Key::Ctrl('d') => self.delete_forward(),
            Key::Tab => self.insert_char('\t'),
            Key::Char(c) => self.insert_char(c),

            Key::Alt('#' | 'n') => self.numbers = !self.numbers,
            Key::Alt('s' | '$') => self.softwrap = !self.softwrap,
            Key::Alt('y') => self.colour = !self.colour,
            Key::Alt('x') => self.help_bar = !self.help_bar,
            Key::Alt('i') => {
                self.autoindent = !self.autoindent;
                self.status = format!(
                    "[ Auto indent {} ]",
                    if self.autoindent { "enabled" } else { "disabled" }
                );
            }
            Key::Alt('c') => self.case_sensitive = !self.case_sensitive,
            Key::Esc => {}
            _ => self.status = "[ Unknown command ]".into(),
        }
        // Moving the cursor ends the current run of typing / cutting.
        if self.revision == edit_before && !matches!(key, Key::Alt('u' | 'e')) {
            self.last_edit = Edit::None;
        }
        // Any edit while marking invalidates positions that may no longer exist.
        if self.revision != edit_before {
            self.mark = None;
        }
        self.cy = self.cy.min(self.lines.len() - 1);
        if vertical && self.softwrap && matches!(key, Key::Up | Key::Down | Key::Ctrl('p' | 'n')) {
            // `visual_move` already chose the column; keep the wanted one.
        } else if vertical {
            self.cx = index_at(&self.lines[self.cy], self.want);
        } else {
            self.cx = self.cx.min(self.lines[self.cy].len());
            self.want = column(&self.lines[self.cy], self.cx);
        }
        false
    }
}

fn run(mut ed: Editor, line: Option<(i64, usize)>) -> i32 {
    let Ok(_raw) = RawModeGuard::acquire() else {
        eprintln!("nano: failed to enter raw terminal mode");
        return 1;
    };
    let _alt = AltScreenGuard::enter();
    if let Some((l, c)) = line {
        ed.goto(l, c);
        ed.want = column(&ed.lines[ed.cy], ed.cx);
    }
    loop {
        ed.draw(None, if ed.view { Editor::view_keys() } else { Editor::main_keys() });
        let key = term::wait_key();
        // The terminal went away: leave without touching any file.
        if term::eof() || ed.key(key) {
            return 0;
        }
    }
}

/// `nano [-l] [-i] [-S] [-v] [+LINE[,COL]] [FILE]`
pub fn run_nano_args(args: &[&str]) -> i32 {
    let mut ed = Editor::new();
    let (mut file, mut line) = (None, None);
    for &a in args {
        if let Some(pos) = a.strip_prefix('+') {
            let (l, c) = pos.split_once(',').unwrap_or((pos, "1"));
            line = l.parse().ok().map(|l| (l, c.parse().unwrap_or(1)));
        } else if a == "-l" || a == "--linenumbers" {
            ed.numbers = true;
        } else if a == "-i" || a == "--autoindent" {
            ed.autoindent = true;
        } else if a == "-S" || a == "--softwrap" {
            ed.softwrap = true;
        } else if a == "-v" || a == "--view" {
            ed.view = true;
        } else if a.starts_with('-') && a.len() > 1 {
            eprintln!("nano: unknown option '{}'", a);
            eprintln!("usage: nano [-l] [-i] [-S] [-v] [+LINE[,COL]] [FILE]");
            return 1;
        } else {
            file = Some(a);
        }
    }
    if !is_tty_stdin() {
        eprintln!("nano: standard input is not a TTY");
        return 1;
    }
    if let Some(path) = file {
        if let Err(e) = ed.open(path) {
            eprintln!("nano: {}", e);
            return 1;
        }
    }
    run(ed, line)
}

pub fn run_nano(path: Option<&str>) -> i32 {
    match path {
        Some(p) => run_nano_args(&[p]),
        None => run_nano_args(&[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(text: &str) -> Editor {
        let mut e = Editor::new();
        e.set_text(text);
        e
    }

    #[test]
    fn text_roundtrip() {
        for t in ["", "a\n", "a", "a\n\n", "\ta\r\nb\r\n", "a\r\nb\n", "\n"] {
            let e = buffer(t);
            let want = if t == "\n" { "" } else { t };
            assert_eq!(e.text(), want, "{:?}", t);
        }
    }

    #[test]
    fn cut_paste_undo() {
        let mut e = buffer("one\ntwo\nthree\n");
        e.cut();
        e.cut();
        assert_eq!(e.text(), "three\n");
        let block = e.cutbuf.clone();
        e.insert_block(&block, true);
        assert_eq!(e.text(), "one\ntwo\nthree\n");
        e.history(false);
        assert_eq!(e.text(), "three\n");
        e.history(false);
        assert_eq!(e.text(), "one\ntwo\nthree\n");
        assert!(!e.modified());
        e.history(true);
        assert_eq!(e.text(), "three\n");
    }

    #[test]
    fn marked_region() {
        let mut e = buffer("hello\nworld\n");
        e.cx = 2;
        e.mark = Some((0, 2));
        (e.cy, e.cx) = (1, 3);
        e.cut();
        assert_eq!(e.text(), "held\n");
        let block = e.cutbuf.clone();
        e.insert_block(&block, false);
        assert_eq!(e.text(), "hello\nworld\n");
    }

    #[test]
    fn search_wraps() {
        let mut e = buffer("abc\nxx Abc\n");
        e.search = "abc".into();
        assert_eq!(e.find_next(false), Some(((1, 3), false)));
        e.cy = 1;
        e.cx = 3;
        assert_eq!(e.find_next(false), Some(((0, 0), true)));
        e.case_sensitive = true;
        assert_eq!(e.find_next(false), Some(((0, 0), true)));
    }

    #[test]
    fn tab_columns() {
        let line: Vec<char> = "\tab".chars().collect();
        assert_eq!(column(&line, 1), 8);
        assert_eq!(index_at(&line, 7), 0);
        assert_eq!(index_at(&line, 9), 2);
    }
}
