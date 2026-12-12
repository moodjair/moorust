//! The front: routes, sessions, CSRF, and the pages. It runs without any rights; whatever
//! needs rights is asked of the helper through a `Backend`, from the fixed list in `proto`.

use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::http::{self, Method, Request, Response};
use crate::limiter::Limiter;
use crate::pages::{self, esc, form, hidden, pre, CONFIRM};
use crate::proto::{self, Action, Verb};
use crate::session::{self, Sessions};

pub const COOKIE: &str = "mw_sid";

pub trait Backend: Send + Sync {
    fn call(&self, user: &str, ip: &str, action: &Action) -> Result<Vec<u8>, String>;
}

/// The helper's Unix socket (inside the front's jail).
pub struct SocketBackend {
    pub path: PathBuf,
}

impl Backend for SocketBackend {
    fn call(&self, user: &str, ip: &str, action: &Action) -> Result<Vec<u8>, String> {
        let mut s = std::os::unix::net::UnixStream::connect(&self.path).map_err(|_| "the helper is not answering".to_string())?;
        // A WiFi login can take a minute or two; everything else is quick.
        let limit = if matches!(action, Action::WifiAdd { .. }) { 150 } else { 60 };
        let _ = s.set_read_timeout(Some(Duration::from_secs(limit)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
        proto::write_frame(&mut s, &proto::encode(user, ip, action)).map_err(|e| e.to_string())?;
        let frame = proto::read_frame(&mut s, proto::ANSWER_MAX).map_err(|_| "the helper did not answer in time".to_string())?;
        proto::answer(frame)
    }
}

pub struct Front {
    sessions: Mutex<Sessions>,
    limiter: Mutex<Limiter>,
    backend: Box<dyn Backend>,
    /// Set when the connection is TLS: cookies then carry `Secure`.
    pub secure: bool,
}

struct Auth {
    id: String,
    user: String,
    csrf: String,
    flash: Option<String>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn plain(status: u16, text: &str) -> Response {
    Response::text(status, &format!("{}\n", text))
}

/// The page names only this computer: a name that points here from elsewhere (DNS
/// rebinding) is not served.
fn host_ok(req: &Request) -> bool {
    let Some(host) = req.header("host") else { return true };
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split_once(']').map(|(h, port)| (h, port.strip_prefix(':')))
    } else {
        Some(host.split_once(':').map_or((host, None), |(h, p)| (h, Some(p))))
    };
    match name {
        Some((h, port)) => matches!(h, "127.0.0.1" | "localhost" | "::1") && port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// A form sent from some other site carries its origin. `null` is what browsers send for a
/// form on a page with `Referrer-Policy: no-referrer`; the CSRF token covers that.
fn origin_ok(req: &Request) -> bool {
    match req.header("origin") {
        None | Some("null") => true,
        Some(o) => req.header("host").is_some_and(|h| o == format!("http://{}", h) || o == format!("https://{}", h)),
    }
}

fn query_of(req: &Request) -> Vec<(String, String)> {
    http::parse_form(req.query.as_bytes()).unwrap_or_default()
}

fn field<'a>(f: &'a [(String, String)], name: &str) -> &'a str {
    f.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str())
}

fn last_line(s: &str) -> String {
    s.trim().lines().last().unwrap_or("").to_string()
}

impl Front {
    pub fn new(backend: Box<dyn Backend>, secure: bool) -> Front {
        Front { sessions: Mutex::new(Sessions::default()), limiter: Mutex::new(Limiter::default()), backend, secure }
    }

    fn cookie(&self, id: &str) -> String {
        format!("{}={}; Path=/; HttpOnly; SameSite=Strict{}", COOKIE, id, if self.secure { "; Secure" } else { "" })
    }

