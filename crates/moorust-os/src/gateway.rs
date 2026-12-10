//! Does the router answer? The default gateway is asked for its hardware address (ARP),
//! which every router answers, unlike ping. The same check is in moorust-wifi (the connection watchdog).

use std::fs;
use std::net::{Ipv4Addr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

/// The default routes' interfaces and gateways, from /proc/net/route.
pub fn default_gateways(text: &str) -> Vec<(String, Ipv4Addr)> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let flags = u32::from_str_radix(f.get(3)?, 16).ok()?;
            if *f.get(1)? != "00000000" || flags & 2 == 0 {
                return None;
            }
            let g = u32::from_str_radix(f.get(2)?, 16).ok()?;
            Some((f[0].to_string(), Ipv4Addr::from(g.to_le_bytes())))
        })
        .collect()
}

/// The gateway's entry in /proc/net/arp is complete (flags 0x2) with a real address.
fn resolved(text: &str, gateway: Ipv4Addr) -> bool {
    text.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.first() == Some(&gateway.to_string().as_str())
            && f.get(2).and_then(|x| u32::from_str_radix(x.trim_start_matches("0x"), 16).ok()).is_some_and(|x| x & 2 != 0)
            && f.get(3).is_some_and(|m| *m != "00:00:00:00:00:00")
    })
}

/// Ask for the gateways again (any packet makes the kernel look one up if its entry is
/// old); those of the default routes through `interface`, or all of them.
pub fn poke(interface: Option<&str>) -> Vec<Ipv4Addr> {
    let all = default_gateways(&fs::read_to_string("/proc/net/route").unwrap_or_default());
    let mine: Vec<Ipv4Addr> = all.into_iter().filter(|(n, _)| interface.is_none_or(|i| i == n)).map(|(_, g)| g).collect();
    if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
        for g in &mine {
            let _ = s.send_to(b"moorust", (*g, 9));
        }
    }
    mine
}

/// Whether the gateway's address is known right now.
pub fn known(gateway: Ipv4Addr) -> bool {
    resolved(&fs::read_to_string("/proc/net/arp").unwrap_or_default(), gateway)
}

/// None: no default route (nothing to ask); otherwise whether a router answered.
pub fn answers(interface: Option<&str>) -> Option<bool> {
    let gateways = poke(interface);
    if gateways.is_empty() {
        return None;
    }
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        if gateways.iter().any(|g| known(*g)) {
            return Some(true);
        }
        if Instant::now() > end {
            return Some(false);
        }
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_and_arp() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     wlan0\t00004CC0\t00000000\t0001\t0\t0\t0\t00FEFFFF\n\
                     wlan0\t00000000\t0146A8C0\t0003\t0\t0\t0\t00000000\n";
        assert_eq!(default_gateways(route), [("wlan0".to_string(), Ipv4Addr::new(192, 168, 70, 1))]);
        assert!(default_gateways("Iface\n").is_empty());
        let gw = Ipv4Addr::new(192, 168, 70, 1);
        let arp = "IP address       HW type     Flags       HW address            Mask     Device\n\
                   192.168.70.1     0x1         0x2         40:45:c4:88:31:cf     *        wlan0\n";
        assert!(resolved(arp, gw));
        assert!(!resolved(&arp.replace("0x2 ", "0x0 "), gw));
    }
}
