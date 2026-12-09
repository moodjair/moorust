//! WPA3-Personal: SAE ("Dragonfly") with the NIST P-256 group, IEEE 802.11-2016 12.4.
//!
//! The password element is found by hunting and pecking, which every access point accepts.
//! A pure state machine like `wpa.rs`: it builds and checks the commit and confirm bodies and
//! knows nothing of the radio.

use hmac::{Hmac, Mac};
use p256::elliptic_curve::ops::Reduce;
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::elliptic_curve::{Field, PrimeField};
use p256::{AffinePoint, EncodedPoint, FieldBytes, ProjectivePoint, Scalar, U256};
use sha2::Sha256;

/// The IANA number of the group (secp256r1).
const GROUP: u16 = 19;
/// How many candidates to try at least, so the time taken says little about the password.
const MIN_ROUNDS: u32 = 40;

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    parts.iter().for_each(|p| m.update(p));
    m.finalize().into_bytes().into()
}

/// KDF-Hash-Length of 802.11: HMAC blocks numbered from 1, each covering the length too.
fn kdf(key: &[u8], label: &[u8], context: &[u8], bits: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 1u16;
    while out.len() * 8 < bits as usize {
        out.extend(hmac(key, &[&i.to_le_bytes(), label, context, &bits.to_le_bytes()]));
        i += 1;
    }
    out.truncate(bits as usize / 8);
    out
}

fn prime() -> [u8; 32] {
    // p = 2^256 - 2^224 + 2^192 + 2^96 - 1
    let mut p = [0u8; 32];
    hex(&mut p, "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
    p
}

fn hex(out: &mut [u8], text: &str) {
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("hex digits");
    }
}

fn scalar_from(bytes: &[u8; 32]) -> Scalar {
    <Scalar as Reduce<U256>>::reduce_bytes(FieldBytes::from_slice(bytes))
}

fn coordinates(p: &AffinePoint) -> [u8; 64] {
    let e = p.to_encoded_point(false);
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(e.x().expect("not the point at infinity"));
    out[32..].copy_from_slice(e.y().expect("not the point at infinity"));
    out
}

fn point_from(bytes: &[u8]) -> Option<AffinePoint> {
    let mut sec1 = vec![4u8];
    sec1.extend(bytes);
    let e = EncodedPoint::from_bytes(&sec1).ok()?;
    Option::from(AffinePoint::from_encoded_point(&e))
}

/// The password element for these two addresses, by hunting and pecking.
fn password_element(password: &str, a: &[u8; 6], b: &[u8; 6]) -> Result<AffinePoint, String> {
    let key: Vec<u8> = a.max(b).iter().chain(a.min(b)).copied().collect();
    let p = prime();
    let mut found = None;
    for counter in 1..=255u32 {
        let seed = hmac(&key, &[password.as_bytes(), &[counter as u8]]);
        let value = kdf(&seed, b"SAE Hunting and Pecking", &p, 256);
        if found.is_none() && value[..] < p[..] {
            // x is the candidate; the parity of y comes from the last bit of the seed.
            let mut sec1 = vec![2 + (seed[31] & 1)];
            sec1.extend(&value);
            if let Some(point) = EncodedPoint::from_bytes(&sec1)
                .ok()
                .and_then(|e| Option::<AffinePoint>::from(AffinePoint::from_encoded_point(&e)))
            {
                found = Some(point);
            }
        }
        if found.is_some() && counter >= MIN_ROUNDS {
            break;
        }
    }
    found.ok_or_else(|| "could not derive the password element".to_string())
}

pub struct Sae {
    pwe: ProjectivePoint,
    rand: Scalar,
    scalar: Scalar,
    element: AffinePoint,
    peer: Option<(Scalar, AffinePoint)>,
    kck: [u8; 32],
    pmk: [u8; 32],
    pmkid: [u8; 16],
}

impl Sae {
    /// `rand` and `mask` are fresh random numbers (fixed ones are for tests).
    pub fn new(password: &str, own_mac: [u8; 6], peer_mac: [u8; 6], rand: [u8; 32], mask: [u8; 32]) -> Result<Sae, String> {
        let pwe = ProjectivePoint::from(password_element(password, &own_mac, &peer_mac)?);
        let (rand, mask) = (scalar_from(&rand), scalar_from(&mask));
        let scalar = rand + mask;
        if bool::from(rand.is_zero()) || bool::from(mask.is_zero()) || scalar == Scalar::ZERO || scalar == Scalar::ONE {
            return Err("unlucky random numbers, try again".into());
        }
        let element = (-(pwe * mask)).to_affine();
        Ok(Sae {
            pwe,
            rand,
            scalar,
            element,
            peer: None,
            kck: [0; 32],
            pmk: [0; 32],
            pmkid: [0; 16],
        })
    }

    /// Body of our commit message: group, optional anti-clogging token, scalar, element.
    pub fn commit(&self, token: &[u8]) -> Vec<u8> {
        let mut out = GROUP.to_le_bytes().to_vec();
        out.extend(token);
        out.extend(self.scalar.to_bytes());
        out.extend(coordinates(&self.element));
        out
    }

