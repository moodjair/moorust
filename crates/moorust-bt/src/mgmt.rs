//! The kernel's Bluetooth management interface ("mgmt"): a raw HCI socket bound to the
//! control channel. Commands and events are small little-endian records, described in
//! BlueZ's doc/mgmt-api.txt. This is the same interface bluetoothd uses; the kernel does
//! pairing, key handling and connections, user space only says what it wants.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

pub const AF_BLUETOOTH: libc::c_int = 31;
pub const BTPROTO_HCI: libc::c_int = 1;
const HCI_CHANNEL_CONTROL: u16 = 3;
const HCI_DEV_NONE: u16 = 0xffff;
pub const INDEX_NONE: u16 = 0xffff;

// Commands.
pub const READ_INDEX_LIST: u16 = 0x0003;
pub const READ_INFO: u16 = 0x0004;
pub const SET_POWERED: u16 = 0x0005;
pub const SET_CONNECTABLE: u16 = 0x0007;
pub const SET_BONDABLE: u16 = 0x0009;
pub const SET_SSP: u16 = 0x000B;
pub const SET_LE: u16 = 0x000D;
pub const LOAD_LINK_KEYS: u16 = 0x0012;
pub const LOAD_LONG_TERM_KEYS: u16 = 0x0013;
pub const DISCONNECT: u16 = 0x0014;
pub const GET_CONNECTIONS: u16 = 0x0015;
pub const PIN_CODE_REPLY: u16 = 0x0016;
pub const SET_IO_CAPABILITY: u16 = 0x0018;
pub const PAIR_DEVICE: u16 = 0x0019;
pub const UNPAIR_DEVICE: u16 = 0x001B;
pub const USER_CONFIRM_REPLY: u16 = 0x001C;
pub const USER_CONFIRM_NEG_REPLY: u16 = 0x001D;
pub const USER_PASSKEY_REPLY: u16 = 0x001E;
pub const START_DISCOVERY: u16 = 0x0023;
pub const STOP_DISCOVERY: u16 = 0x0024;
pub const CONFIRM_NAME: u16 = 0x0025;
pub const LOAD_IRKS: u16 = 0x0030;
pub const ADD_DEVICE: u16 = 0x0033;
pub const REMOVE_DEVICE: u16 = 0x0034;

// Events.
pub const EV_COMPLETE: u16 = 0x0001;
pub const EV_STATUS: u16 = 0x0002;
pub const EV_INDEX_ADDED: u16 = 0x0004;
pub const EV_INDEX_REMOVED: u16 = 0x0005;
pub const EV_NEW_SETTINGS: u16 = 0x0006;
pub const EV_NEW_LINK_KEY: u16 = 0x0009;
pub const EV_NEW_LONG_TERM_KEY: u16 = 0x000A;
pub const EV_CONNECTED: u16 = 0x000B;
pub const EV_DISCONNECTED: u16 = 0x000C;
pub const EV_CONNECT_FAILED: u16 = 0x000D;
pub const EV_PIN_REQUEST: u16 = 0x000E;
pub const EV_CONFIRM_REQUEST: u16 = 0x000F;
pub const EV_PASSKEY_REQUEST: u16 = 0x0010;
pub const EV_AUTH_FAILED: u16 = 0x0011;
pub const EV_FOUND: u16 = 0x0012;
pub const EV_DISCOVERING: u16 = 0x0013;
pub const EV_UNPAIRED: u16 = 0x0016;
pub const EV_PASSKEY_NOTIFY: u16 = 0x0017;
pub const EV_NEW_IRK: u16 = 0x0018;

// Bits of the controller settings.
pub const S_POWERED: u32 = 1 << 0;
pub const S_BONDABLE: u32 = 1 << 4;
pub const S_SSP: u32 = 1 << 6;
pub const S_BREDR: u32 = 1 << 7;
pub const S_LE: u32 = 1 << 9;

