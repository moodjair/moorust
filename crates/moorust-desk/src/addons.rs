//! Installing and removing the add-ons: `desk addon ...`, as root, which is what
//! Software runs. Chromium is a bundle from a file or an address. Google Chrome is Google's
//! software and is never passed on by MooRust: it is downloaded from Google on this machine
//! when asked for, and unpacked only if Google's signature on its package list holds.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::chromium::{Browser, CHROME, ROOT};

/// Google's Linux package signing key (https://dl.google.com/linux/linux_signing_key.pub),
/// primary EB4C 1BFD 4F04 2F6D DDCC EC91 7721 F63B D38B 4796. Google adds signing subkeys
/// every year or so; refresh this file then.
const GOOGLE_KEY: &str = include_str!("../../../scripts/keys/google-linux.asc");
const REPOSITORY: &str = "https://dl.google.com/linux/chrome/deb";
const LIST: &str = "main/binary-amd64/Packages";

/// An add-on Software offers.
pub struct Addon {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    /// Shown, and accepted with a second click, before the first download.
    pub terms: Option<&'static str>,
}

/// In the order Software lists them.
pub fn all() -> Vec<Addon> {
    let addon = |id, name, about, terms| Addon { id, name, about, terms };
    let mut list = vec![
        addon("chromium", "Chromium", "Web browser (Debian). From ~/Downloads or a USB stick", None),
        addon("chrome", "Google Chrome", "Google's software and terms. Downloaded from dl.google.com", Some("google.com/chrome/terms")),
    ];
    for app in &crate::apps::APPS {
        let terms = (app.id == "vscode").then_some("code.visualstudio.com/license");
        list.push(addon(app.id, app.name, app.about, terms));
    }
    list.insert(4, addon("agy", "Antigravity CLI (agy)", "Google's command line, in the terminal: agy", Some("antigravity.google/terms")));
    list.insert(5, addon("claude", "Claude Code", "Anthropic's command line, in the terminal: claude", Some("anthropic.com/legal/consumer-terms")));
    list.insert(6, addon("devtools", "Python, Git, Node.js", "python3, pip, venv, git, node, npm for the terminal (Alpine)", None));
    list
}

/// The version installed, if it is.
pub fn version(id: &str) -> Option<String> {
    match id {
        "chromium" => browser_version(Browser::Chromium),
        "chrome" => browser_version(Browser::Chrome),
        "agy" | "claude" => Path::new("/data/dev/bin").join(id).exists().then(String::new),
        "devtools" => fs::read_to_string("/data/dev/lib/apk-installed").ok()?.lines().find_map(|l| l.strip_prefix("python3 ").map(|v| format!("Python {}", v))),
        _ => crate::apps::version(id),
    }
}

fn browser_version(browser: Browser) -> Option<String> {
    let file = match browser {
        Browser::Chromium => format!("{}/moorust-version", ROOT),
        Browser::Chrome => format!("{}/version", CHROME),
    };
    let present = match browser {
        Browser::Chromium => browser.installed(),
        // Listed (and removable) even while Chromium, which it needs, is not there.
        Browser::Chrome => Path::new(CHROME).join("chrome/chrome").exists(),
    };
    present.then(|| fs::read_to_string(file).unwrap_or_default().trim().to_string())
}

/// Where the Chromium bundle can come from: a file in Downloads or on a USB stick, or else
/// the address in /etc/moorust/addons.conf (`chromium_url=...`).
pub fn source() -> Option<String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let mut folders: Vec<PathBuf> = ["Downloads", "downloads"].iter().map(|d| Path::new(&home).join(d)).collect();
    folders.push("/data/downloads".into());
    for disk in fs::read_dir("/media").into_iter().flatten().flatten() {
        folders.push(disk.path());
        folders.extend(fs::read_dir(disk.path()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    for folder in folders {
        let mut found: Vec<PathBuf> = fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("moorust-chromium") && n.ends_with(".tar.gz")))
            .collect();
        found.sort();
        if let Some(file) = found.pop() {
            return file.to_str().map(String::from);
        }
    }
    let conf = fs::read_to_string("/etc/moorust/addons.conf").unwrap_or_default();
    conf.lines().find_map(|l| l.trim().strip_prefix("chromium_url=")).map(|u| u.trim().to_string()).filter(|u| !u.is_empty())
}

fn step(program: &str, args: &[&str]) -> Result<(), String> {
    match Command::new(program).args(args).stdout(Stdio::null()).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(format!("{} failed", program)),
        Err(e) => Err(format!("{}: {}", program, e)),
    }
}

