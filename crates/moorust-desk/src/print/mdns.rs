//! Finding printers on the local network with multicast DNS and DNS service discovery
//! (RFC 6762, RFC 6763): ask 224.0.0.251:5353 who offers `_ipp._tcp.local` and
//! `_ipps._tcp.local`, then read the PTR, SRV, TXT and A records of the answers.
//!
//! The question goes out from a port other than 5353, which makes it a "legacy unicast"
//! query: printers answer straight back to that port, from port 5353. So nothing has to
//! listen on 5353 here, but a firewall must let those answers in. It cannot tell that they
//! answer a multicast question, so the question is asked from one of a few fixed ports that
//! `firewall` in moorust-net opens to port 5353 of private and link-local addresses.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

pub const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const PORT: u16 = 5353;
/// The ports questions are asked from, as in `nft.rs` of moorust-net (the firewall).
pub const QUERY_PORT: u16 = 53536;
const QUERY_PORTS: u16 = 8;

// Anyone on the network can send any number of announcements: what is kept is bounded.
const MAX_SOURCES: usize = 32;
const MAX_INSTANCES: usize = 32;
const MAX_NAMES: usize = 128;
const MAX_TXT: usize = 64;

/// A socket on one of the query ports; any other one when all are taken (the answers
/// then reach us only without a firewall).
fn query_socket() -> std::io::Result<UdpSocket> {
    (QUERY_PORT..QUERY_PORT + QUERY_PORTS)
        .find_map(|p| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, p)).ok())
        .map_or_else(|| UdpSocket::bind("0.0.0.0:0"), Ok)
}

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;

pub const SERVICES: [&str; 2] = ["_ipp._tcp.local", "_ipps._tcp.local"];

#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    A(Ipv4Addr),
    Ptr(Vec<String>),
    Srv { priority: u16, weight: u16, port: u16, target: Vec<String> },
    Txt(Vec<String>),
    Other(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// The labels of the name, without the dots between them (a label may hold dots).
    pub name: Vec<String>,
    pub kind: u16,
    pub class: u16,
    pub ttl: u32,
    pub data: Data,
}

/// A name as one comparable string: DNS names compare without regard to case.
pub fn key(labels: &[String]) -> String {
    labels.iter().map(|l| l.to_lowercase()).collect::<Vec<_>>().join("\u{1f}")
}

// Anyone on the network can announce anything: `clean` keeps control characters (line
// breaks, terminal escapes) out of what is shown and saved.
use super::{clean, hidden};

/// An announced address that can be a printer: not this machine, not a group of hosts.
fn usable(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback() || ip.octets()[0] == 0 || ip.is_multicast() || ip.is_broadcast())
}

fn labels(name: &str) -> Vec<String> {
    name.trim_end_matches('.').split('.').filter(|l| !l.is_empty()).map(String::from).collect()
}

/// A query for each (name, type); the top bit of the class asks for a direct answer.
pub fn query(questions: &[(&[String], u16)]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 0, 0, questions.len() as u8, 0, 0, 0, 0, 0, 0];
    let mut names = Names::default();
    for (name, kind) in questions {
        names.write(&mut out, name);
        out.extend(kind.to_be_bytes());
        out.extend(0x8001u16.to_be_bytes());
    }
    out
}

/// Remembers where names were written, to point back at them (name compression).
#[derive(Default)]
pub struct Names(HashMap<String, u16>);

impl Names {
    pub fn write(&mut self, out: &mut Vec<u8>, name: &[String]) {
        for i in 0..name.len() {
            let rest = key(&name[i..]);
            if let Some(&at) = self.0.get(&rest) {
                out.extend((0xc000 | at).to_be_bytes());
                return;
            }
            if out.len() < 0x3fff {
                self.0.insert(rest, out.len() as u16);
            }
            let label = &name[i].as_bytes()[..name[i].len().min(63)];
            out.push(label.len() as u8);
            out.extend(label);
        }
        out.push(0);
    }
}

