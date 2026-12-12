//! `moorust dev`: tools for writing and running programs (Python, git, Node.js) and the
//! Claude Code and Antigravity command lines, kept on the data disk in /data/dev.
//!
//! The packages are Alpine's (musl, like the loader in /lib), resolved from Alpine's signed
//! index and checked file by file. They are unpacked into /data/dev and shown at /usr by a
//! read-only overlay, so that the paths compiled into them (/usr/bin/python3,
//! /usr/libexec/git-core, ...) are right. The system itself stays as it is.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256, Sha512};

use crate::apk;

const USAGE: &str = "usage:
  moorust dev install [PACKAGE...]   Python 3 with pip, git, bash, Node.js with npm
                                     (and any other Alpine package named), in /data/dev
  moorust dev claude                 download Claude Code (the claude command)
  moorust dev agy                    download the Antigravity CLI (the agy command)
  moorust dev status                 what is installed
  moorust dev check                  which of these have a newer version
  moorust dev remove                 delete /data/dev
Packages come from Alpine Linux (latest-stable), checked against Alpine's signing key.";

const ROOT: &str = "/data/dev";
const DEFAULT: [&str; 7] = ["python3", "py3-pip", "git", "bash", "nodejs", "npm", "ca-certificates-bundle"];

fn mirror() -> String {
    std::env::var("MOORUST_ALPINE").unwrap_or_else(|_| "https://dl-cdn.alpinelinux.org/alpine/latest-stable".into())
}

fn root() -> PathBuf {
    PathBuf::from(std::env::var("MOORUST_DEV_ROOT").unwrap_or_else(|_| ROOT.into()))
}

fn request(url: &str) -> Result<moorust_fetch::Response, String> {
    let response = moorust_fetch::request(url, &moorust_fetch::Options::new()).map_err(|e| format!("{}: {}", url, e))?;
    if response.status != 200 {
        return Err(format!("the server answered {} for {}", response.status, url));
    }
    Ok(response)
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    request(url)?.read_to_end(&mut body).map_err(|e| format!("{}: {}", url, e))?;
    Ok(body)
}

