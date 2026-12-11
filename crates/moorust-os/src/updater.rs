//! Updates from a configured source: a web address or a USB stick that serves a signed
//! manifest and the bundle it names. Everything is checked against the Ed25519 key that was
//! built into this image (`/usr/lib/moorust/update.pub`); an unsigned or older build is
//! refused, the new version goes into the other slot and is tried once (see `slots`).
//!
//! A source holds three files:
//!   manifest       text, see `Manifest`
//!   manifest.sig   the 64 byte Ed25519 signature of `manifest`
//!   BUNDLE         the file the manifest names (a bundle: kernel, initrd, signed checksums)
//! `scripts/make-release.sh` makes them. Progress and the result are left for Settings in
//! `/run/moorust/update.progress` and `/var/log/update.last`.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::slots::{self, Payload};

pub const RELEASE: &str = "/usr/lib/moorust/release";
pub const CONF: &str = "/etc/update.conf";
const PROGRESS: &str = "/run/moorust/update.progress";
const LAST: &str = "/var/log/update.last";
const LOG: &str = "/var/log/update.log";
const MAX_MANIFEST: u64 = 16 << 10;
const MAX_SIGNATURE: u64 = 128;

/// Which build an image is: `version` is for people, `serial` (the UTC time it was built,
/// `YYYYMMDDhhmmss`) is what is compared, so that an old image is never taken for new.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub serial: u64,
}

impl Release {
    pub fn parse(text: &str) -> Option<Release> {
        let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().to_string());
        let version = value("version")?;
        let valid = !version.is_empty() && version.len() <= 32 && version.chars().all(|c| c.is_ascii_alphanumeric() || ".+-_".contains(c));
        let serial: u64 = value("serial")?.parse().ok()?;
        (valid && serial > 0).then_some(Release { version, serial })
    }

    /// What this system is running, when its image says.
    pub fn running() -> Option<Release> {
        Release::parse(&fs::read_to_string(RELEASE).ok()?)
    }

    pub fn show(&self) -> String {
        format!("{} (build {})", self.version, self.serial)
    }
}

/// May `new` replace `running`? Older never; the same build only when asked.
pub fn allowed(running: Option<&Release>, new: &Release, reinstall: bool) -> Result<(), String> {
    let Some(old) = running else { return Ok(()) };
    if new.serial < old.serial {
        return Err(format!(
            "refused: {} is older than the running {}. Downgrades are not accepted (moorust rollback returns to the previous slot)",
            new.show(),
            old.show()
        ));
    }
    if new.serial == old.serial && !reinstall {
        return Err(format!("already running {}", old.show()));
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub struct Manifest {
    pub release: Release,
    pub bundle: String,
    pub size: u64,
    pub sha256: String,
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

impl Manifest {
    /// Only text whose signature checked out is ever parsed.
    pub fn verified(text: &[u8], signature: &[u8], key: &[u8]) -> Result<Manifest, String> {
        if !slots::signed_by(key, text, signature) {
            return Err("the update source's manifest is not signed with this system's update key".into());
        }
        let text = String::from_utf8_lossy(text);
        let mut lines = text.lines();
        if lines.next() != Some("moorust-manifest 1") {
            return Err("the manifest is not in a format this system knows".into());
        }
        let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().to_string());
        let bad = || "the manifest is incomplete".to_string();
        let release = Release::parse(&text).ok_or_else(bad)?;
        let bundle = value("bundle").filter(|b| plain_name(b)).ok_or_else(bad)?;
        let size: u64 = value("size").and_then(|v| v.parse().ok()).filter(|s| *s > 0 && *s <= slots::MAX_BUNDLE).ok_or_else(bad)?;
        let sha256 = value("sha256").filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).ok_or_else(bad)?.to_ascii_lowercase();
        Ok(Manifest { release, bundle, size, sha256 })
    }
}

/// Where the files are: a web address, or a folder on a stick.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Url(String),
    Dir(PathBuf),
}

impl Source {
    pub fn parse(text: &str) -> Result<Source, String> {
        let text = text.trim();
        if text.starts_with("https://") || text.starts_with("http://") {
            Ok(Source::Url(text.trim_end_matches('/').to_string()))
        } else if text.starts_with('/') {
            Ok(Source::Dir(PathBuf::from(text)))
        } else {
            Err("the update source is a web address (https://...), a folder, or 'usb'".into())
        }
    }

