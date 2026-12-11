//! `bt daemon`: run by init while /etc/bluetooth exists. It sets the adapter up (power,
//! keys from /etc/bluetooth/keys.conf), saves new keys, accepts classic HID devices that
//! reconnect by themselves (only input devices set up before with `bt pair`/`bt connect`), connects LE input devices when the kernel finds them, and
//! answers `bt connect` / `bt disconnect` on /run/bluetooth.sock. Headphones and speakers get an
//! A2DP stream (`a2dp`), fed by the programs that play into /run/bluetooth.audio (`hub`).
//! What it does goes to /var/log/bluetooth.log (init sends our output there).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::a2dp;
use crate::avrcp;
use crate::bridge;
use crate::eir;
use crate::hfp;
use crate::hub::Hub;
use crate::l2cap;
use crate::log;
use crate::mgmt::{self, Addr, AddrType, Event, Info, LinkKey, Ltk, Mgmt};
use crate::store::{self, Device, Hid, Store};
use crate::{hog, sdp};

pub const STATUS: &str = "/run/bluetooth.status";
pub const SOCKET: &str = "/run/bluetooth.sock";
/// An answer to a service query is cut to fit this (L2CAP's default MTU).
const SDP_MTU: usize = 672;
pub const NOT_USABLE: &str = "not usable: MooRust takes keyboards, mice, gamepads, headphones and speakers";

type Reply = mpsc::Sender<Result<String, String>>;

/// The one audio connection there can be.
struct Audio {
    addr: Addr,
    stop: Arc<AtomicBool>,
    /// Channels the device opens to us go to the session.
    incoming: mpsc::Sender<OwnedFd>,
    ready: bool,
    /// `bt connect` commands waiting to hear how it went.
    waiting: Vec<Reply>,
}

#[derive(Default)]
struct Shared {
    index: Option<u16>,
    info: Option<Info>,
    connected: HashMap<Addr, AddrType>,
    /// Devices working as input devices (a HIDP session or a GATT thread).
    sessions: HashSet<Addr>,
    /// Disconnected on purpose: not connected again until `bt connect`.
    held: HashSet<Addr>,
    audio: Option<Audio>,
    /// A hands-free channel a headset opened to us, until its session takes it.
    handsfree: Option<(Addr, OwnedFd)>,
    /// A remote control channel they opened, until its session takes it.
    controls: Option<(Addr, OwnedFd)>,
    hub: Option<Arc<Hub>>,
    /// The earbuds' volume was taken from the speakers' once.
    volume_set: bool,
}

type State = Arc<Mutex<Shared>>;

fn lock(state: &State) -> std::sync::MutexGuard<'_, Shared> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Written atomically so that a reader never sees half of it.
fn write_status(state: &State) {
    let s = lock(state);
    let mut text = match (&s.index, &s.info) {
        (Some(i), Some(info)) => format!(
            "adapter hci{} {} {} {}\n",
            i,
            info.addr,
            if info.current & mgmt::S_POWERED != 0 { "on" } else { "off" },
            info.name
        ),
        _ => "no adapter\n".to_string(),
    };
    for (addr, kind) in &s.connected {
        let state = if s.audio.as_ref().is_some_and(|a| a.ready && a.addr == *addr) {
            "audio"
        } else if s.sessions.contains(addr) {
            "input"
        } else {
            "connected"
        };
        text += &format!("device {} {} {}\n", addr, kind.name(), state);
    }
    for addr in s.sessions.iter().filter(|a| !s.connected.contains_key(a)) {
        text += &format!("device {} - input\n", addr);
    }
    let temporary = format!("{}.new", STATUS);
    if fs::write(&temporary, text).is_ok() {
        let _ = fs::rename(temporary, STATUS);
    }
}

/// Undo a software block of all Bluetooth radios (/dev/rfkill, struct rfkill_event:
/// index, type 2 = Bluetooth, operation 3 = change all, soft, hard).
pub fn unblock() {
    let event = [0u8, 0, 0, 0, 2, 3, 0, 0];
    match fs::OpenOptions::new().write(true).open("/dev/rfkill") {
        Ok(mut f) => {
            if let Err(e) = f.write_all(&event) {
                log(&format!("rfkill: {}", e));
            }
        }
        Err(e) => log(&format!("/dev/rfkill: {}", e)),
    }
}

/// Power on (or off), undoing an rfkill block when that is what stops it.
pub fn power(m: &mut Mgmt, index: u16, on: bool) -> Result<u32, String> {
    match m.set(mgmt::SET_POWERED, index, on) {
        Err(e) if on && Mgmt::failed_with(&e, mgmt::STATUS_RFKILLED) => {
            log("the adapter is blocked by rfkill: unblocking");
            unblock();
            thread::sleep(Duration::from_millis(500));
            m.set(mgmt::SET_POWERED, index, true)
        }
        r => r,
    }
}

fn try_command(m: &mut Mgmt, what: &str, code: u16, index: u16, params: &[u8]) {
    if let Err(e) = m.command(code, index, params) {
        log(&format!("{}: {}", what, e));
    }
}

