//! The browser's own pages (new tab, history, downloads, bookmarks, settings), made as
//! `data:` addresses. Their buttons are links to https://moorust.invalid/..., which the
//! browser catches before anything is fetched.

use url::Url;

use crate::library;
use crate::logic::{self, escape, ENGINES, INTERNAL_HOST};

/// The names typed or shown in the address bar for each page.
pub const NAMES: [&str; 5] = ["about:newtab", "about:history", "about:downloads", "about:bookmarks", "about:settings"];

const STYLE: &str = "<meta charset=utf-8><meta name=color-scheme content=dark><style>
body{background:#2b2b2b;color:#dadada;font-family:sans-serif;margin:0;padding:32px 48px}
a{color:#a9c48c;text-decoration:none}a:hover{text-decoration:underline}
h1{font-weight:normal;font-size:26px;margin:0 0 20px}
.card{background:#383838;border-radius:10px;padding:6px 18px;margin:0 0 14px;max-width:860px}
.row{display:flex;align-items:center;padding:10px 0;border-bottom:1px solid #444}
.row:last-child{border-bottom:none}
.row .t{flex:1;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
.row small{color:#9d9d9d;display:block;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
.btn{background:#474747;color:#dadada;border-radius:6px;padding:6px 14px;border:0;font-size:14px}
.btn.green{background:#6f8f57;color:#fff}
.empty{color:#9d9d9d;padding:18px 0}
input,select{background:#2a2a2a;color:#dadada;border:1px solid #555;border-radius:6px;padding:7px;font-size:14px}
label{display:block;margin:14px 0 6px;color:#9d9d9d}
.side{position:fixed;left:0;top:0;bottom:0;width:190px;background:#303030;padding-top:30px}
.side a{display:block;padding:10px 26px;color:#dadada}.side a.on{background:#5f7550;border-radius:0 20px 20px 0}
.main{margin-left:200px}
</style>";

fn action(path: &str) -> String {
    format!("https://{}/{}", INTERNAL_HOST, path)
}

/// A page from its HTML.
fn page(html: &str) -> Url {
    let encoded: String = html
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) })
        .collect();
    Url::parse(&format!("data:text/html;charset=utf-8,{}", encoded)).expect("a data address")
}

fn side(on: &str) -> String {
    let mut out = String::from("<div class=side>");
    for (name, label) in [("history", "History"), ("downloads", "Downloads"), ("bookmarks", "Bookmarks"), ("settings", "Settings")] {
        out += &format!("<a href=\"{}\"{}>{}</a>", action(&format!("open?page={}", name)), if name == on { " class=on" } else { "" }, label);
    }
    out + "</div><div class=main>"
}

/// The page for one of NAMES, made now.
pub fn make(name: &str) -> Option<Url> {
    Some(match name {
        "about:newtab" => new_tab(),
        "about:history" => history(),
        "about:downloads" => downloads(),
        "about:bookmarks" => bookmarks(),
        "about:settings" => settings(),
        _ => return None,
    })
}

fn initial(title: &str, url: &str) -> char {
    let host = logic::display(url).0;
    title.chars().chain(host.chars()).find(|c| c.is_alphanumeric()).unwrap_or('?').to_ascii_uppercase()
}

pub fn new_tab() -> Url {
    let engine = library::setting("engine", ENGINES[0].0);
    let mut html = format!(
        "{}<title>New Tab</title><style>
body{{padding-top:12vh;text-align:center}}
.logo{{font-size:40px;color:#dadada;margin-bottom:26px;letter-spacing:1px}}.logo b{{color:#8fa876}}
form{{margin:0 auto 40px;max-width:560px}}
form input{{width:100%;box-sizing:border-box;border-radius:24px;padding:13px 22px;font-size:16px;background:#383838;border:1px solid #4a4a4a}}
.tiles{{display:flex;flex-wrap:wrap;justify-content:center;max-width:720px;margin:0 auto}}
.tile{{width:112px;margin:8px;padding:14px 4px;border-radius:10px;color:#dadada;display:block}}
.tile:hover{{background:#383838;text-decoration:none}}
.ic{{width:48px;height:48px;border-radius:24px;background:#474747;margin:0 auto 10px;line-height:48px;font-size:20px;color:#a9c48c;font-weight:bold}}
.tile span{{display:block;font-size:13px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}}
</style><div class=logo>Moo<b>Rust</b></div>
<form action=\"{}\" method=get><input name=q autofocus placeholder=\"Search {} or type a URL\"></form><div class=tiles>",
        STYLE,
        escape(logic::engine_url(&engine)),
        escape(&engine)
    );
    let sites = library::top_sites(8);
    for (url, title) in &sites {
        let name = if title.is_empty() { logic::display(url).0 } else { title.clone() };
        html += &format!("<a class=tile href=\"{}\"><div class=ic>{}</div><span>{}</span></a>", escape(url), initial(title, url), escape(&name));
    }
    if sites.is_empty() {
        html += "<p style='color:#9d9d9d'>The sites you visit most will appear here.</p>";
    }
    page(&(html + "</div>"))
}

fn history() -> Url {
    let mut html = format!("{}<title>History</title>{}<h1>History</h1><p><a class=btn href=\"{}\">Clear browsing history</a></p><div class=card>", STYLE, side("history"), action("clear-history"));
    let list = library::history();
    for (url, title) in list.iter().rev().take(300) {
        let name = if title.is_empty() { url } else { title };
        html += &format!("<div class=row><div class=t><a href=\"{}\">{}</a><small>{}</small></div></div>", escape(url), escape(name), escape(url));
    }
    if list.is_empty() {
        html += "<div class=empty>Pages you visit will appear here.</div>";
    }
    page(&(html + "</div></div>"))
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{} KB", b >> 10),
        b => format!("{} bytes", b),
    }
}

fn downloads() -> Url {
    let mut html = format!("{}<title>Downloads</title>{}<h1>Downloads</h1><p style='color:#9d9d9d'>Saved in your Downloads folder.</p><div class=card>", STYLE, side("downloads"));
    let list = library::downloaded();
    for (name, bytes) in &list {
        let file = format!("file:///downloads/{}", name.replace('%', "%25").replace('#', "%23").replace('?', "%3F"));
        html += &format!("<div class=row><div class=t><a href=\"{}\">{}</a><small>{}</small></div></div>", escape(&file), escape(name), size(*bytes));
    }
    if list.is_empty() {
        html += "<div class=empty>Files you download will appear here.</div>";
    }
    page(&(html + "</div></div>"))
}

fn bookmarks() -> Url {
    let mut html = format!("{}<title>Bookmarks</title>{}<h1>Bookmarks</h1><p style='color:#9d9d9d'>Ctrl+D bookmarks the page you are on.</p><div class=card>", STYLE, side("bookmarks"));
    let list = library::bookmarks();
    for (url, title) in &list {
        let name = if title.is_empty() { url } else { title };
        let remove = Url::parse_with_params(&action("unbookmark"), &[("u", url.as_str())]).map(|u| u.to_string()).unwrap_or_default();
        html += &format!(
            "<div class=row><div class=t><a href=\"{}\">{}</a><small>{}</small></div><a class=btn href=\"{}\">Remove</a></div>",
            escape(url),
            escape(name),
            escape(url),
            escape(&remove)
        );
    }
    if list.is_empty() {
        html += "<div class=empty>No bookmarks yet.</div>";
    }
    page(&(html + "</div></div>"))
}

fn settings() -> Url {
    let engine = library::setting("engine", ENGINES[0].0);
    let home = library::setting("home", "");
    let bar = library::setting("bar", "on");
    let mut html = format!(
        "{}<title>Settings</title>{}<h1>Settings</h1><form action=\"{}\" method=get><div class=card style='padding:6px 22px 20px'>
<label>Search engine used in the address bar</label><select name=engine>",
        STYLE,
        side("settings"),
        action("set")
    );
    for (name, _) in ENGINES {
        html += &format!("<option{}>{}</option>", if name == engine { " selected" } else { "" }, name);
    }
    html += &format!(
        "</select><label>Home page (empty: the new tab page)</label><input name=home size=50 value=\"{}\">
<label>Bookmarks bar</label><select name=bar><option value=on{}>Show</option><option value=off{}>Hide</option></select>
<p style='margin-top:22px'><button class='btn green' type=submit>Save</button></p></div></form>
<div class=card style='padding:14px 22px'><b>Privacy</b><p style='color:#9d9d9d'>History and the most visited sites are kept in your profile. Cookies stay until you clear them.</p>
<a class=btn href=\"{}\">Clear browsing history</a></div>
<div class=card style='padding:14px 22px'><b>About</b><p style='color:#9d9d9d'>MooRust Browser, built on the Servo engine.</p></div>",
        escape(&home),
        if bar == "on" { " selected" } else { "" },
        if bar == "off" { " selected" } else { "" },
        action("clear-history")
    );
    page(&(html + "</div>"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_addresses() {
        let u = page("<a href=\"x\">é</a>");
        assert!(u.as_str().starts_with("data:text/html;charset=utf-8,%3Ca"));
        assert!(!u.as_str().contains(' '));
        assert_eq!(initial("", "https://www.example.com/"), 'E');
        assert_eq!(size(2048), "2 KB");
    }
}
