//! `sftp-server`: the SFTP subsystem. sshd starts it (as `/proc/self/exe` named
//! `sftp-server`) for a "subsystem sftp" request, the same way it starts a shell: already
//! switched to the logged-in user's uid/gid, in their home directory. So every file access
//! below is checked by the kernel against that user's rights: nothing here needs to (or
//! tries to) decide what a user may touch, and a symlink can only lead where the user could
//! go anyway. Never run this as root on someone else's behalf.
//!
//! It answers one request at a time from standard input and writes replies to standard
//! output. Clients pipeline (OpenSSH keeps 64 requests in flight); the requests simply wait
//! in the pipe until we get to them, so nothing is lost and memory stays bounded: each file
//! read or write moves at most one packet (256 KiB), never a whole file.
//!
//! Standard error carries one line per noteworthy action (writes, removals, renames...);
//! sshd copies those lines into /var/log/sshd.log, which this process cannot write itself.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::sftp_proto::*;

/// At most this many files and directories open at once (OpenSSH allows a few hundred).
const MAX_HANDLES: usize = 256;
/// Names per READDIR reply: keeps a reply well under the packet limit.
const NAMES_PER_REPLY: usize = 100;

enum Handle {
    File { file: File },
    Dir { dir: fs::ReadDir, path: PathBuf },
}

pub struct Server {
    handles: HashMap<u32, Handle>,
    next_handle: u32,
    cwd: PathBuf,
    log: Box<dyn FnMut(&str) + Send>,
    /// uid -> name, for listings (read once from /etc/passwd).
    names: HashMap<u32, String>,
    pub bytes_read: u64,
    pub bytes_written: u64,
}

fn path_of(b: &[u8]) -> PathBuf {
    // An empty path means "here", as in OpenSSH.
    if b.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(OsStr::from_bytes(b))
    }
}

/// Turn a system error into an SFTP status, like OpenSSH's errno_to_portable().
fn status_of(e: &io::Error) -> u32 {
    match e.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::EBADF | libc::ELOOP) => FX_NO_SUCH_FILE,
        Some(libc::EPERM | libc::EACCES | libc::EFAULT) => FX_PERMISSION_DENIED,
        Some(libc::ENAMETOOLONG | libc::EINVAL) => FX_BAD_MESSAGE,
        Some(libc::ENOSYS) => FX_OP_UNSUPPORTED,
        _ => match e.kind() {
            io::ErrorKind::NotFound => FX_NO_SUCH_FILE,
            io::ErrorKind::PermissionDenied => FX_PERMISSION_DENIED,
            _ => FX_FAILURE,
        },
    }
}

