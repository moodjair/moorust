mod password;
mod accounts_cli;
mod input;
mod limits;
mod pty_shell;

use moorust_users as users;
mod ssh_config;
mod ssh_client;
mod scp;
mod sftp_client;
mod sftp_proto;
mod sftp_server;

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use russh::keys::ssh_encoding::bytes::Bytes;
use russh::keys::ssh_key::{PrivateKey, PublicKey};
use russh::keys::Algorithm;
use russh::server::{
    Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, Pty};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const HOST_KEY_PATH: &str = "/etc/ssh/ssh_host_ed25519_key";

/// How much a client may send on a channel before the window is opened again.
const WINDOW: u32 = 2 * 1024 * 1024;
/// Unread input per connection above which the window is no longer opened again.
const INPUT_SOFT: usize = 4 * 1024 * 1024;
/// More unread input than a client that respects its windows can cause: disconnect.
const INPUT_HARD: usize = 48 * 1024 * 1024;
/// Open channels per connection (each starts with its own window).
const MAX_CHANNELS: usize = 16;
/// Forwarded connections (`ssh -L`) open at once, for the whole server.
const MAX_FORWARDS: usize = 16;
static FORWARDS: AtomicUsize = AtomicUsize::new(0);

/// Where sshd listens and finds its files. The defaults are the real system; the options
/// exist so the tests can run a private sshd as an ordinary user on 127.0.0.1 (only whoever
/// starts sshd chooses them, so they grant nothing to anyone logging in).
struct Options {
    listen: String,
    port: u16,
    host_key: String,
    /// Accounts from this passwd-style file instead of /etc/passwd.
    passwd: Option<String>,
    log: String,
    /// Put in front of PATH for commands (so the tests find our own `scp`).
    path_prefix: Option<String>,
}

static OPTIONS: OnceLock<Options> = OnceLock::new();

fn options() -> &'static Options {
    OPTIONS.get_or_init(|| Options {
        listen: "0.0.0.0".into(),
        port: 22,
        host_key: HOST_KEY_PATH.into(),
        passwd: None,
        log: "/var/log/sshd.log".into(),
        path_prefix: None,
    })
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        listen: "0.0.0.0".into(),
        port: 22,
        host_key: HOST_KEY_PATH.into(),
        passwd: None,
        log: "/var/log/sshd.log".into(),
        path_prefix: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{} needs a value", a));
        match a.as_str() {
            "-p" | "--port" => o.port = value()?.parse().map_err(|_| "bad port".to_string())?,
            "-b" | "--listen" => o.listen = value()?,
            "-h" | "--host-key" => o.host_key = value()?,
            "--passwd" => o.passwd = Some(value()?),
            "--log" => o.log = value()?,
            "--path" => o.path_prefix = Some(value()?),
            "--help" => {
                return Err("usage: sshd [-p PORT] [-b ADDRESS] [-h HOST_KEY] [--log FILE] [--passwd FILE] [--path DIR]".into())
            }
            other => return Err(format!("unknown option {}", other)),
        }
    }
    Ok(o)
}

/// The account of someone logging in (from --passwd when given, normally /etc/passwd).
fn account(name: &str) -> Option<users::User> {
    match &options().passwd {
        Some(file) => users::parse(&fs::read_to_string(file).ok()?).into_iter().find(|u| u.name == name),
        None => users::lookup(name),
    }
}

fn load_authorized_keys(user: &users::User) -> Vec<PublicKey> {
    let contents: String = users::authorized_keys(user).into_iter().map(|s| s + "\n").collect();
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| PublicKey::from_openssh(line).ok())
        .collect()
}

fn is_key_authorized(user: &str, candidate: &PublicKey) -> bool {
    account(user).is_some_and(|u| load_authorized_keys(&u)
        .iter()
        .any(|k| k.key_data() == candidate.key_data()))
}

