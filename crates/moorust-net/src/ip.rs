//! iproute2 style `ip` (addr, link, route, neigh).

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};

use rtnetlink::Handle;

use crate::nl::*;

#[derive(Default, Clone, Copy)]
struct Opts {
    v4: bool,
    v6: bool,
    brief: bool,
    stats: bool,
}

impl Opts {
    fn want(&self, ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(_) => self.v4 || !self.v6,
            IpAddr::V6(_) => self.v6 || !self.v4,
        }
    }
}

const USAGE: &str = "Usage: ip [ -4 | -6 | -br | -s ] OBJECT { COMMAND | help }
where  OBJECT := { addr | link | route | neigh }
       ip addr  [ show [ dev IFACE ] | add CIDR dev IFACE | del CIDR dev IFACE | flush dev IFACE ]
       ip link  [ show [ dev IFACE ] | set dev IFACE { up | down | mtu N | address MAC } ]
       ip route [ show | add | del | replace | flush ] [ DEST | default ] [ via GW ] [ dev IFACE ] [ metric N ]
       ip neigh [ show ]";

fn link_flags(l: &Link) -> String {
    let mut v: Vec<&str> = Vec::new();
    if l.flags & IFF_UP != 0 && l.flags & IFF_LOWER_UP == 0 {
        v.push("NO-CARRIER");
    }
    let table = [
        (IFF_LOOPBACK, "LOOPBACK"),
        (IFF_BROADCAST, "BROADCAST"),
        (IFF_POINTOPOINT, "POINTOPOINT"),
        (IFF_MULTICAST, "MULTICAST"),
        (IFF_NOARP, "NOARP"),
        (IFF_ALLMULTI, "ALLMULTI"),
        (IFF_PROMISC, "PROMISC"),
        (IFF_UP, "UP"),
        (IFF_LOWER_UP, "LOWER_UP"),
    ];
    for (b, n) in table {
        if l.flags & b != 0 {
            v.push(n);
        }
    }
    format!("<{}>", v.join(","))
}

fn scope_name(s: u8) -> String {
    match s {
        0 => "global".into(),
        200 => "site".into(),
        253 => "link".into(),
        254 => "host".into(),
        255 => "nowhere".into(),
        n => n.to_string(),
    }
}

fn proto_name(p: u8) -> Option<String> {
    match p {
        0 | 3 => None,
        1 => Some("redirect".into()),
        2 => Some("kernel".into()),
        4 => Some("static".into()),
        9 => Some("ra".into()),
        16 => Some("dhcp".into()),
        n => Some(n.to_string()),
    }
}

fn dev_arg(args: &[String]) -> Option<String> {
    if let Some(p) = args.iter().position(|a| a == "dev") {
        return args.get(p + 1).cloned();
    }
    None
}

fn kv<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == key)
        .and_then(|p| args.get(p + 1))
        .map(String::as_str)
}

async fn need_link(h: &Handle, name: &str) -> Result<Link, String> {
    find_link(h, name).await
}

fn print_link_header(l: &Link, with_group: bool) {
    let mut s = format!(
        "{}: {}: {} mtu {} qdisc {} state {}",
        l.index,
        l.name,
        link_flags(l),
        l.mtu,
        l.qdisc,
        l.oper
    );
    if with_group {
        s.push_str(" mode DEFAULT group default");
        if let Some(q) = l.txqlen {
            s.push_str(&format!(" qlen {}", q));
        }
    }
    println!("{}", s);
}

fn print_link_body(l: &Link, o: &Opts, stats: &HashMap<String, Stats>) {
    let kind = if l.is_loopback() { "loopback" } else { "ether" };
    let zero = "00:00:00:00:00:00".to_string();
    let mac = l.mac.as_deref().map(fmt_mac).unwrap_or_else(|| zero.clone());
    let brd = l.brd.as_deref().map(fmt_mac).unwrap_or(zero);
    println!("    link/{} {} brd {}", kind, mac, brd);
    if o.stats {
        let s = stats.get(&l.name).copied().unwrap_or_default();
        println!("    RX:  bytes packets errors dropped  missed   mcast");
        println!(
            "    {:>10} {:>7} {:>6} {:>7} {:>7} {:>7}",
            s.rx_bytes, s.rx_packets, s.rx_errors, s.rx_dropped, 0, s.multicast
        );
        println!("    TX:  bytes packets errors dropped carrier collsns");
        println!(
            "    {:>10} {:>7} {:>6} {:>7} {:>7} {:>7}",
            s.tx_bytes, s.tx_packets, s.tx_errors, s.tx_dropped, 0, s.collisions
        );
    }
}

