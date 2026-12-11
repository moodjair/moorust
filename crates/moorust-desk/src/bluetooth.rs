//! The Bluetooth page of Settings: on and off, searching, and pairing keyboards, mice,
//! game controllers, headphones and speakers. The work is done by `bt` (as root, through
//! sudo for an administrator); this shows its tables and, while pairing, the number to
//! type.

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

/// What to ask the user, from a yes/no question `bt pair` prints.
pub fn question(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("confirm: ") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        return Some(format!("Does the device show {}?", digits));
    }
    let rest = line.strip_prefix("justworks: ")?;
    Some(if rest.contains("Keep it?") {
        "No code was used. Keep this keyboard?".into()
    } else {
        "This keyboard uses no code. Pair anyway?".into()
    })
}

/// Found devices, the likely ones first: most advertisements in a busy room carry no
/// name, so named ones lead, then keyboards, headphones and the like, then the nearest.
fn most_likely_first(found: &mut [Row]) {
    found.sort_by_key(|r| {
        let usable = matches!(r.what.as_str(), "keyboard" | "mouse" | "gamepad" | "joystick" | "input" | "audio");
        (r.name.is_empty(), !usable, -r.state.parse::<i32>().unwrap_or(-127))
    });
}

/// A device's button: the address first, which a name cannot imitate or push away.
fn label(r: &Row) -> String {
    let state = if r.paired { r.state.clone() } else { format!("{} dBm", r.state) };
    let name = if r.name.is_empty() { String::new() } else { format!("  {}", r.name) };
    format!("{}{}  ({}, {})", r.addr, name, r.what, state)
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
    /// The next screenful of devices.
    More,
    Pair,
    Connect,
    Disconnect,
    Remove,
    /// Yes or no to what `bt pair` asks.
    Confirm(bool),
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
    /// Which screenful of the list is shown.
    page: usize,
    working: Option<mpsc::Receiver<Msg>>,
    /// The number to type on the keyboard being paired.
    passkey: Option<String>,
    /// A question waiting for yes or no, and where the answer goes.
    question: Option<String>,
    answers: Option<mpsc::Sender<bool>>,
    message: Option<String>,
    /// Pairing or removing changed the paired list: read it again.
    stale: bool,
}

