//! Software: the add-ons (browsers, programs, developer tools) and what `moorust pkg` offers, to install and remove with
//! a click.

use std::sync::mpsc;
use std::time::Duration;

use crate::addons;
use crate::admin::{self, as_root};
use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::chromium::Browser;
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 660;
const H: i32 = 460;
const ROW: i32 = 44;
const LIST: i32 = 12;
const SHOWN: usize = 8;

#[derive(Debug, PartialEq)]
struct Package {
    name: String,
    version: String,
    /// "yes", "old" or nothing.
    have: String,
    about: String,
    /// One of the add-ons rather than a `moorust pkg` package: its name for `desk addon`.
    addon: Option<&'static str>,
}

/// The table `moorust pkg list` prints.
fn parse(table: &str) -> Vec<Package> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut words = line.split_whitespace().peekable();
            let (name, version) = (words.next()?.to_string(), words.next()?.to_string());
            let have = words.next_if(|w| *w == "yes" || *w == "old").unwrap_or("").to_string();
            Some(Package { name, version, have, about: words.collect::<Vec<_>>().join(" "), addon: None })
        })
        .collect()
}

#[derive(Default)]
pub struct Store {
    packages: Vec<Package>,
    top: usize,
    password: String,
    message: String,
    /// The add-on whose terms were shown; the next click on its Install accepts them.
    asked: Option<&'static str>,
    /// Waiting for the command that runs in the background.
    working: Option<mpsc::Receiver<Result<String, String>>>,
}

fn button(row: usize) -> Rect {
    Rect { x: W - 112, y: LIST + row as i32 * ROW + 8, w: 96, h: 26 }
}

/// Beside "Remove", to install an add-on anew over the old one.
fn renew(row: usize) -> Rect {
    Rect { x: W - 216, ..button(row) }
}

/// The add-ons, listed above the packages.
fn offers() -> impl Iterator<Item = Package> {
    let newer = addons::updates();
    addons::all().into_iter().map(move |a| {
        let (version, have) = match (addons::version(a.id), newer.iter().find(|(id, _)| id == a.id)) {
            (Some(v), Some((_, new))) => (format!("{} -> {}", v, new), "old"),
            (Some(v), None) => (v, "yes"),
            (None, _) => (String::new(), ""),
        };
        Package { name: a.name.into(), version, have: have.into(), about: a.about.into(), addon: Some(a.id) }
    })
}

fn check_button() -> Rect {
    Rect { x: W - 192, y: H - 67, w: 176, h: 26 }
}

fn field() -> Rect {
    Rect { x: 160, y: H - 66, w: 250, h: 24 }
}

impl Store {
    pub fn new() -> Store {
        let mut s = Store::default();
        s.reload();
        s
    }

    fn reload(&mut self) {
        let table = std::process::Command::new("/bin/moorust").args(["pkg", "list"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        self.packages = offers().chain(parse(&table.unwrap_or_default())).collect();
    }

    fn change(&mut self, i: usize, renewing: bool) {
        if self.working.is_some() {
            return;
        }
        let Some(p) = self.packages.get(i) else { return };
        // The first button removes what is installed, or updates what is behind; the second
        // one is "Reinstall", or "Remove" while there is an update.
        let removing = match p.have.as_str() {
            "yes" => !renewing,
            "old" => p.addon.is_some() && renewing,
            _ => false,
        };
        let action = if removing { "remove" } else { "install" };
        if !admin::am_root() && self.password.is_empty() {
            self.message = "type your password first".into();
            return;
        }
        let args: Vec<String> = match p.addon {
            None => vec!["/bin/moorust".into(), "pkg".into(), action.into(), p.name.clone()],
            Some(id) => {
                let mut args: Vec<String> = vec!["/bin/desk".into(), "addon".into(), action.into(), id.into()];
                if action == "install" {
                    if id == "chromium" {
                        match addons::source() {
                            Some(from) => args.push(from),
                            None => {
                                self.message = "put moorust-chromium.tar.gz in ~/Downloads or on a USB stick".into();
                                return;
                            }
                        }
                    } else if !matches!(id, "claude" | "agy" | "devtools") && !Browser::Chromium.installed() {
                        self.message = "install Chromium first: this runs on its libraries".into();
                        return;
                    }
                    let terms = addons::all().into_iter().find(|a| a.id == id).and_then(|a| a.terms);
                    if let Some(terms) = terms.filter(|_| p.have.is_empty() && self.asked != Some(id)) {
                        self.asked = Some(id);
                        self.message = format!("Terms: {}. Click again to accept and download", terms);
                        return;
                    }
                }
                args
            }
        };
        self.asked = None;
        self.message = format!("{} {}... this can take several minutes", if action == "install" { "installing" } else { "removing" }, p.name);
        self.run(args);
    }

    fn check(&mut self) {
        if self.working.is_some() {
            return;
        }
        if !admin::am_root() && self.password.is_empty() {
            self.message = "type your password first".into();
            return;
        }
        self.message = "asking the publishers for newer versions...".into();
        self.run(["/bin/desk", "addon", "check"].map(String::from).to_vec());
    }

    /// Run a command as root without holding up the window.
    fn run(&mut self, args: Vec<String>) {
        let password = self.password.clone();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            send.send(as_root(&password, &args, ""))
        });
        self.working = Some(receive);
    }
}

