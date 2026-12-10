//! What the browser decides without Servo: what an address bar entry means, which
//! suggestions to show, which tab comes next, and the page search script.

use url::Url;

/// Search engines: name, and the address the words are added to.
pub const ENGINES: [(&str, &str); 4] = [
    ("DuckDuckGo", "https://duckduckgo.com/html/"),
    ("Google", "https://www.google.com/search"),
    ("Bing", "https://www.bing.com/search"),
    ("Startpage", "https://www.startpage.com/do/search"),
];

/// Where actions of the browser's own pages go: never a real site.
pub const INTERNAL_HOST: &str = "moorust.invalid";

pub fn engine_url(name: &str) -> &'static str {
    ENGINES.iter().find(|e| e.0.eq_ignore_ascii_case(name)).map_or(ENGINES[0].1, |e| e.1)
}

pub fn search(words: &str, engine: &str) -> Option<Url> {
    Url::parse_with_params(engine_url(engine), &[("q", words.trim())]).ok()
}

/// Whether what was typed looks like an address rather than words to search for.
pub fn looks_like_address(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return false;
    }
    if text.contains("://") || text.starts_with("data:") || text.starts_with("about:") || text.starts_with("file:") {
        return true;
    }
    if text.starts_with("localhost") {
        return true;
    }
    let host = text.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty()).map_or(host, |(h, _)| h);
    // An IP address, or a name with a dot and letters after the last one.
    if host.split('.').count() == 4 && host.split('.').all(|p| p.parse::<u8>().is_ok()) {
        return true;
    }
    match host.rsplit_once('.') {
        Some((name, tld)) => !name.is_empty() && tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()),
        None => false,
    }
}

/// What was typed in the address bar: an address, or else a search.
pub fn address(text: &str, engine: &str) -> Option<Url> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if looks_like_address(text) {
        if text.contains("://") || text.starts_with("data:") || text.starts_with("about:") || text.starts_with("file:") {
            return Url::parse(text).ok();
        }
        let scheme = if text.starts_with("localhost") || text.split(['/', ':']).next().is_some_and(|h| h.split('.').all(|p| p.parse::<u8>().is_ok())) { "http" } else { "https" };
        return Url::parse(&format!("{}://{}", scheme, text)).ok();
    }
    search(text, engine)
}

/// An address as the bar shows it when not typing: no `https://`, no `www.`, no lone `/`.
pub fn display(url: &str) -> (String, String) {
    if url.starts_with("file:") || url.starts_with("data:") || url.starts_with("about:") {
        return (url.to_string(), String::new());
    }
    let (scheme, rest) = match url.split_once("://") {
        Some(("https", rest)) => ("", rest),
        Some((scheme, rest)) => (scheme, rest),
        None => ("", url),
    };
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = if path == "/" { "" } else { path };
    let host = if scheme.is_empty() { host.to_string() } else { format!("{}://{}", scheme, host) };
    (host, path.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Search,
    Address,
    Bookmark,
    History,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub kind: Kind,
    pub title: String,
    pub url: String,
}

/// What to offer under the address bar for `typed`: first the entry itself, then matching
/// bookmarks, then history (newest first), each address once.
pub fn suggestions(typed: &str, engine: &str, bookmarks: &[(String, String)], history: &[(String, String)], most: usize) -> Vec<Suggestion> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(url) = address(typed, engine) {
        let kind = if looks_like_address(typed) { Kind::Address } else { Kind::Search };
        let title = if kind == Kind::Search { format!("{} - Search {}", typed, engine) } else { typed.to_string() };
        out.push(Suggestion { kind, title, url: url.to_string() });
    }
    let needle = typed.to_lowercase();
    let hit = |(url, title): &(String, String)| {
        let short = display(url);
        format!("{}{}", short.0, short.1).to_lowercase().contains(&needle) || title.to_lowercase().contains(&needle)
    };
    let found = bookmarks.iter().filter(|e| hit(e)).map(|e| (Kind::Bookmark, e)).chain(history.iter().rev().filter(|e| hit(e)).map(|e| (Kind::History, e)));
    for (kind, (url, title)) in found {
        if out.len() >= most {
            break;
        }
        if out.iter().any(|s| s.url == *url) {
            continue;
        }
        out.push(Suggestion { kind, title: if title.is_empty() { url.clone() } else { title.clone() }, url: url.clone() });
    }
    out
}