/// An answer packet, for tests and the fake responders they use.
pub fn response(records: &[Record]) -> Vec<u8> {
    let mut out = vec![0, 0, 0x84, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    out[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
    let mut names = Names::default();
    for r in records {
        names.write(&mut out, &r.name);
        out.extend(r.kind.to_be_bytes());
        out.extend(r.class.to_be_bytes());
        out.extend(r.ttl.to_be_bytes());
        let length_at = out.len();
        out.extend([0, 0]);
        match &r.data {
            Data::A(ip) => out.extend(ip.octets()),
            Data::Ptr(name) => names.write(&mut out, name),
            Data::Srv { priority, weight, port, target } => {
                out.extend(priority.to_be_bytes());
                out.extend(weight.to_be_bytes());
                out.extend(port.to_be_bytes());
                names.write(&mut out, target);
            }
            Data::Txt(items) => {
                for t in items {
                    let b = &t.as_bytes()[..t.len().min(255)];
                    out.push(b.len() as u8);
                    out.extend(b);
                }
                if items.is_empty() {
                    out.push(0);
                }
            }
            Data::Other(b) => out.extend(b),
        }
        let length = (out.len() - length_at - 2) as u16;
        out[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    }
    out
}

fn read_name(packet: &[u8], mut at: usize) -> Result<(Vec<String>, usize), String> {
    let mut labels = Vec::new();
    let mut end = None;
    // Pointers may only go backwards, and a bounded number of times: no loops.
    for _ in 0..128 {
        let n = *packet.get(at).ok_or("DNS name runs past the packet")? as usize;
        match n {
            0 => return Ok((labels, end.unwrap_or(at + 1))),
            1..=63 => {
                let label = packet.get(at + 1..at + 1 + n).ok_or("DNS label runs past the packet")?;
                labels.push(String::from_utf8_lossy(label).into_owned());
                at += 1 + n;
            }
            _ if n & 0xc0 == 0xc0 => {
                let low = *packet.get(at + 1).ok_or("DNS pointer runs past the packet")? as usize;
                let target = (n & 0x3f) << 8 | low;
                if target >= at {
                    return Err("DNS pointer goes forwards".into());
                }
                end.get_or_insert(at + 2);
                at = target;
            }
            _ => return Err("unknown DNS label type".into()),
        }
    }
    Err("DNS name is too long".into())
}

fn u16_at(p: &[u8], at: usize) -> Result<u16, String> {
    p.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]])).ok_or_else(|| "DNS packet cut short".to_string())
}

/// The answers, authority and additional records of a packet (questions are skipped).
pub fn parse(packet: &[u8]) -> Result<Vec<Record>, String> {
    if packet.len() < 12 {
        return Err("DNS packet cut short".into());
    }
    let count = |i: usize| u16_at(packet, 4 + 2 * i).map(usize::from);
    let (questions, records) = (count(0)?, count(1)? + count(2)? + count(3)?);
    let mut at = 12;
    for _ in 0..questions {
        at = read_name(packet, at)?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..records {
        let (name, next) = read_name(packet, at)?;
        let kind = u16_at(packet, next)?;
        let class = u16_at(packet, next + 2)?;
        let ttl = (u16_at(packet, next + 4)? as u32) << 16 | u16_at(packet, next + 6)? as u32;
        let length = u16_at(packet, next + 8)? as usize;
        let start = next + 10;
        let body = packet.get(start..start + length).ok_or("DNS record runs past the packet")?;
        let data = match kind {
            TYPE_A if length == 4 => Data::A(Ipv4Addr::new(body[0], body[1], body[2], body[3])),
            TYPE_PTR => Data::Ptr(read_name(packet, start)?.0),
            TYPE_SRV if length >= 7 => Data::Srv { priority: u16_at(packet, start)?, weight: u16_at(packet, start + 2)?, port: u16_at(packet, start + 4)?, target: read_name(packet, start + 6)?.0 },
            TYPE_TXT => {
                let mut items = Vec::new();
                let mut i = 0;
                while i < body.len() {
                    let n = body[i] as usize;
                    let item = body.get(i + 1..i + 1 + n).ok_or("TXT record cut short")?;
                    if n > 0 {
                        items.push(String::from_utf8_lossy(item).into_owned());
                    }
                    i += 1 + n;
                }
                Data::Txt(items)
            }
            _ => Data::Other(body.to_vec()),
        };
        // The top bit of the class is the "cache flush" flag, not part of the class.
        out.push(Record { name, kind, class: class & 0x7fff, ttl, data });
        at = start + length;
    }
    Ok(out)
}

/// A printer as found on the network.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The service instance name, as people see it ("HP LaserJet M110w (1A2B3C)").
    pub name: String,
    /// `ipp` or `ipps`.
    pub secure: bool,
    pub host: String,
    pub address: Option<Ipv4Addr>,
    pub port: u16,
    /// The TXT keys, lower case.
    pub txt: Vec<(String, String)>,
}