/// "No such file or directory", without std's " (os error 2)".
fn message_of(e: &io::Error) -> String {
    let text = e.to_string();
    match text.find(" (os error") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

/// Lexical clean-up of an absolute path: `.` and `..` and double slashes go away.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

fn rustix_err(e: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(e.raw_os_error())
}

impl Server {
    pub fn new(log: Box<dyn FnMut(&str) + Send>) -> Server {
        let names = moorust_users::all().into_iter().map(|u| (u.uid, u.name)).collect();
        Server {
            handles: HashMap::new(),
            next_handle: 1,
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            log,
            names,
            bytes_read: 0,
            bytes_written: 0,
        }
    }

    /// The absolute form of a client path, for the log only (access uses the path as given).
    fn shown(&self, p: &Path) -> String {
        format!("{:?}", normalize(&self.cwd.join(p)).to_string_lossy())
    }

    fn note(&mut self, text: String) {
        (self.log)(&text);
    }

    fn status(id: u32, code: u32, msg: &str) -> Vec<u8> {
        let mut o = Out::with_id(STATUS, id);
        o.u32(code).str(msg).str("");
        o.finish()
    }

    fn ok(id: u32) -> Vec<u8> {
        Self::status(id, FX_OK, "Success")
    }

    fn error(id: u32, e: &io::Error) -> Vec<u8> {
        Self::status(id, status_of(e), &message_of(e))
    }

    fn done(id: u32, r: io::Result<()>) -> Vec<u8> {
        match r {
            Ok(()) => Self::ok(id),
            Err(e) => Self::error(id, &e),
        }
    }

    fn new_handle(&mut self, id: u32, h: Handle) -> Vec<u8> {
        if self.handles.len() >= MAX_HANDLES {
            return Self::status(id, FX_FAILURE, "Too many open files");
        }
        let n = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.handles.insert(n, h);
        let mut o = Out::with_id(HANDLE, id);
        o.bytes(n.to_string().as_bytes());
        o.finish()
    }

    fn handle_id(b: &[u8]) -> Option<u32> {
        std::str::from_utf8(b).ok()?.parse().ok()
    }

    fn file(&self, h: &[u8]) -> Option<&File> {
        match self.handles.get(&Self::handle_id(h)?)? {
            Handle::File { file } => Some(file),
            Handle::Dir { .. } => None,
        }
    }

    fn attrs_reply(id: u32, m: io::Result<fs::Metadata>) -> Vec<u8> {
        match m {
            Ok(m) => {
                let mut o = Out::with_id(ATTRS, id);
                o.attrs(&Attrs::from_metadata(&m));
                o.finish()
            }
            Err(e) => Self::error(id, &e),
        }
    }

    fn name_reply(id: u32, name: &[u8]) -> Vec<u8> {
        // OpenSSH sends the path as both name and long name, with no attributes.
        let mut o = Out::with_id(NAME, id);
        o.u32(1).bytes(name).bytes(name).attrs(&Attrs::default());
        o.finish()
    }

    /// Handle one packet (type and payload, without the length). None: answer nothing.
    pub fn process(&mut self, pkt: &[u8]) -> Option<Vec<u8>> {
        let mut r = Reader::new(pkt);
        let kind = r.u8()?;
        if kind == INIT {
            // We speak version 3 whatever the client offers (every client knows 3), and list
            // the OpenSSH extensions we have; anything else is SSH_FX_OP_UNSUPPORTED.
            let mut o = Out::new(VERSION);
            o.u32(3);
            for (name, version) in [
                ("posix-rename@openssh.com", "1"),
                ("statvfs@openssh.com", "2"),
                ("fstatvfs@openssh.com", "2"),
                ("hardlink@openssh.com", "1"),
                ("fsync@openssh.com", "1"),
                ("limits@openssh.com", "1"),
                ("expand-path@openssh.com", "1"),
            ] {
                o.str(name).str(version);
            }
            return Some(o.finish());
        }
        let id = r.u32()?;
        Some(self.request(kind, id, &mut r).unwrap_or_else(|| Self::status(id, FX_BAD_MESSAGE, "Bad message")))
    }

    fn request(&mut self, kind: u8, id: u32, r: &mut Reader) -> Option<Vec<u8>> {
        Some(match kind {
            OPEN => {
                let path = path_of(r.bytes()?);
                let pflags = r.u32()?;
                let attrs = r.attrs()?;
                self.open(id, path, pflags, &attrs)
            }
            CLOSE => {
                let h = Self::handle_id(r.bytes()?);
                match h.and_then(|h| self.handles.remove(&h)) {
                    Some(_) => Self::ok(id),
                    None => Self::status(id, FX_FAILURE, "Invalid handle"),
                }
            }
            READ => {
                let h = r.bytes()?;
                let offset = r.u64()?;
                let len = (r.u32()? as u64).min(MAX_IO) as usize;
                let Some(file) = self.file(h) else {
                    return Some(Self::status(id, FX_FAILURE, "Invalid handle"));
                };
                // Read straight into the reply packet: header first, data after it.
                let mut o = Out::with_id(DATA, id);
                o.u32(0);
                let start = o.buf.len();
                o.buf.resize(start + len, 0);
                match file.read_at(&mut o.buf[start..], offset) {
                    Ok(0) if len > 0 => Self::status(id, FX_EOF, "End of file"),
                    Ok(n) => {
                        o.buf.truncate(start + n);
                        o.buf[start - 4..start].copy_from_slice(&(n as u32).to_be_bytes());
                        self.bytes_read += n as u64;
                        o.finish()
                    }
                    Err(e) => Self::error(id, &e),
                }
            }
            WRITE => {
                let h = r.bytes()?;
                let offset = r.u64()?;
                let data = r.bytes()?;
                let Some(file) = self.file(h) else {
                    return Some(Self::status(id, FX_FAILURE, "Invalid handle"));
                };
                let res = file.write_all_at(data, offset);
                if res.is_ok() {
                    self.bytes_written += data.len() as u64;
                }
                Self::done(id, res)
            }
            LSTAT => Self::attrs_reply(id, fs::symlink_metadata(path_of(r.bytes()?))),
            STAT => Self::attrs_reply(id, fs::metadata(path_of(r.bytes()?))),
            FSTAT => match self.file(r.bytes()?) {
                Some(f) => Self::attrs_reply(id, f.metadata()),
                None => Self::status(id, FX_FAILURE, "Invalid handle"),
            },
            SETSTAT => {
                let path = path_of(r.bytes()?);
                let attrs = r.attrs()?;
                Self::done(id, set_path_attrs(&path, &attrs))
            }
            FSETSTAT => {
                let h = r.bytes()?;
                let attrs = r.attrs()?;
                match self.file(h) {
                    Some(f) => Self::done(id, set_file_attrs(f, &attrs)),
                    None => Self::status(id, FX_FAILURE, "Invalid handle"),
                }
            }
            OPENDIR => {
                let path = path_of(r.bytes()?);
                match fs::read_dir(&path) {
                    Ok(dir) => self.new_handle(id, Handle::Dir { dir, path }),
                    Err(e) => Self::error(id, &e),
                }
            }
            READDIR => self.readdir(id, r.bytes()?),
            REMOVE => {
                let path = path_of(r.bytes()?);
                let res = fs::remove_file(&path);
                if res.is_ok() {
                    self.note(format!("remove {}", self.shown(&path)));
                }
                Self::done(id, res)
            }
            MKDIR => {
                let path = path_of(r.bytes()?);
                let attrs = r.attrs()?;
                let mode = attrs.perms.map_or(0o777, |p| p & 0o7777);
                let res = fs::DirBuilder::new().mode(mode).create(&path);
                if res.is_ok() {
                    self.note(format!("mkdir {}", self.shown(&path)));
                }
                Self::done(id, res)
            }
            RMDIR => {
                let path = path_of(r.bytes()?);
                let res = fs::remove_dir(&path);
                if res.is_ok() {
                    self.note(format!("rmdir {}", self.shown(&path)));
                }
                Self::done(id, res)
            }
            REALPATH => {
                let path = path_of(r.bytes()?);
                Self::name_reply(id, self.realpath(&path).as_os_str().as_bytes())
            }
            RENAME => {
                let from = path_of(r.bytes()?);
                let to = path_of(r.bytes()?);
                // Version 3 says a rename must not replace an existing file (posix-rename
                // is the one that does). The check and the rename are two steps; at worst a
                // file created in between is replaced, which the user could do anyway.
                let res = if fs::symlink_metadata(&to).is_ok() {
                    Err(io::Error::from_raw_os_error(libc::EEXIST))
                } else {
                    fs::rename(&from, &to)
                };
                self.renamed(&from, &to, &res);
                Self::done(id, res)
            }
            READLINK => match fs::read_link(path_of(r.bytes()?)) {
                Ok(t) => Self::name_reply(id, t.as_os_str().as_bytes()),
                Err(e) => Self::error(id, &e),
            },
            SYMLINK => {
                // OpenSSH (and so every client) sends the target first and the new link
                // second, the reverse of the draft; we follow OpenSSH.
                let target = path_of(r.bytes()?);
                let link = path_of(r.bytes()?);
                let res = std::os::unix::fs::symlink(&target, &link);
                if res.is_ok() {
                    self.note(format!("symlink {} -> {:?}", self.shown(&link), target.to_string_lossy()));
                }
                Self::done(id, res)
            }
            EXTENDED => {
                let name = r.string()?;
                self.extended(id, &name, r)?
            }
            _ => Self::status(id, FX_OP_UNSUPPORTED, "Operation unsupported"),
        })
    }

    fn renamed(&mut self, from: &Path, to: &Path, res: &io::Result<()>) {
        if res.is_ok() {
            self.note(format!("rename {} -> {}", self.shown(from), self.shown(to)));
        }
    }

    fn open(&mut self, id: u32, path: PathBuf, pflags: u32, attrs: &Attrs) -> Vec<u8> {
        use rustix::fs::{Mode, OFlags};
        let mut flags = match (pflags & FXF_READ != 0, pflags & FXF_WRITE != 0) {
            (true, true) => OFlags::RDWR,
            (false, true) => OFlags::WRONLY,
            _ => OFlags::RDONLY,
        };
        for (bit, f) in [(FXF_APPEND, OFlags::APPEND), (FXF_CREAT, OFlags::CREATE), (FXF_TRUNC, OFlags::TRUNC), (FXF_EXCL, OFlags::EXCL)] {
            if pflags & bit != 0 {
                flags |= f;
            }
        }
        flags |= OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(attrs.perms.map_or(0o666, |p| p & 0o7777));
        match rustix::fs::open(&path, flags, mode) {
            Ok(fd) => {
                let what = if pflags & (FXF_WRITE | FXF_APPEND) != 0 { "write" } else { "read" };
                self.note(format!("open {} {}", what, self.shown(&path)));
                self.new_handle(id, Handle::File { file: File::from(fd) })
            }
            Err(e) => Self::error(id, &rustix_err(e)),
        }
    }

    fn readdir(&mut self, id: u32, h: &[u8]) -> Vec<u8> {
        let Some(Handle::Dir { dir, path }) = Self::handle_id(h).and_then(|h| self.handles.get_mut(&h)) else {
            return Self::status(id, FX_FAILURE, "Invalid handle");
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut entries = Vec::new();
        for entry in dir.by_ref() {
            let Ok(entry) = entry else { continue };
            // lstat, like OpenSSH: a symlink is listed as a symlink.
            let Ok(m) = fs::symlink_metadata(path.join(entry.file_name())) else { continue };
            entries.push((entry.file_name(), m));
            if entries.len() >= NAMES_PER_REPLY {
                break;
            }
        }
        if entries.is_empty() {
            return Self::status(id, FX_EOF, "End of file");
        }
        let mut o = Out::with_id(NAME, id);
        o.u32(entries.len() as u32);
        for (name, m) in &entries {
            let owner = self.names.get(&m.uid()).cloned().unwrap_or_else(|| m.uid().to_string());
            let group = m.gid().to_string();
            let long = longname(&name.to_string_lossy(), m, &owner, &group, now);
            o.bytes(name.as_bytes()).str(&long).attrs(&Attrs::from_metadata(m));
        }
        o.finish()
    }

    /// The absolute, symlink-free form of a path. A path that does not exist (yet) is still
    /// answered (clients ask before uploading): its existing part is resolved, the rest
    /// tidied up lexically.
    fn realpath(&self, p: &Path) -> PathBuf {
        if let Ok(c) = fs::canonicalize(p) {
            return c;
        }
        let abs = normalize(&self.cwd.join(p));
        if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
            if let Ok(c) = fs::canonicalize(parent) {
                return c.join(name);
            }
        }
        abs
    }

    fn extended(&mut self, id: u32, name: &str, r: &mut Reader) -> Option<Vec<u8>> {
        Some(match name {
            "posix-rename@openssh.com" => {
                let from = path_of(r.bytes()?);
                let to = path_of(r.bytes()?);
                let res = fs::rename(&from, &to);
                self.renamed(&from, &to, &res);
                Self::done(id, res)
            }
            "hardlink@openssh.com" => {
                let from = path_of(r.bytes()?);
                let to = path_of(r.bytes()?);
                let res = fs::hard_link(&from, &to);
                if res.is_ok() {
                    self.note(format!("hardlink {} -> {}", self.shown(&to), self.shown(&from)));
                }
                Self::done(id, res)
            }
            "fsync@openssh.com" => match self.file(r.bytes()?) {
                Some(f) => Self::done(id, f.sync_all()),
                None => Self::status(id, FX_FAILURE, "Invalid handle"),
            },
            "statvfs@openssh.com" => statvfs_reply(id, rustix::fs::statvfs(path_of(r.bytes()?))),
            "fstatvfs@openssh.com" => match self.file(r.bytes()?) {
                Some(f) => statvfs_reply(id, rustix::fs::fstatvfs(f)),
                None => Self::status(id, FX_FAILURE, "Invalid handle"),
            },
            "limits@openssh.com" => {
                let mut o = Out::with_id(EXTENDED_REPLY, id);
                o.u64(MAX_PACKET).u64(MAX_IO).u64(MAX_IO).u64(MAX_HANDLES as u64);
                o.finish()
            }
            "expand-path@openssh.com" => {
                // `~` and `~/x` are the home directory (where we started), `~name` another user's.
                let raw = r.bytes()?;
                let text = String::from_utf8_lossy(raw);
                let expanded = match text.strip_prefix('~') {
                    Some(rest) => {
                        let (user, tail) = rest.split_once('/').unwrap_or((rest, ""));
                        let home = if user.is_empty() {
                            std::env::var("HOME").unwrap_or_else(|_| self.cwd.to_string_lossy().into_owned())
                        } else {
                            match moorust_users::lookup(user) {
                                Some(u) => u.home,
                                None => return Some(Self::status(id, FX_NO_SUCH_FILE, "No such user")),
                            }
                        };
                        Path::new(&home).join(tail)
                    }
                    None => path_of(raw),
                };
                Self::name_reply(id, self.realpath(&expanded).as_os_str().as_bytes())
            }
            _ => Self::status(id, FX_OP_UNSUPPORTED, "Operation unsupported"),
        })
    }
}

fn statvfs_reply(id: u32, s: rustix::io::Result<rustix::fs::StatVfs>) -> Vec<u8> {
    match s {
        Ok(s) => {
            let mut o = Out::with_id(EXTENDED_REPLY, id);
            // The OpenSSH layout; its flag bits are 1 = read-only, 2 = no setuid.
            let mut flag = 0;
            if s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY) {
                flag |= 1;
            }
            if s.f_flag.contains(rustix::fs::StatVfsMountFlags::NOSUID) {
                flag |= 2;
            }
            for v in [s.f_bsize, s.f_frsize, s.f_blocks, s.f_bfree, s.f_bavail, s.f_files, s.f_ffree, s.f_favail, s.f_fsid, flag, s.f_namemax] {
                o.u64(v);
            }
            o.finish()
        }
        Err(e) => Server::error(id, &rustix_err(e)),
    }
}

