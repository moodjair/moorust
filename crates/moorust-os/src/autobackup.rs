//! `moorust autobackup`: scheduled, encrypted backups to a stick, a folder or an SFTP server,
//! with rotation, a log and a check of every file written. What is saved is the same as
//! `moorust backup`.
//!
//! Every backup is encrypted on this machine (see `crypt`) before it goes anywhere, so the
//! WiFi passwords and SSH keys inside never leave in the clear. The passphrase is kept in
//! /etc/backup.key; whoever loses it loses the backups. Where a backup goes is a `Target`
//! (folder or stick, SFTP; WebDAV, S3 and Google Drive would be more implementations of the
//! same four calls).
//!
//! The schedule is an ordinary timer of the service manager (`autobackup`, running
//! `moorust autobackup run`), so missed runs are made up at boot like any other timer.
//! A backup is never written to the disk it protects unless that was accepted on purpose
//! (`same-disk=yes`), and then every log line says so.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::{backup, crypt};

pub const CONF: &str = "/etc/backup.conf";
const LOG: &str = "/var/log/backup.log";
/// One line: `ok|failed|same-disk`, a Unix time and a sentence. Settings shows it.
const LAST: &str = "/var/log/backup.last";
/// Present while the last run failed, for the desktop to show once.
const WARNING: &str = "/run/moorust/backup-warning";
const SERVICE: &str = "autobackup";
const FOLDER: &str = "MooRust-backups";
const PREFIX: &str = "moorust-backup-";
const SUFFIX: &str = ".tar.gz.enc";
const KEY: &str = "/etc/backup.key";
/// Home of the dedicated SFTP identity and the pinned host keys (known_hosts).
const HOME: &str = "/etc/backup.d";
/// Where an archive is made before it is sent away (already encrypted).
const STAGE: &str = "/data/.backup-stage";
const DEFAULT_KEEP: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    Off,
    Daily,
    Weekly,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// A folder, `usb` for the first stick that is plugged in, or
    /// `sftp://user@host[:port]/directory`.
    pub target: String,
    pub when: When,
    pub hour: u32,
    pub minute: u32,
    pub keep: usize,
    /// The target is on the same disk as the data and that is accepted.
    pub same_disk: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config { target: "usb".into(), when: When::Off, hour: 2, minute: 0, keep: DEFAULT_KEEP, same_disk: false }
    }
}

fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (h, m) = text.split_once(':')?;
    let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

impl Config {
    pub fn parse(text: &str) -> Config {
        let mut c = Config::default();
        for line in text.lines() {
            c.set(line).ok();
        }
        c
    }

    /// One `key=value`.
    pub fn set(&mut self, pair: &str) -> Result<(), String> {
        let (key, value) = pair.split_once('=').ok_or_else(|| format!("'{}': expected key=value", pair))?;
        let value = value.trim();
        match key.trim() {
            "target" => {
                if value != "usb" && !value.starts_with('/') && Sftp::parse(value).is_none() {
                    return Err("target is 'usb', the full path of a folder, or sftp://user@host/directory".into());
                }
                if value.contains('\n') {
                    return Err("bad target".into());
                }
                self.target = value.into();
            }
            "schedule" => {
                self.when = match value {
                    "off" => When::Off,
                    "daily" => When::Daily,
                    "weekly" => When::Weekly,
                    _ => return Err("schedule is off, daily or weekly".into()),
                }
            }
            "time" => (self.hour, self.minute) = parse_time(value).ok_or("time is HH:MM")?,
            "keep" => self.keep = value.parse().ok().filter(|k| (1..=100).contains(k)).ok_or("keep is a number from 1 to 100")?,
            "same-disk" => {
                self.same_disk = match value {
                    "yes" => true,
                    "no" => false,
                    _ => return Err("same-disk is yes or no".into()),
                }
            }
            other => return Err(format!("unknown setting '{}'", other)),
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let when = match self.when {
            When::Off => "off",
            When::Daily => "daily",
            When::Weekly => "weekly",
        };
        format!(
            "# Written by moorust autobackup set (Settings > Backup)\ntarget={}\nschedule={}\ntime={:02}:{:02}\nkeep={}\nsame-disk={}\n",
            self.target,
            when,
            self.hour,
            self.minute,
            self.keep,
            if self.same_disk { "yes" } else { "no" }
        )
    }

    /// The crontab line of the timer.
    pub fn cron(&self) -> Option<String> {
        let day = match self.when {
            When::Off => return None,
            When::Daily => "*",
            When::Weekly => "sun",
        };
        Some(format!("{} {} * * {}", self.minute, self.hour, day))
    }
}

/// Where things are. Everything below `root`, so that tests can run in a scratch folder.
pub struct Ctx {
    pub root: PathBuf,
    pub log: PathBuf,
    pub last: PathBuf,
    pub warning: PathBuf,
    pub mounts: PathBuf,
    pub key: PathBuf,
    pub stage: PathBuf,
    pub home: PathBuf,
}

impl Ctx {
    pub fn system() -> Ctx {
        Ctx {
            root: "/".into(),
            log: LOG.into(),
            last: LAST.into(),
            warning: WARNING.into(),
            mounts: "/proc/mounts".into(),
            key: KEY.into(),
            stage: if Path::new("/data").is_dir() { STAGE.into() } else { "/var/tmp/backup-stage".into() },
            home: HOME.into(),
        }
    }