/// Run `bt ARGS` as root, passing each line it prints; the last one is the result.
fn run_bt(password: &str, args: &[&str], tx: &mpsc::Sender<Msg>, answers: mpsc::Receiver<bool>) -> Result<String, String> {
    let root = admin::am_root();
    let mut command = if root {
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
        // The password is for sudo, which takes only its line: bt reads the answers.
        if !root {
            let _ = pipe.write_all(format!("{}\n", password).as_bytes());
        }
        // Open until the page lets go of the sender; closed means no.
        thread::spawn(move || {
            while let Ok(yes) = answers.recv() {
                let _ = pipe.write_all(if yes { b"yes\n" } else { b"no\n" });
            }
        });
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

    fn all_rows(&self) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.paired.iter().collect();
        rows.extend(self.found.iter().filter(|f| !self.paired.iter().any(|p| p.addr == f.addr)));
        rows
    }

    fn pages(&self) -> usize {
        self.all_rows().len().div_ceil(ROWS).max(1)
    }

    fn rows(&self) -> Vec<&Row> {
        let page = self.page.min(self.pages() - 1);
        self.all_rows().into_iter().skip(page * ROWS).take(ROWS).collect()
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
        if self.pages() > 1 {
            let label = format!("More {}/{}", self.page.min(self.pages() - 1) + 1, self.pages());
            out.push(Item::Button(Rect { x: left + 292, y: 36, w: 130, h: 24 }, label, Act::More, ui::BUTTON));
        }
        out.push(Item::Text(Rect { x: left, y: 72, w: width, h: 18 }, "Paired devices first, then the ones found:".into()));
        for (i, r) in self.rows().iter().enumerate() {
            let colour = if self.selected.as_deref() == Some(&r.addr) { ui::ACCENT } else { ui::BUTTON };
            out.push(Item::Button(Rect { x: left, y: 94 + i as i32 * 28, w: width, h: 24 }, label(r), Act::Select(r.addr.clone()), colour));
        }
        let y = 94 + ROWS as i32 * 28 + 6;
        if let Some(q) = &self.question {
            // Instead of the device's buttons; "No" first, as it is the default.
            out.push(Item::Button(Rect { x: left, y, w: 106, h: 24 }, "No".into(), Act::Confirm(false), ui::ACCENT));
            out.push(Item::Button(Rect { x: left + 112, y, w: 106, h: 24 }, "Yes".into(), Act::Confirm(true), ui::BUTTON));
            out.push(Item::Text(Rect { x: left, y: y + 32, w: width, h: 18 }, q.clone()));
        } else if let Some(r) = self.rows().into_iter().find(|r| Some(&r.addr) == self.selected.as_ref()) {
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
        if let Some(p) = self.passkey.as_ref().filter(|_| self.question.is_none()) {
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
        if act == Act::More {
            self.page = (self.page + 1) % self.pages();
            return None;
        }
        if let Act::Confirm(yes) = act {
            if self.question.take().is_some() {
                if let Some(a) = &self.answers {
                    let _ = a.send(yes);
                }
            }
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
            Act::Select(_) | Act::Confirm(_) | Act::More => unreachable!(),
        };
        let scan = act == Act::Scan;
        if act == Act::Remove {
            self.selected = None;
        }
        let (tx, rx) = mpsc::channel();
        let password = password.to_string();
        let (answers, asked) = mpsc::channel();
        thread::spawn(move || {
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let r = run_bt(&password, &words, &tx, asked);
            let _ = tx.send(Msg::Done(r, scan));
        });
        self.working = Some(rx);
        self.answers = Some(answers);
        (self.passkey, self.question) = (None, None);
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
            let r = run_bt(&password, &["list"], &tx, mpsc::channel().1);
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
                    if let Some(q) = question(&line) {
                        self.question = Some(q);
                    } else if let Some(p) = passkey(&line) {
                        self.passkey = Some(p);
                    } else if let Some(t) = line.strip_prefix("bt: ") {
                        self.message = Some(t.to_string());
                    }
                }
                Msg::Done(result, scan) => {
                    self.working = None;
                    (self.passkey, self.question, self.answers) = (None, None, None);
                    match result {
                        Ok(text) if text.starts_with("LIST\n") => self.paired = parse(&text, true),
                        Ok(text) if scan => {
                            self.found = parse(&text, false);
                            most_likely_first(&mut self.found);
                            self.page = 0;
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
    fn questions() {
        assert_eq!(question("confirm: 012345  does the device show this same number?  [y/N]").as_deref(), Some("Does the device show 012345?"));
        assert_eq!(question("justworks: this keyboard wants to pair without a code. Pair anyway?  [y/N]").as_deref(), Some("This keyboard uses no code. Pair anyway?"));
        assert_eq!(question("justworks: ... Keep it?  [y/N]").as_deref(), Some("No code was used. Keep this keyboard?"));
        assert_eq!(question("passkey: 012345"), None);
    }

    #[test]
    fn question_buttons() {
        let (tx, rx) = mpsc::channel();
        let mut page = Page { on: Some(true), question: Some("sure?".into()), answers: Some(tx), working: Some(mpsc::channel().1), ..Page::default() };
        let asks = |p: &Page| p.items(0, 400).iter().filter(|i| matches!(i, Item::Button(_, _, Act::Confirm(_), _))).count();
        assert_eq!(asks(&page), 2);
        assert_eq!(page.act(Act::Confirm(false), ""), None);
        assert_eq!(rx.try_recv(), Ok(false));
        assert_eq!(asks(&page), 0);
        // A second press answers nothing.
        page.act(Act::Confirm(true), "");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rows_show_addresses() {
        let row = parse("ADDRESS\nAA:BB:CC:DD:EE:01  bredr  keyboard  -40  K380\n", false);
        assert_eq!(label(&row[0]), "AA:BB:CC:DD:EE:01  K380  (keyboard, -40 dBm)");
    }

    #[test]
    fn named_and_near_devices_come_first() {
        let mut rows = parse(
            "ADDRESS\nAA:BB:CC:DD:EE:01  le-random  other  -40\nAA:BB:CC:DD:EE:02  bredr  computer  -80  PC\n\
             AA:BB:CC:DD:EE:03  bredr  keyboard  -90  K380\nAA:BB:CC:DD:EE:04  le-public  other  -60  Buds\n",
            false,
        );
        most_likely_first(&mut rows);
        let order: Vec<&str> = rows.iter().map(|r| &r.addr[15..]).collect();
        assert_eq!(order, ["03", "04", "02", "01"]);
    }

    #[test]
    fn passkeys() {
        assert_eq!(passkey("passkey: 012345  (type it on the keyboard, then press Enter)").as_deref(), Some("012345"));
        assert_eq!(passkey("pin: 4711  (type it)").as_deref(), Some("4711"));
        assert_eq!(passkey("typed: 3 digits"), None);
    }
}
