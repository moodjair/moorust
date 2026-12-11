//! Talking IPP to a printer: each request is an HTTP POST of `application/ipp` to the
//! printer's address (port 631 unless it says otherwise), and the answer comes back the
//! same way. `ipps://` is the same over TLS.

use std::io::Read;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::ipp::{self, Attribute, Message, Value};

static REQUEST_ID: AtomicU32 = AtomicU32::new(1);

/// The most a printer may answer: far more than attributes and job lists need.
const MAX_ANSWER: u64 = 4 << 20;

fn next_id() -> u32 {
    REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// The pieces of an `ipp://` or `ipps://` address.
#[derive(Clone, Debug, PartialEq)]
pub struct Address {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_uri(uri: &str) -> Result<Address, String> {
    // The address goes into printers.conf (one per line) and into the HTTP request line.
    if uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("not a printer address: {:?} (it holds spaces or control characters)", uri));
    }
    let (secure, rest) = if let Some(r) = uri.strip_prefix("ipps://") {
        (true, r)
    } else if let Some(r) = uri.strip_prefix("ipp://") {
        (false, r)
    } else if let Some(r) = uri.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = uri.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("not a printer address: {} (expected ipp://HOST[:PORT]/PATH)", uri));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/ipp/print".to_string()),
    };
    if authority.contains('@') {
        return Err("user names and passwords in printer addresses are not supported".into());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h.trim_matches(['[', ']']).to_string(), p.parse().map_err(|_| format!("bad port in {}", uri))?),
        _ => (authority.trim_matches(['[', ']']).to_string(), 631),
    };
    if host.is_empty() {
        return Err(format!("no host in {}", uri));
    }
    Ok(Address { secure, host, port, path })
}

/// A printer address from what someone typed: a full address, or a host name or IP.
pub fn normalize(text: &str) -> Result<String, String> {
    let text = text.trim();
    let uri = if text.contains("://") { text.to_string() } else { format!("ipp://{}/ipp/print", text) };
    let a = parse_uri(&uri)?;
    let host = if a.host.contains(':') { format!("[{}]", a.host) } else { a.host.clone() };
    Ok(format!("{}://{}:{}{}", if a.secure { "ipps" } else { "ipp" }, host, a.port, a.path))
}

/// The HTTP address to send to. Names ending in `.local` are looked up with multicast DNS,
/// since the ordinary resolver does not know them.
fn http_url(a: &Address) -> Result<String, String> {
    let mut host = a.host.clone();
    if host.to_ascii_lowercase().ends_with(".local") {
        host = super::mdns::resolve(&host, Duration::from_secs(2)).ok_or_else(|| format!("cannot find {} on the local network (is the printer on?)", a.host))?.to_string();
    } else if host.contains(':') {
        host = format!("[{}]", host);
    }
    Ok(format!("{}://{}:{}{}", if a.secure { "https" } else { "http" }, host, a.port, a.path))
}

/// The slowest upload still waited for: a printer takes pages as fast as it prints them.
const SLOWEST: u64 = 32 << 10;

/// The longest a whole exchange may take, for a request of `bytes`.
fn limit(timeout: Duration, bytes: usize) -> Duration {
    timeout.saturating_mul(2).saturating_add(Duration::from_secs(bytes as u64 / SLOWEST))
}

/// Printers' strings end up on terminals: no control characters in any of them.
fn clean_attributes(attributes: &mut [Attribute]) {
    fn value(v: &mut Value) {
        match v {
            Value::Text(_, s) => *s = super::clean(s),
            Value::Collection(members) => clean_attributes(members),
            _ => {}
        }
    }
    for a in attributes {
        a.name = super::clean(&a.name);
        a.values.iter_mut().for_each(value);
    }
}

/// Send one request and read the answer, with plain words for what went wrong.
pub fn call(uri: &str, request: &Message, timeout: Duration) -> Result<Message, String> {
    // The errors may quote what the printer sent.
    let mut answer = exchange(uri, request, timeout).map_err(|e| super::clean(&e))?;
    answer.groups.iter_mut().for_each(|g| clean_attributes(&mut g.attributes));
    Ok(answer)
}

