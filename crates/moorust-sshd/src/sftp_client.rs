//! The client side: `scp` (copies with the SFTP protocol, like OpenSSH 9's scp) and a small
//! interactive `sftp`. Both open an SSH session with the same login code as `ssh`, ask for
//! the "sftp" subsystem and talk SFTP version 3 over it.
//!
//! Transfers keep several requests in flight (like OpenSSH), so a copy over a slow link is
//! not one round trip per 32 KiB; files are read and written piece by piece, never whole.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use russh::ChannelMsg;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::sftp_proto::*;

/// Requests in flight during a transfer.
const WINDOW: usize = 32;
/// The most of one directory listing that is kept: entries, and bytes of their names.
const MAX_ENTRIES: usize = 100_000;
const MAX_LISTING: usize = 32 << 20;

/// Text from the server (or a name it chose) made safe to print: a terminal acts on
/// control characters.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// A local path to print; its last parts may be names the server chose.
fn shown(path: &Path) -> String {
    clean(&path.to_string_lossy())
}

pub struct Sftp<R, W> {
    r: R,
    w: W,
    next_id: u32,
    /// Replies that arrived while we waited for another one.
    early: HashMap<u32, Vec<u8>>,
    extensions: Vec<String>,
    read_len: u32,
    write_len: u32,
}

fn proto_err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("sftp: {}", msg))
}

/// Turn a STATUS reply into Ok or an error carrying the server's message.
fn check_status(body: &[u8]) -> io::Result<u32> {
    let mut r = Reader::new(body);
    if r.u8() != Some(STATUS) {
        return Err(proto_err("unexpected reply"));
    }
    r.u32();
    let code = r.u32().ok_or_else(|| proto_err("short status"))?;
    let msg = r.string().unwrap_or_default();
    let kind = match code {
        FX_OK | FX_EOF => return Ok(code),
        FX_NO_SUCH_FILE => io::ErrorKind::NotFound,
        FX_PERMISSION_DENIED => io::ErrorKind::PermissionDenied,
        FX_OP_UNSUPPORTED => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    };
    let msg = if msg.is_empty() { format!("error {}", code) } else { clean(&msg.chars().take(500).collect::<String>()) };
    Err(io::Error::new(kind, msg))
}

fn id_of(body: &[u8]) -> Option<u32> {
    let mut r = Reader::new(body);
    r.u8()?;
    r.u32()
}

