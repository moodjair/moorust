//! File helpers shared by the applets and the full-screen programs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1}G", b / GB)
    } else if b >= MB {
        format!("{:.1}M", b / MB)
    } else if b >= KB {
        format!("{:.1}K", b / KB)
    } else {
        format!("{}B", bytes)
    }
}

pub fn remove_path(p: &Path, recursive: bool, force: bool) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(meta) if meta.is_dir() => {
            if recursive {
                fs::remove_dir_all(p)
            } else {
                fs::remove_dir(p)
            }
        }
        Ok(_) => fs::remove_file(p),
        Err(e) if force && e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Recreate the symlink `src` at `dst`, replacing a non-directory already there.
fn copy_link(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dst).is_ok_and(|m| !m.is_dir()) {
        fs::remove_file(dst)?;
    }
    std::os::unix::fs::symlink(fs::read_link(src)?, dst)
}

/// Copy a file or tree. The top-level symlink is followed; links inside a tree are kept as links.
pub fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::metadata(src)?;
    if meta.is_dir() {
        let created = !dst.is_dir();
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child = dst.join(entry.file_name());
            if entry.file_type()?.is_symlink() {
                copy_link(&entry.path(), &child)?;
            } else {
                copy_recursive(&entry.path(), &child)?;
            }
        }
        if created {
            fs::set_permissions(dst, meta.permissions())?;
        }
        Ok(())
    } else {
        let final_dst: PathBuf = match src.file_name() {
            Some(name) if dst.is_dir() => dst.join(name),
            _ => dst.to_path_buf(),
        };
        fs::copy(src, final_dst).map(|_| ())
    }
}

pub fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    let final_dst = match src.file_name() {
        Some(name) if dst.is_dir() => dst.join(name),
        _ => dst.to_path_buf(),
    };
    match fs::rename(src, &final_dst) {
        // Only a cross-device move may fall back to copy + delete.
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if fs::symlink_metadata(src)?.is_symlink() {
                copy_link(src, &final_dst)?;
            } else {
                copy_recursive(src, &final_dst)?;
            }
            remove_path(src, true, false)
        }
        other => other,
    }
}
