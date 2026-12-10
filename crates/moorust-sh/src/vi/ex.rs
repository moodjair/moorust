//! Ex (`:`) commands: ranges, writing and quitting, :set, :s, :g, filters.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::rc::Rc;

use super::editor::{Editor, Line, Mode};
use super::file;
use super::parse::Op;
use crate::regex::Regex;
use crate::term::Key;

/// A running `:s`, kept between keys when it asks for confirmation.
pub struct SubState {
    re: Regex,
    rep: Vec<char>,
    pat: String,
    global: bool,
    confirm: bool,
    count_only: bool,
    line: usize,
    end: usize,
    col: usize,
    prev_end: Option<usize>,
    count: usize,
    lines: usize,
    last_changed: Option<usize>,
    pub current: Option<(usize, usize, usize)>,
    all: bool,
    pub rep_text: String,
}

fn abbrev(name: &str, full: &str, min: usize) -> bool {
    name.len() >= min && full.starts_with(name)
}

pub fn shell() -> String {
    std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())
}

/// Run `cmd` with `input` on stdin; stdout then stderr come back, as vim's filters do.
pub fn run_pipe(cmd: &str, input: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut child = Command::new(shell())
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("E282: Cannot run {}: {}", shell(), e))?;
    let mut stdin = child.stdin.take();
    // A writer thread stops a big buffer and a chatty command from blocking each other.
    let writer = std::thread::spawn(move || {
        if let Some(s) = stdin.as_mut() {
            let _ = s.write_all(&input);
        }
    });
    let mut out = Vec::new();
    let mut err = Vec::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_end(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_end(&mut err);
    }
    let _ = writer.join();
    let _ = child.wait();
    out.extend(err);
    Ok(out)
}

fn bytes_to_lines(bytes: &[u8]) -> Vec<Line> {
    let text = file::decode(bytes);
    let mut lines: Vec<Line> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).chars().collect()).collect();
    if text.ends_with('\n') || text.is_empty() {
        lines.pop();
    }
    lines
}

/// Split `s/pat/rep/flags` text (after the command name) at unescaped delimiters.
fn split_delim(rest: &[char], delim: char) -> (String, Option<usize>) {
    let mut out = String::new();
    let mut i = 0;
    while i < rest.len() {
        let c = rest[i];
        if c == '\\' && i + 1 < rest.len() {
            if rest[i + 1] == delim {
                out.push(delim);
            } else {
                out.push('\\');
                out.push(rest[i + 1]);
            }
            i += 2;
            continue;
        }
        if c == delim {
            return (out, Some(i));
        }
        out.push(c);
        i += 1;
    }
    (out, None)
}

/// Build the replacement text: `&`, `\0`-`\9`, `\r` `\n` (line break), `\t`, `\u \l \U \L \e \E`.
fn expand(rep: &[char], line: &[char], caps: &[Option<(usize, usize)>]) -> Line {
    #[derive(PartialEq, Clone, Copy)]
    enum Case {
        None,
        Upper,
        Lower,
    }
    let mut out = Vec::new();
    let mut one = Case::None;
    let mut all = Case::None;
    let push = |c: char, out: &mut Line, one: &mut Case, all: Case| {
        let mode = if *one != Case::None { *one } else { all };
        *one = Case::None;
        match mode {
            Case::Upper => out.extend(c.to_uppercase()),
            Case::Lower => out.extend(c.to_lowercase()),
            Case::None => out.push(c),
        }
    };
    let group = |n: usize| caps.get(n).copied().flatten().map(|(s, e)| line[s..e].to_vec()).unwrap_or_default();
    let mut i = 0;
    while i < rep.len() {
        let c = rep[i];
        i += 1;
        if c == '&' {
            for ch in group(0) {
                push(ch, &mut out, &mut one, all);
            }
            continue;
        }
        if c != '\\' || i >= rep.len() {
            push(c, &mut out, &mut one, all);
            continue;
        }
        let n = rep[i];
        i += 1;
        match n {
            '0'..='9' => {
                for ch in group(n as usize - '0' as usize) {
                    push(ch, &mut out, &mut one, all);
                }
            }
            'r' | 'n' => out.push('\n'),
            't' => out.push('\t'),
            'u' => one = Case::Upper,
            'l' => one = Case::Lower,
            'U' => all = Case::Upper,
            'L' => all = Case::Lower,
            'e' | 'E' => all = Case::None,
            other => push(other, &mut out, &mut one, all),
        }
    }
    out
}

