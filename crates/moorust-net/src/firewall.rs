//! `firewall`: for a server, refuse incoming connections except to the listed ports.

use std::fs;

use crate::nft::{self, Proto};

const CONF: &str = "/etc/firewall.conf";
const DISABLED: &str = "/etc/firewall.conf.disabled";
const ROUTER_CONF: &str = "/etc/router.conf";
const USAGE: &str = "usage:
  firewall on [--no-ssh]          refuse everything except allowed ports (SSH is allowed)
  firewall off | status
  firewall allow PORT[/tcp|udp]
  firewall deny PORT[/tcp|udp] [--force]";

type Port = (Proto, u16);

fn parse_port(text: &str) -> Result<Port, String> {
    let (number, proto) = text.split_once('/').unwrap_or((text, "tcp"));
    let port = number.parse().ok().filter(|&p| p != 0);
    Ok((
        Proto::parse(proto)?,
        port.ok_or_else(|| format!("invalid port '{}'", number))?,
    ))
}

/// A line that cannot be read is an error: silently dropping it could lock someone out.
fn parse(text: &str) -> Result<Vec<Port>, String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(|l| {
            l.strip_prefix("allow ")
                .ok_or_else(|| format!("{}: unknown line '{}'", CONF, l))
                .and_then(|p| parse_port(p.trim()))
        })
        .collect()
}

fn render(ports: &[Port]) -> String {
    let mut out = String::from("# MooRust firewall (see: firewall). Incoming ports that are allowed.\n");
    for (proto, port) in ports {
        out.push_str(&format!("allow {}/{}\n", port, proto.as_str()));
    }
    out
}

/// The router's LAN side stays open: its DHCP and DNS servers live there.
fn router_lan() -> Option<String> {
    let text = fs::read_to_string(ROUTER_CONF).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("lan "))
        .map(|s| s.trim().to_string())
}

fn apply(ports: &[Port]) -> Result<(), String> {
    nft::apply_host(ports, router_lan().as_deref()).map_err(|e| format!("firewall: {}", e))
}

fn load() -> Option<Result<Vec<Port>, String>> {
    fs::read_to_string(CONF).ok().map(|t| parse(&t))
}

fn save(path: &str, ports: &[Port]) -> Result<(), String> {
    fs::write(path, render(ports)).map_err(|e| format!("{}: {}", path, e))
}

pub fn run(args: &[String]) -> Result<(), String> {
    let verb = args.first().map(String::as_str).unwrap_or("status");
    let flag = |f: &str| args.iter().any(|a| a == f);
    match verb {
        "on" => {
            let mut ports = match load() {
                Some(p) => p?,
                None => parse(&fs::read_to_string(DISABLED).unwrap_or_default())?,
            };
            let ssh = (Proto::Tcp, 22);
            if !flag("--no-ssh") && !ports.contains(&ssh) {
                ports.insert(0, ssh);
            }
            apply(&ports)?;
            save(CONF, &ports)?;
            let _ = fs::remove_file(DISABLED);
            status()
        }
        // Used by init at boot.
        "apply" => match load() {
            Some(ports) => apply(&ports?),
            None => Ok(()),
        },
        "off" => {
            nft::remove_host().map_err(|e| format!("firewall: {}", e))?;
            if fs::metadata(CONF).is_ok() {
                fs::rename(CONF, DISABLED).map_err(|e| e.to_string())?;
            }
            println!("firewall: off");
            Ok(())
        }
        "allow" | "deny" => {
            let port = parse_port(args.get(1).ok_or(USAGE)?)?;
            let on = load().is_some();
            let path = if on { CONF } else { DISABLED };
            let mut ports = parse(&fs::read_to_string(path).unwrap_or_default())?;
            if verb == "deny" && on && port == (Proto::Tcp, 22) && !flag("--force") {
                return Err("this would cut off SSH; add --force if that is intended".into());
            }
            ports.retain(|p| *p != port);
            if verb == "allow" {
                ports.push(port);
            }
            if on {
                apply(&ports)?;
            }
            save(path, &ports)?;
            status()
        }
        "status" => status(),
        _ => Err(USAGE.into()),
    }
}

fn status() -> Result<(), String> {
    let Some(ports) = load() else {
        println!("firewall: off (all ports are reachable)");
        return Ok(());
    };
    let list: Vec<String> = ports?
        .iter()
        .map(|(proto, port)| format!("{}/{}", port, proto.as_str()))
        .collect();
    println!(
        "firewall: on; allowed incoming: {}",
        if list.is_empty() { "none".into() } else { list.join(" ") }
    );
    if let Some(lan) = router_lan() {
        println!("firewall: everything from the router LAN ({}) is allowed", lan);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_roundtrip() {
        let ports = parse("# x\nallow 22\nallow 53/udp\n").unwrap();
        assert_eq!(ports, [(Proto::Tcp, 22), (Proto::Udp, 53)]);
        assert_eq!(parse(&render(&ports)).unwrap(), ports);
        for bad in ["allow 0", "allow 70000", "allow 80/icmp", "block 22"] {
            assert!(parse(bad).is_err(), "{}", bad);
        }
    }
}
