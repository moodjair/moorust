//! The headset's microphone: the Hands-Free Profile, in the audio gateway's role (the
//! phone's). The earbuds ("hands-free unit") talk AT commands to us over an RFCOMM
//! channel; the sound goes both ways over a SCO link as 8 kHz mono (CVSD, which the
//! controller codes itself). The link is opened only while something records, and A2DP
//! pauses meanwhile.
//!
//! Works on any stream socket and packet socket, so the tests and `bt audio-test` run it
//! against a headset of their own.

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::hub::Hub;
use crate::l2cap;
use crate::log;
use crate::resample::{Down, Up};

/// Our RFCOMM channel for the audio gateway, as our service record says.
pub const CHANNEL: u8 = 13;
/// The longest command taken; the real ones are far shorter.
const LONGEST: usize = 256;
/// Keep the SCO link this long after the last recording ended.
const HANG: Duration = Duration::from_millis(1500);
/// For A2DP to stop before the SCO link is asked for.
const SETTLE: Duration = Duration::from_millis(250);
/// No samples at all for this long: this link carries no sound.
const DEAF: Duration = Duration::from_secs(3);
/// After a link that failed, the card's microphone is used for this long.
const AGAIN: Duration = Duration::from_secs(30);

/// The conversation on the RFCOMM channel (the "service level connection").
#[derive(Default)]
pub struct Gateway {
    line: Vec<u8>,
    too_long: bool,
    /// The headset has all it needs: sound may start.
    pub ready: bool,
    /// The headset wants to be told when an indicator changes.
    reporting: bool,
    call: bool,
}

fn result(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(b"\r\n");
}

impl Gateway {
    /// Take what arrived, return what to say back.
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &b in data {
            match b {
                b'\r' => {
                    let line = std::mem::take(&mut self.line);
                    if std::mem::take(&mut self.too_long) {
                        result(&mut out, "ERROR");
                    } else if !line.is_empty() {
                        self.command(&line, &mut out);
                    }
                }
                b'\n' => {}
                _ if self.line.len() < LONGEST => self.line.push(b),
                _ => self.too_long = true,
            }
        }
        out
    }

    fn command(&mut self, line: &[u8], out: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(line).trim().to_ascii_uppercase();
        let (name, value) = match text.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (text.as_str(), None),
        };
        match (name, value) {
            // We offer none of the extras: no codec choice, so the sound is CVSD.
            ("AT+BRSF", Some(_)) => result(out, "+BRSF: 0"),
            ("AT+CIND", Some("?")) => result(out, r#"+CIND: ("service",(0,1)),("call",(0,1)),("callsetup",(0-3)),("callheld",(0-2)),("signal",(0-5)),("roam",(0,1)),("battchg",(0-5))"#),
            ("AT+CIND?", None) => result(out, &format!("+CIND: 1,{},0,0,5,0,5", u8::from(self.call))),
            ("AT+CMER", Some(v)) => {
                // mode, keypad, display, indicator: the last one switches reporting.
                self.reporting = v.split(',').nth(3).is_some_and(|x| x.trim() == "1");
                self.ready = true;
            }
            ("AT+COPS?", None) => result(out, "+COPS: 0"),
            ("AT+BTRH?" | "AT+CLCC" | "AT+CHUP" | "ATA" | "AT+BCC", None) => {}
            ("AT+BAC" | "AT+VGS" | "AT+VGM" | "AT+NREC" | "AT+CMEE" | "AT+CLIP" | "AT+CCWA" | "AT+BIA" | "AT+COPS" | "AT+CKPD" | "AT+IPHONEACCEV", Some(_)) => {}
            _ => return result(out, "ERROR"),
        }
        result(out, "OK");
    }

    /// Say whether there is a "call": many headsets only listen to their microphone then.
    pub fn call(&mut self, on: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if self.call != on {
            self.call = on;
            if self.reporting {
                // The second indicator of +CIND.
                result(&mut out, &format!("+CIEV: 2,{}", u8::from(on)));
            }
        }
        out
    }
}

