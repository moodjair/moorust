//! A Midnight Commander work-alike.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::applets::fmt_time;
use crate::cmds::{copy_recursive, move_path, remove_path};
use crate::regex::glob_match;
use crate::remote::{self, Remote};
use crate::subshell::Subshell;
use crate::unicode;
use crate::term::{
    self, is_tty_stdin, str_width, term_size, truncate_pad, truncate_width, write_out,
    AltScreenGuard, Key, RawModeGuard,
};
use crate::ui::{human, LineInput, RESET};

const NORMAL: &str = "\x1b[0;37;44m";
const DIR: &str = "\x1b[1;37;44m";
const TAGGED: &str = "\x1b[1;33;44m";
const CURSOR: &str = "\x1b[0;30;46m";
const BAR: &str = "\x1b[0;30;46m";
const DIALOG: &str = "\x1b[0;30;47m";
const DANGER: &str = "\x1b[1;37;41m";

#[derive(Clone, Copy)]
enum Action {
    Sort(Sort),
    Reverse,
    Reread,
    Key(Key),
    Select(bool),
    Invert,
    Chmod,
    Symlink,
    Link,
    Hidden,
    Separator,
}

type MenuItem = (&'static str, &'static str, Action);

const SEPARATOR: MenuItem = ("", "", Action::Separator);

const PANEL_MENU: &[MenuItem] = &[
    ("Sort by name", "", Action::Sort(Sort::Name)),
    ("Sort by extension", "", Action::Sort(Sort::Extension)),
    ("Sort by size", "", Action::Sort(Sort::Size)),
    ("Sort by modify time", "", Action::Sort(Sort::Time)),
    ("Reverse order", "", Action::Reverse),
    SEPARATOR,
    ("Remote link (ssh)...", "M-l", Action::Link),
    ("Reread", "^R", Action::Reread),
];

/// Title, screen column and entries of each drop-down.
const MENUS: [(&str, usize, &[MenuItem]); 5] = [
    ("Left", 2, PANEL_MENU),
    (
        "File",
        11,
        &[
            ("View", "F3", Action::Key(Key::F(3))),
            ("Edit", "F4", Action::Key(Key::F(4))),
            ("Copy", "F5", Action::Key(Key::F(5))),
            ("Rename/Move", "F6", Action::Key(Key::F(6))),
            ("Mkdir", "F7", Action::Key(Key::F(7))),
            ("Delete", "F8", Action::Key(Key::F(8))),
            ("Chmod", "^X c", Action::Chmod),
            ("Symlink", "^X s", Action::Symlink),
            SEPARATOR,
            ("Select group", "+", Action::Select(true)),
            ("Unselect group", "-", Action::Select(false)),
            ("Invert selection", "*", Action::Invert),
            SEPARATOR,
            ("Quit", "F10", Action::Key(Key::F(10))),
        ],
    ),
    (
        "Command",
        20,
        &[
            ("User menu", "F2", Action::Key(Key::F(2))),
            ("Swap panels", "^U", Action::Key(Key::Ctrl('u'))),
            ("Same directory", "M-i", Action::Key(Key::Alt('i'))),
            ("Switch panels on/off", "^O", Action::Key(Key::Ctrl('o'))),
            ("Help", "F1", Action::Key(Key::F(1))),
        ],
    ),
    (
        "Options",
        32,
        &[("Show hidden files", "M-.", Action::Hidden)],
    ),
    ("Right", 44, PANEL_MENU),
];

const HELP: &str = "\
 MooRust Commander

 F1   Help               F2   Command menu      F3   View file
 F4   Edit (nano)        F5   Copy              F6   Rename / move
 F7   Make directory     F8   Delete            F9   Menu
 F10  Quit               (no F-keys? press Esc, then 1..9 or 0)

 Tab            switch panel          Enter        open / run command line
 Insert  ^T     tag file              + - *        tag / untag pattern, invert
 ^S  M-s        quick search          ^R           reread
 ^U             swap panels           M-i          same directory in other panel
 M-.            show hidden files     ^O           show shell output
 M-Enter        copy name to command line
 ^X c           chmod                 ^X s         symlink in other panel

 Anything else you type goes to the command line.";

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Extension,
    Size,
    Time,
}

struct Entry {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: i64,
    mode: u32,
    marker: char,
}

struct Panel {
    cwd: PathBuf,
    entries: Vec<Entry>,
    selected: usize,
    scroll: usize,
    tagged: BTreeSet<String>,
    sort: Sort,
    reverse: bool,
    /// Set while the panel shows a directory on another machine (over ssh).
    remote: Option<Remote>,
    /// Where to go back to when the remote link is closed.
    local_dir: PathBuf,
    error: Option<String>,
}

fn read_entry(dir: &Path, name: String) -> Option<Entry> {
    let path = dir.join(unicode::to_os(&name));
    let link = fs::symlink_metadata(&path).ok()?;
    let target = fs::metadata(&path).ok();
    let m = target.as_ref().unwrap_or(&link);
    let t = m.file_type();
    let marker = if link.file_type().is_symlink() {
        if target.is_none() {
            '!'
        } else if m.is_dir() {
            '~'
        } else {
            '@'
        }
    } else if m.is_dir() {
        '/'
    } else if t.is_char_device() {
        '-'
    } else if t.is_block_device() {
        '+'
    } else if t.is_socket() {
        '='
    } else if t.is_fifo() {
        '|'
    } else if m.mode() & 0o111 != 0 {
        '*'
    } else {
        ' '
    };
    Some(Entry {
        name,
        is_dir: m.is_dir(),
        size: m.len(),
        mtime: m.mtime(),
        mode: m.mode(),
        marker,
    })
}

impl Panel {
    fn new(cwd: PathBuf) -> Panel {
        let mut p = Panel {
            local_dir: cwd.clone(),
            remote: None,
            error: None,
            cwd,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
            tagged: BTreeSet::new(),
            sort: Sort::Name,
            reverse: false,
        };
        p.reload(false);
        p
    }

