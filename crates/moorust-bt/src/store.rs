//! Paired devices and their keys, kept across reboots in /etc/bluetooth/keys.conf.
//! The keys let a device in without asking, so the file is for root only (0600).
//! One record per line, the name always last because it may hold spaces:
//!
//! ```text
//! device AA:BB:CC:DD:EE:FF le-random keyboard Logitech K380
//! linkkey AA:BB:CC:DD:EE:FF bredr TYPE KEY PINLEN
//! ltk AA:BB:CC:DD:EE:FF le-random TYPE CENTRAL SIZE EDIV RAND KEY
//! irk AA:BB:CC:DD:EE:FF le-public KEY
//! hid AA:BB:CC:DD:EE:FF PARSER SUBCLASS COUNTRY VENDOR PRODUCT VERSION DESCRIPTOR
//! ```
//!
//! Numbers are hexadecimal; `hid` keeps what SDP said about a classic HID device when the
//! user connected it. A device without one cannot connect by itself.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use crate::mgmt::{Addr, AddrType, Irk, LinkKey, Ltk};

pub const DIR: &str = "/etc/bluetooth";
pub const KEYS: &str = "/etc/bluetooth/keys.conf";
pub const CONFIG: &str = "/etc/bluetooth/bluetooth.conf";
const LOCK: &str = "/run/bluetooth.lock";

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub addr: Addr,
    pub kind: AddrType,
    /// keyboard, mouse, gamepad...
    pub what: String,
    pub name: String,
}

