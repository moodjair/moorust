//! The earbuds' touch controls: AVRCP over AVCTP. We are the "target" for what the
//! earbuds send (play, pause, next, previous, volume: PASS THROUGH commands, and their
//! questions about what is playing) and the "controller" of their volume, where they
//! offer that ("absolute volume"): then their taps change their own volume, they tell
//! us, and what the desktop sets is sent to them.
//!
//! Play and pause reach programs as the media keys of an input device made with uhid;
//! volume goes straight to the hub.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::hub::Hub;
use crate::l2cap;
use crate::log;
use crate::uhid;

/// The profile's number in AVCTP's header.
const PID: [u8; 2] = [0x11, 0x0E];
/// The Bluetooth SIG's company number, in front of AVRCP's own messages.
const SIG: [u8; 3] = [0x00, 0x19, 0x58];

// AV/C command types and answers.
const CONTROL: u8 = 0x0;
const STATUS: u8 = 0x1;
const NOTIFY: u8 = 0x3;
const NOT_IMPLEMENTED: u8 = 0x8;
const ACCEPTED: u8 = 0x9;
const REJECTED: u8 = 0xA;
const STABLE: u8 = 0xC;
const CHANGED: u8 = 0xD;
const INTERIM: u8 = 0xF;

const PANEL: u8 = 0x48;
const OP_VENDOR: u8 = 0x00;
const OP_UNIT_INFO: u8 = 0x30;
const OP_SUBUNIT_INFO: u8 = 0x31;
const OP_PASS_THROUGH: u8 = 0x7C;

const GET_CAPABILITIES: u8 = 0x10;
const GET_ELEMENT_ATTRIBUTES: u8 = 0x20;
const GET_PLAY_STATUS: u8 = 0x30;
const REGISTER_NOTIFICATION: u8 = 0x31;
const SET_ABSOLUTE_VOLUME: u8 = 0x50;

const EVENT_PLAYBACK: u8 = 0x01;
const EVENT_VOLUME: u8 = 0x0D;

const PLAYING: u8 = 1;
const PAUSED: u8 = 2;

/// One step of a volume tap, in percent.
const STEP: i32 = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Media {
    PlayPause,
    Next,
    Previous,
    Stop,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Key(Media),
    /// Louder or quieter, in percent.
    Step(i32),
    Mute,
    /// The earbuds' own volume, in percent.
    Volume(u8),
    /// The earbuds take their volume from us.
    Absolute,
}

fn percent(volume: u8) -> u8 {
    (((volume & 0x7f) as u32 * 100 + 63) / 127) as u8
}

fn steps(percent: u8) -> u8 {
    ((percent.min(100) as u32 * 127 + 50) / 100) as u8
}

/// The protocol's state on one channel.
#[derive(Default)]
pub struct Control {
    /// The label of the earbuds' question about playback, to answer when it changes.
    watching: Option<u8>,
    playing: bool,
    label: u8,
    /// The earbuds set their volume as we ask.
    absolute: bool,
}

/// An AVCTP packet in one piece: label, command or answer, profile, then AV/C.
fn packet(label: u8, answer: bool, ctype: u8, subunit: u8, opcode: u8, body: &[u8]) -> Vec<u8> {
    let mut p = vec![label << 4 | u8::from(answer) << 1, PID[0], PID[1], ctype, subunit, opcode];
    p.extend(body);
    p
}

fn vendor_body(pdu: u8, params: &[u8]) -> Vec<u8> {
    let mut b = SIG.to_vec();
    b.extend([pdu, 0]);
    b.extend((params.len() as u16).to_be_bytes());
    b.extend(params);
    b
}

impl Control {
    fn command(&mut self, ctype: u8, pdu: u8, params: &[u8]) -> Vec<u8> {
        self.label = (self.label + 1) & 0x0f;
        packet(self.label, false, ctype, PANEL, OP_VENDOR, &vendor_body(pdu, params))
    }

    /// Ask to be told the earbuds' volume; those that have none to tell say so.
    pub fn watch_volume(&mut self) -> Vec<u8> {
        self.command(NOTIFY, REGISTER_NOTIFICATION, &[EVENT_VOLUME, 0, 0, 0, 0])
    }

    /// The command that sets the earbuds' volume, if they take it.
    pub fn set_volume(&mut self, level: u8) -> Option<Vec<u8>> {
        self.absolute.then(|| self.command(CONTROL, SET_ABSOLUTE_VOLUME, &[steps(level)]))
    }

