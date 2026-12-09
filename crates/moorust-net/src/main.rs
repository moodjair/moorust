mod dhcp;
mod dhcpd;
mod dnsfwd;
mod diag;
mod firewall;
mod ifconfig;
mod ip;
mod netconf;
mod nft;
mod nl;
mod ntp;
mod route;
mod router;
mod sockets;
mod telnet;
mod tools;

use std::env;
use std::path::Path;
use std::process;

use rtnetlink::{new_connection, Handle};

const PING_USAGE: &str =
    "usage: ping [-q] [-c count] [-i seconds] [-W timeout] [-w deadline] [-s size] [-t ttl] host";

fn run_ping_cli(args: &[String]) -> Result<(), String> {
    let mut host = None;
    let mut o = diag::PingOpts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(flag) = a.strip_prefix('-').filter(|f| !f.is_empty()) else {
            host = Some(a.as_str());
            continue;
        };
        if flag == "q" {
            o.quiet = true;
            continue;
        }
        let (name, attached) = flag.split_at(1);
        if !"ciWwst".contains(name) {
            return Err(format!("unknown option {}\n{}", a, PING_USAGE));
        }
        let value = match attached {
            "" => it.next().map(String::as_str),
            v => Some(v),
        };
        let number = value
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|n| (0.0..=1e9).contains(n))
            .ok_or_else(|| format!("-{} needs a number", name))?;
        let seconds = std::time::Duration::from_secs_f64(number);
        match name {
            "c" if number >= 1.0 => o.count = Some(number as u64),
            "i" => o.interval = seconds.max(std::time::Duration::from_millis(10)),
            "W" if number > 0.0 => o.timeout = seconds,
            "w" => o.deadline = Some(seconds),
            "s" if number <= 65000.0 => o.size = number as usize,
            "t" if (1.0..=255.0).contains(&number) => o.ttl = Some(number as u32),
            _ => return Err(format!("-{} value out of range", name)),
        }
    }
    diag::cmd_ping(host.ok_or_else(|| PING_USAGE.to_string())?, &o)
}

const HELP: &str = "\
MooRust network tools (run as `netctl <cmd>` or directly by name)

  show/set   ifconfig [if] [addr[/len]] [netmask M] [mtu N] [up|down]
             ip [-4|-6|-br|-s] addr|link|route|neigh ...
             route [-n] | route add|del ...
             arp [-n]    netstat [-tuln pa]    ss [-tulnp]    hostname [name]
  config     netctl set-ip <if> <cidr> [gw]   static address, written to /etc/network.conf
             netctl set-dhcp <if>             DHCP, written to /etc/network.conf
             netctl set-dns <ip>...           DNS servers, written to /etc/network.conf
             netctl save | apply              store live config / re-apply the file
             ifup <if> | ifdown <if>
             dhclient [-r] [if]               (netctl dhcp [renew|release] [if])
  router     router setup <wan> <lan> [cidr]    NAT + DHCP + DNS for the LAN
             router status | stop | start
  diagnose   ping [-c N] [-i S] host   traceroute [-n] [-m N] host    nslookup name
             wget [-q] [-O file] url    http url    telnet host [port]    nc ...
             ntpdate [-q] [server...]   (netctl ntp [-q] [server...])

Note: the root filesystem lives in RAM, so /etc/network.conf is lost on reboot.
Bake one into the image with NETWORK_CONF=file ./scripts/build-initramfs.sh";

/// Commands that work without a Netlink socket. `None` if `cmd` is not one of them.
fn run_plain(cmd: &str, args: &[String]) -> Option<Result<(), String>> {
    Some(match cmd {
        "ping" => run_ping_cli(args),
        "dns" | "nslookup" => match args.first() {
            Some(h) if matches!(h.as_str(), "help" | "-h" | "--help") => {
                println!("usage: nslookup <domain>");
                Ok(())
            }
            Some(h) => diag::cmd_dns(h),
            None => Err("usage: nslookup <domain>".into()),
        },
        "http" => match args.first() {
            Some(u) if matches!(u.as_str(), "help" | "-h" | "--help") => {
                println!("usage: http <http://host[:port][/path]>");
                Ok(())
            }
            Some(u) => diag::cmd_http(u),
            None => Err("usage: http <http://host[:port][/path]>".into()),
        },
        "telnet" => telnet::run_telnet_cli(args),
        "nc" => telnet::run_nc_cli(args),
        "ntp" | "ntpdate" => ntp::run_ntp(args),
        "firewall" => firewall::run(args),
        "wget" => tools::run_wget(args),
        "traceroute" => tools::run_traceroute(args),
        "hostname" => tools::run_hostname(args),
        "netstat" => sockets::run_netstat(args),
        "ss" => sockets::run_ss(args),
        "arp" => sockets::run_arp(args),
        "help" | "-h" | "--help" => {
            println!("{}", HELP);
            Ok(())
        }
        _ => return None,
    })
}

