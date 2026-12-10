mod password;
mod accounts_cli;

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
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};

use russh::keys::ssh_encoding::bytes::Bytes;
use russh::keys::ssh_key::{PrivateKey, PublicKey};
use russh::keys::Algorithm;
use russh::server::{
    Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Server as _, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, Pty};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const HOST_KEY_PATH: &str = "/etc/ssh/ssh_host_ed25519_key";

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
    child: Child,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct SshServer;

impl russh::server::Server for SshServer {
    type Handler = SshHandler;

    fn new_client(&mut self, peer_addr: Option<std::net::SocketAddr>) -> SshHandler {
        SshHandler {
            peer: peer_addr.map_or_else(|| "?".into(), |a| a.to_string()),
            inputs: HashMap::new(),
            pty_sessions: HashMap::new(),
            pty_size: (80, 24),
            user: "root".into(),
        }
    }
}

struct SshHandler {
    peer: String,
    inputs: HashMap<ChannelId, mpsc::UnboundedSender<Vec<u8>>>,
    pty_sessions: HashMap<ChannelId, PtySession>,
    pty_size: (u16, u16),
    /// Who logged in; the shell runs as them.
    user: String,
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

/// Append to the authentication log.
fn audit(text: String) {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&options().log);
    if let Ok(mut f) = file {
        if f.metadata().is_ok_and(|m| m.len() > 1 << 20) {
            let _ = f.set_len(0);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let _ = writeln!(f, "{} {}", now, text);
    }
}

impl SshHandler {
    fn decide(&self, method: &str, user: &str, ok: bool) -> Auth {
        // Escape the user name: it comes from the network.
        audit(format!(
            "{} {} for {:?} from {}",
            if ok { "accepted" } else { "rejected" },
            method,
            user,
            self.peer
        ));
        if ok {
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
        let master_fd: OwnedFd = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)
            .map_err(|e| format!("openpt: {}", e))?;
        grantpt(&master_fd).map_err(|e| format!("grantpt: {}", e))?;
        unlockpt(&master_fd).map_err(|e| format!("unlockpt: {}", e))?;
        let slave_name = ptsname(&master_fd, Vec::new()).map_err(|e| format!("ptsname: {}", e))?;
        let slave_path = slave_name.to_string_lossy().into_owned();

        let _ = tcsetwinsize(
            &master_fd,
            Winsize {
                ws_row: self.pty_size.1,
                ws_col: self.pty_size.0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        );

        let slave_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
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
            unsafe { cmd.pre_exec(|| { libc::setgroups(0, std::ptr::null()); Ok(()) }) };
            cmd.uid(account.uid).gid(account.gid);
        }
        cmd.arg("-l")
            .current_dir(&account.home)
            .env("HOME", &account.home)
            .env("USER", &account.name)
            .env("LOGNAME", &account.name)
            .env("TERM", "xterm-256color")
            .env("PATH", "/bin")
            // UTF-8 text for the session and the programs it starts.
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::from(rustix::io::dup(&slave_file).unwrap()))
            .stdout(Stdio::from(rustix::io::dup(&slave_file).unwrap()))
            .stderr(Stdio::from(rustix::io::dup(&slave_file).unwrap()));

        unsafe {
            cmd.pre_exec(move || {
                normal_oom_score();
                let _ = rustix::process::setsid();
                let borrowed = rustix::fd::BorrowedFd::borrow_raw(slave_raw);
                let _ = rustix::process::ioctl_tiocsctty(borrowed);
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| format!("spawn /bin/sh: {}", e))?;
        drop(slave_file);
        // For `who` and `last`: the address without the port, the terminal without /dev/.
        let shell_pid = child.id();
        let from = self.peer.rsplit_once(':').map_or(self.peer.as_str(), |(host, _)| host);
        let tty = slave_path.strip_prefix("/dev/").unwrap_or(&slave_path);
        users::sessions::start(&account.name, tty, from.trim_matches(['[', ']']), shell_pid);

        let master_file = File::from(master_fd);
        let mut reader = master_file
            .try_clone()
            .map_err(|e| format!("clone master: {}", e))?;

        let handle = session.handle();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

        // Write from SSH channel -> PTY master
        let mut writer = master_file
            .try_clone()
            .map_err(|e| format!("clone master writer: {}", e))?;
        std::thread::spawn(move || {
            while let Some(data) = rx.blocking_recv() {
                if writer.write_all(&data).is_err() {
                    break;
                }
            }
        });

        // Read from PTY master -> SSH channel
        tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = Bytes::copy_from_slice(&buf[..n]);
                        let h = handle.clone();
                        let _ = tokio::runtime::Handle::current().block_on(async move {
                            let _ = h.data(channel, data).await;
                        });
                    }
                }
            }
            // The terminal closed: the shell has ended (or was ended by channel_eof).
            users::sessions::end(shell_pid);
            let h = handle.clone();
            let _ = tokio::runtime::Handle::current().block_on(async move {
                let _ = h.eof(channel).await;
                let _ = h.close(channel).await;
            });
        });

        self.pty_sessions.insert(
            channel,
            PtySession {
                master: master_file,
                child,
                tx,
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
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        if account.uid != 0 {
            // SAFETY: setgroups only drops privileges before exec (std also clears the
            // supplementary groups when it switches uid as root; this is belt and braces).
            unsafe { cmd.pre_exec(|| { libc::setgroups(0, std::ptr::null()); Ok(()) }) };
            cmd.uid(account.uid).gid(account.gid);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                normal_oom_score();
                Ok(())
            })
        };
        let mut child = match cmd.spawn() {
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
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.inputs.insert(channel, tx);
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                while let Some(data) = rx.recv().await {
                    if stdin.write_all(&data).await.is_err() {
                        break;
                    }
                }
            });
        }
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
    while reader.read_until(b'\n', &mut buf).await.is_ok_and(|n| n > 0) {
        let text: String = String::from_utf8_lossy(&buf).chars().filter(|c| !c.is_control()).take(500).collect();
        if !text.is_empty() {
            audit(format!("{} {}", prefix, text));
        }
        buf.clear();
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
        let ok = password::verify(user, password).await;
        if ok {
            self.user = user.to_string();
        }
        Ok(self.decide("password", user, ok))
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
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
            audit(format!("scp for {:?} from {}: {:?}", self.user, self.peer, cmd_str));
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
        if let Some(pty) = self.pty_sessions.get(&channel) {
            let _ = pty.tx.send(data.to_vec());
        } else if let Some(input) = self.inputs.get(&channel) {
            let _ = input.send(data.to_vec());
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
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Dropping the sender closes the command's standard input.
        self.inputs.remove(&channel);
        if let Some(mut pty) = self.pty_sessions.remove(&channel) {
            let _ = pty.child.kill();
            let _ = pty.child.wait();
        }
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
        ..Default::default()
    });

    let key_count = account("root").map_or(0, |u| load_authorized_keys(&u).len());
    // To the log, not the screen: the console may already show a prompt.
    if let Ok(mut log) = std::fs::OpenOptions::new().create(true).append(true).open(&opts.log) {
        use std::io::Write;
        let _ = writeln!(
            log,
            "[sshd] listening on {}:{} (user=root, authorized_keys={}, password login {})",
            opts.listen,
            opts.port,
            key_count,
            if password::is_set() { "on" } else { "off" }
        );
    }
    let mut server = SshServer;
    if let Err(e) = server.run_on_address(config, (opts.listen.as_str(), opts.port)).await {
        eprintln!("[sshd] server error: {}", e);
        std::process::exit(1);
    }
}
