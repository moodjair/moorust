//! `bt`: Bluetooth keyboards, mice, game controllers, headphones and speakers, without
//! BlueZ. The kernel does the radio work; we talk to it through its management interface
//! (pairing, keys), L2CAP + HIDP (classic HID), GATT + uhid (LE HID), AVDTP with SBC
//! (A2DP, listening), the Hands-Free Profile (a headset's microphone) and AVRCP (its
//! buttons).

mod a2dp;
mod att;
mod avdtp;
mod avrcp;
mod bridge;
mod daemon;
mod eir;
mod hfp;
mod hog;
mod hub;
mod l2cap;
mod mgmt;
mod resample;
mod sbc;
mod sdp;
mod store;
mod uhid;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mgmt::{Addr, AddrType, Event, Mgmt};
use store::{Device, Store};

const USAGE: &str = "usage:
  bt status                 the adapter and what is connected
  bt on | off               switch Bluetooth on or off (remembered)
  bt scan [SECONDS]         look for devices (10 s): address, type, kind, signal, name
  bt pair ADDRESS           pair (type or compare the number shown; answer y or n)
  bt connect ADDRESS        use a paired device now
  bt disconnect ADDRESS     let go of it until the next bt connect
  bt remove ADDRESS         forget a paired device
  bt list                   paired devices
  bt audio-test FILE [SECONDS [AFTER]]
                            no radio: take sound as the earbuds would, SBC into FILE
                            (their microphone hears 1 kHz; the voice link's sound
                            goes into FILE.voice; a word in FILE.tap taps their
                            buttons: play, next, previous, up, down);
                            browsers stay served for AFTER seconds once they are gone
Logs: /var/log/bluetooth.log";

/// Devices seen by the last `bt scan`: ADDRESS TYPE KIND SIGNAL NAME.
const FOUND: &str = "/run/bluetooth.found";
const LOG: &str = "/var/log/bluetooth.log";

static DAEMON: AtomicBool = AtomicBool::new(false);

/// One line for /var/log/bluetooth.log: the daemon's output goes there already (init
/// sends it), the commands append themselves.
pub fn log(text: &str) {
    let up = fs::read_to_string("/proc/uptime").ok().and_then(|u| u.split('.').next()?.parse::<u64>().ok()).unwrap_or(0);
    if DAEMON.load(Ordering::Relaxed) {
        println!("[bt +{}s] {}", up, text);
    } else if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(LOG) {
        let _ = writeln!(f, "[bt cmd +{}s] {}", up, text);
    }
}

fn require_root() -> Result<(), String> {
    // SAFETY: plain getter.
    if unsafe { libc::geteuid() } != 0 {
        return Err("this needs root (sudo bt ...)".into());
    }
    Ok(())
}

fn random_digits(n: usize) -> String {
    let mut b = vec![0u8; n];
    // SAFETY: the buffer is valid for its length.
    unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    b.iter().map(|x| char::from(b'0' + x % 10)).collect()
}

fn adapter() -> Result<(Mgmt, u16, mgmt::Info), String> {
    let mut m = Mgmt::open()?;
    let (index, info) = m.first()?;
    Ok((m, index, info))
}

fn powered_adapter() -> Result<(Mgmt, u16, mgmt::Info), String> {
    let (m, index, info) = adapter()?;
    if info.current & mgmt::S_POWERED == 0 {
        return Err("Bluetooth is off (bt on)".into());
    }
    Ok((m, index, info))
}

fn status() -> Result<(), String> {
    let mut m = Mgmt::open()?;
    let list = m.indexes()?;
    if list.is_empty() {
        println!("no Bluetooth adapter (see: dmesg)");
    }
    for index in list {
        let i = m.info(index)?;
        let mut what = Vec::new();
        if i.supported & mgmt::S_BREDR != 0 {
            what.push("classic");
        }
        if i.supported & mgmt::S_LE != 0 {
            what.push("LE");
        }
        println!("hci{} {} \"{}\" {}  ({})", index, i.addr, i.name, if i.current & mgmt::S_POWERED != 0 { "on" } else { "off" }, what.join(" + "));
    }
    match fs::read_to_string(daemon::STATUS) {
        Ok(s) => {
            for line in s.lines().filter(|l| l.starts_with("device ")) {
                println!("{}", &line[7..]);
            }
        }
        Err(_) => println!("daemon: not running{}", if fs::metadata(store::DIR).is_ok() { "" } else { " (bt on starts it)" }),
    }
    Ok(())
}

