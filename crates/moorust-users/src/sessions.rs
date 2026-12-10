//! Who is logged in and who was, for `who`, `w` and `last`.
//!
//! MooRust has no binary utmp. Two small text files take its place, one record per line:
//!   `login USER TTY FROM TIME PID` and `logout USER TTY FROM TIME PID`
//! `/run/utmp.txt` holds the sessions open now (it lives in RAM, so a reboot empties it) and
//! `/var/log/wtmp.txt` keeps the history (it is on the persistent disk when there is one).
//! PID is the process that lives as long as the session, so a reader can drop a session whose
//! program died without saying goodbye.

use std::fs;
use std::io::Write;
use std::path::Path;

pub const UTMP: &str = "/run/utmp.txt";
pub const WTMP: &str = "/var/log/wtmp.txt";
/// The history is cut to its newer half beyond this size.
const WTMP_MAX: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// `true` for a login record, `false` for a logout.
    pub login: bool,
    pub user: String,
    /// `tty1`, `ttyS0`, `pts/0`, or `seat0` for the desktop.
    pub tty: String,
    /// The remote address, or `-` for a local login.
    pub from: String,
    /// Seconds since 1970.
    pub time: u64,
    pub pid: u32,
}

/// Fields are separated by spaces, so none may contain one (or be empty).
fn field(text: &str) -> String {
    let t: String = text.chars().map(|c| if c.is_whitespace() { '_' } else { c }).collect();
    if t.is_empty() {
        "-".into()
    } else {
        t
    }
}

impl Entry {
    pub fn new(user: &str, tty: &str, from: &str, time: u64, pid: u32) -> Entry {
        Entry { login: true, user: field(user), tty: field(tty), from: field(from), time, pid }
    }

    pub fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            if self.login { "login" } else { "logout" },
            self.user,
            self.tty,
            self.from,
            self.time,
            self.pid
        )
    }

    pub fn parse(line: &str) -> Option<Entry> {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [kind, user, tty, from, time, pid] = f[..] else { return None };
        let login = match kind {
            "login" => true,
            "logout" => false,
            _ => return None,
        };
        Some(Entry {
            login,
            user: user.into(),
            tty: tty.into(),
            from: from.into(),
            time: time.parse().ok()?,
            pid: pid.parse().ok()?,
        })
    }

    /// `-` stands for "no remote address".
    pub fn remote(&self) -> Option<&str> {
        (self.from != "-").then_some(self.from.as_str())
    }
}

