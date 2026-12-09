//! `router`: turn MooRust into a small NAT router with DHCP and DNS for its LAN.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::thread;
use std::time::Duration;

use rtnetlink::Handle;

use crate::netconf::{self, Config, Mode};
use crate::nl::{self, find_link};
use crate::{dhcpd, dnsfwd, nft};

const CONF: &str = "/etc/router.conf";
const DISABLED: &str = "/etc/router.conf.disabled";
const STATUS: &str = "/run/router.status";
const USAGE: &str = "usage: router setup <wan-if> <lan-if> [address/prefix] [--ssh-from-wan]
       router forward add <tcp|udp> <wan-port> <lan-ip>[:<lan-port>]
       router forward del <tcp|udp> <wan-port> | router forward list
       router lease add <mac> <ip> | router lease del <mac> | router lease list
       router status | stop | start";

#[derive(Debug, PartialEq)]
struct Router {
    wan: String,
    lan: String,
    address: Ipv4Addr,
    prefix: u8,
    first: Ipv4Addr,
    last: Ipv4Addr,
    lease: u32,
    ssh_from_wan: bool,
    forwards: Vec<nft::PortForward>,
    static_leases: Vec<(dhcpd::Mac, Ipv4Addr)>,
}

impl Router {
    fn new(wan: &str, lan: &str, address: Ipv4Addr, prefix: u8) -> Result<Router, String> {
        if wan == lan {
            return Err("WAN and LAN must be different interfaces".into());
        }
        if !(8..=29).contains(&prefix) {
            return Err("the LAN prefix must be between /8 and /29".into());
        }
        let network = u32::from(nl::network_of(address, prefix));
        let broadcast = u32::from(nl::broadcast_of(address, prefix));
        if u32::from(address) == network || u32::from(address) == broadcast {
            return Err(format!("{} is not a host address", address));
        }
        // Upper part of the subnet, at most 101 addresses.
        let last = broadcast - 1;
        let first = last.saturating_sub(100).max(network + (broadcast - network) / 2);
        Ok(Router {
            wan: wan.into(),
            lan: lan.into(),
            address,
            prefix,
            first: first.into(),
            last: last.into(),
            lease: 43200,
            ssh_from_wan: false,
            forwards: Vec::new(),
            static_leases: Vec::new(),
        })
    }

    fn render(&self) -> String {
        let mut out = format!(
            "# MooRust router (see: router)\nwan {}\nlan {}\naddress {}/{}\ndhcp {} {}\nlease {}\nssh-from-wan {}\n",
            self.wan,
            self.lan,
            self.address,
            self.prefix,
            self.first,
            self.last,
            self.lease,
            if self.ssh_from_wan { "on" } else { "off" }
        );
        for pf in &self.forwards {
            out.push_str(&format!(
                "forward {} {} {}:{}\n",
                pf.proto.as_str(),
                pf.wan_port,
                pf.lan_ip,
                pf.lan_port
            ));
        }
        for (mac, ip) in &self.static_leases {
            out.push_str(&format!("static {} {}\n", dhcpd::format_mac(mac), ip));
        }
        out
    }

