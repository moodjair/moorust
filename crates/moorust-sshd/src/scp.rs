//! The server half of the old scp protocol (`scp -O` in OpenSSH 9+, and older clients):
//! the client runs `scp -t PATH` (we receive, "sink") or `scp -f PATH...` (we send,
//! "source") through an ordinary exec request, so this already runs as the logged-in
//! user, with their rights, like any command they could type.
//!
//! The protocol is line based: `C0644 1234 name` announces a file (its bytes follow),
//! `D0755 0 name` enters a directory and `E` leaves it, `T<mtime> 0 <atime> 0` gives the
//! times of what comes next. Each step is answered with one byte: 0 = ok, 1 = warning
//! (a message line follows), 2 = fatal error.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Is this `scp` call the server side (`-t` or `-f`)? Otherwise it is the user's client.
/// Only the flags in front count, and not the client's options that carry a value
/// (`-oStrictHostKeyChecking=no` has a `t` in it but is not `-t`).
pub fn is_server(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.starts_with('-') && *a != "--")
        .filter_map(|a| a.strip_prefix('-'))
        .filter(|f| !f.starts_with(['-', 'c', 'D', 'F', 'i', 'J', 'l', 'o', 'P', 'S', 'X']))
        .any(|f| f.contains(['t', 'f']))
}

pub struct Scp<R: BufRead, W: Write> {
    r: R,
    w: W,
    pub recursive: bool,
    pub preserve: bool,
    pub want_dir: bool,
    /// Something failed (the exit status is then 1).
    pub errors: bool,
}

type Times = Option<(i64, i64)>;

fn bad(msg: &str) -> io::Error {
    io::Error::other(msg.to_string())
}

fn message_of(e: &io::Error) -> String {
    let text = e.to_string();
    match text.find(" (os error") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

fn set_times(path: &Path, (mtime, atime): (i64, i64)) -> io::Result<()> {
    let t = |s: i64| rustix::fs::Timespec { tv_sec: s, tv_nsec: 0 };
    let ts = rustix::fs::Timestamps { last_access: t(atime), last_modification: t(mtime) };
    rustix::fs::utimensat(rustix::fs::CWD, path, &ts, rustix::fs::AtFlags::empty())
        .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))
}

impl<R: BufRead, W: Write> Scp<R, W> {
    pub fn new(r: R, w: W) -> Self {
        Scp { r, w, recursive: false, preserve: false, want_dir: false, errors: false }
    }

    fn ack(&mut self) -> io::Result<()> {
        self.w.write_all(&[0])?;
        self.w.flush()
    }

    /// Tell the other side about a problem it can live with (code 1); we go on.
    fn warn(&mut self, msg: &str) -> io::Result<()> {
        self.errors = true;
        let line = format!("\x01scp: {}\n", msg.replace('\n', " "));
        self.w.write_all(line.as_bytes())?;
        self.w.flush()
    }

    fn fatal(&mut self, msg: &str) -> io::Error {
        self.errors = true;
        let _ = self.w.write_all(format!("\x02scp: {}\n", msg.replace('\n', " ")).as_bytes());
        let _ = self.w.flush();
        bad(msg)
    }

    fn line(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        // A protocol line is short; a megabyte without a newline is not scp.
        let n = (&mut self.r).take(64 * 1024).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.pop() != Some(b'\n') {
            return Err(bad("protocol error: line too long or cut short"));
        }
        Ok(Some(buf))
    }

    /// Read the other side's answer: Ok(true) all good, Ok(false) a warning it printed.
    fn response(&mut self) -> io::Result<bool> {
        let mut b = [0u8; 1];
        self.r.read_exact(&mut b)?;
        match b[0] {
            0 => Ok(true),
            code @ (1 | 2) => {
                let msg = self.line()?.unwrap_or_default();
                eprintln!("{}", String::from_utf8_lossy(&msg));
                self.errors = true;
                if code == 2 {
                    Err(bad("the other side gave up"))
                } else {
                    Ok(false)
                }
            }
            _ => Err(bad("protocol error: bad response")),
        }
    }

    // ---- receiving: scp -t TARGET ----

