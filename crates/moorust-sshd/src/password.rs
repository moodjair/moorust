//! Optional SSH password. There is none until `passwd` creates one.

use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use argon2::password_hash::{rand_core::OsRng, PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};

const PATH: &str = "/etc/ssh/password";
const MIN_LENGTH: usize = 8;

/// Create or replace a file that only root may read.
pub fn write_private(path: &str, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()
}

fn hash(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

fn matches(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored.trim()).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

pub fn is_set() -> bool {
    fs::read_to_string(PATH).is_ok_and(|s| PasswordHash::new(s.trim()).is_ok())
}

pub async fn verify(password: &str) -> bool {
    // Hashing is deliberately expensive, so attempts are checked one at a time.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(stored) = fs::read_to_string(PATH) else {
        return false;
    };
    let _guard = ONE_AT_A_TIME.lock().await;
    let password = password.to_string();
    tokio::task::spawn_blocking(move || matches(&password, &stored))
        .await
        .unwrap_or(false)
}

/// Read one line with terminal echo off (plain read when input is a pipe).
fn read_hidden(prompt: &str) -> io::Result<String> {
    eprint!("{}", prompt);
    let stdin = rustix::stdio::stdin();
    let saved = tcgetattr(stdin).ok();
    if let Some(t) = &saved {
        let mut quiet = t.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(stdin, OptionalActions::Flush, &quiet)?;
    }
    let mut line = String::new();
    let result = io::stdin().lock().read_line(&mut line);
    if let Some(t) = &saved {
        tcsetattr(stdin, OptionalActions::Now, t)?;
        eprintln!();
    }
    result?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn set() -> Result<(), String> {
    let first = read_hidden("New password for root: ").map_err(|e| e.to_string())?;
    if first.chars().count() < MIN_LENGTH {
        return Err(format!("password needs at least {} characters", MIN_LENGTH));
    }
    let second = read_hidden("Retype new password: ").map_err(|e| e.to_string())?;
    if first != second {
        return Err("passwords do not match".into());
    }
    write_private(PATH, hash(&first)?.as_bytes()).map_err(|e| format!("{}: {}", PATH, e))
}

/// `login` on the console: ask for the password if one is set, then become the shell.
pub fn run_login() -> i32 {
    use std::os::unix::process::CommandExt;
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        // SAFETY: ignoring a signal installs no handler code.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    while let Ok(stored) = fs::read_to_string(PATH) {
        match read_hidden("Password for root: ") {
            Ok(p) if matches(&p, &stored) => break,
            Ok(_) => {
                std::thread::sleep(std::time::Duration::from_secs(2));
                println!("Login incorrect");
            }
            Err(_) => return 1,
        }
    }
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        // SAFETY: restoring the default before exec.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
    // Start in the home directory, as on any Linux login.
    let _ = fs::create_dir_all("/root");
    let error = std::process::Command::new("/bin/sh")
        .arg0("sh")
        .arg("-l")
        .env("HOME", "/root")
        .current_dir("/root")
        .exec();
    eprintln!("login: /bin/sh: {}", error);
    1
}

/// `passwd` sets the root password, used by the console and SSH; `passwd -d` removes it.
pub fn run_passwd(args: &[String]) -> i32 {
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["root"] => set().map(|()| "password updated; the console now asks for it and SSH accepts it"),
        ["-d"] => match fs::remove_file(PATH) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok("password removed; open console, SSH accepts keys only"),
        },
        _ => Err("usage: passwd [-d] [root]".into()),
    };
    match result {
        Ok(message) => {
            println!("passwd: {}", message);
            0
        }
        Err(e) => {
            eprintln!("passwd: {}", e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_roundtrip() {
        let stored = hash("rahasia-123").unwrap();
        assert!(stored.starts_with("$argon2"));
        assert!(matches("rahasia-123", &stored));
        assert!(!matches("rahasia-124", &stored));
        assert!(!matches("", "not a hash"));
    }
}
