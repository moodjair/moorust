//! /dev/uhid: HID devices run from user space. For LE keyboards and mice the kernel has
//! no HID-over-GATT driver, so we read the device's reports over GATT and hand them to
//! uhid; from there the normal HID drivers (hid-generic, hid-playstation...) take over.
//! struct uhid_event is packed: a u32 type, then the request.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;

pub const OUTPUT: u32 = 6;
pub const GET_REPORT: u32 = 9;
pub const GET_REPORT_REPLY: u32 = 10;
pub const CREATE2: u32 = 11;
pub const INPUT2: u32 = 12;
pub const SET_REPORT: u32 = 13;
pub const SET_REPORT_REPLY: u32 = 14;

pub const DATA_MAX: usize = 4096;
/// sizeof(struct uhid_event): the type and the largest request, uhid_create2_req.
pub const EVENT_SIZE: usize = 4 + 276 + DATA_MAX;
pub const BUS_BLUETOOTH: u16 = 5;

/// Report types, as uhid numbers them.
pub const FEATURE_REPORT: u8 = 0;
pub const OUTPUT_REPORT: u8 = 1;
pub const INPUT_REPORT: u8 = 2;

pub struct Create<'a> {
    pub name: &'a str,
    pub phys: &'a str,
    pub uniq: &'a str,
    pub descriptor: &'a [u8],
    pub vendor: u32,
    pub product: u32,
    pub version: u32,
    pub country: u32,
}

fn put(buf: &mut [u8], at: usize, text: &str, room: usize) {
    for (d, s) in buf[at..at + room - 1].iter_mut().zip(text.bytes()) {
        *d = s;
    }
}

/// UHID_CREATE2: name 128, phys 64, uniq 64, rd_size, bus, vendor, product, version,
/// country, then the report descriptor.
pub fn create2(c: &Create) -> Vec<u8> {
    let mut b = vec![0u8; EVENT_SIZE];
    b[..4].copy_from_slice(&CREATE2.to_ne_bytes());
    put(&mut b, 4, c.name, 128);
    put(&mut b, 132, c.phys, 64);
    put(&mut b, 196, c.uniq, 64);
    let size = c.descriptor.len().min(DATA_MAX);
    b[260..262].copy_from_slice(&(size as u16).to_ne_bytes());
    b[262..264].copy_from_slice(&BUS_BLUETOOTH.to_ne_bytes());
    b[264..268].copy_from_slice(&c.vendor.to_ne_bytes());
    b[268..272].copy_from_slice(&c.product.to_ne_bytes());
    b[272..276].copy_from_slice(&c.version.to_ne_bytes());
    b[276..280].copy_from_slice(&c.country.to_ne_bytes());
    b[280..280 + size].copy_from_slice(&c.descriptor[..size]);
    b
}

/// UHID_INPUT2: one input report, as the HID driver expects it (report ID first, if
/// the device numbers its reports).
pub fn input2(report: &[u8]) -> Vec<u8> {
    let size = report.len().min(DATA_MAX);
    let mut b = INPUT2.to_ne_bytes().to_vec();
    b.extend((size as u16).to_ne_bytes());
    b.extend(&report[..size]);
    b
}

pub fn get_report_reply(id: u32, error: u16, data: &[u8]) -> Vec<u8> {
    let size = data.len().min(DATA_MAX);
    let mut b = GET_REPORT_REPLY.to_ne_bytes().to_vec();
    b.extend(id.to_ne_bytes());
    b.extend(error.to_ne_bytes());
    b.extend((size as u16).to_ne_bytes());
    b.extend(&data[..size]);
    b
}

pub fn set_report_reply(id: u32, error: u16) -> Vec<u8> {
    let mut b = SET_REPORT_REPLY.to_ne_bytes().to_vec();
    b.extend(id.to_ne_bytes());
    b.extend(error.to_ne_bytes());
    b
}

/// What the kernel asks of us.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// Data for the device, such as the keyboard lights: report type and bytes.
    Output { rtype: u8, data: Vec<u8> },
    GetReport { id: u32, number: u8, rtype: u8 },
    SetReport { id: u32, number: u8, rtype: u8, data: Vec<u8> },
    Other(u32),
}

pub fn decode(b: &[u8]) -> Option<Request> {
    let u32_at = |i: usize| b.get(i..i + 4).map(|x| u32::from_ne_bytes(x.try_into().unwrap()));
    let u16_at = |i: usize| b.get(i..i + 2).map(|x| u16::from_ne_bytes([x[0], x[1]]) as usize);
    Some(match u32_at(0)? {
        OUTPUT => {
            let size = u16_at(4 + DATA_MAX)?.min(DATA_MAX);
            Request::Output { rtype: *b.get(4 + DATA_MAX + 2)?, data: b.get(4..4 + size)?.to_vec() }
        }
        GET_REPORT => Request::GetReport { id: u32_at(4)?, number: *b.get(8)?, rtype: *b.get(9)? },
        SET_REPORT => {
            let size = u16_at(10)?.min(DATA_MAX);
            Request::SetReport { id: u32_at(4)?, number: *b.get(8)?, rtype: *b.get(9)?, data: b.get(12..12 + size)?.to_vec() }
        }
        other => Request::Other(other),
    })
}

