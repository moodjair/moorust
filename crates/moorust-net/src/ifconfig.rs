//! net-tools style `ifconfig`.

use std::net::{IpAddr, Ipv4Addr};

use rtnetlink::Handle;

use crate::nl::*;

pub fn human(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{:.1} {}", v, units[u])
}

fn flags_str(f: u32) -> String {
    let table = [
        (IFF_UP, "UP"),
        (IFF_BROADCAST, "BROADCAST"),
        (IFF_LOOPBACK, "LOOPBACK"),
        (IFF_POINTOPOINT, "POINTOPOINT"),
        (IFF_RUNNING, "RUNNING"),
        (IFF_NOARP, "NOARP"),
        (IFF_PROMISC, "PROMISC"),
        (IFF_ALLMULTI, "ALLMULTI"),
        (IFF_MULTICAST, "MULTICAST"),
    ];
    let names: Vec<&str> = table
        .iter()
        .filter(|(b, _)| f & b != 0)
        .map(|(_, n)| *n)
        .collect();
    format!("{}<{}>", f & 0xffff, names.join(","))
}

fn show(l: &Link, addrs: &[Addr], stats: Option<&Stats>) {
    println!("{}: flags={}  mtu {}", l.name, flags_str(l.flags), l.mtu);
    for a in addrs.iter().filter(|a| a.index == l.index) {
        match a.ip {
            IpAddr::V4(v4) => {
                let mut s = format!("        inet {}  netmask {}", v4, prefix_to_mask(a.prefix));
                if let Some(b) = a.brd {
                    s.push_str(&format!("  broadcast {}", b));
                }
                println!("{}", s);
            }
            IpAddr::V6(v6) => {
                let scope = match a.scope {
                    SCOPE_HOST => "0x10<host>",
                    SCOPE_LINK => "0x20<link>",
                    5 => "0x5<site>",
                    _ => "0x0<global>",
                };
                println!("        inet6 {}  prefixlen {}  scopeid {}", v6, a.prefix, scope);
            }
        }
    }
    let kind = if l.is_loopback() { "Local Loopback" } else { "Ethernet" };
    if l.is_loopback() {
        println!(
            "        loop  txqueuelen {}  ({})",
            l.txqlen.unwrap_or(1000),
            kind
        );
    } else if let Some(m) = &l.mac {
        println!(
            "        ether {}  txqueuelen {}  ({})",
            fmt_mac(m),
            l.txqlen.unwrap_or(0),
            kind
        );
    }
    let z = Stats::default();
    let s = stats.unwrap_or(&z);
    println!("        RX packets {}  bytes {} ({})", s.rx_packets, s.rx_bytes, human(s.rx_bytes));
    println!("        RX errors {}  dropped {}  overruns 0  frame 0", s.rx_errors, s.rx_dropped);
    println!("        TX packets {}  bytes {} ({})", s.tx_packets, s.tx_bytes, human(s.tx_bytes));
    println!(
        "        TX errors {}  dropped {} overruns 0  carrier 0  collisions {}",
        s.tx_errors, s.tx_dropped, s.collisions
    );
    println!();
}

fn classful_prefix(ip: Ipv4Addr) -> u8 {
    match ip.octets()[0] {
        0..=127 => 8,
        128..=191 => 16,
        _ => 24,
    }
}

