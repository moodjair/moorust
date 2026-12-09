//! Remote directories for the file manager, reached through the `ssh` command.
//! Listings, downloads, uploads and deletes are plain commands run on the other side
//! (`ls`, `cat`, `rm`), so any SSH server works, with no extra software on it.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq)]
pub struct Remote {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
    /// Trust a host key not seen before (after the user said yes).
    pub accept_new: bool,
}

pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
}

/// `[ssh://|sftp://|scp://]user@host[:port][/path]`, also `user@host:path`.
pub fn parse(text: &str) -> Option<(Remote, String)> {
    let (scheme, rest) = match text.split_once("://") {
        Some((s, r)) if matches!(s, "ssh" | "sftp" | "scp") => (true, r),
        Some(_) => return None,
        None => (false, text),
    };
    let (user, rest) = match rest.split_once('@') {
        Some((u, r)) if !u.is_empty() && !u.contains('/') => (u.to_string(), r),
        Some(_) => return None,
        None if scheme => (String::new(), rest), // the user comes from ~/.ssh/config
        None => return None,
    };
    let (hostport, path) = if scheme {
        match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        }
    } else {
        // user@host:path (the path after the colon), or user@host
        match rest.split_once(':') {
            Some((h, p)) if !p.chars().all(|c| c.is_ascii_digit()) => (h, p.to_string()),
            _ => (rest, "/".to_string()),
        }
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (hostport, 22),
    };
    if host.is_empty() || host.contains(char::is_whitespace) || user.contains(char::is_whitespace) {
        return None;
    }
    let path = if path.is_empty() { "/".to_string() } else { path };
    Some((Remote { user, host: host.to_string(), port, password: None, accept_new: false }, path))
}

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Join and tidy remote paths (`..`, `.`, absolute targets).
pub fn join(base: &Path, to: &Path) -> PathBuf {
    let mut parts: Vec<String> = Vec::new();
    let all = if to.is_absolute() { to.to_path_buf() } else { base.join(to) };
    for c in all.to_string_lossy().split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c.to_string()),
        }
    }
    PathBuf::from(format!("/{}", parts.join("/")))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn year_of(now: i64) -> i64 {
    // Good enough for "which year was this month/day": invert days_from_civil roughly.
    let mut y = 1970 + now / 31_556_952;
    while days_from_civil(y + 1, 1, 1) * 86400 <= now {
        y += 1;
    }
    while days_from_civil(y, 1, 1) * 86400 > now {
        y -= 1;
    }
    y
}

fn parse_mode(s: &str) -> u32 {
    let b = s.as_bytes();
    if b.len() < 10 {
        return 0o644;
    }
    let mut mode = 0;
    for (i, bit) in [0o400, 0o200, 0o100, 0o040, 0o020, 0o010, 0o004, 0o002, 0o001].iter().enumerate() {
        let c = b[1 + i];
        let on = match i {
            2 | 5 | 8 => matches!(c, b'x' | b's' | b't'),
            _ => c != b'-',
        };
        if on {
            mode |= bit;
        }
    }
    mode
}

/// One line of `ls -lAnL` (the same on GNU, busybox and uutils).
pub fn parse_ls_line(line: &str, now: i64) -> Option<RemoteEntry> {
    let mut fields: Vec<&str> = Vec::new();
    let mut rest = line;
    while fields.len() < 8 {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        fields.push(&rest[..end]);
        rest = &rest[end..];
    }
    let name = rest.strip_prefix(' ').unwrap_or(rest);
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let kind = fields[0].as_bytes().first().copied()?;
    if !matches!(kind, b'-' | b'd' | b'l' | b'c' | b'b' | b'p' | b's') {
        return None;
    }
    // "dev, dev" columns of device files push everything one to the right; skip those lines.
    let size: u64 = fields[4].parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| *m == fields[5])? as i64
        + 1;
    let day: i64 = fields[6].parse().ok()?;
    let mtime = if let Some((h, m)) = fields[7].split_once(':') {
        let mut y = year_of(now);
        let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
        let t = days_from_civil(y, month, day) * 86400 + h * 3600 + m * 60;
        if t > now + 86400 {
            y -= 1;
        }
        days_from_civil(y, month, day) * 86400 + h * 3600 + m * 60
    } else {
        days_from_civil(fields[7].parse().ok()?, month, day) * 86400
    };
    Some(RemoteEntry {
        name: name.to_string(),
        is_dir: kind == b'd',
        size,
        mtime,
        mode: parse_mode(fields[0]),
    })
}

impl Remote {
    pub fn label(&self) -> String {
        let who = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
        if self.port == 22 {
            format!("{}{}", who, self.host)
        } else {
            format!("{}{}:{}", who, self.host, self.port)
        }
    }

    /// The `ssh` command, set up never to ask anything on the terminal.
    fn base(&self, batch: bool) -> Command {
        let mut cmd = Command::new("ssh");
        // The port is left out when it is the usual one, so a nickname in ~/.ssh/config can set it.
        if self.port != 22 {
            cmd.arg("-p").arg(self.port.to_string());
        }
        if self.user.is_empty() {
            cmd.arg(&self.host);
        } else {
            cmd.arg(format!("{}@{}", self.user, self.host));
        }
        if self.accept_new {
            cmd.env("MOORUST_SSH_ACCEPT_NEW", "1");
        }
        if batch {
            cmd.env("MOORUST_SSH_BATCH", "1");
        }
        if let Some(p) = &self.password {
            cmd.env("SSHPASS", p);
        }
        cmd
    }