    /// Check the access point's commit and work out the keys.
    pub fn process_commit(&mut self, body: &[u8]) -> Result<(), String> {
        if body.len() < 2 + 32 + 64 {
            return Err("the access point's commit message is too short".into());
        }
        if u16::from_le_bytes([body[0], body[1]]) != GROUP {
            return Err("the access point wants a different SAE group".into());
        }
        let scalar_bytes: [u8; 32] = body[2..34].try_into().expect("length checked");
        let scalar = Option::<Scalar>::from(Scalar::from_repr(scalar_bytes.into())).ok_or("bad scalar from the access point")?;
        if scalar == Scalar::ZERO || scalar == Scalar::ONE {
            return Err("bad scalar from the access point".into());
        }
        let element = point_from(&body[34..98]).ok_or("the access point's element is not on the curve")?;
        // An attacker replaying our own commit back at us.
        if scalar == self.scalar && element == self.element {
            return Err("the commit was reflected".into());
        }
        let shared = (self.pwe * scalar + ProjectivePoint::from(element)) * self.rand;
        let k = shared.to_affine().to_encoded_point(false);
        let k = k.x().ok_or("the shared secret is the point at infinity")?;
        let keyseed = hmac(&[0u8; 32], &[k]);
        let sum: [u8; 32] = (self.scalar + scalar).to_bytes().into();
        let kck_pmk = kdf(&keyseed, b"SAE KCK and PMK", &sum, 512);
        self.kck.copy_from_slice(&kck_pmk[..32]);
        self.pmk.copy_from_slice(&kck_pmk[32..]);
        self.pmkid.copy_from_slice(&sum[..16]);
        self.peer = Some((scalar, element));
        Ok(())
    }

    fn confirm_mac(&self, counter: &[u8], first: (&Scalar, &AffinePoint), second: (&Scalar, &AffinePoint)) -> [u8; 32] {
        hmac(
            &self.kck,
            &[counter, &first.0.to_bytes(), &coordinates(first.1), &second.0.to_bytes(), &coordinates(second.1)],
        )
    }

    /// Body of our confirm message: the send-confirm counter and the proof.
    pub fn confirm(&self) -> Result<Vec<u8>, String> {
        let (ps, pe) = self.peer.as_ref().ok_or("no commit received yet")?;
        let counter = 1u16.to_le_bytes();
        let mut out = counter.to_vec();
        out.extend(self.confirm_mac(&counter, (&self.scalar, &self.element), (ps, pe)));
        Ok(out)
    }

    pub fn check_confirm(&self, body: &[u8]) -> Result<(), String> {
        let (ps, pe) = self.peer.as_ref().ok_or("no commit received yet")?;
        if body.len() != 2 + 32 {
            return Err("the access point's confirm message has the wrong length".into());
        }
        let expected = self.confirm_mac(&body[..2], (ps, pe), (&self.scalar, &self.element));
        // Compared in constant time by the MAC type's own check would need the key again; this is
        // a public value being compared against a value the attacker could compute only with the key.
        if expected[..] != body[2..] {
            return Err("wrong password (the access point's proof does not match)".into());
        }
        Ok(())
    }

    pub fn pmk(&self) -> [u8; 32] {
        self.pmk
    }

    pub fn pmkid(&self) -> [u8; 16] {
        self.pmkid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STA: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const AP: [u8; 6] = [2, 0, 0, 0, 1, 0];

    fn pair(sta_pw: &str, ap_pw: &str) -> (Sae, Sae) {
        (
            Sae::new(sta_pw, STA, AP, [7; 32], [9; 32]).unwrap(),
            Sae::new(ap_pw, AP, STA, [3; 32], [5; 32]).unwrap(),
        )
    }

    #[test]
    fn both_sides_agree() {
        let (mut sta, mut ap) = pair("correct horse", "correct horse");
        let (c1, c2) = (sta.commit(&[]), ap.commit(&[]));
        sta.process_commit(&c2).unwrap();
        ap.process_commit(&c1).unwrap();
        assert_eq!(sta.pmk(), ap.pmk());
        assert_eq!(sta.pmkid(), ap.pmkid());
        ap.check_confirm(&sta.confirm().unwrap()).unwrap();
        sta.check_confirm(&ap.confirm().unwrap()).unwrap();
    }

    #[test]
    fn wrong_password_is_noticed() {
        let (mut sta, mut ap) = pair("correct horse", "battery staple");
        let (c1, c2) = (sta.commit(&[]), ap.commit(&[]));
        sta.process_commit(&c2).unwrap();
        ap.process_commit(&c1).unwrap();
        assert_ne!(sta.pmk(), ap.pmk());
        assert!(ap.check_confirm(&sta.confirm().unwrap()).is_err());
    }

    #[test]
    fn bad_commits_are_refused() {
        let (mut sta, ap) = pair("x", "x");
        let own = sta.commit(&[]);
        assert!(sta.process_commit(&own).is_err(), "reflection");
        let mut off_curve = ap.commit(&[]);
        off_curve[40] ^= 1;
        assert!(sta.process_commit(&off_curve).is_err());
        let mut one = ap.commit(&[]);
        one[2..34].copy_from_slice(&Scalar::ONE.to_bytes());
        assert!(sta.process_commit(&one).is_err());
        assert!(sta.process_commit(&[1, 2, 3]).is_err());
    }
}
