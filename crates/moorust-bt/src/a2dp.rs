//! One audio connection to earbuds or a speaker: set the stream up over AVDTP (as the
//! side that asks, or answering when the device drives), then encode what the hub mixes
//! and send it at the pace of the sound itself. Works on any two packet sockets, so the
//! tests (and `bt audio-test`) run it against a sink of their own.

use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::avdtp::{self, Message, SbcCaps};
use crate::hub::Hub;
use crate::l2cap;
use crate::log;
use crate::sbc::{Config, Encoder, RATE};

/// Our only stream endpoint.
const OUR_SEID: u8 = 1;
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// Stop the stream after this much silence.
const IDLE: Duration = Duration::from_secs(3);
/// Sent ahead of time, to fill the device's buffer a little.
const AHEAD: Duration = Duration::from_millis(40);
/// Further behind than this, start counting afresh instead of sending in a burst.
const LATE: Duration = Duration::from_millis(200);
/// L2CAP's default packet size, when the socket does not say.
const DEFAULT_MTU: usize = 672;
const RTP_HEADER: usize = 12;

#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The device takes no stereo audio from us.
    NotAudio(String),
    Link(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Failure::NotAudio(s) | Failure::Link(s) => f.write_str(s),
        }
    }
}

fn link(e: impl Into<String>) -> Failure {
    Failure::Link(e.into())
}

pub struct Links<'a> {
    pub signalling: OwnedFd,
    /// Opens the media channel, when we drive.
    pub open_media: Box<dyn FnMut() -> Result<OwnedFd, String> + Send + 'a>,
    /// Further channels the device opened to us: the media channel, when it drives.
    pub incoming: Receiver<OwnedFd>,
    /// How long to let the device drive before we do (after it connected to us).
    pub patience: Duration,
    /// Set to end the session.
    pub stop: &'a AtomicBool,
}

struct Session<'a> {
    links: Links<'a>,
    hub: &'a Hub,
    name: &'a str,
    label: u8,
    /// The device's endpoint, once the stream is configured.
    remote: Option<u8>,
    config: Option<Config>,
    open: bool,
    media: Option<OwnedFd>,
    streaming: bool,
    /// The device stopped the stream (earbud taken out): wait for it, or a new sound.
    held: bool,
    /// The device started the stream: it expects sound (or silence) from now on.
    started: bool,
    closed: bool,
}

fn readable(fd: RawFd, wait: Duration) -> bool {
    l2cap::wait(fd, false, Some(wait))
}

/// The largest packet the other side takes on this channel.
fn mtu(fd: RawFd) -> usize {
    // struct l2cap_options: omtu, imtu, flush_to (u16), mode, fcs, max_tx (u8), txwin.
    let mut options = [0u16; 6];
    let mut len = 12u32;
    // SAFETY: SOL_L2CAP/L2CAP_OPTIONS writes at most `len` bytes.
    let r = unsafe { libc::getsockopt(fd, 6, 1, options.as_mut_ptr().cast(), &mut len) };
    if r == 0 && options[0] >= 48 {
        options[0] as usize
    } else {
        DEFAULT_MTU
    }
}