    fn parse(text: &str) -> Result<Router, String> {
        let find = |key: &str| {
            text.lines()
                .map(|l| l.split('#').next().unwrap_or("").split_whitespace())
                .find_map(|mut w| (w.next() == Some(key)).then(|| w.collect::<Vec<_>>()))
        };
        let one = |key: &str| {
            find(key)
                .and_then(|v| v.first().copied())
                .ok_or_else(|| format!("{}: missing '{}'", CONF, key))
        };
        let (address, prefix) = netconf::v4_cidr(one("address")?)?;
        let mut r = Router::new(one("wan")?, one("lan")?, address, prefix)?;
        let ip = |s: &str| {
            s.parse::<Ipv4Addr>()
                .map_err(|_| format!("{}: invalid address '{}'", CONF, s))
        };
        if let Some(range) = find("dhcp") {
            let [first, last] = range[..] else {
                return Err(format!("{}: dhcp needs two addresses", CONF));
            };
            (r.first, r.last) = (ip(first)?, ip(last)?);
        }
        if let Ok(v) = one("lease") {
            r.lease = v
                .parse()
                .ok()
                .filter(|&s| s >= 60)
                .ok_or_else(|| format!("{}: lease must be at least 60 seconds", CONF))?;
        }
        r.ssh_from_wan = one("ssh-from-wan") == Ok("on");

        for line in text.lines() {
            let words: Vec<&str> = line
                .split('#')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            match words.as_slice() {
                ["forward", proto_s, wan_p_s, dst_s] => {
                    let proto = nft::Proto::parse(proto_s)?;
                    let wan_port: u16 = wan_p_s
                        .parse()
                        .map_err(|_| format!("{}: invalid port '{}'", CONF, wan_p_s))?;
                    let (lan_ip, lan_port) = parse_forward_dst(dst_s, wan_port)?;
                    r.forwards.push(nft::PortForward {
                        proto,
                        wan_port,
                        lan_ip,
                        lan_port,
                    });
                }
                ["static", mac_s, ip_s] => {
                    let mac = dhcpd::parse_mac(mac_s)?;
                    let ip_addr = ip(ip_s)?;
                    r.static_leases.push((mac, ip_addr));
                }
                _ => {}
            }
        }
        Ok(r)
    }

    fn load() -> Result<Router, String> {
        let text = fs::read_to_string(CONF).map_err(|e| format!("{}: {}", CONF, e))?;
        Router::parse(&text)
    }

    fn firewall(&self) -> Result<(), String> {
        nft::apply_router(&self.wan, &self.lan, self.ssh_from_wan, &self.forwards)
            .map_err(|e| format!("firewall: {}", e))
    }
}

fn parse_forward_dst(dst: &str, default_port: u16) -> Result<(Ipv4Addr, u16), String> {
    match dst.split_once(':') {
        Some((ip_s, port_s)) => {
            let ip: Ipv4Addr = ip_s
                .parse()
                .map_err(|_| format!("invalid LAN IP '{}'", ip_s))?;
            let port: u16 = port_s
                .parse()
                .map_err(|_| format!("invalid LAN port '{}'", port_s))?;
            Ok((ip, port))
        }
        None => {
            let ip: Ipv4Addr = dst
                .parse()
                .map_err(|_| format!("invalid LAN IP '{}'", dst))?;
            Ok((ip, default_port))
        }
    }
}

fn set_status(text: &str) {
    let _ = fs::write(STATUS, text);
}