/// Give the kernel our keys and tell it which devices may (re)connect.
fn load_keys(m: &mut Mgmt, index: u16, state: &State) {
    let s = Store::load();
    let link: Vec<_> = s.link_keys.iter().filter(|k| !k.kind.is_le()).cloned().collect();
    try_command(m, "load link keys", mgmt::LOAD_LINK_KEYS, index, &mgmt::load_link_keys(&link));
    try_command(m, "load long term keys", mgmt::LOAD_LONG_TERM_KEYS, index, &mgmt::load_ltks(&s.ltks));
    try_command(m, "load identity keys", mgmt::LOAD_IRKS, index, &mgmt::load_irks(&s.irks));
    log(&format!("loaded {} link keys, {} long term keys, {} identity keys", link.len(), s.ltks.len(), s.irks.len()));
    let held = lock(state).held.clone();
    for d in s.devices.iter().filter(|d| (eir::is_input(&d.what) || is_audio(d)) && !held.contains(&d.addr)) {
        // Classic: let it in when it calls. LE: connect whenever it advertises.
        let action = if d.kind.is_le() { 2 } else { 1 };
        let mut p = mgmt::addr_param(d.addr, d.kind);
        p.push(action);
        try_command(m, &format!("add device {}", d.addr), mgmt::ADD_DEVICE, index, &p);
    }
}

fn setup(m: &mut Mgmt, index: u16, state: &State) {
    let Ok(info) = m.info(index) else { return };
    log(&format!("adapter hci{} {} \"{}\" (Bluetooth version code {}, maker {:#06x}, class {:06x})", index, info.addr, info.name, info.version, info.manufacturer, info.class));
    try_command(m, "io capability", mgmt::SET_IO_CAPABILITY, index, &[mgmt::IO_KEYBOARD_DISPLAY]);
    // Only `bt pair` makes the adapter bondable, for as long as it runs.
    if !store::pairing_active(store::PAIRING) {
        try_command(m, "not bondable", mgmt::SET_BONDABLE, index, &[0]);
    }
    if info.supported & mgmt::S_SSP != 0 {
        try_command(m, "secure simple pairing", mgmt::SET_SSP, index, &[1]);
    }
    if info.supported & mgmt::S_LE != 0 {
        try_command(m, "low energy", mgmt::SET_LE, index, &[1]);
    }
    load_keys(m, index, state);
    // Page scan, so that paired classic keyboards can reconnect on a key press.
    if info.supported & mgmt::S_BREDR != 0 {
        try_command(m, "connectable", mgmt::SET_CONNECTABLE, index, &[1]);
    }
    let on = store::wanted_on();
    match power(m, index, on) {
        Ok(settings) => log(&format!("powered {} (settings {:#x})", if on { "on" } else { "off" }, settings)),
        Err(e) => log(&format!("power {}: {}", if on { "on" } else { "off" }, e)),
    }
    {
        let mut s = lock(state);
        s.index = Some(index);
        s.info = m.info(index).ok().or(Some(info));
    }
    write_status(state);
    if on {
        reconnect_all(state);
        if let Ok(data) = m.command(mgmt::GET_CONNECTIONS, index, &[]) {
            for (addr, kind) in mgmt::connections(&data) {
                lock(state).connected.insert(addr, kind);
                if kind.is_le() && Store::load().device(addr).is_some_and(|d| eir::is_input(&d.what)) {
                    start_gatt(state, addr, kind, None);
                }
            }
        }
    }
}

/// Whether a classic device that calls us may become an input device. Any bonded device
/// (a phone, a headset) can open the HID channels, so the link key alone is not enough:
/// it must be an input device that `bt pair`/`bt connect` read the HID record of, and not
/// one the user disconnected.
fn accept_incoming<'a>(s: &'a Store, held: &HashSet<Addr>, addr: Addr) -> Result<(&'a Device, &'a Hid), &'static str> {
    let device = s.device(addr).ok_or("not paired")?;
    if device.kind.is_le() {
        return Err("not paired as a classic device");
    }
    if !eir::is_input(&device.what) {
        return Err("not an input device");
    }
    if held.contains(&addr) {
        return Err("disconnected on request (bt connect takes it back)");
    }
    let hid = s.hid(addr).ok_or("no HID record yet (bt connect it once)")?;
    Ok((device, hid))
}

/// Classic HID devices: SDP (once, then remembered), both channels, HIDPCONNADD. Only for
/// `bt connect` and for known input devices: this is what lets a device in later.
fn hidp_connect(state: &State, addr: Addr, timeout: Duration) -> Result<String, String> {
    let s = Store::load();
    let name = s.device(addr).map_or_else(|| addr.to_string(), |d| d.name.clone());
    let hid = match s.hid(addr) {
        Some(h) => h.clone(),
        None => {
            let h = sdp::query_hid(addr)?;
            log(&format!("{}: HID record: descriptor {} bytes, subclass {:#04x}, vendor {:04x} product {:04x}", addr, h.descriptor.len(), h.subclass, h.vendor, h.product));
            let keep = h.clone();
            Store::update(move |s| s.add_hid(keep))?;
            h
        }
    };
    // The user asked for this device and it has a HID record, whatever its class said.
    if s.device(addr).is_some_and(|d| d.what == "other") {
        Store::update(|s| s.mark_input(addr))?;
    }
    let ctrl = l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_HID_CONTROL, 0, l2cap::SECURITY_MEDIUM, timeout).map_err(|e| format!("HID control channel: {}", e))?;
    let intr = l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_HID_INTERRUPT, 0, l2cap::SECURITY_MEDIUM, Duration::from_secs(10)).map_err(|e| format!("HID interrupt channel: {}", e))?;
    {
        // Under the lock, so that a `bt disconnect` cannot slip in between.
        let mut sh = lock(state);
        if sh.held.contains(&addr) {
            return Err("disconnected on request".into());
        }
        l2cap::hidp_add(&ctrl, &intr, &hid, &name)?;
        sh.sessions.insert(addr);
    }
    write_status(state);
    let text = format!("{} works as an input device", name);
    log(&format!("{}: {}", addr, text));
    Ok(text)
}

/// Headphones and speakers are classic devices.
fn is_audio(d: &Device) -> bool {
    d.what == "audio" && !d.kind.is_le()
}

