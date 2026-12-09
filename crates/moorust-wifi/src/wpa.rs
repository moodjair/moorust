//! The WPA2 4-way and group key handshakes (IEEE 802.11 EAPOL-Key frames).
//!
//! A pure state machine: it takes received frames and says what to do, so that it can be
//! tested without a radio.

use aes::cipher::generic_array::GenericArray;
use aes::Aes128;
use cmac::Cmac;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::Sha256;

use crate::ie::{self, Akm, Rsn};
use crate::nl80211::{CIPHER_BIP, CIPHER_CCMP, CIPHER_TKIP};

const PAIRWISE: u16 = 0x0008;
const INSTALL: u16 = 0x0040;
const ACK: u16 = 0x0080;
const MIC: u16 = 0x0100;
const SECURE: u16 = 0x0200;
const ENCRYPTED: u16 = 0x1000;
/// Offset of the key data within the EAPOL frame.
const DATA: usize = 99;

#[derive(Debug, PartialEq)]
pub enum Action {
    Send(Vec<u8>),
    PairwiseKey(Vec<u8>),
    GroupKey { index: u8, cipher: u32, key: Vec<u8>, sequence: Vec<u8> },
    /// The handshake is complete: open the port.
    Done,
}

pub fn passphrase_to_pmk(passphrase: &str, ssid: &str) -> [u8; 32] {
    let mut pmk = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha1>(passphrase.as_bytes(), ssid.as_bytes(), 4096, &mut pmk);
    pmk
}

fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut m = <Hmac<Sha1> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    parts.iter().for_each(|p| m.update(p));
    m.finalize().into_bytes().to_vec()
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    parts.iter().for_each(|p| m.update(p));
    m.finalize().into_bytes().to_vec()
}

/// 48 bytes: confirmation key (16), encryption key (16), temporal key (16).
fn derive_ptk(akm: Akm, pmk: &[u8], aa: &[u8; 6], spa: &[u8; 6], an: &[u8], sn: &[u8]) -> Vec<u8> {
    let label = b"Pairwise key expansion";
    let mut context = Vec::new();
    context.extend(aa.min(spa));
    context.extend(aa.max(spa));
    context.extend(an.min(sn));
    context.extend(an.max(sn));
    let mut out = Vec::new();
    if akm.sha256() {
        for i in 1u16.. {
            out.extend(hmac_sha256(pmk, &[&i.to_le_bytes(), label, &context, &384u16.to_le_bytes()]));
            if out.len() >= 48 {
                break;
            }
        }
    } else {
        for i in 0u8.. {
            out.extend(hmac_sha1(pmk, &[label, &[0], &context, &[i]]));
            if out.len() >= 48 {
                break;
            }
        }
    }
    out.truncate(48);
    out
}

fn mic(akm: Akm, kck: &[u8], frame: &[u8]) -> Vec<u8> {
    let mut out = if akm.sha256() {
        let mut m = <Cmac<Aes128> as Mac>::new_from_slice(kck).expect("16 byte key");
        m.update(frame);
        m.finalize().into_bytes().to_vec()
    } else {
        hmac_sha1(kck, &[frame])
    };
    out.truncate(16);
    out
}

fn unwrap_key_data(kek: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 24 || data.len() % 8 != 0 {
        return Err("bad encrypted key data".into());
    }
    let mut out = vec![0u8; data.len() - 8];
    aes_kw::Kek::<Aes128>::new(GenericArray::from_slice(kek))
        .unwrap(data, &mut out)
        .map_err(|_| "cannot decrypt the key data".to_string())?;
    Ok(out)
}

struct KeyFrame<'a> {
    raw: &'a [u8],
    info: u16,
    replay: u64,
    nonce: &'a [u8],
    sequence: &'a [u8],
    data: &'a [u8],
}

