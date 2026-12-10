//! System logs: what the services, the kernel, WiFi, updates and SSH wrote down, with a
//! search and a "follow" mode that keeps showing the newest lines as they arrive.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const LOG_DIR: &str = "/var/log";
const SERVICES_DIR: &str = "/etc/services";
/// Logs can grow large; only their end is interesting and only that much is read.
const LIMIT: u64 = 2 << 20;
const LIST_W: i32 = 210;
const ITEM_H: i32 = 26;
const BAR_H: i32 = 40;
const STATUS_H: i32 = 24;
const NO_RIGHTS: &str = "needs administrator rights";
/// Words that mean something went wrong, in lower case.
const TROUBLE: [&str; 5] = ["fail", "error", "denied", "not reachable", "does not answer"];
/// The logs everybody knows, by file name without `.log`, with the names people use.
const KNOWN: [(&str, &str); 6] = [
    ("wifi", "WiFi"),
    ("update", "Updates"),
    ("kernel", "Kernel"),
    ("kernel.prev", "Kernel (previous boot)"),
    ("sshd", "SSH logins"),
    ("svcd", "Services"),
];

#[derive(Clone, Debug, PartialEq)]
enum Source {
    File(PathBuf),
    /// The kernel's ring buffer as it is now, read with klogctl.
    KernelNow,
    /// The last run of each timed service, from /var/log/timers/*.last.
    Timers(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    label: String,
    /// The short name `desk logs NAME` picks it by.
    name: String,
    source: Source,
}

/// The name shown for a log file, by its name without `.log`.
fn friendly_name(stem: &str) -> String {
    KNOWN.iter().find(|k| k.0 == stem).map_or_else(|| stem.to_string(), |k| k.1.to_string())
}

/// Everything worth showing: the well-known logs first, in a fixed order, then each
/// service's log, then any other log lying around, then the timer history.
fn discover(log_dir: &Path, services_dir: &Path) -> Vec<Entry> {
    let file = |stem: &str| Entry { label: friendly_name(stem), name: stem.to_string(), source: Source::File(log_dir.join(format!("{}.log", stem))) };
    let mut out = Vec::new();
    for (stem, _) in KNOWN {
        if log_dir.join(format!("{}.log", stem)).exists() {
            out.push(file(stem));
        }
        // The live kernel buffer sits next to the saved copy, so both are easy to compare.
        if stem == "kernel" {
            out.push(Entry { label: "Kernel (now)".into(), name: "kernel-now".into(), source: Source::KernelNow });
        }
    }
    let names = |dir: &Path, suffix: &str| -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_string_lossy().strip_suffix(suffix).map(String::from)).collect();
        v.sort();
        v
    };
    let mut services: Vec<String> = names(services_dir, ".conf").into_iter().filter(|s| log_dir.join(format!("{}.log", s)).exists()).collect();
    // Logs no service claims any more (or written by something else) are still worth reading.
    for stem in names(log_dir, ".log") {
        if !services.contains(&stem) && !KNOWN.iter().any(|k| k.0 == stem) {
            services.push(stem);
        }
    }
    for s in services {
        if !KNOWN.iter().any(|k| k.0 == s) {
            out.push(file(&s));
        }
    }
    let timers = log_dir.join("timers");
    if timers.is_dir() {
        out.push(Entry { label: "Timers".into(), name: "timers".into(), source: Source::Timers(timers) });
    }
    out
}

/// The last `limit` bytes of a file, and whether anything before them was left out.
/// A line cut in half at the start is dropped, so every line shown is whole.
fn read_tail(path: &Path, limit: u64) -> io::Result<(Vec<u8>, bool)> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let cut = len > limit;
    // One byte more than wanted, to see whether the cut falls right after a line's end.
    let from = if cut { len - limit - 1 } else { 0 };
    f.seek(SeekFrom::Start(from))?;
    let mut data = Vec::with_capacity((len - from) as usize);
    f.take(len - from).read_to_end(&mut data)?;
    if cut {
        let start = data.iter().position(|&b| b == b'\n').map_or(data.len(), |i| i + 1);
        data.drain(..start);
    }
    Ok((data, cut))
}

