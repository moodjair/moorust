//! HTTP/1.1 over TCP or TLS, with redirects. Certificates are checked against the bundled
//! Mozilla roots unless the caller asks not to (when the file is verified some other way,
//! such as a pinned SHA-256).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

#[derive(Clone, Debug, PartialEq)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_url(text: &str) -> Result<Url, String> {
    let (https, rest) = if let Some(r) = text.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = text.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("not an http(s) address: {}", text));
    };
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
        None => (rest, "/".to_string()),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default = if https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => {
            (h.trim_matches(['[', ']']).to_string(), p.parse().map_err(|_| format!("bad port in {}", text))?)
        }
        _ => (authority.trim_matches(['[', ']']).to_string(), default),
    };
    if host.is_empty() {
        return Err(format!("no host in {}", text));
    }
    // Both go into the request line and headers as they are.
    if host.bytes().chain(path.bytes()).any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("spaces or control characters in the address {:?} (write a space as %20)", text));
    }
    Ok(Url { https, host, port, path })
}

/// The address a redirect points to, which may be relative.
fn resolve(base: &Url, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let scheme = if base.https { "https" } else { "http" };
    let authority = format!("{}:{}", base.host, base.port);
    if location.starts_with('/') {
        format!("{}://{}{}", scheme, authority, location)
    } else {
        let dir = base.path.rsplit_once('/').map_or("", |x| x.0);
        format!("{}://{}{}/{}", scheme, authority, dir, location)
    }
}

#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config(verify: bool, tls12_only: bool) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls_rustcrypto::provider());
    let versions: &[&'static rustls::SupportedProtocolVersion] =
        if tls12_only { &[&rustls::version::TLS12] } else { rustls::ALL_VERSIONS };
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|e| e.to_string())?;
    let config = if verify {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| e.to_string())?;
        builder.with_webpki_verifier(verifier).with_no_client_auth()
    } else {
        builder.dangerous().with_custom_certificate_verifier(Arc::new(AcceptAny(provider))).with_no_client_auth()
    };
    Ok(Arc::new(config))
}

/// A TCP connection whose reads and writes share one end time, besides the limit on each
/// wait: a server that sends a byte now and then must not hold the client for ever.
struct Timed {
    tcp: TcpStream,
    read_wait: Duration,
    write_wait: Duration,
    until: Option<Instant>,
}

const TOO_LONG: &str = "timed out: the exchange took too long";

/// How long is left before `until`; an error once it has passed.
fn left(until: Option<Instant>, wait: Duration) -> io::Result<Duration> {
    let Some(until) = until else { return Ok(wait) };
    match until.checked_duration_since(Instant::now()) {
        Some(left) if !left.is_zero() => Ok(left.min(wait)),
        _ => Err(io::Error::new(io::ErrorKind::TimedOut, TOO_LONG)),
    }
}

