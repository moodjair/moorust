//! Limits on connections that have not logged in: anyone who can reach the port can open
//! them, so there is a cap on all of them together and on each address's share, and a time
//! by which a login has to be done.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Connections still logging in, from everyone together.
pub const MAX_UNAUTHENTICATED: usize = 64;
/// ... and from one address.
pub const MAX_PER_PEER: usize = 8;
/// How long a connection may take to log in.
pub const LOGIN_GRACE: Duration = Duration::from_secs(60);

/// Who counts as one peer: an IPv4 address, or an IPv6 /64 (one machine has all of it).
pub fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (!0u128 << 64))),
        v4 => v4,
    }
}

pub struct Limits {
    total: usize,
    per_peer: usize,
    open: Mutex<HashMap<IpAddr, usize>>,
}

/// One unauthenticated connection's place, free again when dropped.
pub struct Permit {
    limits: Arc<Limits>,
    peer: IpAddr,
}

impl Limits {
    pub fn new(total: usize, per_peer: usize) -> Arc<Limits> {
        Arc::new(Limits { total, per_peer, open: Mutex::default() })
    }

    pub fn take(self: &Arc<Self>, ip: IpAddr) -> Option<Permit> {
        let peer = peer_key(ip);
        let mut open = self.open.lock().unwrap();
        if open.values().sum::<usize>() >= self.total || open.get(&peer).is_some_and(|&n| n >= self.per_peer) {
            return None;
        }
        *open.entry(peer).or_insert(0) += 1;
        Some(Permit { limits: self.clone(), peer })
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut open = self.limits.open.lock().unwrap();
        if let Some(n) = open.get_mut(&self.peer) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.peer);
            }
        }
    }
}

/// What a connection's handler holds until the login: dropped without `logged_in`, it
/// only frees the place.
pub struct Preauth {
    _permit: Permit,
    done: oneshot::Sender<()>,
}

impl Preauth {
    pub fn logged_in(self) {
        let _ = self.done.send(());
    }
}

/// Accept connections for ever. Errors from accept() (a connection reset in the queue,
/// out of descriptors or memory) pass; they must not end the server.
pub async fn serve<H>(
    listener: TcpListener,
    config: Arc<russh::server::Config>,
    limits: Arc<Limits>,
    grace: Duration,
    mut new_handler: impl FnMut(std::net::SocketAddr, Preauth) -> H,
    log: impl Fn(String),
) where
    H: russh::server::Handler + Send + 'static,
{
    // Refusals and errors are logged at most this often, so a flood cannot fill the log.
    const QUIET: Duration = Duration::from_secs(10);
    let mut logged: Option<Instant> = None;
    let mut report = |text: String| {
        if logged.is_none_or(|at| at.elapsed() >= QUIET) {
            logged = Some(Instant::now());
            log(text);
        }
    };
    loop {
        let (socket, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                report(format!("[sshd] accept: {}", e));
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Some(permit) = limits.take(addr.ip()) else {
            report(format!("refused {}: too many connections logging in", addr));
            continue;
        };
        // A second descriptor of the socket, to cut it off when the time is up.
        let Ok(cut) = socket.as_fd().try_clone_to_owned().map(std::net::TcpStream::from) else {
            continue;
        };
        let (done, logged_in) = oneshot::channel();
        let handler = new_handler(addr, Preauth { _permit: permit, done });
        let config = config.clone();
        tokio::spawn(async move {
            if config.nodelay {
                let _ = socket.set_nodelay(true);
            }
            let session = async {
                if let Ok(session) = russh::server::run_stream(config, socket, handler).await {
                    let _ = session.await;
                }
            };
            let watch = async move {
                if tokio::time::timeout(grace, logged_in).await.is_err() {
                    let _ = cut.shutdown(std::net::Shutdown::Both);
                }
            };
            tokio::join!(session, watch);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    #[test]
    fn caps_per_peer_and_in_total() {
        let limits = Limits::new(3, 2);
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let first = limits.take(a).unwrap();
        let _second = limits.take(a).unwrap();
        assert!(limits.take(a).is_none());
        // The same address in its IPv6 clothes is the same peer.
        assert!(limits.take("::ffff:10.0.0.1".parse().unwrap()).is_none());
        let _other = limits.take("10.0.0.2".parse().unwrap()).unwrap();
        assert!(limits.take("10.0.0.3".parse().unwrap()).is_none());
        drop(first);
        assert!(limits.take(a).is_some());
        assert_eq!(peer_key("fd00::1:2:3:4".parse().unwrap()), peer_key("fd00::9".parse().unwrap()));
    }

    struct Nobody(#[allow(dead_code)] Preauth);
    impl russh::server::Handler for Nobody {
        type Error = russh::Error;
    }

    /// Read until the server closes; false if it is still open after `wait`.
    async fn closed_within(s: &mut TcpStream, wait: Duration) -> bool {
        let mut sink = Vec::new();
        tokio::time::timeout(wait, s.read_to_end(&mut sink)).await.is_ok()
    }

    #[tokio::test]
    async fn silent_connections_are_limited_and_timed_out() {
        let key = russh::keys::ssh_key::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let config = Arc::new(russh::server::Config { keys: vec![key], ..Default::default() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let grace = Duration::from_secs(1);
        let server = tokio::spawn(serve(listener, config, Limits::new(8, 2), grace, |_, p| Nobody(p), |_| {}));
        let mut one = TcpStream::connect(addr).await.unwrap();
        // This one sends its version line, so it is past russh's first wait.
        let mut two = TcpStream::connect(addr).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut two, b"SSH-2.0-test\r\n").await.unwrap();
        let mut three = TcpStream::connect(addr).await.unwrap();
        assert!(closed_within(&mut three, Duration::from_millis(500)).await, "over the limit");
        assert!(closed_within(&mut one, Duration::from_secs(5)).await, "grace");
        assert!(closed_within(&mut two, Duration::from_secs(5)).await, "grace");
        // The places are free again.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut four = TcpStream::connect(addr).await.unwrap();
        assert!(!closed_within(&mut four, Duration::from_millis(300)).await);
        server.abort();
    }
}