impl Editor {
    pub fn ex(&mut self, cmdline: &str) {
        let s = cmdline.trim_start_matches([':', ' ', '\t']);
        if s.is_empty() {
            return;
        }
        if self.depth > 20 {
            self.err("E169: Command too recursive");
            return;
        }
        self.depth += 1;
        let r = self.ex_inner(s);
        self.depth -= 1;
        if let Err(e) = r {
            self.err(e);
        }
    }

    fn parse_addr(&mut self, c: &[char], i: &mut usize) -> Result<Option<usize>, String> {
        let last = self.last() as i64;
        let mut base: Option<i64> = None;
        match c.get(*i) {
            Some('.') => {
                base = Some(self.cy as i64);
                *i += 1;
            }
            Some('$') => {
                base = Some(last);
                *i += 1;
            }
            Some(d) if d.is_ascii_digit() => {
                let mut n = 0i64;
                while let Some(d) = c.get(*i).filter(|d| d.is_ascii_digit()) {
                    n = n.saturating_mul(10).saturating_add(*d as i64 - '0' as i64);
                    *i += 1;
                }
                base = Some(n - 1);
            }
            Some('\'') => {
                let m = *c.get(*i + 1).ok_or("E20: Mark not set")?;
                let p = self.marks.get(&m).copied().ok_or("E20: Mark not set")?;
                base = Some(p.0 as i64);
                *i += 2;
            }
            Some(&d @ ('/' | '?')) => {
                let (pat, end) = split_delim(&c[*i + 1..], d);
                *i += 1 + end.map(|e| e + 1).unwrap_or(c.len() - *i - 1);
                let pat = if pat.is_empty() {
                    self.last_search.clone().map(|s| s.0).ok_or("E35: No previous regular expression")?
                } else {
                    pat
                };
                let re = self.compile(&pat)?;
                let from = if d == '/' { (self.cy, usize::MAX - 1) } else { (self.cy, 0) };
                let from = (from.0, from.1.min(self.len(self.cy)));
                let ((y, _), _) = self.find_match(&re, from, d == '/').ok_or(format!("E486: Pattern not found: {}", pat))?;
                self.last_search = Some((pat, d == '/'));
                base = Some(y as i64);
            }
            _ => {}
        }
        while let Some(&s @ ('+' | '-')) = c.get(*i) {
            *i += 1;
            let mut n = 0i64;
            let mut digits = false;
            while let Some(d) = c.get(*i).filter(|d| d.is_ascii_digit()) {
                n = n.saturating_mul(10).saturating_add(*d as i64 - '0' as i64);
                *i += 1;
                digits = true;
            }
            if !digits {
                n = 1;
            }
            let b = base.unwrap_or(self.cy as i64);
            base = Some(if s == '+' { b + n } else { b - n });
        }
        // `:0` (allowed for :r and :m) comes out as line 0; callers check for it separately.
        Ok(base.map(|b| b.clamp(0, last.max(0)) as usize))
    }

    /// Range (0-based, inclusive) and how many addresses were given.
    fn parse_range(&mut self, c: &[char], i: &mut usize) -> Result<(usize, usize, usize, bool), String> {
        if c.get(*i) == Some(&'%') {
            *i += 1;
            return Ok((0, self.last(), 2, false));
        }
        let zero = c.get(*i) == Some(&'0') && !c.get(*i + 1).is_some_and(|d| d.is_ascii_digit());
        let Some(a) = self.parse_addr(c, i)? else {
            if c.get(*i) == Some(&',') {
                *i += 1;
                let b = self.parse_addr(c, i)?.unwrap_or(self.cy);
                return Ok((self.cy.min(b), self.cy.max(b), 2, false));
            }
            return Ok((self.cy, self.cy, 0, false));
        };
        if let Some(&sep @ (',' | ';')) = c.get(*i) {
            *i += 1;
            if sep == ';' {
                self.cy = a;
            }
            let b = self.parse_addr(c, i)?.unwrap_or(self.cy);
            return Ok((a.min(b), a.max(b), 2, zero));
        }
        Ok((a, a, 1, zero))
    }