/// Text as lines to draw: tabs become spaces and an empty last line is not kept.
fn to_lines(data: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(data);
    let mut lines: Vec<String> = text.split('\n').map(|l| l.trim_end_matches('\r').replace('\t', "    ")).collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// The kernel puts its priority in front, like "<6>"; people do not need it.
fn strip_level(line: &str) -> &str {
    line.strip_prefix('<').and_then(|r| r.split_once('>')).filter(|(n, _)| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit())).map_or(line, |(_, rest)| rest)
}

/// What to say instead of the text when a log cannot be opened.
fn problem(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => NO_RIGHTS.into(),
        io::ErrorKind::NotFound => "nothing written yet".into(),
        _ => e.to_string(),
    }
}

/// The numbers of the lines that contain `query`, whatever the case; all of them for an empty query.
fn filter(lines: &[String], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    (0..lines.len()).filter(|&i| query.is_empty() || lines[i].to_lowercase().contains(&query)).collect()
}

/// Boot markers stand out in the accent colour, trouble in red, the rest is plain.
fn colour(line: &str) -> u32 {
    let t = line.trim();
    if t.starts_with("----- boot") && t.ends_with("-----") {
        return ui::ACCENT;
    }
    let lower = line.to_lowercase();
    if TROUBLE.iter().any(|w| lower.contains(w)) {
        ui::WARN
    } else {
        ui::TEXT
    }
}

/// A timer's `.last` file: "<unix seconds> <result text>".
fn parse_last(text: &str) -> Option<(i64, String)> {
    let text = text.trim();
    let (t, rest) = text.split_once(' ').unwrap_or((text, ""));
    Some((t.parse().ok()?, rest.trim().to_string()))
}

/// Seconds since 1970 as local "YYYY-MM-DD HH:MM", `offset` seconds from UTC.
fn show_time(t: i64, offset: i64) -> String {
    let s = t + offset;
    let (days, secs) = (s.div_euclid(86400), s.rem_euclid(86400));
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{}-{:02}-{:02} {:02}:{:02}", y, m, d, secs / 3600, secs / 60 % 60)
}

/// The local zone's offset as `date` reports it ("+0700"), which knows the configured zone.
fn zone_offset() -> i64 {
    let out = Command::new("/bin/date").arg("+%z").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let sign = if out.starts_with('-') { -1 } else { 1 };
    let digits = out.trim_start_matches(['+', '-']);
    match (digits.get(..2).and_then(|h| h.parse::<i64>().ok()), digits.get(2..4).and_then(|m| m.parse::<i64>().ok())) {
        (Some(h), Some(m)) if digits.len() == 4 => sign * (h * 3600 + m * 60),
        _ => 0,
    }
}

/// The timer history as a small table: timer, last run, result. Newest run at the bottom.
fn timer_table(runs: &[(String, i64, String)], offset: i64) -> Vec<String> {
    let mut runs: Vec<&(String, i64, String)> = runs.iter().collect();
    runs.sort_by_key(|r| (r.1, r.0.clone()));
    let width = runs.iter().map(|r| r.0.chars().count()).max().unwrap_or(0).max(5);
    let mut out = vec![format!("{:<width$}  {:<16}  RESULT", "TIMER", "LAST RUN")];
    out.extend(runs.iter().map(|(name, t, result)| format!("{:<width$}  {:<16}  {}", name, show_time(*t, offset), result)));
    out
}

fn read_timers(dir: &Path) -> io::Result<Vec<String>> {
    let mut runs = Vec::new();
    for e in fs::read_dir(dir)?.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".last") else { continue };
        match fs::read_to_string(e.path()) {
            Ok(text) => {
                if let Some((t, result)) = parse_last(&text) {
                    runs.push((name.to_string(), t, result));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => runs.push((name.to_string(), 0, NO_RIGHTS.into())),
            Err(_) => {}
        }
    }
    if runs.is_empty() {
        return Ok(vec!["no timer has run yet".into()]);
    }
    Ok(timer_table(&runs, zone_offset()))
}

