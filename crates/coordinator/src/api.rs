//! The web UI and its JSON API: routing, login and roles, settings changes
//! (each recorded in the audit log), history and statistics.

use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use corefarm_proto::join;
use serde::Deserialize;

use crate::Coordinator;
use crate::auth::{self, Identity, Role};
use crate::http::{MAX_BODY, Request, Response};
use crate::state::{HelperSettings, InitiatorSettings, Kind};
use crate::{pools, release, upgrade};

const UI_HTML: &str = include_str!("ui.html");
const LOGIN_HTML: &str = include_str!("login.html");
/// Also the icon of the documentation.
const ICON: &str = include_str!("../../../doc/assets/icon.svg");
/// Points in the utilization chart.
const CHART_POINTS: usize = 360;
/// Slows down password guessing.
const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);
const MAX_PRIORITY: u32 = 1000;
/// Most characters in the comment of a helper or initiator.
const MAX_COMMENT: usize = 200;
const JOIN_CODE_HOURS: u64 = 24;

/// Distinguishes a missing field from an explicit `null`.
mod double_option {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

pub fn percent_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Kind and name in `/api/helpers/NAME` or `/api/initiators/NAME`.
fn machine_in(path: &str) -> Option<(Kind, String)> {
    let helper = path.strip_prefix("/api/helpers/").map(|name| (Kind::Helper, name));
    let machine = helper.or_else(|| Some((Kind::Initiator, path.strip_prefix("/api/initiators/")?)));
    machine.map(|(kind, name)| (kind, percent_decode(name)))
}

fn bad_load(load: f64) -> bool {
    load.is_nan() || load < 0.0
}

const BAD_POOL: &str = "pool names use letters, digits, '.', '_' and '-' (at most 64)";

/// Trims a comment. An empty one is none.
fn clean_comment(text: Option<String>) -> Result<Option<String>, Response> {
    let text = text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
    match &text {
        Some(t) if t.chars().count() > MAX_COMMENT || t.chars().any(char::is_control) => {
            Err(Response::error(400, format!("a comment is one line with at most {MAX_COMMENT} characters")))
        }
        _ => Ok(text),
    }
}

fn parse<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| Response::error(400, e.to_string()))
}

/// Checks a password. One at a time, however many connections there are, so
/// that the delay after a wrong one limits guessing.
fn check_password(users: &RwLock<auth::Users>, user: &str, password: &str) -> Option<Identity> {
    static GUESS: Mutex<()> = Mutex::new(());
    let _guard = GUESS.lock().unwrap_or_else(PoisonError::into_inner);
    let id = users.read().unwrap().check_password(user, password);
    if id.is_none() {
        std::thread::sleep(FAILED_LOGIN_DELAY);
    }
    id
}

/// Whether a `Host` header names this machine's loopback address. Another name
/// means a foreign web page that made its name point to 127.0.0.1.
fn local_host(host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "[::1]"
}

/// Without a login, only this machine may do what gives access to the farm.
pub fn allowed_without_login(c: &Coordinator, req: &Request) -> bool {
    c.users.is_some() || (c.ui_local && local_host(req.header("host")))
}

/// The request body as recorded in the audit log.
fn audit_detail(body: &[u8]) -> String {
    String::from_utf8_lossy(body).chars().filter(|c| !c.is_control()).take(500).collect()
}

impl Coordinator {
    /// Only admins may send a package; other requests are small.
    pub fn max_body(&self, req: &Request) -> usize {
        let package = req.path == upgrade::FILE_PATH && self.identify(req).is_some_and(|who| who.role == Role::Admin);
        if package { upgrade::MAX_PACKAGE } else { MAX_BODY }
    }

    pub fn handle_http(&self, req: &Request) -> Response {
        let path = req.path.split('?').next().unwrap_or("");
        match (req.method.as_str(), path) {
            ("GET", "/login") => return Response::html(LOGIN_HTML),
            ("GET", "/favicon.svg") => return Response::new(200, "image/svg+xml", ICON.into()),
            ("GET", "/install.sh") => return self.install_script(req, false),
            ("GET", "/install.ps1") => return self.install_script(req, true),
            ("POST", "/api/login") => return self.login(req),
            ("POST", "/api/logout") => return self.logout(req),
            _ => {}
        }
        if let ("GET", Some(name)) = (req.method.as_str(), path.strip_prefix(crate::download::PATH)) {
            return self.download(name);
        }
        if let ("GET", Some(page)) = (req.method.as_str(), path.strip_prefix(crate::download::DOCS_PATH)) {
            return crate::download::docs(page);
        }
        let who = self.identify(req);
        if req.method == "GET" && (path == "/" || path == "/index.html") {
            return if who.is_some() { Response::html(UI_HTML) } else { Response::redirect("/login") };
        }
        let Some(who) = who else { return Response::error(401, "login required") };
        match req.method.as_str() {
            "GET" if path.starts_with("/api/update") => {
                self.update_http(path, req.path.split_once('?').map_or("", |(_, q)| q))
            }
            "GET" => self.get(path, &who),
            "POST" => self.post(path, req, &who),
            _ => Response::error(405, "method not allowed"),
        }
    }