    /// Say that playing started or stopped, if the earbuds asked to be told.
    pub fn playing(&mut self, on: bool) -> Option<Vec<u8>> {
        if std::mem::replace(&mut self.playing, on) == on {
            return None;
        }
        let label = self.watching.take()?;
        let state = if on { PLAYING } else { PAUSED };
        Some(packet(label, true, CHANGED, PANEL, OP_VENDOR, &vendor_body(REGISTER_NOTIFICATION, &[EVENT_PLAYBACK, state])))
    }

    /// Take one packet from the earbuds: what to answer, and what to do.
    pub fn receive(&mut self, data: &[u8]) -> (Vec<Vec<u8>>, Vec<Action>) {
        let (mut out, mut actions) = (Vec::new(), Vec::new());
        // Only whole messages (packet type 0): none that we handle needs pieces.
        let [head, p1, p2, avc @ ..] = data else { return (out, actions) };
        if head & 0x0c != 0 {
            return (out, actions);
        }
        let (label, answer) = (head >> 4, head & 2 != 0);
        if [*p1, *p2] != PID {
            if !answer {
                // "No such profile here."
                out.push(vec![label << 4 | 3, *p1, *p2]);
            }
            return (out, actions);
        }
        let [ctype, subunit, opcode, body @ ..] = avc else { return (out, actions) };
        let ctype = ctype & 0x0f;
        if answer {
            if *opcode == OP_VENDOR {
                self.answered(ctype, body, &mut out, &mut actions);
            }
            return (out, actions);
        }
        let mut reply = |code: u8, body: &[u8]| out.push(packet(label, true, code, *subunit, *opcode, body));
        match *opcode {
            OP_PASS_THROUGH => match body {
                [op, ..] => {
                    // The high bit says "released": acted on when pressed.
                    let action = match op & 0x7f {
                        0x41 => Some(Action::Step(STEP)),
                        0x42 => Some(Action::Step(-STEP)),
                        0x43 => Some(Action::Mute),
                        // Play and pause both toggle: programs keep their own state, which
                        // need not be what the earbuds think it is.
                        0x44 | 0x46 => Some(Action::Key(Media::PlayPause)),
                        0x45 => Some(Action::Key(Media::Stop)),
                        0x4B => Some(Action::Key(Media::Next)),
                        0x4C => Some(Action::Key(Media::Previous)),
                        _ => None,
                    };
                    match action {
                        Some(a) => {
                            reply(ACCEPTED, body);
                            if op & 0x80 == 0 {
                                actions.push(a);
                            }
                        }
                        None => reply(NOT_IMPLEMENTED, body),
                    }
                }
                [] => reply(REJECTED, body),
            },
            OP_UNIT_INFO if ctype == STATUS => reply(STABLE, &[0x07, PANEL, 0xff, 0xff, 0xff]),
            OP_SUBUNIT_INFO if ctype == STATUS => reply(STABLE, &[0x07, PANEL, 0xff, 0xff, 0xff]),
            OP_VENDOR => match body {
                [a, b, c, pdu, kind, l1, l2, params @ ..] if [*a, *b, *c] == SIG && kind & 3 == 0 && params.len() == u16::from_be_bytes([*l1, *l2]) as usize => {
                    let answer = |p: &[u8]| vendor_body(*pdu, p);
                    match (*pdu, ctype, params) {
                        (GET_CAPABILITIES, STATUS, [2]) => reply(STABLE, &answer(&[2, 1, SIG[0], SIG[1], SIG[2]])),
                        (GET_CAPABILITIES, STATUS, [3]) => reply(STABLE, &answer(&[3, 1, EVENT_PLAYBACK])),
                        // No song length or position, only whether it plays.
                        (GET_PLAY_STATUS, STATUS, []) => {
                            let state = if self.playing { PLAYING } else { PAUSED };
                            reply(STABLE, &answer(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, state]));
                        }
                        (GET_ELEMENT_ATTRIBUTES, STATUS, _) => reply(STABLE, &answer(&[0])),
                        (REGISTER_NOTIFICATION, NOTIFY, [EVENT_PLAYBACK, ..]) => {
                            self.watching = Some(label);
                            let state = if self.playing { PLAYING } else { PAUSED };
                            reply(INTERIM, &answer(&[EVENT_PLAYBACK, state]));
                        }
                        // Error 0: we do not know that one.
                        _ => reply(REJECTED, &answer(&[0])),
                    }
                }
                _ => reply(NOT_IMPLEMENTED, body),
            },
            _ => reply(NOT_IMPLEMENTED, body),
        }
        (out, actions)
    }

    /// The earbuds' answers to our volume commands.
    fn answered(&mut self, ctype: u8, body: &[u8], out: &mut Vec<Vec<u8>>, actions: &mut Vec<Action>) {
        let [a, b, c, pdu, _, _, _, params @ ..] = body else { return };
        if [*a, *b, *c] != SIG || *pdu != REGISTER_NOTIFICATION {
            return;
        }
        let [EVENT_VOLUME, volume, ..] = params else { return };
        match ctype {
            INTERIM => {
                if !std::mem::replace(&mut self.absolute, true) {
                    actions.push(Action::Absolute);
                }
            }
            CHANGED if self.absolute => {
                actions.push(Action::Volume(percent(*volume)));
                // A notification is given once: ask for the next one.
                out.push(self.watch_volume());
            }
            _ => {}
        }
    }
}

