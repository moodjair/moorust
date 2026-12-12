//! `wifi`: choose and join wireless networks, from a terminal interface or by command.

mod config;
mod daemon;
mod gateway;
mod devices;
mod eap;
mod ie;
mod netlink;
mod nl80211;
mod sae;
mod station;
mod tui;
mod usbmode;
mod wpa;

use std::fs;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

use config::{Config, Login, Profile};
use eap::{Credentials, Trust};
use nl80211::{Network, Wireless};

const USAGE: &str = "usage:
  wifi                          interactive screen
  wifi scan | status
  wifi connect NAME             WPA2: asks for the password
  wifi connect NAME --password-stdin   reads the password from standard input (for programs)
  wifi connect NAME --identity USER --domain DOMAIN [--ca FILE]    WPA2 Enterprise
  wifi connect NAME --identity USER --pin SHA256
  wifi forget NAME
  wifi prefer NAME              join this saved network (it is tried first from now on)
  wifi usb-eject VENDOR:PRODUCT   switch an adapter that shows up as a CD";

pub fn random(buf: &mut [u8]) -> Result<(), String> {
    // SAFETY: the buffer is valid for its length.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n != buf.len() as isize {
        return Err(format!("no random numbers: {}", io::Error::last_os_error()));
    }
    Ok(())
}

pub fn open_adapter() -> Result<Wireless, String> {
    let config = Config::load()?;
    // A USB adapter can take a moment to appear, longer if it has to change mode first.
    let before = nl80211::interfaces().len();
    let switched = usbmode::eject(usbmode::DRIVER_CD);
    let end = Instant::now() + Duration::from_secs(if switched { 15 } else { 5 });
    let name = loop {
        let present = nl80211::interfaces();
        // After a switch, give the new adapter time to join the ones already there.
        let waiting = switched && present.len() <= before && Instant::now() < end;
        if let Some(n) = config.interface.clone().or_else(|| present.into_iter().next()).filter(|_| !waiting) {
            break n;
        }
        if Instant::now() > end {
            return Err(format!(
                "no wireless adapter found (see: dmesg)\ndevices seen:\n{}",
                devices::list()
            ));
        }
        thread::sleep(Duration::from_millis(300));
    };
    let mut wifi = Wireless::open(&name)?;
    if let Some(c) = &config.country {
        wifi.set_country(c);
    }
    Ok(wifi)
}

/// Keeps the daemon off the radio; releases it (and asks it to start over) when dropped.
pub struct Hold;

impl Hold {
    pub fn new() -> Hold {
        let _ = fs::write(daemon::HOLD, std::process::id().to_string());
        // The daemon looks at least once a second.
        thread::sleep(Duration::from_millis(1500));
        Hold
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = fs::write(daemon::RELOAD, "");
        let _ = fs::remove_file(daemon::HOLD);
    }
}

/// Try a login now. When it works, remember it; the daemon then takes over.
pub fn attempt(wifi: &mut Wireless, network: &Network, profile: Profile) -> Result<(), station::Failure> {
    let _hold = Hold::new();
    let link = station::connect(wifi, network, &profile)?;
    drop(link);
    wifi.disconnect();
    let save = Config::load().and_then(|mut c| {
        c.remember(profile);
        c.save()
    });
    save.map_err(|message| station::Failure { message, seen: Default::default() })
}

/// Wait until the daemon reports an end result.
pub fn wait_for_daemon(ssid: &str) -> String {
    let end = Instant::now() + Duration::from_secs(60);
    let wanted = format!("connected to {} on", ssid);
    let mut last = String::new();
    while Instant::now() < end {
        thread::sleep(Duration::from_millis(300));
        last = fs::read_to_string(daemon::STATUS).unwrap_or_default().trim().to_string();
        if last.starts_with(&wanted) && fs::metadata(daemon::RELOAD).is_err() {
            break;
        }
    }
    last
}

pub fn status_text() -> String {
    if Config::load().is_ok_and(|c| c.profiles.is_empty()) {
        return "no saved network".into();
    }
    fs::read_to_string(daemon::STATUS).map_or_else(|_| "not started".into(), |s| s.trim().into())
}

pub fn forget(ssid: &str) -> Result<bool, String> {
    let mut config = Config::load()?;
    let known = config.forget(ssid);
    if known {
        config.save()?;
        let _ = fs::write(daemon::RELOAD, "");
    }
    Ok(known)
}

/// Make a saved network the first one the daemon tries, and have it start over now.
fn prefer(ssid: &str) -> Result<(), String> {
    let mut config = Config::load()?;
    if !config.prefer(ssid) {
        return Err(format!("'{}' is not saved (join it once with: wifi connect)", ssid));
    }
    config.save()?;
    let _ = fs::write(daemon::RELOAD, "");
    println!("wifi: {} comes first now; connecting", ssid);
    Ok(())
}

