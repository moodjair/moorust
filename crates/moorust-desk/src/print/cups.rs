//! A CUPS-compatible print server for the programs that run in their own Debian (Chromium,
//! Google Chrome, OnlyOffice): they print through libcups, which talks IPP over HTTP to a
//! server (`CUPS_SERVER`, here a unix socket made inside their file system). Every printer
//! saved with `print add` shows up there as a queue, and a document sent to it goes through
//! `job::submit` like any other print: PDF as it is, or drawn for printers that take no PDF.
//! One more queue, `Save-as-PDF`, puts the document in the user's Downloads folder, for
//! when there is no printer (or nothing to print on).
//!
//! The operations libcups uses are here (Get-Printer-Attributes, CUPS-Get-Printers,
//! CUPS-Get-Default, Print-Job, Create-Job, Send-Document, Validate-Job, the job queries and
//! Cancel-Job); nothing else: no authentication, no queue management, no PPD files.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::ipp::{self, Attribute, Message, Value};
use super::{client, conf, job};

/// The queue that saves a PDF instead of printing.
pub const PDF_QUEUE: &str = "Save-as-PDF";
/// Where the server's socket is, inside the program's file system.
pub const SOCKET_IN: &str = "/run/cups/cups.sock";
/// The largest document taken (a PDF with pictures can be big).
const MAX_BODY: usize = 256 << 20;

const GET_PRINTER_ATTRIBUTES: u16 = ipp::GET_PRINTER_ATTRIBUTES;
const CREATE_JOB: u16 = 0x0005;
const SEND_DOCUMENT: u16 = 0x0006;
const CLOSE_JOB: u16 = 0x003b;
const CUPS_GET_DEFAULT: u16 = 0x4001;
const CUPS_GET_PRINTERS: u16 = 0x4002;
const CUPS_GET_CLASSES: u16 = 0x4005;

const DOCUMENT_FORMATS: [&str; 5] = ["application/pdf", "application/octet-stream", "image/jpeg", "image/png", "text/plain"];

/// Which jobs there have been and what became of them; what printers said about themselves.
#[derive(Default)]
struct Book {
    next: i32,
    jobs: HashMap<i32, JobRecord>,
    infos: HashMap<String, (Instant, Option<client::Info>)>,
}

struct JobRecord {
    queue: String,
    title: String,
    user: String,
    choices: job::Choices,
    /// IPP job-state: 3 waiting for its document, 8 aborted, 9 completed.
    state: i32,
    reason: String,
}

#[derive(Clone)]
pub struct Server {
    /// Where `Save-as-PDF` puts files.
    downloads: PathBuf,
    book: Arc<Mutex<Book>>,
}

fn kw(name: &str, v: &str) -> Attribute {
    Attribute::new(name, Value::keyword(v))
}

fn kws(name: &str, v: &[&str]) -> Attribute {
    Attribute::many(name, v.iter().map(|k| Value::keyword(k)).collect())
}

fn int(name: &str, v: i32) -> Attribute {
    Attribute::new(name, Value::Integer(v))
}

fn en(name: &str, v: i32) -> Attribute {
    Attribute::new(name, Value::Enum(v))
}

fn yes(name: &str, v: bool) -> Attribute {
    Attribute::new(name, Value::Boolean(v))
}

/// The answer to `request`: status, then the two attributes every answer starts with.
fn answer(request: &Message, status: u16, message: Option<&str>) -> Message {
    let mut ops = vec![
        Attribute::new("attributes-charset", Value::Text(ipp::TAG_CHARSET, "utf-8".into())),
        Attribute::new("attributes-natural-language", Value::Text(ipp::TAG_LANGUAGE, "en".into())),
    ];
    if let Some(m) = message {
        ops.push(Attribute::new("status-message", Value::text(m)));
    }
    let version = if request.version.0 == 1 && request.version.1 == 0 { (1, 1) } else { request.version };
    Message { version, code: status, request_id: request.request_id, groups: vec![ipp::Group { tag: ipp::OPERATION, attributes: ops }], data: Vec::new() }
}

/// The queue a request is for: from `printer-uri` (.../printers/NAME), else the HTTP path.
fn queue_of(request: &Message, path: &str) -> Option<String> {
    let from = |uri: &str| {
        let path = uri.split("://").nth(1).map_or(uri, |rest| rest.find('/').map_or("", |i| &rest[i..]));
        path.strip_prefix("/printers/").map(|n| n.trim_end_matches('/').to_string()).filter(|n| !n.is_empty())
    };
    request.text("printer-uri").and_then(from).or_else(|| from(path))
}

/// A file name made of a document's title.
fn file_name(title: &str) -> String {
    let stem: String = title.trim().trim_end_matches(".pdf").chars().map(|c| if c.is_alphanumeric() || "-_.()".contains(c) { c } else if c.is_whitespace() { '_' } else { '-' }).collect();
    let stem = stem.trim_matches(|c| c == '.' || c == '-' || c == '_');
    let stem: String = stem.chars().take(80).collect();
    format!("{}.pdf", if stem.is_empty() { "document" } else { &stem })
}

