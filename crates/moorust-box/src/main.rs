//! `box`: run programs from their own root filesystem, with resource limits.
//!
//! This isolates files and processes. It is NOT a security boundary against hostile
//! code: containers run as root, share the host network, and have no seccomp filter.

mod image;
mod procs;
mod pull;
mod run;

const USAGE: &str = "usage:
  box import NAME FILE.tar[.gz] | -      create a container from a root filesystem
  box pull alpine [NAME]                 download the Alpine base (checked by SHA-256) and import it
  box list | remove NAME
  box run [options] NAME [command [args...]]
      -d, --detach     run in the background; output goes to box logs NAME
  box ps | stop NAME | logs NAME         running containers
      --memory SIZE    for example 256M or 2G
      --cpus N         for example 0.5 or 2
      --pids N         maximum number of processes
      --env K=V        may be repeated
      --volume HOST:INSIDE   make a host directory visible
      --dir DIR        working directory inside

examples:
  box pull alpine                                   (once; or box import NAME FILE.tar.gz)
  box run -d --memory 64M alpine /bin/sh -c 'while sleep 5; do date; done'
  box ps ; box logs alpine ; box stop alpine
  docker export CID | gzip | ssh moorust \"box import nginx -\"
  box run --memory 256M --cpus 0.5 alpine /bin/sh
  box run --volume /root/html:/usr/share/nginx/html nginx nginx -g 'daemon off;'
  box list | box remove nginx";

fn main() {
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        Some("import") => image::import(rest).map(|()| 0),
        None | Some("list") => image::list().map(|()| 0),
        Some("remove") => image::remove(rest).map(|()| 0),
        Some("pull" | "init") => pull::pull(rest).map(|()| 0),
        Some("ps") => procs::ps().map(|()| 0),
        Some("stop") => procs::stop(rest).map(|()| 0),
        Some("logs") => procs::logs(rest).map(|()| 0),
        Some("run") => run::run(rest),
        Some("help" | "-h" | "--help") => {
            println!("{}", USAGE);
            Ok(0)
        }
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("box: {}", e);
            std::process::exit(125);
        }
    }
}