fn switch(on: bool) -> Result<(), String> {
    require_root()?;
    store::set_wanted(on)?;
    if on {
        daemon::unblock();
    }
    match adapter() {
        Ok((mut m, index, _)) => {
            daemon::power(&mut m, index, on)?;
            println!("bt: Bluetooth is {}", if on { "on" } else { "off" });
        }
        Err(e) => println!("bt: {} ({}); it switches on when one appears", if on { "remembered" } else { "off" }, e),
    }
    log(&format!("bt {}", if on { "on" } else { "off" }));
    Ok(())
}

#[derive(Clone, Debug, Default)]
struct Found {
    kind: AddrType,
    rssi: i8,
    eir: eir::Eir,
    /// Heard as classic headphones: that is the side to pair, even if it also does LE.
    classic_audio: bool,
}

fn scan(seconds: u64) -> Result<Vec<(Addr, Found)>, String> {
    require_root()?;
    let (mut m, index, info) = powered_adapter()?;
    let kinds = (if info.current & mgmt::S_BREDR != 0 { 1 } else { 0 }) | (if info.current & mgmt::S_LE != 0 { 6 } else { 0 });
    let start = |m: &mut Mgmt| m.command(mgmt::START_DISCOVERY, index, &[kinds]);
    if let Err(e) = start(&mut m) {
        // Still searching from before (a scan cut short): start over.
        let _ = m.command(mgmt::STOP_DISCOVERY, index, &[kinds]);
        start(&mut m).map_err(|_| format!("cannot search: {}", e))?;
    }
    log(&format!("scanning for {} s", seconds));
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut seen: BTreeMap<Addr, Found> = BTreeMap::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Some((i, event)) = m.next(Some(left)) else { continue };
        if i != index {
            continue;
        }
        match event {
            Event::Found { addr, kind, rssi, flags, eir: raw } => {
                let new = eir::parse(&raw);
                let f = seen.entry(addr).or_default();
                f.kind = kind;
                f.rssi = rssi;
                if new.name.is_some() {
                    f.eir.name = new.name;
                }
                f.eir.class = new.class.or(f.eir.class);
                f.eir.appearance = new.appearance.or(f.eir.appearance);
                f.eir.uuid16.extend(new.uuid16);
                f.classic_audio |= !kind.is_le() && eir::kind(f.eir.class, None, &f.eir.uuid16) == "audio";
                if f.classic_audio {
                    f.kind = AddrType::BrEdr;
                }
                // Flag 1: the kernel asks whether to look up the name (classic devices).
                if flags & 1 != 0 {
                    let mut p = mgmt::addr_param(addr, kind);
                    p.push(f.eir.name.is_some() as u8);
                    let _ = m.send(mgmt::CONFIRM_NAME, index, &p);
                }
            }
            // One round of searching is over: search again for the time that is left.
            Event::Discovering { on: false, .. } if left > Duration::from_secs(2) => {
                let _ = start(&mut m);
            }
            _ => {}
        }
    }
    let _ = m.command(mgmt::STOP_DISCOVERY, index, &[kinds]);
    let list: Vec<(Addr, Found)> = seen.into_iter().collect();
    let text: String = list.iter().map(|(a, f)| format!("{} {} {} {} {}\n", a, f.kind.name(), what(f), f.rssi, f.eir.name.clone().unwrap_or_default())).collect();
    let _ = fs::write(FOUND, text);
    log(&format!("scan found {} devices", list.len()));
    Ok(list)
}

fn what(f: &Found) -> &'static str {
    eir::kind(f.eir.class, f.eir.appearance, &f.eir.uuid16)
}

/// The table of `bt scan` and `bt list`: the name last, as it may hold spaces.
fn row(addr: &str, kind: &str, what: &str, state: &str, name: &str) -> String {
    format!("{:<17}  {:<9}  {:<8}  {:<9}  {}", addr, kind, what, state, name)
}