/// Whether a report descriptor numbers its reports (has a Report ID item): then every
/// report starts with its number.
pub fn has_report_ids(descriptor: &[u8]) -> bool {
    let mut i = 0;
    while i < descriptor.len() {
        let prefix = descriptor[i];
        if prefix == 0xFE {
            // A long item: size in the next byte, plus the tag byte.
            let size = *descriptor.get(i + 1).unwrap_or(&0) as usize;
            i += 3 + size;
            continue;
        }
        let size = [0, 1, 2, 4][(prefix & 3) as usize];
        // Report ID: global item, tag 8 (0x84 | size).
        if prefix & 0xFC == 0x84 {
            return true;
        }
        i += 1 + size;
    }
    false
}

pub struct Device {
    pub file: File,
}

impl Device {
    pub fn create(c: &Create) -> Result<Device, String> {
        let mut file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open("/dev/uhid").map_err(|e| format!("/dev/uhid: {} (modprobe uhid)", e))?;
        file.write_all(&create2(c)).map_err(|e| format!("uhid create: {}", e))?;
        Ok(Device { file })
    }

    pub fn send(&mut self, event: &[u8]) -> Result<(), String> {
        self.file.write_all(event).map_err(|e| format!("uhid: {}", e))
    }

    pub fn read(&mut self) -> Result<Option<Request>, String> {
        let mut buf = vec![0u8; EVENT_SIZE];
        let n = self.file.read(&mut buf).map_err(|e| format!("uhid read: {}", e))?;
        Ok(decode(&buf[..n]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_layout() {
        // include/uapi/linux/uhid.h: struct uhid_create2_req is packed.
        assert_eq!(EVENT_SIZE, 4376);
        let c = Create { name: "Mouse", phys: "00:11:22:33:44:55", uniq: "aa:bb:cc:dd:ee:ff", descriptor: &[5, 1, 9, 2], vendor: 0x046d, product: 0xb01a, version: 1, country: 0 };
        let b = create2(&c);
        assert_eq!(b.len(), EVENT_SIZE);
        assert_eq!(&b[..4], &11u32.to_ne_bytes());
        assert_eq!(&b[4..9], b"Mouse");
        assert_eq!(&b[132..136], b"00:1");
        assert_eq!(&b[196..198], b"aa");
        assert_eq!(&b[260..262], &4u16.to_ne_bytes());
        assert_eq!(&b[262..264], &5u16.to_ne_bytes());
        assert_eq!(&b[264..268], &0x046du32.to_ne_bytes());
        assert_eq!(&b[268..272], &0xb01au32.to_ne_bytes());
        assert_eq!(&b[280..284], &[5, 1, 9, 2]);
    }

    #[test]
    fn small_events() {
        assert_eq!(input2(&[1, 2, 3]), [&12u32.to_ne_bytes()[..], &3u16.to_ne_bytes(), &[1, 2, 3]].concat());
        let r = get_report_reply(7, 5, &[9]);
        assert_eq!(r.len(), 4 + 4 + 2 + 2 + 1);
        assert_eq!(&r[8..10], &5u16.to_ne_bytes());
        assert_eq!(set_report_reply(7, 0).len(), 10);
    }

    #[test]
    fn requests() {
        let mut out = vec![0u8; EVENT_SIZE];
        out[..4].copy_from_slice(&OUTPUT.to_ne_bytes());
        out[4..6].copy_from_slice(&[1, 0x02]);
        out[4 + DATA_MAX..4 + DATA_MAX + 2].copy_from_slice(&2u16.to_ne_bytes());
        out[4 + DATA_MAX + 2] = OUTPUT_REPORT;
        assert_eq!(decode(&out), Some(Request::Output { rtype: OUTPUT_REPORT, data: vec![1, 2] }));
        let mut get = GET_REPORT.to_ne_bytes().to_vec();
        get.extend(42u32.to_ne_bytes());
        get.extend([3, FEATURE_REPORT]);
        assert_eq!(decode(&get), Some(Request::GetReport { id: 42, number: 3, rtype: FEATURE_REPORT }));
        let mut set = SET_REPORT.to_ne_bytes().to_vec();
        set.extend(1u32.to_ne_bytes());
        set.extend([4, OUTPUT_REPORT]);
        set.extend(2u16.to_ne_bytes());
        set.extend([4, 1]);
        assert_eq!(decode(&set), Some(Request::SetReport { id: 1, number: 4, rtype: OUTPUT_REPORT, data: vec![4, 1] }));
        // UHID_START.
        assert_eq!(decode(&2u32.to_ne_bytes()), Some(Request::Other(2)));
    }

    #[test]
    fn report_ids() {
        // Usage page, usage, collection, report ID 1, ..., end collection.
        assert!(has_report_ids(&[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01, 0xC0]));
        // A boot keyboard without numbered reports.
        assert!(!has_report_ids(&[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x75, 0x01, 0x95, 0x08, 0xC0]));
        // 0x85 inside the data of another item is not an item.
        assert!(!has_report_ids(&[0x26, 0x85, 0x00, 0xC0]));
    }
}