    fn expand_name(&self, s: &str) -> String {
        let mut out = String::new();
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\\' if it.peek() == Some(&'%') => out.push(it.next().unwrap_or('%')),
                '%' => out.push_str(self.name.as_deref().unwrap_or("")),
                c => out.push(c),
            }
        }
        if let Some(rest) = out.strip_prefix("~/") {
            if let Ok(home) = std::env::var("HOME") {
                return format!("{}/{}", home.trim_end_matches('/'), rest);
            }
        }
        out
    }

    fn ex_inner(&mut self, s: &str) -> Result<(), String> {
        let c: Vec<char> = s.chars().collect();
        let mut i = 0;
        let (a, b, naddr, zero) = self.parse_range(&c, &mut i)?;
        while c.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
            i += 1;
        }
        let start = i;
        while c.get(i).is_some_and(|c| c.is_ascii_alphabetic()) {
            i += 1;
        }
        if i == start && c.get(i).is_some_and(|c| "!&<>=#".contains(*c)) {
            i += 1;
            // `>>>` shifts three times.
            while (c[start] == '<' || c[start] == '>') && c.get(i) == Some(&c[start]) {
                i += 1;
            }
        }
        let name: String = c[start..i].iter().collect();
        let bang = name != "!" && c.get(i) == Some(&'!');
        if bang {
            i += 1;
        }
        let raw: String = c[i..].iter().collect();
        let arg = raw.trim().to_string();

        if name.is_empty() {
            if naddr == 0 {
                return Err(format!("E492: Not an editor command: {}", s));
            }
            self.marks.insert('\'', (self.cy, self.cx));
            self.cy = b;
            self.cx = self.first_nonblank(b);
            return Ok(());
        }
        let n = name.as_str();
        let whole = naddr == 0;
        match n {
            _ if n == "w" || abbrev(n, "write", 1) && n != "wq" && n != "wa" => {
                self.write_cmd(whole, a, b, bang, &arg)?;
            }
            "wq" | "x" | "xi" | "xit" | "exi" | "exit" => {
                if n == "wq" || self.modified() || !arg.is_empty() {
                    self.write_cmd(whole, a, b, bang, &arg)?;
                }
                self.quit = true;
            }
            "wa" | "wall" => {
                if self.modified() {
                    self.write_cmd(true, a, b, bang, "")?;
                }
            }
            "wqa" | "wqall" | "xa" | "xall" => {
                if self.modified() {
                    self.write_cmd(true, a, b, bang, "")?;
                }
                self.quit = true;
            }
            _ if abbrev(n, "quit", 1) || abbrev(n, "qall", 2) || abbrev(n, "quitall", 5) => {
                if self.modified() && !bang {
                    return Err("E37: No write since last change (add ! to override)".into());
                }
                self.quit = true;
            }
            _ if abbrev(n, "edit", 1) => {
                if self.modified() && !bang {
                    return Err("E37: No write since last change (add ! to override)".into());
                }
                let target = if arg.is_empty() {
                    self.name.clone().ok_or("E32: No file name")?
                } else {
                    self.expand_name(&arg)
                };
                self.open(&target)?;
            }
            _ if abbrev(n, "read", 1) => {
                let at = if naddr == 0 { self.cy + 1 } else if zero { 0 } else { b + 1 };
                let lines = if let Some(cmd) = arg.strip_prefix('!') {
                    bytes_to_lines(&run_pipe(&self.expand_name(cmd), Vec::new())?)
                } else {
                    let path = if arg.is_empty() { self.name.clone().ok_or("E32: No file name")? } else { self.expand_name(&arg) };
                    let bytes = std::fs::read(&path).map_err(|_| format!("E484: Can't open file {}", path))?;
                    bytes_to_lines(&bytes)
                };
                if lines.is_empty() {
                    return Ok(());
                }
                self.begin_change();
                let at = if self.empty { 0 } else { at.min(self.nlines()) };
                self.insert_lines(at, &lines);
                self.cy = at.min(self.last());
                self.cx = self.first_nonblank(self.cy);
            }
            _ if abbrev(n, "set", 2) => self.set(&arg)?,
            _ if abbrev(n, "substitute", 1) || n == "&" => {
                let rest: Vec<char> = c[start + name.len()..].to_vec();
                let rest = if bang { rest[1..].to_vec() } else { rest };
                self.substitute(a, b, &rest, n == "&")?;
            }
            _ if abbrev(n, "global", 1) || abbrev(n, "vglobal", 1) => {
                let (a, b) = if naddr == 0 { (0, self.last()) } else { (a, b) };
                let invert = bang || n.starts_with('v');
                self.global(a, b, invert, &c[i..])?;
            }
            _ if abbrev(n, "delete", 1) || abbrev(n, "yank", 1) => {
                let (reg, cnt) = reg_and_count(&arg);
                let (a, b) = match cnt {
                    Some(k) => (b, (b + k - 1).min(self.last())),
                    None => (a, b),
                };
                let op = if n.starts_with('d') { Op::Delete } else { Op::Yank };
                self.operate(op, reg, (a, 0), (b, self.len(b)), true, 1);
            }
            _ if abbrev(n, "join", 1) => {
                self.cy = a;
                let lines = if naddr < 2 { 2 } else { b - a + 1 };
                self.join(lines.max(2), !bang);
            }
            ">" | ">>" | ">>>" | "<" | "<<" | "<<<" => {
                let op = if n.starts_with('>') { Op::Indent } else { Op::Outdent };
                self.operate(op, None, (a, 0), (b, self.len(b)), true, n.len());
            }
            _ if abbrev(n, "move", 1) || n == "t" || abbrev(n, "copy", 2) => {
                let mut j = 0;
                let ac: Vec<char> = arg.chars().collect();
                let dest_zero = arg.trim() == "0";
                let dest = self.parse_addr(&ac, &mut j)?.ok_or("E14: Invalid address")?;
                let after = if dest_zero { 0 } else { dest + 1 };
                let text: Vec<Line> = (a..=b).map(|y| self.line(y).to_vec()).collect();
                if n.starts_with('m') {
                    if after > a && after <= b + 1 {
                        return Ok(());
                    }
                    self.begin_change();
                    self.lines.drain(a..=b);
                    let at = if after > b { after - text.len() } else { after };
                    self.lines.splice(at..at, text.iter().map(|l| Rc::new(l.clone())));
                    self.cy = at + text.len() - 1;
                } else {
                    self.begin_change();
                    self.lines.splice(after..after, text.iter().map(|l| Rc::new(l.clone())));
                    self.cy = after + text.len() - 1;
                }
                self.cx = self.first_nonblank(self.cy);
            }
            _ if abbrev(n, "put", 2) => {
                let reg = arg.chars().next();
                let r = self.get_reg(reg).ok_or_else(|| format!("E353: Nothing in register {}", reg.unwrap_or('"')))?;
                self.begin_change();
                let at = if zero { 0 } else if bang { b } else { b + 1 };
                let at = if self.empty { 0 } else { at };
                let text = if r.linewise { r.text.clone() } else { vec![r.text.concat()] };
                self.insert_lines(at, &text);
                self.cy = (at + text.len() - 1).min(self.last());
                self.cx = self.first_nonblank(self.cy);
            }
            _ if abbrev(n, "normal", 4) => {
                let keys: Vec<Key> = raw.trim_start().chars().map(Key::Char).collect();
                let lines: Vec<usize> = if naddr == 0 { vec![self.cy] } else { (a..=b).collect() };
                let total = self.nlines();
                for y in lines {
                    // Lines may have been removed by an earlier iteration.
                    let y = y - (total - self.nlines()).min(y);
                    if y > self.last() {
                        break;
                    }
                    self.cy = y;
                    self.cx = 0;
                    self.feed(&keys);
                    match self.mode {
                        Mode::Insert | Mode::Replace => self.key(Key::Esc),
                        Mode::CmdLine => self.key(Key::Esc),
                        Mode::Visual | Mode::VisualLine => self.leave_visual(),
                        _ => {}
                    }
                    self.pending.clear();
                }
            }
            "noh" | "nohl" | "nohlsearch" | "sy" | "syn" | "syntax" | "filet" | "filetype" | "redr" | "redraw" => {}
            _ if abbrev(n, "undo", 1) => self.key(Key::Char('u')),
            _ if abbrev(n, "redo", 3) => self.key(Key::Ctrl('r')),
            _ if abbrev(n, "file", 1) => self.file_info(),
            "=" => {
                let v = if naddr == 0 { self.nlines() } else { b + 1 };
                self.info(v.to_string());
            }
            _ if abbrev(n, "print", 1) || abbrev(n, "number", 2) || n == "#" => {
                let t: String = self.line(b).iter().collect();
                self.info(if n.starts_with('p') { t } else { format!("{:>3} {}", b + 1, t) });
            }
            _ if abbrev(n, "shell", 2) => self.actions.push(super::editor::Action::Shell(String::new())),
            "!" => {
                let cmd = self.expand_name(&raw);
                if naddr == 0 {
                    self.actions.push(super::editor::Action::Shell(cmd));
                } else {
                    self.filter(a, b, &cmd)?;
                }
            }
            _ if abbrev(n, "help", 1) => self.info(
                "vi: i a o insert, Esc normal, :w save, :q quit, :wq both, :q! discard, u undo, /text search",
            ),
            _ if abbrev(n, "version", 2) => self.info("MooRust vi (vim-compatible subset)"),
            _ => return Err(format!("E492: Not an editor command: {}", s)),
        }
        Ok(())
    }

    /// Load a file into the buffer (`:e`, start-up).
    pub fn open(&mut self, path: &str) -> Result<(), String> {
        if std::path::Path::new(path).is_dir() {
            return Err(format!("\"{}\" is a directory", path));
        }
        self.name = Some(path.to_string());
        match std::fs::read(path) {
            Ok(bytes) => {
                self.set_text(&file::decode(&bytes));
                self.readonly = file::not_writable(path);
                let mut flags = String::new();
                if self.readonly {
                    flags.push_str(" [readonly]");
                }
                if !self.final_newline {
                    flags.push_str(" [noeol]");
                }
                if self.crlf {
                    flags.push_str(" [dos]");
                }
                let n = if self.empty { 0 } else { self.nlines() };
                self.info(format!("\"{}\"{} {}L, {}B", path, flags, n, bytes.len()));
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.set_text("");
                self.readonly = false;
                self.info(format!("\"{}\" [New]", path));
                Ok(())
            }
            Err(e) => {
                self.set_text("");
                Err(format!("\"{}\" {}", path, e))
            }
        }
    }

    fn write_cmd(&mut self, whole: bool, a: usize, b: usize, bang: bool, arg: &str) -> Result<(), String> {
        let (a, b) = if whole { (0, self.last()) } else { (a, b) };
        if let Some(cmd) = arg.strip_prefix('!') {
            let out = run_pipe(&self.expand_name(cmd), self.file_bytes(a, b))?;
            self.info(String::from_utf8_lossy(&out).lines().last().unwrap_or("").to_string());
            return Ok(());
        }
        let (append, arg) = match arg.strip_prefix(">>") {
            Some(r) => (true, r.trim()),
            None => (false, arg),
        };
        let target = if arg.is_empty() {
            self.name.clone().ok_or("E32: No file name")?
        } else {
            self.expand_name(arg)
        };
        let same = self.name.as_deref() == Some(target.as_str());
        if same && self.readonly && !bang {
            return Err("E45: 'readonly' option is set (add ! to override)".into());
        }
        let exists = std::path::Path::new(&target).exists();
        if !same && exists && !bang && !append {
            return Err("E13: File exists (add ! to override)".into());
        }
        let data = self.file_bytes(a, b);
        let res = if append { file::append(&target, &data) } else { file::write_atomic(&target, &data) };
        res.map_err(|e| format!("\"{}\" E212: Can't open file for writing: {}", target, e))?;
        let lines = if self.empty { 0 } else { b - a + 1 };
        if whole && !append && (same || self.name.is_none()) {
            self.name = Some(target.clone());
            self.saved_revision = self.revision;
            if bang {
                self.readonly = false;
            }
        }
        let new = if exists { "" } else { " [New]" };
        let dos = if self.crlf { " [dos]" } else { "" };
        self.info(format!(
            "\"{}\"{}{} {}L, {}B {}",
            target,
            new,
            dos,
            lines,
            data.len(),
            if append { "appended" } else { "written" }
        ));
        Ok(())
    }

    fn set(&mut self, arg: &str) -> Result<(), String> {
        if arg.is_empty() || arg == "all" {
            let o = &self.opts;
            let mut v = Vec::new();
            for (on, name) in [
                (o.number, "number"),
                (o.ignorecase, "ignorecase"),
                (o.smartcase, "smartcase"),
                (o.autoindent, "autoindent"),
                (o.expandtab, "expandtab"),
                (o.hlsearch, "hlsearch"),
                (o.list, "list"),
                (o.paste, "paste"),
            ] {
                if on {
                    v.push(name.to_string());
                }
            }
            v.push(format!("tabstop={}", o.tabstop));
            v.push(format!("shiftwidth={}", o.shiftwidth));
            v.push(format!("fileformat={}", if self.crlf { "dos" } else { "unix" }));
            self.info(v.join("  "));
            return Ok(());
        }
        let mut shown = Vec::new();
        for item in arg.split_whitespace() {
            let (name, value) = match item.split_once(['=', ':']) {
                Some((n, v)) => (n, Some(v)),
                None => (item, None),
            };
            let (name, query) = match name.strip_suffix('?') {
                Some(n) => (n, true),
                None => (name, false),
            };
            let (name, toggle) = match name.strip_suffix('!') {
                Some(n) => (n, true),
                None => match name.strip_prefix("inv") {
                    Some(n) => (n, true),
                    None => (name, false),
                },
            };
            let (base, on) = match name.strip_prefix("no") {
                Some(n) if self.bool_opt(n).is_some() => (n, false),
                _ => (name, true),
            };
            if let Some(cur) = self.bool_opt(base) {
                if query {
                    shown.push(format!("{}{}", if cur { "" } else { "no" }, full_name(base)));
                    continue;
                }
                let v = if toggle { !cur } else { on };
                self.set_bool(base, v);
                continue;
            }
            match base {
                "tabstop" | "ts" | "shiftwidth" | "sw" | "softtabstop" | "sts" => {
                    let full = match base {
                        "ts" | "tabstop" => "tabstop",
                        "sw" | "shiftwidth" => "shiftwidth",
                        _ => "softtabstop",
                    };
                    match value {
                        None => shown.push(format!(
                            "{}={}",
                            full,
                            match full {
                                "tabstop" => self.opts.tabstop,
                                "shiftwidth" => self.opts.shiftwidth,
                                _ => 0,
                            }
                        )),
                        Some(v) => {
                            let n: usize = v.parse().map_err(|_| format!("E521: Number required after =: {}", item))?;
                            match full {
                                "tabstop" if n == 0 || n > 64 => return Err(format!("E487: Argument must be positive: {}", item)),
                                "tabstop" => self.opts.tabstop = n,
                                "shiftwidth" => self.opts.shiftwidth = n.min(64),
                                _ => {}
                            }
                        }
                    }
                }
                "fileformat" | "ff" => match value {
                    Some("unix") => {
                        self.crlf = false;
                        self.begin_change();
                    }
                    Some("dos") => {
                        self.crlf = true;
                        self.begin_change();
                    }
                    None => shown.push(format!("fileformat={}", if self.crlf { "dos" } else { "unix" })),
                    Some(_) => return Err(format!("E474: Invalid argument: {}", item)),
                },
                "wrap" if !on => {}
                "wrap" => return Err("E518: wrap is not supported: long lines scroll sideways".into()),
                // Accepted so that habits and pasted vimrc lines do not error.
                "ruler" | "ru" | "showmode" | "smd" | "incsearch" | "is" | "compatible" | "cp" | "modeline"
                | "ml" | "showcmd" | "sc" | "ttyfast" | "tf" | "syntax" | "syn" | "mouse" | "background"
                | "bg" | "encoding" | "enc" | "fileencoding" | "fenc" | "laststatus" | "ls" | "scrolloff"
                | "so" | "relativenumber" | "rnu" | "cursorline" | "cul" | "smartindent" | "si"
                | "cindent" | "cin" | "filetype" | "ft" | "wrapscan" | "ws" | "backup" | "bk"
                | "swapfile" | "swf" | "undofile" | "udf" | "fixendofline" | "fixeol" | "eol"
                | "endofline" | "magic" | "hidden" | "hid" | "belloff" | "bo" | "visualbell" | "vb" => {}
                _ => return Err(format!("E518: Unknown option: {}", item)),
            }
        }
        if !shown.is_empty() {
            self.info(format!("  {}", shown.join("  ")));
        }
        Ok(())
    }

    fn bool_opt(&self, name: &str) -> Option<bool> {
        let o = &self.opts;
        Some(match name {
            "number" | "nu" => o.number,
            "ignorecase" | "ic" => o.ignorecase,
            "smartcase" | "scs" => o.smartcase,
            "autoindent" | "ai" => o.autoindent,
            "expandtab" | "et" => o.expandtab,
            "hlsearch" | "hls" => o.hlsearch,
            "list" => o.list,
            "paste" => o.paste,
            "readonly" | "ro" => self.readonly,
            _ => return None,
        })
    }

    fn set_bool(&mut self, name: &str, v: bool) {
        let o = &mut self.opts;
        match name {
            "number" | "nu" => o.number = v,
            "ignorecase" | "ic" => o.ignorecase = v,
            "smartcase" | "scs" => o.smartcase = v,
            "autoindent" | "ai" => o.autoindent = v,
            "expandtab" | "et" => o.expandtab = v,
            "hlsearch" | "hls" => o.hlsearch = v,
            "list" => o.list = v,
            "paste" => o.paste = v,
            _ => self.readonly = v,
        }
    }

    fn filter(&mut self, a: usize, b: usize, cmd: &str) -> Result<(), String> {
        let out = run_pipe(cmd, self.file_bytes(a, b))?;
        let lines = bytes_to_lines(&out);
        self.begin_change();
        self.delete_lines(a, b);
        let was_empty = self.empty;
        if was_empty {
            self.empty = false;
            self.lines.clear();
        }
        self.lines.splice(a..a, lines.into_iter().map(Rc::new));
        if self.lines.is_empty() {
            self.lines.push(Rc::new(Vec::new()));
            self.empty = true;
        }
        self.cy = a.min(self.last());
        self.cx = self.first_nonblank(self.cy);
        if b - a + 1 > 2 {
            self.info(format!("{} lines filtered", b - a + 1));
        }
        Ok(())
    }

    fn global(&mut self, a: usize, b: usize, invert: bool, rest: &[char]) -> Result<(), String> {
        let delim = *rest.first().ok_or("E476: Invalid command")?;
        let (pat, end) = split_delim(&rest[1..], delim);
        let cmd: String = match end {
            Some(e) => rest[1 + e + 1..].iter().collect(),
            None => String::new(),
        };
        let cmd = if cmd.trim().is_empty() { "p".to_string() } else { cmd };
        let pat = if pat.is_empty() {
            self.last_search.clone().map(|s| s.0).ok_or("E35: No previous regular expression")?
        } else {
            pat
        };
        let re = self.compile(&pat)?;
        self.last_search = Some((pat.clone(), true));
        // Remember lines by identity so commands that add or remove lines keep the rest valid.
        let marked: Vec<Rc<Line>> = (a..=b)
            .filter(|&y| re.find_at(self.line(y), 0).is_some() != invert)
            .map(|y| self.lines[y].clone())
            .collect();
        if marked.is_empty() {
            return Err(format!("E486: Pattern not found: {}", pat));
        }
        self.begin_change();
        let mut hint = 0;
        for m in &marked {
            let found = (hint..self.nlines())
                .chain(0..hint.min(self.nlines()))
                .find(|&y| Rc::ptr_eq(&self.lines[y], m));
            let Some(y) = found else { continue };
            hint = y;
            self.cy = y;
            self.cx = 0;
            self.ex_inner(&cmd)?;
        }
        Ok(())
    }

    fn substitute(&mut self, a: usize, b: usize, rest: &[char], amp: bool) -> Result<(), String> {
        let first = rest.first().copied();
        let (pat, rep, flags) = match first {
            Some(d) if !amp && !d.is_alphanumeric() && !" \t\"|&".contains(d) => {
                let (pat, end) = split_delim(&rest[1..], d);
                let after = match end {
                    Some(e) => &rest[1 + e + 1..],
                    None => &rest[rest.len()..],
                };
                let (rep, end2) = split_delim(after, d);
                let flags: String = match end2 {
                    Some(e) => after[e + 1..].iter().collect(),
                    None => String::new(),
                };
                let pat = if pat.is_empty() {
                    self.last_search.clone().map(|s| s.0).ok_or("E35: No previous regular expression")?
                } else {
                    pat
                };
                (pat, rep, flags)
            }
            _ => {
                let (p, r, f) = self.last_sub.clone().ok_or("E35: No previous regular expression")?;
                let given: String = rest.iter().collect();
                let given = given.trim().trim_start_matches('&');
                let flags = if given.is_empty() && rest.first() == Some(&'&') { f } else { given.to_string() };
                (p, r, flags)
            }
        };
        self.last_sub = Some((pat.clone(), rep.clone(), flags.clone()));
        self.last_search = Some((pat.clone(), true));
        let mut opts_pat = pat.clone();
        if flags.contains('i') {
            opts_pat.push_str("\\c");
        } else if flags.contains('I') {
            opts_pat.push_str("\\C");
        }
        let re = self.compile(&opts_pat)?;
        let confirm = flags.contains('c') && self.depth <= 1;
        self.sub = Some(SubState {
            re,
            rep: rep.chars().collect(),
            pat: pat.clone(),
            global: flags.contains('g'),
            confirm,
            count_only: flags.contains('n'),
            line: a,
            end: b,
            col: 0,
            prev_end: None,
            count: 0,
            lines: 0,
            last_changed: None,
            current: None,
            all: !confirm,
            rep_text: rep,
        });
        if confirm {
            self.mode = Mode::Confirm;
        }
        let quiet = flags.contains('e') || self.depth > 1;
        self.sub_continue(quiet);
        Ok(())
    }

    fn sub_find(&mut self) -> Option<(usize, usize, usize, crate::regex::Caps)> {
        let st = self.sub.as_mut()?;
        while st.line <= st.end && st.line < self.lines.len() {
            let line = &self.lines[st.line];
            let mut pos = st.col;
            while pos <= line.len() {
                let Some(c) = st.re.find_at(line, pos) else { break };
                let (s, e) = c[0].unwrap_or((pos, pos));
                if s == e && Some(s) == st.prev_end {
                    pos = s + 1;
                    continue;
                }
                return Some((st.line, s, e, c));
            }
            st.line += 1;
            st.col = 0;
            st.prev_end = None;
        }
        None
    }

    fn sub_skip(&mut self, s: usize, e: usize) {
        let Some(st) = self.sub.as_mut() else { return };
        st.col = if e == s { s + 1 } else { e };
        st.prev_end = (e > s).then_some(e);
        if !st.global {
            st.line += 1;
            st.col = 0;
            st.prev_end = None;
        }
    }

    fn sub_replace(&mut self, y: usize, s: usize, e: usize, caps: &[Option<(usize, usize)>]) {
        let Some(st) = self.sub.as_ref() else { return };
        if st.count_only {
            let st = self.sub.as_mut().unwrap();
            st.count += 1;
            if st.last_changed != Some(y) {
                st.lines += 1;
                st.last_changed = Some(y);
            }
            self.sub_skip(s, e);
            return;
        }
        let repl = expand(&st.rep, self.line(y), caps);
        self.begin_change();
        let old = self.line(y).clone();
        let mut new: Line = old[..s].to_vec();
        new.extend(repl);
        new.extend_from_slice(&old[e..]);
        let pieces: Vec<Line> = new.split(|c| *c == '\n').map(|p| p.to_vec()).collect();
        let k = pieces.len();
        let tail = old.len() - e;
        self.lines.splice(y..=y, pieces.into_iter().map(Rc::new));
        self.empty = false;
        let last_line = y + k - 1;
        let st = self.sub.as_mut().unwrap();
        st.end += k - 1;
        st.line = last_line;
        st.col = self.lines[last_line].len() - tail;
        st.prev_end = Some(st.col);
        st.count += 1;
        if st.last_changed != Some(y) {
            st.lines += 1;
        }
        st.last_changed = Some(last_line);
        if !st.global {
            st.line += 1;
            st.col = 0;
            st.prev_end = None;
        }
        self.cy = last_line;
    }

    /// Run matches until one needs confirming or none are left.
    fn sub_continue(&mut self, quiet: bool) {
        loop {
            let Some((y, s, e, caps)) = self.sub_find() else {
                self.sub_finish(quiet);
                return;
            };
            let all = self.sub.as_ref().is_some_and(|st| st.all);
            if all {
                self.sub_replace(y, s, e, &caps);
            } else {
                if let Some(st) = self.sub.as_mut() {
                    st.current = Some((y, s, e));
                }
                self.cy = y;
                self.cx = s;
                return;
            }
        }
    }

    pub fn sub_answer(&mut self, c: char) {
        let Some(st) = self.sub.as_mut() else {
            self.mode = Mode::Normal;
            return;
        };
        let Some((y, s, e)) = st.current.take() else { return };
        let caps = {
            let line = &self.lines[y];
            st.re.find_at(line, s).unwrap_or_else(|| vec![Some((s, e))])
        };
        match c {
            'y' => {
                self.sub_replace(y, s, e, &caps);
                self.sub_continue(false);
            }
            'l' => {
                self.sub_replace(y, s, e, &caps);
                self.sub_finish(false);
            }
            'n' => {
                self.sub_skip(s, e);
                self.sub_continue(false);
            }
            'a' => {
                if let Some(st) = self.sub.as_mut() {
                    st.all = true;
                }
                self.sub_replace(y, s, e, &caps);
                self.sub_continue(false);
            }
            'q' => self.sub_finish(false),
            _ => {
                if let Some(st) = self.sub.as_mut() {
                    st.current = Some((y, s, e));
                }
            }
        }
    }

    fn sub_finish(&mut self, quiet: bool) {
        let Some(st) = self.sub.take() else { return };
        if self.mode == Mode::Confirm {
            self.mode = Mode::Normal;
            self.end_change();
        }
        if st.count == 0 {
            if !quiet && !st.confirm {
                self.err(format!("E486: Pattern not found: {}", st.pat));
            }
            return;
        }
        if st.count_only {
            self.info(format!(
                "{} match{} on {} line{}",
                st.count,
                if st.count == 1 { "" } else { "es" },
                st.lines,
                if st.lines == 1 { "" } else { "s" }
            ));
            return;
        }
        self.cy = self.cy.min(self.last());
        self.cx = self.first_nonblank(self.cy);
        if (st.count > 2 || st.lines > 2) && !quiet {
            self.info(format!(
                "{} substitution{} on {} line{}",
                st.count,
                if st.count == 1 { "" } else { "s" },
                st.lines,
                if st.lines == 1 { "" } else { "s" }
            ));
        }
    }
}

/// Long name of a boolean option, as `:set opt?` prints it.
fn full_name(short: &str) -> &str {
    match short {
        "nu" => "number",
        "ic" => "ignorecase",
        "scs" => "smartcase",
        "ai" => "autoindent",
        "et" => "expandtab",
        "hls" => "hlsearch",
        "ro" => "readonly",
        other => other,
    }
}

fn reg_and_count(arg: &str) -> (Option<char>, Option<usize>) {
    let mut reg = None;
    let mut rest = arg.trim();
    if let Some(c) = rest.chars().next() {
        if c.is_ascii_alphabetic() || c == '_' || c == '"' {
            reg = Some(c);
            rest = rest[1..].trim();
        }
    }
    (reg, rest.parse().ok().filter(|n| *n > 0))
}

