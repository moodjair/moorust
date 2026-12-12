//! Printing without drivers to network printers that speak IPP Everywhere, AirPrint or
//! Mopria (nearly every network printer made since about 2013).
//!
//! It lives in the desktop's crate because drawing PDF pages for printers that do not
//! read PDF needs hayro, which the document viewer already carries: `/bin/print` is
//! another name for `/bin/desk`, so printing costs no second copy of the renderer.
//!
//! - `mdns`: finding printers on the local network
//! - `ipp`: the IPP message format; `client`: sending it over HTTP
//! - `job`: turning a file into something the printer takes
//! - `pdfwrite`: text to PDF; `raster`: PWG and Apple raster
//! - `cups`: a CUPS-compatible server for the programs in their own Debian
//! - `conf`: `/etc/printers.conf`; `cli`: the `print` command

pub mod cli;
pub mod client;
pub mod conf;
pub mod cups;
pub mod ipp;
pub mod job;
pub mod mdns;
pub mod pdfwrite;
pub mod raster;

use std::time::Duration;

/// Characters that must not reach a terminal or the screen from a printer or the network:
/// controls (escapes, line breaks) and the ones that reorder or break text.
pub fn hidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` without the `hidden` characters.
pub fn clean(text: &str) -> String {
    text.chars().filter(|&c| !hidden(c)).collect()
}

/// Where a printer address leads, short enough to show: "192.168.1.20", with the port when
/// it is not the usual one.
pub fn short_address(uri: &str) -> String {
    match client::parse_uri(uri) {
        Ok(a) => {
            let host = if a.host.contains(':') { format!("[{}]", a.host) } else { a.host };
            if a.port == 631 { host } else { format!("{}:{}", host, a.port) }
        }
        Err(_) => clean(uri),
    }
}

/// The row to select in a list of `choices`: the one selected before if it is still there,
/// else (with nothing selected before) the first saved printer. A found printer is only
/// ever selected by the person: anyone on the network can announce one.
pub fn preselect(choices: &[Choice], before: Option<&str>) -> Option<usize> {
    match before {
        Some(uri) => choices.iter().position(|c| c.uri == uri),
        None => choices.iter().position(|c| c.saved),
    }
}

/// The name printers show for whoever printed.
pub fn user() -> String {
    // SAFETY: plain getter.
    let uid = unsafe { libc::getuid() };
    moorust_users::all().into_iter().find(|u| u.uid == uid).map(|u| u.name).or_else(|| std::env::var("USER").ok()).unwrap_or_else(|| "user".into())
}

/// A printer someone can pick: saved ones by their name, found ones by what they call
/// themselves.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub name: String,
    pub uri: String,
    pub saved: bool,
    pub default: bool,
    /// From the network announcement, when found: model, colour, two-sided.
    pub model: String,
    pub color: Option<bool>,
    pub duplex: Option<bool>,
}

/// Saved printers first (the default on top), then those found that are not saved.
pub fn choices(conf: &conf::Conf, found: &[mdns::Found]) -> Vec<Choice> {
    let default = conf.default_printer().map(|(n, _)| n.to_string());
    let mut out: Vec<Choice> = conf
        .printers
        .iter()
        .map(|(name, uri)| {
            let seen = found.iter().find(|f| f.uri() == *uri);
            Choice {
                name: name.clone(),
                uri: uri.clone(),
                saved: true,
                default: default.as_deref() == Some(name),
                model: seen.map(|f| f.model().to_string()).unwrap_or_default(),
                color: seen.and_then(mdns::Found::color),
                duplex: seen.and_then(mdns::Found::duplex),
            }
        })
        .collect();
    out.sort_by_key(|c| !c.default);
    for f in found {
        let uri = f.uri();
        if !out.iter().any(|c| c.uri == uri) {
            out.push(Choice { name: f.name.clone(), uri, saved: false, default: false, model: f.model().into(), color: f.color(), duplex: f.duplex() });
        }
    }
    out
}

/// The saved printer `name` stands for: the exact name, or the only saved name it starts.
/// None when no saved name does; an error when several do.
fn saved_match<'a>(conf: &'a conf::Conf, name: &str) -> Result<Option<&'a (String, String)>, String> {
    if let Some(p) = conf.printers.iter().find(|(n, _)| n == name) {
        return Ok(Some(p));
    }
    let lower = name.to_lowercase();
    let hits: Vec<&(String, String)> = conf.printers.iter().filter(|(n, _)| !lower.is_empty() && n.to_lowercase().starts_with(&lower)).collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        many => Err(format!("{} saved printers match {}: {}", many.len(), name, many.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

/// The only found printer whose name starts with `name`.
fn found_match<'a>(found: &'a [mdns::Found], name: &str) -> Result<Option<&'a mdns::Found>, String> {
    let lower = name.to_lowercase();
    let hits: Vec<&mdns::Found> = found.iter().filter(|f| !lower.is_empty() && f.name.to_lowercase().starts_with(&lower)).collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        many => Err(format!(
            "{} printers match {}: {} (use the address instead)",
            many.len(),
            name,
            many.iter().map(|f| format!("{} at {}", f.name, short_address(&f.uri()))).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// What `-P` named: a saved printer, an address, or a printer found on the network by
/// (the start of) its name. None means the default. Saved printers come first, so that
/// nothing announced on the network can stand in for one.
pub fn target(name: Option<&str>) -> Result<(String, String), String> {
    let conf = conf::Conf::load();
    let Some(name) = name else {
        return conf.default_printer().map(|(n, u)| (n.to_string(), u.to_string())).ok_or_else(|| {
            "no default printer: find one with `print list`, then `print add NAME ADDRESS` and `print default NAME` (or use -P)".to_string()
        });
    };
    if let Some((n, uri)) = saved_match(&conf, name)? {
        return Ok((n.clone(), uri.clone()));
    }
    // A dotted word is a host name: it is not looked for among announced names.
    let host_name = name.contains('.') && !name.contains(char::is_whitespace);
    if name.contains("://") || name.parse::<std::net::IpAddr>().is_ok() || host_name {
        return Ok((name.into(), client::normalize(name)?));
    }
    let found = mdns::browse(Duration::from_secs(2))?;
    match found_match(&found, name)? {
        // The address goes along, so that the person sees where the document went.
        Some(f) => Ok((format!("{} (found at {})", f.name, short_address(&f.uri())), f.uri())),
        None => Err(format!("no printer called {} (saved printers: {}; see `print list`)", name, conf.printers.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

/// The text of the test page for a printer.
pub fn test_page_lines(name: &str, uri: &str, info: &client::Info) -> Vec<String> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    vec![
        format!("Printer:   {}", name),
        format!("Address:   {}", uri),
        format!("Model:     {}", info.model()),
        format!("Formats:   {}", info.formats().join(", ")),
        format!("Paper:     {}", info.media_default().unwrap_or_else(|| "?".into())),
        format!("Colour:    {}    Two-sided: {}", if info.color() { "yes" } else { "no" }, if info.duplex() { "yes" } else { "no" }),
        format!("Sent by:   {} on {}", user(), host.trim()),
        String::new(),
        "If the frame below is complete and the colours are clean,".into(),
        "the printer works with MooRust.".into(),
    ]
}

/// Print a test page; returns the job number.
pub fn test_page(name: &str, uri: &str) -> Result<i32, String> {
    let me = user();
    let info = client::printer_info(uri, &me)?;
    let size = info.media_default().and_then(|m| raster::media_size(&m)).unwrap_or((595.28, 841.89));
    let pdf = pdfwrite::test_page(&test_page_lines(name, uri, &info), size);
    let p = job::prepare(pdf, "MooRust test page", &info, &job::Choices::default())?;
    client::print_job(uri, &me, "MooRust test page", &p.format, &p.data, &p.options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(name: &str, last: u8) -> mdns::Found {
        mdns::Found { name: name.into(), address: Some(std::net::Ipv4Addr::new(10, 0, 0, last)), port: 631, ..Default::default() }
    }

    #[test]
    fn only_saved_printers_are_preselected() {
        let none = conf::Conf::default();
        let list = choices(&none, &[found("Evil", 6)]);
        assert_eq!(preselect(&list, None), None);
        assert_eq!(preselect(&list, Some(&list[0].uri)), Some(0));
        let mut saved = none.clone();
        saved.add("office", "ipp://10.0.0.2:631/ipp/print").unwrap();
        let list = choices(&saved, &[found("Evil", 6)]);
        assert_eq!(preselect(&list, None), Some(0));
        // A chosen printer that is gone does not turn into another one.
        assert_eq!(preselect(&list, Some("ipp://10.0.0.9:631/ipp/print")), None);
    }

    #[test]
    fn prefixes_are_unambiguous_and_saved_names_come_first() {
        let mut c = conf::Conf::default();
        c.add("office", "ipp://a/").unwrap();
        c.add("office-2", "ipp://b/").unwrap();
        c.add("lab", "ipp://c/").unwrap();
        assert_eq!(saved_match(&c, "office").unwrap().unwrap().1, "ipp://a/");
        assert_eq!(saved_match(&c, "La").unwrap().unwrap().0, "lab");
        assert!(saved_match(&c, "off").unwrap_err().contains("office-2"));
        assert_eq!(saved_match(&c, "zz").unwrap(), None);
        assert_eq!(saved_match(&c, "").unwrap(), None);
        let two = [found("Laser", 1), found("Laser", 2)];
        let error = found_match(&two, "las").unwrap_err();
        assert!(error.contains("10.0.0.1") && error.contains("10.0.0.2"), "{}", error);
        assert_eq!(found_match(&two[..1], "las").unwrap(), Some(&two[0]));
        assert_eq!(found_match(&two, "").unwrap(), None);
    }

    #[test]
    fn short_addresses_and_cleaning() {
        assert_eq!(short_address("ipp://10.0.0.2:631/ipp/print"), "10.0.0.2");
        assert_eq!(short_address("ipps://10.0.0.2:443/ipp/print"), "10.0.0.2:443");
        assert_eq!(clean("a\u{1b}[2J\r\n\u{9b}\u{202e}b \u{e9}"), "a[2Jb \u{e9}");
    }
}