/// Create a new file in `dir` for `name`, "name-1.pdf" and so on if it exists.
fn create_new(dir: &Path, name: &str) -> std::io::Result<(std::fs::File, PathBuf)> {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "pdf"));
    for n in 0..1000 {
        let path = dir.join(if n == 0 { name.to_string() } else { format!("{}-{}.{}", stem, n, ext) });
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many files of that name"))
}

impl Server {
    pub fn new(downloads: &str) -> Server {
        Server { downloads: downloads.into(), book: Arc::new(Mutex::new(Book { next: 1, ..Default::default() })) }
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The queues: saved printers (the default first), then the PDF one.
    fn queues(&self) -> Vec<(String, Option<String>)> {
        let c = conf::Conf::load();
        let default = c.default_printer().map(|(n, _)| n.to_string());
        let mut out: Vec<(String, Option<String>)> = c.printers.iter().filter(|(n, _)| n != PDF_QUEUE).map(|(n, u)| (n.clone(), Some(u.clone()))).collect();
        out.sort_by_key(|(n, _)| Some(n) != default.as_ref());
        out.push((PDF_QUEUE.into(), None));
        out
    }

    fn queue(&self, name: &str) -> Option<(String, Option<String>)> {
        self.queues().into_iter().find(|(n, _)| n == name)
    }

    /// What the printer says about itself, asked for at most once a minute (and once in
    /// half a minute when it does not answer), so the print dialog opens at once.
    fn info(&self, name: &str, uri: &str) -> Option<client::Info> {
        if let Some((at, info)) = self.book().infos.get(name) {
            if at.elapsed() < Duration::from_secs(if info.is_some() { 60 } else { 30 }) {
                return info.clone();
            }
        }
        let mut m = ipp::Message::request(ipp::GET_PRINTER_ATTRIBUTES, 1, uri, &super::user());
        let wanted: Vec<&str> = client::WANTED.iter().copied().chain(["media-col-database", "print-quality-supported", "print-quality-default", "orientation-requested-supported", "print-scaling-supported"]).collect();
        m.add(ipp::OPERATION, Attribute::many("requested-attributes", wanted.iter().map(|w| Value::keyword(w)).collect()));
        let info = client::ask(uri, m, Duration::from_secs(4)).ok().map(client::Info);
        self.book().infos.insert(name.to_string(), (Instant::now(), info.clone()));
        info
    }

    /// Everything a queue says about itself; `info` is what the real printer said.
    fn printer_attributes(&self, name: &str, real: Option<&str>, ask: bool) -> Vec<Attribute> {
        let info = real.filter(|_| ask).and_then(|uri| self.info(name, uri));
        let mut a = vec![
            Attribute::new("printer-uri-supported", Value::uri(&format!("ipp://localhost/printers/{}", name))),
            kw("uri-security-supported", "none"),
            kw("uri-authentication-supported", "none"),
            Attribute::new("printer-name", Value::name(name)),
            Attribute::new("printer-info", Value::text(&if real.is_some() { name.to_string() } else { "Save as PDF in Downloads".into() })),
            Attribute::new("printer-location", Value::text("")),
            Attribute::new("printer-make-and-model", Value::text(&match (&info, real) {
                (Some(i), _) if !i.model().is_empty() => i.model(),
                (_, Some(_)) => "Network printer (IPP)".into(),
                _ => "MooRust PDF writer".into(),
            })),
            en("printer-state", 3),
            kw("printer-state-reasons", "none"),
            yes("printer-is-accepting-jobs", true),
            yes("printer-is-shared", false),
            int("queued-job-count", 0),
            int("printer-type", 0),
            Attribute::many("ipp-versions-supported", vec![Value::keyword("1.1"), Value::keyword("2.0")]),
            Attribute::many("operations-supported", [0x0002, 0x0004, 0x0005, 0x0006, 0x0008, 0x0009, 0x000a, 0x000b, 0x003b, 0x4001, 0x4002].iter().map(|&o| Value::Enum(o)).collect()),
            Attribute::new("charset-configured", Value::Text(ipp::TAG_CHARSET, "utf-8".into())),
            Attribute::new("charset-supported", Value::Text(ipp::TAG_CHARSET, "utf-8".into())),
            Attribute::new("natural-language-configured", Value::Text(ipp::TAG_LANGUAGE, "en".into())),
            Attribute::new("generated-natural-language-supported", Value::Text(ipp::TAG_LANGUAGE, "en".into())),
            Attribute::new("document-format-default", Value::mime("application/octet-stream")),
            Attribute::many("document-format-supported", DOCUMENT_FORMATS.iter().map(|f| Value::mime(f)).collect()),
            kw("pdl-override-supported", "not-attempted"),
            kw("compression-supported", "none"),
            yes("multiple-document-jobs-supported", false),
            kws("job-creation-attributes-supported", &["copies", "sides", "print-color-mode", "media", "page-ranges", "job-name"]),
            kws("multiple-document-handling-supported", &["separate-documents-collated-copies"]),
            Attribute::new("device-uri", Value::uri(&format!("moorust:/{}", name))),
            int("printer-up-time", 1),
            int("printer-state-change-time", 1),
        ];
        // From the real printer: what the person can choose. Else what almost every one has.
        let copy = |from: &Option<client::Info>, names: &[&str], out: &mut Vec<Attribute>| {
            for n in names {
                if let Some(attr) = from.as_ref().and_then(|i| i.0.get(n)) {
                    out.push(attr.clone());
                }
            }
        };
        if info.is_some() {
            copy(&info, &["media-supported", "media-default", "media-ready", "media-col-database", "sides-supported", "sides-default", "print-color-mode-supported", "print-color-mode-default", "color-supported", "copies-supported", "print-quality-supported", "print-quality-default", "orientation-requested-supported", "print-scaling-supported", "printer-state-message"], &mut a);
            if let Some(i) = &info {
                if !i.accepting() {
                    a.retain(|x| x.name != "printer-is-accepting-jobs");
                    a.push(yes("printer-is-accepting-jobs", false));
                }
                let reasons = i.reasons();
                if !reasons.is_empty() {
                    a.retain(|x| x.name != "printer-state-reasons");
                    a.push(Attribute::many("printer-state-reasons", reasons.iter().map(|r| Value::keyword(r)).collect()));
                }
            }
        } else {
            a.push(kws("media-supported", &["iso_a4_210x297mm", "na_letter_8.5x11in", "na_legal_8.5x14in", "iso_a5_148x210mm"]));
            a.push(kw("media-default", "iso_a4_210x297mm"));
            a.push(kws("sides-supported", &["one-sided"]));
            a.push(kw("sides-default", "one-sided"));
            a.push(kws("print-color-mode-supported", &["color", "monochrome"]));
            a.push(kw("print-color-mode-default", "color"));
            a.push(yes("color-supported", true));
            a.push(Attribute::new("copies-supported", Value::Range(1, 99)));
        }
        a.push(int("copies-default", 1));
        a.push(yes("page-ranges-supported", true));
        if !a.iter().any(|x| x.name == "orientation-requested-supported") {
            a.push(Attribute::many("orientation-requested-supported", [3, 4, 5, 6].iter().map(|&o| Value::Enum(o)).collect()));
        }
        a.push(en("orientation-requested-default", 3));
        a.push(Attribute::many("finishings-supported", vec![Value::Enum(3)]));
        a.push(en("finishings-default", 3));
        a
    }

    /// A PPD for a queue: libcups's `cupsGetPPD` (what Chromium reads the printer's paper,
    /// colour and two-sided choices from) fetches `/printers/NAME.ppd`.
    fn ppd(&self, name: &str) -> Option<String> {
        let (name, real) = self.queue(name)?;
        let info = real.as_deref().and_then(|u| self.info(&name, u));
        let color = info.as_ref().is_none_or(|i| i.color());
        let duplex = info.as_ref().is_some_and(|i| i.duplex());
        let letter = info.as_ref().and_then(|i| i.media_default()).is_some_and(|m| m.starts_with("na_"));
        let sizes = [("A4", 595, 842), ("Letter", 612, 792), ("Legal", 612, 1008), ("A5", 420, 595)];
        let default = if letter { "Letter" } else { "A4" };
        let mut p = String::new();
        p.push_str("*PPD-Adobe: \"4.3\"\n*FormatVersion: \"4.3\"\n*FileVersion: \"1.0\"\n*LanguageVersion: English\n*LanguageEncoding: ISOLatin1\n*PCFileName: \"moorust.ppd\"\n*Manufacturer: \"MooRust\"\n*Product: \"(Queue)\"\n");
        let model: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || " -_.".contains(*c)).collect();
        p.push_str(&format!("*ModelName: \"{0}\"\n*ShortNickName: \"{0}\"\n*NickName: \"{0}\"\n", model));
        p.push_str("*PSVersion: \"(3010.000) 0\"\n*LanguageLevel: \"3\"\n");
        p.push_str(&format!("*ColorDevice: {}\n*DefaultColorSpace: {}\n", if color { "True" } else { "False" }, if color { "RGB" } else { "Gray" }));
        p.push_str("*FileSystem: False\n*Throughput: \"1\"\n*LandscapeOrientation: Plus90\n*TTRasterizer: Type42\n*cupsVersion: 2.4\n*cupsFilter: \"application/vnd.cups-pdf 0 -\"\n");
        p.push_str(&format!("*OpenUI *PageSize/Media Size: PickOne\n*OrderDependency: 10 AnySetup *PageSize\n*DefaultPageSize: {}\n", default));
        for (n, w, h) in sizes {
            p.push_str(&format!("*PageSize {0}/{0}: \"<</PageSize[{1} {2}]>>setpagedevice\"\n", n, w, h));
        }
        p.push_str("*CloseUI: *PageSize\n");
        p.push_str(&format!("*OpenUI *PageRegion/Media Size: PickOne\n*OrderDependency: 10 AnySetup *PageRegion\n*DefaultPageRegion: {}\n", default));
        for (n, w, h) in sizes {
            p.push_str(&format!("*PageRegion {0}/{0}: \"<</PageSize[{1} {2}]>>setpagedevice\"\n", n, w, h));
        }
        p.push_str("*CloseUI: *PageRegion\n");
        p.push_str(&format!("*DefaultImageableArea: {}\n", default));
        for (n, w, h) in sizes {
            p.push_str(&format!("*ImageableArea {0}/{0}: \"0 0 {1} {2}\"\n", n, w, h));
        }
        p.push_str(&format!("*DefaultPaperDimension: {}\n", default));
        for (n, w, h) in sizes {
            p.push_str(&format!("*PaperDimension {0}/{0}: \"{1} {2}\"\n", n, w, h));
        }
        if duplex {
            p.push_str("*OpenUI *Duplex/2-Sided Printing: PickOne\n*OrderDependency: 10 AnySetup *Duplex\n*DefaultDuplex: None\n*Duplex None/Off: \"<</Duplex false>>setpagedevice\"\n*Duplex DuplexNoTumble/Long Edge: \"<</Duplex true/Tumble false>>setpagedevice\"\n*Duplex DuplexTumble/Short Edge: \"<</Duplex true/Tumble true>>setpagedevice\"\n*CloseUI: *Duplex\n");
        }
        if color {
            p.push_str("*OpenUI *ColorModel/Color Mode: PickOne\n*OrderDependency: 10 AnySetup *ColorModel\n*DefaultColorModel: RGB\n*ColorModel Gray/Grayscale: \"<</cupsColorSpace 0>>setpagedevice\"\n*ColorModel RGB/Color: \"<</cupsColorSpace 1>>setpagedevice\"\n*CloseUI: *ColorModel\n");
        }
        Some(p)
    }