impl Session<'_> {
    fn send(&self, data: &[u8]) -> Result<(), Failure> {
        l2cap::send(self.links.signalling.as_raw_fd(), data).map_err(link)
    }

    fn receive(&self) -> Result<Vec<u8>, Failure> {
        let data = l2cap::receive(self.links.signalling.as_raw_fd(), Some(Duration::ZERO)).map_err(link)?;
        if data.is_empty() {
            return Err(link("the device closed the connection"));
        }
        Ok(data)
    }

    /// Send a command and wait for its answer, answering the device's commands meanwhile.
    fn request(&mut self, signal: u8, data: &[u8]) -> Result<(u8, Vec<u8>), Failure> {
        self.label = (self.label + 1) & 0x0f;
        self.send(&avdtp::message(self.label, avdtp::COMMAND, signal, data))?;
        let end = Instant::now() + ANSWER_WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || self.links.stop.load(Ordering::Relaxed) {
                return Err(link("no answer from the device"));
            }
            if !readable(self.links.signalling.as_raw_fd(), left.min(Duration::from_millis(100))) {
                continue;
            }
            let packet = self.receive()?;
            let Some(m) = avdtp::parse(&packet) else { continue };
            if m.kind == avdtp::COMMAND {
                self.command(&m)?;
                if self.closed {
                    return Err(link("the device closed the stream"));
                }
            } else if m.label == self.label && (m.signal == signal || m.kind == avdtp::GENERAL_REJECT) {
                return Ok((m.kind, m.data.to_vec()));
            }
        }
    }

    /// Answer a command from the device.
    fn command(&mut self, m: &Message) -> Result<(), Failure> {
        let ours = m.data.first().map(|b| b >> 2) == Some(OUR_SEID);
        let accept = |data: &[u8]| (avdtp::ACCEPT, data.to_vec());
        let reject = |data: &[u8]| (avdtp::REJECT, data.to_vec());
        let seid = m.data.first().copied().unwrap_or(0);
        let (kind, data) = match m.signal {
            avdtp::DISCOVER => accept(&[OUR_SEID << 2 | if self.remote.is_some() { 2 } else { 0 }, 0x00]),
            avdtp::GET_CAPABILITIES | avdtp::GET_ALL_CAPABILITIES if ours => accept(&avdtp::capability_list(avdtp::OURS)),
            avdtp::GET_CAPABILITIES | avdtp::GET_ALL_CAPABILITIES => reject(&[avdtp::ERR_BAD_ACP_SEID]),
            avdtp::SET_CONFIGURATION => {
                // Our endpoint, theirs, then the capabilities chosen.
                let chosen = m.data.get(2..).and_then(avdtp::sbc_capability).and_then(avdtp::accept);
                match (ours && self.remote.is_none(), chosen, m.data.get(1)) {
                    (true, Some(config), Some(their)) => {
                        // A channel left over from before is not the media channel.
                        while self.links.incoming.try_recv().is_ok() {}
                        (self.remote, self.config) = (Some(their >> 2), Some(config));
                        accept(&[])
                    }
                    (false, _, _) => reject(&[0, avdtp::ERR_BAD_STATE]),
                    _ => reject(&[7, avdtp::ERR_UNSUPPORTED_CONFIGURATION]),
                }
            }
            avdtp::GET_CONFIGURATION => match self.config {
                Some(c) if ours => {
                    let caps = SbcCaps { bits: [0x10 | (0x08 >> c.mode as u8), (0x10 << ((16 - c.blocks) / 4)) | 0x04 | if c.snr { 2 } else { 1 }], min_bitpool: c.bitpool, max_bitpool: c.bitpool };
                    accept(&avdtp::capability_list(caps))
                }
                _ => reject(&[avdtp::ERR_BAD_STATE]),
            },
            avdtp::OPEN if ours && self.remote.is_some() && !self.open => {
                self.open = true;
                accept(&[])
            }
            avdtp::OPEN => reject(&[avdtp::ERR_BAD_STATE]),
            // The voice link has the sound; the stream stays suspended.
            avdtp::START if ours && self.open && !self.hub.in_call() => {
                (self.held, self.started) = (false, true);
                accept(&[])
            }
            avdtp::SUSPEND if ours && self.open => {
                (self.streaming, self.held) = (false, true);
                accept(&[])
            }
            avdtp::START | avdtp::SUSPEND => reject(&[seid, avdtp::ERR_BAD_STATE]),
            avdtp::CLOSE if ours && self.open => {
                self.closed = true;
                accept(&[])
            }
            avdtp::CLOSE => reject(&[avdtp::ERR_BAD_STATE]),
            avdtp::ABORT => {
                self.closed |= ours && self.remote.is_some();
                accept(&[])
            }
            avdtp::DELAY_REPORT => accept(&[]),
            _ => (avdtp::GENERAL_REJECT, Vec::new()),
        };
        self.send(&avdtp::message(m.label, kind, m.signal, &data))
    }

    /// Handle what has arrived on the signalling channel.
    fn pending(&mut self, wait: Duration) -> Result<bool, Failure> {
        if !readable(self.links.signalling.as_raw_fd(), wait) {
            return Ok(false);
        }
        let packet = self.receive()?;
        if let Some(m) = avdtp::parse(&packet) {
            if m.kind == avdtp::COMMAND {
                self.command(&m)?;
            }
        }
        Ok(true)
    }

    fn ready(&self) -> bool {
        self.open && self.media.is_some() && self.config.is_some()
    }

    /// Ask the device what it takes and set the stream up.
    fn drive(&mut self) -> Result<(), Failure> {
        let (kind, data) = self.request(avdtp::DISCOVER, &[])?;
        if kind != avdtp::ACCEPT {
            return Err(link("the device refused to list its streams"));
        }
        let mut found = None;
        for e in avdtp::endpoints(&data).into_iter().filter(|e| e.audio && e.sink && !e.in_use) {
            let (kind, caps) = self.request(avdtp::GET_CAPABILITIES, &[e.seid << 2])?;
            if kind != avdtp::ACCEPT {
                continue;
            }
            if let Some(choice) = avdtp::sbc_capability(&caps).and_then(avdtp::choose) {
                found = Some((e.seid, choice));
                break;
            }
        }
        // The device may have configured the stream while we were asking.
        if self.remote.is_some() {
            return Ok(());
        }
        let Some((seid, (config, chosen))) = found else {
            return Err(Failure::NotAudio("this device offers no stereo audio we can send".into()));
        };
        let mut set = vec![seid << 2, OUR_SEID << 2];
        set.extend(avdtp::capability_list(chosen));
        let (kind, _) = self.request(avdtp::SET_CONFIGURATION, &set)?;
        if kind != avdtp::ACCEPT {
            return Err(link("the device refused the audio settings"));
        }
        (self.remote, self.config) = (Some(seid), Some(config));
        let (kind, _) = self.request(avdtp::OPEN, &[seid << 2])?;
        if kind != avdtp::ACCEPT {
            return Err(link("the device refused to open the stream"));
        }
        self.open = true;
        self.media = Some((self.links.open_media)().map_err(|e| link(format!("media channel: {}", e)))?);
        Ok(())
    }

    fn set_up(&mut self) -> Result<(), Failure> {
        // Let the device lead for as long as it keeps talking.
        let mut quiet = Instant::now();
        let end = Instant::now() + Duration::from_secs(20);
        while !self.ready() {
            if self.closed || self.links.stop.load(Ordering::Relaxed) || Instant::now() > end {
                return Err(link("the audio stream was not set up"));
            }
            if let Ok(fd) = self.links.incoming.try_recv() {
                if self.open && self.media.is_none() {
                    self.media = Some(fd);
                }
                continue;
            }
            if self.pending(Duration::from_millis(50))? {
                quiet = Instant::now();
            } else if self.remote.is_none() && quiet.elapsed() >= self.links.patience {
                self.drive()?;
                quiet = Instant::now();
            }
        }
        Ok(())
    }

    fn stream(&mut self) -> Result<(), Failure> {
        let (Some(config), Some(media), Some(remote)) = (self.config, self.media.as_ref().map(|m| m.as_raw_fd()), self.remote) else {
            return Err(link("no stream"));
        };
        let size = mtu(media);
        let mut config = config;
        // A device with very small packets gets a lower quality that fits.
        while config.frame_len() + RTP_HEADER + 1 > size && config.bitpool > 2 {
            config.bitpool -= 1;
        }
        let per_packet = ((size.saturating_sub(RTP_HEADER + 1)) / config.frame_len()).clamp(1, 15);
        // Little room in the socket: when the radio falls behind, drop rather than lag.
        let room: libc::c_int = (size * 8) as libc::c_int;
        // SAFETY: SO_SNDBUF takes an int.
        unsafe { libc::setsockopt(media, libc::SOL_SOCKET, libc::SO_SNDBUF, (&room as *const libc::c_int).cast(), 4) };
        log(&format!("{}: sound goes here (SBC {:?} {} blocks, bitpool {}, {} frames in {} bytes)", self.name, config.mode, config.blocks, config.bitpool, per_packet, size));

        let mut encoder = Encoder::new(config);
        let samples = config.samples();
        let mut pcm = vec![0i16; samples * per_packet * 2];
        let mut packet = Vec::with_capacity(size);
        let (mut sequence, mut timestamp) = (0u16, 0u32);
        let (mut origin, mut sent, mut heard) = (Instant::now(), 0u64, Instant::now());
        let mut arrivals = self.hub.arrivals();
        let mut dropped = 0u64;
        loop {
            if self.closed || self.links.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if self.hub.arrivals() != arrivals {
                arrivals = self.hub.arrivals();
                self.held = false;
            }
            let wait = if self.streaming { (origin + Duration::from_nanos(sent * 1_000_000_000 / RATE as u64)).saturating_duration_since(Instant::now()) } else { Duration::from_millis(30) };
            // poll counts in milliseconds; sleep out the rest of the last one.
            if wait >= Duration::from_millis(2) {
                self.pending(wait - Duration::from_millis(1))?;
            } else {
                std::thread::sleep(wait);
                self.pending(Duration::ZERO)?;
            }
            while self.links.incoming.try_recv().is_ok() {}
            // While the microphone is in use the sound goes over the voice link.
            if self.hub.in_call() {
                if std::mem::take(&mut self.streaming) {
                    let (kind, _) = self.request(avdtp::SUSPEND, &[remote << 2])?;
                    if kind != avdtp::ACCEPT {
                        log(&format!("{}: suspend refused", self.name));
                    }
                }
                (self.held, self.started) = (false, false);
                self.pending(Duration::from_millis(20))?;
                continue;
            }
            if std::mem::take(&mut self.started) && !self.streaming {
                self.streaming = true;
                let now = Instant::now();
                (origin, sent, heard) = (now, 0, now);
            }
            if !self.streaming {
                // Looked at even while held: this also lets go of programs that left.
                if self.hub.has_audio() && !self.held {
                    let (kind, _) = self.request(avdtp::START, &[remote << 2])?;
                    if kind != avdtp::ACCEPT {
                        log(&format!("{}: start refused", self.name));
                        self.held = true;
                        continue;
                    }
                    self.streaming = true;
                    let now = Instant::now();
                    (origin, sent, heard) = (now.checked_sub(AHEAD).unwrap_or(now), 0, now);
                }
                continue;
            }
            let due = origin + Duration::from_nanos(sent * 1_000_000_000 / RATE as u64);
            let now = Instant::now();
            if now < due {
                continue;
            }
            if now - due > LATE {
                (origin, sent) = (now, 0);
            }
            if self.hub.mix(&mut pcm) {
                heard = now;
            } else if now - heard > IDLE {
                let (kind, _) = self.request(avdtp::SUSPEND, &[remote << 2])?;
                if kind != avdtp::ACCEPT {
                    log(&format!("{}: suspend refused", self.name));
                }
                self.streaming = false;
                continue;
            }
            packet.clear();
            // RTP: version 2, dynamic payload type 96; then SBC's count of frames.
            packet.extend([0x80, 96]);
            packet.extend(sequence.to_be_bytes());
            packet.extend(timestamp.to_be_bytes());
            packet.extend(1u32.to_be_bytes());
            packet.push(per_packet as u8);
            for chunk in pcm.chunks_exact(samples * 2) {
                encoder.encode(chunk, &mut packet);
            }
            sequence = sequence.wrapping_add(1);
            timestamp = timestamp.wrapping_add((samples * per_packet) as u32);
            sent += (samples * per_packet) as u64;
            // SAFETY: the buffer is valid for its length.
            let n = unsafe { libc::send(media, packet.as_ptr().cast(), packet.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(link(format!("media channel: {}", e)));
                }
                dropped += 1;
                if dropped.is_power_of_two() {
                    log(&format!("{}: the radio is behind, {} packets dropped so far", self.name, dropped));
                }
            }
        }
    }
}

