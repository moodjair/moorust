//! Disks: what is plugged in, how full it is, and mounting, ejecting and formatting.
//! Formatting runs `moorust disk format` as root, which refuses the system's own disks.

use std::fs;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use crate::admin;
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::ipc;
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 840;
const H: i32 = 540;
const LIST_W: i32 = 240;
const DISK_H: i32 = 54;
const PART_H: i32 = 46;
const RIGHT: i32 = LIST_W + 16;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Part {
    pub name: String,
    pub bytes: u64,
    pub label: String,
    pub fs: String,
    pub mounted_at: String,
    /// Used and total bytes, when mounted.
    pub usage: Option<(u64, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Disk {
    pub name: String,
    pub model: String,
    pub bytes: u64,
    pub removable: bool,
    pub parts: Vec<Part>,
    /// Looks like one of the system's own disks (the final word is `moorust disk`'s).
    pub system: bool,
}

/// Bytes as people read them: 1000-based, like the labels on disks.
pub fn human(bytes: u64) -> String {
    let units = ["B", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < units.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{} B", bytes) } else if v >= 100.0 { format!("{:.0} {}", v, units[u]) } else { format!("{:.1} {}", v, units[u]) }
}

/// /sys/block/*/size counts 512-byte sectors whatever the disk's own sector size.
pub fn sectors_to_bytes(text: &str) -> u64 {
    text.trim().parse::<u64>().unwrap_or(0) * 512
}

/// Disks worth showing: not RAM disks, loops or CD drives.
pub fn listed(name: &str) -> bool {
    !["loop", "ram", "zram", "sr", "dm-", "fd"].iter().any(|p| name.starts_with(p))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn usage(at: &str) -> Option<(u64, u64)> {
    let path = std::ffi::CString::new(at).ok()?;
    // SAFETY: statvfs fills the struct it is given.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let total = s.f_blocks as u64 * s.f_frsize as u64;
    Some((total - s.f_bfree as u64 * s.f_frsize as u64, total))
}

pub fn scan() -> Vec<Disk> {
    let mounts: Vec<(String, String, String)> = fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.trim_start_matches("/dev/").to_string(), w.next()?.replace("\\040", " "), w.next()?.to_string()))
        })
        .collect();
    let part = |name: &str, sys: &Path| {
        let uevent = read(&sys.join("uevent"));
        let label = uevent.lines().find_map(|l| l.strip_prefix("PARTNAME=")).unwrap_or("").to_string();
        let m = mounts.iter().find(|(d, ..)| d == name);
        Part {
            name: name.to_string(),
            bytes: sectors_to_bytes(&read(&sys.join("size"))),
            label,
            fs: m.map_or(String::new(), |m| m.2.clone()),
            mounted_at: m.map_or(String::new(), |m| m.1.clone()),
            usage: m.and_then(|m| usage(&m.1)),
        }
    };
    let mut disks: Vec<Disk> = fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let sys = e.path();
            if !listed(&name) {
                return None;
            }
            let bytes = sectors_to_bytes(&read(&sys.join("size")));
            let removable = read(&sys.join("removable")) == "1" || fs::canonicalize(&sys).is_ok_and(|p| p.to_string_lossy().contains("/usb"));
            let model = [read(&sys.join("device/vendor")), read(&sys.join("device/model"))].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
            let mut names: Vec<String> = fs::read_dir(&sys).into_iter().flatten().flatten().map(|p| p.file_name().to_string_lossy().into_owned()).filter(|p| p.starts_with(&name)).collect();
            names.sort();
            let mut parts: Vec<Part> = names.iter().map(|p| part(p, &sys.join(p))).collect();
            if parts.is_empty() && mounts.iter().any(|(d, ..)| *d == name) {
                // A stick formatted without a partition table.
                parts.push(part(&name, &sys));
            }
            let system = parts.iter().any(|p| p.label.starts_with("moorust") || (!p.mounted_at.is_empty() && !p.mounted_at.starts_with("/media/")));
            Some(Disk { name, model: if model.is_empty() { "Disk".into() } else { model }, bytes, removable, parts, system })
        })
        .filter(|d| d.bytes > 0)
        .collect();
    disks.sort_by(|a, b| a.removable.cmp(&b.removable).then_with(|| a.name.cmp(&b.name)));
    disks
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Label,
    Confirm,
    Password,
}

struct Format {
    whole: bool,
    fat: bool,
    label: String,
    confirm: String,
    password: String,
    focus: Field,
}