    /// Places that hold what is saved: the target must not share a disk with these.
    fn sources(&self) -> Vec<PathBuf> {
        ["etc", "root", "data"].iter().map(|d| self.root.join(d)).filter(|p| p.exists()).collect()
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// `20261212-020000` (UTC, so that names sort by time whatever the zone).
fn stamp(t: i64) -> String {
    // SAFETY: gmtime_r writes only into the struct we give it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&t, &mut tm) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn hostname() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name: String = name.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if name.is_empty() { "moorust".into() } else { name }
}

fn log(ctx: &Ctx, text: &str) {
    let line = format!("{} {}\n", stamp(now()), text);
    print!("{}", line);
    if let Some(dir) = ctx.log.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&ctx.log) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn record(ctx: &Ctx, state: &str, text: &str) {
    let _ = fs::write(&ctx.last, format!("{} {} {}\n", state, now(), text));
    match state {
        "ok" => {
            let _ = fs::remove_file(&ctx.warning);
        }
        _ => {
            if let Some(dir) = ctx.warning.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(&ctx.warning, format!("{}\n", text));
        }
    }
}

/// Mount points, with the octal escapes of /proc/mounts undone.
fn mount_points(ctx: &Ctx) -> Vec<String> {
    fs::read_to_string(&ctx.mounts)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|p| p.replace("\\040", " ").replace("\\011", "\t"))
        .collect()
}

fn device(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.dev())
}

/// Does `target` live on the same filesystem as anything that is being saved?
pub fn on_same_disk(target: &Path, sources: &[PathBuf]) -> bool {
    let Some(d) = device(target) else { return false };
    sources.iter().any(|s| device(s) == Some(d))
}

// ---- The key ---------------------------------------------------------------------------

/// The passphrase, or the reason there is none. No key, no backup: nothing is ever sent
/// away unencrypted.
fn passphrase(ctx: &Ctx) -> Result<String, String> {
    let text = fs::read_to_string(&ctx.key).map_err(|_| "there is no backup key yet: make one in Settings > Backup (moorust autobackup key generate). Backups are always encrypted".to_string())?;
    let p = text.trim().to_string();
    if p.chars().count() < 8 {
        return Err(format!("the backup key in {} is too short (8 characters at least)", ctx.key.display()));
    }
    Ok(p)
}

fn write_key(ctx: &Ctx, pass: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let temp = ctx.key.with_extension("new");
    let _ = fs::remove_file(&temp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp).map_err(|e| format!("{}: {}", temp.display(), e))?;
    f.write_all(format!("{}\n", pass).as_bytes()).and_then(|()| f.sync_all()).map_err(|e| e.to_string())?;
    fs::rename(&temp, &ctx.key).map_err(|e| format!("{}: {}", ctx.key.display(), e))
}

/// `key generate|set|show`.
fn key_command(ctx: &Ctx, args: &[String]) -> Result<(), String> {
    let replace = args.iter().any(|a| a == "--replace");
    match args.first().map(String::as_str) {
        Some("show") => {
            println!("{}", passphrase(ctx)?);
            Ok(())
        }
        Some(verb @ ("generate" | "set")) => {
            if ctx.key.exists() && !replace {
                return Err("there is a backup key already. A new one cannot open the backups made with the old one: add --replace if you have it written down or do not need them".into());
            }
            let pass = if verb == "generate" {
                crypt::generate().map_err(|e| e.to_string())?
            } else {
                let mut line = String::new();
                io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
                line.trim_end_matches(['\r', '\n']).to_string()
            };
            if pass.chars().count() < 8 {
                return Err("a passphrase needs 8 characters or more (a long sentence is best)".into());
            }
            write_key(ctx, &pass)?;
            println!("{}", pass);
            eprintln!("WRITE THIS DOWN and keep it away from this computer. Without it the backups cannot be opened, by anyone, ever.");
            Ok(())
        }
        _ => Err("usage: moorust autobackup key generate|set|show [--replace]".into()),
    }
}

// ---- Targets ---------------------------------------------------------------------------

/// Where backups are kept. A new kind of place (WebDAV, S3, Google Drive) is one more
/// implementation of these calls; everything else (encryption, checking, rotation, restore)
/// is shared.
pub trait Target {
    fn describe(&self) -> String;
    /// A folder on this machine: archives are written straight into it.
    fn local_dir(&self) -> Option<PathBuf> {
        None
    }
    /// Store `local` under `name`; it appears under that name only when complete.
    fn put(&self, local: &Path, name: &str) -> Result<(), String>;
    fn list(&self) -> Result<Vec<String>, String>;
    fn fetch(&self, name: &str, to: &Path) -> Result<(), String>;
    fn remove(&self, name: &str) -> Result<(), String>;
}

pub struct Folder(pub PathBuf);

impl Target for Folder {
    fn describe(&self) -> String {
        self.0.display().to_string()
    }

    fn local_dir(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }

