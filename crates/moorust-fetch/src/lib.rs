//! HTTP/1.1 over TCP or TLS, with redirects. Certificates are checked against the bundled
//! Mozilla roots unless the caller asks not to (when the file is verified some other way,
//! such as a pinned SHA-256).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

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

enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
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

fn connect(url: &Url, verify: bool, tls12_only: bool, wait: Option<Duration>) -> Result<Stream, String> {
    let addrs = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {}", url.host, e))?;
    let mut last = format!("cannot connect to {}", url.host);
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, wait.unwrap_or(Duration::from_secs(15))) {
            Ok(tcp) => {
                let _ = tcp.set_read_timeout(Some(wait.unwrap_or(Duration::from_secs(30))));
                let _ = tcp.set_write_timeout(Some(wait.unwrap_or(Duration::from_secs(30))));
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
                        let mut crlf = String::new();
                        self.reader.read_line(&mut crlf)?;
                    }
                    let mut line = String::new();
                    self.reader.read_line(&mut line)?;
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

fn read_head(reader: &mut BufReader<Stream>) -> Result<String, String> {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| format!("reading the answer: {}", e))?;
        if n == 0 {
            return Err("the server closed the connection without answering".into());
        }
        if head.len() > 65536 {
            return Err("the answer header is too long".into());
        }
        let blank = line.trim_end_matches(['\r', '\n']).is_empty();
        head.push_str(&line);
        if blank {
            return Ok(head);
        }
    }
}

fn one_request(url: &Url, o: &Options, tls12_only: bool) -> Result<Response, String> {
    let mut stream = connect(url, o.verify, tls12_only, o.timeout)?;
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
    let mut reader = BufReader::with_capacity(65536, stream);
    let head = read_head(&mut reader)?;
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
    for _ in 0..=o.max_redirects {
        let response = match one_request(&url, o, false) {
            Ok(r) => r,
            Err(first) if url.https && !first.contains("certificate") => one_request(&url, o, true).map_err(|_| first)?,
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
}