    fn reload(&mut self, hidden: bool) {
        let current = self.current().map(|e| e.name.clone());
        let mut v: Vec<Entry> = if let Some(r) = &self.remote {
            match r.list(&self.cwd) {
                Ok(list) => list
                    .into_iter()
                    .filter(|e| hidden || !e.name.starts_with('.'))
                    .map(|e| Entry {
                        marker: if e.is_dir { '/' } else if e.mode & 0o111 != 0 { '*' } else { ' ' },
                        name: e.name,
                        is_dir: e.is_dir,
                        size: e.size,
                        mtime: e.mtime,
                        mode: e.mode,
                    })
                    .collect(),
                Err(e) => {
                    self.error = Some(e.to_string());
                    Vec::new()
                }
            }
        } else {
            fs::read_dir(&self.cwd)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| unicode::from_os(&e.file_name()))
                .filter(|n| hidden || !n.starts_with('.'))
                .filter_map(|n| read_entry(&self.cwd, n))
                .collect()
        };
        let (sort, reverse) = (self.sort, self.reverse);
        v.sort_by(|a, b| {
            let ext = |n: &str| n.rsplit_once('.').map(|x| x.1.to_string()).unwrap_or_default();
            let ord = match sort {
                Sort::Name => std::cmp::Ordering::Equal,
                Sort::Extension => ext(&a.name).cmp(&ext(&b.name)),
                Sort::Size => a.size.cmp(&b.size),
                Sort::Time => a.mtime.cmp(&b.mtime),
            }
            .then_with(|| a.name.cmp(&b.name));
            let ord = if reverse { ord.reverse() } else { ord };
            b.is_dir.cmp(&a.is_dir).then(ord)
        });
        if self.remote.is_some() {
            // The first "/" of a remote tree leads back to the local directory.
            v.insert(0, Entry { name: "..".into(), is_dir: true, size: 0, mtime: 0, mode: 0o755, marker: '/' });
        } else if self.cwd.parent().is_some() {
            if let Some(mut up) = read_entry(&self.cwd, "..".into()) {
                up.marker = '/';
                v.insert(0, up);
            }
        }
        self.entries = v;
        let names: BTreeSet<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
        self.tagged.retain(|t| names.contains(t.as_str()));
        match current.and_then(|c| self.entries.iter().position(|e| e.name == c)) {
            Some(i) => self.selected = i,
            None => self.selected = self.selected.min(self.entries.len().saturating_sub(1)),
        }
    }

    fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    fn select_name(&mut self, name: &str) {
        if let Some(i) = self.entries.iter().position(|e| e.name == name) {
            self.selected = i;
        }
    }

    fn chdir(&mut self, to: &Path, hidden: bool) -> io::Result<()> {
        let target = match &self.remote {
            Some(r) => {
                let t = remote::join(&self.cwd, to);
                r.list(&t)?;
                t
            }
            None => {
                let t = fs::canonicalize(self.cwd.join(to))?;
                fs::read_dir(&t)?;
                t
            }
        };
        // Going up leaves the cursor on the directory we came from.
        let came_from = (self.cwd.parent() == Some(&target))
            .then(|| self.cwd.file_name().map(unicode::from_os))
            .flatten();
        self.cwd = target;
        self.entries.clear();
        self.tagged.clear();
        self.selected = 0;
        self.scroll = 0;
        self.reload(hidden);
        if let Some(n) = came_from {
            self.select_name(&n);
        }
        Ok(())
    }

    /// Tagged files, or else the one under the cursor.
    fn targets(&self) -> Vec<String> {
        if !self.tagged.is_empty() {
            return self.tagged.iter().cloned().collect();
        }
        match self.current() {
            Some(e) if e.name != ".." => vec![e.name.clone()],
            _ => Vec::new(),
        }
    }
}

/// Absolute form of a destination that may not exist yet.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(path) {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(d), Some(n)) => resolve(d).join(n),
        _ => path.to_path_buf(),
    }
}

/// Copying or moving something onto or into itself would destroy it or recurse forever.
fn is_inside(src: &Path, dst: &Path) -> bool {
    resolve(dst).starts_with(resolve(src))
}

struct Mc {
    panels: [Panel; 2],
    active: usize,
    hidden: bool,
    command: LineInput,
    history: Vec<String>,
    history_at: usize,
    message: String,
    quick: Option<String>,
    prefix_x: bool,
    quit: bool,
    raw: Option<RawModeGuard>,
    /// The shell shown by Ctrl+O.
    subshell: Option<Subshell>,
    /// Hide what is typed in the input box (passwords).
    mask: bool,
}

/// Centred dialog box. Returns the screen position of the first body line.
fn dialog_frame(f: &mut String, title: &str, body: &[String], style: &str) -> (usize, usize) {
    let (cols, rows) = term_size();
    let inner = body
        .iter()
        .map(|l| str_width(l))
        .chain([str_width(title) + 2, 46])
        .max()
        .unwrap_or(46)
        .min(cols.saturating_sub(4));
    let top = rows.saturating_sub(body.len() + 2) / 2 + 1;
    let left = cols.saturating_sub(inner + 4) / 2 + 1;
    let title = truncate_width(&format!(" {} ", title), inner);
    let bar = inner + 2 - str_width(&title);
    f.push_str(&format!(
        "\x1b[{};{}H{}┌{}{}{}┐",
        top,
        left,
        style,
        "─".repeat(bar / 2),
        title,
        "─".repeat(bar - bar / 2)
    ));
    for (i, line) in body.iter().enumerate() {
        f.push_str(&format!(
            "\x1b[{};{}H│ {} │",
            top + 1 + i,
            left,
            truncate_pad(line, inner)
        ));
    }
    f.push_str(&format!(
        "\x1b[{};{}H└{}┘{}",
        top + 1 + body.len(),
        left,
        "─".repeat(inner + 2),
        RESET
    ));
    (top + 1, left + 2)
}

impl Mc {
    fn panel(&mut self) -> &mut Panel {
        &mut self.panels[self.active]
    }

    fn reload(&mut self) {
        for p in &mut self.panels {
            p.reload(self.hidden);
        }
        let errors: Vec<String> = self.panels.iter_mut().filter_map(|p| p.error.take()).collect();
        for e in errors {
            self.error(e);
        }
    }

    // ───────────── drawing ─────────────

    fn list_height() -> usize {
        term_size().1.saturating_sub(8).max(1)
    }

