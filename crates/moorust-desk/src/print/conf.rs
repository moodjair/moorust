//! `/etc/printers.conf`: the printers people saved by name, and which one is the default.
//!
//! ```text
//! printer office ipp://192.168.1.20:631/ipp/print
//! default office
//! ```

use std::fs;

const PATH: &str = "/etc/printers.conf";

/// Tests (and anyone trying things out) can point at another file.
pub fn path() -> String {
    std::env::var("MOORUST_PRINTERS_CONF").unwrap_or_else(|_| PATH.into())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conf {
    pub printers: Vec<(String, String)>,
    pub default: Option<String>,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

impl Conf {
    pub fn parse(text: &str) -> Conf {
        let mut c = Conf::default();
        for line in text.lines().map(|l| l.split('#').next().unwrap_or("").trim()) {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("printer"), Some(name), Some(uri)) => c.printers.push((name.into(), uri.into())),
                (Some("default"), Some(name), None) => c.default = Some(name.into()),
                _ => {}
            }
        }
        c
    }

    pub fn render(&self) -> String {
        let mut out = String::from("# Printers (see: print help). printer NAME ADDRESS, default NAME\n");
        for (name, uri) in &self.printers {
            out += &format!("printer {} {}\n", name, uri);
        }
        if let Some(d) = &self.default {
            out += &format!("default {}\n", d);
        }
        out
    }

    pub fn load() -> Conf {
        Conf::parse(&fs::read_to_string(path()).unwrap_or_default())
    }

    pub fn save(&self) -> Result<(), String> {
        let p = path();
        fs::write(&p, self.render()).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                format!("{}: only an administrator can change the printers (try sudo)", p)
            } else {
                format!("{}: {}", p, e)
            }
        })
    }

    pub fn uri(&self, name: &str) -> Option<&str> {
        self.printers.iter().find(|(n, _)| n == name).map(|(_, u)| u.as_str())
    }

    /// The default printer: the one named so, or the only one there is.
    pub fn default_printer(&self) -> Option<(&str, &str)> {
        let name = self.default.as_deref().or(if self.printers.len() == 1 { Some(self.printers[0].0.as_str()) } else { None })?;
        self.uri(name).map(|u| (name, u))
    }

    /// Save a printer under a new name. A name in use is not given another address
    /// unasked: documents would go elsewhere without anyone noticing.
    pub fn add(&mut self, name: &str, uri: &str) -> Result<(), String> {
        if let Some(old) = self.uri(name).filter(|&old| old != uri) {
            return Err(format!("there is already a printer called {} (at {}): take another name, or remove it first", name, old));
        }
        self.replace(name, uri)
    }

    /// Save a printer, whether or not the name is in use.
    pub fn replace(&mut self, name: &str, uri: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("printer names: letters, digits, '-', '_' and '.'".into());
        }
        // A line break in the address would add lines of its own to the file.
        if uri.is_empty() || uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(format!("not a printer address: {:?}", uri));
        }
        match self.printers.iter_mut().find(|(n, _)| n == name) {
            Some(p) => p.1 = uri.into(),
            None => self.printers.push((name.into(), uri.into())),
        }
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        let before = self.printers.len();
        self.printers.retain(|(n, _)| n != name);
        if self.printers.len() == before {
            return Err(format!("no printer called {}", name));
        }
        if self.default.as_deref() == Some(name) {
            self.default = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let mut c = Conf::parse("# x\nprinter a ipp://1.2.3.4:631/ipp/print\nnonsense\n");
        assert_eq!(c.default_printer(), Some(("a", "ipp://1.2.3.4:631/ipp/print")));
        c.add("b", "ipp://b:631/ipp/print").unwrap();
        assert_eq!(c.default_printer(), None);
        c.default = Some("b".into());
        assert_eq!(Conf::parse(&c.render()), c);
        c.remove("b").unwrap();
        assert_eq!(c.default, None);
        assert!(c.remove("b").is_err());
        assert!(c.add("bad name", "x").is_err());
    }

    #[test]
    fn a_name_in_use_is_not_taken_over() {
        let mut c = Conf::default();
        c.add("office", "ipp://a/").unwrap();
        c.add("office", "ipp://a/").unwrap();
        assert!(c.add("office", "ipp://b/").unwrap_err().contains("already"));
        assert_eq!(c.uri("office"), Some("ipp://a/"));
        c.replace("office", "ipp://b/").unwrap();
        assert_eq!(c.printers, [("office".to_string(), "ipp://b/".to_string())]);
    }

    #[test]
    fn addresses_cannot_add_lines() {
        let mut c = Conf::default();
        for bad in ["", "ipp://p/\ndefault evil", "ipp://p/\r", "ipp://p/a b", "ipp://p/\u{1b}"] {
            assert!(c.add("a", bad).is_err(), "{:?}", bad);
        }
        assert_eq!(c, Conf::default());
    }
}
