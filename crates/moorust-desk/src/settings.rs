//! Settings: the system at a glance, time zone, background and power.

use std::fs;
use std::process::{Command, Stdio};

use crate::app::{App, Press};
use crate::canvas::{Canvas, GLYPH_H};
use crate::ui::{self, Rect};

const W: i32 = 600;
const H: i32 = 440;
const SIDE: i32 = 130;
const PAGES: [&str; 5] = ["About", "Time", "Background", "Network", "Power"];
pub const CONFIG: &str = "/etc/desk.conf";
pub const BACKGROUNDS: [(&str, u32); 5] = [("Blue", 0x1d2b3a), ("Green", 0x1c3326), ("Purple", 0x2c2140), ("Red", 0x3a1d22), ("Grey", 0x2a2c30)];

fn output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned())
        .unwrap_or_else(|e| e.to_string())
}

#[derive(Default)]
pub struct Settings {
    page: usize,
    lines: Vec<String>,
    zones: Vec<String>,
    scroll: usize,
    message: String,
    /// A power button pressed once.
    armed: Option<usize>,
}

fn side(i: usize) -> Rect {
    Rect { x: 8, y: 8 + i as i32 * 32, w: SIDE - 16, h: 26 }
}

fn choice(i: usize) -> Rect {
    Rect { x: SIDE + 16, y: 64 + i as i32 * 26, w: 240, h: 22 }
}

impl Settings {
    pub fn new() -> Settings {
        let mut s = Settings::default();
        s.show(0);
        s
    }

    fn show(&mut self, page: usize) {
        (self.page, self.scroll, self.armed) = (page, 0, None);
        self.message.clear();
        self.lines = match PAGES[page] {
            "About" => {
                let read = |p: &str| fs::read_to_string(p).unwrap_or_default().trim().to_string();
                let memory = read("/proc/meminfo");
                let mem = |key: &str| memory.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024;
                let cpus = read("/proc/cpuinfo");
                vec![
                    "MooRust desktop".into(),
                    String::new(),
                    format!("Computer name : {}", read("/proc/sys/kernel/hostname")),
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
            "Background" => vec!["Pick the desktop colour".into()],
            "Network" => output("/bin/ifconfig", &[]).lines().map(String::from).collect(),
            _ => vec!["Press a button twice to confirm.".into()],
        };
    }

    fn choices(&self) -> Vec<String> {
        match PAGES[self.page] {
            "Time" => self.zones.iter().skip(self.scroll).take(13).cloned().collect(),
            "Background" => BACKGROUNDS.iter().map(|b| b.0.to_string()).collect(),
            "Network" => vec![],
            "Power" => vec!["Restart".into(), "Shut down".into()],
            _ => vec![],
        }
    }

    fn pick(&mut self, i: usize) {
        match PAGES[self.page] {
            "Time" => {
                let Some(zone) = self.zones.get(self.scroll + i).cloned() else { return };
                let said = output("/bin/timezone", &[&zone]);
                self.show(self.page);
                self.message = said.trim().to_string();
            }
            "Background" => {
                self.message = fs::write(CONFIG, format!("background={}\n", BACKGROUNDS[i].0)).map_or_else(|e| e.to_string(), |()| "changed".into());
            }
            "Power" => {
                if self.armed == Some(i) {
                    let _ = Command::new(if i == 0 { "/bin/reboot" } else { "/bin/poweroff" }).spawn();
                } else {
                    self.armed = Some(i);
                }
            }
            _ => {}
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
        let room = 55;
        // The network page is long text; the others a heading with buttons under it.
        let skip = if PAGES[self.page] == "Network" { self.scroll } else { 0 };
        for (i, line) in self.lines.iter().skip(skip).take(22).enumerate() {
            c.text(SIDE + 16, 16 + i as i32 * (GLYPH_H + 2), &ui::clip(line, room), ui::TEXT);
        }
        for (i, label) in self.choices().iter().enumerate() {
            let colour = if self.armed == Some(i) { ui::WARN } else { ui::BUTTON };
            ui::button(c, choice(i), label, colour);
            if PAGES[self.page] == "Background" {
                c.fill(choice(i).x + 6, choice(i).y + 4, 14, 14, BACKGROUNDS[i].1);
            }
        }
        c.text(SIDE + 16, H - 24, &ui::clip(&self.message, room), ui::DIM);
    }

    fn key(&mut self, p: Press) {
        // Tab walks the pages.
        if p.code == 15 {
            self.show((self.page + 1) % PAGES.len());
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if let Some(i) = (0..PAGES.len()).find(|&i| side(i).has(x, y)) {
            self.show(i);
        } else if let Some(i) = (0..self.choices().len()).find(|&i| choice(i).has(x, y)) {
            self.pick(i);
        }
    }

    fn scroll(&mut self, steps: i32) {
        let len = if PAGES[self.page] == "Time" { self.zones.len().saturating_sub(13) } else { self.lines.len().saturating_sub(22) };
        self.scroll = (self.scroll as i64 + steps as i64 * 3).clamp(0, len as i64) as usize;
    }
}