    fn draw_panel(&mut self, f: &mut String, i: usize, left: usize, width: usize) {
        let height = Self::list_height();
        let active = i == self.active;
        let p = &mut self.panels[i];
        if p.selected < p.scroll {
            p.scroll = p.selected;
        }
        if p.selected >= p.scroll + height {
            p.scroll = p.selected + 1 - height;
        }
        let inner = width.saturating_sub(2).max(10);
        // Name│Size│Modify time, dropping columns on narrow screens.
        let time_w = if inner >= 36 { 12 } else { 0 };
        let size_w = if inner >= 22 { 7 } else { 0 };
        let name_w = inner - time_w - size_w - (time_w > 0) as usize - (size_w > 0) as usize;
        let columns = |name: &str, size: &str, time: &str, sep: &str| {
            let mut s = truncate_pad(name, name_w);
            if size_w > 0 {
                s.push_str(&format!("{}{:>w$}", sep, size, w = size_w));
            }
            if time_w > 0 {
                s.push_str(&format!("{}{:<w$}", sep, time, w = time_w));
            }
            s
        };

        let path = match &p.remote {
            Some(r) => format!("{}:{}", r.label(), p.cwd.display()),
            None => p.cwd.display().to_string(),
        };
        let shown: String = if str_width(&path) > inner.saturating_sub(3) {
            let skip = path.chars().count() + 4 - inner.min(path.chars().count() + 4);
            format!("~{}", path.chars().skip(skip).collect::<String>())
        } else {
            path
        };
        let title = format!(" {} ", shown);
        let fill = inner.saturating_sub(str_width(&title) + 1);
        f.push_str(&format!(
            "\x1b[2;{}H{}┌─{}{}{}{}┐",
            left,
            NORMAL,
            if active { CURSOR } else { NORMAL },
            truncate_width(&title, inner.saturating_sub(1)),
            NORMAL,
            "─".repeat(fill)
        ));
        let header = columns(" Name", "Size", "Modify time", "│");
        f.push_str(&format!("\x1b[3;{}H│{}{}{}│", left, TAGGED, header, NORMAL));

        for r in 0..height {
            f.push_str(&format!("\x1b[{};{}H{}│", 4 + r, left, NORMAL));
            let idx = p.scroll + r;
            match p.entries.get(idx) {
                Some(e) => {
                    let tagged = p.tagged.contains(&e.name);
                    let style = if active && idx == p.selected {
                        if tagged {
                            "\x1b[1;33;46m"
                        } else {
                            CURSOR
                        }
                    } else if tagged {
                        TAGGED
                    } else if e.is_dir {
                        DIR
                    } else if e.marker == '*' {
                        "\x1b[1;32;44m"
                    } else if e.marker == '!' {
                        "\x1b[1;31;44m"
                    } else {
                        NORMAL
                    };
                    let size = if e.name == ".." {
                        "UP--DIR".to_string()
                    } else if e.size >= 10_000_000 {
                        human(e.size)
                    } else {
                        e.size.to_string()
                    };
                    let name = format!("{}{}", e.marker, e.name);
                    let time = fmt_time(e.mtime, "%b %e %H:%M");
                    f.push_str(style);
                    f.push_str(&columns(&name, &size, &time, "│"));
                }
                None => f.push_str(&columns("", "", "", "│")),
            }
            f.push_str(&format!("{}│", NORMAL));
        }

        // Footer: current file or tag summary.
        f.push_str(&format!(
            "\x1b[{};{}H{}├{}┤",
            4 + height,
            left,
            NORMAL,
            "─".repeat(inner)
        ));
        let info = if !p.tagged.is_empty() {
            let bytes: u64 = p
                .entries
                .iter()
                .filter(|e| p.tagged.contains(&e.name) && !e.is_dir)
                .map(|e| e.size)
                .sum();
            format!("{} in {} tagged file(s)", human(bytes), p.tagged.len())
        } else {
            match p.current() {
                Some(e) => format!("{:04o} {}{}", e.mode & 0o7777, e.marker, e.name),
                None => String::new(),
            }
        };
        f.push_str(&format!(
            "\x1b[{};{}H│{}│",
            5 + height,
            left,
            truncate_pad(&info, inner)
        ));
        let free = rustix::fs::statvfs(&p.cwd)
            .ok()
            .filter(|_| p.remote.is_none())
            .map(|s| {
                format!(
                    " {}/{} free ",
                    human(s.f_bavail * s.f_frsize),
                    human(s.f_blocks * s.f_frsize)
                )
            })
            .unwrap_or_default();
        let free = truncate_width(&free, inner);
        f.push_str(&format!(
            "\x1b[{};{}H└{}{}─┘{}",
            6 + height,
            left,
            "─".repeat(inner.saturating_sub(str_width(&free) + 1)),
            free,
            RESET
        ));
    }

    fn screen(&mut self) -> String {
        let (cols, rows) = term_size();
        let mut f = String::from("\x1b[?25l\x1b[H");
        f.push_str(BAR);
        f.push_str(&truncate_pad(
            "  Left     File     Command     Options     Right            (F9)",
            cols,
        ));
        f.push_str(RESET);
        let half = cols / 2;
        self.draw_panel(&mut f, 0, 1, half);
        self.draw_panel(&mut f, 1, half + 1, cols - half);

        f.push_str(&format!("\x1b[{};1H\x1b[2K", rows - 1));
        let hint = if let Some(q) = &self.quick {
            format!("Search: {}", q)
        } else {
            let host = rustix::system::uname().nodename().to_string_lossy().into_owned();
            let p = &self.panels[self.active];
            match &p.remote {
                Some(r) => format!("{}:{}# ", r.label(), p.cwd.display()),
                None => format!("root@{}:{}# ", host, p.cwd.display()),
            }
        };
        // Message line sits above the key bar only when there is something to say.
        let prompt = if self.message.is_empty() || !self.command.buf.is_empty() {
            truncate_width(&hint, cols.saturating_sub(10))
        } else {
            truncate_width(&self.message, cols.saturating_sub(2))
        };
        f.push_str(&prompt);
        let used = str_width(&prompt);
        let (view, at) = self.command.view(cols.saturating_sub(used + 1).max(1));
        f.push_str(&view);

        f.push_str(&format!("\x1b[{};1H\x1b[2K", rows));
        let labels = [
            "Help", "Menu", "View", "Edit", "Copy", "RenMov", "Mkdir", "Delete", "PullDn", "Quit",
        ];
        let cell = (cols / labels.len()).max(8);
        for (i, label) in labels.iter().enumerate() {
            if (i + 1) * cell > cols {
                break;
            }
            f.push_str(&format!(
                "{}{:>2}{}{}",
                RESET,
                i + 1,
                BAR,
                truncate_pad(label, cell - 2)
            ));
        }
        f.push_str(RESET);
        f.push_str(&format!("\x1b[{};{}H\x1b[?25h", rows - 1, used + at + 1));
        f
    }

    fn draw(&mut self) {
        let f = self.screen();
        write_out(&f);
    }

    // ───────────── dialogs ─────────────