async fn cmd_link(h: &Handle, o: Opts, args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("show");
    match sub {
        "show" | "list" | "ls" | "lst" => {
            let mut links = get_links(h).await?;
            let rest = &args.get(1..).unwrap_or(&[]);
            let want = dev_arg(rest).or_else(|| rest.first().filter(|a| *a != "dev" && *a != "up").cloned());
            if let Some(w) = want {
                links.retain(|l| l.name == w);
                if links.is_empty() {
                    return Err(format!("Device \"{}\" does not exist.", w));
                }
            }
            let stats = if o.stats { proc_net_dev() } else { HashMap::new() };
            for l in &links {
                if o.brief {
                    let mac = l.mac.as_deref().map(fmt_mac).unwrap_or_default();
                    println!("{:<16} {:<14} {} {}", l.name, l.oper, mac, link_flags(l));
                } else {
                    print_link_header(l, true);
                    print_link_body(l, &o, &stats);
                }
            }
            Ok(())
        }
        "set" | "change" => {
            let rest = &args[1..];
            let name = dev_arg(rest)
                .or_else(|| rest.first().cloned())
                .ok_or("Not enough information: \"dev\" argument is required.")?;
            let l = need_link(h, &name).await?;
            let mut up = None;
            let mut mtu = None;
            let mut mac = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "up" => up = Some(true),
                    "down" => up = Some(false),
                    "mtu" => {
                        let v = rest.get(i + 1).ok_or("Error: argument \"mtu\" requires a value")?;
                        mtu = Some(v.parse::<u32>().map_err(|_| format!("Error: argument \"{}\" is wrong: mtu value is invalid", v))?);
                        i += 1;
                    }
                    "address" | "lladdr" => {
                        let v = rest.get(i + 1).ok_or("Error: argument \"address\" requires a value")?;
                        mac = Some(parse_mac(v)?);
                        i += 1;
                    }
                    "dev" => i += 1,
                    s if s == name => {}
                    "promisc" | "arp" | "multicast" | "on" | "off" | "name" | "txqueuelen" => {}
                    other => return Err(format!("Error: either \"dev\" is duplicate, or \"{}\" is a garbage.", other)),
                }
                i += 1;
            }
            link_set(h, l.index, up, mtu, mac).await
        }
        other => Err(format!("Command \"{}\" is unknown, try \"ip link help\".", other)),
    }
}

async fn cmd_addr(h: &Handle, o: Opts, args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("show");
    match sub {
        "show" | "list" | "ls" | "lst" | "l" => {
            let links = get_links(h).await?;
            let addrs = get_addrs(h).await?;
            let rest = &args.get(1..).unwrap_or(&[]);
            let want = dev_arg(rest).or_else(|| rest.first().filter(|a| !matches!(a.as_str(), "dev" | "up" | "scope" | "to")).cloned());
            let stats = if o.stats { proc_net_dev() } else { HashMap::new() };
            let mut shown = false;
            for l in &links {
                if let Some(w) = &want {
                    if &l.name != w {
                        continue;
                    }
                }
                shown = true;
                let mine: Vec<&Addr> = addrs
                    .iter()
                    .filter(|a| a.index == l.index && o.want(&a.ip))
                    .collect();
                if o.brief {
                    let list: Vec<String> = mine.iter().map(|a| format!("{}/{}", a.ip, a.prefix)).collect();
                    println!("{:<16} {:<14} {}", l.name, l.oper, list.join(" "));
                    continue;
                }
                print_link_header(l, true);
                print_link_body(l, &o, &stats);
                for a in mine {
                    let label = a.label.clone().unwrap_or_else(|| l.name.clone());
                    match a.ip {
                        IpAddr::V4(v4) => {
                            let brd = a.brd.map(|b| format!(" brd {}", b)).unwrap_or_default();
                            println!("    inet {}/{}{} scope {} {}", v4, a.prefix, brd, scope_name(a.scope), label);
                        }
                        IpAddr::V6(v6) => {
                            println!("    inet6 {}/{} scope {} ", v6, a.prefix, scope_name(a.scope));
                        }
                    }
                    println!("       valid_lft forever preferred_lft forever");
                }
            }
            if let (Some(w), false) = (want, shown) {
                return Err(format!("Device \"{}\" does not exist.", w));
            }
            Ok(())
        }
        "add" | "del" | "delete" | "change" | "replace" => {
            let rest = &args[1..];
            let cidr = rest
                .iter()
                .find(|a| a.contains('.') || a.contains(':'))
                .ok_or("Error: need a prefix/address argument")?;
            let (ip, prefix) = parse_cidr(cidr)?;
            let name = dev_arg(rest).ok_or("Not enough information: \"dev\" argument is required.")?;
            let l = need_link(h, &name).await?;
            if sub == "add" || sub == "replace" || sub == "change" {
                let brd = match kv(rest, "brd").or_else(|| kv(rest, "broadcast")) {
                    Some("+") | None => None,
                    Some(b) => Some(b.parse::<Ipv4Addr>().map_err(|_| format!("Error: invalid broadcast {}", b))?),
                };
                if sub == "add" {
                    // `ip addr add` reports duplicates, unlike our idempotent helper
                    if get_addrs(h).await?.iter().any(|a| a.index == l.index && a.ip == ip && a.prefix == prefix) {
                        return Err("RTNETLINK answers: File exists".into());
                    }
                }
                add_addr_brd(h, l.index, ip, prefix, brd).await
            } else {
                del_addr(h, l.index, ip, prefix).await
            }
        }
        "flush" => {
            let rest = &args[1..];
            let name = dev_arg(rest)
                .or_else(|| rest.first().cloned())
                .ok_or("Not enough information: \"dev\" argument is required.")?;
            let l = need_link(h, &name).await?;
            let n = flush_addrs(h, l.index, o.v4 || !o.v6, o.v6 || !o.v4).await?;
            if n > 0 {
                println!("*** Flushed {} addresses", n);
            }
            Ok(())
        }
        other => Err(format!("Command \"{}\" is unknown, try \"ip addr help\".", other)),
    }
}

