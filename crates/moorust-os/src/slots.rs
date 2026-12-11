//! Two boot slots on the boot partition. A new version is tried once; GRUB returns to the
//! old one unless the new system confirms that it works.

use std::fs;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::disk::{self, Mounted};
use crate::updater::{self, Release};

const LABEL: &[u8; 11] = b"MOOBOOT    ";
const ENV: &str = "grub/grubenv";
const HEADER: &str = "# GRUB Environment Block\n";
const MEDIA: &str = "/run/moorust/media";
const HEALTH_TIME: Duration = Duration::from_secs(180);
/// With WiFi saved: an access point may refuse a machine that just rebooted for several
/// minutes before letting it back in.
const WIFI_HEALTH_TIME: Duration = Duration::from_secs(420);
/// If the image carries this key, updates must be signed with its private half.
const UPDATE_KEY: &str = "/usr/lib/moorust/update.pub";
/// Limits on a bundle, which is read into memory before its signature can be checked.
/// Two slots share the 512 MiB boot partition.
const MAX_KERNEL: u64 = 64 << 20;
const MAX_INITRD: u64 = 256 << 20;
const MAX_SUMS: u64 = 64 << 10;
const MAX_SIGNATURE: u64 = 4 << 10;
const MAX_RELEASE: u64 = 4 << 10;
/// The whole archive after decompression, headers and unknown entries included.
pub const MAX_BUNDLE: u64 = MAX_KERNEL + MAX_INITRD + (16 << 20);

pub fn signed_by(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (<[u8; 32]>::try_from(key), Signature::from_slice(signature)) else { return false };
    VerifyingKey::from_bytes(&key).is_ok_and(|k| k.verify_strict(message, &signature).is_ok())
}

/// A kernel and initramfs to put into a slot.
pub struct Payload {
    kernel: Vec<u8>,
    initrd: Vec<u8>,
    /// Which build this is, from the signed `release` entry of a bundle.
    pub release: Option<Release>,
}

/// The key this system was built with, if it only accepts signed updates.
pub fn pinned_key() -> Option<Vec<u8>> {
    fs::read(UPDATE_KEY).ok()
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{:02x}", b)).collect()
}

impl Payload {
    /// A bundle is a tar of `vmlinuz`, `initrd` and `SHA256SUMS`, optionally gzipped.
    pub(crate) fn from_bundle(source: impl Read, key: Option<&[u8]>) -> Result<Payload, String> {
        let fail = |e: io::Error| format!("bundle: {}", e);
        let mut source = source;
        let mut head = Vec::new();
        source.by_ref().take(2).read_to_end(&mut head).map_err(fail)?;
        let gzipped = head == [0x1f, 0x8b];
        let raw = io::Cursor::new(head).chain(source);
        let plain: Box<dyn Read + '_> = if gzipped { Box::new(GzDecoder::new(raw)) } else { Box::new(raw) };
        let mut archive = tar::Archive::new(plain.take(MAX_BUNDLE));
        let (mut kernel, mut initrd, mut sums, mut signature, mut release) = (None, None, None, None, None);
        // Raw: long-name and pax records, whose sizes the sender chooses, are not gathered.
        for entry in archive.entries().map_err(fail)?.raw(true) {
            let mut entry = entry.map_err(fail)?;
            let (slot, limit) = match &*entry.path_bytes() {
                b"vmlinuz" => (&mut kernel, MAX_KERNEL),
                b"initrd" => (&mut initrd, MAX_INITRD),
                b"SHA256SUMS" => (&mut sums, MAX_SUMS),
                b"SHA256SUMS.sig" => (&mut signature, MAX_SIGNATURE),
                b"release" => (&mut release, MAX_RELEASE),
                _ => continue,
            };
            let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            let size = entry.size();
            if !entry.header().entry_type().is_file() || slot.is_some() {
                return Err(format!("bundle: {} is not a single regular file", name));
            }
            if size > limit {
                return Err(format!("bundle: {} is too large", name));
            }
            let mut body = Vec::new();
            entry.read_to_end(&mut body).map_err(fail)?;
            if body.len() as u64 != size {
                return Err("bundle: it ends too early".into());
            }
            *slot = Some(body);
        }
        // Whatever follows is read too, so that a sender on a pipe can finish.
        io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(fail)?;
        let sums = String::from_utf8_lossy(&sums.unwrap_or_default()).into_owned();
        let signature: Vec<u8> = signature.unwrap_or_default();
        let (Some(kernel), Some(initrd)) = (kernel, initrd) else {
            return Err("not a MooRust update bundle".into());
        };
        // The signature covers the checksums, and those cover the files.
        if key.is_some_and(|k| !signed_by(k, sums.as_bytes(), &signature)) {
            return Err("this bundle is not signed with this system's update key; nothing was changed".into());
        }
        for (name, body) in [("vmlinuz", &kernel), ("initrd", &initrd)] {
            let expected = format!("{}  {}", sha256(body), name);
            if !sums.lines().any(|l| l == expected) {
                return Err(format!("the bundle is damaged: checksum of {} does not match", name));
            }
        }
        // The release is covered by the same signature; a system that demands signatures
        // also demands to know what it is installing (no unsigned note about the version).
        let release = match release {
            Some(body) => {
                let expected = format!("{}  release", sha256(&body));
                if !sums.lines().any(|l| l == expected) {
                    return Err("the bundle is damaged: checksum of release does not match".into());
                }
                Some(Release::parse(&String::from_utf8_lossy(&body)).ok_or("the bundle's release information is not valid")?)
            }
            None if key.is_some() => return Err("this bundle has no release information (version and build number), so it cannot be checked against downgrades; make it again with scripts/make-bundle.sh".into()),
            None => None,
        };
        Ok(Payload { kernel, initrd, release })
    }