pub struct Entry {
    pub name: Vec<u8>,
    pub long: String,
    pub attrs: Attrs,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Sftp<R, W> {
    /// Say hello (INIT/VERSION) and learn the server's extensions and limits.
    pub async fn new(r: R, w: W) -> io::Result<Self> {
        let mut s = Sftp { r, w, next_id: 1, early: HashMap::new(), extensions: Vec::new(), read_len: 32768, write_len: 32768 };
        let mut o = Out::new(INIT);
        o.u32(3);
        s.w.write_all(&o.finish()).await?;
        s.w.flush().await?;
        let v = s.packet().await?;
        let mut r = Reader::new(&v);
        if r.u8() != Some(VERSION) {
            return Err(proto_err("the server did not answer INIT"));
        }
        let version = r.u32().unwrap_or(0);
        if version < 3 {
            return Err(proto_err(&format!("server speaks version {}, we need 3", version)));
        }
        while let (Some(name), Some(_)) = (r.string(), r.bytes()) {
            s.extensions.push(name);
        }
        if s.has("limits@openssh.com") {
            let reply = s.call(EXTENDED, |o| { o.str("limits@openssh.com"); }).await?;
            let mut r = Reader::new(&reply);
            if r.u8() == Some(EXTENDED_REPLY) {
                r.u32();
                let (_packet, read, write) = (r.u64(), r.u64(), r.u64());
                // Never more than we accept ourselves, never less than the classic 32 KiB.
                let pick = |v: Option<u64>| v.filter(|&v| v > 0).map_or(32768, |v| v.clamp(32768, MAX_IO) as u32);
                s.read_len = pick(read);
                s.write_len = pick(write);
            }
        }
        Ok(s)
    }

    pub fn has(&self, ext: &str) -> bool {
        self.extensions.iter().any(|e| e == ext)
    }

    async fn packet(&mut self) -> io::Result<Vec<u8>> {
        let len = self.r.read_u32().await? as usize;
        if len == 0 || len > MAX_INCOMING {
            return Err(proto_err("bad packet length"));
        }
        let mut buf = vec![0u8; len];
        self.r.read_exact(&mut buf).await?;
        Ok(buf)
    }

    async fn send(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<u32> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let mut o = Out::with_id(kind, id);
        build(&mut o);
        self.w.write_all(&o.finish()).await?;
        Ok(id)
    }

    /// The reply to request `id` (servers may answer out of order).
    async fn reply(&mut self, id: u32) -> io::Result<Vec<u8>> {
        self.w.flush().await?;
        if let Some(b) = self.early.remove(&id) {
            return Ok(b);
        }
        loop {
            let b = self.packet().await?;
            match id_of(&b) {
                Some(got) if got == id => return Ok(b),
                Some(got) => {
                    // We never have more than a window of requests out.
                    if self.early.len() >= WINDOW {
                        return Err(proto_err("too many replies we are not waiting for"));
                    }
                    self.early.insert(got, b);
                }
                None => return Err(proto_err("short reply")),
            }
        }
    }

    /// Whichever reply comes next (for transfers, where every reply is expected).
    async fn any_reply(&mut self) -> io::Result<(u32, Vec<u8>)> {
        self.w.flush().await?;
        if let Some(&id) = self.early.keys().next() {
            return Ok((id, self.early.remove(&id).unwrap()));
        }
        let b = self.packet().await?;
        Ok((id_of(&b).ok_or_else(|| proto_err("short reply"))?, b))
    }

    async fn call(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<Vec<u8>> {
        let id = self.send(kind, build).await?;
        self.reply(id).await
    }

    async fn simple(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<()> {
        let b = self.call(kind, build).await?;
        check_status(&b).map(|_| ())
    }

    async fn name(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<Vec<u8>> {
        let b = self.call(kind, build).await?;
        let mut r = Reader::new(&b);
        if r.u8() != Some(NAME) {
            check_status(&b)?;
            return Err(proto_err("unexpected reply"));
        }
        r.u32();
        r.u32().filter(|&n| n >= 1).ok_or_else(|| proto_err("empty name reply"))?;
        r.bytes().map(<[u8]>::to_vec).ok_or_else(|| proto_err("short name reply"))
    }

    pub async fn realpath(&mut self, path: &[u8]) -> io::Result<Vec<u8>> {
        self.name(REALPATH, |o| { o.bytes(path); }).await
    }

    async fn attrs(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<Attrs> {
        let b = self.call(kind, build).await?;
        let mut r = Reader::new(&b);
        if r.u8() != Some(ATTRS) {
            check_status(&b)?;
            return Err(proto_err("unexpected reply"));
        }
        r.u32();
        r.attrs().ok_or_else(|| proto_err("short attrs"))
    }

    pub async fn stat(&mut self, path: &[u8]) -> io::Result<Attrs> {
        self.attrs(STAT, |o| { o.bytes(path); }).await
    }

    async fn handle(&mut self, kind: u8, build: impl FnOnce(&mut Out)) -> io::Result<Vec<u8>> {
        let b = self.call(kind, build).await?;
        let mut r = Reader::new(&b);
        if r.u8() != Some(HANDLE) {
            check_status(&b)?;
            return Err(proto_err("unexpected reply"));
        }
        r.u32();
        r.bytes().map(<[u8]>::to_vec).ok_or_else(|| proto_err("short handle"))
    }

    pub async fn close(&mut self, h: &[u8]) -> io::Result<()> {
        self.simple(CLOSE, |o| { o.bytes(h); }).await
    }

    pub async fn list(&mut self, path: &[u8]) -> io::Result<Vec<Entry>> {
        let h = self.handle(OPENDIR, |o| { o.bytes(path); }).await?;
        let mut out = Vec::new();
        let mut bytes = 0usize;
        loop {
            let b = self.call(READDIR, |o| { o.bytes(&h); }).await?;
            let mut r = Reader::new(&b);
            if r.u8() != Some(NAME) {
                if check_status(&b)? == FX_EOF {
                    break;
                }
                return Err(proto_err("unexpected reply"));
            }
            r.u32();
            // An empty batch would let the listing go on for ever.
            let count = r.u32().filter(|&n| n >= 1).ok_or_else(|| proto_err("empty name reply"))?;
            for _ in 0..count {
                let (Some(name), Some(long), Some(attrs)) = (r.bytes(), r.string(), r.attrs()) else {
                    return Err(proto_err("short name reply"));
                };
                bytes += name.len() + long.len();
                if out.len() >= MAX_ENTRIES || bytes > MAX_LISTING {
                    return Err(proto_err("directory listing too large"));
                }
                if name != b"." && name != b".." {
                    out.push(Entry { name: name.to_vec(), long, attrs });
                }
            }
        }
        self.close(&h).await?;
        Ok(out)
    }

    pub async fn mkdir(&mut self, path: &[u8], mode: u32) -> io::Result<()> {
        self.simple(MKDIR, |o| { o.bytes(path).attrs(&Attrs { perms: Some(mode), ..Default::default() }); }).await
    }

    pub async fn rmdir(&mut self, path: &[u8]) -> io::Result<()> {
        self.simple(RMDIR, |o| { o.bytes(path); }).await
    }

    pub async fn remove(&mut self, path: &[u8]) -> io::Result<()> {
        self.simple(REMOVE, |o| { o.bytes(path); }).await
    }

    pub async fn rename(&mut self, from: &[u8], to: &[u8]) -> io::Result<()> {
        if self.has("posix-rename@openssh.com") {
            self.simple(EXTENDED, |o| { o.str("posix-rename@openssh.com").bytes(from).bytes(to); }).await
        } else {
            self.simple(RENAME, |o| { o.bytes(from).bytes(to); }).await
        }
    }

    pub async fn setstat(&mut self, path: &[u8], a: &Attrs) -> io::Result<()> {
        self.simple(SETSTAT, |o| { o.bytes(path).attrs(a); }).await
    }

    /// Copy a remote file to `local`. Returns the bytes copied.
    pub async fn download(&mut self, remote: &[u8], local: &Path, preserve: bool) -> io::Result<u64> {
        let h = self.handle(OPEN, |o| { o.bytes(remote).u32(FXF_READ).attrs(&Attrs::default()); }).await?;
        let res = self.download_from(&h, local, preserve).await;
        let closed = self.close(&h).await;
        let n = res?;
        closed?;
        Ok(n)
    }

    async fn download_from(&mut self, h: &[u8], local: &Path, preserve: bool) -> io::Result<u64> {
        let fstat = self.attrs(FSTAT, |o| { o.bytes(h); }).await.unwrap_or_default();
        let mode = fstat.perms.map_or(0o644, |p| p & 0o777);
        let file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(local)?;
        let chunk = self.read_len;
        // id -> (offset, length) of each READ in flight.
        let mut pending: HashMap<u32, (u64, u32)> = HashMap::new();
        let mut next = 0u64;
        let mut eof = false;
        let mut end = 0u64;
        let mut failure: Option<io::Error> = None;
        loop {
            while !eof && failure.is_none() && pending.len() < WINDOW {
                let id = self.send(READ, |o| { o.bytes(h).u64(next).u32(chunk); }).await?;
                pending.insert(id, (next, chunk));
                next += chunk as u64;
            }
            if pending.is_empty() {
                break;
            }
            let (id, b) = self.any_reply().await?;
            let Some((off, len)) = pending.remove(&id) else {
                return Err(proto_err("reply to a request we did not make"));
            };
            let mut r = Reader::new(&b);
            match r.u8() {
                Some(DATA) => {
                    r.u32();
                    let data = r.bytes().ok_or_else(|| proto_err("short data"))?;
                    // The end is a status; empty data would be asked for again for ever.
                    if data.is_empty() {
                        return Err(proto_err("empty data reply"));
                    }
                    if data.len() > len as usize {
                        return Err(proto_err("more data than asked for"));
                    }
                    if failure.is_none() {
                        if let Err(e) = file.write_all_at(data, off) {
                            failure = Some(e);
                        }
                    }
                    end = end.max(off + data.len() as u64);
                    if data.len() < len as usize {
                        // A short read: ask again for the rest of that piece.
                        let rest = (off + data.len() as u64, len - data.len() as u32);
                        let id = self.send(READ, |o| { o.bytes(h).u64(rest.0).u32(rest.1); }).await?;
                        pending.insert(id, rest);
                    }
                }
                _ => match check_status(&b) {
                    Ok(_) => eof = true,
                    Err(e) => {
                        failure.get_or_insert(e);
                    }
                },
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        file.set_len(end)?;
        if preserve {
            if let Some((at, mt)) = fstat.times {
                let t = |s: u32| rustix::fs::Timespec { tv_sec: s as i64, tv_nsec: 0 };
                let _ = rustix::fs::futimens(&file, &rustix::fs::Timestamps { last_access: t(at), last_modification: t(mt) });
            }
            let _ = file.set_permissions(fs::Permissions::from_mode(mode));
        }
        Ok(end)
    }

    /// Copy `local` to a remote file, replacing it. Returns the bytes copied.
    pub async fn upload(&mut self, local: &Path, remote: &[u8], preserve: bool) -> io::Result<u64> {
        let mut file = File::open(local)?;
        let meta = file.metadata()?;
        let attrs = Attrs { perms: Some(meta.mode() & 0o777), ..Default::default() };
        let h = self.handle(OPEN, |o| { o.bytes(remote).u32(FXF_WRITE | FXF_CREAT | FXF_TRUNC).attrs(&attrs); }).await?;
        let mut sent = 0u64;
        let mut in_flight = 0usize;
        let mut failure: Option<io::Error> = None;
        let mut buf = vec![0u8; self.write_len as usize];
        loop {
            let n = if failure.is_some() { 0 } else { file.read(&mut buf)? };
            if n > 0 {
                let data = &buf[..n];
                self.send(WRITE, |o| { o.bytes(&h).u64(sent).bytes(data); }).await?;
                sent += n as u64;
                in_flight += 1;
            }
            // Collect answers once the window is full, and all of them at the end.
            while in_flight > 0 && (in_flight >= WINDOW || n == 0) {
                let (_, b) = self.any_reply().await?;
                in_flight -= 1;
                if let Err(e) = check_status(&b) {
                    failure.get_or_insert(e);
                }
            }
            if n == 0 {
                break;
            }
        }
        if failure.is_none() && preserve {
            let a = Attrs {
                perms: Some(meta.mode() & 0o7777),
                times: Some((meta.atime().clamp(0, u32::MAX as i64) as u32, meta.mtime().clamp(0, u32::MAX as i64) as u32)),
                ..Default::default()
            };
            if let Err(e) = self.simple(FSETSTAT, |o| { o.bytes(&h).attrs(&a); }).await {
                failure = Some(e);
            }
        }
        let closed = self.close(&h).await;
        if let Some(e) = failure {
            return Err(e);
        }
        closed?;
        Ok(sent)
    }
}

/// Join remote paths (bytes, '/' separated).
fn rjoin(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if name.starts_with(b"/") {
        return name.to_vec();
    }
    let mut p = dir.to_vec();
    if !p.is_empty() && !p.ends_with(b"/") {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

fn rbase(p: &[u8]) -> &[u8] {
    let t = p.strip_suffix(b"/").unwrap_or(p);
    match t.iter().rposition(|&b| b == b'/') {
        Some(i) => &t[i + 1..],
        None => t,
    }
}

fn show(p: &[u8]) -> String {
    clean(&String::from_utf8_lossy(p))
}

/// A name from the other side must be a plain name before we use it locally: a hostile
/// server must not make `scp -r` write `../../.profile`.
fn safe_name(n: &[u8]) -> bool {
    !n.is_empty() && n != b"." && n != b".." && !n.contains(&b'/')
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Sftp<R, W> {
    /// Upload a file or (with `recursive`) a directory tree to exactly `remote`.
    pub async fn put_tree(&mut self, local: &Path, remote: &[u8], recursive: bool, preserve: bool, errors: &mut u32) {
        let meta = match fs::metadata(local) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{}: {}", shown(local), e);
                *errors += 1;
                return;
            }
        };
        if meta.is_dir() {
            if !recursive {
                eprintln!("{}: is a directory (use -r)", shown(local));
                *errors += 1;
                return;
            }
            if let Err(e) = self.mkdir(remote, meta.mode() & 0o777 | 0o700).await {
                // Already there is fine: we copy into it.
                if !self.stat(remote).await.is_ok_and(|a| a.is_dir()) {
                    eprintln!("{}: {}", show(remote), e);
                    *errors += 1;
                    return;
                }
            }
            let mut names: Vec<_> = match fs::read_dir(local) {
                Ok(d) => d.filter_map(|e| e.ok()).map(|e| e.file_name()).collect(),
                Err(e) => {
                    eprintln!("{}: {}", shown(local), e);
                    *errors += 1;
                    return;
                }
            };
            names.sort();
            for n in names {
                Box::pin(self.put_tree(&local.join(&n), &rjoin(remote, n.as_bytes()), recursive, preserve, errors)).await;
            }
            let a = Attrs {
                perms: Some(meta.mode() & 0o7777),
                times: preserve.then(|| (meta.atime().max(0) as u32, meta.mtime().max(0) as u32)),
                ..Default::default()
            };
            if preserve || meta.mode() & 0o700 != 0o700 {
                let _ = self.setstat(remote, &a).await;
            }
        } else if let Err(e) = self.upload(local, remote, preserve).await {
            eprintln!("{} -> {}: {}", shown(local), show(remote), e);
            *errors += 1;
        }
    }

    /// Download a file or (with `recursive`) a directory tree to exactly `local`.
    pub async fn get_tree(&mut self, remote: &[u8], local: &Path, recursive: bool, preserve: bool, errors: &mut u32) {
        let attrs = match self.stat(remote).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("{}: {}", show(remote), e);
                *errors += 1;
                return;
            }
        };
        if attrs.is_dir() {
            if !recursive {
                eprintln!("{}: is a directory (use -r)", show(remote));
                *errors += 1;
                return;
            }
            if let Err(e) = fs::create_dir(local) {
                if !local.is_dir() {
                    eprintln!("{}: {}", shown(local), e);
                    *errors += 1;
                    return;
                }
            }
            let entries = match self.list(remote).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}: {}", show(remote), e);
                    *errors += 1;
                    return;
                }
            };
            for e in entries {
                if !safe_name(&e.name) {
                    eprintln!("{}: refusing the name {:?}", show(remote), show(&e.name));
                    *errors += 1;
                    continue;
                }
                let local_child = local.join(std::ffi::OsStr::from_bytes(&e.name));
                Box::pin(self.get_tree(&rjoin(remote, &e.name), &local_child, recursive, preserve, errors)).await;
            }
            if preserve {
                if let Some(p) = attrs.perms {
                    // No set-id or sticky bits on the server's say-so.
                    let _ = fs::set_permissions(local, fs::Permissions::from_mode(p & 0o777));
                }
                if let Some((at, mt)) = attrs.times {
                    let t = |s: u32| rustix::fs::Timespec { tv_sec: s as i64, tv_nsec: 0 };
                    let ts = rustix::fs::Timestamps { last_access: t(at), last_modification: t(mt) };
                    let _ = rustix::fs::utimensat(rustix::fs::CWD, local, &ts, rustix::fs::AtFlags::empty());
                }
            }
        } else if let Err(e) = self.download(remote, local, preserve).await {
            eprintln!("{} -> {}: {}", show(remote), shown(local), e);
            *errors += 1;
        }
    }
}

// ---- opening a session ----

type Stream = russh::ChannelStream<russh::client::Msg>;
type Client = Sftp<tokio::io::ReadHalf<Stream>, tokio::io::WriteHalf<Stream>>;

#[derive(Default)]
struct Login {
    port: Option<u16>,
    identity: Option<String>,
    password: Option<String>,
}

/// Log in and start the "sftp" subsystem.
async fn open(target: &str, login: &Login) -> Result<(russh::client::Handle<crate::ssh_client::ClientHandler>, Client), i32> {
    let password = login.password.clone().or_else(|| std::env::var("SSHPASS").ok());
    let (session, _, host) = crate::ssh_client::connect(target, login.port, None, login.identity.clone(), password).await?;
    let mut channel = match session.channel_open_session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("sftp: channel open failed: {}", e);
            return Err(255);
        }
    };
    if let Err(e) = channel.request_subsystem(true, "sftp").await {
        eprintln!("sftp: subsystem request failed: {}", e);
        return Err(255);
    }
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure) | Some(ChannelMsg::Close) | None => {
                eprintln!("sftp: {} has no SFTP service", host);
                return Err(255);
            }
            _ => {}
        }
    }
    let (r, w) = tokio::io::split(channel.into_stream());
    match Sftp::new(r, w).await {
        Ok(s) => Ok((session, s)),
        Err(e) => {
            eprintln!("sftp: {}", e);
            Err(255)
        }
    }
}

