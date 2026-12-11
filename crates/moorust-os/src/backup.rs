//! `moorust backup` and `moorust restore`: accounts, settings and personal files in one
//! tar.gz. The system itself is not in it: that comes from the image.

use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Seek};
use std::os::unix::fs::{lchown, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

/// What is kept, below `/`.
pub(crate) const KEPT: &[&str] = &[
    "etc/passwd",
    "etc/sudo.users",
    "etc/uid.last",
    "etc/ssh",
    "etc/hostname",
    "etc/network.conf",
    "etc/wifi.conf",
    "etc/firewall.conf",
    "etc/router.conf",
    "etc/ntp.conf",
    "etc/services",
    "etc/desk.conf",
    "etc/TZ",
    "etc/pkg.list",
    "etc/backup.conf",
    "etc/update.conf",
    "etc/health.conf",
    "etc/moorust",
    "etc/bluetooth",
    "root",
    "data/home",
    // Add-on profiles (logins, bookmarks, settings), never the add-on programs themselves.
    "data/browser-profile",
    "data/chromium-profile",
    "data/chrome-profile",
];

/// Only entries inside the kept places, with no way up or around.
fn wanted(path: &Path) -> bool {
    path.components().all(|c| matches!(c, Component::Normal(_))) && KEPT.iter().any(|k| path.starts_with(k))
}

/// Add a tree; links are stored as links and never followed.
fn add<W: io::Write>(tar: &mut tar::Builder<W>, root: &Path, relative: &Path, skip: &[(u64, u64)], count: &mut u64) -> io::Result<()> {
    let full = root.join(relative);
    let Ok(meta) = fs::symlink_metadata(&full) else { return Ok(()) };
    // Never the backup that is being written, nor the one it replaces, by whatever name.
    if skip.contains(&(meta.dev(), meta.ino())) || relative.file_name().is_some_and(|n| n == ".Trash") {
        return Ok(());
    }
    if meta.is_dir() {
        tar.append_dir(relative, &full)?;
        for entry in fs::read_dir(&full)? {
            add(tar, root, &relative.join(entry?.file_name()), skip, count)?;
        }
    } else if meta.is_file() || meta.is_symlink() {
        tar.append_path_with_name(&full, relative)?;
        *count += 1;
    }
    Ok(())
}

pub(crate) fn write_backup(root: &Path, out: &Path) -> io::Result<u64> {
    // Written aside and renamed, so that a good backup is never half overwritten.
    let part = out.with_extension("part");
    let _ = fs::remove_file(&part);
    // It holds password hashes and keys: for root's eyes only.
    let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
    let own = file.metadata()?;
    let mut skip = vec![(own.dev(), own.ino())];
    if let Ok(old) = fs::metadata(out) {
        skip.push((old.dev(), old.ino()));
    }
    let mut tar = tar::Builder::new(GzEncoder::new(BufWriter::new(file), Compression::fast()));
    tar.follow_symlinks(false);
    let mut count = 0;
    for path in KEPT {
        add(&mut tar, root, Path::new(path), &skip, &mut count)?;
    }
    let mut writer = tar.into_inner()?.finish()?;
    io::Write::flush(&mut writer)?;
    writer.get_ref().sync_all()?;
    fs::rename(&part, out)?;
    Ok(count)
}

/// No part of the way to `path` below `root` may be a link: it could lead anywhere.
fn through_link(root: &Path, relative: &Path) -> bool {
    let mut at = PathBuf::from(root);
    let parts: Vec<_> = relative.components().collect();
    parts[..parts.len().saturating_sub(1)].iter().any(|c| {
        at.push(c);
        fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink())
    })
}

/// Read all of a backup, to the checksum at its end, without writing anything.
pub(crate) fn check_backup(from: impl Read) -> io::Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(from)));
    for entry in archive.entries()? {
        let mut entry = entry?;
        entry.path()?;
        let header = entry.header();
        (header.uid()?, header.gid()?, header.mode()?);
        let size = entry.size();
        if io::copy(&mut entry, &mut io::sink())? != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the backup ends too early"));
        }
    }
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(())
}

pub(crate) fn read_backup(root: &Path, from: &Path) -> io::Result<u64> {
    // Nothing is touched until the whole backup has been read once.
    let mut file = fs::File::open(from)?;
    check_backup(&file).map_err(|e| io::Error::new(e.kind(), format!("the backup is damaged, nothing was changed: {}", e)))?;
    file.rewind()?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut count = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        // Files with holes are stored as GNU sparse entries.
        if !wanted(&path) || !(kind.is_dir() || kind.is_file() || kind.is_gnu_sparse() || kind.is_symlink()) || through_link(root, &path) {
            eprintln!("restore: skipping {}", path.display());
            continue;
        }
        let to = root.join(&path);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        let (uid, gid, mode) = (entry.header().uid()? as u32, entry.header().gid()? as u32, entry.header().mode()?);
        let finish = |at: &Path| -> io::Result<()> {
            if !kind.is_symlink() {
                fs::set_permissions(at, fs::Permissions::from_mode(mode & 0o1777))?;
            }
            lchown(at, Some(uid), Some(gid))
        };
        if kind.is_dir() {
            if fs::symlink_metadata(&to).is_ok_and(|m| !m.is_dir()) {
                fs::remove_file(&to)?;
            }
            fs::create_dir_all(&to)?;
            finish(&to)?;
        } else {
            // Made beside it and renamed over, so the old file stays if this fails.
            let temp = to.with_file_name(format!(".restore-{}", std::process::id()));
            let _ = fs::remove_file(&temp);
            if let Err(e) = entry.unpack(&temp).map(drop).and_then(|()| finish(&temp)).and_then(|()| fs::rename(&temp, &to)) {
                let _ = fs::remove_file(&temp);
                return Err(e);
            }
            count += 1;
        }
    }
    Ok(count)
}