pub struct Links<'a> {
    pub rfcomm: OwnedFd,
    pub open_sco: Box<dyn FnMut() -> Result<(OwnedFd, usize), String> + Send + 'a>,
    pub stop: &'a AtomicBool,
}

/// The SCO link while it is up.
struct Voice {
    link: OwnedFd,
    packet: usize,
    up: Up,
    down: Down,
    /// 8 kHz samples waiting to be sent.
    queue: VecDeque<i16>,
    /// When something last came in, and when we last sent without it.
    heard: Instant,
    sent: Instant,
}

impl Voice {
    /// Send `bytes` of what the programs are playing.
    fn send(&mut self, hub: &Hub, bytes: usize) -> Result<(), String> {
        let samples = bytes / 2;
        while self.queue.len() < samples {
            let mut piece = [0i16; 960];
            hub.mix(&mut piece);
            let queue = &mut self.queue;
            self.down.push(&piece, |s| queue.push_back(s));
        }
        let out: Vec<u8> = self.queue.drain(..samples).flat_map(i16::to_le_bytes).collect();
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::send(self.link.as_raw_fd(), out.as_ptr().cast(), out.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::WouldBlock {
                return Err(format!("voice link: {}", e));
            }
        }
        Ok(())
    }

    /// Carry what is there, both ways.
    fn run(&mut self, hub: &Hub) -> Result<(), String> {
        let fd = self.link.as_raw_fd();
        for _ in 0..64 {
            if !l2cap::wait(fd, false, Some(Duration::ZERO)) {
                break;
            }
            let data = l2cap::receive(fd, Some(Duration::ZERO))?;
            if data.is_empty() {
                return Err("the headset closed the voice link".into());
            }
            self.heard = Instant::now();
            let mut samples = Vec::with_capacity(data.len() * 6);
            for b in data.as_chunks::<2>().0 {
                self.up.push(i16::from_le_bytes(*b), &mut samples);
            }
            hub.capture(&samples);
            // As much as came in, no larger than a packet: that is the pace of the link.
            self.send(hub, data.len().min(self.packet) & !1)?;
        }
        if self.heard.elapsed() > DEAF {
            return Err("no sound arrives over the voice link".into());
        }
        // Until the first samples arrive, keep the link fed by the clock.
        if self.heard.elapsed() > Duration::from_millis(100) {
            let pace = Duration::from_micros(self.packet as u64 / 2 * 125);
            if self.sent.elapsed() >= pace {
                self.sent = Instant::now();
                self.send(hub, self.packet)?;
            }
        }
        Ok(())
    }
}

/// Packets the AG can always say; a headset that reads nothing ends the connection.
fn say(fd: RawFd, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Ok(());
    }
    // SAFETY: the buffer is valid for its length.
    let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if n != data.len() as isize {
        return Err("the headset does not take our answers".into());
    }
    Ok(())
}

/// Serve one headset until its channel closes or `stop` is set.
pub fn run(mut links: Links, name: &str, hub: &Hub) -> Result<(), String> {
    let mut gateway = Gateway::default();
    let mut announced = false;
    let result = serve(&mut links, name, hub, &mut gateway, &mut announced);
    if announced {
        hub.set_headset(false);
        hub.set_call(false);
    }
    result
}

