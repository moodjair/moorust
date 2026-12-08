//! DNS forwarder with an in-memory TTL cache: relays LAN queries to the router's upstream resolver.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::nl::read_resolv_conf;

const MAX_PENDING: usize = 64;
const MAX_CACHE_ENTRIES: usize = 512;
const MIN_TTL_SECS: u32 = 10;
const MAX_TTL_SECS: u32 = 3600;
const NEGATIVE_TTL_SECS: u32 = 30;
const TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    qname: String,
    qtype: u16,
    qclass: u16,
}

struct CacheEntry {
    response: Vec<u8>,
    expires_at: Instant,
}

#[derive(Default)]
pub struct DnsCache {
    entries: HashMap<CacheKey, CacheEntry>,
}

fn skip_name(buf: &[u8], mut pos: usize) -> Option<usize> {
    let mut steps = 0;
    while pos < buf.len() && steps < 128 {
        let len = buf[pos];
        if len == 0 {
            return Some(pos + 1);
        }
        if (len & 0xC0) == 0xC0 {
            return (pos + 1 < buf.len()).then_some(pos + 2);
        }
        pos += 1 + (len as usize);
        steps += 1;
    }
    None
}

fn read_qname(buf: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut steps = 0;
    while pos < buf.len() && steps < 64 {
        let len = buf[pos] as usize;
        if len == 0 {
            return Some((labels.join(".").to_ascii_lowercase(), pos + 1));
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        pos += 1;
        let end = pos + len;
        if end > buf.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&buf[pos..end]).into_owned());
        pos = end;
        steps += 1;
    }
    None
}

fn parse_question(packet: &[u8]) -> Option<CacheKey> {
    if packet.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    if qdcount != 1 {
        return None;
    }
    let (qname, pos) = read_qname(packet, 12)?;
    if pos + 4 > packet.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
    let qclass = u16::from_be_bytes([packet[pos + 2], packet[pos + 3]]);
    Some(CacheKey { qname, qtype, qclass })
}

fn extract_ttl(packet: &[u8]) -> Option<Duration> {
    if packet.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // Never cache truncated (TC=1) or server-error (SERVFAIL/REFUSED) replies.
    if (flags & 0x0200) != 0 {
        return None;
    }
    let rcode = flags & 0x000F;
    if rcode == 3 {
        // NXDOMAIN negative cache
        return Some(Duration::from_secs(NEGATIVE_TTL_SECS as u64));
    }
    if rcode != 0 {
        return None;
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_name(packet, pos)?;
        pos = pos.checked_add(4)?;
        if pos > packet.len() {
            return None;
        }
    }

    let mut min_ttl: Option<u32> = None;
    for _ in 0..ancount {
        pos = skip_name(packet, pos)?;
        if pos + 10 > packet.len() {
            return None;
        }
        let ttl = u32::from_be_bytes([packet[pos + 4], packet[pos + 5], packet[pos + 6], packet[pos + 7]]);
        let rdlen = u16::from_be_bytes([packet[pos + 8], packet[pos + 9]]) as usize;
        pos = pos.checked_add(10 + rdlen)?;
        if pos > packet.len() {
            return None;
        }
        min_ttl = Some(min_ttl.map_or(ttl, |cur| cur.min(ttl)));
    }

    let secs = min_ttl
        .unwrap_or(NEGATIVE_TTL_SECS)
        .clamp(MIN_TTL_SECS, MAX_TTL_SECS);
    Some(Duration::from_secs(secs as u64))
}

impl DnsCache {
    pub fn lookup(&mut self, query: &[u8], now: Instant) -> Option<Vec<u8>> {
        let key = parse_question(query)?;
        if let Some(entry) = self.entries.get(&key) {
            if entry.expires_at > now && entry.response.len() >= 12 {
                let mut reply = entry.response.clone();
                reply[0] = query[0];
                reply[1] = query[1];
                return Some(reply);
            }
            self.entries.remove(&key);
        }
        None
    }

    pub fn insert(&mut self, query: &[u8], response: &[u8], now: Instant) {
        let Some(key) = parse_question(query) else {
            return;
        };
        let Some(ttl) = extract_ttl(response) else {
            return;
        };
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            self.entries.retain(|_, v| v.expires_at > now);
            if self.entries.len() >= MAX_CACHE_ENTRIES {
                if let Some(oldest_k) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_k);
                }
            }
        }
        self.entries.insert(
            key,
            CacheEntry {
                response: response.to_vec(),
                expires_at: now + ttl,
            },
        );
    }
}