fn timestamps(atime: u32, mtime: u32) -> rustix::fs::Timestamps {
    let t = |s: u32| rustix::fs::Timespec { tv_sec: s as i64, tv_nsec: 0 };
    rustix::fs::Timestamps { last_access: t(atime), last_modification: t(mtime) }
}

/// SETSTAT: in OpenSSH's order (size, mode, times, owner); stops at the first failure.
fn set_path_attrs(path: &Path, a: &Attrs) -> io::Result<()> {
    if let Some(size) = a.size {
        fs::OpenOptions::new().write(true).open(path)?.set_len(size)?;
    }
    if let Some(p) = a.perms {
        fs::set_permissions(path, fs::Permissions::from_mode(p & 0o7777))?;
    }
    if let Some((at, mt)) = a.times {
        rustix::fs::utimensat(rustix::fs::CWD, path, &timestamps(at, mt), rustix::fs::AtFlags::empty()).map_err(rustix_err)?;
    }
    if let Some((u, g)) = a.uid_gid {
        std::os::unix::fs::chown(path, Some(u), Some(g))?;
    }
    Ok(())
}

fn set_file_attrs(f: &File, a: &Attrs) -> io::Result<()> {
    if let Some(size) = a.size {
        f.set_len(size)?;
    }
    if let Some(p) = a.perms {
        f.set_permissions(fs::Permissions::from_mode(p & 0o7777))?;
    }
    if let Some((at, mt)) = a.times {
        rustix::fs::futimens(f, &timestamps(at, mt)).map_err(rustix_err)?;
    }
    if let Some((u, g)) = a.uid_gid {
        std::os::unix::fs::fchown(f, Some(u), Some(g))?;
    }
    Ok(())
}