/// Whether a device that calls us may get our sound: set up before as an audio device,
/// and not one the user disconnected.
fn accept_audio(s: &Store, held: &HashSet<Addr>, addr: Addr) -> Result<(), &'static str> {
    let device = s.device(addr).ok_or("not paired")?;
    if !is_audio(device) {
        return Err("not an audio device");
    }
    if held.contains(&addr) {
        return Err("disconnected on request (bt connect takes it back)");
    }
    Ok(())
}

/// Start the audio connection to a device, or pass it the channel the device opened.
/// A request by the user (`reply`) takes the place of another device's connection.
fn start_audio(state: &State, addr: Addr, channel: Option<OwnedFd>, reply: Option<Reply>) {
    let answer = |r: &Option<Reply>, result| {
        if let Some(r) = r {
            let _ = r.send(result);
        }
    };
    let name = Store::load().device(addr).map(|d| d.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| addr.to_string());
    let mut sh = lock(state);
    if sh.held.contains(&addr) {
        return answer(&reply, Err("disconnected on request".into()));
    }
    let Some(hub) = sh.hub.clone() else {
        return answer(&reply, Err("sound over Bluetooth did not start (see /var/log/bluetooth.log)".into()));
    };
    if let Some(a) = sh.audio.as_mut() {
        if a.addr == addr && !a.stop.load(Ordering::Relaxed) {
            if let Some(c) = channel {
                let _ = a.incoming.send(c);
            }
            match reply {
                Some(r) if a.ready => answer(&Some(r), Ok("already connected".into())),
                Some(r) => a.waiting.push(r),
                None => {}
            }
            return;
        }
        if reply.is_none() && a.addr != addr && !a.stop.load(Ordering::Relaxed) {
            log(&format!("{}: sound already goes to {}", addr, a.addr));
            return;
        }
        a.stop.store(true, Ordering::Relaxed);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (incoming, channels) = mpsc::channel();
    sh.audio = Some(Audio { addr, stop: stop.clone(), incoming, ready: false, waiting: reply.into_iter().collect() });
    drop(sh);
    let state = state.clone();
    thread::spawn(move || {
        let result = audio_session(&state, addr, &name, channel, channels, &hub, &stop);
        let mut sh = lock(&state);
        // Not when another device has taken our place meanwhile.
        if sh.audio.as_ref().is_some_and(|a| Arc::ptr_eq(&a.stop, &stop)) {
            let waiting = sh.audio.take().map(|a| a.waiting).unwrap_or_default();
            drop(sh);
            let why = match &result {
                Err(a2dp::Failure::NotAudio(_)) => format!("{} ({})", NOT_USABLE, result.as_ref().err().map(ToString::to_string).unwrap_or_default()),
                Err(e) => format!("no sound connection: {}", e),
                Ok(()) => "disconnected".into(),
            };
            for r in waiting {
                let _ = r.send(Err(why.clone()));
            }
            write_status(&state);
        }
        match result {
            Ok(()) => log(&format!("{}: sound connection ended", addr)),
            Err(e) => log(&format!("{}: sound connection ended: {}", addr, e)),
        }
    });
}

fn audio_session(state: &State, addr: Addr, name: &str, channel: Option<OwnedFd>, channels: mpsc::Receiver<OwnedFd>, hub: &Arc<Hub>, stop: &Arc<AtomicBool>) -> Result<(), a2dp::Failure> {
    let open = |timeout| l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_AVDTP, 0, l2cap::SECURITY_MEDIUM, Duration::from_secs(timeout));
    // After a call from the device, give it a moment to set the stream up itself.
    let mut patience = Duration::from_millis(1500);
    let signalling = match channel {
        Some(c) => c,
        None => match open(10) {
            Ok(c) => {
                patience = Duration::ZERO;
                c
            }
            // It may have called while we were calling.
            Err(e) => channels.try_recv().map_err(|_| a2dp::Failure::Link(e))?,
        },
    };
    let links = a2dp::Links { signalling, open_media: Box::new(move || open(10)), incoming: channels, patience, stop };
    let mut headset = None;
    let mut controls = None;
    let result = a2dp::run(links, name, hub, || {
        headset = Some(headset_session(state, addr, name, hub.clone(), stop.clone()));
        controls = Some(controls_session(state, addr, name, hub.clone(), stop.clone()));
        let mut sh = lock(state);
        if !sh.volume_set {
            // Not louder than the speakers were left.
            hub.set_volume(moorust_sound::speaker_volume().map_or(50, |(level, _)| level.clamp(0, 100) as u8));
            sh.volume_set = true;
        }
        let Some(a) = sh.audio.as_mut().filter(|a| Arc::ptr_eq(&a.stop, stop)) else { return };
        a.ready = true;
        let waiting = std::mem::take(&mut a.waiting);
        drop(sh);
        write_status(state);
        for r in waiting {
            let _ = r.send(Ok(format!("sound goes to {}", name)));
        }
    });
    // The microphone and the buttons go with the sound.
    for h in [headset, controls].into_iter().flatten() {
        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
    }
    result
}