/// Never forward to ourselves.
fn upstream(own: Ipv4Addr) -> Option<SocketAddr> {
    read_resolv_conf()
        .into_iter()
        .find(|&ip| ip != own && !ip.is_loopback())
        .map(|ip| SocketAddr::from((ip, 53)))
}

fn ask(query: &[u8], server: SocketAddr) -> io::Result<Vec<u8>> {
    // A fresh socket gives every query its own random source port.
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(server)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.send(query)?;
    let mut buf = vec![0u8; 4096];
    loop {
        let n = socket.recv(&mut buf)?;
        if n >= 12 && buf[..2] == query[..2] {
            buf.truncate(n);
            return Ok(buf);
        }
    }
}

/// Run `work` on its own thread unless too many are already waiting.
fn limited(pending: &Arc<AtomicUsize>, work: impl FnOnce() + Send + 'static) {
    if pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING {
        pending.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    let pending = pending.clone();
    thread::spawn(move || {
        work();
        pending.fetch_sub(1, Ordering::SeqCst);
    });
}

fn udp(socket: UdpSocket, own: Ipv4Addr) {
    let pending = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(Mutex::new(DnsCache::default()));
    let mut buf = [0u8; 4096];
    loop {
        let Ok((n, client)) = socket.recv_from(&mut buf) else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if n < 12 {
            continue;
        }
        let query = buf[..n].to_vec();
        if let Ok(mut c) = cache.lock() {
            if let Some(cached) = c.lookup(&query, Instant::now()) {
                let _ = socket.send_to(&cached, client);
                continue;
            }
        }

        let (Some(server), Ok(reply_on)) = (upstream(own), socket.try_clone()) else {
            continue;
        };
        let cache = Arc::clone(&cache);
        limited(&pending, move || {
            if let Ok(answer) = ask(&query, server) {
                if let Ok(mut c) = cache.lock() {
                    c.insert(&query, &answer, Instant::now());
                }
                let _ = reply_on.send_to(&answer, client);
            }
        });
    }
}

/// Large answers are retried over TCP, which is simply relayed.
fn relay(client: TcpStream, own: Ipv4Addr) -> io::Result<()> {
    let server = upstream(own).ok_or_else(|| io::Error::other("no upstream resolver"))?;
    let server = TcpStream::connect_timeout(&server, TIMEOUT)?;
    for s in [&client, &server] {
        s.set_read_timeout(Some(TIMEOUT))?;
        s.set_write_timeout(Some(TIMEOUT))?;
    }
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    let upward = thread::spawn(move || io::copy(&mut from_client, &mut to_server));
    let (mut from_server, mut to_client) = (server, client);
    let _ = io::copy(&mut from_server, &mut to_client);
    let _ = upward.join();
    Ok(())
}

fn tcp(listener: TcpListener, own: Ipv4Addr) {
    let pending = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming().flatten() {
        limited(&pending, move || {
            let _ = relay(client, own);
        });
    }
}

/// Start serving on the LAN address only.
pub fn start(address: Ipv4Addr) -> io::Result<()> {
    let at = SocketAddrV4::new(address, 53);
    let datagrams = UdpSocket::bind(at)?;
    let listener = TcpListener::bind(at)?;
    thread::spawn(move || udp(datagrams, address));
    thread::spawn(move || tcp(listener, address));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_query(txid: [u8; 2], name: &str) -> Vec<u8> {
        let mut q = vec![
            txid[0], txid[1], 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // QTYPE=A, QCLASS=IN
        q
    }

    fn sample_response(txid: [u8; 2], name: &str, ttl: u32) -> Vec<u8> {
        let mut r = sample_query(txid, name);
        r[2] = 0x81;
        r[3] = 0x80; // standard response, NOERROR
        r[7] = 1; // ANCOUNT = 1
        r.extend_from_slice(&[0xC0, 0x0C]); // pointer to name at offset 12
        r.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // A, IN
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&[0x00, 0x04, 1, 2, 3, 4]);
        r
    }

    #[test]
    fn cache_hits_rewrites_txid_and_expires() {
        let mut cache = DnsCache::default();
        let now = Instant::now();
        let q1 = sample_query([0xAA, 0xBB], "example.com");
        let resp = sample_response([0xAA, 0xBB], "example.com", 60);
        cache.insert(&q1, &resp, now);

        let q2 = sample_query([0x12, 0x34], "EXAMPLE.COM");
        let hit = cache.lookup(&q2, now + Duration::from_secs(10)).unwrap();
        assert_eq!(&hit[..2], &[0x12, 0x34]);
        assert_eq!(&hit[2..], &resp[2..]);

        // Expired after 61s
        assert!(cache.lookup(&q2, now + Duration::from_secs(61)).is_none());
    }
}