/// Serve requests until the client hangs up.
pub fn serve(input: impl Read, output: impl Write, server: &mut Server) -> io::Result<()> {
    let mut r = BufReader::with_capacity(MAX_PACKET as usize, input);
    let mut w = BufWriter::with_capacity(MAX_PACKET as usize, output);
    loop {
        // Send what we have before waiting: a client that pipelines gets its replies in
        // batches, one that waits for each reply is not left waiting on our buffer.
        if r.buffer().is_empty() {
            w.flush()?;
        }
        let mut len = [0u8; 4];
        match r.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MAX_INCOMING {
            return Err(io::Error::other(format!("bad packet length {}", len)));
        }
        let mut pkt = vec![0u8; len];
        r.read_exact(&mut pkt)?;
        if let Some(reply) = server.process(&pkt) {
            w.write_all(&reply)?;
        }
    }
    w.flush()
}

/// The `sftp-server` command: stdin/stdout are the SSH channel, stderr the log.
pub fn run(_args: &[String]) -> i32 {
    let mut server = Server::new(Box::new(|line| eprintln!("{}", line)));
    let res = serve(io::stdin().lock(), io::stdout().lock(), &mut server);
    eprintln!("session ends: {} bytes read, {} bytes written", server.bytes_read, server.bytes_written);
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {}", e);
            1
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A fresh empty directory under the system temp dir.
    pub fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("moorust-{}-{}-{}", tag, std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    struct T {
        s: Server,
        dir: PathBuf,
        id: u32,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl T {
        fn new() -> T {
            let log = Arc::new(Mutex::new(Vec::new()));
            let l = log.clone();
            let mut s = Server::new(Box::new(move |line| l.lock().unwrap().push(line.to_string())));
            let dir = temp_dir("sftp");
            // Tests run in parallel, so no chdir: paths below are absolute.
            s.cwd = dir.clone();
            T { s, dir, id: 0, log }
        }

        fn p(&self, name: &str) -> Vec<u8> {
            self.dir.join(name).as_os_str().as_bytes().to_vec()
        }

        /// Send a request; returns (reply type, reader positioned after the id).
        fn call(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> (u8, Vec<u8>) {
            self.id += 1;
            let mut o = Out::with_id(kind, self.id);
            build(&mut o);
            let pkt = o.finish();
            let reply = self.s.process(&pkt[4..]).unwrap();
            assert_eq!(u32::from_be_bytes(reply[..4].try_into().unwrap()) as usize, reply.len() - 4);
            assert_eq!(u32::from_be_bytes(reply[5..9].try_into().unwrap()), self.id, "reply id");
            (reply[4], reply[9..].to_vec())
        }

        fn status(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> u32 {
            let (t, body) = self.call(kind, build);
            assert_eq!(t, STATUS);
            Reader::new(&body).u32().unwrap()
        }

        fn handle(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> Vec<u8> {
            let (t, body) = self.call(kind, build);
            assert_eq!(t, HANDLE, "expected a handle");
            Reader::new(&body).bytes().unwrap().to_vec()
        }
    }

    impl Drop for T {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn init_lists_extensions() {
        let mut t = T::new();
        let mut o = Out::new(INIT);
        o.u32(6);
        let pkt = o.finish();
        let reply = t.s.process(&pkt[4..]).unwrap();
        let mut r = Reader::new(&reply[4..]);
        assert_eq!((r.u8(), r.u32()), (Some(VERSION), Some(3)));
        let mut names = Vec::new();
        while let Some(n) = r.string() {
            names.push(n);
            r.string().unwrap();
        }
        for want in ["posix-rename@openssh.com", "statvfs@openssh.com", "fsync@openssh.com", "hardlink@openssh.com", "limits@openssh.com"] {
            assert!(names.iter().any(|n| n == want), "{} in {:?}", want, names);
        }
    }

    #[test]
    fn write_read_stat_and_close() {
        let mut t = T::new();
        let path = t.p("a.bin");
        let h = t.handle(OPEN, |o| {
            o.bytes(&path).u32(FXF_WRITE | FXF_CREAT | FXF_TRUNC).attrs(&Attrs { perms: Some(0o600), ..Default::default() });
        });
        // Out of order, as a pipelining client may send them.
        assert_eq!(t.status(WRITE, |o| { o.bytes(&h).u64(5).bytes(b"world"); }), FX_OK);
        assert_eq!(t.status(WRITE, |o| { o.bytes(&h).u64(0).bytes(b"hello"); }), FX_OK);
        let (k, body) = t.call(FSTAT, |o| { o.bytes(&h); });
        assert_eq!(k, ATTRS);
        let a = Reader::new(&body).attrs().unwrap();
        assert_eq!((a.size, a.perms.map(|p| p & 0o777)), (Some(10), Some(0o600)));
        assert!(a.is_regular());
        assert_eq!(t.status(CLOSE, |o| { o.bytes(&h); }), FX_OK);
        assert_eq!(t.status(CLOSE, |o| { o.bytes(&h); }), FX_FAILURE, "closed twice");
        assert_eq!(fs::read(t.dir.join("a.bin")).unwrap(), b"helloworld");

        let h = t.handle(OPEN, |o| { o.bytes(&path).u32(FXF_READ).attrs(&Attrs::default()); });
        let (k, body) = t.call(READ, |o| { o.bytes(&h).u64(3).u32(100); });
        assert_eq!(k, DATA);
        assert_eq!(Reader::new(&body).bytes().unwrap(), b"loworld");
        assert_eq!(t.status(READ, |o| { o.bytes(&h).u64(10).u32(100); }), FX_EOF);
        // Writing through a read-only handle is refused by the kernel.
        assert_ne!(t.status(WRITE, |o| { o.bytes(&h).u64(0).bytes(b"x"); }), FX_OK);
        // A huge read is cut to the packet limit instead of allocating it.
        let (k, _) = t.call(READ, |o| { o.bytes(&h).u64(0).u32(u32::MAX); });
        assert_eq!(k, DATA);
        assert_eq!(t.status(READ, |o| { o.bytes(b"999").u64(0).u32(1); }), FX_FAILURE);
        let log = t.log.lock().unwrap().join("\n");
        assert!(log.contains("open write") && log.contains("a.bin"), "{}", log);
    }

    #[test]
    fn missing_files_and_exclusive_create() {
        let mut t = T::new();
        let missing = t.p("nope/x");
        assert_eq!(t.status(OPEN, |o| { o.bytes(&missing).u32(FXF_READ).attrs(&Attrs::default()); }), FX_NO_SUCH_FILE);
        assert_eq!(t.status(STAT, |o| { o.bytes(&missing); }), FX_NO_SUCH_FILE);
        let p = t.p("e");
        fs::write(t.dir.join("e"), "x").unwrap();
        assert_eq!(t.status(OPEN, |o| { o.bytes(&p).u32(FXF_WRITE | FXF_CREAT | FXF_EXCL).attrs(&Attrs::default()); }), FX_FAILURE);
        // A packet cut short is a bad message, not a crash.
        assert_eq!(t.status(OPEN, |o| { o.u32(100); }), FX_BAD_MESSAGE);
        assert_eq!(t.status(99, |_| {}), FX_OP_UNSUPPORTED);
        assert_eq!(t.status(EXTENDED, |o| { o.str("copy-data"); }), FX_OP_UNSUPPORTED);
    }

    #[test]
    fn directories() {
        let mut t = T::new();
        let d = t.p("sub");
        assert_eq!(t.status(MKDIR, |o| { o.bytes(&d).attrs(&Attrs { perms: Some(0o750), ..Default::default() }); }), FX_OK);
        for i in 0..150 {
            fs::write(t.dir.join(format!("sub/f{}", i)), "1").unwrap();
        }
        std::os::unix::fs::symlink("f1", t.dir.join("sub/link")).unwrap();
        let h = t.handle(OPENDIR, |o| { o.bytes(&d); });
        let mut names = Vec::new();
        loop {
            let (k, body) = t.call(READDIR, |o| { o.bytes(&h); });
            if k == STATUS {
                assert_eq!(Reader::new(&body).u32(), Some(FX_EOF));
                break;
            }
            assert_eq!(k, NAME);
            let mut r = Reader::new(&body);
            let n = r.u32().unwrap();
            assert!(n as usize <= NAMES_PER_REPLY);
            for _ in 0..n {
                let name = r.string().unwrap();
                let long = r.string().unwrap();
                let a = r.attrs().unwrap();
                if name == "link" {
                    assert!(long.starts_with('l') && a.perms.unwrap() & S_IFMT == S_IFLNK, "{}", long);
                } else {
                    assert!(long.starts_with("-rw") && long.ends_with(&name), "{}", long);
                }
                names.push(name);
            }
        }
        assert_eq!(names.len(), 151);
        assert_eq!(t.status(CLOSE, |o| { o.bytes(&h); }), FX_OK);
        let link = t.p("sub/link");
        let (k, body) = t.call(READLINK, |o| { o.bytes(&link); });
        assert_eq!(k, NAME);
        let mut r = Reader::new(&body);
        r.u32();
        assert_eq!(r.string().unwrap(), "f1");
        assert_eq!(t.status(RMDIR, |o| { o.bytes(&d); }), FX_FAILURE, "not empty");
        for i in 0..150 {
            let f = t.p(&format!("sub/f{}", i));
            assert_eq!(t.status(REMOVE, |o| { o.bytes(&f); }), FX_OK);
        }
        let l = t.p("sub/link");
        assert_eq!(t.status(REMOVE, |o| { o.bytes(&l); }), FX_OK);
        assert_eq!(t.status(RMDIR, |o| { o.bytes(&d); }), FX_OK);
        let log = t.log.lock().unwrap().join("\n");
        assert!(log.contains("mkdir") && log.contains("rmdir") && log.contains("remove"), "{}", log);
        assert_eq!(log.matches("remove").count(), 151);
    }

    #[test]
    fn realpath_rename_links_setstat() {
        let mut t = T::new();
        let (k, body) = t.call(REALPATH, |o| { o.bytes(b""); });
        assert_eq!(k, NAME);
        let mut r = Reader::new(&body);
        assert_eq!(r.u32(), Some(1));
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(r.string().unwrap(), cwd.to_string_lossy());
        // A file that does not exist yet still gets an answer.
        let new = t.p("x/../new.txt");
        let (_, body) = t.call(REALPATH, |o| { o.bytes(&new); });
        let mut r = Reader::new(&body);
        r.u32();
        assert_eq!(r.string().unwrap(), t.dir.join("new.txt").to_string_lossy());

        fs::write(t.dir.join("a"), "A").unwrap();
        fs::write(t.dir.join("b"), "B").unwrap();
        let (a, b, c) = (t.p("a"), t.p("b"), t.p("c"));
        assert_eq!(t.status(RENAME, |o| { o.bytes(&a).bytes(&b); }), FX_FAILURE, "v3 rename keeps b");
        assert_eq!(fs::read(t.dir.join("b")).unwrap(), b"B");
        assert_eq!(t.status(EXTENDED, |o| { o.str("posix-rename@openssh.com").bytes(&a).bytes(&b); }), FX_OK);
        assert_eq!(fs::read(t.dir.join("b")).unwrap(), b"A");
        assert_eq!(t.status(RENAME, |o| { o.bytes(&b).bytes(&c); }), FX_OK);
        assert_eq!(t.status(EXTENDED, |o| { o.str("hardlink@openssh.com").bytes(&c).bytes(&a); }), FX_OK);
        assert_eq!(fs::metadata(t.dir.join("c")).unwrap().nlink(), 2);
        let l = t.p("l");
        assert_eq!(t.status(SYMLINK, |o| { o.bytes(b"c").bytes(&l); }), FX_OK);
        assert_eq!(fs::read_link(t.dir.join("l")).unwrap(), PathBuf::from("c"));

        let attrs = Attrs { size: Some(0), perms: Some(0o640), times: Some((1000, 2000)), ..Default::default() };
        assert_eq!(t.status(SETSTAT, |o| { o.bytes(&c).attrs(&attrs); }), FX_OK);
        let m = fs::metadata(t.dir.join("c")).unwrap();
        assert_eq!((m.len(), m.mode() & 0o777, m.mtime(), m.atime()), (0, 0o640, 2000, 1000));
        let h = t.handle(OPEN, |o| { o.bytes(&c).u32(FXF_WRITE).attrs(&Attrs::default()); });
        let attrs = Attrs { size: Some(7), times: Some((5, 6)), ..Default::default() };
        assert_eq!(t.status(FSETSTAT, |o| { o.bytes(&h).attrs(&attrs); }), FX_OK);
        assert_eq!(t.status(EXTENDED, |o| { o.str("fsync@openssh.com").bytes(&h); }), FX_OK);
        let m = fs::metadata(t.dir.join("c")).unwrap();
        assert_eq!((m.len(), m.mtime()), (7, 6));

        let (k, body) = t.call(EXTENDED, |o| { o.str("statvfs@openssh.com").bytes(&c); });
        assert_eq!(k, EXTENDED_REPLY);
        assert!(Reader::new(&body).u64().unwrap() > 0, "block size");
        let (k, body) = t.call(EXTENDED, |o| { o.str("limits@openssh.com"); });
        assert_eq!(k, EXTENDED_REPLY);
        assert_eq!(Reader::new(&body).u64(), Some(MAX_PACKET));
        let log = t.log.lock().unwrap().join("\n");
        assert_eq!(log.matches("rename").count(), 2, "{}", log);
    }

    #[test]
    fn serve_streams_pipelined_requests() {
        // Many requests written at once, all answered in order, through the byte-stream loop.
        let dir = temp_dir("sftp-serve");
        let path = dir.join("big");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        fs::write(&path, &data).unwrap();
        let mut input = Vec::new();
        let mut o = Out::new(INIT);
        o.u32(3);
        input.extend(o.finish());
        let mut o = Out::with_id(OPEN, 1);
        o.bytes(path.as_os_str().as_bytes()).u32(FXF_READ).attrs(&Attrs::default());
        input.extend(o.finish());
        for i in 0..10u32 {
            let mut o = Out::with_id(READ, 100 + i);
            o.bytes(b"1").u64(i as u64 * 32768).u32(32768);
            input.extend(o.finish());
        }
        let mut out = Vec::new();
        let mut s = Server::new(Box::new(|_| {}));
        serve(&input[..], &mut out, &mut s).unwrap();
        let mut got = Vec::new();
        let mut r = Reader::new(&out);
        let mut eof = 0;
        while let Some(len) = r.u32() {
            let mut body = Vec::new();
            for _ in 0..len {
                body.push(r.u8().unwrap());
            }
            let mut b = Reader::new(&body);
            match b.u8().unwrap() {
                DATA => {
                    b.u32();
                    got.extend_from_slice(b.bytes().unwrap());
                }
                STATUS => eof += 1,
                _ => {}
            }
        }
        assert_eq!(got, data);
        assert_eq!(eof, 0, "300000 bytes need ten 32 KiB reads, all with data");
        let _ = fs::remove_dir_all(&dir);
    }
}