    fn from_directory(dir: &Path) -> Option<Payload> {
        let read = |names: &[&str]| names.iter().find_map(|n| fs::read(dir.join(n)).ok());
        Some(Payload {
            kernel: read(&["bzImage", "vmlinuz"])?,
            initrd: read(&["initramfs.cpio.gz", "initrd"])?,
            release: None,
        })
    }

    /// `--from`, or else the ISO we were booted from.
    pub fn find(from: Option<&str>, target: &str) -> Result<Payload, String> {
        if let Some(path) = from {
            if Path::new(path).is_dir() {
                return Self::from_directory(Path::new(path))
                    .ok_or_else(|| format!("{}: no kernel and initramfs there", path));
            }
            let file = fs::File::open(path).map_err(|e| format!("{}: {}", path, e))?;
            // Installing is done by someone at the machine, who chose the file.
            return Self::from_bundle(file, None);
        }
        for device in disk::block_devices() {
            if device.starts_with(target) {
                continue;
            }
            if disk::read_at(&device, 32769, 5).as_deref() != Some(b"CD001") {
                continue;
            }
            let Ok(media) = Mounted::new(&device, MEDIA, "iso9660", libc::MS_RDONLY) else {
                continue;
            };
            if let Some(p) = Self::from_directory(&Path::new(&media.0).join("boot")) {
                println!("[install] using the system on {}", device);
                return Ok(p);
            }
        }
        Err("no installation media found; give --from DIR or --from BUNDLE".into())
    }

    /// Write the files and read them back.
    pub fn write_slot(&self, root: &Path, slot: &str) -> Result<(), String> {
        let dir = root.join(slot);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for (name, body) in [("vmlinuz", &self.kernel), ("initrd", &self.initrd)] {
            let path = dir.join(name);
            let fail = |e: io::Error| format!("{}: {}", path.display(), e);
            let _ = fs::remove_file(&path);
            fs::write(&path, body).map_err(fail)?;
            fs::File::open(&path).and_then(|f| f.sync_all()).map_err(fail)?;
            if fs::read(&path).map_err(fail)? != *body {
                return Err(format!("{} did not read back correctly", path.display()));
            }
        }
        Ok(())
    }
}

fn is_esp(sector: &[u8]) -> bool {
    sector.len() >= 90 && &sector[82..87] == b"FAT32" && &sector[71..82] == LABEL
}

fn find_esp() -> Result<String, String> {
    disk::block_devices()
        .into_iter()
        .find(|d| disk::read_at(d, 0, 512).is_some_and(|s| is_esp(&s)))
        .ok_or_else(|| "this system was not installed with 'moorust install'".into())
}

pub fn format_esp(device: &str) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .map_err(|e| format!("{}: {}", device, e))?;
    let options = fatfs::FormatVolumeOptions::new()
        .fat_type(fatfs::FatType::Fat32)
        .volume_label(*LABEL);
    fatfs::format_volume(&mut file, options).map_err(|e| format!("format {}: {}", device, e))?;
    file.sync_all().map_err(|e| e.to_string())
}

pub fn mount_esp(device: &str) -> Result<Mounted, String> {
    Mounted::new(device, "/run/moorust/boot", "vfat", libc::MS_NOEXEC | libc::MS_NOSUID)
}

