//! L2CAP sockets (the channels inside a Bluetooth link) and the kernel's HIDP module,
//! which runs a classic HID device once user space hands it the two channels.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use crate::mgmt::{Addr, AddrType, AF_BLUETOOTH};

const BTPROTO_L2CAP: libc::c_int = 0;
const BTPROTO_SCO: libc::c_int = 2;
const BTPROTO_RFCOMM: libc::c_int = 3;
const BTPROTO_HIDP: libc::c_int = 6;
const SOL_SCO: libc::c_int = 17;
const SCO_OPTIONS: libc::c_int = 1;
const SOL_BLUETOOTH: libc::c_int = 274;
const BT_SECURITY: libc::c_int = 4;

pub const PSM_SDP: u16 = 1;
pub const PSM_HID_CONTROL: u16 = 17;
pub const PSM_HID_INTERRUPT: u16 = 19;
/// Audio and video streams (AVDTP): the signalling channel, then the media channel.
pub const PSM_AVDTP: u16 = 25;
/// Remote control (AVCTP): the earbuds' buttons.
pub const PSM_AVCTP: u16 = 23;
/// The fixed channel of the attribute protocol (GATT) on LE links.
pub const CID_ATT: u16 = 4;

/// Security levels: LOW is no encryption; MEDIUM needs an encrypted link, which a bonded
/// device gets from its stored key. Keystrokes must never travel unencrypted.
pub const SECURITY_LOW: u8 = 1;
pub const SECURITY_MEDIUM: u8 = 2;

/// struct sockaddr_l2.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockaddrL2 {
    pub family: u16,
    pub psm: u16,
    pub bdaddr: [u8; 6],
    pub cid: u16,
    pub bdaddr_type: u8,
}

impl SockaddrL2 {
    pub fn new(addr: Addr, kind: AddrType, psm: u16, cid: u16) -> SockaddrL2 {
        SockaddrL2 { family: AF_BLUETOOTH as u16, psm: psm.to_le(), bdaddr: addr.0, cid: cid.to_le(), bdaddr_type: kind as u8 }
    }
}

/// struct sockaddr_rc (RFCOMM, a serial line over Bluetooth).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockaddrRc {
    pub family: u16,
    pub bdaddr: [u8; 6],
    pub channel: u8,
}

/// struct sockaddr_sco (the voice link).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockaddrSco {
    pub family: u16,
    pub bdaddr: [u8; 6],
}

/// struct bt_security.
#[repr(C)]
struct BtSecurity {
    level: u8,
    key_size: u8,
}

/// struct hidp_connadd_req: the two channels and the HID record.
#[repr(C)]
pub struct HidpConnAdd {
    pub ctrl_sock: libc::c_int,
    pub intr_sock: libc::c_int,
    pub parser: u16,
    pub rd_size: u16,
    pub rd_data: *const u8,
    pub country: u8,
    pub subclass: u8,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub flags: u32,
    pub idle_to: u32,
    pub name: [u8; 128],
}

/// _IOW('H', 200, int) and _IOW('H', 201, int).
pub const HIDPCONNADD: libc::c_ulong = 0x4004_48c8;
pub const HIDPCONNDEL: libc::c_ulong = 0x4004_48c9;

/// struct hidp_conndel_req.
#[repr(C)]
pub struct HidpConnDel {
    pub bdaddr: [u8; 6],
    pub flags: u32,
}

/// Tell the device it is being forgotten (a "virtual cable unplug").
pub const HIDP_VIRTUAL_CABLE_UNPLUG: u32 = 1 << 0;

fn os_error(what: &str) -> String {
    format!("{}: {}", what, io::Error::last_os_error())
}