    fn put(&self, local: &Path, name: &str) -> Result<(), String> {
        fs::create_dir_all(&self.0).map_err(|e| format!("{}: {}", self.0.display(), e))?;
        if local.parent() != Some(self.0.as_path()) {
            let part = self.0.join(format!("{}.part", name));
            fs::copy(local, &part).and_then(|_| fs::rename(&part, self.0.join(name))).map_err(|e| format!("{}: {}", self.0.display(), e))?;
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>, String> {
        Ok(fs::read_dir(&self.0).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
    }

    fn fetch(&self, name: &str, to: &Path) -> Result<(), String> {
        fs::copy(self.0.join(name), to).map(drop).map_err(|e| format!("{}: {}", name, e))
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        fs::remove_file(self.0.join(name)).map_err(|e| format!("{}: {}", name, e))
    }
}

/// `sftp://user@host[:port]/directory`, reached with our own `sftp`, a key made for this
/// alone and the host key pinned in its own known_hosts: an unknown or changed host key is
/// refused, never accepted on the way.
#[derive(Clone, Debug, PartialEq)]
pub struct Sftp {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub dir: String,
}

fn plain(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "._-/~".contains(c))
}

impl Sftp {
    pub fn parse(text: &str) -> Option<Sftp> {
        let rest = text.strip_prefix("sftp://")?;
        let (login, dir) = rest.split_once('/')?;
        let (user, hostport) = login.split_once('@')?;
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok().filter(|p| *p > 0)?),
            None => (hostport, 22),
        };
        let dir = format!("/{}", dir.trim_end_matches('/'));
        let ok = plain(user) && plain(host) && !host.contains('/') && !user.contains('/') && plain(&dir) && !dir.contains("..");
        ok.then(|| Sftp { user: user.into(), host: host.into(), port, dir })
    }

    fn identity(home: &Path) -> PathBuf {
        home.join(".ssh/id_ed25519")
    }
}

pub struct SftpTarget {
    pub server: Sftp,
    pub home: PathBuf,
    pub stage: PathBuf,
}

impl SftpTarget {
    /// Run `commands` in one `sftp` batch session (it stops at the first that fails).
    fn batch(&self, commands: &[String], accept_new: bool) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt;
        fs::create_dir_all(&self.stage).map_err(|e| format!("{}: {}", self.stage.display(), e))?;
        let file = self.stage.join(format!("batch-{}", std::process::id()));
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&file).map_err(|e| e.to_string())?;
        f.write_all(format!("{}\n", commands.join("\n")).as_bytes()).map_err(|e| e.to_string())?;
        drop(f);
        let mut cmd = Command::new("/bin/sftp");
        cmd.arg("-b").arg(&file).arg("-P").arg(self.server.port.to_string()).arg("-i").arg(Sftp::identity(&self.home));
        cmd.arg(format!("{}@{}", self.server.user, self.server.host));
        // Its own known_hosts and key; an unknown host key is refused unless trusting was asked for.
        cmd.env("HOME", &self.home).env_remove("MOORUST_SSH_ACCEPT_NEW").stdin(Stdio::null());
        if accept_new {
            cmd.env("MOORUST_SSH_ACCEPT_NEW", "1");
        }
        let out = cmd.output();
        let _ = fs::remove_file(&file);
        let out = out.map_err(|e| format!("/bin/sftp: {}", e))?;
        let (said, err) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
        if out.status.success() {
            Ok(said)
        } else {
            let print = err.lines().find(|l| l.contains("fingerprint is")).map(|l| l.trim().to_string());
            let why = if err.contains("Unknown server key") || err.contains("authenticity of host") {
                format!("the host key of {} is not known{}", self.server.host, print.map_or(String::new(), |p| format!(": {}", p)))
            } else {
                err.lines().find(|l| l.contains("HAS CHANGED")).or_else(|| err.lines().rev().find(|l| !l.trim().is_empty())).unwrap_or("the server did not accept the session").to_string()
            };
            Err(format!("sftp to {}@{}: {}", self.server.user, self.server.host, why))
        }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{}", self.server.dir, name)
    }
}

impl Target for SftpTarget {
    fn describe(&self) -> String {
        format!("sftp://{}@{}:{}{}", self.server.user, self.server.host, self.server.port, self.server.dir)
    }

    fn put(&self, local: &Path, name: &str) -> Result<(), String> {
        // The folder may not exist yet; if it does, this fails harmlessly.
        let _ = self.batch(&[format!("mkdir {}", self.server.dir)], false);
        let local = local.to_str().filter(|p| plain(p)).ok_or("odd file name")?;
        self.batch(&[format!("put {} {}.part", local, self.path(name)), format!("rename {0}.part {0}", self.path(name))], false).map(drop)
    }

    fn list(&self) -> Result<Vec<String>, String> {
        let out = self.batch(&[format!("ls {}", self.server.dir)], false)?;
        Ok(out.lines().filter(|l| !l.starts_with("sftp>")).flat_map(|l| l.split_whitespace()).map(|n| n.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()).filter(|n| !n.is_empty()).collect())
    }

    fn fetch(&self, name: &str, to: &Path) -> Result<(), String> {
        let to = to.to_str().filter(|p| plain(p)).ok_or("odd file name")?;
        self.batch(&[format!("get {} {}", self.path(name), to)], false).map(drop)
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        self.batch(&[format!("rm {}", self.path(name))], false).map(drop)
    }
}

