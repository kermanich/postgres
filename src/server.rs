//! Everything that talks to PostgreSQL. Names are quoted by the server's own `format`.
use crate::{
    agent::{copy::MOVED, http, keys::Keys},
    decide::*,
    names::*,
};
use kermanich_model::{Id, Loss, Value, value::Map};
use kermanich_proto::{
    Fault,
    engine::{Found, Outcome, Perform, Reading, Subject},
    secrets::{Hidden, Reply, Request, VersionRef},
    wire,
};
use postgres_protocol::password::scram_sha_256;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio_postgres::{Client, Config, NoTls, config::SslMode, error::SqlState};

pub struct Postgres {
    pub courier: PathBuf,
    /// Connects here instead of to the address of the service. For tests and repairs.
    pub dial: Option<(String, u16)>,
    /// The image of the class production. Without it that class is refused.
    pub image: Option<String>,
    /// Tests: the copy agent answers here instead of at the address of the copy.
    pub agent: Option<std::net::SocketAddr>,
    /// Tests: the engine dies in front of the statement with this number. Negative: never.
    pub die_at: Arc<AtomicI64>,
}

pub enum Trouble {
    /// Nothing was sent.
    Before(Fault),
    /// The server answered that this statement failed.
    Failed(tokio_postgres::Error),
    /// The connection broke or took too long in the middle.
    Broke(String),
    No(Fault),
}
impl From<tokio_postgres::Error> for Trouble {
    fn from(e: tokio_postgres::Error) -> Trouble {
        match e.code() {
            // Ended by a time limit or by somebody else: a part may have happened.
            Some(c) if *c == SqlState::QUERY_CANCELED || c.code().starts_with("57P") => {
                Trouble::Broke(text(&e))
            }
            Some(_) => Trouble::Failed(e),
            None => Trouble::Broke(text(&e)),
        }
    }
}
/// The message of the server without details or the statement.
fn text(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => format!("{} ({})", d.message(), d.code().code()),
        None => e.to_string(),
    }
}
impl Trouble {
    pub(crate) fn words(self) -> String {
        match self {
            Trouble::Before(f) | Trouble::No(f) => f.text,
            Trouble::Failed(e) => text(&e),
            Trouble::Broke(t) => t,
        }
    }
    fn outcome(self) -> Outcome {
        let (fault, permanent) = match self {
            Trouble::Broke(why) => return Outcome::Unclear { why },
            Trouble::Before(f) => (f, false),
            Trouble::No(f) => (f, true),
            Trouble::Failed(e) => {
                let t = text(&e);
                match e.code() {
                    Some(c) if *c == SqlState::DISK_FULL => {
                        (Fault::new("StorageFull", t).fix("make the volume of the server larger"), false)
                    }
                    _ => (Fault::new("Refused", t), false),
                }
            }
        };
        Outcome::Refused { fault, permanent }
    }
}
type Tried<T> = Result<T, Trouble>;

/// One connection that counts its statements.
struct Session {
    client: Client,
    die_at: Arc<AtomicI64>,
}
impl Session {
    fn alive(&self) -> Tried<()> {
        if self.die_at.fetch_sub(1, Ordering::Relaxed) == 0 {
            return Err(Trouble::Broke("the engine died here in a test".into()));
        }
        Ok(())
    }
    /// Runs a statement in which `%I` is a name and `%L` a text.
    async fn run(&self, sql: &str, args: &[&str]) -> Tried<()> {
        self.alive()?;
        let sql = if args.is_empty() {
            sql.to_owned()
        } else {
            self.client.query_one("SELECT format($1, VARIADIC $2::text[])", &[&sql, &args]).await?.get(0)
        };
        Ok(self.client.batch_execute(&sql).await?)
    }
    async fn one(&self, sql: &str, args: &[&str]) -> Tried<Option<Option<String>>> {
        let args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = args.iter().map(|a| a as _).collect();
        Ok(self.client.query_opt(sql, &args).await?.map(|r| r.get(0)))
    }
    /// The comment of a database, `None` when there is no such database.
    async fn comment(&self, database: &str) -> Tried<Option<String>> {
        let sql = "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = $1";
        Ok(self.one(sql, &[database]).await?.map(Option::unwrap_or_default))
    }
    /// The same for a role.
    async fn role_comment(&self, role: &str) -> Tried<Option<String>> {
        let sql = "SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = $1";
        Ok(self.one(sql, &[role]).await?.map(Option::unwrap_or_default))
    }
}

impl Postgres {
    pub fn new(courier: PathBuf, dial: Option<(String, u16)>) -> Postgres {
        Postgres { courier, dial, image: None, agent: None, die_at: Arc::new(AtomicI64::new(-1)) }
    }

