//! Talking to the kernel's wireless stack: scan, connect, install keys.

use std::ffi::CString;
use std::fs;
use std::io;
use std::time::{Duration, Instant};

use crate::ie::{self, Security};
use crate::netlink::{self, attr, attr_u32, attrs, find, nested, Socket, F_ACK, F_DUMP};

const CMD_GET_SCAN: u8 = 32;
const CMD_TRIGGER_SCAN: u8 = 33;
const CMD_NEW_SCAN_RESULTS: u8 = 34;
const CMD_SCAN_ABORTED: u8 = 35;
const CMD_NEW_KEY: u8 = 11;
const CMD_SET_KEY: u8 = 10;
const CMD_SET_STATION: u8 = 18;
const CMD_REQ_SET_REG: u8 = 27;
const CMD_AUTHENTICATE: u8 = 37;
const CMD_ASSOCIATE: u8 = 38;
const CMD_DEAUTHENTICATE: u8 = 39;
const CMD_DISASSOCIATE: u8 = 40;
const CMD_CONNECT: u8 = 46;
const CMD_DISCONNECT: u8 = 48;

const IFINDEX: u16 = 3;
const MAC: u16 = 6;
const IE: u16 = 42;
const SCAN_SSIDS: u16 = 45;
const BSS: u16 = 47;
const SSID: u16 = 52;
const AUTH_TYPE: u16 = 53;
const REASON_CODE: u16 = 54;
const REG_ALPHA2: u16 = 33;
const WIPHY_FREQ: u16 = 38;
const USE_MFP: u16 = 66;
const STA_FLAGS2: u16 = 67;
const CONTROL_PORT: u16 = 68;
const PRIVACY: u16 = 70;
const STATUS_CODE: u16 = 72;
const PAIRWISE_SUITES: u16 = 73;
const GROUP_SUITE: u16 = 74;
const WPA_VERSIONS: u16 = 75;
const AKM_SUITES: u16 = 76;
const KEY: u16 = 80;
const FRAME: u16 = 51;
const TIMED_OUT: u16 = 65;
const AUTH_DATA: u16 = 156;
const AUTHTYPE_SAE: u32 = 4;
/// The management frame header, before the fixed fields.
const MGMT_HEADER: usize = 24;

pub const CIPHER_TKIP: u32 = 0x000f_ac02;
pub const CIPHER_CCMP: u32 = 0x000f_ac04;
pub const CIPHER_BIP: u32 = 0x000f_ac06;

#[derive(Clone, Debug)]
pub struct Network {
    pub ssid: String,
    pub bssid: [u8; 6],
    pub frequency: u32,
    /// dBm
    pub signal: i32,
    pub security: Security,
    /// The complete RSN element from the beacon, to detect tampering in the handshake.
    pub rsn_element: Vec<u8>,
}

pub enum Event {
    Connected(u16),
    Disconnected(u16),
    /// An authentication frame from the access point: algorithm, sequence, status, the rest.
    Auth { algorithm: u16, sequence: u16, status: u16, body: Vec<u8> },
    /// Authentication or association got no answer.
    TimedOut,
}

pub struct Wireless {
    control: Socket,
    events: Socket,
    family: u16,
    pub name: String,
    pub index: u32,
    pub mac: [u8; 6],
    /// The access point of a connection made with authenticate/associate.
    peer: Option<[u8; 6]>,
}

/// Network interfaces that are wireless.
/// Wireless interfaces, USB adapters first: plugging one in is a deliberate choice.
pub fn interfaces() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("phy80211").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort_by_key(|name| {
        let bus = fs::read_link(format!("/sys/class/net/{}/device/subsystem", name));
        let usb = bus.is_ok_and(|b| b.ends_with("usb"));
        (!usb, name.clone())
    });
    names
}

fn bring_up(name: &str) -> io::Result<()> {
    // SAFETY: a datagram socket used only for the interface ioctls, closed below.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut request: libc::ifreq = std::mem::zeroed();
        for (to, from) in request.ifr_name.iter_mut().zip(name.bytes().take(15)) {
            *to = from as libc::c_char;
        }
        let mut result = libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut request);
        if result == 0 {
            request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            result = libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &request);
        }
        let error = io::Error::last_os_error();
        libc::close(fd);
        if result != 0 {
            return Err(error);
        }
    }
    Ok(())
}