/// The kernel's messages as they are now. Usually only root may read them.
fn kernel_now() -> Result<Vec<u8>, String> {
    // SAFETY: SYSLOG_ACTION_SIZE_BUFFER (10) only returns a number.
    let size = unsafe { libc::klogctl(10, std::ptr::null_mut(), 0) };
    let mut buf = vec![0u8; if size > 0 { size as usize } else { 1 << 20 }];
    // SAFETY: SYSLOG_ACTION_READ_ALL (3) fills at most the given length.
    let n = unsafe { libc::klogctl(3, buf.as_mut_ptr().cast(), buf.len() as i32) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return Err(if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)) {
            format!("{} (the kernel shows its messages only to root here)", NO_RIGHTS)
        } else {
            e.to_string()
        });
    }
    buf.truncate(n as usize);
    Ok(buf)
}

pub struct Logs {
    w: i32,
    h: i32,
    entries: Vec<Entry>,
    selected: usize,
    list_top: usize,
    lines: Vec<String>,
    /// The lines that match the search, by number.
    shown: Vec<usize>,
    /// First row on screen, counted in `shown`.
    top: usize,
    /// Said instead of the text, when it cannot be read.
    problem: Option<String>,
    cut: bool,
    search: String,
    searching: bool,
    follow: bool,
    read_at: Instant,
    /// Size and change time at the last read, so an unchanged file is not read again.
    seen: Option<(u64, Option<SystemTime>)>,
    pointer: (i32, i32),
}

impl Logs {
    pub fn new(name: Option<&str>) -> Logs {
        let entries = discover(Path::new(LOG_DIR), Path::new(SERVICES_DIR));
        let selected = name.and_then(|n| entries.iter().position(|e| e.name == n || e.label.eq_ignore_ascii_case(n))).unwrap_or(0);
        let mut l = Logs {
            w: 900,
            h: 600,
            entries,
            selected,
            list_top: 0,
            lines: Vec::new(),
            shown: Vec::new(),
            top: 0,
            problem: None,
            cut: false,
            search: String::new(),
            searching: false,
            follow: false,
            read_at: Instant::now(),
            seen: None,
            pointer: (0, 0),
        };
        l.load();
        l
    }

    fn rows(&self) -> usize {
        ((self.h - BAR_H - STATUS_H - 8) / GLYPH_H).max(1) as usize
    }

    fn cols(&self) -> usize {
        ((self.w - LIST_W - 24) / glyph_w()).max(1) as usize
    }

    fn list_rows(&self) -> usize {
        ((self.h - 16) / ITEM_H).max(1) as usize
    }

    fn max_top(&self) -> usize {
        self.shown.len().saturating_sub(self.rows())
    }

    fn jump_to_end(&mut self) {
        self.top = self.max_top();
    }

    /// Opens the selected log, at its end.
    fn load(&mut self) {
        self.seen = None;
        self.reread();
        self.jump_to_end();
    }

    /// Reads the selected log again; returns whether anything changed.
    fn reread(&mut self) -> bool {
        self.read_at = Instant::now();
        let Some(entry) = self.entries.get(self.selected) else {
            self.problem = Some("no logs found in /var/log".into());
            return true;
        };
        let (lines, cut) = match &entry.source {
            Source::File(path) => {
                let seen = fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
                if seen.is_some() && seen == self.seen {
                    return false;
                }
                self.seen = seen;
                match read_tail(path, LIMIT) {
                    Ok((data, cut)) => {
                        let mut lines = to_lines(&data);
                        if entry.name.starts_with("kernel") {
                            lines = lines.iter().map(|l| strip_level(l).to_string()).collect();
                        }
                        (Ok(lines), cut)
                    }
                    Err(e) => (Err(problem(&e)), false),
                }
            }
            Source::KernelNow => (kernel_now().map(|d| to_lines(&d).iter().map(|l| strip_level(l).to_string()).collect()), false),
            Source::Timers(dir) => (read_timers(dir).map_err(|e| problem(&e)), false),
        };
        let changed = match lines {
            Ok(lines) => {
                let changed = lines != self.lines || self.problem.is_some();
                (self.lines, self.problem) = (lines, None);
                changed
            }
            Err(p) => {
                let changed = self.problem.as_ref() != Some(&p);
                (self.lines, self.problem) = (Vec::new(), Some(p));
                changed
            }
        };
        self.cut = cut;
        self.shown = filter(&self.lines, &self.search);
        self.top = self.top.min(self.max_top());
        changed
    }

