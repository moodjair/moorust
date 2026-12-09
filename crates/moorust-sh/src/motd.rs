//! The short introduction shown by login shells.

use std::ffi::CStr;
use std::fs;
use std::net::Ipv4Addr;

/// "eth0 192.168.1.5" for every configured interface except loopback.
fn addresses() -> Vec<String> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list that is walked once and then freed.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while let Some(i) = at.as_ref() {
            at = i.ifa_next;
            let Some(address) = i.ifa_addr.as_ref() else {
                continue;
            };
            if i32::from(address.sa_family) != libc::AF_INET {
                continue;
            }
            let name = CStr::from_ptr(i.ifa_name).to_string_lossy();
            if name == "lo" {
                continue;
            }
            let v4 = &*i.ifa_addr.cast::<libc::sockaddr_in>();
            let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
            out.push(format!("{} {}", name, ip));
        }
        libc::freeifaddrs(list);
    }
    out
}

pub fn show() {
    let Ok(text) = fs::read_to_string("/etc/motd") else {
        return;
    };
    let release = rustix::system::uname().release().to_string_lossy().into_owned();
    println!("\n\x1b[1;32mSelamat datang di MooRust OS\x1b[0m (Linux {})\n", release);
    let network = addresses();
    println!(
        "  IP       : {}",
        if network.is_empty() { "belum ada".into() } else { network.join(", ") }
    );
    let persistent = fs::read_to_string("/proc/mounts")
        .is_ok_and(|m| m.lines().any(|l| l.split(' ').nth(1) == Some("/data")));
    println!(
        "  Simpanan : {}\n",
        if persistent {
            "permanen (/data, /etc, /root)"
        } else {
            "\x1b[33mhanya RAM, hilang saat reboot\x1b[0m"
        }
    );
    println!("{}", text);
}