/// What the last scan (or the saved pairings) say about an address.
fn known(addr: Addr) -> Option<Device> {
    let text = fs::read_to_string(FOUND).unwrap_or_default();
    let from_scan = text.lines().find_map(|l| {
        let mut f = l.splitn(5, ' ');
        (Addr::parse(f.next()?)? == addr).then_some(())?;
        let kind = AddrType::parse(f.next()?)?;
        let what = f.next()?.to_string();
        f.next()?;
        Some(Device { addr, kind, what, name: f.next().unwrap_or("").to_string() })
    });
    from_scan.or_else(|| Store::load().device(addr).cloned())
}

/// How long a yes/no question waits during pairing: less than the 30 seconds after which
/// the link gives up on its own.
const CONFIRM_WAIT: Duration = Duration::from_secs(25);

/// One line from `fd`; empty when none was finished within `wait`. Read byte by byte, so
/// that nothing after it is taken.
fn line_within(fd: i32, wait: Duration) -> String {
    let end = Instant::now() + wait;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < 64 {
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let left = end.saturating_duration_since(Instant::now());
        // SAFETY: one valid pollfd.
        if left.is_zero() || unsafe { libc::poll(&mut p, 1, left.as_millis() as i32) } <= 0 {
            return String::new();
        }
        // SAFETY: reading one byte into a one byte buffer.
        if unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) } != 1 {
            return String::new();
        }
        if byte[0] == b'\n' {
            return String::from_utf8_lossy(&line).into_owned();
        }
        line.push(byte[0]);
    }
    String::new()
}

/// Only a clear yes counts: silence, end of input and anything else mean no.
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The whole audio path with a stand-in for the earbuds: programs play into it as they
/// would to real ones, and the SBC frames end up in a file.
fn audio_test(file: &str, seconds: u64, after: u64) -> Result<(), String> {
    require_root()?;
    if daemon::ask("reload").is_some() {
        return Err("the Bluetooth daemon runs (bt off does not stop it): audio-test is for a machine without one".into());
    }
    // SAFETY: a program that goes away mid-sentence must not end us.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let mut record = fs::File::create(file).map_err(|e| format!("{}: {}", file, e))?;
    let hub = hub::Hub::new(100, Some(moorust_sound::bluetooth::ROUTE));
    hub.listen(moorust_sound::bluetooth::SOCKET)?;
    if let Err(e) = bridge::start() {
        println!("bt: browsers are not served: {}", e);
    }
    let (signalling, their_signalling) = a2dp::socket_pair()?;
    let (media, their_media) = a2dp::socket_pair()?;
    let (stop, sink_stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let (_none, incoming) = std::sync::mpsc::channel();
    let mut media = Some(media);
    let voice_file = format!("{}.voice", file);
    let mut voice = fs::File::create(&voice_file).map_err(|e| format!("{}: {}", voice_file, e))?;
    let (rfcomm, their_rfcomm) = a2dp::socket_pair()?;
    let (voice_links, their_voice_links) = std::sync::mpsc::channel();
    let (buttons, their_buttons) = a2dp::socket_pair()?;
    // The daemon loads this at its start; the buttons need it here too.
    let _ = std::process::Command::new("/bin/modprobe").args(["-q", "uhid"]).status();
    let taps = format!("{}.tap", file);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| hfp::fake_headset(their_rfcomm, their_voice_links, &mut voice, &sink_stop));
        let open_sco = Box::new(move || {
            let (ours, theirs) = a2dp::socket_pair()?;
            voice_links.send(theirs).map_err(|e| e.to_string())?;
            Ok((ours, 48))
        });
        let (hub_ref, stop_ref) = (&hub, &stop);
        scope.spawn(move || {
            if let Err(e) = hfp::run(hfp::Links { rfcomm, open_sco, stop: stop_ref }, "audio-test", hub_ref) {
                println!("bt: headset: {}", e);
            }
        });
        scope.spawn(|| a2dp::fake_sink(their_signalling, their_media, &mut record, &sink_stop));
        scope.spawn(|| avrcp::fake_buttons(their_buttons, &taps, &sink_stop));
        scope.spawn(move || {
            if let Err(e) = avrcp::run(buttons, "audio-test", hub_ref, stop_ref) {
                println!("bt: buttons: {}", e);
            }
        });
        scope.spawn(|| {
            std::thread::sleep(Duration::from_secs(seconds));
            stop.store(true, Ordering::Relaxed);
        });
        let links = a2dp::Links { signalling, open_media: Box::new(move || media.take().ok_or_else(|| "opened twice".into())), incoming, patience: Duration::ZERO, stop: &stop };
        let r = a2dp::run(links, "audio-test", &hub, || println!("bt: sound goes to {} for {} s", file, seconds));
        std::thread::sleep(Duration::from_millis(100));
        sink_stop.store(true, Ordering::Relaxed);
        r
    });
    // The earbuds are gone; what browsers play comes out of the speakers from here on.
    std::thread::sleep(Duration::from_secs(after));
    let _ = fs::remove_file(moorust_sound::bluetooth::SOCKET);
    let _ = fs::remove_file(bridge::READY);
    result.map_err(|e| e.to_string())
}

