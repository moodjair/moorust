//! `wifi daemon`: connects to a saved network, renews keys and reconnects. Run by init
//! while /etc/wifi.conf exists.

use std::fs;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::nl80211::{self, Wireless};
use crate::station;

pub const STATUS: &str = "/run/wifi.status";
pub const RELOAD: &str = "/run/wifi.reload";
/// While this names a living process (the interactive tool trying a login), stay away.
pub const HOLD: &str = "/run/wifi.hold";

/// Written atomically so that a reader never sees half a line.
fn status(text: &str) {
    let temporary = format!("{}.new", STATUS);
    if fs::write(&temporary, format!("{}\n", text)).is_ok() {
        let _ = fs::rename(temporary, STATUS);
    }
    let up = fs::read_to_string("/proc/uptime").ok().and_then(|u| u.split('.').next()?.parse::<u64>().ok()).unwrap_or(0);
    println!("[wifi +{}s] {}", up, text);
}

/// How long a connection may go without the router answering (or without an address)
/// before the daemon starts again, trying the other saved networks first.
const SILENT_LIMIT: Duration = Duration::from_secs(180);
const CHECK_EVERY: Duration = Duration::from_secs(15);

fn held() -> bool {
    fs::read_to_string(HOLD)
        .is_ok_and(|pid| fs::metadata(format!("/proc/{}", pid.trim())).is_ok())
}

/// Set by SIGTERM, which init sends everyone before a reboot.
static STOPPING: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOPPING.store(true, Ordering::Relaxed);
}

fn reload_requested() -> bool {
    STOPPING.load(Ordering::Relaxed) || fs::metadata(RELOAD).is_ok() || held()
}

fn pause(time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end && !reload_requested() {
        thread::sleep(Duration::from_millis(200));
    }
}

/// DHCP runs beside us, so that key renewals are still answered meanwhile.
fn dhcp(interface: &str) -> Option<Child> {
    Command::new("/bin/netctl")
        .args(["dhclient", interface])
        .spawn()
        .map_err(|e| println!("[wifi] cannot run dhclient: {}", e))
        .ok()
}

/// One attempt: connect to the first saved network in range and stay until it drops.
/// Returns how long to wait before the next attempt.
/// `avoid` names a network that connected but carried nothing: others come first next time.
fn session(config: &Config, wifi: &mut Wireless, avoid: &mut Option<String>) -> Result<Duration, String> {
    let found = wifi.scan(config.profiles.first().map(|p| p.ssid.as_str()))?;
    let in_range: Vec<_> = config
        .profiles
        .iter()
        .filter_map(|p| {
            let n = found.iter().find(|n| n.ssid == p.ssid && station::suits(p, n.security))?;
            Some((p, n))
        })
        .collect();
    let chosen = in_range.iter().find(|(p, _)| Some(&p.ssid) != avoid.as_ref()).or(in_range.first()).copied();
    let Some((profile, network)) = chosen else {
        status("no saved network in range");
        return Ok(Duration::from_secs(5));
    };
    status(&format!("connecting to {}", network.ssid));
    let mut link = station::connect(wifi, network, profile).map_err(|f| format!("{}: {}", network.ssid, f.message))?;
    let connected = format!("connected to {} on {}", network.ssid, wifi.name);
    let mut client = dhcp(&wifi.name);
    let mut started = Instant::now();
    let mut addressed = false;
    let mut reported = false;
    let mut next = Duration::from_secs(5);
    let linked = Instant::now();
    let mut heard = Instant::now();
    let mut checked = Instant::now();
    let mut silent = false;
    let mut asked = Vec::new();
    while !reload_requested() {
        // Connected is not enough: the router must answer (it may have dropped us silently,
        // or the network may give no address).
        if checked.elapsed() >= CHECK_EVERY {
            checked = Instant::now();
            // Asked at the last check: answered by now, or the router is gone.
            // An address may also be set by hand (netctl set-ip): a route through us shows it.
            let routes = fs::read_to_string("/proc/net/route").unwrap_or_default();
            let has_address = addressed || routes.lines().skip(1).any(|l| l.split_whitespace().next() == Some(wifi.name.as_str()));
            let answered = asked.is_empty() || asked.iter().any(|g| crate::gateway::known(*g));
            asked = if has_address { crate::gateway::poke(Some(&wifi.name)) } else { Vec::new() };
            if has_address && answered {
                if silent {
                    status(&connected);
                    silent = false;
                }
                heard = Instant::now();
                *avoid = None;
            } else if has_address && !silent {
                status(&format!("{}, but the router does not answer", connected));
                silent = true;
            }
            if heard.elapsed() >= SILENT_LIMIT && linked.elapsed() >= SILENT_LIMIT {
                let why = if has_address { "the router does not answer" } else { "no IP address" };
                status(&format!("{} on {} for {} s; connecting again", why, network.ssid, SILENT_LIMIT.as_secs()));
                if in_range.len() > 1 {
                    *avoid = Some(network.ssid.clone());
                }
                next = Duration::from_secs(1);
                break;
            }
        }
        // Thrown off (or out of range): say so, and try again soon.
        if let Err(e) = link.poll(wifi, Duration::from_millis(300)) {
            status(&format!("lost {}: {}", network.ssid, e));
            next = Duration::from_secs(1);
            break;
        }
        if let Some(result) = client.as_mut().and_then(|c| c.try_wait().transpose()) {
            client = None;
            addressed = result.is_ok_and(|s| s.success());
            if addressed {
                status(&connected);
            } else if !reported {
                status(&format!("{}, no IP address yet", connected));
                reported = true;
            }
        }
        if !addressed && client.is_none() && started.elapsed() > Duration::from_secs(30) {
            client = dhcp(&wifi.name);
            started = Instant::now();
        }
    }
    if let Some(mut c) = client {
        let _ = c.kill();
        let _ = c.wait();
    }
    wifi.disconnect();
    Ok(next)
}