/// GRUB's environment block is exactly 1024 bytes, padded with '#'.
fn env_block(default: &str, trial: Option<&str>) -> Vec<u8> {
    let mut out = format!("{}default_slot={}\n", HEADER, default);
    if let Some(t) = trial {
        out.push_str(&format!("try_slot={}\n", t));
    }
    let mut out = out.into_bytes();
    out.resize(1024, b'#');
    out
}

fn env_value<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    block
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .filter(|v| !v.is_empty())
}

pub fn write_env(root: &Path, default: &str, trial: Option<&str>) -> Result<(), String> {
    let path = root.join(ENV);
    fs::write(&path, env_block(default, trial))
        .and_then(|()| fs::File::open(&path)?.sync_all())
        .map_err(|e| format!("{}: {}", path.display(), e))
}

fn menu(serial: bool) -> String {
    // The last console= gets the shell. `init=/init` makes a broken /init a panic (and so a
    // reboot into the old version) instead of letting the kernel fall back to /bin/sh.
    let console = if serial {
        "console=tty0 console=ttyS0,115200"
    } else {
        "console=ttyS0,115200 console=tty0"
    };
    let entry = |title: &str, slot: &str, extra: &str| {
        format!(
            "menuentry \"{title}\" {{\n    linux /{slot}/vmlinuz {console} init=/init panic=10 pci=noaer moorust.wait=5 moorust.slot={slot}{extra}\n    initrd /{slot}/initrd\n}}\n"
        )
    };
    let mut out = String::from(
        "set timeout=2
set default=0
insmod all_video
set gfxpayload=keep
if serial --unit=0 --speed=115200; then
    terminal_input console serial
    terminal_output console serial
fi
set default_slot=a
set try_slot=
load_env -f $prefix/grubenv
set slot=$default_slot
# If the chosen entry cannot even be loaded, boot the known good slot.
if [ \"$default_slot\" = \"b\" ]; then set fallback=2; else set fallback=1; fi
if [ -n \"$try_slot\" ]; then
    set slot=$try_slot
    set try_slot=
    # Forget the trial before booting it: a failure then falls back by itself.
    save_env -f $prefix/grubenv try_slot
fi
",
    );
    out.push_str(&entry("MooRust OS (slot $slot)", "$slot", ""));
    out.push_str(&entry("MooRust OS: slot a", "a", ""));
    out.push_str(&entry("MooRust OS: slot b", "b", ""));
    out.push_str(&entry("MooRust OS (ignore the persistent disk)", "$slot", " moorust.nopersist"));
    out
}

pub fn write_menu(root: &Path, serial: bool) -> Result<(), String> {
    fs::write(root.join("grub/grub.cfg"), menu(serial)).map_err(|e| format!("grub.cfg: {}", e))
}

fn booted_slot() -> Option<&'static str> {
    let cmdline = fs::read_to_string("/proc/cmdline").ok()?;
    cmdline.split_whitespace().find_map(|w| match w {
        "moorust.slot=a" => Some("a"),
        "moorust.slot=b" => Some("b"),
        _ => None,
    })
}

fn other(slot: &str) -> &'static str {
    if slot == "a" {
        "b"
    } else {
        "a"
    }
}

struct State {
    esp: Mounted,
    booted: &'static str,
    default: String,
    trial: Option<String>,
}

fn state() -> Result<State, String> {
    let booted = booted_slot().ok_or("this system did not boot from an installed disk")?;
    let esp = mount_esp(&find_esp()?)?;
    let env = fs::read_to_string(Path::new(&esp.0).join(ENV)).map_err(|e| format!("grubenv: {}", e))?;
    Ok(State {
        booted,
        default: env_value(&env, "default_slot").unwrap_or("a").to_string(),
        trial: env_value(&env, "try_slot").map(str::to_string),
        esp,
    })
}

pub fn status() -> Result<(), String> {
    let s = state()?;
    println!("running slot : {}", s.booted);
    println!("default slot : {}", s.default);
    if let Some(t) = &s.trial {
        println!("next boot    : slot {} (new version, on trial)", t);
    }
    Ok(())
}

/// Put a payload in the unused slot and set it for the next boot (once, on trial).
/// Returns the slot's name. Nothing changes unless every file was written and read back.
pub fn stage(payload: &Payload) -> Result<&'static str, String> {
    let s = state()?;
    // Never overwrite the only slot known to work.
    if s.booted != s.default {
        return Err("the running version is not confirmed yet; try again in a few minutes".into());
    }
    let target = other(s.booted);
    let root = Path::new(&s.esp.0);
    write_env(root, s.booted, None)?;
    payload.write_slot(root, target)?;
    write_env(root, s.booted, Some(target))?;
    Ok(target)
}