/// A consumer control with four keys, one bit each: play/pause, next, previous, stop.
const KEYS: [u8; 29] = [
    0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, // Consumer page, consumer control
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, // four bits
    0x09, 0xCD, 0x09, 0xB5, 0x09, 0xB6, 0x09, 0xB7, 0x81, 0x02, // the keys
    0x95, 0x04, 0x81, 0x03, 0xC0, // padding
];

fn report(key: Media) -> u8 {
    match key {
        Media::PlayPause => 1,
        Media::Next => 2,
        Media::Previous => 4,
        Media::Stop => 8,
    }
}

/// The earbuds' buttons as an input device. Its own events (start, open) need no answer.
fn keyboard(name: &str) -> Result<uhid::Device, String> {
    uhid::Device::create(&uhid::Create { name, phys: "avrcp", uniq: "avrcp", descriptor: &KEYS, vendor: 0, product: 0, version: 0, country: 0 })
}

/// Serve one channel until it closes or `stop` is set. `press` gets the media keys.
pub fn serve(channel: OwnedFd, hub: &Hub, stop: &AtomicBool, press: &mut dyn FnMut(Media)) -> Result<(), String> {
    let fd = channel.as_raw_fd();
    let mut control = Control::default();
    let result = talk(fd, &mut control, hub, stop, press);
    // From now on the volume is ours again.
    hub.set_absolute(false);
    result
}

fn talk(fd: i32, control: &mut Control, hub: &Hub, stop: &AtomicBool, press: &mut dyn FnMut(Media)) -> Result<(), String> {
    l2cap::send(fd, &control.watch_volume())?;
    // What the earbuds were last told, or last told us.
    let mut level = hub.level();
    let mut second = Instant::now();
    let mut packets = 0;
    while !stop.load(Ordering::Relaxed) {
        // A device that floods us is not listened to for the rest of the second.
        if second.elapsed() >= Duration::from_secs(1) {
            (second, packets) = (Instant::now(), 0);
        }
        if packets >= 100 {
            std::thread::sleep(Duration::from_millis(100));
        } else if l2cap::wait(fd, false, Some(Duration::from_millis(200))) {
            packets += 1;
            let data = l2cap::receive(fd, Some(Duration::ZERO))?;
            if data.is_empty() {
                return Ok(());
            }
            let (answers, actions) = control.receive(&data);
            for a in answers {
                l2cap::send(fd, &a)?;
            }
            for action in actions {
                match action {
                    Action::Key(k) => press(k),
                    Action::Step(by) => hub.step_volume(by),
                    Action::Mute => hub.toggle_mute(),
                    Action::Volume(v) => {
                        hub.set_volume(v);
                        level = v;
                    }
                    Action::Absolute => {
                        log("the earbuds keep the volume themselves (absolute volume)");
                        hub.set_absolute(true);
                        // Tell them ours.
                        level = u8::MAX;
                    }
                }
            }
        }
        if let Some(p) = control.playing(hub.playing()) {
            l2cap::send(fd, &p)?;
        }
        let now = hub.level();
        if now != level {
            if let Some(p) = control.set_volume(now) {
                l2cap::send(fd, &p)?;
            }
            level = now;
        }
    }
    Ok(())
}

/// The session's keys as input events, a press and a release each.
pub fn run(channel: OwnedFd, name: &str, hub: &Hub, stop: &AtomicBool) -> Result<(), String> {
    let mut device = match keyboard(&format!("{} buttons", name)) {
        Ok(d) => Some(d),
        Err(e) => {
            log(&format!("{}: touch controls for play and pause are not available: {}", name, e));
            None
        }
    };
    serve(channel, hub, stop, &mut |key| {
        log(&format!("{}: button {:?}", name, key));
        if let Some(d) = &mut device {
            for bits in [report(key), 0] {
                if let Err(e) = d.send(&uhid::input2(&[bits])) {
                    log(&e);
                }
            }
        }
    })
}