fn load_or_generate_host_key() -> PrivateKey {
    let path = options().host_key.as_str();
    if let Ok(pem) = fs::read_to_string(path) {
        if let Ok(key) = PrivateKey::from_openssh(&pem) {
            return key;
        }
    }
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .expect("failed to generate Ed25519 host key");
    if let Some(parent) = Path::new(path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(pem) = key.to_openssh(russh::keys::ssh_key::LineEnding::LF) {
        if let Err(e) = users::write_private(path, pem.as_bytes()) {
            eprintln!("[sshd] cannot save host key: {}", e);
        }
    }
    key
}

struct PtySession {
    master: File,
    shell: Arc<pty_shell::Shell>,
    input: input::InputTx,
}

impl Drop for PtySession {
    /// The channel or the connection is gone: so is its shell.
    fn drop(&mut self) {
        self.shell.hang_up();
    }
}

struct SshHandler {
    peer: String,
    /// The peer's address, for taking turns at the password check.
    ip: IpAddr,
    /// The place among the connections still logging in; None once logged in.
    preauth: Option<limits::Preauth>,
    inputs: HashMap<ChannelId, input::InputTx>,
    /// Open channels that have not started anything yet.
    slots: HashMap<ChannelId, Slot>,
    open_channels: Arc<AtomicUsize>,
    /// Input received and not yet taken by the programs, in bytes.
    unread: Arc<AtomicUsize>,
    /// The tasks writing to commands' standard input.
    writers: Vec<tokio::task::AbortHandle>,
    pty_sessions: HashMap<ChannelId, PtySession>,
    pty_size: (u16, u16),
    /// Who logged in; the shell runs as them.
    user: String,
}

impl SshHandler {
    fn new(peer_addr: Option<SocketAddr>, preauth: Option<limits::Preauth>) -> SshHandler {
        SshHandler {
            peer: peer_addr.map_or_else(|| "?".into(), |a| a.to_string()),
            ip: peer_addr.map_or(IpAddr::from([0, 0, 0, 0]), |a| a.ip()),
            preauth,
            inputs: HashMap::new(),
            slots: HashMap::new(),
            open_channels: Arc::default(),
            unread: Arc::default(),
            writers: Vec::new(),
            pty_sessions: HashMap::new(),
            pty_size: (80, 24),
            user: "root".into(),
        }
    }
}

/// One of the MAX_CHANNELS places of a connection, free again when dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(open: &Arc<AtomicUsize>) -> Option<Slot> {
        open.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < MAX_CHANNELS).then_some(n + 1))
            .ok()
            .map(|_| Slot(open.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for SshHandler {
    fn drop(&mut self) {
        // The connection has gone. Commands get a while to take the input already
        // received; after that it is thrown away rather than held for ever.
        let writers = std::mem::take(&mut self.writers);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                writers.iter().for_each(|w| w.abort());
            });
        }
    }
}

/// Relay a command's output to the SSH channel as it appears.
async fn forward(
    mut from: impl tokio::io::AsyncRead + Unpin,
    handle: russh::server::Handle,
    channel: ChannelId,
    error: bool,
) {
    let mut buf = [0u8; 8192];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        let data = Bytes::copy_from_slice(&buf[..n]);
        let sent = if error {
            handle.extended_data(channel, 1, data).await
        } else {
            handle.data(channel, data).await
        };
        if sent.is_err() {
            break;
        }
    }
}

/// sshd is protected from the OOM killer (init starts it at -900) so that a machine out
/// of memory stays reachable; what people run over SSH is ordinary again, or it would
/// inherit that protection. Async-signal-safe: for use between fork and exec.
fn normal_oom_score() {
    // SAFETY: a constant path and a valid one-byte buffer.
    unsafe {
        let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            libc::write(fd, b"0".as_ptr().cast(), 1);
            libc::close(fd);
        }
    }
}

