//! What hardware is present, to explain why there is no wireless adapter.

use std::fs;
use std::path::Path;

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap_or_default().trim().to_string()
}

fn driver(dir: &Path) -> Option<String> {
    let link = fs::read_link(dir.join("driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// Wireless PCI cards and all plugged-in USB devices, one line each.
pub fn list() -> String {
    let mut lines = Vec::new();
    for dir in fs::read_dir("/sys/bus/pci/devices").into_iter().flatten().flatten() {
        let dir = dir.path();
        // Class 0x0280: network controller other than Ethernet.
        if read(&dir, "class").starts_with("0x0280") {
            let id = |f| read(&dir, f).trim_start_matches("0x").to_string();
            lines.push(format!(
                "  PCI {}:{}  driver: {}",
                id("vendor"),
                id("device"),
                driver(&dir).unwrap_or_else(|| "none".into())
            ));
        }
    }
    for dir in fs::read_dir("/sys/bus/usb/devices").into_iter().flatten().flatten() {
        let path = dir.path();
        let vendor = read(&path, "idVendor");
        // 1d6b: the controllers' own root hubs.
        if vendor.is_empty() || vendor == "1d6b" {
            continue;
        }
        let name = dir.file_name().to_string_lossy().into_owned();
        // Drivers bind to the device's interfaces, such as 1-1:1.0.
        let bound = driver(&path.join(format!("{}:1.0", name)));
        lines.push(format!(
            "  USB {}:{}  driver: {}  {}",
            vendor,
            read(&path, "idProduct"),
            bound.unwrap_or_else(|| "none".into()),
            read(&path, "product").chars().filter(|c| !c.is_control()).collect::<String>()
        ));
    }
    lines.sort();
    lines.join("\n")
}