impl Found {
    pub fn txt(&self, key: &str) -> Option<&str> {
        self.txt.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The address to print to. The numeric address is used when known: `.local` names
    /// need multicast DNS to resolve, which the C library's resolver does not do.
    pub fn uri(&self) -> String {
        let host = self.address.map_or_else(|| self.host.clone(), |a| a.to_string());
        // A path with spaces or line breaks is not a path; the usual one is used instead.
        let rp = self.txt("rp").filter(|p| !p.chars().any(|c| hidden(c) || c.is_whitespace()));
        let path = rp.unwrap_or("ipp/print").trim_start_matches('/');
        format!("{}://{}:{}/{}", if self.secure { "ipps" } else { "ipp" }, host, self.port, path)
    }

    pub fn model(&self) -> &str {
        self.txt("ty").or(self.txt("product").map(|p| p.trim_matches(['(', ')']))).unwrap_or("")
    }

    pub fn formats(&self) -> Vec<String> {
        let mut out: Vec<String> = self.txt("pdl").unwrap_or("").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        // A printer with URF= speaks Apple raster even when pdl forgets to say it.
        if self.txt("urf").is_some_and(|u| !u.eq_ignore_ascii_case("none")) && !out.iter().any(|f| f == "image/urf") {
            out.push("image/urf".into());
        }
        out
    }

    pub fn color(&self) -> Option<bool> {
        self.txt("color").map(|v| v.eq_ignore_ascii_case("t"))
    }

    pub fn duplex(&self) -> Option<bool> {
        self.txt("duplex").map(|v| v.eq_ignore_ascii_case("t"))
    }
}

/// What the answers so far say about each printer. Kept apart for each address answers
/// came from, so that one machine cannot change what another one announced.
#[derive(Default)]
pub struct Collected(Vec<(Option<Ipv4Addr>, Source)>);

/// The records one address sent, by name.
#[derive(Default)]
struct Source {
    ptr: Vec<(bool, Vec<String>)>,
    seen: HashSet<(bool, String)>,
    srv: HashMap<String, (u16, Vec<String>)>,
    txt: HashMap<String, Vec<String>>,
    a: HashMap<String, Ipv4Addr>,
}

/// Insert or update, but do not grow past `MAX_NAMES`.
fn keep<T>(map: &mut HashMap<String, T>, name: String, value: T) {
    if map.len() < MAX_NAMES || map.contains_key(&name) {
        map.insert(name, value);
    }
}

impl Collected {
    pub fn add(&mut self, records: &[Record], from: Option<Ipv4Addr>) {
        let at = match self.0.iter().position(|(f, _)| *f == from) {
            Some(at) => at,
            None if self.0.len() < MAX_SOURCES => {
                self.0.push((from, Source::default()));
                self.0.len() - 1
            }
            None => return,
        };
        let source = &mut self.0[at].1;
        let services = [key(&labels(SERVICES[0])), key(&labels(SERVICES[1]))];
        for r in records {
            let name = key(&r.name);
            match &r.data {
                Data::Ptr(target) => {
                    let secure = name == services[1];
                    if (secure || name == services[0]) && source.ptr.len() < MAX_INSTANCES && source.seen.insert((secure, key(target))) {
                        source.ptr.push((secure, target.clone()));
                    }
                }
                Data::Srv { port, target, .. } => keep(&mut source.srv, name, (*port, target.clone())),
                Data::Txt(items) => keep(&mut source.txt, name, items.iter().take(MAX_TXT).cloned().collect()),
                Data::A(ip) if usable(*ip) => keep(&mut source.a, name, *ip),
                Data::A(_) => {}
                Data::Other(_) => {}
            }
        }
    }

