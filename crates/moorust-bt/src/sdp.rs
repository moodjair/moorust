//! The service discovery protocol, only as far as needed. Asking: a classic HID device
//! for its HID record, whose report descriptor tells the kernel what its reports mean,
//! and for its PnP record (vendor and product, which drivers match on); a headset for
//! the channel of its hands-free service. Answering (paired devices only): what we offer
//! a headset, an audio source, a hands-free audio gateway and remote control.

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
pub const UUID_HANDSFREE: u16 = 0x111E;
const UUID_AUDIO_GATEWAY: u16 = 0x111F;
const SERVICE_SEARCH_REQUEST: u8 = 0x02;
const SERVICE_ATTRIBUTE_REQUEST: u8 = 0x04;
const BAD_HANDLE: u16 = 0x0002;
const BAD_SYNTAX: u16 = 0x0003;
const BAD_CONTINUATION: u16 = 0x0005;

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

/// The RFCOMM channel in a service record: its ProtocolDescriptorList (attribute 4) is a
/// list of (protocol, parameters).
fn channel(records: &[Element]) -> Option<u8> {
    let rfcomm = Element::Uuid(vec![0, 3]);
    records.iter().filter_map(|r| attribute(r, 0x0004)).flat_map(Element::seq).find_map(|p| match p.seq() {
        [protocol, number, ..] if *protocol == rfcomm => number.uint().and_then(|n| u8::try_from(n).ok()).filter(|n| (1..=30).contains(n)),
        _ => None,
    })
}

/// Ask a headset where its hands-free service listens.
pub fn query_handsfree(addr: Addr) -> Result<u8, String> {
    let sock = l2cap::connect(addr, AddrType::BrEdr, l2cap::PSM_SDP, 0, l2cap::SECURITY_LOW, Duration::from_secs(5))
        .map_err(|e| format!("service query: {}", e))?;
    channel(&search(sock.as_raw_fd(), UUID_HANDSFREE)?).ok_or_else(|| "the device has no hands-free service".into())
}

/// A data element with a one or two byte length: text (type 4) or sequence (type 6).
fn sized(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 3);
    if body.len() < 256 {
        v.extend([kind << 3 | 5, body.len() as u8]);
    } else {
        v.push(kind << 3 | 6);
        v.extend((body.len() as u16).to_be_bytes());
    }
    v.extend(body);
    v
}

fn seq(items: &[Vec<u8>]) -> Vec<u8> {
    sized(6, &items.concat())
}

fn uuid(u: u16) -> Vec<u8> {
    let [a, b] = u.to_be_bytes();
    vec![0x19, a, b]
}

fn uint16(n: u16) -> Vec<u8> {
    let [a, b] = n.to_be_bytes();
    vec![0x09, a, b]
}

/// One of our records: its handle, the UUIDs in it, and its attributes in order.
struct Record {
    handle: u32,
    uuids: Vec<u16>,
    attributes: Vec<(u16, Vec<u8>)>,
}