/// IO capabilities: what this computer can do during pairing. With a screen and a
/// keyboard, a Bluetooth keyboard is paired by typing the number we show on it.
pub const IO_KEYBOARD_DISPLAY: u8 = 4;

pub const STATUS_ALREADY_PAIRED: u8 = 0x13;
pub const STATUS_RFKILLED: u8 = 0x12;

/// A device address, kept as the kernel keeps it: least significant byte first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default)]
pub struct Addr(pub [u8; 6]);

impl Addr {
    pub fn parse(text: &str) -> Option<Addr> {
        let parts: Vec<&str> = text.trim().split(':').collect();
        if parts.len() != 6 {
            return None;
        }
        let mut a = [0u8; 6];
        for (i, p) in parts.iter().enumerate() {
            if p.len() != 2 {
                return None;
            }
            a[5 - i] = u8::from_str_radix(p, 16).ok()?;
        }
        Some(Addr(a))
    }

    fn read(b: &[u8]) -> Addr {
        let mut a = [0u8; 6];
        a.copy_from_slice(&b[..6]);
        Addr(a)
    }
}

impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let b = self.0;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", b[5], b[4], b[3], b[2], b[1], b[0])
    }
}

/// The kind of address: classic Bluetooth (BR/EDR) or Low Energy, public or random.
/// The numbers are the same in mgmt and in the L2CAP socket address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum AddrType {
    #[default]
    BrEdr = 0,
    LePublic = 1,
    LeRandom = 2,
}

impl AddrType {
    pub fn from_u8(n: u8) -> AddrType {
        match n {
            1 => AddrType::LePublic,
            2 => AddrType::LeRandom,
            _ => AddrType::BrEdr,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            AddrType::BrEdr => "bredr",
            AddrType::LePublic => "le-public",
            AddrType::LeRandom => "le-random",
        }
    }
    pub fn parse(text: &str) -> Option<AddrType> {
        [AddrType::BrEdr, AddrType::LePublic, AddrType::LeRandom].into_iter().find(|t| t.name() == text)
    }
    pub fn is_le(self) -> bool {
        self != AddrType::BrEdr
    }
}

/// A classic link key, as in the New Link Key event and Load Link Keys (25 bytes).
#[derive(Clone, PartialEq)]
pub struct LinkKey {
    pub addr: Addr,
    pub kind: AddrType,
    pub key_type: u8,
    pub value: [u8; 16],
    pub pin_len: u8,
}

/// Without the key itself: whatever gets printed may end up in a log.
impl fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("LinkKey").field("addr", &self.addr).field("kind", &self.kind).field("key_type", &self.key_type).field("pin_len", &self.pin_len).finish_non_exhaustive()
    }
}

impl LinkKey {
    pub const SIZE: usize = 25;
    /// Made with protection against a man in the middle (types 5 and 8).
    pub fn authenticated(&self) -> bool {
        matches!(self.key_type, 5 | 8)
    }
    /// Secure simple pairing without any code ("Just Works", types 4 and 7).
    pub fn just_works(&self) -> bool {
        matches!(self.key_type, 4 | 7)
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut v = self.addr.0.to_vec();
        v.extend([self.kind as u8, self.key_type]);
        v.extend(self.value);
        v.push(self.pin_len);
        v
    }
    pub fn decode(b: &[u8]) -> Option<LinkKey> {
        (b.len() >= Self::SIZE).then(|| LinkKey {
            addr: Addr::read(b),
            kind: AddrType::from_u8(b[6]),
            key_type: b[7],
            value: b[8..24].try_into().unwrap(),
            pin_len: b[24],
        })
    }
}

/// An LE long term key (36 bytes). `central` says on which side of the link it is used.
#[derive(Clone, PartialEq)]
pub struct Ltk {
    pub addr: Addr,
    pub kind: AddrType,
    pub key_type: u8,
    pub central: u8,
    pub size: u8,
    pub ediv: u16,
    pub rand: u64,
    pub value: [u8; 16],
}

