//! The helper: a small process with root's rights that does what the front asks, but only
//! from the fixed list in `proto`. It calls the system's own tools (`service`, `wifi`,
//! `desk addon`, `moorust`) with arguments it has checked, never through a shell, and it
//! writes the action log. It checks the user again itself: the front is the part that talks
//! to the network, so it is not trusted to have checked.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::limiter::Limiter;
use crate::proto::{self, Action, Request, Verb};

pub const WEB_SERVICE: &str = "moorust-web";
const TAIL_LINES: usize = 300;
const TAIL_BYTES: u64 = 96 * 1024;
const DOWNLOAD_BYTES: u64 = 3 * 1024 * 1024;
const JOB_OUTPUT: usize = 256 * 1024;
const JOBS_KEPT: usize = 8;
const OUT_MAX: usize = 1024 * 1024;

pub struct Paths {
    pub log_dir: PathBuf,
    pub audit: PathBuf,
    pub wifi_conf: PathBuf,
    pub wifi_status: PathBuf,
    pub proc: PathBuf,
    pub sys: PathBuf,
    pub data: PathBuf,
    pub media: PathBuf,
}

impl Paths {
    pub fn system() -> Paths {
        Paths {
            log_dir: "/var/log".into(),
            audit: "/var/log/web.log".into(),
            wifi_conf: "/etc/wifi.conf".into(),
            wifi_status: "/run/wifi.status".into(),
            proc: "/proc".into(),
            sys: "/sys".into(),
            data: "/data".into(),
            media: "/media".into(),
        }
    }
}

/// How programs are run. The real one starts them without a shell; the tests record them.
pub trait Runner: Send + Sync {
    /// Runs a program to its end (or the time limit), passing its output to `sink` as it
    /// comes. Returns the exit status.
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>, limit: Duration, sink: &mut dyn FnMut(&[u8])) -> Result<i32, String>;
}

pub struct System;

impl Runner for System {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>, limit: Duration, sink: &mut dyn FnMut(&[u8])) -> Result<i32, String> {
        use std::process::{Command, Stdio};
        let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .env("PATH", "/bin")
            .env("HOME", "/root")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(writer.try_clone().map_err(|e| e.to_string())?)
            .stderr(writer);
        let mut child = command.spawn().map_err(|e| format!("{}: {}", program, e))?;
        // The command object still holds our end of the pipe; let go or the read never ends.
        drop(command);
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let _ = pipe.write_all(text.as_bytes());
            let _ = pipe.write_all(b"\n");
        }
        let end = Instant::now() + limit;
        let fd = std::os::fd::AsRawFd::as_raw_fd(&reader);
        let mut buf = [0u8; 4096];
        loop {
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut p, 1, 200) };
            if ready > 0 {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink(&buf[..n]),
                }
            }
            if Instant::now() > end {
                let _ = child.kill();
                let _ = child.wait();
                sink(b"\n[stopped: it took too long]\n");
                return Err("it took too long".into());
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        Ok(status.code().unwrap_or(-1))
    }
}

pub trait Accounts: Send + Sync {
    fn verify(&self, user: &str, password: &str) -> bool;
    fn is_admin(&self, user: &str) -> bool;
}

pub struct Real;

impl Accounts for Real {
    fn verify(&self, user: &str, password: &str) -> bool {
        moorust_users::verify(user, password)
    }
    fn is_admin(&self, user: &str) -> bool {
        moorust_users::is_admin(user)
    }
}

#[derive(Clone, PartialEq, Debug)]
enum State {
    Running,
    Done(i32),
}

struct Job {
    title: String,
    state: State,
    output: Vec<u8>,
}

#[derive(Default)]
struct Jobs {
    next: u32,
    list: Vec<(u32, Arc<Mutex<Job>>)>,
}

pub struct Helper {
    pub paths: Paths,
    runner: Arc<dyn Runner>,
    accounts: Box<dyn Accounts>,
    jobs: Mutex<Jobs>,
    limiter: Mutex<Limiter>,
    /// Waits before a reboot or shutdown, so that the answer reaches the browser first.
    pub power_delay: Duration,
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type Reply = Result<Vec<u8>, String>;

impl Helper {
    pub fn new(paths: Paths, runner: Arc<dyn Runner>, accounts: Box<dyn Accounts>) -> Helper {
        Helper { paths, runner, accounts, jobs: Mutex::new(Jobs::default()), limiter: Mutex::new(Limiter::default()), power_delay: Duration::from_secs(2) }
    }