fn records(rfcomm_channel: u8) -> [Record; 4] {
    let record = |handle: u32, uuids: Vec<u16>, rest: Vec<(u16, Vec<u8>)>| {
        let mut h = vec![0x0a];
        h.extend(handle.to_be_bytes());
        let mut attributes = vec![(0x0000, h)];
        attributes.extend(rest);
        // The public browse group.
        attributes.push((0x0005, seq(&[uuid(0x1002)])));
        attributes.sort_by_key(|a| a.0);
        Record { handle, uuids, attributes }
    };
    [
        // Hands-free audio gateway, version 1.7, with none of the optional features.
        record(0x10000, vec![UUID_AUDIO_GATEWAY, 0x1203, 0x0100, 0x0003, 0x1002, UUID_HANDSFREE], vec![
            (0x0001, seq(&[uuid(UUID_AUDIO_GATEWAY), uuid(0x1203)])),
            (0x0004, seq(&[seq(&[uuid(0x0100)]), seq(&[uuid(0x0003), vec![0x08, rfcomm_channel]])])),
            (0x0009, seq(&[seq(&[uuid(UUID_HANDSFREE), uint16(0x0107)])])),
            (0x0100, sized(4, b"Hands-Free AG")),
            (0x0301, vec![0x08, 0]),
            (0x0311, uint16(0)),
        ]),
        // Audio source (A2DP 1.3 over AVDTP 1.3 on PSM 25).
        record(0x10001, vec![0x110A, 0x0100, 0x0019, 0x1002, 0x110D], vec![
            (0x0001, seq(&[uuid(0x110A)])),
            (0x0004, seq(&[seq(&[uuid(0x0100), uint16(0x0019)]), seq(&[uuid(0x0019), uint16(0x0103)])])),
            (0x0009, seq(&[seq(&[uuid(0x110D), uint16(0x0103)])])),
            (0x0311, uint16(1)),
        ]),
        // Remote control target (AVRCP 1.4, AVCTP on PSM 23): play, pause and so on.
        record(0x10002, vec![0x110C, 0x0100, 0x0017, 0x1002, 0x110E], vec![
            (0x0001, seq(&[uuid(0x110C)])),
            (0x0004, seq(&[seq(&[uuid(0x0100), uint16(0x0017)]), seq(&[uuid(0x0017), uint16(0x0103)])])),
            (0x0009, seq(&[seq(&[uuid(0x110E), uint16(0x0104)])])),
            // Category 1: a player.
            (0x0311, uint16(1)),
        ]),
        // And controller of their volume (category 2: an amplifier).
        record(0x10003, vec![0x110E, 0x110F, 0x0100, 0x0017, 0x1002], vec![
            (0x0001, seq(&[uuid(0x110E), uuid(0x110F)])),
            (0x0004, seq(&[seq(&[uuid(0x0100), uint16(0x0017)]), seq(&[uuid(0x0017), uint16(0x0103)])])),
            (0x0009, seq(&[seq(&[uuid(0x110E), uint16(0x0104)])])),
            (0x0311, uint16(2)),
        ]),
    ]
}

/// A UUID of any length as the short number it stands for, if it is one of Bluetooth's own.
fn short(uuid: &[u8]) -> Option<u32> {
    const BASE: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb];
    match uuid.len() {
        2 => Some(u16::from_be_bytes([uuid[0], uuid[1]]) as u32),
        4 => Some(u32::from_be_bytes(uuid.try_into().ok()?)),
        16 if uuid[4..] == BASE => Some(u32::from_be_bytes(uuid[..4].try_into().ok()?)),
        _ => None,
    }
}

/// A search pattern (at most 12 UUIDs): the records holding all of them.
fn matching<'a>(all: &'a [Record], pattern: &Element) -> Option<Vec<&'a Record>> {
    let wanted = pattern.seq();
    if wanted.is_empty() || wanted.len() > 12 || wanted.iter().any(|e| !matches!(e, Element::Uuid(_))) {
        return None;
    }
    Some(all.iter().filter(|r| wanted.iter().all(|e| matches!(e, Element::Uuid(u) if short(u).is_some_and(|s| r.uuids.iter().any(|&x| x as u32 == s))))).collect())
}

/// The attribute list of a request: numbers, and ranges as 32 bit numbers with the first
/// in the upper half (only their size tells them apart), and what follows the list.
fn wanted(b: &[u8]) -> Option<(Vec<(u16, u16)>, &[u8])> {
    let (list, rest) = element(b)?;
    if !matches!(list, Element::Seq(_)) {
        return None;
    }
    // The list's own header: one byte, and one, two or four of length.
    let header = 1 + match b[0] & 7 {
        5 => 1,
        6 => 2,
        7 => 4,
        _ => return None,
    };
    let mut inner = &b[header..b.len() - rest.len()];
    let mut ranges = Vec::new();
    while !inner.is_empty() {
        let (e, next) = element(inner)?;
        let n = e.uint()?;
        ranges.push(match inner[0] {
            0x09 => (n as u16, n as u16),
            0x0a => ((n >> 16) as u16, n as u16),
            _ => return None,
        });
        if ranges.len() > 64 {
            return None;
        }
        inner = next;
    }
    Some((ranges, rest))
}