    fn job_attributes(&self, id: i32, j: &JobRecord) -> Vec<Attribute> {
        vec![
            int("job-id", id),
            Attribute::new("job-uri", Value::uri(&format!("ipp://localhost/jobs/{}", id))),
            Attribute::new("job-printer-uri", Value::uri(&format!("ipp://localhost/printers/{}", j.queue))),
            Attribute::new("job-name", Value::name(&j.title)),
            Attribute::new("job-originating-user-name", Value::name(&j.user)),
            en("job-state", j.state),
            kw("job-state-reasons", &j.reason),
            int("time-at-creation", 1),
            int("number-of-documents", 1),
        ]
    }

    /// Answer one IPP request; `path` is what the HTTP request asked for.
    pub fn handle(&self, request: &Message, path: &str) -> Message {
        match request.code {
            CUPS_GET_PRINTERS | CUPS_GET_DEFAULT => {
                let mut m = answer(request, 0, None);
                let queues = self.queues();
                let wanted = requested(request);
                let all: Vec<&(String, Option<String>)> = if request.code == CUPS_GET_DEFAULT { queues.iter().take(1).collect() } else { queues.iter().collect() };
                for (name, real) in all {
                    // Not the printers' own answers here: the list must not wait for them.
                    let attrs = self.printer_attributes(name, real.as_deref(), request.code == CUPS_GET_DEFAULT);
                    m.groups.push(ipp::Group { tag: ipp::PRINTER, attributes: filter(attrs, &wanted) });
                }
                m
            }
            CUPS_GET_CLASSES => answer(request, 0, None),
            GET_PRINTER_ATTRIBUTES => {
                let Some((name, real)) = queue_of(request, path).and_then(|q| self.queue(&q)) else {
                    return answer(request, 0x0406, Some("no such printer"));
                };
                let mut m = answer(request, 0, None);
                let attrs = self.printer_attributes(&name, real.as_deref(), true);
                m.groups.push(ipp::Group { tag: ipp::PRINTER, attributes: filter(attrs, &requested(request)) });
                m
            }
            ipp::VALIDATE_JOB => match queue_of(request, path).and_then(|q| self.queue(&q)) {
                Some(_) => answer(request, 0, None),
                None => answer(request, 0x0406, Some("no such printer")),
            },
            ipp::PRINT_JOB | CREATE_JOB => {
                let Some((queue, _)) = queue_of(request, path).and_then(|q| self.queue(&q)) else {
                    return answer(request, 0x0406, Some("no such printer"));
                };
                let user = request.text("requesting-user-name").map(super::clean).filter(|u| !u.is_empty()).unwrap_or_else(super::user);
                let title = request.text("job-name").map(super::clean).filter(|t| !t.is_empty()).unwrap_or_else(|| "Document".into());
                let id = {
                    let mut b = self.book();
                    let id = b.next;
                    b.next += 1;
                    b.jobs.insert(id, JobRecord { queue, title, user, choices: choices(request), state: 3, reason: "job-incoming".into() });
                    id
                };
                if request.code == CREATE_JOB {
                    let mut m = answer(request, 0, None);
                    let j = self.book().jobs.get(&id).map(|j| self.job_attributes(id, j)).unwrap_or_default();
                    m.groups.push(ipp::Group { tag: ipp::JOB, attributes: j });
                    return m;
                }
                self.document(request, id)
            }
            SEND_DOCUMENT => {
                let id = request.int("job-id").or_else(|| request.text("job-uri").and_then(|u| u.rsplit('/').next()).and_then(|n| n.parse().ok()));
                match id {
                    Some(id) if self.book().jobs.get(&id).is_some_and(|j| j.state == 3) => self.document(request, id),
                    _ => answer(request, 0x0406, Some("no such job")),
                }
            }
            CLOSE_JOB => answer(request, 0, None),
            ipp::CANCEL_JOB | ipp::GET_JOB_ATTRIBUTES => {
                let id = request.int("job-id").or_else(|| request.text("job-uri").and_then(|u| u.rsplit('/').next()).and_then(|n| n.parse().ok()));
                let mut b = self.book();
                let Some((id, j)) = id.and_then(|id| b.jobs.get_mut(&id).map(|j| (id, j))) else {
                    return answer(request, 0x0406, Some("no such job"));
                };
                if request.code == ipp::CANCEL_JOB {
                    if j.state == 3 {
                        (j.state, j.reason) = (7, "job-canceled-by-user".into());
                    }
                    return answer(request, 0, None);
                }
                let mut m = answer(request, 0, None);
                m.groups.push(ipp::Group { tag: ipp::JOB, attributes: self.job_attributes(id, j) });
                m
            }
            ipp::GET_JOBS => {
                let mut m = answer(request, 0, None);
                // Nothing waits here: a document is handed on while its job is made.
                let done = request.text("which-jobs").is_some_and(|w| w == "completed");
                let b = self.book();
                let mut ids: Vec<&i32> = b.jobs.keys().collect();
                ids.sort();
                for id in ids {
                    let j = &b.jobs[id];
                    if done == (j.state >= 7) {
                        m.groups.push(ipp::Group { tag: ipp::JOB, attributes: self.job_attributes(*id, j) });
                    }
                }
                m
            }
            _ => answer(request, 0x0501, Some("operation not supported")),
        }
    }