/// Print a question (a line of its own, which the desktop reads too) and wait for y/n.
fn ask_yes(question: &str, wait: Duration) -> bool {
    println!("{}  [y/N]", question);
    let _ = std::io::stdout().flush();
    is_yes(&line_within(0, wait))
}

/// Why the keys of a finished pairing must not be saved, if so: `addr` is what was paired,
/// `id` the identity address the device claims.
fn refusal(old: &Store, addr: Addr, id: Addr, new: &Store) -> Option<String> {
    if id != addr && old.knows(id) {
        return Some(format!("the device calls itself {}, which is already paired (if it is the same one: bt remove {}, then pair again)", id, id));
    }
    if old.downgrades(id, &new.link_keys, &new.ltks) {
        return Some(format!("{} was paired with a code and now pairs without one (to accept that: bt remove {}, then pair again)", id, id));
    }
    None
}

/// Drop from the kernel what a refused pairing left there, then have the daemon load the
/// saved keys again.
fn discard(m: &mut Mgmt, index: u16, devices: &[(Addr, AddrType)]) {
    for &(addr, kind) in devices {
        let mut p = mgmt::addr_param(addr, kind);
        p.push(1);
        if let Err(e) = m.command(mgmt::UNPAIR_DEVICE, index, &p) {
            log(&format!("{}: unpair: {}", addr, e));
        }
    }
    let _ = daemon::ask("reload");
}

