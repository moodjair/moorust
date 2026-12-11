//! The service discovery protocol, client side, only as far as classic HID needs it:
//! ask the device for its HID record, whose report descriptor tells the kernel what its
//! reports mean, and for its PnP record (vendor and product, which drivers match on).

use std::os::fd::AsRawFd;
use std::time::Duration;

use crate::l2cap;
use crate::mgmt::{Addr, AddrType};
use crate::store::Hid;

const SERVICE_SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
const SERVICE_SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;
const ERROR_RESPONSE: u8 = 0x01;
pub const UUID_HID: u16 = 0x1124;
pub const UUID_PNP: u16 = 0x1200;

/// What `query_hid` says of a device that is no input device.
pub const NO_HID: &str = "the device has no HID service";

/// A data element: SDP's self-describing values.
#[derive(Clone, Debug, PartialEq)]
pub enum Element {
    Nil,
    Uint(u64),
    Int(i64),
    Uuid(Vec<u8>),
    Text(Vec<u8>),
    Bool(bool),
    Seq(Vec<Element>),
    Url(Vec<u8>),
}

impl Element {
    pub fn uint(&self) -> Option<u64> {
        match self {
            Element::Uint(n) => Some(*n),
            _ => None,
        }
    }
    pub fn seq(&self) -> &[Element] {
        match self {
            Element::Seq(v) => v,
            _ => &[],
        }
    }
}

/// Sequences inside sequences we follow; a HID record needs about five. The device sends
/// these bytes, and unbounded recursion would overflow the stack and abort the daemon.
const MAX_DEPTH: u32 = 16;

/// One element from the front of `b`, and what follows it.
pub fn element(b: &[u8]) -> Option<(Element, &[u8])> {
    nested(b, 0)
}

fn nested(b: &[u8], depth: u32) -> Option<(Element, &[u8])> {
    let (&head, rest) = b.split_first()?;
    let (kind, size) = (head >> 3, head & 7);
    let (len, rest) = match size {
        0..=4 if kind == 0 => (0, rest),
        0..=4 => (1usize << size, rest),
        5 => (*rest.first()? as usize, &rest[1..]),
        6 => (u16::from_be_bytes([*rest.first()?, *rest.get(1)?]) as usize, &rest[2..]),
        _ => (u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize, &rest[4..]),
    };
    let body = rest.get(..len)?;
    let number = || body.iter().rev().take(8).rev().fold(0u64, |n, &x| (n << 8) | x as u64);
    let e = match kind {
        0 => Element::Nil,
        1 => Element::Uint(number()),
        2 => Element::Int(match len {
            1 => body[0] as i8 as i64,
            2 => i16::from_be_bytes([body[0], body[1]]) as i64,
            4 => i32::from_be_bytes(body.try_into().ok()?) as i64,
            _ => number() as i64,
        }),
        3 => Element::Uuid(body.to_vec()),
        4 => Element::Text(body.to_vec()),
        5 => Element::Bool(body.first().is_some_and(|&x| x != 0)),
        6 | 7 => {
            if depth >= MAX_DEPTH {
                return None;
            }
            let mut items = Vec::new();
            let mut inner = body;
            while !inner.is_empty() {
                let (e, next) = nested(inner, depth + 1)?;
                items.push(e);
                inner = next;
            }
            Element::Seq(items)
        }
        8 => Element::Url(body.to_vec()),
        _ => return None,
    };
    Some((e, &rest[len..]))
}

/// The value of attribute `id` in a record (a sequence of id, value pairs).
pub fn attribute(record: &Element, id: u16) -> Option<&Element> {
    record.seq().as_chunks::<2>().0.iter().find(|p| p[0].uint() == Some(id as u64)).map(|p| &p[1])
}

/// ServiceSearchAttributeRequest: records with `uuid`, all their attributes.
pub fn request(transaction: u16, uuid: u16, continuation: &[u8]) -> Vec<u8> {
    let mut params = vec![0x35, 3, 0x19];
    params.extend(uuid.to_be_bytes());
    // The most attribute bytes we take per answer; the rest comes with continuation.
    params.extend(0xffffu16.to_be_bytes());
    // Attribute ids 0x0000 to 0xffff, as one 32-bit range.
    params.extend([0x35, 5, 0x0a, 0, 0, 0xff, 0xff]);
    params.push(continuation.len() as u8);
    params.extend(continuation);
    let mut pdu = vec![SERVICE_SEARCH_ATTRIBUTE_REQUEST];
    pdu.extend(transaction.to_be_bytes());
    pdu.extend((params.len() as u16).to_be_bytes());
    pdu.extend(params);
    pdu
}