    fn call(&self, a: &Auth, ip: &str, action: Action) -> Result<String, String> {
        self.backend.call(&a.user, ip, &action).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn note(&self, user: &str, ip: &str, text: &str) {
        let user = if moorust_users::valid_name(user) { user } else { "nobody" };
        let _ = self.backend.call(user, ip, &Action::Note { text: text.into() });
    }

    /// The logged-in session of a request, if any.
    fn auth(&self, req: &Request, now: Instant, take_flash: bool) -> Option<Auth> {
        let id = req.cookie(COOKIE)?;
        let mut sessions = lock(&self.sessions);
        let s = sessions.get(id, now)?;
        if s.anonymous() {
            return None;
        }
        let flash = if take_flash { s.flash.take() } else { None };
        Some(Auth { id: id.to_string(), user: s.user.clone(), csrf: s.csrf.clone(), flash })
    }

    fn set_flash(&self, a: &Auth, text: String) {
        if let Some(s) = lock(&self.sessions).get(&a.id, Instant::now()) {
            s.flash = Some(text);
        }
    }

    pub fn handle(&self, req: &Request, peer: IpAddr, now: Instant) -> Response {
        let ip = peer.to_string();
        if !host_ok(req) {
            return plain(400, "this panel answers only on this computer's own address");
        }
        let get = matches!(req.method, Method::Get | Method::Head);
        let path = req.path.as_str();
        if get {
            match path {
                "/static/app.css" => return Response::new(200, "text/css; charset=utf-8", pages::CSS).with("Cache-Control", "no-cache"),
                "/static/app.js" => return Response::new(200, "text/javascript; charset=utf-8", pages::JS).with("Cache-Control", "no-cache"),
                "/favicon.ico" => return plain(404, "no icon"),
                "/login" => return self.login_form(req, now),
                _ => {}
            }
        } else {
            if !origin_ok(req) {
                self.note("nobody", &ip, &format!("refused a form from another origin: {}", req.path));
                return plain(403, "wrong origin");
            }
            if path == "/login" {
                return self.login(req, &ip, now);
            }
        }

        let api = path.starts_with("/api/") || path.starts_with("/fragment/");
        let Some(a) = self.auth(req, now, get && !api) else {
            return if get && !api {
                Response::redirect("/login")
            } else if api {
                plain(401, "log in first")
            } else {
                self.note("nobody", &ip, &format!("refused {} without a session", path));
                plain(403, "log in first")
            };
        };

        if !get {
            let form_data = match self.form(req) {
                Ok(f) => f,
                Err(r) => return r,
            };
            if !session::same(field(&form_data, "csrf"), &a.csrf) {
                self.note(&a.user, &ip, &format!("refused {}: wrong CSRF token", path));
                return plain(403, "the page is out of date: go back, reload it and try again");
            }
            return self.post(&a, &ip, path, &form_data);
        }
        self.pages(&a, &ip, path, req)
    }

    fn form(&self, req: &Request) -> Result<Vec<(String, String)>, Response> {
        let kind = req.header("content-type").unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if kind != "application/x-www-form-urlencoded" {
            return Err(plain(415, "forms only"));
        }
        http::parse_form(&req.body).ok_or_else(|| plain(400, "bad form"))
    }

    // ---- login ----

    fn login_form(&self, req: &Request, now: Instant) -> Response {
        if self.auth(req, now, false).is_some() {
            return Response::redirect("/status");
        }
        let (id, csrf) = lock(&self.sessions).start_anonymous(now);
        Response::html(200, pages::login_page(&csrf, None)).with("Set-Cookie", &self.cookie(&id))
    }

    fn login(&self, req: &Request, ip: &str, now: Instant) -> Response {
        let again = |me: &Self, why: &str, status: u16| {
            let (id, csrf) = lock(&me.sessions).start_anonymous(now);
            Response::html(status, pages::login_page(&csrf, Some(why))).with("Set-Cookie", &me.cookie(&id))
        };
        let form_data = match self.form(req) {
            Ok(f) => f,
            Err(r) => return r,
        };
        // The token comes from the anonymous session this browser was given with the form.
        let id = req.cookie(COOKIE).unwrap_or("");
        let csrf_ok = lock(&self.sessions).get(id, now).is_some_and(|s| s.anonymous() && session::same(field(&form_data, "csrf"), &s.csrf));
        if !csrf_ok {
            return again(self, "The page was out of date. Please try again.", 403);
        }
        let (user, password) = (field(&form_data, "user").trim(), field(&form_data, "password"));
        let key_user = format!("user:{}", user.chars().take(32).collect::<String>());
        let key_ip = format!("ip:{}", ip);
        let keys = [key_user.as_str(), key_ip.as_str()];
        if let Err(wait) = lock(&self.limiter).check(&keys, now) {
            self.note("nobody", ip, "login locked out: too many failed tries");
            let mut r = again(self, &format!("Too many failed tries. Wait {} seconds.", wait.as_secs() + 1), 429);
            r.headers.push(("Retry-After".into(), (wait.as_secs() + 1).to_string()));
            return r;
        }
        let wrong = "Wrong name or password, or not an administrator.";
        if !moorust_users::valid_name(user) || password.is_empty() || password.len() > 256 {
            lock(&self.limiter).fail(&keys, now);
            return again(self, wrong, 401);
        }
        match self.backend.call(user, ip, &Action::Auth { password: password.to_string() }) {
            Ok(_) => {
                lock(&self.limiter).success(&keys);
                let mut sessions = lock(&self.sessions);
                sessions.end(id);
                let (new_id, _) = sessions.login(user, now);
                drop(sessions);
                Response::redirect("/status").with("Set-Cookie", &self.cookie(&new_id))
            }
            Err(e) if e.contains("wait") => again(self, &e, 429),
            Err(e) if e.starts_with("wrong") => {
                lock(&self.limiter).fail(&keys, now);
                again(self, wrong, 401)
            }
            Err(e) => again(self, &format!("Cannot log in now: {}", e), 503),
        }
    }

    // ---- pages ----

    fn render(&self, a: &Auth, title: &str, active: &str, body: String) -> Response {
        Response::html(200, pages::page(title, active, &a.csrf, a.flash.as_deref(), &body))
    }

    fn failed(&self, a: &Auth, title: &str, active: &str, e: &str) -> Response {
        self.render(a, title, active, format!("<div class=\"flash err\">{}</div>", esc(e)))
    }

    fn pages(&self, a: &Auth, ip: &str, path: &str, req: &Request) -> Response {
        let q = query_of(req);
        match path {
            "/" => Response::redirect("/status"),
            "/status" => self.status(a, ip),
            "/network" => self.network(a, ip),
            "/services" => self.services(a, ip),
            "/services/logs" => {
                let name = field(&q, "name");
                match self.call(a, ip, Action::ServiceLogs { name: name.into() }) {
                    Ok(t) => self.render(a, &format!("Service {}", name), "services", format!("<p><a href=\"/services\">Back to services</a></p>{}", pre(&t))),
                    Err(e) => self.failed(a, "Service log", "services", &e),
                }
            }
            "/software" => self.software(a, ip),
            "/job" => {
                let id = field(&q, "id");
                let title = "Software job";
                match self.job_block(a, ip, id) {
                    Ok(block) => self.render(a, title, "software", format!("<div data-refresh=\"/fragment/job?id={}\" data-every=\"2000\">{}</div><p><a href=\"/software\">Back to software</a></p>", pages::enc(id), block)),
                    Err(e) => self.failed(a, title, "software", &e),
                }
            }
            "/update" => match self.call(a, ip, Action::UpdateStatus) {
                Ok(t) => self.render(a, "Update", "update", format!("<div class=\"card\"><h2>Versions</h2>{}</div><p class=\"mute\">This page only shows the state. Updating is done with <code>moorust update</code> or in Settings on the desktop.</p>", pre(&t))),
                Err(e) => self.failed(a, "Update", "update", &e),
            },
            "/backup" => self.backup(a, ip),
            "/logs" => self.logs(a, ip),
            "/logs/view" => {
                let name = field(&q, "name");
                match self.call(a, ip, Action::LogTail { name: name.into() }) {
                    Ok(t) => self.render(a, name, "logs", format!("<p><a href=\"/logs\">Back to logs</a> &middot; <a href=\"/logs/download?name={}\">Download</a></p>{}", pages::enc(name), pre(&t))),
                    Err(e) => self.failed(a, "Log", "logs", &e),
                }
            }
            "/logs/download" => {
                let name = field(&q, "name");
                match self.backend.call(&a.user, ip, &Action::LogGet { name: name.into() }) {
                    Ok(data) => Response::new(200, "text/plain; charset=utf-8", data).with("Content-Disposition", &format!("attachment; filename=\"{}\"", if proto::plain_name(name) { name } else { "log.txt" })),
                    Err(e) => plain(404, &e),
                }
            }
            "/power" => self.render(
                a,
                "Power",
                "power",
                format!(
                    "<div class=\"card\"><p>Both ask for your password again.</p>{}{}</div>",
                    form("/power/reboot", &a.csrf, false, &format!("{}<button class=\"warn\">Restart</button>", CONFIRM)),
                    form("/power/shutdown", &a.csrf, false, &format!("{}<button class=\"warn\">Shut down</button>", CONFIRM))
                ),
            ),
            "/fragment/status" => match self.call(a, ip, Action::Status) {
                Ok(t) => Response::html(200, pages::status_block(&t)),
                Err(e) => plain(503, &e),
            },
            "/fragment/job" => match self.job_block(a, ip, field(&q, "id")) {
                Ok(b) => Response::html(200, b),
                Err(e) => plain(404, &e),
            },
            "/api/v1/status" => match self.call(a, ip, Action::Status) {
                Ok(t) => {
                    let body: Vec<String> = pages::pairs(&t).iter().map(|(k, v)| format!("{}:{}", pages::json_str(k), pages::json_str(v))).collect();
                    // Repeated keys (disks, temperatures) come out as the last one; the page
                    // shows them all, this is for scripts that want the simple values.
                    Response::new(200, "application/json", format!("{{{}}}", body.join(",")))
                }
                Err(e) => Response::new(503, "application/json", format!("{{\"error\":{}}}", pages::json_str(&e))),
            },
            "/api/v1/job" => match self.call(a, ip, Action::Job { id: field(&q, "id").parse().unwrap_or(0) }) {
                Ok(t) => {
                    let mut lines = t.splitn(3, '\n');
                    let (state, title, out) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""), lines.next().unwrap_or(""));
                    Response::new(200, "application/json", format!("{{\"state\":{},\"title\":{},\"output\":{}}}", pages::json_str(state), pages::json_str(title), pages::json_str(out)))
                }
                Err(e) => Response::new(404, "application/json", format!("{{\"error\":{}}}", pages::json_str(&e))),
            },
            _ => plain(404, "no such page"),
        }
    }