fn pair(addr: Addr) -> Result<(), String> {
    require_root()?;
    let device = match known(addr) {
        Some(d) => d,
        None => {
            println!("bt: looking for {} (put it in pairing mode)...", addr);
            let list = scan(10)?;
            let (_, f) = list.iter().find(|(a, _)| *a == addr).ok_or("not found: is it in pairing mode and close by?")?;
            Device { addr, kind: f.kind, what: what(f).into(), name: f.eir.name.clone().unwrap_or_default() }
        }
    };
    let pairing = store::pairing_lock(store::PAIRING).ok_or("another pairing is running")?;
    let (mut m, index, _) = powered_adapter()?;
    let keyboard = device.what == "keyboard";
    println!("bt: pairing with {} {} ({})...", addr, device.name, device.what);
    log(&format!("pairing with {} ({}, {}, {})", addr, device.kind.name(), device.what, device.name));
    let mut params = mgmt::addr_param(addr, device.kind);
    params.push(mgmt::IO_KEYBOARD_DISPLAY);
    let mut identity = (addr, device.kind);
    let mut keys = Store::default();
    let interactive = std::io::stdin().is_terminal();
    // The user agreed to a keyboard without a code; the user said no.
    let (mut approved, mut refused) = (false, false);
    // Bondable only while pairing (the daemon turns it off if we are killed).
    m.set(mgmt::SET_BONDABLE, index, true)?;
    let result = m.command_with(mgmt::PAIR_DEVICE, index, &params, Duration::from_secs(120), |m, _, event| match event {
        Event::PinRequest { addr: a, kind, secure } if *a == addr => {
            // Old (before 2.1) devices: a keyboard gets a PIN typed on it, the rest "0000".
            let pin = if keyboard { random_digits(if *secure { 16 } else { 6 }) } else { "0000".into() };
            if keyboard {
                println!("pin: {}  (type it on the keyboard, then press Enter)", pin);
            }
            log(&format!("{}: PIN asked{}", a, if keyboard { ", shown to type on the keyboard" } else { ", sent 0000" }));
            let _ = m.send(mgmt::PIN_CODE_REPLY, index, &mgmt::pin_reply(*a, *kind, &pin));
        }
        Event::ConfirmRequest { addr: a, kind, hint, value } if *a == addr => {
            // Hint 0: a number to compare, which the user must confirm. Otherwise there
            // is no code at all ("Just Works"): expected of mice and gamepads, not of
            // keyboards, which can take one.
            let yes = if *hint == 0 {
                ask_yes(&format!("confirm: {:06}  does the device show this same number?", value), CONFIRM_WAIT)
            } else if keyboard {
                approved = ask_yes("justworks: this keyboard wants to pair without a code. Pair anyway?", CONFIRM_WAIT);
                approved
            } else {
                true
            };
            refused |= !yes;
            log(&format!("{}: confirmation asked (hint {}), {}", a, hint, if yes { "accepted" } else { "refused" }));
            let reply = if yes { mgmt::USER_CONFIRM_REPLY } else { mgmt::USER_CONFIRM_NEG_REPLY };
            let _ = m.send(reply, index, &mgmt::addr_param(*a, *kind));
        }
        Event::PasskeyRequest { addr: a, kind } if *a == addr => {
            log(&format!("{}: the device shows a passkey to type here", a));
            let mut line = String::new();
            if interactive {
                print!("passkey shown on the device: ");
                let _ = std::io::stdout().flush();
                let _ = std::io::stdin().lock().read_line(&mut line);
            }
            let mut p = mgmt::addr_param(*a, *kind);
            match line.trim().parse::<u32>() {
                Ok(n) => {
                    p.extend(n.to_le_bytes());
                    let _ = m.send(mgmt::USER_PASSKEY_REPLY, index, &p);
                }
                Err(_) => {
                    let _ = m.send(mgmt::USER_PASSKEY_REPLY + 1, index, &p);
                }
            }
        }
        Event::PasskeyNotify { addr: a, passkey, entered, .. } if *a == addr => {
            if *entered == 0 {
                println!("passkey: {:06}  (type it on the keyboard, then press Enter)", passkey);
                log(&format!("{}: passkey shown", a));
            } else {
                println!("typed: {} digits", entered);
            }
            let _ = std::io::stdout().flush();
        }
        Event::NewLinkKey { key, .. } if key.addr == addr => keys.add_link_key(key.clone()),
        Event::NewLtk { key, .. } => keys.add_ltk(key.clone()),
        Event::NewIrk { random, key, .. } => {
            if *random == addr {
                identity = (key.addr, key.kind);
            }
            keys.add_irk(key.clone());
        }
        Event::AuthFailed { addr: a, status, .. } if *a == addr => log(&format!("{}: authentication failed: {}", a, mgmt::status_text(*status))),
        _ => {}
    });
    if let Err(e) = m.set(mgmt::SET_BONDABLE, index, false) {
        log(&format!("bondable off: {}", e));
    }
    if refused {
        discard(&mut m, index, &[(addr, device.kind)]);
        log(&format!("{}: pairing refused by the user", addr));
        return Err("pairing refused".into());
    }
    match result {
        Ok(_) => {}
        Err(e) if Mgmt::failed_with(&e, mgmt::STATUS_ALREADY_PAIRED) => println!("bt: already paired"),
        Err(e) => {
            log(&format!("{}: pairing failed: {}", addr, e));
            return Err(format!("pairing failed: {}", e));
        }
    }
    // LE keys belong to the identity address, when the device told us one.
    let (id, kind) = identity;
    keys.ltks.retain(|k| k.addr == id || k.addr == addr);
    let claimed = [(addr, device.kind), (id, kind)];
    let claimed = if id == addr { &claimed[..1] } else { &claimed[..] };
    if let Some(why) = refusal(&Store::load(), addr, id, &keys) {
        discard(&mut m, index, claimed);
        log(&format!("{}: pairing refused: {}", addr, why));
        return Err(format!("pairing refused: {}", why));
    }
    // The kernel accepts "Just Works" on classic links without asking, so look at what
    // kind of keys came out.
    let without_code = keys.link_keys.iter().any(|k| k.just_works()) || keys.ltks.iter().any(|k| k.just_works());
    let with_code = keys.link_keys.iter().any(|k| k.authenticated()) || keys.ltks.iter().any(|k| k.authenticated());
    if keyboard && without_code && !with_code && !approved {
        let question = "justworks: this keyboard paired without a code, so it may not be the one you think. Keep it?";
        if !ask_yes(question, Duration::from_secs(60)) {
            discard(&mut m, index, claimed);
            log(&format!("{}: keyboard without a code, not kept", addr));
            return Err("pairing refused: the keyboard used no code".into());
        }
    }
    let saved = Store::update(|s| {
        for k in keys.link_keys {
            s.add_link_key(k);
        }
        for k in keys.ltks {
            s.add_ltk(k);
        }
        for k in keys.irks.into_iter().filter(|k| k.addr == id) {
            s.add_irk(k);
        }
        s.add_device(Device { addr: id, kind, what: device.what.clone(), name: device.name.clone() });
    });
    saved?;
    drop(pairing);
    log(&format!("{}: paired (saved as {})", addr, id));
    println!("bt: paired with {}", id);
    if !eir::is_input(&device.what) && device.what != "other" && device.what != "audio" {
        println!("bt: paired, but this {} is {}", device.what, daemon::NOT_USABLE);
    } else {
        match daemon::ask(&format!("connect {}", id)) {
            Some(Ok(t)) => println!("bt: {}", t),
            // Nothing to wake it for.
            Some(Err(e)) if e.starts_with(daemon::NOT_USABLE) => println!("bt: paired, but {}", e),
            Some(Err(e)) => println!("bt: paired, but not connected: {}\nbt: wake it and run: bt connect {}", e, id),
            None => println!("bt: the Bluetooth daemon is not running (bt on starts it)"),
        }
    }
    Ok(())
}