    /// The document of job `id` has come: print it (this waits until the printer has taken
    /// it) and tell what became of it.
    fn document(&self, request: &Message, id: i32) -> Message {
        let (queue, title, user, mut choices_) = match self.book().jobs.get(&id) {
            Some(j) => (j.queue.clone(), j.title.clone(), j.user.clone(), j.choices.clone()),
            None => return answer(request, 0x0406, Some("no such job")),
        };
        // Options may come with the document, too.
        let extra = choices(request);
        if extra != job::Choices::default() {
            choices_ = extra;
        }
        let outcome = self.deliver(&queue, &user, &title, request.text("document-format").unwrap_or("application/octet-stream"), request.data.clone(), &choices_);
        let mut b = self.book();
        let Some(j) = b.jobs.get_mut(&id) else { return answer(request, 0x0406, Some("no such job")) };
        let mut m = match &outcome {
            Ok(_) => {
                (j.state, j.reason) = (9, "job-completed-successfully".into());
                answer(request, 0, None)
            }
            Err((status, e)) => {
                (j.state, j.reason) = (8, "job-aborted-by-system".into());
                eprintln!("desk: cups bridge: job {} to {} failed: {}", id, queue, e);
                answer(request, *status, Some(e))
            }
        };
        m.groups.push(ipp::Group { tag: ipp::JOB, attributes: self.job_attributes(id, j) });
        m
    }