pub(crate) fn fetch(url: &str, to: &str) -> Result<(), String> {
    step("/bin/wget", &["-q", "-O", to, url]).map_err(|_| format!("{} could not be downloaded", url))
}

fn replace(new: &str, old: &str) -> Result<(), String> {
    if Path::new(old).exists() {
        fs::remove_dir_all(old).map_err(|e| format!("{}: {}", old, e))?;
    }
    fs::rename(new, old).map_err(|e| format!("{}: {}", old, e))
}

fn install_chromium(from: &str, staging: &str) -> Result<(), String> {
    let fetched = format!("{}/bundle.tar.gz", staging);
    let file = if from.starts_with("http://") || from.starts_with("https://") {
        fetch(from, &fetched)?;
        fetched.as_str()
    } else {
        from
    };
    step("/bin/tar", &["-xzf", file, "-C", staging])?;
    let new = format!("{}/chromium", staging);
    if !Path::new(&new).join("usr/lib/chromium/chromium").exists() {
        return Err("this is not a Chromium bundle".into());
    }
    // The programs' Debian lies over the old one.
    crate::apps::unmount();
    replace(&new, ROOT)
}

/// The SHA-256 a signed `Release` file gives for the file `name`.
fn listed<'a>(release: &'a str, name: &str) -> Option<&'a str> {
    let sums = release.split_once("\nSHA256:\n")?.1;
    sums.lines().take_while(|l| l.starts_with(' ')).find_map(|l| {
        let mut words = l.split_whitespace();
        let (sum, _size, file) = (words.next()?, words.next()?, words.next()?);
        (file == name).then_some(sum)
    })
}

/// The version, place and SHA-256 of the stable Chrome in the package list.
fn stable(list: &str) -> Option<(&str, &str, &str)> {
    let entry = list.split("\n\n").find(|e| e.lines().any(|l| l == "Package: google-chrome-stable"))?;
    let field = |name: &str| entry.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(": "));
    let (version, file, sum) = (field("Version")?, field("Filename")?, field("SHA256")?);
    let plain = file.starts_with("pool/") && !file.contains("..") && file.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c));
    plain.then_some((version, file, sum))
}

pub(crate) fn check_sum(file: &str, wanted: &str) -> Result<(), String> {
    let out = Command::new("/bin/sha256sum").arg(file).output().map_err(|e| e.to_string())?;
    let sum = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && wanted.len() == 64 && sum.split_whitespace().next() == Some(wanted) {
        Ok(())
    } else {
        Err("the download does not match the publisher's checksum".into())
    }
}

/// Check a publisher's detached signature with `sqv`, which the Chromium add-on brings. It runs
/// inside the add-on, as nobody.
pub(crate) fn check_signature(release: &str, signature: &str, key: &str) -> Result<(), String> {
    // A folder in the bundle that only root can write to.
    let folder = "/var/cache/addon-check";
    let outside = format!("{}{}", ROOT, folder);
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).map_err(|e| e.to_string())?;
    fs::copy(release, format!("{}/Release", outside)).map_err(|e| e.to_string())?;
    fs::copy(signature, format!("{}/Release.gpg", outside)).map_err(|e| e.to_string())?;
    fs::write(format!("{}/key.asc", outside), key).map_err(|e| e.to_string())?;
    let mut sqv = Command::new("/usr/bin/sqv");
    sqv.args(["--keyring", "key.asc", "--signature-file", "Release.gpg", "Release"]).env_clear().stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: only system calls between fork and exec, with constant strings.
    unsafe {
        sqv.pre_exec(|| {
            let ok = libc::chroot(c"/data/chromium".as_ptr()) == 0
                && libc::chdir(c"/var/cache/addon-check".as_ptr()) == 0
                && libc::setgroups(0, std::ptr::null()) == 0
                && libc::setgid(65534) == 0
                && libc::setuid(65534) == 0;
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let status = sqv.status();
    let _ = fs::remove_dir_all(&outside);
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err("the publisher's signature does not hold: nothing was installed".into()),
        Err(e) => Err(format!("sqv: {}", e)),
    }
}

/// Copy the member of a .deb (an `ar` archive) whose name starts with `name`; its name.
fn member(deb: &str, name: &str, folder: &str) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let bad = || "the package cannot be read".to_string();
    let mut f = fs::File::open(deb).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).map_err(|_| bad())?;
    if &magic != b"!<arch>\n" {
        return Err(bad());
    }
    let mut header = [0u8; 60];
    while f.read_exact(&mut header).is_ok() {
        let called = String::from_utf8_lossy(&header[..16]).trim_end().trim_end_matches('/').to_string();
        let size: u64 = std::str::from_utf8(&header[48..58]).ok().and_then(|s| s.trim().parse().ok()).ok_or_else(bad)?;
        if called.starts_with(name) && !called.contains('/') {
            let to = format!("{}/{}", folder, called);
            let mut out = fs::File::create(&to).map_err(|e| e.to_string())?;
            if std::io::copy(&mut (&mut f).take(size), &mut out).map_err(|e| e.to_string())? != size {
                return Err(bad());
            }
            return Ok(to);
        }
        f.seek(SeekFrom::Current((size + size % 2) as i64)).map_err(|_| bad())?;
    }
    Err(bad())
}

