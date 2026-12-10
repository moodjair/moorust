//! System, process and session applets, plus dispatch into the full-screen programs.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{open, statvfs, Mode, OFlags};
use rustix::system::{reboot, uname, RebootCommand};

use super::Opts;
use crate::cmds::format_bytes;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    let strs: Vec<&str> = args.iter().map(String::as_str).collect();
    Some(match name {
        "nano" | "edit" => Ok(crate::nano::run_nano_args(&strs)),
        "vi" | "vim" => Ok(crate::vi::run_vi_args(&strs)),
        "mc" => Ok(crate::mc::run_mc_args(&strs)),
        "fbview" => crate::fbview::run(args),
        "top" | "htop" => Ok(crate::top::run_top_args(&strs)),
        "less" | "more" => Ok(crate::pager::run_pager(&strs)),
        "pwd" => std::env::current_dir()
            .map(|p| {
                println!("{}", p.display());
                0
            })
            .map_err(|e| e.to_string()),
        "env" => env(args),
        "which" => which(args),
        "xargs" => xargs(args),
        "sleep" => sleep(args),
        "date" => date(args),
        "timezone" => timezone(args),
        "uname" => cmd_uname(args),
        "whoami" => {
            println!("{}", user_name(rustix::process::getuid().as_raw()));
            Ok(0)
        }
        "id" => {
            let (u, g) = (
                rustix::process::getuid().as_raw(),
                rustix::process::getgid().as_raw(),
            );
            println!(
                "uid={}({}) gid={}({}) groups={}({})",
                u,
                user_name(u),
                g,
                user_name(g),
                g,
                user_name(g)
            );
            Ok(0)
        }
        "clear" => {
            print!("\x1b[H\x1b[2J\x1b[3J");
            Ok(0)
        }
        "sync" => {
            rustix::fs::sync();
            Ok(0)
        }
        "reboot" => power(args, libc::SIGTERM, RebootCommand::Restart),
        "poweroff" | "halt" => power(args, libc::SIGUSR2, RebootCommand::PowerOff),
        "ps" => ps(args),
        "kill" => kill(args),
        "killall" => killall(args),
        "free" => free(args),
        "uptime" => uptime(),
        "df" => df(args),
        "dmesg" => dmesg(args),
        "mount" => mount(args),
        "umount" => umount(args),
        "lsmod" => lsmod(),
        "insmod" => insmod(args),
        "modprobe" => super::modules::modprobe(args),
        "rmmod" => rmmod(args),
        _ => return None,
    })
}

pub fn user_name(id: u32) -> String {
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    passwd
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() > 2 && f[2].parse() == Ok(id)).then(|| f[0].to_string())
        })
        .unwrap_or_else(|| {
            if id == 0 {
                "root".into()
            } else {
                id.to_string()
            }
        })
}

/// `strftime` through libc, which also honours `TZ`.
pub fn fmt_time(secs: i64, format: &str) -> String {
    load_zone();
    let Ok(f) = CString::new(format) else {
        return String::new();
    };
    // SAFETY: `tm` is plain data filled by localtime_r; strftime respects the buffer length.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return String::new();
        }
        let mut buf = [0u8; 256];
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), f.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Zone names and the POSIX rule they stand for (the image has no zoneinfo files).
const ZONES: &[(&str, &str)] = &[
    ("UTC", "UTC0"),
    ("Asia/Jakarta", "WIB-7"),
    ("WIB", "WIB-7"),
    ("Asia/Makassar", "WITA-8"),
    ("WITA", "WITA-8"),
    ("Asia/Jayapura", "WIT-9"),
    ("WIT", "WIT-9"),
    ("Asia/Singapore", "SGT-8"),
    ("Asia/Kuala_Lumpur", "MYT-8"),
    ("Asia/Bangkok", "ICT-7"),
    ("Asia/Manila", "PST-8"),
    ("Asia/Tokyo", "JST-9"),
    ("Asia/Seoul", "KST-9"),
    ("Asia/Shanghai", "CST-8"),
    ("Asia/Hong_Kong", "HKT-8"),
    ("Asia/Kolkata", "IST-5:30"),
    ("Asia/Dubai", "GST-4"),
    ("Asia/Riyadh", "AST-3"),
    ("Australia/Perth", "AWST-8"),
    ("Australia/Sydney", "AEST-10AEDT,M10.1.0,M4.1.0/3"),
    ("Europe/London", "GMT0BST,M3.5.0/1,M10.5.0"),
    ("Europe/Paris", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Europe/Berlin", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Europe/Amsterdam", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Europe/Moscow", "MSK-3"),
    ("America/New_York", "EST5EDT,M3.2.0,M11.1.0"),
    ("America/Chicago", "CST6CDT,M3.2.0,M11.1.0"),
    ("America/Denver", "MST7MDT,M3.2.0,M11.1.0"),
    ("America/Los_Angeles", "PST8PDT,M3.2.0,M11.1.0"),
    ("America/Sao_Paulo", "BRT3"),
];
const ZONE_FILE: &str = "/etc/TZ";

/// Use the zone in /etc/TZ unless TZ is already set (done once per process).
fn load_zone() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("TZ").is_some() {
            return;
        }
        if let Ok(text) = fs::read_to_string(ZONE_FILE) {
            let name = text.trim();
            if !name.is_empty() {
                let rule = ZONES.iter().find(|z| z.0.eq_ignore_ascii_case(name)).map_or(name, |z| z.1);
                // SAFETY: runs once, before the time is formatted; the applets are single-threaded.
                unsafe { std::env::set_var("TZ", rule) };
            }
        }
    });
}