pub fn run() -> Result<(), String> {
    let mut last_error = String::new();
    let mut repeats = 0u32;
    let mut avoid = None;
    // Leave the network before going down: an access point that still thinks we are there
    // can turn the next boot away for minutes.
    // SAFETY: the handler only stores to an atomic.
    unsafe { libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t) };
    loop {
        if STOPPING.load(Ordering::Relaxed) {
            return Ok(());
        }
        while held() {
            thread::sleep(Duration::from_millis(300));
        }
        // A reload is someone's choice (`wifi prefer`, a new login): the first network
        // must then be tried even if it was silent before.
        if fs::remove_file(RELOAD).is_ok() {
            avoid = None;
        }
        // A broken file is reported, not fatal: init would only start us again.
        let config = match Config::load() {
            Ok(c) => c,
            Err(e) => {
                status(&format!("failed: {}", e));
                pause(Duration::from_secs(10));
                continue;
            }
        };
        if config.profiles.is_empty() {
            status("no saved network (run: wifi)");
            pause(Duration::from_secs(3600));
            continue;
        }
        if crate::usbmode::eject(crate::usbmode::DRIVER_CD) {
            pause(Duration::from_secs(8));
        }
        let name = config.interface.clone().or_else(|| nl80211::interfaces().into_iter().next());
        let Some(name) = name else {
            status("no wireless adapter");
            pause(Duration::from_secs(3));
            continue;
        };
        let result = Wireless::open(&name).and_then(|mut wifi| {
            if let Some(c) = &config.country {
                wifi.set_country(c);
            }
            session(&config, &mut wifi, &mut avoid)
        });
        match result {
            Ok(wait) => {
                last_error.clear();
                pause(wait);
            }
            Err(e) => {
                status(&format!("failed: {}", e));
                // Never hammer a server with a rejected password: accounts get locked.
                let rejected = e.contains("wrong password") || e.contains("wrong user name");
                repeats = if e == last_error { repeats + 1 } else { 0 };
                let wait = retry_wait(rejected, &e, repeats);
                last_error = e;
                pause(Duration::from_secs(wait));
            }
        }
    }
}

/// Seconds to wait after a failure that has now come `repeats` times in a row after the first.
fn retry_wait(rejected: bool, error: &str, repeats: u32) -> u64 {
    match repeats {
        _ if rejected => 3600,
        0 => 5,
        // Just after boot the card may not yet allow sending on the access point's channel,
        // and says so as ENOENT or EINVAL: that passes within seconds, not a minute.
        1..=8 if crate::station::stale(error) => 5,
        _ => 60,
    }
}


#[cfg(test)]
mod retry_tests {
    use super::retry_wait;

    #[test]
    fn a_channel_not_yet_allowed_is_retried_soon() {
        let e = "net: authenticate: Invalid argument (os error 22)";
        assert_eq!((retry_wait(false, e, 0), retry_wait(false, e, 3), retry_wait(false, e, 9)), (5, 5, 60));
        assert_eq!(retry_wait(false, "net: no answer", 1), 60);
        assert_eq!(retry_wait(true, e, 0), 3600);
    }
}