fn parse(frame: &[u8]) -> Option<KeyFrame<'_>> {
    if frame.len() < DATA || frame[1] != 3 || frame[4] != 2 {
        return None;
    }
    // Trailing padding added by the link layer is not part of the frame.
    let total = 4 + u16::from_be_bytes([frame[2], frame[3]]) as usize;
    let data_len = u16::from_be_bytes([frame[97], frame[98]]) as usize;
    if total > frame.len() || DATA + data_len > total {
        return None;
    }
    Some(KeyFrame {
        raw: &frame[..total],
        info: u16::from_be_bytes([frame[5], frame[6]]),
        replay: u64::from_be_bytes(frame[9..17].try_into().unwrap()),
        nonce: &frame[17..49],
        sequence: &frame[65..71],
        data: &frame[DATA..DATA + data_len],
    })
}

pub fn build(info: u16, replay: u64, nonce: &[u8], sequence: &[u8], data: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; DATA + data.len()];
    f[0] = 2;
    f[1] = 3;
    let length = (DATA - 4 + data.len()) as u16;
    f[2..4].copy_from_slice(&length.to_be_bytes());
    f[4] = 2;
    f[5..7].copy_from_slice(&info.to_be_bytes());
    f[9..17].copy_from_slice(&replay.to_be_bytes());
    f[17..17 + nonce.len()].copy_from_slice(nonce);
    f[65..65 + sequence.len()].copy_from_slice(sequence);
    f[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
    f[DATA..].copy_from_slice(data);
    f
}

fn sign(akm: Akm, kck: &[u8], mut frame: Vec<u8>) -> Vec<u8> {
    let m = mic(akm, kck, &frame);
    frame[81..97].copy_from_slice(&m);
    frame
}

