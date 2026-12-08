//! `router`: turn MooRust into a small NAT router with DHCP and DNS for its LAN.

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
        })
    }

    fn render(&self) -> String {
        format!(
            "# MooRust router (see: router)\nwan {}\nlan {}\naddress {}/{}\ndhcp {} {}\nlease {}\nssh-from-wan {}\n",
            self.wan,
            self.lan,
            self.address,
            self.prefix,
            self.first,
            self.last,
            self.lease,
            if self.ssh_from_wan { "on" } else { "off" }
        )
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
        Ok(r)
    }

    fn load() -> Result<Router, String> {
        let text = fs::read_to_string(CONF).map_err(|e| format!("{}: {}", CONF, e))?;
        Router::parse(&text)
    }

    fn firewall(&self) -> Result<(), String> {
        nft::apply_router(&self.wan, &self.lan, self.ssh_from_wan)
            .map_err(|e| format!("firewall: {}", e))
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
    let server = dhcpd::Server::new(dhcpd::Settings {
        server: r.address,
        mask: nl::prefix_to_mask(r.prefix),
        first: r.first,
        last: r.last,
        lease: Duration::from_secs(r.lease.into()),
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
            Ok(error) => return Err(error.trim().to_string()),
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

pub async fn run(h: &Handle, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("setup") => setup(h, &args[1..]).await,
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
}