/// The hands-free channel to a device whose sound is connected: the one it opened, else
/// ours to it. A device without it is only waited for.
fn headset_session(state: &State, addr: Addr, name: &str, hub: Arc<Hub>, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    let (state, name) = (state.clone(), name.to_string());
    thread::spawn(move || {
        let incoming = || {
            let mut sh = lock(&state);
            sh.handsfree.take().filter(|(a, _)| *a == addr).map(|(_, fd)| fd)
        };
        let (mut tries, mut next) = (0, std::time::Instant::now() + Duration::from_secs(2));
        while !stop.load(Ordering::Relaxed) {
            let mut channel = incoming();
            if channel.is_none() && tries < 3 && std::time::Instant::now() >= next {
                tries += 1;
                match sdp::query_handsfree(addr).and_then(|c| l2cap::rfcomm_connect(addr, c, Duration::from_secs(10))) {
                    Ok(c) => channel = Some(c),
                    Err(e) => log(&format!("{}: no microphone: {}", addr, e)),
                }
                next = std::time::Instant::now() + Duration::from_secs(10);
            }
            let Some(rfcomm) = channel else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            let links = hfp::Links { rfcomm, open_sco: Box::new(move || l2cap::sco_connect(addr, Duration::from_secs(5))), stop: &stop };
            if let Err(e) = hfp::run(links, &name, &hub) {
                log(&format!("{}: hands-free channel ended: {}", addr, e));
                next = std::time::Instant::now() + Duration::from_secs(10);
            }
        }
    })
}

/// The remote control channel: the one the earbuds opened, else ours to them.
fn controls_session(state: &State, addr: Addr, name: &str, hub: Arc<Hub>, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    let (state, name) = (state.clone(), name.to_string());
    thread::spawn(move || {
        // Most open it themselves right after the sound is connected.
        let (mut tries, mut next) = (0, std::time::Instant::now() + Duration::from_secs(3));
        while !stop.load(Ordering::Relaxed) {
            let mut channel = lock(&state).controls.take().filter(|(a, _)| *a == addr).map(|(_, fd)| fd);
            if channel.is_none() && tries < 2 && std::time::Instant::now() >= next {
                tries += 1;
                match l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_AVCTP, 0, l2cap::SECURITY_MEDIUM, Duration::from_secs(5)) {
                    Ok(c) => channel = Some(c),
                    Err(e) => log(&format!("{}: no remote control: {}", addr, e)),
                }
                next = std::time::Instant::now() + Duration::from_secs(10);
            }
            let Some(channel) = channel else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            if let Err(e) = avrcp::run(channel, &name, &hub, &stop) {
                log(&format!("{}: remote control ended: {}", addr, e));
            }
            next = std::time::Instant::now() + Duration::from_secs(10);
        }
    })
}

/// Earbuds open the remote control channel themselves.
fn listen_controls(state: State) {
    loop {
        match l2cap::listen(l2cap::PSM_AVCTP, l2cap::SECURITY_MEDIUM) {
            Ok(listener) => loop {
                match l2cap::accept(listener.as_raw_fd()) {
                    Ok((sock, addr)) => {
                        let refused = accept_audio(&Store::load(), &lock(&state).held, addr).err();
                        match refused {
                            None => lock(&state).controls = Some((addr, sock)),
                            Some(why) => log(&format!("{}: remote control channel, {}, refused", addr, why)),
                        }
                    }
                    Err(e) => {
                        log(&e);
                        break;
                    }
                }
            },
            Err(e) => log(&format!("cannot wait for remote controls: {}", e)),
        }
        thread::sleep(Duration::from_secs(30));
    }
}

/// Answer one device's service queries. Only paired devices get this far.
fn serve_records(sock: OwnedFd) {
    let fd = sock.as_raw_fd();
    for _ in 0..64 {
        let Ok(request) = l2cap::receive(fd, Some(Duration::from_secs(10))) else { return };
        let Some(answer) = (!request.is_empty()).then(|| sdp::answer(&request, hfp::CHANNEL, SDP_MTU)).flatten() else { return };
        if l2cap::send(fd, &answer).is_err() {
            return;
        }
    }
}

/// What we offer, for headsets that look before they call.
fn listen_records() {
    let serving = Arc::new(AtomicUsize::new(0));
    loop {
        match l2cap::listen(l2cap::PSM_SDP, l2cap::SECURITY_LOW) {
            Ok(listener) => loop {
                match l2cap::accept(listener.as_raw_fd()) {
                    Ok((sock, addr)) => {
                        if Store::load().device(addr).is_none() || serving.load(Ordering::Relaxed) >= 4 {
                            continue;
                        }
                        serving.fetch_add(1, Ordering::Relaxed);
                        let serving = serving.clone();
                        thread::spawn(move || {
                            serve_records(sock);
                            serving.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    Err(e) => {
                        log(&e);
                        break;
                    }
                }
            },
            Err(e) => log(&format!("cannot answer service queries: {}", e)),
        }
        thread::sleep(Duration::from_secs(30));
    }
}

/// Headsets open the hands-free channel themselves when they come back.
fn listen_handsfree(state: State) {
    let _ = Command::new("/bin/modprobe").args(["-q", "rfcomm"]).status();
    loop {
        match l2cap::rfcomm_listen(hfp::CHANNEL) {
            Ok(listener) => loop {
                match l2cap::rfcomm_accept(listener.as_raw_fd()) {
                    Ok((sock, addr)) => {
                        let refused = accept_audio(&Store::load(), &lock(&state).held, addr).err();
                        match refused {
                            None => lock(&state).handsfree = Some((addr, sock)),
                            Some(why) => log(&format!("{}: hands-free channel, {}, refused", addr, why)),
                        }
                    }
                    Err(e) => {
                        log(&e);
                        break;
                    }
                }
            },
            Err(e) => log(&format!("cannot wait for headsets: {}", e)),
        }
        thread::sleep(Duration::from_secs(30));
    }
}

/// `bt connect` for headphones and speakers.
fn audio_connect(state: &State, index: u16, addr: Addr) -> Result<String, String> {
    let mut m = Mgmt::open()?;
    let mut p = mgmt::addr_param(addr, AddrType::BrEdr);
    p.push(1);
    try_command(&mut m, "add device", mgmt::ADD_DEVICE, index, &p);
    let (tx, rx) = mpsc::channel();
    start_audio(state, addr, None, Some(tx));
    rx.recv_timeout(Duration::from_secs(40)).unwrap_or_else(|_| Err("no sound connection: the device did not answer in time".into()))
}

/// Audio devices open the signalling channel themselves when they come back.
fn listen_audio(state: State) {
    loop {
        match l2cap::listen(l2cap::PSM_AVDTP, l2cap::SECURITY_MEDIUM) {
            Ok(listener) => loop {
                match l2cap::accept(listener.as_raw_fd()) {
                    Ok((sock, addr)) => {
                        let refused = accept_audio(&Store::load(), &lock(&state).held, addr).err();
                        match refused {
                            None => start_audio(&state, addr, Some(sock), None),
                            Some(why) => log(&format!("{}: audio channel, {}, refused", addr, why)),
                        }
                    }
                    Err(e) => {
                        log(&e);
                        break;
                    }
                }
            },
            Err(e) => log(&format!("cannot wait for audio devices: {}", e)),
        }
        thread::sleep(Duration::from_secs(30));
    }
}

/// A paired audio device connected: if it does not open the stream itself, we do.
fn follow_up_audio(state: &State, addr: Addr) {
    let state = state.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(3));
        let wanted = {
            let sh = lock(&state);
            sh.connected.contains_key(&addr) && sh.audio.is_none() && accept_audio(&Store::load(), &sh.held, addr).is_ok()
        };
        if wanted {
            start_audio(&state, addr, None, None);
        }
    });
}

