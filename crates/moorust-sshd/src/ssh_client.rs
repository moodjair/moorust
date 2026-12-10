use std::env;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::client::AuthResult;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::ssh_encoding::bytes::Bytes;
use russh::keys::ssh_key::{Algorithm, LineEnding, PrivateKey};
use russh::keys::PublicKeyOrCertificate;
use russh::ChannelMsg;
use rustix::stdio::{stdin, stdout};
use rustix::termios::{
    isatty, tcgetattr, tcgetwinsize, tcsetattr, LocalModes, OptionalActions, Termios,
};
use tokio::sync::mpsc;

/// Checks the server's key against `~/.ssh/known_hosts`. A new host is asked about on the
/// terminal (or refused when a program drives us, unless MOORUST_SSH_ACCEPT_NEW is set);
/// a key that differs from the recorded one is always refused.
pub struct ClientHandler {
    id: String,
    batch: bool,
}

fn known_hosts_path() -> String {
    format!("{}/.ssh/known_hosts", env::var("HOME").unwrap_or_else(|_| "/root".into()))
}

fn ask_yes_no(prompt: &str) -> bool {
    let Ok(mut tty) = fs::OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return false;
    };
    let _ = tty.write_all(prompt.as_bytes());
    let mut line = String::new();
    let _ = io::BufReader::new(&tty).read_line(&mut line);
    matches!(line.trim(), "yes" | "y")
}

impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
            eprintln!("ssh: host certificates are not supported");
            return Ok(false);
        };
        let line = key.to_openssh().unwrap_or_default();
        let mut parts = line.split_whitespace();
        let (Some(alg), Some(blob)) = (parts.next(), parts.next()) else {
            return Ok(false);
        };
        let path = known_hosts_path();
        let known = fs::read_to_string(&path).unwrap_or_default();
        for entry in known.lines() {
            let mut f = entry.split_whitespace();
            if f.next() == Some(self.id.as_str()) && f.next() == Some(alg) {
                if f.next() == Some(blob) {
                    return Ok(true);
                }
                eprintln!(
                    "@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED for {}! @@@\nSomeone may be doing something nasty, or the server was reinstalled. Remove its line from {} if that is expected.",
                    self.id, path
                );
                return Ok(false);
            }
        }
        let fingerprint = key.fingerprint(russh::keys::ssh_key::HashAlg::Sha256);
        let accept = if env::var_os("MOORUST_SSH_ACCEPT_NEW").is_some() {
            true
        } else if self.batch {
            eprintln!("ssh: host key for {} is not known: {} ({})", self.id, fingerprint, alg);
            false
        } else {
            ask_yes_no(&format!(
                "The authenticity of host '{}' can't be established.\n{} key fingerprint is {}.\nContinue connecting (yes/no)? ",
                self.id, alg, fingerprint
            ))
        };
        if accept {
            if let Some(dir) = Path::new(&path).parent() {
                let _ = fs::create_dir_all(dir);
            }
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(f, "{} {} {}", self.id, alg, blob);
            }
        }
        Ok(accept)
    }
}

struct RawGuard {
    orig: Option<Termios>,
}

impl RawGuard {
    fn enter() -> Self {
        let fd = stdin();
        if !isatty(fd) {
            return Self { orig: None };
        }
        let Ok(orig) = tcgetattr(fd) else {
            return Self { orig: None };
        };
        let mut raw = orig.clone();
        raw.make_raw();
        let _ = tcsetattr(fd, OptionalActions::Now, &raw);
        Self { orig: Some(orig) }
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        if let Some(ref orig) = self.orig {
            let _ = tcsetattr(stdin(), OptionalActions::Now, orig);
        }
    }
}

fn read_password_prompt(prompt: &str) -> io::Result<String> {
    if let Ok(mut tty) = fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
        tty.write_all(prompt.as_bytes())?;
        tty.flush()?;
        let orig = tcgetattr(&tty).ok();
        if let Some(ref o) = orig {
            let mut no_echo = o.clone();
            no_echo.local_modes.remove(LocalModes::ECHO);
            let _ = tcsetattr(&tty, OptionalActions::Now, &no_echo);
        }
        let mut reader = io::BufReader::new(&tty);
        let mut line = String::new();
        let res = reader.read_line(&mut line);
        if let Some(ref o) = orig {
            let _ = tcsetattr(&tty, OptionalActions::Now, o);
        }
        let _ = writeln!(&mut tty);
        res?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }

    eprint!("{}", prompt);
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn get_win_size() -> (u32, u32) {
    if let Ok(ws) = tcgetwinsize(stdout()).or_else(|_| tcgetwinsize(stdin())) {
        let c = if ws.ws_col > 0 { ws.ws_col as u32 } else { 80 };
        let r = if ws.ws_row > 0 { ws.ws_row as u32 } else { 24 };
        (c, r)
    } else {
        (80, 24)
    }
}

