//! The SFTP wire format, version 3 (draft-ietf-secsh-filexfer-02), as spoken by OpenSSH,
//! WinSCP and FileZilla. The server (`sftp-server`) and our clients (`scp`, `sftp`) share it.
//!
//! Every packet is `u32 length, u8 type, payload`; requests other than INIT carry a
//! `u32 id` first, and the reply repeats it, so a client may have many requests in flight.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

pub const INIT: u8 = 1;
pub const VERSION: u8 = 2;
pub const OPEN: u8 = 3;
pub const CLOSE: u8 = 4;
pub const READ: u8 = 5;
pub const WRITE: u8 = 6;
pub const LSTAT: u8 = 7;
pub const FSTAT: u8 = 8;
pub const SETSTAT: u8 = 9;
pub const FSETSTAT: u8 = 10;
pub const OPENDIR: u8 = 11;
pub const READDIR: u8 = 12;
pub const REMOVE: u8 = 13;
pub const MKDIR: u8 = 14;
pub const RMDIR: u8 = 15;
pub const REALPATH: u8 = 16;
pub const STAT: u8 = 17;
pub const RENAME: u8 = 18;
pub const READLINK: u8 = 19;
pub const SYMLINK: u8 = 20;
pub const STATUS: u8 = 101;
pub const HANDLE: u8 = 102;
pub const DATA: u8 = 103;
pub const NAME: u8 = 104;
pub const ATTRS: u8 = 105;
pub const EXTENDED: u8 = 200;
pub const EXTENDED_REPLY: u8 = 201;

/// Status codes.
pub const FX_OK: u32 = 0;
pub const FX_EOF: u32 = 1;
pub const FX_NO_SUCH_FILE: u32 = 2;
pub const FX_PERMISSION_DENIED: u32 = 3;
pub const FX_FAILURE: u32 = 4;
pub const FX_BAD_MESSAGE: u32 = 5;
pub const FX_OP_UNSUPPORTED: u32 = 8;

/// Open flags.
pub const FXF_READ: u32 = 0x01;
pub const FXF_WRITE: u32 = 0x02;
pub const FXF_APPEND: u32 = 0x04;
pub const FXF_CREAT: u32 = 0x08;
pub const FXF_TRUNC: u32 = 0x10;
pub const FXF_EXCL: u32 = 0x20;

/// Attribute flags.
pub const ATTR_SIZE: u32 = 0x01;
pub const ATTR_UIDGID: u32 = 0x02;
pub const ATTR_PERMISSIONS: u32 = 0x04;
pub const ATTR_ACMODTIME: u32 = 0x08;
pub const ATTR_EXTENDED: u32 = 0x8000_0000;

/// What we promise in `limits@openssh.com` (the same numbers as OpenSSH): a client then
/// reads and writes in 255 KiB pieces instead of 32 KiB ones.
pub const MAX_PACKET: u64 = 256 * 1024;
pub const MAX_IO: u64 = MAX_PACKET - 1024;
/// What we accept from the other side: generous, since some clients ignore the limits,
/// but bounded so a bogus length cannot make us allocate gigabytes.
pub const MAX_INCOMING: usize = 1 << 20;

/// Reads the fields of one packet; every getter returns None when the packet is too short,
/// which the caller turns into SSH_FX_BAD_MESSAGE instead of trusting the input.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_be_bytes(b.try_into().unwrap()))
    }

    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    pub fn string(&mut self) -> Option<String> {
        self.bytes().map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn attrs(&mut self) -> Option<Attrs> {
        let flags = self.u32()?;
        let mut a = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.uid_gid = Some((self.u32()?, self.u32()?));
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.perms = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            a.times = Some((self.u32()?, self.u32()?));
        }
        if flags & ATTR_EXTENDED != 0 {
            // Vendor extensions: read past them, nothing here uses any.
            for _ in 0..self.u32()? {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Some(a)
    }
}

/// Builds one packet; `finish` fills in the length in front.
pub struct Out {
    pub buf: Vec<u8>,
}

impl Out {
    pub fn new(kind: u8) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0, 0, 0, 0, kind]);
        Out { buf }
    }

    /// A reply or request: the type, then the request id.
    pub fn with_id(kind: u8, id: u32) -> Self {
        let mut o = Out::new(kind);
        o.u32(id);
        o
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v);
        self
    }

    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }

    pub fn attrs(&mut self, a: &Attrs) -> &mut Self {
        let mut flags = 0;
        flags |= if a.size.is_some() { ATTR_SIZE } else { 0 };
        flags |= if a.uid_gid.is_some() { ATTR_UIDGID } else { 0 };
        flags |= if a.perms.is_some() { ATTR_PERMISSIONS } else { 0 };
        flags |= if a.times.is_some() { ATTR_ACMODTIME } else { 0 };
        self.u32(flags);
        if let Some(s) = a.size {
            self.u64(s);
        }
        if let Some((u, g)) = a.uid_gid {
            self.u32(u).u32(g);
        }
        if let Some(p) = a.perms {
            self.u32(p);
        }
        if let Some((at, mt)) = a.times {
            self.u32(at).u32(mt);
        }
        self
    }

    pub fn finish(mut self) -> Vec<u8> {
        let len = (self.buf.len() - 4) as u32;
        self.buf[..4].copy_from_slice(&len.to_be_bytes());
        self.buf
    }
}

