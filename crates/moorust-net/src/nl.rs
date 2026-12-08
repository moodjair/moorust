//! Shared Netlink model + helpers used by ifconfig / ip / route / netconf.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use futures::stream::TryStreamExt;
use rtnetlink::packet_route::address::{AddressAttribute, AddressMessage, AddressScope};
use rtnetlink::packet_route::link::{LinkAttribute, State};
use rtnetlink::packet_route::route::{RouteAddress, RouteAttribute, RouteMessage, RouteScope};
use rtnetlink::{Handle, LinkMessageBuilder, LinkUnspec, RouteMessageBuilder};

pub const IFF_UP: u32 = 0x1;
pub const IFF_BROADCAST: u32 = 0x2;
pub const IFF_LOOPBACK: u32 = 0x8;
pub const IFF_POINTOPOINT: u32 = 0x10;
pub const IFF_RUNNING: u32 = 0x40;
pub const IFF_NOARP: u32 = 0x80;
pub const IFF_PROMISC: u32 = 0x100;
pub const IFF_ALLMULTI: u32 = 0x200;
pub const IFF_MULTICAST: u32 = 0x1000;
pub const IFF_LOWER_UP: u32 = 0x10000;

pub const SCOPE_UNIVERSE: u8 = 0;
pub const SCOPE_LINK: u8 = 253;
pub const SCOPE_HOST: u8 = 254;

#[derive(Clone, Debug)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub flags: u32,
    pub mtu: u32,
    pub mac: Option<Vec<u8>>,
    pub brd: Option<Vec<u8>>,
    pub qdisc: String,
    pub oper: &'static str,
    pub txqlen: Option<u32>,
}

impl Link {
    pub fn is_up(&self) -> bool {
        self.flags & IFF_UP != 0
    }
    pub fn is_loopback(&self) -> bool {
        self.flags & IFF_LOOPBACK != 0
    }
}

#[derive(Clone, Debug)]
pub struct Addr {
    pub index: u32,
    pub ip: IpAddr,
    pub prefix: u8,
    pub brd: Option<Ipv4Addr>,
    pub scope: u8,
    pub label: Option<String>,
    pub msg: AddressMessage,
}

#[derive(Clone, Debug)]
pub struct Route {
    pub dst: Option<IpAddr>,
    pub plen: u8,
    pub gw: Option<IpAddr>,
    pub oif: Option<u32>,
    pub metric: u32,
    pub proto: u8,
    pub scope: u8,
    pub prefsrc: Option<IpAddr>,
    pub msg: RouteMessage,
}

/// Translate a netlink error into an iproute2-style message.
pub fn nlerr(e: rtnetlink::Error) -> String {
    if let rtnetlink::Error::NetlinkError(err) = &e {
        let code = err.raw_code().abs();
        let txt = match code {
            1 => "Operation not permitted",
            2 => "No such file or directory",
            3 => "No such process",
            6 | 19 => "No such device",
            13 => "Permission denied",
            16 => "Device or resource busy",
            17 => "File exists",
            22 => "Invalid argument",
            95 => "Operation not supported",
            98 => "Address already in use",
            99 => "Cannot assign requested address",
            101 => "Network is unreachable",
            _ => return format!("RTNETLINK answers: error {}", code),
        };
        return format!("RTNETLINK answers: {}", txt);
    }
    e.to_string()
}

pub fn fmt_mac(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{:02x}", x))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn parse_mac(s: &str) -> Result<Vec<u8>, String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("\"{}\" is invalid lladdr.", s));
    }
    parts
        .iter()
        .map(|p| u8::from_str_radix(p, 16).map_err(|_| format!("\"{}\" is invalid lladdr.", s)))
        .collect()
}

pub fn prefix_to_mask(p: u8) -> Ipv4Addr {
    let p = p.min(32) as u32;
    Ipv4Addr::from(if p == 0 { 0 } else { u32::MAX << (32 - p) })
}

pub fn mask_to_prefix(m: Ipv4Addr) -> Result<u8, String> {
    let v = u32::from(m);
    if v.leading_ones() + v.trailing_zeros() == 32 || v == 0 {
        Ok(v.leading_ones() as u8)
    } else {
        Err(format!("invalid netmask {}", m))
    }
}

pub fn broadcast_of(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(ip) | !u32::from(prefix_to_mask(prefix)))
}

