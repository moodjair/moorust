//! Reading and writing files for vi.
//!
//! Text is kept as chars. Bytes that are not valid UTF-8 are mapped to private-use
//! characters so a Latin-1 config file survives an edit byte for byte.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// First of 256 private-use code points standing for raw bytes 0x00..=0xff.
pub const RAW_BASE: u32 = 0x10_ff00;

pub fn raw_byte(c: char) -> Option<u8> {
    let u = c as u32;
    (RAW_BASE..RAW_BASE + 256).contains(&u).then(|| (u - RAW_BASE) as u8)
}

pub fn decode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let good = e.valid_up_to();
                // SAFETY-free: the prefix was just validated.
                out.push_str(std::str::from_utf8(&rest[..good]).unwrap_or(""));
                let bad = e.error_len().unwrap_or(rest.len() - good);
                for &b in &rest[good..good + bad] {
                    out.push(char::from_u32(RAW_BASE + b as u32).unwrap_or('?'));
                }
                rest = &rest[good + bad..];
            }
        }
    }
}

pub fn encode_into(out: &mut Vec<u8>, chars: &[char]) {
    let mut buf = [0u8; 4];
    for &c in chars {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
        }
    }
}

/// True when the file exists and this process may not write it.
pub fn not_writable(path: &str) -> bool {
    Path::new(path).exists() && rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_err()
}

/// Follow a symlink so that saving replaces the file it points to, not the link itself.
fn real_target(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path).unwrap_or_else(|_| {
            // A dangling link: create the file it names.
            match fs::read_link(path) {
                Ok(t) if t.is_absolute() => t,
                Ok(t) => path.parent().unwrap_or(Path::new(".")).join(t),
                Err(_) => path.to_path_buf(),
            }
        }),
        _ => path.to_path_buf(),
    }
}

fn write_in_place(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

pub fn append(path: &str, data: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new().append(true).create(true).open(real_target(Path::new(path)))?;
    f.write_all(data)
}

/// Write `data` so that a crash or full disk never leaves a half-written file: write a
/// temporary file next to the target, then rename it over. Mode and owner are kept.
/// Files with several hard links, and directories we may not create files in, are
/// overwritten in place instead (renaming would break the links or is impossible).
pub fn write_atomic(path: &str, data: &[u8]) -> io::Result<()> {
    let target = real_target(Path::new(path));
    let meta = fs::metadata(&target).ok();
    if let Some(m) = &meta {
        if !m.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        if m.nlink() > 1 {
            return write_in_place(&target, data);
        }
    }
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let base = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{}.vi{}~", base, std::process::id()));
    let mode = meta.as_ref().map(|m| m.mode() & 0o7777).unwrap_or(0o666);
    let created = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp);
    let mut f = match created {
        Ok(f) => f,
        // Read-only directory but writable file (common for /etc on some setups).
        Err(_) => return write_in_place(&target, data),
    };
    let written = (|| {
        f.write_all(data)?;
        if let Some(m) = &meta {
            // Only root can give a file away; a normal user keeps their own ownership anyway.
            let _ = std::os::unix::fs::fchown(&f, Some(m.uid()), Some(m.gid()));
            // `mode` above is filtered by the umask (and chown clears set-id bits);
            // put the original bits back exactly.
            f.set_permissions(fs::Permissions::from_mode(m.mode() & 0o7777))?;
        }
        f.sync_all()
    })();
    if let Err(e) = written {
        // Disk full or similar: the original file is untouched, keep it that way.
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return write_in_place(&target, data);
    }
    Ok(())
}