    fn status(&self, a: &Auth, ip: &str) -> Response {
        let block = match self.call(a, ip, Action::Status) {
            Ok(t) => pages::status_block(&t),
            Err(e) => format!("<div class=\"flash err\">{}</div>", esc(&e)),
        };
        let metrics = self.call(a, ip, Action::Metrics).map(|m| format!("<details><summary>Metrics</summary>{}</details>", pre(&m))).unwrap_or_default();
        self.render(a, "Status", "status", format!("<div data-refresh=\"/fragment/status\" data-every=\"5000\">{}</div>{}", block, metrics))
    }

    fn network(&self, a: &Auth, ip: &str) -> Response {
        let state = self.call(a, ip, Action::WifiStatus).unwrap_or_else(|e| e);
        let mut body = format!("<div class=\"card\"><h2>State</h2>{}</div><div class=\"card\"><h2>Saved networks</h2>", pre(&state));
        match self.call(a, ip, Action::WifiList) {
            Ok(list) if !list.trim().is_empty() => {
                body.push_str("<table><tr><th>Name</th><th>Security</th><th></th></tr>");
                for line in list.lines() {
                    let (ssid, kind) = line.split_once('\t').unwrap_or((line, ""));
                    let remove = form("/network/forget", &a.csrf, true, &format!("{}{}<button class=\"warn\">Remove</button>", hidden("ssid", ssid), CONFIRM));
                    body.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td></tr>", esc(ssid), esc(kind), remove));
                }
                body.push_str("</table>");
            }
            Ok(_) => body.push_str("<p class=\"mute\">None yet.</p>"),
            Err(e) => body.push_str(&format!("<p class=\"mute\">{}</p>", esc(&e))),
        }
        body.push_str("</div><div class=\"card\"><h2>Add a network</h2><p class=\"mute\">The network must be in range now. Open, WPA2 and WPA3 networks only (company networks with a login: use <code>wifi</code> on the machine). This can take a minute.</p>");
        body.push_str(&form("/network/add", &a.csrf, false, "<input name=\"ssid\" placeholder=\"Network name\" required maxlength=\"32\" autocapitalize=\"none\"><input type=\"password\" name=\"password\" placeholder=\"Network password\" autocomplete=\"off\" maxlength=\"128\"><button>Connect</button>"));
        body.push_str("</div>");
        self.render(a, "Network", "network", body)
    }

