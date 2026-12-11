//! WiFi with the mouse: what is in range, connecting and forgetting. The work is done by
//! `wifi`; this only shows it.

use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use crate::admin::{self, as_root};
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 600;
const H: i32 = 480;
const ROW: i32 = 24;
const TOP: i32 = 86;
const SHOWN: usize = 9;
const MINE: usize = 0;
const PASSWORD: usize = 1;
const IDENTITY: usize = 2;
const DOMAIN: usize = 3;

#[derive(Debug, PartialEq)]
pub struct Found {
    pub name: String,
    /// dBm, closer to zero is better.
    pub signal: i32,
    pub security: String,
}

/// The table `wifi scan` prints: the name fills the first 32 columns. The panel's
/// network popup reads it too.
pub fn parse(table: &str) -> Vec<Found> {
    let mut list: Vec<Found> = table
        .lines()
        .skip_while(|l| !l.starts_with("NAME"))
        .skip(1)
        .filter_map(|line| {
            let name: String = line.chars().take(32).collect::<String>().trim_end().to_string();
            let mut rest: std::str::SplitWhitespace = line.get(line.char_indices().nth(32)?.0..)?.split_whitespace();
            let signal = rest.next()?.parse().ok()?;
            rest.next()?;
            Some(Found { name, signal, security: rest.collect::<Vec<_>>().join(" ") })
        })
        .filter(|f| !f.name.is_empty())
        .collect();
    list.sort_by_key(|f| -f.signal);
    list.dedup_by(|a, b| a.name == b.name);
    list
}

/// The network `wifi status` says we are on.
fn connected_to(status: &str) -> Option<&str> {
    let rest = status.split_once("connected to ")?.1;
    let name = rest.rsplit_once(" on ")?.0;
    // Associated is not yet usable.
    (!status.starts_with("WiFi: failed") && !status.starts_with("WiFi: lost")).then_some(name)
}

enum Done {
    Scanned(Result<Vec<Found>, String>),
    Said(Result<String, String>),
}

#[derive(Default)]
pub struct Network {
    found: Vec<Found>,
    status: Vec<String>,
    selected: Option<String>,
    top: usize,
    fields: [String; 4],
    focus: usize,
    message: String,
    working: Option<mpsc::Receiver<Done>>,
}

