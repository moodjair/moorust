//! The vi editing core: buffer, modes, operators, registers, undo and dot-repeat.
//! Nothing here touches the terminal, so it can be tested by feeding keys.

use std::collections::HashMap;
use std::rc::Rc;

use super::parse::{parse, Act, Cmd, Ins, Motion, Op, Parse, Scroll, Simple};
use crate::term::Key;
use crate::ui::LineInput;

pub type Line = Vec<char>;
/// (line, column) as indexes into `lines` and the line's chars.
pub type Pos = (usize, usize);

const UNDO_LEVELS: usize = 1000;
/// Like vim's 'report': only operations on more lines than this are announced.
const REPORT: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Normal,
    Insert,
    Replace,
    Visual,
    VisualLine,
    CmdLine,
    Confirm,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Exclusive,
    Inclusive,
    Linewise,
}

#[derive(Clone, Default, Debug)]
pub struct Reg {
    /// Charwise text with more than one entry spans line breaks.
    pub text: Vec<Line>,
    pub linewise: bool,
}

#[derive(Clone)]
struct Snap {
    lines: Vec<Rc<Line>>,
    cur: Pos,
    rev: u64,
}

#[derive(Clone, Debug)]
pub struct Dot {
    reg: Option<char>,
    count: Option<usize>,
    keys: Vec<Key>,
}

pub struct Opts {
    pub number: bool,
    pub ignorecase: bool,
    pub smartcase: bool,
    pub autoindent: bool,
    pub expandtab: bool,
    pub hlsearch: bool,
    pub list: bool,
    pub paste: bool,
    pub tabstop: usize,
    pub shiftwidth: usize,
}

pub struct CmdLine {
    pub kind: char,
    pub input: LineInput,
    /// Mode to go back to when the line is finished or cancelled.
    pub ret: Mode,
    hist: Option<usize>,
}

pub enum Action {
    /// Run a shell command with the terminal (empty: an interactive shell).
    Shell(String),
}

struct InsertState {
    kind: Ins,
    count: usize,
    typed: Vec<Key>,
    /// Line that holds only automatic indent so far (removed again on Esc, as vim does).
    ai_line: Option<usize>,
    literal: bool,
    /// Original characters overwritten in replace mode, for Backspace.
    replaced: Vec<Option<char>>,
}

pub struct Editor {
    pub lines: Vec<Rc<Line>>,
    pub cy: usize,
    pub cx: usize,
    /// Wanted display column for j/k; usize::MAX sticks to the end of line.
    pub want: usize,
    pub mode: Mode,
    pub pending: Vec<Key>,
    regs: HashMap<char, Reg>,
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    in_change: bool,
    pub revision: u64,
    pub saved_revision: u64,
    next_revision: u64,
    dot: Option<Dot>,
    recording: Option<Dot>,
    replaying: bool,
    ins: InsertState,
    pub last_search: Option<(String, bool)>,
    pub last_find: Option<(char, char)>,
    pub last_sub: Option<(String, String, String)>,
    pub marks: HashMap<char, Pos>,
    pub anchor: Pos,
    pub last_visual: Option<(Pos, Pos, Mode)>,
    pub opts: Opts,
    pub msg: String,
    pub msg_err: bool,
    pub name: Option<String>,
    pub readonly: bool,
    pub crlf: bool,
    pub final_newline: bool,
    /// The buffer has no lines at all (a new file, or everything deleted).
    pub empty: bool,
    pub top: usize,
    pub left: usize,
    /// Text rows and columns on screen, set by the frontend before each key.
    pub rows: usize,
    pub cols: usize,
    pub cmdline: Option<CmdLine>,
    history: Vec<(char, String)>,
    pub sub: Option<super::ex::SubState>,
    pub quit: bool,
    pub actions: Vec<Action>,
    /// Ask the frontend to clear and repaint everything (Ctrl+L).
    pub redraw: bool,
    pub depth: usize,
}

pub fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 0 blank, 1 word characters, 2 other punctuation (with `big` every non-blank is 1).
pub fn class(c: char, big: bool) -> u8 {
    if is_blank(c) {
        0
    } else if big || is_word(c) {
        1
    } else {
        2
    }
}

pub fn indent_of(line: &[char]) -> Line {
    line.iter().take_while(|c| is_blank(**c)).copied().collect()
}

fn toggle(c: char) -> char {
    let single = |mut it: Box<dyn Iterator<Item = char>>| match (it.next(), it.next()) {
        (Some(a), None) => a,
        _ => c,
    };
    if c.is_lowercase() {
        single(Box::new(c.to_uppercase()))
    } else if c.is_uppercase() {
        single(Box::new(c.to_lowercase()))
    } else {
        c
    }
}

