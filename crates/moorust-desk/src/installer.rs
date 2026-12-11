//! "Install MooRust": the guided installer of the live session. It picks the disk (with
//! clear words about erasing it), asks for the computer's name and the first account, offers
//! the WiFi, and then runs `moorust install DISK --yes ...`, the same installer as on the
//! text console, which does the work. Nothing is written before the last page.

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use crate::admin;
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::disks::{self, Disk};
use crate::ipc;
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 640;
const H: i32 = 460;
const PAGES: [&str; 5] = ["Disk", "Computer", "WiFi", "Confirm", "Install"];

const HOST: usize = 0;
const USER: usize = 1;
const PASS: usize = 2;
const PASS2: usize = 3;
const CONFIRM: usize = 4;

/// A disk that could be installed on, or the reason it cannot be.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub model: String,
    pub bytes: u64,
    pub removable: bool,
    /// What is on it now, one line per partition.
    pub contents: Vec<String>,
    pub blocked: Option<String>,
}

/// The ISO 9660 signature at 32769: the disk the live system itself was started from.
fn is_install_media(device: &str) -> bool {
    let read = || -> std::io::Result<[u8; 5]> {
        let mut f = fs::File::open(device)?;
        f.seek(SeekFrom::Start(32769))?;
        let mut b = [0u8; 5];
        f.read_exact(&mut b)?;
        Ok(b)
    };
    read().is_ok_and(|b| &b == b"CD001")
}

