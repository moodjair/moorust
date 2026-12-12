//! `moorust pkg`: programs that are not part of the system image. Each one is a single static
//! binary, downloaded from the project's own release page and checked against a SHA-256
//! written down here, so a changed or tampered file is refused whatever the network does.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

include!("pkg_index.rs");

const USAGE: &str = "usage:
  moorust pkg list                    what can be installed, and what is
  moorust pkg install NAME...         download, check and install into /data/bin
  moorust pkg remove NAME...
  moorust pkg info NAME
Your own entries go in /etc/pkg.list, one per line:
  NAME VERSION SHA256 FILE-IN-ARCHIVE URL  description";

struct Entry {
    name: String,
    version: String,
    sha256: String,
    member: String,
    url: String,
    about: String,
}

fn parse_line(line: &str) -> Option<Entry> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut it = line.splitn(6, char::is_whitespace);
    let (name, version, sha256, member, url) = (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    Some(Entry {
        name: name.into(),
        version: version.into(),
        sha256: sha256.to_ascii_lowercase(),
        member: member.into(),
        url: url.into(),
        about: it.next().unwrap_or("").trim().into(),
    })
}

fn entries() -> Vec<Entry> {
    let mut all: Vec<Entry> = INDEX.lines().filter_map(parse_line).collect();
    // Entries the user wrote come later and win.
    let list = std::env::var("MOORUST_PKG_LIST").unwrap_or_else(|_| "/etc/pkg.list".into());
    if let Ok(text) = fs::read_to_string(list) {
        for e in text.lines().filter_map(parse_line) {
            all.retain(|x| x.name != e.name);
            all.push(e);
        }
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

fn root() -> PathBuf {
    PathBuf::from(std::env::var("MOORUST_PKG_DIR").unwrap_or_else(|_| "/data".into()))
}

fn installed(name: &str) -> Option<String> {
    fs::read_to_string(root().join("pkg").join(name)).ok().map(|t| t.split_whitespace().next().unwrap_or("").to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Download into `dest`, returning the SHA-256 of what arrived.
fn download(url: &str, dest: &PathBuf) -> Result<String, String> {
    let mut opts = moorust_fetch::Options::new();
    let mut response = match moorust_fetch::request(url, &opts) {
        Ok(r) => r,
        // A clock that is wrong makes every certificate look expired. The SHA-256 below still
        // decides whether the file is the right one, so carry on without the certificate check.
        Err(e) if e.contains("NotValidYet") || e.contains("Expired") || e.contains("not valid") => {
            eprintln!("pkg: the certificate was refused ({}); the clock may be wrong. Checking by SHA-256 only.", e);
            opts.verify = false;
            moorust_fetch::request(url, &opts)?
        }
        Err(e) => return Err(e),
    };
    if response.status != 200 {
        return Err(format!("the server answered {} for {}", response.status, url));
    }
    let total = response.content_length();
    let mut file = fs::File::create(dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    let (mut hash, mut done, mut buf) = (Sha256::new(), 0u64, vec![0u8; 65536]);
    let mut shown = 0u64;
    loop {
        let n = response.read(&mut buf).map_err(|e| format!("download: {}", e))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {}", dest.display(), e))?;
        done += n as u64;
        if done - shown >= 1 << 20 {
            shown = done;
            match total {
                Some(t) => eprint!("\r  {} of {} MB", done >> 20, t >> 20),
                None => eprint!("\r  {} MB", done >> 20),
            }
        }
    }
    eprint!("\r                    \r");
    Ok(hex(&hash.finalize()))
}

/// Pull one file out of a .tar.gz (or take the file as it is, for a plain binary).
fn extract(archive: &PathBuf, e: &Entry, out: &PathBuf) -> Result<(), String> {
    if e.url.ends_with(".zip") {
        return extract_zip(archive, &e.member, out);
    }
    let is_archive = e.url.ends_with(".tar.gz") || e.url.ends_with(".tgz");
    if !is_archive {
        fs::copy(archive, out).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let file = fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    for entry in tar.entries().map_err(|e| format!("not a readable archive: {}", e))? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        if path.file_name().is_some_and(|n| n == e.member.as_str()) {
            let mut dest = fs::File::create(out).map_err(|e| format!("{}: {}", out.display(), e))?;
            std::io::copy(&mut entry, &mut dest).map_err(|e| format!("{}: {}", out.display(), e))?;
            return Ok(());
        }
    }
    Err(format!("'{}' is not in the archive", e.member))
}

/// Pull one file out of a .zip, matched by its last path component.
fn extract_zip(archive: &PathBuf, member: &str, out: &PathBuf) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("not a readable archive: {}", e))?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        if entry.is_dir() || entry.name().map_or(true, |n| n.rsplit('/').next() != Some(member)) {
            continue;
        }
        let mut dest = fs::File::create(out).map_err(|e| format!("{}: {}", out.display(), e))?;
        std::io::copy(&mut entry, &mut dest).map_err(|e| format!("{}: {}", out.display(), e))?;
        return Ok(());
    }
    Err(format!("'{}' is not in the archive", member))
}

fn install_one(e: &Entry) -> Result<(), String> {
    if installed(&e.name).as_deref() == Some(e.version.as_str()) && root().join("bin").join(&e.name).exists() {
        println!("{} {} is already installed", e.name, e.version);
        return Ok(());
    }
    let (bin, state) = (root().join("bin"), root().join("pkg"));
    for d in [&bin, &state] {
        fs::create_dir_all(d).map_err(|err| format!("{}: {} (is the data disk mounted?)", d.display(), err))?;
    }
    println!("{} {}: downloading...", e.name, e.version);
    let temp = state.join(format!(".{}.download", e.name));
    let staged = bin.join(format!(".{}.new", e.name));
    let result = download(&e.url, &temp).and_then(|sum| {
        if sum != e.sha256 {
            return Err(format!(
                "the download does not match the expected SHA-256, so it was NOT installed\n  expected {}\n  got      {}",
                e.sha256, sum
            ));
        }
        extract(&temp, e, &staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        fs::rename(&staged, bin.join(&e.name)).map_err(|e| e.to_string())?;
        fs::write(state.join(&e.name), format!("{} {}\n", e.version, e.sha256)).map_err(|e| e.to_string())
    });
    let _ = fs::remove_file(&temp);
    let _ = fs::remove_file(&staged);
    result?;
    println!("{} {} installed in {}", e.name, e.version, bin.display());
    Ok(())
}

fn find<'a>(all: &'a [Entry], name: &str) -> Result<&'a Entry, String> {
    all.iter().find(|e| e.name == name).ok_or_else(|| format!("unknown program '{}' (moorust pkg list)", name))
}

pub fn run(args: &[String]) -> Result<(), String> {
    let all = entries();
    match args.first().map(String::as_str) {
        Some("list") | None => {
            println!("{:<10} {:<9} {:<4} ABOUT", "NAME", "VERSION", "HAVE");
            for e in &all {
                let have = match installed(&e.name) {
                    Some(v) if v == e.version => "yes",
                    Some(_) => "old",
                    None => "",
                };
                println!("{:<10} {:<9} {:<4} {}", e.name, e.version, have, e.about);
            }
            Ok(())
        }
        Some("install") => {
            if args.len() < 2 {
                return Err(USAGE.into());
            }
            let mut failed = Vec::new();
            for name in &args[1..] {
                if let Err(err) = find(&all, name).and_then(install_one) {
                    eprintln!("pkg: {}: {}", name, err);
                    failed.push(name.as_str());
                }
            }
            if failed.is_empty() { Ok(()) } else { Err(format!("not installed: {}", failed.join(" "))) }
        }
        Some("remove") => {
            if args.len() < 2 {
                return Err(USAGE.into());
            }
            for name in &args[1..] {
                if installed(name).is_none() {
                    return Err(format!("'{}' is not installed", name));
                }
                let _ = fs::remove_file(root().join("bin").join(name));
                let _ = fs::remove_file(root().join("pkg").join(name));
                println!("{} removed", name);
            }
            Ok(())
        }
        Some("info") => {
            let e = find(&all, args.get(1).ok_or(USAGE)?)?;
            println!("{} {}\n  {}\n  from   {}\n  sha256 {}\n  state  {}", e.name, e.version, e.about, e.url, e.sha256,
                installed(&e.name).map_or("not installed".to_string(), |v| format!("installed ({})", v)));
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let sha = "a".repeat(64);
        let e = parse_line(&format!("rg 1.0 {} rg https://x.example/rg.tar.gz  cari teks", sha)).unwrap();
        assert_eq!((e.name.as_str(), e.member.as_str(), e.about.as_str()), ("rg", "rg", "cari teks"));
        assert!(parse_line("# comment").is_none());
        assert!(parse_line("rg 1.0 short rg https://x").is_none());
        assert!(parse_line(&format!("../x 1 {} x https://x", sha)).is_none());
        assert!(INDEX.lines().filter_map(parse_line).count() >= 8, "the built-in index must parse");
    }

    #[test]
    fn built_in_index_is_pinned_and_complete() {
        let all: Vec<Entry> = INDEX.lines().filter_map(parse_line).collect();
        // Every line of the index parsed (a typo would silently drop a program).
        assert_eq!(all.len(), INDEX.lines().filter(|l| !l.trim().is_empty()).count());
        for name in ["rg", "fd", "dust", "procs", "tokei", "hyperfine", "zoxide", "just", "gping"] {
            assert!(all.iter().any(|e| e.name == name), "{} is missing", name);
        }
        for e in &all {
            assert!(e.url.starts_with("https://"), "{}: not HTTPS", e.name);
            assert!(e.url.ends_with(".tar.gz") || e.url.ends_with(".zip"), "{}: unsupported archive", e.name);
        }
        let mut sums: Vec<&str> = all.iter().map(|e| e.sha256.as_str()).collect();
        sums.sort();
        sums.dedup();
        assert_eq!(sums.len(), all.len(), "two programs share a checksum");
    }

    #[test]
    fn zip_member_is_found_by_file_name() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("moorust-pkg-zip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("a.zip");
        {
            let mut z = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("docs/README", opts).unwrap();
            z.write_all(b"no").unwrap();
            z.start_file("bin/tool", opts).unwrap();
            z.write_all(b"binary").unwrap();
            z.finish().unwrap();
        }
        let out = dir.join("out");
        extract_zip(&archive, "tool", &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"binary");
        assert!(extract_zip(&archive, "missing", &out).unwrap_err().contains("not in the archive"));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Serve one file over HTTP on a local port, once per connection.
    fn serve(body: Vec<u8>) -> String {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        format!("http://127.0.0.1:{}/tool.tar.gz", port)
    }

    #[test]
    fn install_checks_the_pinned_sha256() {
        let dir = std::env::temp_dir().join(format!("moorust-pkg-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "tool-1.0/tool", &b"hello"[..]).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        let archive = gz.finish().unwrap();
        let sum = hex(&Sha256::digest(&archive));
        let url = serve(archive);
        std::env::set_var("MOORUST_PKG_DIR", &dir);
        let good = parse_line(&format!("tool 1.0 {} tool {} test", sum, url)).unwrap();
        install_one(&good).unwrap();
        let bin = dir.join("bin/tool");
        assert_eq!(fs::read(&bin).unwrap(), b"hello");
        assert_eq!(fs::metadata(&bin).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(installed("tool").as_deref(), Some("1.0"));
        // A different checksum refuses the same bytes and leaves nothing behind.
        fs::remove_file(&bin).unwrap();
        fs::remove_file(dir.join("pkg/tool")).unwrap();
        let bad = parse_line(&format!("tool 1.0 {} tool {} test", "0".repeat(64), url)).unwrap();
        let err = install_one(&bad).unwrap_err();
        assert!(err.contains("does not match"), "{}", err);
        assert!(!bin.exists() && installed("tool").is_none());
        std::env::remove_var("MOORUST_PKG_DIR");
        fs::remove_dir_all(&dir).unwrap();
    }
}