    /// Who is asking: everyone is an admin without `--users`; otherwise a
    /// bearer token or a session cookie decides.
    fn identify(&self, req: &Request) -> Option<Identity> {
        let Some(users) = &self.users else {
            return Some(Identity { user: "anonymous".into(), role: Role::Admin, bearer: false });
        };
        if let Some(auth) = req.header("authorization") {
            return auth.strip_prefix("Bearer ").and_then(|t| users.read().unwrap().check_token(t.trim()));
        }
        let token = auth::cookie(req.header("cookie")?, auth::COOKIE)?;
        self.sessions.lookup(token, Instant::now())
    }

    /// Creates a join code for the "Add a machine" dialog. The coordinator doesn't
    /// have the CA key. So all initiators get the same certificate, which the
    /// setup made.
    fn create_join_code(&self, req: &Request, who: &Identity) -> Response {
        if !allowed_without_login(self, req) {
            return Response::error(403, "without a login (--users), machines can only be added over 127.0.0.1");
        }
        let mut answer = serde_json::json!({
            "address": self.address, "code": null, "hours": JOIN_CODE_HOURS,
            "ui": self.ui_url, "downloads": self.downloads_json(),
        });
        if let Some(tls) = &self.tls {
            let dir = self.state_file.with_file_name(join::JOIN_DIR);
            let valid = Duration::from_secs(JOIN_CODE_HOURS * 3600);
            let bundle = tls.files.ca.with_file_name(join::INITIATOR_DIR);
            if !bundle.is_dir() {
                return Response::error(
                    409,
                    format!(
                        "the certificate for new machines is missing. Create it on the coordinator's machine: \
                         {} certs bundle --ca CA-DIR --name web-ui --coordinator {} -o {}",
                        upgrade::installed_program().unwrap_or_default().with_file_name("corefarm").display(),
                        self.address,
                        bundle.display()
                    ),
                );
            }
            match join::invite(&dir, &self.address, &tls.files.ca, "web UI", &bundle, valid) {
                Ok(code) => answer["code"] = code.to_string().into(),
                Err(e) => return Response::error(500, format!("can't create a join code: {e:#}")),
            }
            eprintln!("[coordinator] new join code (by {})", who.user);
            let mut st = self.state.lock().unwrap();
            st.audit(&who.user, "join code", format!("for one machine, valid for {JOIN_CODE_HOURS} hours"));
            self.save(&st);
        }
        Response::json(&answer)
    }

    fn get(&self, path: &str, who: &Identity) -> Response {
        let st = self.state.lock().unwrap();
        match path {
            "/api/state" => {
                let mut v = serde_json::to_value(st.snapshot()).unwrap_or_default();
                v["update"] = self.updates.summary();
                v["release"] = serde_json::json!(*self.release.lock().unwrap());
                Response::json(&v)
            }
            "/api/me" => Response::json(&serde_json::json!({
                "user": who.user, "role": who.role, "login": self.users.is_some(), "upgrade": self.web_upgrade,
            })),
            "/api/stats" => Response::json(&st.stats(CHART_POINTS)),
            "/api/audit" => Response::json(&st.audit_log()),
            "/api/builds.json" => {
                Response::json_file(&serde_json::json!({ "builds": st.export() }), "corefarm-builds.json")
            }
            _ if path.ends_with("/history") => match path.strip_suffix("/history").and_then(machine_in) {
                Some((kind, name)) => Response::json(&st.machine_history(kind, &name)),
                None => Response::error(404, "not found"),
            },
            _ if path.starts_with("/api/commands/") => {
                match path["/api/commands/".len()..].parse().ok().and_then(|id| st.command(id)) {
                    Some(command) => Response::json(&serde_json::json!({ "command": command })),
                    None => Response::error(404, "this command is not known any more"),
                }
            }
            _ => match path.strip_prefix("/api/builds/").map(str::parse::<u64>) {
                Some(Ok(id)) => match st.build(id) {
                    Some((build, jobs)) => Response::json(&serde_json::json!({ "build": build, "jobs": jobs })),
                    None => Response::error(404, format!("no build {id} in the history")),
                },
                _ => Response::error(404, "not found"),
            },
        }
    }

