//! Saved networks in /etc/wifi.conf, readable by root only. Passwords are not kept as
//! typed: WPA2 stores the derived key, 802.1X stores the NT hash. WPA3 cannot do that, so it keeps
//! the password (the file is for root only).

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use crate::eap::{Credentials, Trust};

pub const PATH: &str = "/etc/wifi.conf";

#[derive(Clone)]
pub enum Login {
    Open,
    Personal([u8; 32]),
    /// WPA3: the key depends on the access point, so the password itself is kept.
    Sae(String),
    Enterprise(Credentials),
}

#[derive(Clone)]
pub struct Profile {
    pub ssid: String,
    pub login: Login,
}

#[derive(Default, Clone)]
pub struct Config {
    /// Most recently chosen first.
    pub profiles: Vec<Profile>,
    pub interface: Option<String>,
    /// Regulatory country code such as ID.
    pub country: Option<String>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

type Fields = Vec<(String, String)>;

fn profile(fields: &Fields) -> Result<Profile, String> {
    let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let ssid = get("ssid").filter(|s| !s.is_empty()).ok_or("a network without ssid")?.to_string();
    let bad = |what: &str| format!("network '{}': {}", ssid, what);
    let login = match get("type") {
        Some("open") => Login::Open,
        Some("wpa2") => Login::Personal(get("key").and_then(unhex).ok_or_else(|| bad("bad key"))?),
        Some("wpa3") => Login::Sae(get("password").filter(|p| !p.is_empty()).ok_or_else(|| bad("no password"))?.to_string()),
        Some("eap") => {
            let identity = get("identity").ok_or_else(|| bad("no identity"))?.to_string();
            let trust = match (get("pin"), get("domain")) {
                (Some(p), _) => Trust::Pinned(unhex(p).ok_or_else(|| bad("bad pin"))?),
                (None, Some(d)) => Trust::Authority { ca: get("ca").map(str::to_string), domain: d.into() },
                (None, None) => return Err(bad("needs 'domain' or 'pin' to check the server")),
            };
            Login::Enterprise(Credentials {
                identity,
                anonymous: get("anonymous").unwrap_or("anonymous").into(),
                nt_hash: get("nt-hash").and_then(unhex).ok_or_else(|| bad("bad nt-hash"))?,
                trust,
            })
        }
        _ => return Err(bad("unknown type")),
    };
    Ok(Profile { ssid, login })
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut config = Config::default();
        let mut current: Option<Fields> = None;
        for line in text.lines() {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // Everything after the first space belongs to the value (names may have spaces).
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "network" => {
                    if let Some(fields) = current.replace(Vec::new()) {
                        config.profiles.push(profile(&fields)?);
                    }
                }
                "interface" if current.is_none() => config.interface = Some(value.trim().into()),
                "country" if current.is_none() => config.country = Some(value.trim().into()),
                _ => current
                    .as_mut()
                    .ok_or_else(|| format!("unexpected line '{}'", line))?
                    .push((key.into(), value.into())),
            }
        }
        if let Some(fields) = current {
            config.profiles.push(profile(&fields)?);
        }
        Ok(config)
    }

    pub fn render(&self) -> String {
        let mut out = String::from("# MooRust WiFi (see: wifi). Keep this file private.\n");
        if let Some(i) = &self.interface {
            out.push_str(&format!("interface {}\n", i));
        }
        if let Some(c) = &self.country {
            out.push_str(&format!("country {}\n", c));
        }
        for p in &self.profiles {
            out.push_str(&format!("network\n  ssid {}\n", p.ssid));
            match &p.login {
                Login::Open => out.push_str("  type open\n"),
                Login::Personal(key) => out.push_str(&format!("  type wpa2\n  key {}\n", hex(key))),
                Login::Sae(password) => out.push_str(&format!("  type wpa3\n  password {}\n", password)),
                Login::Enterprise(c) => {
                    out.push_str(&format!(
                        "  type eap\n  identity {}\n  anonymous {}\n  nt-hash {}\n",
                        c.identity,
                        c.anonymous,
                        hex(&c.nt_hash)
                    ));
                    match &c.trust {
                        Trust::Pinned(p) => out.push_str(&format!("  pin {}\n", hex(p))),
                        Trust::Authority { ca, domain } => {
                            out.push_str(&format!("  domain {}\n", domain));
                            if let Some(ca) = ca {
                                out.push_str(&format!("  ca {}\n", ca));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    pub fn load() -> Result<Config, String> {
        match fs::read_to_string(PATH) {
            Ok(text) => Config::parse(&text).map_err(|e| format!("{}: {}", PATH, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {}", PATH, e)),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let temporary = format!("{}.new", PATH);
        let write = || -> std::io::Result<()> {
            let _ = fs::remove_file(&temporary);
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
            f.write_all(self.render().as_bytes())?;
            f.sync_all()?;
            fs::rename(&temporary, PATH)
        };
        write().map_err(|e| format!("{}: {}", PATH, e))
    }

    /// Add or replace, and make it the preferred network.
    pub fn remember(&mut self, p: Profile) {
        self.forget(&p.ssid);
        self.profiles.insert(0, p);
    }

    /// Put a saved network first: the daemon joins the first one in range, so this is how
    /// another program (the panel) picks a network without a password. False if not saved.
    pub fn prefer(&mut self, ssid: &str) -> bool {
        let Some(i) = self.profiles.iter().position(|p| p.ssid == ssid) else { return false };
        let p = self.profiles.remove(i);
        self.profiles.insert(0, p);
        true
    }

    pub fn forget(&mut self, ssid: &str) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.ssid != ssid);
        before != self.profiles.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut c = Config { country: Some("ID".into()), ..Default::default() };
        c.remember(Profile { ssid: "Jaringan Sulit ".into(), login: Login::Personal([0xab; 32]) });
        c.remember(Profile { ssid: "Tiga".into(), login: Login::Sae("sandi dengan spasi".into()) });
        c.remember(Profile {
            ssid: "Kantor".into(),
            login: Login::Enterprise(Credentials {
                identity: "nama@contoh.co.id".into(),
                anonymous: "anonymous@contoh.co.id".into(),
                nt_hash: [1; 16],
                trust: Trust::Authority { ca: None, domain: "contoh.co.id".into() },
            }),
        });
        let text = c.render();
        let back = Config::parse(&text).unwrap();
        assert_eq!(back.render(), text);
        assert_eq!(back.profiles[0].ssid, "Kantor");
        assert_eq!(back.profiles[2].ssid, "Jaringan Sulit ");
        assert!(matches!(&back.profiles[1].login, Login::Sae(p) if p == "sandi dengan spasi"));
        assert!(back.clone().forget("Kantor"));
    }

    #[test]
    fn prefer_moves_to_the_front() {
        let mut c = Config::default();
        for name in ["Satu", "Dua", "Tiga"] {
            c.remember(Profile { ssid: name.into(), login: Login::Open });
        }
        let names = |c: &Config| c.profiles.iter().map(|p| p.ssid.clone()).collect::<Vec<_>>();
        assert_eq!(names(&c), ["Tiga", "Dua", "Satu"]);
        assert!(c.prefer("Satu"));
        assert_eq!(names(&c), ["Satu", "Tiga", "Dua"]);
        assert!(c.prefer("Satu"));
        assert_eq!(names(&c), ["Satu", "Tiga", "Dua"]);
        assert!(!c.prefer("Empat"));
        assert_eq!(names(&c), ["Satu", "Tiga", "Dua"]);
        // The order is what is saved.
        let back = Config::parse(&c.render()).unwrap();
        assert_eq!(names(&back), ["Satu", "Tiga", "Dua"]);
    }

    #[test]
    fn enterprise_must_check_the_server() {
        let text = "network\n ssid x\n type eap\n identity u\n nt-hash 00000000000000000000000000000000\n";
        assert!(Config::parse(text).err().unwrap().contains("check the server"));
    }
}