/// The chosen target, and whether it is on the same disk as what it protects.
pub fn open_target(ctx: &Ctx, config: &Config) -> Result<(Box<dyn Target>, bool), String> {
    if let Some(server) = Sftp::parse(&config.target) {
        // Another machine: never "the same disk".
        return Ok((Box::new(SftpTarget { server, home: ctx.home.clone(), stage: ctx.stage.clone() }), false));
    }
    let (dir, same) = resolve(ctx, config)?;
    Ok((Box::new(Folder(dir)), same))
}

/// The folder to write into (not yet made), and whether it shares the disk with the data.
pub fn resolve(ctx: &Ctx, config: &Config) -> Result<(PathBuf, bool), String> {
    let sources = ctx.sources();
    let base = if config.target == "usb" {
        let sticks: Vec<PathBuf> = mount_points(ctx).into_iter().filter(|p| p.starts_with("/media/")).map(PathBuf::from).collect();
        let found = sticks.iter().find(|p| !on_same_disk(p, &sources)).or(sticks.first());
        found.cloned().ok_or("no USB stick is plugged in")?
    } else if Sftp::parse(&config.target).is_some() {
        return Err("the target is a server, not a folder".into());
    } else {
        PathBuf::from(&config.target)
    };
    // A stick that is not there must not turn into a folder in RAM: sticks live at
    // /media/NAME and exist only while mounted.
    if base.starts_with("/media/") && !mount_points(ctx).iter().any(|m| Path::new(m) == base || base.starts_with(m)) {
        return Err(format!("{} is not plugged in", base.display()));
    }
    if !base.is_dir() {
        return Err(format!("{} does not exist", base.display()));
    }
    let same = on_same_disk(&base, &sources);
    Ok((base.join(FOLDER), same))
}

#[derive(Debug)]
pub struct Made {
    pub name: String,
    pub where_to: String,
    pub files: u64,
    pub bytes: u64,
    pub same_disk: bool,
    pub removed: usize,
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

fn sidecar(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".sha256");
    PathBuf::from(name)
}

/// Read a backup through, decrypting it, after comparing the checksum written beside it.
pub fn verify(file: &Path, pass: &str) -> Result<(), String> {
    let fail = |e: io::Error| format!("{}: {}", file.display(), e);
    if let Ok(text) = fs::read_to_string(sidecar(file)) {
        let sum = sha256_file(file).map_err(fail)?;
        if text.split_whitespace().next() != Some(sum.as_str()) {
            return Err(format!("{}: the checksum does not match: the file is damaged or was changed", file.display()));
        }
    }
    let reader = crypt::Decrypt::new(io::BufReader::new(fs::File::open(file).map_err(fail)?), pass).map_err(fail)?;
    backup::check_backup(reader).map_err(fail)
}

/// The backups among some names, newest first.
pub fn backup_names(names: Vec<String>) -> Vec<String> {
    let mut found: Vec<String> = names.into_iter().filter(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX)).collect();
    found.sort();
    found.reverse();
    found
}

/// Backups in a folder, newest first.
#[cfg(test)]
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let names = Folder(dir.to_path_buf()).list().unwrap_or_default();
    backup_names(names).into_iter().map(|n| dir.join(n)).collect()
}

/// Only this computer's own, so that a shared place keeps every machine's backups.
fn rotate(target: &dyn Target, host: &str, keep: usize) -> usize {
    let ending = format!("-{}{}", host, SUFFIX);
    let names = backup_names(target.list().unwrap_or_default());
    let mut removed = 0;
    for old in names.iter().filter(|n| n.ends_with(&ending)).skip(keep) {
        if target.remove(old).is_ok() {
            removed += 1;
        }
        let _ = target.remove(&format!("{}.sha256", old));
    }
    removed
}

/// Make one backup now: encrypted as it is written, read back and checked, and only then
/// sent away and the oldest removed.
pub fn make(ctx: &Ctx, config: &Config) -> Result<Made, String> {
    let pass = passphrase(ctx)?;
    let (target, same_disk) = open_target(ctx, config)?;
    if same_disk && !config.same_disk {
        return Err(format!(
            "{} is on the same disk as the data it protects, so it would be lost with it. Choose a USB stick, another disk or a server, or accept this in Settings > Backup",
            target.describe()
        ));
    }
    let host = hostname();
    let name = format!("{}{}-{}{}", PREFIX, stamp(now()), host, SUFFIX);
    let work = target.local_dir().unwrap_or_else(|| ctx.stage.clone());
    fs::create_dir_all(&work).map_err(|e| format!("{}: {}", work.display(), e))?;
    let file = work.join(&name);
    let cleanup = |remote: bool| {
        let _ = fs::remove_file(file.with_extension("part"));
        if remote {
            let _ = fs::remove_file(&file);
            let _ = fs::remove_file(sidecar(&file));
        }
    };
    let remote = target.local_dir().is_none();
    let files = backup::write_encrypted(&ctx.root, &file, &pass).map_err(|e| {
        cleanup(false);
        format!("{}: {}", file.display(), e)
    })?;
    // Written, and now read again as a restore would.
    let checked = (|| -> Result<u64, String> {
        let sum = sha256_file(&file).map_err(|e| e.to_string())?;
        fs::write(sidecar(&file), format!("{}  {}\n", sum, name)).map_err(|e| e.to_string())?;
        verify(&file, &pass)?;
        Ok(fs::metadata(&file).map_err(|e| e.to_string())?.len())
    })();
    let bytes = match checked {
        Ok(b) => b,
        Err(e) => {
            let _ = fs::remove_file(&file);
            let _ = fs::remove_file(sidecar(&file));
            return Err(format!("the backup written to {} did not read back correctly (removed): {}", target.describe(), e));
        }
    };
    if remote {
        let sent = (|| -> Result<(), String> {
            target.put(&file, &name)?;
            target.put(&sidecar(&file), &format!("{}.sha256", name))?;
            // What arrived must be what was sent.
            let back = work.join(format!("{}.check", name));
            target.fetch(&name, &back)?;
            let same = sha256_file(&back).ok() == sha256_file(&file).ok();
            let _ = fs::remove_file(&back);
            if same { Ok(()) } else { Err("what the server holds is not what was sent".into()) }
        })();
        cleanup(true);
        if let Err(e) = sent {
            let _ = target.remove(&name);
            return Err(e);
        }
    }
    let removed = rotate(&*target, &host, config.keep);
    Ok(Made { name, where_to: target.describe(), files, bytes, same_disk, removed })
}