pub fn enterprise(identity: &str, password: &str, trust: Trust) -> Login {
    let anonymous = match identity.split_once('@') {
        Some((_, realm)) => format!("anonymous@{}", realm),
        None => "anonymous".into(),
    };
    Login::Enterprise(Credentials {
        identity: identity.into(),
        anonymous,
        nt_hash: eap::nt_hash(password),
        trust,
    })
}

pub fn personal(password: &str, ssid: &str) -> Result<Login, String> {
    if let Some(key) = config::unhex::<32>(password) {
        return Ok(Login::Personal(key));
    }
    if !(8..=63).contains(&password.len()) {
        return Err("a WPA2 password has 8 to 63 characters".into());
    }
    Ok(Login::Personal(wpa::passphrase_to_pmk(password, ssid)))
}

pub fn sae_password(password: &str) -> Result<String, String> {
    if password.is_empty() || password.len() > 128 {
        return Err("a WPA3 password has 1 to 128 characters".into());
    }
    Ok(password.to_string())
}

fn password(prompt: &str, from_stdin: bool) -> Result<String, String> {
    if !from_stdin {
        return tui::read_password(prompt);
    }
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn connect(args: &[String]) -> Result<(), String> {
    let ssid = args.first().ok_or(USAGE)?;
    let (mut identity, mut domain, mut ca, mut pin) = (None, None, None, None);
    let mut it = args[1..].iter();
    // For MooRust Web: the password comes on standard input (one line), not from a terminal.
    let mut from_stdin = false;
    while let Some(a) = it.next() {
        if a == "--password-stdin" {
            from_stdin = true;
            continue;
        }
        let value = it.next().ok_or(USAGE)?.clone();
        match a.as_str() {
            "--identity" => identity = Some(value),
            "--domain" => domain = Some(value),
            "--ca" => ca = Some(value),
            "--pin" => pin = Some(value),
            _ => return Err(USAGE.into()),
        }
    }
    let mut wifi = open_adapter()?;
    let found = wifi.scan(Some(ssid))?;
    let network = found
        .iter()
        .find(|n| &n.ssid == ssid)
        .ok_or_else(|| format!("'{}' is not in range", ssid))?;
    let login = match network.security {
        ie::Security::Open => Login::Open,
        ie::Security::Personal => personal(&password("Password: ", from_stdin)?, ssid)?,
        ie::Security::Enterprise => {
            let identity = identity.ok_or("this network needs --identity")?;
            let trust = match (pin, domain) {
                (Some(p), _) => Trust::Pinned(config::unhex(&p).ok_or("--pin needs 64 hex digits")?),
                (None, Some(domain)) => Trust::Authority { ca, domain },
                (None, None) => return Err("give --domain (and --ca) or --pin to check the server".into()),
            };
            enterprise(&identity, &password("Password: ", from_stdin)?, trust)
        }
        ie::Security::Sae => Login::Sae(sae_password(&password("Password: ", from_stdin)?)?),
        ie::Security::Unsupported => return Err("this kind of security (WEP, old WPA or WPA3-Enterprise) is not supported".into()),
    };
    println!("wifi: connecting to {}...", ssid);
    let profile = Profile { ssid: ssid.clone(), login };
    attempt(&mut wifi, network, profile).map_err(|f| match f.seen.fingerprint {
        Some(fp) => format!(
            "{}\nserver certificate names: {}\nserver certificate sha256: {}",
            f.message,
            f.seen.names.join(" "),
            config::hex(&fp)
        ),
        None => f.message,
    })?;
    println!("wifi: {}", wait_for_daemon(ssid));
    Ok(())
}

fn scan() -> Result<(), String> {
    let mut wifi = open_adapter()?;
    println!("{:<32} {:>6} {:>5}  SECURITY", "NAME", "SIGNAL", "MHz");
    for n in wifi.scan(None)? {
        println!("{:<32} {:>6} {:>5}  {}", n.ssid, n.signal, n.frequency, n.security.label());
    }
    Ok(())
}

fn main() {
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        None => tui::run(),
        Some("scan") => scan(),
        Some("status") => {
            println!("{}", status_text());
            Ok(())
        }
        Some("connect") => connect(rest),
        Some("forget") => rest.first().ok_or_else(|| USAGE.to_string()).and_then(|s| {
            if forget(s)? {
                println!("wifi: forgot {}", s);
                Ok(())
            } else {
                Err(format!("'{}' is not saved", s))
            }
        }),
        Some("prefer") => rest.first().ok_or_else(|| USAGE.to_string()).and_then(|s| prefer(s)),
        Some("daemon") => daemon::run(),
        // For adapters stuck in "CD" mode under another ID (see: wifi, "devices seen").
        Some("usb-eject") => match rest.first().and_then(|id| id.split_once(':')) {
            Some(id) if usbmode::eject(id) => Ok(()),
            Some((v, p)) => Err(format!("no drive on USB device {}:{}", v, p)),
            None => Err(USAGE.into()),
        },
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("wifi: {}", e);
        std::process::exit(1);
    }
}
