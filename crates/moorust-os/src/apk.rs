//! Alpine packages: the signed index, dependencies, and checked package files.
//!
//! An index is two gzip streams (signature, content); a package is three (signature, control,
//! data). The index signature (RSA, SHA-1) covers the content stream, the index records the
//! SHA-1 of each package's control stream, and the control stream records the SHA-256 of the
//! data stream. So one key check makes every file that follows trustworthy.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;

use flate2::bufread::GzDecoder;
use sha1::Sha1;
use sha2::{Digest, Sha256};

/// Alpine's key for x86_64 (main and community).
pub const KEYS: [(&str, &str); 1] = [(
    "alpine-devel@lists.alpinelinux.org-6165ee59.rsa.pub",
    include_str!("../../../scripts/keys/alpine-devel@lists.alpinelinux.org-6165ee59.rsa.pub"),
)];

/// Split concatenated gzip streams: (the compressed bytes, the plain bytes) of each.
pub fn streams(mut data: &[u8]) -> Result<Vec<(&[u8], Vec<u8>)>, String> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let mut d = GzDecoder::new(data);
        let mut plain = Vec::new();
        d.read_to_end(&mut plain).map_err(|e| format!("corrupt file: {}", e))?;
        let rest = d.into_inner();
        let used = data.len() - rest.len();
        if used == 0 {
            return Err("corrupt file".into());
        }
        out.push((&data[..used], plain));
        data = rest;
    }
    Ok(out)
}

/// The regular files of a tar stream (no end marker needed: the signature stream has none).
pub fn members(plain: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut tar = tar::Archive::new(plain);
    for entry in tar.entries().map_err(|e| e.to_string())? {
        let Ok(mut entry) = entry else { break };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
        let mut body = Vec::new();
        entry.read_to_end(&mut body).map_err(|e| e.to_string())?;
        out.push((name, body));
    }
    Ok(out)
}

fn verify_rsa_sha1(pem: &str, signature: &[u8], message: &[u8]) -> bool {
    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::pkcs8::DecodePublicKey;
    use rsa::signature::Verifier;
    let Ok(key) = rsa::RsaPublicKey::from_public_key_pem(pem) else { return false };
    let Ok(sig) = Signature::try_from(signature) else { return false };
    VerifyingKey::<Sha1>::new(key).verify(message, &sig).is_ok()
}

/// The APKINDEX text of a signed index file, or why it is not to be trusted.
pub fn signed_index(file: &[u8]) -> Result<String, String> {
    let parts = streams(file)?;
    if parts.len() != 2 {
        return Err("unexpected index layout".into());
    }
    for (name, signature) in members(&parts[0].1)? {
        let Some(key_name) = name.strip_prefix(".SIGN.RSA.") else { continue };
        let Some((_, pem)) = KEYS.iter().find(|(n, _)| *n == key_name) else {
            return Err(format!("the index is signed by an unknown key: {}", key_name));
        };
        if !verify_rsa_sha1(pem, &signature, parts[1].0) {
            return Err("BAD index signature".into());
        }
        let content = members(&parts[1].1)?;
        let (_, text) = content.into_iter().find(|(n, _)| n == "APKINDEX").ok_or("no APKINDEX in the index")?;
        return String::from_utf8(text).map_err(|e| e.to_string());
    }
    Err("the index has no RSA signature".into())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// "Q1" + base64 of the SHA-1 of the control stream.
    pub checksum: String,
    pub depends: Vec<String>,
    pub provides: Vec<String>,
    pub size: u64,
    /// Where it comes from: the repository's base URL.
    pub repo: String,
}

pub fn parse_index(text: &str, repo: &str) -> Vec<Package> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut p = Package { repo: repo.into(), ..Default::default() };
            for line in block.lines() {
                let Some((k, v)) = line.split_once(':') else { continue };
                match k {
                    "P" => p.name = v.into(),
                    "V" => p.version = v.into(),
                    "C" => p.checksum = v.into(),
                    "S" => p.size = v.parse().unwrap_or(0),
                    "D" => p.depends = v.split_whitespace().map(String::from).collect(),
                    "p" => p.provides = v.split_whitespace().map(String::from).collect(),
                    _ => {}
                }
            }
            (!p.name.is_empty()).then_some(p)
        })
        .collect()
}

/// A dependency or provided name without its version: "python3~3.14" is "python3".
fn bare(token: &str) -> &str {
    token.split(['<', '>', '=', '~']).next().unwrap_or(token)
}

pub struct Index {
    pub packages: Vec<Package>,
    by_name: HashMap<String, usize>,
    providers: HashMap<String, Vec<usize>>,
}

impl Index {
    pub fn new(packages: Vec<Package>) -> Index {
        let (mut by_name, mut providers) = (HashMap::new(), HashMap::<String, Vec<usize>>::new());
        for (i, p) in packages.iter().enumerate() {
            // The first repository listed wins (main before community).
            by_name.entry(p.name.clone()).or_insert(i);
            for given in &p.provides {
                providers.entry(bare(given).to_string()).or_default().push(i);
            }
        }
        Index { packages, by_name, providers }
    }