    fn open(&self, name: &str) -> Result<(Box<dyn Read>, Option<u64>), String> {
        match self {
            Source::Url(base) => {
                let url = format!("{}/{}", base, name);
                let response = moorust_fetch::request(&url, &moorust_fetch::Options::new())?;
                if response.status != 200 {
                    return Err(format!("{}: the server answered {}", url, response.status));
                }
                let length = response.content_length();
                Ok((Box::new(response), length))
            }
            Source::Dir(dir) => {
                let path = dir.join(name);
                let file = fs::File::open(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
                let length = file.metadata().ok().map(|m| m.len());
                Ok((Box::new(file), length))
            }
        }
    }

    fn small(&self, name: &str, limit: u64) -> Result<Vec<u8>, String> {
        let (reader, _) = self.open(name)?;
        let mut out = Vec::new();
        reader.take(limit + 1).read_to_end(&mut out).map_err(|e| format!("{}: {}", name, e))?;
        if out.len() as u64 > limit {
            return Err(format!("{} is too large", name));
        }
        Ok(out)
    }

    fn manifest(&self, key: &[u8]) -> Result<Manifest, String> {
        let text = self.small("manifest", MAX_MANIFEST)?;
        let signature = self.small("manifest.sig", MAX_SIGNATURE)?;
        Manifest::verified(&text, &signature, key)
    }
}

/// `usb` is the first stick with an update folder; the best (newest signed) one wins.
fn stick_sources(mounts: &Path) -> Vec<Source> {
    fs::read_to_string(mounts)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|p| p.replace("\\040", " "))
        .filter(|p| p.starts_with("/media/"))
        .map(|p| Path::new(&p).join("moorust-update"))
        .filter(|d| d.join("manifest").is_file())
        .map(Source::Dir)
        .collect()
}

fn configured(given: Option<&str>) -> Result<Vec<Source>, String> {
    let text = match given {
        Some(g) => g.to_string(),
        None => fs::read_to_string(CONF)
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix("source=").map(|v| v.trim().to_string()))
            .unwrap_or_default(),
    };
    match text.as_str() {
        "" | "off" => Err("no update source is set: give a web address or 'usb' in Settings > Update (moorust update source ...)".into()),
        "usb" => {
            let found = stick_sources(Path::new("/proc/mounts"));
            if found.is_empty() {
                Err("no USB stick with a moorust-update folder is plugged in".into())
            } else {
                Ok(found)
            }
        }
        other => Ok(vec![Source::parse(other)?]),
    }
}

/// The newest valid manifest among the candidates.
fn best(sources: Vec<Source>, key: &[u8]) -> Result<(Source, Manifest), String> {
    let mut last = String::from("nothing found");
    let mut found: Option<(Source, Manifest)> = None;
    for s in sources {
        match s.manifest(key) {
            Ok(m) if found.as_ref().is_none_or(|(_, f)| m.release.serial > f.release.serial) => found = Some((s, m)),
            Ok(_) => {}
            Err(e) => last = e,
        }
    }
    found.ok_or(last)
}

pub struct Progress(PathBuf);

impl Progress {
    fn system() -> Progress {
        Progress(PROGRESS.into())
    }

    /// `phase percent text`, replaced in one step so that a reader never sees half.
    fn set(&self, phase: &str, percent: u32, text: &str) {
        if let Some(dir) = self.0.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let temp = self.0.with_extension("new");
        if fs::write(&temp, format!("{} {} {}\n", phase, percent, text)).is_ok() {
            let _ = fs::rename(&temp, &self.0);
        }
    }
}

