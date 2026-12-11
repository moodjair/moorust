//! Accounts: `/etc/passwd` lists them, each with a home directory and its own password.
//! Only `root` exists until `adduser` makes another.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{chown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use argon2::password_hash::{rand_core::OsRng, PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};

/// Login records for `who`, `w` and `last`.
pub mod sessions;

const PASSWD: &str = "/etc/passwd";
const HOMES: &str = "/data/home";
/// The highest uid ever given out, so that a removed account's uid is not given again.
const LAST_UID: &str = "/etc/uid.last";
/// Held while accounts change, so two `adduser` cannot undo each other.
const LOCK: &str = "/etc/.accounts.lock";

/// Where the account files are (a test uses its own directory).
struct Files {
    passwd: PathBuf,
    admins: PathBuf,
    homes: PathBuf,
    last_uid: PathBuf,
    lock: PathBuf,
    password: Box<dyn Fn(&str) -> PathBuf>,
    /// Where the homes will be once this system runs, when that differs from `homes`
    /// (an account made for a system that is not running, such as a fresh install).
    shown: Option<PathBuf>,
}

impl Files {
    fn system() -> Files {
        Files { passwd: PASSWD.into(), admins: ADMINS.into(), homes: HOMES.into(), last_uid: LAST_UID.into(), lock: LOCK.into(), password: Box::new(|n| password_path(n).into()), shown: None }
    }

    /// Released when the returned file is dropped.
    fn lock(&self) -> Result<fs::File, String> {
        let f = fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&self.lock);
        f.and_then(|f| f.lock().map(|()| f)).map_err(|e| format!("{}: {}", self.lock.display(), e))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

/// The accounts in a passwd-style text (root is always there).
pub fn parse(text: &str) -> Vec<User> {
    let mut users: Vec<User> = text
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some(User { name: f.first()?.to_string(), uid: f.get(2)?.parse().ok()?, gid: f.get(3)?.parse().ok()?, home: f.get(5)?.to_string() })
        })
        .filter(|u| !u.name.is_empty())
        .collect();
    if !users.iter().any(|u| u.name == "root") {
        users.insert(0, User { name: "root".into(), uid: 0, gid: 0, home: "/root".into() });
    }
    users
}

pub fn all() -> Vec<User> {
    parse(&fs::read_to_string(PASSWD).unwrap_or_default())
}

pub fn lookup(name: &str) -> Option<User> {
    all().into_iter().find(|u| u.name == name)
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub fn password_path(name: &str) -> String {
    if name == "root" {
        "/etc/ssh/password".into()
    } else {
        format!("/etc/ssh/password.{}", name)
    }
}

pub fn authorized_keys(u: &User) -> Vec<String> {
    let mut paths = vec![format!("{}/.ssh/authorized_keys", u.home)];
    if u.uid == 0 {
        paths.push("/etc/ssh/authorized_keys".into());
    }
    paths.iter().filter_map(|p| read_keys_file(p)).collect()
}

/// The largest authorized_keys file that is read.
const MAX_KEYS_FILE: u64 = 64 * 1024;

/// Read a file whose path the user controls, as root and before authentication: it must
/// be a regular file (a FIFO would block, a link to /dev/zero never ends) and not too big.
fn read_keys_file(path: &str) -> Option<String> {
    // Linux x86_64 values; non-blocking so that opening a FIFO returns at once.
    const O_NOCTTY: i32 = 0o400;
    const O_NONBLOCK: i32 = 0o4000;
    let file = fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK | O_NOCTTY).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_KEYS_FILE + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_KEYS_FILE).then_some(text)
}

/// The uid for a new account: above every account, every home left behind (`taken`,
/// which includes the highest uid ever given out).
fn next_uid(users: &[User], taken: &[u32]) -> Result<u32, String> {
    let highest = users.iter().map(|u| u.uid).chain(taken.iter().copied()).filter(|&u| (1000..65000).contains(&u)).max();
    match highest.map_or(1000, |m| m + 1) {
        uid if uid < 65000 => Ok(uid),
        _ => Err("no user ids left".into()),
    }
}