    pub fn find(&self, wanted: &str) -> Option<&Package> {
        let wanted = bare(wanted);
        if let Some(&i) = self.by_name.get(wanted) {
            return Some(&self.packages[i]);
        }
        // Several may provide it: take the one whose name is closest (shortest).
        self.providers.get(wanted)?.iter().map(|&i| &self.packages[i]).min_by_key(|p| p.name.len())
    }

    /// Everything `wanted` needs, dependencies before what depends on them. `have` says
    /// whether the base system already gives a dependency (such as /bin/sh or musl).
    pub fn resolve(&self, wanted: &[&str], have: &dyn Fn(&str) -> bool) -> Result<Vec<Package>, String> {
        let mut chosen: BTreeMap<String, Package> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut queue: VecDeque<(String, bool)> = wanted.iter().map(|w| (w.to_string(), true)).collect();
        let mut seen = HashSet::new();
        while let Some((token, asked)) = queue.pop_front() {
            if token.starts_with('!') || !seen.insert(token.clone()) || have(bare(&token)) {
                continue;
            }
            let Some(p) = self.find(&token) else {
                if asked {
                    return Err(format!("no package called {}", token));
                }
                return Err(format!("nothing provides {}", token));
            };
            if chosen.contains_key(&p.name) {
                continue;
            }
            chosen.insert(p.name.clone(), p.clone());
            order.push(p.name.clone());
            queue.extend(p.depends.iter().map(|d| (d.clone(), false)));
        }
        // Reverse discovery order puts dependencies first.
        Ok(order.iter().rev().map(|n| chosen[n].clone()).collect())
    }
}

/// The data stream of a package file (a tar), after checking it against the signed index.
pub fn checked_data(p: &Package, file: &[u8]) -> Result<Vec<u8>, String> {
    let parts = streams(file)?;
    if parts.len() != 3 {
        return Err(format!("{}: unexpected package layout", p.name));
    }
    let (control, data) = (&parts[1], &parts[2]);
    let expected = format!("Q1{}", base64(&Sha1::digest(control.0)));
    if p.checksum != expected {
        return Err(format!("{}: the package does not match the signed index", p.name));
    }
    let info = members(&control.1)?.into_iter().find(|(n, _)| n == ".PKGINFO").map(|(_, b)| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let datahash: Vec<&str> = info.lines().filter_map(|l| l.strip_prefix("datahash")).map(|v| v.trim_start_matches([' ', '=']).trim()).collect();
    let actual = Sha256::digest(data.0).iter().map(|b| format!("{:02x}", b)).collect::<String>();
    if datahash != [actual.as_str()] {
        return Err(format!("{}: the package content is corrupt or was altered", p.name));
    }
    Ok(parts.into_iter().nth(2).map(|(_, plain)| plain).unwrap_or_default())
}

pub fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "C:Q1a=\nP:python3\nV:3.14.1-r0\nD:so:libc.musl-x86_64.so.1 so:libffi.so.8 /bin/sh\np:cmd:python3=3.14.1-r0\n\n\
C:Q1b=\nP:libffi\nV:3.5-r0\nD:so:libc.musl-x86_64.so.1\np:so:libffi.so.8=8.1.4\n\n\
C:Q1c=\nP:py3-pip\nV:26-r0\nD:python3 python3~3.14\n\n\
C:Q1d=\nP:musl\nV:1.2.6-r7\np:so:libc.musl-x86_64.so.1=1\n\n\
C:Q1e=\nP:busybox\nV:1.38-r0\np:/bin/sh cmd:sh=1.38\n";

    #[test]
    fn parses_and_resolves() {
        let index = Index::new(parse_index(INDEX, "x"));
        assert_eq!(index.packages.len(), 5);
        assert_eq!(index.find("so:libffi.so.8").map(|p| p.name.as_str()), Some("libffi"));
        let have = |d: &str| d == "/bin/sh" || d == "so:libc.musl-x86_64.so.1";
        let names: Vec<String> = index.resolve(&["py3-pip"], &have).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["libffi", "python3", "py3-pip"]);
        // Without the base system's shell, busybox comes in for /bin/sh.
        let names: Vec<String> = index.resolve(&["python3"], &|_| false).unwrap().into_iter().map(|p| p.name).collect();
        assert!(names.contains(&"busybox".to_string()) && names.contains(&"musl".to_string()));
        assert!(index.resolve(&["nope"], &have).is_err());
    }

    #[test]
    fn base64_matches() {
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"M"), "TQ==");
    }

    #[test]
    fn versions_are_ignored() {
        assert_eq!(bare("python3~3.14"), "python3");
        assert_eq!(bare("libssl3>=3.3.0"), "libssl3");
        assert_eq!(bare("so:libz.so.1=1.3"), "so:libz.so.1");
    }
}