    async fn values(&self, s: &Subject, what: VersionRef) -> Result<Vec<(String, Hidden)>, Fault> {
        let r = Request::Use { what, for_object: s.object.id.clone() };
        match wire::call(&self.courier, &r).await? {
            Reply::Values(v) => Ok(v),
            _ => Err(Fault::new("BadReply", "the courier answered another question")),
        }
    }
    async fn password(&self, s: &Subject, what: VersionRef) -> Result<Hidden, Fault> {
        let mut v = self.values(s, what).await?;
        let at = v.iter().position(|(k, _)| k == "password");
        at.map(|i| v.swap_remove(i).1)
            .ok_or_else(|| Fault::new("NoPassword", "the secret has no key `password`"))
    }
    /// `ca`: the authority of this one database, for `Tls::Own`.
    async fn open(
        &self,
        server: &Server,
        ca: Option<&str>,
        user: &str,
        password: &Hidden,
        database: &str,
    ) -> Tried<Session> {
        let mut c = Config::new();
        if let Some(a) = server.address {
            // The name is for the certificate; the name service may be away.
            c.hostaddr(a);
        }
        let (host, port) = self.dial.clone().unwrap_or((server.host.clone(), server.port));
        c.host(host).port(port).user(user).password(password.reveal()).dbname(database);
        c.application_name("kermanich").connect_timeout(Duration::from_secs(5));
        let limit = "-c statement_timeout=25s -c lock_timeout=15s -c client_min_messages=warning";
        c.options(limit);
        // The default would quietly go on without TLS when the server has none.
        let encrypted = server.tls != Tls::Off;
        c.ssl_mode(if encrypted { SslMode::Require } else { SslMode::Disable });
        let unreachable = |why: String| Trouble::Before(Fault::new("Unreachable", why));
        let opened = async {
            if encrypted {
                let own = if server.tls == Tls::Own { Some(ca.unwrap_or_default()) } else { None };
                let (client, link) = c.connect(tls(own)?).await.map_err(|e| unreachable(text(&e)))?;
                tokio::spawn(link);
                return Tried::Ok(client);
            }
            let (client, link) = c.connect(NoTls).await.map_err(|e| unreachable(text(&e)))?;
            tokio::spawn(link);
            Ok(client)
        };
        let client = tokio::time::timeout(Duration::from_secs(8), opened)
            .await
            .map_err(|_| unreachable("the server does not answer".into()))??;
        Ok(Session { client, die_at: self.die_at.clone() })
    }
    async fn admin(&self, s: &Subject, database: &str) -> Tried<Session> {
        let server = Server::of(s).map_err(Trouble::Before)?;
        let mut values = self.values(s, server.admin.clone()).await.map_err(Trouble::Before)?;
        let mut take = |k: &str| values.iter().position(|(x, _)| x == k).map(|i| values.swap_remove(i).1);
        let user = take("username").map(|u| String::from_utf8_lossy(u.reveal()).into_owned());
        let password = take("password").ok_or_else(|| {
            Trouble::Before(Fault::new("NoPassword", "the admin secret has no key `password`"))
        })?;
        let ca = if server.tls == Tls::Own { Some(self.keys(s).await?.1) } else { None };
        self.open(&server, ca.as_deref(), user.as_deref().unwrap_or("postgres"), &password, database).await
    }
    /// Production: the key for orders to the copy, and the authority that programs check it with.
    async fn keys(&self, s: &Subject) -> Tried<(ring::hmac::Key, String)> {
        let what = Server::of(s).map_err(Trouble::Before)?.admin;
        let values = self.values(s, what).await.map_err(Trouble::Before)?;
        let bad = |e: String| Trouble::Before(Fault::new("NoKey", e));
        let key = values.iter().find(|(k, _)| k == "agent").map(|(_, v)| v);
        let key = key.ok_or_else(|| bad("the secret of the server has no key `agent`".into()))?;
        let keys = Keys::new(key.reveal()).map_err(|e| bad(e.to_string()))?;
        Ok((keys.orders(), keys.authority_pem().map_err(|e| bad(e.to_string()))?))
    }
    async fn order(&self, s: &Subject, word: &str) -> Tried<Value> {
        self.order_all(s, Value::map([("order", Value::text(word))])).await
    }
    /// Gives an order to the copy. The answer is its state.
    async fn order_all(&self, s: &Subject, order: Value) -> Tried<Value> {
        let server = Server::of(s).map_err(Trouble::Before)?;
        let to = match &self.agent {
            Some(a) => *a,
            None => match server.address {
                Some(a) => (a, AGENT_PORT).into(),
                None => return Err(Trouble::Before(Fault::new("ServerNotReady", "the copy has no address"))),
            },
        };
        let key = self.keys(s).await?.0;
        http::ask(to, &key, &order).await.map_err(|t| match t {
            http::Trouble::Refused(e) => Trouble::Before(Fault::new("Refused", e)),
            http::Trouble::Unclear(e) => Trouble::Broke(e),
        })
    }
    /// The database for work that does not need a special one.
    fn lobby(s: &Subject) -> String {
        // Outside servers may have no `postgres`, but they have the one we were sent to.
        let create = s.object.spec.get("external.create").and_then(Value::as_bool) == Some(true);
        if external(&s.object) && !create { database(&s.object) } else { "postgres".into() }
    }

