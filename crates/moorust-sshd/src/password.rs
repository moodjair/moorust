//! Optional SSH password. There is none until `passwd` creates one.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead};
use std::net::IpAddr;
use std::sync::{Arc, LazyLock};

use moorust_users::{matches, MIN_PASSWORD};
use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};
use tokio::sync::{Mutex, OwnedMutexGuard};

pub fn is_set() -> bool {
    set_for("root")
}

pub fn set_for(user: &str) -> bool {
    moorust_users::has_password(user)
}

/// Turns at the password check. Hashing is deliberately expensive, so one attempt runs at
/// a time; each peer queues for that behind its own earlier attempts, so that however
/// many it makes, it is only once ahead of anyone else.
#[derive(Default)]
struct Turns {
    peers: std::sync::Mutex<HashMap<IpAddr, Arc<Mutex<()>>>>,
    check: Arc<Mutex<()>>,
}

impl Turns {
    async fn take(&self, ip: IpAddr) -> (OwnedMutexGuard<()>, OwnedMutexGuard<()>) {
        let peer = {
            let mut peers = self.peers.lock().unwrap();
            // Forget the peers nobody is waiting for.
            peers.retain(|_, turn| Arc::strong_count(turn) > 1);
            peers.entry(crate::limits::peer_key(ip)).or_default().clone()
        };
        let own = peer.lock_owned().await;
        (own, self.check.clone().lock_owned().await)
    }
}

pub async fn verify(ip: IpAddr, user: &str, password: &str) -> bool {
    static TURNS: LazyLock<Turns> = LazyLock::new(Turns::default);
    let _turn = TURNS.take(ip).await;
    let (user, password) = (user.to_string(), password.to_string());
    // Takes as long for an account without a password as for a wrong one.
    tokio::task::spawn_blocking(move || moorust_users::verify(&user, &password))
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
    if first.chars().count() < MIN_PASSWORD {
        return Err(format!("password needs at least {} characters", MIN_PASSWORD));
    }
    let second = read_hidden("Retype new password: ").map_err(|e| e.to_string())?;
    if first != second {
        return Err("passwords do not match".into());
    }
    moorust_users::set_password(user, &first)
}

/// `login` on the console: with only root, straight to the password (if any); with more
/// accounts, ask who is logging in.
pub fn run_login() -> i32 {
    use std::os::unix::process::CommandExt;
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        // SAFETY: ignoring a signal installs no handler code.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let several = moorust_users::all().len() > 1;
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
        let Some(user) = moorust_users::lookup(&name) else {
            // Same wait and answer as a wrong password, so names cannot be guessed.
            if let Ok(p) = read_hidden(&format!("Password for {}: ", name)) {
                let _ = moorust_users::verify(&name, &p);
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
            println!("Login incorrect");
            continue;
        };
        let stored = fs::read_to_string(moorust_users::password_path(&name));
        match stored {
            // Root without a password is the open console; other accounts always need one.
            Err(_) if user.uid == 0 => break user,
            Ok(stored) => match read_hidden(&format!("Password for {}: ", name)) {
                Ok(p) if matches(&p, &stored) => break user,
                Ok(_) => {}
                Err(_) => return 1,
            },
            Err(_) => {
                if let Ok(p) = read_hidden(&format!("Password for {}: ", name)) {
                    let _ = moorust_users::verify(&name, &p);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        println!("Login incorrect");
    };
    // Start in the home directory, as on any Linux login.
    let _ = fs::create_dir_all(&user.home);
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg0("sh")
        .arg("-l")
        .env("HOME", &user.home)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .current_dir(&user.home);
    // SAFETY: only async-signal-safe calls between fork and exec. The shell gets the
    // default signal handling back; login itself keeps ignoring them (see below).
    unsafe {
        cmd.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGHUP] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        })
    };
    if user.uid != 0 {
        // SAFETY: setgroups only drops privileges before exec.
        unsafe { cmd.pre_exec(|| { libc::setgroups(0, std::ptr::null()); Ok(()) }) };
        cmd.uid(user.uid).gid(user.gid);
    }
    // Login waits for the shell instead of becoming it, so that it can record the logout
    // for `last`. A hang-up of the terminal must not stop it before it has done so.
    // SAFETY: ignoring a signal installs no handler code.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let tty = moorust_users::sessions::tty_name(0);
    match cmd.spawn() {
        Ok(mut shell) => {
            moorust_users::sessions::start(&user.name, &tty, "-", std::process::id());
            let status = shell.wait();
            moorust_users::sessions::end(std::process::id());
            status.ok().and_then(|s| s.code()).unwrap_or(0)
        }
        Err(error) => {
            eprintln!("login: /bin/sh: {}", error);
            1
        }
    }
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
    let result = if moorust_users::lookup(name).is_none() {
        Err(format!("{}: no such user", name))
    } else if delete {
        match fs::remove_file(moorust_users::password_path(name)) {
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

    #[tokio::test]
    async fn one_peer_cannot_crowd_out_another() {
        let turns = Arc::new(Turns::default());
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let held = turns.take([10, 0, 0, 9].into()).await;
        let mut tasks = Vec::new();
        // Peer 1 asks four times, then peer 2 once.
        for peer in [1u8, 1, 1, 1, 2] {
            let (turns, order) = (turns.clone(), order.clone());
            tasks.push(tokio::spawn(async move {
                let _turn = turns.take([10, 0, 0, peer].into()).await;
                order.lock().unwrap().push(peer);
            }));
            tokio::task::yield_now().await;
        }
        drop(held);
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [1, 2, 1, 1, 1]);
    }
}
