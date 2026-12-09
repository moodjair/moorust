//! Containers running in the background: `box run -d`, `box ps`, `box stop`, `box logs`.

use std::fs;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

use crate::image;

const RUN: &str = "/run/box";

pub fn pid_file(name: &str) -> PathBuf {
    PathBuf::from(RUN).join(format!("{}.pid", name))
}

pub fn log_file(name: &str) -> Result<PathBuf, String> {
    Ok(image::rootfs(name)?.with_file_name("box.log"))
}

/// The process behind a pid file, if it is still a running `box`.
fn alive(pid: i32) -> bool {
    fs::read(format!("/proc/{}/cmdline", pid))
        .map(|c| String::from_utf8_lossy(&c).contains("box"))
        .unwrap_or(false)
}

pub fn running(name: &str) -> Option<i32> {
    let pid: i32 = fs::read_to_string(pid_file(name)).ok()?.trim().parse().ok()?;
    alive(pid).then_some(pid)
}

pub fn ps() -> Result<(), String> {
    println!("{:<20} {:>7}  {:>8}  COMMAND", "NAME", "PID", "UPTIME");
    let mut names: Vec<String> = fs::read_dir(RUN)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|f| f.strip_suffix(".pid").map(str::to_string))
        .collect();
    names.sort();
    for name in names {
        let Some(pid) = running(&name) else {
            // Left over from a crash or power loss.
            let _ = fs::remove_file(pid_file(&name));
            continue;
        };
        let command = fs::read(format!("/proc/{}/cmdline", pid))
            .map(|c| {
                String::from_utf8_lossy(&c)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let uptime = fs::metadata(pid_file(&name))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| {
                let s = d.as_secs();
                format!("{}h{:02}m{:02}s", s / 3600, s / 60 % 60, s % 60)
            })
            .unwrap_or_default();
        println!("{:<20} {:>7}  {:>8}  {}", name, pid, uptime, command);
    }
    Ok(())
}

pub fn stop(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("usage: box stop NAME".into());
    };
    let Some(pid) = running(name) else {
        return Err(format!("'{}' is not running", name));
    };
    // SAFETY: signalling a process we found through its pid file.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..100 {
        if !alive(pid) {
            println!("box: {} stopped", name);
            return Ok(());
        }
        sleep(Duration::from_millis(100));
    }
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    sleep(Duration::from_millis(300));
    println!("box: {} killed (it ignored the request to stop)", name);
    Ok(())
}

pub fn logs(args: &[String]) -> Result<(), String> {
    let [name] = args else {
        return Err("usage: box logs NAME".into());
    };
    let path = log_file(name)?;
    let text = fs::read(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
    use std::io::Write;
    let _ = std::io::stdout().write_all(&text);
    Ok(())
}