    /// Hand a document to its queue. The error has the IPP status to give.
    fn deliver(&self, queue: &str, user: &str, title: &str, format: &str, data: Vec<u8>, c: &job::Choices) -> Result<String, (u16, String)> {
        if data.is_empty() {
            return Err((0x0400, "the document is empty".into()));
        }
        let (_, real) = self.queue(queue).ok_or((0x0406, "no such printer".to_string()))?;
        let kind = job::detect(&data).map_err(|e| (0x040a, e))?;
        if !matches!(format, "application/octet-stream" | "application/pdf" | "image/jpeg" | "image/png" | "text/plain") {
            return Err((0x040a, format!("cannot print {}", format)));
        }
        match real {
            Some(uri) => job::submit(&uri, user, title, data, c).map(|(ids, notes)| format!("job {:?} {}", ids, notes.join("; "))).map_err(|e| (0x0500, e)),
            None => {
                let pdf = match kind {
                    job::Kind::Pdf => data,
                    job::Kind::Text => super::pdfwrite::text(title, &String::from_utf8_lossy(&data), (595.28, 841.89)),
                    _ => return Err((0x040a, "only a PDF (or text) can be saved as PDF".into())),
                };
                let (mut file, path) = create_new(&self.downloads, &file_name(title)).map_err(|e| (0x0500, format!("{}: {}", self.downloads.display(), e)))?;
                file.write_all(&pdf).and_then(|()| file.flush()).map_err(|e| (0x0500, format!("{}: {}", path.display(), e)))?;
                Ok(path.display().to_string())
            }
        }
    }
}

/// The attributes the request asked for; empty means all of them.
fn requested(request: &Message) -> Vec<String> {
    let names = request.texts("requested-attributes");
    if names.iter().any(|n| matches!(n.as_str(), "all" | "printer-description" | "job-template" | "printer-defaults")) {
        return Vec::new();
    }
    names
}

fn filter(attrs: Vec<Attribute>, wanted: &[String]) -> Vec<Attribute> {
    if wanted.is_empty() {
        return attrs;
    }
    attrs.into_iter().filter(|a| wanted.contains(&a.name)).collect()
}

/// What the person chose for the job, from the job template attributes.
fn choices(request: &Message) -> job::Choices {
    let mut c = job::Choices::default();
    if let Some(n) = request.int("copies").filter(|n| (1..=999).contains(n)) {
        c.copies = n as u32;
    }
    c.duplex = request.text("sides").is_some_and(|s| s.starts_with("two-sided")) || request.text("Duplex").is_some_and(|s| s.starts_with("Duplex"));
    c.color = match request.text("print-color-mode") {
        Some("monochrome") => Some(false),
        Some("color") => Some(true),
        _ => match request.text("ColorModel") {
            Some("Gray") => Some(false),
            Some("RGB") => Some(true),
            _ => None,
        },
    };
    c.media = request.text("media").filter(|m| !m.is_empty()).map(String::from);
    if let Some(a) = request.get("page-ranges") {
        c.pages = a.values.iter().filter_map(|v| if let Value::Range(a, b) = v { Some((*a.max(&1) as u32, (*b).max(1) as u32)) } else { None }).collect();
    }
    c
}

