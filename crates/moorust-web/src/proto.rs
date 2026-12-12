//! What the front process may ask the helper for. Nothing else exists: the helper has no
//! "run this command" action, only the fixed list below, and every argument is checked
//! again on the helper's side (the front is the part exposed to the network).
//!
//! On the wire: a 4-byte length, then fields separated by NUL: user, address, action name,
//! and the action's arguments. The answer is `K` or `E` followed by text.

use std::io::{self, Read, Write};
use std::net::IpAddr;

pub const REQUEST_MAX: usize = 64 * 1024;
pub const ANSWER_MAX: usize = 4 * 1024 * 1024;
pub const NAME_MAX: usize = 64;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Verb {
    Start,
    Stop,
    Restart,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    /// Is this the user's password? (The user is the request's own.) Answers `admin`.
    Auth { password: String },
    /// A line for the action log (logout, refused requests).
    Note { text: String },
    Status,
    Metrics,
    WifiStatus,
    WifiList,
    WifiForget { ssid: String, confirm: String },
    WifiAdd { ssid: String, password: String },
    ServiceList,
    ServiceCtl { verb: Verb, name: String },
    ServiceLogs { name: String },
    AddonList,
    AddonCheck,
    AddonInstall { id: String },
    AddonRemove { id: String, confirm: String },
    /// How a background job (software work) is getting on.
    Job { id: u32 },
    LogList,
    LogTail { name: String },
    LogGet { name: String },
    UpdateStatus,
    BackupStatus,
    Power { off: bool, confirm: String },
}

/// Every action name and how many arguments it takes. The test over this list is the
/// whitelist's review: adding an action means adding a line here.
pub const TABLE: &[(&str, usize)] = &[
    ("auth", 1),
    ("note", 1),
    ("status", 0),
    ("metrics", 0),
    ("wifi-status", 0),
    ("wifi-list", 0),
    ("wifi-forget", 2),
    ("wifi-add", 2),
    ("service-list", 0),
    ("service-start", 1),
    ("service-stop", 1),
    ("service-restart", 1),
    ("service-logs", 1),
    ("addon-list", 0),
    ("addon-check", 0),
    ("addon-install", 1),
    ("addon-remove", 2),
    ("job", 1),
    ("log-list", 0),
    ("log-tail", 1),
    ("log-get", 1),
    ("update-status", 0),
    ("backup-status", 0),
    ("reboot", 1),
    ("shutdown", 1),
];

/// Names of services, logs and add-ons become file names and arguments: keep them plain.
pub fn plain_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= NAME_MAX && !s.starts_with(['.', '-']) && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

pub fn valid_ssid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && !s.starts_with('-') && !s.chars().any(char::is_control)
}

pub fn valid_secret(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}