fn timezone(args: &[String]) -> Res {
    match args.first().map(String::as_str) {
        None => {
            let current = fs::read_to_string(ZONE_FILE).map(|t| t.trim().to_string()).unwrap_or_default();
            println!("{}", if current.is_empty() { "UTC" } else { &current });
            Ok(0)
        }
        Some("list") => {
            for (n, r) in ZONES {
                println!("{:<22} {}", n, r);
            }
            Ok(0)
        }
        Some(name) => {
            // A name from the list, or a POSIX rule such as UTC-7.
            let known = ZONES.iter().any(|z| z.0.eq_ignore_ascii_case(name));
            if !known && !name.chars().any(|c| c.is_ascii_digit()) {
                return Err(format!("timezone: unknown zone '{}' (timezone list, or a POSIX rule like WIB-7)", name));
            }
            fs::write(ZONE_FILE, format!("{}\n", name)).map_err(|e| format!("timezone: {}: {}", ZONE_FILE, e))?;
            // SAFETY: single-threaded process.
            unsafe { std::env::remove_var("TZ") };
            println!("{}", fmt_time(now_secs(), "%Y-%m-%d %H:%M:%S %Z"));
            Ok(0)
        }
    }
}

/// "2026-12-09 14:30[:05]", "2026-12-09", "14:30" or "@epoch" in the local zone.
fn parse_when(text: &str, now: i64) -> Result<i64, String> {
    load_zone();
    if let Some(e) = text.strip_prefix('@') {
        return e.parse().map_err(|_| format!("bad time '{}'", text));
    }
    let bad = || format!("date: cannot read '{}' (use 'YYYY-MM-DD HH:MM[:SS]')", text);
    // SAFETY: tm is plain data; localtime_r/mktime only touch it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let mut date = None;
        let mut clock = None;
        for part in text.split(|c: char| c == ' ' || c == 'T').filter(|p| !p.is_empty()) {
            if part.contains('-') {
                let n: Vec<i32> = part.split('-').map(|x| x.parse().map_err(|_| bad())).collect::<Result<_, _>>()?;
                if n.len() != 3 { return Err(bad()); }
                date = Some((n[0], n[1], n[2]));
            } else if part.contains(':') {
                let n: Vec<i32> = part.split(':').map(|x| x.parse().map_err(|_| bad())).collect::<Result<_, _>>()?;
                if n.len() < 2 || n.len() > 3 { return Err(bad()); }
                clock = Some((n[0], n[1], *n.get(2).unwrap_or(&0)));
            } else {
                return Err(bad());
            }
        }
        if date.is_none() && clock.is_none() { return Err(bad()); }
        if let Some((y, m, d)) = date {
            tm.tm_year = y - 1900;
            tm.tm_mon = m - 1;
            tm.tm_mday = d;
            if clock.is_none() { tm.tm_hour = 0; tm.tm_min = 0; tm.tm_sec = 0; }
        }
        if let Some((h, mi, s)) = clock {
            tm.tm_hour = h;
            tm.tm_min = mi;
            tm.tm_sec = s;
        }
        tm.tm_isdst = -1;
        let t = libc::mktime(&mut tm);
        if t == -1 { return Err(bad()); }
        Ok(t as i64)
    }
}