/// The attribute bytes of an answer, and the continuation state ("ask again with this").
pub fn response(pdu: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    match pdu.first() {
        Some(&SERVICE_SEARCH_ATTRIBUTE_RESPONSE) => {}
        Some(&ERROR_RESPONSE) => {
            let code = pdu.get(5..7).map_or(0, |c| u16::from_be_bytes([c[0], c[1]]));
            return Err(format!("the device refused the service query (SDP error {:#x})", code));
        }
        _ => return Err("unexpected SDP answer".into()),
    }
    let count = pdu.get(5..7).map(|c| u16::from_be_bytes([c[0], c[1]]) as usize).ok_or("short SDP answer")?;
    let bytes = pdu.get(7..7 + count).ok_or("short SDP answer")?;
    let state_len = *pdu.get(7 + count).ok_or("short SDP answer")? as usize;
    let state = pdu.get(8 + count..8 + count + state_len).ok_or("short SDP answer")?;
    Ok((bytes.to_vec(), state.to_vec()))
}

/// All records with `uuid`, through an open SDP channel.
fn search(fd: i32, uuid: u16) -> Result<Vec<Element>, String> {
    let mut all = Vec::new();
    let mut state = Vec::new();
    for transaction in 1..64u16 {
        l2cap::send(fd, &request(transaction, uuid, &state))?;
        let answer = l2cap::receive(fd, Some(Duration::from_secs(5)))?;
        let (bytes, next) = response(&answer)?;
        all.extend(bytes);
        if next.is_empty() {
            let (lists, _) = element(&all).ok_or("damaged SDP answer")?;
            return Ok(lists.seq().to_vec());
        }
        state = next;
    }
    Err("SDP answer too long".into())
}

/// HID facts from the HID record (and the PnP record, when there is one).
pub fn hid_from_records(addr: Addr, hid: &[Element], pnp: &[Element]) -> Option<Hid> {
    let record = hid.iter().find(|r| attribute(r, 0x0206).is_some())?;
    let number = |id: u16| attribute(record, id).and_then(Element::uint);
    // HIDDescriptorList: a list of (type, bytes); type 0x22 is the report descriptor.
    let descriptor = attribute(record, 0x0206)?.seq().iter().find_map(|d| match d.seq() {
        [kind, Element::Text(bytes), ..] if kind.uint() == Some(0x22) => Some(bytes.clone()),
        _ => None,
    })?;
    let mut h = Hid {
        addr,
        parser: number(0x0201).unwrap_or(0x0111) as u16,
        subclass: number(0x0202).unwrap_or(0) as u8,
        country: number(0x0203).unwrap_or(0) as u8,
        descriptor,
        ..Hid::default()
    };
    if let Some(p) = pnp.first() {
        let n = |id: u16| attribute(p, id).and_then(Element::uint).unwrap_or(0) as u16;
        (h.vendor, h.product, h.version) = (n(0x0201), n(0x0202), n(0x0203));
    }
    Some(h)
}