fn case_map(op: Op, c: char) -> char {
    let single = |mut it: Box<dyn Iterator<Item = char>>| match (it.next(), it.next()) {
        (Some(a), None) => a,
        _ => c,
    };
    match op {
        Op::Toggle => toggle(c),
        Op::Lower => single(Box::new(c.to_lowercase())),
        _ => single(Box::new(c.to_uppercase())),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

impl Editor {
    pub fn new() -> Editor {
        Editor {
            lines: vec![Rc::new(Vec::new())],
            cy: 0,
            cx: 0,
            want: 0,
            mode: Mode::Normal,
            pending: Vec::new(),
            regs: HashMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            in_change: false,
            revision: 0,
            saved_revision: 0,
            next_revision: 1,
            dot: None,
            recording: None,
            replaying: false,
            ins: InsertState {
                kind: Ins::Before,
                count: 1,
                typed: Vec::new(),
                ai_line: None,
                literal: false,
                replaced: Vec::new(),
            },
            last_search: None,
            last_find: None,
            last_sub: None,
            marks: HashMap::new(),
            anchor: (0, 0),
            last_visual: None,
            opts: Opts {
                number: false,
                ignorecase: false,
                smartcase: false,
                autoindent: false,
                expandtab: false,
                hlsearch: false,
                list: false,
                paste: false,
                tabstop: 8,
                shiftwidth: 8,
            },
            msg: String::new(),
            msg_err: false,
            name: None,
            readonly: false,
            crlf: false,
            final_newline: true,
            empty: true,
            top: 0,
            left: 0,
            rows: 22,
            cols: 80,
            cmdline: None,
            history: Vec::new(),
            sub: None,
            quit: false,
            actions: Vec::new(),
            redraw: false,
            depth: 0,
        }
    }

    // ───────────── buffer primitives ─────────────

    /// Replace the whole buffer (loading a file). Undo history starts afresh.
    pub fn set_text(&mut self, text: &str) {
        let newlines = text.matches('\n').count();
        self.crlf = newlines > 0 && text.matches("\r\n").count() == newlines;
        self.final_newline = text.is_empty() || text.ends_with('\n');
        let mut lines: Vec<Rc<Line>> = text
            .split('\n')
            .map(|l| {
                let l = if self.crlf { l.strip_suffix('\r').unwrap_or(l) } else { l };
                Rc::new(l.chars().collect())
            })
            .collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        self.empty = lines.is_empty() || text.is_empty();
        if lines.is_empty() {
            lines.push(Rc::new(Vec::new()));
        }
        self.lines = lines;
        self.cy = 0;
        self.cx = 0;
        self.top = 0;
        self.left = 0;
        self.undo.clear();
        self.redo.clear();
        self.in_change = false;
        self.revision = 0;
        self.saved_revision = 0;
        self.next_revision = 1;
        self.marks.clear();
        self.last_visual = None;
    }

    pub fn file_bytes(&self, from: usize, to: usize) -> Vec<u8> {
        let mut out = Vec::new();
        if self.empty && from == 0 {
            return out;
        }
        let eol: &[u8] = if self.crlf { b"\r\n" } else { b"\n" };
        for y in from..=to.min(self.lines.len() - 1) {
            super::file::encode_into(&mut out, &self.lines[y]);
            if y + 1 < self.lines.len() || self.final_newline {
                out.extend_from_slice(eol);
            }
        }
        out
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        super::file::decode(&self.file_bytes(0, self.lines.len() - 1))
    }

    pub fn line(&self, y: usize) -> &Line {
        &self.lines[y]
    }

    pub fn len(&self, y: usize) -> usize {
        self.lines[y].len()
    }

    pub fn nlines(&self) -> usize {
        self.lines.len()
    }

    pub fn last(&self) -> usize {
        self.lines.len() - 1
    }

    /// Mutable access to a line; lines shared with undo snapshots are copied first.
    pub fn line_mut(&mut self, y: usize) -> &mut Line {
        Rc::make_mut(&mut self.lines[y])
    }

    pub fn modified(&self) -> bool {
        self.revision != self.saved_revision
    }

    pub fn first_nonblank(&self, y: usize) -> usize {
        let l = &self.lines[y];
        let i = l.iter().position(|c| !is_blank(*c)).unwrap_or(l.len());
        i.min(l.len().saturating_sub(1))
    }

    pub fn info(&mut self, s: impl Into<String>) {
        self.msg = s.into();
        self.msg_err = false;
    }

    pub fn err(&mut self, s: impl Into<String>) {
        self.msg = s.into();
        self.msg_err = true;
    }

    /// Keep the cursor on a character (normal mode never sits past the end).
    pub fn clamp(&mut self) {
        self.cy = self.cy.min(self.last());
        let len = self.len(self.cy);
        let max = if matches!(self.mode, Mode::Insert | Mode::Replace) {
            len
        } else {
            len.saturating_sub(1)
        };
        self.cx = self.cx.min(max);
    }

    pub fn set_want(&mut self) {
        self.want = super::render::column(&self.lines[self.cy], self.cx, self.opts.tabstop);
    }

    /// Characters between `a` and `b` (exclusive), across lines.
    pub fn extract(&self, a: Pos, b: Pos) -> Vec<Line> {
        if a.0 == b.0 {
            let l = &self.lines[a.0];
            return vec![l[a.1.min(l.len())..b.1.min(l.len())].to_vec()];
        }
        let mut out = vec![self.lines[a.0][a.1.min(self.len(a.0))..].to_vec()];
        out.extend(self.lines[a.0 + 1..b.0].iter().map(|l| l.to_vec()));
        let l = &self.lines[b.0];
        out.push(l[..b.1.min(l.len())].to_vec());
        out
    }

    pub fn delete_range(&mut self, a: Pos, b: Pos) {
        if a.0 == b.0 {
            let l = self.line_mut(a.0);
            let (s, e) = (a.1.min(l.len()), b.1.min(l.len()));
            l.drain(s..e);
            return;
        }
        let tail = {
            let l = &self.lines[b.0];
            l[b.1.min(l.len())..].to_vec()
        };
        let first = self.line_mut(a.0);
        first.truncate(a.1);
        first.extend(tail);
        self.lines.drain(a.0 + 1..=b.0);
    }

    /// Insert charwise text at `at`; returns the position just after it.
    pub fn insert_text(&mut self, at: Pos, text: &[Line]) -> Pos {
        if text.is_empty() {
            return at;
        }
        self.empty = false;
        if text.len() == 1 {
            let l = self.line_mut(at.0);
            let col = at.1.min(l.len());
            l.splice(col..col, text[0].iter().copied());
            return (at.0, col + text[0].len());
        }
        let l = self.line_mut(at.0);
        let col = at.1.min(l.len());
        let tail: Line = l.split_off(col);
        l.extend(text[0].iter().copied());
        let n = text.len();
        let mut last = text[n - 1].clone();
        let end = (at.0 + n - 1, last.len());
        last.extend(tail);
        let mut new: Vec<Rc<Line>> = text[1..n - 1].iter().map(|l| Rc::new(l.clone())).collect();
        new.push(Rc::new(last));
        self.lines.splice(at.0 + 1..at.0 + 1, new);
        end
    }

    pub fn insert_lines(&mut self, at: usize, text: &[Line]) {
        if self.empty {
            // An empty buffer has one placeholder line; real lines replace it.
            self.lines.clear();
            self.empty = false;
            self.lines.extend(text.iter().map(|l| Rc::new(l.clone())));
            if self.lines.is_empty() {
                self.lines.push(Rc::new(Vec::new()));
                self.empty = true;
            }
            return;
        }
        self.lines.splice(at..at, text.iter().map(|l| Rc::new(l.clone())));
    }

    /// Remove lines a..=b, leaving at least one (empty) line.
    pub fn delete_lines(&mut self, a: usize, b: usize) -> Vec<Line> {
        let removed: Vec<Line> = self.lines.drain(a..=b).map(|l| l.to_vec()).collect();
        if self.lines.is_empty() {
            self.lines.push(Rc::new(Vec::new()));
            self.empty = true;
        }
        removed
    }

    // ───────────── undo ─────────────

    /// Call before modifying: the first call of a command saves the state for `u`.
    pub fn begin_change(&mut self) {
        if self.in_change {
            return;
        }
        self.warn_readonly();
        self.in_change = true;
        self.undo.push(Snap {
            lines: self.lines.clone(),
            cur: (self.cy, self.cx),
            rev: self.revision,
        });
        if self.undo.len() > UNDO_LEVELS {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.revision = self.next_revision;
        self.next_revision += 1;
    }

    pub fn end_change(&mut self) {
        self.in_change = false;
    }

    fn restore(&mut self, redo: bool, count: usize) {
        let mut changes = 0;
        let before = self.nlines();
        for _ in 0..count {
            let (from, to) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
            let Some(s) = from.pop() else { break };
            to.push(Snap {
                lines: self.lines.clone(),
                cur: if redo { s.cur } else { (self.cy, self.cx) },
                rev: self.revision,
            });
            self.lines = s.lines;
            self.revision = s.rev;
            if !redo {
                (self.cy, self.cx) = s.cur;
            }
            changes += 1;
        }
        if changes == 0 {
            self.err(if redo { "Already at newest change" } else { "Already at oldest change" });
            return;
        }
        if redo {
            if let Some(s) = self.undo.last() {
                (self.cy, self.cx) = s.cur;
            }
        }
        self.empty = self.nlines() == 1 && self.len(0) == 0 && self.empty;
        self.cy = self.cy.min(self.last());
        self.clamp();
        let after = self.nlines();
        let what = if after > before {
            plural(after - before, "more line", "more lines")
        } else if after < before {
            plural(before - after, "line less", "fewer lines")
        } else {
            plural(changes, "change", "changes")
        };
        let n = self.undo.len();
        self.info(format!("{}; {} #{}", what, if redo { "after" } else { "before" }, n + usize::from(!redo)));
    }

    // ───────────── registers ─────────────

    pub fn set_reg(&mut self, reg: Option<char>, r: Reg, delete: bool) {
        match reg {
            Some('_') => return,
            Some(c) if c.is_ascii_uppercase() => {
                let e = self.regs.entry(c.to_ascii_lowercase()).or_default();
                if e.linewise || r.linewise {
                    let mut text = e.text.clone();
                    text.extend(r.text.iter().cloned());
                    e.text = text;
                    e.linewise = true;
                } else if let Some(last) = e.text.last_mut() {
                    let mut rest = r.text.clone().into_iter();
                    if let Some(first) = rest.next() {
                        last.extend(first);
                    }
                    e.text.extend(rest);
                } else {
                    *e = r.clone();
                }
                let merged = e.clone();
                self.regs.insert('"', merged);
                return;
            }
            Some(c) if c.is_ascii_alphanumeric() => {
                self.regs.insert(c, r.clone());
            }
            _ => {
                if !delete {
                    self.regs.insert('0', r.clone());
                } else if r.linewise || r.text.len() > 1 {
                    for i in (1..9).rev() {
                        let from = char::from(b'0' + i);
                        if let Some(v) = self.regs.get(&from).cloned() {
                            self.regs.insert(char::from(b'1' + i), v);
                        }
                    }
                    self.regs.insert('1', r.clone());
                } else {
                    self.regs.insert('-', r.clone());
                }
            }
        }
        self.regs.insert('"', r);
    }

    pub fn get_reg(&self, reg: Option<char>) -> Option<Reg> {
        let c = match reg {
            None | Some('+') | Some('*') => '"',
            Some(c) => c.to_ascii_lowercase(),
        };
        self.regs.get(&c).cloned()
    }

    // ───────────── key dispatch ─────────────

    pub fn key(&mut self, k: Key) {
        // Over a slow link Esc and the next key can arrive together and be read as Alt+key.
        if let Key::Alt(c) = k {
            self.key(Key::Esc);
            self.key(Key::Char(c));
            return;
        }
        if k == Key::AltEnter {
            self.key(Key::Esc);
            self.key(Key::Enter);
            return;
        }
        match self.mode {
            Mode::Normal | Mode::Visual | Mode::VisualLine => self.normal_key(k),
            Mode::Insert | Mode::Replace => self.insert_key(k),
            Mode::CmdLine => self.cmdline_key(k),
            Mode::Confirm => self.confirm_key(k),
        }
    }

    pub fn feed(&mut self, keys: &[Key]) {
        for &k in keys {
            self.key(k);
        }
    }

    fn visual(&self) -> bool {
        matches!(self.mode, Mode::Visual | Mode::VisualLine)
    }

    fn normal_key(&mut self, k: Key) {
        if self.pending.is_empty() && !self.visual() && !matches!(k, Key::Char(':')) {
            // A new command clears old errors, like vim redrawing the message line.
            if self.msg_err {
                self.msg.clear();
            }
        }
        self.pending.push(k);
        self.dispatch();
    }

    fn dispatch(&mut self) {
        match parse(&self.pending, self.visual()) {
            Parse::More => {}
            Parse::Bad => self.pending.clear(),
            Parse::Pattern(fwd) => self.open_cmdline(if fwd { '/' } else { '?' }, ""),
            Parse::Done(cmd) => {
                self.pending.clear();
                if cmd.is_change() && !self.replaying {
                    self.recording = Some(Dot {
                        reg: cmd.reg,
                        count: cmd.count,
                        keys: cmd.keys.clone(),
                    });
                }
                self.exec(cmd);
                if matches!(self.mode, Mode::Normal | Mode::Visual | Mode::VisualLine) {
                    self.end_change();
                    if let Some(r) = self.recording.take() {
                        self.dot = Some(r);
                    }
                    self.clamp();
                }
            }
        }
    }

    pub fn open_cmdline(&mut self, kind: char, initial: &str) {
        let ret = if self.mode == Mode::CmdLine { Mode::Normal } else { self.mode };
        self.cmdline = Some(CmdLine {
            kind,
            input: LineInput::new(initial),
            ret,
            hist: None,
        });
        self.mode = Mode::CmdLine;
        self.msg.clear();
    }

    fn cmdline_key(&mut self, k: Key) {
        let Some(cl) = self.cmdline.as_mut() else {
            self.mode = Mode::Normal;
            return;
        };
        match k {
            Key::Esc | Key::Ctrl('c') => {
                let ret = cl.ret;
                self.cmdline = None;
                self.pending.clear();
                self.mode = ret;
            }
            Key::Backspace | Key::Ctrl('h') if cl.input.buf.is_empty() => {
                let ret = cl.ret;
                self.cmdline = None;
                self.pending.clear();
                self.mode = ret;
            }
            Key::Up | Key::Down => {
                let kind = cl.kind;
                let same: Vec<&String> =
                    self.history.iter().filter(|h| (h.0 == ':') == (kind == ':')).map(|h| &h.1).collect();
                if same.is_empty() {
                    return;
                }
                let idx = match (cl.hist, k) {
                    (None, Key::Up) => Some(same.len() - 1),
                    (Some(i), Key::Up) => Some(i.saturating_sub(1)),
                    (Some(i), _) if i + 1 < same.len() => Some(i + 1),
                    _ => None,
                };
                cl.hist = idx;
                cl.input = LineInput::new(idx.map(|i| same[i].as_str()).unwrap_or(""));
            }
            Key::Enter => {
                let Some(cl) = self.cmdline.take() else { return };
                let text = cl.input.text();
                if !text.is_empty() {
                    self.history.retain(|h| !(h.0 == cl.kind && h.1 == text));
                    self.history.push((cl.kind, text.clone()));
                    if self.history.len() > 100 {
                        self.history.remove(0);
                    }
                }
                self.mode = cl.ret;
                if cl.kind == ':' {
                    if self.visual() {
                        self.leave_visual();
                    }
                    self.mode = Mode::Normal;
                    self.ex(&text);
                    if self.mode == Mode::Normal {
                        self.end_change();
                        self.clamp();
                    }
                } else {
                    self.pending.extend(text.chars().map(Key::Char));
                    self.pending.push(Key::Enter);
                    self.dispatch();
                }
            }
            k => {
                cl.input.handle(k);
            }
        }
    }

    // ───────────── command execution ─────────────

    fn exec(&mut self, cmd: Cmd) {
        let count = cmd.count;
        let n = count.unwrap_or(1);
        match (cmd.op, cmd.act) {
            (None, Act::Motion(m)) => self.move_cursor(&m, count),
            (Some(op), Act::Motion(m)) => {
                let start = (self.cy, self.cx);
                // `cw` on a word changes only to the end of the word, like `ce`.
                let on_word = self.line(self.cy).get(self.cx).is_some_and(|c| !is_blank(*c));
                let target = match (op, &m) {
                    (Op::Change, Motion::WordFwd(big)) if on_word => self.cw_end(n, *big),
                    _ => self.motion(&m, count, true),
                };
                let Some((t, kind)) = target else {
                    return;
                };
                self.operate_motion(op, cmd.reg, start, t, kind, &m);
            }
            (Some(op), Act::Line) => {
                let a = self.cy;
                let b = (a + n - 1).min(self.last());
                self.operate(op, cmd.reg, (a, 0), (b, self.len(b)), true, 1);
            }
            (Some(op), Act::Object(inner, c)) => {
                if let Some((a, b, kind)) = self.text_object(inner, c, n) {
                    let lw = kind == Kind::Linewise;
                    let b = if kind == Kind::Inclusive { (b.0, b.1 + 1) } else { b };
                    let (a, b) = if lw { ((a.0, 0), (b.0, self.len(b.0))) } else { (a, b) };
                    self.operate(op, cmd.reg, a, b, lw, 1);
                }
            }
            (None, Act::Object(inner, c)) => {
                // Visual mode: select the object.
                if let Some((a, b, kind)) = self.text_object(inner, c, n) {
                    if kind == Kind::Linewise && self.mode == Mode::Visual {
                        self.mode = Mode::VisualLine;
                    }
                    let b = if kind == Kind::Exclusive && b.1 > 0 { (b.0, b.1 - 1) } else { b };
                    let a = if self.anchor < (self.cy, self.cx) && self.anchor != (self.cy, self.cx) {
                        self.anchor.min(a)
                    } else {
                        a
                    };
                    self.anchor = a;
                    (self.cy, self.cx) = b;
                }
            }
            (Some(op), act @ (Act::Visual | Act::VisualLine)) => {
                let (a, b, lw) = self.visual_range(act == Act::VisualLine);
                self.leave_visual();
                let times = if matches!(op, Op::Indent | Op::Outdent) { n } else { 1 };
                self.operate(op, cmd.reg, a, b, lw, times);
            }
            (None, Act::Simple(s)) => self.simple(s, cmd.reg, count),
            _ => {}
        }
    }

    /// End of `cw`: the end of the word (or count words), never the blanks after it.
    fn cw_end(&mut self, n: usize, big: bool) -> Option<(Pos, Kind)> {
        let mut p = (self.cy, self.cx);
        for i in 0..n {
            // On the last char of a word `e` would jump to the next word; stay instead.
            let l = self.line(p.0);
            let at_end = p.1 + 1 >= l.len() || class(l[p.1 + 1], big) != class(l[p.1], big);
            if i == 0 && at_end && !is_blank(l[p.1]) {
                continue;
            }
            p = self.word_end(p, big);
        }
        Some((p, Kind::Inclusive))
    }

    fn move_cursor(&mut self, m: &Motion, count: Option<usize>) {
        let Some((p, _)) = self.motion(m, count, false) else {
            return;
        };
        (self.cy, self.cx) = p;
        if self.cy > self.last() {
            self.cy = self.last();
        }
        if !matches!(m, Motion::Up | Motion::Down) {
            if matches!(m, Motion::LineEnd) {
                self.want = usize::MAX;
            } else {
                self.clamp();
                self.set_want();
            }
        }
    }

    /// Apply an operator over a motion, with vim's rules for exclusive motions.
    fn operate_motion(&mut self, op: Op, reg: Option<char>, start: Pos, t: Pos, kind: Kind, m: &Motion) {
        let (mut a, mut b) = if t < start { (t, start) } else { (start, t) };
        let mut linewise = kind == Kind::Linewise;
        if kind == Kind::Inclusive {
            b.1 += 1;
        }
        if kind == Kind::Exclusive && b.0 > a.0 && b.1 == 0 && !matches!(m, Motion::Search(..) | Motion::SearchNext(_)) {
            // An exclusive motion ending in column 0 stops at the end of the line before;
            // if it also started before the text of its line, it works on whole lines.
            b = (b.0 - 1, self.len(b.0 - 1));
            if a.1 <= self.line(a.0).iter().position(|c| !is_blank(*c)).unwrap_or(0) {
                linewise = true;
            }
        }
        if linewise {
            a.1 = 0;
            b.1 = self.len(b.0);
        }
        if !linewise && a == b && op != Op::Change {
            return;
        }
        self.operate(op, reg, a, b, linewise, 1);
        if op == Op::Yank && !linewise {
            (self.cy, self.cx) = a;
        }
    }

    /// The visual selection as (start, exclusive end, linewise).
    fn visual_range(&self, force_lines: bool) -> (Pos, Pos, bool) {
        let cur = (self.cy, self.cx);
        let (a, b) = if self.anchor <= cur { (self.anchor, cur) } else { (cur, self.anchor) };
        if self.mode == Mode::VisualLine || force_lines {
            return ((a.0, 0), (b.0, self.len(b.0)), true);
        }
        let mut b = (b.0, b.1 + 1);
        if b.1 > self.len(b.0) {
            // The selection includes the end of the line: take the line break too.
            b = if b.0 < self.last() { (b.0 + 1, 0) } else { (b.0, self.len(b.0)) };
        }
        (a, b, false)
    }

    pub fn leave_visual(&mut self) {
        if !self.visual() {
            return;
        }
        let cur = (self.cy, self.cx);
        let (a, b) = if self.anchor <= cur { (self.anchor, cur) } else { (cur, self.anchor) };
        self.marks.insert('<', a);
        self.marks.insert('>', b);
        self.last_visual = Some((self.anchor, cur, self.mode));
        self.mode = Mode::Normal;
    }

    /// Apply `op` to a range: `b` is exclusive; for linewise ranges only the lines matter.
    pub fn operate(&mut self, op: Op, reg: Option<char>, a: Pos, b: Pos, linewise: bool, times: usize) {
        let lines = b.0 - a.0 + 1;
        match op {
            Op::Yank => {
                let r = if linewise {
                    Reg { text: (a.0..=b.0).map(|y| self.line(y).to_vec()).collect(), linewise: true }
                } else {
                    Reg { text: self.extract(a, b), linewise: false }
                };
                let n = r.text.len();
                self.set_reg(reg, r, false);
                if linewise {
                    self.cy = a.0;
                } else {
                    (self.cy, self.cx) = a;
                }
                if n > REPORT {
                    self.info(format!("{} lines yanked", n));
                }
            }
            Op::Delete | Op::Change => {
                self.begin_change();
                if linewise {
                    let indent = if op == Op::Change && self.autoindent() { indent_of(self.line(a.0)) } else { Vec::new() };
                    let removed = self.delete_lines(a.0, b.0);
                    self.set_reg(reg, Reg { text: removed, linewise: true }, true);
                    if op == Op::Change {
                        let was_empty = self.empty;
                        if was_empty {
                            self.lines[0] = Rc::new(indent.clone());
                        } else {
                            self.lines.insert(a.0, Rc::new(indent.clone()));
                        }
                        self.empty = false;
                        self.cy = a.0;
                        self.cx = indent.len();
                        self.start_insert_mode(Ins::Before, 1);
                    } else {
                        self.cy = a.0.min(self.last());
                        self.cx = self.first_nonblank(self.cy);
                        if lines > REPORT {
                            self.info(format!("{} fewer lines", lines));
                        }
                        if self.empty {
                            self.info("--No lines in buffer--");
                        }
                    }
                } else {
                    let text = self.extract(a, b);
                    self.delete_range(a, b);
                    self.set_reg(reg, Reg { text, linewise: false }, true);
                    (self.cy, self.cx) = a;
                    if op == Op::Change {
                        self.start_insert_mode(Ins::Before, 1);
                    } else if lines > REPORT + 1 {
                        self.info(format!("{} fewer lines", lines - 1));
                    }
                }
            }
            Op::Indent | Op::Outdent => {
                self.begin_change();
                for y in a.0..=b.0 {
                    self.shift_line(y, op == Op::Indent, times);
                }
                self.cy = a.0;
                self.cx = self.first_nonblank(a.0);
                if lines > REPORT {
                    let dir = if op == Op::Indent { '>' } else { '<' };
                    self.info(format!("{} lines {}ed {}", lines, dir, plural(times, "time", "times")));
                }
            }
            Op::Toggle | Op::Lower | Op::Upper => {
                self.begin_change();
                for y in a.0..=b.0 {
                    let len = self.len(y);
                    let s = if y == a.0 && !linewise { a.1 } else { 0 };
                    let e = if y == b.0 && !linewise { b.1.min(len) } else { len };
                    let l = self.line_mut(y);
                    for c in &mut l[s..e] {
                        *c = case_map(op, *c);
                    }
                }
                if linewise {
                    self.cy = a.0;
                } else {
                    (self.cy, self.cx) = a;
                }
                if lines > REPORT {
                    self.info(format!("{} lines changed", lines));
                }
            }
        }
    }

    /// Like vim, editing a read-only file is allowed but warned about on the first change.
    fn warn_readonly(&mut self) {
        if self.readonly && !self.modified() && self.undo.is_empty() && !self.replaying {
            self.err("W10: Warning: Changing a readonly file");
        }
    }

    fn autoindent(&self) -> bool {
        self.opts.autoindent && !self.opts.paste
    }

    fn shift_line(&mut self, y: usize, right: bool, times: usize) {
        let l = self.line(y);
        if l.is_empty() {
            return;
        }
        let ts = self.opts.tabstop.max(1);
        let sw = if self.opts.shiftwidth == 0 { ts } else { self.opts.shiftwidth };
        let ind = indent_of(l);
        let width = ind.iter().fold(0, |w, &c| if c == '\t' { w + ts - w % ts } else { w + 1 });
        let new = if right {
            width + sw * times
        } else {
            // Round down to a multiple of the shift width, like vim's shiftround-less `<<`.
            width.saturating_sub(sw * times)
        };
        let mut indent: Line = Vec::new();
        if self.opts.expandtab {
            indent.resize(new, ' ');
        } else {
            indent.resize(new / ts, '\t');
            indent.extend(std::iter::repeat_n(' ', new % ts));
        }
        let rest: Line = l[ind.len()..].to_vec();
        indent.extend(rest);
        *self.line_mut(y) = indent;
    }

    // ───────────── simple commands ─────────────

    fn simple(&mut self, s: Simple, reg: Option<char>, count: Option<usize>) {
        let n = count.unwrap_or(1);
        match s {
            Simple::Insert(kind) => {
                if self.visual() {
                    return;
                }
                self.start_insert(kind, n);
            }
            Simple::Put(before) => self.put(reg, before, n),
            Simple::Join(spaces) => {
                if self.visual() {
                    let (a, b, _) = self.visual_range(true);
                    self.leave_visual();
                    self.cy = a.0;
                    self.join(b.0 - a.0 + 1, spaces);
                } else {
                    self.join(n.max(2), spaces);
                }
            }
            Simple::Replace(c) => self.replace_char(c, n),
            Simple::ReplaceMode => {
                self.start_insert_mode(Ins::Before, n);
                self.mode = Mode::Replace;
            }
            Simple::Tilde => {
                let len = self.len(self.cy);
                if len == 0 {
                    return;
                }
                self.begin_change();
                let (cx, cy) = (self.cx, self.cy);
                let e = (cx + n).min(len);
                for c in &mut self.line_mut(cy)[cx..e] {
                    *c = toggle(*c);
                }
                self.cx = e.min(len - 1);
                self.set_want();
            }
            Simple::Undo => {
                if self.visual() {
                    return;
                }
                self.restore(false, n);
            }
            Simple::Redo => self.restore(true, n),
            Simple::Dot => self.repeat_dot(count),
            Simple::Visual(lines) => {
                let want = if lines { Mode::VisualLine } else { Mode::Visual };
                if self.mode == want {
                    self.leave_visual();
                } else {
                    if !self.visual() {
                        self.anchor = (self.cy, self.cx);
                    }
                    self.mode = want;
                    self.msg.clear();
                }
            }
            Simple::SwapEnds => {
                let cur = (self.cy, self.cx);
                (self.cy, self.cx) = self.anchor;
                self.anchor = cur;
            }
            Simple::Reselect => {
                if let Some((a, c, m)) = self.last_visual {
                    self.anchor = (a.0.min(self.last()), a.1);
                    (self.cy, self.cx) = (c.0.min(self.last()), c.1);
                    self.mode = m;
                }
            }
            Simple::Colon => {
                let init = if self.visual() {
                    "'<,'>".to_string()
                } else if n > 1 {
                    format!(".,.+{}", n - 1)
                } else {
                    String::new()
                };
                self.leave_visual();
                self.open_cmdline(':', &init);
            }
            Simple::Scroll(sc) => self.scroll(sc, count),
            Simple::Z(c) => {
                let rows = self.rows.max(1);
                self.top = match c {
                    't' | '\n' => self.cy,
                    'z' | '.' => self.cy.saturating_sub(rows / 2),
                    _ => (self.cy + 1).saturating_sub(rows),
                };
                if matches!(c, '\n' | '.' | '-') {
                    self.cx = self.first_nonblank(self.cy);
                }
            }
            Simple::WriteQuit => self.ex("x"),
            Simple::ForceQuit => self.ex("q!"),
            Simple::SetMark(c) => {
                self.marks.insert(c, (self.cy, self.cx));
            }
            Simple::FileInfo => self.file_info(),
            Simple::Redraw => self.redraw = true,
            Simple::Interrupt => {
                if self.visual() {
                    self.leave_visual();
                } else {
                    self.info("Type  :q!  and press <Enter> to abandon all changes and exit vi");
                }
            }
            Simple::Escape => {
                if self.visual() {
                    self.leave_visual();
                }
            }
            Simple::RepeatSubst => self.ex("s"),
        }
    }

    pub fn file_info(&mut self) {
        let name = self.name.clone().unwrap_or_else(|| "[No Name]".into());
        let n = if self.empty { 0 } else { self.nlines() };
        let pct = ((self.cy + 1) * 100).checked_div(n).unwrap_or(0);
        let mut flags = String::new();
        if self.modified() {
            flags.push_str(" [Modified]");
        }
        if self.readonly {
            flags.push_str(" [readonly]");
        }
        self.info(format!("\"{}\"{} {} --{}%--", name, flags, plural(n, "line", "lines"), pct));
    }

    fn scroll(&mut self, sc: Scroll, count: Option<usize>) {
        let rows = self.rows.max(1);
        let last = self.last();
        match sc {
            Scroll::PageDown => {
                for _ in 0..count.unwrap_or(1) {
                    if self.top >= last {
                        break;
                    }
                    self.top = (self.top + rows.saturating_sub(2).max(1)).min(last);
                }
                if self.cy < self.top {
                    self.cy = self.top;
                    self.cx = self.first_nonblank(self.cy);
                }
            }
            Scroll::PageUp => {
                for _ in 0..count.unwrap_or(1) {
                    self.top = self.top.saturating_sub(rows.saturating_sub(2).max(1));
                }
                if self.cy >= self.top + rows {
                    self.cy = self.top + rows - 1;
                    self.cx = self.first_nonblank(self.cy);
                }
            }
            Scroll::HalfDown | Scroll::HalfUp => {
                let amount = count.unwrap_or((rows / 2).max(1));
                if sc == Scroll::HalfDown {
                    if self.cy == last {
                        return;
                    }
                    let max_top = (last + 1).saturating_sub(rows);
                    self.top = (self.top + amount).min(max_top.max(self.top));
                    self.cy = (self.cy + amount).min(last);
                } else {
                    if self.cy == 0 {
                        return;
                    }
                    self.top = self.top.saturating_sub(amount);
                    self.cy = self.cy.saturating_sub(amount);
                }
                self.cx = self.first_nonblank(self.cy);
            }
            Scroll::LineDown => {
                self.top = (self.top + count.unwrap_or(1)).min(last);
                self.cy = self.cy.max(self.top);
            }
            Scroll::LineUp => {
                self.top = self.top.saturating_sub(count.unwrap_or(1));
                self.cy = self.cy.min(self.top + rows - 1);
            }
        }
    }

    fn put(&mut self, reg: Option<char>, before: bool, count: usize) {
        let Some(r) = self.get_reg(reg) else {
            self.err(format!("E353: Nothing in register {}", reg.unwrap_or('"')));
            return;
        };
        self.begin_change();
        if self.visual() {
            // Replace the selection with the register (the register itself is kept).
            let (a, b, lw) = self.visual_range(false);
            self.leave_visual();
            let removed = if lw {
                Reg { text: self.delete_lines(a.0, b.0), linewise: true }
            } else {
                let t = self.extract(a, b);
                self.delete_range(a, b);
                Reg { text: t, linewise: false }
            };
            (self.cy, self.cx) = a;
            if lw && !r.linewise {
                let was_empty = self.empty;
                if was_empty {
                    self.lines[0] = Rc::new(Vec::new());
                } else {
                    self.lines.insert(a.0, Rc::new(Vec::new()));
                }
                self.cx = 0;
                self.insert_text((a.0, 0), &r.text);
            } else if lw {
                let at = if self.empty { 0 } else { a.0 };
                self.insert_lines(at, &r.text);
                self.cx = self.first_nonblank(self.cy);
            } else if r.linewise {
                self.insert_text(a, &[Vec::new(), Vec::new()]);
                self.insert_lines(a.0 + 1, &r.text);
                self.cy = a.0 + 1;
                self.cx = self.first_nonblank(self.cy);
            } else {
                let end = self.insert_text(a, &r.text);
                (self.cy, self.cx) = (end.0, end.1.saturating_sub(1));
            }
            self.set_reg(None, removed, true);
            self.regs.insert('"', r);
            return;
        }
        if r.linewise {
            let mut text = Vec::new();
            for _ in 0..count {
                text.extend(r.text.iter().cloned());
            }
            let at = if self.empty || before { self.cy } else { self.cy + 1 };
            self.insert_lines(at, &text);
            self.cy = at.min(self.last());
            self.cx = self.first_nonblank(self.cy);
            if text.len() > REPORT {
                self.info(format!("{} more lines", text.len()));
            }
            return;
        }
        let mut text: Vec<Line> = vec![Vec::new()];
        for _ in 0..count {
            for (i, l) in r.text.iter().enumerate() {
                if i > 0 {
                    text.push(Vec::new());
                }
                text.last_mut().unwrap().extend(l.iter().copied());
            }
        }
        let len = self.len(self.cy);
        let col = if before || len == 0 { self.cx } else { (self.cx + 1).min(len) };
        let end = self.insert_text((self.cy, col), &text);
        if text.len() == 1 {
            self.cx = end.1.saturating_sub(1);
        } else {
            self.cx = col;
        }
        self.set_want();
    }

    pub fn join(&mut self, lines: usize, spaces: bool) {
        if self.cy >= self.last() {
            return;
        }
        self.begin_change();
        let mut col = self.cx;
        for _ in 0..lines.saturating_sub(1) {
            if self.cy >= self.last() {
                break;
            }
            let next = self.lines.remove(self.cy + 1).to_vec();
            let cy = self.cy;
            let cur = self.line_mut(cy);
            if spaces {
                let next: Line = next.into_iter().skip_while(|c| is_blank(*c)).collect();
                col = cur.len();
                let ends_blank = cur.last().is_some_and(|c| is_blank(*c));
                if !cur.is_empty() && !next.is_empty() && !ends_blank && next[0] != ')' {
                    cur.push(' ');
                }
                cur.extend(next);
            } else {
                col = cur.len();
                cur.extend(next);
            }
        }
        self.cx = col;
        self.clamp();
        self.set_want();
    }

    fn replace_char(&mut self, c: char, n: usize) {
        if self.visual() {
            let (a, b, lw) = self.visual_range(false);
            self.leave_visual();
            self.begin_change();
            for y in a.0..=b.0.min(self.last()) {
                let len = self.len(y);
                let s = if y == a.0 && !lw { a.1 } else { 0 };
                let e = if y == b.0 && !lw { b.1.min(len) } else { len };
                for ch in &mut self.line_mut(y)[s..e] {
                    *ch = c;
                }
            }
            (self.cy, self.cx) = a;
            return;
        }
        let len = self.len(self.cy);
        if self.cx + n > len {
            return;
        }
        self.begin_change();
        let (cy, cx) = (self.cy, self.cx);
        if c == '\n' {
            self.delete_range((cy, cx), (cy, cx + n));
            self.insert_text((cy, cx), &[Vec::new(), Vec::new()]);
            self.cy += 1;
            self.cx = 0;
            return;
        }
        for ch in &mut self.line_mut(cy)[cx..cx + n] {
            *ch = c;
        }
        self.cx = cx + n - 1;
    }

    fn repeat_dot(&mut self, count: Option<usize>) {
        let Some(mut d) = self.dot.clone() else {
            return;
        };
        if count.is_some() {
            d.count = count;
            self.dot = Some(d.clone());
        }
        let mut keys = Vec::new();
        if let Some(r) = d.reg {
            keys.push(Key::Char('"'));
            keys.push(Key::Char(r));
        }
        if let Some(n) = d.count {
            keys.extend(n.to_string().chars().map(Key::Char));
        }
        keys.extend(d.keys.iter().copied());
        let was = self.replaying;
        self.replaying = true;
        self.feed(&keys);
        // A replayed insert that was cut short must not leave us in insert mode.
        if matches!(self.mode, Mode::Insert | Mode::Replace) {
            self.key(Key::Esc);
        }
        self.replaying = was;
    }

    // ───────────── insert and replace mode ─────────────

    fn start_insert(&mut self, kind: Ins, count: usize) {
        let len = self.len(self.cy);
        match kind {
            Ins::Before => {}
            Ins::After => self.cx = (self.cx + 1).min(len),
            Ins::LineStart => self.cx = self.line(self.cy).iter().position(|c| !is_blank(*c)).unwrap_or(len),
            Ins::LineEnd => self.cx = len,
            Ins::Below | Ins::Above => {
                self.begin_change();
                self.open_line(kind == Ins::Below);
            }
        }
        self.start_insert_mode(kind, count);
    }

    fn start_insert_mode(&mut self, kind: Ins, count: usize) {
        self.mode = Mode::Insert;
        let ai = if matches!(kind, Ins::Below | Ins::Above) && !self.line(self.cy).is_empty() {
            Some(self.cy)
        } else {
            None
        };
        self.ins = InsertState { kind, count, typed: Vec::new(), ai_line: ai, literal: false, replaced: Vec::new() };
        if !self.msg_err {
            self.msg.clear();
        }
    }

    fn open_line(&mut self, below: bool) {
        let indent = if self.autoindent() { indent_of(self.line(self.cy)) } else { Vec::new() };
        if self.empty {
            self.empty = false;
        } else {
            let at = if below { self.cy + 1 } else { self.cy };
            self.lines.insert(at, Rc::new(Vec::new()));
            self.cy = at;
        }
        self.cx = indent.len();
        *self.line_mut(self.cy) = indent;
    }

    fn insert_key(&mut self, k: Key) {
        if k == Key::Esc || k == Key::Ctrl('c') {
            self.finish_insert();
            return;
        }
        if !self.replaying {
            if let Some(r) = &mut self.recording {
                r.keys.push(k);
            }
        }
        self.ins.typed.push(k);
        self.insert_one(k);
    }

    fn finish_insert(&mut self) {
        if !self.replaying {
            if let Some(r) = &mut self.recording {
                r.keys.push(Key::Esc);
            }
        }
        let typed = std::mem::take(&mut self.ins.typed);
        let count = self.ins.count;
        if self.mode == Mode::Insert && count > 1 && !typed.is_empty() {
            for _ in 1..count {
                if matches!(self.ins.kind, Ins::Below | Ins::Above) {
                    self.open_line(true);
                }
                for &k in &typed {
                    self.insert_one(k);
                }
            }
        }
        // A line that only got automatic indent loses it again.
        if let Some(y) = self.ins.ai_line.take() {
            if y == self.cy && y < self.nlines() && self.line(y).iter().all(|c| is_blank(*c)) && !self.line(y).is_empty() {
                self.line_mut(y).clear();
                self.cx = 0;
            }
        }
        self.mode = Mode::Normal;
        self.cx = self.cx.saturating_sub(1);
        self.clamp();
        self.set_want();
        self.end_change();
        if let Some(r) = self.recording.take() {
            self.dot = Some(r);
        }
    }

    fn insert_one(&mut self, k: Key) {
        if self.ins.literal {
            self.ins.literal = false;
            let c = match k {
                Key::Char(c) => Some(c),
                Key::Ctrl(c) => char::from_u32(c as u32 - 'a' as u32 + 1),
                Key::Tab => Some('\t'),
                Key::Enter => Some('\r'),
                Key::Esc => Some('\x1b'),
                _ => None,
            };
            if let Some(c) = c {
                self.type_char(c);
            }
            return;
        }
        let replace = self.mode == Mode::Replace;
        match k {
            Key::Char(c) => self.type_char(c),
            Key::Tab => {
                if self.opts.expandtab {
                    let ts = self.opts.tabstop.max(1);
                    let col = super::render::column(self.line(self.cy), self.cx, ts);
                    for _ in 0..ts - col % ts {
                        self.type_char(' ');
                    }
                } else {
                    self.type_char('\t');
                }
            }
            Key::Ctrl('v') | Key::Ctrl('q') => self.ins.literal = true,
            Key::Enter | Key::Ctrl('j') | Key::Ctrl('m') => {
                self.begin_change();
                let indent = if self.autoindent() { indent_of(self.line(self.cy)) } else { Vec::new() };
                let (cy, cx) = (self.cy, self.cx);
                let mut tail = self.line_mut(cy).split_off(cx);
                if !indent.is_empty() {
                    // The automatic indent replaces blanks the split carried over.
                    let lead = tail.iter().take_while(|c| is_blank(**c)).count();
                    tail.drain(..lead);
                }
                let mut new = indent.clone();
                new.extend(tail);
                self.lines.insert(cy + 1, Rc::new(new));
                self.empty = false;
                self.cy += 1;
                self.cx = indent.len();
                self.ins.ai_line = if indent.is_empty() { None } else { Some(self.cy) };
                self.ins.replaced.clear();
            }
            Key::Backspace | Key::Ctrl('h') => {
                if replace {
                    if self.cx == 0 {
                        return;
                    }
                    match self.ins.replaced.pop() {
                        Some(Some(old)) => {
                            self.cx -= 1;
                            let (cy, cx) = (self.cy, self.cx);
                            self.line_mut(cy)[cx] = old;
                        }
                        Some(None) => {
                            self.cx -= 1;
                            let (cy, cx) = (self.cy, self.cx);
                            self.line_mut(cy).remove(cx);
                        }
                        None => self.cx -= 1,
                    }
                    return;
                }
                if self.cx > 0 {
                    self.begin_change();
                    self.cx -= 1;
                    let (cy, cx) = (self.cy, self.cx);
                    self.line_mut(cy).remove(cx);
                } else if self.cy > 0 {
                    self.begin_change();
                    let line = self.lines.remove(self.cy).to_vec();
                    self.cy -= 1;
                    let cy = self.cy;
                    self.cx = self.len(cy);
                    self.line_mut(cy).extend(line);
                }
            }
            Key::Delete => {
                self.begin_change();
                let (cy, cx) = (self.cy, self.cx);
                if cx < self.len(cy) {
                    self.line_mut(cy).remove(cx);
                } else if cy < self.last() {
                    let next = self.lines.remove(cy + 1).to_vec();
                    self.line_mut(cy).extend(next);
                }
            }
            Key::Ctrl('w') => {
                if self.cx == 0 {
                    return self.insert_one(Key::Backspace);
                }
                self.begin_change();
                let l = self.line(self.cy);
                let mut i = self.cx;
                while i > 0 && is_blank(l[i - 1]) {
                    i -= 1;
                }
                if i > 0 {
                    let c = class(l[i - 1], false);
                    while i > 0 && class(l[i - 1], false) == c {
                        i -= 1;
                    }
                }
                let (cy, cx) = (self.cy, self.cx);
                self.line_mut(cy).drain(i..cx);
                self.cx = i;
            }
            Key::Ctrl('u') => {
                if self.cx == 0 {
                    return;
                }
                self.begin_change();
                let (cy, cx) = (self.cy, self.cx);
                self.line_mut(cy).drain(..cx);
                self.cx = 0;
            }
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End | Key::PageUp | Key::PageDown => {
                match k {
                    Key::Left => self.cx = self.cx.saturating_sub(1),
                    Key::Right => self.cx = (self.cx + 1).min(self.len(self.cy)),
                    Key::Up | Key::PageUp => {
                        let step = if k == Key::Up { 1 } else { self.rows.max(2) - 1 };
                        self.cy = self.cy.saturating_sub(step);
                        self.cx = super::render::index_at(self.line(self.cy), self.want, self.opts.tabstop);
                    }
                    Key::Down | Key::PageDown => {
                        let step = if k == Key::Down { 1 } else { self.rows.max(2) - 1 };
                        self.cy = (self.cy + step).min(self.last());
                        self.cx = super::render::index_at(self.line(self.cy), self.want, self.opts.tabstop);
                    }
                    Key::Home => self.cx = 0,
                    _ => self.cx = self.len(self.cy),
                }
                self.cx = self.cx.min(self.len(self.cy));
                if !matches!(k, Key::Up | Key::Down | Key::PageUp | Key::PageDown) {
                    self.set_want();
                }
                // Moving starts a new insert: `.` and counts only use what is typed after.
                self.ins.typed.clear();
                self.ins.count = 1;
                self.ins.ai_line = None;
                self.ins.replaced.clear();
                if !self.replaying {
                    if let Some(r) = &mut self.recording {
                        r.count = None;
                        r.reg = None;
                        r.keys = vec![Key::Char(if replace { 'R' } else { 'i' })];
                    }
                }
            }
            _ => {}
        }
    }

    fn type_char(&mut self, c: char) {
        self.begin_change();
        self.empty = false;
        let (cy, cx) = (self.cy, self.cx);
        if self.mode == Mode::Replace {
            let l = self.line_mut(cy);
            if cx < l.len() {
                let old = l[cx];
                l[cx] = c;
                self.ins.replaced.push(Some(old));
            } else {
                l.push(c);
                self.ins.replaced.push(None);
            }
        } else {
            self.line_mut(cy).insert(cx, c);
        }
        self.cx += 1;
        self.ins.ai_line = None;
        self.set_want();
    }

    // ───────────── :s confirm prompt ─────────────

    fn confirm_key(&mut self, k: Key) {
        let answer = match k {
            Key::Char(c) => c,
            Key::Esc | Key::Ctrl('c') => 'q',
            _ => return,
        };
        self.sub_answer(answer);
    }
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}
