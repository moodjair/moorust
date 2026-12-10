//! `desk term [COMMAND]`: a terminal window.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::app::{self, App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::{clip, ui};
use crate::grid::{Grid, BG, RIGHT_HALF};
use crate::keys::bytes_for;

const COLS: usize = 80;
const ROWS: usize = 25;
const PAD: i32 = 4;

/// A shell (or `sh -c COMMAND`) on a new pseudo-terminal: its master side and the process.
fn start(command: Option<&str>) -> std::io::Result<(File, std::process::Child)> {
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize { ws_row: ROWS as u16, ws_col: COLS as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty fills two descriptors, which the Files below own.
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    // SAFETY: the program must not keep the master side open.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    let mut c = Command::new("/bin/sh");
    match command {
        Some(line) => c.args(["-c", line]),
        None => c.arg("-l"),
    };
    c.env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    if let Ok(home) = std::env::var("HOME") {
        c.current_dir(home);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let child = c.spawn()?;
    Ok((master, child))
}

struct Terminal {
    master: File,
    grid: Grid,
    parser: vte::Parser,
    title: String,
    ended: bool,
    cols: usize,
    rows: usize,
    /// How many lines of history the view is moved up.
    back: usize,
    /// Selected text: from the cell pressed to the cell the mouse is on, counted in
    /// lines since the start of the history.
    select: Option<((usize, usize), (usize, usize))>,
    selecting: bool,
}

impl Terminal {
    fn cell_at(&self, x: i32, y: i32) -> (usize, usize) {
        let col = ((x - PAD).max(0) / glyph_w()) as usize;
        let row = ((y - PAD).max(0) / GLYPH_H) as usize;
        let first = self.grid.history.len() - self.back.min(self.grid.history.len());
        (first + row.min(self.rows - 1), col.min(self.cols - 1))
    }

    fn selected(&self, line: usize, col: usize) -> bool {
        self.select.is_some_and(|(a, b)| a != b && (line, col) >= a.min(b) && (line, col) <= a.max(b))
    }

    fn selected_text(&self) -> String {
        let Some((a, b)) = self.select.filter(|(a, b)| a != b) else { return String::new() };
        let (from, to) = (a.min(b), a.max(b));
        let first = self.grid.history.len() - self.back.min(self.grid.history.len());
        (from.0..=to.0)
            .map(|line| {
                let row = line.saturating_sub(first).min(self.rows - 1);
                let (a, b) = (if line == from.0 { from.1 } else { 0 }, if line == to.0 { to.1 } else { self.cols - 1 });
                (a..=b).map(|x| self.grid.seen(x, row, self.back).c).filter(|&c| c != RIGHT_HALF).collect::<String>().trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn send(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            (self.back, self.select) = (0, None);
            let _ = self.master.write_all(bytes);
        }
    }
}

impl App for Terminal {
    fn size(&self) -> (i32, i32) {
        (COLS as i32 * glyph_w() + 2 * PAD, ROWS as i32 * GLYPH_H + 2 * PAD)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        (self.cols, self.rows) = ((((w - 2 * PAD) / glyph_w()).max(10)) as usize, (((h - 2 * PAD) / GLYPH_H).max(3)) as usize);
        self.grid.resize(self.cols, self.rows);
        (self.back, self.select) = (0, None);
        let size = libc::winsize { ws_row: self.rows as u16, ws_col: self.cols as u16, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: the kernel reads one winsize; the program is told by SIGWINCH.
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    /// A terminal always takes text: its cursor is where it goes.
    fn typing(&self) -> Option<ui::Rect> {
        Some(ui::Rect { x: PAD + self.grid.x as i32 * glyph_w(), y: PAD + self.grid.y as i32 * GLYPH_H, w: glyph_w(), h: GLYPH_H })
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, BG);
        let first = self.grid.history.len() - self.back.min(self.grid.history.len());
        for row in 0..self.rows {
            for col in 0..self.cols {
                let cell = self.grid.seen(col, row, self.back);
                // The right half of a wide character was drawn with its left half.
                if cell.c == RIGHT_HALF {
                    continue;
                }
                let wide = col + 1 < self.cols && self.grid.seen(col + 1, row, self.back).c == RIGHT_HALF;
                let cells = 1 + wide as i32;
                let (x, y) = (PAD + col as i32 * glyph_w(), PAD + row as i32 * GLYPH_H);
                let cursor = self.back == 0 && self.grid.cursor && (col, row) == (self.grid.x, self.grid.y);
                let (mut fg, mut bg) = if cursor { (cell.bg, cell.fg) } else { (cell.fg, cell.bg) };
                if self.selected(first + row, col) {
                    (fg, bg) = (0xffffff, ui::SELECT);
                }
                if bg != BG {
                    c.fill(x, y, cells * glyph_w(), GLYPH_H, bg);
                }
                if cell.c != ' ' {
                    c.glyph_cells(x, y, cell.c, fg, cell.bold, cells);
                }
            }
        }
    }

    fn key(&mut self, p: Press) {
        // Ctrl+Shift+C and V: the clipboard. Shift+PageUp and Down: the history.
        match (p.mods & 5, p.code) {
            (5, 46) => return clip::copy(&self.selected_text()),
            (5, 47) => {
                let text = clip::paste().replace('\n', "\r");
                return self.send(text.as_bytes());
            }
            (1, 104) => return self.back = (self.back + self.rows / 2).min(self.grid.history.len()),
            (1, 109) => return self.back = self.back.saturating_sub(self.rows / 2),
            _ => {}
        }
        let bytes = bytes_for(p.code, p.mods, p.locked, self.grid.app_cursor);
        self.send(&bytes);
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        let at = self.cell_at(x, y);
        self.select = Some((at, at));
        self.selecting = true;
        if double {
            // The whole line.
            self.select = Some(((at.0, 0), (at.0, self.cols - 1)));
            self.selecting = false;
            clip::copy(&self.selected_text());
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        if self.selecting {
            let at = self.cell_at(x, y);
            if let Some((_, to)) = &mut self.select {
                *to = at;
            }
        }
    }

    fn release(&mut self, _: i32, _: i32) {
        if std::mem::take(&mut self.selecting) {
            clip::copy(&self.selected_text());
        }
    }

    fn scroll(&mut self, steps: i32) {
        // Full screen programs have no history; they move with the arrows.
        if self.grid.history.is_empty() || self.grid.app_cursor {
            let arrow: &[u8] = match (steps < 0, self.grid.app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let _ = self.master.write_all(&arrow.repeat(3));
        } else {
            self.back = (self.back as i64 - steps as i64 * 3).clamp(0, self.grid.history.len() as i64) as usize;
        }
    }

    fn fd(&self) -> Option<RawFd> {
        Some(self.master.as_raw_fd())
    }

    fn ready(&mut self) -> bool {
        let mut data = [0u8; 4096];
        match self.master.read(&mut data) {
            Ok(n) if n > 0 => {
                // The parser lives as long as the terminal and decodes UTF-8 itself, so
                // a character split between two reads is put together again.
                for &b in &data[..n] {
                    self.parser.advance(&mut self.grid, b);
                }
                let _ = self.master.write_all(&std::mem::take(&mut self.grid.reply));
                if let Some(t) = self.grid.title.take() {
                    self.title = t;
                }
            }
            // The program ended.
            _ => self.ended = true,
        }
        true
    }

    fn done(&self) -> bool {
        self.ended
    }
}

pub fn run(command: Option<&str>) -> Result<(), String> {
    let (master, mut child) = start(command).map_err(|x| format!("cannot start the shell: {}", x))?;
    let mut t = Terminal { master, grid: Grid::new(COLS, ROWS), parser: vte::Parser::new(), title: command.unwrap_or("Terminal").into(), ended: false, cols: COLS, rows: ROWS, back: 0, select: None, selecting: false };
    let result = app::run(&mut t);
    // Closing the window hangs up on the program.
    drop(t);
    let _ = child.try_wait();
    result
}
