//! HID over GATT (HOGP): what most LE keyboards and mice speak. We are the GATT client:
//! read the report map, ask for input report notifications, and pass the reports to a
//! uhid device. The keyboard lights go the other way. One thread per connected device.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::att::{self, Characteristic, Failure, Gatt};
use crate::l2cap;
use crate::log;
use crate::mgmt::{Addr, AddrType};
use crate::uhid;

const UUID_HID_SERVICE: u16 = 0x1812;
const UUID_DEVICE_INFO: u16 = 0x180A;
const UUID_PNP_ID: u16 = 0x2A50;
const UUID_HID_INFO: u16 = 0x2A4A;
const UUID_REPORT_MAP: u16 = 0x2A4B;
const UUID_REPORT: u16 = 0x2A4D;

/// One per kind of device in a combined one; more is not a keyboard or a mouse.
const MAX_HID_SERVICES: usize = 4;
/// For everything from the first request to the last: a slow or endless device is let go.
const SETUP_TIME: Duration = Duration::from_secs(60);

fn hid_services(services: &[att::Service]) -> Result<Vec<&att::Service>, String> {
    let found: Vec<_> = services.iter().filter(|s| s.uuid == Some(UUID_HID_SERVICE)).collect();
    if found.len() > MAX_HID_SERVICES {
        return Err(format!("the device has {} HID services (at most {})", found.len(), MAX_HID_SERVICES));
    }
    Ok(found)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub handle: u16,
    pub props: u8,
    pub id: u8,
    /// uhid's numbering: 0 feature, 1 output, 2 input.
    pub rtype: u8,
    pub ccc: Option<u16>,
}

/// Report Reference values say 1 input, 2 output, 3 feature.
pub fn report_type(reference: u8) -> Option<u8> {
    match reference {
        1 => Some(uhid::INPUT_REPORT),
        2 => Some(uhid::OUTPUT_REPORT),
        3 => Some(uhid::FEATURE_REPORT),
        _ => None,
    }
}

/// An input report as the HID driver wants it: the report number first when the device
/// numbers its reports (GATT leaves it out, the characteristic says which it is).
pub fn input_bytes(numbered: bool, id: u8, value: &[u8]) -> Vec<u8> {
    if numbered && id != 0 {
        [&[id][..], value].concat()
    } else {
        value.to_vec()
    }
}

/// The report number and the bytes to write for data from the HID driver.
pub fn split_output(numbered: bool, data: &[u8]) -> (u8, &[u8]) {
    match data.split_first() {
        Some((&id, rest)) if numbered => (id, rest),
        _ => (0, data),
    }
}

struct Instance {
    reports: Vec<Report>,
    numbered: bool,
    device: uhid::Device,
}

impl Instance {
    fn find(&self, id: u8, rtype: u8) -> Option<&Report> {
        self.reports.iter().find(|r| r.rtype == rtype && (r.id == id || !self.numbered))
    }
}

fn fail(e: Failure) -> String {
    e.to_string()
}

/// Everything about one HID service: its report map and its reports.
fn read_service(gatt: &mut Gatt, service: &att::Service) -> Result<(Vec<u8>, Vec<Report>, u8), String> {
    let chars = gatt.characteristics(service).map_err(fail)?;
    let mut map = Vec::new();
    let mut reports = Vec::new();
    let mut country = 0;
    for (k, c) in chars.iter().enumerate() {
        // A characteristic's descriptors sit between its value and the next declaration.
        let end = chars.get(k + 1).map_or(service.end, |n: &Characteristic| n.decl.saturating_sub(1));
        match c.uuid {
            Some(UUID_REPORT_MAP) => map = gatt.read_long(c.value).map_err(|e| format!("report map: {}", e))?,
            Some(UUID_HID_INFO) => country = gatt.read_long(c.value).ok().and_then(|v| v.get(2).copied()).unwrap_or(0),
            Some(UUID_REPORT) => {
                let mut report = Report { handle: c.value, props: c.props, id: 0, rtype: uhid::INPUT_REPORT, ccc: None };
                for (handle, kind) in gatt.descriptors(c.value.saturating_add(1), end).map_err(fail)? {
                    match kind {
                        Some(att::UUID_CCC) => report.ccc = Some(handle),
                        Some(att::UUID_REPORT_REFERENCE) => {
                            let r = gatt.read_long(handle).map_err(|e| format!("report reference: {}", e))?;
                            report.id = *r.first().unwrap_or(&0);
                            report.rtype = r.get(1).and_then(|&t| report_type(t)).unwrap_or(uhid::INPUT_REPORT);
                        }
                        _ => {}
                    }
                }
                reports.push(report);
            }
            _ => {}
        }
    }
    if map.is_empty() {
        return Err("the device has no report map".into());
    }
    Ok((map, reports, country))
}

