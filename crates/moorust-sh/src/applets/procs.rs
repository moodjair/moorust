//! Process and scripting helpers: `mktemp`, `timeout`, `nohup`, `pgrep`, `pkill`, `watch`.

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use super::awk::errmsg;
use crate::regex::Regex;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "mktemp" => mktemp(args),
        "timeout" => Ok(timeout(args)),
        "nohup" => Ok(nohup(args)),
        "pgrep" => Ok(pgrep(args, false)),
        "pkill" => Ok(pgrep(args, true)),
        "watch" => watch(args),
        _ => return None,
    })
}

// --- signals -------------------------------------------------------------------------

const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("USR1", 10),
    ("SEGV", 11),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("CHLD", 17),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 23),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
    ("IO", 29),
    ("PWR", 30),
    ("SYS", 31),
];

fn signal_num(s: &str) -> Option<i32> {
    let up = s.to_ascii_uppercase();
    let name = up.strip_prefix("SIG").unwrap_or(&up);
    SIGNALS
        .iter()
        .find(|x| x.0 == name)
        .map(|x| x.1)
        .or_else(|| s.parse().ok().filter(|n| (0..=64).contains(n)))
}

fn send(pid: i32, sig: i32) -> io::Result<()> {
    // SAFETY: kill(2) has no memory-safety preconditions.
    if unsafe { libc::kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Exit status in shell terms: the code, or 128 + signal number.
fn status_code(st: ExitStatus) -> i32 {
    st.code().or_else(|| st.signal().map(|s| 128 + s)).unwrap_or(1)
}

/// `5`, `1.5`, `2m`, `1h`, `1d` → seconds.
fn duration(s: &str) -> Option<f64> {
    let (num, mult) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1.0),
        'm' => (&s[..s.len() - 1], 60.0),
        'h' => (&s[..s.len() - 1], 3600.0),
        'd' => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    num.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v * mult)
}

/// Spawn errors in shell terms: 127 not found, 126 not runnable.
fn spawn_error(prog: &str, cmd: &str, e: &io::Error) -> i32 {
    eprintln!("{}: failed to run command '{}': {}", prog, cmd, errmsg(e));
    if e.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

// --- mktemp --------------------------------------------------------------------------

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        // No urandom: mix the clock and pid instead (still unique enough with O_EXCL retries).
        let mut x = Instant::now().elapsed().as_nanos() as u64
            ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    buf
}

fn fill_template(t: &str) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let xs = t.len() - t.trim_end_matches('X').len();
    let rnd = random_bytes(xs);
    let mut s = t[..t.len() - xs].to_string();
    s.extend(rnd.iter().map(|b| CHARS[*b as usize % CHARS.len()] as char));
    s
}