impl Timed {
    fn explain(&self, e: io::Error) -> io::Error {
        let waited = matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut);
        if waited && self.until.is_some_and(|u| Instant::now() >= u) {
            io::Error::new(io::ErrorKind::TimedOut, TOO_LONG)
        } else {
            e
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.tcp.set_read_timeout(Some(left(self.until, self.read_wait)?))?;
        self.tcp.read(buf).map_err(|e| self.explain(e))
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(left(self.until, self.write_wait)?))?;
        self.tcp.write(&buf[..buf.len().min(65536)]).map_err(|e| self.explain(e))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

enum Stream {
    Plain(Timed),
    Tls(Box<StreamOwned<ClientConnection, Timed>>),
}

impl Stream {
    fn timed(&mut self) -> &mut Timed {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &mut s.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => match s.read(buf) {
                // A server that closes without the TLS goodbye is treated as the end.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                other => other,
            },
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

fn connect(url: &Url, verify: bool, tls12_only: bool, wait: Option<Duration>, until: Option<Instant>) -> Result<Stream, String> {
    let addrs = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {}", url.host, e))?;
    let mut last = format!("cannot connect to {}", url.host);
    for addr in addrs {
        let limit = left(until, wait.unwrap_or(Duration::from_secs(15))).map_err(|e| format!("connect to {}: {}", url.host, e))?;
        match TcpStream::connect_timeout(&addr, limit) {
            Ok(tcp) => {
                let each = wait.unwrap_or(Duration::from_secs(30));
                let tcp = Timed { tcp, read_wait: each, write_wait: each, until };
                if !url.https {
                    return Ok(Stream::Plain(tcp));
                }
                let name = ServerName::try_from(url.host.clone()).map_err(|_| format!("bad host name {}", url.host))?;
                let conn = ClientConnection::new(tls_config(verify, tls12_only)?, name).map_err(|e| e.to_string())?;
                return Ok(Stream::Tls(Box::new(StreamOwned::new(conn, tcp))));
            }
            Err(e) => last = format!("connect to {} ({}): {}", url.host, addr, e),
        }
    }
    Err(last)
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Check the server certificate against the bundled roots (default for callers: true).
    pub verify: bool,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub max_redirects: u32,
    pub user_agent: String,
    /// For connecting and for each wait on the network; None means 15 and 30 seconds.
    pub timeout: Option<Duration>,
    /// For the whole exchange, redirects and the reading of the body included; None means
    /// no limit on the body (downloads take as long as they take).
    pub deadline: Option<Duration>,
}

impl Options {
    pub fn new() -> Options {
        Options { verify: true, method: "GET".into(), max_redirects: 10, user_agent: "moorust".into(), ..Default::default() }
    }
}

enum Framing {
    Length(u64),
    Chunked { left: u64, started: bool, done: bool },
    UntilClose,
    Empty,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub url: Url,
    /// The raw header block, for `curl -i`.
    pub head: String,
    reader: BufReader<Stream>,
    framing: Framing,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn content_length(&self) -> Option<u64> {
        match self.framing {
            Framing::Length(n) => Some(n),
            _ => None,
        }
    }
}

impl Read for Response {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.framing {
            Framing::Empty => Ok(0),
            Framing::UntilClose => self.reader.read(out),
            Framing::Length(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let max = out.len().min((*left).min(usize::MAX as u64) as usize);
                let n = self.reader.read(&mut out[..max])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server closed the connection early"));
                }
                *left -= n as u64;
                Ok(n)
            }
            Framing::Chunked { left, started, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    if *started {
                        read_line_capped(&mut self.reader, MAX_CHUNK_LINE)?;
                    }
                    let line = read_line_capped(&mut self.reader, MAX_CHUNK_LINE)?;
                    let size = u64::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
                    *started = true;
                    if size == 0 {
                        *done = true;
                        return Ok(0);
                    }
                    *left = size;
                }
                let max = out.len().min((*left).min(usize::MAX as u64) as usize);
                let n = self.reader.read(&mut out[..max])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server closed the connection early"));
                }
                *left -= n as u64;
                Ok(n)
            }
        }
    }
}

const MAX_HEAD: usize = 65536;
const MAX_CHUNK_LINE: usize = 4096;

/// `read_line` that gives up on a line longer than `max`, instead of growing without end.
fn read_line_capped(reader: &mut impl BufRead, max: usize) -> io::Result<String> {
    let mut line = String::new();
    reader.take(max as u64 + 1).read_line(&mut line)?;
    if line.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a line of the answer is too long"));
    }
    Ok(line)
}

fn read_head(reader: &mut BufReader<Stream>) -> Result<String, String> {
    let mut head = String::new();
    loop {
        let line = read_line_capped(reader, MAX_HEAD).map_err(|e| format!("reading the answer: {}", e))?;
        if line.is_empty() {
            return Err("the server closed the connection without answering".into());
        }
        if head.len() + line.len() > MAX_HEAD {
            return Err("the answer header is too long".into());
        }
        let blank = line.trim_end_matches(['\r', '\n']).is_empty();
        head.push_str(&line);
        if blank {
            return Ok(head);
        }
    }
}

/// The least time the whole answer header may take once the request is sent, when each
/// wait is short; four waits otherwise.
const MIN_HEAD_WAIT: Duration = Duration::from_secs(60);

fn one_request(url: &Url, o: &Options, tls12_only: bool, until: Option<Instant>) -> Result<Response, String> {
    let mut stream = connect(url, o.verify, tls12_only, o.timeout, until)?;
    let host = if (url.https && url.port == 443) || (!url.https && url.port == 80) {
        url.host.clone()
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let mut req = format!("{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nAccept: */*\r\nConnection: close\r\n", o.method, url.path, host, o.user_agent);
    for (k, v) in &o.headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    if !o.body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", o.body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("sending the request: {}", e))?;
    stream.write_all(&o.body).map_err(|e| format!("sending the request: {}", e))?;
    stream.flush().map_err(|e| e.to_string())?;
    // The header is small, so it has an end time even when the body has none.
    let head_wait = o.timeout.unwrap_or(Duration::from_secs(30)).saturating_mul(4).max(MIN_HEAD_WAIT);
    let head_until = Instant::now().checked_add(head_wait);
    stream.timed().until = match (until, head_until) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut reader = BufReader::with_capacity(65536, stream);
    let head = read_head(&mut reader)?;
    reader.get_mut().timed().until = until;
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| format!("unexpected answer: {}", status_line))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let find = |name: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    let framing = if o.method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status) {
        Framing::Empty
    } else if find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        Framing::Chunked { left: 0, started: false, done: false }
    } else if let Some(n) = find("content-length").and_then(|v| v.parse().ok()) {
        Framing::Length(n)
    } else {
        Framing::UntilClose
    };
    Ok(Response { status, headers, url: url.clone(), head, reader, framing })
}