pub fn run_ssh_keygen(args: &[String]) -> i32 {
    let out_path = args
        .first()
        .map(String::as_str)
        .unwrap_or("/root/.ssh/id_ed25519");
    if let Some(parent) = Path::new(out_path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let key = match PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("ssh-keygen: failed to generate key: {}", e);
            return 1;
        }
    };
    let priv_pem = match key.to_openssh(LineEnding::LF) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("ssh-keygen: encode private key: {}", e);
            return 1;
        }
    };
    let pub_line = match key.public_key().to_openssh() {
        Ok(p) => format!("{} root@moorust\n", p),
        Err(e) => {
            eprintln!("ssh-keygen: encode public key: {}", e);
            return 1;
        }
    };
    let pub_path = format!("{}.pub", out_path);
    if let Err(e) = fs::write(out_path, priv_pem.as_bytes()) {
        eprintln!("ssh-keygen: write {}: {}", out_path, e);
        return 1;
    }
    if let Err(e) = fs::write(&pub_path, pub_line.as_bytes()) {
        eprintln!("ssh-keygen: write {}: {}", pub_path, e);
        return 1;
    }
    println!("Generated Ed25519 keypair:\n  Private: {}\n  Public : {}", out_path, pub_path);
    print!("{}", pub_line);
    0
}

/// Connect to `[user@]host` (a nickname from ~/.ssh/config works too) and log in, with a
/// key first and then a password. Shared by `ssh`, `scp` and `sftp`.
/// Returns the session, the user name and the host, or the exit code to give up with.
pub async fn connect(
    target: &str,
    port_opt: Option<u16>,
    login_opt: Option<String>,
    identity: Option<String>,
    password_opt: Option<String>,
) -> Result<(russh::client::Handle<ClientHandler>, String, String), i32> {
    let (user_given, nickname) = match target.split_once('@') {
        Some((u, h)) => (Some(u.to_string()), h.to_string()),
        None => (login_opt, target.to_string()),
    };
    // ~/.ssh/config: nicknames, users, ports and keys (the command line wins).
    let conf = crate::ssh_config::lookup(&nickname);
    let user = user_given.or(conf.user.clone()).unwrap_or_else(|| "root".to_string());
    let host = conf.hostname.clone().unwrap_or(nickname);
    let port: u16 = port_opt.or(conf.port).unwrap_or(22);

    let config = Arc::new(russh::client::Config {
        inactivity_timeout: Some(Duration::from_secs(3600)),
        ..Default::default()
    });

    let mut session = match russh::client::connect(
        config,
        (host.as_str(), port),
        ClientHandler {
            id: if port == 22 { host.clone() } else { format!("[{}]:{}", host, port) },
            batch: env::var_os("MOORUST_SSH_BATCH").is_some(),
        },
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ssh: connect to {}:{} failed: {}", host, port, e);
            return Err(255);
        }
    };

    // 1. Try public-key authentication first if key exists
    let mut authed = false;
    let mut key_candidates = Vec::new();
    if let Some(id) = identity {
        key_candidates.push(id);
    } else {
        key_candidates.extend(conf.identities.iter().cloned());
        // The user's own key, then root's and the machine's (as before).
        if let Ok(home) = env::var("HOME") {
            key_candidates.push(format!("{}/.ssh/id_ed25519", home));
        }
        key_candidates.push("/root/.ssh/id_ed25519".to_string());
        key_candidates.push("/etc/ssh/id_ed25519".to_string());
    }

    for kp in key_candidates {
        if let Ok(pem) = fs::read_to_string(&kp) {
            if let Ok(priv_key) = PrivateKey::from_openssh(&pem) {
                let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(priv_key), None);
                if let Ok(AuthResult::Success) =
                    session.authenticate_publickey(&user, key_with_alg).await
                {
                    authed = true;
                    break;
                }
            }
        }
    }

    // 2. Fallback to password authentication (never when a program drives us: MOORUST_SSH_BATCH)
    let batch = env::var_os("MOORUST_SSH_BATCH").is_some();
    if !authed && batch && password_opt.is_none() {
        eprintln!("{}@{}: Permission denied (password needed).", user, host);
        return Err(255);
    }
    if !authed {
        for attempt in 0..3 {
            let pw = if attempt == 0 {
                if let Some(ref preset) = password_opt {
                    preset.clone()
                } else {
                    match read_password_prompt(&format!("{}@{}'s password: ", user, host)) {
                        Ok(p) => p,
                        Err(_) => break,
                    }
                }
            } else {
                if password_opt.is_some() {
                    break;
                }
                match read_password_prompt(&format!("{}@{}'s password: ", user, host)) {
                    Ok(p) => p,
                    Err(_) => break,
                }
            };

            match session.authenticate_password(&user, pw).await {
                Ok(AuthResult::Success) => {
                    authed = true;
                    break;
                }
                Ok(_) => {
                    if attempt == 2 || password_opt.is_some() {
                        break;
                    }
                    eprintln!("Permission denied, please try again.");
                }
                Err(e) => {
                    eprintln!("ssh: authentication error: {}", e);
                    return Err(255);
                }
            }
        }
    }

    if !authed {
        eprintln!("{}@{}: Permission denied.", user, host);
        return Err(255);
    }

    Ok((session, user, host))
}