fn mktemp(args: &[String]) -> Res {
    let (mut dir_mode, mut quiet, mut dry, mut tflag) = (false, false, false, false);
    let mut base: Option<String> = None;
    let mut suffix = String::new();
    let mut template: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-d" | "--directory" => dir_mode = true,
            "-q" | "--quiet" => quiet = true,
            "-u" | "--dry-run" => dry = true,
            "-t" => tflag = true,
            "-p" => base = Some(it.next().ok_or("-p needs a directory")?.clone()),
            "--tmpdir" => base = Some(String::new()),
            s if s.starts_with("--tmpdir=") => base = Some(s["--tmpdir=".len()..].to_string()),
            s if s.starts_with("--suffix=") => suffix = s["--suffix=".len()..].to_string(),
            s if s.starts_with("-p") => base = Some(s[2..].to_string()),
            s if s.starts_with('-') && s.len() > 1 && s[1..].chars().all(|c| "dqut".contains(c)) => {
                dir_mode |= s.contains('d');
                quiet |= s.contains('q');
                dry |= s.contains('u');
                tflag |= s.contains('t');
            }
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("invalid option '{}'", s)),
            _ => {
                if template.is_some() {
                    return Err("too many templates".into());
                }
                template = Some(a.clone());
            }
        }
    }
    let tmpdir = || std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/tmp".into());
    let given = template.is_some();
    let mut t = template.unwrap_or_else(|| "tmp.XXXXXXXXXX".into());
    // GNU: a template ending in X's but with a suffix after them.
    if !t.ends_with('X') && suffix.is_empty() {
        if let Some(p) = t.rfind("XXX") {
            let end = p + 3 + t[p + 3..].chars().take_while(|&c| c == 'X').count();
            suffix = t[end..].to_string();
            t.truncate(end);
        }
    }
    if t.len() - t.trim_end_matches('X').len() < 3 {
        if !quiet {
            eprintln!("mktemp: too few X's in template '{}'", t);
        }
        return Ok(1);
    }
    // A bare template is relative to the current directory, unless -t/-p/--tmpdir or no template.
    let dir: Option<PathBuf> = match base {
        Some(b) if !b.is_empty() => Some(PathBuf::from(b)),
        Some(_) => Some(PathBuf::from(tmpdir())),
        None if tflag || !given => Some(PathBuf::from(std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()).unwrap_or_else(tmpdir))),
        None => None,
    };
    if dir.is_some() && t.contains('/') && given {
        return Err(format!("invalid template '{}': contains a directory separator", t));
    }
    for _ in 0..100 {
        let name = format!("{}{}", fill_template(&t), suffix);
        let path = match &dir {
            Some(d) => d.join(&name),
            None => PathBuf::from(&name),
        };
        let res = if dry {
            if path.symlink_metadata().is_ok() {
                continue;
            }
            Ok(())
        } else if dir_mode {
            fs::DirBuilder::new().mode(0o700).create(&path)
        } else {
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map(|_| ())
        };
        match res {
            Ok(()) => {
                println!("{}", path.display());
                return Ok(0);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                if !quiet {
                    eprintln!("mktemp: failed to create {} via template '{}': {}", if dir_mode { "directory" } else { "file" }, path.display(), errmsg(&e));
                }
                return Ok(1);
            }
        }
    }
    if !quiet {
        eprintln!("mktemp: could not find an unused name for '{}'", t);
    }
    Ok(1)
}

// --- timeout -------------------------------------------------------------------------

fn timeout(args: &[String]) -> i32 {
    let usage = || {
        eprintln!("usage: timeout [-s SIGNAL] [-k DURATION] [--preserve-status] [--foreground] DURATION COMMAND [ARG]...");
        125
    };
    let mut sig = libc::SIGTERM;
    let mut kill_after: Option<f64> = None;
    let (mut preserve, mut foreground, mut verbose) = (false, false, false);
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].as_str();
        let mut value = |flag: &str| -> Option<String> {
            if a.len() > flag.len() && !a.starts_with("--") {
                Some(a[flag.len()..].to_string())
            } else if let Some(v) = a.split_once('=').map(|x| x.1) {
                Some(v.to_string())
            } else {
                i += 1;
                args.get(i).cloned()
            }
        };
        if a == "--" {
            i += 1;
            break;
        } else if a.starts_with("-s") || a.starts_with("--signal") {
            match value(if a.starts_with("--") { "--signal" } else { "-s" }).as_deref().and_then(signal_num) {
                Some(s) => sig = s,
                None => {
                    eprintln!("timeout: invalid signal");
                    return 125;
                }
            }
        } else if a.starts_with("-k") || a.starts_with("--kill-after") {
            match value(if a.starts_with("--") { "--kill-after" } else { "-k" }).as_deref().and_then(duration) {
                Some(d) => kill_after = Some(d),
                None => return usage(),
            }
        } else if a == "--preserve-status" {
            preserve = true;
        } else if a == "--foreground" {
            foreground = true;
        } else if a == "-v" || a == "--verbose" {
            verbose = true;
        } else {
            return usage();
        }
        i += 1;
    }
    let (Some(dur), Some(cmd)) = (args.get(i).and_then(|d| duration(d)), args.get(i + 1)) else {
        return usage();
    };
    let mut c = Command::new(cmd);
    c.args(&args[i + 2..]);
    // Own process group, so the signal also reaches whatever the command started
    // (`timeout 5 sh -c '...'`). --foreground keeps terminal access instead.
    if !foreground {
        c.process_group(0);
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return spawn_error("timeout", cmd, &e),
    };
    let pid = child.id() as i32;
    let target = if foreground { pid } else { -pid };
    let start = Instant::now();
    let deadline = (dur > 0.0).then(|| start + Duration::from_secs_f64(dur));
    let mut timed_out = false;
    let mut kill_at: Option<Instant> = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if timed_out && !preserve {
                    return 124;
                }
                return status_code(st);
            }
            Ok(None) => {}
            Err(_) => return 125,
        }
        let now = Instant::now();
        if !timed_out && deadline.is_some_and(|d| now >= d) {
            timed_out = true;
            if verbose {
                eprintln!("timeout: sending signal {} to command '{}'", sig, cmd);
            }
            let _ = send(target, sig);
            // A stopped command would never see the signal.
            let _ = send(target, libc::SIGCONT);
            kill_at = kill_after.map(|k| now + Duration::from_secs_f64(k));
        }
        if let Some(k) = kill_at {
            if now >= k {
                if verbose {
                    eprintln!("timeout: sending signal KILL to command '{}'", cmd);
                }
                let _ = send(target, libc::SIGKILL);
                let _ = child.wait();
                // GNU timeout reports a command it had to KILL as 128+9.
                return 137;
            }
        }
        // Poll quickly at first so short commands return at once, then back off.
        let waited = now.duration_since(start);
        std::thread::sleep(if waited < Duration::from_millis(100) { Duration::from_millis(2) } else { Duration::from_millis(20) });
    }
}