    pub async fn read(&self, s: &Subject) -> Reading {
        let work = tokio::time::timeout(Duration::from_secs(20), self.look(s));
        match work.await {
            Ok(Ok(Some(values))) => {
                // The core compares whatever has the name of a field with what the plan promised for that field. Our plan
                // promises `extensions.<name>`, so that one is meant.
                let field =
                    |k: &String| k != "extensions" && s.object.spec.get(k).is_some_and(|v| *v != Value::Null);
                debug_assert!(!values.keys().any(field), "the name of a field: {:?}", values.keys());
                Reading::Found { handle: database(&s.object), values: Value::Map(values) }
            }
            Ok(Ok(None)) => Reading::NotFound,
            Ok(Err(t)) => Reading::CannotTell { why: t.words() },
            Err(_) => Reading::CannotTell { why: "the server does not answer in time".into() },
        }
    }
    async fn look(&self, s: &Subject) -> Tried<Option<Map>> {
        let o = &s.object;
        let name = database(o);
        let (mut ca, mut backup, mut copy) = (Value::Null, Value::Null, Value::Null);
        if production(o) {
            let state = self.order(s, "state").await?;
            let word = |k: &str| state.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
            match word("phase").as_str() {
                "running" => {}
                // The copy has looked at both disks and signed what it saw.
                "empty" => return Ok(None),
                p => {
                    let f = Fault::new("ServerNotReady", format!("the copy is {p}: {}", word("text")));
                    return Err(Trouble::Before(f));
                }
            }
            ca = self.keys(s).await?.1.into();
            backup = state.get("backup").cloned().unwrap_or_default();
            copy = state.get("copy").cloned().unwrap_or_default();
        }
        let admin = self.admin(s, &Self::lobby(s)).await?;
        let sql = "SELECT oid::text, shobj_description(oid, 'pg_database'),
                          (SELECT system_identifier::text FROM pg_control_system())
                   FROM pg_database WHERE datname = $1";
        let Some(row) = admin.client.query_opt(sql, &[&name]).await? else { return Ok(None) };
        let (oid, comment, system): (String, Option<String>, String) = (row.get(0), row.get(1), row.get(2));
        let more = marked(comment.as_deref().unwrap_or(""), &s.installation, &o.id);
        let ours = more.is_some();
        let copying = more.and_then(|m| m.strip_prefix("copying ")).and_then(|n| n.parse::<i64>().ok());

        let names: Vec<String> =
            ACCESS.iter().flat_map(|a| [group(o, a), login(o, a, 1), login(o, a, 2)]).collect();
        let sql = "SELECT rolname::text, rolcanlogin, coalesce(shobj_description(r.oid, 'pg_authid'), ''),
                          (SELECT count(*) FROM pg_stat_activity a WHERE a.usesysid = r.oid)
                   FROM pg_roles r WHERE rolname = ANY($1)";
        let (mut roles, mut grants) = (Map::new(), None);
        for r in admin.client.query(sql, &[&names]).await? {
            let (role, can, comment, sessions): (String, bool, String, i64) =
                (r.get(0), r.get(1), r.get(2), r.get(3));
            let more = marked(&comment, &s.installation, &o.id);
            let mut m = Map::from([
                ("login".into(), Value::Bool(can)),
                ("sessions".into(), Value::Int(sessions)),
                ("ours".into(), Value::Bool(more.is_some())),
            ]);
            if let Some(v) = more.and_then(|m| m.strip_prefix("secret ")) {
                m.insert("secret".into(), Value::text(v));
            }
            if role == group(o, "owner") {
                // Rights belong to one database, so a new one of the same name starts again.
                let of_this = more.and_then(|m| m.strip_prefix(&format!("grants {oid} ")));
                grants = of_this.and_then(|n| n.parse::<i64>().ok());
            }
            roles.insert(role, Value::Map(m));
        }
        let inside = self.admin(s, &name).await?;
        let sql = "SELECT 1 FROM pg_event_trigger WHERE evtname = $1";
        let closed = inside.client.query_opt(sql, &[&MOVED]).await?.is_some();
        let sql = "SELECT extname::text FROM pg_extension WHERE extname <> 'plpgsql'";
        let extensions = inside.client.query(sql, &[]).await?;
        let extensions = extensions.iter().map(|r| (r.get::<_, String>(0), Value::Bool(true))).collect();
        Ok(Some(Map::from([
            ("ours".into(), Value::Bool(ours)),
            // With an addition it was only half made when it was captured.
            ("captured".into(), Value::Bool(captured(comment.as_deref().unwrap_or(""), s) == Some(""))),
            ("server".into(), Value::text(system)),
            ("ca".into(), ca),
            ("backups".into(), backup),
            ("copy".into(), copy),
            ("copying".into(), copying.map_or(Value::Null, Value::Int)),
            ("closed".into(), closed.into()),
            ("roles".into(), Value::Map(roles)),
            ("grants".into(), grants.map_or(Value::Null, Value::Int)),
            ("extensions".into(), Value::Map(extensions)),
        ])))
    }

