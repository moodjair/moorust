//! `/etc/network.conf`: boot-time and persistent-style network configuration.
//!
//! ```text
//! hostname moorust
//! dns 1.1.1.1
//! iface eth0 dhcp
//! iface eth1 static 192.168.1.1/24 gw 192.168.1.254 mtu 1500
//! iface eth2 down
//! forward on
//! ```

use std::fs;
use std::net::{IpAddr, Ipv4Addr};

use rtnetlink::Handle;

use crate::dhcp;
use crate::nl::*;

pub const CONF_PATH: &str = "/etc/network.conf";
const RUN_DIR: &str = "/run/netctl";

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Dhcp,
    Static {
        addr: Ipv4Addr,
        prefix: u8,
        gw: Option<Ipv4Addr>,
        mtu: Option<u32>,
    },
    Down,
}

#[derive(Default, Debug, PartialEq)]
pub struct Config {
    pub hostname: Option<String>,
    pub dns: Vec<Ipv4Addr>,
    pub ifaces: Vec<(String, Mode)>,
    pub forward: Option<bool>,
}

impl Config {
    pub fn iface(&self, name: &str) -> Option<&Mode> {
        self.ifaces.iter().find(|(n, _)| n == name).map(|(_, m)| m)
    }

    pub fn set_iface(&mut self, name: &str, mode: Mode) {
        match self.ifaces.iter_mut().find(|(n, _)| n == name) {
            Some(e) => e.1 = mode,
            None => self.ifaces.push((name.to_string(), mode)),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let mut c = Config::default();
        for (no, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("");
            let w: Vec<&str> = line.split_whitespace().collect();
            let bad = || format!("{}:{}: invalid line '{}'", CONF_PATH, no + 1, raw.trim());
            match w.as_slice() {
                [] => {}
                ["hostname", n] => c.hostname = Some(n.to_string()),
                ["dns", ip] => c.dns.push(ip.parse().map_err(|_| bad())?),
                ["forward", "on"] => c.forward = Some(true),
                ["forward", "off"] => c.forward = Some(false),
                ["iface", n, "dhcp"] => c.set_iface(n, Mode::Dhcp),
                ["iface", n, "down"] => c.set_iface(n, Mode::Down),
                ["iface", n, "static", cidr, rest @ ..] => {
                    let (addr, prefix) = v4_cidr(cidr).map_err(|_| bad())?;
                    let (mut gw, mut mtu) = (None, None);
                    for pair in rest.chunks(2) {
                        match pair {
                            ["gw", v] => gw = Some(v.parse().map_err(|_| bad())?),
                            ["mtu", v] => mtu = Some(v.parse().map_err(|_| bad())?),
                            _ => return Err(bad()),
                        }
                    }
                    c.set_iface(
                        n,
                        Mode::Static {
                            addr,
                            prefix,
                            gw,
                            mtu,
                        },
                    );
                }
                _ => return Err(bad()),
            }
        }
        Ok(c)
    }

    pub fn render(&self) -> String {
        let mut s = String::from("# MooRust network configuration (see: netctl help)\n");
        if let Some(h) = &self.hostname {
            s.push_str(&format!("hostname {}\n", h));
        }
        for d in &self.dns {
            s.push_str(&format!("dns {}\n", d));
        }
        for (name, mode) in &self.ifaces {
            match mode {
                Mode::Dhcp => s.push_str(&format!("iface {} dhcp\n", name)),
                Mode::Down => s.push_str(&format!("iface {} down\n", name)),
                Mode::Static {
                    addr,
                    prefix,
                    gw,
                    mtu,
                } => {
                    s.push_str(&format!("iface {} static {}/{}", name, addr, prefix));
                    if let Some(g) = gw {
                        s.push_str(&format!(" gw {}", g));
                    }
                    if let Some(m) = mtu {
                        s.push_str(&format!(" mtu {}", m));
                    }
                    s.push('\n');
                }
            }
        }
        if let Some(f) = self.forward {
            s.push_str(&format!("forward {}\n", if f { "on" } else { "off" }));
        }
        s
    }

    /// A missing file is an empty configuration.
    pub fn load() -> Result<Config, String> {
        match fs::read_to_string(CONF_PATH) {
            Ok(t) => Config::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {}", CONF_PATH, e)),
        }
    }

    pub fn store(&self) -> Result<(), String> {
        fs::write(CONF_PATH, self.render()).map_err(|e| format!("{}: {}", CONF_PATH, e))
    }
}

pub fn v4_cidr(s: &str) -> Result<(Ipv4Addr, u8), String> {
    match parse_cidr(s)? {
        (IpAddr::V4(a), p) if s.contains('/') => Ok((a, p)),
        _ => Err(format!("expected IPv4 <address/prefix>, got '{}'", s)),
    }
}

fn marker(iface: &str) -> String {
    format!("{}/{}.dhcp", RUN_DIR, iface)
}

pub async fn dhcp_up(h: &Handle, iface: &str) -> Result<(), String> {
    let link = find_link(h, iface).await?;
    let mac: [u8; 6] = link
        .mac
        .as_deref()
        .and_then(|m| m.try_into().ok())
        .ok_or_else(|| format!("interface '{}' has no 6-byte MAC address", iface))?;
    link_up(h, link.index).await?;

    let name = iface.to_string();
    let lease = tokio::task::spawn_blocking(move || dhcp::discover_and_request(&name, mac))
        .await
        .map_err(|e| format!("dhcp task error: {}", e))??;

    flush_addrs(h, link.index, true, false).await?;
    add_addr(h, link.index, IpAddr::V4(lease.ip), lease.prefix_len).await?;
    if let Some(gw) = lease.router {
        add_default_route(h, gw).await?;
    }
    write_resolv_conf(&lease.dns_servers);
    let _ = fs::create_dir_all(RUN_DIR);
    let _ = fs::write(marker(iface), format!("{}/{}\n", lease.ip, lease.prefix_len));

    let list: Vec<String> = lease.dns_servers.iter().map(|d| d.to_string()).collect();
    println!(
        "[dhcp] {}: {}/{}{} gw={} dns={}",
        iface,
        lease.ip,
        lease.prefix_len,
        lease
            .lease_secs
            .map(|s| format!(" ({}s)", s))
            .unwrap_or_default(),
        lease
            .router
            .map(|g| g.to_string())
            .unwrap_or_else(|| "none".into()),
        if list.is_empty() {
            "none".into()
        } else {
            list.join(",")
        }
    );
    Ok(())
}

/// Drop the address and routes of an interface, leaving the link state alone.
pub async fn release(h: &Handle, iface: &str) -> Result<(), String> {
    let link = find_link(h, iface).await?;
    flush_default_routes(h, Some(link.index)).await;
    flush_addrs(h, link.index, true, false).await?;
    let _ = fs::remove_file(marker(iface));
    Ok(())
}

pub async fn apply_iface(h: &Handle, name: &str, mode: &Mode) -> Result<(), String> {
    match mode {
        Mode::Dhcp => dhcp_up(h, name).await,
        Mode::Down => {
            release(h, name).await?;
            let link = find_link(h, name).await?;
            link_set(h, link.index, Some(false), None, None).await
        }
        Mode::Static {
            addr,
            prefix,
            gw,
            mtu,
        } => {
            let link = find_link(h, name).await?;
            link_set(h, link.index, Some(true), *mtu, None).await?;
            flush_addrs(h, link.index, true, false).await?;
            let _ = fs::remove_file(marker(name));
            add_addr(h, link.index, IpAddr::V4(*addr), *prefix).await?;
            if let Some(g) = gw {
                flush_default_routes(h, None).await;
                add_default_route(h, *g).await?;
            }
            Ok(())
        }
    }
}

fn set_hostname(name: &str) -> Result<(), String> {
    fs::write("/proc/sys/kernel/hostname", name).map_err(|e| format!("hostname: {}", e))
}

/// Boot-time setup (also `netctl apply`). A failing interface does not stop the rest.
fn is_qemu() -> bool {
    fs::read_to_string("/sys/class/dmi/id/sys_vendor").is_ok_and(|v| v.starts_with("QEMU"))
}

pub async fn apply_all(h: &Handle) -> Result<(), String> {
    let lo = find_link(h, "lo").await?;
    link_up(h, lo.index).await?;
    add_addr(h, lo.index, IpAddr::V4(Ipv4Addr::LOCALHOST), 8).await?;

    let cfg = Config::load().unwrap_or_else(|e| {
        eprintln!("[net] {} (ignoring config file)", e);
        Config::default()
    });
    if let Some(n) = &cfg.hostname {
        if let Err(e) = set_hostname(n) {
            eprintln!("[net] {}", e);
        }
    }

    // Unconfigured eth0 keeps the out-of-the-box behaviour: DHCP, then the QEMU SLIRP defaults.
    if cfg.iface("eth0").is_none() {
        if let Ok(eth0) = find_link(h, "eth0").await {
            if let Err(err) = dhcp_up(h, "eth0").await {
                link_up(h, eth0.index).await?;
                // The fixed SLIRP addresses only make sense inside QEMU.
                if is_qemu() {
                    eprintln!("[net] DHCP on eth0 failed ({}), using static fallback", err);
                    add_addr(h, eth0.index, IpAddr::V4(Ipv4Addr::new(10, 0, 2, 15)), 24).await?;
                    add_default_route(h, Ipv4Addr::new(10, 0, 2, 2)).await?;
                    write_resolv_conf(&[Ipv4Addr::new(10, 0, 2, 3), Ipv4Addr::new(1, 1, 1, 1)]);
                } else {
                    eprintln!("[net] DHCP on eth0 failed ({}); set an address with netctl", err);
                }
            }
        } else {
            println!("[net] lo=127.0.0.1/8 (eth0 not present)");
        }
    }
    for (name, mode) in &cfg.ifaces {
        if let Err(e) = apply_iface(h, name, mode).await {
            eprintln!("[net] {}: {}", name, e);
        }
    }

    // Explicit DNS wins over whatever DHCP handed out.
    write_resolv_conf(&cfg.dns);
    write_ip_forward(cfg.forward.unwrap_or(false));
    Ok(())
}

/// Write the live network state to the config file.
pub async fn save(h: &Handle) -> Result<(), String> {
    let mut cfg = Config {
        hostname: fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().to_string()),
        forward: Some(read_ip_forward()),
        ..Config::default()
    };
    let addrs = get_addrs(h).await?;
    let routes = get_routes(h, false).await?;
    let mut any_dhcp = false;
    for l in get_links(h).await? {
        if l.is_loopback() {
            continue;
        }
        let v4 = addrs
            .iter()
            .find(|a| a.index == l.index && a.ip.is_ipv4());
        let mode = match v4 {
            _ if !l.is_up() => Mode::Down,
            Some(a) => {
                let IpAddr::V4(addr) = a.ip else { continue };
                let leased = fs::read_to_string(marker(&l.name)).unwrap_or_default();
                if leased.trim() == format!("{}/{}", addr, a.prefix) {
                    any_dhcp = true;
                    Mode::Dhcp
                } else {
                    let gw = routes
                        .iter()
                        .filter(|r| r.dst.is_none() && r.oif == Some(l.index))
                        .find_map(|r| match r.gw {
                            Some(IpAddr::V4(g)) => Some(g),
                            _ => None,
                        });
                    Mode::Static {
                        addr,
                        prefix: a.prefix,
                        gw,
                        mtu: (l.mtu != 1500).then_some(l.mtu),
                    }
                }
            }
            None => continue,
        };
        cfg.set_iface(&l.name, mode);
    }
    // With DHCP the lease supplies DNS; pinning it would override future leases.
    if !any_dhcp {
        cfg.dns = read_resolv_conf();
    }
    cfg.store()?;
    println!("Saved to {}", CONF_PATH);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let text = "# c\nhostname r1\ndns 1.1.1.1\niface eth0 dhcp\n\
                    iface eth1 static 192.168.1.1/24 gw 192.168.1.254 mtu 1400 # lan\n\
                    iface eth2 down\nforward off\n";
        let c = Config::parse(text).unwrap();
        assert_eq!(c.ifaces.len(), 3);
        assert_eq!(Config::parse(&c.render()).unwrap(), c);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Config::parse("iface eth0 static 10.0.0.1").is_err());
        assert!(Config::parse("iface eth0 static 10.0.0.1/24 gw").is_err());
        assert!(Config::parse("dns nope").is_err());
    }
}