// --- nohup ---------------------------------------------------------------------------

fn nohup(args: &[String]) -> i32 {
    let args = match args.first().map(String::as_str) {
        Some("--") => &args[1..],
        _ => args,
    };
    let Some(cmd) = args.first() else {
        eprintln!("usage: nohup COMMAND [ARG]...");
        return 125;
    };
    let mut c = Command::new(cmd);
    c.args(&args[1..]);
    if io::stdin().is_terminal() {
        c.stdin(Stdio::null());
    }
    let out_tty = io::stdout().is_terminal();
    if out_tty {
        let open = |p: &Path| OpenOptions::new().append(true).create(true).mode(0o600).open(p);
        let home = std::env::var("HOME").map(|h| Path::new(&h).join("nohup.out")).unwrap_or_default();
        let (file, name) = match open(Path::new("nohup.out")) {
            Ok(f) => (f, "nohup.out".to_string()),
            Err(_) => match open(&home) {
                Ok(f) => (f, home.display().to_string()),
                Err(e) => {
                    eprintln!("nohup: can't open nohup.out: {}", errmsg(&e));
                    return 125;
                }
            },
        };
        eprintln!("nohup: ignoring input and appending output to '{}'", name);
        if io::stderr().is_terminal() {
            match file.try_clone() {
                Ok(f2) => {
                    c.stderr(f2);
                }
                Err(_) => return 125,
            }
        }
        c.stdout(file);
    } else if io::stderr().is_terminal() {
        // stderr follows stdout when only stderr is a terminal.
        // SAFETY: dup(1) has no memory-safety preconditions; the new fd is owned below.
        let fd = unsafe { libc::dup(1) };
        if fd >= 0 {
            // SAFETY: fd was just returned by dup and is owned by nobody else.
            c.stderr(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
        }
    }
    // An ignored SIGHUP survives exec, which is the whole point of nohup.
    // SAFETY: setting a signal disposition to SIG_IGN is always sound.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let e = c.exec();
    spawn_error("nohup", cmd, &e)
}

// --- pgrep / pkill -------------------------------------------------------------------

struct Proc {
    pid: i32,
    ppid: i32,
    uid: u32,
    comm: String,
    argv0: String,
    cmdline: String,
    start: u64,
}

fn processes() -> Vec<Proc> {
    let mut out = Vec::new();
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(stat) = fs::read_to_string(e.path().join("stat")) else { continue };
        let (Some(l), Some(r)) = (stat.find('('), stat.rfind(')')) else { continue };
        let f: Vec<&str> = stat[r + 1..].split_whitespace().collect();
        let raw = fs::read(e.path().join("cmdline")).unwrap_or_default();
        let args: Vec<String> = raw.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        out.push(Proc {
            pid,
            ppid: f.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
            uid: e.metadata().map(|m| m.uid()).unwrap_or(0),
            comm: stat[l + 1..r].to_string(),
            argv0: args.first().map(|a| a.rsplit('/').next().unwrap_or(a).to_string()).unwrap_or_default(),
            cmdline: args.join(" "),
            start: f.get(19).and_then(|v| v.parse().ok()).unwrap_or(0),
        });
    }
    out.sort_by_key(|p| p.pid);
    out
}