fn date(args: &[String]) -> Res {
    let mut format = "%a %b %e %H:%M:%S %Z %Y".to_string();
    let mut set = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-u" {
            // SAFETY: single-threaded process.
            unsafe { std::env::set_var("TZ", "UTC0") };
        } else if a == "-s" || a == "--set" {
            set = Some(it.next().ok_or("date: -s needs a time")?.clone());
        } else if let Some(v) = a.strip_prefix("--set=") {
            set = Some(v.to_string());
        } else if let Some(f) = a.strip_prefix('+') {
            format = f.to_string();
        } else {
            return Err("usage: date [-u] [+FORMAT] | date -s 'YYYY-MM-DD HH:MM[:SS]'".into());
        }
    }
    if let Some(text) = set {
        let when = parse_when(&text, now_secs())?;
        let ts = libc::timespec { tv_sec: when as _, tv_nsec: 0 };
        // SAFETY: passes a pointer to a live timespec.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
            return Err(format!("date: cannot set the clock: {}", io::Error::last_os_error()));
        }
    }
    println!("{}", fmt_time(now_secs(), &format));
    Ok(0)
}

fn cmd_uname(args: &[String]) -> Res {
    let o = Opts::parse(args, "asnrvmo", "")?;
    let i = uname();
    let fields = [
        ('s', i.sysname().to_string_lossy().into_owned()),
        ('n', i.nodename().to_string_lossy().into_owned()),
        ('r', i.release().to_string_lossy().into_owned()),
        ('v', i.version().to_string_lossy().into_owned()),
        ('m', i.machine().to_string_lossy().into_owned()),
        ('o', "MooRust".to_string()),
    ];
    let picked: Vec<&str> = fields
        .iter()
        .filter(|(c, _)| o.has('a') || o.has(*c) || (args.is_empty() && *c == 's'))
        .map(|f| f.1.as_str())
        .collect();
    println!("{}", picked.join(" "));
    Ok(0)
}

fn env(args: &[String]) -> Res {
    let mut vars: Vec<(String, String)> = std::env::vars().collect();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "-i" {
            vars.clear();
        } else if let Some((k, v)) = a.split_once('=') {
            vars.retain(|x| x.0 != k);
            vars.push((k.into(), v.into()));
        } else {
            break;
        }
        i += 1;
    }
    match args.get(i) {
        Some(cmd) => {
            let st = std::process::Command::new(cmd)
                .args(&args[i + 1..])
                .env_clear()
                .envs(vars)
                .status()
                .map_err(|e| format!("{}: {}", cmd, e))?;
            Ok(st.code().unwrap_or(128))
        }
        None => {
            for (k, v) in vars {
                println!("{}={}", k, v);
            }
            Ok(0)
        }
    }
}

fn which(args: &[String]) -> Res {
    let path = std::env::var("PATH").unwrap_or_else(|_| "/bin".into());
    let mut rc = 0;
    for a in args {
        let found = path
            .split(':')
            .map(|d| Path::new(d).join(a))
            .find(|p| p.is_file());
        match found {
            Some(p) => println!("{}", p.display()),
            None => rc = 1,
        }
    }
    Ok(rc)
}