/// Try once to connect every paired classic input device; most are asleep and will call
/// us themselves on the next key press, which `listen` takes.
fn reconnect_all(state: &State) {
    let state = state.clone();
    thread::spawn(move || {
        let s = Store::load();
        // One audio device: the first that is not held.
        let audio = {
            let sh = lock(&state);
            s.devices.iter().find(|d| accept_audio(&s, &sh.held, d.addr).is_ok() && sh.audio.is_none()).map(|d| d.addr)
        };
        if let Some(addr) = audio {
            start_audio(&state, addr, None, None);
        }
        for d in s.devices.iter().filter(|d| !d.kind.is_le() && eir::is_input(&d.what) && s.hid(d.addr).is_some()) {
            let skip = {
                let sh = lock(&state);
                sh.sessions.contains(&d.addr) || sh.held.contains(&d.addr)
            };
            if !skip {
                if let Err(e) = hidp_connect(&state, d.addr, Duration::from_secs(5)) {
                    log(&format!("{}: not connected now ({}); it can connect by itself", d.addr, e));
                }
            }
        }
    });
}

/// An LE device: a GATT thread for as long as the link lasts.
fn start_gatt(state: &State, addr: Addr, kind: AddrType, reply: Option<mpsc::Sender<Result<String, String>>>) {
    let s = Store::load();
    let Some(device) = s.device(addr).cloned() else {
        if let Some(r) = reply {
            let _ = r.send(Err("not paired (bt pair first)".into()));
        }
        return;
    };
    {
        let mut sh = lock(state);
        if sh.held.contains(&addr) || !sh.sessions.insert(addr) {
            if let Some(r) = reply {
                let _ = r.send(Ok("already connected".into()));
            }
            return;
        }
    }
    let state = state.clone();
    let adapter = lock(&state).info.as_ref().map(|i| i.addr).unwrap_or_default();
    let name = if device.name.is_empty() { addr.to_string() } else { device.name.clone() };
    thread::spawn(move || {
        let st = state.clone();
        let result = hog::run(addr, kind, &name, adapter, move |r| {
            if r.is_ok() {
                write_status(&st);
            }
            if let Some(reply) = reply {
                // Only `bt connect` waits for an answer.
                if r.is_ok() && device.what == "other" {
                    if let Err(e) = Store::update(|s| s.mark_input(addr)) {
                        log(&format!("{}: {}", addr, e));
                    }
                }
                let _ = reply.send(r);
            }
        });
        log(&format!("{}: GATT session ended: {}", addr, result.err().unwrap_or_else(|| "link closed".into())));
        lock(&state).sessions.remove(&addr);
        write_status(&state);
    });
}

/// Both channels of a device that called are open: check again and hand them over. No
/// SDP query here: only a record cached by the user's own request is used.
fn incoming(state: &State, addr: Addr, ctrl: OwnedFd, intr: OwnedFd) {
    let store = Store::load();
    let result = {
        // Under the lock, so that a `bt disconnect` cannot slip in between.
        let mut sh = lock(state);
        accept_incoming(&store, &sh.held, addr).map_err(String::from).and_then(|(device, hid)| {
            let name = if device.name.is_empty() { addr.to_string() } else { device.name.clone() };
            l2cap::hidp_add(&ctrl, &intr, hid, &name)?;
            sh.sessions.insert(addr);
            Ok(name)
        })
    };
    match result {
        Ok(name) => {
            log(&format!("{}: {} reconnected as an input device", addr, name));
            write_status(state);
        }
        Err(e) => log(&format!("{}: {}", addr, e)),
    }
}

