//! The task manager: what runs, what it uses, and ending it.

use std::collections::HashMap;
use std::fs;
use std::time::{Duration, Instant};

use crate::admin::{self, as_root};
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 640;
const H: i32 = 480;
const ROW: i32 = 20;
const TOP: i32 = 78;
const SHOWN: usize = 17;

struct Process {
    pid: i32,
    name: String,
    uid: u32,
    memory_kb: u64,
    cpu: f32,
}

#[derive(Default)]
pub struct Tasks {
    list: Vec<Process>,
    /// Processor time used by each process, and by the whole machine, at the last look.
    before: HashMap<i32, u64>,
    total_before: (u64, u64),
    cpu: f32,
    memory: String,
    disk: String,
    top: usize,
    selected: i32,
    by_memory: bool,
    password: String,
    message: String,
    looked: Option<Instant>,
}

/// All and idle ticks of the machine.
fn machine_ticks(stat: &str) -> (u64, u64) {
    let fields: Vec<u64> = stat.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    (fields.iter().take(8).sum(), fields.get(3).copied().unwrap_or(0) + fields.get(4).copied().unwrap_or(0))
}

/// The user and system time of one process from its `stat` line.
fn process_ticks(stat: &str) -> u64 {
    // The name, in parentheses, may hold anything: count from after it.
    let rest = stat.rsplit_once(')').map_or("", |r| r.1);
    rest.split_whitespace().skip(11).take(2).filter_map(|v| v.parse::<u64>().ok()).sum()
}

fn disk_use(path: &str) -> Option<(u64, u64)> {
    let path = std::ffi::CString::new(path).ok()?;
    // SAFETY: statvfs fills the structure for a valid path.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut s) == 0).then(|| ((s.f_blocks - s.f_bfree) * s.f_frsize >> 20, s.f_blocks * s.f_frsize >> 20))
    }
}

/// `desk kill PID SIGNAL`, used through sudo for processes of others.
pub fn kill_command(args: &[String]) -> Result<(), String> {
    let pid: i32 = args.first().and_then(|a| a.parse().ok()).filter(|&p| p > 1).ok_or("usage: kill PID [force]")?;
    let signal = if args.get(1).is_some_and(|a| a == "force") { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: sending a signal.
    if unsafe { libc::kill(pid, signal) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

impl Tasks {
    pub fn new() -> Tasks {
        let mut t = Tasks::default();
        t.look();
        t
    }

    fn look(&mut self) {
        let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
        let (total, idle) = machine_ticks(&stat);
        let passed = total.saturating_sub(self.total_before.0).max(1);
        self.cpu = 100.0 * (1.0 - idle.saturating_sub(self.total_before.1) as f32 / passed as f32);
        let mut now = HashMap::new();
        self.list = fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let pid: i32 = e.file_name().to_string_lossy().parse().ok()?;
                let status = fs::read_to_string(e.path().join("status")).ok()?;
                let value = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next());
                // Kernel threads have no memory of their own and are left out.
                let memory_kb = value("VmRSS:")?.parse().ok()?;
                let ticks = process_ticks(&fs::read_to_string(e.path().join("stat")).ok()?);
                now.insert(pid, ticks);
                let cpu = self.before.get(&pid).map_or(0.0, |&b| 100.0 * ticks.saturating_sub(b) as f32 / passed as f32);
                let line = fs::read(e.path().join("cmdline")).unwrap_or_default();
                let words: Vec<String> = line.split(|&b| b == 0).filter(|w| !w.is_empty()).take(3).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
                let name = if words.is_empty() { value("Name:")?.to_string() } else { words.join(" ") };
                Some(Process { pid, name, uid: value("Uid:")?.parse().ok()?, memory_kb, cpu })
            })
            .collect();
        (self.before, self.total_before) = (now, (total, idle));
        self.sort();
        let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let mem = |key: &str| meminfo.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024;
        self.memory = format!("{} of {} MB", mem("MemTotal:") - mem("MemAvailable:"), mem("MemTotal:"));
        self.disk = disk_use("/data").map_or_else(String::new, |(used, all)| format!("{} of {} MB", used, all));
        self.looked = Some(Instant::now());
    }

    fn sort(&mut self) {
        if self.by_memory {
            self.list.sort_by_key(|p| std::cmp::Reverse(p.memory_kb));
        } else {
            self.list.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.memory_kb.cmp(&a.memory_kb)));
        }
    }

    fn end(&mut self, force: bool) {
        let Some(p) = self.list.iter().find(|p| p.pid == self.selected) else {
            self.message = "pick a program first".into();
            return;
        };
        let pid = p.pid.to_string();
        // SAFETY: plain getter.
        let mine = unsafe { libc::getuid() } == p.uid;
        let args: Vec<String> = if force { vec![pid, "force".into()] } else { vec![pid] };
        let result = if mine || admin::am_root() {
            kill_command(&args)
        } else {
            let mut all = vec!["/bin/desk", "kill"];
            all.extend(args.iter().map(String::as_str));
            as_root(&self.password, &all, "").map(drop)
        };
        self.message = result.map_or_else(|e| e, |()| "asked to end".into());
    }
}