    fn services(&self, a: &Auth, ip: &str) -> Response {
        let list = match self.call(a, ip, Action::ServiceList) {
            Ok(l) => l,
            Err(e) => return self.failed(a, "Services", "services", &e),
        };
        let mut body = String::from("<div class=\"card\"><table><tr><th>Name</th><th>At boot</th><th>State</th><th></th></tr>");
        for line in list.lines().skip(1) {
            let mut w = line.split_whitespace();
            let (Some(name), Some(boot)) = (w.next(), w.next()) else { continue };
            let state = w.collect::<Vec<_>>().join(" ");
            let mut buttons = String::new();
            for (verb, label) in [("start", "Start"), ("stop", "Stop"), ("restart", "Restart")] {
                buttons.push_str(&form("/services/ctl", &a.csrf, true, &format!("{}{}<button class=\"plain\">{}</button>", hidden("name", name), hidden("verb", verb), label)));
            }
            buttons.push_str(&format!(" <a href=\"/services/logs?name={}\">Log</a>", pages::enc(name)));
            body.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", esc(name), esc(boot), esc(&state), buttons));
        }
        body.push_str("</table></div>");
        self.render(a, "Services", "services", body)
    }

    fn software(&self, a: &Auth, ip: &str) -> Response {
        let list = match self.call(a, ip, Action::AddonList) {
            Ok(l) => l,
            Err(e) => return self.failed(a, "Software", "software", &e),
        };
        let mut body = String::from("<div class=\"card\"><table><tr><th>Name</th><th>Version</th><th></th></tr>");
        for line in list.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            let [id, installed, version, name] = f[..] else { continue };
            let action = if installed == "1" {
                form("/software/remove", &a.csrf, true, &format!("{}{}<button class=\"warn\">Remove</button>", hidden("id", id), CONFIRM))
            } else if id == "chromium" {
                "<span class=\"mute\">from a file, in Settings</span>".to_string()
            } else {
                form("/software/install", &a.csrf, true, &format!("{}<button>Install</button>", hidden("id", id)))
            };
            body.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td></tr>", esc(name), if installed == "1" { esc(version) } else { "not installed".into() }, action));
        }
        body.push_str("</table></div>");
        body.push_str(&form("/software/check", &a.csrf, false, "<button class=\"plain\">Check for updates</button>"));
        self.render(a, "Software", "software", body)
    }

    /// The job's state and output; with a marker for the script when it has ended.
    fn job_block(&self, a: &Auth, ip: &str, id: &str) -> Result<String, String> {
        let id: u32 = id.parse().map_err(|_| "no such job".to_string())?;
        let t = self.call(a, ip, Action::Job { id })?;
        let mut parts = t.splitn(3, '\n');
        let (state, title, out) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let note = match state {
            "running" => "Working... this page updates by itself.",
            "done" => "Finished.",
            _ => "Failed.",
        };
        let fin = if state == "running" { "" } else { "<span data-final></span>" };
        Ok(format!("<div class=\"card\"><h2>{}</h2><p>{}</p>{}{}</div>", esc(title), note, pre(out), fin))
    }

    fn backup(&self, a: &Auth, ip: &str) -> Response {
        let found = self.call(a, ip, Action::BackupStatus).unwrap_or_default();
        let mut body = String::from("<div class=\"card\"><h2>Backups found</h2>");
        if found.trim().is_empty() {
            body.push_str("<p class=\"mute\">None in /data or on plugged-in disks.</p>");
        } else {
            body.push_str("<table><tr><th>File</th><th>Size</th><th>Date (UTC)</th></tr>");
            for line in found.lines() {
                let f: Vec<&str> = line.split('\t').collect();
                if let [path, size, date] = f[..] {
                    body.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td></tr>", esc(path), pages::human(size.parse().unwrap_or(0)), esc(date)));
                }
            }
            body.push_str("</table>");
        }
        body.push_str("</div><p class=\"mute\">This page only shows the state. Backups are made with <code>moorust backup FILE</code> or in Settings on the desktop.</p>");
        self.render(a, "Backup", "backup", body)
    }

    fn logs(&self, a: &Auth, ip: &str) -> Response {
        let list = match self.call(a, ip, Action::LogList) {
            Ok(l) => l,
            Err(e) => return self.failed(a, "Logs", "logs", &e),
        };
        let mut body = String::from("<div class=\"card\"><table><tr><th>Log</th><th>Size</th><th></th></tr>");
        for line in list.lines() {
            let (name, size) = line.split_once('\t').unwrap_or((line, "0"));
            let q = pages::enc(name);
            body.push_str(&format!("<tr><td><a href=\"/logs/view?name={q}\">{}</a></td><td>{}</td><td><a href=\"/logs/download?name={q}\">Download</a></td></tr>", esc(name), pages::human(size.parse().unwrap_or(0))));
        }
        body.push_str("</table></div>");
        self.render(a, "Logs", "logs", body)
    }

    // ---- actions (POST) ----

    fn post(&self, a: &Auth, ip: &str, path: &str, f: &[(String, String)]) -> Response {
        let back = |me: &Self, to: &str, result: Result<String, String>, done: &str| {
            let flash = match result {
                Ok(t) if last_line(&t).is_empty() => format!("ok:{}", done),
                Ok(t) => format!("ok:{}", last_line(&t)),
                Err(e) => format!("err:{}", last_line(&e)),
            };
            me.set_flash(a, flash);
            Response::redirect(to)
        };
        let confirm = field(f, "confirm").to_string();
        match path {
            "/logout" => {
                self.note(&a.user, ip, "logout");
                lock(&self.sessions).end(&a.id);
                Response::redirect("/login").with("Set-Cookie", &format!("{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict", COOKIE))
            }
            "/network/forget" => {
                let r = self.try_action(Action::parse("wifi-forget", &[field(f, "ssid"), &confirm]), a, ip);
                back(self, "/network", r, "network removed")
            }
            "/network/add" => {
                let r = self.try_action(Action::parse("wifi-add", &[field(f, "ssid"), field(f, "password")]), a, ip);
                back(self, "/network", r, "connected")
            }
            "/services/ctl" => {
                let verb = match field(f, "verb") {
                    "start" => Verb::Start,
                    "stop" => Verb::Stop,
                    "restart" => Verb::Restart,
                    _ => return plain(400, "bad action"),
                };
                let r = self.try_action(Action::parse(Action::ServiceCtl { verb, name: String::new() }.name(), &[field(f, "name")]), a, ip);
                back(self, "/services", r, "done")
            }
            "/software/install" | "/software/remove" | "/software/check" => {
                let parsed = match path {
                    "/software/install" => Action::parse("addon-install", &[field(f, "id")]),
                    "/software/remove" => Action::parse("addon-remove", &[field(f, "id"), &confirm]),
                    _ => Ok(Action::AddonCheck),
                };
                match self.try_action(parsed, a, ip) {
                    Ok(id) => Response::redirect(&format!("/job?id={}", pages::enc(id.trim()))),
                    Err(e) => back(self, "/software", Err(e), ""),
                }
            }
            "/power/reboot" | "/power/shutdown" => {
                let r = self.try_action(Action::parse(if path.ends_with("reboot") { "reboot" } else { "shutdown" }, &[&confirm]), a, ip);
                match r {
                    Ok(t) => self.render(a, "Power", "power", format!("<div class=\"flash\">{}</div><p class=\"mute\">The connection will drop. Start the tunnel again when the machine is back.</p>", esc(&last_line(&t)))),
                    Err(e) => back(self, "/power", Err(e), ""),
                }
            }
            _ => plain(404, "no such action"),
        }
    }

    fn try_action(&self, parsed: Result<Action, String>, a: &Auth, ip: &str) -> Result<String, String> {
        self.call(a, ip, parsed?)
    }
}