fn connect(addr: Addr) -> Result<(), String> {
    require_root()?;
    match daemon::ask(&format!("connect {}", addr)) {
        Some(r) => println!("bt: {}", r?),
        None => return Err("the Bluetooth daemon is not running (bt on starts it)".into()),
    }
    Ok(())
}

fn disconnect(addr: Addr) -> Result<(), String> {
    require_root()?;
    if let Some(r) = daemon::ask(&format!("disconnect {}", addr)) {
        println!("bt: {}", r?);
        return Ok(());
    }
    let (mut m, index, _) = adapter()?;
    let kind = known(addr).map_or(AddrType::BrEdr, |d| d.kind);
    m.command(mgmt::DISCONNECT, index, &mgmt::addr_param(addr, kind))?;
    println!("bt: disconnected");
    Ok(())
}

fn remove(addr: Addr) -> Result<(), String> {
    require_root()?;
    let kind = Store::load().device(addr).map(|d| d.kind).or_else(|| known(addr).map(|d| d.kind)).unwrap_or_default();
    let _ = daemon::ask(&format!("forget {}", addr));
    if let Ok((mut m, index, _)) = adapter() {
        let mut p = mgmt::addr_param(addr, kind);
        p.push(1);
        if let Err(e) = m.command(mgmt::UNPAIR_DEVICE, index, &p) {
            log(&format!("{}: unpair: {}", addr, e));
        }
        let _ = m.command(mgmt::REMOVE_DEVICE, index, &mgmt::addr_param(addr, kind));
    }
    let mut known_here = false;
    Store::update(|s| known_here = s.remove(addr))?;
    log(&format!("{}: removed", addr));
    if known_here {
        println!("bt: forgot {}", addr);
        Ok(())
    } else {
        Err(format!("{} was not paired", addr))
    }
}

