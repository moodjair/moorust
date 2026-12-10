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
//! - `conf`: `/etc/printers.conf`; `cli`: the `print` command

pub mod cli;
pub mod client;
pub mod conf;
pub mod ipp;
pub mod job;
pub mod mdns;
pub mod pdfwrite;
pub mod raster;

use std::time::Duration;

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

/// What `-P` named: a saved printer, an address, or a printer found on the network by
/// (the start of) its name. None means the default.
pub fn target(name: Option<&str>) -> Result<(String, String), String> {
    let conf = conf::Conf::load();
    let Some(name) = name else {
        return conf.default_printer().map(|(n, u)| (n.to_string(), u.to_string())).ok_or_else(|| {
            "no default printer: find one with `print list`, then `print add NAME ADDRESS` and `print default NAME` (or use -P)".to_string()
        });
    };
    if let Some(uri) = conf.uri(name) {
        return Ok((name.into(), uri.into()));
    }
    if name.contains("://") || name.parse::<std::net::IpAddr>().is_ok() {
        return Ok((name.into(), client::normalize(name)?));
    }
    let found = mdns::browse(Duration::from_secs(2))?;
    let lower = name.to_lowercase();
    let hits: Vec<&mdns::Found> = found.iter().filter(|f| f.name.to_lowercase().starts_with(&lower)).collect();
    match hits.as_slice() {
        [one] => Ok((one.name.clone(), one.uri())),
        [] if name.contains('.') => Ok((name.into(), client::normalize(name)?)),
        [] => Err(format!("no printer called {} (saved printers: {}; see `print list`)", name, conf.printers.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(", "))),
        many => Err(format!("{} printers match {}: {}", many.len(), name, many.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", "))),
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
