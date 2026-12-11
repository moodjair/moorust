//! The attribute protocol (ATT) and the GATT client procedures built on it, as far as
//! HID over GATT needs: find services, characteristics and descriptors, read long
//! values, write, and receive notifications. Everything is little-endian.

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::l2cap;

pub const ERROR_RSP: u8 = 0x01;
pub const MTU_REQ: u8 = 0x02;
pub const MTU_RSP: u8 = 0x03;
pub const FIND_INFO_REQ: u8 = 0x04;
pub const FIND_INFO_RSP: u8 = 0x05;
pub const READ_BY_TYPE_REQ: u8 = 0x08;
pub const READ_BY_TYPE_RSP: u8 = 0x09;
pub const READ_REQ: u8 = 0x0A;
pub const READ_RSP: u8 = 0x0B;
pub const READ_BLOB_REQ: u8 = 0x0C;
pub const READ_BLOB_RSP: u8 = 0x0D;
pub const READ_BY_GROUP_REQ: u8 = 0x10;
pub const READ_BY_GROUP_RSP: u8 = 0x11;
pub const WRITE_REQ: u8 = 0x12;
pub const WRITE_RSP: u8 = 0x13;
pub const NOTIFICATION: u8 = 0x1B;
pub const INDICATION: u8 = 0x1D;
pub const CONFIRMATION: u8 = 0x1E;
pub const WRITE_CMD: u8 = 0x52;

pub const ERR_INVALID_OFFSET: u8 = 0x07;
pub const ERR_REQUEST_NOT_SUPPORTED: u8 = 0x06;
pub const ERR_ATTRIBUTE_NOT_FOUND: u8 = 0x0A;
pub const ERR_NOT_LONG: u8 = 0x0B;

pub const UUID_PRIMARY: u16 = 0x2800;
pub const UUID_CHARACTERISTIC: u16 = 0x2803;
pub const UUID_CCC: u16 = 0x2902;
pub const UUID_REPORT_REFERENCE: u16 = 0x2908;

/// The most we ask for; HID reports are small, this is plenty.
pub const OUR_MTU: u16 = 247;

// The device decides how much it sends; these are far more than a keyboard has.
const MAX_PENDING: usize = 64;
pub const MAX_SERVICES: usize = 64;
pub const MAX_CHARACTERISTICS: usize = 64;
pub const MAX_DESCRIPTORS: usize = 16;

/// Keep a notification for later; the oldest go when too many wait.
fn queue(pending: &mut VecDeque<(u16, Vec<u8>)>, handle: u16, value: &[u8]) {
    while pending.len() >= MAX_PENDING {
        pending.pop_front();
    }
    pending.push_back((handle, value.to_vec()));
}

/// Add what one answer listed, refusing a device that lists more than `max` in all.
fn collect<T>(out: &mut Vec<T>, found: Vec<T>, max: usize) -> Result<(), Failure> {
    if out.len() + found.len() > max {
        return Err(Failure::Link(format!("the device lists more than {} attributes of one kind", max)));
    }
    out.extend(found);
    Ok(())
}