/// `moorust autobackup run`: what the timer calls. Logs, and leaves the result for Settings.
pub fn run_now(ctx: &Ctx, config: &Config) -> Result<Made, String> {
    log(ctx, &format!("backup started (target {})", config.target));
    match make(ctx, config) {
        Ok(m) => {
            let note = if m.same_disk { " WARNING: this is the same disk as the data; it does not protect against a disk failure." } else { "" };
            let text = format!("{} saved in {} ({} files, {} KiB, encrypted and checked), {} old removed.{}", m.name, m.where_to, m.files, m.bytes / 1024, m.removed, note);
            log(ctx, &text);
            record(ctx, if m.same_disk { "same-disk" } else { "ok" }, &text);
            if m.same_disk {
                // Accepted on purpose, but still not forgotten.
                let _ = fs::create_dir_all(ctx.warning.parent().unwrap_or(Path::new("/")));
                let _ = fs::write(&ctx.warning, "The backup is on the same disk as the data: it does not protect against a disk failure\n");
            }
            Ok(m)
        }
        Err(e) => {
            log(ctx, &format!("FAILED: {}", e));
            record(ctx, "failed", &format!("Backup failed: {}", e));
            Err(e)
        }
    }
}

/// The backup to restore as a local file (fetched into the staging folder when remote),
/// and whether that file is a copy to delete afterwards.
fn choose(ctx: &Ctx, config: &Config, given: Option<&String>) -> Result<(PathBuf, bool), String> {
    if let Some(f) = given.filter(|f| !f.starts_with("--")) {
        return Ok((PathBuf::from(f), false));
    }
    let (target, _) = open_target(ctx, config)?;
    let newest = backup_names(target.list()?).into_iter().next().ok_or_else(|| format!("no backups in {}", target.describe()))?;
    if let Some(dir) = target.local_dir() {
        return Ok((dir.join(newest), false));
    }
    fs::create_dir_all(&ctx.stage).map_err(|e| e.to_string())?;
    let local = ctx.stage.join(&newest);
    target.fetch(&newest, &local)?;
    let _ = target.fetch(&format!("{}.sha256", newest), &sidecar(&local));
    Ok((local, true))
}

fn load(ctx: &Ctx) -> Config {
    Config::parse(&fs::read_to_string(ctx.root.join(CONF.trim_start_matches('/'))).unwrap_or_default())
}

/// The key to open a backup with: `--passphrase-stdin` (a new machine has no key file yet),
/// else this machine's.
fn opening_key(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    if args.iter().any(|a| a == "--passphrase-stdin") {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    passphrase(ctx)
}

/// Write the settings and make the timer match them.
fn apply(ctx: &Ctx, config: &Config) -> Result<(), String> {
    fs::write(CONF, config.render()).map_err(|e| format!("{}: {}", CONF, e))?;
    let tool = |args: &[&str]| Command::new("/bin/service").args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let _ = tool(&["remove", SERVICE]);
    if let Some(cron) = config.cron() {
        let exe = std::env::current_exe().ok().and_then(|p| p.to_str().map(String::from)).unwrap_or_else(|| "/bin/moorust".into());
        if !tool(&["add", SERVICE, "--cron", &cron, "--", &exe, "autobackup", "run"]) {
            return Err("saved, but the timer could not be made (is svcd running?)".into());
        }
    }
    if Sftp::parse(&config.target).is_some() {
        ensure_identity(ctx)?;
    }
    Ok(())
}

/// The key this machine uses to log in to the backup server (only for that).
fn ensure_identity(ctx: &Ctx) -> Result<(), String> {
    let key = Sftp::identity(&ctx.home);
    if key.exists() {
        return Ok(());
    }
    let ok = Command::new("/bin/ssh-keygen").arg(&key).stdout(Stdio::null()).stdin(Stdio::null()).status().is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err("could not make the SSH key for the backup server".into()) }
}

fn sftp_target(ctx: &Ctx, config: &Config) -> Result<SftpTarget, String> {
    let server = Sftp::parse(&config.target).ok_or("the target is not an sftp:// address")?;
    Ok(SftpTarget { server, home: ctx.home.clone(), stage: ctx.stage.clone() })
}