    pub async fn perform(&self, p: &Perform) -> Outcome {
        let s = &p.subject;
        let name = database(&s.object);
        let (step, _) = p.call.step.split_once(' ').unwrap_or((&p.call.step, ""));
        let work = async {
            match step {
                "create-database" => {
                    let from = p.call.request.get("from").filter(|f| **f != Value::Null);
                    if production(&s.object) {
                        if let Some(why) = self.make_server(s, from, false).await? {
                            return Ok(Some(why));
                        }
                        if let Some(from) = from {
                            self.rename(s, from, &name).await?;
                        }
                    }
                    self.create(s, &name, p.call.request.get("copying").and_then(Value::as_int)).await
                }
                // The same object once more, from its own backups. It never makes an empty database.
                "restore-database" => {
                    let from = p.call.request.get("from").filter(|f| **f != Value::Null);
                    let none = || Trouble::No(Fault::new("BadSource", "the order does not say from where"));
                    if let Some(why) = self.make_server(s, Some(from.ok_or_else(none)?), true).await? {
                        return Ok(Some(why));
                    }
                    if self.admin(s, "postgres").await?.comment(&name).await?.is_some() {
                        return Ok(None);
                    }
                    let text = format!(
                        "the server runs, and only the database {name} in it is gone, so somebody has dropped it. Nothing \
                         is restored over a server that runs"
                    );
                    let fix = format!("make a new object with `from: {}@<moment>`", s.object.label());
                    Err(Trouble::No(Fault::new("OnlyDropped", text).fix(fix)))
                }
                "copy" => {
                    let of = |k: &str| (k.to_owned(), p.call.request.get(k).cloned().unwrap_or_default());
                    let order = [("order".into(), "copy".into()), ("database".into(), name.clone().into())];
                    let order = Map::from_iter(order.into_iter().chain([of("number"), of("real")]));
                    self.order_all(s, Value::Map(order)).await.map(|_| ())
                }
                "renew" => {
                    let n = p.call.request.get("number").and_then(Value::as_int).unwrap_or_default();
                    self.renew(s, &name, n, p.call.loss != Loss::Nothing).await
                }
                "finish-copy" => {
                    let n = p.call.request.get("number").and_then(Value::as_int).unwrap_or_default();
                    let admin = self.admin(s, "postgres").await?;
                    self.alone(&admin, s).await?;
                    let is = admin.comment(&name).await?.unwrap_or_default();
                    match marked(&is, &s.installation, &s.object.id) {
                        Some("") => Ok(()),
                        Some(m) if m == format!("copying {n}") => {
                            let comment = mark(&s.installation, &s.object.id, "");
                            admin.run("COMMENT ON DATABASE %I IS %L", &[&name, &comment]).await
                        }
                        _ => Err(Trouble::No(Fault::new(
                            "OtherCopy",
                            "this is not the copy that was compared",
                        ))),
                    }
                }
                "close" => {
                    let to = p.call.request.get("to").and_then(Value::as_text).unwrap_or_default();
                    match self.close(s, &name, to).await? {
                        0 => Ok(()),
                        n => return Ok(Some(format!("{n} sessions are still ending"))),
                    }
                }
                "open" => {
                    let inside = self.admin(s, &name).await?;
                    inside.run("BEGIN", &[]).await?;
                    inside.run("DROP EVENT TRIGGER IF EXISTS %I", &[MOVED]).await?;
                    inside.run("DROP SCHEMA IF EXISTS %I CASCADE", &[MOVED]).await?;
                    inside.run("COMMIT", &[]).await
                }
                "mark" => {
                    let admin = self.admin(s, &Self::lobby(s)).await?;
                    let comment = mark(&s.installation, &s.object.id, "");
                    admin.run("COMMENT ON DATABASE %I IS %L", &[&name, &comment]).await
                }
                "create-roles" => self.create_roles(s).await,
                "grant" => self.grant(s, &name).await,
                "set-passwords" => self.set_passwords(s, number(p)?, &name).await,
                "extension" => {
                    let e = p.call.request.get("extension").and_then(Value::as_text).unwrap_or_default();
                    let inside = self.admin(s, &name).await?;
                    let done = inside.run("CREATE EXTENSION IF NOT EXISTS %I", &[e]).await;
                    done.map_err(|t| no_extension(t, e))
                }
                "lock" => self.lock(s, number(p)?).await,
                "drop-database" => self.drop_database(s, &name).await,
                "drop-roles" => self.drop_roles(s, &name).await,
                x => Err(Trouble::No(Fault::new("UnknownStep", format!("there is no step `{x}`")))),
            }
            .map(|()| None)
        };
        match tokio::time::timeout(Duration::from_secs(45), work).await {
            Ok(Ok(Some(why))) => Outcome::Working { why, after_seconds: 2 },
            Ok(Ok(None)) => {
                Outcome::Done { handle: (step == "create-database").then_some(name), reading: None }
            }
            Ok(Err(t)) => t.outcome(),
            Err(_) => Outcome::Unclear { why: "the server did not answer in time".into() },
        }
    }

