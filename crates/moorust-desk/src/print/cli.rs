//! The `print` command (also `desk print`).

use std::io::Read;
use std::time::Duration;

use super::{client, conf::Conf, job, mdns, target, user};

pub const USAGE: &str = "usage:
  print [-P PRINTER] [-n COPIES] [--duplex] [--color|--mono] [--pages 1-3,5]
        [--media a4|letter|NAME] [--title TITLE] FILE...    print files (- reads standard input)
  print list [--wait SECONDS]       saved printers, and printers found on the network
  print add NAME ADDRESS            save a printer (ipp://HOST[:PORT]/ipp/print, or just HOST)
        [--replace]                 give a name already saved this address instead
  print remove NAME | default NAME
  print status [PRINTER]            state, paper and toner, what it accepts
  print jobs [PRINTER] [--done]     jobs waiting (or finished) on the printer
  print cancel [-P PRINTER] ID
  print test [PRINTER]              print a test page
PRINTER is a saved name, an address, or the start of a name `print list` shows.
Printers are kept in /etc/printers.conf. Network printers that speak IPP Everywhere,
AirPrint or Mopria need no driver. PDF, JPEG, PNG and plain text can be printed.";

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            println!("{}", USAGE);
            Ok(())
        }
        Some("list") => list(&args[1..]),
        Some("add") => match args[1..].iter().filter(|a| *a != "--replace").collect::<Vec<_>>().as_slice() {
            [name, address] => {
                let uri = client::normalize(address)?;
                let mut c = Conf::load();
                if args.iter().any(|a| a == "--replace") {
                    c.replace(name, &uri)?;
                } else {
                    c.add(name, &uri)?;
                }
                c.save()?;
                println!("print: added {} at {}", name, uri);
                Ok(())
            }
            _ => Err("usage: print add NAME ipp://HOST[:PORT]/ipp/print".into()),
        },
        Some("remove") => match &args[1..] {
            [name] => {
                let mut c = Conf::load();
                c.remove(name)?;
                c.save()?;
                println!("print: removed {}", name);
                Ok(())
            }
            _ => Err("usage: print remove NAME".into()),
        },
        Some("default") => match &args[1..] {
            [name] => {
                let mut c = Conf::load();
                if c.uri(name).is_none() {
                    return Err(format!("no saved printer called {} (print add NAME ADDRESS first)", name));
                }
                c.default = Some(name.clone());
                c.save()?;
                println!("print: {} is the default printer", name);
                Ok(())
            }
            [] => match Conf::load().default_printer() {
                Some((n, u)) => {
                    println!("{} {}", n, u);
                    Ok(())
                }
                None => Err("no default printer".into()),
            },
            _ => Err("usage: print default NAME".into()),
        },
        Some("status") => status(args.get(1).map(String::as_str)),
        Some("jobs") => {
            let done = args.iter().any(|a| a == "--done");
            let name = args[1..].iter().find(|a| !a.starts_with("--")).map(String::as_str);
            let (label, uri) = target(name)?;
            let jobs = client::get_jobs(&uri, &user(), done)?;
            if jobs.is_empty() {
                println!("{}: no {} jobs", label, if done { "finished" } else { "waiting" });
            }
            for j in jobs {
                let reasons = if j.reasons.is_empty() { String::new() } else { format!(" ({})", j.reasons.join(", ")) };
                println!("{:>6}  {:<10} {:<12} {}{}", j.id, j.state, j.user, j.name, reasons);
            }
            Ok(())
        }
        Some("cancel") => {
            let (printer, rest) = take_printer(&args[1..]);
            let [id] = rest.as_slice() else { return Err("usage: print cancel [-P PRINTER] ID".into()) };
            let id: i32 = id.parse().map_err(|_| format!("not a job number: {}", id))?;
            let (label, uri) = target(printer.as_deref())?;
            client::cancel_job(&uri, &user(), id)?;
            println!("print: cancelled job {} on {}", id, label);
            Ok(())
        }
        Some("test") => {
            let (label, uri) = target(args.get(1).map(String::as_str))?;
            let id = super::test_page(&label, &uri)?;
            println!("print: test page sent to {} (job {})", label, id);
            Ok(())
        }
        _ => print_files(args),
    }
}

/// `-P NAME` out of the arguments.
fn take_printer(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut printer = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-P" && i + 1 < args.len() {
            printer = Some(args[i + 1].clone());
            i += 2;
        } else if let Some(p) = args[i].strip_prefix("-P").filter(|p| !p.is_empty()) {
            printer = Some(p.to_string());
            i += 1;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    (printer, rest)
}