    /// Receive into `target`. At the top `level` is 0; directories recurse with level + 1.
    pub fn sink(&mut self, target: &Path, level: usize) -> io::Result<()> {
        let is_dir = fs::metadata(target).is_ok_and(|m| m.is_dir());
        if self.want_dir && !is_dir {
            return Err(self.fatal(&format!("{}: Not a directory", target.display())));
        }
        self.ack()?;
        let mut times: Times = None;
        loop {
            let Some(line) = self.line()? else {
                return if level == 0 { Ok(()) } else { Err(bad("connection closed in a directory")) };
            };
            let Some((&kind, rest)) = line.split_first() else {
                return Err(self.fatal("protocol error: empty line"));
            };
            match kind {
                1 | 2 => {
                    // The sender had a problem with one of its files; it says so, we pass it on.
                    eprintln!("{}", String::from_utf8_lossy(rest));
                    self.errors = true;
                    if kind == 2 {
                        return Err(bad("the other side gave up"));
                    }
                }
                b'E' => {
                    if level == 0 {
                        return Err(self.fatal("protocol error: unexpected E"));
                    }
                    self.ack()?;
                    return Ok(());
                }
                b'T' => {
                    let text = String::from_utf8_lossy(rest);
                    let f: Vec<i64> = text.split_whitespace().filter_map(|n| n.parse().ok()).collect();
                    if f.len() != 4 {
                        return Err(self.fatal("protocol error: bad time line"));
                    }
                    times = Some((f[0], f[2]));
                    self.ack()?;
                }
                b'C' | b'D' => {
                    let (mode, size, name) = match parse_entry(rest) {
                        Ok(v) => v,
                        Err(msg) => return Err(self.fatal(&msg)),
                    };
                    let dest = if is_dir { target.join(&name) } else { target.to_path_buf() };
                    let t = times.take();
                    if kind == b'D' {
                        if !self.recursive {
                            return Err(self.fatal("received directory without -r"));
                        }
                        self.receive_dir(&dest, mode, t, level)?;
                    } else {
                        self.receive_file(&dest, mode, size, t)?;
                    }
                }
                _ => return Err(self.fatal(&format!("protocol error: unexpected {:?}", kind as char))),
            }
        }
    }

    fn receive_dir(&mut self, dest: &Path, mode: u32, times: Times, level: usize) -> io::Result<()> {
        let created = match fs::metadata(dest) {
            Ok(m) if m.is_dir() => false,
            Ok(_) => return self.warn(&format!("{}: Not a directory", dest.display())),
            Err(_) => {
                // Writable by us while we fill it; the real mode is set afterwards.
                if let Err(e) = fs::DirBuilder::new().mode(mode | 0o700).create(dest) {
                    return self.warn(&format!("{}: {}", dest.display(), message_of(&e)));
                }
                true
            }
        };
        // The recursive sink's first byte (its "ready") is our answer to the D line.
        self.sink(dest, level + 1)?;
        if let Some(t) = times {
            let _ = set_times(dest, t);
        }
        if self.preserve {
            let _ = fs::set_permissions(dest, fs::Permissions::from_mode(mode));
        } else if created && mode & 0o700 != 0o700 {
            // Take back the owner bits we added; the umask already trimmed the rest.
            if let Ok(m) = fs::metadata(dest) {
                let now = (m.mode() & 0o7777 & !0o700) | (mode & 0o700);
                let _ = fs::set_permissions(dest, fs::Permissions::from_mode(now));
            }
        }
        Ok(())
    }