    fn input_box(&mut self, title: &str, label: &str, initial: &str) -> Option<String> {
        let mut input = LineInput::new(initial);
        loop {
            let mut f = self.screen();
            let width = term_size().0.saturating_sub(12).clamp(20, 70);
            let (view, at) = input.view(width);
            let view = if self.mask { "*".repeat(view.chars().count()) } else { view };
            let body = vec![
                label.to_string(),
                truncate_pad(&view, width),
                "Enter = OK    Esc = Cancel".to_string(),
            ];
            let (row, col) = dialog_frame(&mut f, title, &body, DIALOG);
            f.push_str(&format!("\x1b[{};{}H", row + 1, col + at));
            write_out(&f);
            match term::wait_key() {
                Key::Enter => return Some(input.text()),
                Key::Esc | Key::Ctrl('c') | Key::F(10) => return None,
                k => {
                    input.handle(k);
                }
            }
        }
    }

    /// Pick one of `choices` by its first letter or with the arrows.
    fn choose(&mut self, title: &str, lines: &[String], choices: &[&str]) -> Option<usize> {
        let mut at = 0;
        loop {
            let mut f = self.screen();
            let buttons: String = choices
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    if i == at {
                        format!("[< {} >] ", c)
                    } else {
                        format!("[ {} ] ", c)
                    }
                })
                .collect();
            let mut body = lines.to_vec();
            body.push(String::new());
            body.push(buttons);
            dialog_frame(&mut f, title, &body, DANGER);
            f.push_str("\x1b[?25l");
            write_out(&f);
            match term::wait_key() {
                Key::Enter => return Some(at),
                Key::Esc | Key::Ctrl('c') | Key::F(10) => return None,
                Key::Left | Key::ShiftTab => at = (at + choices.len() - 1) % choices.len(),
                Key::Right | Key::Tab => at = (at + 1) % choices.len(),
                Key::Char(c) => {
                    let found = choices.iter().position(|x| {
                        x.chars()
                            .next()
                            .is_some_and(|f| f.eq_ignore_ascii_case(&c))
                    });
                    if found.is_some() {
                        return found;
                    }
                }
                _ => {}
            }
        }
    }

    fn menu(&mut self, title: &str, items: &[&str]) -> Option<usize> {
        let mut at = 0usize;
        let visible = term_size().1.saturating_sub(6).max(3);
        loop {
            let mut f = self.screen();
            let from = at.saturating_sub(visible - 1);
            let body: Vec<String> = items
                .iter()
                .enumerate()
                .skip(from)
                .take(visible)
                .map(|(i, s)| format!("{} {}", if i == at { ">" } else { " " }, s))
                .collect();
            dialog_frame(&mut f, title, &body, DIALOG);
            f.push_str("\x1b[?25l");
            write_out(&f);
            match term::wait_key() {
                Key::Up => at = (at + items.len() - 1) % items.len(),
                Key::Down => at = (at + 1) % items.len(),
                Key::Enter => return Some(at),
                Key::Esc | Key::Ctrl('c') | Key::F(9) | Key::F(10) => return None,
                _ => {}
            }
        }
    }

    fn error(&mut self, text: String) {
        self.choose("Error", &[text], &["Dismiss"]);
    }

    fn show_help(&mut self) {
        let mut f = String::from("\x1b[?25l\x1b[0m\x1b[H\x1b[2J");
        for line in HELP.lines().take(term_size().1 - 2) {
            f.push_str(line);
            f.push_str("\r\n");
        }
        f.push_str("\r\n Press any key to return.");
        write_out(&f);
        term::wait_key();
    }

    // ───────────── running other programs ─────────────

    /// Leave full-screen mode, run `f` on the normal screen, then come back.
    fn outside(&mut self, f: impl FnOnce()) {
        write_out("\x1b[0m\x1b[?25h\x1b[?1049l");
        self.raw = None;
        f();
        self.raw = RawModeGuard::acquire().ok();
        write_out("\x1b[?1049h\x1b[2J");
    }

    fn run_command(&mut self, line: String) {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(&"cd") = words.first() {
            let to = words.get(1).copied().unwrap_or("/root");
            if words.get(1).is_some() && remote::parse(to).is_some() {
                self.link(Some(to.to_string()));
                return;
            }
            if self.panels[self.active].remote.is_some() && (words.len() == 1 || to == "local") {
                self.unlink();
                return;
            }
            let hidden = self.hidden;
            if let Err(e) = self.panel().chdir(Path::new(to), hidden) {
                self.error(format!("cd {}: {}", to, e));
            }
            return;
        }
        if matches!(words.first(), Some(&"exit")) {
            return;
        }
        if self.panels[self.active].remote.is_some() {
            self.error("Commands run on this machine. Ctrl+O opens a shell on the remote one.".into());
            return;
        }
        let cwd = self.panels[self.active].cwd.clone();
        self.outside(|| {
            println!("# {}", line);
            let shell = std::env::current_exe().unwrap_or_else(|_| "/bin/sh".into());
            // Ctrl+C must stop the command, not the file manager.
            // SAFETY: setting a signal disposition; the child restores the default.
            unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
            let mut cmd = Command::new(shell);
            cmd.arg0("sh").arg("-c").arg(&line).current_dir(&cwd);
            // SAFETY: signal() is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    Ok(())
                });
            }
            if let Err(e) = cmd.status() {
                eprintln!("mc: {}", e);
            }
            // SAFETY: as above.
            unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
            println!("\nPress Enter to continue...");
            if let Ok(_raw) = RawModeGuard::acquire() {
                while !matches!(term::wait_key(), Key::Enter | Key::Esc | Key::Char(' ')) {}
            }
        });
        self.reload();
    }

    fn view_or_edit(&mut self, edit: bool) {
        let p = &self.panels[self.active];
        let Some(e) = p.current() else { return };
        if e.is_dir {
            return;
        }
        if p.remote.is_some() {
            self.remote_view_or_edit(edit);
            return;
        }
        // Devices and pipes would block or never end.
        let path = p.cwd.join(unicode::to_os(&e.name));
        if !fs::metadata(&path).map(|m| m.is_file()).unwrap_or(edit) {
            self.error("Not a regular file".into());
            return;
        }
        let path = unicode::from_os(path.as_os_str());
        if edit {
            let mut status = 0;
            self.outside(|| status = crate::nano::run_nano(Some(&path)));
            if status != 0 {
                self.error(format!("Cannot edit {} (binary or unreadable)", path));
            }
        } else if crate::fbview::is_image(&path) {
            if let Err(e) = crate::fbview::show(&path) {
                self.error(format!("{}: {}", path, e));
            }
            // The text screen is drawn again from scratch.
            write_out("\x1b[0m\x1b[2J");
        } else if is_text(&path) {
            // Like the editor, but read-only; q or F10 comes back.
            self.outside(|| {
                crate::nano::run_nano_args(&["-v", &path]);
            });
        } else if let Err(e) = crate::viewer::view(&path) {
            self.error(format!("{}: {}", path, e));
        }
        self.reload();
    }

    /// Fetch the file, look at or change it, and send it back if it was changed.
    fn remote_view_or_edit(&mut self, edit: bool) {
        let p = &self.panels[self.active];
        let (Some(r), Some(e)) = (p.remote.clone(), p.current()) else { return };
        let (name, path) = (e.name.clone(), p.cwd.join(unicode::to_os(&e.name)));
        let dir = std::env::temp_dir().join(format!("mc-ssh-{}", std::process::id()));
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
        }
        let local = dir.join(unicode::to_os(&name));
        self.message = format!("Downloading {}...", name);
        self.draw();
        if let Err(err) = r.download(&path, &local) {
            self.error(format!("{}: {}", name, err));
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let before = fs::read(&local).unwrap_or_default();
        let lp = unicode::from_os(local.as_os_str());
        if edit {
            let mut status = 0;
            self.outside(|| status = crate::nano::run_nano(Some(&lp)));
            if status != 0 {
                self.error(format!("Cannot edit {} (binary or unreadable)", name));
            } else if fs::read(&local).unwrap_or_default() != before {
                match r.upload(&local, &path) {
                    Ok(()) => self.message = format!("{} saved on {}", name, r.label()),
                    Err(err) => self.error(format!("Cannot save {}: {}", name, err)),
                }
            }
        } else if is_text(&lp) {
            self.outside(|| {
                crate::nano::run_nano_args(&["-v", &lp]);
            });
        } else if let Err(err) = crate::viewer::view(&lp) {
            self.error(format!("{}: {}", name, err));
        }
        let _ = fs::remove_dir_all(&dir);
        self.reload();
    }

    /// Open a remote directory in the active panel.
    fn link(&mut self, target: Option<String>) {
        let text = match target {
            Some(t) => t,
            None => match self.input_box("Remote link", "ssh://user@host[:port][/path]", "") {
                Some(t) if !t.trim().is_empty() => t.trim().to_string(),
                _ => return,
            },
        };
        let Some((mut r, path)) = remote::parse(&text) else {
            self.error(format!("Not a remote address: {}", text));
            return;
        };
        let path = remote::join(Path::new("/"), Path::new(&path));
        self.message = format!("Connecting to {}...", r.label());
        self.draw();
        let mut result = r.list(&path);
        // A server seen for the first time: show its fingerprint and ask.
        let unknown = result.as_ref().err().map(|e| e.to_string()).filter(|m| m.contains("is not known"));
        if let Some(message) = unknown {
            let lines = [message, "Trust this server and continue?".to_string()];
            if self.choose("New host key", &lines, &["No", "Yes"]) != Some(1) {
                return;
            }
            r.accept_new = true;
            result = r.list(&path);
            r.accept_new = false;
        }
        if result.as_ref().err().is_some_and(|e| e.to_string().contains("password needed")) {
            self.mask = true;
            let pw = self.input_box("Password", &format!("{}'s password:", r.label()), "");
            self.mask = false;
            let Some(pw) = pw else { return };
            r.password = Some(pw);
            self.message = format!("Connecting to {}...", r.label());
            self.draw();
            result = r.list(&path);
        }
        if let Err(e) = result {
            self.error(format!("{}: {}", r.label(), e));
            return;
        }
        let hidden = self.hidden;
        let p = self.panel();
        if p.remote.is_none() {
            p.local_dir = p.cwd.clone();
        }
        p.remote = Some(r);
        p.cwd = path;
        p.entries.clear();
        p.tagged.clear();
        p.selected = 0;
        p.scroll = 0;
        p.reload(hidden);
    }

    /// Close the remote link; the panel goes back to the local directory.
    fn unlink(&mut self) {
        let hidden = self.hidden;
        let p = self.panel();
        p.remote = None;
        p.cwd = p.local_dir.clone();
        p.entries.clear();
        p.tagged.clear();
        p.selected = 0;
        p.scroll = 0;
        p.reload(hidden);
    }

    /// Copy or move files between a remote panel and a local one (files only).
    fn remote_transfer(&mut self, rename: bool) {
        let (a, b) = (self.active, 1 - self.active);
        let (src, dst) = (self.panels[a].remote.clone(), self.panels[b].remote.clone());
        if src.is_some() && dst.is_some() {
            self.error("Copy to a local folder first: two remote panels are not supported".into());
            return;
        }
        let names = self.panels[a].targets();
        if names.is_empty() {
            return;
        }
        let verb = if rename { "Move" } else { "Copy" };
        let (from, to) = (self.panels[a].cwd.clone(), self.panels[b].cwd.clone());
        let line = match names.as_slice() {
            [n] => format!("{} \"{}\" to {}?", verb, n, to.display()),
            _ => format!("{} {} files to {}?", verb, names.len(), to.display()),
        };
        if self.choose(verb, &[line], &["Yes", "No"]) != Some(0) {
            return;
        }
        let (mut overwrite_all, mut done) = (false, 0);
        for name in &names {
            if self.panels[a].entries.iter().any(|e| e.name == *name && e.is_dir) {
                self.error(format!("\"{}\" is a directory: only files can be copied to or from a remote panel", name));
                continue;
            }
            if self.panels[b].entries.iter().any(|e| e.name == *name) && !overwrite_all {
                let lines = [format!("{} already exists", to.join(unicode::to_os(name)).display())];
                match self.choose("Overwrite?", &lines, &["Yes", "No", "All"]) {
                    Some(0) => {}
                    Some(2) => overwrite_all = true,
                    Some(1) => continue,
                    _ => break,
                }
            }
            self.message = format!("{}: {}", verb, name);
            self.draw();
            let (s, d) = (from.join(unicode::to_os(name)), to.join(unicode::to_os(name)));
            let result = match (&src, &dst) {
                (Some(r), None) => r.download(&s, &d),
                (None, Some(r)) => r.upload(&s, &d),
                _ => Ok(()),
            }
            .and_then(|()| match (&src, rename) {
                (Some(r), true) => r.remove(&s),
                (None, true) => fs::remove_file(&s),
                _ => Ok(()),
            });
            match result {
                Ok(()) => done += 1,
                Err(e) => self.error(format!("{} {}: {}", verb, name, e)),
            }
        }
        self.panel().tagged.clear();
        self.reload();
        self.message = format!("{}: {} file(s) done", verb, done);
    }

    // ───────────── file operations ─────────────

    fn transfer(&mut self, rename: bool) {
        if self.panels.iter().any(|p| p.remote.is_some()) {
            self.remote_transfer(rename);
            return;
        }
        let names = self.panels[self.active].targets();
        if names.is_empty() {
            return;
        }
        let from = self.panels[self.active].cwd.clone();
        let other = self.panels[1 - self.active].cwd.clone();
        let verb = if rename { "Move" } else { "Copy" };
        let label = match names.as_slice() {
            [n] => format!("{} \"{}\" to:", verb, n),
            _ => format!("{} {} files/directories to:", verb, names.len()),
        };
        let initial = format!("{}/", other.display().to_string().trim_end_matches('/'));
        let Some(answer) = self.input_box(verb, &label, &initial) else {
            return;
        };
        if answer.is_empty() {
            return;
        }
        let dest = from.join(&answer);
        if names.len() > 1 && !dest.is_dir() {
            self.error(format!("{} is not a directory", dest.display()));
            return;
        }
        let (mut overwrite_all, mut skip_all, mut done) = (false, false, 0);
        for name in &names {
            let src = from.join(unicode::to_os(name));
            let target = if dest.is_dir() {
                dest.join(unicode::to_os(name))
            } else {
                dest.clone()
            };
            if is_inside(&src, &target) {
                self.error(format!("Cannot {} \"{}\" into itself", verb.to_lowercase(), name));
                continue;
            }
            if fs::symlink_metadata(&target).is_ok() && !overwrite_all {
                if skip_all {
                    continue;
                }
                let lines = [format!("{} already exists", target.display())];
                match self.choose("Overwrite?", &lines, &["Yes", "No", "All", "Skip all"]) {
                    Some(0) => {}
                    Some(1) => continue,
                    Some(2) => overwrite_all = true,
                    Some(3) => {
                        skip_all = true;
                        continue;
                    }
                    _ => break,
                }
            }
            self.message = format!("{}: {}", verb, name);
            self.draw();
            let result = if rename {
                move_path(&src, &target)
            } else {
                copy_recursive(&src, &target)
            };
            match result {
                Ok(()) => done += 1,
                Err(e) => self.error(format!("{} {}: {}", verb, name, e)),
            }
        }
        self.panel().tagged.clear();
        self.reload();
        self.message = format!("{}: {} item(s) done", verb, done);
    }

    fn delete(&mut self) {
        let names = self.panels[self.active].targets();
        if names.is_empty() {
            return;
        }
        let what = match names.as_slice() {
            [n] => format!("Delete \"{}\"?", n),
            _ => format!("Delete {} files/directories?", names.len()),
        };
        // "No" comes first so that a stray Enter does not delete anything.
        if self.choose("Delete", &[what], &["No", "Yes"]) != Some(1) {
            return;
        }
        let from = self.panels[self.active].cwd.clone();
        let remote = self.panels[self.active].remote.clone();
        let mut delete_all = false;
        for name in &names {
            let path = from.join(unicode::to_os(name));
            if let Some(r) = &remote {
                if let Err(e) = r.remove(&path) {
                    self.error(format!("{}: {}", name, e));
                }
                continue;
            }
            let full = !delete_all
                && path.is_dir()
                && !path.is_symlink()
                && fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some());
            if full {
                let lines = [format!("\"{}\" is not empty. Delete recursively?", name)];
                match self.choose("Delete", &lines, &["No", "Yes", "All"]) {
                    Some(1) => {}
                    Some(2) => delete_all = true,
                    Some(0) => continue,
                    _ => break,
                }
            }
            if let Err(e) = remove_path(&path, true, false) {
                self.error(format!("{}: {}", name, e));
            }
        }
        self.panel().tagged.clear();
        self.reload();
    }

    fn mkdir(&mut self) {
        let Some(name) = self.input_box("Create a new Directory", "Enter directory name:", "")
        else {
            return;
        };
        if name.is_empty() {
            return;
        }
        let path = self.panels[self.active].cwd.join(unicode::to_os(&name));
        let made = match self.panels[self.active].remote.clone() {
            Some(r) => r.mkdir(&path),
            None => fs::create_dir_all(&path),
        };
        if let Err(e) = made {
            self.error(format!("{}: {}", name, e));
        }
        self.reload();
        self.panel().select_name(&name);
    }

    fn chmod(&mut self) {
        if self.panels[self.active].remote.is_some() {
            self.error("Not available on a remote panel".into());
            return;
        }
        let names = self.panels[self.active].targets();
        let Some(first) = names.first() else { return };
        let from = self.panels[self.active].cwd.clone();
        let current = fs::metadata(from.join(first))
            .map(|m| format!("{:o}", m.mode() & 0o7777))
            .unwrap_or_default();
        let Some(text) = self.input_box("Chmod", "Octal permissions:", &current) else {
            return;
        };
        let Some(mode) = u32::from_str_radix(&text, 8).ok().filter(|m| *m <= 0o7777) else {
            self.error(format!("Invalid mode '{}'", text));
            return;
        };
        for n in &names {
            if let Err(e) = fs::set_permissions(from.join(n), fs::Permissions::from_mode(mode)) {
                self.error(format!("{}: {}", n, e));
            }
        }
        self.reload();
    }

    fn symlink(&mut self) {
        if self.panels[self.active].remote.is_some() {
            self.error("Not available on a remote panel".into());
            return;
        }
        let Some(name) = self.panels[self.active].targets().first().cloned() else {
            return;
        };
        let target = self.panels[self.active].cwd.join(unicode::to_os(&name));
        let initial = self.panels[1 - self.active].cwd.join(unicode::to_os(&name));
        let Some(link) = self.input_box(
            "Symbolic link",
            "Symbolic link filename:",
            &initial.to_string_lossy(),
        ) else {
            return;
        };
        let link = self.panels[self.active].cwd.join(link);
        if let Err(e) = std::os::unix::fs::symlink(&target, &link) {
            self.error(format!("{}: {}", link.display(), e));
        }
        self.reload();
    }

    fn tag_pattern(&mut self, tag: bool) {
        let title = if tag { "Select" } else { "Unselect" };
        let Some(pat) = self.input_box(title, "Pattern:", "*") else {
            return;
        };
        let p = self.panel();
        for e in p.entries.iter().filter(|e| e.name != "..") {
            if glob_match(&pat, &e.name) {
                if tag {
                    p.tagged.insert(e.name.clone());
                } else {
                    p.tagged.remove(&e.name);
                }
            }
        }
    }

    fn invert_tags(&mut self) {
        let p = self.panel();
        for e in p.entries.iter().filter(|e| e.name != "..") {
            if !p.tagged.remove(&e.name) {
                p.tagged.insert(e.name.clone());
            }
        }
    }

    /// The menu bar with its drop-down lists. `at` is the menu opened first.
    fn pulldown(&mut self, mut at: usize) {
        let mut item = 0;
        let action = loop {
            let (title, column, entries) = &MENUS[at];
            let mut f = self.screen();
            let width = entries.iter().map(|e| e.0.len() + e.1.len() + 3).max().unwrap_or(10);
            let left = (*column).min(term_size().0.saturating_sub(width + 4));
            f.push_str(&format!("\x1b[1;{}H\x1b[0;37;40m {} {}", column, title, BAR));
            f.push_str(&format!("\x1b[2;{}H┌{}┐", left, "─".repeat(width)));
            for (i, (label, key, _)) in entries.iter().enumerate() {
                f.push_str(&format!("\x1b[{};{}H", 3 + i, left));
                if label.is_empty() {
                    f.push_str(&format!("├{}┤", "─".repeat(width)));
                } else {
                    let text = format!(" {:<w$}{} ", label, key, w = width - 2 - key.len());
                    let style = if i == item { "\x1b[0;37;40m" } else { BAR };
                    f.push_str(&format!("│{}{}{}│", style, text, BAR));
                }
            }
            f.push_str(&format!(
                "\x1b[{};{}H└{}┘{}\x1b[?25l",
                3 + entries.len(),
                left,
                "─".repeat(width),
                RESET
            ));
            write_out(&f);

            let n = entries.len();
            let step = |mut i: usize, down: bool| loop {
                i = (i + if down { 1 } else { n - 1 }) % n;
                if !entries[i].0.is_empty() {
                    return i;
                }
            };
            match term::wait_key() {
                Key::Up => item = step(item, false),
                Key::Down => item = step(item, true),
                Key::Left => (at, item) = ((at + MENUS.len() - 1) % MENUS.len(), 0),
                Key::Right | Key::Tab => (at, item) = ((at + 1) % MENUS.len(), 0),
                Key::Enter => break entries[item].2,
                Key::Esc | Key::Ctrl('c') | Key::F(9) | Key::F(10) => return,
                _ => {
                    if term::eof() {
                        return;
                    }
                }
            }
        };
        let panel = if at == 0 { 0 } else if at == MENUS.len() - 1 { 1 } else { self.active };
        match action {
            Action::Sort(sort) => self.set_sort(panel, sort),
            Action::Reverse => {
                self.panels[panel].reverse ^= true;
                self.panels[panel].reload(self.hidden);
            }
            Action::Reread => self.reload(),
            Action::Key(key) => {
                self.key(key);
            }
            Action::Select(tag) => self.tag_pattern(tag),
            Action::Invert => self.invert_tags(),
            Action::Chmod => self.chmod(),
            Action::Symlink => self.symlink(),
            Action::Link => self.link(None),
            Action::Hidden => self.toggle_hidden(),
            Action::Separator => {}
        }
    }

    fn set_sort(&mut self, panel: usize, sort: Sort) {
        self.panels[panel].sort = sort;
        self.panels[panel].reload(self.hidden);
    }

    fn swap(&mut self) {
        self.panels.swap(0, 1);
    }

    fn toggle_hidden(&mut self) {
        self.hidden = !self.hidden;
        self.reload();
    }

    /// Ctrl+O: the shell behind the panels, in the directory shown. It keeps running.
    fn shell_screen(&mut self) {
        let here = self.panels[self.active].cwd.clone();
        if let Some(r) = self.panels[self.active].remote.clone() {
            // A login on the remote machine, in the directory shown.
            self.outside(|| {
                println!("# ssh {}", r.label());
                if let Err(e) = r.login(&here).status() {
                    eprintln!("mc: ssh: {}", e);
                }
            });
            self.reload();
            return;
        }
        let mut shell = match self.subshell.take().and_then(|mut s| s.alive().then_some(s)) {
            Some(mut s) => {
                s.change_directory(&here);
                s
            }
            None => match Subshell::start(&here) {
                Ok(s) => s,
                Err(e) => {
                    self.error(format!("Cannot start a shell: {}", e));
                    return;
                }
            },
        };
        let mut running = true;
        self.outside(|| running = shell.show());
        if running {
            if let Some(dir) = shell.directory().filter(|d| *d != here) {
                let hidden = self.hidden;
                let _ = self.panel().chdir(&dir, hidden);
            }
            self.subshell = Some(shell);
        }
        self.reload();
    }

    fn user_menu(&mut self) {
        let items = [
            "Disk usage of selection (du -sh)",
            "Show file details (stat)",
            "Count lines (wc -l)",
            "SHA-256 checksum",
            "Network interfaces (ifconfig)",
        ];
        let Some(i) = self.menu("User menu", &items) else {
            return;
        };
        let quoted: Vec<String> = self.panels[self.active]
            .targets()
            .iter()
            .map(|n| format!("'{}'", n.replace('\'', "'\\''")))
            .collect();
        let files = quoted.join(" ");
        let cmd = match i {
            0 => format!("du -sh -- {}", files),
            1 => format!("stat {}", files),
            2 => format!("wc -l -- {}", files),
            3 => format!("sha256sum {}", files),
            _ => "ifconfig".to_string(),
        };
        if i == 4 || !files.is_empty() {
            self.run_command(cmd);
        }
    }

    fn quick_search(&mut self, text: &str, from_next: bool) {
        let p = self.panel();
        let n = p.entries.len();
        let needle = text.to_lowercase();
        let start = p.selected + from_next as usize;
        if let Some(i) = (0..n)
            .map(|k| (start + k) % n)
            .find(|&i| p.entries[i].name.to_lowercase().starts_with(&needle))
        {
            p.selected = i;
        }
    }

    fn enter(&mut self) {
        if !self.command.buf.is_empty() {
            let line = std::mem::take(&mut self.command).text();
            self.history.push(line.clone());
            self.history_at = self.history.len();
            self.run_command(line);
            return;
        }
        let p = &self.panels[self.active];
        let Some(e) = p.current() else { return };
        let (name, is_dir, exec) = (e.name.clone(), e.is_dir, e.mode & 0o111 != 0);
        if is_dir && name == ".." && p.remote.is_some() && p.cwd == Path::new("/") {
            self.unlink();
        } else if is_dir {
            let hidden = self.hidden;
            if let Err(err) = self.panel().chdir(Path::new(&unicode::to_os(&name)), hidden) {
                self.error(format!("{}: {}", name, err));
            }
        } else if exec && self.panels[self.active].remote.is_none() {
            self.run_command(format!("./'{}'", name.replace('\'', "'\\''")));
        } else {
            self.view_or_edit(false);
        }
    }

    /// Returns false when the user quits.
    fn key(&mut self, key: Key) -> bool {
        let page = Self::list_height();
        let last = self.panels[self.active].entries.len().saturating_sub(1);

        if let Some(mut text) = self.quick.take() {
            match key {
                Key::Char(c) => {
                    text.push(c);
                    self.quick_search(&text, false);
                    self.quick = Some(text);
                    return true;
                }
                Key::Backspace => {
                    text.pop();
                    self.quick = Some(text);
                    return true;
                }
                Key::Ctrl('s') | Key::Alt('s') => {
                    self.quick_search(&text, true);
                    self.quick = Some(text);
                    return true;
                }
                Key::Esc => return true,
                _ => {}
            }
        }
        if std::mem::take(&mut self.prefix_x) {
            match key {
                Key::Char('c') => self.chmod(),
                Key::Char('s') => self.symlink(),
                _ => {}
            }
            return true;
        }
        // Esc followed by a digit stands in for the function keys.
        let key = match key {
            Key::Alt(c @ '0'..='9') => Key::F(if c == '0' { 10 } else { c as u8 - b'0' }),
            k => k,
        };
        self.message.clear();
        match key {
            Key::F(1) => self.show_help(),
            Key::F(2) => self.user_menu(),
            Key::F(3) => self.view_or_edit(false),
            Key::F(4) => self.view_or_edit(true),
            Key::F(5) => self.transfer(false),
            Key::F(6) => self.transfer(true),
            Key::F(7) => self.mkdir(),
            Key::F(8) => self.delete(),
            Key::F(9) => self.pulldown(if self.active == 0 { 0 } else { MENUS.len() - 1 }),
            Key::F(10) => {
                self.quit = true;
                return false;
            }

            Key::Tab => self.active = 1 - self.active,
            Key::Up => self.panel().selected = self.panel().selected.saturating_sub(1),
            Key::Down => self.panel().selected = (self.panel().selected + 1).min(last),
            Key::PageUp => self.panel().selected = self.panel().selected.saturating_sub(page),
            Key::PageDown => self.panel().selected = (self.panel().selected + page).min(last),
            Key::Home if self.command.buf.is_empty() => self.panel().selected = 0,
            Key::End if self.command.buf.is_empty() => self.panel().selected = last,
            Key::Enter => self.enter(),
            Key::Insert | Key::Ctrl('t') => {
                let p = self.panel();
                if let Some(name) = p.current().map(|e| e.name.clone()) {
                    if name != ".." && !p.tagged.remove(&name) {
                        p.tagged.insert(name);
                    }
                    p.selected = (p.selected + 1).min(last);
                }
            }
            Key::Char('+') if self.command.buf.is_empty() => self.tag_pattern(true),
            Key::Char('-') if self.command.buf.is_empty() => self.tag_pattern(false),
            Key::Char('*') if self.command.buf.is_empty() => self.invert_tags(),
            Key::Ctrl('s') | Key::Alt('s') => self.quick = Some(String::new()),
            Key::Ctrl('r') => self.reload(),
            Key::Ctrl('u') => self.swap(),
            Key::Ctrl('o') => self.shell_screen(),
            Key::Alt('l') => self.link(None),
            Key::Ctrl('x') => self.prefix_x = true,
            Key::Alt('.') => self.toggle_hidden(),
            Key::Alt('i') => {
                let cwd = self.panels[self.active].cwd.clone();
                let hidden = self.hidden;
                let _ = self.panels[1 - self.active].chdir(&cwd, hidden);
            }
            Key::AltEnter => {
                if let Some(name) = self.panels[self.active].current().map(|e| e.name.clone()) {
                    for c in name.chars().chain([' ']) {
                        self.command.handle(Key::Char(c));
                    }
                }
            }
            Key::Alt('p') if self.history_at > 0 => {
                self.history_at -= 1;
                self.command = LineInput::new(&self.history[self.history_at]);
            }
            Key::Alt('n') if self.history_at < self.history.len() => {
                self.history_at += 1;
                let text = self.history.get(self.history_at).cloned().unwrap_or_default();
                self.command = LineInput::new(&text);
            }
            Key::Esc => self.command = LineInput::default(),
            Key::Backspace if self.command.buf.is_empty() => {
                let hidden = self.hidden;
                let _ = self.panel().chdir(Path::new(".."), hidden);
            }
            k => {
                self.command.handle(k);
            }
        }
        true
    }
}

