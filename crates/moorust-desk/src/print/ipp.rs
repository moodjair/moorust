//! IPP messages (RFC 8010): what goes in the body of the HTTP POST to a printer, and what
//! comes back. Only the encoding lives here; `client` does the talking.

/// Group delimiters.
pub const OPERATION: u8 = 0x01;
pub const JOB: u8 = 0x02;
pub const END: u8 = 0x03;
pub const PRINTER: u8 = 0x04;
pub const UNSUPPORTED: u8 = 0x05;

/// Operations this client uses.
pub const PRINT_JOB: u16 = 0x0002;
pub const VALIDATE_JOB: u16 = 0x0004;
pub const CANCEL_JOB: u16 = 0x0008;
pub const GET_JOB_ATTRIBUTES: u16 = 0x0009;
pub const GET_JOBS: u16 = 0x000A;
pub const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;

// Value tags.
pub const TAG_UNSUPPORTED: u8 = 0x10;
pub const TAG_UNKNOWN: u8 = 0x12;
pub const TAG_NO_VALUE: u8 = 0x13;
pub const TAG_INTEGER: u8 = 0x21;
pub const TAG_BOOLEAN: u8 = 0x22;
pub const TAG_ENUM: u8 = 0x23;
pub const TAG_OCTETS: u8 = 0x30;
pub const TAG_DATE: u8 = 0x31;
pub const TAG_RESOLUTION: u8 = 0x32;
pub const TAG_RANGE: u8 = 0x33;
pub const TAG_BEGIN_COLLECTION: u8 = 0x34;
pub const TAG_TEXT_LANG: u8 = 0x35;
pub const TAG_NAME_LANG: u8 = 0x36;
pub const TAG_END_COLLECTION: u8 = 0x37;
pub const TAG_TEXT: u8 = 0x41;
pub const TAG_NAME: u8 = 0x42;
pub const TAG_KEYWORD: u8 = 0x44;
pub const TAG_URI: u8 = 0x45;
pub const TAG_URI_SCHEME: u8 = 0x46;
pub const TAG_CHARSET: u8 = 0x47;
pub const TAG_LANGUAGE: u8 = 0x48;
pub const TAG_MIME: u8 = 0x49;
pub const TAG_MEMBER_NAME: u8 = 0x4A;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Integer(i32),
    Boolean(bool),
    Enum(i32),
    /// Text-like values (text, name, keyword, uri, charset, language, MIME type) with their tag.
    Text(u8, String),
    /// Cross feed and feed resolution, and the unit (3 = dots per inch, 4 = per cm).
    Resolution(i32, i32, u8),
    Range(i32, i32),
    Collection(Vec<Attribute>),
    /// "no value", "unknown" and "unsupported": a tag without data.
    Out(u8),
    /// Anything else, kept as it came (dates, octet strings, extensions).
    Raw(u8, Vec<u8>),
}