pub fn parse_all(text: &str) -> Vec<Entry> {
    text.lines().filter_map(Entry::parse).collect()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

/// The terminal on a descriptor, as `who` names it: `/dev/pts/0` becomes `pts/0`.
pub fn tty_name(fd: i32) -> String {
    fs::read_link(format!("/proc/self/fd/{}", fd))
        .ok()
        .and_then(|p| p.to_str().and_then(|s| s.strip_prefix("/dev/")).map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

fn append(path: &Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // Keep the history from growing without end: drop its older half.
    if fs::metadata(path).is_ok_and(|m| m.len() > WTMP_MAX) {
        if let Ok(text) = fs::read_to_string(path) {
            let half = text.len() / 2;
            let cut = text[half..].find('\n').map_or(text.len(), |i| half + i + 1);
            let _ = fs::write(path, &text[cut..]);
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", line);
    }
}

/// Replace the open-sessions file in one step, so a reader never sees half of it.
fn rewrite(path: &Path, entries: &[Entry]) {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let text: String = entries.iter().map(|e| e.line() + "\n").collect();
    if fs::write(&tmp, text).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Record a login in `utmp` (open sessions) and `wtmp` (history). Failing to write is not an
/// error: being unable to log in because /var/log is full would be far worse.
pub fn start_in(utmp: &Path, wtmp: &Path, entry: &Entry, alive: impl Fn(u32) -> bool) {
    let mut open: Vec<Entry> = parse_all(&fs::read_to_string(utmp).unwrap_or_default())
        .into_iter()
        .filter(|e| e.pid != entry.pid && alive(e.pid))
        .collect();
    open.push(entry.clone());
    rewrite(utmp, &open);
    append(wtmp, &entry.line());
}

/// Close the session of `pid`: off the open list, and a logout line in the history.
pub fn end_in(utmp: &Path, wtmp: &Path, pid: u32, time: u64) {
    let open = parse_all(&fs::read_to_string(utmp).unwrap_or_default());
    let (gone, rest): (Vec<Entry>, Vec<Entry>) = open.into_iter().partition(|e| e.pid == pid);
    if gone.is_empty() {
        return;
    }
    rewrite(utmp, &rest);
    for e in gone {
        append(wtmp, &Entry { login: false, time, ..e }.line());
    }
}

/// Called by `login`, `sshd` and the desktop when someone logs in.
pub fn start(user: &str, tty: &str, from: &str, pid: u32) {
    start_in(Path::new(UTMP), Path::new(WTMP), &Entry::new(user, tty, from, now(), pid), alive);
}

/// Called when that session ends; `pid` is the one given to [`start`].
pub fn end(pid: u32) {
    end_in(Path::new(UTMP), Path::new(WTMP), pid, now());
}

/// The sessions open now (those whose program has died are left out).
pub fn current() -> Vec<Entry> {
    parse_all(&fs::read_to_string(UTMP).unwrap_or_default()).into_iter().filter(|e| alive(e.pid)).collect()
}

/// Every login and logout recorded, oldest first.
pub fn history() -> Vec<Entry> {
    parse_all(&fs::read_to_string(WTMP).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_round_trip() {
        let e = Entry::new("root", "pts/0", "10.0.2.2", 1_700_000_000, 42);
        assert_eq!(e.line(), "login root pts/0 10.0.2.2 1700000000 42");
        assert_eq!(Entry::parse(&e.line()), Some(e.clone()));
        let out = Entry { login: false, ..e };
        assert_eq!(Entry::parse("logout root pts/0 10.0.2.2 1700000000 42"), Some(out));
        // Spaces and empty fields cannot break the columns.
        let odd = Entry::new("a b", "", "", 1, 2);
        assert_eq!(odd.line(), "login a_b - - 1 2");
        assert_eq!(odd.remote(), None);
        assert_eq!(Entry::parse("login root tty1 - x 1"), None);
        assert_eq!(Entry::parse("hello"), None);
    }

    #[test]
    fn start_and_end() {
        let dir = std::env::temp_dir().join(format!("moorust-sessions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (utmp, wtmp) = (dir.join("run/utmp.txt"), dir.join("log/wtmp.txt"));
        fs::create_dir_all(dir.join("run")).unwrap();
        let living = |pid: u32| pid != 99;
        // A session whose program died (pid 99) is cleaned away by the next login.
        fs::write(&utmp, "login ghost tty2 - 5 99\n").unwrap();
        start_in(&utmp, &wtmp, &Entry::new("root", "ttyS0", "-", 10, 1), living);
        start_in(&utmp, &wtmp, &Entry::new("ana", "pts/0", "10.0.2.2", 20, 2), living);
        let open = parse_all(&fs::read_to_string(&utmp).unwrap());
        assert_eq!(open.iter().map(|e| e.user.as_str()).collect::<Vec<_>>(), ["root", "ana"]);
        end_in(&utmp, &wtmp, 1, 30);
        end_in(&utmp, &wtmp, 7, 31); // unknown: nothing happens
        let open = parse_all(&fs::read_to_string(&utmp).unwrap());
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].user, "ana");
        assert_eq!(
            fs::read_to_string(&wtmp).unwrap(),
            "login root ttyS0 - 10 1\nlogin ana pts/0 10.0.2.2 20 2\nlogout root ttyS0 - 30 1\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