    /// Does one request and returns the answer frame. The action log gets a line.
    pub fn handle(self: &Arc<Self>, request: Request) -> Vec<u8> {
        let result = self.dispatch(&request);
        let (word, text) = match &result {
            Ok(_) => ("ok", String::new()),
            Err(e) => ("refused", e.clone()),
        };
        // Reading pages is not news; changes, logins and refusals are.
        let quiet = result.is_ok()
            && matches!(
                request.action,
                Action::Status | Action::Metrics | Action::WifiStatus | Action::WifiList | Action::ServiceList | Action::ServiceLogs { .. } | Action::AddonList | Action::Job { .. } | Action::LogList | Action::LogTail { .. } | Action::UpdateStatus | Action::BackupStatus
            );
        if !quiet {
            let detail = request.action.describe();
            self.audit(&request.user, &request.ip, request.action.name(), word, &[detail, text].join(" ").trim());
        }
        match result {
            Ok(body) => proto::ok(body),
            Err(e) => proto::err(&e),
        }
    }

    fn audit(&self, user: &str, ip: &str, action: &str, word: &str, detail: &str) {
        let detail: String = detail.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect();
        let line = format!("{} user={} ip={} {} {} {}\n", utc(now_secs()), user, ip, action, word, detail);
        if fs::metadata(&self.paths.audit).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = fs::rename(&self.paths.audit, format!("{}.1", self.paths.audit.display()));
        }
        let file = fs::OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&self.paths.audit);
        if let Ok(mut f) = file {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn dispatch(self: &Arc<Self>, request: &Request) -> Reply {
        let user = request.user.as_str();
        if let Action::Auth { password } = &request.action {
            return self.login(user, &request.ip, password);
        }
        if !self.accounts.is_admin(user) {
            return Err("this account is not an administrator".into());
        }
        if let Some(password) = request.action.confirmation() {
            self.confirm(user, password)?;
        }
        match &request.action {
            Action::Auth { .. } => unreachable!(),
            Action::Note { .. } => Ok(Vec::new()),
            Action::Status => Ok(self.status().into_bytes()),
            Action::Metrics => self.tool("/bin/svc", &["metrics"], None, 20),
            Action::WifiStatus => Ok(fs::read_to_string(&self.paths.wifi_status).unwrap_or_else(|_| "the WiFi daemon is not running\n".into()).into_bytes()),
            Action::WifiList => Ok(self.wifi_list().into_bytes()),
            Action::WifiForget { ssid, .. } => self.tool("/bin/wifi", &["forget", ssid], None, 30),
            Action::WifiAdd { ssid, password } => self.tool("/bin/wifi", &["connect", ssid, "--password-stdin"], Some(password), 120),
            Action::ServiceList => self.tool("/bin/service", &["list"], None, 20),
            Action::ServiceCtl { verb, name } => {
                // This panel is itself a service: stopping it from inside would cut the
                // tunnel under the user's feet. `moorust-web off` does that, on purpose.
                if name == WEB_SERVICE && *verb != Verb::Start {
                    return Err("MooRust Web cannot stop itself here; use `moorust-web off`".into());
                }
                let word = match verb {
                    Verb::Start => "start",
                    Verb::Stop => "stop",
                    Verb::Restart => "restart",
                };
                self.tool("/bin/service", &[word, name], None, 30)
            }
            Action::ServiceLogs { name } => self.tool("/bin/service", &["logs", "-n", "200", name], None, 20),
            Action::AddonList => self.addon_list().map(String::into_bytes),
            Action::AddonCheck => self.job("Check for updates", "/bin/desk", &["addon", "check"]),
            Action::AddonInstall { id } => {
                self.known_addon(id)?;
                if id == "chromium" {
                    return Err("Chromium comes from a file: install it from Settings on the desktop".into());
                }
                self.job(&format!("Install {}", id), "/bin/desk", &["addon", "install", id])
            }
            Action::AddonRemove { id, .. } => {
                self.known_addon(id)?;
                self.job(&format!("Remove {}", id), "/bin/desk", &["addon", "remove", id])
            }
            Action::Job { id } => self.job_status(*id),
            Action::LogList => Ok(self.log_list().into_bytes()),
            Action::LogTail { name } => self.log_tail(name),
            Action::LogGet { name } => self.log_read(name, DOWNLOAD_BYTES),
            Action::UpdateStatus => self.tool("/bin/moorust", &["status"], None, 20),
            Action::BackupStatus => Ok(self.backups().into_bytes()),
            Action::Power { off, .. } => {
                let program = if *off { "/bin/poweroff" } else { "/bin/reboot" };
                let (runner, delay) = (self.runner.clone(), self.power_delay);
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    let _ = runner.run(program, &[], None, Duration::from_secs(20), &mut |_| {});
                });
                Ok(if *off { "The machine is shutting down.\n" } else { "The machine is restarting.\n" }.as_bytes().to_vec())
            }
        }
    }

    fn login(&self, user: &str, ip: &str, password: &str) -> Reply {
        let (u, a) = (format!("user:{}", user), format!("ip:{}", ip));
        let keys = [u.as_str(), a.as_str()];
        if let Err(wait) = lock(&self.limiter).check(&keys, Instant::now()) {
            return Err(format!("too many failed tries; wait {} s", wait.as_secs() + 1));
        }
        // Whatever the reason for refusing, the same words and the same cost.
        let good = self.accounts.verify(user, password) && self.accounts.is_admin(user);
        let mut limiter = lock(&self.limiter);
        if good {
            limiter.success(&keys);
            Ok(b"admin".to_vec())
        } else {
            limiter.fail(&keys, Instant::now());
            Err("wrong name or password, or not an administrator".into())
        }
    }

    /// The password typed again for a dangerous action.
    fn confirm(&self, user: &str, password: &str) -> Result<(), String> {
        let k = format!("confirm:{}", user);
        let keys = [k.as_str()];
        if let Err(wait) = lock(&self.limiter).check(&keys, Instant::now()) {
            return Err(format!("too many failed tries; wait {} s", wait.as_secs() + 1));
        }
        let good = self.accounts.verify(user, password);
        let mut limiter = lock(&self.limiter);
        if good {
            limiter.success(&keys);
            Ok(())
        } else {
            limiter.fail(&keys, Instant::now());
            Err("the password is wrong".into())
        }
    }

    fn tool(&self, program: &str, args: &[&str], stdin: Option<&str>, seconds: u64) -> Reply {
        let mut out = Vec::new();
        let code = self.runner.run(program, args, stdin, Duration::from_secs(seconds), &mut |b| {
            if out.len() < OUT_MAX {
                out.extend_from_slice(b);
            }
        })?;
        if code == 0 {
            Ok(out)
        } else {
            // What the tool said is the best reason.
            Err(String::from_utf8_lossy(&out).trim().lines().last().unwrap_or("failed").to_string())
        }
    }

    fn addon_list(&self) -> Result<String, String> {
        match self.tool("/bin/desk", &["addon", "list"], None, 30) {
            Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Err(e) if e.contains("/bin/desk") => Err("Software needs the desktop edition (there is no desk program here)".into()),
            Err(e) => Err(e),
        }
    }

    fn known_addon(&self, id: &str) -> Result<(), String> {
        let list = self.addon_list()?;
        if list.lines().any(|l| l.split('\t').next() == Some(id)) {
            Ok(())
        } else {
            Err("no such software".into())
        }
    }

    /// Software work takes minutes: it runs in the background and the page follows it.
    fn job(self: &Arc<Self>, title: &str, program: &'static str, args: &[&str]) -> Reply {
        let id = {
            let mut jobs = lock(&self.jobs);
            if jobs.list.iter().any(|(_, j)| lock(j).state == State::Running) {
                return Err("another job is still running".into());
            }
            jobs.next += 1;
            let id = jobs.next;
            let job = Arc::new(Mutex::new(Job { title: title.into(), state: State::Running, output: Vec::new() }));
            jobs.list.push((id, job.clone()));
            while jobs.list.len() > JOBS_KEPT {
                jobs.list.remove(0);
            }
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let runner = self.runner.clone();
            std::thread::spawn(move || {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let result = runner.run(program, &refs, None, Duration::from_secs(3600), &mut |b| {
                    let mut j = lock(&job);
                    if j.output.len() < JOB_OUTPUT {
                        j.output.extend_from_slice(b);
                    }
                });
                let mut j = lock(&job);
                match result {
                    Ok(code) => j.state = State::Done(code),
                    Err(e) => {
                        j.output.extend_from_slice(format!("\n{}\n", e).as_bytes());
                        j.state = State::Done(-1);
                    }
                }
            });
            id
        };
        Ok(id.to_string().into_bytes())
    }

    /// `running`, `done` or `failed`, a line with the title, then the output so far.
    fn job_status(&self, id: u32) -> Reply {
        let jobs = lock(&self.jobs);
        let job = jobs.list.iter().find(|(i, _)| *i == id).map(|(_, j)| j.clone()).ok_or("no such job")?;
        let j = lock(&job);
        let word = match j.state {
            State::Running => "running",
            State::Done(0) => "done",
            State::Done(_) => "failed",
        };
        Ok([format!("{}\n{}\n", word, j.title).as_bytes(), &j.output].concat())
    }

    fn status(&self) -> String {
        let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default().trim().to_string();
        let mut out = String::new();
        let mut put = |k: &str, v: String| out.push_str(&format!("{}={}\n", k, v.replace('\n', " ")));
        put("hostname", read(self.paths.proc.join("sys/kernel/hostname")));
        put("kernel", read(self.paths.proc.join("sys/kernel/osrelease")));
        put("uptime", read(self.paths.proc.join("uptime")).split('.').next().unwrap_or("0").to_string());
        put("load", read(self.paths.proc.join("loadavg")).split_whitespace().take(3).collect::<Vec<_>>().join(" "));
        let cpu = read(self.paths.proc.join("cpuinfo"));
        put("cpus", cpu.lines().filter(|l| l.starts_with("processor")).count().to_string());
        put("cpu", cpu.lines().find_map(|l| l.strip_prefix("model name")?.split_once(':')).map_or(String::new(), |(_, v)| v.trim().to_string()));
        let mem = read(self.paths.proc.join("meminfo"));
        for (key, name) in [("mem_total", "MemTotal:"), ("mem_available", "MemAvailable:"), ("swap_total", "SwapTotal:"), ("swap_free", "SwapFree:")] {
            put(key, mem.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()).unwrap_or("0").to_string());
        }
        let mounts = read(self.paths.proc.join("mounts"));
        let mut seen: Vec<(u64, u64)> = Vec::new();
        for place in ["/", "/data", "/var/log", "/persist"] {
            if place != "/" && !mounts.lines().any(|l| l.split_whitespace().nth(1) == Some(place)) {
                continue;
            }
            if let Some((total, free)) = disk_space(place).filter(|d| !seen.contains(d)) {
                seen.push((total, free));
                put("disk", format!("{} {} {}", place, total, free));
            }
        }
        for (label, milli) in self.temperatures() {
            put("temp", format!("{} {}", milli, label));
        }
        out
    }

    fn temperatures(&self) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        let zones = self.paths.sys.join("class/thermal");
        for e in fs::read_dir(&zones).into_iter().flatten().flatten() {
            let p = e.path();
            if !e.file_name().to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            if let Some(v) = fs::read_to_string(p.join("temp")).ok().and_then(|t| t.trim().parse::<i64>().ok()) {
                let kind = fs::read_to_string(p.join("type")).unwrap_or_default().trim().to_string();
                out.push((if kind.is_empty() { e.file_name().to_string_lossy().into_owned() } else { kind }, v));
            }
        }
        let hw = self.paths.sys.join("class/hwmon");
        for e in fs::read_dir(&hw).into_iter().flatten().flatten() {
            let name = fs::read_to_string(e.path().join("name")).unwrap_or_default().trim().to_string();
            for t in fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let f = t.file_name().to_string_lossy().into_owned();
                if f.starts_with("temp") && f.ends_with("_input") {
                    if let Some(v) = fs::read_to_string(t.path()).ok().and_then(|x| x.trim().parse::<i64>().ok()) {
                        out.push((format!("{} {}", name, f.trim_end_matches("_input")), v));
                    }
                }
            }
        }
        out.truncate(24);
        out
    }

    /// Saved networks, one `name TAB type` per line. Keys and passwords stay in the file.
    fn wifi_list(&self) -> String {
        let text = fs::read_to_string(&self.paths.wifi_conf).unwrap_or_default();
        let mut out = String::new();
        let (mut ssid, mut kind): (Option<String>, String) = (None, String::new());
        let flush = |ssid: &mut Option<String>, kind: &mut String, out: &mut String| {
            if let Some(s) = ssid.take() {
                out.push_str(&format!("{}\t{}\n", s, kind));
            }
            kind.clear();
        };
        for line in text.lines() {
            let t = line.trim_start();
            if t == "network" {
                flush(&mut ssid, &mut kind, &mut out);
            } else if let Some(v) = t.strip_prefix("ssid ") {
                ssid = Some(v.to_string());
            } else if let Some(v) = t.strip_prefix("type ") {
                kind = v.trim().to_string();
            }
        }
        flush(&mut ssid, &mut kind, &mut out);
        out
    }

    fn log_list(&self) -> String {
        let mut names: Vec<(String, u64)> = Vec::new();
        for e in fs::read_dir(&self.paths.log_dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // Only plain files: no directories, and no links that could point elsewhere.
            if let Ok(m) = fs::symlink_metadata(e.path()) {
                if m.is_file() && proto::plain_name(&name) {
                    names.push((name, m.len()));
                }
            }
        }
        names.sort();
        names.into_iter().map(|(n, s)| format!("{}\t{}\n", n, s)).collect()
    }

    /// The end of a log file, never following a link and never anything but a plain file.
    fn log_read(&self, name: &str, limit: u64) -> Reply {
        if !proto::plain_name(name) {
            return Err("bad name".into());
        }
        let path = self.paths.log_dir.join(name);
        let mut f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).map_err(|_| "no such log".to_string())?;
        let meta = f.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a log".into());
        }
        let start = meta.len().saturating_sub(limit);
        f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let mut data = Vec::new();
        f.take(limit).read_to_end(&mut data).map_err(|e| e.to_string())?;
        // A cut that lands in the middle of a line starts at the next one.
        if start > 0 {
            if let Some(i) = data.iter().position(|&b| b == b'\n') {
                data.drain(..=i);
            }
        }
        Ok(data)
    }

    fn log_tail(&self, name: &str) -> Reply {
        let data = self.log_read(name, TAIL_BYTES)?;
        let text = String::from_utf8_lossy(&data);
        let lines: Vec<&str> = text.lines().collect();
        Ok(lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n").into_bytes())
    }

    /// Backups found on this machine (read only; making them is the CLI's and Settings' job).
    fn backups(&self) -> String {
        let mut places = vec![self.paths.data.clone()];
        for e in fs::read_dir(&self.paths.media).into_iter().flatten().flatten() {
            places.push(e.path());
        }
        let mut out = String::new();
        for place in places {
            for e in fs::read_dir(&place).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
                if m.is_file() && name.contains("backup") && (name.ends_with(".tar.gz") || name.ends_with(".tgz")) {
                    out.push_str(&format!("{}\t{}\t{}\n", e.path().display(), m.len(), utc(m.mtime().max(0) as u64)));
                }
            }
        }
        out
    }
}

