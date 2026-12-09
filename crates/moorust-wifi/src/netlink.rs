//! The small part of generic netlink that nl80211 needs.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

const NETLINK_GENERIC: libc::c_int = 16;
const SOL_NETLINK: libc::c_int = 270;
const NETLINK_ADD_MEMBERSHIP: libc::c_int = 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
pub const F_REQUEST: u16 = 1;
pub const F_ACK: u16 = 4;
pub const F_DUMP: u16 = 0x300;

pub fn attr(kind: u16, data: &[u8]) -> Vec<u8> {
    let len = 4 + data.len();
    let mut v = Vec::with_capacity(len + 3);
    v.extend((len as u16).to_ne_bytes());
    v.extend(kind.to_ne_bytes());
    v.extend(data);
    v.resize(len.div_ceil(4) * 4, 0);
    v
}

pub fn nested(kind: u16, parts: &[Vec<u8>]) -> Vec<u8> {
    attr(kind | 0x8000, &parts.concat())
}

pub fn attr_u32(kind: u16, n: u32) -> Vec<u8> {
    attr(kind, &n.to_ne_bytes())
}

/// Iterate over (type, payload) pairs.
pub fn attrs(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if data.len() < 4 {
            return None;
        }
        let len = u16::from_ne_bytes([data[0], data[1]]) as usize;
        let kind = u16::from_ne_bytes([data[2], data[3]]) & 0x3fff;
        if len < 4 || len > data.len() {
            return None;
        }
        let payload = &data[4..len];
        data = &data[(len.div_ceil(4) * 4).min(data.len())..];
        Some((kind, payload))
    })
}

pub fn find<'a>(data: &'a [u8], kind: u16) -> Option<&'a [u8]> {
    attrs(data).find(|(k, _)| *k == kind).map(|(_, v)| v)
}

/// One generic netlink message: its command and attributes.
pub struct Message {
    pub family: u16,
    pub command: u8,
    pub attrs: Vec<u8>,
}

pub struct Socket {
    fd: OwnedFd,
    sequence: u32,
}

impl Socket {
    pub fn new() -> io::Result<Socket> {
        // SAFETY: a new descriptor that OwnedFd then owns.
        let fd = unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, NETLINK_GENERIC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        // Bind now, so that the socket has its own port number. An unbound socket has number
        // 0, the same as the kernel's broadcasts come from, and is skipped by them.
        // SAFETY: an all-zero sockaddr_nl with only the family set; the length is its size.
        unsafe {
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            let bound = libc::bind(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_nl).cast(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            );
            if bound != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // Scan results of a busy building are large.
        let size: libc::c_int = 1 << 20;
        // SAFETY: pointer and length describe a live integer.
        unsafe {
            libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&size as *const libc::c_int).cast(), 4);
        }
        Ok(Socket { fd, sequence: 0 })
    }

    pub fn fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    pub fn subscribe(&self, group: u32) -> io::Result<()> {
        // SAFETY: pointer and length describe a live integer.
        let r = unsafe {
            libc::setsockopt(self.fd(), SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, (&group as *const u32).cast(), 4)
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn send(&mut self, family: u16, command: u8, flags: u16, attributes: &[Vec<u8>]) -> io::Result<()> {
        let body = attributes.concat();
        let len = 16 + 4 + body.len();
        self.sequence += 1;
        let mut m = Vec::with_capacity(len);
        m.extend((len as u32).to_ne_bytes());
        m.extend(family.to_ne_bytes());
        m.extend(flags.to_ne_bytes());
        m.extend(self.sequence.to_ne_bytes());
        m.extend(0u32.to_ne_bytes());
        m.extend([command, 1, 0, 0]);
        m.extend(body);
        // SAFETY: the buffer is valid for its length.
        if unsafe { libc::send(self.fd(), m.as_ptr().cast(), m.len(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// One datagram as (sequence, type, body) records; None after `wait`.
    fn receive(&self, wait: Duration) -> io::Result<Option<Vec<(u32, u16, Vec<u8>)>>> {
        let mut poll = libc::pollfd { fd: self.fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll, 1, wait.as_millis().min(60_000) as libc::c_int) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(None) } else { Err(e) };
        }
        if ready == 0 {
            return Ok(None);
        }
        let mut buf = vec![0u8; 1 << 16];
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::recv(self.fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut out = Vec::new();
        let mut data = &buf[..n as usize];
        while data.len() >= 16 {
            let len = u32::from_ne_bytes(data[..4].try_into().unwrap()) as usize;
            if len < 16 || len > data.len() {
                break;
            }
            let kind = u16::from_ne_bytes(data[4..6].try_into().unwrap());
            let sequence = u32::from_ne_bytes(data[8..12].try_into().unwrap());
            out.push((sequence, kind, data[16..len].to_vec()));
            data = &data[(len.div_ceil(4) * 4).min(data.len())..];
        }
        Ok(Some(out))
    }

    /// Send a request and collect the replies until the acknowledgement or end of dump.
    pub fn request(&mut self, family: u16, command: u8, flags: u16, attributes: &[Vec<u8>]) -> io::Result<Vec<Vec<u8>>> {
        self.send(family, command, flags | F_REQUEST, attributes)?;
        let mut replies = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let Some(records) = self.receive(Duration::from_millis(500))? else {
                continue;
            };
            for (sequence, kind, body) in records {
                if sequence != self.sequence {
                    continue;
                }
                match kind {
                    NLMSG_ERROR if body.len() >= 4 => {
                        let code = i32::from_ne_bytes(body[..4].try_into().unwrap());
                        return if code == 0 { Ok(replies) } else { Err(io::Error::from_raw_os_error(-code)) };
                    }
                    NLMSG_DONE => return Ok(replies),
                    _ if body.len() >= 4 => replies.push(body[4..].to_vec()),
                    _ => {}
                }
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    /// Multicast events received within `wait`.
    pub fn events(&self, wait: Duration) -> io::Result<Vec<Message>> {
        Ok(self
            .receive(wait)?
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, _, body)| body.len() >= 4)
            .map(|(_, kind, body)| Message { family: kind, command: body[0], attrs: body[4..].to_vec() })
            .collect())
    }
}

/// A generic netlink family: its id and multicast groups.
pub fn family(socket: &mut Socket, name: &str) -> io::Result<(u16, Vec<(String, u32)>)> {
    const CTRL: u16 = 16;
    let replies = socket.request(CTRL, 3, F_ACK, &[attr(2, format!("{}\0", name).as_bytes())])?;
    let reply = replies.first().ok_or(io::ErrorKind::NotFound)?;
    let id = find(reply, 1)
        .and_then(|v| v.get(..2))
        .map(|v| u16::from_ne_bytes([v[0], v[1]]))
        .ok_or(io::ErrorKind::InvalidData)?;
    let groups = find(reply, 7)
        .map(|list| {
            attrs(list)
                .filter_map(|(_, g)| {
                    let name = String::from_utf8_lossy(find(g, 1)?).trim_end_matches('\0').to_string();
                    let id = u32::from_ne_bytes(find(g, 2)?.get(..4)?.try_into().ok()?);
                    Some((name, id))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((id, groups))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_roundtrip() {
        let data = [attr(1, b"abc"), nested(2, &[attr_u32(3, 7)])].concat();
        assert_eq!(find(&data, 1), Some(&b"abc"[..]));
        assert_eq!(find(find(&data, 2).unwrap(), 3), Some(&7u32.to_ne_bytes()[..]));
        assert_eq!(find(&data, 9), None);
        assert_eq!(attrs(&[9, 0, 0, 0]).count(), 0);
    }
}