/// Give up root for good, in the child between fork and exec. This is done here rather
/// than with Command::uid(), which switches before pre_exec runs: too late for
/// normal_oom_score(). Async-signal-safe.
fn become_user(uid: u32, gid: u32) -> std::io::Result<()> {
    // SAFETY: plain system calls; the null list is valid for a length of zero.
    unsafe {
        // Without root (a test sshd) the groups cannot be changed, and need not be.
        if libc::setgroups(0, std::ptr::null()) != 0 && libc::geteuid() == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Make `cmd`'s child an ordinary process of this account, in `dir`.
///
/// # Safety
/// Only async-signal-safe calls are made between fork and exec.
unsafe fn run_as(cmd: &mut Command, uid: u32, gid: u32, dir: &str) -> std::io::Result<()> {
    let dir = std::ffi::CString::new(dir)?;
    cmd.pre_exec(move || {
        normal_oom_score();
        if uid != 0 {
            become_user(uid, gid)?;
        }
        // After the switch, so that the directory is entered with the user's rights.
        if libc::chdir(dir.as_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    });
    Ok(())
}

/// A new pseudo-terminal: its master and the slave's path. The master must not be
/// inherited: whoever holds it can type into this terminal.
fn open_pty() -> Result<(OwnedFd, String), String> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .map_err(|e| format!("openpt: {}", e))?;
    grantpt(&master).map_err(|e| format!("grantpt: {}", e))?;
    unlockpt(&master).map_err(|e| format!("unlockpt: {}", e))?;
    let name = ptsname(&master, Vec::new()).map_err(|e| format!("ptsname: {}", e))?;
    Ok((master, name.to_string_lossy().into_owned()))
}

/// The log is moved aside (to FILE.1) when it grows past this.
const MAX_LOG: u64 = 1 << 20;

/// Cut a string that came from the network, before it is put into a log line.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

/// Add a line to the log. A full log is renamed rather than emptied, so that what was
/// recorded before cannot be wiped by writing a lot.
fn append_log(path: &str, text: &str, max: u64) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() >= max) {
        let _ = fs::rename(path, format!("{}.1", path));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line: String = text.chars().filter(|c| !c.is_control()).take(MAX_LINE).collect();
        let _ = writeln!(f, "{} {}", now, line);
    }
}

/// Append to the authentication log.
fn audit(text: String) {
    append_log(&options().log, &text, MAX_LOG);
}

impl SshHandler {
    fn decide(&mut self, method: &str, user: &str, ok: bool) -> Auth {
        // Escape the user name: it comes from the network.
        audit(format!(
            "{} {} for {:?} from {}",
            if ok { "accepted" } else { "rejected" },
            method,
            clip(user, 64),
            self.peer
        ));
        if ok {
            if let Some(preauth) = self.preauth.take() {
                preauth.logged_in();
            }
            Auth::Accept
        } else {
            Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            }
        }
    }

    fn spawn_pty_shell(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), String> {
        // Shells that have ended leave their entry behind: russh reports nothing for a
        // channel that we closed.
        self.pty_sessions.retain(|_, p| !p.input.is_dead());
        let Some(slot) = self.slots.remove(&channel) else {
            return Err("this channel already runs something".into());
        };
        let (master_fd, slave_path) = open_pty()?;

        let _ = tcsetwinsize(
            &master_fd,
            Winsize {
                ws_row: self.pty_size.1,
                ws_col: self.pty_size.0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        );

        // O_NOCTTY: this is the shell's controlling terminal, not sshd's (an sshd that
        // leads a session would otherwise take it, and the shell would get none).
        let slave_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&slave_path)
            .map_err(|e| format!("open slave {}: {}", slave_path, e))?;
        let slave_raw = slave_file.as_raw_fd();

        let account = account(&self.user).ok_or("no such account")?;
        let mut cmd = Command::new("/bin/sh");
        let _ = fs::create_dir_all(&account.home);
        if account.uid != 0 {
            // SAFETY: the terminal belongs to the person who logged in.
            let c = std::ffi::CString::new(slave_path.clone()).map_err(|e| e.to_string())?;
            unsafe { libc::chown(c.as_ptr(), account.uid, account.gid) };
        }
        let slave = || slave_file.try_clone().map_err(|e| format!("clone slave: {}", e));
        cmd.arg("-l")
            .env("HOME", &account.home)
            .env("USER", &account.name)
            .env("LOGNAME", &account.name)
            .env("TERM", "xterm-256color")
            .env("PATH", "/bin")
            // UTF-8 text for the session and the programs it starts.
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::from(slave()?))
            .stdout(Stdio::from(slave()?))
            .stderr(Stdio::from(slave()?));

        unsafe {
            cmd.pre_exec(move || {
                let _ = rustix::process::setsid();
                let borrowed = rustix::fd::BorrowedFd::borrow_raw(slave_raw);
                let _ = rustix::process::ioctl_tiocsctty(borrowed);
                Ok(())
            });
            run_as(&mut cmd, account.uid, account.gid, &account.home).map_err(|e| e.to_string())?;
        }

        // Everything that can fail comes before the shell is started.
        let master_file = File::from(master_fd);
        pty_shell::set_nonblocking(&master_file).map_err(|e| format!("master: {}", e))?;
        let reader = master_file
            .try_clone()
            .map_err(|e| format!("clone master: {}", e))?;
        let writer = master_file
            .try_clone()
            .map_err(|e| format!("clone master writer: {}", e))?;

        let child = cmd.spawn().map_err(|e| format!("spawn /bin/sh: {}", e))?;
        drop(slave_file);
        // For `who` and `last`: the address without the port, the terminal without /dev/.
        let shell_pid = child.id();
        let from = self.peer.rsplit_once(':').map_or(self.peer.as_str(), |(host, _)| host);
        let tty = slave_path.strip_prefix("/dev/").unwrap_or(&slave_path);
        users::sessions::start(&account.name, tty, from.trim_matches(['[', ']']), shell_pid);
        let shell = Arc::new(pty_shell::Shell::new(child));

        let handle = session.handle();
        let (tx, mut rx) = input::channel(self.unread.clone(), slot);
        let stopper = rx.stopper();

        // Write from SSH channel -> PTY master
        let runtime = tokio::runtime::Handle::current();
        let typing = shell.clone();
        std::thread::spawn(move || {
            while let Some(chunk) = runtime.block_on(rx.recv()) {
                if !typing.type_in(&writer, &chunk.data) {
                    break;
                }
            }
        });

        // Read from PTY master -> SSH channel
        let running = shell.clone();
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Handle::current();
            running.relay_output(reader, |data| {
                let _ = runtime.block_on(handle.data(channel, Bytes::copy_from_slice(data)));
            });
            // The terminal closed: the shell has ended (or was hung up). Reap it.
            running.hang_up();
            users::sessions::end(shell_pid);
            stopper.stop();
            let _ = runtime.block_on(async {
                let _ = handle.eof(channel).await;
                handle.close(channel).await
            });
        });

        self.pty_sessions.insert(
            channel,
            PtySession {
                master: master_file,
                shell,
                input: tx,
            },
        );
        Ok(())
    }
}