pub struct Disks {
    disks: Vec<Disk>,
    disk: usize,
    part: Option<usize>,
    format: Option<Format>,
    message: String,
    working: Option<Receiver<Result<String, String>>>,
    /// The partition to mount again when formatting is done.
    remount: Option<String>,
    scanned: Instant,
}

impl Default for Disks {
    fn default() -> Self {
        Self::new()
    }
}

impl Disks {
    pub fn new() -> Disks {
        let disks = scan();
        // Start on the first removable disk, the one people come here for.
        let disk = disks.iter().position(|d| d.removable).unwrap_or(0);
        Disks { disks, disk, part: None, format: None, message: String::new(), working: None, remount: None, scanned: Instant::now() }
    }

    fn rescan(&mut self) {
        let keep = self.disks.get(self.disk).map(|d| d.name.clone());
        self.disks = scan();
        self.disk = keep.and_then(|k| self.disks.iter().position(|d| d.name == k)).unwrap_or(0);
        let parts = self.disks.get(self.disk).map_or(0, |d| d.parts.len());
        if self.part.is_some_and(|p| p >= parts) {
            self.part = None;
        }
        self.scanned = Instant::now();
    }

    fn current(&self) -> Option<&Disk> {
        self.disks.get(self.disk)
    }

    fn selected_part(&self) -> Option<&Part> {
        self.current().and_then(|d| self.part.and_then(|p| d.parts.get(p)))
    }

    fn actions(&self) -> Vec<Rect> {
        ui::row(RIGHT, H - 70, &["Mount", "Unmount", "Format...", "Refresh"])
    }

    fn format_layout(&self) -> (Vec<Rect>, Rect, Rect, Rect, Vec<Rect>) {
        let top = 196;
        let choices = vec![
            Rect { x: RIGHT + 110, y: top + 30, w: 120, h: 24 },
            Rect { x: RIGHT + 236, y: top + 30, w: 120, h: 24 },
            Rect { x: RIGHT + 110, y: top + 62, w: 120, h: 24 },
            Rect { x: RIGHT + 236, y: top + 62, w: 120, h: 24 },
        ];
        let field = |k: i32| Rect { x: RIGHT + 110, y: top + 98 + k * 34, w: 300, h: 26 };
        let go = ui::row(RIGHT + 110, top + 98 + 3 * 34 + 6, &["Format", "Cancel"]);
        (choices, field(0), field(1), field(2), go)
    }

    fn start_format(&mut self) {
        let Some(disk) = self.current().cloned() else { return };
        let Some(f) = &self.format else { return };
        let target = if f.whole { disk.name.clone() } else { match self.selected_part() { Some(p) => p.name.clone(), None => return self.message = "choose a partition, or Whole disk".into() } };
        if f.confirm.trim() != disk.name {
            self.message = format!("type {} to confirm: everything on it is erased", disk.name);
            return;
        }
        if !admin::am_root() && f.password.is_empty() {
            self.message = "type your password (an administrator's)".into();
            return;
        }
        let kind = if f.fat { "fat32" } else { "ext4" };
        let (label, password) = (f.label.clone(), f.password.clone());
        let device = format!("/dev/{}", target);
        // After a whole-disk format the files go to its first partition.
        let part = if f.whole { format!("{}{}1", disk.name, if disk.name.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" }) } else { target.clone() };
        self.remount = disk.removable.then_some(part);
        // Let go of the stick first; `moorust disk` would refuse it while mounted elsewhere.
        for p in &disk.parts {
            if p.mounted_at.starts_with("/media/") {
                let _ = ipc::eject(&p.name);
            }
        }
        let (send, receive) = channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            let mut args = vec!["/bin/moorust", "disk", "format", &device, kind];
            if !label.is_empty() {
                args.push(&label);
            }
            args.push("--yes");
            let _ = send.send(admin::as_root(&password, &args, ""));
        });
        self.working = Some(receive);
        self.message = format!("formatting {} as {}...", target, kind);
        self.format = None;
    }
}

fn draw_drive(c: &mut Canvas, x: i32, y: i32, removable: bool) {
    if removable {
        c.round(x + 8, y + 2, 16, 8, 2, 0x9a9a9a);
        c.round(x + 4, y + 9, 24, 26, 4, 0x5f7550);
        c.fill(x + 10, y + 16, 12, 2, 0xa6be8d);
    } else {
        c.round(x, y + 6, 32, 24, 4, 0x6a6a6a);
        c.round(x + 2, y + 8, 28, 20, 3, 0x8a8a8a);
        c.circle(x + 24, y + 22, 2, 0x8fd16f);
        c.fill(x + 5, y + 12, 14, 2, 0x5a5a5a);
    }
}