/// Classic HID devices reconnect to us: control channel first, then interrupt.
fn listen(state: State) {
    loop {
        let (ctrl, intr) = match (l2cap::listen(l2cap::PSM_HID_CONTROL, l2cap::SECURITY_MEDIUM), l2cap::listen(l2cap::PSM_HID_INTERRUPT, l2cap::SECURITY_MEDIUM)) {
            (Ok(c), Ok(i)) => (c, i),
            (Err(e), _) | (_, Err(e)) => {
                log(&format!("cannot wait for HID devices: {}", e));
                thread::sleep(Duration::from_secs(30));
                continue;
            }
        };
        let mut waiting: HashMap<Addr, OwnedFd> = HashMap::new();
        loop {
            let mut fds = [
                libc::pollfd { fd: ctrl.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: intr.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: two valid pollfds.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                continue;
            }
            if fds[0].revents != 0 {
                match l2cap::accept(ctrl.as_raw_fd()) {
                    Ok((sock, addr)) => {
                        let store = Store::load();
                        let refused = accept_incoming(&store, &lock(&state).held, addr).err();
                        match refused {
                            None => {
                                log(&format!("{}: HID control channel from the device", addr));
                                waiting.insert(addr, sock);
                            }
                            Some(why) => log(&format!("{}: {}, refused", addr, why)),
                        }
                    }
                    Err(e) => log(&e),
                }
            }
            if fds[1].revents != 0 {
                match l2cap::accept(intr.as_raw_fd()) {
                    Ok((sock, addr)) => match waiting.remove(&addr) {
                        Some(c) => {
                            let state = state.clone();
                            thread::spawn(move || incoming(&state, addr, c, sock));
                        }
                        None => log(&format!("{}: interrupt channel without control channel, refused", addr)),
                    },
                    Err(e) => log(&e),
                }
            }
            if fds.iter().any(|f| f.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
                break;
            }
        }
        thread::sleep(Duration::from_secs(5));
    }
}

/// Browsers are served once a headset is paired; machines without one are left alone.
fn serve_browsers() {
    thread::spawn(|| {
        while !Store::load().devices.iter().any(is_audio) {
            thread::sleep(Duration::from_secs(5));
        }
        if let Err(e) = bridge::start() {
            log(&format!("sound for browsers: {}", e));
        }
    });
}

/// One request from `bt`: "connect ADDR", "disconnect ADDR", "forget ADDR", "reload".
fn handle(state: &State, line: &str) -> Result<String, String> {
    let mut words = line.split_whitespace();
    let what = words.next().unwrap_or("");
    let index = lock(state).index.ok_or("no Bluetooth adapter")?;
    if what == "reload" {
        let mut m = Mgmt::open()?;
        load_keys(&mut m, index, state);
        if store::wanted_on() {
            reconnect_all(state);
        }
        return Ok("reloaded".into());
    }
    let addr = words.next().and_then(Addr::parse).ok_or("give an address like AA:BB:CC:DD:EE:FF")?;
    let device = Store::load().device(addr).cloned();
    match what {
        "connect" => {
            let device = device.ok_or("not paired (bt pair first)")?;
            lock(state).held.remove(&addr);
            if is_audio(&device) {
                audio_connect(state, index, addr)
            } else if device.what == "audio" {
                Err("this audio device was paired over Low Energy, which MooRust cannot play to: bt remove it, put it in pairing mode, and pair the entry marked bredr".into())
            } else if !eir::is_input(&device.what) && device.what != "other" {
                Err(format!("{} (this one is a {})", NOT_USABLE, device.what))
            } else if device.kind.is_le() {
                let mut m = Mgmt::open()?;
                let mut p = mgmt::addr_param(addr, device.kind);
                p.push(2);
                try_command(&mut m, "add device", mgmt::ADD_DEVICE, index, &p);
                let (tx, rx) = mpsc::channel();
                start_gatt(state, addr, device.kind, Some(tx));
                let r = rx.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| Ok("waiting for the device: it connects when it wakes up".into()));
                r.map_err(|e| if device.what == "other" && e == sdp::NO_HID { NOT_USABLE.into() } else { e })
            } else if lock(state).sessions.contains(&addr) {
                Ok("already connected".into())
            } else {
                match hidp_connect(state, addr, Duration::from_secs(15)) {
                    // A device of unknown kind with no HID service may be a speaker.
                    Err(e) if device.what == "other" && e == sdp::NO_HID => {
                        let r = audio_connect(state, index, addr);
                        if r.is_ok() {
                            Store::update(|s| s.mark_audio(addr))?;
                        }
                        r.map_err(|e| format!("{} ({})", NOT_USABLE, e))
                    }
                    r => r,
                }
            }
        }
        "disconnect" | "forget" => {
            {
                let mut sh = lock(state);
                sh.held.insert(addr);
                if let Some(a) = sh.audio.as_ref().filter(|a| a.addr == addr) {
                    a.stop.store(true, Ordering::Relaxed);
                }
            }
            let mut m = Mgmt::open()?;
            let kind = device.as_ref().map_or(AddrType::BrEdr, |d| d.kind);
            if what == "forget" && !kind.is_le() && lock(state).sessions.contains(&addr) {
                // Tells the device to forget us too.
                let _ = l2cap::hidp_remove(addr);
            }
            let _ = m.command(mgmt::REMOVE_DEVICE, index, &mgmt::addr_param(addr, kind));
            let r = m.command(mgmt::DISCONNECT, index, &mgmt::addr_param(addr, kind));
            lock(state).sessions.remove(&addr);
            write_status(state);
            match r {
                Ok(_) => Ok("disconnected".into()),
                Err(e) if what == "forget" => Ok(format!("not connected ({})", e)),
                Err(e) => Err(e),
            }
        }
        _ => Err(format!("unknown request '{}'", what)),
    }
}

fn control(state: State) {
    let _ = fs::remove_file(SOCKET);
    let listener = match UnixListener::bind(SOCKET) {
        Ok(l) => l,
        Err(e) => return log(&format!("{}: {}", SOCKET, e)),
    };
    // Root only: these requests change what may connect.
    let _ = fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o600));
    for stream in listener.incoming().flatten() {
        let state = state.clone();
        thread::spawn(move || {
            let mut line = String::new();
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut line).is_err() {
                return;
            }
            log(&format!("request: {}", line.trim()));
            let answer = match handle(&state, line.trim()) {
                Ok(t) => format!("ok {}\n", t),
                Err(e) => {
                    log(&format!("request failed: {}", e));
                    format!("error {}\n", e)
                }
            };
            let _ = (&stream).write_all(answer.as_bytes());
        });
    }
}