    /// Questions still worth asking: SRV and TXT of instances, A of hosts.
    pub fn missing(&self) -> Vec<(Vec<String>, u16)> {
        let mut out = Vec::new();
        let mut asked = HashSet::new();
        let mut ask = |name: &Vec<String>, kind: u16| {
            if asked.insert((key(name), kind)) {
                out.push((name.clone(), kind));
            }
        };
        for (_, source) in &self.0 {
            for (_, instance) in &source.ptr {
                let k = key(instance);
                match source.srv.get(&k) {
                    None => ask(instance, TYPE_SRV),
                    Some((_, host)) if !source.a.contains_key(&key(host)) => ask(host, TYPE_A),
                    _ => {}
                }
                if !source.txt.contains_key(&k) {
                    ask(instance, TYPE_TXT);
                }
            }
        }
        out
    }

    /// One entry per printer and address: the plain `ipp` service when a printer offers
    /// both. The same name at two addresses stays two entries.
    pub fn printers(&self) -> Vec<Found> {
        let mut out: Vec<Found> = Vec::new();
        let mut places: HashMap<(String, Option<Ipv4Addr>, String), usize> = HashMap::new();
        for (from, source) in &self.0 {
            for (secure, instance) in &source.ptr {
                let k = key(instance);
                let Some((port, host)) = source.srv.get(&k) else { continue };
                let txt = source.txt.get(&k).map(|items| {
                    items
                        .iter()
                        .map(|i| {
                            let (k, v) = i.split_once('=').unwrap_or((i, ""));
                            // `rp` is kept as sent, so that `uri` can refuse a bad one whole.
                            let k = clean(&k.to_lowercase());
                            let v = if k == "rp" { v.to_string() } else { clean(v) };
                            (k, v)
                        })
                        .collect()
                });
                let found = Found {
                    name: instance.first().map(|n| clean(n)).unwrap_or_default(),
                    secure: *secure,
                    host: clean(&host.join(".")),
                    address: source.a.get(&key(host)).copied().or(*from),
                    port: *port,
                    txt: txt.unwrap_or_default(),
                };
                let by_host = if found.address.is_some() { String::new() } else { found.host.to_lowercase() };
                match places.entry((found.name.to_lowercase(), found.address, by_host)) {
                    std::collections::hash_map::Entry::Occupied(e) => {
                        let f = &mut out[*e.get()];
                        if f.secure && !found.secure {
                            *f = found;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(out.len());
                        out.push(found);
                    }
                }
            }
        }
        out.sort_by_key(|f| (f.name.to_lowercase(), f.address));
        out
    }
}

/// The IPv4 addresses of the interfaces that are up and can multicast (not loopback).
fn interfaces() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list that freeifaddrs releases; pointers are checked.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while !at.is_null() {
            let i = &*at;
            let flags = i.ifa_flags as i32;
            let up = flags & libc::IFF_UP != 0 && flags & libc::IFF_LOOPBACK == 0 && flags & libc::IFF_MULTICAST != 0;
            if up && !i.ifa_addr.is_null() && (*i.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(i.ifa_addr as *const libc::sockaddr_in);
                out.push(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            }
            at = i.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

/// Send from this interface's address (IP_MULTICAST_IF), with the TTL multicast DNS uses.
fn use_interface(socket: &UdpSocket, ip: Ipv4Addr) {
    use std::os::fd::AsRawFd;
    let addr = libc::in_addr { s_addr: u32::from(ip).to_be() };
    // SAFETY: plain socket options with correctly sized values.
    unsafe {
        libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_MULTICAST_IF, (&addr as *const libc::in_addr).cast(), std::mem::size_of::<libc::in_addr>() as u32);
    }
    let _ = socket.set_multicast_ttl_v4(255);
}

/// Ask `to` (the multicast group on every interface, or one address, for tests), and
/// gather what answers within `wait`.
pub fn browse_at(to: Option<SocketAddr>, wait: Duration) -> Result<Vec<Found>, String> {
    let socket = query_socket().map_err(|e| format!("mDNS: {}", e))?;
    let send = |packet: &[u8]| -> usize {
        match to {
            Some(addr) => socket.send_to(packet, addr).map_or(0, |_| 1),
            None => {
                let mut sent = 0;
                for ip in interfaces() {
                    use_interface(&socket, ip);
                    sent += socket.send_to(packet, SocketAddrV4::new(GROUP, PORT)).map_or(0, |_| 1);
                }
                sent
            }
        }
    };
    let services: Vec<Vec<String>> = SERVICES.iter().map(|s| labels(s)).collect();
    let first = query(&services.iter().map(|s| (s.as_slice(), TYPE_PTR)).collect::<Vec<_>>());
    if send(&first) == 0 {
        return Err("no network to search for printers on (no interface with an IPv4 address is up)".into());
    }
    let mut collected = Collected::default();
    let start = Instant::now();
    let mut asked_again = false;
    let mut buffer = [0u8; 9000];
    while start.elapsed() < wait {
        // Halfway, ask once more: for what is missing, and the first question again for
        // printers that were busy or missed it.
        if !asked_again && start.elapsed() >= wait / 2 {
            asked_again = true;
            let missing = collected.missing();
            for chunk in missing.chunks(8) {
                send(&query(&chunk.iter().map(|(n, t)| (n.as_slice(), *t)).collect::<Vec<_>>()));
            }
            send(&first);
        }
        let left = wait.saturating_sub(start.elapsed()).min(wait / 4).max(Duration::from_millis(10));
        let _ = socket.set_read_timeout(Some(left));
        match socket.recv_from(&mut buffer) {
            Ok((n, from)) => {
                let ip = match from {
                    SocketAddr::V4(v4) => Some(*v4.ip()),
                    SocketAddr::V6(_) => None,
                };
                if let Ok(records) = parse(&buffer[..n]) {
                    collected.add(&records, ip);
                }
            }
            // "Refused" is a note that one question found no listener; others may answer.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionRefused) => {}
            Err(e) => return Err(format!("mDNS: {}", e)),
        }
    }
    Ok(collected.printers())
}

pub fn browse(wait: Duration) -> Result<Vec<Found>, String> {
    browse_at(None, wait)
}

/// The address of a `.local` host name, asked of the network.
pub fn resolve(host: &str, wait: Duration) -> Option<Ipv4Addr> {
    let socket = query_socket().ok()?;
    let name = labels(host);
    let packet = query(&[(name.as_slice(), TYPE_A)]);
    for ip in interfaces() {
        use_interface(&socket, ip);
        let _ = socket.send_to(&packet, SocketAddrV4::new(GROUP, PORT));
    }
    let start = Instant::now();
    let mut buffer = [0u8; 9000];
    while start.elapsed() < wait {
        let _ = socket.set_read_timeout(Some(wait.saturating_sub(start.elapsed()).max(Duration::from_millis(10))));
        let Ok((n, _)) = socket.recv_from(&mut buffer) else { continue };
        for r in parse(&buffer[..n]).unwrap_or_default() {
            if let Data::A(ip) = r.data {
                if key(&r.name) == key(&name) && usable(ip) {
                    return Some(ip);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Vec<String> {
        labels(s)
    }

    pub fn printer_records(instance: &str, service: &str, host: &str, ip: Ipv4Addr, port: u16) -> Vec<Record> {
        let full = [vec![instance.to_string()], n(service)].concat();
        vec![
            Record { name: n(service), kind: TYPE_PTR, class: 1, ttl: 4500, data: Data::Ptr(full.clone()) },
            Record { name: full.clone(), kind: TYPE_SRV, class: 1, ttl: 120, data: Data::Srv { priority: 0, weight: 0, port, target: n(host) } },
            Record { name: full, kind: TYPE_TXT, class: 1, ttl: 4500, data: Data::Txt(vec!["txtvers=1".into(), "rp=ipp/print".into(), "ty=Brother HL-L2350DW".into(), "pdl=application/pdf,image/pwg-raster".into(), "URF=W8,SRGB24,RS300".into(), "Color=F".into(), "Duplex=T".into()]) },
            Record { name: n(host), kind: TYPE_A, class: 1, ttl: 120, data: Data::A(ip) },
        ]
    }

    #[test]
    fn query_uses_compression() {
        let a = n("_ipp._tcp.local");
        let b = n("_ipps._tcp.local");
        let q = query(&[(&a, TYPE_PTR), (&b, TYPE_PTR)]);
        // Header with two questions, then "_ipp" "_tcp" "local" 0, type, class with QU bit.
        assert_eq!(&q[..12], &[0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&q[12..33], b"\x04_ipp\x04_tcp\x05local\x00\x00\x0c\x80\x01");
        // The second name ends with a pointer to "_tcp.local" at offset 17.
        assert_eq!(&q[33..], b"\x05_ipps\xc0\x11\x00\x0c\x80\x01");
    }

    #[test]
    fn answers_round_trip_and_join_up() {
        let mut records = printer_records("Office Brother", "_ipp._tcp.local", "BRW1234.local", Ipv4Addr::new(192, 168, 1, 30), 631);
        records[0].class = 0x8001;
        let packet = response(&records);
        // Compression made it smaller than the names written out.
        assert!(packet.len() < 300, "{}", packet.len());
        let parsed = parse(&packet).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].class, 1, "cache flush bit removed");
        assert_eq!(parsed[1..], records[1..]);
        let mut c = Collected::default();
        c.add(&parsed, None);
        let found = c.printers();
        assert_eq!(found.len(), 1);
        let p = &found[0];
        assert_eq!(p.name, "Office Brother");
        assert_eq!(p.uri(), "ipp://192.168.1.30:631/ipp/print");
        assert_eq!(p.model(), "Brother HL-L2350DW");
        assert_eq!(p.formats(), ["application/pdf", "image/pwg-raster", "image/urf"]);
        assert_eq!((p.color(), p.duplex()), (Some(false), Some(true)));
    }

    #[test]
    fn missing_parts_are_asked_for_and_ipp_wins_over_ipps() {
        let mut c = Collected::default();
        let all = printer_records("P", "_ipps._tcp.local", "p.local", Ipv4Addr::new(10, 0, 0, 9), 443);
        c.add(&all[..1], Some(Ipv4Addr::new(10, 0, 0, 9)));
        let want = c.missing();
        assert!(want.contains(&(n("P._ipps._tcp.local"), TYPE_SRV)) && want.contains(&(n("P._ipps._tcp.local"), TYPE_TXT)));
        c.add(&all[1..2], Some(Ipv4Addr::new(10, 0, 0, 9)));
        assert_eq!(c.missing(), vec![(n("p.local"), TYPE_A), (n("P._ipps._tcp.local"), TYPE_TXT)]);
        // Without an A record, where the answer came from is the address.
        assert_eq!(c.printers()[0].uri(), "ipps://10.0.0.9:443/ipp/print");
        c.add(&printer_records("P", "_ipp._tcp.local", "p.local", Ipv4Addr::new(10, 0, 0, 9), 631), Some(Ipv4Addr::new(10, 0, 0, 9)));
        assert_eq!(c.printers().len(), 1);
        assert_eq!(c.printers()[0].uri(), "ipp://10.0.0.9:631/ipp/print");
    }

    #[test]
    fn hostile_packets_fail_cleanly() {
        // A pointer to itself, a pointer forwards, and a cut packet.
        let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0xc0, 12];
        assert!(parse(&p).is_err());
        p[13] = 40;
        assert!(parse(&p).is_err());
        let good = response(&printer_records("X", "_ipp._tcp.local", "x.local", Ipv4Addr::LOCALHOST, 631));
        for cut in 0..good.len() {
            let _ = parse(&good[..cut]);
        }
    }

    #[test]
    fn browse_against_a_fake_responder() {
        // A responder on loopback that answers the PTR question, the way a printer answers
        // a legacy unicast query: straight back to the asking port.
        let responder = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = responder.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            let (len, from) = responder.recv_from(&mut buf).unwrap();
            let questions = &buf[..len];
            assert_eq!(&questions[4..6], &[0, 2]);
            let packet = response(&printer_records("Lab printer", "_ipp._tcp.local", "lab.local", Ipv4Addr::new(127, 0, 0, 1), 8631));
            responder.send_to(&packet, from).unwrap();
        });
        let found = browse_at(Some(at), Duration::from_millis(400)).unwrap();
        thread.join().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uri(), "ipp://127.0.0.1:8631/ipp/print");
    }

    #[test]
    fn hostile_announcements_are_cleaned() {
        let mut records = printer_records("Evil\n\u{1b}[2J printer", "_ipp._tcp.local", "e.local", Ipv4Addr::new(10, 0, 0, 7), 631);
        for rp in ["rp=x\nprinter evil ipp://6.6.6.6/", "rp=x HTTP/1.1\r\nHost: y", "rp=a b", "rp=a\u{2028}b", "rp=a\0"] {
            records[2].data = Data::Txt(vec![rp.into(), "ty=Bad\u{1b}]0;title\u{7}".into()]);
            let mut c = Collected::default();
            c.add(&records, None);
            let p = &c.printers()[0];
            assert_eq!(p.uri(), "ipp://10.0.0.7:631/ipp/print", "{:?}", rp);
            assert_eq!(p.name, "Evil[2J printer");
            assert_eq!(p.model(), "Bad]0;title");
        }
    }

    #[test]
    fn addresses_that_cannot_be_a_printer_are_ignored() {
        let source = Ipv4Addr::new(10, 0, 0, 5);
        for ip in [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 1, 2, 3), Ipv4Addr::UNSPECIFIED, GROUP, Ipv4Addr::BROADCAST] {
            let mut c = Collected::default();
            c.add(&printer_records("P", "_ipp._tcp.local", "p.local", ip, 631), Some(source));
            assert_eq!(c.printers()[0].address, Some(source), "{}", ip);
        }
    }

