//! `moorust autobackup`: scheduled backups to a stick or a folder, with rotation, a log and
//! a check of every file written. What is saved is the same as `moorust backup`.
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

use crate::backup;

pub const CONF: &str = "/etc/backup.conf";
const LOG: &str = "/var/log/backup.log";
/// One line: `ok|failed|same-disk`, a Unix time and a sentence. Settings shows it.
const LAST: &str = "/var/log/backup.last";
/// Present while the last run failed, for the desktop to show once.
const WARNING: &str = "/run/moorust/backup-warning";
const SERVICE: &str = "autobackup";
const FOLDER: &str = "MooRust-backups";
const PREFIX: &str = "moorust-backup-";
const SUFFIX: &str = ".tar.gz";
const DEFAULT_KEEP: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    Off,
    Daily,
    Weekly,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// A folder, or `usb` for the first stick that is plugged in.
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
                if value != "usb" && !value.starts_with('/') {
                    return Err("target is 'usb' or the full path of a folder".into());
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
}

impl Ctx {
    pub fn system() -> Ctx {
        Ctx { root: "/".into(), log: LOG.into(), last: LAST.into(), warning: WARNING.into(), mounts: "/proc/mounts".into() }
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

/// The folder to write into (not yet made), and whether it shares the disk with the data.
pub fn resolve(ctx: &Ctx, config: &Config) -> Result<(PathBuf, bool), String> {
    let sources = ctx.sources();
    let base = if config.target == "usb" {
        let sticks: Vec<PathBuf> = mount_points(ctx).into_iter().filter(|p| p.starts_with("/media/")).map(PathBuf::from).collect();
        let found = sticks.iter().find(|p| !on_same_disk(p, &sources)).or(sticks.first());
        found.cloned().ok_or("no USB stick is plugged in")?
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
    pub file: PathBuf,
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

/// Read a backup through and compare it with the checksum written beside it.
pub fn verify(file: &Path) -> Result<(), String> {
    let fail = |e: io::Error| format!("{}: {}", file.display(), e);
    if let Ok(text) = fs::read_to_string(sidecar(file)) {
        let sum = sha256_file(file).map_err(fail)?;
        if text.split_whitespace().next() != Some(sum.as_str()) {
            return Err(format!("{}: the checksum does not match: the file is damaged or was changed", file.display()));
        }
    }
    backup::check_backup(fs::File::open(file).map_err(fail)?).map_err(fail)
}

/// Backups in a folder, newest first.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX)))
        .collect();
    found.sort();
    found.reverse();
    found
}

/// Only this computer's own, so that a shared stick keeps every machine's backups.
fn rotate(dir: &Path, host: &str, keep: usize) -> usize {
    let ending = format!("-{}{}", host, SUFFIX);
    let mine: Vec<PathBuf> = list(dir).into_iter().filter(|p| p.to_string_lossy().ends_with(&ending)).collect();
    let mut removed = 0;
    for old in mine.iter().skip(keep) {
        if fs::remove_file(old).is_ok() {
            removed += 1;
        }
        let _ = fs::remove_file(sidecar(old));
    }
    removed
}

/// Make one backup now. Nothing old is removed unless the new one was written and checked.
pub fn make(ctx: &Ctx, config: &Config) -> Result<Made, String> {
    let (dir, same_disk) = resolve(ctx, config)?;
    if same_disk && !config.same_disk {
        return Err(format!(
            "{} is on the same disk as the data it protects, so it would be lost with it. Choose a USB stick or another disk, or accept this in Settings > Backup",
            dir.display()
        ));
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let host = hostname();
    let file = dir.join(format!("{}{}-{}{}", PREFIX, stamp(now()), host, SUFFIX));
    let _ = fs::remove_file(file.with_extension("part"));
    let files = backup::write_backup(&ctx.root, &file).map_err(|e| {
        let _ = fs::remove_file(file.with_extension("part"));
        format!("{}: {}", file.display(), e)
    })?;
    // Written, and now read again as a restore would.
    let checked = (|| -> Result<u64, String> {
        let sum = sha256_file(&file).map_err(|e| e.to_string())?;
        fs::write(sidecar(&file), format!("{}  {}\n", sum, file.file_name().unwrap().to_string_lossy())).map_err(|e| e.to_string())?;
        verify(&file)?;
        Ok(fs::metadata(&file).map_err(|e| e.to_string())?.len())
    })();
    let bytes = checked.map_err(|e| {
        let _ = fs::remove_file(&file);
        let _ = fs::remove_file(sidecar(&file));
        format!("the backup written to {} did not read back correctly (removed): {}", dir.display(), e)
    })?;
    let removed = rotate(&dir, &host, config.keep);
    Ok(Made { file, files, bytes, same_disk, removed })
}

/// `moorust autobackup run`: what the timer calls. Logs, and leaves the result for Settings.
pub fn run_now(ctx: &Ctx, config: &Config) -> Result<Made, String> {
    log(ctx, &format!("backup started (target {})", config.target));
    match make(ctx, config) {
        Ok(m) => {
            let note = if m.same_disk { " WARNING: this is the same disk as the data; it does not protect against a disk failure." } else { "" };
            let text = format!("{} saved ({} files, {} KiB, checked), {} old removed.{}", m.file.display(), m.files, m.bytes / 1024, m.removed, note);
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

/// The newest backup in the target, or the file given.
fn choose(ctx: &Ctx, config: &Config, given: Option<&String>) -> Result<PathBuf, String> {
    if let Some(f) = given {
        return Ok(PathBuf::from(f));
    }
    let (dir, _) = resolve(ctx, config)?;
    list(&dir).into_iter().next().ok_or_else(|| format!("no backups in {}", dir.display()))
}

fn load(ctx: &Ctx) -> Config {
    Config::parse(&fs::read_to_string(ctx.root.join(CONF.trim_start_matches('/'))).unwrap_or_default())
}

/// Write the settings and make the timer match them.
fn apply(config: &Config) -> Result<(), String> {
    fs::write(CONF, config.render()).map_err(|e| format!("{}: {}", CONF, e))?;
    let tool = |args: &[&str]| Command::new("/bin/service").args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let _ = tool(&["remove", SERVICE]);
    if let Some(cron) = config.cron() {
        let exe = std::env::current_exe().ok().and_then(|p| p.to_str().map(String::from)).unwrap_or_else(|| "/bin/moorust".into());
        if !tool(&["add", SERVICE, "--cron", &cron, "--", &exe, "autobackup", "run"]) {
            return Err("saved, but the timer could not be made (is svcd running?)".into());
        }
    }
    Ok(())
}

fn status(ctx: &Ctx) -> Result<(), String> {
    let config = load(ctx);
    println!("target   : {}", config.target);
    println!("schedule : {}", config.cron().map_or("off".to_string(), |c| format!("{} (cron {})", if config.when == When::Daily { "daily" } else { "weekly" }, c)));
    println!("keep     : {}", config.keep);
    match resolve(ctx, &config) {
        Ok((dir, same)) => {
            println!("folder   : {}{}", dir.display(), if same { "  (SAME DISK as the data)" } else { "" });
            if same && !config.same_disk {
                println!("           backups are refused until same-disk=yes");
            }
            println!("stored   : {}", list(&dir).len());
        }
        Err(e) => println!("folder   : {}", e),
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
    match args.first().map(String::as_str) {
        Some("status") | None => status(&ctx),
        Some("run") => run_now(&ctx, &config).map(drop),
        Some("list") => {
            let (dir, _) = resolve(&ctx, &config)?;
            for f in list(&dir) {
                println!("{}", f.display());
            }
            Ok(())
        }
        Some("verify") => {
            let file = choose(&ctx, &config, args.get(1))?;
            verify(&file)?;
            println!("moorust: {} is complete and readable", file.display());
            Ok(())
        }
        Some("restore") => {
            let file = choose(&ctx, &config, args.get(1))?;
            // Checksum and a full read first; backup::read_backup reads it again before touching anything.
            verify(&file)?;
            let count = backup::read_backup(&ctx.root, &file).map_err(|e| format!("{}: {}", file.display(), e))?;
            log(&ctx, &format!("restored {} files from {}", count, file.display()));
            println!("moorust: {} files restored from {}; restart to apply the settings", count, file.display());
            Ok(())
        }
        Some("set") => {
            let mut c = config;
            for pair in &args[1..] {
                c.set(pair)?;
            }
            apply(&c)?;
            println!("moorust: backup settings saved");
            status(&ctx)
        }
        _ => Err("usage: moorust autobackup status|run|list|verify [FILE]|restore [FILE]|set target=usb|/PATH schedule=off|daily|weekly time=HH:MM keep=N same-disk=yes|no".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fs::write(root.join("data/home/budi/a.txt"), "isi").unwrap();
        fs::write(root.join("data/chromium-profile/budi/Cookies"), "kue").unwrap();
        fs::write(root.join("data/chromium/lib/big.so"), "program").unwrap();
        Ctx { root, log: base.join("backup.log"), last: base.join("backup.last"), warning: base.join("warn"), mounts: base.join("mounts") }
    }

    #[test]
    fn settings_roundtrip() {
        let mut c = Config::default();
        for p in ["target=/media/STICK", "schedule=weekly", "time=03:30", "keep=3", "same-disk=yes"] {
            c.set(p).unwrap();
        }
        assert_eq!(Config::parse(&c.render()), c);
        assert_eq!(c.cron().unwrap(), "30 3 * * sun");
        c.set("schedule=daily").unwrap();
        assert_eq!(c.cron().unwrap(), "30 3 * * *");
        c.set("schedule=off").unwrap();
        assert!(c.cron().is_none());
        for bad in ["target=relative", "schedule=hourly", "time=25:00", "keep=0", "keep=x", "same-disk=maybe", "nothing=1", "noequals"] {
            assert!(c.set(bad).is_err(), "{}", bad);
        }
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
        // Accepted, and the log still says what it is.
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
        assert_eq!(rotate(&dir, host, 2), 3);
        let names: Vec<String> = list(&dir).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["moorust-backup-20260105-000000-pc.tar.gz", "moorust-backup-20260104-000000-pc.tar.gz", "moorust-backup-20250101-000000-other.tar.gz"]);
        assert!(dir.join("notes.txt").exists());
        assert!(!sidecar(&dir.join("moorust-backup-20260101-000000-pc.tar.gz")).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn backs_up_profiles_not_programs_and_restores_checked() {
        let base = scratch("restore");
        let ctx = ctx(&base);
        let target = base.join("stick");
        fs::create_dir_all(&target).unwrap();
        let config = Config { target: target.to_str().unwrap().into(), same_disk: true, keep: 2, ..Config::default() };
        let made = make(&ctx, &config).unwrap();
        assert!(sidecar(&made.file).exists());
        verify(&made.file).unwrap();
        // Restore into an empty system.
        let empty = Ctx { root: base.join("new"), ..ctx };
        fs::create_dir_all(&empty.root).unwrap();
        backup::read_backup(&empty.root, &made.file).unwrap();
        assert_eq!(fs::read_to_string(empty.root.join("data/home/budi/a.txt")).unwrap(), "isi");
        assert_eq!(fs::read_to_string(empty.root.join("data/chromium-profile/budi/Cookies")).unwrap(), "kue");
        assert!(!empty.root.join("data/chromium").exists());
        // A flipped byte is found by the checksum before anything is restored.
        let mut bytes = fs::read(&made.file).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 0xff;
        fs::write(&made.file, bytes).unwrap();
        assert!(verify(&made.file).unwrap_err().contains("checksum"));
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
        // The mount point is listed but missing here: reported, not created.
        assert!(resolve(&ctx, &usb).is_err());
        fs::write(&ctx.mounts, "").unwrap();
        assert!(resolve(&ctx, &usb).unwrap_err().contains("no USB stick"));
        assert!(!Path::new("/media/GONE").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
