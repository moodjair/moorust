//! A small, strict HTTP/1.1 request parser and response writer.
//!
//! Strict on purpose: anything odd is refused, because odd requests are how request
//! smuggling and cache poisoning start. Every connection serves one request and is closed
//! (no keep-alive, no pipelining), so what follows a request on the wire is never parsed.
//!
//! Limits: a head of 16 KB with 32 headers, lines of 8 KB, a body of 1 MB, and a time limit
//! for the whole request so that a slow client cannot hold a connection open.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub const LINE_MAX: usize = 8 * 1024;
pub const HEAD_MAX: usize = 16 * 1024;
pub const HEADERS_MAX: usize = 32;
pub const BODY_MAX: usize = 1 << 20;
pub const TARGET_MAX: usize = 2048;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Method {
    Get,
    Head,
    Post,
}

#[derive(Debug)]
pub struct Request {
    pub method: Method,
    /// The path, still percent-encoded, without the query.
    pub path: String,
    pub query: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    /// Answer with this status and reason, then close.
    Refuse(u16, &'static str),
    /// The client went away or was too slow: close without an answer.
    Gone,
}

fn refuse<T>(status: u16, why: &'static str) -> Result<T, Error> {
    Err(Error::Refuse(status, why))
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The value of a cookie sent by the browser.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.header("cookie")?.split(';').find_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            (k == name).then_some(v)
        })
    }
}

/// Reads one request. `limit` bounds the total time, whatever the client does with its bytes.
pub fn read_request(from: &mut impl Read, limit: Duration) -> Result<Request, Error> {
    let start = Instant::now();
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        // A lone line feed ends nothing here: a proxy might think it does.
        if buf.len() > HEAD_MAX {
            return refuse(431, "request head too large");
        }
        let n = read_some(from, &mut chunk, start, limit)?;
        buf.extend_from_slice(&chunk[..n]);
    };
    if end + 4 > HEAD_MAX {
        return refuse(431, "request head too large");
    }
    let rest = buf.split_off(end + 4);
    buf.truncate(end);
    let mut request = parse_head(&buf)?;

    let length = body_length(&request)?;
    if length > BODY_MAX {
        return refuse(413, "body too large");
    }
    let mut body = rest;
    // Whatever came after the body is not ours to read: we close the connection.
    body.truncate(length);
    while body.len() < length {
        let want = (length - body.len()).min(chunk.len());
        let n = read_some(from, &mut chunk[..want], start, limit)?;
        body.extend_from_slice(&chunk[..n]);
    }
    request.body = body;
    Ok(request)
}