fn list(args: &[String]) -> Result<(), String> {
    let wait = match args {
        [flag, s] if flag == "--wait" => s.parse::<f32>().map_err(|_| "usage: print list [--wait SECONDS]")?,
        [] => 3.0,
        _ => return Err("usage: print list [--wait SECONDS]".into()),
    };
    let c = Conf::load();
    if !c.printers.is_empty() {
        println!("Saved printers:");
        let default = c.default_printer().map(|d| d.0.to_string());
        for (name, uri) in &c.printers {
            println!("  {}{:<16} {}", if default.as_deref() == Some(name) { "* " } else { "  " }, name, uri);
        }
    }
    eprintln!("Searching the network for {} seconds...", wait);
    let found = mdns::browse(Duration::from_secs_f32(wait.clamp(0.2, 30.0)))?;
    if found.is_empty() {
        println!("No printers answered. Is the printer on and on this network? A firewall must let the answers (UDP from port 5353) in.");
        println!("A printer can also be added by address: print add NAME ipp://ADDRESS/ipp/print");
        return Ok(());
    }
    println!("Found on the network:");
    for f in &found {
        let yes_no = |v: Option<bool>| v.map_or("?", |b| if b { "yes" } else { "no" });
        println!("  {}", f.name);
        println!("      address: {}", f.uri());
        if !f.model().is_empty() {
            println!("      model:   {}", f.model());
        }
        println!("      formats: {}", f.formats().join(", "));
        println!("      colour: {}  two-sided: {}", yes_no(f.color()), yes_no(f.duplex()));
    }
    println!("Save one with: print add NAME ADDRESS");
    Ok(())
}

fn status(name: Option<&str>) -> Result<(), String> {
    let (label, uri) = target(name)?;
    let info = client::printer_info(&uri, &user())?;
    println!("{}  {}", label, uri);
    println!("  model:    {}", info.model());
    let accepting = if info.accepting() { "accepting jobs" } else { "NOT accepting jobs" };
    let queued = info.0.int("queued-job-count").map(|n| format!(", {} queued", n)).unwrap_or_default();
    println!("  state:    {} ({}{})", info.state(), accepting, queued);
    let reasons = info.reasons();
    if !reasons.is_empty() {
        println!("  problems: {}", reasons.iter().map(|r| client::reason_text(r)).collect::<Vec<_>>().join(", "));
    }
    if let Some(m) = info.0.text("printer-state-message").filter(|m| !m.is_empty()) {
        println!("  message:  {}", m);
    }
    println!("  formats:  {}", info.formats().join(", "));
    println!("  paper:    {} (loaded: {})", info.media_default().unwrap_or_else(|| "?".into()), info.list("media-ready").join(", "));
    println!("  colour:   {}   two-sided: {}   copies: up to {}", if info.color() { "yes" } else { "no" }, if info.duplex() { "yes" } else { "no" }, info.max_copies());
    let supplies = info.supplies();
    if !supplies.is_empty() {
        println!("  supplies: {}", supplies.join(", "));
    }
    Ok(())
}

fn print_files(args: &[String]) -> Result<(), String> {
    let (printer, rest) = take_printer(args);
    let mut choices = job::Choices::default();
    let mut title = None;
    let mut files = Vec::new();
    let mut i = 0;
    let value = |i: usize, flag: &str| rest.get(i + 1).cloned().ok_or_else(|| format!("{} needs a value", flag));
    while i < rest.len() {
        match rest[i].as_str() {
            "-n" | "--copies" => {
                choices.copies = value(i, "-n")?.parse().ok().filter(|&n| (1..=999).contains(&n)).ok_or("copies: a number from 1 to 999")?;
                i += 1;
            }
            "--duplex" | "-2" => choices.duplex = true,
            "--color" | "--colour" => choices.color = Some(true),
            "--mono" | "--grey" | "--gray" => choices.color = Some(false),
            "--pages" => {
                choices.pages = job::parse_pages(&value(i, "--pages")?)?;
                i += 1;
            }
            "--media" => {
                choices.media = Some(value(i, "--media")?);
                i += 1;
            }
            "--title" => {
                title = Some(value(i, "--title")?);
                i += 1;
            }
            "-" => files.push("-".to_string()),
            flag if flag.starts_with('-') => return Err(format!("unknown option {}\n{}", flag, USAGE)),
            file => files.push(file.to_string()),
        }
        i += 1;
    }
    if files.is_empty() {
        return Err(format!("nothing to print\n{}", USAGE));
    }
    let (label, uri) = target(printer.as_deref())?;
    let me = user();
    let mut failed = false;
    for file in &files {
        let data = if file == "-" {
            let mut d = Vec::new();
            std::io::stdin().read_to_end(&mut d).map_err(|e| e.to_string())?;
            d
        } else {
            std::fs::read(file).map_err(|e| format!("{}: {}", file, e))?
        };
        let name = title.clone().unwrap_or_else(|| if file == "-" { "standard input".into() } else { file.rsplit('/').next().unwrap_or(file).to_string() });
        match job::submit(&uri, &me, &name, data, &choices) {
            Ok((jobs, notes)) => {
                for n in notes {
                    eprintln!("print: note: {}", n);
                }
                let ids: Vec<String> = jobs.iter().map(i32::to_string).collect();
                println!("print: {} sent to {} (job {})", name, label, ids.join(", "));
            }
            Err(e) => {
                eprintln!("print: {}: {}", name, e);
                failed = true;
            }
        }
    }
    if failed {
        Err("some files were not printed".into())
    } else {
        Ok(())
    }
}