pub fn fmt_route(r: &Route, names: &HashMap<u32, String>) -> String {
    let mut s = match r.dst {
        None => "default".to_string(),
        Some(d) if r.plen == 0 && d.is_unspecified() => "default".to_string(),
        Some(IpAddr::V4(d)) if r.plen == 32 => d.to_string(),
        Some(IpAddr::V6(d)) if r.plen == 128 => d.to_string(),
        Some(d) => format!("{}/{}", d, r.plen),
    };
    if let Some(g) = r.gw {
        s.push_str(&format!(" via {}", g));
    }
    if let Some(i) = r.oif {
        s.push_str(&format!(" dev {}", names.get(&i).cloned().unwrap_or_else(|| format!("if{}", i))));
    }
    if let Some(p) = proto_name(r.proto) {
        s.push_str(&format!(" proto {}", p));
    }
    if r.scope != SCOPE_UNIVERSE && r.gw.is_none() {
        s.push_str(&format!(" scope {}", scope_name(r.scope)));
    }
    if let Some(p) = r.prefsrc {
        s.push_str(&format!(" src {}", p));
    }
    if r.metric != 0 {
        s.push_str(&format!(" metric {}", r.metric));
    }
    s
}

/// Parse destination: "default" | a.b.c.d[/len]
pub fn parse_dest(s: &str) -> Result<(Ipv4Addr, u8), String> {
    if s == "default" {
        return Ok((Ipv4Addr::UNSPECIFIED, 0));
    }
    match parse_cidr(s) {
        Ok((IpAddr::V4(v), p)) => Ok((v, p)),
        _ => Err(format!("Error: inet prefix is expected rather than \"{}\".", s)),
    }
}