async fn run_netlink(h: &Handle, cmd: &str, args: &[String]) -> Result<(), String> {
    use netconf::{Config, Mode};

    let arg = |i: usize| args.get(i).map(String::as_str);
    match cmd {
        "ifconfig" => ifconfig::run(h, args).await,
        "ip" => ip::run(h, args).await,
        "router" => router::run(h, args).await,
        "route" => route::run(h, args).await,
        "addr" => ip::run(h, &["addr".to_string()]).await,
        "init" | "apply" => netconf::apply_all(h).await,
        "save" => netconf::save(h).await,
        "dhcp" => match arg(0) {
            Some("release") => netconf::release(h, arg(1).unwrap_or("eth0")).await,
            Some("renew") => netconf::dhcp_up(h, arg(1).unwrap_or("eth0")).await,
            other => netconf::dhcp_up(h, other.unwrap_or("eth0")).await,
        },
        "dhclient" => match arg(0) {
            Some("-r") => netconf::release(h, arg(1).unwrap_or("eth0")).await,
            other => netconf::dhcp_up(h, other.unwrap_or("eth0")).await,
        },
        "ifup" => {
            let name = arg(0).ok_or("usage: ifup <iface>")?;
            let mode = Config::load()?.iface(name).cloned();
            match mode {
                // `down` in the file only describes boot state; ifup still brings the link up.
                Some(Mode::Down) => {
                    let l = nl::find_link(h, name).await?;
                    nl::link_up(h, l.index).await
                }
                m => netconf::apply_iface(h, name, &m.unwrap_or(Mode::Dhcp)).await,
            }
        }
        "ifdown" => {
            let name = arg(0).ok_or("usage: ifdown <iface>")?;
            netconf::apply_iface(h, name, &Mode::Down).await
        }
        "set-ip" | "set-dhcp" => {
            let name = arg(0).ok_or("usage: netctl set-ip <if> <cidr> [gw] | set-dhcp <if>")?;
            let mode = if cmd == "set-dhcp" {
                Mode::Dhcp
            } else {
                let (addr, prefix) =
                    netconf::v4_cidr(arg(1).ok_or("usage: netctl set-ip <if> <cidr> [gw]")?)?;
                let gw = arg(2)
                    .map(|g| g.parse().map_err(|_| format!("invalid gateway '{}'", g)))
                    .transpose()?;
                Mode::Static {
                    addr,
                    prefix,
                    gw,
                    mtu: None,
                }
            };
            let mut cfg = Config::load()?;
            nl::find_link(h, name).await?;
            cfg.set_iface(name, mode.clone());
            // Store first: changing the address may cut the session that runs this command.
            cfg.store()?;
            netconf::apply_iface(h, name, &mode).await
        }
        "set-dns" => {
            let dns = args
                .iter()
                .map(|a| a.parse().map_err(|_| format!("invalid address '{}'", a)))
                .collect::<Result<Vec<std::net::Ipv4Addr>, _>>()?;
            if dns.is_empty() {
                return Err("usage: netctl set-dns <ip>...".into());
            }
            let mut cfg = Config::load()?;
            cfg.dns = dns;
            cfg.store()?;
            nl::write_resolv_conf(&cfg.dns);
            Ok(())
        }
        "up" => {
            let l = nl::find_link(h, arg(0).ok_or("usage: netctl up <iface>")?).await?;
            nl::link_up(h, l.index).await
        }
        "add" => match (arg(0), arg(1)) {
            (Some(iface), Some(cidr)) => {
                let l = nl::find_link(h, iface).await?;
                let (ip, prefix) = nl::parse_cidr(cidr)?;
                nl::add_addr(h, l.index, ip, prefix).await
            }
            _ => Err("usage: netctl add <iface> <ip/prefix>".into()),
        },
        other => Err(format!("unknown command '{}' (try 'netctl help')", other)),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Die quietly when a pipeline reader exits early (`netstat -a | head`).
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let mut args: Vec<String> = env::args().collect();
    let argv0 = if args.is_empty() {
        String::new()
    } else {
        args.remove(0)
    };
    let mut cmd = Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("netctl")
        .to_string();
    if cmd == "netctl" {
        cmd = if args.is_empty() {
            "addr".into()
        } else {
            args.remove(0)
        };
    }

    let res = match run_plain(&cmd, &args) {
        Some(r) => r,
        None => match new_connection() {
            Ok((conn, handle, _)) => {
                tokio::spawn(conn);
                run_netlink(&handle, &cmd, &args).await
            }
            Err(e) => Err(format!("netlink connect failed: {}", e)),
        },
    };

    if let Err(e) = res {
        eprintln!("{}: {}", cmd, e);
        process::exit(1);
    }
}