fn read_some(from: &mut impl Read, into: &mut [u8], start: Instant, limit: Duration) -> Result<usize, Error> {
    loop {
        if start.elapsed() > limit {
            return Err(Error::Gone);
        }
        match from.read(into) {
            Ok(0) => return Err(Error::Gone),
            Ok(n) => {
                if start.elapsed() > limit {
                    return Err(Error::Gone);
                }
                return Ok(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Error::Gone),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

fn parse_head(head: &[u8]) -> Result<Request, Error> {
    // Bytes that never belong in a head: NUL and control characters except tab.
    if head.iter().any(|&b| b == 0 || (b < 0x20 && b != b'\t' && b != b'\r' && b != b'\n') || b == 0x7f) {
        return refuse(400, "control character in the request");
    }
    let text = std::str::from_utf8(head).map_err(|_| Error::Refuse(400, "request is not text"))?;
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let line_ok = |l: &str| -> Result<(), Error> {
        if l.len() > LINE_MAX {
            return refuse(431, "line too long");
        }
        // CR and LF only as the pair that ends a line.
        if l.contains(['\r', '\n']) {
            return refuse(400, "stray line break");
        }
        Ok(())
    };
    line_ok(first)?;
    if first.len() > TARGET_MAX + 32 {
        return refuse(414, "request line too long");
    }

    // METHOD SP target SP HTTP/1.x, with single spaces.
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return refuse(400, "bad request line");
    };
    let method = match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" => Method::Post,
        m if !m.is_empty() && m.bytes().all(token_char) => return refuse(405, "method not allowed"),
        _ => return refuse(400, "bad method"),
    };
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return refuse(505, "HTTP version not supported"),
    };
    if target.len() > TARGET_MAX {
        return refuse(414, "target too long");
    }
    // Only the origin form: /path?query. No absolute URLs, no `*`, no fragments, no spaces.
    if !target.starts_with('/') || target.starts_with("//") || target.contains('#') || target.contains('\\') {
        return refuse(400, "bad target");
    }
    if !target.bytes().all(|b| (0x21..0x7f).contains(&b)) {
        return refuse(400, "bad target");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines {
        line_ok(l)?;
        if l.is_empty() {
            return refuse(400, "empty header line");
        }
        if l.starts_with([' ', '\t']) {
            return refuse(400, "folded header");
        }
        if headers.len() >= HEADERS_MAX {
            return refuse(431, "too many headers");
        }
        let Some((name, value)) = l.split_once(':') else {
            return refuse(400, "bad header");
        };
        // No space before the colon: some servers read `Content-Length :` as the header.
        if name.is_empty() || !name.bytes().all(token_char) {
            return refuse(400, "bad header name");
        }
        headers.push((name.to_ascii_lowercase(), value.trim_matches([' ', '\t']).to_string()));
    }

    let one = |name: &str| -> Result<Option<&str>, Error> {
        let mut found = headers.iter().filter(|(k, _)| k == name);
        let first = found.next().map(|(_, v)| v.as_str());
        if found.next().is_some() {
            return refuse(400, "a header was repeated");
        }
        Ok(first)
    };
    // Headers that must not repeat or the sides of a proxy could read them differently.
    for name in ["host", "content-length", "content-type", "cookie", "origin", "transfer-encoding", "expect", "connection"] {
        one(name)?;
    }
    if http11 && one("host")?.is_none() {
        return refuse(400, "no Host header");
    }
    Ok(Request { method, path: path.to_string(), query: query.to_string(), headers, body: Vec::new() })
}

fn body_length(r: &Request) -> Result<usize, Error> {
    // Chunked bodies (and every other transfer coding) are not accepted at all: a browser
    // sends forms with a length, and the chunked decoder is the classic smuggling bug.
    if r.header("transfer-encoding").is_some() {
        return refuse(501, "transfer encodings are not supported");
    }
    if r.header("expect").is_some() {
        return refuse(417, "Expect is not supported");
    }
    match r.header("content-length") {
        None if r.method == Method::Post => refuse(411, "POST needs Content-Length"),
        None => Ok(0),
        Some(v) => {
            if v.is_empty() || v.len() > 10 || !v.bytes().all(|b| b.is_ascii_digit()) {
                return refuse(400, "bad Content-Length");
            }
            let n: usize = v.parse().map_err(|_| Error::Refuse(400, "bad Content-Length"))?;
            if r.method != Method::Post && n != 0 {
                return refuse(400, "a body on a request that has none");
            }
            Ok(n)
        }
    }
}

/// Percent-decoding for paths and form values. `plus` turns `+` into a space (forms).
pub fn percent_decode(s: &str, plus: bool) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok().filter(|_| hex.bytes().all(|c| c.is_ascii_hexdigit()))?);
                i += 3;
            }
            b'+' if plus => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().filter(|t| !t.contains('\0'))
}

/// `a=b&c=d` into pairs. None if anything is badly encoded.
pub fn parse_form(s: &[u8]) -> Option<Vec<(String, String)>> {
    let s = std::str::from_utf8(s).ok()?;
    let mut out = Vec::new();
    for pair in s.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((percent_decode(k, true)?, percent_decode(v, true)?));
        if out.len() > 64 {
            return None;
        }
    }
    Some(out)
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    }
}

impl Response {
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Response {
        Response { status, headers: vec![("Content-Type".into(), content_type.into())], body: body.into() }
    }