/// Download into a file, showing progress, and return its digest in hex.
fn download<D: Digest>(url: &str, dest: &Path) -> Result<String, String> {
    let mut response = request(url)?;
    let total = response.content_length();
    let mut file = fs::File::create(dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    let (mut hash, mut done, mut shown, mut buf) = (D::new(), 0u64, 0u64, vec![0u8; 1 << 16]);
    loop {
        let n = response.read(&mut buf).map_err(|e| format!("download: {}", e))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {}", dest.display(), e))?;
        done += n as u64;
        if done - shown >= 4 << 20 {
            shown = done;
            match total {
                Some(t) => eprint!("\r  {} of {} MB", done >> 20, t >> 20),
                None => eprint!("\r  {} MB", done >> 20),
            }
        }
    }
    eprint!("\r                        \r");
    Ok(hash.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

fn mkdirs(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {} (is the data disk mounted?)", dir.display(), e))
}

/// Installed packages: name and version, one per line.
fn installed() -> Vec<(String, String)> {
    fs::read_to_string(root().join("lib/apk-installed"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())))
        .collect()
}

/// Whether the base system already has what a dependency asks for.
fn base_has(dependency: &str) -> bool {
    match dependency {
        // The loader in /lib is musl's libc.
        "musl" | "so:libc.musl-x86_64.so.1" => Path::new("/lib/ld-musl-x86_64.so.1").exists(),
        d if d.starts_with("/bin/") || d.starts_with("/sbin/") => Path::new(d).exists(),
        _ => false,
    }
}

/// What Alpine's signed index says is needed for the usual tools and the `extra` ones.
fn plan(base: &[&str], extra: &[String]) -> Result<Vec<apk::Package>, String> {
    let mut packages = Vec::new();
    for repo in ["main", "community"] {
        let base = format!("{}/{}/x86_64", mirror(), repo);
        println!("reading the {} index...", repo);
        let text = apk::signed_index(&fetch(&format!("{}/APKINDEX.tar.gz", base))?).map_err(|e| format!("{} index: {}", repo, e))?;
        packages.extend(apk::parse_index(&text, &base));
    }
    let index = apk::Index::new(packages);
    let mut wanted: Vec<&str> = base.to_vec();
    wanted.extend(extra.iter().map(String::as_str));
    index.resolve(&wanted, &base_has)
}

fn install(extra: &[String]) -> Result<(), String> {
    install_packages(&DEFAULT, extra, 0)?;
    println!("Ready. Open a new terminal (or run: . /etc/profile), then for example:");
    println!("  python3 -m venv ~/venv && ~/venv/bin/pip install requests");
    println!("  git --version; node --version");
    println!("Claude Code: moorust dev claude.  Antigravity CLI: moorust dev agy");
    Ok(())
}

/// Resolve `base` and `extra` against Alpine's signed index and unpack what is missing.
/// `need` is the free space (bytes) the installed files are expected to take.
fn install_packages(base: &[&str], extra: &[String], need: u64) -> Result<(), String> {
    let root = root();
    mkdirs(&root.join("lib"))?;
    mkdirs(&root.join("bin"))?;
    if need > 0 {
        check_space(&root, need)?;
    }
    let plan = plan(base, extra)?;
    let have = installed();
    let todo: Vec<&apk::Package> = plan.iter().filter(|p| !have.iter().any(|(n, v)| *n == p.name && *v == p.version)).collect();
    let size: u64 = todo.iter().map(|p| p.size).sum();
    println!("{} packages ({} MB to download), {} already there", todo.len(), size >> 20, plan.len() - todo.len());
    let mut done = have;
    for (k, p) in todo.iter().enumerate() {
        println!("[{}/{}] {} {}", k + 1, todo.len(), p.name, p.version);
        let file = fetch(&format!("{}/{}-{}.apk", p.repo, p.name, p.version))?;
        let data = apk::checked_data(p, &file)?;
        unpack(&data, &root).map_err(|e| format!("{}: {}", p.name, e))?;
        done.retain(|(n, _)| *n != p.name);
        done.push((p.name.clone(), p.version.clone()));
        let list: String = done.iter().map(|(n, v)| format!("{} {}\n", n, v)).collect();
        fs::write(root.join("lib/apk-installed"), list).map_err(|e| e.to_string())?;
    }
    link_into_usr(&root)?;
    rewrite_shebangs(&root.join("usr/bin"));
    activate()
}

/// Free bytes on the filesystem that holds `path`.
fn free_bytes(path: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(path.to_str()?).ok()?;
    // SAFETY: statvfs fills a zeroed struct through a valid pointer.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
}

fn check_space(root: &Path, need: u64) -> Result<(), String> {
    match free_bytes(root) {
        Some(free) if free < need => {
            Err(format!("{} needs {} MB free, only {} MB are available there (a data disk: moorust usb-data)", root.display(), need >> 20, free >> 20))
        }
        _ => Ok(()),
    }
}

/// A language toolchain from Alpine: what to install, how much room and memory it wants.
struct Toolchain {
    name: &'static str,
    packages: &'static [&'static str],
    /// Bytes on disk once unpacked, with some room to spare.
    disk: u64,
    /// RAM (kB, as /proc/meminfo says) below which it is refused; 0 for no check.
    memory_kb: u64,
    hint: &'static str,
}

const TOOLCHAINS: [Toolchain; 2] = [
    Toolchain {
        name: "go",
        packages: &["go", "ca-certificates-bundle"],
        disk: 700 << 20,
        memory_kb: 0,
        hint: "  mkdir hello && cd hello && go mod init hello\n  CGO_ENABLED=0 go build   (static: no gcc needed)",
    },
    Toolchain {
        name: "rust",
        packages: &["rust", "cargo", "gcc", "musl-dev", "binutils", "ca-certificates-bundle"],
        disk: 2000 << 20,
        // rustc itself wants about 1 GB while it compiles.
        memory_kb: 1_900_000,
        hint: "  cargo new hello && cd hello && cargo build   (set CARGO_HOME and the project on /data: ~ is RAM)",
    },
];

fn toolchain_by_name(name: &str) -> Option<&'static Toolchain> {
    TOOLCHAINS.iter().find(|t| t.name == name)
}