    fn receive_file(&mut self, dest: &Path, mode: u32, size: u64, times: Times) -> io::Result<()> {
        let file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(dest);
        let mut file = match file {
            Ok(f) => f,
            // Not fatal: the sender skips this file and goes on with the next.
            Err(e) => return self.warn(&format!("{}: {}", dest.display(), message_of(&e))),
        };
        self.ack()?;
        // Stream: never more than one buffer of the file in memory.
        let mut left = size;
        let mut buf = vec![0u8; 64 * 1024];
        let mut write_err: Option<io::Error> = None;
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = self.r.read(&mut buf[..want])?;
            if n == 0 {
                return Err(bad("connection closed in the middle of a file"));
            }
            if write_err.is_none() {
                if let Err(e) = file.write_all(&buf[..n]) {
                    // Keep reading what the sender sends, to stay in step with it.
                    write_err = Some(e);
                }
            }
            left -= n as u64;
        }
        // The sender's verdict on the data (it says so if its copy failed half way); we
        // answer in any case, as OpenSSH does, so both sides stay in step.
        self.response()?;
        if self.preserve {
            let _ = file.set_permissions(fs::Permissions::from_mode(mode));
        }
        drop(file);
        if let Some(t) = times {
            let _ = set_times(dest, t);
        }
        match write_err {
            Some(e) => self.warn(&format!("{}: {}", dest.display(), message_of(&e))),
            None => self.ack(),
        }
    }

    // ---- sending: scp -f PATH... ----

    pub fn source(&mut self, paths: &[String]) -> io::Result<()> {
        // The receiver says it is ready first.
        if !self.response()? {
            return Ok(());
        }
        for p in paths {
            self.send_path(Path::new(p))?;
        }
        Ok(())
    }

    fn send_path(&mut self, path: &Path) -> io::Result<()> {
        let name: Vec<u8> = match path.file_name() {
            Some(n) => n.as_bytes().to_vec(),
            None if path == Path::new(".") || path.as_os_str().is_empty() => b".".to_vec(),
            None => return self.warn(&format!("{}: cannot send this", path.display())),
        };
        if name.contains(&b'\n') {
            // A newline would end the protocol line early.
            return self.warn(&format!("{:?}: name contains a newline", path));
        }
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => return self.warn(&format!("{}: {}", path.display(), message_of(&e))),
        };
        if meta.is_dir() {
            if !self.recursive {
                return self.warn(&format!("{}: not a regular file", path.display()));
            }
            return self.send_dir(path, &name, &meta);
        }
        if !meta.is_file() {
            return self.warn(&format!("{}: not a regular file", path.display()));
        }
        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(e) => return self.warn(&format!("{}: {}", path.display(), message_of(&e))),
        };
        let meta = file.metadata()?;
        if self.preserve && !self.send_times(&meta)? {
            return Ok(());
        }
        let size = meta.len();
        self.header(format!("C{:04o} {} ", meta.mode() & 0o7777, size), &name)?;
        if !self.response()? {
            return Ok(());
        }
        let mut left = size;
        let mut buf = vec![0u8; 64 * 1024];
        let mut read_err: Option<io::Error> = None;
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = if read_err.is_some() {
                0
            } else {
                match file.read(&mut buf[..want]) {
                    Ok(n) => n,
                    Err(e) => {
                        read_err = Some(e);
                        0
                    }
                }
            };
            if n == 0 {
                // The file shrank or failed: we promised `size` bytes, so send zeros and
                // report the problem instead of the final OK.
                read_err.get_or_insert_with(|| bad("file shrank while being sent"));
                buf[..want].fill(0);
                self.w.write_all(&buf[..want])?;
                left -= want as u64;
                continue;
            }
            self.w.write_all(&buf[..n])?;
            left -= n as u64;
        }
        match read_err {
            Some(e) => self.warn(&format!("{}: {}", path.display(), message_of(&e)))?,
            None => self.ack()?,
        }
        self.response()?;
        Ok(())
    }

    fn send_times(&mut self, meta: &fs::Metadata) -> io::Result<bool> {
        self.w.write_all(format!("T{} 0 {} 0\n", meta.mtime().max(0), meta.atime().max(0)).as_bytes())?;
        self.w.flush()?;
        self.response()
    }

    fn header(&mut self, head: String, name: &[u8]) -> io::Result<()> {
        self.w.write_all(head.as_bytes())?;
        self.w.write_all(name)?;
        self.w.write_all(b"\n")?;
        self.w.flush()
    }

    fn send_dir(&mut self, path: &Path, name: &[u8], meta: &fs::Metadata) -> io::Result<()> {
        let entries = match fs::read_dir(path) {
            Ok(d) => d,
            Err(e) => return self.warn(&format!("{}: {}", path.display(), message_of(&e))),
        };
        if self.preserve && !self.send_times(meta)? {
            return Ok(());
        }
        self.header(format!("D{:04o} 0 ", meta.mode() & 0o7777), name)?;
        if !self.response()? {
            return Ok(());
        }
        let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        names.sort();
        for p in names {
            self.send_path(&p)?;
        }
        self.w.write_all(b"E\n")?;
        self.w.flush()?;
        self.response()?;
        Ok(())
    }
}

