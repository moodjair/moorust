//! `less` / `more` implementation.
use std::fs;
use std::io::{self, Read, Write};

use rustix::stdio::{dup2_stdin, stdin};

use crate::term::{self, is_tty_stdin, term_size, truncate_width, AltScreenGuard, Key, RawModeGuard};
use crate::ui::{expand_tabs, LineInput, REV, RESET};

const HELP: &str = "\
                    SUMMARY OF PAGER COMMANDS

  h                  Display this help.
  q  Q  :q  ZZ  Esc  Exit.

  SPACE  f  ^F  PgDn Forward one window.
  b  ^B  PgUp        Backward one window.
  ENTER  e  j  Down  Forward one line.
  y  k  Up           Backward one line.
  d  ^D              Forward half a window.
  u  ^U              Backward half a window.
  Left  Right        Scroll horizontally.
  g  <  Home         Go to first line.
  G  >  End          Go to last line (N g goes to line N).
  /pattern           Search forward for a (case-insensitive) match.
  ?pattern           Search backward.
  n  N               Repeat search forward / backward.
  =                  Show file information.
  -N                 Toggle line numbers.
  -S                 Toggle line wrapping / chopping.

  Press q or Esc to leave this help.";

struct Pager {
    lines: Vec<String>,
    name: String,
    top: usize,
    left: usize,
    numbers: bool,
    chop: bool,
    pattern: String,
    backward: bool,
    msg: String,
    count: String,
}

fn load_stdin_text() -> String {
    let mut buf = Vec::new();
    let _ = io::stdin().lock().read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn to_lines(text: &str) -> Vec<String> {
    let mut v: Vec<String> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect();
    if v.last().map(|l| l.is_empty()).unwrap_or(false) {
        v.pop();
    }
    v
}

pub fn run_pager(args: &[&str]) -> i32 {
    let mut files: Vec<&str> = Vec::new();
    let mut numbers = false;
    let mut chop = false;
    let mut after_dd = false;
    let mut start_pat: Option<String> = None;
    for a in args {
        if after_dd || !a.starts_with('-') || *a == "-" {
            files.push(a);
        } else if *a == "--" {
            after_dd = true;
        } else if a.starts_with('-') {
            if a.contains('N') {
                numbers = true;
            }
            if a.contains('S') {
                chop = true;
            }
        }
    }
    files.retain(|f| {
        if let Some(p) = f.strip_prefix("+/") {
            start_pat = Some(p.to_string());
            false
        } else {
            true
        }
    });

    let mut text = String::new();
    let mut name = String::from("(standard input)");
    let mut rc = 0;
    let from_stdin = files.is_empty() || files == ["-"];
    if from_stdin {
        if is_tty_stdin() {
            eprintln!("Missing filename (\"less --help\" for help)");
            return 1;
        }
        text = load_stdin_text();
    } else {
        for f in &files {
            match fs::read(f) {
                Ok(b) => {
                    if files.len() > 1 {
                        text.push_str(&format!("==> {} <==\n", f));
                    }
                    text.push_str(&String::from_utf8_lossy(&b));
                    if files.len() > 1 && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    name = (*f).to_string();
                }
                Err(e) => {
                    eprintln!("{}: {}", f, e);
                    rc = 1;
                }
            }
        }
        if text.is_empty() && rc != 0 {
            return rc;
        }
        if files.len() > 1 {
            name = files.join(" ");
        }
    }

    // Not a terminal on stdout: behave like cat.
    if !rustix::termios::isatty(rustix::stdio::stdout()) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        return rc;
    }

    // Keyboard input must come from the controlling terminal.
    let mut saved = None;
    if !is_tty_stdin() {
        let tty = match fs::File::open("/dev/tty") {
            Ok(t) => t,
            Err(_) => {
                let mut out = io::stdout().lock();
                let _ = out.write_all(text.as_bytes());
                return rc;
            }
        };
        saved = rustix::io::dup(stdin()).ok();
        if dup2_stdin(&tty).is_err() {
            let mut out = io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
            return rc;
        }
    }

    let code = {
        let mut p = Pager {
            lines: to_lines(&text),
            name,
            top: 0,
            left: 0,
            numbers,
            chop,
            pattern: String::new(),
            backward: false,
            msg: String::new(),
            count: String::new(),
        };
        if let Some(pat) = start_pat {
            p.pattern = pat;
            p.search(true, 0);
        }
        p.run()
    };

    if let Some(fd) = saved {
        let _ = dup2_stdin(&fd);
    }
    if rc != 0 { rc } else { code }
}