/// A file that is not there yet is empty; one that cannot be read is an error, so that it
/// is never rewritten from nothing.
fn read_or_empty(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{}: {}", path.display(), e)),
    }
}

/// Replace a file in one step with exactly `mode`, whatever the umask: a program that is
/// killed (or runs out of disk) on the way leaves the old contents.
fn replace(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let written = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp).and_then(|mut f| {
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn write_public(path: &Path, text: &str) -> Result<(), String> {
    replace(path, text.as_bytes(), 0o644).map_err(|e| format!("{}: {}", path.display(), e))
}

fn passwd_text(users: &[User]) -> String {
    let mut text = String::from("root:x:0:0:root:/root:/bin/sh\n");
    for u in users.iter().filter(|u| u.name != "root") {
        text += &format!("{}:x:{}:{}:{}:{}:/bin/sh\n", u.name, u.uid, u.gid, u.name, u.home);
    }
    text
}

/// A home left by a removed account of the same name must not pass to the new one: keep
/// it, for root only, under a name no account can have.
fn set_aside(home: &Path) -> Result<(), String> {
    let fail = |e: io::Error| format!("{}: {}", home.display(), e);
    match fs::symlink_metadata(home) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(fail(e)),
        Ok(_) => {}
    }
    let mut n = 1;
    let old = loop {
        let mut old = home.as_os_str().to_owned();
        old.push(format!(".old-{}", n));
        let old = PathBuf::from(old);
        if fs::symlink_metadata(&old).is_err() {
            break old;
        }
        n += 1;
    };
    fs::rename(home, &old).map_err(fail)?;
    if fs::symlink_metadata(&old).map_err(fail)?.is_dir() {
        fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).map_err(fail)?;
        std::os::unix::fs::lchown(&old, Some(0), Some(0)).or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { Ok(()) } else { Err(fail(e)) })?;
    }
    Ok(())
}

fn record_uid(files: &Files, uid: u32) -> Result<(), String> {
    let last = read_or_empty(&files.last_uid)?.trim().parse().unwrap_or(0);
    write_public(&files.last_uid, &format!("{}\n", uid.max(last)))
}

fn add_in(files: &Files, name: &str, own: impl Fn(&Path, u32) -> io::Result<()>) -> Result<User, String> {
    if !valid_name(name) {
        return Err("a name is lower-case letters, digits, _ and -, starting with a letter".into());
    }
    let _lock = files.lock()?;
    let mut users = parse(&read_or_empty(&files.passwd)?);
    if users.iter().any(|u| u.name == name) {
        return Err(format!("{} already exists", name));
    }
    let mut taken: Vec<u32> = fs::read_dir(&files.homes).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.uid()).collect();
    taken.extend(read_or_empty(&files.last_uid)?.trim().parse::<u32>());
    let uid = next_uid(&users, &taken)?;
    let home = files.homes.join(name);
    let shown = files.shown.as_ref().unwrap_or(&files.homes).join(name);
    let user = User { name: name.into(), uid, gid: uid, home: shown.to_string_lossy().into_owned() };

    // Nothing left over from an earlier account of this name may open the new one.
    match fs::remove_file((files.password)(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(format!("old password of {}: {}", name, e)),
        _ => {}
    }
    set_admin_in(files, name, false)?;

    let fail = |e: io::Error| format!("{}: {}", user.home, e);
    fs::create_dir_all(&files.homes).map_err(fail)?;
    fs::set_permissions(&files.homes, fs::Permissions::from_mode(0o755)).map_err(fail)?;
    set_aside(&home)?;
    record_uid(files, uid)?;
    fs::DirBuilder::new().mode(0o700).create(&home).map_err(fail)?;
    own(&home, uid).map_err(fail)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).map_err(fail)?;
    users.push(user.clone());
    write_public(&files.passwd, &passwd_text(&users))?;
    Ok(user)
}

