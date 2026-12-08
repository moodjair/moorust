//! net-tools style `route`.

use std::net::{IpAddr, Ipv4Addr};

use rtnetlink::Handle;

use crate::ip::parse_dest;
use crate::nl::*;

async fn show(h: &Handle, numeric: bool) -> Result<(), String> {
    let names = ifname_map(&get_links(h).await?);
    let mut routes = get_routes(h, false).await?;
    routes.sort_by_key(|r| (r.dst.is_some(), r.metric));
    println!("Kernel IP routing table");
    println!("Destination     Gateway         Genmask         Flags Metric Ref    Use Iface");
    for r in routes {
        let dst = match r.dst {
            Some(IpAddr::V4(d)) => d,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let gw = match r.gw {
            Some(IpAddr::V4(g)) => g,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let mut flags = String::from("U");
        if r.gw.is_some() {
            flags.push('G');
        }
        if r.plen == 32 {
            flags.push('H');
        }
        let dst_s = if !numeric && dst.is_unspecified() && r.plen == 0 {
            "default".to_string()
        } else {
            dst.to_string()
        };
        let gw_s = if !numeric && gw.is_unspecified() { "*".to_string() } else { gw.to_string() };
        println!(
            "{:<15} {:<15} {:<15} {:<5} {:<6} {:<5} {:>3} {}",
            dst_s,
            gw_s,
            prefix_to_mask(r.plen),
            flags,
            r.metric,
            0,
            0,
            names.get(&r.oif.unwrap_or(0)).cloned().unwrap_or_else(|| "-".into())
        );
    }
    Ok(())
}

pub async fn run(h: &Handle, args: &[String]) -> Result<(), String> {
    let mut numeric = false;
    let mut i = 0;
    while i < args.len() && matches!(args[i].as_str(), "-n" | "-e" | "-ee" | "-v" | "-4" | "-A" ) {
        if args[i] == "-n" {
            numeric = true;
        }
        i += 1;
        if i > 0 && args[i - 1] == "-A" {
            i += 1;
        }
    }
    let args = &args[i.min(args.len())..];
    let cmd = match args.first().map(String::as_str) {
        None => return show(h, numeric).await,
        Some(c @ ("add" | "del" | "delete")) => c,
        Some("-h") | Some("--help") => {
            println!("Usage: route [-n]\n       route add|del [-net|-host] <target>[/<prefix>] [netmask <mask>] [gw <gw>] [metric <N>] [dev <if>]\n       route add default gw <gw> [dev <if>]");
            return Ok(());
        }
        Some(x) => return Err(format!("route: unknown command '{}'\nUsage: route [-n] | route add|del ...", x)),
    };
    let adding = cmd == "add";
    let ioc = if adding { "SIOCADDRT" } else { "SIOCDELRT" };

    let mut dest: Option<(Ipv4Addr, u8)> = None;
    let mut mask: Option<Ipv4Addr> = None;
    let mut gw = None;
    let mut dev = None;
    let mut metric = None;
    let mut host = false;
    let mut k = 1;
    let a = args;
    while k < a.len() {
        let t = a[k].as_str();
        let take = |k: &mut usize| -> Result<&str, String> {
            *k += 1;
            a.get(*k).map(String::as_str).ok_or_else(|| format!("route: option '{}' requires an argument", t))
        };
        match t {
            "-net" => {}
            "-host" => host = true,
            "default" => dest = Some((Ipv4Addr::UNSPECIFIED, 0)),
            "netmask" => {
                let v = take(&mut k)?;
                mask = Some(v.parse().map_err(|_| format!("route: bad netmask {}", v))?);
            }
            "gw" => {
                let v = take(&mut k)?;
                gw = Some(v.parse::<Ipv4Addr>().map_err(|_| format!("route: resolving {} failed (only numeric supported)", v))?);
            }
            "metric" => {
                let v = take(&mut k)?;
                metric = Some(v.parse::<u32>().map_err(|_| format!("route: bad metric {}", v))?);
            }
            "dev" => dev = Some(take(&mut k)?.to_string()),
            "mss" | "window" | "irtt" => {
                take(&mut k)?;
            }
            "reject" | "mod" | "dyn" | "reinstate" => {}
            x => {
                if dest.is_some() && !x.starts_with('-') && dev.is_none() && gw.is_none() && x.parse::<Ipv4Addr>().is_err() {
                    // trailing bare device name (e.g. `route add -net X eth0`)
                    dev = Some(x.to_string());
                } else {
                    dest = Some(parse_dest(x).map_err(|_| format!("route: resolving {} failed", x))?);
                }
            }
        }
        k += 1;
    }
    let (d, mut p) = dest.ok_or_else(|| format!("Usage: route {} [-net|-host] <target> [netmask <mask>] [gw <gw>] [dev <if>]", cmd))?;
    if let Some(m) = mask {
        p = mask_to_prefix(m)?;
    } else if host && p == 0 && !d.is_unspecified() {
        p = 32;
    }
    if network_of(d, p) != d {
        return Err(format!("route: netmask doesn't match route address"));
    }
    let oif = match &dev {
        Some(n) => Some(
            find_link(h, n)
                .await
                .map_err(|_| format!("{}: No such device", ioc))?
                .index,
        ),
        None => None,
    };
    if adding {
        if gw.is_none() && oif.is_none() {
            return Err(format!("{}: Network is unreachable", ioc));
        }
        route_add(h, d, p, gw, oif, metric)
            .await
            .map_err(|e| format!("{}: {}", ioc, e.trim_start_matches("RTNETLINK answers: ")))
    } else {
        match route_del(h, Some((d, p)), gw, oif, metric).await {
            Ok(0) => Err(format!("{}: No such process", ioc)),
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{}: {}", ioc, e.trim_start_matches("RTNETLINK answers: "))),
        }
    }
}