fn new_socket(kind: libc::c_int, protocol: libc::c_int) -> Result<OwnedFd, String> {
    // SAFETY: plain socket call; the descriptor is owned right away.
    let fd = unsafe { libc::socket(AF_BLUETOOTH, kind | libc::SOCK_CLOEXEC, protocol) };
    if fd < 0 {
        return Err(os_error("bluetooth socket"));
    }
    // SAFETY: fd was just created.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `A` must be one of the socket address structures above.
fn bind<A>(fd: RawFd, a: &A) -> Result<(), String> {
    // SAFETY: a valid socket address of the size given.
    if unsafe { libc::bind(fd, (a as *const A).cast(), std::mem::size_of::<A>() as u32) } < 0 {
        return Err(os_error("bind"));
    }
    Ok(())
}

fn set_security(fd: RawFd, level: u8) -> Result<(), String> {
    let s = BtSecurity { level, key_size: 0 };
    // SAFETY: a valid struct bt_security of the size given.
    if unsafe { libc::setsockopt(fd, SOL_BLUETOOTH, BT_SECURITY, (&s as *const BtSecurity).cast(), 2) } < 0 {
        return Err(os_error("security level"));
    }
    Ok(())
}

fn set_blocking(fd: RawFd, blocking: bool) {
    // SAFETY: fcntl on a valid descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, if blocking { flags & !libc::O_NONBLOCK } else { flags | libc::O_NONBLOCK });
    }
}

/// Wait until `fd` can be read (or written); false on timeout.
pub fn wait(fd: RawFd, write: bool, time: Option<Duration>) -> bool {
    let mut p = libc::pollfd { fd, events: if write { libc::POLLOUT } else { libc::POLLIN }, revents: 0 };
    let ms = time.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

/// Open a channel to a device: a PSM on classic links, a fixed channel (CID) on LE.
/// Returns when the channel is up, which includes encryption at `security` MEDIUM.
pub fn connect(addr: Addr, kind: AddrType, psm: u16, cid: u16, security: u8, timeout: Duration) -> Result<OwnedFd, String> {
    let sock = new_socket(libc::SOCK_SEQPACKET, BTPROTO_L2CAP)?;
    let fd = sock.as_raw_fd();
    // Our own side: any adapter; for LE the kernel needs to hear it is an LE socket.
    let local_kind = if kind.is_le() { AddrType::LePublic } else { AddrType::BrEdr };
    bind(fd, &SockaddrL2::new(Addr::default(), local_kind, 0, 0))?;
    set_security(fd, security)?;
    finish_connect(fd, &SockaddrL2::new(addr, kind, psm, cid), timeout)?;
    Ok(sock)
}

/// Connect, waiting at most `timeout`. `A` must be one of the socket address structures.
fn finish_connect<A>(fd: RawFd, remote: &A, timeout: Duration) -> Result<(), String> {
    set_blocking(fd, false);
    // SAFETY: a valid socket address of the size given.
    let r = unsafe { libc::connect(fd, (remote as *const A).cast(), std::mem::size_of::<A>() as u32) };
    if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINPROGRESS) {
        return Err(os_error("connect"));
    }
    if !wait(fd, true, Some(timeout)) {
        return Err("connect: timed out (out of range or asleep?)".into());
    }
    let mut error: libc::c_int = 0;
    let mut len = 4u32;
    // SAFETY: SO_ERROR writes one int.
    unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&mut error as *mut libc::c_int).cast(), &mut len) };
    if error != 0 {
        return Err(format!("connect: {}", io::Error::from_raw_os_error(error)));
    }
    set_blocking(fd, true);
    Ok(())
}

/// A serial channel to a device, encrypted.
pub fn rfcomm_connect(addr: Addr, channel: u8, timeout: Duration) -> Result<OwnedFd, String> {
    let sock = new_socket(libc::SOCK_STREAM, BTPROTO_RFCOMM)?;
    set_security(sock.as_raw_fd(), SECURITY_MEDIUM)?;
    finish_connect(sock.as_raw_fd(), &SockaddrRc { family: AF_BLUETOOTH as u16, bdaddr: addr.0, channel }, timeout)?;
    Ok(sock)
}

/// Our serial channel, for headsets that call us; encrypted links only.
pub fn rfcomm_listen(channel: u8) -> Result<OwnedFd, String> {
    let sock = new_socket(libc::SOCK_STREAM, BTPROTO_RFCOMM)?;
    bind(sock.as_raw_fd(), &SockaddrRc { family: AF_BLUETOOTH as u16, bdaddr: [0; 6], channel })?;
    set_security(sock.as_raw_fd(), SECURITY_MEDIUM)?;
    // SAFETY: listen on a bound socket.
    if unsafe { libc::listen(sock.as_raw_fd(), 2) } < 0 {
        return Err(os_error("listen"));
    }
    Ok(sock)
}