    fn post(&self, path: &str, req: &Request, who: &Identity) -> Response {
        // A custom header can't be sent cross-site without a CORS preflight,
        // which this server never approves. Bearer tokens aren't sent by
        // browsers on their own, so they need no such proof.
        if !who.bearer && req.header("x-corefarm") != Some("1") {
            return Response::error(403, "missing X-Corefarm header");
        }
        if path == "/api/password" {
            return self.change_password(req, who);
        }
        if who.role < Role::Admin {
            return Response::error(403, "changing settings needs the admin role");
        }
        if let Some(machine) = path.strip_suffix("/forget") {
            self.remove_machine(machine, who)
        } else if let Some(machine) = path.strip_suffix("/allow").filter(|p| machine_in(p).is_some()) {
            self.allow_machine(machine, who)
        } else if let Some(machine) = path.strip_suffix("/upgrade").filter(|p| machine_in(p).is_some()) {
            self.upgrade_machine(machine, who)
        } else if let Some((Kind::Helper, name)) = path.strip_suffix("/cancel").and_then(machine_in) {
            self.cancel_job(&name, &req.body, who)
        } else if let Some(name) = path.strip_prefix("/api/helpers/") {
            self.update_helper(&percent_decode(name), &req.body, who)
        } else if let Some(name) = path.strip_prefix("/api/initiators/") {
            self.update_initiator(&percent_decode(name), &req.body, who)
        } else if path == "/api/settings" {
            self.update_settings(&req.body, who)
        } else if let "/api/pools" | "/api/pools/remove" | "/api/pools/rename" = path {
            self.change_pools(path, &req.body, who)
        } else if path == "/api/fallback-reasons/clear" {
            let mut st = self.state.lock().unwrap();
            st.clear_reasons();
            st.audit(&who.user, "fallback reasons", "cleared".into());
            self.save(&st);
            Response::json(&serde_json::json!({}))
        } else if path == "/api/builds/clear" {
            let mut st = self.state.lock().unwrap();
            if let Err(e) = st.clear_builds() {
                return Response::error(500, format!("can't delete the history: {e}"));
            }
            st.audit(&who.user, "builds", "cleared".into());
            Response::json(&serde_json::json!({}))
        } else if path == "/api/join-code" {
            self.create_join_code(req, who)
        } else if path == "/api/release-check" {
            match release::check(self) {
                Ok(found) => Response::json(&serde_json::json!({ "release": found })),
                Err(e) => Response::error(502, format!("can't check for a new release: {e:#}")),
            }
        } else if path == upgrade::PATH || path == upgrade::FILE_PATH {
            self.upgrade(req, who)
        } else {
            Response::error(404, "not found")
        }
    }