fn mem_total_kb() -> Option<u64> {
    fs::read_to_string("/proc/meminfo").ok()?.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse().ok())
}

fn toolchain(args: &[String]) -> Result<(), String> {
    let usage = "usage: moorust toolchain install go|rust   |   moorust toolchain list";
    match args.first().map(String::as_str) {
        Some("list") | None => {
            let have = installed();
            for t in &TOOLCHAINS {
                let version = have.iter().find(|(n, _)| n == t.packages[0]).map(|(_, v)| v.as_str());
                println!("{:<6} {:<14} needs {} MB of disk{}", t.name, version.map_or("not installed".to_string(), |v| v.to_string()), t.disk >> 20,
                    if t.memory_kb > 0 { format!(", {} GB RAM", t.memory_kb.div_ceil(1_000_000)) } else { String::new() });
            }
            Ok(())
        }
        Some("install") => {
            let Some(t) = args.get(1).and_then(|n| toolchain_by_name(n)) else { return Err(usage.into()) };
            if let Some(kb) = mem_total_kb().filter(|&kb| t.memory_kb > 0 && kb < t.memory_kb) {
                return Err(format!("{} needs about {} GB of RAM to compile, this machine has {} MB", t.name, t.memory_kb.div_ceil(1_000_000), kb >> 10));
            }
            install_packages(t.packages, &[], t.disk)?;
            println!("{} is ready. Open a new terminal (or run: . /etc/profile), then for example:", t.name);
            println!("{}", t.hint);
            Ok(())
        }
        _ => Err(usage.into()),
    }
}

pub fn run_toolchain(args: &[String]) -> Result<(), String> {
    toolchain(args)
}

/// Unpack a package's data tar into the tree, keeping links and modes.
fn unpack(data: &[u8], root: &Path) -> Result<(), String> {
    let mut tar = tar::Archive::new(data);
    tar.set_preserve_permissions(true);
    tar.set_overwrite(true);
    for entry in tar.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        // Package metadata (.PKGINFO and signatures) is not part of the files.
        if path.to_string_lossy().starts_with('.') && path.components().count() == 1 {
            continue;
        }
        // A symbolic link that was a file before (or the other way round) is replaced.
        let target = root.join(&path);
        if entry.header().entry_type().is_symlink() {
            let _ = fs::remove_file(&target);
        }
        entry.unpack_in(root).map_err(|e| format!("{}: {}", path.display(), e))?;
    }
    Ok(())
}

/// Files Alpine keeps in /bin, /sbin and /lib are reached through /usr too, since only /usr
/// is shown from /data/dev; and `#!/usr/bin/env` needs an env there.
fn link_into_usr(root: &Path) -> Result<(), String> {
    for dir in ["bin", "sbin", "lib"] {
        let Ok(entries) = fs::read_dir(root.join(dir)) else { continue };
        let usr = root.join("usr").join(dir);
        mkdirs(&usr)?;
        for e in entries.flatten() {
            let name = e.file_name();
            let at = usr.join(&name);
            if dir == "lib" && name == "apk-installed" {
                continue;
            }
            // Absolute: a relative link would be read from /usr, where ../.. is the system's /.
            let target = root.join(dir).join(&name);
            match fs::read_link(&at) {
                Ok(old) if old == target => continue,
                Ok(old) if old.starts_with("../..") => {
                    let _ = fs::remove_file(&at);
                }
                Ok(_) => continue,
                Err(_) if at.symlink_metadata().is_ok() => continue,
                Err(_) => {}
            }
            let _ = symlink(&target, &at);
        }
    }
    let env = root.join("usr/bin/env");
    if env.symlink_metadata().is_err() {
        let _ = symlink("/bin/env", &env);
    }
    Ok(())
}

