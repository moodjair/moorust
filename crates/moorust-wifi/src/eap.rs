//! 802.1X login with EAP-TTLS and MSCHAPv2 inside (RFC 3748, 5281, 2759).
//!
//! The server's certificate is always checked, against a CA or a pinned fingerprint:
//! without that, a fake access point could collect the password.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use des::cipher::generic_array::GenericArray;
use des::cipher::{BlockEncrypt, KeyInit};
use md4::{Digest, Md4};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha1::Sha1;
use sha2::Sha256;

const REQUEST: u8 = 1;
const RESPONSE: u8 = 2;
const SUCCESS: u8 = 3;
const FAILURE: u8 = 4;
const IDENTITY: u8 = 1;
const NOTIFICATION: u8 = 2;
const NAK: u8 = 3;
const TTLS: u8 = 21;
const LENGTH: u8 = 0x80;
const MORE: u8 = 0x40;
const START: u8 = 0x20;
const FRAGMENT: usize = 1000;
const MICROSOFT: u32 = 311;

#[derive(Clone, Debug)]
pub enum Trust {
    /// A CA certificate file, or the public CAs when None, for a name under `domain`.
    Authority { ca: Option<String>, domain: String },
    /// Exactly this certificate (SHA-256 of its DER form).
    Pinned([u8; 32]),
}

#[derive(Clone)]
pub struct Credentials {
    pub identity: String,
    pub anonymous: String,
    pub nt_hash: [u8; 16],
    pub trust: Trust,
}

pub fn nt_hash(password: &str) -> [u8; 16] {
    let utf16: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Md4::digest(utf16).into()
}

/// What the server presented, kept so that a failure can be explained.
#[derive(Default, Debug, Clone)]
pub struct Seen {
    pub fingerprint: Option<[u8; 32]>,
    pub names: Vec<String>,
}

fn dns_names(cert: &CertificateDer) -> Vec<String> {
    webpki::EndEntityCert::try_from(cert)
        .map(|c| c.valid_dns_names().map(str::to_string).collect())
        .unwrap_or_default()
}

fn under(name: &str, domain: &str) -> bool {
    let (name, domain) = (name.to_ascii_lowercase(), domain.to_ascii_lowercase());
    name == domain || name.ends_with(&format!(".{}", domain))
}

#[derive(Debug)]
struct Verifier {
    trust: Trust,
    provider: Arc<CryptoProvider>,
    seen: Arc<Mutex<Seen>>,
}

