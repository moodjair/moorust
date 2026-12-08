//! A small DHCPv4 server for the router's LAN side.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

const COOKIE: [u8; 4] = [99, 130, 83, 99];
const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const DECLINE: u8 = 4;
const ACK: u8 = 5;
const NAK: u8 = 6;
const RELEASE: u8 = 7;
const LEASE_FILE: &str = "/run/router.leases";

pub struct Settings {
    pub server: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub first: Ipv4Addr,
    pub last: Ipv4Addr,
    pub lease: Duration,
    pub static_leases: HashMap<Mac, Ipv4Addr>,
}

pub type Mac = [u8; 6];

pub fn parse_mac(s: &str) -> Result<Mac, String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC address '{}' (expected aa:bb:cc:dd:ee:ff)", s));
    }
    let mut mac = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        if p.len() != 2 {
            return Err(format!("invalid MAC address '{}'", s));
        }
        mac[i] = u8::from_str_radix(p, 16)
            .map_err(|_| format!("invalid MAC address '{}'", s))?;
    }
    Ok(mac)
}

pub fn format_mac(mac: &Mac) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

pub struct Server {
    settings: Settings,
    leases: HashMap<Mac, (Ipv4Addr, Instant)>,
}

struct Request {
    kind: u8,
    mac: Mac,
    client: Ipv4Addr,
    wanted: Option<Ipv4Addr>,
    server: Option<Ipv4Addr>,
}

fn address(bytes: &[u8]) -> Option<Ipv4Addr> {
    <[u8; 4]>::try_from(bytes).ok().map(Ipv4Addr::from)
}

fn parse(packet: &[u8]) -> Option<Request> {
    // Only Ethernet requests with the DHCP magic cookie.
    if packet.len() < 240 || packet[0] != 1 || packet[2] != 6 || packet[236..240] != COOKIE {
        return None;
    }
    let mut r = Request {
        kind: 0,
        mac: packet[28..34].try_into().ok()?,
        client: address(&packet[12..16])?,
        wanted: None,
        server: None,
    };
    let mut at = 240;
    while at < packet.len() && packet[at] != 255 {
        if packet[at] == 0 {
            at += 1;
            continue;
        }
        let len = *packet.get(at + 1)? as usize;
        let value = packet.get(at + 2..at + 2 + len)?;
        match packet[at] {
            53 => r.kind = *value.first()?,
            50 => r.wanted = address(value),
            54 => r.server = address(value),
            _ => {}
        }
        at += 2 + len;
    }
    (r.kind != 0).then_some(r)
}

impl Server {
    pub fn new(settings: Settings) -> Server {
        Server {
            settings,
            leases: HashMap::new(),
        }
    }

    fn usable(&self, ip: Ipv4Addr, mac: &Mac) -> bool {
        if ip == self.settings.server || ip.is_unspecified() {
            return false;
        }
        if let Some(&reserved) = self.settings.static_leases.get(mac) {
            return ip == reserved
                && !self.leases.iter().any(|(m, l)| m != mac && l.0 == ip);
        }
        if self.settings.static_leases.values().any(|&sip| sip == ip) {
            return false;
        }
        ip >= self.settings.first
            && ip <= self.settings.last
            && !self.leases.iter().any(|(m, l)| m != mac && l.0 == ip)
    }

    /// Static lease if configured, else client's current address, else wanted, else first free.
    fn choose(&self, mac: &Mac, wanted: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
        if let Some(&reserved) = self.settings.static_leases.get(mac) {
            return self.usable(reserved, mac).then_some(reserved);
        }
        let held = self.leases.get(mac).map(|l| l.0);
        held.into_iter()
            .chain(wanted)
            .find(|&ip| self.usable(ip, mac))
            .or_else(|| {
                (u32::from(self.settings.first)..=u32::from(self.settings.last))
                    .map(Ipv4Addr::from)
                    .find(|&ip| self.usable(ip, mac))
            })
    }

    fn reply(&self, packet: &[u8], kind: u8, ip: Ipv4Addr) -> Vec<u8> {
        let mut out = vec![0u8; 240];
        out[0] = 2;
        out[1] = 1;
        out[2] = 6;
        out[4..8].copy_from_slice(&packet[4..8]); // transaction id
        out[10..12].copy_from_slice(&packet[10..12]); // flags
        out[16..20].copy_from_slice(&ip.octets());
        out[20..24].copy_from_slice(&self.settings.server.octets());
        out[28..44].copy_from_slice(&packet[28..44]); // hardware address
        out[236..240].copy_from_slice(&COOKIE);
        let mut option = |code: u8, value: &[u8]| {
            out.push(code);
            out.push(value.len() as u8);
            out.extend_from_slice(value);
        };
        option(53, &[kind]);
        option(54, &self.settings.server.octets());
        if kind != NAK {
            let seconds = self.settings.lease.as_secs() as u32;
            option(51, &seconds.to_be_bytes());
            option(1, &self.settings.mask.octets());
            option(3, &self.settings.server.octets());
            option(6, &self.settings.server.octets());
        }
        out.push(255);
        out.resize(out.len().max(300), 0);
        out
    }

