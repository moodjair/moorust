//! DNS forwarder: relays LAN queries to the resolver the router itself uses.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::nl::read_resolv_conf;

const MAX_PENDING: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(4);

/// Never forward to ourselves.
fn upstream(own: Ipv4Addr) -> Option<SocketAddr> {
    read_resolv_conf()
        .into_iter()
        .find(|&ip| ip != own && !ip.is_loopback())
        .map(|ip| SocketAddr::from((ip, 53)))
}

fn ask(query: &[u8], server: SocketAddr) -> io::Result<Vec<u8>> {
    // A fresh socket gives every query its own random source port.
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(server)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.send(query)?;
    let mut buf = vec![0u8; 4096];
    loop {
        let n = socket.recv(&mut buf)?;
        if n >= 12 && buf[..2] == query[..2] {
            buf.truncate(n);
            return Ok(buf);
        }
    }
}

/// Run `work` on its own thread unless too many are already waiting.
fn limited(pending: &Arc<AtomicUsize>, work: impl FnOnce() + Send + 'static) {
    if pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING {
        pending.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    let pending = pending.clone();
    thread::spawn(move || {
        work();
        pending.fetch_sub(1, Ordering::SeqCst);
    });
}

fn udp(socket: UdpSocket, own: Ipv4Addr) {
    let pending = Arc::new(AtomicUsize::new(0));
    let mut buf = [0u8; 4096];
    loop {
        let Ok((n, client)) = socket.recv_from(&mut buf) else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let (Some(server), Ok(reply_on)) = (upstream(own), socket.try_clone()) else {
            continue;
        };
        if n < 12 {
            continue;
        }
        let query = buf[..n].to_vec();
        limited(&pending, move || {
            if let Ok(answer) = ask(&query, server) {
                let _ = reply_on.send_to(&answer, client);
            }
        });
    }
}

/// Large answers are retried over TCP, which is simply relayed.
fn relay(client: TcpStream, own: Ipv4Addr) -> io::Result<()> {
    let server = upstream(own).ok_or_else(|| io::Error::other("no upstream resolver"))?;
    let server = TcpStream::connect_timeout(&server, TIMEOUT)?;
    for s in [&client, &server] {
        s.set_read_timeout(Some(TIMEOUT))?;
        s.set_write_timeout(Some(TIMEOUT))?;
    }
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    let upward = thread::spawn(move || io::copy(&mut from_client, &mut to_server));
    let (mut from_server, mut to_client) = (server, client);
    let _ = io::copy(&mut from_server, &mut to_client);
    let _ = upward.join();
    Ok(())
}

fn tcp(listener: TcpListener, own: Ipv4Addr) {
    let pending = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming().flatten() {
        limited(&pending, move || {
            let _ = relay(client, own);
        });
    }
}

/// Start serving on the LAN address only.
pub fn start(address: Ipv4Addr) -> io::Result<()> {
    let at = SocketAddrV4::new(address, 53);
    let datagrams = UdpSocket::bind(at)?;
    let listener = TcpListener::bind(at)?;
    thread::spawn(move || udp(datagrams, address));
    thread::spawn(move || tcp(listener, address));
    Ok(())
}