pub async fn run_ssh_client(args: &[String]) -> i32 {
    let mut port_opt: Option<u16> = None;
    let mut identity: Option<String> = None;
    let mut login_opt: Option<String> = None;
    let mut password_opt: Option<String> = env::var("SSHPASS").ok();
    let mut target: Option<String> = None;
    let mut remote_cmd: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        if target.is_some() {
            remote_cmd.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "-p" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("ssh: -p requires port");
                    return 1;
                };
                port_opt = match val.parse() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        eprintln!("ssh: invalid port '{}'", val);
                        return 1;
                    }
                };
                i += 2;
            }
            "-i" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("ssh: -i requires identity file");
                    return 1;
                };
                identity = Some(val.clone());
                i += 2;
            }
            "-l" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("ssh: -l requires username");
                    return 1;
                };
                login_opt = Some(val.clone());
                i += 2;
            }
            "-w" => {
                // Convenient non-interactive password flag for scripts/testing: ssh -w <pass> user@host
                let Some(val) = args.get(i + 1) else {
                    eprintln!("ssh: -w requires password");
                    return 1;
                };
                password_opt = Some(val.clone());
                i += 2;
            }
            "-h" | "--help" => {
                println!("Usage: ssh [-p port] [-i keyfile] [-l user] [user@]host [command...]");
                return 0;
            }
            s if s.starts_with('-') => {
                // Ignore unsupported single-flag options like -t / -v gracefully
                i += 1;
            }
            host_arg => {
                target = Some(host_arg.to_string());
                i += 1;
            }
        }
    }

    let Some(target) = target else {
        eprintln!("Usage: ssh [-p port] [-i keyfile] [user@]host [command...]");
        return 1;
    };
    let (session, _, _) = match connect(&target, port_opt, login_opt, identity, password_opt).await {
        Ok(s) => s,
        Err(code) => return code,
    };

    let mut channel = match session.channel_open_session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ssh: channel open failed: {}", e);
            return 255;
        }
    };

    // Remote command mode (`ssh user@host cmd...`)
    if !remote_cmd.is_empty() {
        let cmd_str = remote_cmd.join(" ");
        if let Err(e) = channel.exec(true, cmd_str).await {
            eprintln!("ssh: exec failed: {}", e);
            return 255;
        }
        // Standard input goes to the remote command (`ssh host 'cat > file' < local`).
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 32768];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut exit_code: i32 = 0;
        let mut stdin_open = true;
        loop {
            tokio::select! {
                maybe_in = rx.recv(), if stdin_open => match maybe_in {
                    Some(bytes) => {
                        if channel.data_bytes(Bytes::from(bytes)).await.is_err() {
                            stdin_open = false;
                        }
                    }
                    None => {
                        stdin_open = false;
                        let _ = channel.eof().await;
                    }
                },
                msg = channel.wait() => match msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        if io::stdout().write_all(data).is_err() {
                            exit_code = 1;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                        let _ = io::stderr().write_all(data);
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = exit_status as i32;
                    }
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                },
            }
        }
        let _ = io::stdout().flush();
        return exit_code;
    }

    // Interactive PTY shell mode
    let (cols, rows) = get_win_size();
    let term = env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string());
    if let Err(e) = channel
        .request_pty(false, &term, cols, rows, 0, 0, &[])
        .await
    {
        eprintln!("ssh: pty request failed: {}", e);
        return 255;
    }
    if let Err(e) = channel.request_shell(true).await {
        eprintln!("ssh: shell request failed: {}", e);
        return 255;
    }

    let _raw = RawGuard::enter();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut exit_code: i32 = 0;
    let mut stdin_open = true;
    loop {
        tokio::select! {
            maybe_in = rx.recv(), if stdin_open => {
                match maybe_in {
                    Some(bytes) => {
                        if channel.data_bytes(Bytes::from(bytes)).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        stdin_open = false;
                        let _ = channel.eof().await;
                    }
                }
            }
            maybe_msg = channel.wait() => {
                match maybe_msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        let _ = io::stdout().write_all(data);
                        let _ = io::stdout().flush();
                    }
                    Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                        let _ = io::stderr().write_all(data);
                        let _ = io::stderr().flush();
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = exit_status as i32;
                    }
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
    }

    exit_code
}