pub fn disk_space(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: a valid C string and a zeroed output structure of the right type.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_blocks as u64 * s.f_frsize as u64, s.f_bavail as u64 * s.f_frsize as u64))
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `2026-12-12T10:00:00Z`.
pub fn utc(secs: u64) -> String {
    let (days, rest) = ((secs / 86400) as i64, secs % 86400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rest / 3600, rest % 3600 / 60, rest % 60)
}

/// Serves the helper's socket until the listener fails. One thread per connection, a few
/// at a time. Only the front's own user (or root) may talk to it.
pub fn serve(listener: std::os::unix::net::UnixListener, helper: Arc<Helper>, allowed_uid: u32) {
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if peer_uid(&stream).is_none_or(|uid| uid != allowed_uid && uid != 0) {
            continue;
        }
        if active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 8 {
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let _ = proto::write_frame(&mut stream, &proto::err("the helper is busy"));
            continue;
        }
        let (helper, active) = (helper.clone(), active.clone());
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            if let Ok(frame) = proto::read_frame(&mut stream, proto::REQUEST_MAX) {
                let answer = match proto::decode(&frame) {
                    Ok(request) => helper.handle(request),
                    Err(e) => proto::err(&format!("refused: {}", e)),
                };
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let _ = proto::write_frame(&mut stream, &answer);
            }
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
}