pub fn rfcomm_accept(fd: RawFd) -> Result<(OwnedFd, Addr), String> {
    let mut a = SockaddrRc::default();
    let mut len = std::mem::size_of::<SockaddrRc>() as u32;
    // SAFETY: the kernel writes at most `len` bytes into `a`.
    let n = unsafe { libc::accept4(fd, (&mut a as *mut SockaddrRc).cast(), &mut len, libc::SOCK_CLOEXEC) };
    if n < 0 {
        return Err(os_error("accept"));
    }
    // SAFETY: a new descriptor from accept.
    Ok((unsafe { OwnedFd::from_raw_fd(n) }, Addr(a.bdaddr)))
}

/// A voice link (eSCO where both can), 8 kHz CVSD with 16 bit samples on our side (the
/// kernel's default). Also gives the largest packet it takes.
pub fn sco_connect(addr: Addr, timeout: Duration) -> Result<(OwnedFd, usize), String> {
    let sock = new_socket(libc::SOCK_SEQPACKET, BTPROTO_SCO)?;
    let fd = sock.as_raw_fd();
    bind(fd, &SockaddrSco { family: AF_BLUETOOTH as u16, bdaddr: [0; 6] })?;
    finish_connect(fd, &SockaddrSco { family: AF_BLUETOOTH as u16, bdaddr: addr.0 }, timeout)?;
    let mut mtu: u16 = 0;
    let mut len = 2u32;
    // SAFETY: SCO_OPTIONS writes at most `len` bytes (struct sco_options is one u16).
    let r = unsafe { libc::getsockopt(fd, SOL_SCO, SCO_OPTIONS, (&mut mtu as *mut u16).cast(), &mut len) };
    Ok((sock, if r == 0 && mtu >= 2 { mtu as usize } else { 48 }))
}

/// A classic channel waiting for devices to connect (HID devices reconnect by themselves).
pub fn listen(psm: u16, security: u8) -> Result<OwnedFd, String> {
    let sock = new_socket(libc::SOCK_SEQPACKET, BTPROTO_L2CAP)?;
    bind(sock.as_raw_fd(), &SockaddrL2::new(Addr::default(), AddrType::BrEdr, psm, 0))?;
    set_security(sock.as_raw_fd(), security)?;
    // SAFETY: listen on a bound socket.
    if unsafe { libc::listen(sock.as_raw_fd(), 5) } < 0 {
        return Err(os_error("listen"));
    }
    Ok(sock)
}

/// The next device on a listening channel, and its address.
pub fn accept(fd: RawFd) -> Result<(OwnedFd, Addr), String> {
    let mut a = SockaddrL2::default();
    let mut len = std::mem::size_of::<SockaddrL2>() as u32;
    // SAFETY: the kernel writes at most `len` bytes into `a`.
    let n = unsafe { libc::accept4(fd, (&mut a as *mut SockaddrL2).cast(), &mut len, libc::SOCK_CLOEXEC) };
    if n < 0 {
        return Err(os_error("accept"));
    }
    // SAFETY: a new descriptor from accept.
    Ok((unsafe { OwnedFd::from_raw_fd(n) }, Addr(a.bdaddr)))
}

pub fn send(fd: RawFd, data: &[u8]) -> Result<(), String> {
    // SAFETY: the buffer is valid for its length.
    let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL) };
    if n != data.len() as isize {
        return Err(os_error("send"));
    }
    Ok(())
}

/// One packet, waiting at most `time`. An empty packet means the channel was closed.
pub fn receive(fd: RawFd, time: Option<Duration>) -> Result<Vec<u8>, String> {
    if !wait(fd, false, time) {
        return Err("no answer from the device".into());
    }
    let mut buf = vec![0u8; 4096];
    // SAFETY: the buffer is valid for its length.
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n < 0 {
        return Err(os_error("receive"));
    }
    buf.truncate(n as usize);
    Ok(buf)
}