impl App for Store {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        "Software".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        for (row, p) in self.packages.iter().skip(self.top).take(SHOWN).enumerate() {
            let y = LIST + row as i32 * ROW;
            c.fill(8, y + 2, W - 16, ROW - 4, ui::FIELD);
            c.text(18, y + 6, &format!("{}  {}", p.name, p.version), ui::TEXT);
            let both = p.addon.is_some() && !p.have.is_empty();
            let room = if both { W - 250 } else { W - 150 };
            c.text(18, y + 23, &ui::clip(&p.about, (room / glyph_w()) as usize), ui::DIM);
            if both {
                ui::button(c, renew(row), if p.have == "old" { "Remove" } else { "Reinstall" }, ui::BUTTON);
            }
            let (label, colour) = match p.have.as_str() {
                "yes" => ("Remove", ui::BUTTON),
                "old" => ("Update", ui::ACCENT),
                _ => ("Install", ui::ACCENT),
            };
            ui::button(c, button(row), label, colour);
        }
        if self.packages.is_empty() {
            c.text(20, 24, "No packages listed", ui::DIM);
        }
        if !admin::am_root() {
            let f = field();
            c.text(16, f.y + 4, "Your password", ui::TEXT);
            c.fill(f.x, f.y, f.w, f.h, ui::FIELD);
            c.text(f.x + 6, f.y + 4, &format!("{}_", "*".repeat(self.password.chars().count().min(32))), ui::TEXT);
        }
        ui::button(c, check_button(), "Check for updates", ui::BUTTON);
        c.text(16, H - 28, &ui::clip(&self.message, ((W - 24) / glyph_w()) as usize), ui::NOTE);
    }

    fn key(&mut self, p: Press) {
        match bytes_for(p.code, p.mods, p.locked, false)[..] {
            [0x7f] => {
                self.password.pop();
            }
            [b] if (32..127).contains(&b) && self.password.len() < 128 => self.password.push(b as char),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if check_button().has(x, y) {
            self.check();
        } else if let Some(row) = (0..SHOWN).find(|&r| button(r).has(x, y)) {
            self.change(self.top + row, false);
        } else if let Some(row) = (0..SHOWN).find(|&r| renew(r).has(x, y)) {
            let i = self.top + row;
            if self.packages.get(i).is_some_and(|p| p.addon.is_some() && !p.have.is_empty()) {
                self.change(i, true);
            }
        }
    }

    fn scroll(&mut self, steps: i32) {
        self.top = (self.top as i64 + steps as i64).clamp(0, self.packages.len().saturating_sub(SHOWN) as i64) as usize;
    }

    fn tick(&self) -> Option<Duration> {
        self.working.is_some().then(|| Duration::from_millis(200))
    }

    fn ready(&mut self) -> bool {
        let Some(result) = self.working.as_ref().and_then(|r| r.try_recv().ok()) else { return false };
        self.working = None;
        self.reload();
        self.message = result.unwrap_or_else(|e| e);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        let t = "NAME       VERSION   HAVE ABOUT\nrg         1.0       yes  search text\nfd         2.1            find files\n";
        let p = parse(t);
        assert_eq!((p[0].have.as_str(), p[0].about.as_str()), ("yes", "search text"));
        assert_eq!((p[1].name.as_str(), p[1].have.as_str(), p[1].about.as_str()), ("fd", "", "find files"));
    }
}