/// `sftp-key`: what the owner adds to the server's authorized_keys.
fn sftp_key(ctx: &Ctx) -> Result<(), String> {
    ensure_identity(ctx)?;
    let public = fs::read_to_string(format!("{}.pub", Sftp::identity(&ctx.home).display())).map_err(|e| e.to_string())?;
    println!("{}", public.trim());
    Ok(())
}

/// `sftp-trust [--yes]`: show the server's host key fingerprint, and with --yes pin it.
/// From then on a different key (a changed server, or someone in between) is refused.
fn sftp_trust(ctx: &Ctx, config: &Config, args: &[String]) -> Result<(), String> {
    let t = sftp_target(ctx, config)?;
    ensure_identity(ctx)?;
    let probe = || t.batch(&[format!("ls {}", t.server.dir)], false);
    match probe() {
        Ok(_) => {
            println!("the host key of {} is already pinned", t.server.host);
            return Ok(());
        }
        Err(e) if !e.contains("not known") => return Err(e),
        Err(e) => {
            if !args.iter().any(|a| a == "--yes") {
                // One line, for Settings: the fingerprint to compare with the server's own.
                return Err(format!("{}; not trusted yet (compare with ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub on the server, then sftp-trust --yes)", e));
            }
        }
    }
    // Pinned once, on request; the listing may fail for lack of the key being installed yet.
    let _ = t.batch(&[format!("ls {}", t.server.dir)], true);
    println!("the host key of {} is now pinned", t.server.host);
    Ok(())
}

