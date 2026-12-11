//! Software: the browser add-ons and what `moorust pkg` offers, to install and remove with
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
    /// One of the browser add-ons rather than a `moorust pkg` package.
    addon: Option<Browser>,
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
    /// Google Chrome's terms were shown; the next click on Install accepts them.
    asked: bool,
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

/// The two add-ons, listed above the packages.
fn browsers() -> [Package; 2] {
    [Browser::Chromium, Browser::Chrome].map(|b| {
        let (name, about) = match b {
            Browser::Chromium => ("Chromium", "Web browser (Debian). From ~/Downloads or a USB stick"),
            Browser::Chrome => ("Google Chrome", "Google's software and terms. Downloaded from dl.google.com"),
        };
        let (version, have) = match addons::version(b) {
            Some(v) => (v, "yes"),
            None => (String::new(), ""),
        };
        Package { name: name.into(), version, have: have.into(), about: about.into(), addon: Some(b) }
    })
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
        self.packages = browsers().into_iter().chain(parse(&table.unwrap_or_default())).collect();
    }

    fn change(&mut self, i: usize, renewing: bool) {
        if self.working.is_some() {
            return;
        }
        let Some(p) = self.packages.get(i) else { return };
        let action = if p.have == "yes" && !renewing { "remove" } else { "install" };
        if !admin::am_root() && self.password.is_empty() {
            self.message = "type your password first".into();
            return;
        }
        let args: Vec<String> = match p.addon {
            None => vec!["/bin/moorust".into(), "pkg".into(), action.into(), p.name.clone()],
            Some(browser) => {
                let mut args: Vec<String> = vec!["/bin/desk".into(), "addon".into(), action.into(), browser.command().into()];
                if action == "install" && browser == Browser::Chromium {
                    match addons::source() {
                        Some(from) => args.push(from),
                        None => {
                            self.message = "put moorust-chromium.tar.gz in ~/Downloads or on a USB stick".into();
                            return;
                        }
                    }
                }
                if action == "install" && browser == Browser::Chrome {
                    if !Browser::Chromium.installed() {
                        self.message = "install Chromium first: Chrome runs on its libraries".into();
                        return;
                    }
                    if !self.asked {
                        self.asked = true;
                        self.message = "Terms: google.com/chrome/terms. Click again to accept and download".into();
                        return;
                    }
                }
                args
            }
        };
        self.asked = false;
        self.message = format!("{} {}...", if action == "install" { "installing" } else { "removing" }, p.name);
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
            let both = p.addon.is_some() && p.have == "yes";
            let room = if both { W - 250 } else { W - 150 };
            c.text(18, y + 23, &ui::clip(&p.about, (room / glyph_w()) as usize), ui::DIM);
            if both {
                ui::button(c, renew(row), "Reinstall", ui::BUTTON);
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
        if let Some(row) = (0..SHOWN).find(|&r| button(r).has(x, y)) {
            self.change(self.top + row, false);
        } else if let Some(row) = (0..SHOWN).find(|&r| renew(r).has(x, y)) {
            let i = self.top + row;
            if self.packages.get(i).is_some_and(|p| p.addon.is_some() && p.have == "yes") {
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