/// 16-bit UUIDs are short forms of 0000xxxx-0000-1000-8000-00805F9B34FB.
pub fn uuid16(b: &[u8]) -> Option<u16> {
    const BASE: [u8; 12] = [0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00];
    match b.len() {
        2 => Some(u16::from_le_bytes([b[0], b[1]])),
        16 if b[..12] == BASE && b[14] == 0 && b[15] == 0 => Some(u16::from_le_bytes([b[12], b[13]])),
        _ => None,
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

/// A request for a handle range and a 16-bit type (Read By Type, Read By Group Type).
pub fn range_request(op: u8, start: u16, end: u16, kind: u16) -> Vec<u8> {
    let mut v = vec![op];
    v.extend(start.to_le_bytes());
    v.extend(end.to_le_bytes());
    v.extend(kind.to_le_bytes());
    v
}

/// The (handle, value) entries of Read By Type and Read By Group Type answers, whose
/// first byte is the length of each entry.
pub fn entries(rsp: &[u8]) -> Vec<(u16, &[u8])> {
    let Some(&len) = rsp.get(1) else { return Vec::new() };
    let len = len as usize;
    if len < 2 {
        return Vec::new();
    }
    rsp[2..].chunks_exact(len).map(|c| (u16_at(c, 0), &c[2..])).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Service {
    pub start: u16,
    pub end: u16,
    pub uuid: Option<u16>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Characteristic {
    pub decl: u16,
    pub props: u8,
    pub value: u16,
    pub uuid: Option<u16>,
}

pub const PROP_WRITE_NO_RSP: u8 = 0x04;

/// Primary services from a Read By Group Type answer.
pub fn services(rsp: &[u8]) -> Vec<Service> {
    entries(rsp).into_iter().filter(|(_, v)| v.len() >= 4).map(|(start, v)| Service { start, end: u16_at(v, 0), uuid: uuid16(&v[2..]) }).collect()
}

/// Characteristic declarations from a Read By Type answer.
pub fn characteristics(rsp: &[u8]) -> Vec<Characteristic> {
    entries(rsp).into_iter().filter(|(_, v)| v.len() >= 5).map(|(decl, v)| Characteristic { decl, props: v[0], value: u16_at(v, 1), uuid: uuid16(&v[3..]) }).collect()
}

/// (handle, type) pairs from a Find Information answer.
pub fn descriptors(rsp: &[u8]) -> Vec<(u16, Option<u16>)> {
    let size = match rsp.get(1) {
        Some(1) => 4,
        Some(2) => 18,
        _ => return Vec::new(),
    };
    rsp[2..].chunks_exact(size).map(|c| (u16_at(c, 0), uuid16(&c[2..]))).collect()
}

/// An ATT error: which request, which handle, what went wrong.
pub fn error_response(request: u8, handle: u16, code: u8) -> Vec<u8> {
    let mut v = vec![ERROR_RSP, request];
    v.extend(handle.to_le_bytes());
    v.push(code);
    v
}

/// What we answer when the device asks *us* something: we hold no attributes, which
/// is what we say, so that the device does not wait 30 seconds and give up the link.
pub fn answer_request(pdu: &[u8]) -> Option<Vec<u8>> {
    let op = *pdu.first()?;
    match op {
        MTU_REQ => {
            let mut v = vec![MTU_RSP];
            v.extend(OUR_MTU.to_le_bytes());
            Some(v)
        }
        INDICATION => Some(vec![CONFIRMATION]),
        // Commands (bit 6) and notifications want no answer, nor do answers.
        _ if op & 0x40 != 0 || op % 2 == 1 || op == CONFIRMATION => None,
        FIND_INFO_REQ | READ_BY_TYPE_REQ | READ_BY_GROUP_REQ | 0x06 => {
            Some(error_response(op, pdu.get(1..3).map_or(0, |h| u16_at(h, 0)), ERR_ATTRIBUTE_NOT_FOUND))
        }
        _ => Some(error_response(op, 0, ERR_REQUEST_NOT_SUPPORTED)),
    }
}

/// Why a request failed: the device's ATT error code, or the link.
#[derive(Debug)]
pub enum Failure {
    Att(u8),
    Link(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Failure::Att(code) => write!(f, "ATT error {:#04x}", code),
            Failure::Link(e) => write!(f, "{}", e),
        }
    }
}

pub struct Gatt {
    pub sock: OwnedFd,
    pub mtu: u16,
    /// Notifications that arrived while waiting for an answer.
    pub pending: VecDeque<(u16, Vec<u8>)>,
    /// No request waits past this: set while a device is being set up.
    pub deadline: Option<Instant>,
}

impl Gatt {
    pub fn new(sock: OwnedFd) -> Gatt {
        Gatt { sock, mtu: 23, pending: VecDeque::new(), deadline: None }
    }

    pub fn send(&self, pdu: &[u8]) -> Result<(), Failure> {
        l2cap::send(self.sock.as_raw_fd(), pdu).map_err(Failure::Link)
    }

    /// One packet from the device; requests from it are answered here, notifications
    /// and indications come back as (handle, value).
    pub fn incoming(&mut self, wait: Option<Duration>) -> Result<Option<(u16, Vec<u8>)>, Failure> {
        let pdu = l2cap::receive(self.sock.as_raw_fd(), wait).map_err(Failure::Link)?;
        if pdu.is_empty() {
            return Err(Failure::Link("the device closed the link".into()));
        }
        if let Some(answer) = answer_request(&pdu) {
            self.send(&answer)?;
        }
        if (pdu[0] == NOTIFICATION || pdu[0] == INDICATION) && pdu.len() >= 3 {
            return Ok(Some((u16_at(&pdu, 1), pdu[3..].to_vec())));
        }
        Ok(None)
    }

    /// Send a request and wait for its answer (ATT allows one at a time).
    pub fn request(&mut self, pdu: &[u8], expect: u8) -> Result<Vec<u8>, Failure> {
        let mut end = Instant::now() + Duration::from_secs(15);
        if let Some(d) = self.deadline {
            if Instant::now() >= d {
                return Err(Failure::Link("the device took too long to set up".into()));
            }
            end = end.min(d);
        }
        self.send(pdu)?;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Failure::Link("no answer from the device".into()));
            }
            let raw = l2cap::receive(self.sock.as_raw_fd(), Some(left)).map_err(Failure::Link)?;
            match raw.first() {
                None => return Err(Failure::Link("the device closed the link".into())),
                Some(&op) if op == expect => return Ok(raw),
                Some(&ERROR_RSP) if raw.get(1) == Some(&pdu[0]) => return Err(Failure::Att(*raw.get(4).unwrap_or(&0))),
                _ => {
                    if let Some(answer) = answer_request(&raw) {
                        self.send(&answer)?;
                    }
                    if (raw[0] == NOTIFICATION || raw[0] == INDICATION) && raw.len() >= 3 {
                        queue(&mut self.pending, u16_at(&raw, 1), &raw[3..]);
                    }
                }
            }
        }
    }

    pub fn exchange_mtu(&mut self) -> Result<(), Failure> {
        let mut req = vec![MTU_REQ];
        req.extend(OUR_MTU.to_le_bytes());
        let rsp = self.request(&req, MTU_RSP)?;
        if rsp.len() >= 3 {
            self.mtu = u16_at(&rsp, 1).clamp(23, OUR_MTU);
        }
        Ok(())
    }

    /// Repeat a range request until the device says there is no more.
    #[allow(clippy::too_many_arguments)]
    fn walk<T>(&mut self, (op, rsp_op): (u8, u8), start: u16, end: u16, kind: u16, parse: fn(&[u8]) -> Vec<T>, last: fn(&T) -> u16, max: usize) -> Result<Vec<T>, Failure> {
        let mut out = Vec::new();
        let mut from = start;
        while from <= end && from != 0 {
            let rsp = match self.request(&range_request(op, from, end, kind), rsp_op) {
                Ok(r) => r,
                Err(Failure::Att(ERR_ATTRIBUTE_NOT_FOUND)) => break,
                Err(e) => return Err(e),
            };
            let found = parse(&rsp);
            let Some(next) = found.last().map(last) else { break };
            collect(&mut out, found, max)?;
            if next <= from.saturating_sub(1) || next == 0xffff {
                break;
            }
            from = next + 1;
        }
        Ok(out)
    }

    pub fn primary_services(&mut self) -> Result<Vec<Service>, Failure> {
        self.walk((READ_BY_GROUP_REQ, READ_BY_GROUP_RSP), 1, 0xffff, UUID_PRIMARY, services, |s| s.end, MAX_SERVICES)
    }

    pub fn characteristics(&mut self, s: &Service) -> Result<Vec<Characteristic>, Failure> {
        self.walk((READ_BY_TYPE_REQ, READ_BY_TYPE_RSP), s.start, s.end, UUID_CHARACTERISTIC, characteristics, |c| c.value, MAX_CHARACTERISTICS)
    }

    pub fn descriptors(&mut self, start: u16, end: u16) -> Result<Vec<(u16, Option<u16>)>, Failure> {
        let mut out = Vec::new();
        let mut from = start;
        while from <= end && from != 0 {
            let mut req = vec![FIND_INFO_REQ];
            req.extend(from.to_le_bytes());
            req.extend(end.to_le_bytes());
            let rsp = match self.request(&req, FIND_INFO_RSP) {
                Ok(r) => r,
                Err(Failure::Att(ERR_ATTRIBUTE_NOT_FOUND)) => break,
                Err(e) => return Err(e),
            };
            let found = descriptors(&rsp);
            let Some(&(next, _)) = found.last() else { break };
            collect(&mut out, found, MAX_DESCRIPTORS)?;
            if next == 0xffff || next < from {
                break;
            }
            from = next + 1;
        }
        Ok(out)
    }

    /// A whole value, however long: Read, then Read Blob while answers come back full.
    pub fn read_long(&mut self, handle: u16) -> Result<Vec<u8>, Failure> {
        let mut req = vec![READ_REQ];
        req.extend(handle.to_le_bytes());
        let mut value = self.request(&req, READ_RSP)?[1..].to_vec();
        let full = self.mtu as usize - 1;
        let mut last = value.len();
        while last == full && value.len() < 8192 {
            let mut req = vec![READ_BLOB_REQ];
            req.extend(handle.to_le_bytes());
            req.extend((value.len() as u16).to_le_bytes());
            match self.request(&req, READ_BLOB_RSP) {
                Ok(part) => {
                    last = part.len() - 1;
                    value.extend(&part[1..]);
                }
                Err(Failure::Att(ERR_INVALID_OFFSET | ERR_NOT_LONG)) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(value)
    }

    pub fn write(&mut self, handle: u16, value: &[u8], answer: bool) -> Result<(), Failure> {
        let mut req = vec![if answer { WRITE_REQ } else { WRITE_CMD }];
        req.extend(handle.to_le_bytes());
        req.extend(value);
        if answer {
            self.request(&req, WRITE_RSP).map(|_| ())
        } else {
            self.send(&req)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids() {
        assert_eq!(uuid16(&[0x12, 0x18]), Some(0x1812));
        let mut long = [0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x4B, 0x2A, 0, 0];
        assert_eq!(uuid16(&long), Some(0x2A4B));
        long[0] = 0;
        assert_eq!(uuid16(&long), None);
    }

    #[test]
    fn requests() {
        assert_eq!(range_request(READ_BY_GROUP_REQ, 1, 0xffff, UUID_PRIMARY), vec![0x10, 1, 0, 0xff, 0xff, 0x00, 0x28]);
        assert_eq!(error_response(READ_REQ, 0x0102, ERR_ATTRIBUTE_NOT_FOUND), vec![1, 0x0A, 2, 1, 0x0A]);
    }

    #[test]
    fn answers() {
        // Read By Group Type: entries of 6 bytes: start, end, 16-bit UUID.
        let rsp = [0x11, 6, 1, 0, 5, 0, 0x00, 0x18, 0x10, 0, 0x30, 0, 0x12, 0x18];
        assert_eq!(services(&rsp), vec![Service { start: 1, end: 5, uuid: Some(0x1800) }, Service { start: 0x10, end: 0x30, uuid: Some(0x1812) }]);
        // Read By Type for characteristics: handle, properties, value handle, UUID.
        let rsp = [0x09, 7, 0x11, 0, 0x02, 0x12, 0, 0x4B, 0x2A, 0x13, 0, 0x1A, 0x14, 0, 0x4D, 0x2A];
        let c = characteristics(&rsp);
        assert_eq!(c[0], Characteristic { decl: 0x11, props: 0x02, value: 0x12, uuid: Some(0x2A4B) });
        assert_eq!(c[1].uuid, Some(0x2A4D));
        // Find Information, 16-bit format.
        assert_eq!(descriptors(&[0x05, 1, 0x15, 0, 0x02, 0x29, 0x16, 0, 0x08, 0x29]), vec![(0x15, Some(0x2902)), (0x16, Some(0x2908))]);
        assert!(descriptors(&[0x05, 3]).is_empty());
        // Bad lengths give nothing rather than garbage.
        assert!(entries(&[0x09, 0]).is_empty());
    }

    #[test]
    fn limits() {
        let mut pending = VecDeque::new();
        for i in 0..1000u16 {
            queue(&mut pending, i, &[1]);
        }
        assert_eq!((pending.len(), pending[0].0), (MAX_PENDING, 1000 - MAX_PENDING as u16));
        let mut out = Vec::new();
        assert!(collect(&mut out, vec![0; 10], 16).is_ok());
        assert!(collect(&mut out, vec![0; 7], 16).is_err());
        assert_eq!(out.len(), 10);
    }

    #[test]
    fn setup_deadline() {
        // A socket pair stands in for the link: the other end never answers.
        let (a, _b) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let mut gatt = Gatt::new(a.into());
        gatt.deadline = Some(Instant::now() + Duration::from_millis(50));
        let started = Instant::now();
        assert!(gatt.request(&[READ_REQ, 1, 0], READ_RSP).is_err());
        assert!(gatt.request(&[READ_REQ, 1, 0], READ_RSP).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn requests_from_the_device() {
        assert_eq!(answer_request(&[MTU_REQ, 0x00, 0x02]), Some(vec![MTU_RSP, 247, 0]));
        assert_eq!(answer_request(&[READ_BY_GROUP_REQ, 1, 0, 0xff, 0xff, 0, 0x28]), Some(vec![1, 0x10, 1, 0, 0x0A]));
        assert_eq!(answer_request(&[READ_REQ, 3, 0]), Some(vec![1, 0x0A, 0, 0, 0x06]));
        assert_eq!(answer_request(&[INDICATION, 3, 0, 1]), Some(vec![CONFIRMATION]));
        assert_eq!(answer_request(&[NOTIFICATION, 3, 0, 1]), None);
        assert_eq!(answer_request(&[WRITE_CMD, 3, 0, 1]), None);
        assert_eq!(answer_request(&[READ_RSP, 1]), None);
    }
}