/// The tab to show after tab `closed` goes, when `active` was showing; None when none is left.
pub fn after_close(active: usize, closed: usize, count: usize) -> Option<usize> {
    if count <= 1 {
        return None;
    }
    let left = count - 1;
    Some(if closed < active {
        active - 1
    } else if closed == active {
        // As Chrome: the one to the right, or the last.
        active.min(left - 1)
    } else {
        active
    })
}

/// Ctrl+Tab and Ctrl+Shift+Tab.
pub fn cycle(active: usize, count: usize, back: bool) -> usize {
    if count == 0 {
        return 0;
    }
    if back { (active + count - 1) % count } else { (active + 1) % count }
}

/// Ctrl+1 to Ctrl+8 pick that tab, Ctrl+9 the last.
pub fn numbered(n: usize, count: usize) -> Option<usize> {
    match n {
        9 if count > 0 => Some(count - 1),
        1..=8 if n <= count => Some(n - 1),
        _ => None,
    }
}

/// Zoom steps, as in Chrome.
pub const ZOOMS: [f32; 15] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];

pub fn zoom_step(now: f32, up: bool) -> f32 {
    if up {
        ZOOMS.iter().copied().find(|z| *z > now + 0.001).unwrap_or(ZOOMS[ZOOMS.len() - 1])
    } else {
        ZOOMS.iter().rev().copied().find(|z| *z < now - 0.001).unwrap_or(ZOOMS[0])
    }
}

/// A JavaScript string literal.
pub fn js_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Find in page: marks every match of `query`, moves `step` matches on (0 keeps the place,
/// for a new query that is the first) and answers "current/total". An empty query removes
/// the marks.
pub fn find_script(query: &str, step: i32) -> String {
    format!(
        r#"(function(q,d){{var w=window,K='__mooFind',st=w[K];
if(!st||st.q!==q){{if(st)st.els.forEach(function(m){{var p=m.parentNode;if(p){{p.replaceChild(document.createTextNode(m.textContent),m);p.normalize();}}}});
var els=[];if(q&&document.body){{var lq=q.toLowerCase(),tw=document.createTreeWalker(document.body,NodeFilter.SHOW_TEXT,null),nodes=[],n;
while((n=tw.nextNode())){{var t=n.parentNode?n.parentNode.nodeName:'';if(t!=='SCRIPT'&&t!=='STYLE'&&t!=='NOSCRIPT'&&t!=='TEXTAREA')nodes.push(n);}}
for(var i=0;i<nodes.length&&els.length<1000;i++){{var node=nodes[i],s=node.nodeValue,k=s.toLowerCase().indexOf(lq);
while(k>=0&&els.length<1000){{var hit=node.splitText(k);node=hit.splitText(q.length);var m=document.createElement('mark');
m.style.background='#d8c27e';m.style.color='#000';hit.parentNode.replaceChild(m,hit);m.appendChild(hit);els.push(m);
s=node.nodeValue;k=s.toLowerCase().indexOf(lq);}}}}}}
st=w[K]={{q:q,els:els,cur:-1}};if(d===0)d=1;}}
if(!st.els.length)return '0/0';if(st.cur>=0)st.els[st.cur].style.background='#d8c27e';
st.cur=((st.cur<0?(d>0?-1:0):st.cur)+d+st.els.length)%st.els.length;var e=st.els[st.cur];e.style.background='#f0a050';
e.scrollIntoView({{block:'center'}});return (st.cur+1)+'/'+st.els.length;}})({},{})"#,
        js_string(query),
        step
    )
}

/// One editable line: the address bar and the find field.
#[derive(Default, Clone, Debug)]
pub struct Line {
    pub text: Vec<char>,
    pub cursor: usize,
    /// Everything is selected: typing replaces it.
    pub all: bool,
}

impl Line {
    pub fn set(&mut self, text: &str, select: bool) {
        self.text = text.chars().collect();
        self.cursor = self.text.len();
        self.all = select && !self.text.is_empty();
    }

    pub fn string(&self) -> String {
        self.text.iter().collect()
    }