pub fn candidate(d: &Disk, media: bool) -> Candidate {
    let contents: Vec<String> = d
        .parts
        .iter()
        .map(|p| {
            let what = [p.label.as_str(), p.fs.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ");
            format!("{} {}{}", p.name, disks::human(p.bytes), if what.is_empty() { String::new() } else { format!(" ({})", what) })
        })
        .collect();
    let blocked = if media {
        Some("the installation media: the system is being read from it".to_string())
    } else if d.parts.iter().any(|p| !p.mounted_at.is_empty()) {
        Some("in use (mounted): eject it in Disks first".to_string())
    } else if d.bytes < 4_000_000_000 {
        Some("too small (4 GB at least)".to_string())
    } else {
        None
    };
    Candidate { name: d.name.clone(), model: d.model.clone(), bytes: d.bytes, removable: d.removable, contents, blocked }
}

fn scan() -> Vec<Candidate> {
    disks::scan()
        .iter()
        .map(|d| {
            let dev = format!("/dev/{}", d.name);
            let media = is_install_media(&dev) || d.parts.iter().any(|p| is_install_media(&format!("/dev/{}", p.name)));
            candidate(d, media)
        })
        .collect()
}

/// The answers of the second page, checked as the installer will.
pub fn check_answers(host: &str, user: &str, pass: &str, again: &str) -> Result<(), String> {
    let name_ok = !host.is_empty() && host.len() <= 32 && !host.starts_with('-') && !host.ends_with('-') && host.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !name_ok {
        return Err("computer name: small letters, digits and -, at most 32".into());
    }
    if !moorust_users::valid_name(user) || user == "root" {
        return Err("user name: small letters, digits, _ and -, starting with a letter".into());
    }
    if pass.chars().count() < moorust_users::MIN_PASSWORD {
        return Err(format!("the password needs {} characters or more", moorust_users::MIN_PASSWORD));
    }
    if pass != again {
        return Err("the two passwords are not the same".into());
    }
    Ok(())
}

/// What `moorust install` is run with (the password goes through its standard input).
pub fn install_args(device: &str, host: &str, user: &str) -> Vec<String> {
    ["install", device, "--yes", "--hostname", host, "--user", user, "--password-stdin"].iter().map(|s| s.to_string()).collect()
}

/// A progress line of `moorust install`: how far along, in percent, and what to show.
pub fn step(line: &str) -> Option<(u32, String)> {
    let text = line.trim().strip_prefix("[install] ")?;
    let percent = match text {
        t if t.starts_with("partitioning") => 10,
        t if t.starts_with("boot partition") => 35,
        t if t.starts_with("data partition") => 60,
        t if t.starts_with("account") => 90,
        t if t.starts_with("done") => 100,
        _ => return None,
    };
    Some((percent, text.to_string()))
}

enum News {
    Line(String),
    Finished(Result<(), String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Run {
    Idle,
    Running,
    Done,
    Failed,
}

#[derive(Clone, PartialEq)]
enum Do {
    Pick(usize),
    Rescan,
    Next,
    Back,
    Network,
    Erase,
    Restart,
}

enum Widget {
    Text(String, u32),
    Button(String, Do, u32),
    Field(usize, bool),
}

pub struct Installer {
    page: usize,
    disks: Vec<Candidate>,
    chosen: Option<usize>,
    fields: [String; 5],
    focus: Option<usize>,
    message: String,
    log: Vec<String>,
    percent: u32,
    run: Run,
    news: Option<Receiver<News>>,
    armed: bool,
    wifi: String,
    live: bool,
}

/// Only a system that runs from the install media (no `moorust.slot=`) is installed from.
pub fn live() -> bool {
    !fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|w| w.starts_with("moorust.slot="))
}

fn wifi_status() -> String {
    Command::new("/bin/wifi").arg("status").stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

impl Installer {
    pub fn new() -> Installer {
        let live = live();
        Installer {
            page: 0,
            disks: if live { scan() } else { Vec::new() },
            chosen: None,
            fields: [fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_default(), String::new(), String::new(), String::new(), String::new()],
            focus: None,
            message: String::new(),
            log: Vec::new(),
            percent: 0,
            run: Run::Idle,
            news: None,
            armed: false,
            wifi: String::new(),
            live,
        }
    }

    fn disk(&self) -> Option<&Candidate> {
        self.chosen.and_then(|i| self.disks.get(i))
    }

    fn widgets(&self) -> Vec<(Rect, Widget)> {
        let mut out = Vec::new();
        let width = W - 32;
        let text = |out: &mut Vec<(Rect, Widget)>, y: i32, t: &str, colour: u32| out.push((Rect { x: 16, y, w: width, h: GLYPH_H }, Widget::Text(t.into(), colour)));
        let field = |out: &mut Vec<(Rect, Widget)>, y: i32, label: &str, i: usize, secret: bool| {
            out.push((Rect { x: 16, y: y + 4, w: 170, h: GLYPH_H }, Widget::Text(label.into(), ui::TEXT)));
            out.push((Rect { x: 190, y, w: 300, h: 24 }, Widget::Field(i, secret)));
        };
        if !self.live {
            text(&mut out, 60, "This system is already installed on a disk.", ui::TEXT);
            text(&mut out, 84, "The installer runs from the installation media only.", ui::DIM);
            return out;
        }
        if !admin::am_root() {
            text(&mut out, 60, "The installer needs the administrator (root) session.", ui::WARN);
            text(&mut out, 84, "Log in as root in the live system and open it again.", ui::DIM);
            return out;
        }
        let nav_y = H - 64;
        match self.page {
            0 => {
                text(&mut out, 16, "Where should MooRust be installed?", ui::TEXT);
                text(&mut out, 38, "EVERYTHING on the disk you choose will be ERASED.", ui::WARN);
                if self.disks.is_empty() {
                    text(&mut out, 74, "No disk found.", ui::DIM);
                }
                for (i, d) in self.disks.iter().take(4).enumerate() {
                    let y = 66 + i as i32 * 38;
                    let label = format!("{}  {}  {}{}", d.name, disks::human(d.bytes), d.model, if d.removable { "  (removable)" } else { "" });
                    let colour = if d.blocked.is_some() { ui::BAR } else if Some(i) == self.chosen { ui::ACCENT } else { ui::BUTTON };
                    out.push((Rect { x: 16, y, w: width, h: 26 }, Widget::Button(label, Do::Pick(i), colour)));
                    if let Some(why) = &d.blocked {
                        text(&mut out, y + 27, &format!("   not possible: {}", why), ui::DIM);
                    }
                }
                if let Some(d) = self.disk() {
                    text(&mut out, 224, &format!("{} now holds:", d.name), ui::TEXT);
                    if d.contents.is_empty() {
                        text(&mut out, 244, "   nothing (no partitions)", ui::DIM);
                    }
                    for (k, c) in d.contents.iter().take(5).enumerate() {
                        text(&mut out, 244 + k as i32 * 18, &format!("   {}", c), ui::NOTE);
                    }
                }
                out.push((Rect { x: 16, y: nav_y, w: 110, h: 24 }, Widget::Button("Rescan".into(), Do::Rescan, ui::BUTTON)));
                if self.chosen.is_some() {
                    out.push((Rect { x: W - 126, y: nav_y, w: 110, h: 24 }, Widget::Button("Next".into(), Do::Next, ui::ACCENT)));
                }
            }
            1 => {
                text(&mut out, 16, "This computer and its first user", ui::TEXT);
                field(&mut out, 52, "Computer name", HOST, false);
                field(&mut out, 88, "Your user name", USER, false);
                field(&mut out, 124, "Password", PASS, true);
                field(&mut out, 160, "Password again", PASS2, true);
                text(&mut out, 198, "The user may administer the computer (sudo).", ui::DIM);
                text(&mut out, 216, "There is no other account and no password for root.", ui::DIM);
            }
            2 => {
                text(&mut out, 16, "WiFi (optional)", ui::TEXT);
                text(&mut out, 40, "A network you join now is remembered on the new system.", ui::DIM);
                text(&mut out, 58, "With a network cable, or to do it later, just press Next.", ui::DIM);
                let status = if self.wifi.is_empty() { "not connected" } else { self.wifi.as_str() };
                text(&mut out, 96, &format!("Now: {}", status), ui::NOTE);
                out.push((Rect { x: 16, y: 130, w: 200, h: 24 }, Widget::Button("Choose a network...".into(), Do::Network, ui::BUTTON)));
                out.push((Rect { x: 222, y: 130, w: 100, h: 24 }, Widget::Button("Refresh".into(), Do::Rescan, ui::BUTTON)));
            }
            3 => {
                let d = self.disk();
                let name = d.map_or("?", |d| d.name.as_str());
                text(&mut out, 16, "Ready to install", ui::TEXT);
                text(&mut out, 44, &format!("Disk       : {} {} {}", name, d.map_or(String::new(), |d| disks::human(d.bytes)), d.map_or("", |d| d.model.as_str())), ui::TEXT);
                text(&mut out, 62, &format!("Computer   : {}", self.fields[HOST]), ui::TEXT);
                text(&mut out, 80, &format!("First user : {}", self.fields[USER]), ui::TEXT);
                text(&mut out, 114, &format!("ALL DATA ON {} WILL BE ERASED and cannot be recovered.", name.to_uppercase()), ui::WARN);
                if let Some(d) = d {
                    for (k, c) in d.contents.iter().take(4).enumerate() {
                        text(&mut out, 136 + k as i32 * 18, &format!("   lost: {}", c), ui::NOTE);
                    }
                }
                field(&mut out, 232, &format!("Type {} to confirm", name), CONFIRM, false);
                let ok = self.fields[CONFIRM].trim() == name;
                out.push((Rect { x: 16, y: 270, w: 260, h: 28 }, Widget::Button(format!("Erase {} and install", name), Do::Erase, if self.armed { ui::WARN } else if ok { ui::WARN } else { ui::BAR })));
            }
            _ => {
                let title = match self.run {
                    Run::Done => "MooRust is installed",
                    Run::Failed => "The installation failed",
                    _ => "Installing... do not switch the computer off",
                };
                text(&mut out, 16, title, if self.run == Run::Failed { ui::WARN } else { ui::TEXT });
                let n = (self.percent / 5) as usize;
                text(&mut out, 44, &format!("[{}{}] {}%", "#".repeat(n), "-".repeat(20 - n), self.percent), ui::TEXT);
                let from = self.log.len().saturating_sub(10);
                for (k, l) in self.log[from..].iter().enumerate() {
                    text(&mut out, 78 + k as i32 * 18, l, ui::DIM);
                }
                if self.run == Run::Done {
                    text(&mut out, 270, "Remove the installation media (CD or USB stick), then restart.", ui::NOTE);
                    out.push((Rect { x: 16, y: 300, w: 160, h: 28 }, Widget::Button("Restart now".into(), Do::Restart, ui::ACCENT)));
                }
            }
        }
        if (1..=3).contains(&self.page) {
            out.push((Rect { x: 16, y: nav_y, w: 110, h: 24 }, Widget::Button("Back".into(), Do::Back, ui::BUTTON)));
            if self.page < 3 {
                out.push((Rect { x: W - 126, y: nav_y, w: 110, h: 24 }, Widget::Button("Next".into(), Do::Next, ui::ACCENT)));
            }
        }
        if self.run == Run::Failed {
            out.push((Rect { x: 16, y: nav_y, w: 110, h: 24 }, Widget::Button("Back".into(), Do::Back, ui::BUTTON)));
        }
        out
    }

    fn act(&mut self, what: Do) {
        self.message.clear();
        if what != Do::Erase {
            self.armed = false;
        }
        match what {
            Do::Pick(i) => {
                if let Some(why) = self.disks.get(i).and_then(|d| d.blocked.clone()) {
                    self.message = format!("not possible: {}", why);
                } else {
                    self.chosen = Some(i);
                }
            }
            Do::Rescan => {
                self.disks = scan();
                self.chosen = None;
                self.wifi = wifi_status();
            }
            Do::Next => match self.page {
                1 => match check_answers(self.fields[HOST].trim(), self.fields[USER].trim(), &self.fields[PASS], &self.fields[PASS2]) {
                    Ok(()) => {
                        self.wifi = wifi_status();
                        self.page = 2;
                    }
                    Err(e) => self.message = e,
                },
                p => {
                    self.page = p + 1;
                    if self.page == 2 {
                        self.wifi = wifi_status();
                    }
                }
            },
            Do::Back => {
                if self.run == Run::Failed {
                    (self.run, self.page, self.log, self.percent) = (Run::Idle, 3, Vec::new(), 0);
                } else {
                    self.page = self.page.saturating_sub(1);
                }
            }
            Do::Network => {
                if let Err(e) = ipc::open(&["network"]) {
                    self.message = e;
                }
            }
            Do::Restart => {
                if let Err(e) = ipc::power("restart") {
                    self.message = e;
                }
            }
            Do::Erase => {
                let Some(d) = self.disk().cloned() else { return };
                if self.fields[CONFIRM].trim() != d.name {
                    self.message = format!("type {} in the box above first", d.name);
                    return;
                }
                if !self.armed {
                    self.armed = true;
                    self.message = format!("press again: {} is erased now", d.name);
                    return;
                }
                self.start(&d);
            }
        }
    }

    /// Run the installer, with its answers; output comes back through a channel.
    fn start(&mut self, d: &Candidate) {
        let args = install_args(&format!("/dev/{}", d.name), self.fields[HOST].trim(), self.fields[USER].trim());
        let password = self.fields[PASS].clone();
        let (tx, rx) = channel();
        self.news = Some(rx);
        (self.page, self.run, self.percent, self.log) = (4, Run::Running, 0, vec!["starting".into()]);
        std::thread::spawn(move || {
            let spawned = Command::new("/bin/moorust").args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            let mut child = match spawned {
                Ok(c) => c,
                Err(e) => return drop(tx.send(News::Finished(Err(format!("moorust: {}", e))))),
            };
            if let Some(mut pipe) = child.stdin.take() {
                let _ = writeln!(pipe, "{}", password);
            }
            let mut readers = Vec::new();
            for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)].into_iter().flatten() {
                let tx = tx.clone();
                readers.push(std::thread::spawn(move || {
                    for line in BufReader::new(stream).lines().map_while(Result::ok) {
                        let _ = tx.send(News::Line(line));
                    }
                }));
            }
            for r in readers {
                let _ = r.join();
            }
            let result = match child.wait() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!("the installer stopped ({})", s)),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(News::Finished(result));
        });
    }
}

