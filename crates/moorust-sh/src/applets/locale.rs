//! `locale`: what scripts and installers ask before deciding how to print text.
//!
//! MooRust has no locale files; every program is expected to speak UTF-8 and the
//! sessions set LANG=C.UTF-8. This prints what glibc's `locale` would for that
//! environment, so `locale charmap` says UTF-8 and checks like
//! `locale | grep UTF-8` pass.

use std::io::Write;

const CATEGORIES: &[&str] = &[
    "LC_CTYPE", "LC_NUMERIC", "LC_TIME", "LC_COLLATE", "LC_MONETARY", "LC_MESSAGES", "LC_PAPER",
    "LC_NAME", "LC_ADDRESS", "LC_TELEPHONE", "LC_MEASUREMENT", "LC_IDENTIFICATION",
];

/// The lines `locale` prints for an environment read through `var`.
fn report(var: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let set = |k: &str| var(k).filter(|v| !v.is_empty());
    let lang = set("LANG");
    let all = set("LC_ALL");
    let mut out = vec![format!("LANG={}", lang.clone().unwrap_or_default()), format!("LANGUAGE={}", var("LANGUAGE").unwrap_or_default())];
    for c in CATEGORIES {
        // Set ones print bare; inherited ones print in quotes, as glibc does.
        match (&all, set(c)) {
            (None, Some(v)) => out.push(format!("{}={}", c, v)),
            (Some(v), _) => out.push(format!("{}=\"{}\"", c, v)),
            (None, None) => out.push(format!("{}=\"{}\"", c, lang.as_deref().unwrap_or("C.UTF-8"))),
        }
    }
    out.push(format!("LC_ALL={}", all.unwrap_or_default()));
    out
}

/// The character set of the effective LC_CTYPE.
fn charmap(var: &dyn Fn(&str) -> Option<String>) -> &'static str {
    let set = |k: &str| var(k).filter(|v| !v.is_empty());
    let ctype = set("LC_ALL").or_else(|| set("LC_CTYPE")).or_else(|| set("LANG")).unwrap_or_else(|| "C.UTF-8".into());
    if matches!(ctype.as_str(), "C" | "POSIX") {
        "ANSI_X3.4-1968"
    } else {
        // Every other name means UTF-8 here: there are no other character sets.
        "UTF-8"
    }
}

pub fn locale(args: &[String]) -> Result<i32, String> {
    let var = |k: &str| std::env::var(k).ok();
    let lines: Vec<String> = match args.first().map(String::as_str) {
        None => report(&var),
        Some("-a" | "--all-locales") => vec!["C".into(), "C.UTF-8".into(), "C.utf8".into(), "POSIX".into()],
        Some("-m" | "--charmaps") => vec!["UTF-8".into()],
        Some("charmap") => vec![charmap(&var).into()],
        Some("-h" | "--help") => vec!["usage: locale [-a | -m | charmap]".into()],
        Some(other) => return Err(format!("unknown option or keyword '{}'", other)),
    };
    let mut out = std::io::stdout().lock();
    for l in lines {
        writeln!(out, "{}", l).map_err(|e| e.to_string())?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|p| p.0 == k).map(|p| p.1.to_string())
    }

    #[test]
    fn sessions_report_utf8() {
        let lines = report(&env(&[("LANG", "C.UTF-8")]));
        assert_eq!(lines[0], "LANG=C.UTF-8");
        assert_eq!(lines[2], "LC_CTYPE=\"C.UTF-8\"");
        assert_eq!(lines.last().unwrap(), "LC_ALL=");
        assert_eq!(lines.len(), 15);
        assert_eq!(charmap(&env(&[("LANG", "C.UTF-8")])), "UTF-8");
    }

    #[test]
    fn explicit_settings_win() {
        let lines = report(&env(&[("LANG", "C.UTF-8"), ("LC_TIME", "en_GB.UTF-8")]));
        assert!(lines.contains(&"LC_TIME=en_GB.UTF-8".to_string()));
        let lines = report(&env(&[("LC_ALL", "C")]));
        assert!(lines.contains(&"LC_CTYPE=\"C\"".to_string()));
        assert_eq!(charmap(&env(&[("LC_ALL", "C")])), "ANSI_X3.4-1968");
    }
}
