//! Service definitions in /etc/services and the `service` command.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::thread;
use std::time::{Duration, Instant};

pub const CONF_DIR: &str = "/etc/services";
pub const RUN_DIR: &str = "/run/services";
pub const LOG_DIR: &str = "/var/log";

const USAGE: &str = "usage:
  service add NAME [--restart always|on-failure|never] [--dir DIR] [--env K=V]... -- COMMAND...
  service list | status NAME
  service start | stop | restart | enable | disable | remove NAME
  service logs [-f] [-n LINES] NAME";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Service {
    pub command: String,
    pub directory: Option<String>,
    pub env: Vec<(String, String)>,
    pub restart: Restart,
}

/// Names become file names, so keep them plain.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

impl Service {
    pub fn parse(text: &str) -> Result<Service, String> {
        let mut s = Service {
            command: String::new(),
            directory: None,
            env: Vec::new(),
            restart: Restart::Always,
        };
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let value = value.trim();
            match key {
                "command" => s.command = value.to_string(),
                "directory" => s.directory = Some(value.to_string()),
                "env" => {
                    let (k, v) = value
                        .split_once('=')
                        .ok_or_else(|| format!("env needs K=V: '{}'", value))?;
                    s.env.push((k.to_string(), v.to_string()));
                }
                "restart" => s.restart = restart_policy(value)?,
                _ => return Err(format!("unknown setting '{}'", key)),
            }
        }
        if s.command.is_empty() {
            return Err("no command".into());
        }
        Ok(s)
    }

    pub fn render(&self) -> String {
        let mut out = format!("command {}\n", self.command);
        if let Some(d) = &self.directory {
            out.push_str(&format!("directory {}\n", d));
        }
        for (k, v) in &self.env {
            out.push_str(&format!("env {}={}\n", k, v));
        }
        out.push_str(match self.restart {
            Restart::Always => "restart always\n",
            Restart::OnFailure => "restart on-failure\n",
            Restart::Never => "restart never\n",
        });
        out
    }
}

fn restart_policy(value: &str) -> Result<Restart, String> {
    match value {
        "always" => Ok(Restart::Always),
        "on-failure" => Ok(Restart::OnFailure),
        "never" => Ok(Restart::Never),
        _ => Err(format!("unknown restart policy '{}'", value)),
    }
}

pub fn conf_path(name: &str) -> String {
    format!("{}/{}.conf", CONF_DIR, name)
}

fn disabled_path(name: &str) -> String {
    format!("{}/{}.disabled", CONF_DIR, name)
}

pub fn run_path(name: &str, what: &str) -> String {
    format!("{}/{}.{}", RUN_DIR, name, what)
}

pub fn names() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(CONF_DIR)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            file.strip_suffix(".conf").map(str::to_string)
        })
        .filter(|n| valid_name(n))
        .collect();
    v.sort();
    v
}

/// Should the service be running? `start`/`stop` override the boot setting until reboot.
pub fn wanted(name: &str) -> bool {
    match fs::read_to_string(run_path(name, "want")).as_deref() {
        Ok("up") => true,
        Ok("down") => false,
        _ => fs::metadata(disabled_path(name)).is_err(),
    }
}

fn status_of(name: &str) -> String {
    fs::read_to_string(run_path(name, "status"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "stopped".into())
}

fn existing(name: Option<&String>) -> Result<&str, String> {
    let name = name.ok_or(USAGE)?;
    if !valid_name(name) || fs::metadata(conf_path(name)).is_err() {
        return Err(format!("no service named '{}'", name));
    }
    Ok(name)
}

fn want(name: &str, state: &str) -> Result<(), String> {
    fs::create_dir_all(RUN_DIR).map_err(|e| e.to_string())?;
    fs::write(run_path(name, "want"), state).map_err(|e| e.to_string())
}

/// Wait for the supervisor to reach a state, then report it.
fn settle(name: &str, running: bool) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        thread::sleep(Duration::from_millis(100));
        if status_of(name).starts_with("running") == running {
            break;
        }
    }
    println!("{}: {}", name, status_of(name));
    Ok(())
}

fn add(args: &[String]) -> Result<(), String> {
    let name = args.first().ok_or(USAGE)?;
    if !valid_name(name) {
        return Err(format!("invalid service name '{}'", name));
    }
    if fs::metadata(conf_path(name)).is_ok() {
        return Err(format!("'{}' already exists (service remove {})", name, name));
    }
    let mut s = Service {
        command: String::new(),
        directory: None,
        env: Vec::new(),
        restart: Restart::Always,
    };
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                s.command = quote(&it.by_ref().cloned().collect::<Vec<_>>());
                break;
            }
            "--restart" => s.restart = restart_policy(it.next().ok_or(USAGE)?)?,
            "--dir" => s.directory = Some(it.next().ok_or(USAGE)?.clone()),
            "--env" => {
                let (k, v) = it.next().and_then(|v| v.split_once('=')).ok_or(USAGE)?;
                s.env.push((k.into(), v.into()));
            }
            _ => return Err(USAGE.into()),
        }
    }
    if s.command.is_empty() || s.command.contains('\n') {
        return Err(USAGE.into());
    }
    fs::create_dir_all(CONF_DIR).map_err(|e| e.to_string())?;
    fs::write(conf_path(name), s.render()).map_err(|e| e.to_string())?;
    settle(name, true)
}

