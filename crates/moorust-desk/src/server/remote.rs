//! The remote screen: an RFB (VNC) server inside the desktop, for a viewer on another
//! computer (reached through `ssh -L`). Off unless switched on with `desk remote on` or in
//! Settings. It listens on 127.0.0.1 only, always asks for the password, and shows the same
//! picture as the physical screen, the login screen and the lock included: input goes
//! through the compositor's ordinary paths, so a viewer meets the same password prompt.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crate::rfb::{self, Encoder, Msg, Parser, Rect, Throttle, Version};

pub const CONFIG: &str = "/etc/desk-remote.conf";
pub const STATUS: &str = "/run/desk/remote.status";
pub const KICK: &str = "/run/desk/remote.kick";
pub const DEFAULT_PORT: u16 = 5900;
const HANDSHAKE_SECONDS: u64 = 10;
/// A viewer that does not read what it is sent for this long is cut off.
const STALL_SECONDS: u64 = 30;
const PASSWORD_LEN: usize = 8;
/// No look-alikes (0/O, 1/l/I), for a password that is typed from the screen.
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";

#[derive(Clone, PartialEq, Default, Debug)]
pub struct Config {
    pub enabled: bool,
    pub password: String,
    pub port: u16,
}

impl Config {
    /// The file belongs to root and nobody else can read it; anything else is not trusted.
    pub fn load() -> Config {
        let mut c = Config { port: DEFAULT_PORT, ..Config::default() };
        let Ok(meta) = std::fs::metadata(CONFIG) else { return c };
        if !meta.is_file() || meta.len() > 4096 || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
            return c;
        }
        for line in std::fs::read_to_string(CONFIG).unwrap_or_default().lines() {
            match line.split_once('=') {
                Some(("enabled", v)) => c.enabled = v.trim() == "yes",
                Some(("password", v)) => c.password = v.trim().to_string(),
                Some(("port", v)) => c.port = v.trim().parse().ok().filter(|&p| p >= 1024).unwrap_or(DEFAULT_PORT),
                _ => {}
            }
        }
        c
    }

    pub fn save(&self) -> Result<(), String> {
        let tmp = format!("{}.new", CONFIG);
        let _ = std::fs::remove_file(&tmp);
        let text = format!("enabled={}\npassword={}\nport={}\n", if self.enabled { "yes" } else { "no" }, self.password, self.port);
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, CONFIG)
        };
        write().map_err(|e| format!("{}: {}", CONFIG, e))
    }

    /// Listening needs a password to ask for.
    fn active(&self) -> bool {
        self.enabled && self.password.len() >= PASSWORD_LEN
    }
}