/// Constant-time check of the integrity code.
fn verify(akm: Akm, kck: &[u8], frame: &[u8]) -> bool {
    let mut zeroed = frame.to_vec();
    zeroed[81..97].fill(0);
    let expected = mic(akm, kck, &zeroed);
    expected.iter().zip(&frame[81..97]).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

pub struct Handshake {
    rsn: Rsn,
    pmk: Vec<u8>,
    own: [u8; 6],
    peer: [u8; 6],
    beacon_rsn: Vec<u8>,
    nonces: Option<([u8; 32], Vec<u8>)>,
    /// Derived from the latest first message, not yet proven by the other side.
    pending: Option<Vec<u8>>,
    ptk: Option<Vec<u8>>,
    replay: Option<u64>,
    group: Vec<u8>,
    management: Vec<u8>,
}

impl Handshake {
    pub fn new(rsn: Rsn, pmk: &[u8], own: [u8; 6], peer: [u8; 6], beacon_rsn: &[u8]) -> Handshake {
        Handshake {
            rsn,
            pmk: pmk.to_vec(),
            own,
            peer,
            beacon_rsn: beacon_rsn.to_vec(),
            nonces: None,
            pending: None,
            ptk: None,
            replay: None,
            group: Vec::new(),
            management: Vec::new(),
        }
    }

    /// Key descriptor version: HMAC-SHA1 and RC4/AES (2), AES-CMAC (3), or 0 where the AKM
    /// itself says (WPA3, which also uses AES-CMAC).
    fn version(&self) -> u16 {
        match self.rsn.akm {
            Akm::Sae => 0,
            a if a.sha256() => 3,
            _ => 2,
        }
    }

    /// Process one EAPOL-Key frame. `random` supplies our nonce.
    pub fn handle(&mut self, frame: &[u8], random: [u8; 32]) -> Result<Vec<Action>, String> {
        let Some(k) = parse(frame) else {
            return Ok(Vec::new());
        };
        if k.info & 7 != self.version() || k.info & ACK == 0 {
            return Ok(Vec::new());
        }
        if self.replay.is_some_and(|last| k.replay <= last) {
            return Ok(Vec::new());
        }
        if k.info & PAIRWISE != 0 && k.info & MIC == 0 {
            return Ok(self.first(&k, random));
        }
        if k.info & MIC == 0 || k.info & SECURE == 0 || k.info & ENCRYPTED == 0 {
            return Ok(Vec::new());
        }
        if k.info & PAIRWISE != 0 {
            self.third(&k)
        } else {
            self.group_message(&k)
        }
    }

    fn first(&mut self, k: &KeyFrame, random: [u8; 32]) -> Vec<Action> {
        // A retransmission with the same nonce keeps our nonce.
        let own_nonce = match &self.nonces {
            Some((sn, an)) if an == k.nonce => *sn,
            _ => random,
        };
        self.nonces = Some((own_nonce, k.nonce.to_vec()));
        let ptk = derive_ptk(self.rsn.akm, &self.pmk, &self.peer, &self.own, k.nonce, &own_nonce);
        let reply = build(self.version() | PAIRWISE | MIC, k.replay, &own_nonce, &[], &self.rsn.element());
        let reply = sign(self.rsn.akm, &ptk[..16], reply);
        self.pending = Some(ptk);
        vec![Action::Send(reply)]
    }

    fn third(&mut self, k: &KeyFrame) -> Result<Vec<Action>, String> {
        let Some((_, anonce)) = &self.nonces else {
            return Ok(Vec::new());
        };
        if anonce != k.nonce {
            return Ok(Vec::new());
        }
        let Some(ptk) = self.pending.clone().or_else(|| self.ptk.clone()) else {
            return Ok(Vec::new());
        };
        if !verify(self.rsn.akm, &ptk[..16], k.raw) {
            return Ok(Vec::new());
        }
        self.replay = Some(k.replay);
        let data = unwrap_key_data(&ptk[16..32], k.data)?;
        // The authenticated element must match the beacon, or somebody downgraded us.
        if ie::whole_element(&data, 48) != Some(&self.beacon_rsn[..]) {
            return Err("the access point's security settings changed during login (attack?)".into());
        }
        let reply = build(self.version() | PAIRWISE | MIC | SECURE, k.replay, &[], &[], &[]);
        let mut actions = vec![Action::Send(sign(self.rsn.akm, &ptk[..16], reply))];
        // Keys are installed once only (reinstallation would reuse packet numbers).
        if self.ptk.as_ref() != Some(&ptk) {
            actions.push(Action::PairwiseKey(ptk[32..48].to_vec()));
            self.ptk = Some(ptk);
            self.group.clear();
            self.management.clear();
        }
        self.pending = None;
        actions.extend(self.group_keys(&data, k.sequence));
        if k.info & INSTALL != 0 {
            actions.push(Action::Done);
        }
        Ok(actions)
    }

    fn group_message(&mut self, k: &KeyFrame) -> Result<Vec<Action>, String> {
        let Some(ptk) = self.ptk.clone() else {
            return Ok(Vec::new());
        };
        if !verify(self.rsn.akm, &ptk[..16], k.raw) {
            return Ok(Vec::new());
        }
        self.replay = Some(k.replay);
        let data = unwrap_key_data(&ptk[16..32], k.data)?;
        let mut actions = self.group_keys(&data, k.sequence);
        let reply = build(self.version() | MIC | SECURE, k.replay, &[], &[], &[]);
        actions.push(Action::Send(sign(self.rsn.akm, &ptk[..16], reply)));
        Ok(actions)
    }

    /// The GTK and IGTK carried in key data elements (type 0xdd, 00-0F-AC).
    fn group_keys(&mut self, mut data: &[u8], sequence: &[u8]) -> Vec<Action> {
        let mut actions = Vec::new();
        while data.len() >= 2 {
            let len = 2 + data[1] as usize;
            if len > data.len() {
                break;
            }
            let item = &data[..len];
            data = &data[len..];
            if item[0] != 0xdd || item.len() < 6 || item[2..5] != [0, 0x0f, 0xac] {
                continue;
            }
            let body = &item[6..];
            match item[5] {
                // GTK: key id, reserved, key
                1 if body.len() >= 18 && body[2..] != self.group[..] => {
                    self.group = body[2..].to_vec();
                    let mut key = self.group.clone();
                    if self.rsn.group == CIPHER_TKIP && key.len() == 32 {
                        // The kernel wants the two integrity keys the other way round.
                        let (tail_a, tail_b) = key[16..].split_at_mut(8);
                        tail_a.swap_with_slice(tail_b);
                    }
                    let cipher = if self.rsn.group == CIPHER_TKIP { CIPHER_TKIP } else { CIPHER_CCMP };
                    actions.push(Action::GroupKey { index: body[0] & 3, cipher, key, sequence: sequence.to_vec() });
                }
                // IGTK: key id (2), packet number (6), key
                9 if body.len() == 24 && body[8..] != self.management[..] => {
                    self.management = body[8..].to_vec();
                    actions.push(Action::GroupKey {
                        index: body[0],
                        cipher: CIPHER_BIP,
                        key: self.management.clone(),
                        sequence: body[2..8].to_vec(),
                    });
                }
                _ => {}
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn pmk_matches_the_standard() {
        // IEEE 802.11i, annex H.4
        assert_eq!(
            hex(&passphrase_to_pmk("password", "IEEE")),
            "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e"
        );
    }

    /// Plays the access point.
    fn run(akm: Akm) {
        let rsn = Rsn { akm, group: CIPHER_CCMP, protect_management: akm.sha256(), pmkid: None };
        let beacon = rsn.element();
        let (pmk, own, peer) = ([7u8; 32], [2u8, 0, 0, 0, 0, 2], [2u8, 0, 0, 0, 0, 1]);
        let (anonce, snonce) = ([0xa1u8; 32], [0x52u8; 32]);
        let mut station = Handshake::new(rsn.clone(), &pmk, own, peer, &beacon);
        let version = if akm == Akm::Sae { 0 } else if akm.sha256() { 3 } else { 2 };

        let one = build(version | PAIRWISE | ACK, 1, &anonce, &[], &[]);
        let out = station.handle(&one, snonce).unwrap();
        let [Action::Send(two)] = &out[..] else { panic!("{:?}", out) };
        let ptk = derive_ptk(akm, &pmk, &peer, &own, &anonce, &snonce);
        assert!(verify(akm, &ptk[..16], two));
        assert_eq!(&two[DATA..], &beacon[..]);

        let mut data = beacon.clone();
        data.extend([0xdd, 22, 0, 0x0f, 0xac, 1, 1, 0]);
        data.extend([0x33; 16]);
        data.push(0xdd);
        while data.len() % 8 != 0 {
            data.push(0);
        }
        let mut wrapped = vec![0u8; data.len() + 8];
        aes_kw::Kek::<Aes128>::new(GenericArray::from_slice(&ptk[16..32])).wrap(&data, &mut wrapped).unwrap();
        let info = version | PAIRWISE | INSTALL | ACK | MIC | SECURE | ENCRYPTED;
        let three = sign(akm, &ptk[..16], build(info, 2, &anonce, &[], &wrapped));

        // A forged message is ignored.
        let mut forged = three.clone();
        forged[81] ^= 1;
        assert!(station.handle(&forged, snonce).unwrap().is_empty());

        let out = station.handle(&three, snonce).unwrap();
        assert!(matches!(out[0], Action::Send(_)));
        assert_eq!(out[1], Action::PairwiseKey(ptk[32..48].to_vec()));
        assert!(matches!(&out[2], Action::GroupKey { index: 1, key, .. } if key == &vec![0x33; 16]));
        assert_eq!(out[3], Action::Done);

        // Replayed message: nothing. Retransmitted with a new counter: no key reinstall.
        assert!(station.handle(&three, snonce).unwrap().is_empty());
        let again = sign(akm, &ptk[..16], build(info, 3, &anonce, &[], &wrapped));
        let out = station.handle(&again, snonce).unwrap();
        assert!(!out.iter().any(|a| matches!(a, Action::PairwiseKey(_) | Action::GroupKey { .. })), "{:?}", out);

        // A different beacon element means a downgrade attempt.
        let mut other = Handshake::new(rsn.clone(), &pmk, own, peer, &[48, 0]);
        other.handle(&one, snonce).unwrap();
        assert!(other.handle(&three, snonce).is_err());
    }

    #[test]
    fn four_way_sha1() {
        run(Akm::Psk);
    }

    #[test]
    fn four_way_sae() {
        run(Akm::Sae);
    }

    #[test]
    fn four_way_sha256() {
        run(Akm::PskSha256);
    }
}
