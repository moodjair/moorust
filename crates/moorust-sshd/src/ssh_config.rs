//! A small reader for `~/.ssh/config` (and `/etc/ssh/ssh_config`): the options a client
//! needs to reach a host by its nickname. As in OpenSSH, the first value found wins.

use std::fs;

#[derive(Default, Debug, PartialEq)]
pub struct HostConfig {
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identities: Vec<String>,
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|i| glob(rest, &text[i..])),
        Some((b'?', rest)) => !text.is_empty() && glob(rest, &text[1..]),
        Some((c, rest)) => text.first().is_some_and(|t| t.eq_ignore_ascii_case(c)) && glob(rest, &text[1..]),
    }
}

/// Does a `Host` line (`a b *.x !c`) apply to `host`?
fn matches(patterns: &[&str], host: &str) -> bool {
    let mut hit = false;
    for p in patterns {
        match p.strip_prefix('!') {
            Some(neg) if glob(neg.as_bytes(), host.as_bytes()) => return false,
            Some(_) => {}
            None => hit |= glob(p.as_bytes(), host.as_bytes()),
        }
    }
    hit
}

fn expand(path: &str, home: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("{}/{}", home, rest),
        None => path.to_string(),
    }
}

pub fn parse(text: &str, host: &str, home: &str, conf: &mut HostConfig) {
    let mut active = true; // lines before the first Host apply to everyone
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim()),
            None => continue,
        };
        let value = value.trim_matches('"');
        match key.as_str() {
            "host" => {
                let patterns: Vec<&str> = value.split_whitespace().collect();
                active = matches(&patterns, host);
            }
            "match" => active = false,
            _ if !active => {}
            "hostname" if conf.hostname.is_none() => conf.hostname = Some(value.replace("%h", host)),
            "user" if conf.user.is_none() => conf.user = Some(value.to_string()),
            "port" if conf.port.is_none() => conf.port = value.parse().ok(),
            "identityfile" => conf.identities.push(expand(value, home)),
            _ => {}
        }
    }
}

pub fn lookup(host: &str) -> HostConfig {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let mut conf = HostConfig::default();
    for path in [format!("{}/.ssh/config", home), "/etc/ssh/ssh_config".to_string()] {
        if let Ok(text) = fs::read_to_string(&path) {
            parse(&text, host, &home, &mut conf);
        }
    }
    conf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nicknames() {
        let text = "Host web *.lab\n  HostName 10.0.0.5\n  User deploy\n  Port 2222\n  IdentityFile ~/.ssh/web\nHost *\n  User fallback\n  Port 22\nHost other\n  HostName elsewhere\n";
        let mut c = HostConfig::default();
        parse(text, "web", "/root", &mut c);
        assert_eq!(c.hostname.as_deref(), Some("10.0.0.5"));
        assert_eq!((c.user.as_deref(), c.port), (Some("deploy"), Some(2222)));
        assert_eq!(c.identities, vec!["/root/.ssh/web".to_string()]);
        let mut c = HostConfig::default();
        parse(text, "x.lab", "/root", &mut c);
        assert_eq!(c.hostname.as_deref(), Some("10.0.0.5"));
        let mut c = HostConfig::default();
        parse(text, "unknown", "/root", &mut c);
        assert_eq!((c.hostname, c.user.as_deref()), (None, Some("fallback")));
        assert!(!matches(&["*", "!bad"], "bad"));
    }
}