fn serve(links: &mut Links, name: &str, hub: &Hub, gateway: &mut Gateway, announced: &mut bool) -> Result<(), String> {
    let fd = links.rfcomm.as_raw_fd();
    let mut voice: Option<Voice> = None;
    // Since when a recording asks for sound, and since when none does.
    let (mut asked, mut unused): (Option<Instant>, Option<Instant>) = (None, None);
    let mut failed: Option<Instant> = None;
    let opened = Instant::now();
    while !links.stop.load(Ordering::Relaxed) {
        // With the voice link up its packets set the pace, a few milliseconds apart.
        let wait = Duration::from_millis(if voice.is_some() { 1 } else { 50 });
        if l2cap::wait(fd, false, Some(wait)) {
            let data = l2cap::receive(fd, Some(Duration::ZERO))?;
            if data.is_empty() {
                return Err("the headset closed the channel".into());
            }
            say(fd, &gateway.feed(&data))?;
        }
        if gateway.ready && !*announced {
            log(&format!("{}: microphone ready", name));
            hub.set_headset(true);
            *announced = true;
        }
        if !gateway.ready && opened.elapsed() > Duration::from_secs(20) {
            return Err("the headset did not finish its greeting".into());
        }
        if failed.is_some_and(|t| t.elapsed() >= AGAIN) {
            failed = None;
            hub.set_headset(true);
        }
        if !*announced || failed.is_some() {
            continue;
        }
        let wanted = hub.recording();
        let mut broken = None;
        match &mut voice {
            None if wanted => {
                let since = *asked.get_or_insert_with(Instant::now);
                hub.set_call(true);
                if since.elapsed() >= SETTLE {
                    say(fd, &gateway.call(true))?;
                    match (links.open_sco)() {
                        Ok((link, packet)) => {
                            let packet = packet.clamp(2, 960) & !1;
                            log(&format!("{}: microphone on ({} byte voice packets)", name, packet));
                            let now = Instant::now();
                            voice = Some(Voice { link, packet, up: Up::new(), down: Down::new(), queue: VecDeque::new(), heard: now, sent: now });
                            unused = None;
                        }
                        Err(e) => broken = Some(format!("voice link: {}", e)),
                    }
                }
            }
            None => {
                if asked.take().is_some() {
                    hub.set_call(false);
                }
            }
            Some(v) => {
                if wanted {
                    unused = None;
                } else if unused.get_or_insert_with(Instant::now).elapsed() >= HANG {
                    voice = None;
                    asked = None;
                    say(fd, &gateway.call(false))?;
                    hub.set_call(false);
                    log(&format!("{}: microphone off", name));
                    continue;
                }
                if let Err(e) = v.run(hub) {
                    broken = Some(e);
                }
            }
        }
        if let Some(why) = broken {
            log(&format!("{}: {}; recording from the sound card for now", name, why));
            voice = None;
            asked = None;
            failed = Some(Instant::now());
            say(fd, &gateway.call(false))?;
            // The recorders are let go and move to the card.
            hub.set_headset(false);
            hub.set_call(false);
        }
    }
    Ok(())
}