/// Send the request and follow redirects. HTTPS tries TLS 1.3 first, then 1.2.
pub fn request(url: &str, o: &Options) -> Result<Response, String> {
    let mut url = parse_url(url)?;
    let until = o.deadline.and_then(|d| Instant::now().checked_add(d));
    for _ in 0..=o.max_redirects {
        let response = match one_request(&url, o, false, until) {
            Ok(r) => r,
            Err(first) if url.https && !first.contains("certificate") => one_request(&url, o, true, until).map_err(|_| first)?,
            Err(e) => return Err(e),
        };
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(location) = response.header("location") {
                url = parse_url(&resolve(&url, location))?;
                continue;
            }
        }
        return Ok(response);
    }
    Err("too many redirects".into())
}

pub fn get(url: &str) -> Result<Response, String> {
    request(url, &Options::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = parse_url("https://github.com/a/b?x=1").unwrap();
        assert_eq!((u.https, u.host.as_str(), u.port, u.path.as_str()), (true, "github.com", 443, "/a/b?x=1".replacen("/a/b?x=1", "/a/b?x=1", 1).as_str()));
        let u = parse_url("http://10.0.2.2:8000").unwrap();
        assert_eq!((u.port, u.path.as_str()), (8000, "/"));
        let u = parse_url("http://host?q=1").unwrap();
        assert_eq!(u.path, "/?q=1");
        assert!(parse_url("ftp://x").is_err());
    }

    #[test]
    fn redirects() {
        let base = parse_url("https://a.example/dir/file.tgz").unwrap();
        assert_eq!(resolve(&base, "https://b.example/x"), "https://b.example/x");
        assert_eq!(resolve(&base, "/abs"), "https://a.example:443/abs");
        assert_eq!(resolve(&base, "next"), "https://a.example:443/dir/next");
    }

    #[test]
    fn spaces_and_control_characters_are_refused() {
        for bad in [
            "http://h/a b",
            "http://h/ HTTP/1.1\r\nHost: x",
            "http://h/a\nb",
            "http://h/\t",
            "http://h/\0",
            "http://h/\u{7f}",
            "http://h\r\nX: y/",
            "http://h h/",
            "http://h?a b",
        ] {
            assert!(parse_url(bad).is_err(), "{:?}", bad);
        }
        let base = parse_url("http://h/").unwrap();
        assert!(parse_url(&resolve(&base, "/x\ry")).is_err());
        assert_eq!(parse_url("http://h/a%20b/\u{e9}").unwrap().path, "/a%20b/\u{e9}");
    }

    /// A server on loopback that sends `answer` to the one request it gets.
    fn serve(answer: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(&answer);
            // Hold on until the client goes, so that nothing is lost to a reset.
            while s.read(&mut buf).is_ok_and(|n| n > 0) {}
        });
        url
    }

    /// A server that sends `start`, then one byte every 20 ms for a few seconds.
    fn trickle(start: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.read(&mut [0u8; 4096]);
            let _ = s.write_all(start.as_bytes());
            for _ in 0..250 {
                std::thread::sleep(Duration::from_millis(20));
                if s.write_all(b"a").is_err() {
                    break;
                }
            }
        });
        url
    }

    #[test]
    fn a_trickling_answer_meets_the_deadline() {
        let mut o = Options::new();
        o.timeout = Some(Duration::from_secs(2));
        o.deadline = Some(Duration::from_millis(400));
        let started = Instant::now();
        let error = request(&trickle("HTTP/1.1 200 OK\r\nX: "), &o).err().unwrap();
        assert!(error.contains("too long"), "{}", error);
        let mut response = request(&trickle("HTTP/1.1 200 OK\r\n\r\n"), &o).unwrap();
        let error = response.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{}", error);
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    }

    #[test]
    fn endless_lines_are_refused() {
        let long = "a".repeat(MAX_HEAD + 10);
        let error = get(&serve(format!("HTTP/1.1 200 OK\r\nX: {}", long).into_bytes())).err().unwrap();
        assert!(error.contains("too long"), "{}", error);

        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let ext = "a".repeat(MAX_CHUNK_LINE + 10);
        for body in [format!("1;{}", ext), format!("1\r\nx{}", ext)] {
            let mut response = get(&serve(format!("{}{}", chunked, body).into_bytes())).unwrap();
            let error = response.read_to_end(&mut Vec::new()).unwrap_err();
            assert!(error.to_string().contains("too long"), "{}", error);
        }

        let mut response = get(&serve(format!("{}3;x=y\r\nabc\r\n0\r\n\r\n", chunked).into_bytes())).unwrap();
        let mut body = String::new();
        response.read_to_string(&mut body).unwrap();
        assert_eq!(body, "abc");
    }
}