/// The record's attributes that the list asks for.
fn attributes(record: &Record, ids: &[(u16, u16)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, value) in record.attributes.iter().filter(|a| ids.iter().any(|r| (r.0..=r.1).contains(&a.0))) {
        body.extend(uint16(*id));
        body.extend(value);
    }
    sized(6, &body)
}

/// The part of `all` from where the continuation state says, at most `most` bytes, and
/// the state to answer with.
fn part<'a>(all: &'a [u8], state: &[u8], most: usize) -> Result<(&'a [u8], Vec<u8>), u16> {
    let from = match state {
        [0] => 0,
        [2, a, b] => u16::from_be_bytes([*a, *b]) as usize,
        _ => return Err(BAD_CONTINUATION),
    };
    if from > 0 && from >= all.len() {
        return Err(BAD_CONTINUATION);
    }
    let to = all.len().min(from + most);
    let mut next = vec![0];
    if to < all.len() {
        next = vec![2];
        next.extend((to as u16).to_be_bytes());
    }
    Ok((&all[from..to], next))
}

fn reply(request: u8, transaction: [u8; 2], params: &[u8]) -> Vec<u8> {
    let mut pdu = vec![request];
    pdu.extend(transaction);
    pdu.extend((params.len() as u16).to_be_bytes());
    pdu.extend(params);
    pdu
}

fn answer_params(kind: u8, params: &[u8], all: &[Record], room: usize) -> Result<Vec<u8>, u16> {
    let two = |b: &[u8]| b.get(..2).map(|c| u16::from_be_bytes([c[0], c[1]]) as usize).ok_or(BAD_SYNTAX);
    match kind {
        SERVICE_SEARCH_REQUEST => {
            let (pattern, rest) = element(params).ok_or(BAD_SYNTAX)?;
            let most = two(rest)?;
            let found = matching(all, &pattern).ok_or(BAD_SYNTAX)?;
            // We have four records: their handles always fit in one answer.
            let handles: Vec<u8> = found.iter().take(most).flat_map(|r| r.handle.to_be_bytes()).collect();
            let count = (handles.len() / 4) as u16;
            Ok([&count.to_be_bytes()[..], &count.to_be_bytes(), &handles, &[0]].concat())
        }
        SERVICE_ATTRIBUTE_REQUEST | SERVICE_SEARCH_ATTRIBUTE_REQUEST => {
            let (data, rest) = if kind == SERVICE_ATTRIBUTE_REQUEST {
                let handle = params.get(..4).ok_or(BAD_SYNTAX)?;
                let record = all.iter().find(|r| r.handle.to_be_bytes() == handle).ok_or(BAD_HANDLE)?;
                let most = two(&params[4..])?;
                let (ids, rest) = wanted(&params[6..]).ok_or(BAD_SYNTAX)?;
                (attributes(record, &ids), (most, rest))
            } else {
                let (pattern, rest) = element(params).ok_or(BAD_SYNTAX)?;
                let most = two(rest)?;
                let (ids, rest) = wanted(&rest[2..]).ok_or(BAD_SYNTAX)?;
                let found = matching(all, &pattern).ok_or(BAD_SYNTAX)?;
                let lists: Vec<Vec<u8>> = found.iter().map(|r| attributes(r, &ids)).collect();
                (seq(&lists), (most, rest))
            };
            let (most, state) = rest;
            if most < 7 {
                return Err(BAD_SYNTAX);
            }
            let (bytes, next) = part(&data, state, most.min(room))?;
            Ok([&(bytes.len() as u16).to_be_bytes()[..], bytes, &next].concat())
        }
        _ => Err(BAD_SYNTAX),
    }
}

