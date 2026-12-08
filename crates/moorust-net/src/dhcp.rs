use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, Socket, Type};

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;

pub struct DhcpLease {
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub router: Option<Ipv4Addr>,
    pub dns_servers: Vec<Ipv4Addr>,
    pub lease_secs: Option<u32>,
}

struct ParsedPacket {
    msg_type: u8,
    yiaddr: Ipv4Addr,
    server_id: Option<Ipv4Addr>,
    subnet_mask: Option<Ipv4Addr>,
    router: Option<Ipv4Addr>,
    dns_servers: Vec<Ipv4Addr>,
    lease_secs: Option<u32>,
}

fn make_xid(mac: [u8; 6]) -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0x1234_5678);
    let mac_tail = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]);
    nanos ^ mac_tail ^ 0xA55A_3C3C
}

fn build_packet(
    xid: u32,
    mac: [u8; 6],
    msg_type: u8,
    requested_ip: Option<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 240];
    pkt[0] = 1; // BOOTREQUEST
    pkt[1] = 1; // Ethernet (10Mb)
    pkt[2] = 6; // Hardware addr len
    pkt[3] = 0; // Hops
    pkt[4..8].copy_from_slice(&xid.to_be_bytes());
    // Broadcast flag (0x8000) so server replies to 255.255.255.255:68 before interface has IP
    pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    pkt[28..34].copy_from_slice(&mac);
    pkt[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // Option 53: DHCP Message Type
    pkt.extend_from_slice(&[53, 1, msg_type]);

    // Option 61: Client Identifier
    pkt.extend_from_slice(&[61, 7, 1]);
    pkt.extend_from_slice(&mac);

    if let Some(ip) = requested_ip {
        pkt.extend_from_slice(&[50, 4]);
        pkt.extend_from_slice(&ip.octets());
    }
    if let Some(sid) = server_id {
        pkt.extend_from_slice(&[54, 4]);
        pkt.extend_from_slice(&sid.octets());
    }

    // Option 12: Hostname ("moorust")
    let host = b"moorust";
    pkt.push(12);
    pkt.push(host.len() as u8);
    pkt.extend_from_slice(host);

    // Option 55: Parameter Request List (Subnet Mask, Router, DNS, Domain, Lease Time)
    pkt.extend_from_slice(&[55, 5, 1, 3, 6, 15, 51]);

    // Option 255: End
    pkt.push(255);
    if pkt.len() < 300 {
        pkt.resize(300, 0);
    }
    pkt
}

fn parse_reply(buf: &[u8], expected_xid: u32, mac: [u8; 6]) -> Option<ParsedPacket> {
    if buf.len() < 240 || buf[0] != 2 {
        return None;
    }
    let xid = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if xid != expected_xid || buf[28..34] != mac {
        return None;
    }
    if buf[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let yiaddr = Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]);
    let mut msg_type = 0u8;
    let mut server_id = None;
    let mut subnet_mask = None;
    let mut router = None;
    let mut dns_servers = Vec::new();
    let mut lease_secs = None;

    let mut i = 240;
    while i < buf.len() {
        let code = buf[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= buf.len() {
            break;
        }
        let len = buf[i + 1] as usize;
        if i + 2 + len > buf.len() {
            break;
        }
        let val = &buf[i + 2..i + 2 + len];
        match code {
            53 if len == 1 => msg_type = val[0],
            54 if len == 4 => server_id = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            1 if len == 4 => subnet_mask = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            3 if len >= 4 => router = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            6 if len >= 4 => {
                for chunk in val.chunks_exact(4) {
                    dns_servers.push(Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]));
                }
            }
            51 if len == 4 => {
                lease_secs = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            _ => {}
        }
        i += 2 + len;
    }

    if msg_type == 0 {
        return None;
    }

    Some(ParsedPacket {
        msg_type,
        yiaddr,
        server_id,
        subnet_mask,
        router,
        dns_servers,
        lease_secs,
    })
}

fn mask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).leading_ones() as u8
}

pub fn discover_and_request(iface: &str, mac: [u8; 6]) -> Result<DhcpLease, String> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("dhcp socket: {}", e))?;
    sock.set_reuse_address(true)
        .map_err(|e| format!("SO_REUSEADDR: {}", e))?;
    sock.set_broadcast(true)
        .map_err(|e| format!("SO_BROADCAST: {}", e))?;
    sock.bind_device(Some(iface.as_bytes()))
        .map_err(|e| format!("SO_BINDTODEVICE({}): {}", iface, e))?;
    sock.set_read_timeout(Some(Duration::from_millis(1500)))
        .map_err(|e| format!("set_read_timeout: {}", e))?;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 68).into())
        .map_err(|e| format!("bind 0.0.0.0:68: {}", e))?;

    let udp: UdpSocket = sock.into();
    let bcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, 67);
    let xid = make_xid(mac);

    let discover = build_packet(xid, mac, DHCP_DISCOVER, None, None);
    let mut offer = None;
    let mut buf = [0u8; 1500];

    for _attempt in 0..3 {
        udp.send_to(&discover, bcast)
            .map_err(|e| format!("send DHCPDISCOVER: {}", e))?;
        while let Ok((n, _)) = udp.recv_from(&mut buf) {
            if let Some(pkt) = parse_reply(&buf[..n], xid, mac) {
                if pkt.msg_type == DHCP_OFFER {
                    offer = Some(pkt);
                    break;
                }
            }
        }
        if offer.is_some() {
            break;
        }
    }

    let offer = offer.ok_or_else(|| format!("no DHCPOFFER received on {}", iface))?;

    let request = build_packet(
        xid,
        mac,
        DHCP_REQUEST,
        Some(offer.yiaddr),
        offer.server_id,
    );
    let mut ack = None;
    for _attempt in 0..3 {
        udp.send_to(&request, bcast)
            .map_err(|e| format!("send DHCPREQUEST: {}", e))?;
        while let Ok((n, _)) = udp.recv_from(&mut buf) {
            if let Some(pkt) = parse_reply(&buf[..n], xid, mac) {
                if pkt.msg_type == DHCP_ACK {
                    ack = Some(pkt);
                    break;
                }
            }
        }
        if ack.is_some() {
            break;
        }
    }

    let ack = ack.ok_or_else(|| format!("no DHCPACK received on {}", iface))?;
    let prefix_len = ack
        .subnet_mask
        .or(offer.subnet_mask)
        .map(mask_to_prefix)
        .unwrap_or(24);

    Ok(DhcpLease {
        ip: ack.yiaddr,
        prefix_len,
        router: ack.router.or(offer.router),
        dns_servers: if !ack.dns_servers.is_empty() {
            ack.dns_servers
        } else {
            offer.dns_servers
        },
        lease_secs: ack.lease_secs.or(offer.lease_secs),
    })
}
