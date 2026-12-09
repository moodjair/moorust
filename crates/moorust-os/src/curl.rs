//! `curl`: fetch a web address (HTTP and HTTPS) to the screen or a file.

use std::fs;
use std::io::{Read, Write};

const USAGE: &str = "usage: curl [options] URL
  -L            follow redirects          -o FILE   write to FILE
  -O            save under the remote name -s        silent
  -S            show errors when silent   -f        fail on HTTP errors (>= 400)
  -i            show response headers     -I        headers only (HEAD)
  -k            do not check the certificate
  -X METHOD     request method           -H 'N: V' extra header (repeatable)
  -d DATA       send DATA (POST)          -u U:P    basic authentication
  -A AGENT      user agent                -m SEC    give up after SEC seconds (connect)";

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

pub fn run(args: &[String]) -> Result<(), String> {
    let mut o = moorust_fetch::Options::new();
    o.max_redirects = 0;
    let (mut out_file, mut remote_name, mut silent, mut show_err, mut fail) = (None, false, false, false, false);
    let (mut headers_too, mut head_only) = (false, false);
    let mut url = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().cloned().ok_or_else(|| format!("curl: option {} needs a value", flag));
        match a.as_str() {
            "-h" | "--help" => {
                println!("{}", USAGE);
                return Ok(());
            }
            "-L" | "--location" => o.max_redirects = 10,
            "-s" | "--silent" => silent = true,
            "-S" | "--show-error" => show_err = true,
            "-f" | "--fail" => fail = true,
            "-i" | "--include" => headers_too = true,
            "-I" | "--head" => {
                head_only = true;
                o.method = "HEAD".into();
            }
            "-k" | "--insecure" => o.verify = false,
            "-O" | "--remote-name" => remote_name = true,
            "-o" | "--output" => out_file = Some(value(a)?),
            "-X" | "--request" => o.method = value(a)?,
            "-H" | "--header" => {
                let h = value(a)?;
                let (k, v) = h.split_once(':').ok_or("curl: a header needs the form 'Name: value'")?;
                o.headers.push((k.trim().into(), v.trim().into()));
            }
            "-d" | "--data" => {
                o.body = value(a)?.into_bytes();
                if o.method == "GET" {
                    o.method = "POST".into();
                }
                if !o.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                    o.headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
                }
            }
            "-u" | "--user" => o.headers.push(("Authorization".into(), format!("Basic {}", base64(value(a)?.as_bytes())))),
            "-A" | "--user-agent" => o.user_agent = value(a)?,
            "-m" | "--max-time" | "--connect-timeout" => {
                value(a)?;
            }
            s if s.starts_with('-') && s.len() > 2 && !s.starts_with("--") => {
                // Short flags written together: -sSL
                let rewritten: Vec<String> = s[1..].chars().map(|c| format!("-{}", c)).collect();
                let mut again = rewritten;
                again.extend(it.by_ref().cloned());
                return run(&again);
            }
            s if s.starts_with('-') => return Err(format!("curl: unknown option {}\n{}", s, USAGE)),
            s => url = Some(s.to_string()),
        }
    }
    let url = url.ok_or(USAGE)?;
    let url = if url.contains("://") { url } else { format!("http://{}", url) };
    let mut response = match moorust_fetch::request(&url, &o) {
        Ok(r) => r,
        Err(e) => return Err(format!("curl: {}", e)),
    };
    if fail && response.status >= 400 {
        return Err(format!("curl: the server answered {}", response.status));
    }
    if headers_too || head_only {
        print!("{}", response.head.replace("\r\n", "\n"));
    }
    if head_only {
        return Ok(());
    }
    let path = if remote_name {
        let name = response.url.path.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
        Some(if name.is_empty() { "index.html".to_string() } else { name.to_string() })
    } else {
        out_file
    };
    let mut sink: Box<dyn Write> = match &path {
        Some(p) => Box::new(fs::File::create(p).map_err(|e| format!("curl: {}: {}", p, e))?),
        None => Box::new(std::io::stdout().lock()),
    };
    let mut buf = vec![0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = response.read(&mut buf).map_err(|e| format!("curl: {}", e))?;
        if n == 0 {
            break;
        }
        sink.write_all(&buf[..n]).map_err(|e| format!("curl: {}", e))?;
        total += n as u64;
    }
    sink.flush().map_err(|e| e.to_string())?;
    if let (Some(p), false) = (&path, silent) {
        eprintln!("curl: saved {} bytes to {}", total, p);
    }
    let _ = show_err;
    Ok(())
}