fn random(n: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

pub fn new_password() -> Result<String, String> {
    let mut out = String::new();
    while out.len() < PASSWORD_LEN {
        for b in random(32).map_err(|e| format!("/dev/urandom: {}", e))? {
            // Only whole multiples of the alphabet, so that no character is likelier.
            if (b as usize) < 255 / ALPHABET.len() * ALPHABET.len() && out.len() < PASSWORD_LEN {
                out.push(ALPHABET[b as usize % ALPHABET.len()] as char);
            }
        }
    }
    Ok(out)
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().filter(|&&b| b != 0).map(|&b| b as char).collect()
}

fn to_latin1(text: &str) -> Vec<u8> {
    text.chars().filter(|&c| c != '\0').take(rfb::MAX_CUT).map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect()
}

/// What the viewer did, for the compositor to carry out.
#[derive(Debug, PartialEq)]
pub enum Action {
    Pointer(usize, usize),
    Button(u32, bool),
    Wheel(i32),
    Key(bool, u32),
    Cut(String),
    Note(String),
    /// The viewer has gone: let go of what it held down.
    Gone,
}

/// What the compositor tells the remote screen on each round.
pub struct Ctx {
    pub screen: (usize, usize),
    /// The clipboard's file; None where nothing is to be shared (the login screen, the lock).
    pub clip: Option<PathBuf>,
}

enum Stage {
    Version,
    Choice(Version),
    Auth(Version, [u8; 16]),
    Init,
    Active(Box<Viewer>),
}

struct Viewer {
    encoder: Encoder,
    parser: Parser,
    /// Asked for and not yet sent: the region, and whether to send it all.
    want: Option<Rect>,
    force: bool,
    buttons: u8,
    clip_seen: Option<SystemTime>,
    last_cut: String,
}

struct Conn {
    sock: TcpStream,
    peer: SocketAddr,
    stage: Stage,
    since: Instant,
    inbuf: Vec<u8>,
    out: Vec<u8>,
    out_at: usize,
    /// When the viewer last took something we wrote.
    wrote: Instant,
    /// Close when everything is written (a refusal that is being delivered).
    closing: bool,
}

pub struct Remote {
    config: Config,
    checked: Instant,
    listener: Option<TcpListener>,
    conn: Option<Conn>,
    throttle: Throttle,
    error: Option<String>,
    retry: Instant,
    status: String,
    actions: Vec<Action>,
}

impl Remote {
    pub fn new() -> Remote {
        let mut r = Remote { config: Config::default(), checked: Instant::now() - Duration::from_secs(10), listener: None, conn: None, throttle: Throttle::default(), error: None, retry: Instant::now(), status: String::new(), actions: Vec::new() };
        r.config = Config::load();
        r.apply();
        r
    }

    /// Whether a viewer is connected and past the password: the indicator is shown.
    pub fn connected(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| matches!(c.stage, Stage::Active(_)))
    }

    /// Descriptors to wait on, after the others.
    pub fn fds(&self) -> Vec<libc::pollfd> {
        let mut out = Vec::new();
        if let Some(l) = &self.listener {
            out.push(libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if let Some(c) = &self.conn {
            let events = libc::POLLIN | if c.out_at < c.out.len() { libc::POLLOUT } else { 0 };
            out.push(libc::pollfd { fd: c.sock.as_raw_fd(), events, revents: 0 });
        }
        out
    }

    /// Put the listener where the configuration says.
    fn apply(&mut self) {
        let wanted = self.config.active();
        let moved = self.listener.as_ref().is_some_and(|l| l.local_addr().ok().map(|a| a.port()) != Some(self.config.port));
        if !wanted || moved {
            if self.listener.take().is_some() {
                self.close("the remote screen was switched off", false);
            }
            self.error = None;
        }
        if !wanted || self.listener.is_some() {
            return;
        }
        // Loopback, written here and nowhere else: never another address.
        let port = self.config.port;
        match TcpListener::bind(("127.0.0.1", port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
            Ok(l) => {
                self.listener = Some(l);
                self.error = None;
                self.throttle = Throttle::default();
                eprintln!("desk: remote screen: listening on 127.0.0.1:{}", port);
            }
            Err(e) => {
                let why = format!("cannot listen on 127.0.0.1:{}: {}", port, e);
                eprintln!("desk: remote screen: {}", why);
                self.error = Some(why);
                self.retry = Instant::now() + Duration::from_secs(5);
            }
        }
    }

    /// Drop the connection, saying why when it was a viewer.
    fn close(&mut self, why: &str, quiet: bool) {
        if let Some(c) = self.conn.take() {
            if matches!(c.stage, Stage::Active(_)) {
                eprintln!("desk: remote screen: viewer {} gone: {}", c.peer, why);
                self.actions.push(Action::Gone);
                if !quiet {
                    self.actions.push(Action::Note("Remote viewer disconnected".into()));
                }
            }
        }
    }

    /// Disconnect the viewer (the button on the screen, `desk remote disconnect`).
    pub fn disconnect(&mut self) {
        self.close("disconnected on this computer", false);
    }

    pub fn shutdown(&mut self) {
        self.listener = None;
        self.close("the desktop ended", true);
        let _ = std::fs::remove_file(STATUS);
    }

    /// One round: the configuration, new connections, what viewers sent and what they
    /// have to take. Returns what the compositor is to do.
    pub fn pump(&mut self, ctx: &Ctx) -> Vec<Action> {
        let now = Instant::now();
        if self.checked.elapsed().as_secs() >= 1 {
            self.checked = now;
            let c = Config::load();
            if c != self.config {
                if !c.enabled || c.password != self.config.password {
                    self.throttle = Throttle::default();
                }
                self.config = c;
                self.apply();
            } else if self.config.active() && self.listener.is_none() && now >= self.retry {
                self.apply();
            }
            if std::fs::remove_file(KICK).is_ok() {
                self.disconnect();
            }
        }
        self.accept(now);
        self.serve(ctx, now);
        self.write_status();
        std::mem::take(&mut self.actions)
    }

    fn accept(&mut self, now: Instant) {
        for _ in 0..8 {
            let Some(Ok((sock, peer))) = self.listener.as_ref().map(TcpListener::accept) else { break };
            // Bound to the loopback, so this cannot fail; checked all the same.
            if !peer.ip().is_loopback() || sock.set_nonblocking(true).is_err() {
                continue;
            }
            let _ = sock.set_nodelay(true);
            // A viewer that is in stays in; a stranger at the door waits their turn at most
            // ten seconds, and a newer one takes their place.
            if self.connected() {
                continue;
            }
            self.close("replaced", true);
            self.conn = Some(Conn { sock, peer, stage: Stage::Version, since: now, inbuf: Vec::new(), out: rfb::SERVER_VERSION.to_vec(), out_at: 0, wrote: now, closing: false });
        }
    }

    fn serve(&mut self, ctx: &Ctx, now: Instant) {
        let Some(mut conn) = self.conn.take() else { return };
        match self.drive(&mut conn, ctx, now) {
            Ok(()) => self.conn = Some(conn),
            Err(why) => {
                self.conn = Some(conn);
                self.close(&why, false);
            }
        }
    }

    fn drive(&mut self, c: &mut Conn, ctx: &Ctx, now: Instant) -> Result<(), String> {
        if !matches!(c.stage, Stage::Active(_)) && c.since.elapsed().as_secs() >= HANDSHAKE_SECONDS {
            return Err("no password in time".into());
        }
        // What the viewer sent, but not more than a message can be.
        if !c.closing {
            let mut chunk = [0u8; 16384];
            while c.inbuf.len() <= rfb::MAX_MESSAGE {
                match c.sock.read(&mut chunk) {
                    Ok(0) => return Err("it closed the connection".into()),
                    Ok(n) => c.inbuf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            self.advance(c, ctx, now)?;
            if c.inbuf.len() > rfb::MAX_MESSAGE + 16384 {
                return Err("too much data".into());
            }
        }
        if let Stage::Active(v) = &mut c.stage {
            self.share_clipboard(v, &mut c.out, ctx);
        }
        self.flush(c)?;
        if c.closing && c.out_at >= c.out.len() {
            return Err("refused".into());
        }
        if c.out_at < c.out.len() && c.wrote.elapsed().as_secs() >= STALL_SECONDS {
            return Err("it stopped reading".into());
        }
        Ok(())
    }

    fn flush(&mut self, c: &mut Conn) -> Result<(), String> {
        while c.out_at < c.out.len() {
            match c.sock.write(&c.out[c.out_at..]) {
                Ok(0) => return Err("it closed the connection".into()),
                Ok(n) => {
                    c.out_at += n;
                    c.wrote = Instant::now();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        c.out.clear();
        c.out_at = 0;
        c.wrote = Instant::now();
        Ok(())
    }

    /// Refuse and then hang up.
    fn refuse(c: &mut Conn, version: Version, why: &str) {
        match version {
            Version::V33 => c.out.extend_from_slice(&0u32.to_be_bytes()),
            _ => c.out.push(0),
        }
        c.out.extend_from_slice(&rfb::reason(why));
        c.closing = true;
    }

    /// Act on what has arrived.
    fn advance(&mut self, c: &mut Conn, ctx: &Ctx, now: Instant) -> Result<(), String> {
        loop {
            match &mut c.stage {
                Stage::Version => {
                    if c.inbuf.len() < 12 {
                        return Ok(());
                    }
                    let version = rfb::parse_version(&c.inbuf[..12]).map_err(|_| "it does not speak RFB".to_string())?;
                    c.inbuf.drain(..12);
                    if let Some(wait) = self.throttle.wait(now) {
                        Self::refuse(c, version, &format!("Too many wrong passwords: wait {} seconds", wait.as_secs() + 1));
                        return Ok(());
                    }
                    if version == Version::V33 {
                        c.out.extend_from_slice(&2u32.to_be_bytes());
                        c.stage = Stage::Auth(version, Self::challenge(c)?);
                    } else {
                        c.out.extend_from_slice(&[1, 2]);
                        c.stage = Stage::Choice(version);
                    }
                }
                Stage::Choice(version) => {
                    let version = *version;
                    if c.inbuf.is_empty() {
                        return Ok(());
                    }
                    let chosen = c.inbuf.remove(0);
                    if chosen != 2 {
                        Self::refuse(c, version, "Only the VNC password is accepted");
                        return Ok(());
                    }
                    c.stage = Stage::Auth(version, Self::challenge(c)?);
                }
                Stage::Auth(version, challenge) => {
                    if c.inbuf.len() < 16 {
                        return Ok(());
                    }
                    let (version, challenge) = (*version, *challenge);
                    let right = rfb::check_response(&self.config.password, &challenge, &c.inbuf[..16]);
                    c.inbuf.drain(..16);
                    if right && self.config.active() {
                        self.throttle.succeeded();
                        c.out.extend_from_slice(&0u32.to_be_bytes());
                        c.stage = Stage::Init;
                    } else {
                        self.throttle.failed(now);
                        eprintln!("desk: remote screen: wrong password from {}", c.peer);
                        self.actions.push(Action::Note("A remote viewer gave a wrong password".into()));
                        c.out.extend_from_slice(&1u32.to_be_bytes());
                        if version == Version::V38 {
                            c.out.extend_from_slice(&rfb::reason("Wrong password"));
                        }
                        c.closing = true;
                        return Ok(());
                    }
                }
                Stage::Init => {
                    if c.inbuf.is_empty() {
                        return Ok(());
                    }
                    // The shared flag is of no use: one viewer at a time.
                    c.inbuf.remove(0);
                    let (w, h) = ctx.screen;
                    if w == 0 || h == 0 || w > 65535 || h > 65535 {
                        return Err("the screen has no usable size".into());
                    }
                    c.out.extend_from_slice(&rfb::server_init(w, h, "MooRust"));
                    let clip_seen = ctx.clip.as_ref().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok());
                    c.stage = Stage::Active(Box::new(Viewer { encoder: Encoder::new(w, h), parser: Parser::default(), want: None, force: false, buttons: 0, clip_seen, last_cut: String::new() }));
                    eprintln!("desk: remote screen: viewer connected from {}", c.peer);
                    self.actions.push(Action::Note("Remote viewer connected".into()));
                }
                Stage::Active(v) => {
                    return loop {
                        match v.parser.next(&mut c.inbuf) {
                            Ok(Some(msg)) => Self::message(v, msg, ctx, &mut self.actions),
                            Ok(None) => break Ok(()),
                            Err(e) => break Err(format!("it sent something wrong ({:?})", e)),
                        }
                    };
                }
            }
        }
    }

    /// A fresh challenge, queued for the viewer.
    fn challenge(c: &mut Conn) -> Result<[u8; 16], String> {
        let mut challenge = [0u8; 16];
        challenge.copy_from_slice(&random(16).map_err(|e| format!("/dev/urandom: {}", e))?);
        c.out.extend_from_slice(&challenge);
        Ok(challenge)
    }

    fn message(v: &mut Viewer, msg: Msg, ctx: &Ctx, actions: &mut Vec<Action>) {
        match msg {
            Msg::Format(f) => v.encoder.fmt = f,
            Msg::Encodings(list) => v.encoder.choose(&list),
            Msg::Request { incremental, rect } => {
                v.want = Some(match v.want {
                    Some(old) => {
                        let (x, y) = (old.x.min(rect.x), old.y.min(rect.y));
                        Rect { x, y, w: (old.x + old.w).max(rect.x + rect.w) - x, h: (old.y + old.h).max(rect.y + rect.h) - y }
                    }
                    None => rect,
                });
                v.force |= !incremental;
            }
            Msg::Key { down, sym } => actions.push(Action::Key(down, sym)),
            Msg::Pointer { buttons, x, y } => {
                actions.push(Action::Pointer(x.min(ctx.screen.0.saturating_sub(1)), y.min(ctx.screen.1.saturating_sub(1))));
                let changed = buttons ^ v.buttons;
                // Bits 0, 1, 2: left, middle, right. Bits 3 and 4 are the wheel, a step each press.
                for (bit, code) in [(0, 0x110), (1, 0x112), (2, 0x111)] {
                    if changed & 1 << bit != 0 {
                        actions.push(Action::Button(code, buttons & 1 << bit != 0));
                    }
                }
                for (bit, steps) in [(3, -1), (4, 1)] {
                    if changed & buttons & 1 << bit != 0 {
                        actions.push(Action::Wheel(steps));
                    }
                }
                v.buttons = buttons;
            }
            Msg::Cut(bytes) => {
                if ctx.clip.is_some() {
                    v.last_cut = latin1(&bytes);
                    actions.push(Action::Cut(v.last_cut.clone()));
                }
            }
        }
    }

    /// New text in the desktop's clipboard goes to the viewer.
    fn share_clipboard(&mut self, v: &mut Viewer, out: &mut Vec<u8>, ctx: &Ctx) {
        let Some(path) = &ctx.clip else { return };
        if out.len() > 1 << 20 {
            return;
        }
        let Ok(meta) = std::fs::metadata(path) else { return };
        let when = meta.modified().ok();
        if when == v.clip_seen || !meta.is_file() || meta.len() == 0 || meta.len() > rfb::MAX_CUT as u64 {
            return;
        }
        v.clip_seen = when;
        let Ok(text) = std::fs::read_to_string(path) else { return };
        // What the viewer itself put there is not sent back.
        if text.is_empty() || text == v.last_cut {
            return;
        }
        let bytes = to_latin1(&text);
        out.extend_from_slice(&[3, 0, 0, 0]);
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&bytes);
    }

    /// The picture is finished: send what the viewer is waiting for.
    pub fn frame(&mut self, frame: &[u32], screen: (usize, usize)) {
        let Some(mut c) = self.conn.take() else { return };
        let mut why = None;
        if let Stage::Active(v) = &mut c.stage {
            if let (Some(want), true) = (v.want, c.out_at >= c.out.len()) {
                if v.encoder.size() != screen {
                    // Only a new connection learns the new size.
                    why = Some("the screen changed size: connect again".to_string());
                } else if let Some(update) = v.encoder.update(frame, &want, v.force) {
                    c.out.extend_from_slice(&update);
                    (v.want, v.force) = (None, false);
                }
            }
        }
        if why.is_none() {
            why = self.flush(&mut c).err();
        }
        self.conn = Some(c);
        if let Some(why) = why {
            self.close(&why, false);
        }
    }

    /// Whether a picture would be of use to a viewer now.
    pub fn waiting(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| matches!(&c.stage, Stage::Active(v) if v.want.is_some()))
    }

    pub fn status_text(&self) -> String {
        let port = self.config.port;
        let state = match (&self.error, self.config.active(), self.listener.is_some(), self.connected()) {
            (Some(e), ..) => format!("state=error\nerror={}\n", e),
            (None, false, ..) if self.config.enabled => "state=error\nerror=switched on, but no password is set: run desk remote password new\n".to_string(),
            (None, false, ..) => "state=off\n".to_string(),
            (None, true, _, true) => format!("state=connected\naddress=127.0.0.1:{}\nviewer={}\n", port, self.conn.as_ref().map_or_else(String::new, |c| c.peer.to_string())),
            (None, true, ..) => format!("state=listening\naddress=127.0.0.1:{}\n", port),
        };
        match self.throttle.wait(Instant::now()) {
            Some(w) => format!("{}locked={}\n", state, w.as_secs() + 1),
            None => state,
        }
    }

    fn write_status(&mut self) {
        let text = self.status_text();
        // The seconds of a lock-out count down; the file is not rewritten for that.
        let key: Vec<&str> = text.lines().map(|l| if l.starts_with("locked=") { "locked" } else { l }).collect();
        let key = key.join("\n");
        if key != self.status {
            self.status = key;
            let _ = std::fs::write(STATUS, &text);
        }
    }
}

// ---- `desk remote ...` ----

fn status_lines() -> HashMap<String, String> {
    std::fs::read_to_string(STATUS).unwrap_or_default().lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn need_root() -> Result<(), String> {
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 {
        return Err("this needs root: run it as root, or with sudo".into());
    }
    Ok(())
}

pub fn command(args: &[String]) -> Result<(), String> {
    let usage = "usage: desk remote on|off|status|password [new]|disconnect";
    match args.first().map(String::as_str) {
        Some("on") => {
            need_root()?;
            let mut c = Config::load();
            if c.password.len() < PASSWORD_LEN {
                c.password = new_password()?;
            }
            c.enabled = true;
            c.save()?;
            println!("remote screen: on (listening on 127.0.0.1:{} once the desktop notices, within a second)", c.port);
            println!("from the other computer: ssh -L 5900:127.0.0.1:{} root@THIS-COMPUTER, then open a VNC viewer at localhost:5900", c.port);
            println!("the password: desk remote password");
            Ok(())
        }
        Some("off") => {
            need_root()?;
            let mut c = Config::load();
            c.enabled = false;
            c.save()?;
            println!("remote screen: off");
            Ok(())
        }
        Some("password") => {
            need_root()?;
            let mut c = Config::load();
            if args.get(1).map(String::as_str) == Some("new") || c.password.len() < PASSWORD_LEN {
                c.password = new_password()?;
                c.save()?;
            } else if args.len() > 1 {
                return Err(usage.into());
            }
            println!("{}", c.password);
            Ok(())
        }
        Some("disconnect") => {
            need_root()?;
            std::fs::write(KICK, "").map_err(|e| format!("{}: {} (is the desktop running?)", KICK, e))?;
            println!("asked the desktop to disconnect the viewer");
            Ok(())
        }
        Some("status") | None => {
            let s = status_lines();
            match s.get("state").map(String::as_str) {
                Some("listening") => println!("remote screen: on, waiting for a viewer on {}", s.get("address").map_or("?", String::as_str)),
                Some("connected") => println!("remote screen: on, a viewer is connected ({})", s.get("viewer").map_or("?", String::as_str)),
                Some("error") => println!("remote screen: on, but not working: {}", s.get("error").map_or("?", String::as_str)),
                Some(_) => println!("remote screen: off"),
                None if Config::load().enabled => println!("remote screen: switched on, the desktop is not running"),
                None => println!("remote screen: off"),
            }
            if let Some(t) = s.get("locked") {
                println!("too many wrong passwords: new attempts are refused for {} more seconds", t);
            }
            Ok(())
        }
        _ => Err(usage.into()),
    }
}

// ---- the compositor's side ----

use super::State;
use crate::canvas::{glyph_w, Canvas};
use crate::input::Event;
use crate::ui;

const BANNER: &str = "Remote viewer connected - click here to disconnect";

impl State {
    /// The indicator on the physical screen while a viewer is connected.
    fn remote_banner(&self) -> ui::Rect {
        let w = BANNER.chars().count() as i32 * glyph_w() + 32;
        ui::Rect { x: (self.screen.0 - w) / 2, y: 0, w, h: 28 }
    }

    pub(super) fn draw_remote(&self, c: &mut Canvas) {
        if !self.remote_on {
            return;
        }
        let r = self.remote_banner();
        let hover = r.has(self.pointer.0, self.pointer.1);
        c.round(r.x - 1, r.y - 2, r.w + 2, r.h + 2, 7, ui::BORDER);
        c.round(r.x, r.y - 3, r.w, r.h + 2, 6, if hover { 0xe06666 } else { 0xb83c3c });
        c.circle(r.x + 14, r.y + 13, 4, 0xffffff);
        c.text(r.x + 26, r.y + 6, BANNER, 0xffffff);
    }

    /// A click on the indicator: true when it was one.
    pub(super) fn remote_banner_click(&mut self, x: i32, y: i32, down: bool) -> bool {
        if !self.remote_on || !self.remote_banner().has(x, y) {
            return false;
        }
        if down {
            self.remote_kick = true;
            self.dirty = true;
        }
        true
    }

    /// Carry out what the viewer did, through the paths the keyboard and mouse take.
    pub(super) fn remote_do(&mut self, action: Action) {
        self.last_input = Instant::now();
        match action {
            Action::Pointer(x, y) => {
                self.touch = false;
                let at = (x as i32, y as i32);
                if at != self.pointer {
                    self.pointer = at;
                    self.pointer_moved();
                }
            }
            Action::Button(code, down) => {
                if down {
                    self.remote_buttons.push(code);
                } else {
                    self.remote_buttons.retain(|&b| b != code);
                }
                self.input(Event::Button { code, down, touch: false });
            }
            Action::Wheel(steps) => self.input(Event::Wheel(steps)),
            Action::Key(down, sym) => self.remote_key(down, sym),
            Action::Cut(text) => {
                // Nothing is put into the clipboard behind the login screen or the lock.
                if let (false, Some((path, uid, gid))) = (self.greeting(), self.clip_path()) {
                    if !text.is_empty() && std::fs::write(&path, &text).is_ok() {
                        let _ = std::os::unix::fs::chown(&path, Some(uid), Some(gid));
                        self.offer_selection();
                    }
                }
            }
            Action::Note(text) => self.notify(text),
            Action::Gone => {
                // Nothing the viewer held down stays down.
                for (_, code) in std::mem::take(&mut self.remote_keys) {
                    self.input(Event::Key { code, down: false, repeat: false });
                }
                for code in std::mem::take(&mut self.remote_buttons) {
                    self.input(Event::Button { code, down: false, touch: false });
                }
            }
        }
        self.dirty = true;
    }

    /// A key of the viewer, by its keysym. Characters are typed as the keyboard layout of
    /// this computer types them, with Shift pressed or let go for the moment if the
    /// character needs it.
    fn remote_key(&mut self, down: bool, sym: u32) {
        let (code, shift) = match crate::rfb::key_for(sym, crate::keys::layout()) {
            Some(crate::rfb::Key::Code(code)) => (code, None),
            Some(crate::rfb::Key::Typed(code, shift)) => (code, Some(shift)),
            None => return,
        };
        if !down {
            if let Some(held) = self.remote_keys.remove(&sym) {
                self.input(Event::Key { code: held, down: false, repeat: false });
            }
            return;
        }
        // Ctrl+Alt+Backspace ends the desktop; from a viewer it does not.
        if code == 14 && self.mods & 12 == 12 {
            return;
        }
        self.remote_keys.insert(sym, code);
        let key = |s: &mut State, code: u32, down: bool| s.input(Event::Key { code, down, repeat: false });
        let Some(shift) = shift else { return key(self, code, true) };
        // Caps Lock turns the shift of a letter around.
        let letter = crate::keys::label_in(crate::keys::layout(), code, false).is_some_and(|c| c.is_ascii_lowercase());
        let need = shift != (letter && self.locked & 2 != 0);
        let had = self.mods & 1 != 0;
        if need != had {
            key(self, 42, need);
        }
        key(self, code, true);
        if need != had {
            key(self, 42, had);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer() -> Viewer {
        Viewer { encoder: Encoder::new(100, 50), parser: Parser::default(), want: None, force: false, buttons: 0, clip_seen: None, last_cut: String::new() }
    }

    fn ctx(clip: bool) -> Ctx {
        Ctx { screen: (100, 50), clip: clip.then(|| PathBuf::from("/nonexistent")) }
    }

    #[test]
    fn passwords_are_random_and_easy_to_read() {
        let (a, b) = (new_password().unwrap(), new_password().unwrap());
        assert_eq!((a.len(), b.len()), (PASSWORD_LEN, PASSWORD_LEN));
        assert_ne!(a, b);
        for c in a.chars().chain(b.chars()) {
            assert!(c.is_ascii_alphanumeric() && !"0O1lI".contains(c), "{}", c);
        }
    }

    #[test]
    fn clipboard_text_is_latin1() {
        assert_eq!(latin1(b"caf\xe9\0x"), "caf\u{e9}x");
        assert_eq!(to_latin1("caf\u{e9} \u{20ac}\0"), b"caf\xe9 ?");
        assert_eq!(to_latin1(&"a".repeat(rfb::MAX_CUT + 5)).len(), rfb::MAX_CUT);
    }

    #[test]
    fn pointer_and_buttons_become_actions() {
        let (mut v, mut actions) = (viewer(), Vec::new());
        // Far outside the screen: kept on it.
        Remote::message(&mut v, Msg::Pointer { buttons: 1, x: 60000, y: 60000 }, &ctx(true), &mut actions);
        assert_eq!(actions, [Action::Pointer(99, 49), Action::Button(0x110, true)]);
        actions.clear();
        // Held: no new press. Right button and the wheel's step up on top.
        Remote::message(&mut v, Msg::Pointer { buttons: 1 | 4 | 8, x: 3, y: 4 }, &ctx(true), &mut actions);
        assert_eq!(actions, [Action::Pointer(3, 4), Action::Button(0x111, true), Action::Wheel(-1)]);
        actions.clear();
        Remote::message(&mut v, Msg::Pointer { buttons: 0, x: 3, y: 4 }, &ctx(true), &mut actions);
        assert_eq!(actions, [Action::Pointer(3, 4), Action::Button(0x110, false), Action::Button(0x111, false)]);
    }

    #[test]
    fn no_clipboard_where_none_is_shared() {
        let (mut v, mut actions) = (viewer(), Vec::new());
        Remote::message(&mut v, Msg::Cut(b"secret".to_vec()), &ctx(false), &mut actions);
        assert!(actions.is_empty());
        Remote::message(&mut v, Msg::Cut(b"ok".to_vec()), &ctx(true), &mut actions);
        assert_eq!(actions, [Action::Cut("ok".into())]);
    }

    #[test]
    fn requests_join_up() {
        let mut v = viewer();
        let mut actions = Vec::new();
        let r = |x, y, w, h| Rect { x, y, w, h };
        Remote::message(&mut v, Msg::Request { incremental: true, rect: r(10, 10, 5, 5) }, &ctx(true), &mut actions);
        Remote::message(&mut v, Msg::Request { incremental: true, rect: r(0, 20, 5, 5) }, &ctx(true), &mut actions);
        assert_eq!(v.want, Some(r(0, 10, 15, 15)));
        assert!(!v.force);
        // Absurd numbers do not overflow.
        Remote::message(&mut v, Msg::Request { incremental: false, rect: r(65535, 65535, 65535, 65535) }, &ctx(true), &mut actions);
        assert!(v.force);
    }
}
