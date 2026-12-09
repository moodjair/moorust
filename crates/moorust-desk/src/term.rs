//! `desk term [COMMAND]`: a terminal window.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::app::{self, App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::grid::{Grid, BG};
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
}

impl App for Terminal {
    fn size(&self) -> (i32, i32) {
        (COLS as i32 * glyph_w() + 2 * PAD, ROWS as i32 * GLYPH_H + 2 * PAD)
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, BG);
        for (i, cell) in self.grid.cells.iter().enumerate() {
            let (x, y) = (PAD + (i % COLS) as i32 * glyph_w(), PAD + (i / COLS) as i32 * GLYPH_H);
            let at_cursor = self.grid.cursor && i == self.grid.y * COLS + self.grid.x;
            let (fg, bg) = if at_cursor { (cell.bg, cell.fg) } else { (cell.fg, cell.bg) };
            if bg != BG {
                c.fill(x, y, glyph_w(), GLYPH_H, bg);
            }
            if cell.c != ' ' {
                c.glyph(x, y, cell.c, fg, cell.bold);
            }
        }
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, self.grid.app_cursor);
        let _ = self.master.write_all(&bytes);
    }

    fn scroll(&mut self, steps: i32) {
        // Full screen programs move with the arrows.
        let code = if steps < 0 { 103 } else { 108 };
        for _ in 0..3 {
            self.key(Press { code, mods: 0, locked: 0 });
        }
    }

    fn fd(&self) -> Option<RawFd> {
        Some(self.master.as_raw_fd())
    }

    fn ready(&mut self) -> bool {
        let mut data = [0u8; 4096];
        match self.master.read(&mut data) {
            Ok(n) if n > 0 => {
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
    let mut t = Terminal { master, grid: Grid::new(COLS, ROWS), parser: vte::Parser::new(), title: command.unwrap_or("Terminal").into(), ended: false };
    let result = app::run(&mut t);
    // Closing the window hangs up on the program.
    drop(t);
    let _ = child.try_wait();
    result
}