/// One HTTP request: its method and path, whether the client wants the connection kept,
/// and the body.
struct Http {
    method: String,
    path: String,
    keep: bool,
    body: Vec<u8>,
}

fn line(r: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut s = String::new();
    // Lines are short: a flood of bytes with no end is refused.
    let n = r.by_ref().take(8192).read_line(&mut s)?;
    if n == 0 {
        return Ok(None);
    }
    if !s.ends_with('\n') {
        return Err(std::io::Error::other("line too long"));
    }
    Ok(Some(s.trim_end().to_string()))
}

/// Read a request; `Ok(None)` when the other side has gone. Answers `Expect: 100-continue`.
fn read_request<S: Read + Write>(r: &mut BufReader<S>) -> std::io::Result<Option<Http>> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let first = loop {
        match line(r)? {
            None => return Ok(None),
            Some(l) if l.is_empty() => continue,
            Some(l) => break l,
        }
    };
    let mut words = first.split_whitespace();
    let (method, path, version) = (words.next().unwrap_or("").to_string(), words.next().unwrap_or("").to_string(), words.next().unwrap_or("HTTP/1.0").to_string());
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let Some(l) = line(r)? else { return Err(bad("cut off")) };
        if l.is_empty() {
            break;
        }
        if headers.len() > 100 {
            return Err(bad("too many headers"));
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let header = |k: &str| headers.iter().find(|h| h.0 == k).map(|h| h.1.as_str());
    let keep = match header("connection").map(str::to_ascii_lowercase).as_deref() {
        Some("close") => false,
        Some("keep-alive") => true,
        _ => version == "HTTP/1.1",
    };
    if header("expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
        r.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = Vec::new();
    if header("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked")) {
        loop {
            let size = line(r)?.ok_or_else(|| bad("cut off"))?;
            let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).map_err(|_| bad("bad chunk"))?;
            if size == 0 {
                // Trailers, up to the empty line.
                while line(r)?.is_some_and(|l| !l.is_empty()) {}
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err(bad("too large"));
            }
            let at = body.len();
            body.resize(at + size, 0);
            r.read_exact(&mut body[at..])?;
            line(r)?;
        }
    } else if let Some(n) = header("content-length").and_then(|n| n.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err(bad("too large"));
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    }
    Ok(Some(Http { method, path, keep, body }))
}

fn respond(out: &mut impl Write, status: &str, kind: &str, body: &[u8], keep: bool) -> std::io::Result<()> {
    write!(out, "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n", status, kind, body.len(), if keep { "keep-alive" } else { "close" })?;
    out.write_all(body)?;
    out.flush()
}

fn connection(server: &Server, stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let mut r = BufReader::new(stream);
    loop {
        let Ok(Some(req)) = read_request(&mut r) else { return };
        let out = r.get_mut();
        let sent = match req.method.as_str() {
            "POST" => match Message::decode(&req.body) {
                Ok(m) => respond(out, "200 OK", "application/ipp", &server.handle(&m, &req.path).encode(), req.keep),
                Err(_) => respond(out, "400 Bad Request", "text/plain", b"not IPP\n", false),
            },
            "GET" | "HEAD" if req.path.starts_with("/printers/") && req.path.ends_with(".ppd") => {
                let name = req.path["/printers/".len()..req.path.len() - 4].to_string();
                match server.ppd(&name) {
                    Some(p) => respond(out, "200 OK", "application/vnd.cups-ppd", if req.method == "GET" { p.as_bytes() } else { b"" }, req.keep),
                    None => respond(out, "404 Not Found", "text/plain", b"no such printer\n", req.keep),
                }
            }
            "OPTIONS" => respond(out, "200 OK", "text/plain", b"", req.keep),
            _ => respond(out, "405 Method Not Allowed", "text/plain", b"IPP only\n", req.keep),
        };
        if sent.is_err() || !req.keep {
            return;
        }
    }
}

/// Serve connections on `listener` until the process ends.
pub fn serve(listener: UnixListener, server: Server) {
    for stream in listener.incoming().flatten() {
        let server = server.clone();
        std::thread::spawn(move || connection(&server, stream));
    }
}

/// `desk cups-bridge DOWNLOADS [SOCKET]`: the server, started by the program's launcher with
/// the listening socket as standard input (or on SOCKET, for trying it by hand). It ends
/// when the program that started it does.
pub fn bridge(downloads: &str, socket: Option<&str>) -> Result<(), String> {
    let listener = match socket {
        Some(path) => {
            let _ = std::fs::remove_file(path);
            UnixListener::bind(path).map_err(|e| format!("{}: {}", path, e))?
        }
        // SAFETY: the launcher hands over the socket as descriptor 0 and nothing else uses it.
        None => unsafe { UnixListener::from(OwnedFd::from_raw_fd(0)) },
    };
    if socket.is_none() {
        // SAFETY: plain syscalls; the parent is the program this one serves.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() == 1 {
                return Ok(());
            }
        }
    }
    serve(listener, Server::new(downloads));
    Ok(())
}