impl Action {
    pub fn name(&self) -> &'static str {
        match self {
            Action::Auth { .. } => "auth",
            Action::Note { .. } => "note",
            Action::Status => "status",
            Action::Metrics => "metrics",
            Action::WifiStatus => "wifi-status",
            Action::WifiList => "wifi-list",
            Action::WifiForget { .. } => "wifi-forget",
            Action::WifiAdd { .. } => "wifi-add",
            Action::ServiceList => "service-list",
            Action::ServiceCtl { verb: Verb::Start, .. } => "service-start",
            Action::ServiceCtl { verb: Verb::Stop, .. } => "service-stop",
            Action::ServiceCtl { verb: Verb::Restart, .. } => "service-restart",
            Action::ServiceLogs { .. } => "service-logs",
            Action::AddonList => "addon-list",
            Action::AddonCheck => "addon-check",
            Action::AddonInstall { .. } => "addon-install",
            Action::AddonRemove { .. } => "addon-remove",
            Action::Job { .. } => "job",
            Action::LogList => "log-list",
            Action::LogTail { .. } => "log-tail",
            Action::LogGet { .. } => "log-get",
            Action::UpdateStatus => "update-status",
            Action::BackupStatus => "backup-status",
            Action::Power { off: false, .. } => "reboot",
            Action::Power { off: true, .. } => "shutdown",
        }
    }

    /// The password typed again, for the actions that can hurt.
    pub fn confirmation(&self) -> Option<&str> {
        match self {
            Action::WifiForget { confirm, .. } | Action::AddonRemove { confirm, .. } | Action::Power { confirm, .. } => Some(confirm),
            _ => None,
        }
    }

    /// The arguments, as sent. Secrets are in here: never log these.
    pub fn args(&self) -> Vec<String> {
        match self {
            Action::Auth { password } => vec![password.clone()],
            Action::Note { text } => vec![text.clone()],
            Action::WifiForget { ssid, confirm } => vec![ssid.clone(), confirm.clone()],
            Action::WifiAdd { ssid, password } => vec![ssid.clone(), password.clone()],
            Action::ServiceCtl { name, .. } | Action::ServiceLogs { name } | Action::LogTail { name } | Action::LogGet { name } => vec![name.clone()],
            Action::AddonInstall { id } => vec![id.clone()],
            Action::AddonRemove { id, confirm } => vec![id.clone(), confirm.clone()],
            Action::Job { id } => vec![id.to_string()],
            Action::Power { confirm, .. } => vec![confirm.clone()],
            _ => Vec::new(),
        }
    }

    /// What may go in the action log about the arguments (never a secret).
    pub fn describe(&self) -> String {
        match self {
            Action::WifiForget { ssid, .. } | Action::WifiAdd { ssid, .. } => format!("{:?}", ssid),
            Action::ServiceCtl { name, .. } | Action::ServiceLogs { name } | Action::LogTail { name } | Action::LogGet { name } => name.clone(),
            Action::AddonInstall { id } | Action::AddonRemove { id, .. } => id.clone(),
            Action::Job { id } => id.to_string(),
            Action::Note { text } => text.clone(),
            _ => String::new(),
        }
    }

    /// Checks everything about a name and its arguments.
    pub fn parse(name: &str, args: &[&str]) -> Result<Action, String> {
        let wanted = TABLE.iter().find(|(n, _)| *n == name).ok_or("unknown action")?.1;
        if args.len() != wanted {
            return Err("wrong number of arguments".into());
        }
        if args.iter().any(|a| a.contains('\0')) {
            return Err("bad argument".into());
        }
        let s = |i: usize| args[i].to_string();
        let plain = |i: usize| if plain_name(args[i]) { Ok(args[i].to_string()) } else { Err("bad name".to_string()) };
        let secret = |i: usize| if valid_secret(args[i]) { Ok(args[i].to_string()) } else { Err("bad password".to_string()) };
        let ssid = |i: usize| if valid_ssid(args[i]) { Ok(args[i].to_string()) } else { Err("bad network name".to_string()) };
        Ok(match name {
            "auth" => Action::Auth { password: secret(0)? },
            "note" => {
                let text: String = args[0].chars().filter(|c| !c.is_control()).take(200).collect();
                Action::Note { text }
            }
            "status" => Action::Status,
            "metrics" => Action::Metrics,
            "wifi-status" => Action::WifiStatus,
            "wifi-list" => Action::WifiList,
            "wifi-forget" => Action::WifiForget { ssid: ssid(0)?, confirm: secret(1)? },
            "wifi-add" => {
                let password = s(1);
                // One line on the wifi program's standard input; WPA2 has 8 to 63 characters.
                if password.len() > 128 || password.chars().any(char::is_control) {
                    return Err("bad password".into());
                }
                Action::WifiAdd { ssid: ssid(0)?, password }
            }
            "service-list" => Action::ServiceList,
            "service-start" => Action::ServiceCtl { verb: Verb::Start, name: plain(0)? },
            "service-stop" => Action::ServiceCtl { verb: Verb::Stop, name: plain(0)? },
            "service-restart" => Action::ServiceCtl { verb: Verb::Restart, name: plain(0)? },
            "service-logs" => Action::ServiceLogs { name: plain(0)? },
            "addon-list" => Action::AddonList,
            "addon-check" => Action::AddonCheck,
            "addon-install" => Action::AddonInstall { id: plain(0)? },
            "addon-remove" => Action::AddonRemove { id: plain(0)?, confirm: secret(1)? },
            "job" => Action::Job { id: args[0].parse().map_err(|_| "bad job")? },
            "log-list" => Action::LogList,
            "log-tail" => Action::LogTail { name: plain(0)? },
            "log-get" => Action::LogGet { name: plain(0)? },
            "update-status" => Action::UpdateStatus,
            "backup-status" => Action::BackupStatus,
            "reboot" => Action::Power { off: false, confirm: secret(0)? },
            "shutdown" => Action::Power { off: true, confirm: secret(0)? },
            _ => return Err("unknown action".into()),
        })
    }
}

pub struct Request {
    pub user: String,
    pub ip: String,
    pub action: Action,
}