/// Ask a classic device for its HID record.
pub fn query_hid(addr: Addr) -> Result<Hid, String> {
    let sock = l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_SDP, 0, l2cap::SECURITY_LOW, Duration::from_secs(10))
        .map_err(|e| format!("service query: {}", e))?;
    let fd = sock.as_raw_fd();
    let hid = search(fd, UUID_HID)?;
    // Not every device has a PnP record; that only loses the vendor's driver.
    let pnp = search(fd, UUID_PNP).unwrap_or_default();
    hid_from_records(addr, &hid, &pnp).ok_or_else(|| NO_HID.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements() {
        // uint16 0x0206, uint8 0x22, text of 3 bytes, a sequence of both.
        assert_eq!(element(&[0x09, 0x02, 0x06]).unwrap().0, Element::Uint(0x206));
        assert_eq!(element(&[0x08, 0x22]).unwrap().0, Element::Uint(0x22));
        assert_eq!(element(&[0x25, 3, 1, 2, 3]).unwrap().0, Element::Text(vec![1, 2, 3]));
        assert_eq!(element(&[0x35, 4, 0x08, 1, 0x28, 1]).unwrap().0, Element::Seq(vec![Element::Uint(1), Element::Bool(true)]));
        assert_eq!(element(&[0x10, 0xff]).unwrap().0, Element::Int(-1));
        assert_eq!(element(&[0x19, 0x11, 0x24]).unwrap().0, Element::Uuid(vec![0x11, 0x24]));
        // A 16-bit length.
        assert_eq!(element(&[0x26, 0, 2, 7, 8]).unwrap().0, Element::Text(vec![7, 8]));
        // Lengths past the end.
        assert!(element(&[0x25, 9, 1]).is_none());
        assert!(element(&[0x35, 3, 0x09, 1]).is_none());
    }

    #[test]
    fn nesting_is_limited() {
        // `n` sequences inside each other, with 16-bit lengths.
        let deep = |n: u32| {
            (0..n).fold(Vec::new(), |inner, _| {
                let mut v = vec![0x36];
                v.extend((inner.len() as u16).to_be_bytes());
                v.extend(inner);
                v
            })
        };
        assert!(element(&deep(MAX_DEPTH)).is_some());
        assert!(element(&deep(MAX_DEPTH + 1)).is_none());
        assert!(element(&deep(20_000)).is_none());
    }

    #[test]
    fn request_layout() {
        let r = request(1, UUID_HID, &[]);
        assert_eq!(r, vec![6, 0, 1, 0, 15, 0x35, 3, 0x19, 0x11, 0x24, 0xff, 0xff, 0x35, 5, 0x0a, 0, 0, 0xff, 0xff, 0]);
        let r = request(2, UUID_HID, &[9, 9]);
        assert_eq!(&r[3..5], &[0, 17]);
        assert_eq!(&r[r.len() - 3..], &[2, 9, 9]);
    }

    fn hid_record() -> Vec<u8> {
        // { 0x0201: 0x0111, 0x0202: 0x40, 0x0206: { { 0x22, <05 01 09 06> } } }
        let mut r = vec![0x09, 0x02, 0x01, 0x09, 0x01, 0x11, 0x09, 0x02, 0x02, 0x08, 0x40, 0x09, 0x02, 0x06];
        r.extend([0x35, 10, 0x35, 8, 0x08, 0x22, 0x25, 4, 5, 1, 9, 6]);
        let mut rec = vec![0x35, r.len() as u8];
        rec.extend(r);
        let mut lists = vec![0x35, rec.len() as u8];
        lists.extend(rec);
        lists
    }

    #[test]
    fn hid_record_and_continuation() {
        let lists = hid_record();
        // Answer cut in two, as a device with a small MTU sends it.
        let (a, b) = lists.split_at(10);
        let mut first = vec![7, 0, 1, 0, 0];
        first.extend((a.len() as u16).to_be_bytes());
        first.extend(a);
        first.extend([1, 0x42]);
        let (bytes, state) = response(&first).unwrap();
        assert_eq!((bytes.as_slice(), state.as_slice()), (a, &[0x42][..]));
        let mut second = vec![7, 0, 2, 0, 0];
        second.extend((b.len() as u16).to_be_bytes());
        second.extend(b);
        second.push(0);
        let (rest, state) = response(&second).unwrap();
        assert!(state.is_empty());
        let all = [bytes, rest].concat();
        let records = element(&all).unwrap().0.seq().to_vec();
        let pnp = vec![Element::Seq(vec![Element::Uint(0x201), Element::Uint(0x054c), Element::Uint(0x202), Element::Uint(0x05c4)])];
        let addr = Addr([1; 6]);
        let h = hid_from_records(addr, &records, &pnp).unwrap();
        assert_eq!((h.parser, h.subclass, h.vendor, h.product), (0x111, 0x40, 0x054c, 0x05c4));
        assert_eq!(h.descriptor, vec![5, 1, 9, 6]);
        assert!(response(&[1, 0, 1, 0, 2, 0, 3]).unwrap_err().contains("0x3"));
    }
}
