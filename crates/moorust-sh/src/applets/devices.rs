//! `lsusb`, `lspci` and `hwclock`: the hardware as the kernel describes it in /sys.
//!
//! There is no usb.ids or pci.ids database in the image (they are several megabytes), so
//! names come from the USB devices' own descriptor strings and from a short built-in list
//! of common vendors and device classes; anything else shows as its number, as lspci does.

use std::fs;
use std::path::Path;

use super::Opts;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "lsusb" => lsusb(args),
        "lspci" => lspci(args),
        "hwclock" => hwclock(args),
        _ => return None,
    })
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn hex(p: &Path) -> u32 {
    u32::from_str_radix(read(p).trim_start_matches("0x"), 16).unwrap_or(0)
}

/// The last part of a symlink, e.g. the driver bound to a device.
fn link_name(p: &Path) -> Option<String> {
    fs::read_link(p).ok()?.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// PCI vendors (lspci's spelling).
const PCI_VENDORS: &[(u32, &str)] = &[
    (0x8086, "Intel Corporation"),
    (0x1022, "Advanced Micro Devices, Inc. [AMD]"),
    (0x1002, "Advanced Micro Devices, Inc. [AMD/ATI]"),
    (0x10de, "NVIDIA Corporation"),
    (0x10ec, "Realtek Semiconductor Co., Ltd."),
    (0x14e4, "Broadcom Inc. and subsidiaries"),
    (0x168c, "Qualcomm Atheros"),
    (0x17cb, "Qualcomm Technologies, Inc"),
    (0x14c3, "MEDIATEK Corp."),
    (0x144d, "Samsung Electronics Co Ltd"),
    (0x2646, "Kingston Technology Company, Inc."),
    (0x15b7, "Sandisk Corp"),
    (0x1c5c, "SK hynix"),
    (0x1987, "Phison Electronics Corporation"),
    (0x126f, "Silicon Motion, Inc."),
    (0x1e0f, "KIOXIA Corporation"),
    (0x1344, "Micron Technology Inc"),
    (0xc0a9, "Micron/Crucial Technology"),
    (0x1cc1, "ADATA Technology Co., Ltd."),
    (0x1b4b, "Marvell Technology Group Ltd."),
    (0x1b21, "ASMedia Technology Inc."),
    (0x1912, "Renesas Technology Corp."),
    (0x1106, "VIA Technologies, Inc."),
    (0x1217, "O2 Micro, Inc."),
    (0x1180, "Ricoh Co Ltd"),
    (0x10b5, "PLX Technology, Inc."),
    (0x15b3, "Mellanox Technologies"),
    (0x1d0f, "Amazon.com, Inc."),
    (0x1af4, "Red Hat, Inc."),
    (0x1b36, "Red Hat, Inc."),
    (0x15ad, "VMware"),
    (0x80ee, "InnoTek Systemberatung GmbH"),
    (0x1414, "Microsoft Corporation"),
    (0x1ae0, "Google, Inc."),
    // Makers of whole machines: they appear as the "Subsystem" in lspci -k.
    (0x17aa, "Lenovo"),
    (0x1028, "Dell"),
    (0x103c, "Hewlett-Packard Company"),
    (0x1043, "ASUSTeK Computer Inc."),
    (0x1458, "Gigabyte Technology Co., Ltd"),
    (0x1462, "Micro-Star International Co., Ltd. [MSI]"),
    (0x1849, "ASRock Incorporation"),
    (0x1025, "Acer Incorporated [ALI]"),
    (0x106b, "Apple Inc."),
    (0x1d05, "Tongfang Hongkong Limited"),
    (0x8088, "Beijing Wangxun Technology Co., Ltd."),
];

/// USB vendors, used when a device has no manufacturer string.
const USB_VENDORS: &[(u32, &str)] = &[
    (0x1d6b, "Linux Foundation"),
    (0x8087, "Intel Corp."),
    (0x046d, "Logitech, Inc."),
    (0x045e, "Microsoft Corp."),
    (0x05ac, "Apple, Inc."),
    (0x04e8, "Samsung Electronics Co., Ltd"),
    (0x0bda, "Realtek Semiconductor Corp."),
    (0x0781, "SanDisk Corp."),
    (0x0951, "Kingston Technology"),
    (0x1058, "Western Digital Technologies, Inc."),
    (0x0bc2, "Seagate RSS LLC"),
    (0x152d, "JMicron Technology Corp."),
    (0x174c, "ASMedia Technology Inc."),
    (0x0cf3, "Qualcomm Atheros Communications"),
    (0x0e8d, "MediaTek Inc."),
    (0x148f, "Ralink Technology, Corp."),
    (0x2357, "TP-Link"),
    (0x0b05, "ASUSTek Computer, Inc."),
    (0x0846, "NetGear, Inc."),
    (0x13d3, "IMC Networks"),
    (0x18d1, "Google Inc."),
    (0x2717, "Xiaomi Inc."),
    (0x0930, "Toshiba Corp."),
    (0x1a86, "QinHeng Electronics"),
    (0x10c4, "Silicon Labs"),
    (0x0403, "Future Technology Devices International, Ltd"),
    (0x067b, "Prolific Technology, Inc."),
    (0x0627, "Adomax Technology Co., Ltd"),
    (0x2109, "VIA Labs, Inc."),
    (0x05e3, "Genesys Logic, Inc."),
    (0x04f2, "Chicony Electronics Co., Ltd"),
    (0x5986, "Bison Electronics Inc."),
    (0x8564, "Transcend Information, Inc."),
    (0x090c, "Silicon Motion, Inc. - Taiwan"),
];

fn vendor(table: &[(u32, &'static str)], id: u32) -> Option<&'static str> {
    table.iter().find(|v| v.0 == id).map(|v| v.1)
}

/// PCI classes: (class << 8 | subclass), then class alone (subclass 0xff marks "any").
const PCI_CLASSES: &[(u32, &str)] = &[
    (0x0000, "Non-VGA unclassified device"),
    (0x0001, "VGA compatible unclassified device"),
    (0x0100, "SCSI storage controller"),
    (0x0101, "IDE interface"),
    (0x0104, "RAID bus controller"),
    (0x0105, "ATA controller"),
    (0x0106, "SATA controller"),
    (0x0107, "Serial Attached SCSI controller"),
    (0x0108, "Non-Volatile memory controller"),
    (0x01ff, "Mass storage controller"),
    (0x0200, "Ethernet controller"),
    (0x0280, "Network controller"),
    (0x02ff, "Network controller"),
    (0x0300, "VGA compatible controller"),
    (0x0301, "XGA compatible controller"),
    (0x0302, "3D controller"),
    (0x03ff, "Display controller"),
    (0x0400, "Multimedia video controller"),
    (0x0401, "Multimedia audio controller"),
    (0x0403, "Audio device"),
    (0x04ff, "Multimedia controller"),
    (0x0500, "RAM memory"),
    (0x05ff, "Memory controller"),
    (0x0600, "Host bridge"),
    (0x0601, "ISA bridge"),
    (0x0604, "PCI bridge"),
    (0x0680, "Bridge"),
    (0x06ff, "Bridge"),
    (0x0700, "Serial controller"),
    (0x0703, "Modem"),
    (0x0780, "Communication controller"),
    (0x07ff, "Communication controller"),
    (0x0800, "PIC"),
    (0x0805, "SD Host controller"),
    (0x0806, "IOMMU"),
    (0x0880, "System peripheral"),
    (0x08ff, "Generic system peripheral"),
    (0x09ff, "Input device controller"),
    (0x0aff, "Docking station"),
    (0x0bff, "Processor"),
    (0x0c03, "USB controller"),
    (0x0c05, "SMBus"),
    (0x0c07, "IPMI Interface"),
    (0x0c80, "Serial bus controller"),
    (0x0cff, "Serial bus controller"),
    (0x0d11, "Bluetooth"),
    (0x0d80, "Wireless controller"),
    (0x0dff, "Wireless controller"),
    (0x0eff, "Intelligent controller"),
    (0x0fff, "Satellite communications controller"),
    (0x1000, "Network and computing encryption device"),
    (0x10ff, "Encryption controller"),
    (0x1180, "Signal processing controller"),
    (0x11ff, "Signal processing controller"),
    (0x12ff, "Processing accelerators"),
    (0x13ff, "Non-Essential Instrumentation"),
    (0xffff, "Unassigned class"),
];

pub fn pci_class(class: u32) -> String {
    let sub = class >> 8;
    PCI_CLASSES
        .iter()
        .find(|c| c.0 == sub)
        .or_else(|| PCI_CLASSES.iter().find(|c| c.0 == (sub & 0xff00) | 0xff))
        .map_or_else(|| format!("Class {:04x}", sub), |c| c.1.to_string())
}

const USB_CLASSES: &[(u32, &str)] = &[
    (0x01, "Audio"),
    (0x02, "Communications"),
    (0x03, "Human Interface Device"),
    (0x05, "Physical Interface Device"),
    (0x06, "Imaging"),
    (0x07, "Printer"),
    (0x08, "Mass Storage"),
    (0x09, "Hub"),
    (0x0a, "CDC Data"),
    (0x0b, "Chip/SmartCard"),
    (0x0d, "Content Security"),
    (0x0e, "Video"),
    (0x0f, "Personal Healthcare"),
    (0x10, "Audio/Video"),
    (0x11, "Billboard"),
    (0x12, "Type-C Bridge"),
    (0xdc, "Diagnostic"),
    (0xe0, "Wireless"),
    (0xef, "Miscellaneous Device"),
    (0xfe, "Application Specific Interface"),
    (0xff, "Vendor Specific Class"),
];

// ───────────── lsusb ─────────────

#[derive(Debug, Clone, Default)]
struct Usb {
    /// The sysfs name: usb1 (a root hub), 1-2, 1-2.4 ...
    name: String,
    bus: u32,
    dev: u32,
    vendor: u32,
    product: u32,
    manufacturer: String,
    product_name: String,
    speed: String,
    driver: String,
    max_child: String,
    /// (interface number, class, driver)
    interfaces: Vec<(u32, u32, String)>,
}

impl Usb {
    fn label(&self) -> String {
        let maker = if self.manufacturer.is_empty() { vendor(USB_VENDORS, self.vendor).unwrap_or("").to_string() } else { self.manufacturer.clone() };
        [maker, self.product_name.clone()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ")
    }

    /// The upstream device: 1-2.4 hangs off 1-2, 1-2 off usb1.
    fn parent(&self) -> Option<String> {
        if self.name.starts_with("usb") {
            return None;
        }
        match self.name.rsplit_once('.') {
            Some((up, _)) => Some(up.to_string()),
            None => Some(format!("usb{}", self.bus)),
        }
    }

    fn port(&self) -> u32 {
        self.name.rsplit(['.', '-']).next().and_then(|p| p.parse().ok()).unwrap_or(1)
    }
}

fn usb_devices(dir: &Path) -> Vec<Usb> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else { return out };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // Interfaces (1-2:1.0) are read as part of their device.
        if name.contains(':') {
            continue;
        }
        let d = dir.join(&name);
        let mut u = Usb {
            bus: read(&d.join("busnum")).parse().unwrap_or(0),
            dev: read(&d.join("devnum")).parse().unwrap_or(0),
            vendor: hex(&d.join("idVendor")),
            product: hex(&d.join("idProduct")),
            manufacturer: read(&d.join("manufacturer")),
            product_name: read(&d.join("product")),
            speed: read(&d.join("speed")),
            // A root hub's own driver is the generic "usb"; lsusb names the controller's.
            driver: if name.starts_with("usb") { fs::canonicalize(&d).ok().and_then(|c| link_name(&c.join("../driver"))) } else { None }
                .or_else(|| link_name(&d.join("driver")))
                .unwrap_or_default(),
            max_child: read(&d.join("maxchild")),
            name,
            ..Usb::default()
        };
        for i in fs::read_dir(&d).into_iter().flatten().flatten() {
            let iname = i.file_name().to_string_lossy().into_owned();
            if iname.starts_with(&format!("{}:", u.name)) {
                let p = i.path();
                u.interfaces.push((hex(&p.join("bInterfaceNumber")), hex(&p.join("bInterfaceClass")), link_name(&p.join("driver")).unwrap_or_else(|| "[none]".into())));
            }
        }
        u.interfaces.sort();
        out.push(u);
    }
    out.sort_by_key(|u| (u.bus, u.dev));
    out
}

fn lsusb(args: &[String]) -> Res {
    let o = Opts::parse(args, "tv", "sd")?;
    let devs = usb_devices(Path::new("/sys/bus/usb/devices"));
    if devs.is_empty() {
        eprintln!("lsusb: no USB buses found (is a USB controller driver loaded? see lsmod)");
        return Ok(1);
    }
    if o.has('t') {
        for line in usb_tree(&devs) {
            println!("{}", line);
        }
        return Ok(0);
    }
    // `-d VENDOR:[PRODUCT]` and `-s [BUS:]DEVICE` pick devices, as in lsusb.
    let by_id = o.value('d').map(|v| {
        let (a, b) = v.split_once(':').unwrap_or((v, ""));
        (u32::from_str_radix(a, 16).ok(), u32::from_str_radix(b, 16).ok())
    });
    let by_slot = o.value('s').map(|v| {
        let (a, b) = v.rsplit_once(':').map_or(("", v), |(a, b)| (a, b));
        (a.parse::<u32>().ok(), b.parse::<u32>().ok())
    });
    let mut shown = 0;
    for u in &devs {
        if let Some((v, p)) = by_id {
            if v.is_some_and(|v| v != u.vendor) || p.is_some_and(|p| p != u.product) {
                continue;
            }
        }
        if let Some((b, d)) = by_slot {
            if b.is_some_and(|b| b != u.bus) || d.is_some_and(|d| d != u.dev) {
                continue;
            }
        }
        shown += 1;
        println!("Bus {:03} Device {:03}: ID {:04x}:{:04x} {}", u.bus, u.dev, u.vendor, u.product, u.label());
        if o.has('v') {
            for (n, class, driver) in &u.interfaces {
                println!("  Interface {}: {} (driver {})", n, usb_class(*class), driver);
            }
        }
    }
    Ok(if shown == 0 { 1 } else { 0 })
}

fn usb_class(class: u32) -> String {
    USB_CLASSES.iter().find(|c| c.0 == class).map_or_else(|| format!("[unknown {:02x}]", class), |c| c.1.to_string())
}

/// `lsusb -t`: each root hub and what is plugged into it, one line per interface.
fn usb_tree(devs: &[Usb]) -> Vec<String> {
    fn below(devs: &[Usb], parent: &str, depth: usize, out: &mut Vec<String>) {
        let mut kids: Vec<&Usb> = devs.iter().filter(|d| d.parent().as_deref() == Some(parent)).collect();
        kids.sort_by_key(|d| d.port());
        for d in kids {
            let indent = "    ".repeat(depth);
            if d.interfaces.is_empty() {
                out.push(format!("{}|__ Port {:03}: Dev {:03}, {}M", indent, d.port(), d.dev, d.speed));
            }
            for (n, class, driver) in &d.interfaces {
                out.push(format!("{}|__ Port {:03}: Dev {:03}, If {}, Class={}, Driver={}, {}M", indent, d.port(), d.dev, n, usb_class(*class), driver, d.speed));
            }
            below(devs, &d.name, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    for root in devs.iter().filter(|d| d.name.starts_with("usb")) {
        out.push(format!("/:  Bus {:03}.Port 001: Dev {:03}, Class=root_hub, Driver={}/{}p, {}M", root.bus, root.dev, root.driver, root.max_child, root.speed));
        below(devs, &root.name, 1, &mut out);
    }
    out
}

// ───────────── lspci ─────────────

#[derive(Debug, Clone, Default)]
struct Pci {
    slot: String,
    class: u32,
    vendor: u32,
    device: u32,
    sub_vendor: u32,
    sub_device: u32,
    revision: u32,
    driver: Option<String>,
    modalias: String,
}

fn pci_devices(dir: &Path) -> Vec<Pci> {
    let mut out: Vec<Pci> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let d = e.path();
            Pci {
                slot: e.file_name().to_string_lossy().into_owned(),
                class: hex(&d.join("class")),
                vendor: hex(&d.join("vendor")),
                device: hex(&d.join("device")),
                sub_vendor: hex(&d.join("subsystem_vendor")),
                sub_device: hex(&d.join("subsystem_device")),
                revision: hex(&d.join("revision")),
                driver: link_name(&d.join("driver")),
                modalias: read(&d.join("modalias")),
            }
        })
        .collect();
    out.sort_by(|a, b| a.slot.cmp(&b.slot));
    out
}

/// One lspci line. `numbers`: 0 names only, 1 numbers only (-n), 2 both (-nn).
fn pci_line(p: &Pci, numbers: u8, short_slot: bool) -> String {
    let slot = if short_slot { p.slot.strip_prefix("0000:").unwrap_or(&p.slot) } else { &p.slot };
    let rev = if p.revision != 0 { format!(" (rev {:02x})", p.revision) } else { String::new() };
    if numbers == 1 {
        return format!("{} {:04x}: {:04x}:{:04x}{}", slot, p.class >> 8, p.vendor, p.device, rev);
    }
    let class = pci_class(p.class);
    let Some(maker) = vendor(PCI_VENDORS, p.vendor) else {
        // An unknown vendor: lspci shows the pair of numbers instead.
        return format!("{} {}{}: Device {:04x}:{:04x}{}", slot, class, if numbers == 2 { format!(" [{:04x}]", p.class >> 8) } else { String::new() }, p.vendor, p.device, rev);
    };
    if numbers == 2 {
        format!("{} {} [{:04x}]: {} Device [{:04x}:{:04x}]{}", slot, class, p.class >> 8, maker, p.vendor, p.device, rev)
    } else {
        format!("{} {}: {} Device {:04x}{}", slot, class, maker, p.device, rev)
    }
}

fn lspci(args: &[String]) -> Res {
    let o = Opts::parse(args, "nkvD", "sd")?;
    let devs = pci_devices(Path::new("/sys/bus/pci/devices"));
    if devs.is_empty() {
        eprintln!("lspci: no PCI devices found");
        return Ok(1);
    }
    // `-n` numbers instead of names, `-nn` both.
    let n_count: usize = args.iter().filter(|a| a.starts_with('-') && !a.starts_with("--")).map(|a| a.matches('n').count()).sum();
    let numbers = match n_count {
        0 => 0,
        1 => 1,
        _ => 2,
    };
    // Like lspci, the domain is left out when every device is in domain 0000.
    let short = !o.has('D') && devs.iter().all(|d| d.slot.starts_with("0000:"));
    let modules = if o.has('k') || o.has('v') { Some(super::modules::alias_index()) } else { None };
    for p in &devs {
        if let Some(s) = o.value('s') {
            if !p.slot.ends_with(s) {
                continue;
            }
        }
        if let Some(d) = o.value('d') {
            let (v, dev) = d.split_once(':').unwrap_or((d, ""));
            if u32::from_str_radix(v, 16).is_ok_and(|v| v != p.vendor) || u32::from_str_radix(dev, 16).is_ok_and(|x| x != p.device) {
                continue;
            }
        }
        println!("{}", pci_line(p, numbers, short));
        if let Some(index) = &modules {
            if p.sub_vendor != 0 {
                let maker = vendor(PCI_VENDORS, p.sub_vendor);
                if let (0, Some(maker)) = (numbers, maker) {
                    println!("\tSubsystem: {} Device {:04x}", maker, p.sub_device);
                } else if numbers == 0 {
                    println!("\tSubsystem: Device {:04x}:{:04x}", p.sub_vendor, p.sub_device);
                } else {
                    let maker = maker.unwrap_or("Device");
                    println!("\tSubsystem: {} Device [{:04x}:{:04x}]", maker, p.sub_vendor, p.sub_device);
                }
            }
            if let Some(d) = &p.driver {
                println!("\tKernel driver in use: {}", d);
            }
            let names = index(&p.modalias);
            if !names.is_empty() {
                println!("\tKernel modules: {}", names.join(", "));
            }
        }
    }
    Ok(0)
}

// ───────────── hwclock ─────────────

/// `struct rtc_time` from <linux/rtc.h>: the same layout as the start of `struct tm`.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct RtcTime {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
}

// _IOR('p', 0x09, struct rtc_time) and _IOW('p', 0x0a, struct rtc_time); 36 = its size.
const RTC_RD_TIME: libc::c_ulong = (2 << 30) | (36 << 16) | ((b'p' as libc::c_ulong) << 8) | 0x09;
const RTC_SET_TIME: libc::c_ulong = (1 << 30) | (36 << 16) | ((b'p' as libc::c_ulong) << 8) | 0x0a;

/// Seconds since 1970 for a calendar time; `utc` false means the clock keeps local time.
fn rtc_to_secs(t: &RtcTime, utc: bool) -> i64 {
    // SAFETY: tm is plain data; timegm/mktime only read and normalise it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (tm.tm_sec, tm.tm_min, tm.tm_hour, tm.tm_mday, tm.tm_mon, tm.tm_year) = (t.sec, t.min, t.hour, t.mday, t.mon, t.year);
        tm.tm_isdst = -1;
        if utc {
            libc::timegm(&mut tm)
        } else {
            libc::mktime(&mut tm)
        }
    }
}

fn secs_to_rtc(secs: i64, utc: bool) -> RtcTime {
    // SAFETY: tm is filled by gmtime_r/localtime_r.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if utc {
            libc::gmtime_r(&secs, &mut tm);
        } else {
            libc::localtime_r(&secs, &mut tm);
        }
        RtcTime { sec: tm.tm_sec, min: tm.tm_min, hour: tm.tm_hour, mday: tm.tm_mday, mon: tm.tm_mon, year: tm.tm_year, wday: tm.tm_wday, yday: tm.tm_yday, isdst: 0 }
    }
}