fn say(text: &str) {
    println!("{}", text);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(LOG) {
        let _ = io::Write::write_all(&mut f, format!("{}\n", text).as_bytes());
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{:02x}", b)).collect()
}

/// What `check` found.
#[derive(Debug, PartialEq)]
pub enum Found {
    Available(Release),
    UpToDate(Release),
    Older(Release),
}

fn compare(running: Option<&Release>, new: &Release) -> Found {
    match allowed(running, new, false) {
        Ok(()) => Found::Available(new.clone()),
        Err(_) if running.is_some_and(|r| new.serial == r.serial) => Found::UpToDate(new.clone()),
        Err(_) => Found::Older(new.clone()),
    }
}

pub fn check(args: &[String]) -> Result<(), String> {
    let key = slots::pinned_key().ok_or("this system has no update key built in, so it cannot trust an update source; install a signed file instead")?;
    let (_, manifest) = best(configured(args.first().map(String::as_str))?, &key)?;
    let running = Release::running();
    match compare(running.as_ref(), &manifest.release) {
        Found::Available(r) => println!("update available: {} ({} MiB)", r.show(), manifest.size >> 20),
        Found::UpToDate(r) => println!("up to date: {}", r.show()),
        Found::Older(r) => println!("the source offers {}, which is older than this system: ignored", r.show()),
    }
    Ok(())
}

/// Download, check and stage. `stage` puts the checked payload where it boots from.
fn fetch(
    source: &Source,
    manifest: &Manifest,
    key: &[u8],
    running: Option<&Release>,
    progress: &Progress,
    stage: &mut dyn FnMut(&Payload) -> Result<String, String>,
) -> Result<String, String> {
    allowed(running, &manifest.release, false)?;
    let (mut reader, _) = source.open(&manifest.bundle)?;
    let mut bytes = Vec::with_capacity(manifest.size as usize);
    let mut chunk = vec![0u8; 1 << 16];
    let mut shown = 101;
    loop {
        let n = reader.by_ref().take(manifest.size + 1 - bytes.len() as u64).read(&mut chunk).map_err(|e| format!("download: {}", e))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n]);
        let percent = (bytes.len() as u64 * 100 / manifest.size).min(100) as u32;
        if percent != shown {
            shown = percent;
            progress.set("downloading", percent, &format!("{} of {} MiB", bytes.len() >> 20, manifest.size >> 20));
        }
        if bytes.len() as u64 > manifest.size {
            break;
        }
    }
    if bytes.len() as u64 != manifest.size {
        return Err(format!("the download has {} bytes, the manifest says {}", bytes.len(), manifest.size));
    }
    progress.set("verifying", 100, "checking the signature");
    if hex(&Sha256::digest(&bytes)) != manifest.sha256 {
        return Err("the download does not match the manifest's checksum; nothing was changed".into());
    }
    let payload = Payload::from_bundle(&bytes[..], Some(key))?;
    // The bundle must be the build the signed manifest promised, not another signed one.
    if payload.release.as_ref() != Some(&manifest.release) {
        return Err("the bundle is not the build the manifest names; nothing was changed".into());
    }
    drop(bytes);
    progress.set("writing", 100, "writing the other slot and reading it back");
    let slot = stage(&payload)?;
    Ok(format!("{} is ready in slot {}; restart to try it (the old version returns by itself if it does not come up)", manifest.release.show(), slot))
}

/// `moorust update apply [SOURCE]`: for Settings and for scripts.
pub fn apply(args: &[String]) -> Result<(), String> {
    let progress = Progress::system();
    let result = (|| {
        let key = slots::pinned_key().ok_or("this system has no update key built in, so it cannot trust an update source; install a signed file instead")?;
        progress.set("checking", 0, "reading the update source");
        slots::can_stage()?;
        let (source, manifest) = best(configured(args.first().map(String::as_str))?, &key)?;
        fetch(&source, &manifest, &key, Release::running().as_ref(), &progress, &mut |p| slots::stage(p).map(String::from))
    })();
    match &result {
        Ok(text) => {
            progress.set("done", 100, text);
            let _ = fs::write(LAST, format!("ok {}\n", text));
            say(&format!("[update] {}", text));
        }
        Err(e) => {
            progress.set("failed", 0, e);
            let _ = fs::write(LAST, format!("failed {}\n", e));
            say(&format!("[update] failed: {}", e));
        }
    }
    result.map(drop)
}