/// `host:path`, `user@host:path`, `[v6addr]:path`: (target, path). A local path is None,
/// so is anything with a `/` before the colon (`./a:b`).
fn split_remote(arg: &str) -> Option<(String, String)> {
    if let Some(rest) = arg.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        return Some((host.to_string(), after.strip_prefix(':')?.to_string()));
    }
    let colon = arg.find(':')?;
    if arg[..colon].contains('/') || colon == 0 {
        return None;
    }
    // user@[v6]:path
    if let Some((user, h)) = arg[..colon].split_once('@') {
        if h.starts_with('[') {
            let all = &arg[user.len() + 2..];
            let (host, after) = all.split_once(']')?;
            return Some((format!("{}@{}", user, host), after.strip_prefix(':')?.to_string()));
        }
    }
    Some((arg[..colon].to_string(), arg[colon + 1..].to_string()))
}

fn scp_usage() -> i32 {
    eprintln!("usage: scp [-rpq] [-P port] [-i identity] source ... target\n       (a remote file is [user@]host:path)");
    1
}

/// `scp` as a user types it: copy to or from another machine over SFTP.
pub async fn run_scp(args: &[String]) -> i32 {
    let mut login = Login::default();
    let (mut recursive, mut preserve, mut quiet) = (false, false, false);
    let mut files: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            files.extend(it.by_ref().cloned());
        } else if let Some(f) = a.strip_prefix('-').filter(|f| !f.is_empty()) {
            let mut chars = f.chars();
            while let Some(c) = chars.next() {
                let rest: String = chars.clone().collect();
                let mut value = || if rest.is_empty() { it.next().cloned() } else { Some(rest.clone()) };
                match c {
                    'r' => recursive = true,
                    'p' => preserve = true,
                    'q' => quiet = true,
                    // OpenSSH options that change nothing here.
                    'O' | 's' | 'v' | 'C' | 'T' | '3' | '4' | '6' | 'A' | 'B' => {}
                    'P' | 'i' | 'o' | 'l' | 'F' | 'c' | 'J' | 'S' => {
                        let Some(v) = value() else { return scp_usage() };
                        match c {
                            'P' => match v.parse() {
                                Ok(p) => login.port = Some(p),
                                Err(_) => return scp_usage(),
                            },
                            'i' => login.identity = Some(v),
                            _ => eprintln!("scp: ignoring -{} {}", c, v),
                        }
                        break;
                    }
                    _ => return scp_usage(),
                }
            }
        } else {
            files.push(a.clone());
        }
    }
    let _ = quiet;
    let Some((dst, srcs)) = files.split_last() else { return scp_usage() };
    if srcs.is_empty() {
        return scp_usage();
    }
    let remote_dst = split_remote(dst);
    let remote_srcs: Vec<Option<(String, String)>> = srcs.iter().map(|s| split_remote(s)).collect();
    let mut errors = 0u32;
    match remote_dst {
        Some((host, path)) => {
            if remote_srcs.iter().any(Option::is_some) {
                eprintln!("scp: copies between two remote machines are not supported");
                return 1;
            }
            let (_session, mut s) = match open(&host, &login).await {
                Ok(v) => v,
                Err(code) => return code,
            };
            let path = if path.is_empty() { b".".to_vec() } else { path.into_bytes() };
            let into_dir = s.stat(&path).await.is_ok_and(|a| a.is_dir());
            if srcs.len() > 1 && !into_dir {
                eprintln!("scp: {}: not a directory", show(&path));
                return 1;
            }
            for src in srcs {
                let local = Path::new(src);
                let target = if into_dir {
                    let name = local.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_else(|| b".".to_vec());
                    rjoin(&path, &name)
                } else {
                    path.clone()
                };
                s.put_tree(local, &target, recursive, preserve, &mut errors).await;
            }
        }
        None => {
            let Some(Some((host, _))) = remote_srcs.first() else {
                eprintln!("scp: nothing remote here; use cp for local copies");
                return 1;
            };
            if remote_srcs.iter().any(|r| r.as_ref().is_none_or(|(h, _)| h != host)) {
                eprintln!("scp: all sources must be on the same machine");
                return 1;
            }
            let (_session, mut s) = match open(host, &login).await {
                Ok(v) => v,
                Err(code) => return code,
            };
            let into_dir = Path::new(dst).is_dir();
            if srcs.len() > 1 && !into_dir {
                eprintln!("scp: {}: not a directory", dst);
                return 1;
            }
            for (_, path) in remote_srcs.iter().flatten() {
                let path = if path.is_empty() { b".".to_vec() } else { path.as_bytes().to_vec() };
                let local = if into_dir {
                    let name = rbase(&path);
                    if !safe_name(name) {
                        // `host:` or `host:/`: no name to give the copy, so it goes into dst itself.
                        if recursive {
                            s.get_tree(&path, Path::new(dst), recursive, preserve, &mut errors).await;
                        } else {
                            eprintln!("scp: {}: is a directory (use -r)", show(&path));
                            errors += 1;
                        }
                        continue;
                    }
                    Path::new(dst).join(std::ffi::OsStr::from_bytes(name))
                } else {
                    PathBuf::from(dst)
                };
                s.get_tree(&path, &local, recursive, preserve, &mut errors).await;
            }
        }
    }
    i32::from(errors > 0)
}