pub async fn run(h: &Handle, args: &[String]) -> Result<(), String> {
    let mut all = false;
    let mut short = false;
    let mut rest: Vec<&str> = Vec::new();
    for a in args {
        match a.as_str() {
            "-a" => all = true,
            "-s" => short = true,
            "-v" => {}
            "-h" | "--help" => {
                println!("Usage:\n  ifconfig [-a] [-s] [<interface>]\n  ifconfig <interface> [<ip>[/<prefix>]] [netmask <mask>] [broadcast <addr>] [mtu <N>] [up|down]");
                return Ok(());
            }
            s => rest.push(s),
        }
    }
    let links = get_links(h).await?;
    let addrs = get_addrs(h).await?;
    let stats = proc_net_dev();

    if rest.is_empty() {
        if short {
            println!("Iface      MTU    RX-OK RX-ERR RX-DRP    TX-OK TX-ERR TX-DRP Flg");
            for l in &links {
                let s = stats.get(&l.name).copied().unwrap_or_default();
                let mut f = String::new();
                if l.is_loopback() { f.push('L'); }
                if l.flags & IFF_BROADCAST != 0 { f.push('B'); }
                if l.flags & IFF_MULTICAST != 0 { f.push('M'); }
                if l.flags & IFF_RUNNING != 0 { f.push('R'); }
                if l.is_up() { f.push('U'); }
                println!(
                    "{:<8} {:>5} {:>8} {:>6} {:>6} {:>8} {:>6} {:>6} {}",
                    l.name, l.mtu, s.rx_packets, s.rx_errors, s.rx_dropped, s.tx_packets, s.tx_errors, s.tx_dropped, f
                );
            }
            return Ok(());
        }
        let _ = all;
        for l in &links {
            show(l, &addrs, stats.get(&l.name));
        }
        return Ok(());
    }

    let name = rest[0];
    let link = links
        .iter()
        .find(|l| l.name == name)
        .ok_or_else(|| format!("{}: error fetching interface information: Device not found", name))?
        .clone();

    if rest.len() == 1 {
        show(&link, &addrs, stats.get(&link.name));
        return Ok(());
    }

    let mut ip: Option<(Ipv4Addr, Option<u8>)> = None;
    let mut mask: Option<Ipv4Addr> = None;
    let mut brd: Option<Ipv4Addr> = None;
    let mut mtu: Option<u32> = None;
    let mut up: Option<bool> = None;
    let mut i = 1;
    while i < rest.len() {
        let tok = rest[i];
        match tok {
            "up" => up = Some(true),
            "down" => up = Some(false),
            "netmask" | "broadcast" | "mtu" | "metric" | "txqueuelen" => {
                let v = *rest
                    .get(i + 1)
                    .ok_or_else(|| format!("ifconfig: `{}' requires an argument", tok))?;
                match tok {
                    "netmask" => {
                        mask = Some(v.parse().map_err(|_| format!("ifconfig: bad netmask `{}'", v))?)
                    }
                    "broadcast" => {
                        brd = Some(v.parse().map_err(|_| format!("ifconfig: bad broadcast `{}'", v))?)
                    }
                    "mtu" => {
                        mtu = Some(v.parse().map_err(|_| format!("ifconfig: bad mtu `{}'", v))?)
                    }
                    _ => {}
                }
                i += 1;
            }
            "-arp" | "arp" | "promisc" | "-promisc" | "allmulti" | "-allmulti" | "multicast" => {}
            "add" | "del" => return Err("ifconfig: IPv6 add/del is not supported; use `ip addr`".into()),
            t => {
                let (a, p) = match t.split_once('/') {
                    Some((a, p)) => (
                        a,
                        Some(p.parse::<u8>().ok().filter(|v| *v <= 32).ok_or_else(|| format!("ifconfig: bad prefix `{}'", p))?),
                    ),
                    None => (t, None),
                };
                let v4: Ipv4Addr = a
                    .parse()
                    .map_err(|_| format!("ifconfig: unknown host {}", t))?;
                ip = Some((v4, p));
            }
        }
        i += 1;
    }

    if mtu.is_some() || up.is_some() || (ip.is_some() && up.is_none()) {
        let u = if up.is_none() && ip.is_some() { Some(true) } else { up };
        link_set(h, link.index, u, mtu, None)
            .await
            .map_err(|e| format!("SIOCSIFFLAGS: {}", e.trim_start_matches("RTNETLINK answers: ")))?;
    }
    if let Some((v4, p)) = ip {
        let prefix = match (p, mask) {
            (Some(p), _) => p,
            (None, Some(m)) => mask_to_prefix(m)?,
            (None, None) => classful_prefix(v4),
        };
        flush_addrs(h, link.index, true, false).await?;
        add_addr_brd(h, link.index, IpAddr::V4(v4), prefix, brd)
            .await
            .map_err(|e| format!("SIOCSIFADDR: {}", e.trim_start_matches("RTNETLINK answers: ")))?;
    } else if let Some(m) = mask {
        // netmask without address: re-add current address with new prefix
        if let Some(cur) = addrs.iter().find(|a| a.index == link.index && a.ip.is_ipv4()) {
            let prefix = mask_to_prefix(m)?;
            flush_addrs(h, link.index, true, false).await?;
            add_addr_brd(h, link.index, cur.ip, prefix, brd).await?;
        }
    }
    Ok(())
}
