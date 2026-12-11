//! Connecting to one network and keeping the connection's keys up to date.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::config::{Login, Profile};
use crate::eap::{self, Seen, Step};
use crate::ie::{Rsn, Security};
use crate::nl80211::{Event, Network, Wireless};
use crate::sae::Sae;
use crate::wpa::{Action, Handshake};

const ETH_P_PAE: u16 = 0x888e;
const LOGIN_TIME: Duration = Duration::from_secs(40);

/// A raw socket for 802.1X frames on one interface.
struct Eapol {
    fd: OwnedFd,
    index: u32,
}

impl Eapol {
    fn address(index: u32, peer: &[u8; 6]) -> libc::sockaddr_ll {
        // SAFETY: an all-zero sockaddr_ll is valid.
        let mut a: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        a.sll_family = libc::AF_PACKET as u16;
        a.sll_protocol = ETH_P_PAE.to_be();
        a.sll_ifindex = index as i32;
        a.sll_halen = 6;
        a.sll_addr[..6].copy_from_slice(peer);
        a
    }

    fn open(index: u32) -> io::Result<Eapol> {
        // SAFETY: a new descriptor that OwnedFd then owns; bind gets a valid address.
        unsafe {
            let raw = libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, ETH_P_PAE.to_be() as i32);
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(raw);
            let a = Self::address(index, &[0; 6]);
            let length = std::mem::size_of_val(&a) as libc::socklen_t;
            if libc::bind(raw, (&a as *const libc::sockaddr_ll).cast(), length) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Eapol { fd, index })
        }
    }

    fn send(&self, peer: &[u8; 6], frame: &[u8]) -> Result<(), String> {
        let a = Self::address(self.index, peer);
        let length = std::mem::size_of_val(&a) as libc::socklen_t;
        // SAFETY: buffer and address are valid for their lengths.
        let n = unsafe {
            libc::sendto(self.fd.as_raw_fd(), frame.as_ptr().cast(), frame.len(), 0, (&a as *const libc::sockaddr_ll).cast(), length)
        };
        if n < 0 {
            return Err(format!("sending to the access point: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    /// A waiting frame from `peer`, if any.
    fn receive(&self, peer: &[u8; 6]) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: an all-zero sockaddr_ll is valid.
        let mut from: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of_val(&from) as libc::socklen_t;
        loop {
            // SAFETY: buffer and address are valid for their lengths.
            let n = unsafe {
                libc::recvfrom(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT, (&mut from as *mut libc::sockaddr_ll).cast(), &mut length)
            };
            if n < 0 {
                return None;
            }
            if from.sll_addr[..6] == peer[..] && n >= 4 {
                buf.truncate(n as usize);
                return Some(buf);
            }
        }
    }
}

fn wait_for_input(fds: [i32; 2], wait: Duration) {
    let mut polls = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    // SAFETY: two valid pollfd entries.
    unsafe { libc::poll(polls.as_mut_ptr(), 2, wait.as_millis() as libc::c_int) };
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    /// The login server's certificate, if one was received.
    pub seen: Seen,
}

fn failure(message: impl Into<String>) -> Failure {
    Failure { message: message.into(), seen: Seen::default() }
}

/// Where a WPA3 login stands.
struct SaeLogin {
    sae: Sae,
    got_commit: bool,
}

fn sae_refusal(status: u16) -> String {
    match status {
        77 => "the access point wants a WPA3 group that is not supported".into(),
        123 => "the access point wants a WPA3 password identifier, which is not supported".into(),
        126 | 127 => "the access point only accepts WPA3 with hash-to-element, which is not supported yet (set it to WPA2/WPA3 mixed mode)".into(),
        _ => format!("the access point refused the WPA3 login (status {})", status),
    }
}

/// An established connection.
pub struct Link {
    pub bssid: [u8; 6],
    network: Network,
    sae: Option<SaeLogin>,
    eapol: Eapol,
    rsn: Option<Rsn>,
    beacon_rsn: Vec<u8>,
    session: Option<eap::Session>,
    handshake: Option<Handshake>,
    associated: bool,
    /// When the association finished, and whether the access point has started the login
    /// by itself (the usual case) or has to be asked.
    associated_at: Option<Instant>,
    login_started: bool,
    authorized: bool,
    /// The handshake got far enough that a disconnect points at the password.
    answered: bool,
}

impl Link {
    fn frame(&mut self, wifi: &mut Wireless, frame: &[u8]) -> Result<(), String> {
        let length = u16::from_be_bytes([frame[2], frame[3]]) as usize;
        let body = &frame[4..(4 + length).min(frame.len())];
        match frame[1] {
            // An EAP packet.
            0 => {
                let Some(session) = self.session.as_mut() else {
                    return Ok(());
                };
                match session.handle(body)? {
                    Step::Reply(eap) => {
                        let mut out = vec![2, 0];
                        out.extend((eap.len() as u16).to_be_bytes());
                        out.extend(eap);
                        self.eapol.send(&self.bssid, &out)?;
                    }
                    Step::Success(pmk) => {
                        let rsn = self.rsn.clone().ok_or("no security settings")?;
                        self.handshake = Some(Handshake::new(rsn, &pmk, wifi.mac, self.bssid, &self.beacon_rsn));
                    }
                    Step::Nothing => {}
                }
            }
            // A key frame.
            3 => {
                let Some(handshake) = self.handshake.as_mut() else {
                    return Ok(());
                };
                let mut nonce = [0u8; 32];
                crate::random(&mut nonce)?;
                for action in handshake.handle(frame, nonce)? {
                    match action {
                        Action::Send(f) => {
                            self.eapol.send(&self.bssid, &f)?;
                            self.answered = true;
                            // Let it leave before the key that would encrypt it is set.
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Action::PairwiseKey(k) => wifi.pairwise_key(&self.bssid, &k)?,
                        Action::GroupKey { index, cipher, key, sequence } => {
                            wifi.group_key(index, cipher, &key, &sequence)?
                        }
                        Action::Done => {
                            wifi.authorize(&self.bssid)?;
                            self.authorized = true;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// One authentication frame of the WPA3 login (commit, then confirm).
    fn sae_step(&mut self, wifi: &mut Wireless, algorithm: u16, sequence: u16, status: u16, body: &[u8]) -> Result<(), String> {
        let Some(login) = self.sae.as_mut() else {
            return Ok(());
        };
        if algorithm != 3 {
            return Ok(());
        }
        // The access point is busy and wants its token back with the same commit.
        if status == 76 {
            return wifi.authenticate_sae(&self.network, 1, 0, &login.sae.commit(body.get(2..).unwrap_or(&[])));
        }
        if status != 0 {
            return Err(sae_refusal(status));
        }
        match sequence {
            1 if !login.got_commit => {
                login.sae.process_commit(body)?;
                login.got_commit = true;
                let confirm = login.sae.confirm()?;
                wifi.authenticate_sae(&self.network, 2, 0, &confirm)
            }
            2 => {
                if !login.got_commit {
                    return Err("the access point confirmed before committing".into());
                }
                login.sae.check_confirm(body)?;
                let mut rsn = self.rsn.clone().ok_or("no security settings")?;
                rsn.pmkid = Some(login.sae.pmkid());
                self.handshake = Some(Handshake::new(rsn.clone(), &login.sae.pmk(), wifi.mac, self.bssid, &self.beacon_rsn));
                self.sae = None;
                let result = wifi.associate(&self.network, &rsn);
                self.rsn = Some(rsn);
                result
            }
            _ => Ok(()),
        }
    }

    /// Handle whatever has arrived, waiting at most `wait` for something.
    pub fn poll(&mut self, wifi: &mut Wireless, wait: Duration) -> Result<(), String> {
        wait_for_input([self.eapol.fd.as_raw_fd(), wifi.event_fd()], wait);
        let events = wifi.events(Duration::ZERO);
        let mut lost = None;
        for event in events {
            match event {
                Event::Connected(0) => {
                    self.associated = true;
                    self.associated_at = Some(Instant::now());
                }
                Event::Auth { algorithm, sequence, status, body } => {
                    self.sae_step(wifi, algorithm, sequence, status, &body)?;
                }
                Event::TimedOut => return Err("no answer from the access point (weak signal, or wrong password)".into()),
                Event::Connected(status) => {
                    return Err(format!("the access point refused the connection (status {})", status));
                }
                // Remembered, not returned yet: the access point's last frames, read below,
                // usually say why (a wrong user name, for one).
                Event::Disconnected(reason) => lost = Some(reason),
            }
        }
        while let Some(frame) = self.eapol.receive(&self.bssid) {
            self.login_started = true;
            self.frame(wifi, &frame)?;
        }
        // Access points normally begin the 802.1X login themselves; if this one is silent,
        // ask it to. Asking at once would restart a login that is already under way.
        if let (true, false, Some(at)) = (self.session.is_some(), self.login_started, self.associated_at) {
            if at.elapsed() > Duration::from_secs(3) {
                self.login_started = true;
                self.eapol.send(&self.bssid, &[2, 1, 0, 0])?;
            }
        }
        if let Some(reason) = lost {
            let wrong = self.answered && !self.authorized && self.session.is_none();
            return Err(if wrong {
                "wrong password (the access point ended the handshake)".into()
            } else if reason == 23 && self.session.is_some() {
                "wrong user name or password (the access point refused the login)".into()
            } else {
                format!("disconnected by the access point (reason {})", reason)
            });
        }
        Ok(())
    }
}

/// True if the saved login fits what the access point offers. A saved password must
/// never be answered by a weaker network that merely has the same name.
pub fn suits(profile: &Profile, security: Security) -> bool {
    matches!(
        (&profile.login, security),
        (Login::Open, Security::Open)
            | (Login::Personal(_), Security::Personal)
            | (Login::Sae(_), Security::Sae)
            | (Login::Enterprise(_), Security::Enterprise)
    )
}

/// Errors that a fresh scan can cure: ENOENT and EINVAL.
pub(crate) fn stale(error: &str) -> bool {
    error.ends_with("(os error 2)") || error.ends_with("(os error 22)")
}

pub fn connect(wifi: &mut Wireless, network: &Network, profile: &Profile) -> Result<Link, Failure> {
    if !suits(profile, network.security) {
        return Err(failure(format!(
            "'{}' offers {} security, which does not match the saved login",
            network.ssid,
            network.security.label()
        )));
    }
    let rsn = match profile.login {
        Login::Open => None,
        _ => Some(Rsn::choose(&network.rsn_element).ok_or_else(|| failure("unsupported security"))?),
    };
    let mut sae = None;
    let (session, handshake) = match &profile.login {
        Login::Open => (None, None),
        Login::Sae(password) => {
            let (mut rand, mut mask) = ([0u8; 32], [0u8; 32]);
            crate::random(&mut rand).and_then(|()| crate::random(&mut mask)).map_err(failure)?;
            let state = Sae::new(password, wifi.mac, network.bssid, rand, mask).map_err(failure)?;
            sae = Some(SaeLogin { sae: state, got_commit: false });
            (None, None)
        }
        Login::Personal(pmk) => {
            let rsn = rsn.clone().expect("chosen above");
            (None, Some(Handshake::new(rsn, pmk, wifi.mac, network.bssid, &network.rsn_element)))
        }
        Login::Enterprise(c) => (Some(eap::Session::new(c.clone()).map_err(failure)?), None),
    };
    let eapol = Eapol::open(wifi.index).map_err(|e| failure(format!("802.1X socket: {}", e)))?;
    wifi.disconnect();
    std::thread::sleep(Duration::from_millis(200));
    // Forget events about the old connection.
    wifi.events(Duration::ZERO);
    let begin = |wifi: &mut Wireless| match &sae {
        Some(login) => wifi.authenticate_sae(network, 1, 0, &login.sae.commit(&[])),
        None => wifi.connect(network, rsn.as_ref()),
    };
    if let Err(first) = begin(wifi) {
        // The kernel forgets an access point it has not heard from lately (no such
        // entry), or still holds the last attempt (invalid argument): look again.
        if !stale(&first) {
            return Err(failure(first));
        }
        wifi.disconnect();
        wifi.scan(Some(&network.ssid)).map_err(failure)?;
        begin(wifi).map_err(failure)?;
    }
    let mut link = Link {
        bssid: network.bssid,
        network: network.clone(),
        sae,
        eapol,
        rsn,
        beacon_rsn: network.rsn_element.clone(),
        session,
        handshake,
        associated: false,
        associated_at: None,
        login_started: false,
        authorized: false,
        answered: false,
    };
    let end = Instant::now() + LOGIN_TIME;
    while Instant::now() < end {
        if let Err(message) = link.poll(wifi, Duration::from_millis(500)) {
            let seen = link.session.as_ref().and_then(|s| s.seen.lock().ok().map(|s| s.clone()));
            wifi.disconnect();
            return Err(Failure { message, seen: seen.unwrap_or_default() });
        }
        let open = link.rsn.is_none() && link.associated;
        if link.authorized || open {
            return Ok(link);
        }
    }
    wifi.disconnect();
    Err(failure("no answer from the access point (weak signal, or wrong password)"))
}