/// Bring everything up and serve until the configuration changes.
async fn serve(h: &Handle) -> Result<(), String> {
    let text = fs::read_to_string(CONF).map_err(|e| format!("{}: {}", CONF, e))?;
    let r = Router::parse(&text)?;
    find_link(h, &r.wan).await?;
    let lan = find_link(h, &r.lan).await?;
    // Filter first, forward second.
    r.firewall()?;
    nl::link_up(h, lan.index).await?;
    netconf::apply_iface(
        h,
        &r.lan,
        &Mode::Static {
            addr: r.address,
            prefix: r.prefix,
            gw: None,
            mtu: None,
        },
    )
    .await?;
    nl::write_ip_forward(true);

    let socket = dhcpd::bind(&r.lan).map_err(|e| format!("DHCP server: {}", e))?;
    dnsfwd::start(r.address).map_err(|e| format!("DNS forwarder: {}", e))?;
    let static_leases: HashMap<dhcpd::Mac, Ipv4Addr> = r.static_leases.iter().copied().collect();
    let server = dhcpd::Server::new(dhcpd::Settings {
        server: r.address,
        mask: nl::prefix_to_mask(r.prefix),
        first: r.first,
        last: r.last,
        lease: Duration::from_secs(r.lease.into()),
        static_leases,
    });
    thread::spawn(move || dhcpd::serve(socket, server));
    set_status("running\n");
    println!("[router] {} -> {} ({}/{})", r.lan, r.wan, r.address, r.prefix);

    // init starts a new daemon after this one leaves: on new settings, or when `setup`
    // or `start` removed the status file to ask for a fresh start.
    while fs::read_to_string(CONF).is_ok_and(|now| now == text) && fs::metadata(STATUS).is_ok() {
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

async fn setup(h: &Handle, args: &[String]) -> Result<(), String> {
    let ssh = args.iter().any(|a| a == "--ssh-from-wan");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with("--"))
        .collect();
    let (wan, lan, cidr) = match words[..] {
        [wan, lan] => (wan, lan, "192.168.10.1/24"),
        [wan, lan, cidr] => (wan, lan, cidr),
        _ => return Err(USAGE.into()),
    };
    let (address, prefix) = netconf::v4_cidr(cidr)?;
    let mut r = Router::new(wan, lan, address, prefix)?;
    r.ssh_from_wan = ssh;
    find_link(h, wan).await?;
    find_link(h, lan).await?;

    let mut network = Config::load()?;
    if network.iface(wan).is_none() {
        network.set_iface(wan, Mode::Dhcp);
        netconf::apply_iface(h, wan, &Mode::Dhcp)
            .await
            .unwrap_or_else(|e| eprintln!("router: warning: no DHCP on {}: {}", wan, e));
    }
    network.set_iface(
        lan,
        Mode::Static {
            addr: address,
            prefix,
            gw: None,
            mtu: None,
        },
    );
    network.store()?;

    let _ = fs::remove_file(STATUS);
    let _ = fs::remove_file(DISABLED);
    fs::write(CONF, r.render()).map_err(|e| format!("{}: {}", CONF, e))?;
    wait_for_daemon()?;
    println!(
        "router: LAN {} is {}/{}, DHCP {} - {}, going out through {}",
        lan, address, prefix, r.first, r.last, wan
    );
    Ok(())
}

fn wait_for_daemon() -> Result<(), String> {
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(100));
        match fs::read_to_string(STATUS).as_deref() {
            Ok("running\n") => return Ok(()),
            // Empty means the daemon is in the middle of writing it.
            Ok(error) if !error.trim().is_empty() => return Err(error.trim().to_string()),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    Err("the router service did not start (is this MooRust's init?)".into())
}

fn stop() -> Result<(), String> {
    match fs::rename(CONF, DISABLED) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err("router is not set up".into()),
        Err(e) => return Err(e.to_string()),
    }
    // Stop forwarding before the filter goes away.
    nl::write_ip_forward(false);
    nft::remove_router().map_err(|e| format!("firewall: {}", e))?;
    let _ = fs::remove_file(STATUS);
    println!("router: stopped");
    Ok(())
}

fn status() -> Result<(), String> {
    match fs::read_to_string(CONF) {
        Ok(text) => print!("{}", text),
        Err(_) => {
            println!("router: not running");
            return Ok(());
        }
    }
    let state = fs::read_to_string(STATUS).unwrap_or_else(|_| "starting\n".into());
    print!("state: {}", state);
    println!("ip forwarding: {}", if nl::read_ip_forward() { "on" } else { "off" });
    println!("leases:");
    print!("{}", fs::read_to_string("/run/router.leases").unwrap_or_default());
    Ok(())
}

fn save_and_reload(r: &Router) -> Result<(), String> {
    fs::write(CONF, r.render()).map_err(|e| format!("{}: {}", CONF, e))?;
    if fs::metadata(STATUS).is_ok() {
        let _ = fs::remove_file(STATUS);
        wait_for_daemon()?;
    }
    Ok(())
}