/// `moorust update source URL|usb|off`
pub fn source(args: &[String]) -> Result<(), String> {
    let [value] = args else {
        let text = fs::read_to_string(CONF).unwrap_or_default();
        println!("{}", text.lines().find(|l| l.starts_with("source=")).unwrap_or("source=off"));
        return Ok(());
    };
    if value != "off" && value != "usb" {
        Source::parse(value)?;
    }
    if value.contains('\n') {
        return Err("bad source".into());
    }
    fs::write(CONF, format!("source={}\n", value)).map_err(|e| format!("{}: {}", CONF, e))?;
    println!("moorust: update source is {}", value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn release(serial: u64) -> Release {
        Release { version: "1.0.0".into(), serial }
    }

    #[test]
    fn older_is_refused_newer_is_taken() {
        let run = release(20260101000000);
        assert!(allowed(Some(&run), &release(20260102000000), false).is_ok());
        assert!(allowed(Some(&run), &release(20251231235959), false).unwrap_err().contains("older"));
        assert!(allowed(Some(&run), &release(20251231235959), true).is_err());
        assert!(allowed(Some(&run), &run, false).unwrap_err().contains("already"));
        assert!(allowed(Some(&run), &run, true).is_ok());
        assert!(allowed(None, &run, false).is_ok());
        assert_eq!(compare(Some(&run), &run), Found::UpToDate(run.clone()));
        assert_eq!(Release::parse(&run.show()), None);
        assert_eq!(Release::parse("version=0.9.1\nserial=20261212010203\n").unwrap().serial, 20261212010203);
        for bad in ["serial=1", "version=x y\nserial=1", "version=1\nserial=abc", "version=1\nserial=0"] {
            assert!(Release::parse(bad).is_none(), "{}", bad);
        }
    }

    struct Fixture {
        dir: PathBuf,
        key: SigningKey,
        public: Vec<u8>,
    }

    fn bundle(key: &SigningKey, release: &Release) -> Vec<u8> {
        let rel = format!("version={}\nserial={}\n", release.version, release.serial);
        let files = [("vmlinuz", "K".to_string()), ("initrd", "I".to_string()), ("release", rel)];
        let sums: String = files.iter().map(|(n, b)| format!("{}  {}\n", hex(&Sha256::digest(b.as_bytes())), n)).collect();
        let mut builder = tar::Builder::new(Vec::new());
        let signature = key.sign(sums.as_bytes()).to_bytes();
        let all: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (*n, b.clone().into_bytes())).chain([("SHA256SUMS", sums.into_bytes()), ("SHA256SUMS.sig", signature.to_vec())]).collect();
        for (name, body) in all {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            builder.append_data(&mut h, name, &body[..]).unwrap();
        }
        builder.into_inner().unwrap()
    }

    /// A source folder with a signed manifest for `release`.
    fn fixture(name: &str, release: &Release) -> Fixture {
        let dir = std::env::temp_dir().join(format!("updater-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let public = key.verifying_key().to_bytes().to_vec();
        let bytes = bundle(&key, release);
        fs::write(dir.join("moorust-test.bundle"), &bytes).unwrap();
        let manifest = format!(
            "moorust-manifest 1\nversion={}\nserial={}\nbundle=moorust-test.bundle\nsize={}\nsha256={}\n",
            release.version,
            release.serial,
            bytes.len(),
            hex(&Sha256::digest(&bytes))
        );
        fs::write(dir.join("manifest"), &manifest).unwrap();
        fs::write(dir.join("manifest.sig"), key.sign(manifest.as_bytes()).to_bytes()).unwrap();
        Fixture { dir, key, public }
    }

    fn run(f: &Fixture, running: Option<&Release>) -> (Result<String, String>, usize) {
        let source = Source::Dir(f.dir.clone());
        let manifest = match source.manifest(&f.public) {
            Ok(m) => m,
            Err(e) => return (Err(e), 0),
        };
        let progress = Progress(f.dir.join("progress"));
        let mut staged = 0;
        let r = fetch(&source, &manifest, &f.public, running, &progress, &mut |_| {
            staged += 1;
            Ok("b".into())
        });
        (r, staged)
    }

    #[test]
    fn a_newer_signed_update_is_staged_with_progress() {
        let new = release(20260202000000);
        let f = fixture("good", &new);
        let (r, staged) = run(&f, Some(&release(20260101000000)));
        assert!(r.unwrap().contains("slot b"));
        assert_eq!(staged, 1);
        assert!(fs::read_to_string(f.dir.join("progress")).unwrap().starts_with("writing 100"));
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_downgrade_or_the_same_build_is_not_staged() {
        let f = fixture("old", &release(20260101000000));
        for running in [release(20260202000000), release(20260101000000)] {
            let (r, staged) = run(&f, Some(&running));
            assert!(r.is_err());
            assert_eq!(staged, 0);
        }
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn unsigned_or_altered_things_are_rejected() {
        let new = release(20260202000000);
        let f = fixture("bad", &new);
        let run_old = Some(release(20260101000000));
        // Another key signs the manifest.
        let mallory = SigningKey::from_bytes(&[9u8; 32]);
        let manifest = fs::read(f.dir.join("manifest")).unwrap();
        fs::write(f.dir.join("manifest.sig"), mallory.sign(&manifest).to_bytes()).unwrap();
        assert!(run(&f, run_old.as_ref()).0.unwrap_err().contains("not signed"));
        // A manifest edited after signing (a newer serial for an old bundle).
        let good = f.key.sign(&manifest).to_bytes();
        fs::write(f.dir.join("manifest.sig"), good).unwrap();
        let edited = String::from_utf8(manifest.clone()).unwrap().replace("20260202000000", "20990101000000");
        fs::write(f.dir.join("manifest"), edited).unwrap();
        assert!(run(&f, run_old.as_ref()).0.unwrap_err().contains("not signed"));
        fs::write(f.dir.join("manifest"), &manifest).unwrap();
        // The bundle is replaced by another one (same size is not needed to be caught).
        let bundle_path = f.dir.join("moorust-test.bundle");
        let mut bytes = fs::read(&bundle_path).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 1;
        fs::write(&bundle_path, bytes).unwrap();
        let (r, staged) = run(&f, run_old.as_ref());
        assert!(r.unwrap_err().contains("checksum"));
        assert_eq!(staged, 0);
        // A bundle signed with the right key but for an older build, behind a manifest
        // for a newer one (the manifest's signature alone must not be enough).
        let older = bundle(&f.key, &release(20250101000000));
        fs::write(&bundle_path, &older).unwrap();
        let man = format!(
            "moorust-manifest 1\nversion=1.0.0\nserial=20260202000000\nbundle=moorust-test.bundle\nsize={}\nsha256={}\n",
            older.len(),
            hex(&Sha256::digest(&older))
        );
        fs::write(f.dir.join("manifest"), &man).unwrap();
        fs::write(f.dir.join("manifest.sig"), f.key.sign(man.as_bytes()).to_bytes()).unwrap();
        let (r, staged) = run(&f, run_old.as_ref());
        assert!(r.unwrap_err().contains("not the build"));
        assert_eq!(staged, 0);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_bundle_for_a_keyed_system_needs_its_release() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let public = key.verifying_key().to_bytes();
        // Signed, but without a release entry.
        let sums = format!("{}  vmlinuz\n{}  initrd\n", hex(&Sha256::digest(b"K")), hex(&Sha256::digest(b"I")));
        let mut builder = tar::Builder::new(Vec::new());
        let signature = key.sign(sums.as_bytes()).to_bytes();
        for (name, body) in [("vmlinuz", b"K".to_vec()), ("initrd", b"I".to_vec()), ("SHA256SUMS", sums.into_bytes()), ("SHA256SUMS.sig", signature.to_vec())] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            builder.append_data(&mut h, name, &body[..]).unwrap();
        }
        let tarball = builder.into_inner().unwrap();
        assert!(Payload::from_bundle(&tarball[..], Some(&public)).err().unwrap().contains("no release"));
        assert!(Payload::from_bundle(&tarball[..], None).is_ok());
        let ok = bundle(&key, &release(5));
        assert_eq!(Payload::from_bundle(&ok[..], Some(&public)).ok().unwrap().release, Some(release(5)));
    }

    #[test]
    fn manifest_names_and_sources() {
        for bad in ["../x", "a/b", ".hidden", "", "a b"] {
            assert!(!plain_name(bad), "{}", bad);
        }
        assert!(plain_name("moorust-0.9.0.bundle"));
        assert_eq!(Source::parse("https://example.org/m/").unwrap(), Source::Url("https://example.org/m".into()));
        assert!(Source::parse("ftp://x").is_err());
        let mounts = std::env::temp_dir().join(format!("mounts-{}", std::process::id()));
        fs::write(&mounts, "/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /media/NOT\\040HERE vfat rw 0 0\n").unwrap();
        assert!(stick_sources(&mounts).is_empty());
        let _ = fs::remove_file(&mounts);
    }
}