/// `mc [DIR [OTHERDIR]]`
/// Looks like text (and is not huge): worth opening in the editor's view mode.
fn is_text(path: &str) -> bool {
    use std::io::Read;
    let Ok(mut file) = fs::File::open(unicode::to_os(path)) else {
        return false;
    };
    if file.metadata().is_ok_and(|m| m.len() > 32 << 20) {
        return false;
    }
    let mut head = [0u8; 4096];
    let n = file.read(&mut head).unwrap_or(0);
    !head[..n].contains(&0) && std::str::from_utf8(&head[..n]).is_ok() || n == 0
}

pub fn run_mc_args(args: &[&str]) -> i32 {
    if !is_tty_stdin() {
        eprintln!("mc: standard input is not a TTY");
        return 1;
    }
    let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let dir = |i: usize| {
        args.get(i)
            .and_then(|p| fs::canonicalize(p).ok())
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| here.clone())
    };
    let Ok(raw) = RawModeGuard::acquire() else {
        eprintln!("mc: failed to enter raw terminal mode");
        return 1;
    };
    let mut mc = Mc {
        panels: [Panel::new(dir(0)), Panel::new(dir(1))],
        active: 0,
        hidden: false,
        command: LineInput::default(),
        history: Vec::new(),
        history_at: 0,
        message: String::new(),
        quick: None,
        prefix_x: false,
        quit: false,
        raw: Some(raw),
        subshell: None,
        mask: false,
    };
    let _alt = AltScreenGuard::enter();
    loop {
        mc.draw();
        let key = term::wait_key();
        if term::eof() || !mc.key(key) || mc.quit {
            break;
        }
    }
    mc.raw = None;
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_detection() {
        assert!(is_inside(Path::new("/tmp"), Path::new("/tmp/new/dir")));
        assert!(is_inside(Path::new("/tmp"), Path::new("/tmp")));
        assert!(!is_inside(Path::new("/tmp/a"), Path::new("/tmp/ab")));
    }
}