// ---- interactive sftp ----

fn words(line: &str) -> Vec<String> {
    // Words split on spaces; "double" or 'single' quotes keep spaces in a name.
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

const SFTP_HELP: &str = "Commands:
  ls [-l] [path]        list a remote directory      lls [path]   list a local one
  cd path / pwd         remote directory             lcd path / lpwd  local directory
  get [-r] remote [local]   download                 put [-r] local [remote]  upload
  mkdir path   rmdir path   rm path   rename old new   chmod mode path
  exit / quit / bye";

fn sftp_usage() -> i32 {
    eprintln!("usage: sftp [-P port] [-i identity] [-b batchfile] [user@]host[:dir]");
    1
}

/// `sftp`: an interactive file transfer session.
pub async fn run_sftp(args: &[String]) -> i32 {
    let mut login = Login::default();
    let mut batch: Option<String> = None;
    let mut target: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-P" => match it.next().and_then(|p| p.parse().ok()) {
                Some(p) => login.port = Some(p),
                None => return sftp_usage(),
            },
            "-i" => login.identity = it.next().cloned(),
            "-b" => batch = it.next().cloned(),
            "-h" | "--help" => {
                sftp_usage();
                eprintln!("{}", SFTP_HELP);
                return 0;
            }
            s if s.starts_with('-') => {}
            s => target = Some(s.to_string()),
        }
    }
    let Some(target) = target else { return sftp_usage() };
    let (host, start) = match split_remote(&target) {
        Some((h, p)) => (h, p),
        None => (target.clone(), String::new()),
    };
    let (_session, mut s) = match open(&host, &login).await {
        Ok(v) => v,
        Err(code) => return code,
    };
    let mut cwd = match s.realpath(if start.is_empty() { b"." } else { start.as_bytes() }).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("sftp: {}: {}", start, e);
            return 1;
        }
    };
    let input: Box<dyn BufRead> = match &batch {
        Some(f) if f != "-" => match File::open(f) {
            Ok(file) => Box::new(io::BufReader::new(file)),
            Err(e) => {
                eprintln!("sftp: {}: {}", f, e);
                return 1;
            }
        },
        _ => Box::new(io::BufReader::new(io::stdin())),
    };
    let interactive = batch.is_none() && rustix::termios::isatty(rustix::stdio::stdin());
    let mut lines = input.lines();
    let mut failed = false;
    loop {
        if interactive {
            print!("sftp> ");
            let _ = io::stdout().flush();
        }
        let Some(Ok(line)) = lines.next() else { break };
        let w = words(&line);
        let Some(cmd) = w.first() else { continue };
        if cmd.starts_with('#') {
            continue;
        }
        if batch.is_some() {
            println!("sftp> {}", line.trim());
        }
        let flag_r = w.iter().any(|a| a == "-r");
        let a: Vec<&str> = w[1..].iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
        let rp = |p: &str| rjoin(&cwd, p.as_bytes());
        let res: io::Result<()> = match (cmd.as_str(), a.as_slice()) {
            ("exit" | "quit" | "bye", _) => break,
            ("help" | "?", _) => {
                println!("{}", SFTP_HELP);
                Ok(())
            }
            ("pwd", _) => {
                println!("Remote working directory: {}", show(&cwd));
                Ok(())
            }
            ("lpwd", _) => {
                println!("Local working directory: {}", std::env::current_dir().unwrap_or_default().display());
                Ok(())
            }
            ("cd", [p]) => match s.realpath(&rp(p)).await {
                Ok(np) => match s.stat(&np).await {
                    Ok(at) if at.is_dir() => {
                        cwd = np;
                        Ok(())
                    }
                    Ok(_) => Err(io::Error::other(format!("{}: not a directory", p))),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            },
            ("cd", []) => match s.realpath(b".").await {
                Ok(np) => {
                    cwd = np;
                    Ok(())
                }
                Err(e) => Err(e),
            },
            ("lcd", [p]) => std::env::set_current_dir(p),
            ("ls" | "dir", rest) => {
                let flags: String = w[1..].iter().filter_map(|x| x.strip_prefix('-')).collect();
                let (long, all) = (flags.contains('l'), flags.contains('a'));
                let path = rest.first().map_or(cwd.clone(), |p| rp(p));
                match s.list(&path).await {
                    Ok(mut l) => {
                        l.sort_by(|x, y| x.name.cmp(&y.name));
                        for e in l.iter().filter(|e| all || !e.name.starts_with(b".")) {
                            if long {
                                println!("{}", clean(&e.long));
                            } else {
                                println!("{}{}", show(&e.name), if e.attrs.is_dir() { "/" } else { "" });
                            }
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            ("lls", rest) => {
                let dir = rest.first().copied().unwrap_or(".");
                fs::read_dir(dir).map(|d| {
                    let mut names: Vec<String> = d.filter_map(|e| e.ok()).map(|e| {
                        let dir = e.file_type().is_ok_and(|t| t.is_dir());
                        format!("{}{}", clean(&e.file_name().to_string_lossy()), if dir { "/" } else { "" })
                    }).collect();
                    names.sort();
                    for n in names {
                        println!("{}", n);
                    }
                })
            }
            ("get", [r, rest @ ..]) if rest.len() <= 1 => {
                let remote = rp(r);
                let name = rbase(&remote).to_vec();
                let local = match rest.first() {
                    Some(l) if Path::new(l).is_dir() && safe_name(&name) => Path::new(l).join(std::ffi::OsStr::from_bytes(&name)),
                    Some(l) => PathBuf::from(l),
                    None if safe_name(&name) => PathBuf::from(std::ffi::OsStr::from_bytes(&name)),
                    None => PathBuf::from("."),
                };
                println!("Fetching {} to {}", show(&remote), shown(&local));
                let mut errors = 0;
                s.get_tree(&remote, &local, flag_r, false, &mut errors).await;
                if errors > 0 { Err(io::Error::other("download failed")) } else { Ok(()) }
            }
            ("put", [l, rest @ ..]) if rest.len() <= 1 => {
                let local = Path::new(l);
                let name = local.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default();
                let remote = match rest.first() {
                    Some(r) => {
                        let p = rp(r);
                        if s.stat(&p).await.is_ok_and(|a| a.is_dir()) && !name.is_empty() { rjoin(&p, &name) } else { p }
                    }
                    None => rjoin(&cwd, &name),
                };
                println!("Uploading {} to {}", shown(local), show(&remote));
                let mut errors = 0;
                s.put_tree(local, &remote, flag_r, false, &mut errors).await;
                if errors > 0 { Err(io::Error::other("upload failed")) } else { Ok(()) }
            }
            ("mkdir", [p]) => s.mkdir(&rp(p), 0o777).await,
            ("rmdir", [p]) => s.rmdir(&rp(p)).await,
            ("rm", [p]) => s.remove(&rp(p)).await,
            ("rename", [a, b]) => s.rename(&rp(a), &rp(b)).await,
            ("chmod", [m, p]) => match u32::from_str_radix(m, 8) {
                Ok(mode) if mode <= 0o7777 => s.setstat(&rp(p), &Attrs { perms: Some(mode), ..Default::default() }).await,
                _ => Err(io::Error::other("chmod: the mode is octal, like 644")),
            },
            _ => Err(io::Error::other(format!("{}: unknown command or wrong arguments (try help)", cmd))),
        };
        if let Err(e) = res {
            eprintln!("{}", e);
            failed = true;
            // A batch stops at the first failure, as OpenSSH's -b does.
            if batch.is_some() {
                return 1;
            }
            // Lost connection: no point going on.
            if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::BrokenPipe {
                return 1;
            }
        }
    }
    i32::from(failed && !interactive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sftp_server::{tests::temp_dir, Server};
    use tokio::io::{duplex, split};

    /// Our client against our server through an in-memory pipe.
    async fn pair() -> Client2 {
        let (client, server) = duplex(1 << 20);
        let (mut sr, mut sw) = split(server);
        tokio::spawn(async move {
            let mut srv = Server::new(Box::new(|_| {}));
            while let Ok(len) = sr.read_u32().await {
                let mut pkt = vec![0u8; len as usize];
                if sr.read_exact(&mut pkt).await.is_err() {
                    break;
                }
                if let Some(reply) = srv.process(&pkt) {
                    if sw.write_all(&reply).await.is_err() {
                        break;
                    }
                }
            }
        });
        let (r, w) = split(client);
        Sftp::new(r, w).await.unwrap()
    }

    type Client2 = Sftp<tokio::io::ReadHalf<tokio::io::DuplexStream>, tokio::io::WriteHalf<tokio::io::DuplexStream>>;

    fn b(p: &Path) -> Vec<u8> {
        p.as_os_str().as_bytes().to_vec()
    }

    #[tokio::test]
    async fn round_trip_files_and_trees() {
        let mut s = pair().await;
        assert!(s.has("posix-rename@openssh.com"));
        assert_eq!(s.read_len as u64, MAX_IO, "limits@openssh.com was used");
        let dir = temp_dir("sftp-client");
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i ^ (i >> 9)) as u8).collect();
        fs::create_dir_all(dir.join("src/inner")).unwrap();
        fs::write(dir.join("src/big"), &big).unwrap();
        fs::write(dir.join("src/inner/small"), "kecil").unwrap();
        fs::write(dir.join("src/empty"), "").unwrap();
        let mut errors = 0;
        s.put_tree(&dir.join("src"), &b(&dir.join("up")), true, true, &mut errors).await;
        assert_eq!(errors, 0);
        assert_eq!(fs::read(dir.join("up/big")).unwrap(), big);
        assert_eq!(fs::read(dir.join("up/inner/small")).unwrap(), b"kecil");
        assert_eq!(fs::metadata(dir.join("up/empty")).unwrap().len(), 0);
        s.get_tree(&b(&dir.join("up")), &dir.join("down"), true, true, &mut errors).await;
        assert_eq!(errors, 0);
        assert_eq!(fs::read(dir.join("down/big")).unwrap(), big);
        assert_eq!(fs::read(dir.join("down/inner/small")).unwrap(), b"kecil");
        let (a, c) = (fs::metadata(dir.join("src/big")).unwrap(), fs::metadata(dir.join("down/big")).unwrap());
        assert_eq!(a.mtime(), c.mtime(), "-p keeps the time both ways");
        // Errors come back as errors.
        assert!(s.download(&b(&dir.join("missing")), &dir.join("x"), false).await.is_err());
        assert_eq!(s.stat(&b(&dir.join("missing"))).await.unwrap_err().kind(), io::ErrorKind::NotFound);
        s.rename(&b(&dir.join("up/big")), &b(&dir.join("up/big2"))).await.unwrap();
        s.remove(&b(&dir.join("up/big2"))).await.unwrap();
        let names: Vec<String> = s.list(&b(&dir.join("up"))).await.unwrap().iter().map(|e| show(&e.name)).collect();
        assert_eq!(names.len(), 2, "{:?}", names);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A client talking to a made-up server that answers request n with `script(n, id)`.
    async fn against(script: impl Fn(usize, u32) -> Vec<u8> + Send + 'static) -> Client2 {
        let (client, server) = duplex(1 << 20);
        let (mut sr, mut sw) = split(server);
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok(len) = sr.read_u32().await {
                let mut pkt = vec![0u8; len as usize];
                if sr.read_exact(&mut pkt).await.is_err() {
                    break;
                }
                let reply = if n == 0 {
                    let mut o = Out::new(VERSION);
                    o.u32(3);
                    o.finish()
                } else {
                    script(n, id_of(&pkt).unwrap())
                };
                n += 1;
                if sw.write_all(&reply).await.is_err() {
                    break;
                }
            }
        });
        let (r, w) = split(client);
        Sftp::new(r, w).await.unwrap()
    }

    fn reply_with(kind: u8, id: u32, build: impl FnOnce(&mut Out)) -> Vec<u8> {
        let mut o = Out::with_id(kind, id);
        build(&mut o);
        o.finish()
    }

    #[tokio::test]
    async fn a_hostile_server_gets_errors() {
        assert_eq!(clean("a\x1b]0;x\x07\r\n\u{9b}b"), "a?]0;x????b");
        let status = |id| reply_with(STATUS, id, |o| { o.u32(FX_FAILURE).str("no\x1b[2J").str(""); });
        let mut s = against(move |_, id| status(id)).await;
        assert_eq!(s.stat(b"x").await.unwrap_err().to_string(), "no?[2J");

        // Empty DATA, again and again.
        let dir = temp_dir("sftp-hostile");
        let mut s = against(|n, id| match n {
            1 => reply_with(HANDLE, id, |o| { o.str("h"); }),
            n if n >= 3 => reply_with(DATA, id, |o| { o.str(""); }),
            _ => reply_with(STATUS, id, |o| { o.u32(FX_FAILURE).str("").str(""); }),
        })
        .await;
        let e = s.download(b"x", &dir.join("x"), false).await.unwrap_err();
        assert!(e.to_string().contains("empty data"), "{}", e);

        // A directory that never ends.
        let mut s = against(|n, id| match n {
            1 => reply_with(HANDLE, id, |o| { o.str("h"); }),
            _ => reply_with(NAME, id, |o| {
                o.u32(1000);
                for _ in 0..1000 {
                    o.str("f").str("f").attrs(&Attrs::default());
                }
            }),
        })
        .await;
        assert!(s.list(b"d").await.err().unwrap().to_string().contains("too large"));
        let mut s = against(|n, id| match n {
            1 => reply_with(HANDLE, id, |o| { o.str("h"); }),
            _ => reply_with(NAME, id, |o| { o.u32(0); }),
        })
        .await;
        assert!(s.list(b"d").await.is_err());

        // Replies to requests never made are not hoarded.
        let (client, server) = duplex(1 << 20);
        let (mut sr, mut sw) = split(server);
        tokio::spawn(async move {
            let mut o = Out::new(VERSION);
            o.u32(3);
            sw.write_all(&o.finish()).await.unwrap();
            for id in 1000..2000 {
                if sw.write_all(&reply_with(STATUS, id, |o| { o.u32(FX_OK); })).await.is_err() {
                    break;
                }
            }
            let mut sink = Vec::new();
            let _ = sr.read_to_end(&mut sink).await;
        });
        let (r, w) = split(client);
        let mut s = Sftp::new(r, w).await.unwrap();
        assert!(s.stat(b"x").await.unwrap_err().to_string().contains("too many"));
        assert!(s.early.len() <= WINDOW);

        // Set-id and sticky bits of a downloaded directory are not taken over.
        let mut s = against(|n, id| match n {
            1 => reply_with(ATTRS, id, |o| { o.attrs(&Attrs { perms: Some(0o047755), ..Default::default() }); }),
            2 => reply_with(HANDLE, id, |o| { o.str("h"); }),
            3 => reply_with(STATUS, id, |o| { o.u32(FX_EOF).str("").str(""); }),
            _ => reply_with(STATUS, id, |o| { o.u32(FX_OK).str("").str(""); }),
        })
        .await;
        let mut errors = 0;
        s.get_tree(b"d", &dir.join("d"), true, true, &mut errors).await;
        assert_eq!(errors, 0);
        assert_eq!(fs::metadata(dir.join("d")).unwrap().mode() & 0o7777, 0o755);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_arguments() {
        let r = |s: &str| split_remote(s);
        assert_eq!(r("host:file"), Some(("host".into(), "file".into())));
        assert_eq!(r("bob@10.0.0.1:/tmp/x"), Some(("bob@10.0.0.1".into(), "/tmp/x".into())));
        assert_eq!(r("[::1]:a"), Some(("::1".into(), "a".into())));
        assert_eq!(r("bob@[fe80::1]:a"), Some(("bob@fe80::1".into(), "a".into())));
        assert_eq!(r("host:"), Some(("host".into(), "".into())));
        assert_eq!(r("./a:b"), None);
        assert_eq!(r("plain"), None);
        assert_eq!(rbase(b"/a/b/"), b"b");
        assert_eq!(rjoin(b"/a", b"b"), b"/a/b");
        assert_eq!(rjoin(b"/", b"b"), b"/b");
        assert!(!safe_name(b"..") && !safe_name(b"a/b") && safe_name(b"a"));
        assert_eq!(words("put 'my file' \"x y\" z"), vec!["put", "my file", "x y", "z"]);
    }
}
