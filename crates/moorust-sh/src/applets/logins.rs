//! `who`, `w`, `last` (from the login records that login, sshd and the desktop keep, see
//! moorust_users::sessions) and `logger` (a line in /var/log/messages).

use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use moorust_users::sessions::{self, Entry};

use super::{fmt_time, user_name, Opts};

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "who" => who(args),
        "w" => w(args),
        "last" => last(args),
        "logger" => logger(args),
        _ => return None,
    })
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn who_line(e: &Entry) -> String {
    let from = e.remote().map(|f| format!(" ({})", f)).unwrap_or_default();
    format!("{:<8} {:<12} {}{}", e.user, e.tty, fmt_time(e.time as i64, "%Y-%m-%d %H:%M"), from)
}

fn boot_time() -> u64 {
    fs::read_to_string("/proc/stat")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))
        .unwrap_or(0)
}

fn who(args: &[String]) -> Res {
    // `who am i` is the same as `who -m`.
    let am_i = args.len() == 2 && args[0] == "am" && args[1].eq_ignore_ascii_case("i");
    let args = if am_i { &[][..] } else { args };
    let o = Opts::parse(args, "Hbqma", "")?;
    if o.has('b') {
        println!("         system boot  {}", fmt_time(boot_time() as i64, "%Y-%m-%d %H:%M"));
        return Ok(0);
    }
    let mut list = sessions::current();
    if am_i || o.has('m') {
        let mine = sessions::tty_name(0);
        list.retain(|e| e.tty == mine);
    }
    if o.has('q') {
        println!("{}", list.iter().map(|e| e.user.as_str()).collect::<Vec<_>>().join(" "));
        println!("# users={}", list.len());
        return Ok(0);
    }
    if o.has('H') {
        println!("{:<8} {:<12} {:<16} COMMENT", "NAME", "LINE", "TIME");
    }
    for e in &list {
        println!("{}", who_line(e));
    }
    Ok(0)
}

/// How long ago a terminal was last typed on, written like `w` does.
pub fn idle(secs: u64) -> String {
    match secs {
        0..=59 => format!("{}.00s", secs),
        60..=3599 => format!("{}:{:02}", secs / 60, secs % 60),
        3600..=86399 => format!("{}:{:02}m", secs / 3600, (secs / 60) % 60),
        _ => format!("{}days", secs / 86400),
    }
}

/// `tty_nr` in /proc/PID/stat encodes the terminal device like this.
fn tty_nr(rdev: u64) -> u64 {
    let (major, minor) = (libc::major(rdev) as u64, libc::minor(rdev) as u64);
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// What is running in front on a terminal: the newest process of its foreground group.
fn foreground(tty: u64) -> Option<String> {
    let mut best: Option<(i64, String)> = None;
    for e in fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i64>() else { continue };
        let Ok(stat) = fs::read_to_string(e.path().join("stat")) else { continue };
        let Some(r) = stat.rfind(')') else { continue };
        let f: Vec<&str> = stat[r + 1..].split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<i64>().ok()).unwrap_or(-1);
        // Fields after the name: state ppid pgrp session tty_nr tpgid.
        if num(4) as u64 == tty && num(2) == num(5) && best.as_ref().is_none_or(|b| pid > b.0) {
            best = Some((pid, command(pid)));
        }
    }
    best.map(|b| b.1)
}

fn command(pid: i64) -> String {
    let raw = fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
    let line = String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string();
    if line.is_empty() {
        fs::read_to_string(format!("/proc/{}/comm", pid)).unwrap_or_default().trim().to_string()
    } else {
        line
    }
}

fn w(args: &[String]) -> Res {
    let o = Opts::parse(args, "hs", "")?;
    let list = sessions::current();
    let up = fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split('.').next().and_then(|v| v.parse::<u64>().ok())).unwrap_or(0);
    let load: Vec<String> = fs::read_to_string("/proc/loadavg").unwrap_or_default().split_whitespace().take(3).map(String::from).collect();
    if !o.has('h') {
        let days = match up / 86400 {
            0 => String::new(),
            1 => "1 day, ".into(),
            d => format!("{} days, ", d),
        };
        let n = list.len();
        println!(
            " {} up {}{:2}:{:02},  {} user{},  load average: {}",
            fmt_time(now() as i64, "%H:%M:%S"),
            days,
            (up / 3600) % 24,
            (up / 60) % 60,
            n,
            if n == 1 { "" } else { "s" },
            load.join(", ")
        );
        println!("{:<8} {:<8} {:<16} {:<7} {:>6}  WHAT", "USER", "TTY", "FROM", "LOGIN@", "IDLE");
    }
    let now = now();
    for e in &list {
        // The terminal's last access time is when someone last typed on it.
        let dev = fs::metadata(Path::new("/dev").join(&e.tty)).ok();
        let idle_for = dev.as_ref().map_or(String::from("?"), |m| idle(now.saturating_sub(m.atime().max(0) as u64)));
        let what = dev.and_then(|m| foreground(tty_nr(m.rdev()))).unwrap_or_else(|| command(e.pid as i64));
        let login_at = if now.saturating_sub(e.time) < 86400 { fmt_time(e.time as i64, "%H:%M") } else { fmt_time(e.time as i64, "%d%b%y") };
        println!("{:<8} {:<8} {:<16} {:<7} {:>6}  {}", e.user, e.tty, e.from, login_at, idle_for, what);
    }
    Ok(0)
}

