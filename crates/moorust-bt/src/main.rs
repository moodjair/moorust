//! `bt`: Bluetooth keyboards, mice and game controllers, without BlueZ. The kernel does
//! the radio work; we talk to it through its management interface (pairing, keys),
//! L2CAP + HIDP (classic HID) and GATT + uhid (LE HID).

mod att;
mod daemon;
mod eir;
mod hog;
mod l2cap;
mod mgmt;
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
  bt pair ADDRESS           pair (for a keyboard: type the number shown on it)
  bt connect ADDRESS        use a paired device now
  bt disconnect ADDRESS     let go of it until the next bt connect
  bt remove ADDRESS         forget a paired device
  bt list                   paired devices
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
    let (mut m, index, _) = powered_adapter()?;
    let keyboard = device.what == "keyboard";
    println!("bt: pairing with {} {} ({})...", addr, device.name, device.what);
    log(&format!("pairing with {} ({}, {}, {})", addr, device.kind.name(), device.what, device.name));
    let mut params = mgmt::addr_param(addr, device.kind);
    params.push(mgmt::IO_KEYBOARD_DISPLAY);
    let mut identity = (addr, device.kind);
    let mut keys = Store::default();
    let interactive = std::io::stdin().is_terminal();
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
            // We asked to pair with this very device, so its request is accepted; with a
            // number (hint 0), show it so that it can be checked on a device with a screen.
            if *hint == 0 {
                println!("confirm: {:06}  (accepted: the device should show the same number)", value);
            }
            log(&format!("{}: confirmation asked (hint {}), accepted", a, hint));
            let _ = m.send(mgmt::USER_CONFIRM_REPLY, index, &mgmt::addr_param(*a, *kind));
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
    log(&format!("{}: paired (saved as {})", addr, id));
    println!("bt: paired with {}", id);
    if eir::is_input(&device.what) || device.what == "other" {
        match daemon::ask(&format!("connect {}", id)) {
            Some(Ok(t)) => println!("bt: {}", t),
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
        Some("daemon") => {
            DAEMON.store(true, Ordering::Relaxed);
            daemon::run()
        }
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("bt: {}", e);
        std::process::exit(1);
    }
}