    /// An interactive login on the remote machine (Ctrl+O on a remote panel).
    pub fn login(&self, dir: &Path) -> Command {
        let mut cmd = self.base(false);
        cmd.arg(format!("cd {} && exec \"${{SHELL:-/bin/sh}}\" -l", quote(&dir.to_string_lossy())));
        cmd
    }

    fn run(&self, script: &str, stdin: Stdio, stdout: Stdio) -> io::Result<(i32, Vec<u8>, Vec<u8>)> {
        let mut cmd = self.base(true);
        cmd.arg(script).stdin(stdin).stdout(stdout).stderr(Stdio::piped());
        let out = cmd.spawn()?.wait_with_output()?;
        Ok((out.status.code().unwrap_or(255), out.stdout, out.stderr))
    }

    fn check(code: i32, err: &[u8]) -> io::Result<()> {
        if code == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(err);
        // Host key problems are the line that matters, not the "connect failed" after them.
        if let Some(l) = text.lines().find(|l| l.contains("is not known") || l.contains("HAS CHANGED")) {
            return Err(io::Error::other(l.trim().to_string()));
        }
        let line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("command failed");
        Err(io::Error::other(line.trim().to_string()))
    }

    pub fn list(&self, dir: &Path) -> io::Result<Vec<RemoteEntry>> {
        let script = format!("cd {} || exit 3; o=$(ls -lAnL . 2>/dev/null); if [ -n \"$o\" ]; then echo \"$o\"; else ls -lAn .; fi; exit 0", quote(&dir.to_string_lossy()));
        let (code, out, err) = self.run(&script, Stdio::null(), Stdio::piped())?;
        if code == 3 && err.is_empty() {
            return Err(io::Error::other("cannot enter this directory"));
        }
        Self::check(code, &err)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(String::from_utf8_lossy(&out).lines().filter_map(|l| parse_ls_line(l, now)).collect())
    }

    pub fn download(&self, path: &Path, dest: &Path) -> io::Result<()> {
        let file = File::create(dest)?;
        let script = format!("cat -- {}", quote(&path.to_string_lossy()));
        let (code, _, err) = self.run(&script, Stdio::null(), Stdio::from(file))?;
        Self::check(code, &err)
    }

    pub fn upload(&self, src: &Path, path: &Path) -> io::Result<()> {
        let file = File::open(src)?;
        let script = format!("cat > {}", quote(&path.to_string_lossy()));
        let (code, _, err) = self.run(&script, Stdio::from(file), Stdio::null())?;
        Self::check(code, &err)
    }

    pub fn mkdir(&self, path: &Path) -> io::Result<()> {
        let script = format!("mkdir -p -- {}", quote(&path.to_string_lossy()));
        let (code, _, err) = self.run(&script, Stdio::null(), Stdio::null())?;
        Self::check(code, &err)
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        let script = format!("rm -rf -- {}", quote(&path.to_string_lossy()));
        let (code, _, err) = self.run(&script, Stdio::null(), Stdio::null())?;
        Self::check(code, &err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let (r, p) = parse("sftp://admin@10.0.0.5:2222/var/log").unwrap();
        assert_eq!((r.user.as_str(), r.host.as_str(), r.port, p.as_str()), ("admin", "10.0.0.5", 2222, "/var/log"));
        let (r, p) = parse("ssh://nickname").unwrap();
        assert_eq!((r.user.as_str(), r.host.as_str(), r.port, p.as_str()), ("", "nickname", 22, "/"));
        assert_eq!(r.label(), "nickname");
        let (r, p) = parse("bob@srv:/etc").unwrap();
        assert_eq!((r.host.as_str(), p.as_str()), ("srv", "/etc"));
        let (r, p) = parse("bob@srv:2200").unwrap();
        assert_eq!((r.port, p.as_str()), (2200, "/"));
        assert!(parse("/etc/passwd").is_none());
        assert!(parse("http://a@b").is_none());
        assert!(parse("cd").is_none());
    }

    #[test]
    fn paths() {
        assert_eq!(join(Path::new("/a/b"), Path::new("..")), PathBuf::from("/a"));
        assert_eq!(join(Path::new("/a"), Path::new("../..")), PathBuf::from("/"));
        assert_eq!(join(Path::new("/a"), Path::new("/x/./y")), PathBuf::from("/x/y"));
        assert_eq!(quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn listing() {
        let now = days_from_civil(2026, 12, 9) * 86400 + 5 * 3600;
        let e = parse_ls_line("drwxr-xr-x 2 0 0 4096 Dec  9 04:38 my dir", now).unwrap();
        assert!(e.is_dir && e.name == "my dir" && e.mode == 0o755);
        assert_eq!(e.mtime, days_from_civil(2026, 12, 9) * 86400 + 4 * 3600 + 38 * 60);
        let e = parse_ls_line("-rwxr-xr-x 1 1000 1000 12 Jan  3  2020 run.sh", now).unwrap();
        assert!(!e.is_dir && e.size == 12 && e.mode & 0o111 != 0);
        assert_eq!(e.mtime, days_from_civil(2020, 1, 3) * 86400);
        // A recent-looking date in the future belongs to last year.
        let e = parse_ls_line("-rw-r--r-- 1 0 0 1 Dec 30 10:00 old", now).unwrap();
        assert_eq!(e.mtime, days_from_civil(2025, 12, 30) * 86400 + 10 * 3600);
        assert!(parse_ls_line("total 12", now).is_none());
    }
}
