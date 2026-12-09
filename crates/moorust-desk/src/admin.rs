//! Running what needs root's rights: directly for root, through `sudo` for an
//! administrator, who gives their password.

use std::io::Write;
use std::process::{Command, Stdio};

pub fn am_root() -> bool {
    // SAFETY: plain getter.
    unsafe { libc::getuid() == 0 }
}

pub fn me() -> String {
    let uid = unsafe { libc::getuid() };
    moorust_users::all().into_iter().find(|u| u.uid == uid).map_or_else(|| "root".into(), |u| u.name)
}

/// Run a command with `input` on its standard input; its last words on success or failure.
pub fn feed(program: &str, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {}", program, e))?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    // Password prompts are not news.
    let last = said.lines().rev().map(|l| l.rsplit("password: ").next().unwrap_or(l).trim()).find(|l| !l.is_empty()).unwrap_or("").to_string();
    if out.status.success() {
        Ok(last)
    } else if last.is_empty() {
        Err(format!("{} failed", program))
    } else {
        Err(last)
    }
}

/// The same as root. `args[0]` is the full path of the program.
pub fn as_root(password: &str, args: &[&str], input: &str) -> Result<String, String> {
    if am_root() {
        return feed(args[0], &args[1..], input);
    }
    if password.is_empty() {
        return Err("type your password first".into());
    }
    let mut all = vec!["-S"];
    all.extend_from_slice(args);
    feed("/bin/sudo", &all, &format!("{}\n{}", password, input))
}