    fn login(&self, req: &Request) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Login {
            user: String,
            password: String,
        }
        if req.header("x-corefarm") != Some("1") {
            return Response::error(403, "missing X-Corefarm header");
        }
        let Some(users) = &self.users else { return Response::error(404, "login is not enabled") };
        let l: Login = match parse(&req.body) {
            Ok(l) => l,
            Err(r) => return r,
        };
        match check_password(users, &l.user, &l.password) {
            Some(id) => {
                eprintln!("[coordinator] login: {} ({:?})", id.user, id.role);
                let token = self.sessions.create(&id, Instant::now());
                Response::json(&serde_json::json!({ "user": id.user, "role": id.role }))
                    .with_header("Set-Cookie", auth::session_cookie(&token))
            }
            None => {
                eprintln!("[coordinator] failed login for {:?}", l.user);
                Response::error(401, "wrong user name or password")
            }
        }
    }

    /// Everybody can change their own password.
    fn change_password(&self, req: &Request, who: &Identity) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Change {
            old: String,
            new: String,
        }
        let Some(users) = &self.users else { return Response::error(404, "login is not enabled") };
        if who.bearer {
            return Response::error(403, "tokens have no password");
        }
        let c: Change = match parse(&req.body) {
            Ok(c) => c,
            Err(r) => return r,
        };
        if check_password(users, &who.user, &c.old).is_none() {
            eprintln!("[coordinator] failed password change for {:?}", who.user);
            return Response::error(403, "the current password is wrong");
        }
        {
            let mut users = users.write().unwrap();
            match auth::Users::set_password(&self.users_file, &who.user, &c.new, false) {
                Ok(new) => *users = new,
                Err(e) => return Response::error(400, format!("password not changed: {e:#}")),
            }
        }
        let token = req.header("cookie").and_then(|c| auth::cookie(c, auth::COOKIE)).unwrap_or_default();
        self.sessions.remove_others(&who.user, token);
        eprintln!("[coordinator] password of {} changed", who.user);
        let mut st = self.state.lock().unwrap();
        st.audit(&who.user, "password", "changed".into());
        self.save(&st);
        Response::json(&serde_json::json!({ "ok": true }))
    }

    fn logout(&self, req: &Request) -> Response {
        if let Some(token) = req.header("cookie").and_then(|c| auth::cookie(c, auth::COOKIE)) {
            self.sessions.remove(token);
        }
        Response::json(&serde_json::json!({ "ok": true })).with_header("Set-Cookie", auth::clear_cookie())
    }

    fn update_helper(&self, name: &str, body: &[u8], who: &Identity) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            enabled: Option<bool>,
            /// `null` clears the override.
            #[serde(default, with = "double_option")]
            slots: Option<Option<u32>>,
            #[serde(default, with = "double_option")]
            pool: Option<Option<String>>,
            #[serde(default, with = "double_option")]
            max_load: Option<Option<f64>>,
            #[serde(default, with = "double_option")]
            min_free_mem_mb: Option<Option<u64>>,
            #[serde(default, with = "double_option")]
            comment: Option<Option<String>>,
        }
        let u: Update = match parse(body) {
            Ok(u) => u,
            Err(r) => return r,
        };
        if u.pool.iter().flatten().any(|p| !pools::valid_list(p)) {
            return Response::error(400, BAD_POOL);
        }
        if u.max_load.flatten().is_some_and(bad_load) {
            return Response::error(400, "values must not be negative");
        }
        let comment = match u.comment.map(clean_comment).transpose() {
            Ok(c) => c,
            Err(r) => return r,
        };
        let mut st = self.state.lock().unwrap();
        if !st.has_helper(name) {
            return Response::error(404, format!("no helper named {name}"));
        }
        let mut s: HelperSettings = st.helper_settings(name);
        if let Some(e) = u.enabled {
            s.enabled = e;
        }
        if let Some(slots) = u.slots {
            s.slots = slots;
        }
        if let Some(max_load) = u.max_load {
            s.max_load = max_load;
        }
        if let Some(min_free) = u.min_free_mem_mb {
            s.min_free_mem_mb = min_free;
        }
        if let Some(pool) = u.pool {
            s.pool = pool.map(|p| pools::clean(&p));
        }
        if let Some(comment) = comment {
            s.comment = comment;
        }
        eprintln!(
            "[coordinator] helper {name}: {}, slots: {}, pool: {} (by {})",
            if s.enabled { "enabled" } else { "disabled" },
            s.slots.map(|n| n.to_string()).unwrap_or_else(|| "own setting".into()),
            s.pool.as_deref().unwrap_or("own setting"),
            who.user
        );
        st.set_helper_settings(name, s.clone());
        st.audit(&who.user, &format!("helper {name}"), audit_detail(body));
        self.save(&st);
        Response::json(&s)
    }

    fn update_initiator(&self, name: &str, body: &[u8], who: &Identity) -> Response {
        /// Missing fields keep their value; `null` returns to the
        /// initiator's own setting.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            enabled: Option<bool>,
            #[serde(default, with = "double_option")]
            max_remote: Option<Option<u32>>,
            #[serde(default, with = "double_option")]
            pool: Option<Option<String>>,
            #[serde(default, with = "double_option")]
            comment: Option<Option<String>>,
            #[serde(default, with = "double_option")]
            priority: Option<Option<u32>>,
        }
        let u: Update = match parse(body) {
            Ok(u) => u,
            Err(r) => return r,
        };
        if u.pool.iter().flatten().any(|p| !pools::valid_name(p)) {
            return Response::error(400, BAD_POOL);
        }
        let comment = match u.comment.map(clean_comment).transpose() {
            Ok(c) => c,
            Err(r) => return r,
        };
        if u.priority.flatten().is_some_and(|p| p == 0 || p > MAX_PRIORITY) {
            return Response::error(400, format!("priority must be 1 to {MAX_PRIORITY}"));
        }
        let mut st = self.state.lock().unwrap();
        if !st.has_initiator(name) {
            return Response::error(404, format!("no initiator named {name}"));
        }
        let mut s: InitiatorSettings = st.initiator_settings(name);
        if let Some(enabled) = u.enabled {
            s.enabled = enabled;
        }
        if let Some(max_remote) = u.max_remote {
            s.max_remote = max_remote;
        }
        if let Some(pool) = u.pool {
            s.pool = pool;
        }
        if let Some(comment) = comment {
            s.comment = comment;
        }
        if let Some(priority) = u.priority {
            s.priority = priority;
        }
        eprintln!("[coordinator] initiator {name}: {s:?} (by {})", who.user);
        st.set_initiator_settings(name, s.clone());
        st.audit(&who.user, &format!("initiator {name}"), audit_detail(body));
        self.save(&st);
        Response::json(&s)
    }

    /// Removes a helper or initiator from the farm, also a connected one.
    fn remove_machine(&self, path: &str, who: &Identity) -> Response {
        let Some((kind, name)) = machine_in(path) else { return Response::error(404, "not found") };
        let mut st = self.state.lock().unwrap();
        if !st.remove_machine(kind, &name) {
            return Response::error(404, format!("no machine named {name}"));
        }
        eprintln!("[coordinator] {kind:?} {name} removed (by {})", who.user);
        st.audit(&who.user, &format!("{kind:?} {name}").to_lowercase(), "removed from the farm".into());
        self.save(&st);
        Response::json(&serde_json::json!({ "removed": name }))
    }

    /// Lets a removed helper or initiator connect again.
    fn allow_machine(&self, path: &str, who: &Identity) -> Response {
        let Some((kind, name)) = machine_in(path) else { return Response::error(404, "not found") };
        let mut st = self.state.lock().unwrap();
        if !st.allow(kind, &name) {
            return Response::error(404, format!("{name} was not removed"));
        }
        eprintln!("[coordinator] {kind:?} {name} allowed again (by {})", who.user);
        st.audit(&who.user, &format!("{kind:?} {name}").to_lowercase(), "allowed again".into());
        self.save(&st);
        Response::json(&serde_json::json!({ "allowed": name }))
    }

    /// Asks a helper or initiator to install the newest version now.
    fn upgrade_machine(&self, path: &str, who: &Identity) -> Response {
        let Some((kind, name)) = machine_in(path) else { return Response::error(404, "not found") };
        let mut st = self.state.lock().unwrap();
        let version = match st.ask_upgrade(kind, &name) {
            Ok(version) => version,
            Err(why) => return Response::error(409, why),
        };
        eprintln!("[coordinator] {kind:?} {name}: upgrade to {version} (by {})", who.user);
        st.audit(&who.user, &format!("{kind:?} {name}").to_lowercase(), format!("upgrade to {version}"));
        self.save(&st);
        Response::json(&serde_json::json!({ "version": version }))
    }

    /// Stops a job that runs on a helper.
    fn cancel_job(&self, helper: &str, body: &[u8], who: &Identity) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Cancel {
            job: u64,
        }
        let c: Cancel = match parse(body) {
            Ok(c) => c,
            Err(r) => return r,
        };
        let mut st = self.state.lock().unwrap();
        let Some(label) = st.cancel_job(helper, c.job) else {
            return Response::error(404, "this job does not run any more");
        };
        eprintln!("[coordinator] helper {helper}: cancel {label} (by {})", who.user);
        st.audit(&who.user, &format!("helper {helper}"), format!("cancel {label}"));
        self.save(&st);
        Response::json(&serde_json::json!({}))
    }

    /// Adds, renames or removes a pool. The answer has the names of all pools.
    fn change_pools(&self, path: &str, body: &[u8], who: &Identity) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Pool {
            name: String,
            /// The new name, only to rename it.
            to: Option<String>,
        }
        let Pool { name, to } = match parse(body) {
            Ok(p) => p,
            Err(r) => return r,
        };
        if !pools::valid_name(&name) || to.as_ref().is_some_and(|p| !pools::valid_name(p)) {
            return Response::error(400, BAD_POOL);
        }
        let mut st = self.state.lock().unwrap();
        let (result, what) = match (path, to) {
            ("/api/pools", None) => {
                st.add_pool(&name);
                (Ok(()), "added".to_owned())
            }
            ("/api/pools/remove", None) => (st.remove_pool(&name), "removed".to_owned()),
            ("/api/pools/rename", Some(to)) => (st.rename_pool(&name, &to), format!("renamed to {to}")),
            _ => return Response::error(400, "only a rename needs `to`"),
        };
        if let Err(why) = result {
            return Response::error(409, why);
        }
        eprintln!("[coordinator] pool {name} {what} (by {})", who.user);
        st.audit(&who.user, &format!("pool {name}"), what);
        self.save(&st);
        Response::json(&serde_json::json!({ "pools": st.snapshot().pools }))
    }

    fn update_settings(&self, body: &[u8], who: &Identity) -> Response {
        /// Missing fields keep their value; `null` or 0 clears a limit.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            #[serde(default, with = "double_option")]
            max_remote_per_initiator: Option<Option<u32>>,
            #[serde(default, with = "double_option")]
            max_load: Option<Option<f64>>,
            #[serde(default, with = "double_option")]
            min_free_mem_mb: Option<Option<u64>>,
        }
        let u: Update = match parse(body) {
            Ok(u) => u,
            Err(r) => return r,
        };
        if u.max_load.flatten().is_some_and(bad_load) {
            return Response::error(400, "values must not be negative");
        }
        let mut st = self.state.lock().unwrap();
        let mut new = st.persisted.settings.clone();
        if let Some(v) = u.max_remote_per_initiator {
            new.max_remote_per_initiator = v.filter(|n| *n > 0);
        }
        if let Some(v) = u.max_load {
            new.max_load = v.filter(|x| *x > 0.0);
        }
        if let Some(v) = u.min_free_mem_mb {
            new.min_free_mem_mb = v.filter(|n| *n > 0);
        }
        eprintln!("[coordinator] settings: {new:?} (by {})", who.user);
        st.persisted.settings = new.clone();
        st.audit(&who.user, "settings", audit_detail(body));
        self.save(&st);
        Response::json(&new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_hosts() {
        for ok in ["127.0.0.1:7680", "localhost", "LOCALHOST:80", "[::1]:7680", "[::1]"] {
            assert!(local_host(Some(ok)), "{ok}");
        }
        for bad in ["evil.example:7680", "127.0.0.1.evil.example", "localhost.evil.example:1", "", "[::2]:1"] {
            assert!(!local_host(Some(bad)), "{bad}");
        }
        assert!(!local_host(None));
    }
    use crate::auth::Users;
    use crate::autoscale::ScaleConfig;
    use crate::state::{InitiatorHello, Persisted, State};
    use corefarm_proto::PROTOCOL_VERSION;

    #[test]
    fn decodes_names() {
        assert_eq!(percent_decode("build%2D1"), "build-1");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
        assert_eq!(percent_decode("end%2"), "end%2");
    }

    fn coord(users: Option<Users>) -> Coordinator {
        let scale = ScaleConfig {
            up: None,
            down: None,
            up_after: Duration::ZERO,
            idle_after: Duration::ZERO,
            interval: Duration::ZERO,
        };
        let file = std::env::temp_dir().join(format!("corefarm-coord-test-{}-{}.json", std::process::id(), {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            N.fetch_add(1, Ordering::Relaxed)
        }));
        Coordinator::new(State::new(Persisted::default()), file, users, scale)
    }

    fn get(path: &str, headers: &[(&str, &str)]) -> Request {
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Request { method: "GET".into(), path: path.into(), headers, body: vec![] }
    }

    fn post(path: &str, body: &str, header: bool) -> Request {
        post_with(path, body, if header { &[("X-Corefarm", "1")] } else { &[] })
    }

    fn post_with(path: &str, body: &str, headers: &[(&str, &str)]) -> Request {
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Request { method: "POST".into(), path: path.into(), headers, body: body.as_bytes().to_vec() }
    }

    #[test]
    fn api() {
        let c = coord(None);
        assert_eq!(c.handle_http(&get("/api/state", &[])).status, 200);
        assert_eq!(c.handle_http(&get("/", &[])).status, 200, "no login without --users");
        assert_eq!(c.handle_http(&post("/api/settings", "{}", false)).status, 403);
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": 0.8}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, Some(0.8));
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": -1}"#, true)).status, 400);
        // Missing fields keep their value, unknown ones are rejected, `null` clears.
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"min_free_mem_mb": 512}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, Some(0.8));
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_loads": 1}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": 0}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, None);
        assert_eq!(c.state.lock().unwrap().persisted.settings.min_free_mem_mb, Some(512));
        assert_eq!(c.handle_http(&post("/api/helpers/nope", r#"{"enabled": false}"#, true)).status, 404);

        c.state.lock().unwrap().helper_connected(
            "h1",
            "10.0.0.1:7700".into(),
            corefarm_proto::HelperInfo {
                version: PROTOCOL_VERSION,
                platform: corefarm_proto::Platform::current(),
                sandbox: false,
                slots: 8,
                toolchains: Vec::new(),
                gcc_toolchains: Vec::new(),
            },
            None,
        );
        let job = corefarm_proto::RunningJob { id: 7, label: "exec a".into(), peer: "10.0.0.2:5".into(), millis: 1 };
        c.state.lock().unwrap().helper_jobs("h1", vec![job]);
        let cancel = |helper: &str, id: u64| {
            c.handle_http(&post(&format!("/api/helpers/{helper}/cancel"), &format!(r#"{{"job": {id}}}"#), true)).status
        };
        assert_eq!((cancel("h1", 7), cancel("h1", 8), cancel("nope", 7)), (200, 404, 404));
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"slots": 2}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1").slots, Some(2));
        // `null` clears the override; a missing field leaves it alone.
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"enabled": false}"#, true)).status, 200);
        let off = HelperSettings { enabled: false, slots: Some(2), ..HelperSettings::default() };
        assert_eq!(c.state.lock().unwrap().helper_settings("h1"), off);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"slots": null}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1").slots, None);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"bogus": 1}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"pool": "a b"}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"pool": "gpu"}"#, true)).status, 200);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"pool": "gpu, default,gpu"}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1").pool.as_deref(), Some("gpu,default"));

        let pool =
            |path: &str, name: &str| c.handle_http(&post(path, &format!(r#"{{"name": "{name}"}}"#), true)).status;
        assert_eq!(pool("/api/pools", "release"), 200);
        assert_eq!(pool("/api/pools", "a,b"), 400);
        assert_eq!(pool("/api/pools/remove", "gpu"), 409);
        assert_eq!(pool("/api/pools/remove", "default"), 409);
        assert_eq!(pool("/api/pools/rename", "release"), 400);
        let rename = |to: &str| {
            let body = format!(r#"{{"name": "release", "to": "{to}"}}"#);
            c.handle_http(&post("/api/pools/rename", &body, true)).status
        };
        assert_eq!((rename("a b"), rename("gpu"), rename("rel")), (400, 409, 200));
        assert_eq!(pool("/api/pools/remove", "release"), 409);
        assert_eq!(pool("/api/pools/remove", "rel"), 200);

        let hello = InitiatorHello { pool: None, priority: None, local_slots: 4 };
        c.state.lock().unwrap().initiator_connected("me@box", hello);
        assert_eq!(c.handle_http(&post("/api/initiators/me%40box", r#"{"priority": 5}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().initiator_settings("me@box").priority, Some(5));
        assert_eq!(c.handle_http(&post("/api/initiators/me@box", r#"{"priority": 0}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/initiators/me@box", r#"{"max_remote": 0}"#, true)).status, 200);
        // An initiator uses only one pool.
        assert_eq!(c.handle_http(&post("/api/initiators/me@box", r#"{"pool": "a,b"}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/initiators/nobody", r#"{"priority": 2}"#, true)).status, 404);

        for path in ["/api/helpers/h1", "/api/initiators/me@box"] {
            let set =
                |text: &str| c.handle_http(&post(path, &serde_json::json!({ "comment": text }).to_string(), true));
            assert_eq!(set(&"x".repeat(201)).status, 400);
            assert_eq!(set("two\nlines").status, 400);
            assert!(String::from_utf8(set(" Bürö <2> ").body).unwrap().contains("\"comment\":\"Bürö <2>\""));
            assert!(String::from_utf8(set(" ").body).unwrap().contains("\"comment\":null"));
        }

        // A connected machine can be removed, and allowed again.
        assert_eq!(c.handle_http(&post("/api/helpers/h1/allow", "{}", true)).status, 404);
        assert_eq!(c.handle_http(&post("/api/helpers/h1/forget", "{}", true)).status, 200);
        assert_eq!(c.handle_http(&post("/api/helpers/h1/forget", "{}", true)).status, 404);
        assert!(c.state.lock().unwrap().is_removed(Kind::Helper, "h1"));
        assert_eq!(c.handle_http(&post("/api/helpers/h1/allow", "{}", true)).status, 200);
        assert_eq!(c.handle_http(&post("/api/initiators/me%40box/forget", "{}", true)).status, 200);

        let audit = c.state.lock().unwrap().audit_log();
        assert_eq!(audit[0].action, "initiator me@box");
        assert_eq!(audit[0].user, "anonymous");
        assert!(audit.iter().any(|a| a.action == "settings" && a.detail.contains("max_load")));

        assert_eq!(c.handle_http(&post("/api/release-check", "{}", false)).status, 403);
        assert_eq!(c.handle_http(&post("/api/fallback-reasons/clear", "{}", false)).status, 403);
        assert_eq!(c.handle_http(&post("/api/fallback-reasons/clear", "{}", true)).status, 200);
        assert_eq!(c.handle_http(&post("/api/builds/clear", "{}", false)).status, 403);
        assert_eq!(c.handle_http(&post("/api/builds/clear", "{}", true)).status, 200);
        let saved = std::fs::read_to_string(&c.state_file).unwrap();
        assert!(saved.contains("\"reasons_since\": 1"), "{saved}");

        assert_eq!(c.handle_http(&get("/api/builds/1", &[])).status, 404);
        assert_eq!(c.handle_http(&get("/api/builds/x", &[])).status, 404);
        let all = c.handle_http(&get("/api/builds.json", &[]));
        assert_eq!((all.status, all.body.as_slice()), (200, br#"{"builds":[]}"#.as_slice()));
        assert_eq!(c.handle_http(&get("/api/stats?x=1", &[])).status, 200);
        let _ = std::fs::remove_file(&c.state_file);
    }

    fn users() -> (Users, String) {
        let token = "t0ken";
        let users = Users {
            user: vec![
                auth::User { name: "ann".into(), role: Role::Admin, password: auth::hash_password("pw", 10) },
                auth::User { name: "vic".into(), role: Role::Viewer, password: auth::hash_password("pw", 10) },
            ],
            token: vec![auth::Token { name: "ci".into(), role: Role::Admin, sha256: auth::token_hash(token) }],
        };
        (users, token.into())
    }

    fn login(c: &Coordinator, user: &str) -> String {
        let r = c.handle_http(&post("/api/login", &format!(r#"{{"user": "{user}", "password": "pw"}}"#), true));
        assert_eq!(r.status, 200);
        let cookie = &r.headers.iter().find(|(k, _)| *k == "Set-Cookie").unwrap().1;
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        cookie.split(';').next().unwrap().to_owned()
    }

    #[test]
    fn login_and_roles() {
        let (u, token) = users();
        let c = coord(Some(u));
        assert_eq!(c.handle_http(&get("/api/state", &[])).status, 401);
        assert_eq!(c.handle_http(&get("/", &[])).status, 302);
        assert_eq!(c.handle_http(&get("/login", &[])).status, 200);
        assert_eq!(c.handle_http(&get("/favicon.svg", &[])).status, 200);
        assert_eq!(c.handle_http(&post("/api/settings", "{}", true)).status, 401);
        assert_eq!(c.handle_http(&get("/api/state", &[("Cookie", "cf_session=forged")])).status, 401);

        let viewer = login(&c, "vic");
        assert_eq!(c.handle_http(&get("/api/state", &[("Cookie", &viewer)])).status, 200);
        assert_eq!(c.handle_http(&get("/", &[("Cookie", &viewer)])).status, 200);
        let r = c.handle_http(&post_with("/api/settings", "{}", &[("Cookie", &viewer), ("X-Corefarm", "1")]));
        assert_eq!(r.status, 403, "viewers can't change settings");

        let admin = login(&c, "ann");
        let r = c.handle_http(&post_with("/api/settings", r#"{"max_load": 1}"#, &[("Cookie", &admin)]));
        assert_eq!(r.status, 403, "cookie sessions still need the CSRF header");
        let r = c.handle_http(&post_with(
            "/api/settings",
            r#"{"max_load": 1}"#,
            &[("Cookie", &admin), ("X-Corefarm", "1")],
        ));
        assert_eq!(r.status, 200);
        assert_eq!(c.state.lock().unwrap().audit_log()[0].user, "ann");

        // Bearer tokens: no cookie, no CSRF header needed.
        let bearer = format!("Bearer {token}");
        let r = c.handle_http(&post_with("/api/settings", r#"{"max_load": 2}"#, &[("Authorization", &bearer)]));
        assert_eq!(r.status, 200);
        assert_eq!(c.state.lock().unwrap().audit_log()[0].user, "token:ci");
        assert_eq!(c.handle_http(&get("/api/me", &[("Authorization", "Bearer wrong")])).status, 401);

        let r = c.handle_http(&post_with("/api/logout", "", &[("Cookie", &admin)]));
        assert_eq!(r.status, 200);
        assert_eq!(c.handle_http(&get("/api/state", &[("Cookie", &admin)])).status, 401);
        let _ = std::fs::remove_file(&c.state_file);
    }
}
