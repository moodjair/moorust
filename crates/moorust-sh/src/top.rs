//! `top` / `htop`: interactive process viewer, plus `top -b` for scripts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::{Duration, Instant};

use crate::applets::user_name;
use crate::term::{
    self, is_tty_stdin, read_key_timeout, term_size, truncate_pad, truncate_width, write_out,
    AltScreenGuard, Key, RawModeGuard,
};
use crate::ui::{human, LineInput, RESET, REV};

struct Proc {
    pid: i32,
    ppid: i32,
    user: String,
    pri: i64,
    nice: i64,
    virt: u64,
    res: u64,
    shr: u64,
    state: char,
    cpu: f64,
    ticks: u64,
    kernel: bool,
    cmd: String,
    /// Tree indentation, set only in tree view.
    branch: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sort {
    Pid,
    User,
    Res,
    Cpu,
    Time,
    Command,
}

const SORTS: [(Sort, &str); 6] = [
    (Sort::Cpu, "PERCENT_CPU"),
    (Sort::Res, "PERCENT_MEM"),
    (Sort::Time, "TIME"),
    (Sort::Pid, "PID"),
    (Sort::User, "USER"),
    (Sort::Command, "Command"),
];

const SIGNALS: [(i32, &str); 8] = [
    (15, "SIGTERM"),
    (9, "SIGKILL"),
    (1, "SIGHUP"),
    (2, "SIGINT"),
    (19, "SIGSTOP"),
    (18, "SIGCONT"),
    (10, "SIGUSR1"),
    (12, "SIGUSR2"),
];

const HELP: &str = "\
 MooRust top help

 Arrows PgUp PgDn Home End   move the selection
 F3  /      search for a process            n  find next
 F4  \\      filter by text (empty clears)
 F5  t      tree view
 F2         setup (what is shown)          F6  < >  sort column
 Space      tag a process                  U  untag all
            (F9 then signals every tagged process)
 F6  < >    choose the sort column          I  invert order
     P M T N    sort by CPU, memory, time, PID
 F7  ]      raise priority (nice -1)        F8  [  lower priority (nice +1)
 F9  k      send a signal to the selected process
     K      show/hide kernel threads        u  show one user only
     r      refresh now
 F10 q      quit

 Press any key to return.";

/// Aggregate and per-core (total, idle) jiffies.
fn cpu_times() -> Vec<(u64, u64)> {
    fs::read_to_string("/proc/stat")
        .unwrap_or_default()
        .lines()
        .take_while(|l| l.starts_with("cpu"))
        .map(|l| {
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .take(8)
                .filter_map(|s| s.parse().ok())
                .collect();
            let idle = v.get(3).unwrap_or(&0) + v.get(4).unwrap_or(&0);
            (v.iter().sum(), idle)
        })
        .collect()
}

fn meminfo() -> HashMap<String, u64> {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.to_string(), v.split_whitespace().next()?.parse().ok()?))
        })
        .collect()
}

struct Sampler {
    prev_ticks: HashMap<i32, u64>,
    prev_cpu: Vec<(u64, u64)>,
    /// Busy percentage: aggregate first, then per core.
    busy: Vec<f64>,
    users: HashMap<u32, String>,
}

impl Sampler {
    fn new() -> Sampler {
        Sampler {
            prev_ticks: HashMap::new(),
            prev_cpu: Vec::new(),
            busy: Vec::new(),
            users: HashMap::new(),
        }
    }