/// Vendor, product and version from the Device Information service, if it has a PnP ID.
fn pnp(gatt: &mut Gatt, services: &[att::Service]) -> (u32, u32, u32) {
    let Some(s) = services.iter().find(|s| s.uuid == Some(UUID_DEVICE_INFO)) else { return (0, 0, 0) };
    let Ok(chars) = gatt.characteristics(s) else { return (0, 0, 0) };
    let Some(c) = chars.iter().find(|c| c.uuid == Some(UUID_PNP_ID)) else { return (0, 0, 0) };
    match gatt.read_long(c.value) {
        Ok(v) if v.len() >= 7 => {
            let n = |i: usize| u16::from_le_bytes([v[i], v[i + 1]]) as u32;
            (n(1), n(3), n(5))
        }
        _ => (0, 0, 0),
    }
}

/// Connect to an LE HID device and run it until the link goes. `ready` hears once
/// whether it came up.
pub fn run(addr: Addr, kind: AddrType, name: &str, adapter: Addr, ready: impl FnOnce(Result<String, String>)) -> Result<(), String> {
    let mut ready = Some(ready);
    let mut tell = |r: Result<String, String>| {
        if let Some(f) = ready.take() {
            f(r)
        }
    };
    let result = session(addr, kind, name, adapter, &mut tell);
    if let Err(e) = &result {
        tell(Err(e.clone()));
    }
    result
}

fn session(addr: Addr, kind: AddrType, name: &str, adapter: Addr, tell: &mut dyn FnMut(Result<String, String>)) -> Result<(), String> {
    log(&format!("{}: opening GATT (LE {})", addr, kind.name()));
    // MEDIUM: the link is encrypted with the stored key before anything is read.
    let sock = l2cap::connect(addr, kind, 0, l2cap::CID_ATT, l2cap::SECURITY_MEDIUM, Duration::from_secs(30))?;
    let mut gatt = Gatt::new(sock);
    let deadline = Instant::now() + SETUP_TIME;
    gatt.deadline = Some(deadline);
    if let Err(e) = gatt.exchange_mtu() {
        log(&format!("{}: MTU exchange: {} (staying at 23)", addr, e));
    }
    let services = gatt.primary_services().map_err(fail)?;
    log(&format!("{}: {} services, MTU {}", addr, services.len(), gatt.mtu));
    let (vendor, product, version) = pnp(&mut gatt, &services);
    let mut instances = Vec::new();
    for s in hid_services(&services)? {
        let (map, reports, country) = read_service(&mut gatt, s)?;
        let numbered = uhid::has_report_ids(&map);
        log(&format!(
            "{}: HID service {:#06x}-{:#06x}: report map {} bytes, {} reports{}",
            addr,
            s.start,
            s.end,
            map.len(),
            reports.len(),
            if numbered { ", numbered" } else { "" }
        ));
        for r in &reports {
            log(&format!("{}:   report handle {:#06x} id {} type {} notify {:?}", addr, r.handle, r.id, r.rtype, r.ccc));
        }
        let device = uhid::Device::create(&uhid::Create {
            name,
            phys: &adapter.to_string().to_lowercase(),
            uniq: &addr.to_string().to_lowercase(),
            descriptor: &map,
            vendor,
            product,
            version,
            country: country as u32,
        })?;
        instances.push(Instance { reports, numbered, device });
    }
    if instances.is_empty() {
        return Err("the device has no HID service".into());
    }
    // Ask for input reports.
    for i in &instances {
        for r in i.reports.iter().filter(|r| r.rtype == uhid::INPUT_REPORT) {
            if let Some(ccc) = r.ccc {
                if let Err(e) = gatt.write(ccc, &[1, 0], true) {
                    log(&format!("{}: notifications for report {}: {}", addr, r.id, e));
                }
            }
        }
    }
    if Instant::now() >= deadline {
        return Err("the device took too long to set up".into());
    }
    gatt.deadline = None;
    let text = format!("{} works as an input device", name);
    log(&format!("{}: {}", addr, text));
    tell(Ok(text));
    serve(&mut gatt, &mut instances)
}

