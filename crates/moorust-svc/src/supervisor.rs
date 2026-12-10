//! `svcd`: keeps the wanted services running and collects their output.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::disk;
use crate::metrics;
use crate::ntp;
use crate::schedule;
use crate::service::{self, Restart, Service, LOG_DIR, RUN_DIR};

/// Service logs are kept to this size, with one older copy (NAME.log.1).
pub const LOG_LIMIT: u64 = 1 << 20;
const STOP_GRACE: Duration = Duration::from_secs(5);
const MAX_DELAY: Duration = Duration::from_secs(30);

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
}

/// A size-limited log file with one old generation.
struct Log {
    path: String,
}

impl Log {
    fn write(&self, data: &[u8]) {
        if fs::metadata(&self.path).is_ok_and(|m| m.len() > LOG_LIMIT) {
            let _ = fs::rename(&self.path, format!("{}.1", self.path));
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path);
        if let Ok(mut f) = file {
            let _ = f.write_all(data);
        }
    }

    fn note(&self, text: &str) {
        self.write(format!("[svcd] {}\n", text).as_bytes());
    }
}

fn collect(log: Arc<Mutex<Log>>, mut from: impl Read + Send + 'static) {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if let Ok(log) = log.lock() {
                log.write(&buf[..n]);
            }
        }
    });
}

struct Entry {
    config: Option<Service>,
    log: Arc<Mutex<Log>>,
    child: Option<Child>,
    started: Instant,
    delay: Duration,
    not_before: Instant,
    /// Set when SIGTERM was sent; SIGKILL follows after the grace period.
    stopping: Option<Instant>,
    /// Finished and not to be started again until asked.
    done: bool,
    /// Timers: the next start (seconds since the epoch), and when the running one began.
    next: Option<i64>,
    began: i64,
}

impl Entry {
    fn new(name: &str) -> Entry {
        Entry {
            config: None,
            log: Arc::new(Mutex::new(Log {
                path: format!("{}/{}.log", LOG_DIR, name),
            })),
            child: None,
            started: Instant::now(),
            delay: Duration::from_secs(1),
            not_before: Instant::now(),
            stopping: None,
            done: false,
            next: None,
            began: 0,
        }
    }

    fn note(&self, text: &str) {
        if let Ok(log) = self.log.lock() {
            log.note(text);
        }
    }

    fn signal(&self, signal: i32) {
        if let Some(c) = &self.child {
            // SAFETY: the negative pid addresses the service's own process group.
            unsafe { libc::kill(-(c.id() as i32), signal) };
        }
    }

    fn stop(&mut self) {
        match self.stopping {
            None => {
                self.signal(libc::SIGTERM);
                self.stopping = Some(Instant::now());
            }
            Some(t) if t.elapsed() > STOP_GRACE => self.signal(libc::SIGKILL),
            Some(_) => {}
        }
    }