/// What a headset does, for the tests and `bt audio-test`: greet, then answer a voice
/// link with a 1 kHz tone from its "microphone" and write what it is sent to `record`.
pub fn fake_headset(rfcomm: OwnedFd, links: std::sync::mpsc::Receiver<OwnedFd>, record: &mut impl std::io::Write, stop: &AtomicBool) {
    let fd = rfcomm.as_raw_fd();
    let _ = l2cap::send(fd, b"AT+BRSF=127\rAT+CIND=?\rAT+CIND?\rAT+CMER=3,0,0,1\r");
    let mut link: Option<OwnedFd> = None;
    let mut sample = 0u32;
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if let Ok(new) = links.try_recv() {
            (link, next) = (Some(new), Instant::now());
        }
        while l2cap::wait(fd, false, Some(Duration::ZERO)) {
            if !l2cap::receive(fd, Some(Duration::ZERO)).is_ok_and(|d| !d.is_empty()) {
                return;
            }
        }
        if let Some(l) = &link {
            let mut gone = false;
            // 24 samples every 3 ms, as an adapter delivers them.
            while next <= Instant::now() && !gone {
                let packet: Vec<u8> = (0..24).flat_map(|i| (((((sample + i) % 8) as f32 * std::f32::consts::TAU / 8.0).sin() * 8000.0) as i16).to_le_bytes()).collect();
                sample += 24;
                next += Duration::from_millis(3);
                gone = l2cap::send(l.as_raw_fd(), &packet).is_err();
            }
            while l2cap::wait(l.as_raw_fd(), false, Some(Duration::ZERO)) && !gone {
                match l2cap::receive(l.as_raw_fd(), Some(Duration::ZERO)) {
                    Ok(data) if !data.is_empty() => {
                        let _ = record.write_all(&data);
                    }
                    _ => gone = true,
                }
            }
            if gone {
                link = None;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2dp::socket_pair;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    fn text(b: Vec<u8>) -> String {
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn the_greeting_of_a_headset() {
        let mut g = Gateway::default();
        // As earbuds send it (the commands of a PipeWire/Android exchange), in pieces.
        assert_eq!(text(g.feed(b"AT+BRSF=639\r")), "\r\n+BRSF: 0\r\n\r\nOK\r\n");
        assert_eq!(text(g.feed(b"AT+BAC=1,2\r")), "\r\nOK\r\n");
        assert!(g.feed(b"AT+CIND").is_empty());
        assert!(text(g.feed(b"=?\r")).starts_with("\r\n+CIND: (\"service\",(0,1)),(\"call\",(0,1)),"));
        assert_eq!(text(g.feed(b"AT+CIND?\r\n")), "\r\n+CIND: 1,0,0,0,5,0,5\r\n\r\nOK\r\n");
        assert!(!g.ready && g.call(true).is_empty());
        g.call(false);
        assert_eq!(text(g.feed(b"AT+CMER=3,0,0,1\r")), "\r\nOK\r\n");
        assert!(g.ready);
        assert_eq!(text(g.call(true)), "\r\n+CIEV: 2,1\r\n");
        assert!(g.call(true).is_empty());
        assert!(text(g.feed(b"AT+CIND?\r")).contains("+CIND: 1,1,0"));
        assert_eq!(text(g.feed(b"AT+VGS=10\rAT+VGM=12\rAT+NREC=0\rat+chup\r")), "\r\nOK\r\n".repeat(4));
        assert_eq!(text(g.feed(b"AT+XAPL=05AC-1702-0100,10\rAT+BLDN\rATD123;\r")), "\r\nERROR\r\n".repeat(3));
    }

    #[test]
    fn hostile_commands() {
        let mut g = Gateway::default();
        assert!(g.feed(&[b'A'; 100_000]).is_empty());
        assert!(g.line.len() <= LONGEST);
        assert_eq!(text(g.feed(b"\r")), "\r\nERROR\r\n");
        assert_eq!(text(g.feed(b"\xff\xfe=\x00\r")), "\r\nERROR\r\n");
        assert_eq!(text(g.feed(b"AT+CMER\r=\rAT+BRSF\r")), "\r\nERROR\r\n".repeat(3));
        assert!(g.feed(b"\r\r\n\r").is_empty() && !g.ready);
        let mut state = 1u32;
        for _ in 0..2000 {
            let junk: Vec<u8> = (0..64).map(|_| { state = state.wrapping_mul(48271) % 0x7fff_ffff; if state % 7 == 0 { b'\r' } else { (state >> 8) as u8 } }).collect();
            g.feed(&junk);
        }
    }

    /// Greeting, a recording, the sound both ways, and back.
    #[test]
    fn microphone_only_while_something_records() {
        let hub = Hub::new(100, None);
        let path = std::env::temp_dir().join(format!("hfp-{}", std::process::id()));
        let path = path.to_str().unwrap();
        hub.listen(path).unwrap();
        hub.set_route(Some("test"));
        let (ours, theirs) = UnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let sink_stop = AtomicBool::new(false);
        let (links_tx, links_rx) = mpsc::channel();
        let mut sent = Vec::new();
        thread::scope(|scope| {
            scope.spawn(|| fake_headset(theirs.into(), links_rx, &mut sent, &sink_stop));
            let links = Links {
                rfcomm: ours.into(),
                open_sco: Box::new(move || {
                    let (a, b) = socket_pair()?;
                    links_tx.send(b).map_err(|e| e.to_string())?;
                    Ok((a, 48))
                }),
                stop: &stop,
            };
            let session = scope.spawn(|| run(links, "test", &hub));
            thread::sleep(Duration::from_millis(300));
            assert!(!hub.in_call(), "no recording, no call");
            // A program plays while another records.
            let mut player = UnixStream::connect(path).unwrap();
            player.write_all(b"play\n").unwrap();
            let mut ok = [0u8; 3];
            player.read_exact(&mut ok).unwrap();
            let mut recorder = UnixStream::connect(path).unwrap();
            recorder.write_all(b"record\n").unwrap();
            recorder.read_exact(&mut ok).unwrap();
            assert_eq!(&ok, b"ok\n");
            let playing = scope.spawn(move || {
                let tone: Vec<u8> = (0..48000).flat_map(|i| { let s = (((i / 2) as f32 * std::f32::consts::TAU / 96.0).sin() * 8000.0) as i16; s.to_le_bytes() }).collect();
                let _ = player.write_all(&tone);
                player
            });
            let mut heard = vec![0u8; 192_000 / 2];
            recorder.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            recorder.read_exact(&mut heard).expect("microphone samples");
            assert!(hub.in_call());
            // 1 kHz at 48 kHz stereo, from the second quarter on.
            let left: Vec<i16> = heard.as_chunks::<4>().0.iter().skip(6000).map(|f| i16::from_le_bytes([f[0], f[1]])).collect();
            let crossings = left.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
            let hz = crossings * 24000 / left.len();
            assert!((950..1050).contains(&hz) && left.iter().any(|s| *s > 6000), "{} Hz", hz);
            drop(playing.join().unwrap());
            drop(recorder);
            thread::sleep(HANG + Duration::from_millis(500));
            assert!(!hub.in_call(), "the call ends with the recording");
            stop.store(true, Ordering::Relaxed);
            assert_eq!(session.join().unwrap(), Ok(()));
            sink_stop.store(true, Ordering::Relaxed);
        });
        // What was played arrived in the headset, at 8 kHz: 500 Hz.
        let samples: Vec<i16> = sent.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        let loud: Vec<i16> = samples.iter().copied().skip_while(|s| s.unsigned_abs() < 4000).take(2000).collect();
        assert_eq!(loud.len(), 2000, "{} samples sent", samples.len());
        let hz = loud.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count() * 4000 / loud.len();
        assert!((470..530).contains(&hz), "{} Hz", hz);
        let _ = std::fs::remove_file(path);
    }

    /// A voice link that cannot be made leaves recording to the sound card.
    #[test]
    fn no_voice_link() {
        let hub = Hub::new(100, None);
        let path = std::env::temp_dir().join(format!("hfp-no-{}", std::process::id()));
        let path = path.to_str().unwrap();
        hub.listen(path).unwrap();
        hub.set_route(Some("test"));
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let links = Links { rfcomm: ours.into(), open_sco: Box::new(|| Err("refused".into())), stop: &stop };
            let session = scope.spawn(|| run(links, "test", &hub));
            theirs.write_all(b"AT+CMER=3,0,0,1\r").unwrap();
            thread::sleep(Duration::from_millis(300));
            let mut recorder = UnixStream::connect(path).unwrap();
            recorder.write_all(b"record\n").unwrap();
            let mut answer = Vec::new();
            recorder.read_to_end(&mut answer).unwrap();
            assert_eq!(answer, b"ok\n", "accepted, then let go");
            assert!(!hub.in_call());
            drop(theirs);
            assert!(session.join().unwrap().is_err());
        });
        let _ = std::fs::remove_file(path);
    }
}
