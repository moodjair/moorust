//! The shell behind the file manager: `Ctrl+O` shows it, `Ctrl+O` again returns. It keeps
//! running in between, so its history and running programs stay, as in Midnight Commander.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};

use crate::term::{term_size, RawModeGuard};

const CTRL_O: u8 = 0x0f;

pub struct Subshell {
    master: OwnedFd,
    child: Child,
}

impl Drop for Subshell {
    fn drop(&mut self) {
        // SAFETY: signalling our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGHUP) };
        let _ = self.child.wait();
    }
}

fn resize(master: &OwnedFd) {
    let (cols, rows) = term_size();
    let size = libc::winsize { ws_row: rows as u16, ws_col: cols as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize.
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
}

impl Subshell {
    pub fn start(cwd: &Path) -> io::Result<Subshell> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        let slave = fs::OpenOptions::new().read(true).write(true).open(OsStr::from_bytes(name.to_bytes()))?;
        resize(&master);
        let exe = std::env::current_exe().unwrap_or_else(|_| "/bin/sh".into());
        let mut cmd = Command::new(exe);
        cmd.arg0("sh")
            .current_dir(cwd)
            .env("MC_SUBSHELL", "1")
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(Subshell { master, child })
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Where the shell is, if it is waiting at its prompt rather than running a program.
    pub fn directory(&self) -> Option<PathBuf> {
        let pid = self.child.id() as i32;
        // SAFETY: a plain query on the pty master.
        let foreground = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if foreground != pid {
            return None;
        }
        fs::read_link(format!("/proc/{}/cwd", pid)).ok()
    }

    /// Ask the shell to go to `dir` (only if it is idle).
    pub fn change_directory(&mut self, dir: &Path) {
        if self.directory().is_none_or(|d| d == dir) {
            return;
        }
        let quoted = dir.to_string_lossy().replace('\'', "'\\''");
        // ^U drops whatever was half typed.
        let line = format!("\x15cd '{}'\n", quoted);
        // SAFETY: writes from a live buffer to the pty master.
        unsafe { libc::write(self.master.as_raw_fd(), line.as_ptr().cast(), line.len()) };
    }

    /// Connect the terminal to the shell until `Ctrl+O`. False if the shell has ended.
    pub fn show(&mut self) -> bool {
        resize(&self.master);
        let Ok(_raw) = RawModeGuard::acquire() else {
            return self.alive();
        };
        let mut buf = [0u8; 4096];
        loop {
            let mut polls = [
                libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: two valid pollfd entries.
            unsafe { libc::poll(polls.as_mut_ptr(), 2, 200) };
            if polls[0].revents & libc::POLLIN != 0 {
                // SAFETY: reads into a buffer of the given length.
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    return self.alive();
                }
                let input = &buf[..n as usize];
                let end = input.iter().position(|&b| b == CTRL_O);
                let send = &input[..end.unwrap_or(input.len())];
                // SAFETY: writes from a live buffer to the pty master.
                unsafe { libc::write(self.master.as_raw_fd(), send.as_ptr().cast(), send.len()) };
                if end.is_some() {
                    return self.alive();
                }
            }
            if polls[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                // SAFETY: reads into a buffer of the given length.
                let n = unsafe { libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    return false;
                }
                // SAFETY: writes the bytes just read to the terminal.
                unsafe { libc::write(1, buf.as_ptr().cast(), n as usize) };
            }
            if !self.alive() {
                return false;
            }
        }
    }
}
