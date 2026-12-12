//! HTML for the pages. Plain strings, escaped; no scripts but our one file.

pub const CSS: &str = include_str!("../static/app.css");
pub const JS: &str = include_str!("../static/app.js");

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() && c != '\n' && c != '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Text for a URL query value.
pub fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) }).collect()
}

pub const NAV: &[(&str, &str)] = &[("status", "Status"), ("network", "Network"), ("services", "Services"), ("software", "Software"), ("update", "Update"), ("backup", "Backup"), ("logs", "Logs"), ("power", "Power")];

/// A whole page. `flash` is `ok:text` or `err:text`.
pub fn page(title: &str, active: &str, csrf: &str, flash: Option<&str>, body: &str) -> String {
    let mut nav = String::new();
    for (id, label) in NAV {
        nav.push_str(&format!("<a href=\"/{}\"{}>{}</a>", id, if *id == active { " class=\"on\"" } else { "" }, label));
    }
    let flash = flash.map_or(String::new(), |f| {
        let (kind, text) = f.split_once(':').unwrap_or(("ok", f));
        format!("<div class=\"flash{}\">{}</div>", if kind == "err" { " err" } else { "" }, esc(text))
    });
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"color-scheme\" content=\"light dark\"><title>{t} - MooRust Web</title><link rel=\"stylesheet\" href=\"/static/app.css\"></head><body><header><b>MooRust</b><nav>{nav}</nav><form class=\"inline\" method=\"post\" action=\"/logout\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button class=\"plain\">Log out</button></form></header><main><h1>{t}</h1>{flash}{body}</main><script src=\"/static/app.js\"></script></body></html>",
        t = esc(title),
        nav = nav,
        csrf = esc(csrf),
        flash = flash,
        body = body
    )
}

pub fn login_page(csrf: &str, error: Option<&str>) -> String {
    let error = error.map_or(String::new(), |e| format!("<div class=\"flash err\">{}</div>", esc(e)));
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"color-scheme\" content=\"light dark\"><title>Log in - MooRust Web</title><link rel=\"stylesheet\" href=\"/static/app.css\"></head><body><main class=\"login\"><h1>MooRust Web</h1>{error}<form class=\"card\" method=\"post\" action=\"/login\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><label>Account<input name=\"user\" autocomplete=\"username\" autocapitalize=\"none\" required autofocus></label><label>Password<input type=\"password\" name=\"password\" autocomplete=\"current-password\" required></label><button>Log in</button></form><p class=\"mute\">Administrator accounts only.</p></main></body></html>",
        error = error,
        csrf = esc(csrf)
    )
}

pub fn bar(used: u64, total: u64) -> String {
    let pct = if total == 0 { 0 } else { (used.min(total) * 100 / total) as u32 };
    format!("<div class=\"bar\"><i{} style=\"width:{}%\"></i></div>", if pct >= 90 { " class=\"hot\"" } else { "" }, pct)
}

pub fn human(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut i) = (bytes as f64, 0);
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{} B", bytes) } else { format!("{:.1} {}", v, units[i]) }
}

pub fn duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 { format!("{} d {} h {} min", d, h, m) } else if h > 0 { format!("{} h {} min", h, m) } else { format!("{} min", m) }
}

/// The `key=value` lines of the helper's status.
pub fn pairs(text: &str) -> Vec<(&str, &str)> {
    text.lines().filter_map(|l| l.split_once('=')).collect()
}

