//! `wifi daemon`: connects to a saved network, renews keys and reconnects. Run by init
//! while /etc/wifi.conf exists.

use std::fs;
use std::process::{Child, Command};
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
    println!("[wifi] {}", text);
}

fn held() -> bool {
    fs::read_to_string(HOLD)
        .is_ok_and(|pid| fs::metadata(format!("/proc/{}", pid.trim())).is_ok())
}

fn reload_requested() -> bool {
    fs::metadata(RELOAD).is_ok() || held()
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
fn session(config: &Config, wifi: &mut Wireless) -> Result<Duration, String> {
    let found = wifi.scan(config.profiles.first().map(|p| p.ssid.as_str()))?;
    let Some((profile, network)) = config.profiles.iter().find_map(|p| {
        let n = found.iter().find(|n| n.ssid == p.ssid && station::suits(p, n.security))?;
        Some((p, n))
    }) else {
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
    while !reload_requested() {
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
    loop {
        while held() {
            thread::sleep(Duration::from_millis(300));
        }
        let _ = fs::remove_file(RELOAD);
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
            session(&config, &mut wifi)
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
                let wait = match (rejected, e == last_error) {
                    (true, _) => 3600,
                    (false, true) => 60,
                    (false, false) => 5,
                };
                last_error = e;
                pause(Duration::from_secs(wait));
            }
        }
    }
}