pub fn network_of(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(ip) & u32::from(prefix_to_mask(prefix)))
}

/// Parse `ip/prefix` (IPv4 or IPv6). A bare IPv4 address means /32.
pub fn parse_cidr(s: &str) -> Result<(IpAddr, u8), String> {
    let (ip_s, pfx) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (s, None),
    };
    let ip: IpAddr = ip_s
        .parse()
        .map_err(|_| format!("Error: inet prefix is expected rather than \"{}\".", s))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let p = match pfx {
        Some(p) => p
            .parse::<u8>()
            .ok()
            .filter(|v| *v <= max)
            .ok_or_else(|| format!("Error: argument \"{}\" is wrong: invalid prefix", s))?,
        None => max,
    };
    Ok((ip, p))
}

fn ra_to_ip(a: &RouteAddress) -> Option<IpAddr> {
    match a {
        RouteAddress::Inet(v) => Some(IpAddr::V4(*v)),
        RouteAddress::Inet6(v) => Some(IpAddr::V6(*v)),
        _ => None,
    }
}

pub async fn get_links(h: &Handle) -> Result<Vec<Link>, String> {
    let mut s = h.link().get().execute();
    let mut out = Vec::new();
    while let Some(m) = s.try_next().await.map_err(nlerr)? {
        let mut l = Link {
            index: m.header.index,
            name: format!("if{}", m.header.index),
            flags: m.header.flags.bits(),
            mtu: 0,
            mac: None,
            brd: None,
            qdisc: "noop".into(),
            oper: "UNKNOWN",
            txqlen: None,
        };
        for a in m.attributes {
            match a {
                LinkAttribute::IfName(n) => l.name = n,
                LinkAttribute::Mtu(v) => l.mtu = v,
                LinkAttribute::Address(b) => l.mac = Some(b),
                LinkAttribute::Broadcast(b) => l.brd = Some(b),
                LinkAttribute::Qdisc(q) => l.qdisc = q,
                LinkAttribute::TxQueueLen(q) => l.txqlen = Some(q),
                LinkAttribute::OperState(st) => {
                    l.oper = match st {
                        State::Up => "UP",
                        State::Down => "DOWN",
                        State::LowerLayerDown => "LOWERLAYERDOWN",
                        State::Dormant => "DORMANT",
                        State::NotPresent => "NOTPRESENT",
                        State::Testing => "TESTING",
                        _ => "UNKNOWN",
                    }
                }
                _ => {}
            }
        }
        out.push(l);
    }
    out.sort_by_key(|l| l.index);
    Ok(out)
}

pub async fn find_link(h: &Handle, name: &str) -> Result<Link, String> {
    get_links(h)
        .await?
        .into_iter()
        .find(|l| l.name == name)
        .ok_or_else(|| format!("Device \"{}\" does not exist.", name))
}

pub async fn get_addrs(h: &Handle) -> Result<Vec<Addr>, String> {
    let mut s = h.address().get().execute();
    let mut out = Vec::new();
    while let Some(m) = s.try_next().await.map_err(nlerr)? {
        let mut addr = None;
        let mut local = None;
        let mut brd = None;
        let mut label = None;
        for a in &m.attributes {
            match a {
                AddressAttribute::Address(ip) => addr = Some(*ip),
                AddressAttribute::Local(ip) => local = Some(*ip),
                AddressAttribute::Broadcast(b) => brd = Some(*b),
                AddressAttribute::Label(l) => label = Some(l.clone()),
                _ => {}
            }
        }
        if let Some(ip) = local.or(addr) {
            out.push(Addr {
                index: m.header.index,
                ip,
                prefix: m.header.prefix_len,
                brd,
                scope: u8::from(m.header.scope),
                label,
                msg: m,
            });
        }
    }
    Ok(out)
}