    fn sample(&mut self) -> Vec<Proc> {
        use std::os::unix::fs::MetadataExt;
        let cpu = cpu_times();
        self.busy = cpu
            .iter()
            .enumerate()
            .map(|(i, &(total, idle))| {
                let (pt, pi) = self.prev_cpu.get(i).copied().unwrap_or((0, 0));
                let dt = total.saturating_sub(pt);
                let di = idle.saturating_sub(pi);
                dt.saturating_sub(di) as f64 * 100.0 / dt.max(1) as f64
            })
            .collect();
        // Elapsed jiffies of a single core since the previous sample.
        let cores = cpu.len().saturating_sub(1).max(1);
        let elapsed = cpu
            .first()
            .map(|c| c.0 - self.prev_cpu.first().map_or(0, |p| p.0.min(c.0)))
            .unwrap_or(0) as f64
            / cores as f64;
        let first = self.prev_cpu.is_empty();
        self.prev_cpu = cpu;

        let mut ticks_now = HashMap::new();
        let mut out = Vec::new();
        for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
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
            let num = |i: usize| f.get(i).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            let ticks = (num(11) + num(12)) as u64;
            let before = self.prev_ticks.get(&pid).copied();
            ticks_now.insert(pid, ticks);
            let cpu = match before {
                Some(b) if !first && elapsed > 0.0 => {
                    ticks.saturating_sub(b) as f64 * 100.0 / elapsed
                }
                _ => 0.0,
            };
            let raw = fs::read(e.path().join("cmdline")).unwrap_or_default();
            let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string();
            let uid = e.metadata().map(|m| m.uid()).unwrap_or(0);
            let shared = fs::read_to_string(e.path().join("statm"))
                .ok()
                .and_then(|s| s.split_whitespace().nth(2)?.parse::<u64>().ok())
                .unwrap_or(0);
            out.push(Proc {
                pid,
                ppid: num(1) as i32,
                user: self
                    .users
                    .entry(uid)
                    .or_insert_with(|| user_name(uid))
                    .clone(),
                pri: num(15),
                nice: num(16),
                virt: num(20) as u64,
                res: num(21).max(0) as u64 * 4096,
                shr: shared * 4096,
                state: f.first().and_then(|s| s.chars().next()).unwrap_or('?'),
                cpu,
                ticks,
                kernel: raw.is_empty(),
                cmd: if cmdline.is_empty() {
                    format!("[{}]", &stat[l + 1..r])
                } else {
                    cmdline
                },
                branch: String::new(),
            });
        }
        self.prev_ticks = ticks_now;
        out
    }
}

fn sort_procs(v: &mut [Proc], sort: Sort, invert: bool) {
    v.sort_by(|a, b| {
        let ord = match sort {
            Sort::Cpu => b.cpu.total_cmp(&a.cpu).then(b.ticks.cmp(&a.ticks)),
            Sort::Res => b.res.cmp(&a.res),
            Sort::Time => b.ticks.cmp(&a.ticks),
            Sort::Pid => a.pid.cmp(&b.pid),
            Sort::User => a.user.cmp(&b.user),
            Sort::Command => a.cmd.cmp(&b.cmd),
        };
        let ord = ord.then(a.pid.cmp(&b.pid));
        if invert {
            ord.reverse()
        } else {
            ord
        }
    });
}

/// Reorder into parent/child order, keeping the current sort among siblings.
fn tree_order(v: Vec<Proc>) -> Vec<Proc> {
    let pids: HashSet<i32> = v.iter().map(|p| p.pid).collect();
    let mut children: HashMap<i32, Vec<Proc>> = HashMap::new();
    for p in v {
        let parent = if pids.contains(&p.ppid) { p.ppid } else { 0 };
        children.entry(parent).or_default().push(p);
    }
    fn walk(
        id: i32,
        prefix: &str,
        depth: usize,
        children: &mut HashMap<i32, Vec<Proc>>,
        out: &mut Vec<Proc>,
    ) {
        let Some(list) = children.remove(&id) else {
            return;
        };
        let n = list.len();
        for (i, mut p) in list.into_iter().enumerate() {
            let last = i + 1 == n;
            let pid = p.pid;
            if depth > 0 {
                p.branch = format!("{}{}", prefix, if last { "└─ " } else { "├─ " });
            }
            out.push(p);
            let next = if depth == 0 {
                String::new()
            } else {
                format!("{}{}", prefix, if last { "   " } else { "│  " })
            };
            walk(pid, &next, depth + 1, children, out);
        }
    }
    let mut out = Vec::new();
    walk(0, "", 0, &mut children, &mut out);
    out
}

/// Program name and arguments without the directory part.
fn short_command(cmd: &str) -> String {
    let (program, rest) = cmd.split_at(cmd.find(' ').unwrap_or(cmd.len()));
    format!("{}{}", program.rsplit('/').next().unwrap_or(program), rest)
}