fn buttons() -> Vec<Rect> {
    ui::row(8, H - 62, &["End", "Force quit", "Sort by CPU", "Sort by memory"])
}

impl App for Tasks {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Task manager".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        c.text(12, 10, &format!("Processor {:.0}%    Memory {}    Data {}", self.cpu, self.memory, self.disk), ui::TEXT);
        c.fill(12, 32, W - 24, 10, ui::FIELD);
        c.fill(12, 32, ((W - 24) as f32 * (self.cpu / 100.0).clamp(0.0, 1.0)) as i32, 10, ui::ACCENT);
        c.text(12, TOP - 22, "  PID  USER        CPU   MEMORY  PROGRAM", ui::DIM);
        let users = moorust_users::all();
        for (row, p) in self.list.iter().skip(self.top).take(SHOWN).enumerate() {
            let y = TOP + row as i32 * ROW;
            if p.pid == self.selected {
                c.fill(8, y, W - 16, ROW, ui::SELECT);
            }
            let user = users.iter().find(|u| u.uid == p.uid).map_or_else(|| p.uid.to_string(), |u| u.name.clone());
            let line = format!("{:>5}  {:<9} {:>5.1}% {:>5} MB  {}", p.pid, ui::clip(&user, 9), p.cpu, p.memory_kb / 1024, p.name);
            c.text(12, y + 2, &ui::clip(&line, ((W - 24) / glyph_w()) as usize), ui::TEXT);
        }
        for (r, label) in buttons().into_iter().zip(["End", "Force quit", "Sort by CPU", "Sort by memory"]) {
            let on = (label == "Sort by memory" && self.by_memory) || (label == "Sort by CPU" && !self.by_memory);
            ui::button(c, r, label, if on { ui::ACCENT } else { ui::BUTTON });
        }
        let note = if self.message.is_empty() && !admin::am_root() && !self.password.is_empty() { "password typed".to_string() } else { self.message.clone() };
        c.text(12, H - 28, &ui::clip(&note, ((W - 24) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        // Typing is the administrator's password, for ending programs of others.
        match bytes_for(p.code, p.mods, p.locked, false)[..] {
            [0x7f] => {
                self.password.pop();
            }
            [b] if (32..127).contains(&b) && self.password.len() < 128 => self.password.push(b as char),
            _ => {}
        }
        self.message.clear();
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        match buttons().iter().position(|r| r.has(x, y)) {
            Some(0) => self.end(false),
            Some(1) => self.end(true),
            Some(i) => {
                self.by_memory = i == 3;
                self.sort();
            }
            None if y >= TOP => {
                if let Some(p) = self.list.get(self.top + ((y - TOP) / ROW) as usize) {
                    self.selected = p.pid;
                    self.message.clear();
                }
            }
            None => {}
        }
    }

    fn scroll(&mut self, steps: i32) {
        self.top = (self.top as i64 + steps as i64 * 3).clamp(0, self.list.len().saturating_sub(SHOWN) as i64) as usize;
    }

    fn tick(&self) -> Option<Duration> {
        Some(Duration::from_millis(500))
    }

    fn ready(&mut self) -> bool {
        if self.looked.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return false;
        }
        self.look();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_proc() {
        assert_eq!(process_ticks("12 (a ) b) S 1 2 3 4 5 6 7 8 9 10 40 2 0 0"), 42);
        assert_eq!(machine_ticks("cpu  1 2 3 4 5 6 7 8 9\ncpu0 1"), (36, 9));
    }
}
