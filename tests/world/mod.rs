//! A real PostgreSQL in Docker, a fake courier and a tiny fake core.
#![allow(dead_code)]
use kermanich_conform::{Destroyed, World, object};
use kermanich_engine_postgres::{Postgres, names};
use kermanich_model::{Answer, Condition, Id, Object, Value};
use kermanich_proto::{
    BoxFuture, Fault,
    engine::Child,
    secrets::{Hidden, Reply, Request, VersionRef},
    wire,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio_postgres::{Client, NoTls};

pub fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("docker runs");
    let (a, b) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "docker {args:?}: {b}");
    // The server logs to standard error.
    if args[0] == "logs" { format!("{a}{b}") } else { a.trim().to_owned() }
}

#[derive(Default)]
pub struct Book {
    /// Children by namespace, kind and name, with the parents that named them.
    children: BTreeMap<(Id, String, String), (Object, BTreeSet<Id>)>,
    values: BTreeMap<VersionRef, Vec<(String, Hidden)>>,
    /// Which object may use which secret.
    uses: BTreeSet<(Id, VersionRef)>,
    /// In a test environment: which value a secret of this namespace and name gives.
    held: BTreeMap<(Id, String), VersionRef>,
    /// Every password that was ever given out.
    pub given: Vec<String>,
}
pub struct Backend {
    pub container: String,
    pub port: u16,
    pub dir: PathBuf,
    admin: String,
    /// Compare each call with the server's log. Reading it takes a while.
    pub strict: bool,
    pub book: Arc<Mutex<Book>>,
}
impl Drop for Backend {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", "-v", &self.container]).output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub async fn start(extra: &[&str]) -> Backend {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let n = NUMBER.fetch_add(1, Ordering::Relaxed);
    let container = format!("kerm-pg-{}-{n}", std::process::id());
    let admin = format!("adminmarker{}", Id::fresh());
    let password = format!("POSTGRES_PASSWORD={admin}");
    let mut args = vec!["run", "-d", "--name", &container, "-p", "127.0.0.1::5432", "-e", &password];
    args.extend(["--user", "999:999"]);
    args.extend(extra);
    args.push(names::IMAGE);
    // The same settings as in our own `Service`, plus the full log.
    args.extend(["-c", "shared_buffers=32MB", "-c", "max_connections=100", "-c", "log_statement=all"]);
    docker(&args);
    // Set TMPDIR to a short path: a socket path has at most 104 characters.
    let dir = std::env::temp_dir().join(&container);
    std::fs::create_dir_all(&dir).unwrap();
    let port = docker(&["port", &container, "5432/tcp"]).rsplit_once(':').unwrap().1.parse().unwrap();
    let b = Backend { container, port, dir, admin, strict: false, book: Arc::default() };
    let book = b.book.clone();
    let listener = tokio::net::UnixListener::bind(b.dir.join("courier.sock")).unwrap();
    tokio::spawn(wire::serve(listener, move |_, r: Request, _| {
        let book = book.clone();
        async move {
            let Request::Use { what, for_object } = r else {
                return Err(Fault::new("Forbidden", "only Use"));
            };
            let book = book.lock().unwrap();
            if !book.uses.contains(&(for_object, what.clone())) {
                return Err(Fault::new("Forbidden", "this object may not use this secret"));
            }
            book.values
                .get(&what)
                .cloned()
                .map(Reply::Values)
                .ok_or_else(|| Fault::new("NotFound", "no value"))
        }
    }));
    for _ in 0..300 {
        if b.connect("postgres", &b.admin, "postgres").await.is_ok() {
            return b;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("PostgreSQL did not start: {}", docker(&["logs", &b.container]));
}

impl Backend {
    pub fn engine(&self) -> Postgres {
        Postgres::new(self.dir.join("courier.sock"), Some(("127.0.0.1".into(), self.port)))
    }
    pub async fn connect(
        &self,
        user: &str,
        password: &str,
        db: &str,
    ) -> Result<Client, tokio_postgres::Error> {
        let mut c = tokio_postgres::Config::new();
        c.host("127.0.0.1").port(self.port).user(user).password(password).dbname(db);
        let (client, link) = c.connect_timeout(Duration::from_secs(3)).connect(NoTls).await?;
        tokio::spawn(link);
        Ok(client)
    }
    pub async fn admin(&self, db: &str) -> Client {
        self.connect("postgres", &self.admin, db).await.unwrap()
    }
    pub async fn texts(&self, db: &str, sql: &str) -> Vec<String> {
        self.admin(db).await.query(sql, &[]).await.unwrap().iter().map(|r| r.get(0)).collect()
    }
    /// The value behind a reference in a connection.
    pub fn reveal(&self, v: &Value) -> String {
        let Value::Secret { secret, version, key } = v else { panic!("not a reference: {v:?}") };
        let book = self.book.lock().unwrap();
        // As the core does it: the object says which value it gives. One that is gone had its own.
        let of = book.children.values().map(|(o, _)| o).find(|o| o.id == *secret);
        let own = || book.values.keys().find(|r| r.secret == *secret && r.version == *version).cloned();
        let values = &book.values[&of.and_then(names::version_of).or_else(own).unwrap()];
        let hidden = &values.iter().find(|(k, _)| k == key).unwrap().1;
        String::from_utf8(hidden.reveal().to_vec()).unwrap()
    }
    /// A `Secret` that a person filled in, for class `external`.
    pub fn admin_secret(&self, user: &Object) -> Object {
        let import = Value::map([("keys", Value::List(vec!["username".into(), "password".into()]))]);
        let spec = Value::map([("source", Value::map([("import", import)]))]);
        let o = ready(object("Secret", "admin", &spec).unwrap());
        let what = names::version_of(&o).unwrap();
        let hidden = |s: &str| Hidden::new(s.as_bytes().to_vec());
        let mut book = self.book.lock().unwrap();
        book.uses.insert((user.id.clone(), what.clone()));
        let values = vec![("username".into(), hidden("postgres")), ("password".into(), hidden(&self.admin))];
        book.values.insert(what, values);
        o
    }
    /// The secrets that `to` will have give the values of those in `from`, as in an environment made from a capture.
    pub fn capture(&self, from: &Id, to: &Id) {
        let mut book = self.book.lock().unwrap();
        let of = book.children.iter().filter(|(k, _)| k.0 == *from && k.1 == "Secret");
        let all: Vec<_> =
            of.map(|(k, (o, _))| ((to.clone(), k.2.clone()), names::version_of(o).unwrap())).collect();
        book.held.extend(all);
    }
    pub fn logs(&self) -> String {
        docker(&["logs", &self.container])
    }
    pub fn all_passwords(&self) -> Vec<String> {
        let mut all = self.book.lock().unwrap().given.clone();
        all.push(self.admin.clone());
        all
    }
    pub fn shared_children(&self) -> usize {
        self.book.lock().unwrap().children.values().filter(|(o, _)| o.owner.is_none()).count()
    }
}
fn ready(mut o: Object) -> Object {
    o.status = Value::map([("version", Value::Int(1))]);
    o.set_condition(Condition {
        name: "Ready".into(),
        answer: Answer::Yes,
        reason: "Ready".into(),
        text: String::new(),
        fix: String::new(),
        since: 0,
    });
    o
}

impl World for Backend {
    fn snapshot(&self) -> BoxFuture<'_, String> {
        Box::pin(async {
            let sql = "SELECT concat(oid, datname, xmin, shobj_description(oid, 'pg_database')) FROM pg_database
                       UNION ALL SELECT concat(oid, rolname, xmin, rolpassword, shobj_description(oid, 'pg_authid'))
                       FROM pg_authid ORDER BY 1";
            self.texts("postgres", sql).await.join("\n")
        })
    }
    fn count<'a>(&'a self, o: &'a Object) -> BoxFuture<'a, usize> {
        Box::pin(async {
            let sql = "SELECT concat(datname, ' ', shobj_description(oid, 'pg_database')) FROM pg_database";
            let dbs = self.texts("postgres", sql).await;
            dbs.iter().filter(|d| d.contains(o.id.as_str())).count()
        })
    }
    fn destroyed(&self) -> BoxFuture<'_, Vec<Destroyed>> {
        Box::pin(async {
            if !self.strict {
                return vec![];
            }
            // The log comes with a delay. Without this a statement of one call would count for the next one.
            let mark = format!("mark-{}", Id::fresh());
            let mut logs = String::new();
            if let Ok(c) = self.connect("postgres", &self.admin, "postgres").await {
                c.batch_execute(&format!("DO $$ BEGIN RAISE LOG '{mark}'; END $$")).await.unwrap();
                for _ in 0..100 {
                    logs = self.logs();
                    if logs.contains(&format!("LOG:  {mark}")) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            } else {
                logs = self.logs();
            }
            let all = logs.lines().filter_map(|l| l.split_once("statement: DROP ").map(|x| x.1.to_owned()));
            all.map(|what| Destroyed { data: what.starts_with("DATABASE"), what }).collect()
        })
    }
    fn set_broken(&self, broken: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move { drop(docker(&[if broken { "pause" } else { "unpause" }, &self.container])) })
    }
    fn by_hand<'a>(&'a self, _: &'a Object) -> BoxFuture<'a, Option<String>> {
        // A database by hand never has our roles and passwords. Adoption has its own test.
        Box::pin(async { None })
    }
    fn children<'a>(&'a self, parent: &'a Object, list: &'a [Child]) -> BoxFuture<'a, Vec<Object>> {
        Box::pin(async move {
            let mut book = self.book.lock().unwrap();
            let book = &mut *book;
            let key = |c: &Child| (parent.namespace.clone(), c.kind.clone(), c.name.clone());
            let wanted: Vec<_> = list.iter().map(key).collect();
            for (k, (_, parents)) in book.children.iter_mut() {
                if !wanted.contains(k) {
                    parents.remove(&parent.id);
                }
            }
            book.children.retain(|_, (_, parents)| !parents.is_empty());
            let mut out = vec![];
            for c in list {
                let (o, parents) = book.children.entry(key(c)).or_insert_with(|| {
                    let mut o = ready(object(&c.kind, &c.name, &c.spec).unwrap());
                    let held = book.held.get(&(parent.namespace.clone(), c.name.clone()));
                    if let Some(v) = held.filter(|_| c.kind == "Secret") {
                        v.hold(&mut o);
                    }
                    o.owner = (!c.shared).then(|| parent.id.clone());
                    (o, BTreeSet::new())
                });
                assert!(c.shared || o.owner.as_ref() == Some(&parent.id), "{} has another owner", c.name);
                parents.insert(parent.id.clone());
                if c.kind == "Secret" {
                    let what = names::version_of(o).unwrap();
                    book.uses.insert((parent.id.clone(), what.clone()));
                    book.values.entry(what).or_insert_with(|| {
                        let v =
                            if c.shared { self.admin.clone() } else { format!("pwmarker{}", Id::fresh()) };
                        book.given.push(v.clone());
                        vec![("password".into(), Hidden::new(v.into_bytes()))]
                    });
                }
                out.push(o.clone());
            }
            out
        })
    }
    fn settle(&self) -> Option<Duration> {
        // One server has no delay, and a killed engine's statement holds our lock.
        Some(Duration::ZERO)
    }
}