/// Run one connection until it ends. `ready` is told once sound can be heard; from then
/// until the end the hub routes programs here.
pub fn run(links: Links, name: &str, hub: &Hub, ready: impl FnOnce()) -> Result<(), Failure> {
    let mut s = Session { links, hub, name, label: 0, remote: None, config: None, open: false, media: None, streaming: false, held: false, started: false, closed: false };
    s.set_up()?;
    hub.set_route(Some(name));
    ready();
    let result = s.stream();
    hub.set_route(None);
    result
}

/// What the earbuds do, for the tests and `bt audio-test`: answer the setup and write
/// the SBC frames that arrive to `record`.
pub fn fake_sink(signalling: OwnedFd, media: OwnedFd, record: &mut impl Write, stop: &AtomicBool) {
    let caps = SbcCaps { bits: [0x3F, 0xFF], min_bitpool: 2, max_bitpool: 53 };
    while !stop.load(Ordering::Relaxed) {
        if readable(signalling.as_raw_fd(), Duration::from_millis(5)) {
            let Ok(packet) = l2cap::receive(signalling.as_raw_fd(), Some(Duration::ZERO)) else { return };
            if packet.is_empty() {
                return;
            }
            let Some(m) = avdtp::parse(&packet) else { continue };
            if m.kind != avdtp::COMMAND {
                continue;
            }
            let data = match m.signal {
                avdtp::DISCOVER => vec![1 << 2, 0x08],
                avdtp::GET_CAPABILITIES => avdtp::capability_list(caps),
                _ => Vec::new(),
            };
            let _ = l2cap::send(signalling.as_raw_fd(), &avdtp::message(m.label, avdtp::ACCEPT, m.signal, &data));
        }
        while readable(media.as_raw_fd(), Duration::ZERO) {
            let Ok(packet) = l2cap::receive(media.as_raw_fd(), Some(Duration::ZERO)) else { return };
            let Some(frames) = packet.get(RTP_HEADER + 1..) else { return };
            let _ = record.write_all(frames);
        }
    }
}