pub fn encode(user: &str, ip: &str, action: &Action) -> Vec<u8> {
    let mut out = format!("{}\0{}\0{}", user, ip, action.name());
    for a in action.args() {
        out.push('\0');
        out.push_str(&a);
    }
    out.into_bytes()
}

pub fn decode(bytes: &[u8]) -> Result<Request, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not text")?;
    let parts: Vec<&str> = text.split('\0').collect();
    if parts.len() < 3 {
        return Err("short request".into());
    }
    let (user, ip) = (parts[0], parts[1]);
    if !moorust_users::valid_name(user) {
        return Err("bad user".into());
    }
    if ip.parse::<IpAddr>().is_err() {
        return Err("bad address".into());
    }
    let action = Action::parse(parts[2], &parts[3..])?;
    Ok(Request { user: user.into(), ip: ip.into(), action })
}

pub fn write_frame(to: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    to.write_all(&(payload.len() as u32).to_be_bytes())?;
    to.write_all(payload)?;
    to.flush()
}

pub fn read_frame(from: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut data = vec![0u8; len];
    from.read_exact(&mut data)?;
    Ok(data)
}

pub fn ok(text: impl AsRef<[u8]>) -> Vec<u8> {
    [b"K", text.as_ref()].concat()
}

pub fn err(text: &str) -> Vec<u8> {
    [b"E", text.as_bytes()].concat()
}

