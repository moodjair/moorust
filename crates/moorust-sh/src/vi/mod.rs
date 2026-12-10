//! `vi` / `vim`: a vim-compatible editor for config files over SSH and on the console.
//!
//! The editing core (`editor`, `motion`, `ex`) never touches the terminal; this file owns
//! raw mode, the alternate screen, resize handling and running shell commands.

mod editor;
mod ex;
mod file;
mod motion;
mod parse;
mod render;
#[cfg(test)]
mod tests;

use editor::{Action, Editor};

use crate::term::{self, is_tty_stdin, term_size, write_out, AltScreenGuard, Key, RawModeGuard};

const USAGE: &str = "usage: vi [-R] [+LINE | +/PATTERN | +] [-c COMMAND] [FILE]";

/// Rows already on screen, so only changed rows are sent (much less output over SSH).
struct Screen {
    prev: Vec<String>,
    size: (usize, usize),
}

impl Screen {
    fn draw(&mut self, ed: &mut Editor) {
        let size = term_size();
        let mut f = String::from("\x1b[?25l");
        if size != self.size || ed.redraw {
            self.size = size;
            self.prev.clear();
            ed.redraw = false;
            f.push_str("\x1b[0m\x1b[H\x1b[2J");
        }
        let (rows, cursor) = ed.render(size.0, size.1);
        for (i, row) in rows.iter().enumerate() {
            if self.prev.get(i) != Some(row) {
                f.push_str(&format!("\x1b[{};1H{}\x1b[0m\x1b[K", i + 1, row));
            }
        }
        self.prev = rows;
        f.push_str(&format!("\x1b[{};{}H\x1b[?25h", cursor.0, cursor.1));
        write_out(&f);
    }
}

/// Run a shell command on the normal screen, then wait for Enter like vim.
fn run_shell(cmd: &str, raw: &mut Option<RawModeGuard>, alt: &mut Option<AltScreenGuard>) -> Option<Key> {
    *alt = None;
    *raw = None;
    write_out("\r\n");
    let shell = ex::shell();
    let status = if cmd.is_empty() {
        std::process::Command::new(&shell).status()
    } else {
        std::process::Command::new(&shell).arg("-c").arg(cmd).status()
    };
    match status {
        Ok(s) if !s.success() && !cmd.is_empty() => {
            write_out(&format!("\r\nshell returned {}\r\n", s.code().unwrap_or(1)));
        }
        Err(e) => write_out(&format!("\r\nE282: Cannot run {}: {}\r\n", shell, e)),
        _ => {}
    }
    write_out("\r\nPress ENTER or type command to continue");
    *raw = RawModeGuard::acquire().ok();
    let k = term::wait_key();
    *alt = Some(AltScreenGuard::enter());
    (k == Key::Char(':')).then_some(k)
}

fn event_loop(ed: &mut Editor) -> i32 {
    let mut raw = match RawModeGuard::acquire() {
        Ok(g) => Some(g),
        Err(_) => {
            eprintln!("vi: failed to enter raw terminal mode");
            return 1;
        }
    };
    let mut alt = Some(AltScreenGuard::enter());
    let mut screen = Screen { prev: Vec::new(), size: (0, 0) };
    loop {
        screen.draw(ed);
        // Wait for a key, waking up now and then to notice a resized terminal.
        let key = loop {
            if let Some(k) = term::read_key_timeout(150) {
                break Some(k);
            }
            if term::eof() {
                // The terminal went away: leave without writing anything.
                return 0;
            }
            if term_size() != screen.size {
                break None;
            }
        };
        let Some(key) = key else { continue };
        ed.key(key);
        // Handle everything already typed (a paste) before drawing again.
        let mut budget = 100_000;
        while !ed.quit && ed.actions.is_empty() && budget > 0 {
            match term::read_key_timeout(0) {
                Some(k) => ed.key(k),
                None => break,
            }
            budget -= 1;
        }
        for action in std::mem::take(&mut ed.actions) {
            match action {
                Action::Shell(cmd) => {
                    let next = run_shell(&cmd, &mut raw, &mut alt);
                    screen.prev.clear();
                    screen.size = (0, 0);
                    if let Some(k) = next {
                        ed.key(k);
                    }
                }
            }
        }
        if ed.quit {
            return 0;
        }
    }
}

/// `vi [-R] [+N|+/pat|+] [-c cmd] [file]`
pub fn run_vi_args(args: &[&str]) -> i32 {
    let mut ed = Editor::new();
    let mut files = Vec::new();
    let mut cmds: Vec<String> = Vec::new();
    let mut readonly = false;
    let mut it = args.iter();
    let mut only_files = false;
    while let Some(&a) = it.next() {
        if only_files {
            files.push(a);
        } else if a == "--" {
            only_files = true;
        } else if a == "-R" {
            readonly = true;
        } else if a == "-c" {
            match it.next() {
                Some(c) => cmds.push(c.to_string()),
                None => {
                    eprintln!("vi: -c needs a command\n{}", USAGE);
                    return 1;
                }
            }
        } else if a == "-h" || a == "--help" {
            println!("{}", USAGE);
            return 0;
        } else if a == "--version" {
            println!("MooRust vi (vim-compatible subset)");
            return 0;
        } else if let Some(c) = a.strip_prefix('+') {
            cmds.push(if c.is_empty() {
                "$".into()
            } else if let Some(p) = c.strip_prefix('/') {
                format!("/{}/", p)
            } else {
                c.to_string()
            });
        } else if a.starts_with('-') && a.len() > 1 {
            eprintln!("vi: unknown option '{}'\n{}", a, USAGE);
            return 1;
        } else {
            files.push(a);
        }
    }
    if !is_tty_stdin() {
        eprintln!("vi: standard input is not a terminal");
        return 1;
    }
    if let Some(&f) = files.first() {
        if let Err(e) = ed.open(f) {
            if std::path::Path::new(f).is_dir() {
                eprintln!("vi: {}", e);
                return 1;
            }
            ed.err(e);
        }
    }
    if readonly {
        ed.readonly = true;
    }
    if files.len() > 1 {
        ed.err(format!("{} files given; only the first is edited", files.len()));
    }
    let size = term_size();
    ed.cols = size.0;
    ed.rows = size.1.saturating_sub(1).max(1);
    for c in cmds {
        ed.ex(&c);
    }
    event_loop(&mut ed)
}