/// A pair of connected packet sockets, standing in for an L2CAP channel.
pub fn socket_pair() -> Result<(OwnedFd, OwnedFd), String> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: socketpair writes two descriptors, owned right away.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: new descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    fn expect(fd: &OwnedFd) -> Vec<u8> {
        l2cap::receive(fd.as_raw_fd(), Some(Duration::from_secs(5))).expect("a message")
    }

    fn say(fd: &OwnedFd, data: &[u8]) {
        l2cap::send(fd.as_raw_fd(), data).unwrap();
    }

    fn play(path: &str) -> UnixStream {
        let mut s = UnixStream::connect(path).unwrap();
        s.write_all(b"play\n").unwrap();
        let mut ok = [0u8; 3];
        s.read_exact(&mut ok).unwrap();
        s
    }

    fn socket(name: &str) -> String {
        std::env::temp_dir().join(format!("a2dp-{}-{}", name, std::process::id())).to_str().unwrap().into()
    }

    #[test]
    fn sound_reaches_the_earbuds_at_its_own_pace() {
        let hub = Hub::new(100, None);
        let path = socket("pace");
        hub.listen(&path).unwrap();
        let ((sig, their_sig), (media, their_media)) = (socket_pair().unwrap(), socket_pair().unwrap());
        let stop = AtomicBool::new(false);
        let sink_stop = AtomicBool::new(false);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (_keep, incoming) = mpsc::channel::<OwnedFd>();
        let pcm = crate::sbc::tests::signal(RATE as usize);
        let mut record = Vec::new();
        std::thread::scope(|scope| {
            scope.spawn(|| fake_sink(their_sig, their_media, &mut record, &sink_stop));
            let mut media = Some(media);
            let links = Links { signalling: sig, open_media: Box::new(move || media.take().ok_or_else(|| "twice".into())), incoming, patience: Duration::ZERO, stop: &stop };
            let session = scope.spawn(|| run(links, "test", &hub, || ready_tx.send(()).unwrap()));
            ready_rx.recv_timeout(Duration::from_secs(5)).expect("ready");
            let mut client = play(&path);
            let started = Instant::now();
            let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
            client.write_all(&bytes).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let _ = client.read(&mut [0; 1]);
            // One second of sound takes about one second, less what the buffers hold.
            let took = started.elapsed();
            assert!(took > Duration::from_millis(700) && took < Duration::from_millis(1600), "{:?}", took);
            std::thread::sleep(Duration::from_millis(100));
            stop.store(true, Ordering::Relaxed);
            assert_eq!(session.join().unwrap(), Ok(()));
            sink_stop.store(true, Ordering::Relaxed);
        });
        let decoded = crate::sbc::tests::decode(&record);
        assert!(decoded.len() >= pcm.len(), "{} of {}", decoded.len(), pcm.len());
        // The stream may begin with silent packets: find where the sound starts.
        let start = decoded.chunks(2).position(|c| c[0].unsigned_abs() > 1000).unwrap().saturating_sub(20) * 2;
        let got = crate::sbc::tests::snr(&pcm[..40000], &decoded[start..], 2);
        assert!(got > 20.0, "{:.1} dB", got);
        let _ = std::fs::remove_file(path);
    }

    /// The device starts and stops the stream too (an earbud put in or taken out).
    #[test]
    fn started_and_suspended_by_the_device() {
        let hub = Hub::new(100, None);
        let ((sig, buds), (media, buds_media)) = (socket_pair().unwrap(), socket_pair().unwrap());
        let stop = AtomicBool::new(false);
        let (channels, incoming) = mpsc::channel();
        std::thread::scope(|scope| {
            let links = Links { signalling: sig, open_media: Box::new(|| Err("we must not".into())), incoming, patience: Duration::from_secs(3), stop: &stop };
            let session = scope.spawn(|| run(links, "test", &hub, || {}));
            say(&buds, &[0x10, avdtp::SET_CONFIGURATION, 0x04, 0x04, 1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 53]);
            assert_eq!(expect(&buds), vec![0x12, 3]);
            say(&buds, &[0x20, avdtp::OPEN, 0x04]);
            assert_eq!(expect(&buds), vec![0x22, 6]);
            channels.send(media).unwrap();
            say(&buds, &[0x30, avdtp::START, 0x04]);
            assert_eq!(expect(&buds), vec![0x32, 7]);
            // Started with nothing to play: silence, in RTP packets.
            let packet = expect(&buds_media);
            assert_eq!((packet[0], packet[1], &packet[RTP_HEADER + 1..RTP_HEADER + 2]), (0x80, 96, &[0x9C][..]));
            assert_eq!(packet.len(), RTP_HEADER + 1 + packet[RTP_HEADER] as usize * 115);
            say(&buds, &[0x40, avdtp::SUSPEND, 0x04]);
            assert_eq!(expect(&buds), vec![0x42, 9]);
            while readable(buds_media.as_raw_fd(), Duration::from_millis(100)) {
                expect(&buds_media);
            }
            say(&buds, &[0x50, avdtp::ABORT, 0x04]);
            assert_eq!(expect(&buds), vec![0x52, 10]);
            assert_eq!(session.join().unwrap(), Ok(()));
        });
    }

    /// Earbuds that come back by themselves set the stream up themselves.
    #[test]
    fn the_device_drives() {
        let hub = Hub::new(100, None);
        let ((sig, buds), (media, buds_media)) = (socket_pair().unwrap(), socket_pair().unwrap());
        let stop = AtomicBool::new(false);
        let (channels, incoming) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let links = Links { signalling: sig, open_media: Box::new(|| Err("we must not".into())), incoming, patience: Duration::from_secs(3), stop: &stop };
            let session = scope.spawn(|| run(links, "test", &hub, || ready_tx.send(()).unwrap()));
            say(&buds, &[0x10, avdtp::DISCOVER]);
            assert_eq!(expect(&buds), vec![0x12, 1, 0x04, 0x00]);
            say(&buds, &[0x20, avdtp::GET_CAPABILITIES, 0x04]);
            assert_eq!(expect(&buds), vec![0x22, 2, 1, 0, 7, 6, 0, 0, 0x1F, 0xF7, 2, 53]);
            // Nonsense in between: no answer or a refusal, and no harm.
            say(&buds, &[0x30]);
            say(&buds, &[0x34, 0xff, 0xff]);
            say(&buds, &[0x30, 0x3f]);
            assert_eq!(expect(&buds), vec![0x31, 0x3f]);
            say(&buds, &[0x40, avdtp::SET_CONFIGURATION, 0x04]);
            assert_eq!(expect(&buds)[0] & 3, avdtp::REJECT);
            say(&buds, &[0x40, avdtp::OPEN, 0x04]);
            assert_eq!(expect(&buds)[0] & 3, avdtp::REJECT);
            say(&buds, &[0x50, avdtp::SET_CONFIGURATION, 0x04, 0x08, 1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 40]);
            assert_eq!(expect(&buds), vec![0x52, 3]);
            say(&buds, &[0x60, avdtp::GET_CONFIGURATION, 0x04]);
            assert_eq!(expect(&buds), vec![0x62, 4, 1, 0, 7, 6, 0, 0, 0x11, 0x15, 40, 40]);
            say(&buds, &[0x70, avdtp::OPEN, 0x04]);
            assert_eq!(expect(&buds), vec![0x72, 6]);
            channels.send(media).unwrap();
            ready_rx.recv_timeout(Duration::from_secs(5)).expect("ready");
            say(&buds, &[0x80, avdtp::CLOSE, 0x04]);
            assert_eq!(expect(&buds), vec![0x82, 8]);
            assert_eq!(session.join().unwrap(), Ok(()));
        });
        drop(buds_media);
    }

    #[test]
    fn not_a_speaker_and_a_dropped_link() {
        let hub = Hub::new(100, None);
        let stop = AtomicBool::new(false);
        let (_keep, incoming) = mpsc::channel::<OwnedFd>();
        let (sig, phone) = socket_pair().unwrap();
        std::thread::scope(|scope| {
            let links = Links { signalling: sig, open_media: Box::new(|| Err("no".into())), incoming, patience: Duration::ZERO, stop: &stop };
            let session = scope.spawn(|| run(links, "phone", &hub, || panic!("not ready")));
            let m = expect(&phone);
            // Only a source of its own.
            say(&phone, &[(m[0] & 0xf0) | 2, avdtp::DISCOVER, 0x04, 0x00]);
            assert!(matches!(session.join().unwrap(), Err(Failure::NotAudio(_))));
        });
        let (sig, gone) = socket_pair().unwrap();
        drop(gone);
        let (_keep, incoming) = mpsc::channel::<OwnedFd>();
        let links = Links { signalling: sig, open_media: Box::new(|| Err("no".into())), incoming, patience: Duration::ZERO, stop: &stop };
        assert!(matches!(run(links, "gone", &hub, || panic!("not ready")), Err(Failure::Link(_))));
    }
}