/// Could a staging work right now (installed system, running version confirmed)?
pub fn can_stage() -> Result<(), String> {
    let s = state()?;
    if s.booted != s.default {
        return Err("the running version is not confirmed yet; try again in a few minutes".into());
    }
    Ok(())
}

pub fn reboot_soon() -> Result<(), String> {
    // Fully detached, so that an SSH session can report success and close first.
    Command::new("/bin/sh")
        .args(["-c", "sleep 3; reboot"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot schedule the reboot: {}", e))
}

pub fn update(args: &[String]) -> Result<(), String> {
    let mut source = None;
    let (mut reboot, mut unsigned, mut reinstall) = (false, false, false);
    for a in args {
        match a.as_str() {
            "--reboot" => reboot = true,
            "--unsigned" => unsigned = true,
            "--reinstall" => reinstall = true,
            path => source = Some(path),
        }
    }
    let source = source.ok_or("usage: moorust update BUNDLE|URL|- [--reboot] [--unsigned] [--reinstall]\n       moorust update check|apply|source ...   (a configured update source, see README)")?;
    can_stage()?;
    let key = if unsigned { None } else { pinned_key() };
    let key = key.as_deref();
    let payload = if source == "-" {
        Payload::from_bundle(io::stdin(), key)?
    } else if source.starts_with("http://") || source.starts_with("https://") {
        println!("moorust: downloading {}", source);
        let response = moorust_fetch::request(source, &moorust_fetch::Options::new())?;
        if response.status != 200 {
            return Err(format!("the server answered {}", response.status));
        }
        Payload::from_bundle(response, key)?
    } else {
        Payload::from_bundle(fs::File::open(source).map_err(|e| format!("{}: {}", source, e))?, key)?
    };
    // Older builds are refused even when correctly signed: that is how an old, known
    // flawed image would otherwise be put back.
    if let Some(new) = &payload.release {
        updater::allowed(Release::running().as_ref(), new, reinstall)?;
    }
    let target = stage(&payload)?;
    println!("moorust: new version is in slot {}; it will be tried at the next boot", target);
    println!("moorust: if it does not come up properly, slot {} returns", other(target));
    if reboot {
        reboot_soon()?;
    }
    Ok(())
}

pub fn rollback() -> Result<(), String> {
    let s = state()?;
    let target = other(&s.default);
    let root = Path::new(&s.esp.0);
    if !root.join(target).join("vmlinuz").exists() {
        return Err(format!("slot {} is empty", target));
    }
    write_env(root, target, None)?;
    println!("moorust: slot {} will boot from now on; run: reboot", target);
    Ok(())
}

/// Reachable for administration: SSH answers, an interface has an address and, when
/// there is a default route, the router answers (an address alone is not a connection).
fn healthy() -> Result<(), &'static str> {
    let ssh = SocketAddr::from(([127, 0, 0, 1], 22));
    if TcpStream::connect_timeout(&ssh, Duration::from_secs(2)).is_err() {
        return Err("SSH does not answer");
    }
    // A route table with an entry beyond the header means an interface is configured.
    if !fs::read_to_string("/proc/net/route").is_ok_and(|r| r.lines().count() > 1) {
        return Err("no network interface has an address");
    }
    if crate::gateway::answers(None) == Some(false) {
        return Err("the router (default gateway) does not answer");
    }
    Ok(())
}

/// `moorust health`: would a new version be kept if it ran like this?
pub fn health() -> Result<(), String> {
    healthy().map_err(|p| format!("not healthy: {}", p))?;
    println!("healthy: SSH answers, an address is set and the router answers");
    Ok(())
}

/// On the console, and in /var/log/update.log for later.
fn say(text: &str) {
    println!("{}", text);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open("/var/log/update.log") {
        let _ = io::Write::write_all(&mut f, format!("{}\n", text).as_bytes());
    }
}

pub fn confirm() -> Result<(), String> {
    let Some(booted) = booted_slot() else {
        return Ok(());
    };
    let s = state()?;
    if s.default == booted {
        return Ok(());
    }
    drop(s);
    say(&format!("[update] new version on trial in slot {}", booted));
    let limit = if Path::new("/etc/wifi.conf").exists() { WIFI_HEALTH_TIME } else { HEALTH_TIME };
    let end = Instant::now() + limit;
    let mut good = 0;
    let mut problem = "";
    while Instant::now() < end {
        // Stay healthy for a while, not just for an instant.
        good = match healthy() {
            Ok(()) => good + 1,
            Err(p) => {
                if p != problem {
                    say(&format!("[update] not yet: {}", p));
                    problem = p;
                }
                0
            }
        };
        if good >= 10 {
            let s = state()?;
            write_env(Path::new(&s.esp.0), booted, None)?;
            say(&format!("[update] slot {} works and is now the default", booted));
            return Ok(());
        }
        thread::sleep(Duration::from_secs(1));
    }
    say(&format!("[update] slot {} is not reachable ({}); rebooting into the previous version", booted, problem));
    let _ = Command::new("/bin/reboot").status();
    Ok(())
}

#[cfg(test)]
mod tests {
    const TEST_KEY: &str = "f237ca0bee5db8f47300f9b70444565ce5e33f828686a9a92fb35d24b444a75d";
    const TEST_SIGNATURE: &str = "2418ba6d0fc0b9f5212308eb80d3aa0ef68bbc3305644f46cc0182f896abf623f80c4606b3c5be26dbc4d369f53eed74d131c32ac0f22ac8cb351c01c9a1660c";
    use super::*;

    #[test]
    fn environment_block() {
        let b = env_block("a", Some("b"));
        assert_eq!(b.len(), 1024);
        let text = String::from_utf8(b).unwrap();
        assert_eq!(env_value(&text, "default_slot"), Some("a"));
        assert_eq!(env_value(&text, "try_slot"), Some("b"));
        let text = String::from_utf8(env_block("b", None)).unwrap();
        assert_eq!(env_value(&text, "try_slot"), None);
    }

    fn bundle(sums: &str) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, body) in [("vmlinuz", "K"), ("initrd", "I"), ("SHA256SUMS", sums)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            builder.append_data(&mut h, name, body.as_bytes()).unwrap();
        }
        builder.into_inner().unwrap()
    }

    /// A header alone, claiming `size` bytes that need not follow.
    fn header(name: &str, size: u64, kind: tar::EntryType) -> Vec<u8> {
        let mut h = tar::Header::new_gnu();
        h.set_path(name).unwrap();
        h.set_size(size);
        h.set_entry_type(kind);
        h.set_cksum();
        h.as_bytes().to_vec()
    }

    #[test]
    fn bundle_limits() {
        let error = |data: &[u8]| Payload::from_bundle(data, None).err().unwrap();
        for (name, limit) in [("vmlinuz", MAX_KERNEL), ("initrd", MAX_INITRD), ("SHA256SUMS", MAX_SUMS), ("SHA256SUMS.sig", MAX_SIGNATURE)] {
            let e = error(&header(name, limit + 1, tar::EntryType::Regular));
            assert!(e.contains("too large"), "{}", e);
        }
        assert!(error(&header("vmlinuz", 0, tar::EntryType::Symlink)).contains("regular"));
        let twice = [header("vmlinuz", 0, tar::EntryType::Regular), header("vmlinuz", 0, tar::EntryType::Regular)].concat();
        assert!(error(&twice).contains("single"));
        assert!(error(&header("initrd", 100, tar::EntryType::Regular)).contains("early"));
        // Gzipped bundles are read as a stream.
        let good = format!("{}  vmlinuz\n{}  initrd\n", sha256(b"K"), sha256(b"I"));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        io::Write::write_all(&mut gz, &bundle(&good)).unwrap();
        assert!(Payload::from_bundle(&gz.finish().unwrap()[..], None).is_ok());
    }

    #[test]
    fn bundle_checksums() {
        // A signature made by `openssl pkeyutl -sign -rawin` over "abc".
        let unhex = |t: &str| (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let (key, signature) = (unhex(TEST_KEY), unhex(TEST_SIGNATURE));
        assert!(signed_by(&key, b"abc", &signature));
        assert!(!signed_by(&key, b"abd", &signature));
        assert!(!signed_by(&key, b"abc", &[]));
        let good = format!("{}  vmlinuz\n{}  initrd\n", sha256(b"K"), sha256(b"I"));
        assert!(Payload::from_bundle(&bundle(&good)[..], None).is_ok());
        let bad = format!("{}  vmlinuz\n{}  initrd\n", sha256(b"K"), sha256(b"X"));
        assert!(Payload::from_bundle(&bundle(&bad)[..], None).is_err());
    }
}