impl SshHandler {
    /// Run `command` with `sh -c` (an exec request), or the SFTP server when None, for this
    /// channel: as the logged-in user, never as root unless that user is root. The uid/gid
    /// switch happens in the child before exec, so the command's first file access is
    /// already made with the user's rights.
    fn start_command(&mut self, channel: ChannelId, session: &mut Session, command: Option<String>) {
        let handle = session.handle();
        let sftp = command.is_none();
        self.inputs.retain(|_, input| !input.is_dead());
        self.writers.retain(|w| !w.is_finished());
        let Some(slot) = self.slots.remove(&channel) else {
            return; // this channel already runs something
        };
        let Some(account) = account(&self.user) else {
            // The account vanished after login: run nothing (certainly not as root).
            tokio::spawn(async move {
                let msg = Bytes::from_static(b"sshd: this account no longer exists\n");
                handle.extended_data(channel, 1, msg).await.ok();
                handle.exit_status_request(channel, 1).await.ok();
                handle.close(channel).await.ok();
            });
            return;
        };
        let mut cmd = match command {
            Some(c) => {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", &c]);
                cmd
            }
            None => {
                // Our own binary, by the kernel's link to it: right even while an update
                // replaces /bin/sshd, and the same build as this sshd.
                let exe = if Path::new("/proc/self/exe").exists() { "/proc/self/exe" } else { "/bin/sshd" };
                let mut cmd = tokio::process::Command::new(exe);
                cmd.arg0("sftp-server");
                cmd
            }
        };
        let path = match &options().path_prefix {
            Some(p) => format!("{}:/bin:/data/bin:/data/dev/bin:/usr/bin", p),
            None => "/bin:/data/bin:/data/dev/bin:/usr/bin".to_string(),
        };
        // Start in the home directory (or / if it is missing, rather than not at all).
        let home = if Path::new(&account.home).is_dir() { account.home.as_str() } else { "/" };
        cmd.env("PATH", path)
            .env("HOME", &account.home)
            .env("USER", &account.name)
            .env("LOGNAME", &account.name)
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        // SAFETY: see run_as.
        let prepared = unsafe { run_as(cmd.as_std_mut(), account.uid, account.gid, home) };
        let mut child = match prepared.and_then(|()| cmd.spawn()) {
            Ok(child) => child,
            Err(e) => {
                let msg = format!("sshd: exec failed: {}\n", e).into_bytes();
                tokio::spawn(async move {
                    handle.extended_data(channel, 1, Bytes::from(msg)).await.ok();
                    handle.exit_status_request(channel, 127).await.ok();
                    handle.close(channel).await.ok();
                });
                return;
            }
        };
        let (tx, mut rx) = input::channel(self.unread.clone(), slot);
        self.inputs.insert(channel, tx);
        let stopper = rx.stopper();
        let writer = child.stdin.take().map(|mut stdin| {
            let writer = tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    if stdin.write_all(&chunk.data).await.is_err() {
                        break;
                    }
                }
            });
            writer.abort_handle()
        });
        self.writers.extend(writer.clone());
        let out = child.stdout.take().map(|o| tokio::spawn(forward(o, handle.clone(), channel, false)));
        // The SFTP server's error output is its log of what was done: into sshd.log, under
        // the user's name (it cannot write the log itself, it runs as the user).
        let err = child.stderr.take().map(|e| {
            if sftp {
                tokio::spawn(log_lines(e, format!("sftp {:?}:", self.user)))
            } else {
                tokio::spawn(forward(e, handle.clone(), channel, true))
            }
        });
        tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(255);
            for task in [out, err].into_iter().flatten() {
                task.await.ok();
            }
            // The command is done: input it did not take has nowhere to go.
            stopper.stop();
            if let Some(writer) = writer {
                writer.abort();
            }
            handle.exit_status_request(channel, code as u32).await.ok();
            handle.eof(channel).await.ok();
            handle.close(channel).await.ok();
        });
    }
}