fn output(program: &str, args: &[&str]) -> String {
    Command::new(program).args(args).stdin(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// `wifi scan` as root, keeping the whole table.
fn scan(password: &str) -> Result<Vec<Found>, String> {
    let mut command = if admin::am_root() {
        Command::new("/bin/wifi")
    } else if password.is_empty() {
        return Err("type your password, then Scan".into());
    } else {
        let mut c = Command::new("/bin/sudo");
        c.args(["-S", "/bin/wifi"]);
        c
    };
    let mut child = command.arg("scan").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = std::io::Write::write_all(&mut pipe, format!("{}\n", password).as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("scan failed").to_string());
    }
    Ok(parse(&String::from_utf8_lossy(&out.stdout)))
}

fn field_rect(i: usize) -> Rect {
    let y = match i {
        PASSWORD => 316,
        IDENTITY => 346,
        DOMAIN => 376,
        _ => H - 60,
    };
    Rect { x: 170, y, w: 260, h: 24 }
}

fn buttons() -> [(Rect, &'static str); 3] {
    [
        (Rect { x: W - 96, y: 8, w: 84, h: 26 }, "Scan"),
        (Rect { x: 446, y: 316, w: 100, h: 24 }, "Connect"),
        (Rect { x: 446, y: 346, w: 100, h: 24 }, "Forget"),
    ]
}

impl Network {
    pub fn new() -> Network {
        let mut n = Network { focus: if admin::am_root() { PASSWORD } else { MINE }, ..Network::default() };
        n.look();
        if admin::am_root() {
            n.start_scan();
        }
        n
    }

    fn look(&mut self) {
        self.status = vec![format!("WiFi: {}", output("/bin/wifi", &["status"]).trim())];
        self.status.extend(output("/bin/ip", &["-br", "addr"]).lines().filter(|l| !l.starts_with("lo ")).take(2).map(String::from));
    }

    fn enterprise(&self) -> bool {
        self.found.iter().any(|f| Some(&f.name) == self.selected.as_ref() && f.security.contains("Enterprise"))
    }

    fn background(&mut self, doing: &str, work: impl FnOnce() -> Done + Send + 'static) {
        if self.working.is_some() {
            return;
        }
        self.message = doing.into();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || send.send(work()));
        self.working = Some(receive);
    }

    fn start_scan(&mut self) {
        let password = self.fields[MINE].clone();
        self.background("looking for networks...", move || Done::Scanned(scan(&password)));
    }

    fn connect(&mut self) {
        let Some(name) = self.selected.clone() else {
            self.message = "pick a network".into();
            return;
        };
        let [mine, secret, identity, domain] = self.fields.clone();
        let enterprise = self.enterprise();
        if enterprise && (identity.is_empty() || domain.is_empty()) {
            self.message = "this network needs a user name and the server's domain".into();
            return;
        }
        self.background(&format!("connecting to {}...", name), move || {
            let mut args = vec!["/bin/wifi", "connect", &name];
            if enterprise {
                args.extend(["--identity", &identity, "--domain", &domain]);
            }
            Done::Said(as_root(&mine, &args, &format!("{}\n", secret)))
        });
    }

    fn forget(&mut self) {
        let Some(name) = self.selected.clone() else { return };
        let mine = self.fields[MINE].clone();
        self.background("forgetting...", move || Done::Said(as_root(&mine, &["/bin/wifi", "forget", &name], "")));
    }
}

impl App for Network {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Network".into()
    }

    /// One of the password fields always has the keyboard.
    fn typing(&self) -> Option<Rect> {
        Some(field_rect(self.focus))
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        for (i, line) in self.status.iter().enumerate() {
            c.text(12, 12 + i as i32 * 18, &ui::clip(line, ((W - 130) / glyph_w()) as usize), ui::TEXT);
        }
        c.text(12, TOP - 18, "Network", ui::DIM);
        c.text(300, TOP - 18, "Signal", ui::DIM);
        c.text(400, TOP - 18, "Security", ui::DIM);
        c.fill(8, TOP, W - 16, SHOWN as i32 * ROW, ui::FIELD);
        let current = self.status.first().and_then(|s| connected_to(s));
        for (row, f) in self.found.iter().skip(self.top).take(SHOWN).enumerate() {
            let y = TOP + row as i32 * ROW;
            if Some(&f.name) == self.selected.as_ref() {
                c.fill(8, y, W - 16, ROW, ui::SELECT);
            }
            if current == Some(f.name.as_str()) {
                // A bar and a word, which show on a picked row too.
                c.fill(8, y, 4, ROW, ui::ACCENT);
                c.text(14, y + 4, &format!("{} - connected", ui::clip(&f.name, 21)), ui::NOTE);
            } else {
                c.text(14, y + 4, &ui::clip(&f.name, 34), ui::TEXT);
            }
            // Four bars from -90 dBm to -50 dBm.
            for bar in 0..4 {
                let lit = f.signal > -90 + bar * 12;
                c.fill(300 + bar * 8, y + 16 - bar * 3, 6, 4 + bar * 3, if lit { ui::ACCENT } else { ui::BUTTON });
            }
            c.text(400, y + 4, &ui::clip(&f.security, 24), ui::DIM);
        }
        let mut fields = vec![(PASSWORD, "WiFi password", true)];
        if self.enterprise() {
            fields.extend([(IDENTITY, "User name", false), (DOMAIN, "Server domain", false)]);
        }
        if !admin::am_root() {
            fields.push((MINE, "Your password", true));
        }
        for (i, label, secret) in fields {
            let r = field_rect(i);
            c.text(12, r.y + 4, label, ui::TEXT);
            c.fill(r.x, r.y, r.w, r.h, ui::FIELD);
            if self.focus == i {
                c.fill(r.x, r.y + r.h - 2, r.w, 2, ui::ACCENT);
            }
            let shown = if secret { "*".repeat(self.fields[i].chars().count()) } else { self.fields[i].clone() };
            c.text(r.x + 6, r.y + 4, &ui::clip(&shown, 34), ui::TEXT);
        }
        for (r, label) in buttons() {
            ui::button(c, r, label, if label == "Forget" { ui::BUTTON } else { ui::ACCENT });
        }
        c.text(12, H - 26, &ui::clip(&self.message, ((W - 24) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        if p.code == 15 {
            let order = [PASSWORD, IDENTITY, DOMAIN, MINE];
            let next = order.iter().position(|&f| f == self.focus).map_or(0, |i| (i + 1) % order.len());
            self.focus = order[next];
            return;
        }
        match bytes_for(p.code, p.mods, p.locked, false)[..] {
            [b'\r'] if self.selected.is_some() => self.connect(),
            [b'\r'] => self.start_scan(),
            [0x7f] => {
                self.fields[self.focus].pop();
            }
            [b] if (32..127).contains(&b) && self.fields[self.focus].len() < 128 => self.fields[self.focus].push(b as char),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if let Some(i) = buttons().iter().position(|(r, _)| r.has(x, y)) {
            return match i {
                0 => self.start_scan(),
                1 => self.connect(),
                _ => self.forget(),
            };
        }
        if let Some(i) = [PASSWORD, IDENTITY, DOMAIN, MINE].into_iter().find(|&i| field_rect(i).has(x, y)) {
            self.focus = i;
        } else if y >= TOP && y < TOP + SHOWN as i32 * ROW {
            if let Some(f) = self.found.get(self.top + ((y - TOP) / ROW) as usize) {
                self.selected = Some(f.name.clone());
                self.focus = PASSWORD;
                self.fields[PASSWORD].clear();
            }
        }
    }

    fn scroll(&mut self, steps: i32) {
        self.top = (self.top as i64 + steps as i64).clamp(0, self.found.len().saturating_sub(SHOWN) as i64) as usize;
    }

    fn tick(&self) -> Option<Duration> {
        self.working.is_some().then(|| Duration::from_millis(200))
    }

    fn ready(&mut self) -> bool {
        let Some(done) = self.working.as_ref().and_then(|r| r.try_recv().ok()) else { return false };
        self.working = None;
        match done {
            Done::Scanned(Ok(found)) => {
                self.message = format!("{} network(s)", found.len());
                (self.found, self.top) = (found, 0);
            }
            Done::Scanned(Err(e)) => self.message = e,
            Done::Said(result) => self.message = result.unwrap_or_else(|e| e),
        }
        self.look();
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_connected_network_is_read_from_the_status() {
        assert_eq!(super::connected_to("WiFi: connected to my home on wlan0"), Some("my home"));
        assert_eq!(super::connected_to("WiFi: connected to x on wlan0, but the router does not answer"), Some("x"));
        assert_eq!(super::connected_to("WiFi: connecting to x"), None);
    }

    use super::*;

    #[test]
    fn scan_table() {
        let t = format!("{:<32} {:>6} {:>5}  SECURITY\n{:<32} {:>6} {:>5}  {}\n{:<32} {:>6} {:>5}  {}\n", "NAME", "SIGNAL", "MHz", "kantor lt 2", -70, 2412, "WPA2 Enterprise", "rumah", -40, 5180, "WPA3");
        let f = parse(&t);
        assert_eq!((f[0].name.as_str(), f[1].name.as_str(), f[1].security.as_str()), ("rumah", "kantor lt 2", "WPA2 Enterprise"));
    }
}