async fn cmd_route(h: &Handle, o: Opts, args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("show");
    let rest = args.get(1..).unwrap_or(&[]);
    match sub {
        "show" | "list" | "ls" | "lst" => {
            let names = ifname_map(&get_links(h).await?);
            let dev = dev_arg(rest);
            let mut routes = Vec::new();
            if o.v4 || !o.v6 {
                routes.extend(get_routes(h, false).await?);
            }
            if o.v6 {
                routes.extend(get_routes(h, true).await?);
            }
            routes.sort_by_key(|r| (r.dst.is_some(), r.metric));
            for r in routes {
                if let Some(d) = &dev {
                    if names.get(&r.oif.unwrap_or(0)) != Some(d) {
                        continue;
                    }
                }
                println!("{}", fmt_route(&r, &names));
            }
            Ok(())
        }
        "add" | "append" | "replace" | "change" | "del" | "delete" | "flush" => {
            let dest_s = rest.first().filter(|a| !matches!(a.as_str(), "dev" | "via" | "metric" | "table"));
            let dest = match dest_s {
                Some(d) => Some(parse_dest(d)?),
                None => None,
            };
            let gw = match kv(rest, "via") {
                Some(g) => Some(g.parse::<Ipv4Addr>().map_err(|_| format!("Error: inet address is expected rather than \"{}\".", g))?),
                None => None,
            };
            let oif = match dev_arg(rest) {
                Some(n) => Some(need_link(h, &n).await?.index),
                None => None,
            };
            let metric = match kv(rest, "metric").or_else(|| kv(rest, "priority")) {
                Some(m) => Some(m.parse::<u32>().map_err(|_| format!("Error: argument \"{}\" is wrong: metric", m))?),
                None => None,
            };
            match sub {
                "add" | "append" | "replace" | "change" => {
                    let (d, p) = dest.ok_or("Error: need destination (prefix or \"default\")")?;
                    if gw.is_none() && oif.is_none() {
                        return Err("Error: either \"to\" is duplicate, or \"via\"/\"dev\" is required.".into());
                    }
                    if sub == "replace" || sub == "change" {
                        let _ = route_del(h, Some((d, p)), None, None, metric).await;
                    }
                    route_add(h, d, p, gw, oif, metric).await
                }
                "del" | "delete" => {
                    let d = dest.ok_or("Error: need destination (prefix or \"default\")")?;
                    if route_del(h, Some(d), gw, oif, metric).await? == 0 {
                        return Err("RTNETLINK answers: No such process".into());
                    }
                    Ok(())
                }
                _ => {
                    route_del(h, dest, gw, oif, metric).await?;
                    Ok(())
                }
            }
        }
        other => Err(format!("Command \"{}\" is unknown, try \"ip route help\".", other)),
    }
}

pub struct ArpEntry {
    pub ip: String,
    pub flags: u32,
    pub mac: String,
    pub dev: String,
}

pub fn read_arp() -> Vec<ArpEntry> {
    let txt = fs::read_to_string("/proc/net/arp").unwrap_or_default();
    txt.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 6 {
                return None;
            }
            Some(ArpEntry {
                ip: f[0].to_string(),
                flags: u32::from_str_radix(f[2].trim_start_matches("0x"), 16).unwrap_or(0),
                mac: f[3].to_string(),
                dev: f[5].to_string(),
            })
        })
        .collect()
}

fn cmd_neigh(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str).unwrap_or("show") {
        "show" | "list" | "ls" | "lst" => {
            let dev = dev_arg(args);
            for e in read_arp() {
                if dev.as_ref().map_or(false, |d| d != &e.dev) {
                    continue;
                }
                if e.flags & 2 != 0 {
                    println!("{} dev {} lladdr {} REACHABLE", e.ip, e.dev, e.mac);
                } else {
                    println!("{} dev {}  FAILED", e.ip, e.dev);
                }
            }
            Ok(())
        }
        other => Err(format!("Command \"{}\" is unknown, try \"ip neigh help\".", other)),
    }
}

pub async fn run(h: &Handle, args: &[String]) -> Result<(), String> {
    let mut o = Opts::default();
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        match args[i].as_str() {
            "-4" | "-family=inet" => o.v4 = true,
            "-6" | "-family=inet6" => o.v6 = true,
            "-br" | "-brief" | "-b" => o.brief = true,
            "-s" | "-stats" | "-statistics" => o.stats = true,
            "-c" | "-color" | "-o" | "-oneline" | "-d" | "-details" | "-h" | "-human" | "-human-readable" => {}
            "-V" | "-Version" | "--version" => {
                println!("ip utility, MooRust netctl");
                return Ok(());
            }
            x => return Err(format!("Option \"{}\" is unknown, try \"ip -help\".", x)),
        }
        i += 1;
    }
    let args = &args[i..];
    let obj = match args.first() {
        Some(a) => a.as_str(),
        None => {
            println!("{}", USAGE);
            return Err(String::new());
        }
    };
    let rest = &args[1..];
    match obj {
        "a" | "addr" | "address" => cmd_addr(h, o, rest).await,
        "l" | "link" => cmd_link(h, o, rest).await,
        "r" | "route" => cmd_route(h, o, rest).await,
        "n" | "neigh" | "neighbor" | "neighbour" => cmd_neigh(rest),
        "help" | "-help" => {
            println!("{}", USAGE);
            Ok(())
        }
        other => Err(format!("Object \"{}\" is unknown, try \"ip help\".", other)),
    }
}