/// The HID record of a classic device, as HIDPCONNADD wants it.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Hid {
    pub addr: Addr,
    pub parser: u16,
    pub subclass: u8,
    pub country: u8,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub descriptor: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Store {
    pub devices: Vec<Device>,
    pub link_keys: Vec<LinkKey>,
    pub ltks: Vec<Ltk>,
    pub irks: Vec<Irk>,
    pub hids: Vec<Hid>,
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn key16(s: &str) -> Option<[u8; 16]> {
    unhex(s)?.try_into().ok()
}

fn num<T: TryFrom<u64>>(s: &str) -> Option<T> {
    T::try_from(u64::from_str_radix(s, 16).ok()?).ok()
}

impl Store {
    pub fn parse(text: &str) -> Store {
        let mut s = Store::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            // A damaged line is skipped, not fatal: the other devices still work.
            let _ = s.parse_line(line);
        }
        s
    }

    fn parse_line(&mut self, line: &str) -> Option<()> {
        let mut f = line.splitn(5, ' ');
        let record = f.next()?;
        let addr = Addr::parse(f.next()?)?;
        if record == "hid" {
            let rest: Vec<&str> = line.split(' ').skip(2).collect();
            if rest.len() != 7 {
                return None;
            }
            self.hids.push(Hid {
                addr,
                parser: num(rest[0])?,
                subclass: num(rest[1])?,
                country: num(rest[2])?,
                vendor: num(rest[3])?,
                product: num(rest[4])?,
                version: num(rest[5])?,
                descriptor: unhex(rest[6])?,
            });
            return Some(());
        }
        let kind = AddrType::parse(f.next()?)?;
        match record {
            "device" => {
                let what = f.next()?.to_string();
                let name = f.next().unwrap_or("").to_string();
                self.devices.push(Device { addr, kind, what, name });
            }
            "linkkey" => {
                let r: Vec<&str> = f.flat_map(|x| x.split(' ')).collect();
                if r.len() != 3 {
                    return None;
                }
                self.link_keys.push(LinkKey { addr, kind, key_type: num(r[0])?, value: key16(r[1])?, pin_len: num(r[2])? });
            }
            "ltk" => {
                let r: Vec<&str> = f.flat_map(|x| x.split(' ')).collect();
                if r.len() != 6 {
                    return None;
                }
                self.ltks.push(Ltk { addr, kind, key_type: num(r[0])?, central: num(r[1])?, size: num(r[2])?, ediv: num(r[3])?, rand: num(r[4])?, value: key16(r[5])? });
            }
            "irk" => self.irks.push(Irk { addr, kind, value: key16(f.next()?)? }),
            _ => return None,
        }
        Some(())
    }

    pub fn render(&self) -> String {
        let mut out = String::from("# Bluetooth pairings, written by bt. Root only: these keys let the devices in.\n");
        for d in &self.devices {
            out += &format!("device {} {} {} {}\n", d.addr, d.kind.name(), d.what, d.name);
        }
        for k in &self.link_keys {
            out += &format!("linkkey {} {} {:x} {} {:x}\n", k.addr, k.kind.name(), k.key_type, hex(&k.value), k.pin_len);
        }
        for k in &self.ltks {
            out += &format!("ltk {} {} {:x} {:x} {:x} {:x} {:x} {}\n", k.addr, k.kind.name(), k.key_type, k.central, k.size, k.ediv, k.rand, hex(&k.value));
        }
        for k in &self.irks {
            out += &format!("irk {} {} {}\n", k.addr, k.kind.name(), hex(&k.value));
        }
        for h in &self.hids {
            out += &format!(
                "hid {} {:x} {:x} {:x} {:x} {:x} {:x} {}\n",
                h.addr, h.parser, h.subclass, h.country, h.vendor, h.product, h.version, hex(&h.descriptor)
            );
        }
        out
    }

    pub fn device(&self, addr: Addr) -> Option<&Device> {
        self.devices.iter().find(|d| d.addr == addr)
    }

    pub fn hid(&self, addr: Addr) -> Option<&Hid> {
        self.hids.iter().find(|h| h.addr == addr)
    }

    /// Add or update a device; a known name is not replaced by an empty one.
    pub fn add_device(&mut self, d: Device) {
        match self.devices.iter_mut().find(|x| x.addr == d.addr) {
            Some(old) => {
                old.kind = d.kind;
                if d.what != "other" || old.what.is_empty() {
                    old.what = d.what;
                }
                if !d.name.is_empty() {
                    old.name = d.name;
                }
            }
            None => self.devices.push(d),
        }
    }

    /// A device of unknown kind that proved to be a HID device when the user connected
    /// it. Phones, headsets and computers keep their kind.
    pub fn mark_input(&mut self, addr: Addr) {
        if let Some(d) = self.devices.iter_mut().find(|d| d.addr == addr && d.what == "other") {
            d.what = "input".into();
        }
    }

    pub fn add_link_key(&mut self, k: LinkKey) {
        self.link_keys.retain(|x| x.addr != k.addr);
        self.link_keys.push(k);
    }

    /// One key per side of the link (legacy LE pairing hands out one for each).
    pub fn add_ltk(&mut self, k: Ltk) {
        self.ltks.retain(|x| !(x.addr == k.addr && x.central == k.central));
        self.ltks.push(k);
    }

    pub fn add_irk(&mut self, k: Irk) {
        self.irks.retain(|x| x.addr != k.addr);
        self.irks.push(k);
    }

    pub fn add_hid(&mut self, h: Hid) {
        self.hids.retain(|x| x.addr != h.addr);
        self.hids.push(h);
    }

    /// Forget everything about a device. True if anything was known.
    pub fn remove(&mut self, addr: Addr) -> bool {
        let before = self.render();
        self.devices.retain(|x| x.addr != addr);
        self.link_keys.retain(|x| x.addr != addr);
        self.ltks.retain(|x| x.addr != addr);
        self.irks.retain(|x| x.addr != addr);
        self.hids.retain(|x| x.addr != addr);
        before != self.render()
    }

    pub fn load() -> Store {
        Store::parse(&fs::read_to_string(KEYS).unwrap_or_default())
    }

    fn save(&self) -> Result<(), String> {
        fs::create_dir_all(DIR).map_err(|e| format!("{}: {}", DIR, e))?;
        let temporary = format!("{}.new", KEYS);
        let _ = fs::remove_file(&temporary);
        // Created 0600 from the start, so the keys are never readable by others.
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).map_err(|e| format!("{}: {}", temporary, e))?;
        f.write_all(self.render().as_bytes()).and_then(|()| f.sync_all()).map_err(|e| format!("{}: {}", temporary, e))?;
        fs::rename(&temporary, KEYS).map_err(|e| format!("{}: {}", KEYS, e))
    }

    /// Read, change and write back under a lock: the daemon and a `bt pair` both save keys.
    pub fn update(change: impl FnOnce(&mut Store)) -> Result<Store, String> {
        let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(LOCK).map_err(|e| format!("{}: {}", LOCK, e))?;
        // SAFETY: a valid descriptor; the lock goes with it when `lock` is dropped.
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
        let mut s = Store::load();
        change(&mut s);
        s.save()?;
        Ok(s)
    }
}