/// The part of the Status page that is refreshed.
pub fn status_block(text: &str) -> String {
    let p = pairs(text);
    let get = |k: &str| p.iter().find(|(key, _)| *key == k).map_or("", |(_, v)| *v);
    let num = |k: &str| get(k).parse::<u64>().unwrap_or(0);
    let mut out = String::from("<div class=\"card\"><table>");
    let mut row = |k: &str, v: String| out.push_str(&format!("<tr><th>{}</th><td>{}</td></tr>", k, v));
    row("Computer", esc(get("hostname")));
    row("Kernel", esc(get("kernel")));
    row("Uptime", duration(num("uptime")));
    row("Load", esc(get("load")));
    row("Processor", format!("{} x {}", esc(get("cpus")), esc(get("cpu"))));
    let (total, avail) = (num("mem_total") * 1024, num("mem_available") * 1024);
    row("Memory", format!("{} of {} used {}", human(total.saturating_sub(avail)), human(total), bar(total.saturating_sub(avail), total)));
    let (st, sf) = (num("swap_total") * 1024, num("swap_free") * 1024);
    if st > 0 {
        row("Swap", format!("{} of {} used {}", human(st.saturating_sub(sf)), human(st), bar(st.saturating_sub(sf), st)));
    }
    for (k, v) in &p {
        if *k == "disk" {
            let f: Vec<&str> = v.split(' ').collect();
            if let [place, total, free] = f[..] {
                let (t, fr) = (total.parse().unwrap_or(0), free.parse().unwrap_or(0));
                row(&format!("Disk {}", esc(place)), format!("{} free of {} {}", human(fr), human(t), bar(t.saturating_sub(fr), t)));
            }
        }
    }
    for (k, v) in &p {
        if *k == "temp" {
            if let Some((milli, label)) = v.split_once(' ') {
                let c = milli.parse::<i64>().unwrap_or(0) as f64 / 1000.0;
                row(&format!("Temperature {}", esc(label)), format!("{:.1} &deg;C", c));
            }
        }
    }
    out.push_str("</table></div>");
    out
}

pub fn pre(text: &str) -> String {
    format!("<pre>{}</pre>", esc(text.trim_end()))
}

/// A form with a hidden CSRF token. `inline` makes it sit in a row of buttons.
pub fn form(action: &str, csrf: &str, inline: bool, fields: &str) -> String {
    format!("<form class=\"{}\" method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">{}</form>", if inline { "inline" } else { "row" }, action, esc(csrf), fields)
}

pub fn hidden(name: &str, value: &str) -> String {
    format!("<input type=\"hidden\" name=\"{}\" value=\"{}\">", name, esc(value))
}

pub const CONFIRM: &str = "<input type=\"password\" name=\"confirm\" placeholder=\"Your password\" autocomplete=\"current-password\" required>";

pub fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(esc("<script>alert('x')</script>&\""), "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;&amp;&quot;");
        assert_eq!(esc("a\x1b[31mb"), "a [31mb");
        assert_eq!(enc("a b/c&d"), "a%20b%2Fc%26d");
        assert_eq!(json_str("a\"b\\c\n\x01"), "\"a\\\"b\\\\c\\n\\u0001\"");
    }

    #[test]
    fn a_hostile_network_name_stays_text() {
        let html = page("Network", "network", "tok", Some("err:<img src=x onerror=alert(1)>"), &pre("<b>x</b>"));
        assert!(!html.contains("<img") && !html.contains("<b>x"));
        assert!(html.contains("&lt;img"));
    }

    #[test]
    fn numbers() {
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(12), "12 B");
        assert_eq!(duration(90061), "1 d 1 h 1 min");
        assert!(bar(95, 100).contains("hot") && !bar(10, 100).contains("hot"));
        assert!(bar(5, 0).contains("width:0%"));
    }

    #[test]
    fn status_block_renders() {
        let t = "hostname=moo\nkernel=7.0\nuptime=3700\nload=0.1 0.2 0.3\ncpus=2\ncpu=Xeon\nmem_total=2048\nmem_available=1024\nswap_total=0\nswap_free=0\ndisk=/ 1000000 500000\ntemp=45000 cpu\n";
        let h = status_block(t);
        for want in ["moo", "1 h 1 min", "45.0", "Disk /", "50%"] {
            assert!(h.contains(want), "{}", want);
        }
    }
}