impl Wireless {
    pub fn open(name: &str) -> Result<Wireless, String> {
        let fail = |e: io::Error| format!("{}: {}", name, e);
        let c = CString::new(name).map_err(|_| "bad interface name")?;
        // SAFETY: NUL-terminated string.
        let index = unsafe { libc::if_nametoindex(c.as_ptr()) };
        if index == 0 {
            return Err(format!("no interface named {}", name));
        }
        let text = fs::read_to_string(format!("/sys/class/net/{}/address", name)).map_err(fail)?;
        let mac = parse_mac(text.trim()).ok_or("cannot read the MAC address")?;
        let mut control = Socket::new().map_err(fail)?;
        let events = Socket::new().map_err(fail)?;
        let (family, groups) = netlink::family(&mut control, "nl80211")
            .map_err(|_| "this kernel has no wireless support loaded".to_string())?;
        for (group, id) in groups {
            if matches!(group.as_str(), "scan" | "mlme") {
                events.subscribe(id).map_err(fail)?;
            }
        }
        bring_up(name).map_err(|e| format!("cannot enable {}: {} (is the radio blocked?)", name, e))?;
        Ok(Wireless { control, events, family, name: name.into(), index, mac, peer: None })
    }

    fn command(&mut self, command: u8, mut attributes: Vec<Vec<u8>>) -> io::Result<()> {
        attributes.insert(0, attr_u32(IFINDEX, self.index));
        self.control.request(self.family, command, F_ACK, &attributes).map(drop)
    }

    pub fn set_country(&mut self, code: &str) {
        let value = format!("{}\0", code);
        let _ = self.control.request(self.family, CMD_REQ_SET_REG, F_ACK, &[attr(REG_ALPHA2, value.as_bytes())]);
    }

