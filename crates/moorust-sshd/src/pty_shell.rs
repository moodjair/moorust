//! A shell on a pseudo-terminal, ended and reaped when its channel or connection goes.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct Shell {
    /// Taken once, by whoever ends the shell.
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
}

impl Shell {
    pub fn new(child: Child) -> Shell {
        Shell { child: Mutex::new(Some(child)), closed: AtomicBool::new(false) }
    }

    /// Hang up: tell everything in the shell's session (`nohup` survives that), kill the
    /// shell and reap it. The relays then close the terminal's master.
    pub fn hang_up(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let Some(mut child) = self.child.lock().unwrap().take() else {
            return;
        };
        // Not reaped yet, so its number cannot be anyone else's.
        signal_session(child.id(), libc::SIGHUP);
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Wait until the master is ready for `events`; false after a short while without.
    fn ready(master: &File, events: libc::c_short) -> bool {
        let mut p = libc::pollfd { fd: master.as_raw_fd(), events, revents: 0 };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, 200) > 0 }
    }

    /// Hand the shell's output to `send` until the terminal closes or we hang up.
    pub fn relay_output(&self, mut master: File, mut send: impl FnMut(&[u8])) {
        let mut buf = [0u8; 4096];
        // How much is still passed on after hanging up (a survivor may write for ever).
        let mut last = 64;
        loop {
            let closed = self.is_closed();
            if !Self::ready(&master, libc::POLLIN) {
                if closed {
                    break;
                }
                continue;
            }
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => send(&buf[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => break,
            }
            if closed {
                last -= 1;
                if last == 0 {
                    break;
                }
            }
        }
    }

    /// Type `data` into the terminal; false when there is no point in going on.
    pub fn type_in(&self, mut master: &File, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            if self.is_closed() {
                return false;
            }
            match master.write(data) {
                Ok(n) => data = &data[n..],
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    Self::ready(master, libc::POLLOUT);
                }
                Err(_) => return false,
            }
        }
        true
    }
}

/// Make reads and writes of the master return instead of waiting.
pub fn set_nonblocking(master: &File) -> std::io::Result<()> {
    // SAFETY: plain fcntl calls on an open descriptor.
    unsafe {
        let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The session a process belongs to, from its /proc/PID/stat line.
fn session_of(stat: &str) -> Option<u32> {
    // The name in parentheses may hold anything; the fields start after the last ")".
    stat.rsplit_once(')')?.1.split_whitespace().nth(3)?.parse().ok()
}

fn signal_session(leader: u32, signal: i32) {
    let Ok(dir) = std::fs::read_dir("/proc") else { return };
    for pid in dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok()) {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid));
        if stat.ok().and_then(|s| session_of(&s)) == Some(leader) {
            // SAFETY: sending a signal.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn alive(pid: u32) -> bool {
        // A zombie counts as gone here only once reaped, so look at the entry itself.
        std::path::Path::new(&format!("/proc/{}", pid)).exists()
    }

    #[test]
    fn hanging_up_kills_and_reaps_the_whole_session() {
        assert_eq!(session_of("12 (a) b) S 1 12 7 0"), Some(7));
        let mut cmd = Command::new("/bin/sh");
        // A shell that ignores the hang-up, with a job that does not.
        cmd.args(["-c", "sleep 100 & echo $!; trap '' HUP; wait; sleep 100"]).stdout(Stdio::piped());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            })
        };
        let mut child = cmd.spawn().unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut out, &mut line).unwrap();
        let job: u32 = line.trim().parse().unwrap();
        let pid = child.id();
        let shell = Shell::new(child);
        shell.hang_up();
        shell.hang_up();
        assert!(shell.is_closed() && !alive(pid), "killed and reaped");
        for _ in 0..100 {
            // The job's new parent reaps it in its own time.
            if std::fs::read_to_string(format!("/proc/{}/stat", job)).map_or(true, |s| s.contains(") Z ")) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the job is still running");
    }
}