impl fmt::Debug for Ltk {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Ltk").field("addr", &self.addr).field("kind", &self.kind).field("key_type", &self.key_type).field("central", &self.central).field("size", &self.size).finish_non_exhaustive()
    }
}

impl Ltk {
    pub const SIZE: usize = 36;
    pub fn authenticated(&self) -> bool {
        matches!(self.key_type, 1 | 3)
    }
    /// Unauthenticated (0 legacy, 2 secure connections) or the public debug key (4).
    pub fn just_works(&self) -> bool {
        matches!(self.key_type, 0 | 2 | 4)
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut v = self.addr.0.to_vec();
        v.extend([self.kind as u8, self.key_type, self.central, self.size]);
        v.extend(self.ediv.to_le_bytes());
        v.extend(self.rand.to_le_bytes());
        v.extend(self.value);
        v
    }
    pub fn decode(b: &[u8]) -> Option<Ltk> {
        (b.len() >= Self::SIZE).then(|| Ltk {
            addr: Addr::read(b),
            kind: AddrType::from_u8(b[6]),
            key_type: b[7],
            central: b[8],
            size: b[9],
            ediv: u16::from_le_bytes([b[10], b[11]]),
            rand: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            value: b[20..36].try_into().unwrap(),
        })
    }
}

/// An identity resolving key (23 bytes): lets the kernel recognise a device that keeps
/// changing its random address.
#[derive(Clone, PartialEq)]
pub struct Irk {
    pub addr: Addr,
    pub kind: AddrType,
    pub value: [u8; 16],
}

impl fmt::Debug for Irk {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Irk").field("addr", &self.addr).field("kind", &self.kind).finish_non_exhaustive()
    }
}

impl Irk {
    pub const SIZE: usize = 23;
    pub fn encode(&self) -> Vec<u8> {
        let mut v = self.addr.0.to_vec();
        v.push(self.kind as u8);
        v.extend(self.value);
        v
    }
    pub fn decode(b: &[u8]) -> Option<Irk> {
        (b.len() >= Self::SIZE).then(|| Irk { addr: Addr::read(b), kind: AddrType::from_u8(b[6]), value: b[7..23].try_into().unwrap() })
    }
}

/// What Read Controller Information answers.
#[derive(Clone, Debug, Default)]
pub struct Info {
    pub addr: Addr,
    pub version: u8,
    pub manufacturer: u16,
    pub supported: u32,
    pub current: u32,
    pub class: u32,
    pub name: String,
}

fn c_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