fn exchange(uri: &str, request: &Message, timeout: Duration) -> Result<Message, String> {
    let address = parse_uri(uri)?;
    let url = http_url(&address)?;
    let mut options = moorust_fetch::Options::new();
    options.method = "POST".into();
    options.headers.push(("Content-Type".into(), "application/ipp".into()));
    options.body = request.encode();
    options.max_redirects = 0;
    options.timeout = Some(timeout);
    options.deadline = Some(limit(timeout, options.body.len()));
    options.user_agent = "MooRust print".into();
    let mut response = moorust_fetch::request(&url, &options).map_err(|e| {
        let place = format!("{}:{}", address.host, address.port);
        if e.contains("certificate") || e.contains("Certificate") {
            format!("the printer at {} has a certificate that cannot be checked (self-signed?); use ipp://{}{} instead ({})", place, place, address.path, e)
        } else if e.contains("resolve") {
            format!("cannot find the printer {}: {}", address.host, e)
        } else {
            format!("the printer at {} is offline or unreachable: {}", place, e)
        }
    })?;
    match response.status {
        200 => {}
        401 => return Err("the printer asks for a user name and password (HTTP 401); printing with a password is not supported yet".into()),
        403 => return Err("the printer refused the request (HTTP 403)".into()),
        404 => return Err(format!("no printer at {} (HTTP 404): check the path, usually /ipp/print", uri)),
        426 => return Err(format!("the printer insists on an encrypted connection (HTTP 426): use ipps://{}:{}{}", address.host, address.port, address.path)),
        s => return Err(format!("the printer answered HTTP {}", s)),
    }
    let mut body = Vec::new();
    (&mut response).take(MAX_ANSWER + 1).read_to_end(&mut body).map_err(|e| format!("reading the printer's answer: {}", e))?;
    if body.len() as u64 > MAX_ANSWER {
        return Err("the printer's answer is too large".into());
    }
    Message::decode(&body)
}

/// `call` that tries IPP/1.1 when a printer does not speak 2.0, and checks the status.
pub fn ask(uri: &str, mut request: Message, timeout: Duration) -> Result<Message, String> {
    let mut answer = call(uri, &request, timeout)?;
    if answer.code == 0x0503 && request.version == (2, 0) {
        request.version = (1, 1);
        request.request_id = next_id();
        answer = call(uri, &request, timeout)?;
    }
    if !ipp::status_ok(answer.code) {
        let detail = answer.text("status-message").map(|m| format!(": {}", m)).unwrap_or_default();
        return Err(format!("{}{}", ipp::status_text(answer.code), detail));
    }
    Ok(answer)
}

/// What a printer says about itself (Get-Printer-Attributes).
#[derive(Clone, Debug)]
pub struct Info(pub Message);

pub const WANTED: [&str; 28] = [
    "printer-name",
    "printer-info",
    "printer-location",
    "printer-make-and-model",
    "printer-state",
    "printer-state-reasons",
    "printer-state-message",
    "printer-is-accepting-jobs",
    "queued-job-count",
    "document-format-supported",
    "media-supported",
    "media-default",
    "media-ready",
    "sides-supported",
    "sides-default",
    "print-color-mode-supported",
    "print-color-mode-default",
    "color-supported",
    "copies-supported",
    "page-ranges-supported",
    "pwg-raster-document-resolution-supported",
    "pwg-raster-document-type-supported",
    "pwg-raster-document-sheet-back",
    "urf-supported",
    "marker-names",
    "marker-levels",
    "operations-supported",
    "uri-authentication-supported",
];

pub fn printer_info(uri: &str, user: &str) -> Result<Info, String> {
    let mut m = Message::request(ipp::GET_PRINTER_ATTRIBUTES, next_id(), uri, user);
    m.add(ipp::OPERATION, Attribute::many("requested-attributes", WANTED.iter().map(|w| Value::keyword(w)).collect()));
    ask(uri, m, Duration::from_secs(10)).map(Info)
}