fn refuse(why: &str) -> rustls::Error {
    rustls::Error::General(why.into())
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint: [u8; 32] = Sha256::digest(end_entity).into();
        let names = dns_names(end_entity);
        if let Ok(mut s) = self.seen.lock() {
            *s = Seen { fingerprint: Some(fingerprint), names: names.clone() };
        }
        match &self.trust {
            Trust::Pinned(pin) if *pin == fingerprint => Ok(ServerCertVerified::assertion()),
            Trust::Pinned(_) => Err(refuse("the server certificate is not the trusted one")),
            Trust::Authority { ca, domain } => {
                let mut roots = RootCertStore::empty();
                match ca {
                    Some(path) => {
                        let certs = CertificateDer::pem_file_iter(path)
                            .map_err(|e| refuse(&format!("{}: {}", path, e)))?;
                        for c in certs {
                            roots.add(c.map_err(|e| refuse(&e.to_string()))?)?;
                        }
                    }
                    None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
                }
                let matching = names
                    .iter()
                    .find(|n| under(n.trim_start_matches("*."), domain))
                    .ok_or_else(|| refuse(&format!("the server certificate is not for {}", domain)))?;
                let name = ServerName::try_from(matching.replace('*', "x"))
                    .map_err(|_| refuse("bad name in the server certificate"))?;
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
                    .build()
                    .map_err(|e| refuse(&e.to_string()))?
                    .verify_server_cert(end_entity, intermediates, &name, ocsp, now)
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

// ───────────── MSCHAPv2 ─────────────

fn des_encrypt(key7: &[u8], block: &[u8]) -> [u8; 8] {
    // Spread 56 key bits over 8 bytes; the low (parity) bit is ignored by DES.
    let mut k = [0u8; 8];
    let bits = key7.iter().fold(0u64, |a, &b| a << 8 | b as u64);
    for (i, byte) in k.iter_mut().enumerate() {
        *byte = ((bits >> (49 - 7 * i)) as u8) << 1;
    }
    let mut out = GenericArray::clone_from_slice(block);
    des::Des::new(GenericArray::from_slice(&k)).encrypt_block(&mut out);
    out.into()
}

fn challenge_hash(peer: &[u8], authenticator: &[u8], user: &str) -> [u8; 8] {
    let mut h = Sha1::new();
    h.update(peer);
    h.update(authenticator);
    h.update(user.as_bytes());
    h.finalize()[..8].try_into().unwrap()
}

fn nt_response(nt: &[u8; 16], challenge: &[u8; 8]) -> [u8; 24] {
    let mut key = [0u8; 21];
    key[..16].copy_from_slice(nt);
    let mut out = [0u8; 24];
    for i in 0..3 {
        out[8 * i..8 * i + 8].copy_from_slice(&des_encrypt(&key[7 * i..7 * i + 7], challenge));
    }
    out
}

/// What the server must answer to prove that it knows the password too.
fn authenticator_response(nt: &[u8; 16], response: &[u8; 24], challenge: &[u8; 8]) -> String {
    let mut h = Sha1::new();
    h.update(Md4::digest(nt));
    h.update(response);
    h.update(b"Magic server to client signing constant");
    let first = h.finalize();
    let mut h = Sha1::new();
    h.update(first);
    h.update(challenge);
    h.update(b"Pad to make it do more than one iteration");
    let hex: String = h.finalize().iter().map(|b| format!("{:02X}", b)).collect();
    format!("S={}", hex)
}

fn avp(code: u32, vendor: Option<u32>, data: &[u8]) -> Vec<u8> {
    let header = if vendor.is_some() { 12 } else { 8 };
    let mut out = Vec::new();
    out.extend(code.to_be_bytes());
    let flags: u32 = if vendor.is_some() { 0xc0 } else { 0x40 };
    out.extend((flags << 24 | (header + data.len()) as u32).to_be_bytes());
    if let Some(v) = vendor {
        out.extend(v.to_be_bytes());
    }
    out.extend(data);
    out.resize(out.len().div_ceil(4) * 4, 0);
    out
}

/// (code, vendor, data) for each AVP.
fn avps(mut data: &[u8]) -> Vec<(u32, u32, &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let code = u32::from_be_bytes(data[..4].try_into().unwrap());
        let word = u32::from_be_bytes(data[4..8].try_into().unwrap());
        let len = (word & 0x00ff_ffff) as usize;
        let header = if word & 0x8000_0000 != 0 { 12 } else { 8 };
        if len < header || len > data.len() {
            break;
        }
        let vendor = if header == 12 { u32::from_be_bytes(data[8..12].try_into().unwrap()) } else { 0 };
        out.push((code, vendor, &data[header..len]));
        data = &data[(len.div_ceil(4) * 4).min(data.len())..];
    }
    out
}

// ───────────── the EAP conversation ─────────────

pub enum Step {
    /// An EAP packet to send.
    Reply(Vec<u8>),
    /// Logged in: the pairwise master key for the 4-way handshake.
    Success([u8; 32]),
    Nothing,
}

pub struct Session {
    credentials: Credentials,
    config: Arc<ClientConfig>,
    pub seen: Arc<Mutex<Seen>>,
    tls: Option<ClientConnection>,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    sent: usize,
    expected: Option<(String, u8)>,
    proven: bool,
}

impl Session {
    pub fn new(credentials: Credentials) -> Result<Session, String> {
        let provider = Arc::new(rustls_rustcrypto::provider());
        let seen = Arc::new(Mutex::new(Seen::default()));
        let verifier = Arc::new(Verifier {
            trust: credentials.trust.clone(),
            provider: provider.clone(),
            seen: seen.clone(),
        });
        // TLS 1.2: EAP-TTLS over 1.3 derives its keys differently.
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        Ok(Session {
            credentials,
            config: Arc::new(config),
            seen,
            tls: None,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            sent: 0,
            expected: None,
            proven: false,
        })
    }

    fn packet(id: u8, kind: u8, data: &[u8]) -> Vec<u8> {
        let mut p = vec![RESPONSE, id];
        p.extend(((5 + data.len()) as u16).to_be_bytes());
        p.push(kind);
        p.extend(data);
        p
    }

    /// The next piece of our TLS data, or an empty acknowledgement.
    fn fragment(&mut self, id: u8) -> Vec<u8> {
        let rest = &self.outgoing[self.sent..];
        let size = rest.len().min(FRAGMENT);
        let mut data = vec![0u8];
        if size < rest.len() {
            data[0] |= MORE;
            if self.sent == 0 {
                data[0] |= LENGTH;
                data.extend((self.outgoing.len() as u32).to_be_bytes());
            }
        }
        data.extend(&rest[..size]);
        self.sent += size;
        if self.sent >= self.outgoing.len() {
            self.outgoing.clear();
            self.sent = 0;
        }
        Self::packet(id, TTLS, &data)
    }

    pub fn handle(&mut self, eap: &[u8]) -> Result<Step, String> {
        if eap.len() < 4 {
            return Ok(Step::Nothing);
        }
        let (code, id) = (eap[0], eap[1]);
        let length = (u16::from_be_bytes([eap[2], eap[3]]) as usize).min(eap.len());
        match code {
            SUCCESS => return self.success(),
            FAILURE => return Err("the login server refused (wrong user name or password?)".into()),
            REQUEST if length >= 5 => {}
            _ => return Ok(Step::Nothing),
        }
        let (kind, data) = (eap[4], &eap[5..length]);
        Ok(Step::Reply(match kind {
            IDENTITY => {
                // A new conversation (also on re-authentication).
                self.tls = None;
                self.proven = false;
                self.incoming.clear();
                self.outgoing.clear();
                self.sent = 0;
                Self::packet(id, IDENTITY, self.credentials.anonymous.as_bytes())
            }
            NOTIFICATION => Self::packet(id, NOTIFICATION, &[]),
            TTLS => self.ttls(id, data)?,
            _ => Self::packet(id, NAK, &[TTLS]),
        }))
    }

    fn ttls(&mut self, id: u8, data: &[u8]) -> Result<Vec<u8>, String> {
        let Some((&flags, mut rest)) = data.split_first() else {
            return Err("empty TTLS message".into());
        };
        if flags & LENGTH != 0 {
            rest = rest.get(4..).ok_or("short TTLS message")?;
        }
        if flags & START != 0 {
            let name = ServerName::try_from("radius.invalid").map_err(|e| e.to_string())?;
            let mut tls = ClientConnection::new(self.config.clone(), name).map_err(|e| e.to_string())?;
            tls.write_tls(&mut self.outgoing).map_err(|e| e.to_string())?;
            self.tls = Some(tls);
            return Ok(self.fragment(id));
        }
        // The server is acknowledging one of our fragments.
        if rest.is_empty() && !self.outgoing.is_empty() {
            return Ok(self.fragment(id));
        }
        self.incoming.extend(rest);
        if self.incoming.len() > 1 << 17 {
            return Err("the server sent too much data".into());
        }
        if flags & MORE != 0 {
            return Ok(Self::packet(id, TTLS, &[0]));
        }
        let tls = self.tls.as_mut().ok_or("TTLS data before the start")?;
        let was_handshaking = tls.is_handshaking();
        let received = std::mem::take(&mut self.incoming);
        let mut reader = &received[..];
        let mut plain = Vec::new();
        while !reader.is_empty() {
            tls.read_tls(&mut reader).map_err(|e| e.to_string())?;
            tls.process_new_packets().map_err(|e| match e {
                rustls::Error::General(why) => why,
                other => format!("TLS: {}", other),
            })?;
            let _ = tls.reader().read_to_end(&mut plain);
        }
        if was_handshaking && !tls.is_handshaking() {
            self.send_password()?;
        } else if !plain.is_empty() {
            self.check_answer(&plain)?;
        }
        let tls = self.tls.as_mut().ok_or("no TLS session")?;
        while tls.wants_write() {
            tls.write_tls(&mut self.outgoing).map_err(|e| e.to_string())?;
        }
        Ok(self.fragment(id))
    }

    /// Phase 2: MSCHAPv2 inside the tunnel.
    fn send_password(&mut self) -> Result<(), String> {
        let tls = self.tls.as_mut().ok_or("no TLS session")?;
        let mut implicit = [0u8; 17];
        tls.export_keying_material(&mut implicit, b"ttls challenge", None).map_err(|e| e.to_string())?;
        let (challenge, ident) = (&implicit[..16], implicit[16]);
        let mut peer = [0u8; 16];
        crate::random(&mut peer)?;
        let user = &self.credentials.identity;
        let short = user.rsplit('\\').next().unwrap_or(user);
        let hash = challenge_hash(&peer, challenge, short);
        let response = nt_response(&self.credentials.nt_hash, &hash);
        self.expected = Some((authenticator_response(&self.credentials.nt_hash, &response, &hash), ident));
        let mut value = vec![ident, 0];
        value.extend(peer);
        value.extend([0u8; 8]);
        value.extend(response);
        let message = [
            avp(1, None, user.as_bytes()),
            avp(11, Some(MICROSOFT), challenge),
            avp(25, Some(MICROSOFT), &value),
        ]
        .concat();
        tls.writer().write_all(&message).map_err(|e| e.to_string())
    }

    fn check_answer(&mut self, plain: &[u8]) -> Result<(), String> {
        let (expected, ident) = self.expected.as_ref().ok_or("unexpected data from the server")?;
        for (code, vendor, data) in avps(plain) {
            match (vendor, code) {
                (MICROSOFT, 26) => {
                    let text = String::from_utf8_lossy(data.get(1..).unwrap_or_default());
                    if data.first() != Some(ident) || !text.starts_with(expected.as_str()) {
                        return Err("the server could not prove it knows the password".into());
                    }
                    self.proven = true;
                }
                (MICROSOFT, 2) => return Err("wrong user name or password".into()),
                _ => {}
            }
        }
        Ok(())
    }

    fn success(&mut self) -> Result<Step, String> {
        // Never accept an early "success" from somebody who skipped the checks.
        if !self.proven {
            return Err("the server reported success without verifying the password".into());
        }
        let tls = self.tls.as_ref().ok_or("no TLS session")?;
        let mut msk = [0u8; 64];
        tls.export_keying_material(&mut msk, b"ttls keying material", None).map_err(|e| e.to_string())?;
        Ok(Step::Success(msk[..32].try_into().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn mschapv2_matches_rfc_2759() {
        let auth = unhex("5B5D7C7D7B3F2F3E3C2C602132262628");
        let peer = unhex("21402324255E262A28295F2B3A337C7E");
        let nt = nt_hash("clientPass");
        assert_eq!(nt.to_vec(), unhex("44EBBA8D5312B8D611474411F56989AE"));
        let hash = challenge_hash(&peer, &auth, "User");
        assert_eq!(hash.to_vec(), unhex("D02E4386BCE91226"));
        let response = nt_response(&nt, &hash);
        assert_eq!(response.to_vec(), unhex("82309ECD8D708B5EA08FAA3981CD83544233114A3D85D6DF"));
        assert_eq!(
            authenticator_response(&nt, &response, &hash),
            "S=407A5589115FD0D6209F510FE9C04566932CDA56"
        );
    }

    #[test]
    fn avps_and_domains() {
        let data = [avp(1, None, b"user"), avp(26, Some(MICROSOFT), b"\x07S=AB")].concat();
        assert_eq!(avps(&data), [(1, 0, &b"user"[..]), (26, MICROSOFT, &b"\x07S=AB"[..])]);
        assert!(under("radius.contoh.co.id", "contoh.co.id"));
        assert!(under("CONTOH.co.id", "contoh.co.id"));
        assert!(!under("evilcontoh.co.id", "contoh.co.id"));
        assert!(!under("contoh.co.id.evil.com", "contoh.co.id"));
    }

    #[test]
    fn early_success_is_refused() {
        let credentials = Credentials {
            identity: "u".into(),
            anonymous: "anonymous".into(),
            nt_hash: [0; 16],
            trust: Trust::Pinned([0; 32]),
        };
        let mut s = Session::new(credentials).unwrap();
        assert!(s.handle(&[SUCCESS, 1, 0, 4]).is_err());
    }
}
