//! `netctl ntpdate`: set the clock once, with the shared client (`moorust-ntp`).

pub fn run_ntp(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: ntpdate [-q] [server...]";
    let mut dry_run = false;
    let mut servers = Vec::new();
    for a in args {
        match a.as_str() {
            "-q" | "--query" => dry_run = true,
            "-h" | "--help" => {
                println!("{}", USAGE);
                return Ok(());
            }
            s if s.starts_with('-') => return Err(format!("unknown option {}\n{}", s, USAGE)),
            s => servers.push(s.to_string()),
        }
    }
    // Without names: the servers of /etc/ntp.conf, like the time service. A conf that says
    // `server none` only switches off the background service, not a manual ntpdate.
    if servers.is_empty() {
        servers = moorust_ntp::configured_servers();
    }
    if servers.is_empty() {
        servers = vec![moorust_ntp::DEFAULT_SERVER.into()];
    }
    let reply = moorust_ntp::sync(&servers, !dry_run)?;
    let when = moorust_ntp::now() + if dry_run { reply.offset } else { 0.0 };
    println!(
        "[ntp] {} ({}) stratum={} offset={}ms delay={}ms -> {}{}",
        reply.server,
        reply.address.ip(),
        reply.stratum,
        (reply.offset * 1000.0).round() as i64,
        (reply.delay * 1000.0).round() as i64,
        moorust_ntp::format_utc(when as u64),
        if dry_run { " (dry-run)" } else { "" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_options_are_refused() {
        assert!(run_ntp(&["--bogus".into()]).unwrap_err().contains("usage: ntpdate"));
        assert!(run_ntp(&["-h".into()]).is_ok());
    }
}