    fn spawn(&mut self, name: &str) {
        let Some(s) = &self.config else { return };
        let account = s.user.as_deref().map(|u| (u, service::account(u)));
        if let Some((u, None)) = account {
            self.note(&format!("cannot start: no account named '{}'", u));
            set_status(name, &format!("failed: no account named '{}'", u));
            self.backoff();
            return;
        }
        let (user, uid, gid, home) = match account {
            Some((u, Some((uid, gid, home)))) => (u.to_string(), uid, gid, home),
            _ => ("root".into(), 0, 0, "/root".into()),
        };
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(&s.command)
            .env_clear()
            .env("PATH", "/bin:/usr/bin:/data/bin")
            .env("HOME", &home)
            .env("USER", &user)
            .env("LOGNAME", &user)
            .envs(s.env.iter().map(|(k, v)| (k, v)))
            .current_dir(s.directory.as_deref().unwrap_or(if uid == 0 { "/" } else { &home }))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // svcd itself is protected from the OOM killer (init starts it so); the services
        // it runs are ordinary programs again, or they would inherit that protection.
        // SAFETY: only async-signal-safe calls (open, write, close) between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    libc::write(fd, b"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
                Ok(())
            });
        }
        if uid != 0 {
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(o) = child.stdout.take() {
                    collect(self.log.clone(), o);
                }
                if let Some(e) = child.stderr.take() {
                    collect(self.log.clone(), e);
                }
                self.note(&format!("started {} (pid {})", name, child.id()));
                set_status(name, &format!("running (pid {})", child.id()));
                self.child = Some(child);
                self.started = Instant::now();
                self.stopping = None;
            }
            Err(e) => {
                self.note(&format!("cannot start: {}", e));
                set_status(name, &format!("failed: {}", e));
                self.backoff();
            }
        }
    }

    fn backoff(&mut self) {
        self.not_before = Instant::now() + self.delay;
        self.delay = (self.delay * 2).min(MAX_DELAY);
    }

    fn reap(&mut self, name: &str) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let Ok(Some(status)) = child.try_wait() else {
            return;
        };
        // Anything the service left behind in its group goes with it.
        self.signal(libc::SIGKILL);
        self.child = None;
        let how = status.to_string();
        self.note(&format!("exited: {}", how));
        let timed = self.config.as_ref().is_some_and(|c| c.schedule.is_some());
        if timed {
            let took = schedule::now() - self.began;
            let result = if self.stopping.take().is_some() {
                "stopped".to_string()
            } else if status.success() {
                format!("ok ({}s)", took)
            } else {
                format!("failed: {} ({}s)", how, took)
            };
            schedule::record(name, self.began, &result);
            return;
        }
        if self.stopping.take().is_some() {
            set_status(name, "stopped");
            return;
        }
        let again = match self.config.as_ref().map(|c| c.restart) {
            Some(Restart::Always) => true,
            Some(Restart::OnFailure) => !status.success(),
            _ => false,
        };
        if again {
            if self.started.elapsed() > Duration::from_secs(10) {
                self.delay = Duration::from_secs(1);
            }
            set_status(name, &format!("restarting ({})", how));
            self.backoff();
        } else {
            set_status(name, &format!("finished ({})", how));
            self.done = true;
        }
    }

    /// A timer: start it when its time comes (or when asked), never keep it up.
    fn tick(&mut self, name: &str, offset: i64, changed: bool) {
        let Some(when) = self.config.as_ref().and_then(Service::timer) else { return };
        let now = schedule::now();
        if fs::remove_file(service::run_path(name, "halt")).is_ok() && self.child.is_some() {
            self.stopping = None;
            self.stop();
        }
        if self.stopping.is_some() {
            self.stop();
        }
        let enabled = service::wanted(name);
        let asked = fs::remove_file(service::run_path(name, "now")).is_ok();
        if changed || self.next.is_none() {
            // From the last start: a time that passed while the machine was off comes now.
            let last = schedule::last(name).map_or(now, |l| l.0);
            self.next = when.next(last, offset).map(|t| t.max(now));
        }
        let due = self.next.is_some_and(|t| now >= t);
        if self.child.is_none() && ((enabled && due) || asked) && Instant::now() >= self.not_before {
            self.began = now;
            schedule::record(name, now, "running");
            self.spawn(name);
            self.next = when.next(now, offset);
        } else if due && self.child.is_some() {
            self.note("skipped a run: the previous one is still going");
            self.next = when.next(now, offset);
        }
        let shown = self.next.map(|t| t.to_string()).unwrap_or_default();
        let _ = fs::write(service::run_path(name, "next"), shown);
        if self.child.is_none() {
            let last = schedule::last(name).map(|l| l.1).filter(|r| r != "added" && r != "running");
            let last = last.map_or(String::new(), |r| format!("; last run {}", r));
            let text = match (enabled, self.next) {
                (false, _) => format!("disabled{}", last),
                (true, Some(t)) => format!("waiting (next {}{})", schedule::show(t, offset), last),
                (true, None) => format!("waiting (no time left{})", last),
            };
            set_status(name, &text);
        }
    }

    fn step(&mut self, name: &str, offset: i64) {
        self.reap(name);
        let restart = fs::remove_file(service::run_path(name, "restart")).is_ok();
        let loaded = fs::read_to_string(service::conf_path(name))
            .map_err(|e| e.to_string())
            .and_then(|t| Service::parse(&t));
        let config = match loaded {
            Ok(c) => Some(c),
            Err(e) => {
                if self.config.is_some() || self.child.is_none() {
                    set_status(name, &format!("bad configuration: {}", e));
                }
                None
            }
        };
        let changed = config != self.config;
        self.config = config;
        if self.config.as_ref().is_some_and(|c| c.schedule.is_some()) {
            self.reap(name);
            self.tick(name, offset, changed);
            return;
        }
        if changed || restart {
            self.done = false;
            self.delay = Duration::from_secs(1);
            self.not_before = Instant::now();
        }
        let up = self.config.is_some() && service::wanted(name);
        match &self.child {
            Some(_) if !up || changed || restart || self.stopping.is_some() => self.stop(),
            Some(_) => {}
            None if !up => {
                self.done = false;
                if self.config.is_some() {
                    set_status(name, "stopped");
                }
            }
            None if !self.done && Instant::now() >= self.not_before => self.spawn(name),
            None => {}
        }
    }
}

fn set_status(name: &str, text: &str) {
    let path = service::run_path(name, "status");
    if fs::read_to_string(&path).is_ok_and(|old| old == text) {
        return;
    }
    let _ = fs::write(path, text);
}

pub fn run() -> Result<(), String> {
    for dir in [RUN_DIR, LOG_DIR] {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir, e))?;
    }
    for s in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(s, quit as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    thread::spawn(ntp::keep_synchronised);
    thread::spawn(metrics::serve);
    thread::spawn(disk::watch);

    let mut entries: HashMap<String, Entry> = HashMap::new();
    let (mut offset, mut offset_read) = (schedule::zone_offset(), Instant::now());
    while !QUIT.load(Ordering::SeqCst) {
        // The zone may change (`timezone`, summer time): look again every minute.
        if offset_read.elapsed() > Duration::from_secs(60) {
            (offset, offset_read) = (schedule::zone_offset(), Instant::now());
        }
        let names = service::names();
        for name in &names {
            entries
                .entry(name.clone())
                .or_insert_with(|| Entry::new(name))
                .step(name, offset);
        }
        // Removed definitions: stop the process, then forget it.
        entries.retain(|name, e| {
            if names.contains(name) {
                return true;
            }
            e.reap(name);
            if e.child.is_some() {
                e.stop();
                return true;
            }
            let _ = fs::remove_file(service::run_path(name, "status"));
            false
        });
        thread::sleep(Duration::from_millis(200));
    }

    // Shutting down.
    let end = Instant::now() + STOP_GRACE;
    while Instant::now() < end && entries.values().any(|e| e.child.is_some()) {
        for (name, e) in &mut entries {
            if e.child.is_some() {
                e.stop();
                e.reap(name);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    for e in entries.values() {
        e.signal(libc::SIGKILL);
    }
    Ok(())
}