/// Scripts that start `#!/bin/bash` find bash in /usr/bin instead (only /usr is shown).
fn rewrite_shebangs(bin: &Path) {
    let Ok(entries) = fs::read_dir(bin) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true) {
            continue;
        }
        let Ok(text) = fs::read(&path) else { continue };
        for (from, to) in [(&b"#!/bin/bash"[..], &b"#!/usr/bin/bash"[..]), (b"#!/bin/ash", b"#!/bin/sh")] {
            if text.starts_with(from) && !Path::new("/bin/bash").exists() {
                let mut new = to.to_vec();
                new.extend_from_slice(&text[from.len()..]);
                let _ = fs::write(&path, new);
            }
        }
    }
}

fn overlay_on_usr() -> bool {
    fs::read_to_string("/proc/mounts").unwrap_or_default().lines().any(|l| {
        let mut f = l.split_whitespace();
        (f.nth(1), f.next()) == (Some("/usr"), Some("overlay"))
    })
}

fn c(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap_or_default()
}

/// Show /data/dev/usr at /usr (read-only, the system's own /usr on top), again if it was.
pub fn activate() -> Result<(), String> {
    let usr = root().join("usr");
    if !usr.is_dir() {
        return Ok(());
    }
    if overlay_on_usr() {
        // Lazily: programs started from it keep running.
        // SAFETY: plain syscall with valid C strings.
        unsafe { libc::umount2(c("/usr").as_ptr(), libc::MNT_DETACH) };
    }
    let options = c(&format!("lowerdir=/usr:{}", usr.display()));
    // SAFETY: plain syscall with valid C strings.
    let r = unsafe { libc::mount(c("overlay").as_ptr(), c("/usr").as_ptr(), c("overlay").as_ptr(), libc::MS_RDONLY | libc::MS_NODEV, options.as_ptr().cast()) };
    if r != 0 {
        return Err(format!("cannot show /data/dev at /usr: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn remove() -> Result<(), String> {
    if overlay_on_usr() {
        // SAFETY: plain syscall with a valid C string.
        unsafe { libc::umount2(c("/usr").as_ptr(), libc::MNT_DETACH) };
    }
    let root = root();
    if root.exists() {
        fs::remove_dir_all(&root).map_err(|e| format!("{}: {}", root.display(), e))?;
    }
    println!("{} removed", root.display());
    Ok(())
}

fn du(path: &Path) -> u64 {
    let Ok(m) = path.symlink_metadata() else { return 0 };
    if m.is_dir() {
        fs::read_dir(path).map(|d| d.flatten().map(|e| du(&e.path())).sum()).unwrap_or(0)
    } else {
        m.len()
    }
}

fn status() -> Result<(), String> {
    let root = root();
    let have = installed();
    if have.is_empty() && !root.join("bin/claude").exists() && !root.join("bin/agy").exists() {
        println!("nothing installed (moorust dev install)");
        return Ok(());
    }
    println!("{}: {} packages, {} MB, shown at /usr: {}", root.display(), have.len(), du(&root) >> 20, if overlay_on_usr() { "yes" } else { "no" });
    for name in ["python3", "py3-pip", "git", "bash", "nodejs", "npm", "go", "rust", "cargo"] {
        if let Some((_, v)) = have.iter().find(|(n, _)| n == name) {
            println!("  {:8} {}", name, v);
        }
    }
    for (tool, name) in [("claude", "Claude Code"), ("agy", "Antigravity CLI")] {
        if root.join("bin").join(tool).exists() {
            println!("  {:8} {} ({})", tool, name, root.join("bin").join(tool).display());
        }
    }
    Ok(())
}

/// The value of `"key"` inside the object named `"within"` (or anywhere when `within` is
/// empty), in a JSON text: enough for the two release manifests.
fn json_value(text: &str, within: &str, key: &str) -> Option<String> {
    let from = if within.is_empty() { 0 } else { text.find(&format!("\"{}\"", within))? };
    let rest = &text[from..];
    let end = if within.is_empty() { rest.len() } else { rest.find('}').unwrap_or(rest.len()) };
    let rest = &rest[..end];
    let at = rest.find(&format!("\"{}\"", key))? + key.len() + 2;
    let rest = rest[at..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// Download to a temporary name, compare the digest, then put it in place.
fn place<D: Digest>(url: &str, expected: &str, dest: &Path) -> Result<(), String> {
    let temp = dest.with_extension("download");
    let got = download::<D>(url, &temp)?;
    if !got.eq_ignore_ascii_case(expected) {
        let _ = fs::remove_file(&temp);
        return Err(format!("the download does not match the published checksum, so it was NOT installed\n  expected {}\n  got      {}", expected, got));
    }
    fs::rename(&temp, dest).map_err(|e| e.to_string())
}

fn avx2_warning() {
    if !fs::read_to_string("/proc/cpuinfo").unwrap_or_default().split_whitespace().any(|w| w == "avx2") {
        eprintln!("note: this processor has no AVX2; Claude Code may stop with 'illegal instruction'");
    }
}

const CLAUDE: &str = "https://downloads.claude.ai/claude-code-releases";
const AGY: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64_musl.json";

fn latest_claude() -> Result<String, String> {
    let version = String::from_utf8_lossy(&fetch(&format!("{}/latest", CLAUDE))?).trim().to_string();
    if version.is_empty() || version.contains(['/', ' ', '<']) {
        return Err(format!("unexpected version '{}'", version));
    }
    Ok(version)
}

/// Remember which version of a command line was downloaded.
fn note_version(tool: &str, version: &str) -> Result<(), String> {
    mkdirs(&root().join("lib"))?;
    fs::write(root().join("lib").join(format!("{}-version", tool)), version).map_err(|e| e.to_string())
}

/// Prints "update devtools|claude|agy WHAT" for each installed one that has something newer.
fn check() -> Result<(), String> {
    let root = root();
    let noted = |tool: &str| fs::read_to_string(root.join("lib").join(format!("{}-version", tool))).unwrap_or_default();
    let have = installed();
    if !have.is_empty() {
        let newer = plan(&DEFAULT, &[])?.iter().filter(|p| !have.iter().any(|(n, v)| *n == p.name && *v == p.version)).count();
        if newer > 0 {
            println!("update devtools {} packages", newer);
        }
    }
    if root.join("bin/claude").exists() {
        let latest = latest_claude()?;
        if latest != noted("claude") {
            println!("update claude {}", latest);
        }
    }
    if root.join("bin/agy").exists() {
        let latest = json_value(&String::from_utf8_lossy(&fetch(AGY)?), "", "version").ok_or("the manifest has no version")?;
        if latest != noted("agy") {
            println!("update agy {}", latest);
        }
    }
    Ok(())
}

fn claude() -> Result<(), String> {
    if !Path::new("/lib/ld-musl-x86_64.so.1").exists() {
        return Err("this system has no musl loader in /lib; update MooRust first".into());
    }
    avx2_warning();
    let base = CLAUDE;
    let version = latest_claude()?;
    let manifest = String::from_utf8_lossy(&fetch(&format!("{}/{}/manifest.json", base, version))?).into_owned();
    let sum = json_value(&manifest, "linux-x64-musl", "checksum").ok_or("the manifest has no linux-x64-musl checksum")?;
    let bin = root().join("bin");
    mkdirs(&bin)?;
    println!("Claude Code {}: downloading...", version);
    let dest = bin.join("claude");
    place::<Sha256>(&format!("{}/{}/linux-x64-musl/claude", base, version), &sum, &dest)?;
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    note_version("claude", &version)?;
    println!("Claude Code {} installed as {} (checksum checked).", version, dest.display());
    println!("Start it with: claude   (open a new terminal first, or: . /etc/profile)");
    println!("It shows a link to log in: open it on a phone or another computer.");
    Ok(())
}

fn agy() -> Result<(), String> {
    let manifest = String::from_utf8_lossy(&fetch(AGY)?).into_owned();
    let url = json_value(&manifest, "", "url").ok_or("the manifest has no url")?;
    let sum = json_value(&manifest, "", "sha512").ok_or("the manifest has no sha512")?;
    let version = json_value(&manifest, "", "version").unwrap_or_default();
    if !url.starts_with("https://") {
        return Err(format!("unexpected download address {}", url));
    }
    let bin = root().join("bin");
    mkdirs(&bin)?;
    println!("Antigravity CLI {}: downloading...", version);
    let archive = bin.join("agy.tar.gz");
    place::<Sha512>(&url, &sum, &archive)?;
    let result = (|| {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&archive).map_err(|e| e.to_string())?));
        for entry in tar.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            if entry.path().map_err(|e| e.to_string())?.file_name().is_some_and(|n| n == "antigravity") {
                let dest = bin.join("agy");
                let mut out = fs::File::create(&dest).map_err(|e| e.to_string())?;
                std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
                return Ok(());
            }
        }
        Err("the archive has no antigravity program".to_string())
    })();
    let _ = fs::remove_file(&archive);
    result?;
    note_version("agy", &version)?;
    println!("Antigravity CLI {} installed as {} (checksum checked).", version, bin.join("agy").display());
    println!("Start it with: agy   (it shows a link to log in: open it on another device)");
    Ok(())
}

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("install") => install(&args[1..]),
        Some("claude") => claude(),
        Some("agy") => agy(),
        Some("status") => status(),
        Some("check") => check(),
        Some("remove") => remove(),
        // Run at boot when /data/dev is there.
        Some("activate") => activate(),
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests() {
        let claude = r#"{"version":"2.1.341","platforms":{"darwin-arm64":{"checksum":"aa","size":1},"linux-x64-musl":{"binary":"claude","checksum":"bd00","size":2}}}"#;
        assert_eq!(json_value(claude, "linux-x64-musl", "checksum").as_deref(), Some("bd00"));
        let agy = "{\n  \"version\": \"1.5.27\",\n  \"url\": \"https://x/cli.tar.gz\",\n  \"sha512\": \"636f\"\n}";
        assert_eq!(json_value(agy, "", "url").as_deref(), Some("https://x/cli.tar.gz"));
        assert_eq!(json_value(agy, "", "sha512").as_deref(), Some("636f"));
    }

    #[test]
    fn links_are_absolute() {
        let root = std::env::temp_dir().join(format!("moorust-dev-test-{}", std::process::id()));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/bash"), "").unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        symlink("../../bin/bash", root.join("usr/bin/bash")).unwrap();
        link_into_usr(&root).unwrap();
        assert_eq!(fs::read_link(root.join("usr/bin/bash")).unwrap(), root.join("bin/bash"));
        assert_eq!(fs::read_link(root.join("usr/bin/env")).unwrap(), Path::new("/bin/env"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn toolchains_are_known_and_sized() {
        assert!(toolchain_by_name("go").is_some() && toolchain_by_name("rust").is_some() && toolchain_by_name("java").is_none());
        for t in &TOOLCHAINS {
            assert_eq!(t.packages.last(), Some(&"ca-certificates-bundle"));
            assert!(t.disk >= 300 << 20);
        }
        // Go builds static programs and does not need the C toolchain, Rust does.
        assert!(!toolchain_by_name("go").unwrap().packages.contains(&"gcc"));
        assert!(toolchain_by_name("rust").unwrap().packages.contains(&"gcc"));
        assert!(toolchain(&["install".into(), "java".into()]).is_err());
    }

    #[test]
    fn too_little_room_is_refused_before_downloading() {
        let dir = std::env::temp_dir();
        assert!(free_bytes(&dir).is_some());
        let err = check_space(&dir, u64::MAX).unwrap_err();
        assert!(err.contains("MB free"), "{}", err);
        assert!(check_space(&dir, 1).is_ok());
    }

    #[test]
    fn base_dependencies() {
        assert!(!base_has("so:libffi.so.8"));
        assert!(!base_has("python3"));
    }
}