    pub fn insert(&mut self, s: &str) {
        if self.all {
            self.set("", false);
        }
        for c in s.chars().filter(|c| !c.is_control()) {
            self.text.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.all {
            return self.set("", false);
        }
        if self.cursor > 0 {
            self.cursor -= 1;
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.all {
            return self.set("", false);
        }
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if std::mem::take(&mut self.all) {
            self.cursor = 0;
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    pub fn right(&mut self) {
        self.all = false;
        self.cursor = (self.cursor + 1).min(self.text.len());
    }

    pub fn home(&mut self) {
        self.all = false;
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.all = false;
        self.cursor = self.text.len();
    }
}

/// HTML text.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A value from a query string.
pub fn query_value(url: &Url, key: &str) -> Option<String> {
    url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_searches() {
        let a = |t: &str| address(t, "DuckDuckGo").map(|u| u.to_string()).unwrap_or_default();
        assert_eq!(a("example.com"), "https://example.com/");
        assert_eq!(a("example.com/a b"), "https://duckduckgo.com/html/?q=example.com%2Fa+b");
        assert_eq!(a("http://x.org/p"), "http://x.org/p");
        assert_eq!(a("localhost:8080"), "http://localhost:8080/");
        assert_eq!(a("10.0.2.2:8000/page.html"), "http://10.0.2.2:8000/page.html");
        assert_eq!(a("rust programming"), "https://duckduckgo.com/html/?q=rust+programming");
        assert_eq!(a("hello"), "https://duckduckgo.com/html/?q=hello");
        assert_eq!(a("v1.2"), "https://duckduckgo.com/html/?q=v1.2");
        assert_eq!(a("about:blank"), "about:blank");
        assert_eq!(a(""), "");
        assert!(address("cats", "Google").unwrap().as_str().starts_with("https://www.google.com/search?q=cats"));
    }

    #[test]
    fn shown_address() {
        assert_eq!(display("https://www.example.com/"), ("example.com".into(), "".into()));
        assert_eq!(display("https://example.com/a/b?c"), ("example.com".into(), "/a/b?c".into()));
        assert_eq!(display("http://x.org/p"), ("http://x.org".into(), "/p".into()));
    }

    #[test]
    fn suggesting() {
        let marks = vec![("https://rust-lang.org/".to_string(), "Rust".to_string())];
        let history = vec![
            ("https://docs.rs/".to_string(), "Docs.rs".to_string()),
            ("https://rust-lang.org/".to_string(), "Rust".to_string()),
            ("https://crates.io/rust".to_string(), "crates".to_string()),
        ];
        let s = suggestions("rust", "DuckDuckGo", &marks, &history, 6);
        assert_eq!(s[0].kind, Kind::Search);
        assert_eq!(s[1].kind, Kind::Bookmark);
        assert_eq!(s[1].url, "https://rust-lang.org/");
        // The bookmark is not repeated from history; newest history first.
        assert_eq!(s.len(), 3);
        assert_eq!(s[2].url, "https://crates.io/rust");
        assert!(suggestions("  ", "DuckDuckGo", &marks, &history, 6).is_empty());
        assert_eq!(suggestions("r", "DuckDuckGo", &marks, &history, 2).len(), 2);
    }

    #[test]
    fn tabs() {
        assert_eq!(after_close(0, 0, 1), None);
        assert_eq!(after_close(2, 2, 3), Some(1));
        assert_eq!(after_close(1, 1, 3), Some(1));
        assert_eq!(after_close(2, 0, 3), Some(1));
        assert_eq!(after_close(0, 2, 3), Some(0));
        assert_eq!(cycle(2, 3, false), 0);
        assert_eq!(cycle(0, 3, true), 2);
        assert_eq!(numbered(9, 4), Some(3));
        assert_eq!(numbered(5, 4), None);
        assert_eq!(numbered(2, 4), Some(1));
    }

    #[test]
    fn zooming() {
        assert_eq!(zoom_step(1.0, true), 1.1);
        assert_eq!(zoom_step(1.0, false), 0.9);
        assert_eq!(zoom_step(3.0, true), 3.0);
        assert_eq!(zoom_step(0.25, false), 0.25);
    }

    #[test]
    fn editing() {
        let mut l = Line::default();
        l.set("https://x.org/", true);
        l.insert("ab");
        assert_eq!(l.string(), "ab");
        l.left();
        l.insert("c");
        assert_eq!(l.string(), "acb");
        l.home();
        l.delete();
        assert_eq!(l.string(), "cb");
        l.end();
        l.backspace();
        assert_eq!(l.string(), "c");
    }

    #[test]
    fn scripts() {
        assert_eq!(js_string("a\"b</script>\\"), "\"a\\\"b\\u003c/script>\\\\\"");
        assert!(find_script("x", 1).ends_with("(\"x\",1)"));
    }
}
