//! The Bluetooth page of Settings: on and off, searching, and pairing keyboards, mice
//! and game controllers. The work is done by `bt` (as root, through sudo for an
//! administrator); this shows its tables and, while pairing, the number to type.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::admin;
use crate::ui::{self, Rect};

/// Shown at most; the newest found first after the paired ones.
const ROWS: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub addr: String,
    pub kind: String,
    pub what: String,
    /// paired, connected, input, or the signal of a found device.
    pub state: String,
    pub name: String,
    pub paired: bool,
}

/// The tables of `bt list` and `bt scan`: address, type, kind, state, then the name.
pub fn parse(table: &str, paired: bool) -> Vec<Row> {
    table
        .lines()
        .skip_while(|l| !l.starts_with("ADDRESS"))
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (addr, kind, what, state) = (f.next()?, f.next()?, f.next()?, f.next()?);
            (addr.len() == 17).then(|| Row { addr: addr.into(), kind: kind.into(), what: what.into(), state: state.into(), name: f.collect::<Vec<_>>().join(" "), paired })
        })
        .collect()
}

/// The number to type on a keyboard, from what `bt pair` prints.
pub fn passkey(line: &str) -> Option<String> {
    let rest = line.strip_prefix("passkey: ").or_else(|| line.strip_prefix("pin: "))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

/// The adapter line of /run/bluetooth.status, or what is missing.
pub fn adapter() -> (String, Option<bool>) {
    let status = std::fs::read_to_string("/run/bluetooth.status").unwrap_or_default();
    match status.lines().next().map(|l| l.split_whitespace().collect::<Vec<_>>()) {
        Some(f) if f.first() == Some(&"adapter") && f.len() >= 4 => {
            let on = f[3] == "on";
            (format!("Adapter {} ({}): {}", f[1], f[2], if on { "on" } else { "off" }), Some(on))
        }
        _ if crate::panel::bluetooth().is_some() => ("Bluetooth is off: Turn on starts it.".into(), Some(false)),
        _ => ("No Bluetooth adapter found.".into(), None),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Power(bool),
    Scan,
    Select(String),
    Pair,
    Connect,
    Disconnect,
    Remove,
}

pub enum Item {
    Text(Rect, String),
    Button(Rect, String, Act, u32),
}

enum Msg {
    Line(String),
    Done(Result<String, String>, bool),
}

#[derive(Default)]
pub struct Page {
    status: String,
    on: Option<bool>,
    paired: Vec<Row>,
    found: Vec<Row>,
    selected: Option<String>,
    working: Option<mpsc::Receiver<Msg>>,
    /// The number to type on the keyboard being paired.
    passkey: Option<String>,
    message: Option<String>,
    /// Pairing or removing changed the paired list: read it again.
    stale: bool,
}

/// Run `bt ARGS` as root, passing each line it prints; the last one is the result.
fn run_bt(password: &str, args: &[&str], tx: &mpsc::Sender<Msg>) -> Result<String, String> {
    let mut command = if admin::am_root() {
        Command::new("/bin/bt")
    } else if password.is_empty() {
        return Err("type your password below first".into());
    } else {
        let mut c = Command::new("/bin/sudo");
        c.args(["-S", "/bin/bt"]);
        c
    };
    let mut child = command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(format!("{}\n", password).as_bytes());
    }
    let mut all = String::new();
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(Msg::Line(line.clone()));
            all += &line;
            all.push('\n');
        }
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let errors = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        Ok(all)
    } else {
        let last = errors.lines().rev().map(|l| l.rsplit("password: ").next().unwrap_or(l).trim()).find(|l| !l.is_empty()).unwrap_or("bt failed");
        Err(last.trim_start_matches("bt: ").to_string())
    }
}

impl Page {
    pub fn look(&mut self) {
        (self.status, self.on) = adapter();
    }