impl Info {
    pub fn list(&self, name: &str) -> Vec<String> {
        self.0.texts(name)
    }
    pub fn has(&self, name: &str, value: &str) -> bool {
        self.list(name).iter().any(|v| v.eq_ignore_ascii_case(value))
    }
    pub fn formats(&self) -> Vec<String> {
        self.list("document-format-supported")
    }
    pub fn accepts(&self, mime: &str) -> bool {
        self.has("document-format-supported", mime)
    }
    pub fn model(&self) -> String {
        self.0.text("printer-make-and-model").or(self.0.text("printer-info")).unwrap_or("").to_string()
    }
    pub fn state(&self) -> &'static str {
        ipp::printer_state(self.0.int("printer-state").unwrap_or(0))
    }
    pub fn accepting(&self) -> bool {
        !matches!(self.0.get("printer-is-accepting-jobs").and_then(|a| a.values.first()), Some(Value::Boolean(false)))
    }
    pub fn reasons(&self) -> Vec<String> {
        self.list("printer-state-reasons").into_iter().filter(|r| r != "none").collect()
    }
    pub fn color(&self) -> bool {
        matches!(self.0.get("color-supported").and_then(|a| a.values.first()), Some(Value::Boolean(true))) || self.has("print-color-mode-supported", "color")
    }
    pub fn duplex(&self) -> bool {
        self.has("sides-supported", "two-sided-long-edge")
    }
    pub fn page_ranges(&self) -> bool {
        matches!(self.0.get("page-ranges-supported").and_then(|a| a.values.first()), Some(Value::Boolean(true)))
    }
    /// The most copies the printer makes of a document by itself.
    pub fn max_copies(&self) -> i32 {
        match self.0.get("copies-supported").and_then(|a| a.values.first()) {
            Some(Value::Range(_, most)) => *most,
            Some(Value::Integer(n)) => *n,
            _ => 1,
        }
    }
    pub fn media_default(&self) -> Option<String> {
        self.0.text("media-default").map(String::from)
    }
    /// Supply levels as "Black toner 40%".
    pub fn supplies(&self) -> Vec<String> {
        let names = self.list("marker-names");
        let levels: Vec<i32> = self.0.get("marker-levels").map(|a| a.values.iter().filter_map(Value::as_int).collect()).unwrap_or_default();
        names.iter().zip(levels).map(|(n, l)| if l < 0 { format!("{} (level unknown)", n) } else { format!("{} {}%", n, l) }).collect()
    }
}

/// A state reason as people say it ("media-empty-error" -> "out of paper").
pub fn reason_text(reason: &str) -> String {
    let base = reason.trim_end_matches("-error").trim_end_matches("-warning").trim_end_matches("-report");
    let words = match base {
        "media-empty" => "out of paper",
        "media-needed" => "load paper",
        "media-jam" => "paper jam",
        "media-low" => "paper low",
        "toner-low" => "toner low",
        "toner-empty" => "toner empty",
        "marker-supply-low" => "ink or toner low",
        "marker-supply-empty" => "ink or toner empty",
        "marker-waste-almost-full" => "waste container almost full",
        "marker-waste-full" => "waste container full",
        "door-open" | "cover-open" => "a door or cover is open",
        "input-tray-missing" => "a paper tray is missing",
        "output-area-full" => "the output tray is full",
        "offline" => "offline",
        "paused" => "paused",
        "shutdown" => "shutting down",
        "connecting-to-device" => "connecting",
        "moving-to-paused" => "pausing",
        "spool-area-full" => "its memory is full",
        "other" => "a problem (see the printer's panel)",
        _ => base,
    };
    if reason.ends_with("-error") && !words.contains("problem") {
        format!("{} (error)", words)
    } else {
        words.to_string()
    }
}

/// Job template choices sent with a job.
#[derive(Clone, Debug, Default)]
pub struct JobOptions {
    pub copies: Option<i32>,
    pub sides: Option<String>,
    pub color_mode: Option<String>,
    pub media: Option<String>,
    pub page_ranges: Vec<(i32, i32)>,
}