fn xargs(args: &[String]) -> Res {
    // Only leading flags belong to xargs; the rest is the command and its own flags.
    let (mut nul, mut no_empty, mut per, mut replace, mut i) = (false, false, None, None, 0);
    // Accept attached values (`-n1`, `-I{}`) as well as separate ones.
    let args: Vec<String> = args
        .iter()
        .enumerate()
        .flat_map(|(k, a)| {
            let leading = args[..k].iter().all(|x| x.starts_with('-') || x.parse::<u32>().is_ok());
            match a.get(..2) {
                Some(f @ ("-n" | "-I")) if leading && a.len() > 2 => {
                    vec![f.to_string(), a[2..].to_string()]
                }
                _ => vec![a.clone()],
            }
        })
        .collect();
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-0" => nul = true,
            "-r" => no_empty = true,
            "-n" => {
                i += 1;
                per = args.get(i).and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0);
                if per.is_none() {
                    return Err("-n needs a positive number".into());
                }
            }
            "-I" => {
                i += 1;
                replace = Some(args.get(i).ok_or("-I needs a string")?.clone());
            }
            f if f.starts_with('-') => return Err(format!("invalid option '{}'", f)),
            _ => break,
        }
        i += 1;
    }
    let mut base: Vec<String> = args[i..].to_vec();
    if base.is_empty() {
        base.push("echo".into());
    }
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| e.to_string())?;
    let items: Vec<&str> = if nul {
        input.split('\0').filter(|s| !s.is_empty()).collect()
    } else if replace.is_some() {
        input.lines().map(str::trim).filter(|s| !s.is_empty()).collect()
    } else {
        input.split_whitespace().collect()
    };

    let batches: Vec<Vec<String>> = if let Some(r) = &replace {
        items
            .iter()
            .map(|it| base.iter().map(|b| b.replace(r, it)).collect())
            .collect()
    } else if items.is_empty() {
        if no_empty {
            Vec::new()
        } else {
            vec![base.clone()]
        }
    } else {
        items
            .chunks(per.unwrap_or(1000))
            .map(|c| {
                let mut argv = base.clone();
                argv.extend(c.iter().map(|s| s.to_string()));
                argv
            })
            .collect()
    };
    let mut rc = 0;
    for argv in batches {
        let st = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("{}: {}", argv[0], e))?;
        if !st.success() {
            rc = 123;
        }
    }
    Ok(rc)
}

fn sleep(args: &[String]) -> Res {
    if args.is_empty() {
        return Err("missing operand".into());
    }
    let mut total = 0.0;
    for a in args {
        let (num, mult) = match a.chars().last() {
            Some('s') => (&a[..a.len() - 1], 1.0),
            Some('m') => (&a[..a.len() - 1], 60.0),
            Some('h') => (&a[..a.len() - 1], 3600.0),
            Some('d') => (&a[..a.len() - 1], 86400.0),
            _ => (a.as_str(), 1.0),
        };
        let v: f64 = num
            .parse()
            .ok()
            .filter(|v| (0.0..1e9).contains(v))
            .ok_or_else(|| format!("invalid time interval '{}'", a))?;
        total += v * mult;
    }
    std::thread::sleep(Duration::from_secs_f64(total));
    Ok(0)
}