impl Info {
    pub fn decode(b: &[u8]) -> Option<Info> {
        if b.len() < 280 {
            return None;
        }
        Some(Info {
            addr: Addr::read(b),
            version: b[6],
            manufacturer: u16::from_le_bytes([b[7], b[8]]),
            supported: u32::from_le_bytes(b[9..13].try_into().unwrap()),
            current: u32::from_le_bytes(b[13..17].try_into().unwrap()),
            class: u32::from_le_bytes([b[17], b[18], b[19], 0]),
            name: c_string(&b[20..269]),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Complete { command: u16, status: u8, data: Vec<u8> },
    Status { command: u16, status: u8 },
    IndexAdded,
    IndexRemoved,
    NewSettings(u32),
    NewLinkKey { store: bool, key: LinkKey },
    NewLtk { store: bool, key: Ltk },
    NewIrk { store: bool, random: Addr, key: Irk },
    Connected { addr: Addr, kind: AddrType, eir: Vec<u8> },
    Disconnected { addr: Addr, kind: AddrType, reason: u8 },
    ConnectFailed { addr: Addr, kind: AddrType, status: u8 },
    PinRequest { addr: Addr, kind: AddrType, secure: bool },
    ConfirmRequest { addr: Addr, kind: AddrType, hint: u8, value: u32 },
    PasskeyRequest { addr: Addr, kind: AddrType },
    AuthFailed { addr: Addr, kind: AddrType, status: u8 },
    Found { addr: Addr, kind: AddrType, rssi: i8, flags: u32, eir: Vec<u8> },
    Discovering { kinds: u8, on: bool },
    Unpaired { addr: Addr, kind: AddrType },
    PasskeyNotify { addr: Addr, kind: AddrType, passkey: u32, entered: u8 },
    Other(u16),
}

/// One packet: header (code, controller index, length), then the parameters.
pub fn encode(code: u16, index: u16, params: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(6 + params.len());
    v.extend(code.to_le_bytes());
    v.extend(index.to_le_bytes());
    v.extend((params.len() as u16).to_le_bytes());
    v.extend(params);
    v
}

/// An address and its type, the start of most commands.
pub fn addr_param(addr: Addr, kind: AddrType) -> Vec<u8> {
    let mut v = addr.0.to_vec();
    v.push(kind as u8);
    v
}

/// The controller index and the event in a packet, or None if it is cut short.
pub fn decode(b: &[u8]) -> Option<(u16, Event)> {
    if b.len() < 6 {
        return None;
    }
    let code = u16::from_le_bytes([b[0], b[1]]);
    let index = u16::from_le_bytes([b[2], b[3]]);
    let len = u16::from_le_bytes([b[4], b[5]]) as usize;
    let p = b.get(6..6 + len)?;
    let u16_at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(p[i..i + 4].try_into().unwrap());
    let need = |n: usize| (p.len() >= n).then_some(());
    let who = |p: &[u8]| (Addr::read(p), AddrType::from_u8(p[6]));
    let event = match code {
        EV_COMPLETE => {
            need(3)?;
            Event::Complete { command: u16_at(0), status: p[2], data: p[3..].to_vec() }
        }
        EV_STATUS => {
            need(3)?;
            Event::Status { command: u16_at(0), status: p[2] }
        }
        EV_INDEX_ADDED => Event::IndexAdded,
        EV_INDEX_REMOVED => Event::IndexRemoved,
        EV_NEW_SETTINGS => {
            need(4)?;
            Event::NewSettings(u32_at(0))
        }
        EV_NEW_LINK_KEY => {
            need(1 + LinkKey::SIZE)?;
            Event::NewLinkKey { store: p[0] != 0, key: LinkKey::decode(&p[1..])? }
        }
        EV_NEW_LONG_TERM_KEY => {
            need(1 + Ltk::SIZE)?;
            Event::NewLtk { store: p[0] != 0, key: Ltk::decode(&p[1..])? }
        }
        EV_NEW_IRK => {
            need(7 + Irk::SIZE)?;
            Event::NewIrk { store: p[0] != 0, random: Addr::read(&p[1..]), key: Irk::decode(&p[7..])? }
        }
        EV_CONNECTED => {
            need(13)?;
            let (addr, kind) = who(p);
            let n = u16_at(11) as usize;
            Event::Connected { addr, kind, eir: p.get(13..13 + n)?.to_vec() }
        }
        EV_DISCONNECTED => {
            need(8)?;
            let (addr, kind) = who(p);
            Event::Disconnected { addr, kind, reason: p[7] }
        }
        EV_CONNECT_FAILED | EV_AUTH_FAILED => {
            need(8)?;
            let (addr, kind) = who(p);
            if code == EV_CONNECT_FAILED {
                Event::ConnectFailed { addr, kind, status: p[7] }
            } else {
                Event::AuthFailed { addr, kind, status: p[7] }
            }
        }
        EV_PIN_REQUEST => {
            need(8)?;
            let (addr, kind) = who(p);
            Event::PinRequest { addr, kind, secure: p[7] != 0 }
        }
        EV_CONFIRM_REQUEST => {
            need(12)?;
            let (addr, kind) = who(p);
            Event::ConfirmRequest { addr, kind, hint: p[7], value: u32_at(8) }
        }
        EV_PASSKEY_REQUEST => {
            need(7)?;
            let (addr, kind) = who(p);
            Event::PasskeyRequest { addr, kind }
        }
        EV_FOUND => {
            need(14)?;
            let (addr, kind) = who(p);
            let n = u16_at(12) as usize;
            Event::Found { addr, kind, rssi: p[7] as i8, flags: u32_at(8), eir: p.get(14..14 + n)?.to_vec() }
        }
        EV_DISCOVERING => {
            need(2)?;
            Event::Discovering { kinds: p[0], on: p[1] != 0 }
        }
        EV_UNPAIRED => {
            need(7)?;
            let (addr, kind) = who(p);
            Event::Unpaired { addr, kind }
        }
        EV_PASSKEY_NOTIFY => {
            need(12)?;
            let (addr, kind) = who(p);
            Event::PasskeyNotify { addr, kind, passkey: u32_at(7), entered: p[11] }
        }
        other => Event::Other(other),
    };
    Some((index, event))
}

/// Words for the status codes of mgmt-api.txt.
pub fn status_text(status: u8) -> &'static str {
    match status {
        0x00 => "success",
        0x01 => "unknown command",
        0x02 => "not connected",
        0x03 => "failed",
        0x04 => "could not connect",
        0x05 => "authentication failed",
        0x06 => "not paired",
        0x07 => "no resources",
        0x08 => "timed out",
        0x09 => "already connected",
        0x0A => "busy",
        0x0B => "rejected",
        0x0C => "not supported",
        0x0D => "invalid parameters",
        0x0E => "disconnected",
        0x0F => "the adapter is off (bt on)",
        0x10 => "cancelled",
        0x11 => "no such adapter",
        0x12 => "blocked by rfkill",
        0x13 => "already paired",
        0x14 => "permission denied (run as root)",
        _ => "unknown error",
    }
}

/// Load Link Keys: debug keys off, the count, then the keys.
pub fn load_link_keys(keys: &[LinkKey]) -> Vec<u8> {
    let mut v = vec![0u8];
    v.extend((keys.len() as u16).to_le_bytes());
    for k in keys {
        v.extend(k.encode());
    }
    v
}

pub fn load_ltks(keys: &[Ltk]) -> Vec<u8> {
    let mut v = (keys.len() as u16).to_le_bytes().to_vec();
    for k in keys {
        v.extend(k.encode());
    }
    v
}

pub fn load_irks(keys: &[Irk]) -> Vec<u8> {
    let mut v = (keys.len() as u16).to_le_bytes().to_vec();
    for k in keys {
        v.extend(k.encode());
    }
    v
}

/// PIN Code Reply: address, type, length, and the code padded to 16 bytes.
pub fn pin_reply(addr: Addr, kind: AddrType, pin: &str) -> Vec<u8> {
    let mut v = addr_param(addr, kind);
    v.push(pin.len().min(16) as u8);
    let mut code = [0u8; 16];
    for (c, b) in code.iter_mut().zip(pin.bytes()) {
        *c = b;
    }
    v.extend(code);
    v
}

/// The addresses in the answer to Get Connections.
pub fn connections(data: &[u8]) -> Vec<(Addr, AddrType)> {
    let n = data.get(..2).map_or(0, |c| u16::from_le_bytes([c[0], c[1]]) as usize);
    data.get(2..).unwrap_or(&[]).as_chunks::<7>().0.iter().take(n).map(|c| (Addr::read(c), AddrType::from_u8(c[6]))).collect()
}

#[repr(C)]
struct SockaddrHci {
    family: u16,
    dev: u16,
    channel: u16,
}

/// A control channel socket. Every socket sees every event; the answers to a command go
/// only to the socket that sent it, so each thread with commands to send opens its own.
pub struct Mgmt {
    fd: OwnedFd,
    /// Events read while waiting for a command's answer, for the next `next` call.
    queued: VecDeque<(u16, Event)>,
}

impl Mgmt {
    pub fn open() -> Result<Mgmt, String> {
        // SAFETY: plain socket call; the descriptor is owned right away.
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return Err(if e.raw_os_error() == Some(libc::EAFNOSUPPORT) {
                "no Bluetooth in this kernel (modprobe bluetooth)".into()
            } else {
                format!("bluetooth socket: {}", e)
            });
        }
        // SAFETY: fd was just created and is ours.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let addr = SockaddrHci { family: AF_BLUETOOTH as u16, dev: HCI_DEV_NONE, channel: HCI_CHANNEL_CONTROL };
        // SAFETY: the address is a valid sockaddr_hci of the given size.
        let r = unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const SockaddrHci).cast(), std::mem::size_of::<SockaddrHci>() as u32) };
        if r < 0 {
            return Err(format!("bluetooth control channel: {}", io::Error::last_os_error()));
        }
        Ok(Mgmt { fd, queued: VecDeque::new() })
    }

    pub fn send(&self, code: u16, index: u16, params: &[u8]) -> Result<(), String> {
        let packet = encode(code, index, params);
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::write(self.fd.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
        if n != packet.len() as isize {
            return Err(format!("mgmt write: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    /// The next packet from the socket, waiting at most `wait` (forever for None).
    fn receive(&self, wait: Option<Duration>) -> Option<(u16, Event)> {
        let mut p = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = wait.map_or(-1, |w| w.as_millis().min(i32::MAX as u128) as i32);
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut p, 1, ms) } <= 0 {
            return None;
        }
        let mut buf = vec![0u8; 8192];
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return None;
        }
        decode(&buf[..n as usize])
    }

    /// The next event, waiting at most `wait`.
    pub fn next(&mut self, wait: Option<Duration>) -> Option<(u16, Event)> {
        self.queued.pop_front().or_else(|| self.receive(wait))
    }

    /// Send a command and wait for its answer; other events are kept for `next`.
    pub fn command(&mut self, code: u16, index: u16, params: &[u8]) -> Result<Vec<u8>, String> {
        let mut kept = Vec::new();
        let r = self.command_with(code, index, params, Duration::from_secs(10), |_, i, e| kept.push((i, e.clone())));
        self.queued.extend(kept);
        r
    }

    /// Send a command; while waiting for its answer (up to `wait`), every other event is
    /// handed to `other`, which may answer it (pairing questions come this way).
    pub fn command_with(
        &mut self,
        code: u16,
        index: u16,
        params: &[u8],
        wait: Duration,
        mut other: impl FnMut(&Mgmt, u16, &Event),
    ) -> Result<Vec<u8>, String> {
        self.send(code, index, params)?;
        let end = Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("no answer from the kernel to command {:#06x}", code));
            }
            let Some((i, event)) = self.receive(Some(left)) else { continue };
            match event {
                Event::Complete { command, status, data } if command == code && i == index => {
                    return if status == 0 { Ok(data) } else { Err(format!("{} ({:#04x})", status_text(status), status)) };
                }
                Event::Status { command, status } if command == code && i == index => {
                    return if status == 0 { Ok(Vec::new()) } else { Err(format!("{} ({:#04x})", status_text(status), status)) };
                }
                e => other(self, i, &e),
            }
        }
    }

    /// The status code of a failed command, from the text `command` gives.
    pub fn failed_with(error: &str, status: u8) -> bool {
        error.ends_with(&format!("({:#04x})", status))
    }

    pub fn indexes(&mut self) -> Result<Vec<u16>, String> {
        let data = self.command(READ_INDEX_LIST, INDEX_NONE, &[])?;
        let n = data.get(..2).map_or(0, |c| u16::from_le_bytes([c[0], c[1]]) as usize);
        Ok(data.get(2..).unwrap_or(&[]).as_chunks::<2>().0.iter().take(n).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
    }

    pub fn info(&mut self, index: u16) -> Result<Info, String> {
        Info::decode(&self.command(READ_INFO, index, &[])?).ok_or_else(|| "short controller information".into())
    }

    /// The first controller and what it says about itself.
    pub fn first(&mut self) -> Result<(u16, Info), String> {
        let index = *self.indexes()?.first().ok_or("no Bluetooth adapter (see: dmesg)")?;
        Ok((index, self.info(index)?))
    }

    /// A one-byte setting (power, connectable, ...); the new settings come back.
    pub fn set(&mut self, code: u16, index: u16, on: bool) -> Result<u32, String> {
        let data = self.command(code, index, &[on as u8])?;
        Ok(data.get(..4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let a = Addr::parse("aa:BB:cc:01:02:03").unwrap();
        assert_eq!(a.0, [3, 2, 1, 0xcc, 0xbb, 0xaa]);
        assert_eq!(a.to_string(), "AA:BB:CC:01:02:03");
        assert!(Addr::parse("aa:bb").is_none());
        assert!(Addr::parse("zz:bb:cc:01:02:03").is_none());
        assert_eq!(AddrType::parse("le-random"), Some(AddrType::LeRandom));
    }

    #[test]
    fn command_header() {
        assert_eq!(encode(SET_POWERED, 0, &[1]), vec![0x05, 0, 0, 0, 1, 0, 1]);
        assert_eq!(encode(READ_INDEX_LIST, INDEX_NONE, &[]), vec![3, 0, 0xff, 0xff, 0, 0]);
    }

    #[test]
    fn complete_and_index_list() {
        // Command Complete for Read Index List on no index: two controllers, 0 and 1.
        let b = [1, 0, 0xff, 0xff, 9, 0, 3, 0, 0, 2, 0, 0, 0, 1, 0];
        let (i, e) = decode(&b).unwrap();
        assert_eq!(i, INDEX_NONE);
        assert_eq!(e, Event::Complete { command: READ_INDEX_LIST, status: 0, data: vec![2, 0, 0, 0, 1, 0] });
        // Cut short: no event.
        assert!(decode(&b[..10]).is_none());
    }

    #[test]
    fn keys_round_trip() {
        let k = LinkKey { addr: Addr([1, 2, 3, 4, 5, 6]), kind: AddrType::BrEdr, key_type: 4, value: [7; 16], pin_len: 0 };
        assert_eq!(k.encode().len(), LinkKey::SIZE);
        assert_eq!(LinkKey::decode(&k.encode()), Some(k.clone()));
        let l = Ltk { addr: Addr([1; 6]), kind: AddrType::LeRandom, key_type: 2, central: 1, size: 16, ediv: 0x1234, rand: 0x0102030405060708, value: [9; 16] };
        let e = l.encode();
        assert_eq!(e.len(), Ltk::SIZE);
        assert_eq!(&e[10..12], &[0x34, 0x12]);
        assert_eq!(e[12], 0x08);
        assert_eq!(Ltk::decode(&e), Some(l));
        let r = Irk { addr: Addr([2; 6]), kind: AddrType::LePublic, value: [3; 16] };
        assert_eq!(Irk::decode(&r.encode()), Some(r));
        // Load Link Keys: debug flag, count, keys.
        let load = load_link_keys(&[k]);
        assert_eq!(&load[..3], &[0, 1, 0]);
        assert_eq!(load.len(), 3 + 25);
    }

    #[test]
    fn keys_are_never_printed() {
        let addr = Addr([1; 6]);
        let link = LinkKey { addr, kind: AddrType::BrEdr, key_type: 4, value: [0xab; 16], pin_len: 0 };
        let ltk = Ltk { addr, kind: AddrType::LeRandom, key_type: 2, central: 1, size: 16, ediv: 0xbeef, rand: 0xbeef, value: [0xab; 16] };
        let irk = Irk { addr, kind: AddrType::LePublic, value: [0xab; 16] };
        let events = [Event::NewLinkKey { store: false, key: link }, Event::NewLtk { store: false, key: ltk }, Event::NewIrk { store: false, random: addr, key: irk }];
        for e in events {
            let text = format!("{:?}", e);
            assert!(!text.contains("value") && !text.contains("171") && !text.contains("48879"), "{}", text);
        }
    }

    #[test]
    fn events() {
        // New Link Key, store hint set.
        let mut p = vec![1];
        p.extend(LinkKey { addr: Addr([1, 2, 3, 4, 5, 6]), kind: AddrType::BrEdr, key_type: 5, value: [0xab; 16], pin_len: 0 }.encode());
        let (_, e) = decode(&encode(EV_NEW_LINK_KEY, 0, &p)).unwrap();
        assert!(matches!(e, Event::NewLinkKey { store: true, key } if key.key_type == 5 && key.addr.0 == [1, 2, 3, 4, 5, 6]));
        // Device Found with an EIR part.
        let mut f = vec![1, 2, 3, 4, 5, 6, 2, (-60i8) as u8, 1, 0, 0, 0, 3, 0, 2, 0x09, b'K'];
        let (_, e) = decode(&encode(EV_FOUND, 0, &f)).unwrap();
        assert_eq!(e, Event::Found { addr: Addr([1, 2, 3, 4, 5, 6]), kind: AddrType::LeRandom, rssi: -60, flags: 1, eir: vec![2, 0x09, b'K'] });
        // An EIR length past the end is refused.
        f[12] = 9;
        assert!(decode(&encode(EV_FOUND, 0, &f)).is_none());
        // Passkey Notify.
        let mut n = vec![1, 2, 3, 4, 5, 6, 0];
        n.extend(123456u32.to_le_bytes());
        n.push(0);
        assert_eq!(decode(&encode(EV_PASSKEY_NOTIFY, 0, &n)).unwrap().1, Event::PasskeyNotify { addr: Addr([1, 2, 3, 4, 5, 6]), kind: AddrType::BrEdr, passkey: 123456, entered: 0 });
        // User Confirmation Request.
        let mut c = vec![1, 2, 3, 4, 5, 6, 1, 1];
        c.extend(999u32.to_le_bytes());
        assert_eq!(decode(&encode(EV_CONFIRM_REQUEST, 0, &c)).unwrap().1, Event::ConfirmRequest { addr: Addr([1, 2, 3, 4, 5, 6]), kind: AddrType::LePublic, hint: 1, value: 999 });
        // New IRK: hint, random address, then the key with the identity address.
        let mut r = vec![1, 9, 9, 9, 9, 9, 9];
        r.extend(Irk { addr: Addr([1; 6]), kind: AddrType::LePublic, value: [5; 16] }.encode());
        assert!(matches!(decode(&encode(EV_NEW_IRK, 0, &r)).unwrap().1, Event::NewIrk { store: true, random, key } if random.0 == [9; 6] && key.addr.0 == [1; 6]));
    }

    #[test]
    fn controller_info() {
        let mut b = vec![0u8; 280];
        b[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        b[6] = 9;
        b[13..17].copy_from_slice(&(S_POWERED | S_LE).to_le_bytes());
        b[17..20].copy_from_slice(&[0x0c, 0x01, 0x1c]);
        b[20..27].copy_from_slice(b"moorust");
        let i = Info::decode(&b).unwrap();
        assert_eq!((i.version, i.current, i.class, i.name.as_str()), (9, S_POWERED | S_LE, 0x1c010c, "moorust"));
        assert!(Info::decode(&b[..279]).is_none());
    }

    #[test]
    fn pin_and_connections() {
        let p = pin_reply(Addr([1; 6]), AddrType::BrEdr, "0000");
        assert_eq!(p.len(), 24);
        assert_eq!(&p[6..12], &[0, 4, b'0', b'0', b'0', b'0']);
        let data = [2, 0, 1, 1, 1, 1, 1, 1, 0, 2, 2, 2, 2, 2, 2, 2];
        assert_eq!(connections(&data), vec![(Addr([1; 6]), AddrType::BrEdr), (Addr([2; 6]), AddrType::LeRandom)]);
    }

    #[test]
    fn status_codes_in_errors() {
        let e = format!("{} ({:#04x})", status_text(0x13), 0x13);
        assert!(Mgmt::failed_with(&e, STATUS_ALREADY_PAIRED));
        assert!(!Mgmt::failed_with(&e, 0x12));
    }
}
