//! `box`: run programs from their own root filesystem, with resource limits.
//!
//! This isolates files and processes. It is NOT a security boundary against hostile
//! code: containers run as root, share the host network, and have no seccomp filter.

mod image;
mod run;

const USAGE: &str = "usage:
  box import NAME FILE.tar[.gz] | -      create a container from a root filesystem
  box list | remove NAME
  box run [options] NAME [command [args...]]
      --memory SIZE    for example 256M or 2G
      --cpus N         for example 0.5 or 2
      --pids N         maximum number of processes
      --env K=V        may be repeated
      --volume HOST:INSIDE   make a host directory visible
      --dir DIR        working directory inside

examples:
  box import alpine alpine-minirootfs.tar.gz       (download the tar.gz once, reuse it)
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