impl Value {
    pub fn keyword(s: &str) -> Value {
        Value::Text(TAG_KEYWORD, s.into())
    }
    pub fn name(s: &str) -> Value {
        Value::Text(TAG_NAME, s.into())
    }
    pub fn text(s: &str) -> Value {
        Value::Text(TAG_TEXT, s.into())
    }
    pub fn uri(s: &str) -> Value {
        Value::Text(TAG_URI, s.into())
    }
    pub fn mime(s: &str) -> Value {
        Value::Text(TAG_MIME, s.into())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(_, s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i32> {
        match self {
            Value::Integer(n) | Value::Enum(n) => Some(*n),
            _ => None,
        }
    }

    /// The value for people: keywords as they are, resolutions as "300dpi", ranges "1-99".
    pub fn show(&self) -> String {
        match self {
            Value::Integer(n) | Value::Enum(n) => n.to_string(),
            Value::Boolean(b) => b.to_string(),
            Value::Text(_, s) => s.clone(),
            Value::Resolution(x, y, unit) => {
                let unit = if *unit == 4 { "dpcm" } else { "dpi" };
                if x == y { format!("{}{}", x, unit) } else { format!("{}x{}{}", x, y, unit) }
            }
            Value::Range(a, b) => format!("{}-{}", a, b),
            Value::Collection(members) => format!("{{{} members}}", members.len()),
            Value::Out(_) => "none".into(),
            Value::Raw(..) => "?".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Attribute {
    pub name: String,
    pub values: Vec<Value>,
}

impl Attribute {
    pub fn new(name: &str, value: Value) -> Attribute {
        Attribute { name: name.into(), values: vec![value] }
    }
    pub fn many(name: &str, values: Vec<Value>) -> Attribute {
        Attribute { name: name.into(), values }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub tag: u8,
    pub attributes: Vec<Attribute>,
}

/// A request (with an operation) or a response (with a status code); the same layout.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub version: (u8, u8),
    /// Operation id in a request, status code in a response.
    pub code: u16,
    pub request_id: u32,
    pub groups: Vec<Group>,
    /// The document that follows the attributes (Print-Job), if any.
    pub data: Vec<u8>,
}

impl Message {
    /// A request with the operation attributes every request starts with, in the order
    /// the standard asks for: charset, language, then the printer.
    pub fn request(operation: u16, request_id: u32, printer_uri: &str, user: &str) -> Message {
        let ops = vec![
            Attribute::new("attributes-charset", Value::Text(TAG_CHARSET, "utf-8".into())),
            Attribute::new("attributes-natural-language", Value::Text(TAG_LANGUAGE, "en".into())),
            Attribute::new("printer-uri", Value::uri(printer_uri)),
            Attribute::new("requesting-user-name", Value::name(user)),
        ];
        Message { version: (2, 0), code: operation, request_id, groups: vec![Group { tag: OPERATION, attributes: ops }], data: Vec::new() }
    }

    /// Add to the group with `tag`, opening it if needed.
    pub fn add(&mut self, tag: u8, attribute: Attribute) {
        match self.groups.iter_mut().find(|g| g.tag == tag) {
            Some(g) => g.attributes.push(attribute),
            None => self.groups.push(Group { tag, attributes: vec![attribute] }),
        }
    }

    /// The first attribute of that name in any group.
    pub fn get(&self, name: &str) -> Option<&Attribute> {
        self.groups.iter().flat_map(|g| &g.attributes).find(|a| a.name == name)
    }

    /// Its first value as text.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.get(name)?.values.first()?.as_str()
    }

    pub fn int(&self, name: &str) -> Option<i32> {
        self.get(name)?.values.first()?.as_int()
    }

    /// All its values as text.
    pub fn texts(&self, name: &str) -> Vec<String> {
        self.get(name).map(|a| a.values.iter().map(Value::show).collect()).unwrap_or_default()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.version.0, self.version.1];
        out.extend(self.code.to_be_bytes());
        out.extend(self.request_id.to_be_bytes());
        for g in &self.groups {
            out.push(g.tag);
            for a in &g.attributes {
                encode_attribute(&mut out, &a.name, &a.values);
            }
        }
        out.push(END);
        out.extend(&self.data);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Message, String> {
        let mut r = Reader { bytes, at: 0 };
        let version = (r.u8()?, r.u8()?);
        let code = r.u16()?;
        let request_id = r.u32()?;
        let mut groups: Vec<Group> = Vec::new();
        loop {
            let tag = r.u8()?;
            if tag == END {
                break;
            }
            if tag > 0x0f {
                // A value outside a group.
                return Err(format!("bad IPP message: value tag {:#04x} before any group", tag));
            }
            let mut attributes: Vec<Attribute> = Vec::new();
            while r.peek().is_some_and(|t| t > 0x0f) {
                let (vtag, name, value) = r.value()?;
                let value = if vtag == TAG_BEGIN_COLLECTION { Value::Collection(r.collection(1)?) } else { value };
                if name.is_empty() {
                    // Another value of the attribute before it.
                    attributes.last_mut().ok_or("bad IPP message: a value with no attribute name")?.values.push(value);
                } else {
                    attributes.push(Attribute { name, values: vec![value] });
                }
            }
            groups.push(Group { tag, attributes });
        }
        Ok(Message { version, code, request_id, groups, data: bytes[r.at..].to_vec() })
    }
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend((s.len() as u16).to_be_bytes());
    out.extend(s);
}

fn encode_attribute(out: &mut Vec<u8>, name: &str, values: &[Value]) {
    for (i, v) in values.iter().enumerate() {
        // Only the first value carries the name; the others say "same as before".
        let name = if i == 0 { name } else { "" };
        encode_value(out, name, v);
    }
}

fn encode_value(out: &mut Vec<u8>, name: &str, v: &Value) {
    let (tag, data): (u8, Vec<u8>) = match v {
        Value::Integer(n) => (TAG_INTEGER, n.to_be_bytes().to_vec()),
        Value::Enum(n) => (TAG_ENUM, n.to_be_bytes().to_vec()),
        Value::Boolean(b) => (TAG_BOOLEAN, vec![*b as u8]),
        Value::Text(tag, s) => (*tag, s.as_bytes().to_vec()),
        Value::Resolution(x, y, unit) => (TAG_RESOLUTION, [&x.to_be_bytes()[..], &y.to_be_bytes(), &[*unit]].concat()),
        Value::Range(a, b) => (TAG_RANGE, [a.to_be_bytes(), b.to_be_bytes()].concat()),
        Value::Out(tag) => (*tag, Vec::new()),
        Value::Raw(tag, data) => (*tag, data.clone()),
        Value::Collection(members) => {
            out.push(TAG_BEGIN_COLLECTION);
            put_str(out, name.as_bytes());
            put_str(out, b"");
            for m in members {
                // Each member: its name as a value of a nameless "memberAttrName", then its values.
                out.push(TAG_MEMBER_NAME);
                put_str(out, b"");
                put_str(out, m.name.as_bytes());
                for mv in &m.values {
                    encode_value(out, "", mv);
                }
            }
            out.push(TAG_END_COLLECTION);
            put_str(out, b"");
            put_str(out, b"");
            return;
        }
    };
    out.push(tag);
    put_str(out, name.as_bytes());
    put_str(out, &data);
}

/// How deep collections may sit in each other (real ones: two or three), since each level
/// is a level of recursion here.
const MAX_DEPTH: u32 = 16;

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.bytes.len()).ok_or("bad IPP message: cut short")?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32_at(data: &[u8], at: usize) -> i32 {
        i32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
    }

    /// One tag, name and value.
    fn value(&mut self) -> Result<(u8, String, Value), String> {
        let tag = self.u8()?;
        if tag == 0x7f {
            return Err("bad IPP message: extended tags are not supported".into());
        }
        let n = self.u16()? as usize;
        let name = String::from_utf8_lossy(self.take(n)?).into_owned();
        let n = self.u16()? as usize;
        let data = self.take(n)?;
        let bad = || format!("bad IPP message: {} has a value of the wrong size", name);
        let value = match tag {
            TAG_INTEGER | TAG_ENUM => {
                if data.len() != 4 {
                    return Err(bad());
                }
                let n = Self::i32_at(data, 0);
                if tag == TAG_INTEGER { Value::Integer(n) } else { Value::Enum(n) }
            }
            TAG_BOOLEAN => Value::Boolean(data.first().is_some_and(|&b| b != 0)),
            TAG_RESOLUTION if data.len() == 9 => Value::Resolution(Self::i32_at(data, 0), Self::i32_at(data, 4), data[8]),
            TAG_RANGE if data.len() == 8 => Value::Range(Self::i32_at(data, 0), Self::i32_at(data, 4)),
            TAG_RESOLUTION | TAG_RANGE => return Err(bad()),
            TAG_TEXT_LANG | TAG_NAME_LANG => {
                // Language, then the text, each with its own length.
                let lang = data.get(..2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as usize);
                let text = data.get(2 + lang + 2..).unwrap_or(&[]);
                Value::Text(if tag == TAG_TEXT_LANG { TAG_TEXT } else { TAG_NAME }, String::from_utf8_lossy(text).into_owned())
            }
            0x40..=0x5f => Value::Text(tag, String::from_utf8_lossy(data).into_owned()),
            TAG_UNSUPPORTED | TAG_UNKNOWN | TAG_NO_VALUE | 0x14..=0x1f => Value::Out(tag),
            _ => Value::Raw(tag, data.to_vec()),
        };
        Ok((tag, name, value))
    }

    /// The members of a collection, up to its end.
    fn collection(&mut self, depth: u32) -> Result<Vec<Attribute>, String> {
        if depth > MAX_DEPTH {
            return Err("bad IPP message: collections nested too deeply".into());
        }
        let mut members: Vec<Attribute> = Vec::new();
        loop {
            let (tag, _, value) = self.value()?;
            match tag {
                TAG_END_COLLECTION => return Ok(members),
                TAG_MEMBER_NAME => members.push(Attribute { name: value.as_str().unwrap_or("").to_string(), values: Vec::new() }),
                _ => {
                    let value = if tag == TAG_BEGIN_COLLECTION { Value::Collection(self.collection(depth + 1)?) } else { value };
                    members.last_mut().ok_or("bad IPP message: a collection value without a member name")?.values.push(value);
                }
            }
        }
    }
}

pub fn status_ok(code: u16) -> bool {
    code < 0x0100
}

/// The standard name of a status code, and what it means for the person printing.
pub fn status_text(code: u16) -> &'static str {
    match code {
        0x0000 => "successful-ok",
        0x0001 => "successful-ok-ignored-or-substituted-attributes",
        0x0002 => "successful-ok-conflicting-attributes",
        0x0400 => "the printer did not understand the request (client-error-bad-request)",
        0x0401 => "the printer refused the request (client-error-forbidden)",
        0x0402 => "the printer asks for a user name and password (client-error-not-authenticated)",
        0x0403 => "this user may not print here (client-error-not-authorized)",
        0x0404 => "the printer cannot do that now (client-error-not-possible)",
        0x0405 => "the printer gave up waiting for the document (client-error-timeout)",
        0x0406 => "no such job or printer (client-error-not-found)",
        0x0407 => "that job is gone (client-error-gone)",
        0x0408 => "the document is too large for the printer (client-error-request-entity-too-large)",
        0x040A => "the printer does not accept this kind of document (client-error-document-format-not-supported)",
        0x040B => "the printer does not support some of the options (client-error-attributes-or-values-not-supported)",
        0x040C => "the printer does not support this kind of address (client-error-uri-scheme-not-supported)",
        0x040E => "the options conflict (client-error-conflicting-attributes)",
        0x0411 => "the printer could not read the document (client-error-document-format-error)",
        0x0500 => "the printer had an internal error (server-error-internal-error)",
        0x0501 => "the printer does not support this operation (server-error-operation-not-supported)",
        0x0502 => "the printer's print service is not available (server-error-service-unavailable)",
        0x0503 => "the printer does not speak this IPP version (server-error-version-not-supported)",
        0x0504 => "the printer reports a device error (server-error-device-error)",
        0x0505 => "the printer has a temporary error, try again (server-error-temporary-error)",
        0x0506 => "the printer is not accepting jobs (server-error-not-accepting-jobs)",
        0x0507 => "the printer is busy, try again later (server-error-busy)",
        0x0508 => "the job was cancelled (server-error-job-canceled)",
        _ if code >= 0x0500 => "the printer reported an error",
        _ => "the printer refused the request",
    }
}

/// `job-state` enum values.
pub fn job_state(n: i32) -> &'static str {
    match n {
        3 => "pending",
        4 => "held",
        5 => "printing",
        6 => "stopped",
        7 => "cancelled",
        8 => "aborted",
        9 => "completed",
        _ => "?",
    }
}

