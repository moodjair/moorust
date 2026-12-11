//! The one program that is setuid root:
//!   `su [USER] [-c COMMAND]`  become another account, with *its* password
//!   `sudo [-S] COMMAND...`    run one command as root, with *your own* password (admins)
//!   `mypasswd [-S]`           change your own password
//! Nothing from the caller's environment is trusted.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use moorust_users::{self as users, User};

mod harden;

const PATH: &str = "/bin:/data/bin";

/// The longest password line taken.
const MAX_LINE: usize = 1024;

/// One line from `fd`, a byte at a time so that what follows stays for the command.
/// A line too long or not UTF-8 is refused rather than cut or altered.
fn read_line(fd: i32) -> Result<String, String> {
    let (mut line, mut byte) = (Vec::new(), [0u8; 1]);
    // SAFETY: reading one byte into a one byte buffer.
    while unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) } == 1 && byte[0] != b'\n' {
        if line.len() == MAX_LINE {
            return Err("the line is too long".into());
        }
        line.push(byte[0]);
    }
    let line = String::from_utf8(line).map_err(|_| "the line is not UTF-8")?;
    Ok(line.trim_end_matches('\r').to_string())
}

/// Ask on the terminal without echo, or take a line of standard input with `-S`.
fn ask(prompt: &str, stdin: bool) -> Result<String, String> {
    if stdin {
        return read_line(0);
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
        if libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet) != 0 {
            return Err("cannot turn off echo".into());
        }
        let _ = (&tty).write_all(prompt.as_bytes());
        let line = read_line(fd);
        libc::tcsetattr(fd, libc::TCSANOW, &saved);
        let _ = (&tty).write_all(b"\n");
        line
    }
}

fn check(caller: u32, account: &str, prompt: &str, stdin: bool) -> Result<(), String> {
    let password = ask(prompt, stdin)?;
    if harden::throttled(std::path::Path::new(harden::ATTEMPTS), caller, || users::verify(account, &password))? {
        return Ok(());
    }
    Err("wrong password".into())
}

/// Replace this program by `command`, running as `user` with a clean environment.
fn become_and_run(user: &User, mut command: Command) -> String {
    let term = std::env::var("TERM").ok().filter(|t| t.len() < 40 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).unwrap_or_else(|| "linux".into());
    command.env_clear().env("PATH", PATH).env("HOME", &user.home).env("USER", &user.name).env("LOGNAME", &user.name).env("TERM", term).env("LANG", "C.UTF-8");
    let (uid, gid) = (user.uid, user.gid);
    // Who drops root must not be able to type into the terminal it shares with the caller.
    let filter = (uid != 0).then(harden::terminal_filter);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            harden::clean_process()?;
            if let Some(filter) = &filter {
                harden::install(filter)?;
            }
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
    // Limits and umask come from the caller; they must not cut short what root writes.
    harden::reset_limits();
    let mut args = std::env::args_os();
    let name = args.next().unwrap_or_default().to_string_lossy().into_owned();
    let name = name.rsplit('/').next().unwrap_or("su");
    let mut args: Vec<std::ffi::OsString> = args.collect();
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
            if args.is_empty() || args[0].as_encoded_bytes().starts_with(b"-") {
                return Err("usage: sudo [-S] COMMAND...".into());
            }
            if !users::is_admin(&me.name) {
                return Err(format!("{} is not an administrator (root: adduser --admin, or add the name to /etc/sudo.users)", me.name));
            }
            if uid != 0 {
                check(uid, &me.name, &format!("[sudo] password for {}: ", me.name), stdin)?;
            }
            let root = users::lookup("root").ok_or("no root account")?;
            let mut command = Command::new(&args[0]);
            command.args(&args[1..]);
            Err(become_and_run(&root, command))
        }
        "mypasswd" => {
            if uid != 0 {
                check(uid, &me.name, "Current password: ", stdin)?;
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
                match a.to_str().unwrap_or("-?") {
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
                check(uid, &user.name, &format!("Password for {}: ", user.name), stdin)?;
            }
            let mut command = Command::new("/bin/sh");
            match &line {
                Some(l) => command.arg("-c").arg(l),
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
