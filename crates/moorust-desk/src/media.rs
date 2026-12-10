//! USB sticks and cards: mounted under /media when plugged in, for whoever is logged in,
//! and unmounted again with "eject". Nothing on them can be run or gain rights.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

pub const ROOT: &str = "/media";

#[derive(Default)]
pub struct Media {
    /// Device name -> where it is mounted; `None` once ejected or unreadable.
    seen: BTreeMap<String, Option<PathBuf>>,
}

/// Removable disks' partitions, or the whole disk when it has none.
fn removable() -> Vec<String> {
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    // Never the stick the system keeps its own data on.
    let own: Vec<&str> = mounts.lines().filter(|l| l.split_whitespace().nth(1) == Some("/persist")).filter_map(|l| l.split_whitespace().next()?.strip_prefix("/dev/")).collect();
    let mut found = Vec::new();
    for disk in fs::read_dir("/sys/block").into_iter().flatten().flatten() {
        let name = disk.file_name().to_string_lossy().into_owned();
        let path = disk.path();
        let attached = fs::read_to_string(path.join("removable")).is_ok_and(|v| v.trim() == "1") || fs::canonicalize(&path).is_ok_and(|p| p.to_string_lossy().contains("/usb"));
        if !attached || name.starts_with("sr") || name.starts_with("loop") || own.iter().any(|o| o.starts_with(&name)) || holds_system(&name) {
            continue;
        }
        let parts: Vec<String> = fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|p| p.starts_with(&name)).collect();
        if parts.is_empty() {
            // A card reader without a card has size 0.
            if fs::read_to_string(path.join("size")).is_ok_and(|s| s.trim() != "0") {
                found.push(name);
            }
        } else {
            found.extend(parts);
        }
    }
    found
}

/// A stick written with an ISO (ours, to boot from) is not a place for files.
fn holds_system(disk: &str) -> bool {
    let mut magic = [0u8; 5];
    fs::File::open(format!("/dev/{}", disk)).and_then(|f| std::os::unix::fs::FileExt::read_exact_at(&f, &mut magic, 32769)).is_ok() && &magic == b"CD001"
}

fn mounted_somewhere(device: &str) -> bool {
    let wanted = format!("/dev/{}", device);
    fs::read_to_string("/proc/mounts").unwrap_or_default().lines().any(|l| l.split_whitespace().next() == Some(&wanted))
}

fn mount(device: &str, uid: u32, gid: u32) -> Option<PathBuf> {
    let at = Path::new(ROOT).join(device);
    fs::create_dir_all(&at).ok()?;
    let source = CString::new(format!("/dev/{}", device)).ok()?;
    let target = CString::new(at.to_str()?).ok()?;
    // File systems without owners are given to the user; ext4 keeps its own.
    let owned = format!("uid={},gid={},umask=077", uid, gid);
    for (kind, data) in [("vfat", format!("{},utf8", owned)), ("exfat", owned.clone()), ("ntfs3", owned), ("ext4", String::new())] {
        let (kind, data) = (CString::new(kind).ok()?, CString::new(data).ok()?);
        let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        // SAFETY: all strings are NUL terminated and outlive the call.
        if unsafe { libc::mount(source.as_ptr(), target.as_ptr(), kind.as_ptr(), flags, data.as_ptr().cast()) } == 0 {
            return Some(at);
        }
    }
    let _ = fs::remove_dir(&at);
    None
}

fn unmount(at: &Path) -> Result<(), String> {
    let target = CString::new(at.to_str().ok_or("bad path")?).map_err(|e| e.to_string())?;
    // SAFETY: syncing and unmounting a path.
    unsafe {
        libc::sync();
        if libc::umount2(target.as_ptr(), 0) != 0 {
            return Err(format!("still in use: {}", std::io::Error::last_os_error()));
        }
    }
    let _ = fs::remove_dir(at);
    Ok(())
}

impl Media {
    /// Mount what is new and forget what was pulled out. Returns what to tell the user.
    pub fn scan(&mut self, uid: u32, gid: u32) -> Vec<String> {
        let now = removable();
        let mut news = Vec::new();
        self.seen.retain(|device, at| {
            let stays = now.contains(device);
            if let (false, Some(at)) = (stays, at.as_ref()) {
                // Pulled out without ejecting: let go of it.
                if let Some(c) = at.to_str().and_then(|s| CString::new(s).ok()) {
                    // SAFETY: lazy unmount of our own mount point.
                    unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
                }
                let _ = fs::remove_dir(at);
                news.push(format!("{} was removed without ejecting", device));
            }
            stays
        });
        for device in now {
            if self.seen.contains_key(&device) || mounted_somewhere(&device) {
                continue;
            }
            let at = mount(&device, uid, gid);
            if at.is_some() {
                news.push(format!("{} is ready in File explorer", device));
            }
            self.seen.insert(device, at);
        }
        news
    }

    pub fn eject(&mut self, device: &str) -> String {
        let Some(slot) = self.seen.get_mut(device) else { return format!("{} is not mounted here", device) };
        let Some(at) = slot.clone() else { return format!("{} is not mounted", device) };
        match unmount(&at) {
            Ok(()) => {
                // Stays known, so it is not mounted again until it is plugged in anew.
                *slot = None;
                format!("{} can be removed now", device)
            }
            Err(e) => e,
        }
    }

    /// Mount a stick again after an eject or a format, as if it had just been plugged in.
    pub fn remount(&mut self, device: &str, uid: u32, gid: u32) -> String {
        if !removable().iter().any(|d| d == device) {
            return format!("{} is not a removable disk", device);
        }
        if mounted_somewhere(device) {
            return format!("{} is mounted already", device);
        }
        let at = mount(device, uid, gid);
        let said = if at.is_some() { format!("{} is ready in File explorer", device) } else { format!("{} has no filesystem that can be read", device) };
        self.seen.insert(device.to_string(), at);
        said
    }

    /// At logout: the next user gets them freshly.
    pub fn release(&mut self) {
        for at in self.seen.values().flatten() {
            let _ = unmount(at);
        }
        self.seen.clear();
    }
}