    /// Production: an empty copy gets the order to make a new database, or to restore one. This is the only place that gives it,
    /// and the core comes here only for a new object or after a person has agreed to an empty one.
    /// Says what it waits for, or `None` when the server runs. `aloud`: a try that failed ends this call, so that
    /// `next` can ask a person after some time.
    async fn make_server(&self, s: &Subject, from: Option<&Value>, aloud: bool) -> Tried<Option<String>> {
        let state = self.order(s, "state").await?;
        let word = |k: &str| state.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
        // It is tried again and again, and a person has to see why.
        let tells = |what: &str| match word("failed").as_str() {
            "" => Some(what.to_owned()),
            why => Some(format!("{what}. The last try failed: {why}")),
        };
        match word("phase").as_str() {
            "running" => Ok(None),
            "empty" => {
                let Some(from) = from else {
                    self.order(s, "make").await?;
                    return Ok(tells("the copy makes a new database"));
                };
                let of = |k: &str| (k.to_owned(), from.get(k).cloned().unwrap_or_default());
                let order = Map::from([("order".into(), "restore".into()), of("system"), of("at")]);
                self.order_all(s, Value::Map(order)).await?;
                match word("failed") {
                    why if aloud && !why.is_empty() => {
                        let text = format!("the restore did not succeed and is tried again: {why}");
                        Err(Trouble::Before(Fault::new("RestoreFailed", text)))
                    }
                    _ => Ok(tells("the copy restores the backup")),
                }
            }
            p @ ("looking" | "making" | "starting") => Ok(tells(&format!("the copy is {p}"))),
            p => {
                let f = Fault::new("ServerNotReady", format!("the copy is {p}: {}", word("text")));
                Err(Trouble::Before(f))
            }
        }
    }

    /// Drops an unfinished copy and begins an empty one. The mark that says "unfinished" is in the catalogue of the server
    /// and is there before the database has its name, but an older engine gives such a database to programs all the
    /// same. So what counts is whether a login was ever given a password. `signed`: a person has given it up.
    async fn renew(&self, s: &Subject, name: &str, number: i64, signed: bool) -> Tried<()> {
        let admin = self.admin(s, "postgres").await?;
        self.alone(&admin, s).await?;
        let is = admin.comment(name).await?;
        let is = is.as_deref().map(|c| marked(c, &s.installation, &s.object.id));
        match is {
            Some(Some(m)) if m == format!("copying {number}") => return Ok(()),
            Some(Some(m)) if m.starts_with("copying ") => {
                let logins: Vec<String> =
                    ACCESS.iter().flat_map(|a| [login(&s.object, a, 1), login(&s.object, a, 2)]).collect();
                // The administrator of the server is no program, and nobody but the engine has that login.
                let sql = "SELECT rolname::text FROM pg_authid WHERE NOT rolsuper AND
                           (rolcanlogin OR rolname = ANY($1) AND rolpassword IS NOT NULL) ORDER BY 1";
                let had = admin.client.query(sql, &[&logins]).await?;
                let had: Vec<String> = had.iter().map(|r| r.get(0)).collect();
                if !had.is_empty() && !signed {
                    let text = format!(
                        "programs have had logins for the database {name} ({}), so it is no copy that nobody knows. It stays",
                        had.join(", ")
                    );
                    return Err(Trouble::No(Fault::new("InUse", text)));
                }
                for role in logins.iter().filter(|r| had.contains(r)) {
                    admin.run("ALTER ROLE %I NOLOGIN PASSWORD NULL", &[role]).await?;
                    let comment = mark(&s.installation, &s.object.id, "");
                    admin.run("COMMENT ON ROLE %I IS %L", &[role, &comment]).await?;
                }
                admin.run("DROP DATABASE %I WITH (FORCE)", &[name]).await?;
            }
            // Died between the two.
            None => {}
            _ => return Err(Trouble::No(Fault::new("InUse", format!("the database {name} is no copy")))),
        }
        drop(admin);
        self.create(s, name, Some(number)).await
    }
    /// Programs get a clear word at their next login, and the sessions that are open end now. Logins that only
    /// read may stay. Gives the number of sessions that are still there.
    async fn close(&self, s: &Subject, name: &str, to: &str) -> Tried<i64> {
        let o = &s.object;
        let all = ["app", "owner"].map(|a| [login(o, a, 1), login(o, a, 2)]).concat();
        let inside = self.admin(s, name).await?;
        self.alone(&inside, s).await?;
        inside.run("BEGIN", &[]).await?;
        inside.run("CREATE SCHEMA IF NOT EXISTS %I", &[MOVED]).await?;
        let sql = "CREATE OR REPLACE FUNCTION %I.refuse() RETURNS event_trigger LANGUAGE plpgsql AS $f$ BEGIN
                   IF session_user IN (%L, %L, %L, %L) THEN RAISE EXCEPTION USING MESSAGE = %L; END IF; END $f$";
        let words = format!("moved to {to}");
        inside.run(sql, &[MOVED, &all[0], &all[1], &all[2], &all[3], &words]).await?;
        inside.run("DROP EVENT TRIGGER IF EXISTS %I", &[MOVED]).await?;
        inside.run("CREATE EVENT TRIGGER %I ON login EXECUTE FUNCTION %I.refuse()", &[MOVED, MOVED]).await?;
        inside.run("ALTER EVENT TRIGGER %I ENABLE ALWAYS", &[MOVED]).await?;
        inside.run("COMMIT", &[]).await?;
        let sql = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                   WHERE datname = current_database() AND usename::text = ANY($1)";
        inside.client.query(sql, &[&all]).await?;
        let sql = "SELECT count(*) FROM pg_stat_activity
                   WHERE datname = current_database() AND usename::text = ANY($1)";
        Ok(inside.client.query_one(sql, &[&all]).await?.get(0))
    }
    /// The restored database still has the names and marks of the other one. All of them change at once, so a
    /// second try finds either everything as it was, or nothing left to do.
    async fn rename(&self, s: &Subject, from: &Value, name: &str) -> Tried<()> {
        let text = |k: &str| from.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
        let (old, id) = (text("name"), text("id"));
        let id =
            Id::parse(&id).ok_or_else(|| Trouble::No(Fault::new("BadSource", "the source has no ID")))?;
        let admin = self.admin(s, "postgres").await?;
        self.alone(&admin, s).await?;
        let is = |c: Option<String>, id: &Id| marked(&c.unwrap_or_default(), &s.installation, id).is_some();
        if is(admin.comment(name).await?, &s.object.id) {
            return Ok(());
        }
        if !is(admin.comment(&old).await?, &id) {
            // Never an empty one instead.
            let text = format!("the restored state holds no database {old} of that object");
            return Err(Trouble::No(Fault::new("NotInBackup", text).fix("choose a later moment")));
        }
        let ours = mark(&s.installation, &s.object.id, "");
        let mut roles = vec![];
        for a in ACCESS {
            roles.push((format!("{old}_{a}"), group(&s.object, a)));
            roles.extend(["a", "b"].map(|x| (format!("{old}_{a}_{x}"), format!("{name}_{a}_{x}"))));
        }
        admin.run("BEGIN", &[]).await?;
        for (was, new) in roles {
            // Not all of them are there, if the moment lies in its first minute.
            if is(admin.role_comment(&was).await?, &id) {
                admin.run("ALTER ROLE %I RENAME TO %I", &[&was, &new]).await?;
                admin.run("COMMENT ON ROLE %I IS %L", &[&new, &ours]).await?;
            }
        }
        admin.run("ALTER DATABASE %I RENAME TO %I", &[&old, name]).await?;
        admin.run("COMMENT ON DATABASE %I IS %L", &[name, &ours]).await?;
        admin.run("COMMIT", &[]).await
    }