fn list() -> Result<(), String> {
    require_root()?;
    let status = fs::read_to_string(daemon::STATUS).unwrap_or_default();
    let state = |a: Addr| {
        status.lines().find_map(|l| {
            let mut f = l.split_whitespace();
            (f.next() == Some("device") && f.next() == Some(&a.to_string())).then(|| f.nth(1).unwrap_or("connected").to_string())
        })
    };
    println!("{}", row("ADDRESS", "TYPE", "KIND", "STATE", "NAME"));
    for d in Store::load().devices {
        println!("{}", row(&d.addr.to_string(), d.kind.name(), &d.what, &state(d.addr).unwrap_or_else(|| "paired".into()), &d.name));
    }
    Ok(())
}

fn address(args: &[String]) -> Result<Addr, String> {
    args.first().and_then(|a| Addr::parse(a)).ok_or_else(|| "give an address like AA:BB:CC:DD:EE:FF".into())
}

fn main() {
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        None | Some("status") => status(),
        Some("on") => switch(true),
        Some("off") => switch(false),
        Some("scan") => rest.first().map_or(Ok(10), |s| s.parse::<u64>().map_err(|_| USAGE.to_string())).and_then(|secs| {
            let list = scan(secs.clamp(1, 120))?;
            println!("{}", row("ADDRESS", "TYPE", "KIND", "SIGNAL", "NAME"));
            for (a, f) in &list {
                println!("{}", row(&a.to_string(), f.kind.name(), what(f), &f.rssi.to_string(), f.eir.name.as_deref().unwrap_or("")));
            }
            Ok(())
        }),
        Some("pair") => address(rest).and_then(pair),
        Some("connect") => address(rest).and_then(connect),
        Some("disconnect") => address(rest).and_then(disconnect),
        Some("remove") => address(rest).and_then(remove),
        Some("list") => list(),
        Some("audio-test") => match rest.first() {
            Some(file) => {
                let number = |i: usize| rest.get(i).and_then(|s| s.parse().ok());
                audio_test(file, number(1).unwrap_or(10), number(2).unwrap_or(0))
            }
            None => Err(USAGE.into()),
        },
        Some("daemon") => {
            DAEMON.store(true, Ordering::Relaxed);
            // Programs come and go on our sockets: a closed one is an error, not our end.
            // SAFETY: ignoring a signal.
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
            daemon::run()
        }
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("bt: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mgmt::{LinkKey, Ltk};
    use std::os::fd::AsRawFd;

    #[test]
    fn only_a_clear_yes() {
        assert!(is_yes("y") && is_yes(" Yes\r"));
        for no in ["", "n", "no", "yess", "password1"] {
            assert!(!is_yes(no), "{}", no);
        }
    }

    #[test]
    fn answer_lines() {
        let (r, mut w) = std::io::pipe().unwrap();
        w.write_all(b"yes\nno\npart").unwrap();
        let wait = Duration::from_millis(50);
        assert_eq!(line_within(r.as_raw_fd(), wait), "yes");
        assert_eq!(line_within(r.as_raw_fd(), wait), "no");
        // Unfinished, then silent, then closed: no answer.
        assert_eq!(line_within(r.as_raw_fd(), wait), "");
        drop(w);
        assert_eq!(line_within(r.as_raw_fd(), wait), "");
    }

    #[test]
    fn no_taking_over_another_record() {
        let (a, b) = (Addr([1; 6]), Addr([2; 6]));
        let mut old = Store::default();
        old.add_device(Device { addr: b, kind: AddrType::LePublic, what: "keyboard".into(), name: "mine".into() });
        let new = Store::default();
        assert!(refusal(&old, a, b, &new).unwrap().contains("already paired"));
        // Its own address, or an identity nobody has, is fine.
        assert!(refusal(&old, b, b, &new).is_none());
        assert!(refusal(&old, a, Addr([3; 6]), &new).is_none());
        // Re-pairing without a code over a key made with one.
        let ltk = |key_type| Ltk { addr: b, kind: AddrType::LePublic, key_type, central: 0, size: 16, ediv: 0, rand: 0, value: [key_type; 16] };
        old.add_ltk(ltk(3));
        let mut new = Store::default();
        new.add_ltk(ltk(2));
        assert!(refusal(&old, b, b, &new).unwrap().contains("without one"));
        new.add_link_key(LinkKey { addr: b, kind: AddrType::BrEdr, key_type: 8, value: [0; 16], pin_len: 0 });
        assert!(refusal(&old, b, b, &new).is_none());
    }
}