fn cpu_time(ticks: u64) -> String {
    format!(
        "{}:{:02}.{:02}",
        ticks / 6000,
        (ticks / 100) % 60,
        ticks % 100
    )
}

fn uptime() -> String {
    let s: u64 = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split('.').next()?.parse().ok())
        .unwrap_or(0);
    let days = s / 86400;
    let clock = format!("{:02}:{:02}:{:02}", (s / 3600) % 24, (s / 60) % 60, s % 60);
    if days > 0 {
        format!("{} day(s), {}", days, clock)
    } else {
        clock
    }
}

fn load_average() -> String {
    fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
}

fn row(p: &Proc, mem_total: u64) -> String {
    format!(
        "{:>7} {:<8} {:>3} {:>3} {:>6} {:>6} {:>6} {} {:>5.1} {:>5.1} {:>9} {}{}",
        p.pid,
        truncate_width(&p.user, 8),
        p.pri,
        p.nice,
        human(p.virt),
        human(p.res),
        human(p.shr),
        p.state,
        p.cpu,
        p.res as f64 * 100.0 / mem_total.max(1) as f64,
        cpu_time(p.ticks),
        p.branch,
        p.cmd
    )
}

const HEADER: &str =
    "    PID USER     PRI  NI   VIRT    RES    SHR S  CPU%  MEM%     TIME+ Command";

fn task_counts(v: &[Proc]) -> (usize, usize) {
    (v.len(), v.iter().filter(|p| p.state == 'R').count())
}

fn batch(iterations: usize, delay: Duration) -> i32 {
    let mut s = Sampler::new();
    s.sample();
    std::thread::sleep(Duration::from_millis(500));
    for i in 0..iterations {
        if i > 0 {
            std::thread::sleep(delay);
            println!();
        }
        let mut v = s.sample();
        sort_procs(&mut v, Sort::Cpu, false);
        let m = meminfo();
        let get = |k: &str| m.get(k).copied().unwrap_or(0);
        let (total, running) = task_counts(&v);
        println!("top - up {}, load average: {}", uptime(), load_average());
        println!("Tasks: {} total, {} running", total, running);
        println!("%Cpu(s): {:.1} busy", s.busy.first().copied().unwrap_or(0.0));
        println!(
            "MiB Mem : {:.1} total, {:.1} free, {:.1} available",
            get("MemTotal") as f64 / 1024.0,
            get("MemFree") as f64 / 1024.0,
            get("MemAvailable") as f64 / 1024.0
        );
        println!("\n{}", HEADER);
        for p in &v {
            println!("{}", row(p, get("MemTotal") * 1024));
        }
    }
    0
}

/// `[|||||     42.0%]` coloured by load.
fn meter(label: &str, fraction: f64, text: &str, width: usize) -> String {
    let inner = width.saturating_sub(label.len() + 2).max(4);
    let filled = ((fraction.clamp(0.0, 1.0)) * inner as f64).round() as usize;
    let text = truncate_width(text, inner);
    let start = inner - term::str_width(&text);
    let mut body: Vec<char> = (0..inner)
        .map(|i| if i < filled { '|' } else { ' ' })
        .collect();
    for (i, c) in text.chars().enumerate() {
        body[start + i] = c;
    }
    let colour = if fraction > 0.8 {
        "\x1b[31m"
    } else if fraction > 0.5 {
        "\x1b[33m"
    } else {
        "\x1b[32m"
    };
    let (a, b) = body.split_at(filled.min(inner));
    format!(
        "\x1b[36m{}\x1b[0m[{}{}\x1b[0m{}]",
        label,
        colour,
        a.iter().collect::<String>(),
        b.iter().collect::<String>()
    )
}

enum Mode {
    Normal,
    Search(LineInput),
    Filter(LineInput),
    User(LineInput),
    SortMenu(usize),
    /// Signal menu with the targets fixed at the moment it was opened.
    Kill(usize, Vec<i32>),
    Setup(usize),
    Help,
}

struct Ui {
    sort: Sort,
    invert: bool,
    tree: bool,
    kernel: bool,
    filter: String,
    search: String,
    user: String,
    selected: i32,
    scroll: usize,
    tagged: HashSet<i32>,
    per_core: bool,
    full_command: bool,
    message: String,
    mode: Mode,
}