    /// Held until the connection ends, so a killed engine's last statement is over before ours.
    async fn alone(&self, admin: &Session, s: &Subject) -> Tried<()> {
        admin.run("SELECT pg_advisory_lock(hashtextextended(%L, 0))", &[s.object.id.as_str()]).await
    }
    /// Created under a name that contains our ID, then marked, then renamed. So at no moment is there
    /// an unmarked database under the final name. Who finds one there asks, because `next` sees it.
    /// `copying`: the number of the copy that will fill it. As long as it stands in the mark, nobody else
    /// has ever used this database.
    async fn create(&self, s: &Subject, name: &str, copying: Option<i64>) -> Tried<()> {
        let o = &s.object;
        let admin = self.admin(s, &Self::lobby(s)).await?;
        if external(o) && o.spec.get("external.create").and_then(Value::as_bool) != Some(true) {
            // We are connected to it, so it exists.
            return Ok(());
        }
        self.alone(&admin, s).await?;
        if admin.comment(name).await?.is_some() {
            return Ok(());
        }
        let draft = format!("kermanich-{}", o.id);
        if admin.comment(&draft).await?.is_none() {
            let sql = "CREATE DATABASE %I TEMPLATE template0 ENCODING 'UTF8'
                       LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8' LOCALE 'C'";
            admin.run(sql, &[&draft]).await?;
        }
        let more = copying.map(|n| format!("copying {n}")).unwrap_or_default();
        let comment = mark(&s.installation, &o.id, &more);
        admin.run("COMMENT ON DATABASE %I IS %L", &[&draft, &comment]).await?;
        admin.run("ALTER DATABASE %I RENAME TO %I", &[&draft, name]).await
    }
    async fn create_roles(&self, s: &Subject) -> Tried<()> {
        let o = &s.object;
        let admin = self.admin(s, &Self::lobby(s)).await?;
        self.alone(&admin, s).await?;
        let ours = mark(&s.installation, &o.id, "");
        admin.run("BEGIN", &[]).await?;
        for a in ACCESS {
            let group = group(o, a);
            for (role, parent) in
                [(&group, None), (&login(o, a, 1), Some(&group)), (&login(o, a, 2), Some(&group))]
            {
                match admin.role_comment(role).await? {
                    Some(c) if marked(&c, &s.installation, &o.id).is_some() => continue,
                    // Its name and its rights are already right. Its password is set as for a new one.
                    Some(c) if captured(&c, s).is_some() => {
                        admin.run("COMMENT ON ROLE %I IS %L", &[role, &ours]).await?;
                        continue;
                    }
                    Some(_) => {
                        let f = Fault::new("RoleTaken", format!("the role {role} exists and is not ours"));
                        return Err(Trouble::No(f.fix("rename the object, or remove that role")));
                    }
                    None => {}
                }
                // A login is opened by `set-passwords`, never without a password.
                admin.run("CREATE ROLE %I NOLOGIN", &[role]).await?;
                admin.run("COMMENT ON ROLE %I IS %L", &[role, &ours]).await?;
                if let Some(p) = parent {
                    admin.run("GRANT %I TO %I", &[p, role]).await?;
                }
            }
        }
        admin.run("COMMIT", &[]).await
    }
    async fn grant(&self, s: &Subject, name: &str) -> Tried<()> {
        let o = &s.object;
        let [app, reader, owner] = ACCESS.map(|a| group(o, a));
        let db = self.admin(s, name).await?;
        self.alone(&db, s).await?;
        db.run("BEGIN", &[]).await?;
        // Somebody else's server keeps its own rules.
        if !external(o) {
            db.run("ALTER DATABASE %I OWNER TO %I", &[name, &owner]).await?;
            db.run("ALTER SCHEMA public OWNER TO %I", &[&owner]).await?;
            db.run("REVOKE ALL ON DATABASE %I FROM PUBLIC", &[name]).await?;
            db.run("REVOKE ALL ON SCHEMA public FROM PUBLIC", &[]).await?;
        }
        db.run("GRANT CREATE ON DATABASE %I TO %I", &[name, &owner]).await?;
        db.run("GRANT CREATE, USAGE ON SCHEMA public TO %I", &[&owner]).await?;
        for (role, tables, sequences) in
            [(&app, "SELECT, INSERT, UPDATE, DELETE", "USAGE, SELECT, UPDATE"), (&reader, "SELECT", "SELECT")]
        {
            db.run("GRANT USAGE ON SCHEMA public TO %I", &[role]).await?;
            for (what, rights) in [("TABLES", tables), ("SEQUENCES", sequences)] {
                db.run(&format!("GRANT {rights} ON ALL {what} IN SCHEMA public TO %I"), &[role]).await?;
                // Also for what the owner creates later.
                let sql = format!("ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT {rights} ON {what} TO %I");
                db.run(&sql, &[&owner, role]).await?;
            }
            let sql = "ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT USAGE ON SCHEMAS TO %I";
            db.run(sql, &[&owner, role]).await?;
        }
        db.run("GRANT CONNECT, TEMPORARY ON DATABASE %I TO %I, %I, %I", &[name, &app, &reader, &owner])
            .await?;
        for g in [1, 2] {
            // Tables belong to the group and not to one login, or the next rotation would lose them.
            let sql = "ALTER ROLE %I IN DATABASE %I SET role = %L";
            db.run(sql, &[&login(o, "owner", g), name, &owner]).await?;
        }
        let oid = db.one("SELECT oid::text FROM pg_database WHERE datname = current_database()", &[]).await?;
        let more = format!("grants {} {GRANTS}", oid.flatten().unwrap_or_default());
        db.run("COMMENT ON ROLE %I IS %L", &[&owner, &mark(&s.installation, &o.id, &more)]).await?;
        db.run("COMMIT", &[]).await
    }
    async fn set_passwords(&self, s: &Subject, generation: i64, name: &str) -> Tried<()> {
        let o = &s.object;
        let mut all = vec![];
        for a in ACCESS {
            let secret = secret(o, a, generation);
            let v = child(s, "Secret", &secret).and_then(version_of).ok_or_else(|| {
                Trouble::Before(Fault::new("NoPassword", format!("Secret/{secret} has no value yet")))
            })?;
            let password = self.password(s, v.clone()).await.map_err(Trouble::Before)?;
            all.push((login(o, a, generation), v, password));
        }
        let server = Server::of(s).map_err(Trouble::Before)?;
        let ca = if server.tls == Tls::Own { Some(self.keys(s).await?.1) } else { None };
        let admin = self.admin(s, &Self::lobby(s)).await?;
        self.alone(&admin, s).await?;
        for (role, _, password) in &all {
            let verifier = scram_sha_256(password.reveal());
            admin.run("ALTER ROLE %I LOGIN PASSWORD %L", &[role, &verifier]).await?;
        }
        for (role, v, password) in &all {
            let test = self.open(&server, ca.as_deref(), role, password, name).await?;
            test.run("SELECT 1", &[]).await?;
            // Only a login that works is marked, and only a marked one is given out.
            let more = format!("secret {}", secret_mark(v));
            admin.run("COMMENT ON ROLE %I IS %L", &[role, &mark(&s.installation, &o.id, &more)]).await?;
        }
        Ok(())
    }
    async fn lock(&self, s: &Subject, generation: i64) -> Tried<()> {
        let o = &s.object;
        let admin = self.admin(s, &Self::lobby(s)).await?;
        self.alone(&admin, s).await?;
        admin.run("BEGIN", &[]).await?;
        for a in ACCESS {
            let role = login(o, a, generation);
            admin.run("ALTER ROLE %I NOLOGIN PASSWORD NULL", &[&role]).await?;
            admin.run("COMMENT ON ROLE %I IS %L", &[&role, &mark(&s.installation, &o.id, "")]).await?;
        }
        admin.run("COMMIT", &[]).await
    }
    async fn drop_database(&self, s: &Subject, name: &str) -> Tried<()> {
        let admin = self.admin(s, &Self::lobby(s)).await?;
        self.alone(&admin, s).await?;
        match admin.comment(name).await? {
            None => Ok(()),
            Some(c) if marked(&c, &s.installation, &s.object.id).is_some() && !external(&s.object) => {
                admin.run("DROP DATABASE IF EXISTS %I WITH (FORCE)", &[name]).await
            }
            Some(_) => Err(Trouble::No(Fault::new("NotOurs", format!("the database {name} is not ours")))),
        }
    }
    async fn drop_roles(&self, s: &Subject, name: &str) -> Tried<()> {
        let o = &s.object;
        let outside = external(o);
        // On a server of somebody else the database stays, so our rights in it have to go first.
        let admin = self.admin(s, &if outside { name.to_owned() } else { Self::lobby(s) }).await?;
        self.alone(&admin, s).await?;
        for a in ACCESS.iter().rev() {
            for role in [login(o, a, 1), login(o, a, 2), group(o, a)] {
                let comment = admin.role_comment(&role).await?;
                if !comment.is_some_and(|c| marked(&c, &s.installation, &o.id).is_some()) {
                    continue;
                }
                let sql = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = %L";
                admin.run("ALTER ROLE %I NOLOGIN", &[&role]).await?;
                admin.run(sql, &[&role]).await?;
                if outside {
                    // Tables stay: they go to the administrator. Then only rights are left to drop.
                    admin.run("REASSIGN OWNED BY %I TO CURRENT_USER", &[&role]).await?;
                    admin.run("DROP OWNED BY %I", &[&role]).await?;
                }
                admin.run("DROP ROLE IF EXISTS %I", &[&role]).await?;
            }
        }
        Ok(())
    }

