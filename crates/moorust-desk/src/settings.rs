//! Settings: the system at a glance, time zone, background, network, Bluetooth, accounts
//! and power.

use std::fs;
use std::process::{Command, Stdio};

use crate::admin::{self, as_root};
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};
use crate::ipc;
use crate::light;
use moorust_desk::print;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const W: i32 = 660;
const H: i32 = 480;
const SIDE: i32 = 130;
const LEFT: i32 = SIDE + 16;
const PAGES: [&str; 14] = ["About", "Time", "Screen", "Network", "Bluetooth", "Sound", "Users", "Timers", "Printers", "Update", "Backup", "Power", "Remote", "Web"];
/// For everybody; each user's own choice is in `~/.desk.conf`.
pub const CONFIG: &str = "/etc/desk.conf";
pub const BACKGROUNDS: [(&str, u32); 5] = [("Mint", 0x1f2b24), ("Blue", 0x1d2b3a), ("Purple", 0x2c2140), ("Grey", 0x2a2a2a), ("Red", 0x3a1d22)];

/// The text fields, by number.
const MINE: usize = 0;
const ADDRESS: usize = 1;
const GATEWAY: usize = 2;
const DNS: usize = 3;
const NEW_NAME: usize = 4;
const NEW_PASS: usize = 5;
const CHANGE: usize = 6;
const CHANGE_AGAIN: usize = 7;
const SOURCE: usize = 8;
const FILE: usize = 9;
const TIMER_NAME: usize = 10;
const TIMER_WHEN: usize = 11;
const TIMER_COMMAND: usize = 12;
const PRINTER_NAME: usize = 13;
const PRINTER_ADDRESS: usize = 14;
const AB_TARGET: usize = 15;
const AB_TIME: usize = 16;
const AB_KEEP: usize = 17;
const UPD_SOURCE: usize = 18;
const FIELDS: usize = 19;
/// Written by `moorust update apply`: `phase percent text`.
const UPDATE_PROGRESS: &str = "/run/moorust/update.progress";

/// Change one `key=value` of the user's settings, keeping the others.
pub fn save_setting(key: &str, value: &str) -> Result<(), String> {
    let path = format!("{}/.desk.conf", std::env::var("HOME").unwrap_or_default());
    let old = fs::read_to_string(&path).unwrap_or_default();
    let mut text: String = old.lines().filter(|l| l.split_once('=').is_none_or(|p| p.0 != key)).map(|l| format!("{}\n", l)).collect();
    text += &format!("{}={}\n", key, value);
    fs::write(&path, text).map_err(|e| e.to_string())
}