fn hwclock(args: &[String]) -> Res {
    let (mut action, mut utc, mut device) = ("show", true, "/dev/rtc0".to_string());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-r" | "--show" | "--get" => action = "show",
            "-s" | "--hctosys" => action = "hctosys",
            "-w" | "--systohc" => action = "systohc",
            "-u" | "--utc" => utc = true,
            "-l" | "--localtime" => utc = false,
            "-f" | "--rtc" => device = it.next().ok_or("-f needs a device")?.clone(),
            s if s.starts_with("--rtc=") => device = s[6..].to_string(),
            _ => return Err("usage: hwclock [-r | -s | -w] [--utc | --localtime] [-f /dev/rtcN]".into()),
        }
    }
    // Without -u/-l, follow /etc/adjtime like util-linux: its third line says UTC or LOCAL.
    if !args.iter().any(|a| matches!(a.as_str(), "-u" | "--utc" | "-l" | "--localtime")) {
        utc = fs::read_to_string("/etc/adjtime").map_or(true, |t| t.lines().nth(2) != Some("LOCAL"));
    }
    let write = action == "systohc";
    let f = fs::OpenOptions::new().read(true).write(write).open(&device).map_err(|e| format!("{}: {}", device, e))?;
    use std::os::fd::AsRawFd;
    let mut t = RtcTime::default();
    if write {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        t = secs_to_rtc(now, utc);
        // SAFETY: the ioctl reads a struct rtc_time from a live value.
        if unsafe { libc::ioctl(f.as_raw_fd(), RTC_SET_TIME as _, &t) } != 0 {
            return Err(format!("cannot set the clock: {}", std::io::Error::last_os_error()));
        }
        return Ok(0);
    }
    // SAFETY: the ioctl fills a struct rtc_time we own.
    if unsafe { libc::ioctl(f.as_raw_fd(), RTC_RD_TIME as _, &mut t) } != 0 {
        return Err(format!("cannot read the clock: {}", std::io::Error::last_os_error()));
    }
    let secs = rtc_to_secs(&t, utc);
    if action == "hctosys" {
        let ts = libc::timespec { tv_sec: secs as _, tv_nsec: 0 };
        // SAFETY: passes a pointer to a live timespec.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
            return Err(format!("cannot set the system time: {}", std::io::Error::last_os_error()));
        }
        return Ok(0);
    }
    println!("{}", super::fmt_time(secs, "%Y-%m-%d %H:%M:%S%z"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("moorust-devices-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn files(dir: &Path, pairs: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        for (k, v) in pairs {
            fs::write(dir.join(k), format!("{}\n", v)).unwrap();
        }
    }

    #[test]
    fn usb_listing_and_tree() {
        let top = tmp("usb");
        let (sys, drivers) = (top.join("devices"), top.join("drivers"));
        for d in ["hub", "usbhid", "usb-storage", "xhci_hcd"] {
            fs::create_dir_all(drivers.join(d)).unwrap();
        }
        fs::create_dir_all(&sys).unwrap();
        // The root hub sits under its controller, whose driver lsusb -t names.
        let ctrl = top.join("pci/0000:00:14.0");
        files(&ctrl.join("usb1"), &[("busnum", "1"), ("devnum", "1"), ("idVendor", "1d6b"), ("idProduct", "0002"), ("manufacturer", "Linux 7.0 xhci-hcd"), ("product", "xHCI Host Controller"), ("speed", "480"), ("maxchild", "4")]);
        std::os::unix::fs::symlink(drivers.join("xhci_hcd"), ctrl.join("driver")).unwrap();
        std::os::unix::fs::symlink(drivers.join("hub"), ctrl.join("usb1/driver")).unwrap();
        std::os::unix::fs::symlink(ctrl.join("usb1"), sys.join("usb1")).unwrap();
        files(&sys.join("1-2"), &[("busnum", "1"), ("devnum", "3"), ("idVendor", "0781"), ("idProduct", "5581"), ("product", "Ultra"), ("speed", "480")]);
        files(&sys.join("1-2/1-2:1.0"), &[("bInterfaceNumber", "00"), ("bInterfaceClass", "08")]);
        std::os::unix::fs::symlink(drivers.join("usb-storage"), sys.join("1-2/1-2:1.0/driver")).unwrap();
        files(&sys.join("1-1"), &[("busnum", "1"), ("devnum", "2"), ("idVendor", "046d"), ("idProduct", "c52b"), ("manufacturer", "Logitech"), ("product", "USB Receiver"), ("speed", "12")]);
        files(&sys.join("1-1/1-1:1.0"), &[("bInterfaceNumber", "00"), ("bInterfaceClass", "03")]);
        files(&sys.join("1-1:1.0"), &[]); // the interface also appears at the top: skipped
        let devs = usb_devices(&sys);
        let lines: Vec<String> = devs.iter().map(|u| format!("Bus {:03} Device {:03}: ID {:04x}:{:04x} {}", u.bus, u.dev, u.vendor, u.product, u.label())).collect();
        assert_eq!(lines, [
            "Bus 001 Device 001: ID 1d6b:0002 Linux 7.0 xhci-hcd xHCI Host Controller",
            "Bus 001 Device 002: ID 046d:c52b Logitech USB Receiver",
            // No manufacturer string: the built-in vendor name.
            "Bus 001 Device 003: ID 0781:5581 SanDisk Corp. Ultra",
        ]);
        assert_eq!(usb_tree(&devs), [
            "/:  Bus 001.Port 001: Dev 001, Class=root_hub, Driver=xhci_hcd/4p, 480M",
            "    |__ Port 001: Dev 002, If 0, Class=Human Interface Device, Driver=[none], 12M",
            "    |__ Port 002: Dev 003, If 0, Class=Mass Storage, Driver=usb-storage, 480M",
        ]);
        let _ = fs::remove_dir_all(&top);
    }

    #[test]
    fn pci_listing() {
        let sys = tmp("pci");
        files(&sys.join("0000:00:02.0"), &[("class", "0x030000"), ("vendor", "0x8086"), ("device", "0x46a6"), ("revision", "0x0c"), ("subsystem_vendor", "0x17aa"), ("subsystem_device", "0x3803")]);
        files(&sys.join("0000:01:00.0"), &[("class", "0x010802"), ("vendor", "0x144d"), ("device", "0xa80a"), ("revision", "0x00")]);
        files(&sys.join("0000:00:1f.3"), &[("class", "0x040380"), ("vendor", "0xabcd"), ("device", "0x0001"), ("revision", "0x01")]);
        let d = pci_devices(&sys);
        let lines: Vec<String> = d.iter().map(|p| pci_line(p, 0, true)).collect();
        assert_eq!(lines, [
            "00:02.0 VGA compatible controller: Intel Corporation Device 46a6 (rev 0c)",
            "00:1f.3 Audio device: Device abcd:0001 (rev 01)",
            "01:00.0 Non-Volatile memory controller: Samsung Electronics Co Ltd Device a80a",
        ]);
        assert_eq!(pci_line(&d[0], 2, true), "00:02.0 VGA compatible controller [0300]: Intel Corporation Device [8086:46a6] (rev 0c)");
        assert_eq!(pci_line(&d[0], 1, false), "0000:00:02.0 0300: 8086:46a6 (rev 0c)");
        assert_eq!(pci_class(0x0c0330), "USB controller");
        assert_eq!(pci_class(0x0c0999), "Serial bus controller", "unknown subclass: the class name");
        assert_eq!(pci_class(0x770000), "Class 7700");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn rtc_conversion() {
        assert_eq!(RTC_RD_TIME, 0x8024_7009);
        assert_eq!(RTC_SET_TIME, 0x4024_700a);
        assert_eq!(std::mem::size_of::<RtcTime>(), 36);
        // 2026-12-10 14:30:05 UTC
        let t = RtcTime { sec: 5, min: 30, hour: 14, mday: 10, mon: 11, year: 126, ..RtcTime::default() };
        assert_eq!(rtc_to_secs(&t, true), 1_796_913_005);
        let back = secs_to_rtc(1_796_913_005, true);
        assert_eq!((back.year, back.mon, back.mday, back.hour, back.min, back.sec), (126, 11, 10, 14, 30, 5));
    }
}