fn status(ctx: &Ctx) -> Result<(), String> {
    let config = load(ctx);
    println!("target   : {}", config.target);
    println!("schedule : {}", config.cron().map_or("off".to_string(), |c| format!("{} (cron {})", if config.when == When::Daily { "daily" } else { "weekly" }, c)));
    println!("keep     : {}", config.keep);
    println!("key      : {}", if ctx.key.exists() { "set (encrypted; keep a copy of it elsewhere, lost key = lost backups)" } else { "NONE: make one before backing up" });
    match open_target(ctx, &config) {
        Ok((target, same)) => {
            println!("folder   : {}{}", target.describe(), if same { "  (SAME DISK as the data)" } else { "" });
            if same && !config.same_disk {
                println!("           backups are refused until same-disk=yes");
            }
            match target.list() {
                Ok(names) => println!("stored   : {}", backup_names(names).len()),
                Err(e) => println!("stored   : unknown ({})", e),
            }
        }
        Err(e) => {
            println!("folder   : {}", e);
            println!("stored   : ?");
        }
    }
    match fs::read_to_string(&ctx.last) {
        Ok(l) => {
            let mut p = l.trim().splitn(3, ' ');
            let (state, t, text) = (p.next().unwrap_or(""), p.next().and_then(|t| t.parse().ok()).unwrap_or(0), p.next().unwrap_or(""));
            println!("last     : {} {} {}", state, stamp(t), text);
        }
        Err(_) => println!("last     : never"),
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<(), String> {
    let ctx = Ctx::system();
    let config = load(&ctx);
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("status") | None => status(&ctx),
        Some("run") => run_now(&ctx, &config).map(drop),
        Some("list") => {
            let (target, _) = open_target(&ctx, &config)?;
            for n in backup_names(target.list()?) {
                println!("{}", n);
            }
            Ok(())
        }
        Some("key") => key_command(&ctx, rest),
        Some("sftp-key") => sftp_key(&ctx),
        Some("sftp-trust") => sftp_trust(&ctx, &config, rest),
        Some("verify") => {
            let pass = opening_key(&ctx, rest)?;
            let (file, copy) = choose(&ctx, &config, rest.first())?;
            let r = verify(&file, &pass);
            if copy {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(sidecar(&file));
            }
            r?;
            println!("moorust: {} is complete and readable with this key", file.display());
            Ok(())
        }
        Some("restore") => {
            let pass = opening_key(&ctx, rest)?;
            let (file, copy) = choose(&ctx, &config, rest.first())?;
            // Checksum and a full read first; read_encrypted reads it again before touching anything.
            let result = verify(&file, &pass).and_then(|()| backup::read_encrypted(&ctx.root, &file, &pass).map_err(|e| format!("{}: {}", file.display(), e)));
            if copy {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(sidecar(&file));
            }
            let count = result?;
            log(&ctx, &format!("restored {} files from {}", count, file.display()));
            println!("moorust: {} files restored from {}; restart to apply the settings", count, file.display());
            Ok(())
        }
        Some("set") => {
            let mut c = config;
            for pair in rest {
                c.set(pair)?;
            }
            apply(&ctx, &c)?;
            println!("moorust: backup settings saved");
            status(&ctx)
        }
        _ => Err("usage: moorust autobackup status|run|list|key|verify [FILE]|restore [FILE] [--passphrase-stdin]|set target=usb|/PATH|sftp://user@host/dir schedule=off|daily|weekly time=HH:MM keep=N same-disk=yes|no\n       moorust autobackup key generate|set|show [--replace]   sftp-key   sftp-trust [--yes]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("autobackup-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn ctx(base: &Path) -> Ctx {
        let root = base.join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("data/home/budi")).unwrap();
        fs::create_dir_all(root.join("data/chromium-profile/budi")).unwrap();
        fs::create_dir_all(root.join("data/chromium/lib")).unwrap();
        fs::write(root.join("etc/passwd"), "budi").unwrap();
        fs::write(root.join("etc/wifi.conf"), "network\n  ssid Rumah\n  type wpa3\n  password hunter2-rahasia\n").unwrap();
        fs::write(root.join("data/home/budi/a.txt"), "isi").unwrap();
        fs::write(root.join("data/chromium-profile/budi/Cookies"), "kue").unwrap();
        fs::write(root.join("data/chromium/lib/big.so"), "program").unwrap();
        let ctx = Ctx {
            root,
            log: base.join("backup.log"),
            last: base.join("backup.last"),
            warning: base.join("warn"),
            mounts: base.join("mounts"),
            key: base.join("backup.key"),
            stage: base.join("stage"),
            home: base.join("home"),
        };
        write_key(&ctx, "kunci-uji-12345").unwrap();
        ctx
    }

    #[test]
    fn settings_roundtrip() {
        let mut c = Config::default();
        for p in ["target=/media/STICK", "schedule=weekly", "time=03:30", "keep=3", "same-disk=yes"] {
            c.set(p).unwrap();
        }
        assert_eq!(Config::parse(&c.render()), c);
        c.set("target=sftp://budi@nas.local:2222/backups/moorust").unwrap();
        assert_eq!(Config::parse(&c.render()), c);
        assert_eq!(c.cron().unwrap(), "30 3 * * sun");
        c.set("schedule=off").unwrap();
        assert!(c.cron().is_none());
        for bad in ["target=relative", "target=sftp://nohost", "target=sftp://u@h/../x", "target=sftp://u@h:x/d", "schedule=hourly", "time=25:00", "keep=0", "same-disk=maybe", "nothing=1", "noequals"] {
            assert!(c.set(bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn sftp_addresses() {
        let s = Sftp::parse("sftp://budi@nas.local/backups/").unwrap();
        assert_eq!((s.user.as_str(), s.host.as_str(), s.port, s.dir.as_str()), ("budi", "nas.local", 22, "/backups"));
        assert_eq!(Sftp::parse("sftp://a@b:2200/x/y").unwrap().port, 2200);
        for bad in ["sftp://a@b", "sftp://b/x", "sftp://a@b/x y", "sftp://a@b/;rm", "ftp://a@b/x"] {
            assert!(Sftp::parse(bad).is_none(), "{}", bad);
        }
    }

    #[test]
    fn no_key_no_backup() {
        let base = scratch("nokey");
        let ctx = ctx(&base);
        fs::remove_file(&ctx.key).unwrap();
        let target = base.join("folder");
        fs::create_dir_all(&target).unwrap();
        let config = Config { target: target.to_str().unwrap().into(), same_disk: true, ..Config::default() };
        let e = make(&ctx, &config).unwrap_err();
        assert!(e.contains("no backup key"), "{}", e);
        assert!(!target.join(FOLDER).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn same_disk_is_refused_unless_accepted() {
        let base = scratch("same");
        let ctx = ctx(&base);
        let target = base.join("folder");
        fs::create_dir_all(&target).unwrap();
        let mut config = Config { target: target.to_str().unwrap().into(), ..Config::default() };
        let e = run_now(&ctx, &config).unwrap_err();
        assert!(e.contains("same disk"), "{}", e);
        assert!(!target.join(FOLDER).exists());
        assert!(fs::read_to_string(&ctx.last).unwrap().starts_with("failed"));
        assert!(ctx.warning.exists());
        config.same_disk = true;
        let made = run_now(&ctx, &config).unwrap();
        assert!(made.same_disk);
        assert!(fs::read_to_string(&ctx.log).unwrap().contains("same disk as the data"));
        assert!(fs::read_to_string(&ctx.last).unwrap().starts_with("same-disk"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn another_disk_needs_no_acceptance() {
        // /dev/shm is another filesystem than the temporary folder on most machines.
        let shm = Path::new("/dev/shm");
        let base = scratch("other");
        if !shm.is_dir() || device(shm) == device(&base) {
            return;
        }
        let ctx = ctx(&base);
        let target = shm.join(format!("autobackup-target-{}", std::process::id()));
        fs::create_dir_all(&target).unwrap();
        let config = Config { target: target.to_str().unwrap().into(), ..Config::default() };
        let made = make(&ctx, &config);
        let _ = fs::remove_dir_all(&target);
        assert!(!made.unwrap().same_disk);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rotation_keeps_the_newest_and_only_this_host() {
        let base = scratch("rotate");
        let dir = base.join("out");
        fs::create_dir_all(&dir).unwrap();
        let host = "pc";
        for d in 1..=5 {
            let f = dir.join(format!("{}2026010{}-000000-{}{}", PREFIX, d, host, SUFFIX));
            fs::write(&f, "x").unwrap();
            fs::write(sidecar(&f), "x").unwrap();
        }
        let other = dir.join(format!("{}20250101-000000-other{}", PREFIX, SUFFIX));
        fs::write(&other, "x").unwrap();
        fs::write(dir.join("notes.txt"), "x").unwrap();
        assert_eq!(rotate(&Folder(dir.clone()), host, 2), 3);
        let names: Vec<String> = list(&dir).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["moorust-backup-20260105-000000-pc.tar.gz.enc", "moorust-backup-20260104-000000-pc.tar.gz.enc", "moorust-backup-20250101-000000-other.tar.gz.enc"]);
        assert!(dir.join("notes.txt").exists());
        assert!(!sidecar(&dir.join("moorust-backup-20260101-000000-pc.tar.gz.enc")).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn encrypted_profiles_not_programs_and_restore_checked() {
        let base = scratch("restore");
        let ctx = ctx(&base);
        let target = base.join("stick");
        fs::create_dir_all(&target).unwrap();
        let config = Config { target: target.to_str().unwrap().into(), same_disk: true, keep: 2, ..Config::default() };
        let made = make(&ctx, &config).unwrap();
        let file = target.join(FOLDER).join(&made.name);
        assert!(sidecar(&file).exists());
        // The WiFi password and the ssh keys are inside, so nothing of it may be readable.
        let raw = fs::read(&file).unwrap();
        assert!(!raw.windows(7).any(|w| w == b"hunter2") && !raw.windows(5).any(|w| w == b"Rumah"));
        verify(&file, "kunci-uji-12345").unwrap();
        assert!(verify(&file, "salah-sekali").is_err());
        let empty = base.join("new");
        fs::create_dir_all(&empty).unwrap();
        // A wrong key restores nothing.
        assert!(backup::read_encrypted(&empty, &file, "salah-sekali").is_err());
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
        backup::read_encrypted(&empty, &file, "kunci-uji-12345").unwrap();
        assert_eq!(fs::read_to_string(empty.join("data/home/budi/a.txt")).unwrap(), "isi");
        assert_eq!(fs::read_to_string(empty.join("data/chromium-profile/budi/Cookies")).unwrap(), "kue");
        assert!(fs::read_to_string(empty.join("etc/wifi.conf")).unwrap().contains("hunter2"));
        assert!(!empty.join("data/chromium").exists());
        // A flipped byte is found by the checksum before anything is restored.
        let mut bytes = raw;
        let at = bytes.len() / 2;
        bytes[at] ^= 0xff;
        fs::write(&file, bytes).unwrap();
        assert!(verify(&file, "kunci-uji-12345").unwrap_err().contains("checksum"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_stick_that_is_not_plugged_in_is_not_a_folder() {
        let base = scratch("stick");
        let ctx = ctx(&base);
        fs::write(&ctx.mounts, "/dev/sdb1 /media/WITH\\040SPACE vfat rw 0 0\n").unwrap();
        let config = Config { target: "/media/GONE".into(), ..Config::default() };
        assert!(resolve(&ctx, &config).unwrap_err().contains("not plugged in"));
        let usb = Config { target: "usb".into(), ..Config::default() };
        assert!(resolve(&ctx, &usb).is_err());
        fs::write(&ctx.mounts, "").unwrap();
        assert!(resolve(&ctx, &usb).unwrap_err().contains("no USB stick"));
        assert!(!Path::new("/media/GONE").exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A target that is a plain map, to show that nothing else depends on the kind of place.
    struct Memory(std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>);

    impl Target for Memory {
        fn describe(&self) -> String {
            "memory".into()
        }
        fn put(&self, local: &Path, name: &str) -> Result<(), String> {
            self.0.borrow_mut().insert(name.into(), fs::read(local).map_err(|e| e.to_string())?);
            Ok(())
        }
        fn list(&self) -> Result<Vec<String>, String> {
            Ok(self.0.borrow().keys().cloned().collect())
        }
        fn fetch(&self, name: &str, to: &Path) -> Result<(), String> {
            fs::write(to, self.0.borrow().get(name).ok_or("missing")?).map_err(|e| e.to_string())
        }
        fn remove(&self, name: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(name).map(drop).ok_or_else(|| "missing".into())
        }
    }

    #[test]
    fn rotation_works_on_any_target() {
        let t = Memory(Default::default());
        for d in 1..=4 {
            let name = format!("{}2026010{}-000000-pc{}", PREFIX, d, SUFFIX);
            t.0.borrow_mut().insert(format!("{}.sha256", name), vec![]);
            t.0.borrow_mut().insert(name, vec![]);
        }
        assert_eq!(rotate(&t, "pc", 1), 3);
        assert_eq!(t.0.borrow().len(), 2);
    }

    #[test]
    fn keys_are_made_once() {
        let base = scratch("key");
        let ctx = ctx(&base);
        // Replacing needs --replace; showing works; a short passphrase is refused.
        assert!(key_command(&ctx, &["generate".into()]).unwrap_err().contains("--replace"));
        assert_eq!(passphrase(&ctx).unwrap(), "kunci-uji-12345");
        fs::write(&ctx.key, "pendek\n").unwrap();
        assert!(passphrase(&ctx).unwrap_err().contains("too short"));
        fs::remove_file(&ctx.key).unwrap();
        key_command(&ctx, &["generate".into()]).unwrap();
        assert_eq!(passphrase(&ctx).unwrap().len(), 24);
        assert_eq!(fs::metadata(&ctx.key).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_dir_all(&base);
    }
}
