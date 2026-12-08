//! Container root filesystems under /data/box.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;

use flate2::read::MultiGzDecoder;
use tar::{Archive, EntryType};

const BASE: &str = "/data/box";

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub fn rootfs(name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!("invalid container name '{}'", name));
    }
    Ok(PathBuf::from(BASE).join(name).join("rootfs"))
}

fn unpack(source: impl Read, into: &PathBuf) -> io::Result<u64> {
    let mut source = BufReader::new(source);
    let gzip = source.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if gzip {
        Box::new(MultiGzDecoder::new(source))
    } else {
        Box::new(source)
    };
    let mut archive = Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    let mut count = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        // Device nodes are provided by `box run`.
        if matches!(
            entry.header().entry_type(),
            EntryType::Block | EntryType::Char | EntryType::Fifo
        ) {
            continue;
        }
        // `unpack_in` refuses paths that would land outside the root.
        if entry.unpack_in(into)? {
            count += 1;
        }
    }
    Ok(count)
}

pub fn import(args: &[String]) -> Result<(), String> {
    let [name, file] = args else {
        return Err("usage: box import NAME FILE.tar[.gz] | -".into());
    };
    let root = rootfs(name)?;
    let home = root.parent().expect("rootfs has a parent");
    if home.exists() {
        return Err(format!("'{}' already exists (box remove {})", name, name));
    }
    let source: Box<dyn Read> = if file == "-" {
        Box::new(io::stdin())
    } else {
        Box::new(fs::File::open(file).map_err(|e| format!("{}: {}", file, e))?)
    };
    fs::create_dir_all(&root).map_err(|e| format!("{}: {}", root.display(), e))?;
    match unpack(source, &root) {
        Ok(n @ 1..) => {
            println!("box: imported {} ({} entries)", name, n);
            Ok(())
        }
        result => {
            let _ = fs::remove_dir_all(home);
            Err(match result {
                Err(e) => format!("import failed: {}", e),
                Ok(_) => "the archive is empty".into(),
            })
        }
    }
}

pub fn list() -> Result<(), String> {
    let mut names: Vec<String> = fs::read_dir(BASE)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    for n in names {
        println!("{}", n);
    }
    Ok(())
}

pub fn remove(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("usage: box remove NAME".into());
    };
    let home = rootfs(name)?.parent().expect("rootfs has a parent").to_path_buf();
    fs::remove_dir_all(&home).map_err(|e| format!("{}: {}", name, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(rootfs("web-1").is_ok());
        for bad in ["", "..", "a/b", "-x"] {
            assert!(rootfs(bad).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn archive_cannot_escape() {
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_uid(unsafe { libc::getuid() } as u64);
        header.set_gid(unsafe { libc::getgid() } as u64);
        // Write the hostile name straight into the header; the builder refuses it.
        header.as_old_mut().name[..9].copy_from_slice(b"../escape");
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &b"x"[..]).unwrap();
        let bytes = builder.into_inner().unwrap();
        let dir = std::env::temp_dir().join(format!("box-test-{}", std::process::id()));
        let root = dir.join("rootfs");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(unpack(&bytes[..], &root).unwrap(), 0);
        assert!(!dir.join("escape").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