/// The version, place and checksum of Google's newest stable Chrome, from its signed list.
fn latest_chrome(staging: &str) -> Result<(String, String, String), String> {
    let at = |name: &str| format!("{}/{}", staging, name);
    let (release, signature, list) = (at("Release"), at("Release.gpg"), at("Packages"));
    fetch(&format!("{}/dists/stable/Release", REPOSITORY), &release)?;
    fetch(&format!("{}/dists/stable/Release.gpg", REPOSITORY), &signature)?;
    check_signature(&release, &signature, GOOGLE_KEY)?;
    let signed = fs::read_to_string(&release).map_err(|e| e.to_string())?;
    fetch(&format!("{}/dists/stable/{}", REPOSITORY, LIST), &list)?;
    check_sum(&list, listed(&signed, LIST).ok_or("Google's list is not as expected")?)?;
    let packages = fs::read_to_string(&list).map_err(|e| e.to_string())?;
    let (version, file, sum) = stable(&packages).ok_or("Google's list has no stable Chrome")?;
    Ok((version.to_string(), file.to_string(), sum.to_string()))
}

fn install_chrome(staging: &str) -> Result<(), String> {
    if !Browser::Chromium.installed() {
        return Err("install Chromium first: Chrome runs on its libraries".into());
    }
    let at = |name: &str| format!("{}/{}", staging, name);
    let deb = at("chrome.deb");
    println!("Asking Google for the current version...");
    let (version, file, sum) = latest_chrome(staging)?;
    println!("Downloading Google Chrome {} from Google...", version);
    fetch(&format!("{}/{}", REPOSITORY, file), &deb)?;
    check_sum(&deb, &sum)?;
    println!("Unpacking...");
    let data = member(&deb, "data.tar", staging)?;
    let _ = fs::remove_file(&deb);
    let tree = at("tree");
    fs::create_dir_all(&tree).map_err(|e| e.to_string())?;
    // tar leaves out the setuid bit of Chrome's old sandbox helper, which is not needed.
    step("/bin/tar", &["-xf", &data, "-C", &tree])?;
    let new = at("google-chrome");
    fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    fs::rename(format!("{}/opt/google/chrome", tree), format!("{}/chrome", new)).map_err(|e| format!("the package is not as expected: {}", e))?;
    fs::write(format!("{}/version", new), version).map_err(|e| e.to_string())?;
    replace(&new, CHROME)
}

/// `moorust dev ...`, whose messages are only worth showing when it fails.
fn developer(what: &str) -> Result<(), String> {
    let out = Command::new("/bin/moorust").args(["dev", what]).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    Err(said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("moorust dev failed").to_string())
}

/// What the last check found: lines of an add-on's name and its newer version.
const UPDATES: &str = "/data/addon-updates";

pub fn updates() -> Vec<(String, String)> {
    fs::read_to_string(UPDATES).unwrap_or_default().lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect()
}

fn note_updates(found: &[(String, String)]) -> Result<(), String> {
    let text: String = found.iter().map(|(id, v)| format!("{} {}\n", id, v)).collect();
    fs::write(UPDATES, text).map_err(|e| format!("{}: {}", UPDATES, e))
}

