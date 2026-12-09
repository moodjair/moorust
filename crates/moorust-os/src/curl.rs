//! `curl`: fetch a web address (HTTP and HTTPS) to the screen or a file.

use std::fs;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: curl [options] URL
  -L            follow redirects           -o FILE   write to FILE
  -O            save under the remote name -s        silent
  -S            show errors when silent    -f        fail on HTTP errors (>= 400)
  -i            show response headers      -I        headers only (HEAD)
  -D FILE       write headers to FILE (- = screen)
  -v            show the request and the response headers (on stderr)
  -k            do not check the certificate
  -X METHOD     request method            -H 'N: V'  extra header (repeatable)
  -d DATA       send DATA (POST); @FILE reads it from a file
  -T FILE       upload FILE (PUT)         -u U:P     basic authentication
  -A AGENT      user agent                -e URL     referer
  -b 'a=b; c=d' send cookies
  -m SEC        give up after SEC seconds of waiting (also --connect-timeout)
  --retry N     try again N times on connection errors and HTTP 5xx
  -w FORMAT     print after the transfer: %{http_code} %{size_download} %{url_effective}
                %{content_type} %{time_total} %{num_redirects}, and \\n
  -V            show the version";

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `@file` means the contents of that file.
fn data_arg(text: &str) -> Result<Vec<u8>, String> {
    match text.strip_prefix('@') {
        Some(path) => fs::read(path).map_err(|e| format!("curl: {}: {}", path, e)),
        None => Ok(text.as_bytes().to_vec()),
    }
}

struct Settings {
    options: moorust_fetch::Options,
    out_file: Option<String>,
    remote_name: bool,
    silent: bool,
    show_error: bool,
    fail: bool,
    headers_too: bool,
    head_only: bool,
    verbose: bool,
    dump_headers: Option<String>,
    write_out: Option<String>,
    retries: u32,
    url: Option<String>,
}

fn parse(args: &[String]) -> Result<Option<Settings>, String> {
    let mut s = Settings {
        options: moorust_fetch::Options::new(),
        out_file: None,
        remote_name: false,
        silent: false,
        show_error: false,
        fail: false,
        headers_too: false,
        head_only: false,
        verbose: false,
        dump_headers: None,
        write_out: None,
        retries: 0,
        url: None,
    };
    s.options.max_redirects = 0;
    // Flags written together (-sSL) are taken apart first.
    let mut expanded: Vec<String> = Vec::new();
    for a in args {
        if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 && !expanded.last().is_some_and(|p| p == "-d" || p == "-H") {
            expanded.extend(a[1..].chars().map(|c| format!("-{}", c)));
        } else {
            expanded.push(a.clone());
        }
    }
    let mut it = expanded.iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().cloned().ok_or_else(|| format!("curl: option {} needs a value", flag));
        match a.as_str() {
            "-h" | "--help" => {
                println!("{}", USAGE);
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("curl (MooRust) with HTTP/1.1 and TLS (rustls)");
                return Ok(None);
            }
            "-L" | "--location" => s.options.max_redirects = 10,
            "-s" | "--silent" => s.silent = true,
            "-S" | "--show-error" => s.show_error = true,
            "-f" | "--fail" => s.fail = true,
            "-i" | "--include" => s.headers_too = true,
            "-v" | "--verbose" => s.verbose = true,
            "-I" | "--head" => {
                s.head_only = true;
                s.options.method = "HEAD".into();
            }
            "-k" | "--insecure" => s.options.verify = false,
            "-O" | "--remote-name" => s.remote_name = true,
            "-o" | "--output" => s.out_file = Some(value(a)?),
            "-D" | "--dump-header" => s.dump_headers = Some(value(a)?),
            "-w" | "--write-out" => s.write_out = Some(value(a)?),
            "-X" | "--request" => s.options.method = value(a)?,
            "-H" | "--header" => {
                let h = value(a)?;
                let (k, v) = h.split_once(':').ok_or("curl: a header needs the form 'Name: value'")?;
                s.options.headers.push((k.trim().into(), v.trim().into()));
            }
            "-d" | "--data" | "--data-binary" | "--data-raw" => {
                s.options.body = data_arg(&value(a)?)?;
                if s.options.method == "GET" {
                    s.options.method = "POST".into();
                }
                if !s.options.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                    s.options.headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
                }
            }
            "-T" | "--upload-file" => {
                let path = value(a)?;
                s.options.body = fs::read(&path).map_err(|e| format!("curl: {}: {}", path, e))?;
                if s.options.method == "GET" {
                    s.options.method = "PUT".into();
                }
            }
            "-u" | "--user" => s.options.headers.push(("Authorization".into(), format!("Basic {}", base64(value(a)?.as_bytes())))),
            "-A" | "--user-agent" => s.options.user_agent = value(a)?,
            "-e" | "--referer" => s.options.headers.push(("Referer".into(), value(a)?)),
            "-b" | "--cookie" => s.options.headers.push(("Cookie".into(), value(a)?)),
            "-m" | "--max-time" | "--connect-timeout" => {
                let secs: f64 = value(a)?.parse().map_err(|_| "curl: the time must be a number of seconds")?;
                s.options.timeout = Some(Duration::from_secs_f64(secs.max(0.1)));
            }
            "--retry" => s.retries = value(a)?.parse().map_err(|_| "curl: --retry needs a number")?,
            "--compressed" => {}
            o if o.starts_with('-') => return Err(format!("curl: unknown option {}\n{}", o, USAGE)),
            u => s.url = Some(u.to_string()),
        }
    }
    Ok(Some(s))
}