pub async fn get_routes(h: &Handle, v6: bool) -> Result<Vec<Route>, String> {
    let q = if v6 {
        RouteMessageBuilder::<Ipv6Addr>::new().build()
    } else {
        RouteMessageBuilder::<Ipv4Addr>::new().build()
    };
    let mut s = h.route().get(q).execute();
    let mut out = Vec::new();
    while let Some(m) = s.try_next().await.map_err(nlerr)? {
        let mut r = Route {
            dst: None,
            plen: m.header.destination_prefix_length,
            gw: None,
            oif: None,
            metric: 0,
            proto: u8::from(m.header.protocol),
            scope: u8::from(m.header.scope),
            prefsrc: None,
            msg: m.clone(),
        };
        let mut table = m.header.table as u32;
        for a in &m.attributes {
            match a {
                RouteAttribute::Destination(d) => r.dst = ra_to_ip(d),
                RouteAttribute::Gateway(g) => r.gw = ra_to_ip(g),
                RouteAttribute::PrefSource(p) => r.prefsrc = ra_to_ip(p),
                RouteAttribute::Oif(i) => r.oif = Some(*i),
                RouteAttribute::Priority(p) => r.metric = *p,
                RouteAttribute::Table(t) => table = *t,
                _ => {}
            }
        }
        if table == 254 {
            out.push(r);
        }
    }
    Ok(out)
}

pub async fn link_set(
    h: &Handle,
    idx: u32,
    up: Option<bool>,
    mtu: Option<u32>,
    mac: Option<Vec<u8>>,
) -> Result<(), String> {
    let mut b = LinkMessageBuilder::<LinkUnspec>::new().index(idx);
    match up {
        Some(true) => b = b.up(),
        Some(false) => b = b.down(),
        None => {}
    }
    if let Some(m) = mtu {
        b = b.mtu(m);
    }
    if let Some(m) = mac {
        b = b.address(m);
    }
    h.link().set(b.build()).execute().await.map_err(nlerr)
}

pub async fn link_up(h: &Handle, idx: u32) -> Result<(), String> {
    link_set(h, idx, Some(true), None, None).await
}

/// Add an address (idempotent: EEXIST is ignored). IPv4 gets a computed broadcast.
pub async fn add_addr(h: &Handle, idx: u32, ip: IpAddr, prefix: u8) -> Result<(), String> {
    add_addr_brd(h, idx, ip, prefix, None).await
}

pub async fn add_addr_brd(
    h: &Handle,
    idx: u32,
    ip: IpAddr,
    prefix: u8,
    brd: Option<Ipv4Addr>,
) -> Result<(), String> {
    let mut req = h.address().add(idx, ip, prefix);
    if let IpAddr::V4(v4) = ip {
        let msg = req.message_mut();
        if v4.is_loopback() {
            msg.header.scope = AddressScope::Host;
        } else if v4.is_link_local() {
            msg.header.scope = AddressScope::Link;
        }
        let b = brd.or_else(|| (prefix <= 30 && !v4.is_loopback()).then(|| broadcast_of(v4, prefix)));
        if let Some(b) = b {
            msg.attributes.push(AddressAttribute::Broadcast(b));
        }
    }
    match req.execute().await {
        Ok(()) => Ok(()),
        Err(rtnetlink::Error::NetlinkError(err)) if err.raw_code() == -17 => Ok(()),
        Err(e) => Err(nlerr(e)),
    }
}

pub async fn del_addr(h: &Handle, idx: u32, ip: IpAddr, prefix: u8) -> Result<(), String> {
    let all = get_addrs(h).await?;
    let a = all
        .into_iter()
        .find(|a| a.index == idx && a.ip == ip && a.prefix == prefix)
        .ok_or_else(|| "RTNETLINK answers: Cannot assign requested address".to_string())?;
    h.address().del(a.msg).execute().await.map_err(nlerr)
}

pub async fn flush_addrs(h: &Handle, idx: u32, v4: bool, v6: bool) -> Result<usize, String> {
    let mut n = 0;
    for a in get_addrs(h).await? {
        if a.index != idx {
            continue;
        }
        if (a.ip.is_ipv4() && v4) || (a.ip.is_ipv6() && v6) {
            if h.address().del(a.msg).execute().await.is_ok() {
                n += 1;
            }
        }
    }
    Ok(n)
}

pub async fn route_add(
    h: &Handle,
    dst: Ipv4Addr,
    plen: u8,
    gw: Option<Ipv4Addr>,
    oif: Option<u32>,
    metric: Option<u32>,
) -> Result<(), String> {
    let mut b = RouteMessageBuilder::<Ipv4Addr>::new();
    if plen > 0 || !dst.is_unspecified() {
        b = b.destination_prefix(dst, plen);
    }
    if let Some(g) = gw {
        b = b.gateway(g);
    } else {
        b = b.scope(RouteScope::Link);
    }
    if let Some(i) = oif {
        b = b.output_interface(i);
    }
    if let Some(m) = metric {
        b = b.priority(m);
    }
    h.route().add(b.build()).execute().await.map_err(nlerr)
}