/// Ask every publisher for its newest version and note which add-ons are behind. The
/// Chromium bundle comes from a file, so there is nobody to ask about it.
fn check(staging: &str) -> Result<(), String> {
    let (mut found, mut failed) = (Vec::new(), Vec::new());
    if let Some(have) = version("chrome") {
        match latest_chrome(staging) {
            Ok((new, ..)) if new != have => found.push(("chrome".to_string(), new)),
            Ok(_) => {}
            Err(e) => failed.push(e),
        }
    }
    match crate::apps::updates() {
        Ok(apps) => found.extend(apps.into_iter().map(|(id, v)| (id.to_string(), v))),
        Err(e) => failed.push(e),
    }
    if ["devtools", "claude", "agy"].iter().any(|id| version(id).is_some()) {
        match Command::new("/bin/moorust").args(["dev", "check"]).stdin(Stdio::null()).output() {
            Ok(out) if out.status.success() => found.extend(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.strip_prefix("update ")?.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())))),
            Ok(out) => failed.push(String::from_utf8_lossy(&out.stderr).trim().to_string()),
            Err(e) => failed.push(e.to_string()),
        }
    }
    note_updates(&found)?;
    for (id, v) in &found {
        println!("{}: {} is available", id, v);
    }
    match failed.first() {
        Some(e) => Err(format!("could not check everything: {}", e)),
        None => {
            println!("{} update(s)", found.len());
            Ok(())
        }
    }
}

/// `desk addon install ID [FILE|URL]` and `desk addon remove ID`.
pub fn command(args: &[String]) -> Result<(), String> {
    // One add-on per line, tab separated: id, installed (1 or 0), version, name. For MooRust Web.
    if args == ["list"] {
        for a in all() {
            let v = version(a.id);
            println!("{}\t{}\t{}\t{}", a.id, u8::from(v.is_some()), v.unwrap_or_default().replace(['\t', '\n'], " "), a.name);
        }
        return Ok(());
    }
    if !crate::admin::am_root() {
        return Err("this needs an administrator: sudo desk addon ...".into());
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let staging = "/data/.addon-new";
    let fresh = || {
        let _ = fs::remove_dir_all(staging);
        fs::create_dir_all(staging).map_err(|e| format!("{}: {}", staging, e))
    };
    if words == ["check"] {
        let result = fresh().and_then(|()| check(staging));
        let _ = fs::remove_dir_all(staging);
        return result;
    }
    let name = words.get(1).and_then(|id| all().into_iter().find(|a| a.id == *id)).map_or("", |a| a.name);
    let result = match words[..] {
        ["install", "chromium", from] => fresh().and_then(|()| install_chromium(from, staging)),
        ["install", "chrome"] => fresh().and_then(|()| install_chrome(staging)),
        ["install", "devtools"] => developer("install"),
        ["install", tool @ ("claude" | "agy")] => developer(tool),
        ["install", id] if crate::apps::find(id).is_some() => crate::apps::install(crate::apps::find(id).ok_or("")?),
        // Settings, documents and downloads are elsewhere and stay.
        ["remove", "chromium"] => {
            crate::apps::unmount();
            fs::remove_dir_all(ROOT).map_err(|e| format!("{}: {}", ROOT, e))
        }
        ["remove", "chrome"] => fs::remove_dir_all(CHROME).map_err(|e| format!("{}: {}", CHROME, e)),
        ["remove", "devtools"] => developer("remove"),
        ["remove", tool @ ("claude" | "agy")] => fs::remove_file(format!("/data/dev/bin/{}", tool)).map_err(|e| format!("{}: {}", tool, e)),
        ["remove", id] if crate::apps::find(id).is_some() => crate::apps::remove(crate::apps::find(id).ok_or("")?),
        _ => return Err("usage: desk addon list | check | install chromium FILE|URL | install NAME | remove NAME\nNAME: chrome artcraft vscode agy claude devtools remmina vlc onlyoffice".into()),
    };
    let _ = fs::remove_dir_all(staging);
    result?;
    // Whatever was said about it is now out of date.
    let mut left = updates();
    left.retain(|(id, _)| id != words[1]);
    note_updates(&left)?;
    println!("{} is {}", name, if words[0] == "remove" { "removed" } else { "installed" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_lists() {
        let release = "Origin: Google LLC\nMD5Sum:\n aa 1 main/binary-amd64/Packages\nSHA256:\n bb 7 main/binary-amd64/Packages.gz\n cc 9 main/binary-amd64/Packages\n";
        assert_eq!(listed(release, LIST), Some("cc"));
        assert_eq!(listed("Origin: x\n", LIST), None);
        let list = "Package: google-chrome-beta\nVersion: 2\nFilename: pool/b.deb\nSHA256: 1\n\nPackage: google-chrome-stable\nVersion: 1.2-1\nFilename: pool/main/g/s.deb\nSHA256: 2\n";
        assert_eq!(stable(list), Some(("1.2-1", "pool/main/g/s.deb", "2")));
        assert_eq!(stable(&list.replace("pool/main/g/s.deb", "pool/../../etc")), None);
    }
}
