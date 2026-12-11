//! The few nftables objects the router needs, sent straight over netlink.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NETLINK_NETFILTER: libc::c_int = 12;
const NEWTABLE: u16 = 0;
const DELTABLE: u16 = 2;
const NEWCHAIN: u16 = 3;
const NEWRULE: u16 = 6;

const F_REQUEST: u16 = 1;
const F_ACK: u16 = 4;
const F_CREATE: u16 = 0x400;
const F_APPEND: u16 = 0x800;

const FAMILY_INET: u8 = 1;
const FAMILY_IPV4: u8 = 2;
const HOOK_PREROUTING: u32 = 0;
const HOOK_INPUT: u32 = 1;
const HOOK_FORWARD: u32 = 2;
const HOOK_POSTROUTING: u32 = 4;
const DROP: u32 = 0;
const ACCEPT: u32 = 1;

const META_IIFNAME: u32 = 6;
const META_OIFNAME: u32 = 7;
const META_L4PROTO: u32 = 16;
const META_NFPROTO: u32 = 15;

/// Printer discovery (moorust-desk, print/mdns.rs) asks the multicast DNS group from one of
/// eight ports starting here. The answers come from the printers' own addresses, so
/// connection tracking does not take them for replies.
const MDNS_QUERY_PORT: u16 = 53536;
const MDNS_QUERY_MASK: u16 = 0xfff8;
/// The sources answers are taken from: link-local and private addresses.
const LOCAL_SOURCES: [(Ipv4Addr, u8); 4] = [
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
        }
    }

    pub fn number(self) -> u8 {
        match self {
            Proto::Tcp => 6,
            Proto::Udp => 17,
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "tcp" => Ok(Proto::Tcp),
            "udp" => Ok(Proto::Udp),
            _ => Err(format!("protocol must be tcp or udp, got '{}'", s)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForward {
    pub proto: Proto,
    pub wan_port: u16,
    pub lan_ip: Ipv4Addr,
    pub lan_port: u16,
}

const NAT_TABLE: &str = "moorust_nat";
const FILTER_TABLE: &str = "moorust_filter";
const HOST_TABLE: &str = "moorust_host";

fn attr(kind: u16, data: &[u8]) -> Vec<u8> {
    let len = 4 + data.len();
    let mut v = Vec::with_capacity(len + 3);
    v.extend((len as u16).to_ne_bytes());
    v.extend(kind.to_ne_bytes());
    v.extend(data);
    v.resize(len.div_ceil(4) * 4, 0);
    v
}

fn nested(kind: u16, parts: &[Vec<u8>]) -> Vec<u8> {
    attr(kind | 0x8000, &parts.concat())
}

fn string(kind: u16, s: &str) -> Vec<u8> {
    attr(kind, &[s.as_bytes(), &[0]].concat())
}

/// nftables numbers are big endian.
fn number(kind: u16, n: u32) -> Vec<u8> {
    attr(kind, &n.to_be_bytes())
}

// ───────────── rule expressions ─────────────

fn expr(name: &str, data: Vec<Vec<u8>>) -> Vec<u8> {
    nested(1, &[string(1, name), nested(2, &data)])
}

/// Load packet metadata into register 1.
fn meta(key: u32) -> Vec<u8> {
    expr("meta", vec![number(1, 1), number(2, key)])
}

fn compare(equal: bool, value: &[u8]) -> Vec<u8> {
    expr(
        "cmp",
        vec![
            number(1, 1),
            number(2, if equal { 0 } else { 1 }),
            nested(3, &[attr(1, value)]),
        ],
    )
}

fn interface(key: u32, name: &str, equal: bool) -> [Vec<u8>; 2] {
    let mut padded = [0u8; 16];
    let n = name.len().min(15);
    padded[..n].copy_from_slice(&name.as_bytes()[..n]);
    [meta(key), compare(equal, &padded)]
}

fn protocol(number: u8) -> [Vec<u8>; 2] {
    [meta(META_L4PROTO), compare(true, &[number])]
}

fn destination_port(port: u16) -> [Vec<u8>; 2] {
    let load = expr(
        "payload",
        vec![number(1, 1), number(2, 2), number(3, 2), number(4, 2)],
    );
    [load, compare(true, &port.to_be_bytes())]
}

fn destination_ip(ip: Ipv4Addr) -> [Vec<u8>; 2] {
    // Network header (base=1), IPv4 daddr is at offset 16, length 4.
    let load = expr(
        "payload",
        vec![number(1, 1), number(2, 1), number(3, 16), number(4, 4)],
    );
    [load, compare(true, &ip.octets())]
}

fn dnat_to(ip: Ipv4Addr, port: u16) -> [Vec<u8>; 3] {
    let load_ip = expr(
        "immediate",
        vec![number(1, 1), nested(2, &[attr(1, &ip.octets())])],
    );
    let load_port = expr(
        "immediate",
        vec![number(1, 2), nested(2, &[attr(1, &port.to_be_bytes())])],
    );
    let nat = expr(
        "nat",
        vec![
            number(1, 1), // NFT_NAT_DNAT
            number(2, FAMILY_IPV4 as u32),
            number(3, 1), // NFTA_NAT_REG_ADDR_MIN = NFT_REG_1
            number(5, 2), // NFTA_NAT_REG_PROTO_MIN = NFT_REG_2
        ],
    );
    [load_ip, load_port, nat]
}

/// Matches connections already established, or related to one.
fn established() -> [Vec<u8>; 3] {
    // Connection state is a bit set in host byte order: established = 2, related = 4.
    let mask = 6u32.to_ne_bytes();
    [
        expr("ct", vec![number(1, 1), number(2, 0)]),
        expr(
            "bitwise",
            vec![
                number(1, 1),
                number(2, 1),
                number(3, 4),
                nested(4, &[attr(1, &mask)]),
                nested(5, &[attr(1, &[0; 4])]),
            ],
        ),
        compare(false, &[0; 4]),
    ]
}

/// Load `length` bytes of a header (base 1: network, 2: transport), keep the bits of
/// `mask`, and match `value`.
fn masked(base: u32, offset: u32, mask: &[u8], value: &[u8]) -> [Vec<u8>; 3] {
    let length = mask.len() as u32;
    [
        expr("payload", vec![number(1, 1), number(2, base), number(3, offset), number(4, length)]),
        expr(
            "bitwise",
            vec![
                number(1, 1),
                number(2, 1),
                number(3, length),
                nested(4, &[attr(1, mask)]),
                nested(5, &[attr(1, &vec![0; mask.len()])]),
            ],
        ),
        compare(true, value),
    ]
}

/// Accept UDP from port 5353 of a local network `net`/`prefix` to the discovery ports.
fn mdns_answers(net: Ipv4Addr, prefix: u8) -> Vec<Vec<u8>> {
    let netmask = (u32::MAX << (32 - u32::from(prefix))).to_be_bytes();
    rule(&[
        &[meta(META_NFPROTO), compare(true, &[FAMILY_IPV4])],
        &protocol(17),
        // IPv4 source address, then the UDP source and destination ports.
        &masked(1, 12, &netmask, &net.octets()),
        &masked(2, 0, &[0xff, 0xff], &5353u16.to_be_bytes()),
        &masked(2, 2, &MDNS_QUERY_MASK.to_be_bytes(), &MDNS_QUERY_PORT.to_be_bytes()),
        &[verdict(ACCEPT)],
    ])
}

fn verdict(code: u32) -> Vec<u8> {
    expr(
        "immediate",
        vec![number(1, 0), nested(2, &[nested(2, &[number(1, code)])])],
    )
}

// ───────────── messages ─────────────

#[derive(Default)]
struct Batch {
    bytes: Vec<u8>,
    sequence: u32,
}

impl Batch {
    fn message(&mut self, kind: u16, flags: u16, family: u8, resource: u16, attrs: &[Vec<u8>]) {
        let body = attrs.concat();
        let len = 16 + 4 + body.len();
        self.bytes.extend((len as u32).to_ne_bytes());
        self.bytes.extend(kind.to_ne_bytes());
        self.bytes.extend(flags.to_ne_bytes());
        self.bytes.extend(self.sequence.to_ne_bytes());
        self.bytes.extend(0u32.to_ne_bytes());
        self.bytes.extend([family, 0]);
        self.bytes.extend(resource.to_be_bytes());
        self.bytes.extend(body);
        self.sequence += 1;
    }

    fn command(&mut self, what: u16, flags: u16, family: u8, attrs: &[Vec<u8>]) {
        let kind = (NFNL_SUBSYS_NFTABLES << 8) | what;
        self.message(kind, F_REQUEST | F_ACK | flags, family, 0, attrs);
    }

    /// Start from an empty table, whether or not it existed.
    fn reset_table(&mut self, family: u8, name: &str) {
        self.command(NEWTABLE, F_CREATE, family, &[string(1, name)]);
        self.command(DELTABLE, 0, family, &[string(1, name)]);
    }

    fn table(&mut self, family: u8, name: &str) {
        self.reset_table(family, name);
        self.command(NEWTABLE, F_CREATE, family, &[string(1, name)]);
    }

    #[allow(clippy::too_many_arguments)]
    fn chain(
        &mut self,
        family: u8,
        table: &str,
        name: &str,
        kind: &str,
        hook: u32,
        priority: i32,
        policy: u32,
    ) {
        self.command(
            NEWCHAIN,
            F_CREATE,
            family,
            &[
                string(1, table),
                string(3, name),
                nested(4, &[number(1, hook), number(2, priority as u32)]),
                number(5, policy),
                string(7, kind),
            ],
        );
    }

    fn rule(&mut self, family: u8, table: &str, chain: &str, expressions: Vec<Vec<u8>>) {
        self.command(
            NEWRULE,
            F_CREATE | F_APPEND,
            family,
            &[string(1, table), string(2, chain), nested(4, &expressions)],
        );
    }

    /// Apply everything atomically: the kernel either takes the whole batch or nothing.
    fn send(commands: impl FnOnce(&mut Batch)) -> io::Result<()> {
        let mut batch = Batch::default();
        batch.message(0x10, F_REQUEST, 0, NFNL_SUBSYS_NFTABLES, &[]);
        commands(&mut batch);
        let expected = batch.sequence - 1;
        batch.message(0x11, F_REQUEST, 0, NFNL_SUBSYS_NFTABLES, &[]);

        // SAFETY: a new descriptor that OwnedFd then owns.
        let fd = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                NETLINK_NETFILTER,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        let timeout = libc::timeval {
            tv_sec: 5,
            tv_usec: 0,
        };
        // SAFETY: pointers and lengths describe live local values.
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&timeout as *const libc::timeval).cast(),
                std::mem::size_of_val(&timeout) as libc::socklen_t,
            );
            if libc::send(fd.as_raw_fd(), batch.bytes.as_ptr().cast(), batch.bytes.len(), 0) < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let mut acked = 0;
        let mut buf = [0u8; 8192];
        while acked < expected {
            // SAFETY: the buffer is valid for its whole length.
            let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut at = 0;
            while at + 20 <= n as usize {
                let word = |i: usize| u32::from_ne_bytes(buf[i..i + 4].try_into().unwrap());
                let len = word(at) as usize;
                if u16::from_ne_bytes([buf[at + 4], buf[at + 5]]) == libc::NLMSG_ERROR as u16 {
                    let code = word(at + 16) as i32;
                    if code != 0 {
                        return Err(io::Error::from_raw_os_error(-code));
                    }
                    acked += 1;
                }
                if len < 16 {
                    break;
                }
                at += len.div_ceil(4) * 4;
            }
        }
        Ok(())
    }
}

fn rule(parts: &[&[Vec<u8>]]) -> Vec<Vec<u8>> {
    parts.concat()
}

/// Masquerade out of `wan`, forward LAN to WAN, apply DNAT port forwards, and refuse new WAN input.
pub fn apply_router(
    wan: &str,
    lan: &str,
    ssh_from_wan: bool,
    forwards: &[PortForward],
) -> io::Result<()> {
    Batch::send(|b| {
        b.table(FAMILY_IPV4, NAT_TABLE);
        b.chain(FAMILY_IPV4, NAT_TABLE, "prerouting", "nat", HOOK_PREROUTING, -100, ACCEPT);
        for pf in forwards {
            b.rule(
                FAMILY_IPV4,
                NAT_TABLE,
                "prerouting",
                rule(&[
                    &interface(META_IIFNAME, wan, true),
                    &protocol(pf.proto.number()),
                    &destination_port(pf.wan_port),
                    &dnat_to(pf.lan_ip, pf.lan_port),
                ]),
            );
        }

        b.chain(FAMILY_IPV4, NAT_TABLE, "postrouting", "nat", HOOK_POSTROUTING, 100, ACCEPT);
        let masquerade = vec![expr("masq", Vec::new())];
        b.rule(
            FAMILY_IPV4,
            NAT_TABLE,
            "postrouting",
            rule(&[&interface(META_OIFNAME, wan, true), &masquerade]),
        );

        let (f, t) = (FAMILY_INET, FILTER_TABLE);
        b.table(f, t);
        b.chain(f, t, "input", "filter", HOOK_INPUT, 0, ACCEPT);
        let accept = vec![verdict(ACCEPT)];
        b.rule(f, t, "input", rule(&[&interface(META_IIFNAME, wan, false), &accept]));
        b.rule(f, t, "input", rule(&[&established(), &accept]));
        // ICMP and ICMPv6 (neighbour discovery), and replies to our own DHCP client.
        b.rule(f, t, "input", rule(&[&protocol(1), &accept]));
        b.rule(f, t, "input", rule(&[&protocol(58), &accept]));
        b.rule(f, t, "input", rule(&[&protocol(17), &destination_port(68), &accept]));
        if ssh_from_wan {
            b.rule(f, t, "input", rule(&[&protocol(6), &destination_port(22), &accept]));
        }
        b.rule(f, t, "input", vec![verdict(DROP)]);

        b.chain(f, t, "forward", "filter", HOOK_FORWARD, 0, DROP);
        b.rule(
            f,
            t,
            "forward",
            rule(&[
                &interface(META_IIFNAME, lan, true),
                &interface(META_OIFNAME, wan, true),
                &accept,
            ]),
        );
        b.rule(
            f,
            t,
            "forward",
            rule(&[
                &interface(META_IIFNAME, wan, true),
                &interface(META_OIFNAME, lan, true),
                &established(),
                &accept,
            ]),
        );
        for pf in forwards {
            b.rule(
                f,
                t,
                "forward",
                rule(&[
                    &interface(META_IIFNAME, wan, true),
                    &interface(META_OIFNAME, lan, true),
                    &destination_ip(pf.lan_ip),
                    &protocol(pf.proto.number()),
                    &destination_port(pf.lan_port),
                    &accept,
                ]),
            );
        }
    })
}

/// Server firewall: drop incoming packets except replies, loopback, ICMP, the DHCP client
/// and the listed ports. A drop here wins over an accept in the router's own table.
pub fn apply_host(ports: &[(Proto, u16)], trusted_interface: Option<&str>) -> io::Result<()> {
    Batch::send(|b| {
        let (f, t) = (FAMILY_INET, HOST_TABLE);
        b.table(f, t);
        b.chain(f, t, "input", "filter", HOOK_INPUT, 10, ACCEPT);
        let accept = vec![verdict(ACCEPT)];
        for name in std::iter::once("lo").chain(trusted_interface) {
            b.rule(f, t, "input", rule(&[&interface(META_IIFNAME, name, true), &accept]));
        }
        b.rule(f, t, "input", rule(&[&established(), &accept]));
        b.rule(f, t, "input", rule(&[&protocol(1), &accept]));
        b.rule(f, t, "input", rule(&[&protocol(58), &accept]));
        b.rule(f, t, "input", rule(&[&protocol(17), &destination_port(68), &accept]));
        for (net, prefix) in LOCAL_SOURCES {
            b.rule(f, t, "input", mdns_answers(net, prefix));
        }
        for (proto, port) in ports {
            b.rule(
                f,
                t,
                "input",
                rule(&[&protocol(proto.number()), &destination_port(*port), &accept]),
            );
        }
        b.rule(f, t, "input", vec![verdict(DROP)]);
    })
}

pub fn remove_host() -> io::Result<()> {
    Batch::send(|b| b.reset_table(FAMILY_INET, HOST_TABLE))
}

pub fn remove_router() -> io::Result<()> {
    Batch::send(|b| {
        b.reset_table(FAMILY_IPV4, NAT_TABLE);
        b.reset_table(FAMILY_INET, FILTER_TABLE);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_ports_match_the_printer_search() {
        let mdns = include_str!("../../moorust-desk/src/print/mdns.rs");
        assert!(mdns.contains(&format!("QUERY_PORT: u16 = {};", MDNS_QUERY_PORT)));
        assert!(mdns.contains(&format!("QUERY_PORTS: u16 = {};", (!MDNS_QUERY_MASK) + 1)));
        assert_eq!(MDNS_QUERY_PORT & MDNS_QUERY_MASK, MDNS_QUERY_PORT);
        for (net, prefix) in LOCAL_SOURCES {
            assert_eq!(u32::from(net) & !(u32::MAX << (32 - u32::from(prefix))), 0, "{}", net);
        }
    }

    /// Does the kernel take the rules? Run only in a network namespace of its own:
    /// `unshare -rn cargo test -p moorust-net ... -- --ignored`.
    #[test]
    #[ignore]
    fn kernel_accepts_the_host_firewall() {
        let devices = std::fs::read_to_string("/proc/net/dev").unwrap();
        let names: Vec<&str> = devices.lines().filter_map(|l| l.split_once(':')).map(|(n, _)| n.trim()).collect();
        assert_eq!(names, ["lo"], "not in an empty network namespace: leaving the firewall alone");
        apply_host(&[(Proto::Tcp, 22)], Some("lan0")).unwrap();
        remove_host().unwrap();
    }

    #[test]
    fn attributes_are_padded() {
        assert_eq!(string(1, "ab").len(), 8);
        assert_eq!(string(1, "abcd").len(), 12);
        assert_eq!(u16::from_ne_bytes([string(1, "abcd")[0], string(1, "abcd")[1]]), 9);
    }
}