/// Whether the adapter should be on, from /etc/bluetooth/bluetooth.conf (on by default
/// once the directory exists: `bt on` made it).
pub fn wanted_on() -> bool {
    !fs::read_to_string(CONFIG).unwrap_or_default().lines().any(|l| l.trim() == "powered=off")
}

pub fn set_wanted(on: bool) -> Result<(), String> {
    fs::create_dir_all(DIR).map_err(|e| format!("{}: {}", DIR, e))?;
    let _ = fs::set_permissions(DIR, std::os::unix::fs::PermissionsExt::from_mode(0o755));
    let text = format!("# Written by bt on/off.\npowered={}\n", if on { "on" } else { "off" });
    fs::write(CONFIG, text).map_err(|e| format!("{}: {}", CONFIG, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Store {
        let a = Addr::parse("AA:BB:CC:DD:EE:01").unwrap();
        let b = Addr::parse("C0:11:22:33:44:55").unwrap();
        Store {
            devices: vec![
                Device { addr: a, kind: AddrType::BrEdr, what: "gamepad".into(), name: "Wireless Controller".into() },
                Device { addr: b, kind: AddrType::LeRandom, what: "keyboard".into(), name: "".into() },
            ],
            link_keys: vec![LinkKey { addr: a, kind: AddrType::BrEdr, key_type: 4, value: [0x5a; 16], pin_len: 0 }],
            ltks: vec![Ltk { addr: b, kind: AddrType::LeRandom, key_type: 2, central: 0, size: 16, ediv: 0xbeef, rand: u64::MAX, value: [1; 16] }],
            irks: vec![Irk { addr: b, kind: AddrType::LeRandom, value: [2; 16] }],
            hids: vec![Hid { addr: a, parser: 0x111, subclass: 0x08, country: 0, vendor: 0x054c, product: 0x05c4, version: 0x100, descriptor: vec![5, 1, 9, 5, 0xa1, 1, 0xc0] }],
        }
    }

    #[test]
    fn round_trip() {
        let s = sample();
        let text = s.render();
        assert!(text.contains("device AA:BB:CC:DD:EE:01 bredr gamepad Wireless Controller\n"));
        assert!(text.contains(&format!("linkkey AA:BB:CC:DD:EE:01 bredr 4 {} 0\n", "5a".repeat(16))));
        assert!(text.contains("hid AA:BB:CC:DD:EE:01 111 8 0 54c 5c4 100 05010905a101c0\n"));
        assert_eq!(Store::parse(&text), s);
    }

    #[test]
    fn damaged_lines_are_skipped() {
        let text = format!("{}linkkey AA:BB:CC:DD:EE:02 bredr 4 nothex 0\nltk zz\nirk AA:BB:CC:DD:EE:02 le-public 0011\n", sample().render());
        assert_eq!(Store::parse(&text), sample());
    }

    #[test]
    fn changes() {
        let mut s = sample();
        let a = s.devices[0].addr;
        // A new key replaces the old one for the same device.
        s.add_link_key(LinkKey { addr: a, kind: AddrType::BrEdr, key_type: 8, value: [0; 16], pin_len: 0 });
        assert_eq!(s.link_keys.len(), 1);
        assert_eq!(s.link_keys[0].key_type, 8);
        // Both sides of a legacy LE pairing are kept.
        let mut other = s.ltks[0].clone();
        other.central = 1;
        s.add_ltk(other);
        assert_eq!(s.ltks.len(), 2);
        // An empty name does not wipe a known one.
        s.add_device(Device { addr: a, kind: AddrType::BrEdr, what: "other".into(), name: "".into() });
        assert_eq!((s.devices[0].name.as_str(), s.devices[0].what.as_str()), ("Wireless Controller", "gamepad"));
        // Only an unknown kind becomes "input".
        s.mark_input(a);
        assert_eq!(s.devices[0].what, "gamepad");
        s.devices[0].what = "other".into();
        s.mark_input(a);
        assert_eq!(s.devices[0].what, "input");
        assert!(s.remove(a));
        assert!(s.device(a).is_none() && s.hid(a).is_none() && s.link_keys.is_empty());
        assert!(!s.remove(a));
    }
}