/// Earbuds' buttons for `bt audio-test`: each word written to `taps` is one tap.
pub fn fake_buttons(channel: OwnedFd, taps: &str, stop: &AtomicBool) {
    let fd = channel.as_raw_fd();
    while !stop.load(Ordering::Relaxed) {
        while l2cap::wait(fd, false, Some(Duration::ZERO)) {
            if !l2cap::receive(fd, Some(Duration::ZERO)).is_ok_and(|d| !d.is_empty()) {
                return;
            }
        }
        if let Ok(word) = std::fs::read_to_string(taps) {
            let _ = std::fs::remove_file(taps);
            let op = match word.trim() {
                "play" => Some(0x44),
                "next" => Some(0x4B),
                "previous" => Some(0x4C),
                "up" => Some(0x41),
                "down" => Some(0x42),
                _ => None,
            };
            if let Some(op) = op {
                let _ = l2cap::send(fd, &[0x10, PID[0], PID[1], CONTROL, PANEL, OP_PASS_THROUGH, op, 0]);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2dp::socket_pair;
    use std::sync::mpsc;

    fn one(c: &mut Control, data: &[u8]) -> (Vec<u8>, Vec<Action>) {
        let (mut out, actions) = c.receive(data);
        assert!(out.len() <= 1);
        (out.pop().unwrap_or_default(), actions)
    }

    #[test]
    fn buttons() {
        let mut c = Control::default();
        // Play pressed and released, as an earbud's tap arrives.
        let (out, actions) = one(&mut c, &[0x10, 0x11, 0x0e, 0x00, 0x48, 0x7c, 0x44, 0x00]);
        assert_eq!(out, [0x12, 0x11, 0x0e, 0x09, 0x48, 0x7c, 0x44, 0x00]);
        assert_eq!(actions, [Action::Key(Media::PlayPause)]);
        assert_eq!(one(&mut c, &[0x20, 0x11, 0x0e, 0x00, 0x48, 0x7c, 0xc4, 0x00]).1, []);
        for (op, action) in [(0x46, Action::Key(Media::PlayPause)), (0x4b, Action::Key(Media::Next)), (0x4c, Action::Key(Media::Previous)), (0x41, Action::Step(7)), (0x42, Action::Step(-7)), (0x43, Action::Mute)] {
            assert_eq!(one(&mut c, &[0x30, 0x11, 0x0e, 0x00, 0x48, 0x7c, op, 0x00]).1, [action]);
        }
        let (out, actions) = one(&mut c, &[0x40, 0x11, 0x0e, 0x00, 0x48, 0x7c, 0x20, 0x00]);
        assert_eq!((out[3], actions.len()), (NOT_IMPLEMENTED, 0));
    }

    #[test]
    fn questions_about_playing() {
        let mut c = Control::default();
        let vendor = |label: u8, ctype: u8, pdu: u8, params: &[u8]| packet(label, false, ctype, PANEL, OP_VENDOR, &vendor_body(pdu, params));
        let (out, _) = one(&mut c, &vendor(1, STATUS, GET_CAPABILITIES, &[3]));
        assert_eq!(out, [0x12, 0x11, 0x0e, 0x0c, 0x48, 0x00, 0, 0x19, 0x58, 0x10, 0, 0, 3, 3, 1, 1]);
        let (out, _) = one(&mut c, &vendor(2, NOTIFY, REGISTER_NOTIFICATION, &[1, 0, 0, 0, 0]));
        assert_eq!(&out[3..], [0x0f, 0x48, 0x00, 0, 0x19, 0x58, 0x31, 0, 0, 2, 1, PAUSED]);
        assert!(c.playing(false).is_none());
        let changed = c.playing(true).unwrap();
        assert_eq!((changed[0], changed[3], changed[changed.len() - 1]), (0x22, CHANGED, PLAYING));
        // Told once, until asked again.
        assert!(c.playing(false).is_none());
        assert_eq!(one(&mut c, &vendor(3, STATUS, GET_PLAY_STATUS, &[])).0.last(), Some(&PAUSED));
        assert_eq!(one(&mut c, &vendor(4, STATUS, 0x77, &[])).0[3], REJECTED);
        // UNIT INFO, and a profile we do not have.
        assert_eq!(one(&mut c, &[0, 0x11, 0x0e, 0x01, 0xff, 0x30, 0xff, 0xff, 0xff, 0xff, 0xff]).0[3], STABLE);
        assert_eq!(one(&mut c, &[0x50, 0x12, 0x34]).0, [0x53, 0x12, 0x34]);
    }

    #[test]
    fn the_earbuds_volume() {
        let mut c = Control::default();
        assert!(c.set_volume(50).is_none());
        let ask = c.watch_volume();
        assert_eq!(&ask[3..], [NOTIFY, 0x48, 0, 0, 0x19, 0x58, 0x31, 0, 0, 5, 0x0d, 0, 0, 0, 0]);
        let told = |ctype, v| packet(1, true, ctype, PANEL, OP_VENDOR, &vendor_body(REGISTER_NOTIFICATION, &[EVENT_VOLUME, v]));
        assert_eq!(c.receive(&told(INTERIM, 64)).1, [Action::Absolute]);
        assert_eq!(c.set_volume(50).unwrap().last(), Some(&64));
        let (out, actions) = c.receive(&told(CHANGED, 127));
        assert_eq!((out.len(), actions), (1, vec![Action::Volume(100)]));
        assert_eq!((percent(0), percent(64), percent(255), steps(100), steps(200)), (0, 50, 100, 127, 127));
        // Earbuds that refuse keep software volume.
        let mut c = Control::default();
        assert!(c.receive(&told(NOT_IMPLEMENTED, 0)).1.is_empty() && c.set_volume(1).is_none());
    }

    #[test]
    fn hostile_packets() {
        let mut c = Control::default();
        let good = packet(1, false, NOTIFY, PANEL, OP_VENDOR, &vendor_body(REGISTER_NOTIFICATION, &[1, 0, 0, 0, 0]));
        for n in 0..good.len() {
            c.receive(&good[..n]);
            for v in [0, 1, 2, 0x0f, 0x7c, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[n] = v;
                c.receive(&bad);
            }
        }
        let mut state = 7u32;
        for _ in 0..5000 {
            let junk: Vec<u8> = (0..(state % 24)).map(|_| { state = state.wrapping_mul(48271) % 0x7fff_ffff; (state >> 8) as u8 }).collect();
            state = state.wrapping_mul(48271) % 0x7fff_ffff;
            let (out, _) = c.receive(&[&good[..6], &junk].concat());
            assert!(out.iter().all(|p| p.len() <= junk.len() + 32));
            c.receive(&junk);
        }
    }

    /// A whole channel against stand-in earbuds.
    #[test]
    fn a_session() {
        let hub = Hub::new(50, None);
        let (ours, buds) = socket_pair().unwrap();
        let stop = AtomicBool::new(false);
        let (keys_tx, keys) = mpsc::channel();
        std::thread::scope(|scope| {
            let session = scope.spawn(|| serve(ours, &hub, &stop, &mut |k| keys_tx.send(k).unwrap()));
            let next = || l2cap::receive(buds.as_raw_fd(), Some(Duration::from_secs(2))).unwrap();
            let say = |d: &[u8]| l2cap::send(buds.as_raw_fd(), d).unwrap();
            assert_eq!(next()[9], REGISTER_NOTIFICATION);
            say(&[0x10, 0x11, 0x0e, 0x00, 0x48, 0x7c, 0x4b, 0x00]);
            next();
            assert_eq!(keys.recv_timeout(Duration::from_secs(2)), Ok(Media::Next));
            say(&[0x20, 0x11, 0x0e, 0x00, 0x48, 0x7c, 0x41, 0x00]);
            next();
            say(&packet(1, true, INTERIM, PANEL, OP_VENDOR, &vendor_body(REGISTER_NOTIFICATION, &[EVENT_VOLUME, 20])));
            // They take our volume from now on: 50 and one step.
            let set = next();
            assert_eq!((set[9], set[set.len() - 1]), (SET_ABSOLUTE_VOLUME, steps(57)));
            say(&packet(1, true, CHANGED, PANEL, OP_VENDOR, &vendor_body(REGISTER_NOTIFICATION, &[EVENT_VOLUME, 127])));
            assert_eq!(next()[9], REGISTER_NOTIFICATION);
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(hub.level(), 100);
            stop.store(true, Ordering::Relaxed);
            assert_eq!(session.join().unwrap(), Ok(()));
        });
    }
}