pub async fn add_default_route(h: &Handle, gw: Ipv4Addr) -> Result<(), String> {
    match route_add(h, Ipv4Addr::UNSPECIFIED, 0, Some(gw), None, None).await {
        Ok(()) => Ok(()),
        Err(e) if e.contains("File exists") => Ok(()),
        Err(e) => Err(e),
    }
}

/// Delete IPv4 routes matching the filter. Returns how many were removed.
pub async fn route_del(
    h: &Handle,
    dst: Option<(Ipv4Addr, u8)>,
    gw: Option<Ipv4Addr>,
    oif: Option<u32>,
    metric: Option<u32>,
) -> Result<usize, String> {
    let mut n = 0;
    for r in get_routes(h, false).await? {
        if let Some((d, p)) = dst {
            let rd = match r.dst {
                Some(IpAddr::V4(v)) => v,
                None => Ipv4Addr::UNSPECIFIED,
                _ => continue,
            };
            if rd != d || r.plen != p {
                continue;
            }
        }
        if let Some(g) = gw {
            if r.gw != Some(IpAddr::V4(g)) {
                continue;
            }
        }
        if oif.is_some() && r.oif != oif {
            continue;
        }
        if metric.is_some() && Some(r.metric) != metric {
            continue;
        }
        h.route().del(r.msg).execute().await.map_err(nlerr)?;
        n += 1;
    }
    Ok(n)
}

pub async fn flush_default_routes(h: &Handle, oif: Option<u32>) {
    let _ = route_del(h, Some((Ipv4Addr::UNSPECIFIED, 0)), None, oif, None).await;
}

pub fn ifname_map(links: &[Link]) -> HashMap<u32, String> {
    links.iter().map(|l| (l.index, l.name.clone())).collect()
}

/// /proc/net/dev: name -> [rx_bytes, rx_packets, rx_errs, rx_drop, ..., tx_bytes, tx_packets, tx_errs, tx_drop, ...]
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
    pub collisions: u64,
    pub multicast: u64,
}

pub fn proc_net_dev() -> HashMap<String, Stats> {
    let mut m = HashMap::new();
    let txt = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    for line in txt.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let v: Vec<u64> = rest
            .split_whitespace()
            .map(|x| x.parse().unwrap_or(0))
            .collect();
        if v.len() < 16 {
            continue;
        }
        m.insert(
            name.trim().to_string(),
            Stats {
                rx_bytes: v[0],
                rx_packets: v[1],
                rx_errors: v[2],
                rx_dropped: v[3],
                multicast: v[7],
                tx_bytes: v[8],
                tx_packets: v[9],
                tx_errors: v[10],
                tx_dropped: v[11],
                collisions: v[13],
            },
        );
    }
    m
}

pub fn read_ip_forward() -> bool {
    fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

pub fn write_ip_forward(on: bool) {
    let _ = fs::write("/proc/sys/net/ipv4/ip_forward", if on { "1\n" } else { "0\n" });
}

pub fn write_resolv_conf(dns: &[Ipv4Addr]) {
    if dns.is_empty() {
        return;
    }
    let _ = fs::create_dir_all("/etc");
    let mut body = String::from("# Generated by MooRust netctl\n");
    for ns in dns {
        body.push_str(&format!("nameserver {}\n", ns));
    }
    let _ = fs::write("/etc/resolv.conf", body);
}

pub fn read_resolv_conf() -> Vec<Ipv4Addr> {
    fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|r| r.trim().parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks() {
        assert_eq!(prefix_to_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(prefix_to_mask(0), Ipv4Addr::new(0, 0, 0, 0));
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 240, 0)).unwrap(), 20);
        assert!(mask_to_prefix(Ipv4Addr::new(255, 0, 255, 0)).is_err());
        assert_eq!(
            broadcast_of(Ipv4Addr::new(10, 0, 2, 15), 24),
            Ipv4Addr::new(10, 0, 2, 255)
        );
    }

    #[test]
    fn cidr() {
        assert_eq!(parse_cidr("10.0.0.1/8").unwrap().1, 8);
        assert_eq!(parse_cidr("10.0.0.1").unwrap().1, 32);
        assert!(parse_cidr("10.0.0.1/33").is_err());
    }
}