/// Print-Job: the document goes after the attributes. Returns the job id.
pub fn print_job(uri: &str, user: &str, title: &str, format: &str, data: &[u8], o: &JobOptions) -> Result<i32, String> {
    let make = |with_options: bool| {
        let mut m = Message::request(ipp::PRINT_JOB, next_id(), uri, user);
        m.add(ipp::OPERATION, Attribute::new("job-name", Value::name(title)));
        m.add(ipp::OPERATION, Attribute::new("document-format", Value::mime(format)));
        if with_options {
            if let Some(n) = o.copies {
                m.add(ipp::JOB, Attribute::new("copies", Value::Integer(n)));
            }
            if let Some(s) = &o.sides {
                m.add(ipp::JOB, Attribute::new("sides", Value::keyword(s)));
            }
            if let Some(c) = &o.color_mode {
                m.add(ipp::JOB, Attribute::new("print-color-mode", Value::keyword(c)));
            }
            if let Some(media) = &o.media {
                m.add(ipp::JOB, Attribute::new("media", Value::keyword(media)));
            }
            if !o.page_ranges.is_empty() {
                m.add(ipp::JOB, Attribute::many("page-ranges", o.page_ranges.iter().map(|&(a, b)| Value::Range(a, b)).collect()));
            }
        }
        m.data = data.to_vec();
        m
    };
    // A busy printer is tried again a few times before giving up.
    let mut tries = 0;
    loop {
        tries += 1;
        match ask(uri, make(true), Duration::from_secs(120)) {
            Ok(answer) => return answer.int("job-id").ok_or_else(|| "the printer took the job but gave no job number".to_string()),
            Err(e) if e.contains("server-error-busy") && tries < 4 => std::thread::sleep(Duration::from_secs(3)),
            Err(e) if e.contains("attributes-or-values-not-supported") && tries == 1 => {
                // Some printers refuse a whole job over one option: once more without them.
                return ask(uri, make(false), Duration::from_secs(120))
                    .and_then(|a| a.int("job-id").ok_or_else(|| "the printer took the job but gave no job number".to_string()))
                    .map_err(|_| e);
            }
            Err(e) => return Err(e),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: i32,
    pub name: String,
    pub user: String,
    pub state: String,
    pub reasons: Vec<String>,
}

pub fn get_jobs(uri: &str, user: &str, completed: bool) -> Result<Vec<Job>, String> {
    let mut m = Message::request(ipp::GET_JOBS, next_id(), uri, user);
    m.add(ipp::OPERATION, Attribute::new("which-jobs", Value::keyword(if completed { "completed" } else { "not-completed" })));
    let wanted = ["job-id", "job-name", "job-originating-user-name", "job-state", "job-state-reasons"];
    m.add(ipp::OPERATION, Attribute::many("requested-attributes", wanted.iter().map(|w| Value::keyword(w)).collect()));
    let answer = ask(uri, m, Duration::from_secs(10))?;
    Ok(answer
        .groups
        .iter()
        .filter(|g| g.tag == ipp::JOB)
        .map(|g| {
            let one = Message { version: answer.version, code: 0, request_id: 0, groups: vec![g.clone()], data: Vec::new() };
            Job {
                id: one.int("job-id").unwrap_or(0),
                name: one.text("job-name").unwrap_or("").into(),
                user: one.text("job-originating-user-name").unwrap_or("").into(),
                state: ipp::job_state(one.int("job-state").unwrap_or(0)).into(),
                reasons: one.texts("job-state-reasons").into_iter().filter(|r| r != "none").collect(),
            }
        })
        .collect())
}

pub fn cancel_job(uri: &str, user: &str, id: i32) -> Result<(), String> {
    let mut m = Message::request(ipp::CANCEL_JOB, next_id(), uri, user);
    m.add(ipp::OPERATION, Attribute::new("job-id", Value::Integer(id)));
    ask(uri, m, Duration::from_secs(10)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(normalize("192.168.1.20").unwrap(), "ipp://192.168.1.20:631/ipp/print");
        assert_eq!(normalize("ipp://printer.local/ipp/print").unwrap(), "ipp://printer.local:631/ipp/print");
        assert_eq!(normalize("ipps://p:443/ipp/print/2").unwrap(), "ipps://p:443/ipp/print/2");
        assert_eq!(normalize("ipp://[fe80::1]:631/x").unwrap(), "ipp://[fe80::1]:631/x");
        assert!(normalize("ftp://x").is_err());
        assert!(normalize("ipp://u:p@x/").is_err());
        let a = parse_uri("ipp://10.0.0.2:8631/ipp/print").unwrap();
        assert_eq!(http_url(&a).unwrap(), "http://10.0.0.2:8631/ipp/print");
    }

    #[test]
    fn reasons_in_words() {
        assert_eq!(reason_text("media-empty-error"), "out of paper (error)");
        assert_eq!(reason_text("toner-low-warning"), "toner low");
        assert_eq!(reason_text("something-new-report"), "something-new");
    }

    #[test]
    fn addresses_with_spaces_or_control_characters_are_refused() {
        for bad in ["ipp://p/x\nprinter evil ipp://q/", "ipp://p/a b", "ipp://p/x\r\n", "ipp://p q/x", "ipp://p/\0", "ipp://p/\u{7f}", "ipp://p/\u{85}"] {
            assert!(parse_uri(bad).is_err(), "{:?}", bad);
        }
        assert!(normalize("ipp://p/x\ny").is_err());
        assert_eq!(normalize(" 10.0.0.1\n").unwrap(), "ipp://10.0.0.1:631/ipp/print");
    }

    /// A server on loopback that answers one request with `answer`, then `tail` slowly.
    fn answering(answer: Vec<u8>, tail: usize) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("ipp://127.0.0.1:{}/ipp/print", listener.local_addr().unwrap().port());
        let thread = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(&answer);
            for _ in 0..tail {
                std::thread::sleep(Duration::from_millis(100));
                if s.write_all(&[0]).is_err() {
                    break;
                }
            }
            let _ = s.shutdown(std::net::Shutdown::Write);
            while s.read(&mut buf).is_ok_and(|n| n > 0) {}
        });
        (uri, thread)
    }

    #[test]
    fn a_slow_answer_meets_the_deadline() {
        let (uri, thread) = answering(b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), 60);
        let request = Message::request(ipp::GET_JOBS, 1, &uri, "t");
        let error = call(&uri, &request, Duration::from_millis(500)).unwrap_err();
        assert!(error.contains("too long"), "{}", error);
        thread.join().unwrap();
        assert_eq!(limit(Duration::from_secs(10), 100), Duration::from_secs(20));
        assert_eq!(limit(Duration::from_secs(120), 32 << 20), Duration::from_secs(240 + 1024));
    }

    #[test]
    fn printer_strings_lose_their_control_characters() {
        let mut m = Message { version: (2, 0), code: 0, request_id: 1, groups: Vec::new(), data: Vec::new() };
        let inner = Value::Collection(vec![Attribute::new("a\u{7}", Value::keyword("b\u{1b}[2J"))]);
        m.add(ipp::PRINTER, Attribute::new("printer-make-and-model", Value::text("Evil\u{1b}]0;x\u{7}\r\n")));
        m.add(ipp::PRINTER, Attribute::new("media-col-default", inner));
        let mut answer = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        answer.extend(m.encode());
        let (uri, thread) = answering(answer, 0);
        let got = call(&uri, &Message::request(ipp::GET_JOBS, 1, &uri, "t"), Duration::from_secs(5)).unwrap();
        thread.join().unwrap();
        assert_eq!(got.text("printer-make-and-model"), Some("Evil]0;x"));
        let Some(Value::Collection(c)) = got.get("media-col-default").and_then(|a| a.values.first()) else { panic!() };
        assert_eq!((c[0].name.as_str(), c[0].values[0].as_str()), ("a", Some("b[2J")));
        let (uri, thread) = answering(b"HTTP/1.1 \x1b[2J\r\n\r\n".to_vec(), 0);
        let error = call(&uri, &Message::request(ipp::GET_JOBS, 1, &uri, "t"), Duration::from_secs(5)).unwrap_err();
        thread.join().unwrap();
        assert!(!error.contains('\u{1b}'), "{:?}", error);
    }

    #[test]
    fn an_endless_answer_is_cut_off() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let block = [0u8; 65536];
            for _ in 0..(MAX_ANSWER / 65536 + 16) {
                if s.write_all(&block).is_err() {
                    break;
                }
            }
            // Hold on until the client goes: closing with its request unread would reset.
            while s.read(&mut buf).is_ok_and(|n| n > 0) {}
        });
        let request = Message::request(ipp::GET_JOBS, 1, "ipp://127.0.0.1/ipp/print", "t");
        let error = call(&format!("ipp://127.0.0.1:{}/ipp/print", port), &request, Duration::from_secs(5)).unwrap_err();
        assert!(error.contains("too large"), "{}", error);
        thread.join().unwrap();
    }
}