impl Ui {
    fn visible(&self, all: &[Proc]) -> Vec<Proc> {
        let needle = self.filter.to_lowercase();
        let mut v: Vec<Proc> = all
            .iter()
            .filter(|p| self.kernel || !p.kernel)
            .filter(|p| needle.is_empty() || p.cmd.to_lowercase().contains(&needle))
            .filter(|p| self.user.is_empty() || p.user == self.user)
            .map(|p| Proc {
                user: p.user.clone(),
                cmd: p.cmd.clone(),
                branch: String::new(),
                ..*p
            })
            .collect();
        if !self.full_command {
            for p in &mut v {
                if !p.kernel {
                    p.cmd = short_command(&p.cmd);
                }
            }
        }
        sort_procs(&mut v, self.sort, self.invert);
        if self.tree {
            tree_order(v)
        } else {
            v
        }
    }

    fn settings(&self) -> [(&'static str, bool); 4] {
        [
            ("Tree view", self.tree),
            ("Kernel threads", self.kernel),
            ("Per-core CPU meters", self.per_core),
            ("Full command path", self.full_command),
        ]
    }

    fn find(&mut self, list: &[Proc], after_current: bool) {
        let needle = self.search.to_lowercase();
        if needle.is_empty() || list.is_empty() {
            return;
        }
        let start = list.iter().position(|p| p.pid == self.selected).unwrap_or(0)
            + after_current as usize;
        let hit = (0..list.len())
            .map(|i| &list[(start + i) % list.len()])
            .find(|p| p.cmd.to_lowercase().contains(&needle));
        match hit {
            Some(p) => self.selected = p.pid,
            None => self.message = format!("'{}' not found", self.search),
        }
    }

    fn draw(&mut self, list: &[Proc], all: &[Proc], busy: &[f64]) -> usize {
        let (cols, rows) = term_size();
        let m = meminfo();
        let get = |k: &str| m.get(k).copied().unwrap_or(0);
        let mut head: Vec<String> = Vec::new();
        let half = (cols / 2).saturating_sub(2).max(20);

        // Per-core meters (capped), then memory and swap; summary text on the right.
        let cores = busy.len().saturating_sub(1);
        let shown = if self.per_core {
            cores.min((rows / 3).max(1))
        } else {
            0
        };
        for i in 0..shown {
            head.push(meter(
                &format!("{:>3}", i),
                busy[i + 1] / 100.0,
                &format!("{:.1}%", busy[i + 1]),
                half,
            ));
        }
        if cores > shown || shown == 0 {
            head.push(meter(
                "Avg",
                busy[0] / 100.0,
                &format!("{:.1}% of {}", busy[0], cores),
                half,
            ));
        }
        for (label, total, free) in [
            ("Mem", get("MemTotal"), get("MemAvailable")),
            ("Swp", get("SwapTotal"), get("SwapFree")),
        ] {
            let used = total.saturating_sub(free);
            head.push(meter(
                label,
                used as f64 / total.max(1) as f64,
                &format!("{}/{}", human(used * 1024), human(total * 1024)),
                half,
            ));
        }
        let (total, running) = task_counts(all);
        let info = [
            format!("Tasks: {}, {} running", total, running),
            format!("Load average: {}", load_average()),
            format!("Uptime: {}", uptime()),
        ];
        while head.len() < info.len() {
            head.push(" ".repeat(half));
        }

        let mut f = String::from("\x1b[?25l\x1b[H");
        for (i, line) in head.iter().enumerate() {
            f.push_str("\x1b[2K");
            f.push_str(line);
            if let Some(text) = info.get(i) {
                f.push_str(&format!(
                    "\x1b[{}G{}",
                    half + 4,
                    truncate_width(text, cols.saturating_sub(half + 4))
                ));
            }
            f.push_str("\r\n");
        }
        f.push_str("\x1b[2K\r\n");

        let height = rows.saturating_sub(head.len() + 3).max(1);
        let index = list
            .iter()
            .position(|p| p.pid == self.selected)
            .unwrap_or(0);
        if let Some(p) = list.get(index) {
            self.selected = p.pid;
        }
        if index < self.scroll {
            self.scroll = index;
        }
        if index >= self.scroll + height {
            self.scroll = index + 1 - height;
        }
        self.scroll = self.scroll.min(list.len().saturating_sub(height));

        f.push_str("\x1b[30;42m");
        f.push_str(&truncate_pad(HEADER, cols));
        f.push_str(RESET);
        f.push_str("\r\n");
        for r in 0..height {
            f.push_str("\x1b[2K");
            if let Some(p) = list.get(self.scroll + r) {
                let line = truncate_pad(&row(p, get("MemTotal") * 1024), cols);
                if self.scroll + r == index {
                    f.push_str(&format!("\x1b[30;46m{}{}", line, RESET));
                } else if self.tagged.contains(&p.pid) {
                    f.push_str(&format!("\x1b[1;33m{}{}", line, RESET));
                } else {
                    f.push_str(&line);
                }
            }
            f.push_str("\r\n");
        }

        // Bottom line: prompt, message or the function-key bar.
        f.push_str("\x1b[2K");
        let input = |f: &mut String, label: &str, i: &LineInput| {
            let (view, _) = i.view(cols.saturating_sub(label.len() + 3).max(1));
            f.push_str(&format!("{}{}:{} {}_", REV, label, RESET, view));
        };
        match &self.mode {
            Mode::Search(i) => input(&mut f, "Search", i),
            Mode::Filter(i) => input(&mut f, "Filter", i),
            Mode::User(i) => input(&mut f, "User (empty = all)", i),
            Mode::SortMenu(at) => {
                let name = SORTS[*at].1;
                f.push_str(&format!(
                    "{}Sort by:{} ◀ {} ▶   Enter select  Esc cancel",
                    REV, RESET, name
                ));
            }
            Mode::Kill(at, pids) => {
                let who = match pids.as_slice() {
                    [pid] => format!("PID {}", pid),
                    _ => format!("{} tagged processes", pids.len()),
                };
                f.push_str(&format!(
                    "{}Send to {}:{} ◀ {} ▶   Enter send  Esc cancel",
                    REV, who, RESET, SIGNALS[*at].1
                ));
            }
            Mode::Setup(at) => {
                let (name, on) = self.settings()[*at];
                f.push_str(&format!(
                    "{}Setup:{} ◀ {} [{}] ▶   Enter toggle  Esc done",
                    REV,
                    RESET,
                    name,
                    if on { "x" } else { " " }
                ));
            }
            _ if !self.message.is_empty() => {
                f.push_str(&truncate_width(&self.message, cols));
            }
            _ => {
                let keys = [
                    ("F1", "Help"),
                    ("F2", "Setup"),
                    ("F3", "Search"),
                    ("F4", "Filter"),
                    ("F5", "Tree"),
                    ("F6", "SortBy"),
                    ("F7", "Nice-"),
                    ("F8", "Nice+"),
                    ("F9", "Kill"),
                    ("F10", "Quit"),
                ];
                let mut used = 0;
                for (k, label) in keys {
                    let width = k.len() + 6;
                    if used + width > cols {
                        break;
                    }
                    f.push_str(&format!("{}\x1b[30;46m{:<6}{}", k, label, RESET));
                    used += width;
                }
            }
        }
        if matches!(self.mode, Mode::Help) {
            f.push_str("\x1b[H\x1b[2J");
            for line in HELP.lines().take(rows) {
                f.push_str(line);
                f.push_str("\r\n");
            }
        }
        write_out(&f);
        height
    }

    fn renice(&mut self, list: &[Proc], delta: i64) {
        let Some(p) = list.iter().find(|p| p.pid == self.selected) else {
            return;
        };
        let nice = (p.nice + delta).clamp(-20, 19) as i32;
        // SAFETY: setpriority has no memory-safety preconditions.
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, p.pid as u32, nice) };
        self.message = if r == 0 {
            format!("PID {} nice set to {}", p.pid, nice)
        } else {
            format!("renice {}: {}", p.pid, std::io::Error::last_os_error())
        };
    }

    /// Returns false when the program should quit.
    fn key(&mut self, key: Key, list: &[Proc], page: usize) -> bool {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Help => return true,
            Mode::SortMenu(at) => {
                match key {
                    Key::Left | Key::Up => {
                        self.mode = Mode::SortMenu((at + SORTS.len() - 1) % SORTS.len())
                    }
                    Key::Right | Key::Down => self.mode = Mode::SortMenu((at + 1) % SORTS.len()),
                    Key::Enter => self.sort = SORTS[at].0,
                    Key::Esc => {}
                    _ => self.mode = Mode::SortMenu(at),
                }
                return true;
            }
            Mode::Kill(at, pids) => {
                let n = SIGNALS.len();
                match key {
                    Key::Left | Key::Up => self.mode = Mode::Kill((at + n - 1) % n, pids),
                    Key::Right | Key::Down => self.mode = Mode::Kill((at + 1) % n, pids),
                    Key::Enter => {
                        let mut failed = None;
                        for &pid in &pids {
                            // SAFETY: kill has no memory-safety preconditions; pid > 1 was checked.
                            if unsafe { libc::kill(pid, SIGNALS[at].0) } != 0 {
                                failed = Some((pid, std::io::Error::last_os_error()));
                            }
                        }
                        self.message = match failed {
                            Some((pid, e)) => format!("kill {}: {}", pid, e),
                            None => format!("Sent {} to {} process(es)", SIGNALS[at].1, pids.len()),
                        };
                        self.tagged.clear();
                    }
                    Key::Esc => {}
                    _ => self.mode = Mode::Kill(at, pids),
                }
                return true;
            }
            Mode::Setup(at) => {
                let n = self.settings().len();
                match key {
                    Key::Left | Key::Up => self.mode = Mode::Setup((at + n - 1) % n),
                    Key::Right | Key::Down => self.mode = Mode::Setup((at + 1) % n),
                    Key::Enter | Key::Char(' ') => {
                        match at {
                            0 => self.tree = !self.tree,
                            1 => self.kernel = !self.kernel,
                            2 => self.per_core = !self.per_core,
                            _ => self.full_command = !self.full_command,
                        }
                        self.mode = Mode::Setup(at);
                    }
                    Key::Esc | Key::F(2 | 10) => {}
                    _ => self.mode = Mode::Setup(at),
                }
                return true;
            }
            Mode::Search(mut i) => {
                match key {
                    Key::Enter => {}
                    Key::Esc => {}
                    k => {
                        i.handle(k);
                        self.search = i.text();
                        self.find(list, false);
                        self.mode = Mode::Search(i);
                    }
                }
                return true;
            }
            Mode::Filter(mut i) => {
                match key {
                    Key::Enter => {}
                    Key::Esc => self.filter.clear(),
                    k => {
                        i.handle(k);
                        self.filter = i.text();
                        self.mode = Mode::Filter(i);
                    }
                }
                return true;
            }
            Mode::User(mut i) => {
                match key {
                    Key::Enter => self.user = i.text(),
                    Key::Esc => {}
                    k => {
                        i.handle(k);
                        self.mode = Mode::User(i);
                    }
                }
                return true;
            }
            Mode::Normal => {}
        }

        self.message.clear();
        let at = list
            .iter()
            .position(|p| p.pid == self.selected)
            .unwrap_or(0);
        let mut select = |i: usize| {
            if let Some(p) = list.get(i.min(list.len().saturating_sub(1))) {
                self.selected = p.pid;
            }
        };
        match key {
            Key::Up => select(at.saturating_sub(1)),
            Key::Down => select(at + 1),
            Key::PageUp => select(at.saturating_sub(page)),
            Key::PageDown => select(at + page),
            Key::Home => select(0),
            Key::End => select(usize::MAX),
            Key::Char('q') | Key::F(10) | Key::Ctrl('c') | Key::Esc => return false,
            Key::F(1) | Key::Char('h' | '?') => self.mode = Mode::Help,
            Key::F(3) | Key::Char('/') => self.mode = Mode::Search(LineInput::new("")),
            Key::Char('n') => self.find(list, true),
            Key::F(4) | Key::Char('\\') => self.mode = Mode::Filter(LineInput::new(&self.filter)),
            Key::F(5) | Key::Char('t') => self.tree = !self.tree,
            Key::F(6) | Key::Char('<' | '>') => self.mode = Mode::SortMenu(0),
            Key::Char('P') => self.sort = Sort::Cpu,
            Key::Char('M') => self.sort = Sort::Res,
            Key::Char('T') => self.sort = Sort::Time,
            Key::Char('N') => self.sort = Sort::Pid,
            Key::Char('I') => self.invert = !self.invert,
            Key::Char('K') => self.kernel = !self.kernel,
            Key::Char('u') => self.mode = Mode::User(LineInput::new(&self.user)),
            Key::F(7) | Key::Char(']') => self.renice(list, -1),
            Key::F(8) | Key::Char('[') => self.renice(list, 1),
            Key::F(2) | Key::Char('S') => self.mode = Mode::Setup(0),
            Key::Char(' ') => {
                if !self.tagged.remove(&self.selected) {
                    self.tagged.insert(self.selected);
                }
                if let Some(p) = list.get(at + 1) {
                    self.selected = p.pid;
                }
            }
            Key::Char('U') => self.tagged.clear(),
            Key::F(9) | Key::Char('k') => {
                // Tagged processes that are still listed, otherwise the selected one.
                let mut pids: Vec<i32> = list
                    .iter()
                    .map(|p| p.pid)
                    .filter(|p| self.tagged.contains(p))
                    .collect();
                if pids.is_empty() {
                    pids.extend(list.get(at).map(|p| p.pid));
                }
                pids.retain(|&p| p > 1);
                if pids.is_empty() {
                    self.message = "Refusing to signal PID 1 (/init)".into();
                } else {
                    self.mode = Mode::Kill(0, pids);
                }
            }
            _ => {}
        }
        true
    }
}

