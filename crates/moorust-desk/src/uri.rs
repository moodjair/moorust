//! `text/uri-list`, the way files travel in drag and drop: one `file://` URI a line, with
//! every byte of the path that is not plainly safe written as %XX (spaces, non-ASCII names).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const URI_LIST: &str = "text/uri-list";

/// `file:///home/budi/My%20Notes.txt` for `/home/budi/My Notes.txt`.
pub fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// A list of paths as `text/uri-list`: lines ending in CR LF, as RFC 2483 asks.
pub fn encode(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| file_uri(p) + "\r\n").collect()
}

/// The local paths in a `text/uri-list`. Comments, other schemes (a web link dragged from
/// the browser) and files on other hosts are left out. Bare absolute paths, which some
/// programs send, are taken as they are.
pub fn decode(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            if l.starts_with('/') {
                return Some(PathBuf::from(l));
            }
            let rest = l.strip_prefix("file://")?;
            // file:///path, or file://localhost/path.
            let at = rest.find('/')?;
            let host = &rest[..at];
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            let bytes = unescape(&rest[at..])?;
            Some(PathBuf::from(OsStr::from_bytes(&bytes)))
        })
        .collect()
}

fn unescape(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_and_utf8_are_escaped() {
        assert_eq!(file_uri(Path::new("/home/budi/My Notes.txt")), "file:///home/budi/My%20Notes.txt");
        assert_eq!(file_uri(Path::new("/data/Café/ä#1")), "file:///data/Caf%C3%A9/%C3%A4%231");
        assert_eq!(file_uri(Path::new("/a-b_c.d~e")), "file:///a-b_c.d~e");
    }

    #[test]
    fn round_trip() {
        let paths = vec![PathBuf::from("/home/budi/My Notes.txt"), PathBuf::from("/data/Café/100%.png"), PathBuf::from("/tmp/a\nb")];
        let text = encode(&paths);
        assert!(text.ends_with("\r\n"));
        assert_eq!(text.lines().count(), 3);
        assert_eq!(decode(&text), paths);
    }

    #[test]
    fn only_local_files() {
        let text = "# from a browser\r\nhttps://example.com/x\r\nfile://localhost/etc/hosts\r\nfile://other/etc/passwd\r\n/tmp/plain\r\nfile:///bad%zz\r\n";
        assert_eq!(decode(text), vec![PathBuf::from("/etc/hosts"), PathBuf::from("/tmp/plain")]);
    }
}