/// `0644 1234 name` from a C or D line. The name must be a plain name: a sender may not
/// put files outside the target with `../x` or `a/b`, nor name the target itself.
fn parse_entry(rest: &[u8]) -> Result<(u32, u64, OsString), String> {
    let mut f = rest.splitn(3, |&b| b == b' ');
    let mut field = || f.next().and_then(|s| std::str::from_utf8(s).ok());
    let mode = field().and_then(|m| u32::from_str_radix(m, 8).ok()).filter(|m| *m <= 0o7777);
    let size = field().and_then(|s| s.parse::<u64>().ok());
    // Names are raw bytes in the protocol; non-UTF-8 ones are kept as they are.
    let name = f.next().unwrap_or(b"");
    let (Some(mode), Some(size)) = (mode, size) else {
        return Err("protocol error: bad file line".into());
    };
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(format!("protocol error: unexpected filename: {:?}", String::from_utf8_lossy(name)));
    }
    Ok((mode, size, OsStr::from_bytes(name).to_os_string()))
}

/// `scp -t`/`scp -f` as run by a remote client.
pub fn serve(args: &[String]) -> i32 {
    let mut sink = false;
    let mut source = false;
    let mut paths = Vec::new();
    let mut stdin = BufReader::with_capacity(64 * 1024, io::stdin().lock());
    let stdout = io::stdout().lock();
    let mut it = args.iter();
    let mut flags = (false, false, false);
    while let Some(a) = it.next() {
        if a == "--" {
            paths.extend(it.by_ref().cloned());
        } else if let Some(f) = a.strip_prefix('-').filter(|f| !f.is_empty()) {
            for c in f.chars() {
                match c {
                    't' => sink = true,
                    'f' => source = true,
                    'r' => flags.0 = true,
                    'p' => flags.1 = true,
                    'd' => flags.2 = true,
                    // -v (verbose), -q, -E and the like change nothing on this side.
                    _ => {}
                }
            }
        } else {
            paths.push(a.clone());
        }
    }
    let mut s = Scp::new(&mut stdin, stdout);
    (s.recursive, s.preserve, s.want_dir) = flags;
    let res = if sink && !source {
        match paths.as_slice() {
            [target] => s.sink(Path::new(target), 0),
            _ => Err(s.fatal("ambiguous target")),
        }
    } else if source && !sink {
        s.source(&paths)
    } else {
        eprintln!("scp: give one of -t and -f");
        return 1;
    };
    match res {
        Ok(()) if !s.errors => 0,
        Ok(()) => 1,
        Err(e) => {
            if !s.errors {
                eprintln!("scp: {}", e);
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sftp_server::tests::temp_dir;

    fn run_sink(target: &Path, recursive: bool, input: &[u8]) -> (io::Result<()>, Vec<u8>) {
        let mut out = Vec::new();
        let mut s = Scp::new(input, &mut out);
        s.recursive = recursive;
        let r = s.sink(target, 0);
        (r, out)
    }

    #[test]
    fn server_mode_detection() {
        let v = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(is_server(&v("-t /tmp")));
        assert!(is_server(&v("-v -r -d -t -- /x")));
        assert!(is_server(&v("-f a b")));
        assert!(!is_server(&v("-r src host:dst")));
        assert!(!is_server(&v("-P 2222 a host:")));
        assert!(!is_server(&v("a -- -t")));
    }

    #[test]
    fn receives_files_and_directories() {
        let dir = temp_dir("scp-sink");
        // One file into an existing directory, with times.
        let mut input = b"T1000000 0 1000001 0\nC0640 5 hello.txt\nhello\0".to_vec();
        // A tree: D sub, file inside, E.
        input.extend(b"D0750 0 sub\nC0600 3 inner\nabc\0E\n");
        let (r, out) = run_sink(&dir, true, &input);
        r.unwrap();
        assert!(out.iter().all(|&b| b == 0), "only OKs: {:?}", out);
        assert_eq!(fs::read(dir.join("hello.txt")).unwrap(), b"hello");
        let m = fs::metadata(dir.join("hello.txt")).unwrap();
        assert_eq!((m.mtime(), m.mode() & 0o777 & !0o022), (1000000, 0o640 & !0o022));
        assert_eq!(fs::read(dir.join("sub/inner")).unwrap(), b"abc");
        assert_eq!(fs::metadata(dir.join("sub")).unwrap().mode() & 0o777, 0o750);

        // A target that does not exist is the new name of the single file.
        let (r, _) = run_sink(&dir.join("renamed"), false, b"C0644 2 whatever\nhi\0");
        r.unwrap();
        assert_eq!(fs::read(dir.join("renamed")).unwrap(), b"hi");
        // ... or of the directory with -r.
        let (r, _) = run_sink(&dir.join("newdir"), true, b"D0755 0 orig\nC0644 1 f\nx\0E\n");
        r.unwrap();
        assert_eq!(fs::read(dir.join("newdir/f")).unwrap(), b"x");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_names_that_leave_the_target() {
        let dir = temp_dir("scp-evil");
        for evil in ["../escape", "a/b", "..", "."] {
            let input = format!("C0644 1 {}\nx\0", evil);
            let (r, out) = run_sink(&dir, false, input.as_bytes());
            assert!(r.is_err(), "{}", evil);
            assert!(out.contains(&2), "fatal answer for {}", evil);
        }
        assert!(!dir.parent().unwrap().join("escape").exists());
        // A directory without -r is refused too.
        let (r, _) = run_sink(&dir, false, b"D0755 0 d\nE\n");
        assert!(r.is_err());
        // -d: the target must be a directory.
        let mut out = Vec::new();
        let mut s = Scp::new(&b""[..], &mut out);
        s.want_dir = true;
        assert!(s.sink(&dir.join("nothing-here"), 0).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritable_file_is_a_warning_not_the_end() {
        let dir = temp_dir("scp-warn");
        fs::create_dir(dir.join("x")).unwrap();
        // "x" is a directory, so it cannot be opened as a file: warning, then the next file works.
        let (r, out) = run_sink(&dir, false, b"C0644 1 x\nC0644 2 y\nhi\0");
        r.unwrap();
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 1, "warning for x: {:?}", String::from_utf8_lossy(&out));
        assert_eq!(fs::read(dir.join("y")).unwrap(), b"hi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sends_files_and_directories() {
        let dir = temp_dir("scp-source");
        fs::create_dir(dir.join("d")).unwrap();
        fs::write(dir.join("d/one"), "1").unwrap();
        fs::write(dir.join("top"), "topdata").unwrap();
        // The receiver acknowledges everything with a 0.
        let acks = [0u8; 32];
        let mut out = Vec::new();
        let mut s = Scp::new(&acks[..], &mut out);
        s.recursive = true;
        let paths = [dir.join("top"), dir.join("d")].map(|p| p.to_string_lossy().into_owned());
        s.source(&paths).unwrap();
        let errors = s.errors;
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("C0"), "{}", text);
        assert!(text.contains(" 7 top\ntopdata\0"), "{:?}", text);
        assert!(text.contains(" 0 d\nC0"), "{:?}", text);
        assert!(text.contains(" 1 one\n1\0E\n"), "{:?}", text);
        assert!(!errors);
        // A directory without -r is a warning.
        let mut out = Vec::new();
        let mut s = Scp::new(&acks[..], &mut out);
        s.source(&paths[1..]).unwrap();
        assert!(s.errors);
        assert!(out.starts_with(b"\x01scp:"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sink_and_source_talk_to_each_other() {
        // Send a tree with our source into our sink through pipes, as two machines would.
        let from = temp_dir("scp-a");
        let to = temp_dir("scp-b");
        fs::create_dir_all(from.join("tree/deep")).unwrap();
        let big: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(from.join("tree/deep/big"), &big).unwrap();
        fs::write(from.join("tree/small"), "s").unwrap();
        let (a_read, b_write) = std::io::pipe().unwrap();
        let (b_read, a_write) = std::io::pipe().unwrap();
        let src = from.join("tree").to_string_lossy().into_owned();
        let t = std::thread::spawn(move || {
            let mut s = Scp::new(BufReader::new(a_read), a_write);
            s.recursive = true;
            s.preserve = true;
            s.source(&[src]).unwrap();
        });
        let mut s = Scp::new(BufReader::new(b_read), b_write);
        s.recursive = true;
        s.preserve = true;
        s.sink(&to, 0).unwrap();
        t.join().unwrap();
        assert_eq!(fs::read(to.join("tree/deep/big")).unwrap(), big);
        assert_eq!(fs::read(to.join("tree/small")).unwrap(), b"s");
        let (a, b) = (fs::metadata(from.join("tree/small")).unwrap(), fs::metadata(to.join("tree/small")).unwrap());
        assert_eq!((a.mtime(), a.mode()), (b.mtime(), b.mode()), "-p keeps times and modes");
        let _ = fs::remove_dir_all(&from);
        let _ = fs::remove_dir_all(&to);
    }
}