/// File attributes; a field is None when the other side did not send it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Attrs {
    pub size: Option<u64>,
    pub uid_gid: Option<(u32, u32)>,
    /// Mode bits including the file type (S_IFDIR...), as stat(2) gives them.
    pub perms: Option<u32>,
    /// (atime, mtime) in seconds since 1970.
    pub times: Option<(u32, u32)>,
}

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
#[cfg(test)]
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

impl Attrs {
    pub fn from_metadata(m: &Metadata) -> Attrs {
        Attrs {
            size: Some(m.size()),
            uid_gid: Some((m.uid(), m.gid())),
            perms: Some(m.mode()),
            times: Some((clamp_time(m.atime()), clamp_time(m.mtime()))),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.perms.is_some_and(|p| p & S_IFMT == S_IFDIR)
    }

    #[cfg(test)]
    pub fn is_regular(&self) -> bool {
        self.perms.is_some_and(|p| p & S_IFMT == S_IFREG)
    }
}

/// SFTP v3 times are unsigned 32-bit: before 1970 becomes 0, after 2106 the maximum.
fn clamp_time(t: i64) -> u32 {
    t.clamp(0, u32::MAX as i64) as u32
}

/// `drwxr-xr-x` from a mode.
pub fn mode_string(mode: u32) -> String {
    let kind = match mode & S_IFMT {
        S_IFDIR => 'd',
        S_IFLNK => 'l',
        0o020000 => 'c',
        0o060000 => 'b',
        0o010000 => 'p',
        0o140000 => 's',
        _ => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(kind);
    for (i, shift) in [6u32, 3, 0].iter().enumerate() {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        // setuid, setgid and sticky share the x column with their own letters.
        let special = mode & [0o4000, 0o2000, 0o1000][i] != 0;
        let x = bits & 1 != 0;
        s.push(match (special, x, i) {
            (true, true, 2) => 't',
            (true, false, 2) => 'T',
            (true, true, _) => 's',
            (true, false, _) => 'S',
            (false, true, _) => 'x',
            (false, false, _) => '-',
        });
    }
    s
}

/// (year, month, day) from days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The `ls -l` line OpenSSH puts in READDIR replies (some clients show it as it is):
/// `-rw-r--r--    1 budi     budi         1234 Dec 10 12:00 name`. Times are UTC.
pub fn longname(name: &str, m: &Metadata, owner: &str, group: &str, now: i64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = m.mtime();
    let (y, mo, d) = civil_from_days(t.div_euclid(86400));
    // Like ls: the time of day for the last six months, the year for anything older or in the future.
    let when = if t <= now && now - t < 182 * 86400 {
        let s = t.rem_euclid(86400);
        format!("{:02}:{:02}", s / 3600, s % 3600 / 60)
    } else {
        format!(" {}", y)
    };
    format!(
        "{} {:>4} {:<8} {:<8} {:>8} {} {:>2} {:>5} {}",
        mode_string(m.mode()),
        m.nlink(),
        owner,
        group,
        m.size(),
        MONTHS[(mo - 1) as usize],
        d,
        when,
        name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attrs_roundtrip() {
        let a = Attrs { size: Some(1 << 40), uid_gid: Some((1000, 100)), perms: Some(0o100644), times: Some((1, 2)) };
        let mut o = Out::new(ATTRS);
        o.u32(7).attrs(&a);
        let pkt = o.finish();
        assert_eq!(u32::from_be_bytes(pkt[..4].try_into().unwrap()) as usize, pkt.len() - 4);
        let mut r = Reader::new(&pkt[4..]);
        assert_eq!((r.u8(), r.u32()), (Some(ATTRS), Some(7)));
        assert_eq!(r.attrs(), Some(a));
        assert!(r.u8().is_none(), "nothing left over");
        // Only some fields present, as a client sends for chmod.
        let mut o = Out::new(SETSTAT);
        o.attrs(&Attrs { perms: Some(0o600), ..Default::default() });
        let pkt = o.finish();
        let mut r = Reader::new(&pkt[5..]);
        assert_eq!(r.attrs(), Some(Attrs { perms: Some(0o600), ..Default::default() }));
    }

    #[test]
    fn extended_attrs_are_skipped_and_short_packets_refused() {
        let mut o = Out::new(SETSTAT);
        o.u32(ATTR_SIZE | ATTR_EXTENDED).u64(5).u32(1).str("vendor@x").str("v").u32(42);
        let pkt = o.finish();
        let mut r = Reader::new(&pkt[5..]);
        assert_eq!(r.attrs().unwrap().size, Some(5));
        assert_eq!(r.u32(), Some(42));
        // A string claiming more bytes than the packet holds.
        let mut r = Reader::new(&[0, 0, 0, 9, b'a']);
        assert!(r.bytes().is_none());
        let mut r = Reader::new(&[0xff, 0xff, 0xff, 0xff]);
        assert!(r.bytes().is_none());
        assert!(Reader::new(&[0, 0, 0, ATTR_SIZE as u8, 1]).attrs().is_none());
    }

    #[test]
    fn listing_text() {
        assert_eq!(mode_string(0o040755), "drwxr-xr-x");
        assert_eq!(mode_string(0o104755), "-rwsr-xr-x");
        assert_eq!(mode_string(0o041777), "drwxrwxrwt");
        assert_eq!(mode_string(0o120777), "lrwxrwxrwx");
        assert_eq!(mode_string(0o100640), "-rw-r-----");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20797), (2026, 12, 10));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }
}