fn deliver(instances: &mut [Instance], handle: u16, value: &[u8]) {
    for i in instances.iter_mut() {
        if let Some(r) = i.reports.iter().find(|r| r.handle == handle && r.rtype == uhid::INPUT_REPORT) {
            let bytes = input_bytes(i.numbered, r.id, value);
            let _ = i.device.send(&uhid::input2(&bytes));
        }
    }
}

/// Pass reports both ways until the link drops.
fn serve(gatt: &mut Gatt, instances: &mut [Instance]) -> Result<(), String> {
    loop {
        while let Some((handle, value)) = gatt.pending.pop_front() {
            deliver(instances, handle, &value);
        }
        let mut fds = vec![libc::pollfd { fd: gatt.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        fds.extend(instances.iter().map(|i| libc::pollfd { fd: i.device.file.as_raw_fd(), events: libc::POLLIN, revents: 0 }));
        // SAFETY: valid pollfds for their count.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            continue;
        }
        if fds[0].revents != 0 {
            if let Some((handle, value)) = gatt.incoming(Some(Duration::ZERO)).map_err(fail)? {
                deliver(instances, handle, &value);
            }
        }
        for k in 0..instances.len() {
            if fds[k + 1].revents == 0 {
                continue;
            }
            let Some(request) = instances[k].device.read()? else { continue };
            let numbered = instances[k].numbered;
            match request {
                uhid::Request::Output { rtype, data } => {
                    let (id, bytes) = split_output(numbered, &data);
                    if let Some(r) = instances[k].find(id, if rtype == uhid::FEATURE_REPORT { rtype } else { uhid::OUTPUT_REPORT }).cloned() {
                        let answer = r.props & att::PROP_WRITE_NO_RSP == 0;
                        if let Err(e) = gatt.write(r.handle, bytes, answer) {
                            log(&format!("output report {}: {}", id, e));
                        }
                    }
                }
                uhid::Request::GetReport { id, number, rtype } => {
                    let found = instances[k].find(number, rtype).cloned();
                    let reply = match found.map(|r| gatt.read_long(r.handle)) {
                        Some(Ok(v)) => uhid::get_report_reply(id, 0, &input_bytes(numbered, number, &v)),
                        _ => uhid::get_report_reply(id, libc::EIO as u16, &[]),
                    };
                    instances[k].device.send(&reply)?;
                }
                uhid::Request::SetReport { id, number, rtype, data } => {
                    let (_, bytes) = split_output(numbered, &data);
                    let found = instances[k].find(number, rtype).cloned();
                    let ok = found.is_some_and(|r| gatt.write(r.handle, bytes, true).is_ok());
                    instances[k].device.send(&uhid::set_report_reply(id, if ok { 0 } else { libc::EIO as u16 }))?;
                }
                uhid::Request::Other(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn few_hid_services() {
        let s = att::Service { start: 1, end: 2, uuid: Some(UUID_HID_SERVICE) };
        assert_eq!(hid_services(&vec![s.clone(); MAX_HID_SERVICES]).unwrap().len(), MAX_HID_SERVICES);
        assert!(hid_services(&vec![s; MAX_HID_SERVICES + 1]).is_err());
    }

    #[test]
    fn report_numbers() {
        assert_eq!(input_bytes(true, 2, &[0, 0, 4]), vec![2, 0, 0, 4]);
        assert_eq!(input_bytes(false, 2, &[0, 0, 4]), vec![0, 0, 4]);
        assert_eq!(input_bytes(true, 0, &[7]), vec![7]);
        assert_eq!(split_output(true, &[1, 0x02]), (1, &[0x02][..]));
        assert_eq!(split_output(false, &[0x02]), (0, &[0x02][..]));
        assert_eq!(report_type(1), Some(uhid::INPUT_REPORT));
        assert_eq!(report_type(2), Some(uhid::OUTPUT_REPORT));
        assert_eq!(report_type(3), Some(uhid::FEATURE_REPORT));
        assert_eq!(report_type(9), None);
    }
}