/// Make the socket at `path` and start the bridge for a program that runs as `uid`:`gid`.
/// Called by the launcher (as root) after it has mounted the program's `/run`.
pub fn start(path: &str, uid: u32, gid: u32, downloads: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let dir = Path::new(path).parent().ok_or("no directory for the print socket")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| format!("{}: {}", path, e))?;
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).map_err(|e| format!("{}: {}", path, e))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    let mut helper = std::process::Command::new("/proc/self/exe");
    helper.args(["cups-bridge", downloads]).stdin(std::process::Stdio::from(OwnedFd::from(listener))).env_clear();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        helper.pre_exec(move || {
            if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    helper.spawn().map(|_| ()).map_err(|e| format!("print bridge: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("moorust-cups-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(op: u16, uri: &str) -> Message {
        Message::request(op, 7, uri, "budi")
    }

    /// The tests use a printers file of their own: set once, as the variable is global.
    fn with_printers(text: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = std::env::temp_dir().join(format!("moorust-cups-printers-{}", std::process::id()));
        std::fs::write(&file, text).unwrap();
        std::env::set_var("MOORUST_PRINTERS_CONF", &file);
        guard
    }

    #[test]
    fn queues_are_the_saved_printers_then_the_pdf_one() {
        let _g = with_printers("printer lab ipp://127.0.0.1:1/ipp/print\nprinter office ipp://127.0.0.1:1/ipp/print\ndefault office\n");
        let s = Server::new("/tmp");
        let names: Vec<String> = s.queues().into_iter().map(|q| q.0).collect();
        assert_eq!(names, ["office", "lab", PDF_QUEUE]);
        let a = s.handle(&request(CUPS_GET_PRINTERS, "ipp://localhost/"), "/");
        assert_eq!(a.code, 0);
        let listed: Vec<&str> = a.groups.iter().filter(|g| g.tag == ipp::PRINTER).filter_map(|g| g.attributes.iter().find(|x| x.name == "printer-name")?.values[0].as_str()).collect();
        assert_eq!(listed, ["office", "lab", PDF_QUEUE]);
        // The default is the one the print dialog starts on.
        let d = s.handle(&request(CUPS_GET_DEFAULT, "ipp://localhost/"), "/");
        assert_eq!(d.text("printer-name"), Some("office"));
    }

    #[test]
    fn attributes_of_a_queue_and_of_nothing() {
        let _g = with_printers("");
        let s = Server::new("/tmp");
        let mut r = request(GET_PRINTER_ATTRIBUTES, &format!("ipp://localhost/printers/{}", PDF_QUEUE));
        r.add(ipp::OPERATION, Attribute::many("requested-attributes", vec![Value::keyword("printer-state"), Value::keyword("document-format-supported")]));
        let a = s.handle(&r, "/printers/Save-as-PDF");
        assert_eq!(a.code, 0);
        assert_eq!(a.int("printer-state"), Some(3));
        assert!(a.get("printer-name").is_none(), "only what was asked for");
        assert!(a.texts("document-format-supported").contains(&"application/pdf".to_string()));
        let none = s.handle(&request(GET_PRINTER_ATTRIBUTES, "ipp://localhost/printers/nothing"), "/printers/nothing");
        assert_eq!(none.code, 0x0406);
        // The path says it too, when the request does not.
        let mut bare = request(GET_PRINTER_ATTRIBUTES, "");
        bare.groups[0].attributes.retain(|a| a.name != "printer-uri");
        assert_eq!(s.handle(&bare, "/printers/Save-as-PDF").code, 0);
    }

    #[test]
    fn a_job_saved_as_pdf_lands_in_downloads_without_overwriting() {
        let _g = with_printers("");
        let dir = temp("pdf");
        let s = Server::new(dir.to_str().unwrap());
        let pdf = super::super::pdfwrite::text("t", "hello", (595.28, 841.89));
        let print = |title: &str| {
            let mut r = request(ipp::PRINT_JOB, &format!("ipp://localhost/printers/{}", PDF_QUEUE));
            r.add(ipp::OPERATION, Attribute::new("job-name", Value::name(title)));
            r.add(ipp::OPERATION, Attribute::new("document-format", Value::mime("application/pdf")));
            r.data = pdf.clone();
            s.handle(&r, "/")
        };
        let a = print("My page: 1/2");
        assert_eq!(a.code, 0, "{:?}", a);
        assert_eq!(a.int("job-state"), Some(9));
        print("My page: 1/2");
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["My_page-_1-2-1.pdf", "My_page-_1-2.pdf"]);
        assert_eq!(std::fs::read(dir.join(&names[1])).unwrap(), pdf);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn create_job_then_send_document() {
        let _g = with_printers("");
        let dir = temp("two");
        let s = Server::new(dir.to_str().unwrap());
        let uri = format!("ipp://localhost/printers/{}", PDF_QUEUE);
        let mut create = request(CREATE_JOB, &uri);
        create.add(ipp::OPERATION, Attribute::new("job-name", Value::name("report")));
        let made = s.handle(&create, "/");
        let id = made.int("job-id").unwrap();
        assert_eq!(made.int("job-state"), Some(3));
        let mut send = request(SEND_DOCUMENT, &uri);
        send.add(ipp::OPERATION, Attribute::new("job-id", Value::Integer(id)));
        send.add(ipp::OPERATION, Attribute::new("document-format", Value::mime("application/pdf")));
        send.add(ipp::OPERATION, yes("last-document", true));
        send.data = super::super::pdfwrite::text("t", "x", (595.28, 841.89));
        assert_eq!(s.handle(&send, "/").int("job-state"), Some(9));
        assert!(dir.join("report.pdf").exists());
        // A document sent twice, and one for a job that is not there.
        assert_eq!(s.handle(&send, "/").code, 0x0406);
        let mut ask = request(ipp::GET_JOB_ATTRIBUTES, &uri);
        ask.add(ipp::OPERATION, Attribute::new("job-id", Value::Integer(id)));
        assert_eq!(s.handle(&ask, "/").int("job-state"), Some(9));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn what_cannot_be_printed_is_refused() {
        let _g = with_printers("");
        let s = Server::new("/nonexistent");
        let uri = format!("ipp://localhost/printers/{}", PDF_QUEUE);
        let mut r = request(ipp::PRINT_JOB, &uri);
        r.data = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];
        assert_eq!(s.handle(&r, "/").code, 0x040a);
        r.data = Vec::new();
        assert_eq!(s.handle(&r, "/").code, 0x0400);
        assert_eq!(s.handle(&request(0x1234, &uri), "/").code, 0x0501);
    }

    #[test]
    fn choices_come_from_the_job_attributes() {
        let mut r = request(ipp::PRINT_JOB, "x");
        r.add(ipp::JOB, int("copies", 3));
        r.add(ipp::JOB, kw("sides", "two-sided-long-edge"));
        r.add(ipp::JOB, kw("print-color-mode", "monochrome"));
        r.add(ipp::JOB, kw("media", "iso_a4_210x297mm"));
        r.add(ipp::JOB, Attribute::many("page-ranges", vec![Value::Range(2, 4)]));
        let c = choices(&r);
        assert_eq!((c.copies, c.duplex, c.color, c.pages.clone(), c.media.as_deref()), (3, true, Some(false), vec![(2, 4)], Some("iso_a4_210x297mm")));
        assert_eq!(choices(&request(ipp::PRINT_JOB, "x")), job::Choices::default());
    }

    #[test]
    fn a_queue_has_a_ppd_with_paper_sizes() {
        let _g = with_printers("");
        let s = Server::new("/tmp");
        let ppd = s.ppd(PDF_QUEUE).unwrap();
        assert!(ppd.starts_with("*PPD-Adobe: \"4.3\"") && ppd.contains("*PageSize A4/A4") && ppd.contains("*ModelName: \"Save-as-PDF\""));
        assert!(s.ppd("nothing").is_none());
    }

    #[test]
    fn titles_make_safe_file_names() {
        assert_eq!(file_name("../../etc/passwd"), "etc-passwd.pdf");
        assert_eq!(file_name("  "), "document.pdf");
        assert_eq!(file_name("report.pdf"), "report.pdf");
    }

    /// An HTTP exchange over a socket pair: chunked bodies, 100-continue, keep-alive.
    #[test]
    fn http_over_a_unix_socket() {
        let _g = with_printers("");
        let dir = temp("http");
        let path = dir.join("cups.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = Server::new(dir.to_str().unwrap());
        std::thread::spawn(move || serve(listener, server));
        let mut c = UnixStream::connect(&path).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let body = request(CUPS_GET_DEFAULT, "ipp://localhost/").encode();
        // A chunked body in two pieces, with Expect, as libcups sends documents.
        write!(c, "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n").unwrap();
        let mut r = BufReader::new(c.try_clone().unwrap());
        assert_eq!(line(&mut r).unwrap().unwrap(), "HTTP/1.1 100 Continue");
        line(&mut r).unwrap();
        let (a, b) = body.split_at(5);
        write!(c, "{:x}\r\n", a.len()).unwrap();
        c.write_all(a).unwrap();
        write!(c, "\r\n{:x}\r\n", b.len()).unwrap();
        c.write_all(b).unwrap();
        write!(c, "\r\n0\r\n\r\n").unwrap();
        let mut answer = None;
        for _ in 0..2 {
            assert_eq!(line(&mut r).unwrap().unwrap(), "HTTP/1.1 200 OK");
            let mut length = 0;
            while let Some(h) = line(&mut r).unwrap().filter(|h| !h.is_empty()) {
                if let Some(n) = h.strip_prefix("Content-Length: ") {
                    length = n.parse().unwrap();
                }
            }
            let mut got = vec![0; length];
            r.read_exact(&mut got).unwrap();
            answer = Some(Message::decode(&got).unwrap());
            // The same connection again, with a plain body.
            write!(c, "POST /printers/{} HTTP/1.1\r\nContent-Length: {}\r\n\r\n", PDF_QUEUE, body.len()).unwrap();
            c.write_all(&body).unwrap();
        }
        assert_eq!(answer.unwrap().request_id, 7);
        let _ = std::fs::remove_dir_all(dir);
    }
}