    fn pick(&mut self, i: usize) {
        if i < self.entries.len() && i != self.selected {
            self.selected = i;
            self.load();
        }
    }

    fn searched(&mut self) {
        self.shown = filter(&self.lines, &self.search);
        self.jump_to_end();
    }

    fn scroll_by(&mut self, rows: i64) {
        self.top = (self.top as i64 + rows).clamp(0, self.max_top() as i64) as usize;
        // Looking back up means the newest lines are not wanted on screen right now.
        if self.top < self.max_top() {
            self.follow = false;
        }
    }

    fn search_rect(&self) -> Rect {
        Rect { x: LIST_W + 8, y: 8, w: 260, h: 24 }
    }

    fn follow_rect(&self) -> Rect {
        let w = 8 * glyph_w() + 18;
        Rect { x: self.w - w - 8, y: 8, w, h: 24 }
    }
}

impl App for Logs {
    fn size(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        let at_end = self.top >= self.max_top();
        (self.w, self.h) = (w.max(LIST_W + 200), h.max(BAR_H + STATUS_H + 4 * GLYPH_H));
        if at_end || self.follow {
            self.jump_to_end();
        }
        self.top = self.top.min(self.max_top());
    }

    fn title(&self) -> String {
        match self.entries.get(self.selected) {
            Some(e) => format!("{} - System logs", e.label),
            None => "System logs".into(),
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::BACK);
        // The list of logs.
        c.fill(0, 0, LIST_W, c.h, ui::BAR);
        let room = ((LIST_W - 24) / glyph_w()) as usize;
        for (row, e) in self.entries.iter().enumerate().skip(self.list_top).take(self.list_rows()) {
            let y = 8 + (row - self.list_top) as i32 * ITEM_H;
            if row == self.selected {
                c.round(6, y, LIST_W - 12, ITEM_H - 2, 4, ui::SELECT);
            }
            c.text(14, y + (ITEM_H - 2 - GLYPH_H) / 2, &ui::clip(&e.label, room), ui::TEXT);
        }
        // Search field, match count and the follow switch.
        let s = self.search_rect();
        c.fill(s.x, s.y, s.w, s.h, ui::FIELD);
        if self.searching {
            c.fill(s.x, s.y + s.h - 2, s.w, 2, ui::ACCENT);
        }
        let field_room = ((s.w - 12) / glyph_w()) as usize;
        if self.search.is_empty() && !self.searching {
            c.text(s.x + 6, s.y + 4, "Search (Ctrl+F)", ui::DIM);
        } else {
            let typed = format!("{}{}", self.search, if self.searching { "_" } else { "" });
            // The end of what was typed is what matters while typing.
            let skip = typed.chars().count().saturating_sub(field_room);
            c.text(s.x + 6, s.y + 4, &typed.chars().skip(skip).collect::<String>(), ui::TEXT);
        }
        if !self.search.is_empty() {
            let count = format!("{} of {} lines", self.shown.len(), self.lines.len());
            c.text(s.x + s.w + 10, s.y + 4, &count, if self.shown.is_empty() { ui::NOTE } else { ui::DIM });
        }
        let f = self.follow_rect();
        ui::button(c, f, "Follow", if self.follow { ui::ACCENT } else { ui::BUTTON });
        // The text itself.
        let (x0, y0) = (LIST_W + 8, BAR_H);
        let text_h = self.h - BAR_H - STATUS_H - 4;
        c.fill(LIST_W, y0, self.w - LIST_W, text_h, ui::FIELD);
        if let Some(p) = &self.problem {
            c.text(x0 + 4, y0 + 8, &ui::clip(p, self.cols()), ui::NOTE);
        } else if self.lines.is_empty() {
            c.text(x0 + 4, y0 + 8, "this log is empty", ui::DIM);
        } else if self.shown.is_empty() {
            c.text(x0 + 4, y0 + 8, "no line matches the search", ui::DIM);
        }
        let cols = self.cols();
        for (row, &i) in self.shown.iter().skip(self.top).take(self.rows()).enumerate() {
            let line = &self.lines[i];
            let clean: String = line.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
            c.text(x0 + 4, y0 + 4 + row as i32 * GLYPH_H, &ui::clip(&clean, cols), colour(line));
        }
        // Where in the log we are, as a thin bar on the right.
        let total = self.shown.len();
        if total > self.rows() {
            let track = text_h - 8;
            let size = (track as i64 * self.rows() as i64 / total as i64).max(12) as i32;
            let at = ((track - size) as i64 * self.top as i64 / self.max_top().max(1) as i64) as i32;
            c.round(self.w - 8, y0 + 4 + at, 4, size, 2, ui::BUTTON);
        }
        // Status line.
        let y = self.h - STATUS_H;
        c.fill(LIST_W, y, self.w - LIST_W, STATUS_H, ui::BAR);
        let place = match self.entries.get(self.selected).map(|e| &e.source) {
            Some(Source::File(p)) => p.display().to_string(),
            Some(Source::KernelNow) => "the kernel's messages now".into(),
            Some(Source::Timers(p)) => p.display().to_string(),
            None => String::new(),
        };
        let mut status = format!("{}   {} lines", place, self.lines.len());
        if self.cut {
            status.push_str(" (the last 2 MB)");
        }
        if self.follow {
            status.push_str("   following");
        }
        c.text(x0 + 4, y + 4, &ui::clip(&status, cols), ui::DIM);
    }