/// Ask the daemon; None when it does not run.
pub fn ask(request: &str) -> Option<Result<String, String>> {
    let mut stream = UnixStream::connect(SOCKET).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(90)));
    stream.write_all(format!("{}\n", request).as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).ok()?;
    let line = line.trim();
    Some(match line.split_once(' ').unwrap_or((line, "")) {
        ("ok", t) => Ok(t.to_string()),
        (_, t) if !t.is_empty() => Err(t.to_string()),
        _ => Err("no answer from the bluetooth daemon".into()),
    })
}

/// A saved key for this address (and side) that the new one differs from.
fn replaces_link_key(s: &Store, new: &LinkKey) -> bool {
    s.link_keys.iter().any(|k| k.addr == new.addr && k.value != new.value)
}

fn replaces_ltk(s: &Store, new: &Ltk) -> bool {
    let mut same = s.ltks.iter().filter(|k| k.addr == new.addr).peekable();
    same.peek().is_some() && !same.any(|k| k.value == new.value)
}

/// Put the saved keys back into the kernel and drop the link made with the new one.
fn refuse_key(m: &mut Mgmt, state: &State, index: u16, addr: Addr, kind: AddrType) {
    log(&format!("{}: new key outside a pairing, refused (bt remove, then bt pair)", addr));
    load_keys(m, index, state);
    try_command(m, "disconnect", mgmt::DISCONNECT, index, &mgmt::addr_param(addr, kind));
}

/// `bt pair` was killed before it could turn bondable off again.
fn keep_unbondable(state: State) {
    loop {
        thread::sleep(Duration::from_secs(5));
        let (index, bondable) = {
            let s = lock(&state);
            (s.index, s.info.as_ref().is_some_and(|i| i.current & mgmt::S_BONDABLE != 0))
        };
        if let (Some(index), true) = (index, bondable && !store::pairing_active(store::PAIRING)) {
            if let Ok(mut m) = Mgmt::open() {
                try_command(&mut m, "not bondable", mgmt::SET_BONDABLE, index, &[0]);
            }
        }
    }
}

fn on_event(m: &mut Mgmt, state: &State, index: u16, event: Event) {
    let ours = lock(state).index;
    match event {
        Event::IndexAdded if ours.is_none() => {
            log(&format!("adapter hci{} appeared", index));
            setup(m, index, state);
        }
        Event::IndexRemoved if ours == Some(index) => {
            log(&format!("adapter hci{} went away", index));
            {
                let mut s = lock(state);
                if let Some(a) = s.audio.take() {
                    a.stop.store(true, Ordering::Relaxed);
                }
                let (held, hub, volume_set) = (std::mem::take(&mut s.held), s.hub.take(), s.volume_set);
                *s = Shared { held, hub, volume_set, ..Shared::default() };
            }
            write_status(state);
            // Another adapter may still be there.
            if let Ok(list) = m.indexes() {
                if let Some(&i) = list.first() {
                    setup(m, i, state);
                }
            }
        }
        _ if ours != Some(index) => {}
        Event::NewSettings(settings) => {
            let was = lock(state).info.as_ref().is_some_and(|i| i.current & mgmt::S_POWERED != 0);
            if let Some(i) = lock(state).info.as_mut() {
                i.current = settings;
            }
            let now = settings & mgmt::S_POWERED != 0;
            if now != was {
                log(&format!("adapter {}", if now { "on" } else { "off" }));
                if now {
                    reconnect_all(state);
                }
            }
            write_status(state);
        }
        // Keys are saved by `bt pair` alone. Outside a pairing, a new key for a paired
        // device (a reset one, or someone posing as it) is not wanted.
        Event::NewLinkKey { key, .. } => {
            if !store::pairing_active(store::PAIRING) && replaces_link_key(&Store::load(), &key) {
                refuse_key(m, state, index, key.addr, key.kind);
            }
        }
        Event::NewLtk { key, .. } => {
            if !store::pairing_active(store::PAIRING) && replaces_ltk(&Store::load(), &key) {
                refuse_key(m, state, index, key.addr, key.kind);
            }
        }
        Event::Connected { addr, kind, .. } => {
            log(&format!("{}: connected ({})", addr, kind.name()));
            lock(state).connected.insert(addr, kind);
            write_status(state);
            if kind.is_le() && Store::load().device(addr).is_some_and(|d| eir::is_input(&d.what)) {
                start_gatt(state, addr, kind, None);
            }
            if !kind.is_le() && Store::load().device(addr).is_some_and(is_audio) {
                follow_up_audio(state, addr);
            }
        }
        Event::Disconnected { addr, kind, reason } => {
            log(&format!("{}: disconnected ({}, reason {})", addr, kind.name(), reason));
            let mut s = lock(state);
            s.connected.remove(&addr);
            if !kind.is_le() {
                s.sessions.remove(&addr);
                if let Some(a) = s.audio.as_ref().filter(|a| a.addr == addr) {
                    a.stop.store(true, Ordering::Relaxed);
                }
            }
            drop(s);
            write_status(state);
        }
        Event::ConnectFailed { addr, status, .. } => log(&format!("{}: connection failed: {}", addr, mgmt::status_text(status))),
        Event::AuthFailed { addr, status, .. } => log(&format!("{}: authentication failed: {}", addr, mgmt::status_text(status))),
        Event::Unpaired { addr, .. } => log(&format!("{}: unpaired", addr)),
        Event::PinRequest { addr, .. } | Event::ConfirmRequest { addr, .. } | Event::PasskeyRequest { addr, .. } | Event::PasskeyNotify { addr, .. } => {
            log(&format!("{}: pairing question (answered by bt pair, if it runs)", addr))
        }
        // Identity keys are saved by `bt pair` too; they never go to the log.
        Event::NewIrk { .. } => {}
        Event::Found { .. } | Event::Discovering { .. } | Event::Complete { .. } | Event::Status { .. } => {}
        other => log(&format!("event {:?}", other)),
    }
}