impl App for Disks {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Disks".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::BACK);
        c.fill(0, 0, LIST_W, c.h, ui::BAR);
        for (i, d) in self.disks.iter().enumerate() {
            let y = 8 + i as i32 * DISK_H;
            if i == self.disk {
                c.round(6, y, LIST_W - 12, DISK_H - 4, 5, ui::SELECT);
            }
            draw_drive(c, 14, y + 6, d.removable);
            c.text(56, y + 8, &ui::clip(&d.model, ((LIST_W - 64) / glyph_w()) as usize), ui::TEXT);
            let kind = if d.system { "system" } else if d.removable { "removable" } else { "internal" };
            c.text(56, y + 26, &format!("{}  {}", human(d.bytes), kind), ui::DIM);
        }
        let Some(d) = self.disks.get(self.disk) else {
            c.text(RIGHT, 20, "No disks found", ui::DIM);
            return;
        };
        c.text(RIGHT, 14, &format!("{}   /dev/{}", d.model, d.name), ui::TEXT);
        let kind = if d.system { "MooRust system disk: cannot be formatted here" } else if d.removable { "Removable" } else { "Internal" };
        c.text(RIGHT, 34, &format!("{}   {}", human(d.bytes), kind), if d.system { ui::NOTE } else { ui::DIM });
        // The partitions across the disk, in proportion.
        let (bx, bw) = (RIGHT, c.w - RIGHT - 16);
        c.round(bx, 58, bw, 34, 4, ui::FIELD);
        let mut x = bx + 2;
        let colours = [0x6f8f57, 0x3b78c4, 0xb0803a, 0x8a5aa8, 0x3a9a9a];
        for (i, p) in d.parts.iter().enumerate() {
            let w = ((p.bytes as f64 / d.bytes.max(1) as f64) * (bw - 4) as f64).max(6.0) as i32;
            let w = w.min(bx + bw - 2 - x);
            c.round(x, 60, w - 2, 30, 3, colours[i % colours.len()]);
            if self.part == Some(i) {
                c.fill(x, 60, w - 2, 2, 0xffffff);
                c.fill(x, 88, w - 2, 2, 0xffffff);
            }
            let room = ((w - 8) / glyph_w()).max(0) as usize;
            c.text(x + 4, 67, &ui::clip(&p.name, room), 0xffffff);
            x += w;
        }
        if d.parts.is_empty() {
            c.text(bx + 10, 67, "no partitions", ui::DIM);
        }
        if let Some(f) = &self.format {
            let (choices, label, confirm, password, go) = self.format_layout();
            let what = if f.whole { format!("Erase the whole disk {} (one new partition)", d.name) } else { format!("Format {}", self.selected_part().map_or("(choose a partition)", |p| p.name.as_str())) };
            c.text(RIGHT, 200, &what, ui::TEXT);
            c.text(RIGHT, choices[0].y + 4, "Erase", ui::DIM);
            c.text(RIGHT, choices[2].y + 4, "Filesystem", ui::DIM);
            for (i, (r, l)) in choices.iter().zip(["Partition", "Whole disk", "ext4", "FAT32"]).enumerate() {
                let on = match i {
                    0 => !f.whole,
                    1 => f.whole,
                    2 => !f.fat,
                    _ => f.fat,
                };
                ui::button(c, *r, l, if on { ui::ACCENT } else { ui::BUTTON });
            }
            c.text(choices[3].x + choices[3].w + 10, choices[2].y + 4, if f.fat { "any computer" } else { "Linux" }, ui::DIM);
            let mut fields = vec![(label, "Label", f.label.clone(), Field::Label), (confirm, "Confirm", f.confirm.clone(), Field::Confirm)];
            if !admin::am_root() {
                fields.push((password, "Password", "*".repeat(f.password.chars().count()), Field::Password));
            }
            for (r, name, value, which) in fields {
                c.text(RIGHT, r.y + 5, name, ui::DIM);
                c.round(r.x, r.y, r.w, r.h, 4, if f.focus == which { ui::ACCENT } else { ui::BORDER });
                c.round(r.x + 1, r.y + 1, r.w - 2, r.h - 2, 3, ui::FIELD);
                let shown = if value.is_empty() && which == Field::Confirm && f.focus != which { format!("type {} here", d.name) } else { format!("{}{}", value, if f.focus == which { "_" } else { "" }) };
                c.text(r.x + 6, r.y + 5, &shown, if value.is_empty() && f.focus != which { ui::DIM } else { ui::TEXT });
            }
            for (r, l) in go.iter().zip(["Format", "Cancel"]) {
                ui::button(c, *r, l, if l == "Format" { ui::WARN } else { ui::BUTTON });
            }
        } else {
            for (i, p) in d.parts.iter().enumerate() {
                let y = 104 + i as i32 * PART_H;
                if y + PART_H > H - 80 {
                    break;
                }
                if self.part == Some(i) {
                    c.round(RIGHT - 4, y - 2, c.w - RIGHT - 12, PART_H - 4, 5, ui::SELECT);
                }
                c.round(RIGHT, y + 4, 10, 30, 3, colours[i % colours.len()]);
                let fs = if p.fs.is_empty() { "not mounted".to_string() } else { p.fs.clone() };
                let mut head = format!("{}   {}   {}", p.name, human(p.bytes), fs);
                if !p.label.is_empty() {
                    head.push_str(&format!("   \"{}\"", p.label));
                }
                c.text(RIGHT + 18, y + 2, &head, ui::TEXT);
                let at = if p.mounted_at.is_empty() { "-".to_string() } else { p.mounted_at.clone() };
                c.text(RIGHT + 18, y + 20, &format!("at {}", at), ui::DIM);
                if let Some((used, total)) = p.usage {
                    let (ux, uw) = (c.w - 236, 200);
                    c.round(ux, y + 22, uw, 10, 4, ui::FIELD);
                    let fill = (uw as u64 * used / total.max(1)) as i32;
                    c.round(ux, y + 22, fill.max(4), 10, 4, if used * 10 > total * 9 { ui::WARN } else { ui::ACCENT });
                    c.text(ux, y + 2, &format!("{} free", human(total - used)), ui::DIM);
                }
            }
            for (r, l) in self.actions().iter().zip(["Mount", "Unmount", "Format...", "Refresh"]) {
                ui::button(c, *r, l, ui::BUTTON);
            }
        }
        c.fill(LIST_W, H - 30, c.w - LIST_W, 30, ui::BAR);
        let note = if self.working.is_some() { self.message.clone() } else if self.message.is_empty() { "Choose a disk on the left and a partition on the right".into() } else { self.message.clone() };
        c.text(RIGHT, H - 23, &ui::clip(&note, ((c.w - RIGHT - 8) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        let Some(f) = &mut self.format else {
            if bytes == b"\x1b[A" || bytes == b"\x1b[B" {
                let n = self.disks.len();
                if n > 0 {
                    self.disk = if bytes == b"\x1b[A" { (self.disk + n - 1) % n } else { (self.disk + 1) % n };
                    self.part = None;
                }
            }
            return;
        };
        let field = match f.focus {
            Field::Label => &mut f.label,
            Field::Confirm => &mut f.confirm,
            Field::Password => &mut f.password,
        };
        match bytes.as_slice() {
            [0x1b] => self.format = None,
            [b'\t'] => {
                f.focus = match f.focus {
                    Field::Label => Field::Confirm,
                    Field::Confirm if !admin::am_root() => Field::Password,
                    _ => Field::Label,
                }
            }
            [b'\r'] => self.start_format(),
            [0x7f] => {
                field.pop();
            }
            [b] if (32..127).contains(b) && field.len() < 32 => field.push(*b as char),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if x < LIST_W {
            let i = ((y - 8) / DISK_H) as usize;
            if y >= 8 && i < self.disks.len() {
                (self.disk, self.part, self.format) = (i, None, None);
                self.message.clear();
            }
            return;
        }
        if self.format.is_some() {
            let (choices, label, confirm, password, go) = self.format_layout();
            let Some(f) = &mut self.format else { return };
            match choices.iter().position(|r| r.has(x, y)) {
                Some(0) => f.whole = false,
                Some(1) => f.whole = true,
                Some(2) => f.fat = false,
                Some(3) => f.fat = true,
                _ => {}
            }
            if label.has(x, y) {
                f.focus = Field::Label;
            } else if confirm.has(x, y) {
                f.focus = Field::Confirm;
            } else if password.has(x, y) && !admin::am_root() {
                f.focus = Field::Password;
            } else if go[0].has(x, y) {
                self.start_format();
            } else if go[1].has(x, y) {
                self.format = None;
            }
            return;
        }
        // The partition bar and the list both choose a partition.
        if let Some(d) = self.disks.get(self.disk) {
            if (58..92).contains(&y) {
                let bw = W - RIGHT - 16;
                let mut at = RIGHT + 2;
                for (i, p) in d.parts.iter().enumerate() {
                    let w = ((p.bytes as f64 / d.bytes.max(1) as f64) * (bw - 4) as f64).max(6.0) as i32;
                    if x >= at && x < at + w {
                        self.part = Some(i);
                    }
                    at += w;
                }
                return;
            }
            if y >= 102 && y < H - 80 {
                let i = ((y - 102) / PART_H) as usize;
                self.part = (i < d.parts.len()).then_some(i);
                return;
            }
        }
        let Some(i) = self.actions().iter().position(|r| r.has(x, y)) else { return };
        let busy = self.working.is_some();
        let part = self.selected_part().cloned();
        let disk = self.current().cloned();
        match i {
            0 | 1 if busy => self.message = "wait until formatting is done".into(),
            0 => match (&part, &disk) {
                (Some(p), Some(d)) if d.removable && p.mounted_at.is_empty() => {
                    self.message = ipc::mount(&p.name).map_or_else(|e| e, |_| format!("mounting {}...", p.name));
                }
                (Some(p), _) if !p.mounted_at.is_empty() => self.message = format!("{} is mounted at {}", p.name, p.mounted_at),
                (Some(_), _) => self.message = "only removable disks are mounted here".into(),
                _ => self.message = "choose a partition first".into(),
            },
            1 => match &part {
                Some(p) if p.mounted_at.starts_with("/media/") => {
                    self.message = ipc::eject(&p.name).map_or_else(|e| e, |_| format!("{} is unmounted", p.name));
                }
                Some(p) if !p.mounted_at.is_empty() => self.message = format!("{} belongs to the system", p.name),
                Some(p) => self.message = format!("{} is not mounted", p.name),
                None => self.message = "choose a partition first".into(),
            },
            2 => match &disk {
                _ if busy => self.message = "formatting is already running".into(),
                Some(d) if d.system => self.message = "this is one of MooRust's own disks: it cannot be formatted".into(),
                Some(d) => {
                    let whole = part.is_none() || d.parts.is_empty();
                    self.format = Some(Format { whole, fat: d.removable, label: String::new(), confirm: String::new(), password: String::new(), focus: Field::Label });
                    self.message = format!("everything on the chosen part of {} will be erased", d.name);
                }
                None => {}
            },
            _ => {
                self.rescan();
                self.message = "refreshed".into();
            }
        }
        // Mounting and ejecting take a moment; look again soon.
        self.scanned = Instant::now() - Duration::from_millis(1500);
    }

    fn tick(&self) -> Option<Duration> {
        Some(Duration::from_millis(250))
    }

    fn ready(&mut self) -> bool {
        if let Some(r) = &self.working {
            if let Ok(result) = r.try_recv() {
                self.working = None;
                match result {
                    Ok(said) => {
                        self.message = if said.is_empty() { "formatted".into() } else { said };
                        if let Some(p) = self.remount.take() {
                            let _ = ipc::mount(&p);
                        }
                    }
                    Err(e) => {
                        self.message = format!("not formatted: {}", e);
                        if let Some(p) = self.remount.take() {
                            let _ = ipc::mount(&p);
                        }
                    }
                }
                self.rescan();
                self.scanned = Instant::now() - Duration::from_millis(1200);
                return true;
            }
        }
        if self.scanned.elapsed() > Duration::from_secs(2) && self.format.is_none() {
            let before = self.disks.clone();
            self.rescan();
            return before != self.disks;
        }
        self.working.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(sectors_to_bytes("30031872\n"), 15_376_318_464);
        assert_eq!(human(15_376_318_464), "15.4 GB");
        assert_eq!(human(512), "512 B");
        assert_eq!(human(500_107_862_016), "500 GB");
        assert_eq!(sectors_to_bytes("junk"), 0);
    }

    #[test]
    fn which_disks() {
        assert!(listed("sda") && listed("nvme0n1") && listed("vdb"));
        assert!(!listed("loop0") && !listed("ram3") && !listed("sr0") && !listed("zram0"));
    }
}