/// One line of `last`, given the matching logout (if any) and whether it is still open.
pub fn last_line(e: &Entry, logout: Option<u64>, open: bool, booted: u64) -> String {
    let start = fmt_time(e.time as i64, "%a %b %e %H:%M");
    let end = match logout {
        Some(t) => {
            let d = t.saturating_sub(e.time) / 60;
            let span = if d >= 1440 { format!("({}+{:02}:{:02})", d / 1440, (d / 60) % 24, d % 60) } else { format!("({:02}:{:02})", d / 60, d % 60) };
            format!("- {}  {}", fmt_time(t as i64, "%H:%M"), span)
        }
        None if open => "  still logged in".into(),
        // Started before this boot and never closed: the machine went down under it.
        None if e.time < booted => "- down".into(),
        None => "  gone - no logout".into(),
    };
    format!("{:<8} {:<12} {:<16} {} {}", e.user, e.tty, e.from.replace('-', ""), start, end)
}

/// Pair each login with its logout (same process and terminal, later in the file) and
/// return them newest first.
pub fn pair(history: &[Entry]) -> Vec<(Entry, Option<u64>)> {
    let mut out = Vec::new();
    for (i, e) in history.iter().enumerate().filter(|(_, e)| e.login) {
        let logout = history[i + 1..]
            .iter()
            .take_while(|x| !(x.login && x.pid == e.pid && x.tty == e.tty))
            .find(|x| !x.login && x.pid == e.pid && x.tty == e.tty)
            .map(|x| x.time);
        out.push((e.clone(), logout));
    }
    out.reverse();
    out
}

fn last(args: &[String]) -> Res {
    // `last -5` is short for `last -n 5`.
    let args: Vec<String> = args.iter().map(|a| if a.len() > 1 && a[1..].chars().all(|c| c.is_ascii_digit()) && a.starts_with('-') { format!("-n{}", &a[1..]) } else { a.clone() }).collect();
    let o = Opts::parse(&args, "", "n")?;
    let limit: usize = match o.value('n') {
        Some(v) => v.parse().map_err(|_| format!("bad number '{}'", v))?,
        None => usize::MAX,
    };
    let history = sessions::history();
    let current = sessions::current();
    let booted = boot_time();
    let mut stdout = io::stdout().lock();
    for (e, logout) in pair(&history).into_iter().filter(|(e, _)| o.args.is_empty() || o.args.iter().any(|a| *a == e.user || *a == e.tty)).take(limit) {
        let open = logout.is_none() && current.iter().any(|c| c.pid == e.pid && c.tty == e.tty && c.time == e.time);
        writeln!(stdout, "{}", last_line(&e, logout, open, booted)).map_err(|e| e.to_string())?;
    }
    let first = history.first().map_or(now(), |e| e.time);
    writeln!(stdout, "\nwtmp begins {}", fmt_time(first as i64, "%a %b %e %H:%M:%S %Y")).map_err(|e| e.to_string())?;
    Ok(0)
}

const MESSAGES: &str = "/var/log/messages";

fn logger(args: &[String]) -> Res {
    let o = Opts::parse(args, "is", "tp")?;
    let uid = rustix::process::getuid().as_raw();
    let tag = o.value('t').map(str::to_string).unwrap_or_else(|| user_name(uid));
    let tag = if o.has('i') { format!("{}[{}]", tag, std::process::id()) } else { tag };
    let messages: Vec<String> = if o.args.is_empty() {
        io::stdin().lock().lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).collect()
    } else {
        vec![o.args.join(" ")]
    };
    // A small log: start a new file (keeping one old one) once it passes 1 MiB.
    if fs::metadata(MESSAGES).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = fs::rename(MESSAGES, format!("{}.1", MESSAGES));
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(MESSAGES).map_err(|e| format!("{}: {}", MESSAGES, e))?;
    for m in messages {
        let line = format!("{} {}: {}", fmt_time(now() as i64, "%Y-%m-%d %H:%M:%S"), tag, m);
        writeln!(f, "{}", line).map_err(|e| format!("{}: {}", MESSAGES, e))?;
        if o.has('s') {
            eprintln!("{}", line);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(login: bool, tty: &str, time: u64, pid: u32) -> Entry {
        Entry { login, ..Entry::new("root", tty, "-", time, pid) }
    }

    #[test]
    fn pairs_logins_with_logouts() {
        let h = [e(true, "ttyS0", 100, 5), e(true, "pts/0", 200, 9), e(false, "ttyS0", 400, 5), e(true, "ttyS0", 500, 5)];
        let p = pair(&h);
        assert_eq!(p.len(), 3);
        // Newest first; the second login on ttyS0 (same pid after a reboot) has no logout.
        assert_eq!((p[0].0.time, p[0].1), (500, None));
        assert_eq!((p[1].0.tty.as_str(), p[1].1), ("pts/0", None));
        assert_eq!((p[2].0.time, p[2].1), (100, Some(400)));
    }

    #[test]
    fn line_endings() {
        let l = e(true, "ttyS0", 1000, 1);
        assert!(last_line(&l, Some(1000 + 3 * 3600 + 7 * 60), false, 0).ends_with("(03:07)"));
        assert!(last_line(&l, Some(1000 + 26 * 3600), false, 0).ends_with("(1+02:00)"));
        assert!(last_line(&l, None, true, 0).ends_with("still logged in"));
        assert!(last_line(&l, None, false, 0).ends_with("gone - no logout"));
        assert!(last_line(&l, None, false, 5000).ends_with("- down"));
        assert_eq!(idle(5), "5.00s");
        assert_eq!(idle(125), "2:05");
        assert_eq!(idle(7260), "2:01m");
        assert_eq!(idle(3 * 86400), "3days");
    }

    #[test]
    fn tty_numbers() {
        // /dev/pts/3 is 136:3, /dev/ttyS0 4:64.
        assert_eq!(tty_nr(libc::makedev(136, 3)), (136 << 8) | 3);
        assert_eq!(tty_nr(libc::makedev(4, 64)), (4 << 8) | 64);
    }
}