pub fn backup(args: &[String]) -> Result<(), String> {
    let [out] = args else { return Err("usage: moorust backup FILE.tar.gz".into()) };
    let count = write_backup(Path::new("/"), Path::new(out)).map_err(|e| format!("{}: {}", out, e))?;
    println!("moorust: {} files saved in {} (it holds password hashes and keys: keep it safe)", count, out);
    Ok(())
}

pub fn restore(args: &[String]) -> Result<(), String> {
    let [from] = args else { return Err("usage: moorust restore FILE.tar.gz".into()) };
    let count = read_backup(Path::new("/"), Path::new(from)).map_err(|e| format!("{}: {}", from, e))?;
    println!("moorust: {} files restored; restart to apply the settings", count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn there_and_back() {
        let base = std::env::temp_dir().join(format!("backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (from, to) = (base.join("from"), base.join("to"));
        fs::create_dir_all(from.join("data/home/budi/.Trash")).unwrap();
        fs::create_dir_all(from.join("etc/ssh")).unwrap();
        fs::write(from.join("etc/passwd"), "x").unwrap();
        fs::write(from.join("etc/secret"), "no").unwrap();
        fs::write(from.join("data/home/budi/a"), "isi").unwrap();
        fs::write(from.join("data/home/budi/.Trash/b"), "sampah").unwrap();
        std::os::unix::fs::symlink("/etc", from.join("data/home/budi/link")).unwrap();
        let file = base.join("b.tar.gz");
        write_backup(&from, &file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        // Restoring needs to set owners: only the test's own files here.
        read_backup(&to, &file).unwrap();
        assert_eq!(fs::read_to_string(to.join("data/home/budi/a")).unwrap(), "isi");
        assert_eq!(fs::read_link(to.join("data/home/budi/link")).unwrap(), Path::new("/etc"));
        assert!(!to.join("etc/secret").exists() && !to.join("data/home/budi/.Trash").exists());
        let _ = fs::remove_dir_all(&base);
    }

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("backup-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn a_damaged_backup_changes_nothing() {
        let base = scratch("damaged");
        let (from, to) = (base.join("from"), base.join("to"));
        for dir in [&from, &to] {
            fs::create_dir_all(dir.join("etc")).unwrap();
        }
        fs::write(from.join("etc/passwd"), "new").unwrap();
        fs::write(to.join("etc/passwd"), "old").unwrap();
        let file = base.join("b.tar.gz");
        write_backup(&from, &file).unwrap();
        let good = fs::read(&file).unwrap();
        let mut wrong_sum = good.clone();
        let at = wrong_sum.len() - 8;
        wrong_sum[at] ^= 1;
        for bad in [&good[..good.len() / 2], &good[..good.len() - 4], &wrong_sum[..]] {
            fs::write(&file, bad).unwrap();
            assert!(read_backup(&to, &file).is_err());
            assert_eq!(fs::read_to_string(to.join("etc/passwd")).unwrap(), "old");
        }
        fs::write(&file, &good).unwrap();
        read_backup(&to, &file).unwrap();
        assert_eq!(fs::read_to_string(to.join("etc/passwd")).unwrap(), "new");
        assert_eq!(fs::read_dir(to.join("etc")).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_backup_is_not_in_itself() {
        let base = scratch("self");
        let (from, to) = (base.join("from"), base.join("to"));
        fs::create_dir_all(from.join("root")).unwrap();
        fs::write(from.join("root/kept"), "x").unwrap();
        // Written inside a kept place, over an earlier one.
        let file = from.join("root/b.tar.gz");
        fs::write(&file, "earlier").unwrap();
        write_backup(&from, &file).unwrap();
        read_backup(&to, &file).unwrap();
        assert!(to.join("root/kept").exists());
        assert!(!to.join("root/b.tar.gz").exists() && !to.join("root/b.tar.part").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn only_kept_places() {
        assert!(wanted(Path::new("data/home/a/b")));
        assert!(!wanted(Path::new("data/home/../../etc/shadow")));
        assert!(!wanted(Path::new("/etc/passwd")));
        assert!(!wanted(Path::new("bin/sh")));
    }
}