    pub fn html(status: u16, body: String) -> Response {
        Response::new(status, "text/html; charset=utf-8", body)
    }

    pub fn text(status: u16, body: &str) -> Response {
        Response::new(status, "text/plain; charset=utf-8", body)
    }

    pub fn redirect(to: &str) -> Response {
        let mut r = Response::new(303, "text/plain; charset=utf-8", "");
        r.headers.push(("Location".into(), to.into()));
        r
    }

    pub fn with(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// The bytes to send. Every answer carries the security headers.
    pub fn to_bytes(&self, head_only: bool) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status)).into_bytes();
        let mut add = |k: &str, v: &str| out.extend_from_slice(format!("{}: {}\r\n", k, v).as_bytes());
        for (k, v) in &self.headers {
            // A header value is never allowed to carry a line break into the answer.
            if !v.contains(['\r', '\n']) {
                add(k, v);
            }
        }
        add("Content-Length", &self.body.len().to_string());
        add("Connection", "close");
        add("Content-Security-Policy", "default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'");
        add("X-Frame-Options", "DENY");
        add("X-Content-Type-Options", "nosniff");
        add("Referrer-Policy", "no-referrer");
        add("Cross-Origin-Opener-Policy", "same-origin");
        add("Cross-Origin-Resource-Policy", "same-origin");
        add("Permissions-Policy", "camera=(), microphone=(), geolocation=()");
        if !self.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
            add("Cache-Control", "no-store");
        }
        out.extend_from_slice(b"\r\n");
        if !head_only {
            out.extend_from_slice(&self.body);
        }
        out
    }

    pub fn write_to(&self, to: &mut impl Write, head_only: bool) -> io::Result<()> {
        to.write_all(&self.to_bytes(head_only))?;
        to.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &[u8]) -> Result<Request, Error> {
        read_request(&mut &raw[..], Duration::from_secs(5))
    }

    fn code(raw: &[u8]) -> u16 {
        match parse(raw) {
            Err(Error::Refuse(c, _)) => c,
            Err(Error::Gone) => 0,
            Ok(r) => panic!("accepted: {:?}", r),
        }
    }

    const GOOD: &[u8] = b"GET /status?x=1 HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nCookie: a=b; mw_sid=zz\r\n\r\n";

    #[test]
    fn a_plain_request() {
        let r = parse(GOOD).unwrap();
        assert_eq!((r.method, r.path.as_str(), r.query.as_str()), (Method::Get, "/status", "x=1"));
        assert_eq!(r.cookie("mw_sid"), Some("zz"));
        assert_eq!(r.cookie("a"), Some("b"));
    }

    #[test]
    fn a_form_post() {
        let r = parse(b"POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\nuser=a&b=c%20d").unwrap();
        assert_eq!(r.body, b"user=a&b=c%");
        let r = parse(b"POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nab=cd").unwrap();
        assert_eq!(parse_form(&r.body).unwrap(), vec![("ab".to_string(), "cd".to_string())]);
    }

    #[test]
    fn oversize_pieces() {
        let long = "a".repeat(LINE_MAX + 1);
        assert_eq!(code(format!("GET /{} HTTP/1.1\r\nHost: x\r\n\r\n", long).as_bytes()), 431);
        let mid = "a".repeat(TARGET_MAX);
        assert_eq!(code(format!("GET /{} HTTP/1.1\r\nHost: x\r\n\r\n", mid).as_bytes()), 414);
        assert_eq!(code(format!("GET / HTTP/1.1\r\nHost: x\r\nX: {}\r\n\r\n", long).as_bytes()), 431);
        let many: String = (0..HEADERS_MAX + 1).map(|i| format!("X{}: 1\r\n", i)).collect();
        assert_eq!(code(format!("GET / HTTP/1.1\r\nHost: x\r\n{}\r\n", many).as_bytes()), 431);
        // A head that never ends: refused once it is too big, not read forever.
        let endless = format!("GET / HTTP/1.1\r\nHost: x\r\nX: {}", "a".repeat(HEAD_MAX * 2));
        assert_eq!(code(endless.as_bytes()), 431);
        let big = format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", BODY_MAX + 1);
        assert_eq!(code(big.as_bytes()), 413);
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999999999999999\r\n\r\n"), 400);
    }

    #[test]
    fn content_length_abuse() {
        let post = |h: &str| format!("POST / HTTP/1.1\r\nHost: x\r\n{}\r\n\r\nabcdef", h);
        // Twice, even with the same value; one value that is a list; signs; spaces; hex.
        assert_eq!(code(post("Content-Length: 3\r\nContent-Length: 3").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: 3\r\nContent-Length: 6").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: 3, 6").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: +3").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: -3").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: 0x3").as_bytes()), 400);
        assert_eq!(code(post("Content-Length: 3 3").as_bytes()), 400);
        assert_eq!(code(post("Content-Length:").as_bytes()), 400);
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\n\r\n"), 411);
        // Same name in another case is the same header.
        assert_eq!(code(post("Content-Length: 3\r\ncontent-length: 3").as_bytes()), 400);
        // A space before the colon.
        assert_eq!(code(post("Content-Length : 6").as_bytes()), 400);
        // A body on a GET.
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabc"), 400);
    }

    #[test]
    fn smuggling_shapes() {
        // Both framings at once.
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"), 501);
        // TE in odd spellings and obfuscations.
        for te in ["chunked", "Chunked", " chunked", "chunked, identity", "identity, chunked", "xchunked", "chunked\t", "gzip"] {
            let raw = format!("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: {}\r\n\r\n0\r\n\r\n", te);
            assert_eq!(code(raw.as_bytes()), 501, "{}", te);
        }
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding : chunked\r\n\r\n0\r\n\r\n"), 400);
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n\r\n"), 400);
        // Folded header (obs-fold) used to hide a header from one side.
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nX-A: b\r\n Content-Length: 5\r\n\r\n"), 400);
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nX-A: b\r\n\tTransfer-Encoding: chunked\r\n\r\n"), 400);
        // Bare line feeds as line ends, bare CR, NUL.
        assert_eq!(code(b"GET / HTTP/1.1\nHost: x\n\n"), 0);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\nContent-Length: 5\r\n\r\n"), 400);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\rX: y\r\n\r\n"), 400);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\r\nX: a\0b\r\n\r\n"), 400);
        // Two requests in one: the second is never looked at; the first is only what it says.
        let two = b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\nGET /admin HTTP/1.1\r\nHost: x\r\n\r\n";
        let r = parse(two).unwrap();
        assert!(r.body.is_empty() && r.path == "/");
        // Expect: 100-continue.
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\na"), 417);
        // Host missing or repeated.
        assert_eq!(code(b"GET / HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n"), 400);
        // Request line shapes.
        for line in ["GET  / HTTP/1.1", "GET / HTTP/1.1 ", " GET / HTTP/1.1", "GET /\tHTTP/1.1", "GET / HTTP/1.1 extra", "GET", "GET /", "GET / HTTP/2", "GET / http/1.1", "GET http://evil/ HTTP/1.1", "GET //evil/ HTTP/1.1", "GET * HTTP/1.1", "GET /a#b HTTP/1.1", "GET /a\\b HTTP/1.1", "GET /\u{e9} HTTP/1.1"] {
            let raw = format!("{}\r\nHost: x\r\n\r\n", line);
            assert!(matches!(parse(raw.as_bytes()), Err(Error::Refuse(..))), "{:?}", line);
        }
        assert_eq!(code(b"CONNECT x:1 HTTP/1.1\r\nHost: x\r\n\r\n"), 405);
        assert_eq!(code(b"DELETE / HTTP/1.1\r\nHost: x\r\n\r\n"), 405);
        assert_eq!(code(b"get / HTTP/1.1\r\nHost: x\r\n\r\n"), 405);
        // Header names that are not tokens; a header with no colon; an empty name.
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\r\nX Y: 1\r\n\r\n"), 400);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\r\nnocolon\r\n\r\n"), 400);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x\r\n: v\r\n\r\n"), 400);
    }

    #[test]
    fn truncated_and_empty() {
        assert_eq!(code(b""), 0);
        assert_eq!(code(b"GET / HTTP/1.1\r\nHost: x"), 0);
        // Promised more body than arrives.
        assert_eq!(code(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc"), 0);
    }

    /// A client that sends a byte at a time, slowly.
    struct Slow(Vec<u8>, usize, Duration);
    impl Read for Slow {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(self.2);
            match self.0.get(self.1) {
                Some(&b) => {
                    into[0] = b;
                    self.1 += 1;
                    Ok(1)
                }
                None => Ok(0),
            }
        }
    }

    #[test]
    fn slow_clients_run_out_of_time() {
        let mut slow = Slow(GOOD.to_vec(), 0, Duration::from_millis(15));
        let r = read_request(&mut slow, Duration::from_millis(100));
        assert_eq!(r.unwrap_err(), Error::Gone);
        // The same request, delivered fast enough, is fine.
        let mut quick = Slow(GOOD.to_vec(), 0, Duration::from_millis(0));
        assert!(read_request(&mut quick, Duration::from_secs(5)).is_ok());
        // A read that fails is a client gone.
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::TimedOut))
            }
        }
        assert_eq!(read_request(&mut Broken, Duration::from_secs(1)).unwrap_err(), Error::Gone);
    }

    #[test]
    fn random_garbage_never_panics() {
        // A small deterministic generator: mutated and random heads, all must end in
        // either a request or a refusal, without panic or a runaway allocation.
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..3000 {
            let mut raw = if round % 3 == 0 { Vec::new() } else { GOOD.to_vec() };
            let flips = 1 + next() % 6;
            for _ in 0..flips {
                match next() % 4 {
                    0 if !raw.is_empty() => {
                        let i = (next() as usize) % raw.len();
                        raw[i] = next() as u8;
                    }
                    1 if !raw.is_empty() => {
                        let i = (next() as usize) % raw.len();
                        raw.remove(i);
                    }
                    2 => {
                        let i = (next() as usize) % (raw.len() + 1);
                        raw.insert(i, b"\r\n: %\0 \t"[(next() % 8) as usize]);
                    }
                    _ => raw.extend((0..next() % 64).map(|_| next() as u8)),
                }
            }
            let _ = parse(&raw);
        }
    }

    #[test]
    fn decoding() {
        assert_eq!(percent_decode("a%20b+c", false).unwrap(), "a b+c");
        assert_eq!(percent_decode("a%20b+c", true).unwrap(), "a b c");
        assert!(percent_decode("%zz", true).is_none());
        assert!(percent_decode("%2", true).is_none());
        assert!(percent_decode("%+1", true).is_none());
        assert!(percent_decode("%00", true).is_none());
        assert!(percent_decode("%ff", true).is_none());
        assert!(parse_form(b"a=%zz").is_none());
        assert_eq!(parse_form(b"a=1&b&c=").unwrap().len(), 3);
    }

    #[test]
    fn answers_carry_the_security_headers() {
        let text = String::from_utf8(Response::html(200, "x".into()).with("Set-Cookie", "a=b\r\nX-Evil: 1").to_bytes(false)).unwrap();
        for h in ["Content-Security-Policy: default-src 'self'", "X-Frame-Options: DENY", "Referrer-Policy: no-referrer", "X-Content-Type-Options: nosniff", "Cache-Control: no-store", "Connection: close", "Content-Length: 1"] {
            assert!(text.contains(h), "{}", h);
        }
        // A header value with a line break is dropped, not passed on.
        assert!(!text.contains("X-Evil"));
        assert!(text.ends_with("\r\n\r\nx"));
        assert!(!String::from_utf8(Response::html(200, "x".into()).to_bytes(true)).unwrap().ends_with('x'));
    }
}