/// `%{name}` and `\n` in a -w format.
fn write_out(format: &str, fields: &[(&str, String)]) -> String {
    let mut out = String::new();
    let mut rest = format;
    while let Some(c) = rest.chars().next() {
        if let Some(tail) = rest.strip_prefix("%{") {
            if let Some(end) = tail.find('}') {
                let name = &tail[..end];
                out.push_str(&fields.iter().find(|f| f.0 == name).map_or(String::new(), |f| f.1.clone()));
                rest = &tail[end + 1..];
                continue;
            }
        }
        if let Some(tail) = rest.strip_prefix("\\n") {
            out.push('\n');
            rest = tail;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("\\t") {
            out.push('\t');
            rest = tail;
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

pub fn run(args: &[String]) -> Result<(), String> {
    let Some(s) = parse(args)? else {
        return Ok(());
    };
    let quiet_errors = s.silent && !s.show_error;
    match transfer(&s) {
        Err(_) if quiet_errors => std::process::exit(1),
        other => other,
    }
}

fn transfer(s: &Settings) -> Result<(), String> {
    let url = s.url.clone().ok_or(USAGE)?;
    let url = if url.contains("://") { url } else { format!("http://{}", url) };
    let started = Instant::now();
    let mut attempt = 0;
    let mut response = loop {
        if s.verbose {
            eprintln!("> {} {}", s.options.method, url);
            for (k, v) in &s.options.headers {
                eprintln!("> {}: {}", k, v);
            }
            eprintln!(">");
        }
        match moorust_fetch::request(&url, &s.options) {
            Ok(r) if r.status >= 500 && attempt < s.retries => {}
            Ok(r) => break r,
            Err(e) if attempt >= s.retries => return Err(format!("curl: {}", e)),
            Err(e) => {
                if !s.silent {
                    eprintln!("curl: {} (retrying)", e);
                }
            }
        }
        attempt += 1;
        std::thread::sleep(Duration::from_secs(1 << attempt.min(4)));
    };
    let head = response.head.replace("\r\n", "\n");
    if s.verbose {
        for line in head.lines() {
            eprintln!("< {}", line);
        }
    }
    if let Some(path) = &s.dump_headers {
        if path == "-" {
            print!("{}", head);
        } else {
            fs::write(path, &head).map_err(|e| format!("curl: {}: {}", path, e))?;
        }
    }
    if s.fail && response.status >= 400 {
        return Err(format!("curl: the server answered {}", response.status));
    }
    if (s.headers_too || s.head_only) && s.dump_headers.is_none() {
        print!("{}", head);
    }
    let content_type = response.header("content-type").unwrap_or("").to_string();
    let mut total = 0u64;
    if !s.head_only {
        let path = if s.remote_name {
            let name = response.url.path.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
            Some(if name.is_empty() { "index.html".to_string() } else { name.to_string() })
        } else {
            s.out_file.clone()
        };
        let mut sink: Box<dyn Write> = match &path {
            Some(p) => Box::new(fs::File::create(p).map_err(|e| format!("curl: {}: {}", p, e))?),
            None => Box::new(std::io::stdout().lock()),
        };
        let mut buf = vec![0u8; 65536];
        loop {
            let n = response.read(&mut buf).map_err(|e| format!("curl: {}", e))?;
            if n == 0 {
                break;
            }
            sink.write_all(&buf[..n]).map_err(|e| format!("curl: {}", e))?;
            total += n as u64;
        }
        sink.flush().map_err(|e| e.to_string())?;
        if let (Some(p), false) = (&path, s.silent) {
            eprintln!("curl: saved {} bytes to {}", total, p);
        }
    }
    if let Some(format) = &s.write_out {
        let fields = [
            ("http_code", response.status.to_string()),
            ("size_download", total.to_string()),
            ("url_effective", {
                let u = &response.url;
                format!("{}://{}:{}{}", if u.https { "https" } else { "http" }, u.host, u.port, u.path)
            }),
            ("content_type", content_type),
            ("time_total", format!("{:.3}", started.elapsed().as_secs_f64())),
            ("num_redirects", "0".to_string()),
        ];
        print!("{}", write_out(format, &fields));
        let _ = std::io::stdout().flush();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn write_out_formats() {
        let f = [("http_code", "200".to_string()), ("size_download", "12".to_string())];
        assert_eq!(write_out("%{http_code} %{size_download}\\n", &f), "200 12\n");
        assert_eq!(write_out("kode=%{http_code}%{nope}!", &f), "kode=200!");
    }

    #[test]
    fn options() {
        let s = parse(&v(&["-sSL", "-o", "x", "-m", "5", "--retry", "2", "-H", "A: b", "http://h/"])).unwrap().unwrap();
        assert!(s.silent && s.show_error && s.options.max_redirects == 10);
        assert_eq!(s.out_file.as_deref(), Some("x"));
        assert_eq!(s.options.timeout, Some(Duration::from_secs(5)));
        assert_eq!(s.retries, 2);
        assert_eq!(s.options.headers, vec![("A".to_string(), "b".to_string())]);
        assert!(parse(&v(&["--bogus"])).is_err());
        let d = parse(&v(&["-d", "a=1", "http://h/"])).unwrap().unwrap();
        assert_eq!(d.options.method, "POST");
        assert_eq!(base64(b"user:pw"), "dXNlcjpwdw==");
    }
}
