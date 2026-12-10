//! The one program that is setuid root:
//!   `su [USER] [-c COMMAND]`  become another account, with *its* password
//!   `sudo [-S] COMMAND...`    run one command as root, with *your own* password (admins)
//!   `mypasswd [-S]`           change your own password
//! Nothing from the caller's environment is trusted.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use moorust_users::{self as users, User};

const PATH: &str = "/bin:/data/bin";

/// One line from `fd`, a byte at a time so that what follows stays for the command.
fn read_line(fd: i32) -> String {
    let (mut line, mut byte) = (Vec::new(), [0u8; 1]);
    // SAFETY: reading one byte into a one byte buffer.
    while line.len() < 1024 && unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) } == 1 && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    String::from_utf8_lossy(&line).trim_end_matches('\r').to_string()
}

/// Ask on the terminal without echo, or take a line of standard input with `-S`.
fn ask(prompt: &str, stdin: bool) -> Result<String, String> {
    if stdin {
        return Ok(read_line(0));
    }
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").map_err(|_| "no terminal to ask for the password (use -S)")?;
    let fd = tty.as_raw_fd();
    // SAFETY: termios calls on the open terminal.
    unsafe {
        let mut saved: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut saved) != 0 {
            return Err("cannot read the terminal".into());
        }
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet);
        let _ = (&tty).write_all(prompt.as_bytes());
        let line = read_line(fd);
        libc::tcsetattr(fd, libc::TCSANOW, &saved);
        let _ = (&tty).write_all(b"\n");
        Ok(line)
    }
}

fn check(account: &str, prompt: &str, stdin: bool) -> Result<(), String> {
    let password = ask(prompt, stdin)?;
    if users::verify(account, &password) {
        return Ok(());
    }
    std::thread::sleep(Duration::from_secs(2));
    Err("wrong password".into())
}

/// Replace this program by `command`, running as `user` with a clean environment.
fn become_and_run(user: &User, mut command: Command) -> String {
    let term = std::env::var("TERM").ok().filter(|t| t.len() < 40 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).unwrap_or_else(|| "linux".into());
    command.env_clear().env("PATH", PATH).env("HOME", &user.home).env("USER", &user.name).env("LOGNAME", &user.name).env("TERM", term).env("LANG", "C.UTF-8");
    let (uid, gid) = (user.uid, user.gid);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            // Groups first, then the group, then the user, and for good.
            if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.exec().to_string()
}

fn run() -> Result<(), String> {
    let mut args: Vec<String> = std::env::args().collect();
    let name = args.remove(0);
    let name = name.rsplit('/').next().unwrap_or("su");
    // SAFETY: plain getters; the real user is who started us.
    let (uid, effective) = unsafe { (libc::getuid(), libc::geteuid()) };
    if effective != 0 {
        return Err("this program must be setuid root".into());
    }
    let me = users::all().into_iter().find(|u| u.uid == uid).ok_or("who are you? no account has your uid")?;
    let stdin = args.first().is_some_and(|a| a == "-S");
    if stdin {
        args.remove(0);
    }
    match name {
        "sudo" => {
            if args.is_empty() || args[0].starts_with('-') {
                return Err("usage: sudo [-S] COMMAND...".into());
            }
            if !users::is_admin(&me.name) {
                return Err(format!("{} is not an administrator (root: adduser --admin, or add the name to /etc/sudo.users)", me.name));
            }
            if uid != 0 {
                check(&me.name, &format!("[sudo] password for {}: ", me.name), stdin)?;
            }
            let root = users::lookup("root").ok_or("no root account")?;
            let mut command = Command::new(&args[0]);
            command.args(&args[1..]);
            Err(become_and_run(&root, command))
        }
        "mypasswd" => {
            if uid != 0 {
                check(&me.name, "Current password: ", stdin)?;
            }
            let first = ask("New password: ", stdin)?;
            if !stdin && ask("Retype new password: ", false)? != first {
                return Err("passwords do not match".into());
            }
            users::set_password(&me.name, &first)?;
            println!("mypasswd: password updated");
            Ok(())
        }
        _ => {
            let mut target = "root".to_string();
            let mut line = None;
            let mut rest = args.into_iter();
            while let Some(a) = rest.next() {
                match a.as_str() {
                    "-c" => line = Some(rest.next().ok_or("-c needs a command")?),
                    "-" | "-l" => {}
                    n if !n.starts_with('-') => target = n.to_string(),
                    _ => return Err("usage: su [USER] [-c COMMAND]".into()),
                }
            }
            let user = users::lookup(&target).ok_or_else(|| format!("{}: no such user", target))?;
            if uid != 0 {
                // An account without a password cannot be entered this way.
                if !users::has_password(&user.name) {
                    return Err(format!("{} has no password, so nobody can su to it", user.name));
                }
                check(&user.name, &format!("Password for {}: ", user.name), stdin)?;
            }
            let mut command = Command::new("/bin/sh");
            match &line {
                Some(l) => command.args(["-c", l]),
                None => command.arg0("sh").arg("-l"),
            };
            Err(become_and_run(&user, command))
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{}", e);
        std::process::exit(1);
    }
}