/// Hand both channels of a classic HID device to the kernel, which makes it an input
/// device. The kernel keeps its own references to the sockets, so ours may be closed.
pub fn hidp_add(ctrl: &OwnedFd, intr: &OwnedFd, hid: &crate::store::Hid, name: &str) -> Result<(), String> {
    let control = new_socket(libc::SOCK_RAW, BTPROTO_HIDP)?;
    let mut req = HidpConnAdd {
        ctrl_sock: ctrl.as_raw_fd(),
        intr_sock: intr.as_raw_fd(),
        parser: hid.parser,
        rd_size: hid.descriptor.len() as u16,
        rd_data: hid.descriptor.as_ptr(),
        country: hid.country,
        subclass: hid.subclass,
        vendor: hid.vendor,
        product: hid.product,
        version: hid.version,
        flags: 0,
        idle_to: 0,
        name: [0; 128],
    };
    for (d, s) in req.name.iter_mut().zip(name.bytes().take(127)) {
        *d = s;
    }
    // SAFETY: the request is a valid hidp_connadd_req; rd_data outlives the call.
    if unsafe { libc::ioctl(control.as_raw_fd(), HIDPCONNADD as _, &mut req) } < 0 {
        return Err(os_error("HIDPCONNADD"));
    }
    Ok(())
}

/// End the kernel's HID session with a device, telling it to forget us too.
pub fn hidp_remove(addr: Addr) -> Result<(), String> {
    let control = new_socket(libc::SOCK_RAW, BTPROTO_HIDP)?;
    let mut req = HidpConnDel { bdaddr: addr.0, flags: HIDP_VIRTUAL_CABLE_UNPLUG };
    // SAFETY: the request is a valid hidp_conndel_req.
    if unsafe { libc::ioctl(control.as_raw_fd(), HIDPCONNDEL as _, &mut req) } < 0 {
        return Err(os_error("HIDPCONNDEL"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn kernel_layouts() {
        // include/net/bluetooth/l2cap.h: struct sockaddr_l2 (x86_64).
        assert_eq!(size_of::<SockaddrL2>(), 14);
        assert_eq!((offset_of!(SockaddrL2, psm), offset_of!(SockaddrL2, bdaddr), offset_of!(SockaddrL2, cid), offset_of!(SockaddrL2, bdaddr_type)), (2, 4, 10, 12));
        // net/bluetooth/hidp/hidp.h: struct hidp_connadd_req.
        assert_eq!(size_of::<HidpConnAdd>(), 168);
        assert_eq!(offset_of!(HidpConnAdd, rd_size), 10);
        assert_eq!(offset_of!(HidpConnAdd, rd_data), 16);
        assert_eq!(offset_of!(HidpConnAdd, country), 24);
        assert_eq!(offset_of!(HidpConnAdd, vendor), 26);
        assert_eq!(offset_of!(HidpConnAdd, flags), 32);
        assert_eq!(offset_of!(HidpConnAdd, name), 40);
        // struct hidp_conndel_req: bdaddr_t, then a u32 after two bytes of padding.
        assert_eq!(size_of::<HidpConnDel>(), 12);
        assert_eq!(offset_of!(HidpConnDel, flags), 8);
        assert_eq!(size_of::<BtSecurity>(), 2);
        // include/net/bluetooth/rfcomm.h and sco.h.
        assert_eq!((size_of::<SockaddrRc>(), offset_of!(SockaddrRc, channel)), (10, 8));
        assert_eq!(size_of::<SockaddrSco>(), 8);
        // _IOW('H', 200, int).
        assert_eq!(HIDPCONNADD, (1 << 30) | (4 << 16) | ((b'H' as libc::c_ulong) << 8) | 200);
    }

    #[test]
    fn address_byte_order() {
        let a = SockaddrL2::new(Addr::parse("01:02:03:04:05:06").unwrap(), AddrType::LeRandom, 0x0011, CID_ATT);
        assert_eq!(a.bdaddr, [6, 5, 4, 3, 2, 1]);
        assert_eq!(a.psm.to_ne_bytes(), [0x11, 0]);
        assert_eq!(a.cid.to_ne_bytes(), [4, 0]);
        assert_eq!(a.bdaddr_type, 2);
    }
}
