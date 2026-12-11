//! What a setuid program must not take over from its caller, and what it must not hand on.

use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// When each caller may try a password again (root only; gone after a reboot).
pub const ATTEMPTS: &str = "/run/su-auth";
const DELAY: Duration = Duration::from_secs(2);

/// Ordinary limits instead of the caller's: with `ulimit -f 0` or a handful of open files
/// a program run through sudo would leave system files half written. Also the umask.
pub fn reset_limits() {
    const ANY: libc::rlim_t = libc::RLIM_INFINITY;
    let limits = [
        (libc::RLIMIT_FSIZE, ANY, ANY),
        (libc::RLIMIT_CPU, ANY, ANY),
        (libc::RLIMIT_DATA, ANY, ANY),
        (libc::RLIMIT_AS, ANY, ANY),
        (libc::RLIMIT_NPROC, ANY, ANY),
        (libc::RLIMIT_STACK, 8 << 20, ANY),
        (libc::RLIMIT_NOFILE, 1024, 4096),
        (libc::RLIMIT_CORE, 0, ANY),
    ];
    for (which, soft, hard) in limits {
        let limit = libc::rlimit { rlim_cur: soft, rlim_max: hard };
        // SAFETY: a valid struct. Raising can be refused in a container; the old one stays.
        unsafe { libc::setrlimit(which, &limit) };
    }
    // SAFETY: umask cannot fail. What the caller already withholds stays withheld.
    unsafe {
        let old = libc::umask(0o077);
        libc::umask(old | 0o022);
    }
}

/// Between fork and exec (so only system calls): no blocked signals, default handling of
/// those that would upset the command, and no descriptors of the caller above 2.
/// SIGHUP, SIGINT and SIGQUIT stay as they were, for `nohup` and background jobs.
pub fn clean_process() -> io::Result<()> {
    // SAFETY: plain system calls on local data.
    unsafe {
        for signal in [libc::SIGALRM, libc::SIGCHLD, libc::SIGPIPE, libc::SIGTERM, libc::SIGXCPU, libc::SIGXFSZ] {
            libc::signal(signal, libc::SIG_DFL);
        }
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        // Closed at exec, not now: the standard library reports a failed exec on one.
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
        if libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

const AUDIT_X86_64: u32 = 0xc000_003e;
const AUDIT_I386: u32 = 0x4000_0003;
/// Set in the call number by the x32 ABI.
const X32: u32 = 0x4000_0000;

/// A seccomp program refusing the ioctls that put input into a terminal: TIOCSTI, and
/// TIOCLINUX (paste on the console). It stays with every descendant.
pub fn terminal_filter() -> Vec<libc::sock_filter> {
    let op = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter { code: code as u16, jt, jf, k };
    let load = |offset| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0);
    let equal = |k, jt, jf| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, k, jt, jf);
    let ret = |k| op(libc::BPF_RET | libc::BPF_K, k, 0, 0);
    // Offsets in struct seccomp_data: nr 0, arch 4, args[1] 24.
    // The number on each line is the instruction's index; jumps count from the next one.
    vec![
        load(4),                       // 0
        equal(AUDIT_X86_64, 0, 3),     // 1: else 5
        load(0),                       // 2
        // x32 has other numbers; nothing here uses it.
        op(libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K, X32, 7, 0), // 3: refuse
        equal(libc::SYS_ioctl as u32, 3, 7), // 4: command (8) or allow
        // 32-bit programs: ioctl is 54. Any other architecture is refused.
        equal(AUDIT_I386, 0, 5),       // 5: else refuse
        load(0),                       // 6
        equal(54, 0, 4),               // 7: command or allow
        load(24),                      // 8: the command
        equal(libc::TIOCSTI as u32, 1, 0), // 9
        equal(libc::TIOCLINUX as u32, 0, 1), // 10
        ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32), // 11
        ret(libc::SECCOMP_RET_ALLOW),  // 12
    ]
}

/// Install `filter`. Needs CAP_SYS_ADMIN; without it (a container) the process gives up
/// gaining privileges for good instead, which the kernel accepts in its place.
pub fn install(filter: &[libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_ptr().cast_mut() };
    // SAFETY: the program and its instructions live across the call.
    let set = || unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program as *const libc::sock_fprog) };
    if set() == 0 {
        return Ok(());
    }
    // SAFETY: a flag of this process.
    if io::Error::last_os_error().raw_os_error() == Some(libc::EACCES) && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0 && set() == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