    #[test]
    fn the_same_name_at_two_addresses_stays_two_printers() {
        let (real, other) = (Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(10, 0, 0, 66));
        let mut c = Collected::default();
        c.add(&printer_records("Office", "_ipps._tcp.local", "o.local", real, 443), Some(real));
        // The same instance and host name from another machine changes nothing of the first.
        c.add(&printer_records("Office", "_ipp._tcp.local", "o.local", other, 631), Some(other));
        c.add(&printer_records("OFFICE", "_ipps._tcp.local", "o.local", other, 443), Some(other));
        let uris: Vec<String> = c.printers().iter().map(Found::uri).collect();
        assert_eq!(uris, ["ipps://10.0.0.2:443/ipp/print", "ipp://10.0.0.66:631/ipp/print"]);
    }

    #[test]
    fn a_flood_is_bounded() {
        let ip = Ipv4Addr::new(10, 0, 0, 3);
        let mut c = Collected::default();
        for source in 0..200u8 {
            for i in 0..200 {
                let records = printer_records(&format!("p{}", i), "_ipp._tcp.local", &format!("h{}.local", i), ip, 631);
                c.add(&records, Some(Ipv4Addr::new(10, 0, 1, source)));
                c.add(&records, Some(Ipv4Addr::new(10, 0, 1, source)));
            }
        }
        assert_eq!(c.0.len(), MAX_SOURCES);
        assert!(c.0.iter().all(|(_, s)| s.ptr.len() == MAX_INSTANCES && s.srv.len() <= MAX_NAMES && s.a.len() <= MAX_NAMES));
        // All announce the same names at one address.
        assert_eq!(c.printers().len(), MAX_INSTANCES);
        assert!(c.missing().is_empty());
    }

    #[test]
    fn questions_are_not_repeated() {
        let mut c = Collected::default();
        let all = printer_records("P", "_ipp._tcp.local", "p.local", Ipv4Addr::new(10, 0, 0, 9), 631);
        c.add(&all[..1], Some(Ipv4Addr::new(10, 0, 0, 1)));
        c.add(&all[..1], Some(Ipv4Addr::new(10, 0, 0, 2)));
        assert_eq!(c.missing().len(), 2);
    }
}
