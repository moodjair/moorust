//! Accounts: `/etc/passwd` lists them, each with a home directory and its own password.
//! Only `root` exists until `adduser` makes another.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use argon2::password_hash::{rand_core::OsRng, PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};

/// Login records for `who`, `w` and `last`.
pub mod sessions;

const PASSWD: &str = "/etc/passwd";
const HOMES: &str = "/data/home";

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

fn next_uid(users: &[User]) -> u32 {
    users.iter().map(|u| u.uid).filter(|&u| u >= 1000 && u < 65000).max().map_or(1000, |m| m + 1)
}

pub fn add(name: &str) -> Result<User, String> {
    if !valid_name(name) {
        return Err("a name is lower-case letters, digits, _ and -, starting with a letter".into());
    }
    let mut users = all();
    if users.iter().any(|u| u.name == name) {
        return Err(format!("{} already exists", name));
    }
    let uid = next_uid(&users);
    let user = User { name: name.into(), uid, gid: uid, home: format!("{}/{}", HOMES, name) };
    users.retain(|u| u.name != "root");
    let mut text = String::from("root:x:0:0:root:/root:/bin/sh\n");
    for u in &users {
        text += &format!("{}:x:{}:{}:{}:{}:/bin/sh\n", u.name, u.uid, u.gid, u.name, u.home);
    }
    text += &format!("{}:x:{}:{}:{}:{}:/bin/sh\n", user.name, uid, uid, name, user.home);
    fs::create_dir_all(&user.home).map_err(|e| format!("{}: {}", user.home, e))?;
    chown(&user.home, Some(uid), Some(uid)).map_err(|e| e.to_string())?;
    fs::set_permissions(&user.home, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let mut f = fs::File::create(PASSWD).map_err(|e| format!("{}: {}", PASSWD, e))?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(user)
}

pub fn remove(name: &str, purge: bool) -> Result<(), String> {
    if name == "root" {
        return Err("root cannot be removed".into());
    }
    let users = all();
    let Some(gone) = users.iter().find(|u| u.name == name) else {
        return Err(format!("{} does not exist", name));
    };
    let text: String = users
        .iter()
        .filter(|u| u.name != name && u.name != "root")
        .map(|u| format!("{}:x:{}:{}:{}:{}:/bin/sh\n", u.name, u.uid, u.gid, u.name, u.home))
        .collect();
    fs::write(PASSWD, format!("root:x:0:0:root:/root:/bin/sh\n{}", text)).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(password_path(name));
    let _ = set_admin(name, false);
    if purge && gone.home.starts_with(HOMES) {
        let _ = fs::remove_dir_all(&gone.home);
    }
    Ok(())
}

/// Accounts that may use `sudo`, one name per line.
const ADMINS: &str = "/etc/sudo.users";
pub const MIN_PASSWORD: usize = 8;

pub fn is_admin(name: &str) -> bool {
    name == "root" || fs::read_to_string(ADMINS).unwrap_or_default().lines().any(|l| l.trim() == name)
}

pub fn set_admin(name: &str, admin: bool) -> Result<(), String> {
    let mut names: Vec<String> = fs::read_to_string(ADMINS).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty() && *l != name).map(String::from).collect();
    if admin {
        names.push(name.into());
    }
    fs::write(ADMINS, names.iter().map(|n| format!("{}\n", n)).collect::<String>()).map_err(|e| format!("{}: {}", ADMINS, e))
}

pub fn has_password(name: &str) -> bool {
    fs::read_to_string(password_path(name)).is_ok_and(|s| PasswordHash::new(s.trim()).is_ok())
}

pub fn matches(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored.trim()).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// True if the account has a password and this is it.
pub fn verify(name: &str, password: &str) -> bool {
    valid_name(name) && fs::read_to_string(password_path(name)).is_ok_and(|s| matches(password, &s))
}

/// Create or replace a file that only root may read.
pub fn write_private(path: &str, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()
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
        assert_eq!(next_uid(&u), 1002);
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
    fn hash_roundtrip() {
        let stored = hash("rahasia-123").unwrap();
        assert!(stored.starts_with("$argon2"));
        assert!(matches("rahasia-123", &stored));
        assert!(!matches("rahasia-124", &stored));
        assert!(!matches("", "not a hash"));
    }
}
