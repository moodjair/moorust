//! 802.11 information elements, in particular the RSN (WPA2) element.

use crate::nl80211::{CIPHER_CCMP, CIPHER_TKIP};

/// The whole element (id, length, body).
pub fn whole_element(mut data: &[u8], id: u8) -> Option<&[u8]> {
    while data.len() >= 2 {
        let len = 2 + data[1] as usize;
        if len > data.len() {
            return None;
        }
        if data[0] == id {
            return Some(&data[..len]);
        }
        data = &data[len..];
    }
    None
}

pub fn element(data: &[u8], id: u8) -> Option<&[u8]> {
    whole_element(data, id).map(|e| &e[2..])
}

/// Authentication and key management suites that are supported.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Akm {
    Eap,
    Psk,
    EapSha256,
    PskSha256,
    /// WPA3-Personal.
    Sae,
}

impl Akm {
    pub fn suite(self) -> u32 {
        match self {
            Akm::Eap => 0x000f_ac01,
            Akm::Psk => 0x000f_ac02,
            Akm::EapSha256 => 0x000f_ac05,
            Akm::PskSha256 => 0x000f_ac06,
            Akm::Sae => 0x000f_ac08,
        }
    }

    pub fn sha256(self) -> bool {
        matches!(self, Akm::EapSha256 | Akm::PskSha256 | Akm::Sae)
    }

    pub fn enterprise(self) -> bool {
        matches!(self, Akm::Eap | Akm::EapSha256)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Security {
    Open,
    Personal,
    Enterprise,
    /// WPA3-Personal (and no WPA2 fallback offered).
    Sae,
    /// WEP, old WPA, WPA3-Enterprise and the like.
    Unsupported,
}

impl Security {
    pub fn label(self) -> &'static str {
        match self {
            Security::Open => "open",
            Security::Personal => "WPA2",
            Security::Sae => "WPA3",
            Security::Enterprise => "WPA2 Enterprise",
            Security::Unsupported => "not supported",
        }
    }
}

struct Offered {
    group: u32,
    pairwise: Vec<u32>,
    akms: Vec<u32>,
    capabilities: u16,
}

fn parse(element: &[u8]) -> Option<Offered> {
    let body = element.get(2..)?;
    let suite = |at: usize| body.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    let count = |at: usize| body.get(at..at + 2).map(|b| u16::from_le_bytes(b.try_into().unwrap()) as usize);
    if count(0)? != 1 {
        return None;
    }
    let group = suite(2)?;
    let mut at = 8;
    let pairwise = (0..count(6)?).map(|i| suite(at + 4 * i)).collect::<Option<Vec<_>>>()?;
    at += 4 * pairwise.len();
    let n = count(at)?;
    at += 2;
    let akms = (0..n).map(|i| suite(at + 4 * i)).collect::<Option<Vec<_>>>()?;
    at += 4 * akms.len();
    let capabilities = count(at).unwrap_or(0) as u16;
    Some(Offered { group, pairwise, akms, capabilities })
}

/// What we will use with an access point, chosen from its RSN element.
#[derive(Clone, Debug)]
pub struct Rsn {
    pub akm: Akm,
    pub group: u32,
    pub protect_management: bool,
    /// WPA3: names the key just agreed; goes in the element so the access point finds it.
    pub pmkid: Option<[u8; 16]>,
}

impl Rsn {
    pub fn choose(beacon: &[u8]) -> Option<Rsn> {
        let o = parse(beacon)?;
        if !o.pairwise.contains(&CIPHER_CCMP) || !matches!(o.group, CIPHER_CCMP | CIPHER_TKIP) {
            return None;
        }
        // Management frame protection when the access point can do it (bit 7).
        let mut protect_management = o.capabilities & 0x80 != 0;
        let mut order = vec![Akm::Eap, Akm::Psk, Akm::EapSha256, Akm::PskSha256];
        if protect_management {
            order.rotate_left(2);
        }
        // WPA3 only when nothing older is offered, so a mixed network keeps working with its
        // WPA2 password.
        order.push(Akm::Sae);
        let akm = order.into_iter().find(|a| o.akms.contains(&a.suite()))?;
        if akm == Akm::Sae {
            protect_management = true;
        }
        Some(Rsn { akm, group: o.group, protect_management, pmkid: None })
    }

    /// Our own element, sent when associating and repeated in the handshake.
    pub fn element(&self) -> Vec<u8> {
        let mut body = vec![1, 0];
        body.extend(self.group.to_be_bytes());
        body.extend([1, 0]);
        body.extend(CIPHER_CCMP.to_be_bytes());
        body.extend([1, 0]);
        body.extend(self.akm.suite().to_be_bytes());
        // Bit 7 can do management protection, bit 6 insists on it (WPA3 does).
        let capabilities: u16 = match (self.akm, self.protect_management) {
            (Akm::Sae, _) => 0xc0,
            (_, true) => 0x80,
            _ => 0,
        };
        body.extend(capabilities.to_le_bytes());
        if let Some(id) = &self.pmkid {
            body.extend([1, 0]);
            body.extend(id);
        }
        let mut out = vec![48, body.len() as u8];
        out.extend(body);
        out
    }
}

pub fn security(rsn_element: &[u8], privacy: bool) -> Security {
    if rsn_element.is_empty() {
        return if privacy { Security::Unsupported } else { Security::Open };
    }
    match Rsn::choose(rsn_element) {
        Some(r) if r.akm.enterprise() => Security::Enterprise,
        Some(r) if r.akm == Akm::Sae => Security::Sae,
        Some(_) => Security::Personal,
        None => Security::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rsn(akm: u8, caps: u8) -> Vec<u8> {
        vec![48, 20, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, akm, caps, 0]
    }

    #[test]
    fn choosing_security() {
        assert_eq!(security(&rsn(2, 0), true), Security::Personal);
        assert_eq!(security(&rsn(1, 0), true), Security::Enterprise);
        assert_eq!(security(&rsn(8, 0xc0), true), Security::Sae);
        // A network offering WPA2 and WPA3 (AKMs 2 and 8, either order) is used as WPA2.
        let mut mixed = vec![48, 24, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 2, 0, 0, 0x0f, 0xac, 2, 0, 0x0f, 0xac, 8, 0xc0, 0];
        assert_eq!(security(&mixed, true), Security::Personal);
        mixed[19] = 8;
        mixed[23] = 2;
        assert_eq!(security(&mixed, true), Security::Personal);
        let sae = Rsn::choose(&rsn(8, 0xc0)).unwrap();
        assert!(sae.protect_management && sae.akm == Akm::Sae);
        let with_id = Rsn { pmkid: Some([7; 16]), ..sae };
        let e = with_id.element();
        assert_eq!(e[1] as usize, e.len() - 2);
        assert_eq!(&e[e.len() - 18..e.len() - 16], &[1, 0]);
        assert_eq!(security(&[], false), Security::Open);
        assert_eq!(security(&[], true), Security::Unsupported);
        let chosen = Rsn::choose(&rsn(2, 0)).unwrap();
        assert_eq!(chosen.element(), rsn(2, 0));
        assert!(Rsn::choose(&rsn(6, 0xc0)).unwrap().protect_management);
    }
}