/// `printer-state` enum values.
pub fn printer_state(n: i32) -> &'static str {
    match n {
        3 => "idle",
        4 => "printing",
        5 => "stopped",
        _ => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_layout_matches_the_standard() {
        let mut m = Message::request(GET_PRINTER_ATTRIBUTES, 7, "ipp://p/ipp/print", "ann");
        m.add(OPERATION, Attribute::many("requested-attributes", vec![Value::keyword("printer-state"), Value::keyword("media-supported")]));
        let b = m.encode();
        // Version 2.0, operation 0x000B, request id 7, then the operation group.
        assert_eq!(&b[..9], &[2, 0, 0, 0x0b, 0, 0, 0, 7, OPERATION]);
        // First attribute: charset tag, name length 18, "attributes-charset", value "utf-8".
        assert_eq!(b[9], TAG_CHARSET);
        assert_eq!(&b[10..12], &[0, 18]);
        assert_eq!(&b[12..30], b"attributes-charset");
        assert_eq!(&b[30..32], &[0, 5]);
        assert_eq!(&b[32..37], b"utf-8");
        // The second value of a multi-valued attribute has an empty name.
        let tail = b"\x44\x00\x00\x00\x0fmedia-supported\x03";
        assert!(b.ends_with(tail), "{:?}", &b[b.len() - 30..]);
        assert_eq!(Message::decode(&b).unwrap(), m);
    }

    #[test]
    fn every_kind_of_value_round_trips() {
        let mut m = Message { version: (1, 1), code: 0x0001, request_id: 99, groups: Vec::new(), data: b"%PDF-1.4".to_vec() };
        m.add(OPERATION, Attribute::new("attributes-charset", Value::Text(TAG_CHARSET, "utf-8".into())));
        m.add(PRINTER, Attribute::new("printer-state", Value::Enum(3)));
        m.add(PRINTER, Attribute::new("color-supported", Value::Boolean(true)));
        m.add(PRINTER, Attribute::new("copies-supported", Value::Range(1, 99)));
        m.add(PRINTER, Attribute::many("pwg-raster-document-resolution-supported", vec![Value::Resolution(300, 300, 3), Value::Resolution(600, 600, 3)]));
        m.add(PRINTER, Attribute::new("queued-job-count", Value::Integer(-2)));
        m.add(PRINTER, Attribute::new("printer-alert", Value::Raw(TAG_OCTETS, vec![1, 2, 3])));
        m.add(PRINTER, Attribute::new("printer-geo-location", Value::Out(TAG_UNKNOWN)));
        let size = Value::Collection(vec![Attribute::new("x-dimension", Value::Integer(21000)), Attribute::new("y-dimension", Value::Integer(29700))]);
        m.add(PRINTER, Attribute::many("media-col-default", vec![Value::Collection(vec![Attribute::new("media-size", size), Attribute::new("media-type", Value::keyword("stationery"))])]));
        m.add(JOB, Attribute::new("job-id", Value::Integer(12)));
        let again = Message::decode(&m.encode()).unwrap();
        assert_eq!(again, m);
        assert_eq!(again.data, b"%PDF-1.4");
        assert_eq!(again.texts("pwg-raster-document-resolution-supported"), ["300dpi", "600dpi"]);
        assert_eq!(again.int("job-id"), Some(12));
    }

    #[test]
    fn language_tagged_text_and_bad_input() {
        // printer-info as textWithLanguage: "en" then "Office".
        let mut b = vec![2, 0, 0, 0, 0, 0, 0, 1, PRINTER, TAG_TEXT_LANG, 0, 12];
        b.extend(b"printer-info");
        b.extend([0, 12, 0, 2, b'e', b'n', 0, 6]);
        b.extend(b"Office");
        b.push(END);
        let m = Message::decode(&b).unwrap();
        assert_eq!(m.text("printer-info"), Some("Office"));
        // Cut anywhere, it is an error and never a panic.
        for n in 0..b.len() - 1 {
            assert!(Message::decode(&b[..n]).is_err(), "{}", n);
        }
        assert!(status_text(0x040A).contains("does not accept"));
    }

    #[test]
    fn deeply_nested_collections_are_refused() {
        let nested = |levels: usize| {
            let mut b = vec![2, 0, 0, 0, 0, 0, 0, 1, PRINTER, TAG_BEGIN_COLLECTION, 0, 1, b'c', 0, 0];
            for _ in 1..levels {
                b.extend([TAG_MEMBER_NAME, 0, 0, 0, 1, b'm', TAG_BEGIN_COLLECTION, 0, 0, 0, 0]);
            }
            for _ in 0..levels {
                b.extend([TAG_END_COLLECTION, 0, 0, 0, 0]);
            }
            b.push(END);
            b
        };
        assert!(Message::decode(&nested(MAX_DEPTH as usize)).is_ok());
        assert!(Message::decode(&nested(MAX_DEPTH as usize + 1)).unwrap_err().contains("too deeply"));
        assert!(Message::decode(&nested(100_000)).is_err());
    }
}