/// The answer to one request from another device; `mtu` is the largest packet it takes.
pub fn answer(request: &[u8], rfcomm_channel: u8, mtu: usize) -> Option<Vec<u8>> {
    let [kind, t1, t2, l1, l2, params @ ..] = request else { return None };
    let transaction = [*t1, *t2];
    let result = if params.len() == u16::from_be_bytes([*l1, *l2]) as usize {
        answer_params(*kind, params, &records(rfcomm_channel), mtu.saturating_sub(12).max(7))
    } else {
        Err(BAD_SYNTAX)
    };
    Some(match result {
        Ok(p) => reply(kind + 1, transaction, &p),
        Err(code) => reply(ERROR_RESPONSE, transaction, &code.to_be_bytes()),
    })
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

    /// What earbuds ask a phone: where its audio gateway is.
    #[test]
    fn answering_a_headset() {
        let ask = |pdu: &[u8], mtu| answer(pdu, 13, mtu).unwrap();
        // Our own client's request, over a small MTU: the answer comes in pieces.
        let mut all = Vec::new();
        let mut state = Vec::new();
        let mut pieces = 0;
        loop {
            let (bytes, next) = response(&ask(&request(1, 0x111F, &state), 48)).unwrap();
            all.extend(bytes);
            pieces += 1;
            if next.is_empty() {
                break;
            }
            state = next;
        }
        assert!(pieces > 2);
        let records = element(&all).unwrap().0.seq().to_vec();
        assert_eq!((records.len(), channel(&records)), (1, Some(13)));
        assert_eq!(attribute(&records[0], 0x0000).and_then(Element::uint), Some(0x10000));
        // A 128-bit UUID in the pattern, and the L2CAP UUID that both records hold.
        let long = [0x35, 17, 0x1c, 0, 0, 0x11, 0x1f, 0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb, 0, 10];
        let mut search_pdu = vec![2, 0, 7, 0, long.len() as u8 + 1];
        search_pdu.extend(long);
        search_pdu.push(0);
        assert_eq!(ask(&search_pdu, 672), vec![3, 0, 7, 0, 9, 0, 1, 0, 1, 0, 1, 0, 0, 0]);
        let both = ask(&[2, 0, 8, 0, 8, 0x35, 3, 0x19, 1, 0, 0, 10, 0], 672);
        assert_eq!(&both[5..9], &[0, 4, 0, 4]);
        // One attribute of one record.
        let one = ask(&[4, 0, 9, 0, 12, 0, 1, 0, 0, 0, 100, 0x35, 3, 0x09, 3, 0x11, 0], 672);
        assert_eq!(one, vec![5, 0, 9, 0, 11, 0, 8, 0x35, 6, 0x09, 3, 0x11, 0x09, 0, 0, 0]);
        // Nothing found: an empty list.
        assert_eq!(response(&ask(&request(2, UUID_HID, &[]), 672)).unwrap().0, vec![0x35, 0]);
    }

    #[test]
    fn hostile_requests() {
        assert!(answer(&[], 13, 672).is_none() && answer(&[6, 0, 1, 0], 13, 672).is_none());
        let error = |code: u8| vec![1, 0, 1, 0, 2, 0, code];
        assert_eq!(answer(&[6, 0, 1, 0, 9], 13, 672).unwrap(), error(3));
        assert_eq!(answer(&[9, 0, 1, 0, 0], 13, 672).unwrap(), error(3));
        assert_eq!(answer(&[4, 0, 1, 0, 4, 0, 9, 9, 9], 13, 672).unwrap(), error(2));
        assert_eq!(answer(&request(1, 0x111F, &[0xff, 0xff]), 13, 672).unwrap(), error(5));
        // Every cut and every changed byte of a good request gets an answer or none.
        let good = request(1, 0x111F, &[]);
        for n in 0..good.len() {
            let mut cut = good[..n].to_vec();
            let _ = answer(&cut, 13, 0);
            if n >= 5 {
                cut[3..5].copy_from_slice(&((n - 5) as u16).to_be_bytes());
                let _ = answer(&cut, 13, 0);
            }
            for v in [0, 1, 0x35, 0x36, 0x37, 0xff] {
                let mut bad = good.clone();
                bad[n] = v;
                let _ = answer(&bad, 13, 672);
            }
        }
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