impl Pager {
    fn page(&self) -> usize {
        term_size().1.saturating_sub(1).max(1)
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.page())
    }

    fn render_rows(&self) -> Vec<(usize, String)> {
        // Visual rows (soft wrap when !chop).
        let (cols, _) = term_size();
        let page = self.page();
        let gutter = if self.numbers { format!("{}", self.lines.len()).len() + 1 } else { 0 };
        let body_w = cols.saturating_sub(gutter).max(1);
        let mut rows = Vec::new();
        let mut i = self.top;
        while rows.len() < page && i < self.lines.len() {
            let text = expand_tabs(&self.lines[i], 8);
            let chars: Vec<char> = text.chars().collect();
            if self.chop {
                let s: String = chars.iter().skip(self.left).collect();
                rows.push((i, truncate_width(&s, body_w)));
            } else if chars.is_empty() {
                rows.push((i, String::new()));
            } else {
                for (n, chunk) in wrap(&text, body_w).into_iter().enumerate() {
                    if rows.len() >= page {
                        break;
                    }
                    rows.push((if n == 0 { i } else { usize::MAX }, chunk));
                }
            }
            i += 1;
        }
        rows
    }

    fn draw(&self, prompt: Option<(&str, &LineInput)>) {
        let (cols, rows) = term_size();
        let page = self.page();
        let gutter = if self.numbers { format!("{}", self.lines.len()).len() + 1 } else { 0 };
        let mut f = String::from("\x1b[?25l\x1b[H");
        let vis = self.render_rows();
        for r in 0..page {
            f.push_str(&format!("\x1b[{};1H\x1b[2K", r + 1));
            if let Some((ln, text)) = vis.get(r) {
                if self.numbers && *ln != usize::MAX {
                    f.push_str(&format!("\x1b[33m{:>w$} \x1b[0m", ln + 1, w = gutter - 1));
                } else if self.numbers {
                    f.push_str(&" ".repeat(gutter));
                }
                f.push_str(&self.highlight(text));
            } else {
                f.push('~');
            }
        }
        f.push_str(&format!("\x1b[{};1H\x1b[2K", rows));
        let mut cursor = None;
        if let Some((pre, inp)) = prompt {
            let (view, col) = inp.view(cols.saturating_sub(pre.len() + 1));
            f.push_str(pre);
            f.push_str(&view);
            cursor = Some(pre.len() + col + 1);
        } else if !self.msg.is_empty() {
            f.push_str(&format!("{}{}{}", REV, truncate_width(&self.msg, cols), RESET));
        } else {
            let end = self.top >= self.max_top();
            let pct = if self.lines.is_empty() { 100 } else { ((self.top + page).min(self.lines.len()) * 100) / self.lines.len() };
            let s = if end {
                format!("{} lines {}-{}/{} (END)", self.name, self.top + 1, self.lines.len(), self.lines.len())
            } else {
                format!("{} lines {}-{}/{} {}%", self.name, self.top + 1, (self.top + page).min(self.lines.len()), self.lines.len(), pct)
            };
            f.push_str(&format!(":{}", truncate_width(&s, cols.saturating_sub(1))));
            if !end {
                // keep the classic ':' look
            }
        }
        if let Some(c) = cursor {
            f.push_str(&format!("\x1b[{};{}H\x1b[?25h", rows, c));
        }
        term::write_out(&f);
    }

    fn highlight(&self, text: &str) -> String {
        if self.pattern.is_empty() {
            return text.to_string();
        }
        let lower: Vec<char> = text.chars().collect();
        let pat: Vec<char> = self.pattern.to_lowercase().chars().collect();
        let low: Vec<char> = text.to_lowercase().chars().collect();
        if low.len() != lower.len() || pat.is_empty() {
            return text.to_string();
        }
        let mut out = String::new();
        let mut i = 0;
        while i < lower.len() {
            if i + pat.len() <= low.len() && low[i..i + pat.len()] == pat[..] {
                out.push_str(REV);
                out.extend(lower[i..i + pat.len()].iter());
                out.push_str(RESET);
                i += pat.len();
            } else {
                out.push(lower[i]);
                i += 1;
            }
        }
        out
    }

    fn search(&mut self, forward: bool, from_offset: usize) {
        if self.pattern.is_empty() {
            self.msg = "No previous regular expression".into();
            return;
        }
        let pat = self.pattern.to_lowercase();
        let n = self.lines.len();
        if n == 0 {
            return;
        }
        for k in 0..n {
            let idx = if forward {
                (self.top + from_offset + k) % n
            } else {
                (self.top + n - 1 - (k % n)) % n
            };
            if self.lines[idx].to_lowercase().contains(&pat) {
                self.top = idx;
                return;
            }
        }
        self.msg = format!("Pattern not found: {}", self.pattern);
    }

    fn prompt(&mut self, pre: &str) -> Option<String> {
        let mut inp = LineInput::new("");
        loop {
            self.draw(Some((pre, &inp)));
            let k = term::wait_key();
            if term::eof() {
                return None;
            }
            match k {
                Key::Enter => return Some(inp.text()),
                Key::Esc | Key::Ctrl('c') => return None,
                Key::Backspace if inp.buf.is_empty() => return None,
                k => {
                    inp.handle(k);
                }
            }
        }
    }

    fn help(&mut self) {
        let saved = (self.lines.clone(), self.top, self.left, self.name.clone());
        self.lines = HELP.lines().map(|s| s.to_string()).collect();
        self.top = 0;
        self.left = 0;
        self.name = "HELP".into();
        let pat = std::mem::take(&mut self.pattern);
        loop {
            self.draw(None);
            self.msg.clear();
            match term::wait_key() {
                Key::Char('q') | Key::Esc | Key::Char('Q') => break,
                _ if term::eof() => break,
                Key::Down | Key::Enter | Key::Char('j') => self.top = (self.top + 1).min(self.max_top()),
                Key::Up | Key::Char('k') => self.top = self.top.saturating_sub(1),
                Key::Char(' ') | Key::PageDown => self.top = (self.top + self.page()).min(self.max_top()),
                Key::PageUp | Key::Char('b') => self.top = self.top.saturating_sub(self.page()),
                _ => {}
            }
        }
        self.lines = saved.0;
        self.top = saved.1;
        self.left = saved.2;
        self.name = saved.3;
        self.pattern = pat;
    }

    fn run(&mut self) -> i32 {
        let _raw = match RawModeGuard::acquire() {
            Ok(r) => r,
            Err(_) => return 1,
        };
        let _alt = AltScreenGuard::enter();
        let mut size = term_size();
        loop {
            self.top = self.top.min(self.lines.len().saturating_sub(1));
            self.draw(None);
            let k = loop {
                match term::read_key_timeout(250) {
                    Some(k) if k != Key::Unknown => break Some(k),
                    _ => {}
                }
                if term::eof() {
                    break None;
                }
                if term_size() != size {
                    size = term_size();
                    break Some(Key::Unknown);
                }
            };
            let Some(k) = k else { return 0 };
            self.msg.clear();
            let page = self.page();
            let n: Option<usize> = self.count.parse().ok();
            if let Key::Char(c @ '0'..='9') = k {
                self.count.push(c);
                continue;
            }
            self.count.clear();
            match k {
                Key::Char('q') | Key::Char('Q') | Key::Esc | Key::Ctrl('c') => return 0,
                Key::Char('Z') => {
                    if term::wait_key() == Key::Char('Z') {
                        return 0;
                    }
                }
                Key::Char(':') => {
                    if let Key::Char('q') = term::wait_key() {
                        return 0;
                    }
                }
                Key::Char(' ') | Key::Char('f') | Key::Ctrl('f') | Key::PageDown | Key::Ctrl('v') => {
                    self.top = (self.top + n.unwrap_or(page)).min(self.max_top());
                }
                Key::Char('b') | Key::Ctrl('b') | Key::PageUp | Key::Alt('v') => {
                    self.top = self.top.saturating_sub(n.unwrap_or(page));
                }
                Key::Enter | Key::Char('e') | Key::Char('j') | Key::Down | Key::Ctrl('n') | Key::Ctrl('e') => {
                    self.top = (self.top + n.unwrap_or(1)).min(self.max_top());
                }
                Key::Char('y') | Key::Char('k') | Key::Up | Key::Ctrl('p') | Key::Ctrl('y') => {
                    self.top = self.top.saturating_sub(n.unwrap_or(1));
                }
                Key::Char('d') | Key::Ctrl('d') => self.top = (self.top + page / 2).min(self.max_top()),
                Key::Char('u') | Key::Ctrl('u') => self.top = self.top.saturating_sub(page / 2),
                Key::Right => self.left += 8,
                Key::Left => self.left = self.left.saturating_sub(8),
                Key::Char('g') | Key::Char('<') | Key::Home => {
                    self.top = n.map(|v| v.saturating_sub(1)).unwrap_or(0).min(self.lines.len().saturating_sub(1));
                }
                Key::Char('G') | Key::Char('>') | Key::End => {
                    self.top = match n {
                        Some(v) => v.saturating_sub(1).min(self.lines.len().saturating_sub(1)),
                        None => self.max_top(),
                    };
                }
                Key::Char('/') => {
                    if let Some(p) = self.prompt("/") {
                        if !p.is_empty() {
                            self.pattern = p;
                        }
                        self.backward = false;
                        self.search(true, 1);
                    }
                }
                Key::Char('?') => {
                    if let Some(p) = self.prompt("?") {
                        if !p.is_empty() {
                            self.pattern = p;
                        }
                        self.backward = true;
                        self.search(false, 0);
                    }
                }
                Key::Char('n') => {
                    let fwd = !self.backward;
                    self.search(fwd, 1);
                }
                Key::Char('N') => {
                    let fwd = self.backward;
                    self.search(fwd, 1);
                }
                Key::Char('=') | Key::Ctrl('g') => {
                    self.msg = format!(
                        "{} lines {}-{}/{}",
                        self.name,
                        self.top + 1,
                        (self.top + page).min(self.lines.len()),
                        self.lines.len()
                    );
                }
                Key::Char('-') => match term::wait_key() {
                    Key::Char('N') => self.numbers = !self.numbers,
                    Key::Char('S') => self.chop = !self.chop,
                    _ => {}
                },
                Key::Char('h') | Key::Char('H') | Key::F(1) => self.help(),
                Key::Ctrl('l') | Key::Char('r') | Key::Char('R') => {}
                _ => {}
            }
        }
    }
}

/// Split a line into screen rows of at most `width` columns. A wide character that
/// would straddle the edge starts the next row, as on a terminal.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let c = if c.is_control() { '?' } else if crate::unicode::is_raw(c) { '\u{fffd}' } else { c };
        let w = term::char_width(c);
        if used + w > width && used > 0 {
            rows.push(String::new());
            used = 0;
        }
        rows.last_mut().expect("there is always a row").push(c);
        used += w;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn wraps_by_screen_columns() {
        assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
        // 日本語 is six columns: a wide character never straddles the edge.
        assert_eq!(wrap("a日本語", 4), ["a日", "本語"]);
        assert_eq!(wrap("cafe\u{301}s", 4), ["cafe\u{301}", "s"]);
    }
}