#[derive(Clone, PartialEq)]
enum Do {
    Zone(String),
    Background(usize),
    LockAfter(u32),
    Mode(String),
    Scale(u32),
    Keyboard(&'static str),
    Night(light::Schedule),
    Strength(u32),
    Sound(&'static str),
    Interface(String),
    Dhcp,
    Static,
    SetDns,
    Wifi,
    Logs,
    Select(String),
    AdminBox,
    AddUser,
    DeleteUser,
    ChangePassword,
    Update,
    UpdateSave,
    UpdateCheck,
    UpdateInstall,
    UpdateRestart,
    Backup,
    Restore,
    AutoWhen(&'static str),
    AutoSameDisk,
    AutoUsb,
    AutoSave,
    AutoNow,
    AutoRestore,
    AutoMakeKey,
    AutoShowKey,
    AutoServerKey,
    AutoTrust,
    Power(&'static str),
    PickTimer(String),
    TimerNow,
    TimerToggle,
    TimerRemove,
    TimerLogs,
    AddTimer,
    Bt(crate::bluetooth::Act),
    PickPrinter(String),
    SearchPrinters,
    PrinterStatus,
    TestPage,
    DefaultPrinter,
    RemovePrinter,
    AddPrinter,
    /// The remote screen: on, off, disconnect, show the password, a new one.
    Remote(&'static str),
    /// MooRust Web on or off (true = on).
    Web(bool),
}

/// Answers from the network, which take seconds, arrive from threads.
enum PrinterNews {
    Found(Result<Vec<print::mdns::Found>, String>),
    /// A short message and the lines to show under the list.
    Said(String, Vec<String>),
    /// A message, and the page's own state to read again.
    Reload(String),
    /// The result of a check or an install, for the Update page.
    Updated(String),
}

/// A name for a found printer that `print add` takes: "HP LaserJet M110w (1A2B)" -> "hp-laserjet-m110w".
fn printer_name(found: &str) -> String {
    let base = found.split('(').next().unwrap_or(found).trim().to_lowercase();
    let mut out = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(32).collect::<String>().trim_end_matches('-').to_string()
}

/// `name`, or `name-2`, `name-3`...: one that is not saved for another address.
fn free_name(conf: &print::conf::Conf, name: &str, uri: &str) -> String {
    let free = |n: &String| conf.uri(n).is_none_or(|u| u == uri);
    std::iter::once(name.to_string()).chain((2..).map(|i| format!("{}-{}", name, i))).find(free).unwrap_or_default()
}

fn printer_report(uri: &str) -> (String, Vec<String>) {
    match print::client::printer_info(uri, &print::user()) {
        Ok(info) => {
            let reasons: Vec<String> = info.reasons().iter().map(|r| print::client::reason_text(r)).collect();
            let mut lines = vec![
                format!("{}: {}{}", info.model(), info.state(), if info.accepting() { "" } else { ", not accepting jobs" }),
                if reasons.is_empty() { "No problems reported.".into() } else { format!("Problems: {}", reasons.join(", ")) },
                format!("Paper: {}", info.media_default().unwrap_or_else(|| "?".into())),
                format!("Colour: {}   Two-sided: {}", if info.color() { "yes" } else { "no" }, if info.duplex() { "yes" } else { "no" }),
            ];
            let supplies = info.supplies();
            if !supplies.is_empty() {
                lines.push(supplies.join(", "));
            }
            ("status read".into(), lines)
        }
        Err(e) => (e, Vec::new()),
    }
}

/// A timed service, as the service manager keeps it (all readable without root).
struct Timer {
    name: String,
    when: String,
    status: String,
    disabled: bool,
}

fn timers() -> Vec<Timer> {
    let mut out: Vec<Timer> = fs::read_dir("/etc/services")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().strip_suffix(".conf")?.to_string();
            let conf = fs::read_to_string(e.path()).ok()?;
            let when = conf.lines().find_map(|l| l.strip_prefix("schedule "))?.trim().to_string();
            let status = fs::read_to_string(format!("/run/services/{}.status", name)).unwrap_or_default().trim().to_string();
            let disabled = fs::metadata(format!("/etc/services/{}.disabled", name)).is_ok();
            Some(Timer { name, when, status, disabled })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `every 30m`, `at 02:00,14:30` or `cron */5 * * * *` as `service add` options.
fn when_options(text: &str) -> Option<(String, String)> {
    let (kind, rest) = text.trim().split_once(char::is_whitespace)?;
    matches!(kind, "every" | "at" | "cron").then(|| (format!("--{}", kind), rest.trim().to_string()))
}

enum Widget {
    Text(String),
    Button(String, Do, u32),
    Field(usize, bool),
    /// The brightness slider, at this percentage.
    Slider(u32),
}

/// Where the brightness and night light controls are, right of the desktop colours.
const LIGHT_X: i32 = LEFT + 276;
const LIGHT_W: i32 = W - 16 - LIGHT_X;
/// The night light's strengths offered, in percent.
const STRENGTHS: [(&str, u32); 3] = [("Low", 25), ("Medium", light::STRENGTH), ("Strong", 75)];

#[derive(Default)]
pub struct Settings {
    page: usize,
    lines: Vec<String>,
    zones: Vec<String>,
    scroll: usize,
    message: String,
    fields: [String; FIELDS],
    focus: Option<usize>,
    interfaces: Vec<String>,
    interface: String,
    selected: String,
    new_admin: bool,
    /// A dangerous button pressed once.
    armed: Option<String>,
    timer: String,
    /// The screen's brightness in percent, when it has a backlight; the slider is held.
    brightness: Option<u32>,
    sliding: bool,
    night: Option<light::Schedule>,
    strength: u32,
    /// The Printers page: what the network answered, the chosen printer (by address),
    /// what to show about it, and the channel threads report on.
    found: Vec<print::mdns::Found>,
    printer: String,
    printer_lines: Vec<String>,
    searching: bool,
    news: Option<(Sender<PrinterNews>, Receiver<PrinterNews>)>,
    waiting: usize,
    bt: crate::bluetooth::Page,
    /// The remote screen's password, once asked for.
    shown: String,
    /// The Backup page: the schedule chosen (off, daily, weekly) and whether a backup on
    /// the same disk as the data is accepted.
    auto_when: String,
    auto_same: bool,
    /// The Update page: what the last check found, and the install's progress file.
    update_note: String,
    progress: String,
}

/// `phase percent text` as two lines: a bar and the text.
fn progress_lines(line: &str) -> Vec<String> {
    let mut p = line.trim().splitn(3, ' ');
    let (phase, percent, text) = (p.next().unwrap_or(""), p.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(100), p.next().unwrap_or(""));
    if phase.is_empty() {
        return Vec::new();
    }
    match phase {
        "done" | "failed" => vec![format!("{}: {}", if phase == "done" { "Ready" } else { "Failed" }, text)],
        _ => vec![format!("{} [{}{}] {}%", phase, "#".repeat(percent / 5), "-".repeat(20 - percent / 5), percent), text.to_string()],
    }
}

fn side(i: usize) -> Rect {
    Rect { x: 8, y: 8 + i as i32 * 32, w: SIDE - 16, h: 26 }
}

fn output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned())
        .unwrap_or_else(|e| e.to_string())
}

impl Settings {
    pub fn new(page: Option<&str>) -> Settings {
        let mut s = Settings::default();
        s.show(PAGES.iter().position(|&p| Some(p) == page).unwrap_or(0));
        s
    }

    fn show(&mut self, page: usize) {
        (self.page, self.scroll, self.armed, self.focus) = (page, 0, None, None);
        self.message.clear();
        for f in &mut self.fields {
            f.clear();
        }
        self.shown.clear();
        self.reload();
    }

    fn reload(&mut self) {
        self.lines = match PAGES[self.page] {
            "About" => {
                let read = |p: &str| fs::read_to_string(p).unwrap_or_default().trim().to_string();
                let memory = read("/proc/meminfo");
                let mem = |key: &str| memory.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024;
                let cpus = read("/proc/cpuinfo");
                vec![
                    "MooRust desktop".into(),
                    String::new(),
                    format!("Computer name : {}", read("/proc/sys/kernel/hostname")),
                    format!("Logged in as  : {}", admin::me()),
                    format!("Kernel        : {}", read("/proc/sys/kernel/osrelease")),
                    format!("Processor     : {}", cpus.lines().find_map(|l| l.strip_prefix("model name")?.split_once(':')).map_or("?", |(_, v)| v.trim())),
                    format!("Memory        : {} MB, {} MB free", mem("MemTotal:"), mem("MemAvailable:")),
                    format!("Storage       : {}", if read("/proc/mounts").contains(" /persist ") { "changes are kept" } else { "RAM only, lost at reboot" }),
                ]
            }
            "Time" => {
                self.zones = output("/bin/timezone", &["list"]).lines().filter_map(|l| l.split_whitespace().next().map(String::from)).collect();
                vec![format!("Zone: {}   Now: {}", output("/bin/timezone", &[]).trim(), output("/bin/date", &["+%H:%M"]).trim())]
            }
            "Network" => {
                self.interfaces = fs::read_dir("/sys/class/net").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "lo").collect();
                self.interfaces.sort();
                if !self.interfaces.contains(&self.interface) {
                    self.interface = self.interfaces.first().cloned().unwrap_or_default();
                }
                if self.fields[DNS].is_empty() {
                    self.fields[DNS] = fs::read_to_string("/etc/resolv.conf").unwrap_or_default().lines().filter_map(|l| l.strip_prefix("nameserver ")).collect::<Vec<_>>().join(" ");
                }
                output("/bin/ip", &["-br", "addr"]).lines().map(String::from).collect()
            }
            "Web" => output("/bin/moorust-web", &["status"]).lines().map(String::from).collect(),
            "Update" => {
                if self.fields[UPD_SOURCE].is_empty() {
                    let conf = fs::read_to_string("/etc/update.conf").unwrap_or_default();
                    self.fields[UPD_SOURCE] = conf.lines().find_map(|l| l.strip_prefix("source=")).unwrap_or("off").trim().to_string();
                }
                self.progress = fs::read_to_string(UPDATE_PROGRESS).unwrap_or_default();
                let read = |p: &str| fs::read_to_string(p).unwrap_or_default().trim().to_string();
                let release = read("/usr/lib/moorust/release");
                let value = |key: &str| release.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("?").to_string();
                let slot = read("/proc/cmdline").split_whitespace().find_map(|w| w.strip_prefix("moorust.slot=")).unwrap_or("?").to_string();
                let last = read("/var/log/update.log").lines().last().unwrap_or("none yet").to_string();
                vec![format!("Running {} (build {}), slot {}", value("version"), value("serial"), slot), format!("Last: {}", last)]
            }
            "Backup" => {
                if self.fields[AB_TARGET].is_empty() {
                    let conf = fs::read_to_string("/etc/backup.conf").unwrap_or_default();
                    let value = |key: &str| conf.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().to_string());
                    self.fields[AB_TARGET] = value("target").unwrap_or_else(|| "usb".into());
                    self.fields[AB_TIME] = value("time").unwrap_or_else(|| "02:00".into());
                    self.fields[AB_KEEP] = value("keep").unwrap_or_else(|| "7".into());
                    self.auto_when = value("schedule").unwrap_or_else(|| "off".into());
                    self.auto_same = value("same-disk").as_deref() == Some("yes");
                }
                if self.fields[FILE].is_empty() {
                    // A plugged in stick is the natural place.
                    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
                    let place = mounts.lines().filter_map(|l| l.split_whitespace().nth(1)).find(|p| p.starts_with("/media/")).unwrap_or("/data");
                    self.fields[FILE] = format!("{}/moorust-backup.tar.gz", place);
                }
                // Where it goes, how many there are, how the last one went.
                output("/bin/moorust", &["autobackup", "status"]).lines().map(String::from).collect()
            }
            "Sound" => {
                let to = moorust_sound::bluetooth::device().map_or_else(|| "the speakers".into(), |name| format!("{} (Bluetooth)", name));
                vec![format!("Volume: {}", output("/bin/sound", &["volume"]).trim()), format!("Sound goes to {}", to)]
            }
            "Screen" => {
                // Reading the backlight needs no rights; the desktop writes it.
                self.brightness = light::Backlight::find(std::path::Path::new(light::BACKLIGHTS)).and_then(|b| b.percent());
                let config = fs::read_to_string(format!("{}/.desk.conf", std::env::var("HOME").unwrap_or_default())).unwrap_or_default();
                let value = |key: &str| config.lines().find_map(|l| l.strip_prefix(key).map(str::to_string)).unwrap_or_default();
                self.night = Some(light::Schedule::parse(&value("nightlight=")));
                self.strength = value("nightlight-strength=").trim().parse().unwrap_or(light::STRENGTH);
                Vec::new()
            }
            "Printers" => {
                if self.found.is_empty() && !self.searching {
                    self.search_printers();
                }
                Vec::new()
            }
            "Remote" => {
                // What the desktop says about it (no password in there).
                let status = fs::read_to_string(crate::server::remote::STATUS).unwrap_or_default();
                let get = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("").to_string();
                vec![match get("state").as_str() {
                    "listening" => format!("On: waiting for a viewer at {}", get("address")),
                    "connected" => "On: a viewer is connected".into(),
                    "error" => format!("On, but not working: {}", get("error")),
                    _ => "Off".into(),
                }]
            }
            "Bluetooth" => {
                self.bt.look();
                self.bt.refresh(&self.fields[MINE]);
                Vec::new()
            }
            _ => Vec::new(),
        };
    }

    /// Everything on the page, with its place.
    fn widgets(&self) -> Vec<(Rect, Widget)> {
        let mut out: Vec<(Rect, Widget)> = Vec::new();
        let width = W - LEFT - 16;
        let text = |out: &mut Vec<(Rect, Widget)>, y: i32, t: String| out.push((Rect { x: LEFT, y, w: width, h: GLYPH_H }, Widget::Text(t)));
        let button = |out: &mut Vec<(Rect, Widget)>, x: i32, y: i32, w: i32, label: &str, d: Do, colour: u32| out.push((Rect { x, y, w, h: 24 }, Widget::Button(label.into(), d, colour)));
        let field = |out: &mut Vec<(Rect, Widget)>, y: i32, label: &str, i: usize, secret: bool| {
            out.push((Rect { x: LEFT, y: y + 4, w: 150, h: GLYPH_H }, Widget::Text(label.into())));
            out.push((Rect { x: LEFT + 156, y, w: 250, h: 24 }, Widget::Field(i, secret)));
        };
        let colour = |armed: bool| if armed { ui::WARN } else { ui::BUTTON };
        match PAGES[self.page] {
            "About" => {
                for (i, l) in self.lines.iter().enumerate() {
                    text(&mut out, 16 + i as i32 * 20, l.clone());
                }
                // When something misbehaves, the logs are the first place to look.
                button(&mut out, LEFT, 32 + self.lines.len() as i32 * 20, 180, "Open system logs", Do::Logs, ui::BUTTON);
            }
            "Time" => {
                text(&mut out, 16, self.lines.first().cloned().unwrap_or_default());
                for (i, zone) in self.zones.iter().skip(self.scroll).take(12).enumerate() {
                    button(&mut out, LEFT, 44 + i as i32 * 28, 260, zone, Do::Zone(zone.clone()), ui::BUTTON);
                }
            }
            "Screen" => {
                text(&mut out, 190, "Lock the screen when left alone for".into());
                for (i, (label, minutes)) in [("never", 0), ("5 min", 5), ("10 min", 10), ("30 min", 30)].into_iter().enumerate() {
                    button(&mut out, LEFT + i as i32 * 76, 212, 70, label, Do::LockAfter(minutes), ui::BUTTON);
                }
                text(&mut out, 244, "Super+L locks at once.".into());
                text(&mut out, 272, "Keyboard".into());
                for (i, name) in crate::keys::LAYOUTS.into_iter().enumerate() {
                    button(&mut out, LEFT + i as i32 * 96, 292, 90, name, Do::Keyboard(name), ui::BUTTON);
                }
                text(&mut out, 328, "Size of everything (200% needs a wide screen)".into());
                for (i, n) in [1, 2].into_iter().enumerate() {
                    button(&mut out, LEFT + i as i32 * 96, 348, 90, ["100%", "200%"][i], Do::Scale(n), ui::BUTTON);
                }
                text(&mut out, 384, "Resolution".into());
                let modes = fs::read_to_string("/run/desk/modes").unwrap_or_default();
                for (i, size) in modes.lines().take(8).enumerate() {
                    button(&mut out, LEFT + (i % 4) as i32 * 126, 404 + (i / 4) as i32 * 28, 118, size, Do::Mode(size.into()), ui::BUTTON);
                }
                text(&mut out, 16, "Desktop colour".into());
                for (i, (name, _)) in BACKGROUNDS.iter().enumerate() {
                    button(&mut out, LEFT, 40 + i as i32 * 28, 260, name, Do::Background(i), ui::BUTTON);
                }
                // Only a screen with a backlight (a laptop's, mostly) can be dimmed.
                let at = |x: i32, y: i32, w: i32| Rect { x, y, w, h: GLYPH_H };
                if let Some(percent) = self.brightness {
                    out.push((at(LIGHT_X, 16, LIGHT_W), Widget::Text(format!("Brightness  {}%", percent))));
                    out.push((Rect { x: LIGHT_X, y: 36, w: LIGHT_W, h: 28 }, Widget::Slider(percent)));
                }
                let pick = |on: bool| if on { ui::ACCENT } else { ui::BUTTON };
                out.push((at(LIGHT_X, 72, LIGHT_W), Widget::Text("Night light (warmer colours)".into())));
                let night = self.night.unwrap_or(light::Schedule::Off);
                let schedules = [("Off", light::Schedule::Off, 50), ("Always", light::Schedule::Always, 66), ("19:00-07:00", light::Schedule::Evening, LIGHT_W - 128)];
                let mut x = LIGHT_X;
                for (label, schedule, w) in schedules {
                    button(&mut out, x, 92, w, label, Do::Night(schedule), pick(night == schedule));
                    x += w + 6;
                }
                out.push((at(LIGHT_X, 126, LIGHT_W), Widget::Text("Strength".into())));
                for (i, (label, strength)) in STRENGTHS.into_iter().enumerate() {
                    button(&mut out, LIGHT_X + i as i32 * 74, 146, 68, label, Do::Strength(strength), pick(self.strength == strength));
                }
            }
            "Network" => {
                for (i, l) in self.lines.iter().take(5).enumerate() {
                    text(&mut out, 12 + i as i32 * 18, l.clone());
                }
                let mut x = LEFT;
                for name in self.interfaces.iter().take(4) {
                    button(&mut out, x, 108, 100, name, Do::Interface(name.clone()), if *name == self.interface { ui::ACCENT } else { ui::BUTTON });
                    x += 106;
                }
                button(&mut out, LEFT, 140, 180, "Automatic (DHCP)", Do::Dhcp, ui::BUTTON);
                button(&mut out, LEFT + 186, 140, 180, "Choose WiFi...", Do::Wifi, ui::BUTTON);
                field(&mut out, 178, "Address/prefix", ADDRESS, false);
                field(&mut out, 208, "Gateway", GATEWAY, false);
                button(&mut out, LEFT + 156, 238, 180, "Set fixed address", Do::Static, ui::BUTTON);
                field(&mut out, 276, "DNS servers", DNS, false);
                button(&mut out, LEFT + 156, 306, 180, "Set DNS", Do::SetDns, ui::BUTTON);
            }
            "Users" => {
                let users = moorust_users::all();
                let mut x = LEFT;
                for u in users.iter().take(8) {
                    let label = format!("{}{}", u.name, if moorust_users::is_admin(&u.name) { " *" } else { "" });
                    let w = crate::canvas::text_width(&label) + 24;
                    button(&mut out, x, 12, w, &label, Do::Select(u.name.clone()), if u.name == self.selected { ui::ACCENT } else { ui::BUTTON });
                    x += w + 6;
                }
                text(&mut out, 44, "* = administrator".into());
                if !self.selected.is_empty() && self.selected != "root" && self.selected != admin::me() {
                    button(&mut out, LEFT + 156, 40, 180, &format!("Delete {}", self.selected), Do::DeleteUser, colour(self.armed.as_deref() == Some("delete")));
                }
                text(&mut out, 76, "New user".into());
                field(&mut out, 96, "Name", NEW_NAME, false);
                field(&mut out, 126, "Password", NEW_PASS, true);
                button(&mut out, LEFT + 156, 156, 180, if self.new_admin { "[x] Administrator" } else { "[ ] Administrator" }, Do::AdminBox, ui::BUTTON);
                button(&mut out, LEFT + 342, 156, 110, "Add user", Do::AddUser, ui::ACCENT);
                text(&mut out, 200, format!("Change the password of {}", admin::me()));
                field(&mut out, 220, "New password", CHANGE, true);
                field(&mut out, 250, "Once more", CHANGE_AGAIN, true);
                button(&mut out, LEFT + 156, 280, 180, "Change password", Do::ChangePassword, ui::BUTTON);
            }
            "Timers" => {
                text(&mut out, 8, "Commands that run at set times (like cron).".into());
                let list = timers();
                if list.is_empty() {
                    text(&mut out, 34, "None yet: add one below.".into());
                }
                for (i, t) in list.iter().take(6).enumerate() {
                    let y = 30 + i as i32 * 26;
                    let picked = t.name == self.timer;
                    button(&mut out, LEFT, y, 120, &t.name, Do::PickTimer(t.name.clone()), if picked { ui::ACCENT } else { ui::BUTTON });
                    let state = if t.disabled { "off".to_string() } else { t.status.replace("waiting ", "") };
                    out.push((Rect { x: LEFT + 128, y: y + 4, w: width - 128, h: GLYPH_H }, Widget::Text(format!("{}  {}", t.when, state))));
                }
                if let Some(t) = list.iter().find(|t| t.name == self.timer) {
                    button(&mut out, LEFT, 192, 100, "Run now", Do::TimerNow, ui::BUTTON);
                    button(&mut out, LEFT + 106, 192, 100, if t.disabled { "Turn on" } else { "Turn off" }, Do::TimerToggle, ui::BUTTON);
                    button(&mut out, LEFT + 212, 192, 100, "Output", Do::TimerLogs, ui::BUTTON);
                    button(&mut out, LEFT + 318, 192, 100, "Remove", Do::TimerRemove, colour(self.armed.as_deref() == Some("timer")));
                }
                text(&mut out, 228, format!("New timer (runs as {})", admin::me()));
                field(&mut out, 248, "Name", TIMER_NAME, false);
                field(&mut out, 278, "When", TIMER_WHEN, false);
                field(&mut out, 308, "Command", TIMER_COMMAND, false);
                button(&mut out, LEFT + 156, 338, 120, "Add timer", Do::AddTimer, ui::ACCENT);
                text(&mut out, 372, "When: every 30m | at 02:00,14:30 | cron */5 * * * *".into());
            }
            "Printers" => {
                text(&mut out, 8, "Network printers need no driver (IPP Everywhere, AirPrint).".into());
                let list = print::choices(&print::conf::Conf::load(), &self.found);
                if list.is_empty() {
                    text(&mut out, 34, if self.searching { "Searching the network...".into() } else { "None found: add one by its address below.".into() });
                }
                for (i, p) in list.iter().take(5).enumerate() {
                    let y = 28 + i as i32 * 26;
                    let label = if p.saved {
                        format!("{}{}", if p.default { "* " } else { "" }, p.name)
                    } else {
                        // Names are the printer's own choice: the address tells them apart.
                        let name: String = p.name.chars().take(22).collect();
                        format!("{} (found at {})", name, print::short_address(&p.uri))
                    };
                    button(&mut out, LEFT, y, width - 130, &label, Do::PickPrinter(p.uri.clone()), if p.uri == self.printer { ui::ACCENT } else { ui::BUTTON });
                }
                button(&mut out, LEFT + width - 120, 28, 120, if self.searching { "Searching" } else { "Search" }, Do::SearchPrinters, ui::BUTTON);
                if let Some(p) = list.iter().find(|p| p.uri == self.printer) {
                    button(&mut out, LEFT, 164, 90, "Status", Do::PrinterStatus, ui::BUTTON);
                    button(&mut out, LEFT + 96, 164, 110, "Test page", Do::TestPage, ui::BUTTON);
                    if p.saved {
                        if !p.default {
                            button(&mut out, LEFT + 212, 164, 110, "Default", Do::DefaultPrinter, ui::BUTTON);
                        }
                        button(&mut out, LEFT + 328, 164, 90, "Remove", Do::RemovePrinter, colour(self.armed.as_deref() == Some("printer")));
                    }
                }
                field(&mut out, 198, "Name", PRINTER_NAME, false);
                field(&mut out, 228, "Address", PRINTER_ADDRESS, false);
                button(&mut out, LEFT + 156, 258, 130, "Save printer", Do::AddPrinter, ui::ACCENT);
                for (i, l) in self.printer_lines.iter().take(5).enumerate() {
                    text(&mut out, 292 + i as i32 * 18, l.clone());
                }
            }
            "Bluetooth" => {
                for item in self.bt.items(LEFT, width) {
                    match item {
                        crate::bluetooth::Item::Text(r, t) => out.push((r, Widget::Text(t))),
                        crate::bluetooth::Item::Button(r, label, act, c) => out.push((r, Widget::Button(label, Do::Bt(act), c))),
                    }
                }
            }
            "Sound" => {
                text(&mut out, 16, self.lines.first().cloned().unwrap_or_default());
                for (i, (label, what)) in [("Quieter", "-10"), ("Louder", "+10"), ("Mute", "mute"), ("Unmute", "unmute"), ("Test tone", "test")].into_iter().enumerate() {
                    button(&mut out, LEFT, 44 + i as i32 * 30, 200, label, Do::Sound(what), ui::BUTTON);
                }
                text(&mut out, 200, self.lines.get(1).cloned().unwrap_or_default());
                text(&mut out, 222, "Web pages have no sound yet.".into());
                text(&mut out, 240, "WAV files: sound play FILE".into());
            }
            "Update" => {
                for (i, l) in self.lines.iter().take(2).enumerate() {
                    text(&mut out, 8 + i as i32 * 18, l.clone());
                }
                text(&mut out, 52, "Update source: a web address, or usb".into());
                out.push((Rect { x: LEFT, y: 70, w: W - LEFT - 16, h: 24 }, Widget::Field(UPD_SOURCE, false)));
                button(&mut out, LEFT, 102, 70, "Save", Do::UpdateSave, ui::BUTTON);
                button(&mut out, LEFT + 76, 102, 170, "Check for update", Do::UpdateCheck, ui::BUTTON);
                button(&mut out, LEFT + 252, 102, 150, "Install update", Do::UpdateInstall, ui::ACCENT);
                let shown = progress_lines(&self.progress);
                text(&mut out, 138, self.update_note.clone());
                for (i, l) in shown.iter().enumerate() {
                    text(&mut out, 160 + i as i32 * 18, l.clone());
                }
                if self.progress.starts_with("done ") {
                    button(&mut out, LEFT, 202, 200, "Restart now", Do::UpdateRestart, colour(self.armed.as_deref() == Some("update-restart")));
                }
                text(&mut out, 248, "Or install a signed file or web address:".into());
                out.push((Rect { x: LEFT, y: 268, w: W - LEFT - 16, h: 24 }, Widget::Field(SOURCE, false)));
                button(&mut out, LEFT, 300, 200, "Install and restart", Do::Update, ui::BUTTON);
                text(&mut out, 336, "Only images signed with this system's key, and".into());
                text(&mut out, 354, "never older ones. If the new version does not".into());
                text(&mut out, 372, "start, the old one comes back by itself.".into());
            }
            "Backup" => {
                text(&mut out, 8, "Automatic backup: accounts, settings, homes, browser profiles.".into());
                field(&mut out, 28, "Save to", AB_TARGET, false);
                button(&mut out, LEFT + 412, 28, 80, "A stick", Do::AutoUsb, ui::BUTTON);
                text(&mut out, 62, "When".into());
                for (i, (label, what)) in [("Off", "off"), ("Daily", "daily"), ("Weekly", "weekly")].into_iter().enumerate() {
                    button(&mut out, LEFT + 156 + i as i32 * 84, 58, 78, label, Do::AutoWhen(what), if self.auto_when == what { ui::ACCENT } else { ui::BUTTON });
                }
                field(&mut out, 88, "Time (HH:MM)", AB_TIME, false);
                field(&mut out, 118, "Keep the last", AB_KEEP, false);
                let same = if self.auto_same { "Same disk allowed: yes" } else { "Same disk allowed: no" };
                button(&mut out, LEFT, 148, 250, same, Do::AutoSameDisk, if self.auto_same { ui::WARN } else { ui::BUTTON });
                button(&mut out, LEFT, 178, 90, "Save", Do::AutoSave, ui::ACCENT);
                button(&mut out, LEFT + 96, 178, 120, "Back up now", Do::AutoNow, ui::BUTTON);
                button(&mut out, LEFT + 222, 178, 150, "Restore latest", Do::AutoRestore, colour(self.armed.as_deref() == Some("auto-restore")));
                for (i, l) in self.lines.iter().skip(3).take(4).enumerate() {
                    text(&mut out, 210 + i as i32 * 17, l.clone());
                }
                text(&mut out, 280, "Backups are encrypted. LOSE THE KEY = LOSE THE BACKUPS.".into());
                button(&mut out, LEFT, 298, 100, if self.armed.as_deref() == Some("make-key") { "Replace key" } else { "Make a key" }, Do::AutoMakeKey, colour(self.armed.as_deref() == Some("make-key")));
                button(&mut out, LEFT + 106, 298, 100, "Show key", Do::AutoShowKey, ui::BUTTON);
                button(&mut out, LEFT + 212, 298, 150, "Server SSH key", Do::AutoServerKey, ui::BUTTON);
                button(&mut out, LEFT + 368, 298, 120, "Trust server", Do::AutoTrust, colour(self.armed.as_deref() == Some("trust")));
                text(&mut out, 330, "Save to: usb, /folder, or sftp://user@host/folder".into());
                out.push((Rect { x: LEFT, y: 350, w: W - LEFT - 16, h: 24 }, Widget::Field(FILE, false)));
                button(&mut out, LEFT, 380, 150, "Back up", Do::Backup, ui::BUTTON);
                button(&mut out, LEFT + 160, 380, 150, "Restore", Do::Restore, colour(self.armed.as_deref() == Some("restore")));
                text(&mut out, 336 - 2, "".into());
            }
            "Remote" => {
                let on = self.lines.first().is_some_and(|l| l.starts_with("On"));
                let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
                text(&mut out, 16, format!("Remote screen: {}", self.lines.first().cloned().unwrap_or_default()));
                text(&mut out, 44, "See and control this screen from another computer (VNC).".into());
                text(&mut out, 64, "It listens on this computer only. On the other one, run:".into());
                text(&mut out, 88, format!("  ssh -L 5900:127.0.0.1:5900 root@{}", host.trim()));
                text(&mut out, 108, "then open a VNC viewer at localhost:5900.".into());
                button(&mut out, LEFT, 140, 150, if on { "Turn off" } else { "Turn on" }, Do::Remote(if on { "off" } else { "on" }), if on { ui::ACCENT } else { ui::BUTTON });
                if self.lines.first().is_some_and(|l| l.contains("viewer is connected")) {
                    button(&mut out, LEFT + 160, 140, 180, "Disconnect viewer", Do::Remote("disconnect"), ui::WARN);
                }
                button(&mut out, LEFT, 180, 150, "Show password", Do::Remote("show"), ui::BUTTON);
                button(&mut out, LEFT + 160, 180, 150, "New password", Do::Remote("newpass"), ui::BUTTON);
                if !self.shown.is_empty() {
                    text(&mut out, 216, format!("Password: {}", self.shown));
                }
                text(&mut out, 252, "The login screen and the lock stay: the viewer".into());
                text(&mut out, 272, "sees them and types the account password there.".into());
                text(&mut out, 292, "A red bar on this screen shows while someone watches.".into());
            }
            "Web" => {
                // The admin panel in a browser: off until switched on; only this computer's
                // own address, reached through an SSH tunnel.
                let on = self.lines.first().is_some_and(|l| l.contains(": on"));
                for (i, l) in self.lines.iter().take(8).enumerate() {
                    text(&mut out, 16 + i as i32 * 20, l.clone());
                }
                let (label, what) = if on { ("Turn off", false) } else { ("Turn on", true) };
                button(&mut out, LEFT, 200, 180, label, Do::Web(what), if on { ui::BUTTON } else { ui::ACCENT });
            }
            _ => {
                text(&mut out, 16, "Press a button twice to confirm.".into());
                for (i, (label, what)) in [("Restart", "restart"), ("Shut down", "off")].into_iter().enumerate() {
                    button(&mut out, LEFT, 44 + i as i32 * 30, 260, label, Do::Power(what), colour(self.armed.as_deref() == Some(what)));
                }
            }
        }
        // Changing the system takes an administrator's own password.
        if !admin::am_root() && matches!(PAGES[self.page], "Time" | "Network" | "Bluetooth" | "Users" | "Timers" | "Printers" | "Remote" | "Web" | "Backup" | "Update") {
            field(&mut out, H - 72, "Your password", MINE, true);
        }
        out
    }

    fn report(&mut self, result: Result<String, String>, done: &str) {
        let said = match result {
            Ok(s) if s.is_empty() => done.to_string(),
            Ok(s) => s,
            Err(e) => e,
        };
        self.reload();
        self.message = said;
    }

    /// `moorust WHAT FIELD` in a terminal: to watch it, and to type the password there.
    fn in_terminal(&mut self, what: &str, field: usize) {
        let value = self.fields[field].trim().to_string();
        if value.is_empty() {
            self.message = "give the file first".into();
            return;
        }
        let quoted = format!("'{}'", value.replace('\'', "'\\''"));
        let sudo = if admin::am_root() { "" } else { "sudo " };
        let after = if what == "update" { " --reboot" } else { "" };
        let command = format!("{}moorust {} {}{}; echo; echo Press Enter to close; read answer", sudo, what, quoted, after);
        if let Err(e) = ipc::open(&["term", &command]) {
            self.message = e;
        }
    }

    /// Run `work` in a thread; what it returns shows up through `ready`.
    fn in_background(&mut self, work: impl FnOnce() -> PrinterNews + Send + 'static) {
        let tx = self.news.get_or_insert_with(channel).0.clone();
        self.waiting += 1;
        std::thread::spawn(move || drop(tx.send(work())));
    }

    fn search_printers(&mut self) {
        self.searching = true;
        self.in_background(|| PrinterNews::Found(print::mdns::browse(Duration::from_secs(3))));
    }

    fn act(&mut self, what: Do) {
        let mine = self.fields[MINE].clone();
        if !matches!(what, Do::DeleteUser | Do::Power(_) | Do::Restore | Do::AutoRestore | Do::AutoMakeKey | Do::AutoTrust | Do::UpdateRestart | Do::TimerRemove | Do::RemovePrinter) {
            self.armed = None;
        }
        match what {
            Do::Zone(zone) => {
                let r = as_root(&mine, &["/bin/timezone", &zone], "");
                self.report(r, "time zone set");
            }
            Do::Background(i) => {
                self.message = save_setting("background", BACKGROUNDS[i].0).map_or_else(|e| e, |()| "changed".into());
            }
            Do::LockAfter(minutes) => {
                self.message = save_setting("lock", &minutes.to_string()).map_or_else(|e| e, |()| "saved".into());
            }
            Do::Night(schedule) => {
                self.night = Some(schedule);
                self.message = save_setting("nightlight", schedule.name()).and_then(|()| ipc::night_light_changed()).map_or_else(|e| e, |()| "night light saved".into());
            }
            Do::Strength(strength) => {
                self.strength = strength;
                self.message = save_setting("nightlight-strength", &strength.to_string()).and_then(|()| ipc::night_light_changed()).map_or_else(|e| e, |()| "night light saved".into());
            }
            Do::Mode(size) => self.message = save_setting("mode", &size).map_or_else(|e| e, |()| "changes in a few seconds".into()),
            Do::Scale(n) => self.message = save_setting("scale", &n.to_string()).map_or_else(|e| e, |()| "changes in a few seconds".into()),
            Do::Keyboard(name) => {
                crate::keys::set_layout(name);
                self.message = save_setting("keyboard", name).map_or_else(|e| e, |()| "saved: applies to windows opened from now".into());
            }
            Do::Sound(what) => {
                let r = match what {
                    "test" => admin::feed("/bin/sound", &["test"], ""),
                    "mute" | "unmute" => admin::feed("/bin/sound", &[what], ""),
                    step => admin::feed("/bin/sound", &["volume", step], ""),
                };
                if let Some(level) = output("/bin/sound", &["volume"]).split('%').next().and_then(|v| v.trim().parse::<u32>().ok()) {
                    let _ = save_setting("volume", &level.to_string());
                }
                self.report(r, "done");
            }
            Do::Interface(name) => self.interface = name,
            Do::Dhcp => {
                let r = as_root(&mine, &["/bin/netctl", "set-dhcp", &self.interface], "");
                self.report(r, "asking the network for an address");
            }
            Do::Static => {
                let (address, gateway) = (self.fields[ADDRESS].clone(), self.fields[GATEWAY].clone());
                if !address.contains('/') {
                    self.message = "write the address like 192.168.1.20/24".into();
                    return;
                }
                let mut args = vec!["/bin/netctl", "set-ip", &self.interface, &address];
                if !gateway.is_empty() {
                    args.push(&gateway);
                }
                let r = as_root(&mine, &args, "");
                self.report(r, "address set");
            }
            Do::SetDns => {
                let dns = self.fields[DNS].clone();
                let mut args = vec!["/bin/netctl", "set-dns"];
                args.extend(dns.split_whitespace());
                let r = as_root(&mine, &args, "");
                self.report(r, "DNS set");
            }
            Do::Wifi => {
                if let Err(e) = ipc::open(&["network"]) {
                    self.message = e;
                }
            }
            Do::Logs => {
                if let Err(e) = ipc::open(&["logs"]) {
                    self.message = e;
                }
            }
            Do::Select(name) => self.selected = name,
            Do::AdminBox => self.new_admin = !self.new_admin,
            Do::AddUser => {
                let (name, password) = (self.fields[NEW_NAME].clone(), self.fields[NEW_PASS].clone());
                if !moorust_users::valid_name(&name) {
                    self.message = "names: small letters, digits, _ and -, starting with a letter".into();
                    return;
                }
                if password.chars().count() < moorust_users::MIN_PASSWORD {
                    self.message = format!("the password needs {} characters or more", moorust_users::MIN_PASSWORD);
                    return;
                }
                let mut args = vec!["/bin/adduser"];
                if self.new_admin {
                    args.push("--admin");
                }
                args.push(&name);
                let r = as_root(&mine, &args, "").and_then(|_| as_root(&mine, &["/bin/passwd", &name], &format!("{}\n{}\n", password, password)));
                if r.is_ok() {
                    self.fields[NEW_NAME].clear();
                    self.fields[NEW_PASS].clear();
                }
                self.report(r.map(|_| String::new()), &format!("{} can log in now", name));
            }
            Do::DeleteUser => {
                if self.armed.as_deref() != Some("delete") {
                    self.armed = Some("delete".into());
                    self.message = "press again to delete (the files are kept)".into();
                    return;
                }
                self.armed = None;
                let r = as_root(&mine, &["/bin/deluser", &self.selected], "");
                self.selected.clear();
                self.report(r, "deleted");
            }
            Do::ChangePassword => {
                let (new, again) = (self.fields[CHANGE].clone(), self.fields[CHANGE_AGAIN].clone());
                if new != again {
                    self.message = "the two are not the same".into();
                    return;
                }
                let r = if admin::am_root() {
                    admin::feed("/bin/passwd", &["root"], &format!("{}\n{}\n", new, new))
                } else if mine.is_empty() {
                    Err("type your current password below".into())
                } else {
                    admin::feed("/bin/mypasswd", &["-S"], &format!("{}\n{}\n", mine, new))
                };
                if r.is_ok() {
                    for i in [CHANGE, CHANGE_AGAIN, MINE] {
                        self.fields[i].clear();
                    }
                }
                self.report(r, "password changed");
            }
            Do::Backup => self.in_terminal("backup", FILE),
            Do::Restore => {
                if self.armed.as_deref() != Some("restore") {
                    self.armed = Some("restore".into());
                    self.message = "press again: files of the same name are replaced".into();
                    return;
                }
                self.armed = None;
                self.in_terminal("restore", FILE);
            }
            Do::AutoWhen(when) => self.auto_when = when.into(),
            Do::AutoSameDisk => self.auto_same = !self.auto_same,
            Do::AutoUsb => self.fields[AB_TARGET] = "usb".into(),
            Do::AutoSave => {
                let f = |i: usize| self.fields[i].trim().to_string();
                let (target, time, keep) = (format!("target={}", f(AB_TARGET)), format!("time={}", f(AB_TIME)), format!("keep={}", f(AB_KEEP)));
                let (when, same) = (format!("schedule={}", self.auto_when), format!("same-disk={}", if self.auto_same { "yes" } else { "no" }));
                let r = as_root(&mine, &["/bin/moorust", "autobackup", "set", &target, &when, &time, &keep, &same], "");
                self.report(r.map(|_| String::new()), "backup settings saved");
            }
            Do::AutoNow => {
                if mine.is_empty() && !admin::am_root() {
                    self.message = "type your password below first".into();
                    return;
                }
                self.message = "backing up...".into();
                self.in_background(move || {
                    let r = as_root(&mine, &["/bin/moorust", "autobackup", "run"], "");
                    PrinterNews::Reload(match r {
                        Ok(_) => "backup made and checked".into(),
                        Err(e) => e.lines().last().unwrap_or("backup failed").to_string(),
                    })
                });
            }
            Do::AutoMakeKey => {
                let replace = std::path::Path::new("/etc/backup.key").exists();
                if replace && self.armed.as_deref() != Some("make-key") {
                    self.armed = Some("make-key".into());
                    self.message = "press again: backups made with the old key cannot be opened with the new one".into();
                    return;
                }
                self.armed = None;
                let mut args = vec!["/bin/moorust", "autobackup", "key", "generate"];
                if replace {
                    args.push("--replace");
                }
                match as_root(&mine, &args, "") {
                    Ok(key) => self.message = format!("KEY {} : write it down, keep it elsewhere", key),
                    Err(e) => self.message = e,
                }
            }
            Do::AutoShowKey => {
                self.message = match as_root(&mine, &["/bin/moorust", "autobackup", "key", "show"], "") {
                    Ok(key) => format!("KEY {} : without it the backups cannot be opened", key),
                    Err(e) => e,
                };
            }
            Do::AutoServerKey => {
                self.message = match as_root(&mine, &["/bin/moorust", "autobackup", "sftp-key"], "") {
                    Ok(key) => format!("add to the server's authorized_keys: {}", key),
                    Err(e) => e,
                };
            }
            Do::AutoTrust => {
                // First the fingerprint, to compare with the server's; the second press pins it.
                let confirm = self.armed.as_deref() == Some("trust");
                self.armed = None;
                let r = as_root(&mine, &["/bin/moorust", "autobackup", "sftp-trust", if confirm { "--yes" } else { "--show" }], "");
                self.message = match r {
                    Ok(said) => said,
                    Err(e) if e.contains("not trusted yet") || e.contains("not known") => {
                        self.armed = Some("trust".into());
                        format!("{} - compare it with the server's, then press Trust server again", e)
                    }
                    Err(e) => e,
                };
            }
            Do::AutoRestore => {
                if self.armed.as_deref() != Some("auto-restore") {
                    self.armed = Some("auto-restore".into());
                    self.message = "press again: files of the same name are replaced".into();
                    return;
                }
                self.armed = None;
                self.message = "restoring...".into();
                self.in_background(move || {
                    let r = as_root(&mine, &["/bin/moorust", "autobackup", "restore"], "");
                    PrinterNews::Reload(match r {
                        Ok(_) => "restored; restart to apply the settings".into(),
                        Err(e) => e.lines().last().unwrap_or("restore failed").to_string(),
                    })
                });
            }
            Do::UpdateSave => {
                let value = self.fields[UPD_SOURCE].trim().to_string();
                let r = as_root(&mine, &["/bin/moorust", "update", "source", &value], "");
                self.report(r.map(|_| String::new()), "update source saved");
            }
            Do::UpdateCheck | Do::UpdateInstall => {
                if mine.is_empty() && !admin::am_root() {
                    self.message = "type your password below first".into();
                    return;
                }
                let install = what == Do::UpdateInstall;
                self.message = if install { "installing...".into() } else { "checking...".into() };
                self.update_note.clear();
                if install {
                    let _ = fs::remove_file(UPDATE_PROGRESS);
                    self.progress.clear();
                }
                self.in_background(move || {
                    let r = as_root(&mine, &["/bin/moorust", "update", if install { "apply" } else { "check" }], "");
                    let said = match r {
                        Ok(o) => o.lines().last().unwrap_or("done").to_string(),
                        Err(e) => e.lines().last().unwrap_or("failed").to_string(),
                    };
                    PrinterNews::Updated(said)
                });
            }
            Do::UpdateRestart => {
                if self.armed.as_deref() != Some("update-restart") {
                    self.armed = Some("update-restart".into());
                    self.message = "press again to restart into the new version".into();
                } else if let Err(e) = ipc::power("restart") {
                    self.message = e;
                }
            }
            Do::Update => self.in_terminal("update", SOURCE),
            Do::PickTimer(name) => self.timer = name,
            Do::TimerNow => {
                let r = as_root(&mine, &["/bin/service", "start", &self.timer], "");
                self.report(r, "started");
            }
            Do::TimerToggle => {
                let off = fs::metadata(format!("/etc/services/{}.disabled", self.timer)).is_ok();
                let r = as_root(&mine, &["/bin/service", if off { "enable" } else { "disable" }, &self.timer], "");
                self.report(r, "done");
            }
            Do::TimerLogs => {
                let command = format!("service logs -n 200 {}; echo; echo Press Enter to close; read answer", self.timer);
                if let Err(e) = ipc::open(&["term", &command]) {
                    self.message = e;
                }
            }
            Do::TimerRemove => {
                if self.armed.as_deref() != Some("timer") {
                    self.armed = Some("timer".into());
                    self.message = format!("press again to remove {}", self.timer);
                    return;
                }
                self.armed = None;
                let r = as_root(&mine, &["/bin/service", "remove", &self.timer], "");
                self.timer.clear();
                self.report(r, "removed");
            }
            Do::AddTimer => {
                let (name, when, command) = (self.fields[TIMER_NAME].trim().to_string(), self.fields[TIMER_WHEN].clone(), self.fields[TIMER_COMMAND].trim().to_string());
                let Some((option, value)) = when_options(&when) else {
                    self.message = "When: every 30m, at 02:00 or cron */5 * * * *".into();
                    return;
                };
                if name.is_empty() || command.is_empty() {
                    self.message = "give a name and a command".into();
                    return;
                }
                let me = admin::me();
                let mut args = vec!["/bin/service", "add", &name, &option, &value];
                if me != "root" {
                    args.extend(["--user", &me]);
                }
                args.extend(["--", &command]);
                let r = as_root(&mine, &args, "");
                if r.is_ok() {
                    for i in [TIMER_NAME, TIMER_WHEN, TIMER_COMMAND] {
                        self.fields[i].clear();
                    }
                    self.timer = name;
                }
                self.report(r, "added");
            }
            Do::PickPrinter(uri) => {
                // A found printer fills in the form, ready to be saved under a short name.
                if let Some(f) = self.found.iter().find(|f| f.uri() == uri) {
                    self.fields[PRINTER_NAME] = free_name(&print::conf::Conf::load(), &printer_name(&f.name), &uri);
                    self.fields[PRINTER_ADDRESS] = uri.clone();
                }
                self.printer_lines.clear();
                self.printer = uri;
            }
            Do::SearchPrinters => {
                if !self.searching {
                    self.search_printers();
                }
            }
            Do::PrinterStatus => {
                let uri = self.printer.clone();
                self.message = "asking the printer...".into();
                self.in_background(move || {
                    let (said, lines) = printer_report(&uri);
                    PrinterNews::Said(said, lines)
                });
            }
            Do::TestPage => {
                let uri = self.printer.clone();
                let name = print::choices(&print::conf::Conf::load(), &self.found).into_iter().find(|p| p.uri == uri).map_or_else(|| uri.clone(), |p| p.name);
                self.message = "sending a test page...".into();
                self.in_background(move || match print::test_page(&name, &uri) {
                    Ok(id) => PrinterNews::Said(format!("test page sent (job {})", id), Vec::new()),
                    Err(e) => PrinterNews::Said(e, Vec::new()),
                });
            }
            Do::DefaultPrinter | Do::RemovePrinter => {
                let conf = print::conf::Conf::load();
                let Some((name, _)) = conf.printers.iter().find(|(_, u)| *u == self.printer) else { return };
                let name = name.clone();
                if what == Do::RemovePrinter && self.armed.as_deref() != Some("printer") {
                    self.armed = Some("printer".into());
                    self.message = format!("press again to remove {}", name);
                    return;
                }
                self.armed = None;
                let verb = if what == Do::RemovePrinter { "remove" } else { "default" };
                let r = as_root(&mine, &["/bin/print", verb, &name], "");
                self.report(r, "done");
            }
            Do::AddPrinter => {
                let (name, address) = (self.fields[PRINTER_NAME].trim().to_string(), self.fields[PRINTER_ADDRESS].trim().to_string());
                if !print::conf::valid_name(&name) || address.is_empty() {
                    self.message = "give a short name (letters, digits, -) and the address".into();
                    return;
                }
                let r = as_root(&mine, &["/bin/print", "add", &name, &address], "");
                if r.is_ok() {
                    if let Ok(uri) = print::client::normalize(&address) {
                        self.printer = uri;
                    }
                    self.fields[PRINTER_NAME].clear();
                    self.fields[PRINTER_ADDRESS].clear();
                }
                self.report(r, "saved");
            }
            Do::Bt(act) => {
                if let Some(note) = self.bt.act(act, &mine) {
                    self.message = note;
                }
            }
            Do::Remote(what) => {
                let args: &[&str] = match what {
                    "show" => &["/bin/desk", "remote", "password"],
                    "newpass" => &["/bin/desk", "remote", "password", "new"],
                    other => &["/bin/desk", "remote", other],
                };
                let r = as_root(&mine, args, "");
                if matches!(what, "show" | "newpass") {
                    self.shown = r.clone().unwrap_or_default();
                    self.message = r.err().unwrap_or_else(|| if what == "show" { "type it into the viewer".into() } else { "new password: viewers must use it".into() });
                    return;
                }
                // The desktop notices the change within a second.
                std::thread::sleep(std::time::Duration::from_millis(1500));
                self.report(r.map(|_| String::new()), if what == "on" { "on: waiting for a viewer" } else { "done" });
            }
            Do::Web(on) => {
                let r = as_root(&mine, &["/bin/moorust-web", if on { "on" } else { "off" }], "");
                self.report(r, if on { "MooRust Web is on" } else { "MooRust Web is off" });
            }
            Do::Power(how) => {
                if self.armed.as_deref() != Some(how) {
                    self.armed = Some(how.into());
                } else if let Err(e) = ipc::power(how) {
                    self.message = e;
                }
            }
        }
    }
}

impl App for Settings {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Settings".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        c.fill(0, 0, SIDE, H, ui::BAR);
        for (i, name) in PAGES.iter().enumerate() {
            ui::button(c, side(i), name, if i == self.page { ui::ACCENT } else { ui::BUTTON });
        }
        for (r, w) in self.widgets() {
            let room = (r.w / glyph_w()).max(0) as usize;
            match w {
                Widget::Text(t) => c.text(r.x, r.y, &ui::clip(&t, room), ui::TEXT),
                Widget::Button(label, d, colour) => {
                    ui::button(c, r, &label, colour);
                    if let Do::Background(i) = d {
                        c.fill(r.x + 6, r.y + 5, 14, 14, BACKGROUNDS[i].1);
                    }
                }
                Widget::Slider(percent) => {
                    // As the panel's volume: a track, the part up to the level, a knob.
                    let (tx, tw, ty) = (r.x + 10, r.w - 20, r.y + r.h / 2 - 3);
                    c.round(tx, ty, tw, 6, 3, 0x474747);
                    let filled = tw * percent as i32 / 100;
                    c.round(tx, ty, filled.max(6), 6, 3, ui::ACCENT);
                    c.circle(tx + filled, ty + 3, 9, if self.sliding { 0xffffff } else { 0xdadada });
                }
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
        c.text(LEFT, H - 28, &ui::clip(&self.message, ((W - LEFT - 8) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        let fields: Vec<usize> = self.widgets().iter().filter_map(|(_, w)| if let Widget::Field(i, _) = w { Some(*i) } else { None }).collect();
        // Tab walks the fields, or the pages when there are none.
        if p.code == 15 {
            if fields.is_empty() {
                self.show((self.page + 1) % PAGES.len());
            } else {
                let next = self.focus.and_then(|f| fields.iter().position(|&i| i == f)).map_or(0, |k| (k + 1) % fields.len());
                self.focus = Some(fields[next]);
            }
            return;
        }
        let Some(f) = self.focus else { return };
        match bytes_for(p.code, p.mods, p.locked, false)[..] {
            [0x7f] => {
                self.fields[f].pop();
            }
            [b] if (32..127).contains(&b) && self.fields[f].len() < 128 => self.fields[f].push(b as char),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if let Some(i) = (0..PAGES.len()).find(|&i| side(i).has(x, y)) {
            return self.show(i);
        }
        let hit = self.widgets().into_iter().find(|(r, w)| r.has(x, y) && !matches!(w, Widget::Text(_)));
        match hit {
            Some((r, Widget::Slider(_))) => {
                self.sliding = true;
                self.slide_to(r, x);
            }
            Some((_, Widget::Field(i, _))) => self.focus = Some(i),
            Some((_, Widget::Button(_, d, _))) => self.act(d),
            _ => self.focus = None,
        }
    }

    fn motion(&mut self, x: i32, _: i32) {
        if self.sliding {
            if let Some(r) = self.slider() {
                self.slide_to(r, x);
            }
        }
    }

    fn release(&mut self, _: i32, _: i32) {
        // Kept for the next login once the slider is let go, not at every step of a drag.
        if std::mem::take(&mut self.sliding) {
            if let Some(percent) = self.brightness {
                self.message = save_setting("brightness", &percent.to_string()).map_or_else(|e| e, |()| "brightness saved".into());
            }
        }
    }

    fn tick(&self) -> Option<Duration> {
        let printers = (self.waiting > 0).then(|| Duration::from_millis(200));
        match (printers, self.bt.tick()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn ready(&mut self) -> bool {
        let mut changed = self.bt.ready();
        if changed {
            if let Some(m) = self.bt.take_message() {
                self.message = m;
            }
            // After pairing, connecting or removing: the paired list again.
            if self.bt.take_stale() {
                self.bt.refresh(&self.fields[MINE]);
            }
        }
        // While an install runs, its progress file is what the page shows.
        if self.waiting > 0 && PAGES[self.page] == "Update" {
            let now = fs::read_to_string(UPDATE_PROGRESS).unwrap_or_default();
            if now != self.progress {
                (self.progress, changed) = (now, true);
            }
        }
        let Some((_, rx)) = &self.news else { return changed };
        let mut again = None;
        while let Ok(news) = rx.try_recv() {
            (self.waiting, changed) = (self.waiting.saturating_sub(1), true);
            match news {
                PrinterNews::Found(Ok(found)) => (self.found, self.searching) = (found, false),
                PrinterNews::Found(Err(e)) => (self.message, self.searching) = (e, false),
                PrinterNews::Reload(said) => again = Some(said),
                PrinterNews::Updated(said) => {
                    self.update_note = said;
                    self.message.clear();
                    again = Some(String::new());
                }
                PrinterNews::Said(said, lines) => {
                    self.message = said;
                    if !lines.is_empty() {
                        self.printer_lines = lines;
                    }
                }
            }
        }
        if let Some(said) = again {
            self.reload();
            self.message = said;
        }
        changed
    }

    fn scroll(&mut self, steps: i32) {
        // Over the Screen page the wheel moves the brightness, a step at a time.
        if PAGES[self.page] == "Screen" {
            if let Some(percent) = self.brightness {
                let mut next = percent;
                for _ in 0..steps.unsigned_abs() {
                    next = light::step(next, steps < 0);
                }
                self.set_brightness(next);
                let _ = save_setting("brightness", &next.to_string());
            }
            return;
        }
        let len = self.zones.len().saturating_sub(12);
        self.scroll = (self.scroll as i64 + steps as i64 * 3).clamp(0, len as i64) as usize;
    }
}

impl Settings {
    fn slider(&self) -> Option<Rect> {
        self.widgets().into_iter().find_map(|(r, w)| matches!(w, Widget::Slider(_)).then_some(r))
    }

    /// The slider taken to `x`: the nearest step of five, and the desktop told at once.
    fn slide_to(&mut self, r: Rect, x: i32) {
        let (tx, tw) = (r.x + 10, (r.w - 20).max(1));
        let raw = ((x - tx).clamp(0, tw) * 100 + tw / 2) / tw;
        let percent = ((raw as u32 + light::STEP / 2) / light::STEP * light::STEP).clamp(light::LOWEST, 100);
        if Some(percent) != self.brightness {
            self.set_brightness(percent);
        }
    }

    fn set_brightness(&mut self, percent: u32) {
        self.brightness = Some(percent);
        if let Err(e) = ipc::brightness(percent) {
            self.message = e;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::progress_lines;

    #[test]
    fn progress_is_shown_as_a_bar_and_a_result() {
        assert!(progress_lines("").is_empty());
        let l = progress_lines("downloading 50 50 of 100 MiB\n");
        assert_eq!(l, ["downloading [##########----------] 50%", "50 of 100 MiB"]);
        assert_eq!(progress_lines("downloading 999 x").len(), 2);
        assert_eq!(progress_lines("done 100 1.0 is ready"), ["Ready: 1.0 is ready"]);
        assert_eq!(progress_lines("failed 0 not signed"), ["Failed: not signed"]);
    }
}
