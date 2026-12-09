//! Optional SSH password. There is none until `passwd` creates one.

use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use argon2::password_hash::{rand_core::OsRng, PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};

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
    set_for("root")
}

pub fn set_for(user: &str) -> bool {
    fs::read_to_string(crate::users::password_path(user)).is_ok_and(|s| PasswordHash::new(s.trim()).is_ok())
}

pub async fn verify(user: &str, password: &str) -> bool {
    // Hashing is deliberately expensive, so attempts are checked one at a time.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(stored) = fs::read_to_string(crate::users::password_path(user)) else {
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

fn set(user: &str) -> Result<(), String> {
    let first = read_hidden(&format!("New password for {}: ", user)).map_err(|e| e.to_string())?;
    if first.chars().count() < MIN_LENGTH {
        return Err(format!("password needs at least {} characters", MIN_LENGTH));
    }
    let second = read_hidden("Retype new password: ").map_err(|e| e.to_string())?;
    if first != second {
        return Err("passwords do not match".into());
    }
    let path = crate::users::password_path(user);
    write_private(&path, hash(&first)?.as_bytes()).map_err(|e| format!("{}: {}", path, e))
}

/// `login` on the console: with only root, straight to the password (if any); with more
/// accounts, ask who is logging in.
pub fn run_login() -> i32 {
    use std::os::unix::process::CommandExt;
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        // SAFETY: ignoring a signal installs no handler code.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let several = crate::users::all().len() > 1;
    let user = loop {
        let name = if several {
            eprint!("moorust login: ");
            let mut line = String::new();
            if io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
                return 1;
            }
            line.trim().to_string()
        } else {
            "root".to_string()
        };
        let Some(user) = crate::users::lookup(&name) else {
            // Same wait and answer as a wrong password, so names cannot be guessed.
            let _ = read_hidden(&format!("Password for {}: ", name));
            std::thread::sleep(std::time::Duration::from_secs(2));
            println!("Login incorrect");
            continue;
        };
        let stored = fs::read_to_string(crate::users::password_path(&name));
        match stored {
            // Root without a password is the open console; other accounts always need one.
            Err(_) if user.uid == 0 => break user,
            Ok(stored) => match read_hidden(&format!("Password for {}: ", name)) {
                Ok(p) if matches(&p, &stored) => break user,
                Ok(_) => {}
                Err(_) => return 1,
            },
            Err(_) => {
                let _ = read_hidden(&format!("Password for {}: ", name));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        println!("Login incorrect");
    };
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        // SAFETY: restoring the default before exec.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
    // Start in the home directory, as on any Linux login.
    let _ = fs::create_dir_all(&user.home);
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg0("sh")
        .arg("-l")
        .env("HOME", &user.home)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .current_dir(&user.home);
    if user.uid != 0 {
        // SAFETY: setgroups only drops privileges before exec.
        unsafe { cmd.pre_exec(|| { libc::setgroups(0, std::ptr::null()); Ok(()) }) };
        cmd.uid(user.uid).gid(user.gid);
    }
    let error = cmd.exec();
    eprintln!("login: /bin/sh: {}", error);
    1
}

/// `passwd [USER]` sets a password, used by the console and SSH; `passwd -d [USER]` removes it.
pub fn run_passwd(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 {
        eprintln!("passwd: only root can set passwords (the files are private); ask root: passwd NAME");
        return 1;
    }
    let (delete, name) = match words[..] {
        [] => (false, "root"),
        ["-d"] => (true, "root"),
        ["-d", n] => (true, n),
        [n] if !n.starts_with('-') => (false, n),
        _ => {
            eprintln!("passwd: usage: passwd [-d] [USER]");
            return 1;
        }
    };
    let result = if crate::users::lookup(name).is_none() {
        Err(format!("{}: no such user", name))
    } else if delete {
        match fs::remove_file(crate::users::password_path(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(if name == "root" { "password removed; open console, SSH accepts keys only" } else { "password removed; this user cannot log in with a password" }),
        }
    } else {
        set(name).map(|()| "password updated")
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