/// Splits an answer into success or failure with its text.
pub fn answer(frame: Vec<u8>) -> Result<Vec<u8>, String> {
    match frame.split_first() {
        Some((b'K', rest)) => Ok(rest.to_vec()),
        Some((b'E', rest)) => Err(String::from_utf8_lossy(rest).into_owned()),
        _ => Err("bad answer".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str, n: usize) -> Vec<String> {
        // Valid arguments for each action.
        let valid = match name {
            "job" => vec!["3".to_string()],
            "wifi-forget" | "wifi-add" => vec!["Kantor Wifi".to_string(), "kata-sandi-1".to_string()],
            "addon-remove" => vec!["vlc".to_string(), "kata-sandi-1".to_string()],
            "note" => vec!["keluar".to_string()],
            "reboot" | "shutdown" | "auth" => vec!["kata-sandi-1".to_string()],
            _ => vec!["sshd.log".to_string()],
        };
        valid.into_iter().cycle().take(n).collect()
    }

    #[test]
    fn every_action_in_the_table_parses_and_round_trips() {
        for (name, n) in TABLE {
            let args = sample(name, *n);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let a = Action::parse(name, &refs).unwrap_or_else(|e| panic!("{}: {}", name, e));
            assert_eq!(a.name(), *name);
            assert_eq!(a.args().len(), *n, "{}", name);
            let wire = encode("root", "127.0.0.1", &a);
            let back = decode(&wire).unwrap();
            assert_eq!(back.action, a, "{}", name);
            // Wrong argument counts never parse.
            let mut more = refs.clone();
            more.push("x");
            assert!(Action::parse(name, &more).is_err(), "{}", name);
            if *n > 0 {
                assert!(Action::parse(name, &refs[..n - 1]).is_err(), "{}", name);
            }
        }
    }

    #[test]
    fn the_table_is_the_whole_whitelist() {
        // Nothing that looks like running a command exists.
        for name in ["exec", "run", "sh", "shell", "command", "cmd", "system", "eval", "service", "service-add", "service-remove", "wifi", "desk", "moorust", "write", "write-file", "read", "read-file", "cat", "passwd", "set-password", "adduser", "mount", "kill", "", "Status", "STATUS", "status ", "log-tail;id", "../status"] {
            assert!(Action::parse(name, &[]).is_err(), "{:?}", name);
        }
        for (name, _) in TABLE {
            // The table has no arbitrary-command shaped names.
            assert!(!name.contains("exec") && !name.contains("shell") && !name.contains("run"), "{}", name);
        }
        // Distinct names, and every table entry yields an action carrying that name.
        let mut names: Vec<_> = TABLE.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TABLE.len());
    }

    #[test]
    fn names_are_plain() {
        for bad in ["", ".", "..", ".hidden", "-rf", "a/b", "../etc/passwd", "a b", "a;b", "a$(id)", "a`id`", "a|b", "a\nb", "a\tb", "é", &"a".repeat(65), "a*", "a?", "a\\b", "~"] {
            for name in ["service-start", "service-stop", "service-restart", "service-logs", "log-tail", "log-get", "addon-install"] {
                assert!(Action::parse(name, &[bad]).is_err(), "{} {:?}", name, bad);
            }
        }
        for good in ["sshd.log", "web.log", "my-service_1", "a", "0"] {
            assert!(Action::parse("log-tail", &[good]).is_ok(), "{}", good);
        }
    }

    #[test]
    fn secrets_and_networks() {
        assert!(Action::parse("wifi-add", &["Net", "short"]).is_ok());
        assert!(Action::parse("wifi-add", &["Net", "line\nbreak"]).is_err());
        assert!(Action::parse("wifi-add", &["Net", "a\0b"]).is_err());
        assert!(Action::parse("wifi-add", &["-n", "password"]).is_err());
        assert!(Action::parse("wifi-add", &["", "password"]).is_err());
        assert!(Action::parse("wifi-add", &[&"n".repeat(33), "password"]).is_err());
        assert!(Action::parse("wifi-add", &["Net", &"p".repeat(129)]).is_err());
        assert!(Action::parse("wifi-forget", &["Net", ""]).is_err());
        assert!(Action::parse("reboot", &[""]).is_err());
        assert!(Action::parse("shutdown", &["a\nb"]).is_err());
        assert!(Action::parse("auth", &[&"p".repeat(300)]).is_err());
        assert!(Action::parse("job", &["-1"]).is_err());
        assert!(Action::parse("job", &["1;id"]).is_err());
        assert!(Action::parse("job", &[""]).is_err());
    }

    #[test]
    fn the_log_line_has_no_secrets() {
        let a = Action::Power { off: false, confirm: "geheim-sandi".into() };
        assert!(!a.describe().contains("geheim"));
        let a = Action::WifiAdd { ssid: "Net".into(), password: "geheim-sandi".into() };
        assert!(!a.describe().contains("geheim"));
        let a = Action::Auth { password: "geheim-sandi".into() };
        assert!(!a.describe().contains("geheim"));
        let a = Action::AddonRemove { id: "vlc".into(), confirm: "geheim-sandi".into() };
        assert!(!a.describe().contains("geheim"));
        assert!(Action::Note { text: "a\nb\x1b[0m".into() }.describe().len() < 20);
    }

    #[test]
    fn dangerous_actions_carry_a_password() {
        for (name, n) in TABLE {
            let args = sample(name, *n);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let a = Action::parse(name, &refs).unwrap();
            let dangerous = matches!(*name, "reboot" | "shutdown" | "wifi-forget" | "addon-remove");
            assert_eq!(a.confirmation().is_some(), dangerous, "{}", name);
        }
    }

    #[test]
    fn hostile_requests() {
        assert!(decode(b"").is_err());
        assert!(decode(b"root\0127.0.0.1").is_err());
        assert!(decode(b"root\0not-an-ip\0status").is_err());
        assert!(decode(b"ro ot\0127.0.0.1\0status").is_err());
        assert!(decode(b"../x\0127.0.0.1\0status").is_err());
        assert!(decode(b"\0127.0.0.1\0status").is_err());
        assert!(decode(b"root\0127.0.0.1\0status\0extra").is_err());
        assert!(decode(b"root\0127.0.0.1\0exec\0id").is_err());
        assert!(decode(&[0xff, 0xfe, 0, 0]).is_err());
        assert!(decode(b"root\0127.0.0.1\0status").is_ok());
        assert!(decode(b"root\0::1\0status").is_ok());
        // An argument that tries to smuggle in another field changes the count: refused.
        assert!(decode(b"root\0127.0.0.1\0log-tail\0a\0b").is_err());
    }

    #[test]
    fn frames() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"hello").unwrap();
        assert_eq!(read_frame(&mut &wire[..], 100).unwrap(), b"hello");
        assert!(read_frame(&mut &wire[..], 3).is_err());
        // A length that promises more than arrives, and an enormous one.
        assert!(read_frame(&mut &[0, 0, 0, 9, 1][..], 100).is_err());
        assert!(read_frame(&mut &[0xff, 0xff, 0xff, 0xff][..], REQUEST_MAX).is_err());
        assert!(read_frame(&mut &[][..], 10).is_err());
        assert_eq!(answer(ok("x")).unwrap(), b"x");
        assert_eq!(answer(err("no")).unwrap_err(), "no");
        assert!(answer(Vec::new()).is_err());
        assert!(answer(b"Zoops".to_vec()).is_err());
    }
}