    fn rows(&self) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.paired.iter().collect();
        rows.extend(self.found.iter().filter(|f| !self.paired.iter().any(|p| p.addr == f.addr)));
        rows.truncate(ROWS);
        rows
    }

    pub fn items(&self, left: i32, width: i32) -> Vec<Item> {
        let mut out = vec![Item::Text(Rect { x: left, y: 12, w: width, h: 18 }, self.status.clone())];
        if self.on.is_none() {
            out.push(Item::Text(Rect { x: left, y: 36, w: width, h: 18 }, "Plug in a USB Bluetooth adapter, or check: desk logs kernel".into()));
            return out;
        }
        let busy = self.working.is_some();
        let on = self.on == Some(true);
        out.push(Item::Button(Rect { x: left, y: 36, w: 120, h: 24 }, if on { "Turn off" } else { "Turn on" }.into(), Act::Power(!on), ui::BUTTON));
        if on {
            out.push(Item::Button(Rect { x: left + 126, y: 36, w: 160, h: 24 }, if busy { "Working..." } else { "Search (10 s)" }.into(), Act::Scan, ui::BUTTON));
        }
        out.push(Item::Text(Rect { x: left, y: 72, w: width, h: 18 }, "Paired devices first, then the ones found:".into()));
        for (i, r) in self.rows().iter().enumerate() {
            let name = if r.name.is_empty() { r.addr.as_str() } else { r.name.as_str() };
            let state = if r.paired { r.state.clone() } else { format!("{} dBm", r.state) };
            let label = format!("{}  ({}, {})", name, r.what, state);
            let colour = if self.selected.as_deref() == Some(&r.addr) { ui::ACCENT } else { ui::BUTTON };
            out.push(Item::Button(Rect { x: left, y: 94 + i as i32 * 28, w: width, h: 24 }, label, Act::Select(r.addr.clone()), colour));
        }
        let y = 94 + ROWS as i32 * 28 + 6;
        if let Some(r) = self.rows().into_iter().find(|r| Some(&r.addr) == self.selected.as_ref()) {
            let mut x = left;
            let mut button = |label: &str, act: Act| {
                out.push(Item::Button(Rect { x, y, w: 106, h: 24 }, label.into(), act, ui::BUTTON));
                x += 112;
            };
            if r.paired {
                button("Connect", Act::Connect);
                button("Disconnect", Act::Disconnect);
                button("Remove", Act::Remove);
            } else {
                button("Pair", Act::Pair);
            }
        }
        if let Some(p) = &self.passkey {
            out.push(Item::Text(Rect { x: left, y: y + 32, w: width, h: 18 }, format!("Type {} on the keyboard, then press Enter.", p)));
        }
        out
    }

    /// Start what a button asks for; a message to show at once, if any.
    pub fn act(&mut self, act: Act, password: &str) -> Option<String> {
        if let Act::Select(addr) = act {
            self.selected = Some(addr);
            return None;
        }
        if self.working.is_some() {
            return Some("wait for the last step to finish".into());
        }
        let addr = self.selected.clone().unwrap_or_default();
        let (args, note): (Vec<String>, &str) = match act {
            Act::Power(on) => (vec![if on { "on" } else { "off" }.into()], "switching"),
            Act::Scan => (vec!["scan".into()], "searching for 10 seconds: put the device in pairing mode"),
            Act::Pair => (vec!["pair".into(), addr], "pairing..."),
            Act::Connect => (vec!["connect".into(), addr], "connecting..."),
            Act::Disconnect => (vec!["disconnect".into(), addr], "disconnecting..."),
            Act::Remove => (vec!["remove".into(), addr.clone()], "forgetting..."),
            Act::Select(_) => unreachable!(),
        };
        let scan = act == Act::Scan;
        if act == Act::Remove {
            self.selected = None;
        }
        let (tx, rx) = mpsc::channel();
        let password = password.to_string();
        thread::spawn(move || {
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let r = run_bt(&password, &words, &tx);
            let _ = tx.send(Msg::Done(r, scan));
        });
        self.working = Some(rx);
        self.passkey = None;
        Some(note.into())
    }

    /// Paired devices from `bt list` (in the background: it needs root too).
    pub fn refresh(&mut self, password: &str) {
        if self.working.is_some() || self.on != Some(true) || (!admin::am_root() && password.is_empty()) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let password = password.to_string();
        thread::spawn(move || {
            let r = run_bt(&password, &["list"], &tx);
            let _ = tx.send(Msg::Done(r.map(|t| format!("LIST\n{}", t)), false));
        });
        self.working = Some(rx);
    }

    pub fn tick(&self) -> Option<Duration> {
        self.working.is_some().then(|| Duration::from_millis(200))
    }

    /// Take in what `bt` said; true when the page changed.
    pub fn ready(&mut self) -> bool {
        let Some(rx) = &self.working else { return false };
        let mut changed = false;
        while let Ok(msg) = rx.try_recv() {
            changed = true;
            match msg {
                Msg::Line(line) => {
                    if let Some(p) = passkey(&line) {
                        self.passkey = Some(p);
                    } else if let Some(t) = line.strip_prefix("bt: ") {
                        self.message = Some(t.to_string());
                    }
                }
                Msg::Done(result, scan) => {
                    self.working = None;
                    self.passkey = None;
                    match result {
                        Ok(text) if text.starts_with("LIST\n") => self.paired = parse(&text, true),
                        Ok(text) if scan => {
                            self.found = parse(&text, false);
                            self.message = Some(format!("{} device(s) found", self.found.len()));
                            self.stale = true;
                        }
                        Ok(text) => {
                            self.message = Some(text.lines().last().unwrap_or("done").trim_start_matches("bt: ").to_string());
                            self.stale = true;
                        }
                        Err(e) => {
                            self.message = Some(e);
                            self.stale = true;
                        }
                    }
                    self.look();
                    break;
                }
            }
        }
        changed
    }

    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }

    /// True once after a step that may have changed the paired list.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables() {
        let t = "ADDRESS            TYPE       KIND      STATE      NAME\nAA:BB:CC:DD:EE:01  bredr      gamepad   input      Wireless Controller\nC0:11:22:33:44:55  le-random  keyboard  paired     \n";
        let rows = parse(t, true);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].what.as_str(), rows[0].state.as_str(), rows[0].name.as_str()), ("gamepad", "input", "Wireless Controller"));
        assert_eq!(rows[1].name, "");
        assert!(parse("bt: looking...\n", false).is_empty());
    }

    #[test]
    fn passkeys() {
        assert_eq!(passkey("passkey: 012345  (type it on the keyboard, then press Enter)").as_deref(), Some("012345"));
        assert_eq!(passkey("pin: 4711  (type it)").as_deref(), Some("4711"));
        assert_eq!(passkey("typed: 3 digits"), None);
    }
}