fn cmd_forward(args: &[String]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] | [] => {
            let r = Router::load()?;
            for pf in &r.forwards {
                println!("{} {} -> {}:{}", pf.proto.as_str(), pf.wan_port, pf.lan_ip, pf.lan_port);
            }
            Ok(())
        }
        ["add", proto_s, wan_p_s, dst_s] => {
            let mut r = Router::load()?;
            let proto = nft::Proto::parse(proto_s)?;
            let wan_port: u16 = wan_p_s
                .parse()
                .map_err(|_| format!("invalid port '{}'", wan_p_s))?;
            let (lan_ip, lan_port) = parse_forward_dst(dst_s, wan_port)?;
            r.forwards
                .retain(|f| !(f.proto == proto && f.wan_port == wan_port));
            r.forwards.push(nft::PortForward {
                proto,
                wan_port,
                lan_ip,
                lan_port,
            });
            save_and_reload(&r)?;
            println!("forward: {} {} -> {}:{}", proto.as_str(), wan_port, lan_ip, lan_port);
            Ok(())
        }
        ["del", proto_s, wan_p_s] => {
            let mut r = Router::load()?;
            let proto = nft::Proto::parse(proto_s)?;
            let wan_port: u16 = wan_p_s
                .parse()
                .map_err(|_| format!("invalid port '{}'", wan_p_s))?;
            let before = r.forwards.len();
            r.forwards
                .retain(|f| !(f.proto == proto && f.wan_port == wan_port));
            if r.forwards.len() == before {
                return Err(format!("no forward rule for {} {}", proto.as_str(), wan_port));
            }
            save_and_reload(&r)?;
            println!("forward: removed {} {}", proto.as_str(), wan_port);
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn cmd_lease(args: &[String]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] | [] => {
            let r = Router::load()?;
            for (mac, ip) in &r.static_leases {
                println!("{} -> {}", dhcpd::format_mac(mac), ip);
            }
            Ok(())
        }
        ["add", mac_s, ip_s] => {
            let mut r = Router::load()?;
            let mac = dhcpd::parse_mac(mac_s)?;
            let ip: Ipv4Addr = ip_s
                .parse()
                .map_err(|_| format!("invalid IP '{}'", ip_s))?;
            r.static_leases.retain(|(m, _)| *m != mac);
            r.static_leases.push((mac, ip));
            save_and_reload(&r)?;
            println!("static lease: {} -> {}", dhcpd::format_mac(&mac), ip);
            Ok(())
        }
        ["del", mac_s] => {
            let mut r = Router::load()?;
            let mac = dhcpd::parse_mac(mac_s)?;
            let before = r.static_leases.len();
            r.static_leases.retain(|(m, _)| *m != mac);
            if r.static_leases.len() == before {
                return Err(format!("no static lease for {}", dhcpd::format_mac(&mac)));
            }
            save_and_reload(&r)?;
            println!("static lease: removed {}", dhcpd::format_mac(&mac));
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

pub async fn run(h: &Handle, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("setup") => setup(h, &args[1..]).await,
        Some("forward") => cmd_forward(&args[1..]),
        Some("lease") => cmd_lease(&args[1..]),
        Some("stop") => stop(),
        Some("start") => {
            fs::rename(DISABLED, CONF).map_err(|_| "nothing to start; use router setup")?;
            wait_for_daemon()
        }
        None | Some("status") => status(),
        // Used by init: block WAN access before any service listens, then serve.
        Some("firewall") => Router::load()?.firewall(),
        Some("daemon") => serve(h).await.inspect_err(|e| {
            set_status(&format!("error: {}\n", e));
            // init restarts the daemon, so do not spin on a broken setup.
            thread::sleep(Duration::from_secs(5));
        }),
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_pool() {
        let r = Router::new("eth0", "eth1", Ipv4Addr::new(192, 168, 10, 1), 24).unwrap();
        assert_eq!(r.first, Ipv4Addr::new(192, 168, 10, 154));
        assert_eq!(r.last, Ipv4Addr::new(192, 168, 10, 254));
        assert_eq!(Router::parse(&r.render()).unwrap(), r);
        let small = Router::new("a", "b", Ipv4Addr::new(10, 0, 0, 1), 29).unwrap();
        assert!(small.first > small.address && small.last > small.first);
        assert!(Router::new("eth0", "eth0", Ipv4Addr::new(10, 0, 0, 1), 24).is_err());
        assert!(Router::new("a", "b", Ipv4Addr::new(10, 0, 0, 0), 24).is_err());
        assert!(Router::parse("wan eth0\n").is_err());
    }

    #[test]
    fn forwards_and_static_leases_roundtrip() {
        let mut r = Router::new("eth0", "eth1", Ipv4Addr::new(192, 168, 10, 1), 24).unwrap();
        r.forwards.push(nft::PortForward {
            proto: nft::Proto::Tcp,
            wan_port: 8080,
            lan_ip: Ipv4Addr::new(192, 168, 10, 50),
            lan_port: 80,
        });
        r.static_leases
            .push(([0x52, 0x54, 0x00, 0x12, 0x34, 0x56], Ipv4Addr::new(192, 168, 10, 50)));
        let rendered = r.render();
        assert_eq!(Router::parse(&rendered).unwrap(), r);
    }
}
