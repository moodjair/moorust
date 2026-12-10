//! Server limits and kernel settings, applied before any service starts.

use std::fs;

const OPEN_FILES: libc::rlim_t = 65536;
const SYSCTL_CONF: &str = "/etc/sysctl.conf";

/// `a.b.c = value` lines as (path under /proc/sys, value).
fn parse(text: &str) -> impl Iterator<Item = (String, &str)> {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.starts_with(['#', ';']) {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        let path = key.trim().replace('.', "/");
        // Stay inside /proc/sys.
        let safe = !path.is_empty() && !path.split('/').any(|p| p.is_empty());
        safe.then(|| (path, value.trim()))
    })
}

pub fn apply() {
    let limit = libc::rlimit {
        rlim_cur: OPEN_FILES,
        rlim_max: OPEN_FILES,
    };
    // SAFETY: passes a pointer to a live struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        eprintln!("[init] cannot raise the open file limit");
    }
    let text = fs::read_to_string(SYSCTL_CONF).unwrap_or_default();
    for (path, value) in parse(&text) {
        if let Err(e) = fs::write(format!("/proc/sys/{}", path), value) {
            eprintln!("[init] sysctl {}: {}", path.replace('/', "."), e);
        }
    }    quiet_corrected_pcie_errors();
}

/// Errors that PCIe corrected by itself are logged for every one; a flaky device (such as
/// the card reader of some NUCs) then fills the kernel's log within minutes, hiding what
/// matters. At most one such line per device per hour (kernels that have the setting).
/// New installations also boot with pci=noaer.
fn quiet_corrected_pcie_errors() {
    for device in fs::read_dir("/sys/bus/pci/devices").into_iter().flatten().flatten() {
        let aer = device.path().join("aer");
        if aer.join("correctable_ratelimit_burst").exists() {
            let _ = fs::write(aer.join("correctable_ratelimit_interval_ms"), "3600000");
            let _ = fs::write(aer.join("correctable_ratelimit_burst"), "1");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctl_lines() {
        let got: Vec<_> = parse("# c\n a.b = 1 2 \nbad\n../etc = x\n.x = 1\n").collect();
        assert_eq!(got, [("a/b".to_string(), "1 2")]);
    }
}