/// The first account of a system that is not running yet, such as one being installed:
/// `etc` is its /etc and `data` its /data, both mounted here. It gets a password and
/// administrator rights, and a home that belongs to it.
pub fn provision(etc: &Path, data: &Path, name: &str, password: &str) -> Result<User, String> {
    provision_in(&provision_files(etc, data), name, password, |home, uid| chown(home, Some(uid), Some(uid)))
}

fn provision_files(etc: &Path, data: &Path) -> Files {
    let ssh = etc.join("ssh");
    Files {
        passwd: etc.join("passwd"),
        admins: etc.join("sudo.users"),
        homes: data.join("home"),
        last_uid: etc.join("uid.last"),
        lock: etc.join(".accounts.lock"),
        password: Box::new(move |n| ssh.join(format!("password.{}", n))),
        shown: Some(PathBuf::from(HOMES)),
    }
}

fn provision_in(files: &Files, name: &str, password: &str, own: impl Fn(&Path, u32) -> io::Result<()>) -> Result<User, String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("password needs at least {} characters", MIN_PASSWORD));
    }
    if let Some(dir) = files.passwd.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }
    let user = add_in(files, name, own)?;
    let stored = (files.password)(name);
    if let Some(dir) = stored.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }
    write_private(&stored.to_string_lossy(), hash(password)?.as_bytes()).map_err(|e| format!("{}: {}", stored.display(), e))?;
    let _lock = files.lock()?;
    set_admin_in(files, name, true)?;
    Ok(user)
}

pub fn add(name: &str) -> Result<User, String> {
    add_in(&Files::system(), name, |home, uid| chown(home, Some(uid), Some(uid)))
}

fn remove_in(files: &Files, name: &str, purge: bool) -> Result<(), String> {
    if name == "root" {
        return Err("root cannot be removed".into());
    }
    let _lock = files.lock()?;
    let mut users = parse(&read_or_empty(&files.passwd)?);
    let Some(at) = users.iter().position(|u| u.name == name) else {
        return Err(format!("{} does not exist", name));
    };
    let gone = users.remove(at);
    record_uid(files, gone.uid)?;
    set_admin_in(files, name, false)?;
    match fs::remove_file((files.password)(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(format!("password of {}: {}", name, e)),
        _ => {}
    }
    write_public(&files.passwd, &passwd_text(&users))?;
    // Only a directory directly inside the home directory is ever deleted.
    let home = Path::new(&gone.home);
    if purge && home.parent() == Some(&files.homes) && home.file_name().is_some() {
        let _ = fs::remove_dir_all(home);
    }
    Ok(())
}

pub fn remove(name: &str, purge: bool) -> Result<(), String> {
    remove_in(&Files::system(), name, purge)
}

/// Accounts that may use `sudo`, one name per line.
const ADMINS: &str = "/etc/sudo.users";
pub const MIN_PASSWORD: usize = 8;

pub fn is_admin(name: &str) -> bool {
    name == "root" || fs::read_to_string(ADMINS).unwrap_or_default().lines().any(|l| l.trim() == name)
}

fn set_admin_in(files: &Files, name: &str, admin: bool) -> Result<(), String> {
    let text = read_or_empty(&files.admins)?;
    let mut names: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && *l != name).collect();
    if admin {
        names.push(name);
    }
    write_public(&files.admins, &names.iter().map(|n| format!("{}\n", n)).collect::<String>())
}

pub fn set_admin(name: &str, admin: bool) -> Result<(), String> {
    let files = Files::system();
    let _lock = files.lock()?;
    set_admin_in(&files, name, admin)
}

pub fn has_password(name: &str) -> bool {
    fs::read_to_string(password_path(name)).is_ok_and(|s| PasswordHash::new(s.trim()).is_ok())
}