/// Turn argv back into one shell line. A single argument is taken as a shell line already.
fn quote(words: &[String]) -> String {
    if words.len() == 1 {
        return words[0].clone();
    }
    words
        .iter()
        .map(|w| {
            let plain = !w.is_empty()
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_./:=,+-@%".contains(c));
            if plain {
                w.clone()
            } else {
                format!("'{}'", w.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn logs(args: &[String]) -> Result<(), String> {
    let (mut follow, mut count, mut name) = (false, 50usize, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-f" => follow = true,
            "-n" => count = it.next().and_then(|n| n.parse().ok()).ok_or(USAGE)?,
            _ => name = Some(a),
        }
    }
    let name = name.filter(|n| valid_name(n)).ok_or(USAGE)?;
    let path = format!("{}/{}.log", LOG_DIR, name);
    let mut file = fs::File::open(&path).map_err(|e| format!("{}: {}", path, e))?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = io::stdout();
    for line in &lines[lines.len().saturating_sub(count)..] {
        writeln!(out, "{}", line).map_err(|e| e.to_string())?;
    }
    while follow {
        let mut more = Vec::new();
        file.read_to_end(&mut more).map_err(|e| e.to_string())?;
        out.write_all(&more).and_then(|()| out.flush()).map_err(|e| e.to_string())?;
        thread::sleep(Duration::from_millis(300));
        // Rotated away: start on the new file.
        if fs::metadata(&path).is_ok_and(|m| {
            m.len() < file.stream_position().unwrap_or(0)
        }) {
            file = fs::File::open(&path).map_err(|e| e.to_string())?;
            let _ = file.seek(SeekFrom::Start(0));
        }
    }
    Ok(())
}

pub fn command(args: &[String]) -> Result<(), String> {
    let verb = args.first().map(String::as_str).unwrap_or("list");
    let rest = args.get(1..).unwrap_or(&[]);
    match verb {
        "add" => add(rest),
        "logs" => logs(rest),
        "list" => {
            println!("{:<20} {:<9} STATE", "NAME", "AT BOOT");
            for n in names() {
                let boot = if fs::metadata(disabled_path(&n)).is_ok() {
                    "disabled"
                } else {
                    "enabled"
                };
                println!("{:<20} {:<9} {}", n, boot, status_of(&n));
            }
            Ok(())
        }
        "status" => {
            let n = existing(rest.first())?;
            let conf = fs::read_to_string(conf_path(n)).map_err(|e| e.to_string())?;
            println!("{}: {}\n{}", n, status_of(n), conf.trim_end());
            Ok(())
        }
        "start" => {
            let n = existing(rest.first())?;
            want(n, "up")?;
            settle(n, true)
        }
        "stop" => {
            let n = existing(rest.first())?;
            want(n, "down")?;
            settle(n, false)
        }
        "restart" => {
            let n = existing(rest.first())?;
            want(n, "up")?;
            let _ = fs::remove_file(run_path(n, "status"));
            fs::write(run_path(n, "restart"), "").map_err(|e| e.to_string())?;
            settle(n, true)
        }
        "enable" => {
            let n = existing(rest.first())?;
            let _ = fs::remove_file(disabled_path(n));
            let _ = fs::remove_file(run_path(n, "want"));
            settle(n, true)
        }
        "disable" => {
            let n = existing(rest.first())?;
            fs::write(disabled_path(n), "").map_err(|e| e.to_string())?;
            let _ = fs::remove_file(run_path(n, "want"));
            settle(n, false)
        }
        "remove" => {
            let n = existing(rest.first())?;
            fs::remove_file(conf_path(n)).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(disabled_path(n));
            let _ = fs::remove_file(run_path(n, "want"));
            println!("{}: removed", n);
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip() {
        let s = Service::parse("# x\ncommand /bin/a -v\nenv A=b=c\nrestart on-failure\n").unwrap();
        assert_eq!(s.env, [("A".to_string(), "b=c".to_string())]);
        assert_eq!(Service::parse(&s.render()).unwrap(), s);
        assert!(Service::parse("restart always\n").is_err());
        assert!(Service::parse("command x\nbogus 1\n").is_err());
    }

    #[test]
    fn names_and_quoting() {
        assert!(valid_name("web-1.2_x"));
        for bad in ["", ".x", "-x", "a/b", "a b"] {
            assert!(!valid_name(bad), "{:?}", bad);
        }
        assert_eq!(quote(&["a b".into()]), "a b");
        let words: Vec<String> = ["echo", "a b", "it's"].map(String::from).into();
        assert_eq!(quote(&words), "echo 'a b' 'it'\\''s'");
    }
}