fn interactive(delay: Duration) -> i32 {
    if !is_tty_stdin() {
        eprintln!("top: standard input is not a TTY (use top -b)");
        return 1;
    }
    let Ok(_raw) = RawModeGuard::acquire() else {
        eprintln!("top: failed to enter raw terminal mode");
        return 1;
    };
    let _alt = AltScreenGuard::enter();
    let mut ui = Ui {
        sort: Sort::Cpu,
        invert: false,
        tree: false,
        kernel: true,
        filter: String::new(),
        search: String::new(),
        user: String::new(),
        selected: 0,
        scroll: 0,
        tagged: HashSet::new(),
        per_core: true,
        full_command: true,
        message: String::new(),
        mode: Mode::Normal,
    };
    let mut sampler = Sampler::new();
    let mut all = sampler.sample();
    let mut taken = Instant::now();
    // The list is only re-sorted on refresh or on a key, never between draw and keypress.
    loop {
        let list = ui.visible(&all);
        let page = ui.draw(&list, &all, &sampler.busy);
        let wait = delay.saturating_sub(taken.elapsed()).as_millis() as i32;
        let key = read_key_timeout(wait.max(0));
        if term::eof() {
            return 0;
        }
        match key {
            Some(Key::Char('r')) if matches!(ui.mode, Mode::Normal) => {
                all = sampler.sample();
                taken = Instant::now();
            }
            Some(k) => {
                if !ui.key(k, &list, page) {
                    return 0;
                }
            }
            None => {}
        }
        if taken.elapsed() >= delay {
            all = sampler.sample();
            taken = Instant::now();
        }
    }
}

/// `top [-b] [-n COUNT] [-d SECONDS]`
pub fn run_top_args(args: &[&str]) -> i32 {
    let (mut b, mut n, mut delay) = (false, 0usize, 1.5f64);
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        match a {
            "-b" => b = true,
            "-n" | "-d" => {
                let v = it.next().and_then(|v| v.parse::<f64>().ok());
                match v.filter(|v| (0.1..1e6).contains(v)) {
                    Some(v) if a == "-n" => n = v as usize,
                    Some(v) => delay = v,
                    None => {
                        eprintln!("top: invalid value for {}", a);
                        return 1;
                    }
                }
            }
            _ => {
                eprintln!("usage: top [-b] [-n COUNT] [-d SECONDS]");
                return 1;
            }
        }
    }
    let delay = Duration::from_secs_f64(delay);
    if b {
        batch(n.max(1), delay)
    } else {
        interactive(delay)
    }
}