    fn key(&mut self, p: Press) {
        let ctrl = p.mods & 4 != 0;
        let page = self.rows() as i64 - 1;
        match p.code {
            // Ctrl+F: the search field.
            33 if ctrl => self.searching = true,
            // Esc: no search any more.
            1 => {
                self.searching = false;
                if !self.search.is_empty() {
                    self.search.clear();
                    self.searched();
                }
            }
            104 => self.scroll_by(-page),
            109 => self.scroll_by(page),
            103 => self.scroll_by(-1),
            108 => self.scroll_by(1),
            102 if !self.searching || ctrl => self.scroll_by(-(self.top as i64)),
            107 if !self.searching || ctrl => self.jump_to_end(),
            // Enter leaves the field and keeps the search.
            28 | 96 => self.searching = false,
            _ if self.searching => match bytes_for(p.code, p.mods, p.locked, false)[..] {
                [0x7f] => {
                    self.search.pop();
                    self.searched();
                }
                [b] if (32..127).contains(&b) && !ctrl && self.search.len() < 100 => {
                    self.search.push(b as char);
                    self.searched();
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if x < LIST_W {
            if y >= 8 {
                self.pick(self.list_top + ((y - 8) / ITEM_H) as usize);
            }
            return;
        }
        if self.search_rect().has(x, y) {
            self.searching = true;
        } else if self.follow_rect().has(x, y) {
            self.follow = !self.follow;
            if self.follow {
                self.reread();
                self.jump_to_end();
            }
        } else {
            self.searching = false;
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        self.pointer = (x, y);
    }

    fn scroll(&mut self, steps: i32) {
        if self.pointer.0 < LIST_W {
            let most = self.entries.len().saturating_sub(self.list_rows());
            self.list_top = (self.list_top as i64 + steps as i64).clamp(0, most as i64) as usize;
        } else {
            self.scroll_by(steps as i64 * 3);
        }
    }

    fn tick(&self) -> Option<Duration> {
        self.follow.then_some(Duration::from_secs(1))
    }

    fn ready(&mut self) -> bool {
        if !self.follow || self.read_at.elapsed() < Duration::from_millis(950) {
            return false;
        }
        let changed = self.reread();
        self.jump_to_end();
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("desk-logs-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tail_reading() {
        let dir = temp("tail");
        let path = dir.join("a.log");
        fs::write(&path, "first line\nsecond line\nthird\n").unwrap();
        // Everything fits.
        let (data, cut) = read_tail(&path, 1000).unwrap();
        assert_eq!((data.as_slice(), cut), (&b"first line\nsecond line\nthird\n"[..], false));
        // Only the end fits: the half line at the start is dropped.
        let (data, cut) = read_tail(&path, 15).unwrap();
        assert_eq!((data.as_slice(), cut), (&b"third\n"[..], true));
        // A cut right at a line start keeps that whole line.
        let (data, _) = read_tail(&path, 18).unwrap();
        assert_eq!(data, b"second line\nthird\n");
        let (data, _) = read_tail(&path, 17).unwrap();
        assert_eq!(data, b"third\n");
        assert_eq!(to_lines(b"a\tb\r\nc\n"), vec!["a    b".to_string(), "c".to_string()]);
        assert_eq!(to_lines(b"no newline"), vec!["no newline".to_string()]);
        assert!(to_lines(b"").is_empty());
        assert_eq!(problem(&read_tail(&dir.join("none.log"), 10).unwrap_err()), "nothing written yet");
        assert_eq!(problem(&io::Error::from(io::ErrorKind::PermissionDenied)), NO_RIGHTS);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_filtering() {
        let lines: Vec<String> = ["Link UP", "dhcp: got 10.0.0.2", "link down", "ERROR: link"].iter().map(|s| s.to_string()).collect();
        assert_eq!(filter(&lines, ""), vec![0, 1, 2, 3]);
        assert_eq!(filter(&lines, "LINK"), vec![0, 2, 3]);
        assert_eq!(filter(&lines, "link d"), vec![2]);
        assert!(filter(&lines, "nothing").is_empty());
    }

    #[test]
    fn line_colours() {
        assert_eq!(colour("wpa: authentication FAILED"), ui::WARN);
        assert_eq!(colour("svcd: error starting x"), ui::WARN);
        assert_eq!(colour("sshd: password denied for root"), ui::WARN);
        assert_eq!(colour("router 192.168.1.1 not reachable"), ui::WARN);
        assert_eq!(colour("the server does not answer"), ui::WARN);
        assert_eq!(colour("----- boot 2026-12-10 08:00:00 UTC (7.0.0) -----"), ui::ACCENT);
        assert_eq!(colour("connected to home"), ui::TEXT);
        assert_eq!(strip_level("<6>[    0.1] Linux"), "[    0.1] Linux");
        assert_eq!(strip_level("<abc> stays"), "<abc> stays");
        assert_eq!(strip_level("plain"), "plain");
    }

    #[test]
    fn names_and_discovery() {
        assert_eq!(friendly_name("wifi"), "WiFi");
        assert_eq!(friendly_name("kernel.prev"), "Kernel (previous boot)");
        assert_eq!(friendly_name("sshd"), "SSH logins");
        assert_eq!(friendly_name("svcd"), "Services");
        assert_eq!(friendly_name("nginx"), "nginx");
        let dir = temp("discover");
        let (logs, services) = (dir.join("log"), dir.join("services"));
        fs::create_dir_all(logs.join("timers")).unwrap();
        fs::create_dir_all(&services).unwrap();
        for f in ["svcd.log", "wifi.log", "kernel.log", "web.log", "old.log", "sshd.log"] {
            fs::write(logs.join(f), "x\n").unwrap();
        }
        for f in ["web.conf", "quiet.conf"] {
            fs::write(services.join(f), "").unwrap();
        }
        let labels: Vec<String> = discover(&logs, &services).into_iter().map(|e| e.label).collect();
        assert_eq!(labels, ["WiFi", "Kernel", "Kernel (now)", "SSH logins", "Services", "web", "old", "Timers"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn timer_history() {
        assert_eq!(parse_last("1700000000 exit 0\n"), Some((1700000000, "exit 0".into())));
        assert_eq!(parse_last("1700000000"), Some((1700000000, String::new())));
        assert_eq!(parse_last("soon failed"), None);
        assert_eq!(show_time(0, 0), "1970-01-01 00:00");
        assert_eq!(show_time(1700000000, 7 * 3600), "2023-11-15 05:13");
        let table = timer_table(&[("backup".into(), 1700000000, "exit 1 (failed)".into()), ("tidy".into(), 0, "ok".into())], 0);
        assert_eq!(table[0], "TIMER   LAST RUN          RESULT");
        assert_eq!(table[1], "tidy    1970-01-01 00:00  ok");
        assert_eq!(table[2], "backup  2023-11-14 22:13  exit 1 (failed)");
        assert_eq!(colour(&table[2]), ui::WARN);
    }
}