pub fn run() -> Result<(), String> {
    log("bluetooth daemon starting");
    let _ = fs::remove_file(bridge::READY);
    // uhid has no device node until loaded; hidp would load on demand, but say it now.
    let _ = Command::new("/bin/modprobe").args(["-q", "uhid", "hidp"]).status();
    let state: State = Arc::default();
    let hub = Hub::new(50, Some(moorust_sound::bluetooth::ROUTE));
    match hub.listen(moorust_sound::bluetooth::SOCKET) {
        Ok(()) => {
            lock(&state).hub = Some(hub);
            serve_browsers();
        }
        Err(e) => log(&format!("sound: {}", e)),
    }
    write_status(&state);
    {
        let s = state.clone();
        thread::spawn(move || control(s));
        let s = state.clone();
        thread::spawn(move || listen(s));
        let s = state.clone();
        thread::spawn(move || listen_audio(s));
        let s = state.clone();
        thread::spawn(move || listen_handsfree(s));
        thread::spawn(listen_records);
        let s = state.clone();
        thread::spawn(move || listen_controls(s));
        let s = state.clone();
        thread::spawn(move || keep_unbondable(s));
    }
    loop {
        let mut m = match Mgmt::open() {
            Ok(m) => m,
            Err(e) => {
                log(&e);
                thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        match m.indexes() {
            Ok(list) => match list.first() {
                Some(&i) => setup(&mut m, i, &state),
                None => log("no adapter yet; waiting for one"),
            },
            Err(e) => log(&format!("adapter list: {}", e)),
        }
        while let Some((index, event)) = m.next(None) {
            on_event(&mut m, &state, index, event);
        }
        log("lost the control channel; opening it again");
        thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keys_for_paired_devices() {
        let a = Addr([1; 6]);
        let link = |value| LinkKey { addr: a, kind: AddrType::BrEdr, key_type: 4, value: [value; 16], pin_len: 0 };
        let ltk = |central, value| Ltk { addr: a, kind: AddrType::LePublic, key_type: 0, central, size: 16, ediv: 0, rand: 0, value: [value; 16] };
        let mut s = Store::default();
        assert!(!replaces_link_key(&s, &link(1)) && !replaces_ltk(&s, &ltk(0, 1)));
        s.add_link_key(link(1));
        s.add_ltk(ltk(0, 1));
        s.add_ltk(ltk(1, 2));
        // The same key told again is no change.
        assert!(!replaces_link_key(&s, &link(1)) && !replaces_ltk(&s, &ltk(1, 2)));
        assert!(replaces_link_key(&s, &link(3)) && replaces_ltk(&s, &ltk(0, 3)));
    }

    #[test]
    fn who_may_get_our_sound() {
        let a = Addr([1; 6]);
        let device = |kind, what: &str| Device { addr: a, kind, what: what.into(), name: "x".into() };
        let mut s = Store::default();
        let mut held = HashSet::new();
        assert_eq!(accept_audio(&s, &held, a), Err("not paired"));
        s.devices = vec![device(AddrType::BrEdr, "audio")];
        assert!(accept_audio(&s, &held, a).is_ok());
        for (kind, what) in [(AddrType::LePublic, "audio"), (AddrType::BrEdr, "phone"), (AddrType::BrEdr, "keyboard"), (AddrType::BrEdr, "other")] {
            s.devices = vec![device(kind, what)];
            assert!(accept_audio(&s, &held, a).is_err(), "{}", what);
        }
        s.devices = vec![device(AddrType::BrEdr, "audio")];
        held.insert(a);
        assert!(accept_audio(&s, &held, a).is_err());
    }

    #[test]
    fn who_may_connect_by_itself() {
        let a = Addr([1; 6]);
        let device = |kind, what: &str| Device { addr: a, kind, what: what.into(), name: "x".into() };
        let mut s = Store::default();
        let mut held = HashSet::new();
        // Not paired, even with a HID record.
        s.add_hid(Hid { addr: a, ..Hid::default() });
        assert!(accept_incoming(&s, &held, a).is_err());
        for what in ["keyboard", "mouse", "gamepad", "joystick", "input"] {
            s.devices = vec![device(AddrType::BrEdr, what)];
            assert!(accept_incoming(&s, &held, a).is_ok(), "{}", what);
        }
        // Bonded devices that are no input devices, whatever record they have.
        for what in ["phone", "audio", "computer", "other", ""] {
            s.devices = vec![device(AddrType::BrEdr, what)];
            assert_eq!(accept_incoming(&s, &held, a).unwrap_err(), "not an input device");
        }
        // Paired over LE only.
        s.devices = vec![device(AddrType::LePublic, "keyboard")];
        assert!(accept_incoming(&s, &held, a).is_err());
        s.devices = vec![device(AddrType::BrEdr, "keyboard")];
        held.insert(a);
        assert!(accept_incoming(&s, &held, a).unwrap_err().starts_with("disconnected"));
        held.clear();
        s.hids.clear();
        assert!(accept_incoming(&s, &held, a).unwrap_err().starts_with("no HID record"));
    }
}