fn uid_of(user: &str) -> Option<u32> {
    if let Ok(n) = user.parse() {
        return Some(n);
    }
    fs::read_to_string("/etc/passwd").ok()?.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() > 2 && f[0] == user).then(|| f[2].parse().ok()).flatten()
    })
}

fn pgrep(args: &[String], kill: bool) -> i32 {
    let prog = if kill { "pkill" } else { "pgrep" };
    let fail = |m: String| {
        eprintln!("{}: {}", prog, m);
        2
    };
    let (mut full, mut exact, mut icase, mut list_name, mut list_full) = (false, false, false, false, false);
    let (mut newest, mut oldest, mut count, mut invert, mut echo) = (false, false, false, false, false);
    let mut delim = "\n".to_string();
    let mut users: Vec<u32> = Vec::new();
    let mut parents: Vec<i32> = Vec::new();
    let mut sig = libc::SIGTERM;
    let mut pattern: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let value = |i: &mut usize, rest: &str| -> Option<String> {
            if !rest.is_empty() {
                Some(rest.to_string())
            } else {
                *i += 1;
                args.get(*i).cloned()
            }
        };
        if a == "--" {
            pattern = args.get(i + 1).cloned();
            break;
        } else if let Some(s) = a.strip_prefix("--signal") {
            let v = s.strip_prefix('=').map(String::from).or_else(|| value(&mut i, ""));
            match v.as_deref().and_then(signal_num) {
                Some(n) => sig = n,
                None => return fail("invalid signal".into()),
            }
        } else if a.starts_with('-') && a.len() > 1 && kill && signal_num(&a[1..]).is_some() && !a[1..].starts_with(|c: char| c.is_ascii_lowercase()) {
            sig = signal_num(&a[1..]).unwrap_or(15);
        } else if a.starts_with("--") {
            match a.as_str() {
                "--full" => full = true,
                "--exact" => exact = true,
                "--ignore-case" => icase = true,
                "--list-name" => list_name = true,
                "--list-full" => list_full = true,
                "--newest" => newest = true,
                "--oldest" => oldest = true,
                "--count" => count = true,
                "--inverse" => invert = true,
                "--echo" => echo = true,
                _ => return fail(format!("unknown option {}", a)),
            }
        } else if a.starts_with('-') && a.len() > 1 {
            let body: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < body.len() {
                let c = body[j];
                let rest: String = body[j + 1..].iter().collect();
                match c {
                    'f' => full = true,
                    'x' => exact = true,
                    'i' => icase = true,
                    'l' => list_name = true,
                    'a' => list_full = true,
                    'n' => newest = true,
                    'o' => oldest = true,
                    'c' => count = true,
                    'v' => invert = true,
                    'e' => echo = true,
                    'd' | 'u' | 'U' | 'P' => {
                        let Some(v) = value(&mut i, &rest) else {
                            return fail(format!("option requires an argument -- '{}'", c));
                        };
                        match c {
                            'd' => delim = v,
                            'P' => {
                                for p in v.split(',') {
                                    match p.parse() {
                                        Ok(n) => parents.push(n),
                                        Err(_) => return fail(format!("invalid parent pid '{}'", p)),
                                    }
                                }
                            }
                            _ => {
                                for u in v.split(',') {
                                    match uid_of(u) {
                                        Some(n) => users.push(n),
                                        None => return fail(format!("invalid user name: {}", u)),
                                    }
                                }
                            }
                        }
                        break;
                    }
                    _ => return fail(format!("invalid option -- '{}'", c)),
                }
                j += 1;
            }
        } else if pattern.is_none() {
            pattern = Some(a.clone());
        } else {
            return fail("only one pattern can be provided".into());
        }
        i += 1;
    }
    if pattern.is_none() && users.is_empty() && parents.is_empty() {
        return fail("no matching criteria specified".into());
    }
    let re = match &pattern {
        Some(p) => {
            let p = if exact { format!("^({})$", p) } else { p.clone() };
            match Regex::new(&p, true, icase) {
                Ok(r) => Some(r),
                Err(e) => return fail(format!("bad pattern: {}", e)),
            }
        }
        None => None,
    };
    let me = std::process::id() as i32;
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() };
    let mut hits: Vec<Proc> = processes()
        .into_iter()
        .filter(|p| p.pid != me && !(kill && p.pid == parent && p.comm == "timeout"))
        .filter(|p| {
            let name_ok = match &re {
                None => true,
                // The kernel name, or argv[0] for applets that share one binary.
                Some(r) if full => r.is_match(&p.cmdline),
                Some(r) => r.is_match(&p.comm) || (p.argv0 != p.comm && r.is_match(&p.argv0)),
            };
            let ok = name_ok && (users.is_empty() || users.contains(&p.uid)) && (parents.is_empty() || parents.contains(&p.ppid));
            ok != invert
        })
        .collect();
    if newest {
        hits = hits.into_iter().max_by_key(|p| (p.start, p.pid)).into_iter().collect();
    } else if oldest {
        hits = hits.into_iter().min_by_key(|p| (p.start, p.pid)).into_iter().collect();
    }
    let mut out = io::stdout().lock();
    if count {
        let _ = writeln!(out, "{}", hits.len());
        return if hits.is_empty() { 1 } else { 0 };
    }
    let mut found = false;
    let mut first = true;
    for p in &hits {
        if kill {
            match send(p.pid, sig) {
                Ok(()) => {
                    found = true;
                    if echo {
                        let _ = writeln!(out, "{} killed (pid {})", p.comm, p.pid);
                    }
                }
                Err(e) => eprintln!("pkill: killing pid {} failed: {}", p.pid, errmsg(&e)),
            }
            continue;
        }
        found = true;
        if !first {
            let _ = write!(out, "{}", delim);
        }
        first = false;
        let _ = if list_full {
            write!(out, "{} {}", p.pid, if p.cmdline.is_empty() { &p.comm } else { &p.cmdline })
        } else if list_name {
            write!(out, "{} {}", p.pid, p.comm)
        } else {
            write!(out, "{}", p.pid)
        };
    }
    if !kill && found {
        let _ = writeln!(out);
    }
    if found {
        0
    } else {
        1
    }
}