fn peer_uid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer is a ucred and `len` is its size.
    let r = unsafe { libc::getsockopt(std::os::fd::AsRawFd::as_raw_fd(stream), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (r == 0).then_some(cred.uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    type Calls = Arc<Mutex<Vec<(String, Vec<String>, Option<String>)>>>;

    struct Fake {
        calls: Calls,
        say: Mutex<HashMap<String, (i32, String)>>,
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str], stdin: Option<&str>, _: Duration, sink: &mut dyn FnMut(&[u8])) -> Result<i32, String> {
            lock(&self.calls).push((program.into(), args.iter().map(|s| s.to_string()).collect(), stdin.map(String::from)));
            let key = format!("{} {}", program, args.join(" "));
            let (code, text) = lock(&self.say).get(&key).cloned().unwrap_or((0, "fine\n".into()));
            sink(text.as_bytes());
            Ok(code)
        }
    }

    struct Pw;
    impl Accounts for Pw {
        fn verify(&self, user: &str, password: &str) -> bool {
            (user == "root" && password == "kata-sandi-1") || (user == "budi" && password == "budi-sandi-1")
        }
        fn is_admin(&self, user: &str) -> bool {
            user == "root"
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mw-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn setup(tag: &str) -> (Arc<Helper>, Calls, PathBuf, Arc<Fake>) {
        let dir = scratch(tag);
        let paths = Paths {
            log_dir: dir.join("log"),
            audit: dir.join("log/web.log"),
            wifi_conf: dir.join("wifi.conf"),
            wifi_status: dir.join("wifi.status"),
            proc: dir.join("proc"),
            sys: dir.join("sys"),
            data: dir.join("data"),
            media: dir.join("media"),
        };
        fs::create_dir_all(&paths.log_dir).unwrap();
        let fake = Arc::new(Fake { calls: Arc::default(), say: Mutex::default() });
        let calls = fake.calls.clone();
        let mut h = Helper::new(paths, fake.clone(), Box::new(Pw));
        h.power_delay = Duration::from_millis(10);
        (Arc::new(h), calls, dir, fake)
    }

    fn ask(h: &Arc<Helper>, user: &str, name: &str, args: &[&str]) -> Result<String, String> {
        let action = Action::parse(name, args).unwrap();
        proto::answer(h.handle(Request { user: user.into(), ip: "127.0.0.1".into(), action })).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    #[test]
    fn dates() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_796_000_000), "2026-11-30T00:53:20Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn login_needs_an_administrator_with_the_right_password() {
        let (h, _, _, _) = setup("login");
        assert_eq!(ask(&h, "root", "auth", &["kata-sandi-1"]).unwrap(), "admin");
        let e = ask(&h, "root", "auth", &["salah-sandi"]).unwrap_err();
        // Right password, but an ordinary account: the same words as a wrong password.
        let e2 = ask(&h, "budi", "auth", &["budi-sandi-1"]).unwrap_err();
        assert_eq!(e, e2);
        assert!(ask(&h, "nobody-here", "auth", &["x"]).is_err());
    }

    #[test]
    fn the_helper_has_its_own_failed_login_limit() {
        let (h, _, dir, _) = setup("limit");
        for _ in 0..3 {
            assert!(ask(&h, "root", "auth", &["salah-sandi"]).is_err());
        }
        // Now even the right password waits.
        let e = ask(&h, "root", "auth", &["kata-sandi-1"]).unwrap_err();
        assert!(e.contains("too many"), "{}", e);
        let log = fs::read_to_string(dir.join("log/web.log")).unwrap();
        assert!(log.contains("auth refused"));
        assert!(!log.contains("salah-sandi") && !log.contains("kata-sandi"));
    }

    #[test]
    fn only_administrators_get_anything() {
        let (h, calls, _, _) = setup("admin");
        for (name, args) in [("status", vec![]), ("service-list", vec![]), ("log-list", vec![]), ("reboot", vec!["budi-sandi-1"])] {
            let e = ask(&h, "budi", name, &args).unwrap_err();
            assert!(e.contains("not an administrator"), "{} {}", name, e);
        }
        assert!(lock(&calls).is_empty());
    }

    #[test]
    fn dangerous_actions_check_the_password_again() {
        let (h, calls, dir, _) = setup("danger");
        for (name, args) in [("reboot", vec!["salah-sandi"]), ("shutdown", vec!["salah-sandi"]), ("wifi-forget", vec!["Net", "salah-sandi"]), ("addon-remove", vec!["vlc", "salah-sandi"])] {
            let e = ask(&h, "root", name, &args).unwrap_err();
            assert!(e.contains("password is wrong") || e.contains("too many"), "{} {}", name, e);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(lock(&calls).is_empty(), "nothing ran: {:?}", lock(&calls));
        assert!(!fs::read_to_string(dir.join("log/web.log")).unwrap().contains("salah-sandi"));
    }

    #[test]
    fn commands_are_exactly_these() {
        let (h, calls, _, fake) = setup("cmds");
        lock(&fake.say).insert("/bin/desk addon list".into(), (0, "vlc\t1\t3.0\tVLC\nchromium\t0\t\tChromium\n".into()));
        ask(&h, "root", "service-restart", &["web"]).unwrap();
        ask(&h, "root", "service-logs", &["web"]).unwrap();
        ask(&h, "root", "service-list", &[]).unwrap();
        ask(&h, "root", "wifi-forget", &["Kantor Wifi", "kata-sandi-1"]).unwrap();
        ask(&h, "root", "wifi-add", &["Kantor Wifi", "rahasia-wifi-1"]).unwrap();
        ask(&h, "root", "update-status", &[]).unwrap();
        ask(&h, "root", "metrics", &[]).unwrap();
        let id = ask(&h, "root", "addon-remove", &["vlc", "kata-sandi-1"]).unwrap();
        assert_eq!(id, "1");
        for _ in 0..50 {
            if ask(&h, "root", "job", &["1"]).unwrap().starts_with("done") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let c = lock(&calls).clone();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(c[0], ("/bin/service".into(), s(&["restart", "web"]), None));
        assert_eq!(c[1], ("/bin/service".into(), s(&["logs", "-n", "200", "web"]), None));
        assert_eq!(c[2], ("/bin/service".into(), s(&["list"]), None));
        assert_eq!(c[3], ("/bin/wifi".into(), s(&["forget", "Kantor Wifi"]), None));
        // The WiFi password goes in on standard input, never on the command line.
        assert_eq!(c[4], ("/bin/wifi".into(), s(&["connect", "Kantor Wifi", "--password-stdin"]), Some("rahasia-wifi-1".into())));
        assert_eq!(c[5], ("/bin/moorust".into(), s(&["status"]), None));
        assert_eq!(c[6], ("/bin/svc".into(), s(&["metrics"]), None));
        assert!(c.iter().all(|(_, a, _)| !a.iter().any(|x| x.contains("rahasia") || x.contains("kata-sandi"))));
        assert!(c.contains(&("/bin/desk".into(), s(&["addon", "remove", "vlc"]), None)));
        // Only these programs ever run.
        for (p, _, _) in &c {
            assert!(["/bin/service", "/bin/wifi", "/bin/moorust", "/bin/svc", "/bin/desk"].contains(&p.as_str()), "{}", p);
        }
    }

    #[test]
    fn software_must_be_on_the_list() {
        let (h, calls, _, fake) = setup("addons");
        lock(&fake.say).insert("/bin/desk addon list".into(), (0, "vlc\t0\t\tVLC\nchromium\t0\t\tChromium\n".into()));
        assert!(ask(&h, "root", "addon-install", &["not-listed"]).unwrap_err().contains("no such"));
        assert!(ask(&h, "root", "addon-install", &["chromium"]).unwrap_err().contains("file"));
        assert!(ask(&h, "root", "addon-remove", &["evil", "kata-sandi-1"]).is_err());
        assert!(lock(&calls).iter().all(|(_, a, _)| a.first().map(String::as_str) == Some("addon") && a[1] == "list"));
    }

    #[test]
    fn one_job_at_a_time() {
        struct Slow;
        impl Runner for Slow {
            fn run(&self, _: &str, a: &[&str], _: Option<&str>, _: Duration, sink: &mut dyn FnMut(&[u8])) -> Result<i32, String> {
                if a.contains(&"list") {
                    sink(b"vlc\t0\t\tVLC\n");
                    return Ok(0);
                }
                sink(b"downloading\n");
                std::thread::sleep(Duration::from_millis(300));
                Ok(0)
            }
        }
        let dir = scratch("jobs");
        let paths = Paths { log_dir: dir.clone(), audit: dir.join("web.log"), ..Paths::system() };
        let h = Arc::new(Helper::new(paths, Arc::new(Slow), Box::new(Pw)));
        assert_eq!(ask(&h, "root", "addon-install", &["vlc"]).unwrap(), "1");
        assert!(ask(&h, "root", "addon-install", &["vlc"]).unwrap_err().contains("another job"));
        std::thread::sleep(Duration::from_millis(100));
        let s = ask(&h, "root", "job", &["1"]).unwrap();
        assert!(s.starts_with("running\nInstall vlc\n") && s.contains("downloading"), "{}", s);
        std::thread::sleep(Duration::from_millis(400));
        assert!(ask(&h, "root", "job", &["1"]).unwrap().starts_with("done"));
        assert!(ask(&h, "root", "job", &["99"]).is_err());
        assert_eq!(ask(&h, "root", "addon-check", &[]).unwrap(), "2");
    }

    #[test]
    fn the_panel_cannot_stop_itself() {
        let (h, calls, _, _) = setup("self");
        assert!(ask(&h, "root", "service-stop", &["moorust-web"]).is_err());
        assert!(ask(&h, "root", "service-restart", &["moorust-web"]).is_err());
        assert!(lock(&calls).is_empty());
    }

    #[test]
    fn logs_are_plain_files_only() {
        let (h, _, dir, _) = setup("logs");
        let log = dir.join("log");
        fs::write(log.join("sshd.log"), "satu\ndua\ntiga\n").unwrap();
        fs::create_dir(log.join("timers")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", log.join("passwd.log")).unwrap();
        fs::write(log.join(".hidden"), "x").unwrap();
        let list = ask(&h, "root", "log-list", &[]).unwrap();
        assert!(list.contains("sshd.log\t14"), "{}", list);
        assert!(!list.contains("timers") && !list.contains("passwd") && !list.contains("hidden"));
        assert_eq!(ask(&h, "root", "log-tail", &["sshd.log"]).unwrap(), "satu\ndua\ntiga");
        assert_eq!(ask(&h, "root", "log-get", &["sshd.log"]).unwrap(), "satu\ndua\ntiga\n");
        assert!(ask(&h, "root", "log-get", &["passwd.log"]).is_err());
        assert!(ask(&h, "root", "log-get", &["timers"]).is_err());
        assert!(ask(&h, "root", "log-get", &["missing.log"]).is_err());
        // A long file gives its end, starting on a whole line.
        let big: String = (0..40000).map(|i| format!("line {}\n", i)).collect();
        fs::write(log.join("big.log"), &big).unwrap();
        let t = ask(&h, "root", "log-tail", &["big.log"]).unwrap();
        assert!(t.ends_with("line 39999") && t.lines().count() == TAIL_LINES && t.starts_with("line "));
    }

    #[test]
    fn wifi_list_shows_names_not_secrets() {
        let (h, _, dir, _) = setup("wifi");
        fs::write(dir.join("wifi.conf"), "# x\ninterface wlan0\nnetwork\n  ssid Kantor Wifi\n  type wpa2\n  key 00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\nnetwork\n  ssid Rumah\n  type wpa3\n  password rahasia-banget\n").unwrap();
        let l = ask(&h, "root", "wifi-list", &[]).unwrap();
        assert_eq!(l, "Kantor Wifi\twpa2\nRumah\twpa3\n");
        assert!(ask(&h, "root", "wifi-status", &[]).unwrap().contains("not running"));
    }

    #[test]
    fn power_waits_then_runs() {
        let (h, calls, dir, _) = setup("power");
        assert!(ask(&h, "root", "reboot", &["kata-sandi-1"]).unwrap().contains("restarting"));
        assert!(lock(&calls).is_empty());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(lock(&calls)[0].0, "/bin/reboot");
        assert!(ask(&h, "root", "shutdown", &["kata-sandi-1"]).unwrap().contains("shutting"));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(lock(&calls)[1].0, "/bin/poweroff");
        let log = fs::read_to_string(dir.join("log/web.log")).unwrap();
        assert!(log.contains("user=root ip=127.0.0.1 reboot ok") && log.contains("shutdown ok"));
    }

    #[test]
    fn status_reads_the_system() {
        let (h, _, dir, _) = setup("status");
        let proc = dir.join("proc");
        fs::create_dir_all(proc.join("sys/kernel")).unwrap();
        fs::write(proc.join("sys/kernel/hostname"), "moo\n").unwrap();
        fs::write(proc.join("uptime"), "123.45 99.0\n").unwrap();
        fs::write(proc.join("meminfo"), "MemTotal:        2048 kB\nMemAvailable:    1024 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n").unwrap();
        fs::write(proc.join("loadavg"), "0.10 0.20 0.30 1/2 3\n").unwrap();
        let s = ask(&h, "root", "status", &[]).unwrap();
        assert!(s.contains("hostname=moo\n") && s.contains("uptime=123\n") && s.contains("mem_total=2048\n") && s.contains("load=0.10 0.20 0.30\n"), "{}", s);
    }
}