    /// Databases with the mark of this object on its server.
    pub async fn find(&self, p: &Perform) -> Result<Vec<Found>, Fault> {
        let s = &p.subject;
        let work = async {
            if production(&s.object) {
                // No server runs on two empty disks, and nothing can be on them. Without this answer a restore
                // that failed once would never be tried again.
                let state = self.order(s, "state").await?;
                let word = |k: &str| state.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
                match word("phase").as_str() {
                    "running" => {}
                    "empty" => return Ok(vec![]),
                    p => {
                        let text = format!("the copy is {p}: {}", word("text"));
                        return Err(Trouble::Before(Fault::new("ServerNotReady", text)));
                    }
                }
            }
            let admin = self.admin(s, &Self::lobby(s)).await?;
            let sql = "SELECT datname::text, shobj_description(oid, 'pg_database') FROM pg_database";
            let rows = admin.client.query(sql, &[]).await?;
            let ours = rows.iter().filter(|r| {
                let comment: Option<String> = r.get(1);
                comment.is_some_and(|c| marked(&c, &s.installation, &s.object.id).is_some())
            });
            let found = |name: String| Found {
                summary: format!("database {name}"),
                handle: name,
                object: Some(s.object.id.clone()),
                installation: Some(s.installation.clone()),
            };
            Tried::Ok(ours.map(|r| found(r.get(0))).collect())
        };
        match tokio::time::timeout(Duration::from_secs(20), work).await {
            Ok(r) => r.map_err(|t| Fault::new("CannotTell", t.words())),
            Err(_) => Err(Fault::new("CannotTell", "the server does not answer in time")),
        }
    }
}
fn number(p: &Perform) -> Tried<i64> {
    let n = p.call.request.get("generation").and_then(Value::as_int);
    n.ok_or_else(|| Trouble::No(Fault::new("BadCall", "the call names no generation")))
}
fn no_extension(t: Trouble, name: &str) -> Trouble {
    let missing = [SqlState::UNDEFINED_FILE, SqlState::FEATURE_NOT_SUPPORTED];
    match &t {
        Trouble::Failed(e) if e.code().is_some_and(|c| missing.contains(c)) => Trouble::No(
            Fault::new("NoSuchExtension", format!("this server has no extension {name}"))
                .fix("remove it from `extensions`, or use a server that has it"),
        ),
        _ => t,
    }
}
/// Trusts the roots of this machine, or only the one that is given.
pub(crate) fn tls(own: Option<&str>) -> Tried<tokio_postgres_rustls::MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(pem) = own {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let bad = |e: String| Trouble::Before(Fault::new("Tls", e));
        let c = CertificateDer::from_pem_slice(pem.as_bytes()).map_err(|e| bad(e.to_string()))?;
        roots.add(c).map_err(|e| bad(e.to_string()))?;
    } else {
        for c in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(c);
        }
    }
    // The other provider needs a C build with parts under the OpenSSL licence.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Trouble::Before(Fault::new("Tls", e.to_string())))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}