/// Ask the MooRust init to stop everything and unmount the disk; `-f` skips that.
fn power(args: &[String], signal: i32, cmd: RebootCommand) -> Res {
    rustix::fs::sync();
    let forced = args.iter().any(|a| a == "-f");
    if !forced && std::fs::read_link("/proc/1/exe").is_ok_and(|p| p == std::path::Path::new("/init"))
    {
        // SAFETY: kill has no memory-safety preconditions.
        if unsafe { libc::kill(1, signal) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        return Ok(0);
    }
    reboot(cmd).map_err(|e| e.to_string())?;
    Ok(0)
}

struct Proc {
    pid: i32,
    ppid: i32,
    comm: String,
    state: char,
    ticks: u64,
    vsz_kb: u64,
    rss_kb: u64,
    cmdline: String,
    uid: u32,
}

fn processes() -> Result<Vec<Proc>, String> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    for e in fs::read_dir("/proc").map_err(|e| e.to_string())?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        let (Some(l), Some(r)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let f: Vec<&str> = stat[r + 1..].split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let comm = stat[l + 1..r].to_string();
        let raw = fs::read(e.path().join("cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string();
        out.push(Proc {
            pid,
            ppid: num(1) as i32,
            state: f.first().and_then(|s| s.chars().next()).unwrap_or('?'),
            ticks: num(11) + num(12),
            vsz_kb: num(20) / 1024,
            rss_kb: num(21) * 4,
            cmdline: if cmdline.is_empty() {
                format!("[{}]", comm)
            } else {
                cmdline
            },
            comm,
            uid: e.metadata().map(|m| m.uid()).unwrap_or(0),
        });
    }
    out.sort_by_key(|p| p.pid);
    Ok(out)
}

fn ps(args: &[String]) -> Res {
    // Every process is always listed; the usual `aux` / `-ef` spellings pick the columns.
    let flags: String = args.join("").replace('-', "");
    if let Some(c) = flags.chars().find(|c| !"aeflAuxw".contains(*c)) {
        return Err(format!("unsupported option '{}'", c));
    }
    let list = processes()?;
    let time = |t: u64| format!("{}:{:02}", t / 6000, (t / 100) % 60);
    if flags.contains('u') {
        println!("USER         PID %MEM    VSZ   RSS STAT   TIME COMMAND");
        let total = meminfo("MemTotal").max(1);
        for p in list {
            println!(
                "{:<8} {:>7} {:>4.1} {:>6} {:>5} {:<4} {:>6} {}",
                user_name(p.uid),
                p.pid,
                p.rss_kb as f64 * 100.0 / total as f64,
                p.vsz_kb,
                p.rss_kb,
                p.state,
                time(p.ticks),
                p.cmdline
            );
        }
    } else if flags.contains('f') {
        println!("UID          PID    PPID     TIME CMD");
        for p in list {
            println!(
                "{:<8} {:>7} {:>7} {:>8} {}",
                user_name(p.uid),
                p.pid,
                p.ppid,
                time(p.ticks),
                p.cmdline
            );
        }
    } else {
        println!("    PID STAT   TIME COMMAND");
        for p in list {
            println!("{:>7} {:<4} {:>6} {}", p.pid, p.state, time(p.ticks), p.cmdline);
        }
    }
    Ok(0)
}

const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("KILL", 9),
    ("USR1", 10),
    ("USR2", 12),
    ("TERM", 15),
    ("CONT", 18),
    ("STOP", 19),
];

fn parse_signal(s: &str) -> Result<i32, String> {
    let name = s.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    SIGNALS
        .iter()
        .find(|x| x.0 == name)
        .map(|x| x.1)
        .or_else(|| name.parse().ok().filter(|n| (0..=64).contains(n)))
        .ok_or_else(|| format!("unknown signal '{}'", s))
}

/// Split an optional leading `-SIG` / `-s SIG` from the targets.
fn signal_args(args: &[String]) -> Result<(i32, &[String]), String> {
    match args.first().map(String::as_str) {
        Some("-s") => Ok((
            parse_signal(args.get(1).ok_or("-s needs a signal")?)?,
            &args[2..],
        )),
        Some("--") => Ok((15, &args[1..])),
        Some(f) if f.starts_with('-') && f.len() > 1 => Ok((parse_signal(&f[1..])?, &args[1..])),
        _ => Ok((15, args)),
    }
}

fn send(pid: i32, sig: i32) -> io::Result<()> {
    // SAFETY: kill(2) has no memory-safety preconditions.
    if unsafe { libc::kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn kill(args: &[String]) -> Res {
    if args.first().is_some_and(|a| a == "-l") {
        for (n, s) in SIGNALS {
            println!("{:>2}) SIG{}", s, n);
        }
        return Ok(0);
    }
    let (sig, targets) = signal_args(args)?;
    if targets.is_empty() {
        return Err("usage: kill [-SIGNAL] PID...".into());
    }
    let mut rc = 0;
    for t in targets {
        // `%N` job specs are not visible to an external command.
        let res = t
            .parse::<i32>()
            .map_err(|_| "arguments must be process IDs".to_string())
            .and_then(|pid| send(pid, sig).map_err(|e| e.to_string()));
        if let Err(e) = res {
            eprintln!("kill: {}: {}", t, e);
            rc = 1;
        }
    }
    Ok(rc)
}

fn killall(args: &[String]) -> Res {
    let (sig, names) = signal_args(args)?;
    if names.is_empty() {
        return Err("usage: killall [-SIGNAL] NAME...".into());
    }
    let me = std::process::id() as i32;
    let list = processes()?;
    let mut rc = 0;
    for name in names {
        let mut found = false;
        for p in list.iter().filter(|p| p.pid != me) {
            // argv[0] distinguishes multi-call applets that share one binary.
            let argv0 = p.cmdline.split(' ').next().unwrap_or("");
            if p.comm == *name || argv0.rsplit('/').next() == Some(name) {
                found |= send(p.pid, sig).is_ok();
            }
        }
        if !found {
            eprintln!("killall: {}: no process found", name);
            rc = 1;
        }
    }
    Ok(rc)
}

fn meminfo(key: &str) -> u64 {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn free(args: &[String]) -> Res {
    let o = Opts::parse(args, "hkmg", "")?;
    let show = |kb: u64| -> String {
        if o.has('h') {
            format_bytes(kb * 1024)
        } else if o.has('m') {
            (kb / 1024).to_string()
        } else if o.has('g') {
            (kb / 1024 / 1024).to_string()
        } else {
            kb.to_string()
        }
    };
    let (total, free, avail) = (
        meminfo("MemTotal"),
        meminfo("MemFree"),
        meminfo("MemAvailable"),
    );
    let cache = meminfo("Buffers") + meminfo("Cached") + meminfo("SReclaimable");
    println!(
        "{:<7}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}",
        "", "total", "used", "free", "shared", "buff/cache", "available"
    );
    println!(
        "{:<7}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}",
        "Mem:",
        show(total),
        show(total.saturating_sub(avail)),
        show(free),
        show(meminfo("Shmem")),
        show(cache),
        show(avail)
    );
    let (st, sf) = (meminfo("SwapTotal"), meminfo("SwapFree"));
    println!(
        "{:<7}{:>12}{:>12}{:>12}",
        "Swap:",
        show(st),
        show(st.saturating_sub(sf)),
        show(sf)
    );
    Ok(0)
}

fn uptime() -> Res {
    let read = |p: &str| fs::read_to_string(p).map_err(|e| format!("{}: {}", p, e));
    let secs: u64 = read("/proc/uptime")?
        .split('.')
        .next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let load: Vec<String> = read("/proc/loadavg")?
        .split_whitespace()
        .take(3)
        .map(String::from)
        .collect();
    let (d, h, m) = (secs / 86400, (secs / 3600) % 24, (secs / 60) % 60);
    let days = if d > 0 {
        format!("{} day{}, ", d, if d == 1 { "" } else { "s" })
    } else {
        String::new()
    };
    println!(
        " {} up {}{:2}:{:02},  load average: {}",
        fmt_time(now_secs(), "%H:%M:%S"),
        days,
        h,
        m,
        load.join(", ")
    );
    Ok(0)
}

fn df(args: &[String]) -> Res {
    let o = Opts::parse(args, "hkaT", "")?;
    let mounts = fs::read_to_string("/proc/mounts").map_err(|e| e.to_string())?;
    let size = |b: u64| {
        if o.has('h') {
            format_bytes(b)
        } else {
            (b / 1024).to_string()
        }
    };
    println!(
        "{:<14} {:<10} {:>10} {:>10} {:>10} {:>4} Mounted on",
        "Filesystem",
        "Type",
        if o.has('h') { "Size" } else { "1K-blocks" },
        "Used",
        "Avail",
        "Use%"
    );
    for line in mounts.lines() {
        let c: Vec<&str> = line.split_whitespace().collect();
        if c.len() < 3 {
            continue;
        }
        let Ok(st) = statvfs(c[1]) else { continue };
        let total = st.f_blocks.saturating_mul(st.f_frsize);
        if total == 0 && !o.has('a') {
            continue;
        }
        let used = total.saturating_sub(st.f_bfree.saturating_mul(st.f_frsize));
        println!(
            "{:<14} {:<10} {:>10} {:>10} {:>10} {:>3}% {}",
            c[0],
            c[2],
            size(total),
            size(used),
            size(st.f_bavail.saturating_mul(st.f_frsize)),
            (used * 100).checked_div(total).unwrap_or(0),
            c[1]
        );
    }
    Ok(0)
}

/// Turn one /dev/kmsg record ("prio,seq,usec,flags;message") into a dmesg line.
fn kmsg_line(rec: &[u8]) -> Option<String> {
    let rec = String::from_utf8_lossy(rec);
    let (hdr, msg) = rec.lines().next()?.split_once(';')?;
    let usec: u64 = hdr.split(',').nth(2).and_then(|t| t.parse().ok()).unwrap_or(0);
    Some(format!("[{:>5}.{:06}] {}", usec / 1_000_000, usec % 1_000_000, msg))
}

fn dmesg(args: &[String]) -> Res {
    let args: Vec<String> = args.iter().map(|a| if a == "--follow" { "-w".into() } else { a.clone() }).collect();
    let o = Opts::parse(&args, "w", "n")?;
    let tail: Option<usize> = o.value('n').and_then(|v| v.parse().ok());
    let fd = open("/dev/kmsg", OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty())
        .map_err(|e| format!("/dev/kmsg: {}", e))?;
    let mut file = fs::File::from(fd);
    let mut records = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => records.extend(kmsg_line(&buf[..n])),
            // A record overwritten while reading; carry on with the next one.
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
            Err(_) => break,
        }
    }
    let start = tail.map_or(0, |n| records.len().saturating_sub(n));
    let mut out = io::stdout().lock();
    for line in &records[start..] {
        writeln!(out, "{}", line).map_err(|e| e.to_string())?;
    }
    if o.has('w') {
        // -w: switch to blocking reads and print each new kernel message as it arrives.
        out.flush().map_err(|e| e.to_string())?;
        use std::os::fd::AsRawFd;
        // SAFETY: fcntl on a file descriptor we own; only the O_NONBLOCK flag changes.
        unsafe {
            let fl = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK);
        }
        loop {
            match file.read(&mut buf) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    if let Some(l) = kmsg_line(&buf[..n]) {
                        writeln!(out, "{}", l).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Ok(0)
}

fn mount(args: &[String]) -> Res {
    use rustix::mount::MountFlags;
    let o = Opts::parse(args, "r", "to")?;
    if o.args.is_empty() {
        print!(
            "{}",
            fs::read_to_string("/proc/mounts").map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    let [source, target] = o.args.as_slice() else {
        return Err("usage: mount [-t TYPE] [-o OPTS] SOURCE DIR".into());
    };
    let mut flags = MountFlags::empty();
    let mut data = Vec::new();
    for opt in o.value('o').unwrap_or("").split(',').filter(|s| !s.is_empty()) {
        match opt {
            "ro" => flags |= MountFlags::RDONLY,
            "rw" | "defaults" => {}
            "nosuid" => flags |= MountFlags::NOSUID,
            "nodev" => flags |= MountFlags::NODEV,
            "noexec" => flags |= MountFlags::NOEXEC,
            "remount" => flags |= MountFlags::from_bits_retain(libc::MS_REMOUNT as _),
            "bind" => flags |= MountFlags::BIND,
            other => data.push(other),
        }
    }
    if o.has('r') {
        flags |= MountFlags::RDONLY;
    }
    let fstype = o.value('t').unwrap_or("");
    rustix::mount::mount(source.as_str(), target.as_str(), fstype, flags, &data.join(","))
        .map_err(|e| format!("{}: {}", target, io::Error::from(e)))?;
    Ok(0)
}

fn umount(args: &[String]) -> Res {
    use rustix::mount::UnmountFlags;
    let o = Opts::parse(args, "lf", "")?;
    if o.args.is_empty() {
        return Err("usage: umount [-l] [-f] DIR".into());
    }
    let mut flags = UnmountFlags::empty();
    if o.has('l') {
        flags |= UnmountFlags::DETACH;
    }
    if o.has('f') {
        flags |= UnmountFlags::FORCE;
    }
    for t in &o.args {
        rustix::mount::unmount(t.as_str(), flags)
            .map_err(|e| format!("{}: {}", t, io::Error::from(e)))?;
    }
    Ok(0)
}

fn lsmod() -> Res {
    let text = fs::read_to_string("/proc/modules").map_err(|e| e.to_string())?;
    println!("{:<24} {:>8}  Used by", "Module", "Size");
    for l in text.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() > 3 {
            let by = f[3].trim_end_matches(',').replace('-', "");
            println!("{:<24} {:>8}  {} {}", f[0], f[1], f[2], by);
        }
    }
    Ok(0)
}

fn insmod(args: &[String]) -> Res {
    let path = args.first().ok_or("usage: insmod FILE.ko [params]")?;
    super::modules::insert(Path::new(path), &super::modules::params(&args[1..])?)?;
    Ok(0)
}

fn rmmod(args: &[String]) -> Res {
    if args.is_empty() {
        return Err("usage: rmmod MODULE...".into());
    }
    for m in args {
        let name = CString::new(m.as_str()).map_err(|e| e.to_string())?;
        // SAFETY: `name` is a valid NUL-terminated string.
        let r = unsafe { libc::syscall(libc::SYS_delete_module, name.as_ptr(), libc::O_NONBLOCK) };
        if r != 0 {
            return Err(format!("{}: {}", m, io::Error::last_os_error()));
        }
    }
    Ok(0)
}