/// Copy a child's lines into the log, made harmless: no control characters (a file name
/// with a newline cannot fake a log line) and no endless lines.
async fn log_lines(from: impl tokio::io::AsyncRead + Unpin, prefix: String) {
    let mut reader = tokio::io::BufReader::new(from);
    let mut buf = Vec::new();
    while read_line_capped(&mut reader, &mut buf).await.is_ok_and(|more| more) {
        let text: String = String::from_utf8_lossy(&buf).chars().filter(|c| !c.is_control()).take(500).collect();
        if !text.is_empty() {
            audit(format!("{} {}", prefix, text));
        }
        buf.clear();
    }
}

/// The longest part of a log line that is kept (500 characters of any width).
const MAX_LINE: usize = 2000;

/// Read one line into `line`, keeping only its first MAX_LINE bytes however long it is.
/// False at the end of the input.
async fn read_line_capped(
    from: &mut (impl tokio::io::AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> std::io::Result<bool> {
    let mut any = false;
    loop {
        let available = from.fill_buf().await?;
        if available.is_empty() {
            return Ok(any);
        }
        any = true;
        let newline = available.iter().position(|&b| b == b'\n');
        let used = newline.map_or(available.len(), |i| i + 1);
        let keep = used.min(MAX_LINE - line.len());
        line.extend_from_slice(&available[..keep]);
        from.consume(used);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

impl russh::server::Handler for SshHandler {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        if is_key_authorized(user, offer.public_key) {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let ok = is_key_authorized(user, key.public_key);
        if ok {
            self.user = user.to_string();
        }
        Ok(self.decide("publickey", user, ok))
    }

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<Auth, Self::Error> {
        let ok = password::verify(self.ip, user, password).await;
        if ok {
            self.user = user.to_string();
        }
        Ok(self.decide("password", user, ok))
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        match Slot::take(&self.open_channels) {
            Some(slot) => {
                self.slots.insert(channel.id(), slot);
                reply.accept().await;
            }
            None => reply.reject(russh::ChannelOpenFailure::ResourceShortage).await,
        }
        Ok(())
    }

    /// `ssh -L`: a connection to a port of this computer's own loopback (the remote screen
    /// is reached this way). Nothing else is forwarded: never to other addresses, so that
    /// this computer is not a way into the network behind it.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let loopback = matches!(host_to_connect, "127.0.0.1" | "localhost" | "::1");
        let port = u16::try_from(port_to_connect).ok().filter(|&p| p != 0);
        let (true, Some(port)) = (loopback, port) else {
            reply.reject(russh::ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        };
        if FORWARDS.fetch_add(1, Ordering::SeqCst) >= MAX_FORWARDS {
            FORWARDS.fetch_sub(1, Ordering::SeqCst);
            reply.reject(russh::ChannelOpenFailure::ResourceShortage).await;
            return Ok(());
        }
        let connect = tokio::net::TcpStream::connect(("127.0.0.1", port));
        match tokio::time::timeout(std::time::Duration::from_secs(5), connect).await {
            Ok(Ok(mut socket)) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut socket).await;
                    FORWARDS.fetch_sub(1, Ordering::SeqCst);
                });
            }
            _ => {
                FORWARDS.fetch_sub(1, Ordering::SeqCst);
                reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            }
        }
        Ok(())
    }

    /// russh has just opened a channel's window again; this chooses how far it opens the
    /// next time. With much input unread, 2 means: only when the client has used it all
    /// up, and then by 2 bytes. That holds the client back without stopping the session
    /// loop, and each such packet brings us here to look again.
    fn adjust_window(&mut self, _channel: ChannelId, _current: u32) -> u32 {
        if self.unread.load(Ordering::SeqCst) < INPUT_SOFT {
            WINDOW
        } else {
            2
        }
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.pty_size = (col_width.max(1) as u16, row_height.max(1) as u16);
        session.channel_success(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.pty_size = (col_width.max(1) as u16, row_height.max(1) as u16);
        if let Some(pty) = self.pty_sessions.get(&channel) {
            let _ = tcsetwinsize(
                &pty.master,
                Winsize {
                    ws_row: self.pty_size.1,
                    ws_col: self.pty_size.0,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                },
            );
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match self.spawn_pty_shell(channel, session) {
            Ok(()) => session.channel_success(channel)?,
            Err(e) => {
                eprintln!("[sshd] shell_request failed: {}", e);
                session.channel_failure(channel)?;
            }
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd_str = String::from_utf8_lossy(data).into_owned();
        // Legacy scp (`scp -t PATH` receives, `scp -f PATH` sends) is a file transfer: note it.
        if cmd_str.trim_start().starts_with("scp ") {
            audit(format!("scp for {:?} from {}: {:?}", self.user, self.peer, clip(&cmd_str, 300)));
        }
        session.channel_success(channel)?;
        self.start_command(channel, session, Some(cmd_str));
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel)?;
            return Ok(());
        }
        audit(format!("sftp session for {:?} from {}", self.user, self.peer));
        session.channel_success(channel)?;
        self.start_command(channel, session, None);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let input = match self.pty_sessions.get(&channel) {
            Some(pty) => Some(&pty.input),
            None => self.inputs.get(&channel),
        };
        if let Some(input) = input {
            // russh delivers data even beyond the window, so a client can ignore it.
            if self.unread.load(Ordering::SeqCst) + data.len() > INPUT_HARD {
                audit(format!("disconnected {:?} from {}: input beyond the window", self.user, self.peer));
                return Err(russh::Error::Pending);
            }
            input.push(data);
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // A client may close without sending EOF first: let the command see its input end.
        self.inputs.remove(&channel);
        self.slots.remove(&channel);
        self.pty_sessions.remove(&channel);
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Dropping the sender closes the command's standard input.
        self.inputs.remove(&channel);
        self.pty_sessions.remove(&channel);
        Ok(())
    }
}

#[tokio::main]
async fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let prog = raw_args
        .first()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("sshd");
    let args: Vec<String> = raw_args.iter().skip(1).cloned().collect();

    match prog {
        "ssh" => std::process::exit(ssh_client::run_ssh_client(&args).await),
        "ssh-keygen" => std::process::exit(ssh_client::run_ssh_keygen(&args)),
        "passwd" => std::process::exit(password::run_passwd(&args)),
        "login" => std::process::exit(password::run_login()),
        "adduser" => std::process::exit(accounts_cli::run_adduser(&args)),
        "deluser" => std::process::exit(accounts_cli::run_deluser(&args)),
        "sftp-server" => std::process::exit(sftp_server::run(&args)),
        "sftp" => std::process::exit(sftp_client::run_sftp(&args).await),
        // One `scp` for both roles, as in OpenSSH: -t/-f is the far end of a copy.
        "scp" if scp::is_server(&args) => std::process::exit(scp::serve(&args)),
        "scp" => std::process::exit(sftp_client::run_scp(&args).await),
        _ => {}
    }
    match parse_options(&args) {
        Ok(o) => {
            let _ = OPTIONS.set(o);
        }
        Err(e) => {
            eprintln!("sshd: {}", e);
            std::process::exit(2);
        }
    }
    let opts = options();

    let host_key = load_or_generate_host_key();
    let config = Arc::new(russh::server::Config {
        inactivity_timeout: Some(std::time::Duration::from_secs(3600)),
        auth_rejection_time: std::time::Duration::from_millis(250),
        auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
        keys: vec![host_key],
        window_size: WINDOW,
        ..Default::default()
    });

    let key_count = account("root").map_or(0, |u| load_authorized_keys(&u).len());
    // To the log, not the screen: the console may already show a prompt.
    audit(format!(
        "[sshd] listening on {}:{} (user=root, authorized_keys={}, password login {})",
        opts.listen,
        opts.port,
        key_count,
        if password::is_set() { "on" } else { "off" }
    ));
    let listener = match tokio::net::TcpListener::bind((opts.listen.as_str(), opts.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[sshd] server error: {}", e);
            std::process::exit(1);
        }
    };
    let limits = limits::Limits::new(limits::MAX_UNAUTHENTICATED, limits::MAX_PER_PEER);
    let handler = |addr, preauth| SshHandler::new(Some(addr), Some(preauth));
    limits::serve(listener, config, limits, limits::LOGIN_GRACE, handler, audit).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_does_not_inherit_a_terminal_master() {
        let (master, _slave) = open_pty().unwrap();
        let _clone = File::from(master.try_clone().unwrap());
        let out = Command::new("/bin/sh").args(["-c", "ls -l /proc/$$/fd"]).output().unwrap();
        let list = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && list.contains("->"), "{}", list);
        assert!(!list.contains("ptmx"), "{}", list);
    }

    #[test]
    fn the_oom_score_is_reset_before_the_user_switch() {
        // Raise our own score, as the harmless stand-in for sshd's protected one.
        fs::write("/proc/self/oom_score_adj", "300").unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat /proc/$$/oom_score_adj; id -u; pwd"]);
        // SAFETY: only the ids we already have are set.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        unsafe { run_as(&mut cmd, uid, gid, "/") }.unwrap();
        let out = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("0\n{}\n/\n", uid));
        // An ordinary user cannot become another: the command must not run at all.
        if uid != 0 {
            let mut cmd = Command::new("/bin/true");
            unsafe { run_as(&mut cmd, uid + 1, gid, "/") }.unwrap();
            assert!(cmd.output().is_err());
        }
    }

    #[tokio::test]
    async fn long_log_lines_are_cut() {
        let text = [vec![b'a'; 100_000], b"\nnext\nlast".to_vec()].concat();
        let mut from = tokio::io::BufReader::new(&text[..]);
        let mut lines = Vec::new();
        let mut line = Vec::new();
        while read_line_capped(&mut from, &mut line).await.unwrap() {
            lines.push(std::mem::take(&mut line));
        }
        assert_eq!(lines, [vec![b'a'; MAX_LINE], b"next\n".to_vec(), b"last".to_vec()]);
    }

    #[test]
    fn long_names_cannot_wipe_the_log() {
        let path = std::env::temp_dir().join(format!("sshd-log-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let old = format!("{}.1", path);
        let _ = (fs::remove_file(path), fs::remove_file(&old));
        append_log(path, "accepted publickey for \"root\"", 200);
        append_log(path, &format!("{}\nforged", "x".repeat(100_000)), 200);
        assert!(fs::metadata(path).unwrap().len() < MAX_LINE as u64 + 200);
        assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 2);
        append_log(path, "next", 200);
        assert!(fs::read_to_string(&old).unwrap().contains("accepted publickey"));
        assert!(fs::read_to_string(path).unwrap().ends_with(" next\n"));
        assert_eq!(clip(&"a".repeat(1000), 64).len(), 67);
        assert_eq!(clip("budi", 64), "budi");
        let _ = (fs::remove_file(path), fs::remove_file(&old));
    }

    #[test]
    fn unread_input_closes_the_window_and_channels_are_limited() {
        let mut handler = SshHandler::new(None, None);
        let id = unsafe { std::mem::zeroed::<ChannelId>() };
        assert_eq!(russh::server::Handler::adjust_window(&mut handler, id, 0), WINDOW);
        handler.unread.store(INPUT_SOFT, Ordering::SeqCst);
        assert_eq!(russh::server::Handler::adjust_window(&mut handler, id, WINDOW), 2);

        let open = Arc::new(AtomicUsize::new(0));
        let mut slots: Vec<Slot> = (0..MAX_CHANNELS).map(|_| Slot::take(&open).unwrap()).collect();
        assert!(Slot::take(&open).is_none());
        slots.pop();
        assert!(Slot::take(&open).is_some());
    }
}