fn millis() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Run `verify` so that one user gets one wrong password per two seconds, however many
/// attempts run at once or are killed on the way: they queue on a lock, and the delay is
/// written down before the password is looked at.
pub fn throttled(dir: &Path, caller: u32, verify: impl FnOnce() -> bool) -> Result<bool, String> {
    let fail = |e: io::Error| format!("{}: {}", dir.display(), e);
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(fail(e)),
        _ => {}
    }
    let mut file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(dir.join(caller.to_string())).map_err(fail)?;
    // SAFETY: locking an open file; released when it is closed.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(fail(io::Error::last_os_error()));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(fail)?;
    let wait = text.trim().parse::<u64>().unwrap_or(0).saturating_sub(millis());
    std::thread::sleep(Duration::from_millis(wait).min(DELAY));
    let mut note = |until: u64| -> io::Result<()> {
        file.set_len(0)?;
        file.rewind()?;
        write!(file, "{}", until)
    };
    note(millis() + DELAY.as_millis() as u64).map_err(fail)?;
    let right = verify();
    if right {
        note(0).map_err(fail)?;
    } else {
        std::thread::sleep(DELAY);
    }
    Ok(right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Instant;

    /// Runs the filter as the kernel would.
    fn run(filter: &[libc::sock_filter], arch: u32, nr: u32, arg: u32) -> u32 {
        let (mut at, mut a) = (0usize, 0u32);
        loop {
            let i = &filter[at];
            at += 1;
            let code = i.code as u32;
            if code == libc::BPF_LD | libc::BPF_W | libc::BPF_ABS {
                a = match i.k {
                    0 => nr,
                    4 => arch,
                    24 => arg,
                    k => panic!("offset {}", k),
                };
            } else if code == libc::BPF_RET | libc::BPF_K {
                return i.k;
            } else if code == libc::BPF_JMP | libc::BPF_JA {
                at += i.k as usize;
            } else {
                let yes = if code == libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K { a == i.k } else { a >= i.k };
                at += if yes { i.jt } else { i.jf } as usize;
            }
        }
    }

    #[test]
    fn filter_refuses_only_terminal_injection() {
        let f = terminal_filter();
        let no = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        let yes = libc::SECCOMP_RET_ALLOW;
        let ioctl = libc::SYS_ioctl as u32;
        for (arch, call) in [(AUDIT_X86_64, ioctl), (AUDIT_I386, 54)] {
            assert_eq!(run(&f, arch, call, libc::TIOCSTI as u32), no);
            assert_eq!(run(&f, arch, call, libc::TIOCLINUX as u32), no);
            assert_eq!(run(&f, arch, call, libc::TIOCGWINSZ as u32), yes);
            assert_eq!(run(&f, arch, call + 1, libc::TIOCSTI as u32), yes);
        }
        assert_eq!(run(&f, AUDIT_X86_64, X32 | 514, libc::TIOCSTI as u32), no);
        assert_eq!(run(&f, 0xc000_00b7, 29, 0), no);
    }

    #[test]
    fn filter_loads_in_a_child() {
        // Without root this takes the no-new-privileges path; the child only is affected.
        let filter = terminal_filter();
        let mut command = Command::new("/bin/true");
        // SAFETY: only system calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                clean_process()?;
                install(&filter)?;
                // A pipe is no terminal: unfiltered this would say ENOTTY.
                let byte = b'x';
                if libc::ioctl(1, libc::TIOCSTI as _, &byte) == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
                    return Err(io::Error::other("TIOCSTI was not refused"));
                }
                Ok(())
            });
        }
        assert!(command.output().unwrap().status.success());
    }

    #[test]
    fn caller_descriptors_do_not_reach_the_command() {
        let file = fs::File::open("/dev/null").unwrap();
        // SAFETY: duplicating an open descriptor, without close-on-exec.
        let leaked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(leaked >= 100);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("test ! -e /proc/self/fd/{}", leaked)]);
        // SAFETY: only system calls between fork and exec.
        unsafe { command.pre_exec(clean_process) };
        assert!(command.status().unwrap().success());
        // SAFETY: closing what was opened above.
        unsafe { libc::close(leaked) };
    }

    #[test]
    fn wrong_passwords_are_slowed_even_if_killed() {
        let dir = std::env::temp_dir().join(format!("moorust-auth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let start = Instant::now();
        assert!(throttled(&dir, 1000, || true).unwrap());
        assert!(throttled(&dir, 1000, || true).unwrap());
        assert!(start.elapsed() < DELAY);
        // An attempt that never finishes leaves its delay behind.
        let killed = std::panic::catch_unwind(|| throttled(&dir, 1000, || panic!("killed")));
        assert!(killed.is_err());
        let start = Instant::now();
        assert!(throttled(&dir, 1000, || true).unwrap());
        assert!(start.elapsed() >= DELAY - Duration::from_millis(200));
        fs::remove_dir_all(&dir).unwrap();
    }
}