    /// Scan and return the networks seen, strongest first, one entry per name.
    pub fn scan(&mut self, hidden: Option<&str>) -> Result<Vec<Network>, String> {
        // An empty SSID asks everyone; a name also finds that hidden network.
        let mut names = vec![attr(1, b"")];
        if let Some(h) = hidden {
            names.push(attr(2, h.as_bytes()));
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.command(CMD_TRIGGER_SCAN, vec![nested(SCAN_SSIDS, &names)]) {
                Ok(()) => break,
                // Another scan is running; wait for it.
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(format!("scan: {}", e)),
            }
        }
        'wait: while Instant::now() < deadline {
            for m in self.events.events(Duration::from_millis(500)).map_err(|e| e.to_string())? {
                if m.family == self.family && matches!(m.command, CMD_NEW_SCAN_RESULTS | CMD_SCAN_ABORTED) {
                    break 'wait;
                }
            }
        }
        let replies = self
            .control
            .request(self.family, CMD_GET_SCAN, F_ACK | F_DUMP, &[attr_u32(IFINDEX, self.index)])
            .map_err(|e| format!("scan results: {}", e))?;
        let mut found: Vec<Network> = replies.iter().filter_map(|r| parse_bss(find(r, BSS)?)).collect();
        found.sort_by_key(|n| -n.signal);
        let mut seen = std::collections::HashSet::new();
        found.retain(|n| seen.insert(n.ssid.clone()));
        Ok(found)
    }

    /// Ask the kernel to associate. The answer arrives as an event.
    pub fn connect(&mut self, network: &Network, rsn: Option<&crate::ie::Rsn>) -> Result<(), String> {
        let mut attributes = vec![
            attr(SSID, network.ssid.as_bytes()),
            attr(MAC, &network.bssid),
            attr_u32(WIPHY_FREQ, network.frequency),
            attr_u32(AUTH_TYPE, 0),
        ];
        if let Some(r) = rsn {
            attributes.push(attr(PRIVACY, &[]));
            attributes.push(attr_u32(WPA_VERSIONS, 2));
            attributes.push(attr_u32(PAIRWISE_SUITES, CIPHER_CCMP));
            attributes.push(attr_u32(GROUP_SUITE, r.group));
            attributes.push(attr_u32(AKM_SUITES, r.akm.suite()));
            attributes.push(attr(IE, &r.element()));
            // Keep the port closed to normal traffic until the handshake is done.
            attributes.push(attr(CONTROL_PORT, &[]));
            if r.protect_management {
                attributes.push(attr_u32(USE_MFP, 1));
            }
        }
        self.command(CMD_CONNECT, attributes).map_err(|e| format!("connect: {}", e))
    }

    pub fn disconnect(&mut self) {
        let _ = self.command(CMD_DISCONNECT, vec![attr(REASON_CODE, &3u16.to_ne_bytes())]);
        if let Some(peer) = self.peer.take() {
            let _ = self.command(CMD_DEAUTHENTICATE, vec![attr(MAC, &peer), attr(REASON_CODE, &3u16.to_ne_bytes())]);
        }
    }

    /// One step of the WPA3 login: send an authentication frame. `data` is the SAE
    /// transaction number, status and body, as the kernel wants them.
    pub fn authenticate_sae(&mut self, network: &Network, sequence: u16, status: u16, body: &[u8]) -> Result<(), String> {
        let mut data = sequence.to_le_bytes().to_vec();
        data.extend(status.to_le_bytes());
        data.extend(body);
        self.peer = Some(network.bssid);
        self.command(
            CMD_AUTHENTICATE,
            vec![
                attr(SSID, network.ssid.as_bytes()),
                attr(MAC, &network.bssid),
                attr_u32(WIPHY_FREQ, network.frequency),
                attr_u32(AUTH_TYPE, AUTHTYPE_SAE),
                attr(AUTH_DATA, &data),
            ],
        )
        .map_err(|e| format!("authenticate: {}", e))
    }

    /// Associate after a successful authenticate. The answer arrives as `Connected`.
    pub fn associate(&mut self, network: &Network, rsn: &crate::ie::Rsn) -> Result<(), String> {
        let attributes = vec![
            attr(SSID, network.ssid.as_bytes()),
            attr(MAC, &network.bssid),
            attr_u32(WIPHY_FREQ, network.frequency),
            attr(PRIVACY, &[]),
            attr_u32(WPA_VERSIONS, 2),
            attr_u32(PAIRWISE_SUITES, CIPHER_CCMP),
            attr_u32(GROUP_SUITE, rsn.group),
            attr_u32(AKM_SUITES, rsn.akm.suite()),
            attr(IE, &rsn.element()),
            attr(CONTROL_PORT, &[]),
            attr_u32(USE_MFP, 1),
        ];
        self.command(CMD_ASSOCIATE, attributes).map_err(|e| format!("associate: {}", e))
    }

    pub fn events(&mut self, wait: Duration) -> Vec<Event> {
        let number = |a: &[u8], kind| {
            find(a, kind).and_then(|v| v.get(..2)).map_or(0, |v| u16::from_ne_bytes([v[0], v[1]]))
        };
        let received = self.events.events(wait).unwrap_or_else(|e| {
            if std::env::var_os("WIFI_DEBUG").is_some() {
                eprintln!("wifi: event socket error: {}", e);
            }
            Vec::new()
        });
        received
            .into_iter()
            .inspect(|m| {
                if std::env::var_os("WIFI_DEBUG").is_some() {
                    eprintln!("wifi: event {} family {} attributes {:?}", m.command, m.family, attrs(&m.attrs).map(|(k, v)| (k, v.len())).collect::<Vec<_>>());
                }
            })
            .filter(|m| {
                m.family == self.family && find(&m.attrs, IFINDEX) == Some(&self.index.to_ne_bytes()[..])
            })
            .filter_map(|m| {
                let frame = find(&m.attrs, FRAME).unwrap_or_default();
                let at = |offset: usize| frame.get(offset..offset + 2).map_or(0, |v| u16::from_le_bytes([v[0], v[1]]));
                let timed_out = find(&m.attrs, TIMED_OUT).is_some();
                match m.command {
                    CMD_CONNECT => Some(Event::Connected(number(&m.attrs, STATUS_CODE))),
                    CMD_DISCONNECT => Some(Event::Disconnected(number(&m.attrs, REASON_CODE))),
                    CMD_AUTHENTICATE | CMD_ASSOCIATE if timed_out => Some(Event::TimedOut),
                    CMD_AUTHENTICATE if frame.len() >= MGMT_HEADER + 6 => Some(Event::Auth {
                        algorithm: at(MGMT_HEADER),
                        sequence: at(MGMT_HEADER + 2),
                        status: at(MGMT_HEADER + 4),
                        body: frame[MGMT_HEADER + 6..].to_vec(),
                    }),
                    // Association response: capabilities, status, ...
                    CMD_ASSOCIATE if frame.len() >= MGMT_HEADER + 4 => Some(Event::Connected(at(MGMT_HEADER + 2))),
                    CMD_DEAUTHENTICATE | CMD_DISASSOCIATE => {
                        Some(Event::Disconnected(if frame.len() >= MGMT_HEADER + 2 { at(MGMT_HEADER) } else { number(&m.attrs, REASON_CODE) }))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    pub fn event_fd(&self) -> i32 {
        self.events.fd()
    }

    pub fn pairwise_key(&mut self, peer: &[u8; 6], key: &[u8]) -> Result<(), String> {
        let k = nested(KEY, &[attr(1, key), attr(2, &[0]), attr_u32(3, CIPHER_CCMP), attr_u32(7, 1)]);
        self.command(CMD_NEW_KEY, vec![attr(MAC, peer), k]).map_err(|e| format!("pairwise key: {}", e))
    }

    /// Group (broadcast) or management integrity key.
    pub fn group_key(&mut self, index: u8, cipher: u32, key: &[u8], sequence: &[u8]) -> Result<(), String> {
        let k = nested(KEY, &[attr(1, key), attr(2, &[index]), attr_u32(3, cipher), attr(4, sequence), attr_u32(7, 0)]);
        self.command(CMD_NEW_KEY, vec![k]).map_err(|e| format!("group key: {}", e))?;
        // Make it the default for multicast reception where the driver wants that.
        let flag = if cipher == CIPHER_BIP { 6 } else { 5 };
        let default = nested(KEY, &[attr(2, &[index]), attr(flag, &[]), nested(8, &[attr(2, &[])])]);
        let _ = self.command(CMD_SET_KEY, vec![default]);
        Ok(())
    }

    /// Open the port for normal traffic.
    pub fn authorize(&mut self, peer: &[u8; 6]) -> Result<(), String> {
        let authorized = 1u32 << 1;
        let flags = [authorized.to_ne_bytes(), authorized.to_ne_bytes()].concat();
        self.command(CMD_SET_STATION, vec![attr(MAC, peer), attr(STA_FLAGS2, &flags)])
            .map_err(|e| format!("authorize: {}", e))
    }
}

fn parse_bss(bss: &[u8]) -> Option<Network> {
    let (mut bssid, mut frequency, mut signal, mut capability, mut elements) = (None, 0, -100, 0u16, &[][..]);
    for (kind, v) in attrs(bss) {
        match kind {
            1 => bssid = v.try_into().ok(),
            2 => frequency = u32::from_ne_bytes(v.get(..4)?.try_into().ok()?),
            5 => capability = u16::from_ne_bytes(v.get(..2)?.try_into().ok()?),
            6 => elements = v,
            7 => signal = i32::from_ne_bytes(v.get(..4)?.try_into().ok()?) / 100,
            _ => {}
        }
    }
    let ssid = ie::element(elements, 0)?;
    // Hidden networks announce an empty or zeroed name.
    if ssid.iter().all(|&b| b == 0) {
        return None;
    }
    let rsn_element = ie::whole_element(elements, 48).unwrap_or_default().to_vec();
    Some(Network {
        ssid: String::from_utf8_lossy(ssid).chars().filter(|c| !c.is_control()).collect(),
        bssid: bssid?,
        frequency,
        signal,
        security: ie::security(&rsn_element, capability & 0x10 != 0),
        rsn_element,
    })
}

pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = text.split(':');
    for b in &mut out {
        *b = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}