// --- watch ---------------------------------------------------------------------------

fn watch(args: &[String]) -> Res {
    let mut interval = 2.0;
    let (mut title, mut exec, mut errexit, mut chgexit) = (true, false, false, false);
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        let a = args[i].as_str();
        match a {
            "--" => {
                i += 1;
                break;
            }
            "-t" | "--no-title" => title = false,
            "-x" | "--exec" => exec = true,
            "-e" | "--errexit" => errexit = true,
            "-g" | "--chgexit" => chgexit = true,
            "-c" | "--color" | "-d" | "--differences" | "-p" | "--precise" | "-b" | "--beep" => {}
            _ if a.starts_with("-n") || a.starts_with("--interval") => {
                let v = if let Some(v) = a.strip_prefix("--interval=") {
                    v.to_string()
                } else if a.len() > 2 && a.starts_with("-n") {
                    a[2..].to_string()
                } else {
                    i += 1;
                    args.get(i).cloned().ok_or("-n needs a number of seconds")?
                };
                interval = v.replace(',', ".").parse::<f64>().map_err(|_| format!("invalid interval '{}'", v))?.max(0.1);
            }
            _ => return Err(format!("unknown option {}\nusage: watch [-n SECS] [-t] [-x] [-e] [-g] COMMAND", a)),
        }
        i += 1;
    }
    let cmd = &args[i..];
    if cmd.is_empty() {
        return Err("usage: watch [-n SECS] [-t] [-x] [-e] [-g] COMMAND".into());
    }
    let shown = cmd.join(" ");
    let host = rustix::system::uname().nodename().to_string_lossy().into_owned();
    let mut previous: Option<Vec<u8>> = None;
    let mut stdout = io::stdout();
    loop {
        let started = Instant::now();
        let mut c = if exec {
            let mut c = Command::new(&cmd[0]);
            c.args(&cmd[1..]);
            c
        } else {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(&shown);
            c
        };
        let output = c.stdin(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| format!("{}: {}", cmd[0], errmsg(&e)))?;
        let mut data = output.stdout.clone();
        data.extend_from_slice(&output.stderr);
        let (cols, rows) = crate::term::term_size();
        let mut screen = String::from("\x1b[H\x1b[2J");
        let mut budget = rows;
        if title {
            let left = format!("Every {:.1}s: {}", interval, shown);
            let right = format!("{}: {}", host, super::fmt_time(now_secs(), "%a %b %e %H:%M:%S %Y"));
            let gap = cols.saturating_sub(left.chars().count() + right.chars().count() + 1);
            let line = if gap > 0 { format!("{}{}{}", left, " ".repeat(gap), right) } else { left };
            screen.push_str(&crate::term::truncate_width(&line, cols));
            screen.push_str("\r\n\r\n");
            budget = budget.saturating_sub(2);
        }
        // Only what fits on the screen; long lines are cut instead of wrapping.
        let text = String::from_utf8_lossy(&data);
        for (n, line) in text.lines().take(budget).enumerate() {
            if n > 0 {
                screen.push_str("\r\n");
            }
            screen.push_str(&crate::term::truncate_width(&line.replace('\t', "        "), cols));
        }
        let _ = stdout.write_all(screen.as_bytes());
        let _ = stdout.flush();
        if errexit && !output.status.success() {
            let _ = stdout.write_all(b"\r\n");
            return Ok(status_code(output.status).max(1));
        }
        if chgexit && previous.as_ref().is_some_and(|p| *p != data) {
            let _ = stdout.write_all(b"\r\n");
            return Ok(0);
        }
        previous = Some(data);
        let elapsed = started.elapsed().as_secs_f64();
        std::thread::sleep(Duration::from_secs_f64((interval - elapsed).max(0.05)));
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_signals() {
        assert_eq!(duration("5"), Some(5.0));
        assert_eq!(duration("1.5s"), Some(1.5));
        assert_eq!(duration("2m"), Some(120.0));
        assert_eq!(duration("1h"), Some(3600.0));
        assert_eq!(duration("1d"), Some(86400.0));
        assert_eq!(duration("x"), None);
        assert_eq!(duration("-1"), None);
        assert_eq!(signal_num("KILL"), Some(9));
        assert_eq!(signal_num("sigterm"), Some(15));
        assert_eq!(signal_num("9"), Some(9));
        assert_eq!(signal_num("BOGUS"), None);
    }

    #[test]
    fn templates() {
        let s = fill_template("foo.XXXXXX");
        assert_eq!(s.len(), 10);
        assert!(s.starts_with("foo.") && !s.ends_with("XXXXXX"));
        assert_ne!(fill_template("XXXXXXXX"), fill_template("XXXXXXXX"));
    }

    #[test]
    fn timeout_kills_and_reports() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let t = Instant::now();
        assert_eq!(timeout(&a(&["0.2", "sleep", "5"])), 124);
        assert!(t.elapsed() < Duration::from_secs(3));
        assert_eq!(timeout(&a(&["5", "true"])), 0);
        assert_eq!(timeout(&a(&["5", "sh", "-c", "exit 3"])), 3);
        assert_eq!(timeout(&a(&["-s", "KILL", "0.2", "sleep", "5"])), 124);
        assert_eq!(timeout(&a(&["--preserve-status", "0.2", "sleep", "5"])), 128 + 15);
        assert_eq!(timeout(&a(&["1", "/nonexistent/cmd"])), 127);
    }

    #[test]
    fn finds_this_process() {
        let me = std::process::id() as i32;
        assert!(processes().iter().any(|p| p.pid == me));
        assert_eq!(uid_of("0"), Some(0));
    }
}