pub fn matches(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored.trim()).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// True if the account has a password and this is it.
pub fn verify(name: &str, password: &str) -> bool {
    let stored = valid_name(name).then(|| fs::read_to_string(password_path(name)).ok()).flatten();
    check_stored(stored.as_deref(), password)
}

fn check_stored(stored: Option<&str>, password: &str) -> bool {
    match stored {
        Some(s) if PasswordHash::new(s.trim()).is_ok() => matches(password, s),
        _ => {
            // As slow as a wrong password, so timing does not tell which accounts have one.
            let _ = std::hint::black_box(hash(password));
            false
        }
    }
}

/// Create or replace a file that only root may read.
pub fn write_private(path: &str, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        fs::create_dir_all(dir)?;
    }
    replace(Path::new(path), data, 0o600)
}

pub fn hash(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).map_err(|e| e.to_string())
}

pub fn set_password(name: &str, password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("password needs at least {} characters", MIN_PASSWORD));
    }
    let path = password_path(name);
    write_private(&path, hash(password)?.as_bytes()).map_err(|e| format!("{}: {}", path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_and_names() {
        let u = parse("budi:x:1001:1001:budi:/data/home/budi:/bin/sh\n");
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].name, "root");
        assert_eq!(u[1].home, "/data/home/budi");
        assert_eq!(next_uid(&u, &[]), Ok(1002));
        assert_eq!(next_uid(&u, &[1007, 0, 65534]), Ok(1008));
        assert!(next_uid(&u, &[64999]).is_err());
        assert!(valid_name("budi-2") && !valid_name("Budi") && !valid_name("../x") && !valid_name(""));
    }

    #[test]
    fn keys_file_must_be_small_and_regular() {
        let dir = std::env::temp_dir().join(format!("moorust-keys-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
        fs::write(path("ok"), "ssh-ed25519 AAAA\n").unwrap();
        std::os::unix::fs::symlink(path("ok"), path("link")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", path("zero")).unwrap();
        fs::write(path("big"), vec![b'a'; MAX_KEYS_FILE as usize + 1]).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(path("fifo")).status().unwrap().success());
        assert_eq!(read_keys_file(&path("ok")).unwrap(), "ssh-ed25519 AAAA\n");
        assert!(read_keys_file(&path("link")).is_some());
        for bad in ["zero", "big", "fifo", "missing"] {
            assert!(read_keys_file(&path(bad)).is_none(), "{}", bad);
        }
        assert!(read_keys_file(dir.to_str().unwrap()).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_first_account_of_a_system_being_installed() {
        let base = std::env::temp_dir().join(format!("moorust-provision-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (etc, data) = (base.join("etc"), base.join("data"));
        fs::create_dir_all(&etc).unwrap();
        // The live system's own passwd was carried over; the new account is added to it.
        fs::write(etc.join("passwd"), "root:x:0:0:root:/root:/bin/sh\n").unwrap();
        let files = provision_files(&etc, &data);
        let own = |_: &Path, _| Ok(());
        assert!(provision_in(&files, "budi", "short", own).is_err());
        assert!(provision_in(&files, "Bad Name", "long-enough-pass", own).is_err());
        let user = provision_in(&files, "budi", "long-enough-pass", own).unwrap();
        // The home is where it will be once running, but made where it is mounted now.
        assert_eq!((user.uid, user.home.as_str()), (1000, "/data/home/budi"));
        assert!(data.join("home/budi").is_dir());
        assert!(fs::read_to_string(etc.join("passwd")).unwrap().contains("budi:x:1000:1000:budi:/data/home/budi:"));
        assert_eq!(fs::read_to_string(etc.join("sudo.users")).unwrap().trim(), "budi");
        let stored = fs::read_to_string(etc.join("ssh/password.budi")).unwrap();
        assert!(matches("long-enough-pass", &stored) && !matches("other-pass-word", &stored));
        assert_eq!(mode(&etc.join("ssh/password.budi")), 0o600);
        assert!(provision_in(&files, "budi", "long-enough-pass", own).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hash_roundtrip() {
        let stored = hash("rahasia-123").unwrap();
        assert!(stored.starts_with("$argon2"));
        assert!(matches("rahasia-123", &stored));
        assert!(!matches("rahasia-124", &stored));
        assert!(!matches("", "not a hash"));
    }

    fn scratch(tag: &str) -> (PathBuf, Files) {
        let dir = std::env::temp_dir().join(format!("moorust-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = dir.clone();
        let files = Files {
            passwd: dir.join("passwd"),
            admins: dir.join("sudo.users"),
            homes: dir.join("home"),
            last_uid: dir.join("uid.last"),
            lock: dir.join("lock"),
            password: Box::new(move |n| base.join(format!("password.{}", n))),
            shown: None,
        };
        (dir, files)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn uids_and_homes_are_not_reused() {
        let (dir, files) = scratch("accounts");
        let own = |_: &Path, _| Ok(());
        let a = add_in(&files, "ana", own).unwrap();
        assert!(add_in(&files, "ana", own).is_err());
        fs::write(Path::new(&a.home).join("secret"), "x").unwrap();
        set_admin_in(&files, "ana", true).unwrap();
        fs::write((files.password)("ana"), "old").unwrap();
        assert_eq!(mode(&files.passwd), 0o644);
        assert_eq!(mode(&files.admins), 0o644);

        remove_in(&files, "ana", false).unwrap();
        assert!(!(files.password)("ana").exists());
        assert_eq!(fs::read_to_string(&files.admins).unwrap(), "");

        // As if left behind by hand: neither may open the new account.
        fs::write((files.password)("ana"), "stale").unwrap();
        fs::write(&files.admins, "ana\nbudi\n").unwrap();
        let again = add_in(&files, "ana", own).unwrap();
        assert!(again.uid > a.uid);
        assert!(!(files.password)("ana").exists());
        assert_eq!(fs::read_to_string(&files.admins).unwrap(), "budi\n");
        assert!(fs::read_dir(&again.home).unwrap().next().is_none());
        assert!(files.homes.join("ana.old-1/secret").exists());

        remove_in(&files, "ana", true).unwrap();
        assert!(!Path::new(&again.home).exists());
        assert!(add_in(&files, "ana", own).unwrap().uid > again.uid);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn purge_stays_inside_homes_and_unreadable_passwd_is_kept() {
        let (dir, files) = scratch("purge");
        fs::create_dir_all(&files.homes).unwrap();
        fs::write(dir.join("keep"), "x").unwrap();
        for home in [format!("{}/..", files.homes.display()), files.homes.display().to_string(), format!("{}x", files.homes.display())] {
            fs::write(&files.passwd, format!("ana:x:1000:1000:ana:{}:/bin/sh\n", home)).unwrap();
            remove_in(&files, "ana", true).unwrap();
            assert!(dir.join("keep").exists() && files.homes.exists(), "{}", home);
        }
        fs::write(&files.passwd, [0xff, 0xfe]).unwrap();
        assert!(add_in(&files, "budi", |_, _| Ok(())).is_err());
        assert_eq!(fs::read(&files.passwd).unwrap(), [0xff, 0xfe]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn private_files_are_replaced_whole() {
        let (dir, _) = scratch("private");
        let path = dir.join("sub/password");
        write_private(path.to_str().unwrap(), b"one").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        let before = fs::metadata(&path).unwrap().ino();
        write_private(path.to_str().unwrap(), b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(mode(&path), 0o600);
        assert_ne!(fs::metadata(&path).unwrap().ino(), before);
        assert_eq!(fs::read_dir(dir.join("sub")).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_password_never_matches() {
        assert!(!check_stored(None, "rahasia-123"));
        assert!(!check_stored(Some(""), ""));
        assert!(check_stored(Some(&hash("rahasia-123").unwrap()), "rahasia-123"));
    }
}
