//! Downloads for the browser. The browser itself cannot reach the user's folders, so this
//! small helper, running as the user, fetches the addresses it is sent.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ipc;

/// A file name from the end of an address: nothing that could leave the folder or hide.
fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.split_once("://").map_or("", |p| p.1).split_once('/').map_or("", |p| p.1).rsplit('/').next().unwrap_or("");
    let bytes = last.as_bytes();
    let (mut raw, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| last.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        raw.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    let name: String = String::from_utf8_lossy(&raw).chars().map(|c| if c.is_ascii_alphanumeric() || "._-+ ()".contains(c) { c } else { '_' }).collect();
    let name = name.trim_start_matches(['.', ' ']);
    let name: String = name.chars().rev().take(120).collect::<Vec<_>>().into_iter().rev().collect();
    if name.is_empty() { "download".into() } else { name }
}

/// A file that did not exist before; links are never followed.
fn create(folder: &Path, name: &str) -> io::Result<(PathBuf, fs::File)> {
    for n in 1..1000 {
        let path = folder.join(if n == 1 { name.to_string() } else { format!("{}-{}", n, name) });
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many files of that name"))
}

fn fetch(url: &str, folder: &Path) -> Result<String, String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("only web addresses are downloaded".into());
    }
    let (path, file) = create(folder, &file_name(url)).map_err(|e| e.to_string())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    ipc::notify(&format!("Downloading {}", name));
    let done = Command::new("/bin/curl").args(["-s", "-f", "-L", url]).stdin(Stdio::null()).stdout(file).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if done {
        Ok(name)
    } else {
        let _ = fs::remove_file(&path);
        Err(format!("{} could not be downloaded", name))
    }
}

/// Each packet on standard input is one address; ends when the browser is gone.
pub fn helper(folder: &str) -> Result<(), String> {
    let mut buffer = [0u8; 4096];
    loop {
        // SAFETY: receiving into the buffer.
        let n = unsafe { libc::recv(0, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
        if n <= 0 {
            return Ok(());
        }
        let url = String::from_utf8_lossy(&buffer[..n as usize]).into_owned();
        let news = match fetch(&url, Path::new(folder)) {
            Ok(name) => {
                ipc::notify(&format!("Downloaded {}", name));
                format!("done\t{}", name)
            }
            Err(e) => {
                ipc::notify(&e);
                format!("failed\t{}", file_name(&url))
            }
        };
        // Tell the browser too, for its download bar; it may be gone already.
        // SAFETY: sending bytes on standard input, which is the browser's socket.
        unsafe { libc::send(0, news.as_ptr().cast(), news.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(file_name("https://x.example/a/b%20c.tar.gz?x=/etc"), "b c.tar.gz");
        assert_eq!(file_name("https://x.example/..%2f..%2fetc%2fpasswd"), "_.._etc_passwd");
        assert_eq!(file_name("https://x.example/.profile"), "profile");
        assert_eq!(file_name("https://x.example/"), "download");
    }
}