    /// Answer one request. `None` means stay silent.
    pub fn handle(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let r = parse(packet)?;
        let now = Instant::now();
        self.leases.retain(|_, l| l.1 > now);
        match r.kind {
            DISCOVER => {
                let ip = self.choose(&r.mac, r.wanted)?;
                // Hold the offer briefly so two clients are not offered the same address.
                self.leases
                    .entry(r.mac)
                    .or_insert((ip, now + Duration::from_secs(60)));
                Some(self.reply(packet, OFFER, ip))
            }
            REQUEST => {
                if r.server.is_some_and(|s| s != self.settings.server) {
                    self.leases.remove(&r.mac);
                    return None;
                }
                let ip = r.wanted.unwrap_or(r.client);
                if !self.usable(ip, &r.mac) {
                    return Some(self.reply(packet, NAK, Ipv4Addr::UNSPECIFIED));
                }
                self.leases.insert(r.mac, (ip, now + self.settings.lease));
                self.save();
                Some(self.reply(packet, ACK, ip))
            }
            RELEASE | DECLINE => {
                self.leases.remove(&r.mac);
                self.save();
                None
            }
            _ => None,
        }
    }

    fn save(&self) {
        let text: String = self
            .leases
            .iter()
            .map(|(mac, (ip, _))| {
                let mac: Vec<String> = mac.iter().map(|b| format!("{:02x}", b)).collect();
                format!("{} {}\n", ip, mac.join(":"))
            })
            .collect();
        if cfg!(not(test)) {
            let _ = std::fs::write(LEASE_FILE, text);
        }
    }
}

/// A socket that only hears DHCP clients on `interface`.
pub fn bind(interface: &str) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_broadcast(true)?;
    socket.bind_device(Some(interface.as_bytes()))?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 67).into())?;
    Ok(socket.into())
}

pub fn serve(socket: UdpSocket, mut server: Server) {
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, _)) = socket.recv_from(&mut buf) else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        if let Some(reply) = server.handle(&buf[..n]) {
            // Renewing clients have an address; new ones can only hear a broadcast.
            let client = address(&buf[12..16]).filter(|a| !a.is_unspecified());
            let to = SocketAddrV4::new(client.unwrap_or(Ipv4Addr::BROADCAST), 68);
            if let Err(e) = socket.send_to(&reply, to) {
                eprintln!("[router] dhcp reply to {}: {}", to, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server::new(Settings {
            server: Ipv4Addr::new(192, 168, 10, 1),
            mask: Ipv4Addr::new(255, 255, 255, 0),
            first: Ipv4Addr::new(192, 168, 10, 100),
            last: Ipv4Addr::new(192, 168, 10, 101),
            lease: Duration::from_secs(600),
            static_leases: HashMap::new(),
        })
    }

    fn request(kind: u8, mac: u8, wanted: Option<[u8; 4]>) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        (p[0], p[1], p[2]) = (1, 1, 6);
        p[28..34].copy_from_slice(&[2, 0, 0, 0, 0, mac]);
        p[236..240].copy_from_slice(&COOKIE);
        p.extend([53, 1, kind]);
        if let Some(ip) = wanted {
            p.extend([50, 4]);
            p.extend(ip);
        }
        p.push(255);
        p
    }

    fn answer(s: &mut Server, p: Vec<u8>) -> Option<(u8, Ipv4Addr)> {
        s.handle(&p).map(|r| (r[242], address(&r[16..20]).unwrap()))
    }

    #[test]
    fn leases() {
        let mut s = server();
        let ip = |last| Ipv4Addr::new(192, 168, 10, last);
        assert_eq!(answer(&mut s, request(DISCOVER, 1, None)), Some((OFFER, ip(100))));
        assert_eq!(answer(&mut s, request(DISCOVER, 2, None)), Some((OFFER, ip(101))));
        // The pool is exhausted.
        assert_eq!(answer(&mut s, request(DISCOVER, 3, None)), None);
        let taken = request(REQUEST, 2, Some([192, 168, 10, 100]));
        assert_eq!(answer(&mut s, taken).map(|a| a.0), Some(NAK));
        let own = request(REQUEST, 1, Some([192, 168, 10, 100]));
        assert_eq!(answer(&mut s, own), Some((ACK, ip(100))));
        let outside = request(REQUEST, 1, Some([10, 0, 0, 5]));
        assert_eq!(answer(&mut s, outside).map(|a| a.0), Some(NAK));
        assert_eq!(answer(&mut s, request(RELEASE, 1, None)), None);
        assert_eq!(answer(&mut s, request(DISCOVER, 3, None)), Some((OFFER, ip(100))));
        assert!(s.handle(&[0u8; 10]).is_none());
    }

    #[test]
    fn static_leases_override_and_reserve() {
        let mut static_leases = HashMap::new();
        static_leases.insert([2, 0, 0, 0, 0, 9], Ipv4Addr::new(192, 168, 10, 50));
        static_leases.insert([2, 0, 0, 0, 0, 8], Ipv4Addr::new(192, 168, 10, 100));
        let mut s = Server::new(Settings {
            server: Ipv4Addr::new(192, 168, 10, 1),
            mask: Ipv4Addr::new(255, 255, 255, 0),
            first: Ipv4Addr::new(192, 168, 10, 100),
            last: Ipv4Addr::new(192, 168, 10, 101),
            lease: Duration::from_secs(600),
            static_leases,
        });
        let ip = |last| Ipv4Addr::new(192, 168, 10, last);
        // Client 9 gets its static IP outside the dynamic range.
        assert_eq!(answer(&mut s, request(DISCOVER, 9, None)), Some((OFFER, ip(50))));
        assert_eq!(answer(&mut s, request(REQUEST, 9, Some([192, 168, 10, 50]))), Some((ACK, ip(50))));
        // Client 1 skips .100 (reserved for MAC 8) and gets .101.
        assert_eq!(answer(&mut s, request(DISCOVER, 1, None)), Some((OFFER, ip(101))));
        // Client 9 asking for .101 gets NAK.
        assert_eq!(answer(&mut s, request(REQUEST, 9, Some([192, 168, 10, 101]))).map(|a| a.0), Some(NAK));
    }
}