impl App for Installer {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Install MooRust".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        c.fill(0, 0, W, 4, ui::ACCENT);
        // Where we are, along the bottom.
        let steps: String = PAGES.iter().enumerate().map(|(i, p)| if i == self.page { format!("[{}]", p) } else { p.to_string() }).collect::<Vec<_>>().join("  ");
        c.text(16, H - 30 + 2, &steps, ui::DIM);
        for (r, w) in self.widgets() {
            let room = (r.w / glyph_w()).max(0) as usize;
            match w {
                Widget::Text(t, colour) => c.text(r.x, r.y, &ui::clip(&t, room), colour),
                Widget::Button(label, _, colour) => ui::button(c, r, &label, colour),
                Widget::Field(i, secret) => {
                    c.fill(r.x, r.y, r.w, r.h, ui::FIELD);
                    if self.focus == Some(i) {
                        c.fill(r.x, r.y + r.h - 2, r.w, 2, ui::ACCENT);
                    }
                    let shown = if secret { "*".repeat(self.fields[i].chars().count()) } else { self.fields[i].clone() };
                    let cursor = if self.focus == Some(i) { "_" } else { "" };
                    c.text(r.x + 6, r.y + 4, &ui::clip(&format!("{}{}", shown, cursor), room.saturating_sub(2)), ui::TEXT);
                }
            }
        }
        c.text(16, H - 96, &ui::clip(&self.message, ((W - 32) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        let fields: Vec<usize> = self.widgets().iter().filter_map(|(_, w)| if let Widget::Field(i, _) = w { Some(*i) } else { None }).collect();
        if p.code == 15 {
            if !fields.is_empty() {
                let next = self.focus.and_then(|f| fields.iter().position(|&i| i == f)).map_or(0, |k| (k + 1) % fields.len());
                self.focus = Some(fields[next]);
            }
            return;
        }
        let Some(f) = self.focus.filter(|f| fields.contains(f)) else { return };
        match bytes_for(p.code, p.mods, p.locked, false)[..] {
            [0x7f] => {
                self.fields[f].pop();
            }
            [b] if (32..127).contains(&b) && self.fields[f].len() < 64 => self.fields[f].push(b as char),
            _ => {}
        }
        self.armed = false;
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        match self.widgets().into_iter().find(|(r, w)| r.has(x, y) && !matches!(w, Widget::Text(..))) {
            Some((_, Widget::Field(i, _))) => self.focus = Some(i),
            Some((_, Widget::Button(_, d, _))) => self.act(d),
            _ => self.focus = None,
        }
    }

    fn tick(&self) -> Option<Duration> {
        (self.run == Run::Running).then_some(Duration::from_millis(250))
    }

    fn ready(&mut self) -> bool {
        let Some(rx) = &self.news else { return false };
        let mut changed = false;
        while let Ok(news) = rx.try_recv() {
            changed = true;
            match news {
                News::Line(l) => {
                    if let Some((p, _)) = step(&l) {
                        self.percent = self.percent.max(p);
                    }
                    self.log.push(l);
                }
                News::Finished(Ok(())) => (self.run, self.percent) = (Run::Done, 100),
                News::Finished(Err(e)) => {
                    self.run = Run::Failed;
                    self.log.push(e);
                    self.message = "Nothing is wrong with your other disks: only the chosen one was touched.".into();
                }
            }
        }
        changed
    }

    /// An installation under way is not interrupted by closing the window.
    fn may_close(&mut self) -> bool {
        self.run != Run::Running
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::Part;

    fn disk(name: &str, bytes: u64, mounted: &str) -> Disk {
        Disk {
            name: name.into(),
            model: "Test disk".into(),
            bytes,
            removable: false,
            parts: vec![Part { name: format!("{}1", name), bytes: 1_000_000_000, label: "Windows".into(), fs: "ntfs".into(), mounted_at: mounted.into(), usage: None }],
            system: false,
        }
    }

    #[test]
    fn disks_in_use_or_too_small_or_the_media_are_not_offered() {
        let ok = candidate(&disk("sda", 500_000_000_000, ""), false);
        assert_eq!(ok.blocked, None);
        // What would be lost is shown by name.
        assert_eq!(ok.contents, ["sda1 1.0 GB (Windows, ntfs)"]);
        assert!(candidate(&disk("sdb", 500_000_000_000, "/media/STICK"), false).blocked.unwrap().contains("mounted"));
        assert!(candidate(&disk("sdc", 2_000_000_000, ""), false).blocked.unwrap().contains("small"));
        assert!(candidate(&disk("sdd", 500_000_000_000, ""), true).blocked.unwrap().contains("installation media"));
    }

    #[test]
    fn answers_are_checked_before_anything_is_written() {
        assert!(check_answers("kantor", "budi", "rahasia-123", "rahasia-123").is_ok());
        for (h, u, p, a, part) in [
            ("Kantor", "budi", "rahasia-123", "rahasia-123", "computer name"),
            ("", "budi", "rahasia-123", "rahasia-123", "computer name"),
            ("kantor", "Budi", "rahasia-123", "rahasia-123", "user name"),
            ("kantor", "root", "rahasia-123", "rahasia-123", "user name"),
            ("kantor", "budi", "pendek", "pendek", "characters"),
            ("kantor", "budi", "rahasia-123", "rahasia-124", "not the same"),
        ] {
            assert!(check_answers(h, u, p, a).unwrap_err().contains(part), "{} {}", h, u);
        }
    }

    #[test]
    fn the_command_never_carries_the_password() {
        let args = install_args("/dev/sda", "kantor", "budi");
        assert_eq!(args, ["install", "/dev/sda", "--yes", "--hostname", "kantor", "--user", "budi", "--password-stdin"]);
        assert!(args.iter().all(|a| !a.contains("rahasia")));
    }

    #[test]
    fn progress_follows_the_installers_words() {
        assert_eq!(step("[install] partitioning /dev/sda"), Some((10, "partitioning /dev/sda".into())));
        assert_eq!(step("[install] boot partition").unwrap().0, 35);
        assert_eq!(step("[install] data partition").unwrap().0, 60);
        assert_eq!(step("[install] done. Remove the installation media, then: reboot").unwrap().0, 100);
        assert_eq!(step("Everything on /dev/sda will be ERASED"), None);
    }
}
