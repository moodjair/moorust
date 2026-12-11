//! Where programs send sound while earbuds are connected: /run/bluetooth.audio. A
//! connection says one line. "play" is answered with "ok" and then takes 48 kHz 16 bit
//! stereo samples until it closes; "volume", "volume N", "volume +N", "mute" and
//! "unmute" change and report the earbuds' volume. "record" is answered with "ok" while a
//! headset's microphone can be had, and then gets its samples, in the same format, until
//! either side closes; a connection closed from here means: record from the card. /run/bluetooth.route exists (with the
//! device's name) while sound goes this way; `moorust-sound` looks for it.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Programs mixed at once.
const MOST_CLIENTS: usize = 4;
/// Connections being served at once, so that nobody can pile up threads.
const MOST_TALKING: usize = 16;

struct Client {
    stream: UnixStream,
    pending: Vec<u8>,
    /// The program said all it had.
    done: bool,
}

/// Samples a program that records has not taken yet (a quarter second); more are dropped.
const MOST_UNTAKEN: usize = 48000;

struct Recorder {
    stream: UnixStream,
    pending: Vec<u8>,
}

impl Recorder {
    /// Add samples and pass on what the program takes. False when it is gone.
    fn give(&mut self, bytes: &[u8]) -> bool {
        // Whole pieces only, so that the samples stay aligned.
        if self.pending.len() + bytes.len() <= MOST_UNTAKEN {
            self.pending.extend_from_slice(bytes);
        }
        while !self.pending.is_empty() {
            match self.stream.write(&self.pending) {
                Ok(0) => return false,
                Ok(n) => drop(self.pending.drain(..n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }
}

#[derive(Default)]
struct Inner {
    clients: Vec<Client>,
    recorders: Vec<Recorder>,
    /// The headset's microphone can be recorded from.
    headset: bool,
    /// The voice link is in use: sound goes over it, not over A2DP.
    call: bool,
    /// The earbuds turn the volume down themselves (AVRCP absolute volume).
    absolute: bool,
    /// When programs last had sound for the device.
    heard: Option<Instant>,
    route: bool,
    volume: u8,
    muted: bool,
    /// Counts programs that started playing.
    arrivals: u64,
    talking: usize,
}

pub struct Hub {
    inner: Mutex<Inner>,
    route_file: Option<String>,
}

/// The user at the screen, as the desktop writes it down at login.
const SEAT: &str = "/run/sound.user";

/// Who may play: root, and whoever the speakers are handed to at the moment.
fn allowed(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as u32;
    // SAFETY: SO_PEERCRED writes at most `len` bytes into a ucred.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    // SAFETY: plain getter.
    let me = unsafe { libc::geteuid() };
    r == 0 && (cred.uid == 0 || cred.uid == me || std::fs::read_to_string(SEAT).ok().and_then(|s| s.trim().parse::<u32>().ok()) == Some(cred.uid))
}

/// The first line, byte by byte so that no samples are taken with it.
fn first_line(stream: &mut UnixStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    let end = Instant::now() + Duration::from_secs(2);
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < 64 && Instant::now() < end {
        match stream.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => return String::from_utf8(line).ok(),
            Ok(1) => line.push(byte[0]),
            _ => return None,
        }
    }
    None
}

/// The program closed its end entirely (rather than only saying that it is done).
fn hung_up(stream: &UnixStream) -> bool {
    let mut p = libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
}

impl Client {
    /// Read what is there, up to `want` bytes held. False when the client is to be dropped.
    fn fill(&mut self, want: usize) -> bool {
        // A program that stopped or seeked closes: what is left is not wanted.
        if hung_up(&self.stream) {
            return false;
        }
        let mut buf = [0u8; 4096];
        while !self.done && self.pending.len() < want {
            let n = buf.len().min(want - self.pending.len());
            match self.stream.read(&mut buf[..n]) {
                Ok(0) => self.done = true,
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }
}

impl Hub {
    pub fn new(volume: u8, route_file: Option<&str>) -> Arc<Hub> {
        if let Some(f) = route_file {
            let _ = std::fs::remove_file(f);
        }
        Arc::new(Hub { inner: Mutex::new(Inner { volume: volume.min(100), ..Inner::default() }), route_file: route_file.map(String::from) })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Open the socket and serve it in the background.
    pub fn listen(self: &Arc<Self>, path: &str) -> Result<(), String> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(|e| format!("{}: {}", path, e))?;
        // Anyone may knock; `allowed` decides who gets in.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).map_err(|e| format!("{}: {}", path, e))?;
        let hub = self.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                };
                if !allowed(&stream) {
                    continue;
                }
                {
                    let mut i = hub.lock();
                    if i.talking >= MOST_TALKING {
                        continue;
                    }
                    i.talking += 1;
                }
                let hub = hub.clone();
                thread::spawn(move || {
                    hub.serve(stream);
                    hub.lock().talking -= 1;
                });
            }
        });
        Ok(())
    }

    fn serve(&self, mut stream: UnixStream) {
        let Some(line) = first_line(&mut stream) else { return };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let mut words = line.split_whitespace();
        let (verb, value) = (words.next().unwrap_or(""), words.next());
        let answer = {
            let mut i = self.lock();
            match (verb, value) {
                ("play", None) => {
                    if !i.route || i.clients.len() >= MOST_CLIENTS {
                        "error busy or not connected".into()
                    } else if stream.write_all(b"ok\n").is_ok() && stream.set_nonblocking(true).is_ok() {
                        i.clients.push(Client { stream, pending: Vec::new(), done: false });
                        i.arrivals += 1;
                        return;
                    } else {
                        return;
                    }
                }
                ("record", None) => {
                    if !i.route || !i.headset || i.recorders.len() >= MOST_CLIENTS {
                        "error no headset microphone".into()
                    } else if stream.write_all(b"ok\n").is_ok() && stream.set_nonblocking(true).is_ok() {
                        i.recorders.push(Recorder { stream, pending: Vec::new() });
                        return;
                    } else {
                        return;
                    }
                }
                _ if !i.route => "error not connected".into(),
                ("volume", None) => format!("{}%{}", i.volume, if i.muted { " muted" } else { "" }),
                ("volume", Some(v)) => match v.parse::<i32>() {
                    Ok(n) => {
                        let level = if v.starts_with(['+', '-']) { (i.volume as i32).saturating_add(n) } else { n };
                        i.volume = level.clamp(0, 100) as u8;
                        i.muted = false;
                        "ok".into()
                    }
                    Err(_) => "error not a number".into(),
                },
                ("mute", None) => {
                    i.muted = true;
                    "ok".into()
                }
                ("unmute", None) => {
                    i.muted = false;
                    "ok".into()
                }
                _ => "error unknown request".into(),
            }
        };
        let _ = stream.write_all(format!("{}\n", answer).as_bytes());
    }

    /// Sound goes to the device from now on (or back to the speakers, ending every
    /// program's connection so that it moves over).
    pub fn set_route(&self, name: Option<&str>) {
        let mut i = self.lock();
        i.route = name.is_some();
        if name.is_none() {
            i.clients.clear();
            i.recorders.clear();
        }
        if let Some(f) = &self.route_file {
            match name {
                Some(n) => {
                    let _ = std::fs::write(f, format!("{}\n", n));
                    let _ = std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o644));
                }
                None => {
                    let _ = std::fs::remove_file(f);
                }
            }
        }
    }

    /// The headset's microphone has become available, or has gone: those recording from
    /// it are let go.
    pub fn set_headset(&self, available: bool) {
        let mut i = self.lock();
        i.headset = available;
        if !available {
            i.recorders.clear();
        }
    }

    /// Whether some program wants the microphone.
    pub fn recording(&self) -> bool {
        let mut i = self.lock();
        i.recorders.retain(|r| !hung_up(&r.stream));
        !i.recorders.is_empty()
    }

    /// What the microphone heard, for everyone recording.
    pub fn capture(&self, samples: &[i16]) {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.lock().recorders.retain_mut(|r| r.give(&bytes));
    }

    pub fn set_call(&self, on: bool) {
        self.lock().call = on;
    }

    /// While true the voice link takes what programs play (`mix`), A2DP does not.
    pub fn in_call(&self) -> bool {
        self.lock().call
    }

    pub fn level(&self) -> u8 {
        self.lock().volume
    }

    /// A tap on the earbuds: louder or quieter.
    pub fn step_volume(&self, by: i32) {
        let mut i = self.lock();
        i.volume = (i.volume as i32).saturating_add(by).clamp(0, 100) as u8;
        i.muted = false;
    }

    pub fn toggle_mute(&self) {
        let mut i = self.lock();
        i.muted = !i.muted;
    }

    /// From now on the earbuds take the volume as it is (or we apply it again).
    pub fn set_absolute(&self, on: bool) {
        self.lock().absolute = on;
    }

    /// Whether something was playing within the last second.
    pub fn playing(&self) -> bool {
        self.lock().heard.is_some_and(|t| t.elapsed() < Duration::from_secs(1))
    }

    pub fn set_volume(&self, level: u8) {
        self.lock().volume = level.min(100);
    }

    pub fn arrivals(&self) -> u64 {
        self.lock().arrivals
    }

    /// Whether a program has sound waiting.
    pub fn has_audio(&self) -> bool {
        let mut i = self.lock();
        i.clients.retain_mut(|c| c.fill(4) && !(c.done && c.pending.len() < 4));
        i.clients.iter().any(|c| c.pending.len() >= 4)
    }

    /// The next piece for the device: all programs added up, at the earbuds' volume.
    /// False when nothing was there (`out` is then silence).
    pub fn mix(&self, out: &mut [i16]) -> bool {
        out.fill(0);
        let want = out.len() * 2;
        let mut i = self.lock();
        // The same gentle curve as the media player: half way is a quarter of the power.
        // Not on top of the earbuds' own volume; the voice link has none we can set.
        let gain = if i.muted { 0.0 } else if i.absolute && !i.call { 1.0 } else { (i.volume as f32 / 100.0).powi(2) };
        let mut sum = vec![0i32; out.len()];
        let mut any = false;
        i.clients.retain_mut(|c| {
            if !c.fill(want) {
                return false;
            }
            // Whole pieces, so that a program a little behind is not cut up; its last
            // piece may be short.
            if c.pending.len() >= want || c.done {
                let take = c.pending.len().min(want) & !3;
                for (s, b) in sum.iter_mut().zip(c.pending[..take].as_chunks::<2>().0) {
                    *s += i16::from_le_bytes(*b) as i32;
                }
                any |= take > 0;
                c.pending.drain(..take);
            }
            !(c.done && c.pending.len() < 4)
        });
        if any && sum.iter().any(|s| s.unsigned_abs() > 2) {
            i.heard = Some(Instant::now());
        }
        for (o, s) in out.iter_mut().zip(sum) {
            *o = ((s.clamp(i16::MIN as i32, i16::MAX as i32) as f32) * gain) as i16;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(path: &str, line: &str) -> String {
        let mut s = UnixStream::connect(path).unwrap();
        s.write_all(format!("{}\n", line).as_bytes()).unwrap();
        let mut answer = String::new();
        let _ = s.read_to_string(&mut answer);
        answer.trim().to_string()
    }

    pub fn play(path: &str) -> UnixStream {
        let mut s = UnixStream::connect(path).unwrap();
        s.write_all(b"play\n").unwrap();
        let mut ok = [0u8; 3];
        s.read_exact(&mut ok).unwrap();
        assert_eq!(&ok, b"ok\n");
        s
    }

    #[test]
    fn volume_mixing_and_the_route() {
        let dir = std::env::temp_dir().join(format!("hub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (sock, route) = (dir.join("audio"), dir.join("route"));
        let (sock, route) = (sock.to_str().unwrap(), route.to_str().unwrap());
        let hub = Hub::new(100, Some(route));
        hub.listen(sock).unwrap();
        // No device: nothing is taken.
        assert!(ask(sock, "play").starts_with("error"));
        assert!(ask(sock, "volume").starts_with("error"));
        hub.set_route(Some("buds"));
        assert_eq!(std::fs::read_to_string(route).unwrap(), "buds\n");
        assert_eq!(ask(sock, "volume"), "100%");
        assert_eq!(ask(sock, "volume -30"), "ok");
        assert_eq!(ask(sock, "volume +2147483647"), "ok");
        assert_eq!(ask(sock, "volume"), "100%");
        assert!(ask(sock, "volume x").starts_with("error"));
        assert!(ask(sock, "nonsense").starts_with("error"));
        assert!(ask(sock, &"a".repeat(200)).is_empty());
        let mut piece = [0i16; 64];
        assert!(!hub.has_audio() && !hub.mix(&mut piece));
        let (mut a, mut b) = (play(sock), play(sock));
        let bytes = |v: i16, n: usize| v.to_le_bytes().repeat(n);
        a.write_all(&bytes(30000, 64)).unwrap();
        b.write_all(&bytes(10000, 64)).unwrap();
        assert!(hub.has_audio() && hub.mix(&mut piece));
        assert_eq!(piece[0], i16::MAX);
        // Half a piece waits for the rest, unless the program is done.
        a.write_all(&bytes(1000, 32)).unwrap();
        assert!(!hub.mix(&mut piece));
        a.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(hub.mix(&mut piece));
        assert_eq!((piece[31], piece[32]), (1000, 0));
        // Played out: the connection is closed, which is what `drain` waits for.
        assert_eq!(a.read(&mut [0; 1]).unwrap(), 0);
        // A program that closes loses what was not played yet.
        b.write_all(&bytes(5, 64)).unwrap();
        drop(b);
        assert!(!hub.mix(&mut piece));
        // Muted, then gone: the programs are told by their connections ending.
        assert_eq!(ask(sock, "mute"), "ok");
        assert_eq!(ask(sock, "volume"), "100% muted");
        let mut c = play(sock);
        c.write_all(&bytes(5000, 64)).unwrap();
        assert!(hub.mix(&mut piece));
        assert_eq!(piece[0], 0);
        hub.set_route(None);
        assert!(!std::path::Path::new(route).exists());
        assert!(matches!(c.read(&mut [0; 1]), Ok(0) | Err(_)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
