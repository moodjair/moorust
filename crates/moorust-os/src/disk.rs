//! Block devices and mounts.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;

pub fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong) -> Result<(), String> {
    fs::create_dir_all(target).map_err(|e| format!("{}: {}", target, e))?;
    let c = |s: &str| CString::new(s).map_err(|_| "path contains NUL".to_string());
    let (s, t, k) = (c(source)?, c(target)?, c(kind)?);
    // SAFETY: all pointers are NUL-terminated strings that outlive the call.
    let r = unsafe { libc::mount(s.as_ptr(), t.as_ptr(), k.as_ptr(), flags, std::ptr::null()) };
    if r != 0 {
        return Err(format!("mount {}: {}", source, io::Error::last_os_error()));
    }
    Ok(())
}

/// A mounted filesystem that is released when dropped.
pub struct Mounted(pub String);

impl Mounted {
    pub fn new(source: &str, target: &str, kind: &str, flags: libc::c_ulong) -> Result<Self, String> {
        mount(source, target, kind, flags)?;
        Ok(Mounted(target.to_string()))
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // SAFETY: sync takes no arguments; umount2 gets a NUL-terminated path.
        unsafe {
            libc::sync();
            if let Ok(t) = CString::new(self.0.as_str()) {
                libc::umount2(t.as_ptr(), 0);
            }
        }
    }
}

pub fn block_devices() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/block")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().map(|n| format!("/dev/{}", n)).collect()
}

pub fn read_at(device: &str, offset: u64, length: usize) -> Option<Vec<u8>> {
    let mut f = fs::File::open(device).ok()?;
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0; length];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// /dev/sda -> /dev/sda2, /dev/nvme0n1 -> /dev/nvme0n1p2
pub fn partition(disk: &str, number: u32) -> String {
    let gap = if disk.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
    format!("{}{}{}", disk, gap, number)
}

pub fn size_in_bytes(file: &fs::File) -> Result<u64, String> {
    let mut f = file;
    f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())
}

/// Ask the kernel to read the new partition table.
pub fn reread_partitions(file: &fs::File) -> Result<(), String> {
    const BLKRRPART: libc::c_int = 0x125f;
    // SAFETY: this ioctl takes no argument.
    if unsafe { libc::ioctl(file.as_raw_fd(), BLKRRPART as _) } != 0 {
        return Err(format!(
            "the kernel did not accept the new partition table: {} (is the disk in use?)",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_names() {
        assert_eq!(partition("/dev/vda", 2), "/dev/vda2");
        assert_eq!(partition("/dev/nvme0n1", 3), "/dev/nvme0n1p3");
    }
}