/// Serves one connection: one request, one answer, then close.
pub fn serve_connection<S: Read + Write>(front: &Front, stream: &mut S, peer: IpAddr) {
    let response = match http::read_request(stream, Duration::from_secs(15)) {
        Ok(req) => {
            let head_only = req.method == Method::Head;
            let r = front.handle(&req, peer, Instant::now());
            let _ = r.write_to(stream, head_only);
            return;
        }
        Err(http::Error::Refuse(code, why)) => plain(code, why),
        Err(http::Error::Gone) => return,
    };
    let _ = response.write_to(stream, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<(String, String)>>,
    }

    impl Backend for Arc<Fake> {
        fn call(&self, user: &str, _ip: &str, action: &Action) -> Result<Vec<u8>, String> {
            lock(&self.calls).push((user.to_string(), action.name().to_string()));
            match action {
                Action::Auth { password } if password == "kata-sandi-1" && user == "root" => Ok(b"admin".to_vec()),
                Action::Auth { .. } => Err("wrong name or password, or not an administrator".into()),
                Action::Status => Ok(b"hostname=moo\nuptime=100\nmem_total=1000\nmem_available=500\n".to_vec()),
                Action::Metrics => Ok(b"x 1\n".to_vec()),
                Action::WifiStatus => Ok(b"connected <b>Kantor</b>\n".to_vec()),
                Action::WifiList => Ok(b"Kantor<script>\twpa2\n".to_vec()),
                Action::ServiceList => Ok(b"NAME AT BOOT STATE\nweb enabled running (pid 3)\n".to_vec()),
                Action::AddonList => Ok(b"vlc\t0\t\tVLC\nchromium\t0\t\tChromium\n".to_vec()),
                Action::AddonInstall { .. } => Ok(b"1".to_vec()),
                Action::Job { .. } => Ok(b"running\nInstall vlc\nline one\n".to_vec()),
                Action::LogList => Ok(b"sshd.log\t13\n".to_vec()),
                Action::LogTail { .. } | Action::LogGet { .. } => Ok(b"satu\ndua\n".to_vec()),
                Action::UpdateStatus => Ok(b"running slot : A\n".to_vec()),
                Action::BackupStatus => Ok(Vec::new()),
                Action::Power { confirm, .. } if confirm != "kata-sandi-1" => Err("the password is wrong".into()),
                Action::Power { .. } => Ok(b"The machine is restarting.\n".to_vec()),
                _ => Ok(Vec::new()),
            }
        }
    }

    fn front() -> (Front, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        (Front::new(Box::new(fake.clone()), false), fake)
    }

    fn peer() -> IpAddr {
        "127.0.0.1".parse().unwrap()
    }

    struct Client<'a> {
        front: &'a Front,
        cookie: Option<String>,
    }

    impl Client<'_> {
        fn send(&mut self, method: &str, target: &str, body: &str, extra: &str) -> (u16, String, Vec<(String, String)>) {
            let cookie = self.cookie.as_ref().map_or(String::new(), |c| format!("Cookie: {}={}\r\n", COOKIE, c));
            let raw = if method == "POST" {
                format!("POST {} HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n{}{}\r\n{}", target, body.len(), cookie, extra, body)
            } else {
                format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n{}{}\r\n", method, target, cookie, extra)
            };
            let req = http::read_request(&mut raw.as_bytes(), Duration::from_secs(5)).unwrap();
            let r = self.front.handle(&req, peer(), Instant::now());
            if let Some((_, c)) = r.headers.iter().find(|(k, _)| k == "Set-Cookie") {
                let v = c.split(';').next().unwrap().split_once('=').unwrap().1.to_string();
                self.cookie = if v.is_empty() { None } else { Some(v) };
            }
            (r.status, String::from_utf8_lossy(&r.body).into_owned(), r.headers)
        }

        fn token(html: &str) -> String {
            let i = html.find("name=\"csrf\" value=\"").unwrap() + 19;
            html[i..i + 64].to_string()
        }

        fn login(&mut self, user: &str, password: &str) -> (u16, String) {
            let (_, html, _) = self.send("GET", "/login", "", "");
            let t = Self::token(&html);
            let (s, b, _) = self.send("POST", "/login", &format!("csrf={}&user={}&password={}", t, user, password), "");
            (s, b)
        }

        fn page(&mut self, path: &str) -> (u16, String) {
            let (s, b, _) = self.send("GET", path, "", "");
            (s, b)
        }

        fn csrf(&mut self) -> String {
            Self::token(&self.page("/power").1)
        }
    }

    #[test]
    fn login_flow() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        // Pages need a login.
        let (s, _, h) = c.send("GET", "/status", "", "");
        assert_eq!(s, 303);
        assert!(h.iter().any(|(k, v)| k == "Location" && v == "/login"));
        assert_eq!(c.login("root", "salah-sandi").0, 401);
        assert_eq!(c.page("/status").0, 303);
        assert_eq!(c.login("root", "kata-sandi-1").0, 303);
        let (s, html) = c.page("/status");
        assert_eq!(s, 200);
        assert!(html.contains("moo") && html.contains("Log out") && html.contains("data-refresh"));
        // Logging out ends it.
        let t = c.csrf();
        let (s, _, _) = c.send("POST", "/logout", &format!("csrf={}", t), "");
        assert_eq!(s, 303);
        assert_eq!(c.page("/status").0, 303);
    }

    #[test]
    fn the_cookie_is_locked_down() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        let (_, _, h) = c.send("GET", "/login", "", "");
        let cookie = &h.iter().find(|(k, _)| k == "Set-Cookie").unwrap().1;
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict") && cookie.contains("Path=/") && !cookie.contains("Secure"));
        let secure = Front::new(Box::new(Arc::new(Fake::default())), true);
        assert!(secure.cookie("x").contains("; Secure"));
    }

    #[test]
    fn a_session_id_from_before_login_is_not_kept() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        c.send("GET", "/login", "", "");
        let before = c.cookie.clone();
        assert_eq!(c.login("root", "kata-sandi-1").0, 303);
        assert_ne!(before, c.cookie);
        // The old id does not lead anywhere.
        let mut old = Client { front: &f, cookie: before };
        assert_eq!(old.page("/status").0, 303);
    }

    #[test]
    fn posts_without_a_session_or_token_are_refused() {
        let (f, fake) = front();
        let mut anon = Client { front: &f, cookie: None };
        for path in ["/power/reboot", "/power/shutdown", "/network/forget", "/network/add", "/services/ctl", "/software/install", "/software/remove", "/software/check", "/logout"] {
            let (s, _, _) = anon.send("POST", path, "confirm=kata-sandi-1&id=vlc&name=web&verb=stop&ssid=x&password=y", "");
            assert_eq!(s, 403, "{}", path);
        }
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        let before = lock(&fake.calls).len();
        for path in ["/power/reboot", "/network/forget", "/services/ctl", "/software/install", "/software/remove", "/logout"] {
            // No token, a wrong token, an empty one, a token with extra bits.
            let t = c.csrf();
            for body in ["confirm=kata-sandi-1&id=vlc&name=web&verb=stop&ssid=x".to_string(), format!("csrf={}&confirm=kata-sandi-1", "0".repeat(64)), "csrf=&confirm=kata-sandi-1".to_string(), format!("csrf={}x&confirm=kata-sandi-1", t), format!("csrf={}", &t[..63])] {
                let n = lock(&fake.calls).len();
                let (s, _, _) = c.send("POST", path, &body, "");
                assert_eq!(s, 403, "{} {}", path, body);
                // Nothing was asked of the helper except a note about the refusal.
                let calls = lock(&fake.calls);
                assert!(calls[n..].iter().all(|(_, a)| a == "note"), "{:?}", &calls[n..]);
            }
        }
        // Still logged in after all that (a bad token is not a logout).
        assert_eq!(c.page("/status").0, 200);
        assert!(lock(&fake.calls).len() > before);
        // Another session's token does not work.
        let mut d = Client { front: &f, cookie: None };
        d.login("root", "kata-sandi-1");
        let other = d.csrf();
        let (s, _, _) = c.send("POST", "/power/reboot", &format!("csrf={}&confirm=kata-sandi-1", other), "");
        assert_eq!(s, 403);
    }

    #[test]
    fn a_good_token_runs_the_action() {
        let (f, fake) = front();
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        let t = c.csrf();
        let (s, body, _) = c.send("POST", "/power/reboot", &format!("csrf={}&confirm=kata-sandi-1", t), "");
        assert_eq!(s, 200);
        assert!(body.contains("restarting"));
        assert!(lock(&fake.calls).iter().any(|(u, a)| u == "root" && a == "reboot"));
        // A wrong password gives an error message on the Power page and nothing happens.
        let (s, _, h) = c.send("POST", "/power/shutdown", &format!("csrf={}&confirm=salah", t), "");
        assert_eq!(s, 303);
        assert!(h.iter().any(|(k, v)| k == "Location" && v == "/power"));
        assert!(c.page("/power").1.contains("the password is wrong"));
        // The message is shown once.
        assert!(!c.page("/power").1.contains("the password is wrong"));
    }

    #[test]
    fn other_origins_and_hosts_are_refused() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        let t = c.csrf();
        let body = format!("csrf={}&confirm=kata-sandi-1", t);
        assert_eq!(c.send("POST", "/power/reboot", &body, "Origin: http://evil.example\r\n").0, 403);
        assert_eq!(c.send("POST", "/power/reboot", &body, "Origin: http://127.0.0.1:9999\r\n").0, 403);
        assert_eq!(c.send("POST", "/power/reboot", &body, "Origin: null\r\n").0, 200);
        assert_eq!(c.send("POST", "/power/reboot", &body, "Origin: http://127.0.0.1:8080\r\n").0, 200);
        // DNS rebinding: a name that is not ours.
        for host in ["evil.example", "evil.example:8080", "127.0.0.1.evil.example", "192.168.1.5:8080", "localhost:abc", "[::2]:80", "127.0.0.1:"] {
            let raw = format!("GET /login HTTP/1.1\r\nHost: {}\r\n\r\n", host);
            let req = http::read_request(&mut raw.as_bytes(), Duration::from_secs(5)).unwrap();
            assert_eq!(f.handle(&req, peer(), Instant::now()).status, 400, "{}", host);
        }
        for host in ["127.0.0.1", "127.0.0.1:8080", "localhost:8080", "[::1]:8080", "localhost"] {
            let raw = format!("GET /login HTTP/1.1\r\nHost: {}\r\n\r\n", host);
            let req = http::read_request(&mut raw.as_bytes(), Duration::from_secs(5)).unwrap();
            assert_eq!(f.handle(&req, peer(), Instant::now()).status, 200, "{}", host);
        }
    }

    #[test]
    fn failed_logins_are_limited() {
        let (f, fake) = front();
        let mut c = Client { front: &f, cookie: None };
        for _ in 0..3 {
            assert_eq!(c.login("root", "salah-sandi").0, 401);
        }
        let helper_calls = lock(&fake.calls).iter().filter(|(_, a)| a == "auth").count();
        let (s, body) = c.login("root", "kata-sandi-1");
        assert_eq!(s, 429);
        assert!(body.contains("Too many"));
        // The right password was not even tried: no more guesses reach the helper.
        assert_eq!(lock(&fake.calls).iter().filter(|(_, a)| a == "auth").count(), helper_calls);
        // Garbage names count too, and never reach the helper.
        for _ in 0..5 {
            c.login("../../etc", "x");
        }
        assert_eq!(lock(&fake.calls).iter().filter(|(_, a)| a == "auth").count(), helper_calls);
    }

    #[test]
    fn the_login_form_needs_its_own_token() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        // No form fetched first: no cookie, no token.
        assert_eq!(c.send("POST", "/login", "csrf=x&user=root&password=kata-sandi-1", "").0, 403);
        c.send("GET", "/login", "", "");
        assert_eq!(c.send("POST", "/login", &format!("csrf={}&user=root&password=kata-sandi-1", "1".repeat(64)), "").0, 403);
        // Not a form at all.
        let raw = "POST /login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let req = http::read_request(&mut raw.as_bytes(), Duration::from_secs(5)).unwrap();
        assert_eq!(f.handle(&req, peer(), Instant::now()).status, 415);
    }

    #[test]
    fn pages_all_render_and_escape() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        for path in ["/", "/status", "/network", "/services", "/software", "/update", "/backup", "/logs", "/logs/view?name=sshd.log", "/power", "/job?id=1", "/fragment/status", "/fragment/job?id=1", "/api/v1/status", "/api/v1/job?id=1", "/services/logs?name=web", "/static/app.css", "/static/app.js"] {
            let (s, body) = c.page(path);
            assert!(s == 200 || s == 303, "{} {}", path, s);
            // Any markup from the system's own text is shown as text.
            assert!(!body.contains("<script>") && !body.contains("<b>Kantor"), "{}", path);
        }
        let (_, html) = c.page("/network");
        assert!(html.contains("Kantor&lt;script&gt;") && html.contains("connected &lt;b&gt;"));
        let (s, dl, h) = c.send("GET", "/logs/download?name=sshd.log", "", "");
        assert_eq!(s, 200);
        assert_eq!(dl, "satu\ndua\n");
        assert!(h.iter().any(|(k, v)| k == "Content-Disposition" && v.contains("sshd.log")));
        // The page structure has no external script or style.
        let (_, html) = c.page("/status");
        assert!(!html.contains("http://") && !html.contains("https://"));
        assert_eq!(html.matches("<script").count(), 1);
        assert!(!html.contains("onclick") && !html.contains("style=\"") || html.contains("class=\"bar\""));
    }

    #[test]
    fn api_and_fragments_say_401_not_a_login_page() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        for path in ["/api/v1/status", "/fragment/status", "/api/v1/job?id=1", "/fragment/job?id=1"] {
            assert_eq!(c.page(path).0, 401, "{}", path);
        }
        assert_eq!(c.page("/nope").0, 303);
        c.login("root", "kata-sandi-1");
        assert_eq!(c.page("/nope").0, 404);
        assert_eq!(c.page("/fragment/job?id=abc").0, 404);
    }

    #[test]
    fn head_and_other_methods() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        let (s, body, _) = c.send("HEAD", "/status", "", "");
        assert_eq!(s, 200);
        assert!(!body.is_empty()); // the writer drops it on the wire
        let raw = "POST /status HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n";
        let req = http::read_request(&mut raw.as_bytes(), Duration::from_secs(5)).unwrap();
        assert!(f.handle(&req, peer(), Instant::now()).status >= 400);
    }

    #[test]
    fn serving_a_connection_end_to_end() {
        struct Pipe(Vec<u8>, Vec<u8>);
        impl Read for Pipe {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(b.len());
                b[..n].copy_from_slice(&self.0[..n]);
                self.0.drain(..n);
                Ok(n)
            }
        }
        impl Write for Pipe {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (f, _) = front();
        let mut p = Pipe(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(), Vec::new());
        serve_connection(&f, &mut p, peer());
        let out = String::from_utf8(p.1).unwrap();
        assert!(out.starts_with("HTTP/1.1 200 OK") && out.contains("Content-Security-Policy"));
        // Hostile input gets an error answer, then nothing more.
        let mut p = Pipe(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(), Vec::new());
        serve_connection(&f, &mut p, peer());
        assert!(String::from_utf8(p.1).unwrap().starts_with("HTTP/1.1 501"));
        let mut p = Pipe(Vec::new(), Vec::new());
        serve_connection(&f, &mut p, peer());
        assert!(p.1.is_empty());
    }

    #[test]
    fn software_install_goes_to_the_job_page() {
        let (f, _) = front();
        let mut c = Client { front: &f, cookie: None };
        c.login("root", "kata-sandi-1");
        let t = c.csrf();
        let (s, _, h) = c.send("POST", "/software/install", &format!("csrf={}&id=vlc", t), "");
        assert_eq!(s, 303);
        assert!(h.iter().any(|(k, v)| k == "Location" && v == "/job?id=1"));
        // A bad name is refused here already, without asking the helper.
        let (s, _, h) = c.send("POST", "/software/install", &format!("csrf={}&id=..%2Fx", t), "");
        assert_eq!(s, 303);
        assert!(h.iter().any(|(k, v)| k == "Location" && v == "/software"));
        assert!(c.page("/software").1.contains("bad name"));
    }
}
