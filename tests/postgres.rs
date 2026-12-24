mod world;
use kermanich_conform::{Case, End, Remote, Run, check, object};
use kermanich_engine_postgres::{Postgres, names};
use kermanich_model::{Loss, Object, PlanLine, Value};
use kermanich_proto::{BoxFuture, Fault, engine::*};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use world::{Backend, start};

fn nothing() -> Value {
    Value::map::<&str>([])
}
fn with(extensions: &[&str]) -> Value {
    Value::map([("extensions", Value::List(extensions.iter().map(|e| Value::text(*e)).collect()))])
}
fn new(name: &str) -> Object {
    object("Postgres", name, &nothing()).unwrap()
}
/// Logs in with what the connection of a role says.
async fn login(
    b: &Backend,
    c: &Connection,
    role: &str,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let r = &c.roles[role];
    let text = |k: &str| r[k].as_text().unwrap().to_owned();
    b.connect(&text("username"), &b.reveal(&r["password"]), &text("database")).await
}
fn connection(run: &Run) -> Connection {
    run.next.as_ref().and_then(|n| n.connection.clone()).expect("a connection")
}
async fn works(b: &Backend, run: &Run<'_>) {
    for role in names::ACCESS {
        let c = login(b, &connection(run), role).await.unwrap();
        c.query_one("SELECT 1", &[]).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn conforms_in_process() {
    let mut b = start(&[]).await;
    b.strict = true;
    let case =
        Case { name: "c".into(), kind: "Postgres".into(), spec: nothing(), change: Some(with(&["pg_trgm"])) };
    assert_eq!(check(&b.engine(), &b, &case).await.unwrap(), []);
    no_password_in(&b, &b.logs());
}
fn no_password_in(b: &Backend, text: &str) {
    assert!(text.contains("SCRAM-SHA-256$"), "the log shows the statements");
    let all = b.all_passwords();
    assert!(all.len() > 3);
    for p in all {
        assert!(!text.contains(&p), "a password is in the log");
    }
}

/// The files that `kermanich init --starter database` writes give it exactly this.
#[tokio::test(flavor = "multi_thread")]
async fn hello_counts_its_visits_in_a_database() {
    use kermanich_engine_postgres::hello::{Database, Hello, serve};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let b = start(&[]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, new("shop-db"));
    assert_eq!(run.settle().await, End::Settled);
    let c = connection(&run);
    // It makes a table, and only the owner may do that.
    let role = &c.roles["owner"];
    let text = |k: &str| role[k].as_text().unwrap().to_owned();
    let uri =
        format!("postgres://{}@127.0.0.1:{}/{}?sslmode=disable", text("username"), b.port, text("database"));
    let password = b.reveal(&role["password"]);
    let mut all = vec![];
    for copy in ["one", "two"] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        all.push(l.local_addr().unwrap());
        let h = Hello {
            text: "Hello".into(),
            name: "shop".into(),
            copy: copy.into(),
            version: "0.2.0".into(),
            database: Some(Database::new(&uri, Some(&password), None).unwrap()),
            data: None,
        };
        tokio::spawn(serve(l, Arc::new(h), std::future::pending()));
    }
    for (copy, want) in [
        (0, "visit 1 of this copy, 1 of"),
        (0, "visit 2 of this copy, 2 of"),
        (1, "visit 1 of this copy, 3 of"),
    ] {
        let mut s = tokio::net::TcpStream::connect(all[copy]).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut a = String::new();
        s.read_to_string(&mut a).await.unwrap();
        assert!(a.starts_with("HTTP/1.1 200") && a.contains(want) && !a.contains(&password), "{a}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rights_of_the_roles() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, new("shop-db"));
    assert_eq!(run.settle().await, End::Settled);
    let c = connection(&run);
    assert_eq!(c.default_role, "app");
    assert_eq!(c.roles["app"]["host"], Value::text("pg18.conform.conform.internal"));
    let owner = login(&b, &c, "owner").await.unwrap();
    owner
        .batch_execute("CREATE TABLE t (id serial, x text); CREATE SCHEMA s; CREATE TABLE s.t (x int)")
        .await
        .unwrap();
    let app = login(&b, &c, "app").await.unwrap();
    app.batch_execute("INSERT INTO t (x) VALUES ('a'); INSERT INTO s.t VALUES (1)").await.unwrap();
    assert!(app.batch_execute("CREATE TABLE no (x int)").await.is_err());
    assert!(app.batch_execute("DROP TABLE t").await.is_err());
    let reader = login(&b, &c, "reader").await.unwrap();
    assert_eq!(reader.query("SELECT x FROM t", &[]).await.unwrap().len(), 1);
    assert!(reader.batch_execute("DELETE FROM t").await.is_err());

    // Another database on the same server is closed to them.
    let mut other = Run::new(&engine, &b, new("other"));
    assert_eq!(other.settle().await, End::Settled);
    let r = &c.roles["owner"];
    let user = r["username"].as_text().unwrap();
    assert!(b.connect(user, &b.reveal(&r["password"]), "other").await.is_err());

    drop((owner, app, reader));
    // After a rotation the other owner login can still change the old tables.
    rotate(&mut run).await;
    let now = connection(&run);
    assert_ne!(now.roles["owner"]["username"], c.roles["owner"]["username"]);
    login(&b, &now, "owner").await.unwrap().batch_execute("ALTER TABLE t ADD y int").await.unwrap();
    assert!(login(&b, &c, "app").await.is_err(), "the old login is locked");
    for text in [format!("{:?}", run.next), format!("{:?}", run.reading), format!("{:?}", run.calls)] {
        assert!(b.all_passwords().iter().all(|p| !text.contains(p)));
    }
}

/// Rotates with nobody holding an old password.
async fn rotate(run: &mut Run<'_>) {
    run.operation = Some("rotate".into());
    let free = Free(run.engine);
    let mut r = Run::new(&free, run.world, run.object.clone());
    (r.handle, r.children, r.done) = (run.handle.clone(), run.children.clone(), run.done.clone());
    r.operation = run.operation.take();
    let end = r.settle().await;
    (run.object, run.children, run.done) = (r.object.clone(), r.children.clone(), r.done.clone());
    (run.next, run.reading) = (r.next.clone(), r.reading.clone());
    run.calls.extend(r.calls.clone());
    assert_eq!(end, End::Settled);
}
/// Says that no copy holds any secret, as a core does after the rollout.
struct Free<'a>(&'a dyn Engine);
fn holders(s: &Subject, n: impl Fn(&Object) -> i64) -> Subject {
    let mut s = s.clone();
    for c in s.children.iter_mut().filter(|c| c.kind == "Secret") {
        let mut m = c.status.as_map().cloned().unwrap();
        m.insert("holders".into(), Value::Int(n(c)));
        c.status = Value::Map(m);
    }
    s
}
macro_rules! pass_on {
    ($($field:tt)+) => {
        fn describe(&self) -> Manifest {
            self.$($field)+.describe()
        }
        fn check(&self, o: &Object) -> Vec<Fault> {
            self.$($field)+.check(o)
        }
        fn read<'a>(&'a self, s: &'a Subject) -> BoxFuture<'a, Reading> {
            Engine::read(self.$($field)+, s)
        }
        fn plan<'a>(&'a self, i: &'a PlanInput) -> BoxFuture<'a, Result<Vec<PlanLine>, Fault>> {
            self.$($field)+.plan(i)
        }
        fn perform<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Outcome> {
            Engine::perform(self.$($field)+, p)
        }
        fn find<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
            Engine::find(self.$($field)+, p)
        }
        fn list<'a>(&'a self, i: &'a str) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
            self.$($field)+.list(i)
        }
    };
}
impl Engine for Free<'_> {
    pass_on!(0);
    fn next(&self, s: &Subject) -> Next {
        self.0.next(&holders(s, |_| 0))
    }
}

/// Dies in front of every single statement of a create, a rotation and a delete.
#[tokio::test(flavor = "multi_thread")]
async fn killed_at_every_statement() {
    let b = start(&[]).await;
    let engine = b.engine();
    let dead = |e: &Postgres| e.die_at.swap(-1, Ordering::Relaxed) < 0;
    let mut kills = [0; 3];
    for n in 0.. {
        let mut run = Run::new(&engine, &b, new(&format!("k{n}")));
        let mut died = [false; 3];
        for (i, died) in died.iter_mut().enumerate() {
            engine.die_at.store(n, Ordering::Relaxed);
            let end = match i {
                0 => run.settle().await,
                1 => {
                    rotate(&mut run).await;
                    End::Settled
                }
                _ => {
                    run.retire();
                    run.settle().await
                }
            };
            *died = dead(&engine);
            kills[i] += *died as usize;
            if i < 2 {
                assert_eq!(end, End::Settled, "part {i}, statement {n}");
                assert_eq!(kermanich_conform::World::count(&b, &run.object).await, 1);
                works(&b, &run).await;
            } else {
                assert_eq!(end, End::Gone, "statement {n}");
            }
        }
        let left = "SELECT datname::text FROM pg_database WHERE datname ~ '^k' UNION ALL
                    SELECT rolname::text FROM pg_roles WHERE rolname ~ '^k'";
        assert_eq!(b.texts("postgres", left).await, Vec::<String>::new(), "statement {n}");
        if died == [false; 3] {
            break;
        }
    }
    println!("kills in create, rotate, delete: {kills:?}");
    assert!(kills[0] > 40 && kills[1] > 10 && kills[2] > 20, "{kills:?}");
    no_password_in(&b, &b.logs());
}

/// The real program over its socket, killed with SIGKILL again and again.
#[tokio::test(flavor = "multi_thread")]
async fn the_program_survives_kills() {
    let b = start(&[]).await;
    let socket = b.dir.join("engines/postgres.sock");
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&b.dir).unwrap());
    let (dir, port) = (b.dir.clone(), b.port);
    let log = b.dir.join("engine.log");
    let begin = move || {
        let log = std::fs::File::options().create(true).append(true).open(&log).unwrap();
        tokio::process::Command::new(env!("CARGO_BIN_EXE_kermanich-engine-postgres"))
            .env("KERMANICH_RUN", &dir)
            .env("KERMANICH_POSTGRES_DIAL", format!("127.0.0.1:{port}"))
            .env("KERMANICH_CALLERS", uid.to_string())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let up = |s: std::path::PathBuf| async move {
        while tokio::net::UnixStream::connect(&s).await.is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let mut first = begin();
    up(socket.clone()).await;
    let remote = Patient(Remote(socket.clone()));
    let pid = first.id().unwrap();
    let mut run = Run::new(&remote, &b, new("steady"));
    assert_eq!(run.settle().await, End::Settled);
    let rss = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().unwrap();
    let mib = String::from_utf8_lossy(&rss.stdout).trim().parse::<u64>().unwrap() / 1024;
    println!("memory of the engine: {mib} MiB");
    assert!(mib <= 64);
    first.kill().await.unwrap();

    let (stop, kills) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let killer = tokio::spawn({
        let (stop, kills) = (stop.clone(), kills.clone());
        async move {
            let mut pause = 37;
            loop {
                let mut p = begin();
                up(socket.clone()).await;
                if stop.load(Ordering::Relaxed) {
                    return p;
                }
                pause = (pause * 31 + 7) % 211;
                tokio::time::sleep(Duration::from_millis(50 + 2 * pause)).await;
                p.kill().await.unwrap();
                kills.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    for n in 0..12 {
        let mut run = Run::new(&remote, &b, new(&format!("p{n}")));
        assert_eq!(run.settle().await, End::Settled);
        assert_eq!(kermanich_conform::World::count(&b, &run.object).await, 1);
        rotate(&mut run).await;
        works(&b, &run).await;
        run.retire();
        assert_eq!(run.settle().await, End::Gone);
        assert_eq!(kermanich_conform::World::count(&b, &run.object).await, 0);
    }
    stop.store(true, Ordering::Relaxed);
    let _last = killer.await.unwrap();
    println!("kills of the program: {kills:?}");
    assert!(kills.load(Ordering::Relaxed) > 20);
    works(&b, &run).await;
    let log = std::fs::read_to_string(b.dir.join("engine.log")).unwrap();
    assert!(b.all_passwords().iter().all(|p| !log.contains(p)));
}
/// Asks `next` again while the program is being started, as a core does.
struct Patient(Remote);
impl Engine for Patient {
    fn describe(&self) -> Manifest {
        kermanich_engine_postgres::Postgres::new("".into(), None).describe()
    }
    fn check(&self, o: &Object) -> Vec<Fault> {
        self.0.check(o)
    }
    fn next(&self, s: &Subject) -> Next {
        for _ in 0..500 {
            let q = Request::Next(Box::new(s.clone()));
            let got: Result<Reply, Fault> = std::thread::scope(|t| {
                let work = || {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    rt.block_on(kermanich_proto::wire::call(&self.0.0, &q))
                };
                t.spawn(work).join().unwrap()
            });
            if let Ok(Reply::Next(n)) = got {
                return *n;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the engine never answered");
    }
    fn read<'a>(&'a self, s: &'a Subject) -> BoxFuture<'a, Reading> {
        self.0.read(s)
    }
    fn plan<'a>(&'a self, i: &'a PlanInput) -> BoxFuture<'a, Result<Vec<PlanLine>, Fault>> {
        self.0.plan(i)
    }
    fn perform<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Outcome> {
        self.0.perform(p)
    }
    fn find<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        self.0.find(p)
    }
    fn list<'a>(&'a self, i: &'a str) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        self.0.list(i)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fifty_databases_share_one_server() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut runs: Vec<Run> = (0..50).map(|i| Run::new(&engine, &b, new(&format!("db{i}")))).collect();
    // Ten at once, as the core allows.
    for ten in runs.chunks_mut(10) {
        let ends = all(ten.iter_mut().map(|r| r.settle())).await;
        assert!(ends.iter().all(|e| *e == End::Settled), "{ends:?}");
    }
    assert_eq!(b.shared_children(), 3, "one disk, one server, one administrator");
    let mut last = runs.pop().unwrap();
    runs.iter_mut().for_each(Run::retire);
    for ten in runs.chunks_mut(10) {
        let ends = all(ten.iter_mut().map(|r| r.settle())).await;
        assert!(ends.iter().all(|e| *e == End::Gone), "{ends:?}");
    }
    assert_eq!(b.shared_children(), 3);
    assert_eq!(last.settle().await, End::Settled);
    works(&b, &last).await;
    let sql = "SELECT datname::text FROM pg_database WHERE datname LIKE 'db%'";
    assert_eq!(b.texts("postgres", sql).await, ["db49"]);
    last.retire();
    assert_eq!(last.settle().await, End::Gone);
    assert_eq!(b.shared_children(), 0, "the last one lets the server go");
}
/// Runs futures side by side in this task.
async fn all<T>(work: impl Iterator<Item = impl Future<Output = T>>) -> Vec<T> {
    let mut work: Vec<_> = work.map(|f| (Box::pin(f), None)).collect();
    std::future::poll_fn(|cx| {
        for (f, out) in work.iter_mut().filter(|w| w.1.is_none()) {
            if let std::task::Poll::Ready(t) = f.as_mut().poll(cx) {
                *out = Some(t);
            }
        }
        if work.iter().all(|w| w.1.is_some()) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    })
    .await;
    work.into_iter().map(|w| w.1.unwrap()).collect()
}

/// What a rollout does: programs pick up the published connection one after the other.
struct Rollout<'a> {
    engine: &'a Postgres,
    published: Arc<Mutex<Option<Connection>>>,
    /// How many workers use each user name.
    using: Arc<Mutex<BTreeMap<String, i64>>>,
}
impl Engine for Rollout<'_> {
    pass_on!(engine);
    fn next(&self, s: &Subject) -> Next {
        let using = self.using.lock().unwrap().clone();
        let n = self.engine.next(&holders(s, |c| {
            let generation: i64 = c.name.rsplit_once('-').unwrap().1.parse().unwrap_or(0);
            using.get(&names::login(&s.object, "app", generation)).copied().unwrap_or(0)
        }));
        if n.connection.is_some() {
            *self.published.lock().unwrap() = n.connection.clone();
        }
        n
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rotation_under_load_fails_no_query() {
    let b = Arc::new(start(&[]).await);
    let engine = b.engine();
    let (published, using) = (Arc::default(), Arc::<Mutex<BTreeMap<String, i64>>>::default());
    let rollout = Rollout { engine: &engine, published: Arc::clone(&published), using: using.clone() };
    let mut run = Run::new(&rollout, &*b, new("busy"));
    assert_eq!(run.settle().await, End::Settled);
    login(&b, &connection(&run), "owner")
        .await
        .unwrap()
        .batch_execute("CREATE TABLE t (n int)")
        .await
        .unwrap();

    let (stop, queries) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicI64::new(0)));
    let workers: Vec<_> = (0..8u64)
        .map(|w| {
            let (b, published, using) = (b.clone(), Arc::clone(&published), using.clone());
            let (stop, queries) = (stop.clone(), queries.clone());
            tokio::spawn(async move {
                let mut mine: Option<Connection> = None;
                while !stop.load(Ordering::Relaxed) {
                    let new = published.lock().unwrap().clone().unwrap();
                    if mine.as_ref() != Some(&new) {
                        // This copy is replaced later than its neighbour.
                        if mine.is_some() {
                            tokio::time::sleep(Duration::from_millis(200 * w)).await;
                        }
                        let name = |c: &Connection| c.roles["app"]["username"].as_text().unwrap().to_owned();
                        let mut u = using.lock().unwrap();
                        *u.entry(name(&new)).or_default() += 1;
                        if let Some(old) = &mine {
                            *u.get_mut(&name(old)).unwrap() -= 1;
                        }
                        mine = Some(new);
                    }
                    let c = login(&b, mine.as_ref().unwrap(), "app").await.expect("login");
                    for _ in 0..20 {
                        c.execute("INSERT INTO t VALUES (1)", &[]).await.expect("query");
                        queries.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..3 {
        run.operation = Some("rotate".into());
        assert_eq!(run.settle().await, End::Settled);
    }
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.await.expect("no worker saw an error");
    }
    let n = queries.load(Ordering::Relaxed);
    println!("{n} queries over three rotations, none failed");
    assert!(n > 1000);
    assert_eq!(run.next.unwrap().status.get("passwords"), Some(&Value::Int(4)));
    assert_eq!(b.texts("busy", "SELECT count(*)::text FROM t").await, [n.to_string()]);
    no_password_in(&b, &b.logs());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vanished_database_is_never_recreated_silently() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, new("orders"));
    assert_eq!(run.settle().await, End::Settled);
    let calls = run.calls.len();
    b.admin("postgres").await.batch_execute("DROP DATABASE orders").await.unwrap();
    for _ in 0..3 {
        assert_eq!(run.settle().await, End::Asked("Missing".into()));
    }
    run.answers.insert("Missing".into(), "wait".into());
    assert_eq!(run.settle().await, End::Asked("Missing".into()));
    // A changed spec is no agreement either.
    run.change(object("Postgres", "orders", &with(&["pg_trgm"])).unwrap().spec);
    assert_eq!(run.settle().await, End::Asked("Missing".into()));
    assert_eq!(run.calls.len(), calls);
    run.answers.insert("Missing".into(), "recreate".into());
    assert_eq!(run.settle().await, End::Settled);
    works(&b, &run).await;
    // The agreement was for one loss only.
    b.admin("postgres").await.batch_execute("DROP DATABASE orders").await.unwrap();
    assert_eq!(run.settle().await, End::Asked("Missing".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_server_is_not_an_empty_one() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, new("orders"));
    assert_eq!(run.settle().await, End::Settled);
    let subject = run.subject();
    let cannot = |r: &Reading| matches!(r, Reading::CannotTell { .. });

    world::docker(&["pause", &b.container]);
    assert!(cannot(&Engine::read(&engine, &subject).await));
    world::docker(&["unpause", &b.container]);
    let nobody = Postgres::new(b.dir.join("courier.sock"), Some(("127.0.0.1".into(), 1)));
    let r = Engine::read(&nobody, &subject).await;
    assert!(cannot(&r));
    let mut s = subject.clone();
    s.reading = Some(r);
    let n = nobody.next(&s);
    assert!(matches!(n.step, Step::Wait { .. }));
    assert!(n.connection.is_some(), "programs keep their connection");
    // No courier, and a secret that the courier refuses.
    let mute = Postgres::new(b.dir.join("none.sock"), engine.dial.clone());
    assert!(cannot(&Engine::read(&mute, &subject).await));
    let mut stranger = subject.clone();
    stranger.object.id = kermanich_model::Id::fresh();
    assert!(cannot(&Engine::read(&engine, &stranger).await));
    // Retiring waits as well.
    s.object.state = kermanich_model::State::Retiring;
    assert!(matches!(nobody.next(&s).step, Step::Wait { .. }));
    assert_eq!(run.settle().await, End::Settled);
}

#[tokio::test(flavor = "multi_thread")]
async fn somebody_elses_database_is_asked_about() {
    let b = start(&[]).await;
    let engine = b.engine();
    b.admin("postgres").await.batch_execute("CREATE DATABASE legacy").await.unwrap();
    b.admin("legacy").await.batch_execute("CREATE TABLE t AS SELECT 7 AS x").await.unwrap();
    let mut run = Run::new(&engine, &b, new("legacy"));
    assert_eq!(run.settle().await, End::Asked("NotOurs".into()));
    // Removing the object now touches nothing of theirs.
    let mut leave = Run::new(&engine, &b, run.object.clone());
    (leave.handle, leave.children) = (run.handle.clone(), run.children.clone());
    leave.retire();
    assert_eq!(leave.settle().await, End::Gone);
    assert_eq!(leave.calls, []);

    run.children.clear();
    run.answers.insert("NotOurs".into(), "adopt".into());
    assert_eq!(run.settle().await, End::Settled);
    let reader = login(&b, &connection(&run), "reader").await.unwrap();
    assert_eq!(reader.query_one("SELECT x FROM t", &[]).await.unwrap().get::<_, i32>(0), 7);
    assert!(run.calls.iter().all(|c| c.loss == Loss::Nothing && c.effect != Effect::Delete));

    // A role that is not ours stops the work for good.
    b.admin("postgres").await.batch_execute("CREATE ROLE taken_app").await.unwrap();
    let mut s = Run::new(&engine, &b, new("taken")).subject();
    s.children = run.children.clone();
    s.handle = Some("taken".into());
    let step = Call {
        step: "create-roles".into(),
        effect: Effect::Change,
        again: Again::Harmless,
        target: None,
        loss: Loss::Nothing,
        longest_seconds: 1,
        request: Value::Null,
    };
    kermanich_conform::World::children(&b, &s.object, &names::server_children(&s.object)).await;
    let p = Perform { subject: s, call: step, token: "t".into(), fresh_name: "f".into(), attempt: 1 };
    let Outcome::Refused { fault, permanent: true } = Engine::perform(&engine, &p).await else { panic!() };
    assert_eq!(fault.code, "RoleTaken");
}

/// The disk of a test environment has the database of the object that was captured, with its mark. Here both stand for
/// the same server.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_captured_disk_is_taken_over_without_a_question() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut first = Run::new(&engine, &b, new("orders"));
    assert_eq!(first.settle().await, End::Settled);
    // An environment is a namespace of its own, and everything in it has the same names.
    let elsewhere = || Object { namespace: new("namespace").id, ..new("orders") };
    let owner = login(&b, &connection(&first), "owner").await.unwrap();
    owner.batch_execute("CREATE TABLE t AS SELECT 7 AS x").await.unwrap();
    drop(owner);
    // Of another capture, or of none: a person is asked.
    for from in [None, Some(new("other").id)] {
        let mut stranger = Run::new(&engine, &b, elsewhere());
        stranger.copied_from = from;
        assert_eq!(stranger.settle().await, End::Asked("NotOurs".into()));
    }
    let mut copy = Run::new(&engine, &b, elsewhere());
    copy.copied_from = Some(first.object.id.clone());
    assert_ne!(copy.object.id, first.object.id);
    // Its secrets have no values of their own, and the courier refuses every other one.
    b.capture(&first.object.namespace, &copy.object.namespace);
    let given = b.all_passwords().len();
    assert_eq!(copy.settle().await, End::Settled);
    works(&b, &copy).await;
    assert_eq!(b.all_passwords().len(), given, "no new password");
    let reader = login(&b, &connection(&copy), "reader").await.unwrap();
    assert_eq!(reader.query_one("SELECT x FROM t", &[]).await.unwrap().get::<_, i32>(0), 7);
    assert!(copy.calls.iter().all(|c| c.loss == Loss::Nothing && c.effect != Effect::Delete));
    // From now on everything has its mark, so nobody needs to know the capture any more.
    copy.copied_from = None;
    assert_eq!(copy.settle().await, End::Settled);
    let sql =
        "SELECT count(*) FROM pg_roles r WHERE shobj_description(r.oid, 'pg_authid') LIKE '%' || $1 || '%'";
    let id = first.object.id.to_string();
    let left: i64 = b.admin("postgres").await.query_one(sql, &[&id]).await.unwrap().get(0);
    assert_eq!(left, 0, "roles with the mark of the captured one");
}

#[tokio::test(flavor = "multi_thread")]
async fn extensions_stay_and_unknown_ones_are_refused() {
    let b = start(&[]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, object("Postgres", "x", &with(&["pg_trgm"])).unwrap());
    assert_eq!(run.settle().await, End::Settled);
    let before = run.subject();
    run.change(new("x").spec);
    let after = Some(run.object.clone());
    let input = PlanInput { before: Some(before), after, namespace_path: "/conform".into() };
    let lines = Engine::plan(&engine, &input).await.unwrap();
    assert!(lines.len() == 1 && lines[0].why.starts_with("stays installed"));
    assert_eq!(run.settle().await, End::Settled);
    assert_eq!(
        b.texts("x", "SELECT extname::text FROM pg_extension WHERE extname = 'pg_trgm'").await.len(),
        1
    );

    run.change(object("Postgres", "x", &with(&["no_such"])).unwrap().spec);
    let mut s = run.subject();
    s.reading = Some(Engine::read(&engine, &s).await);
    let Step::Call(call) = engine.next(&s).step else { panic!() };
    let p = Perform { subject: s, call, token: "t".into(), fresh_name: "f".into(), attempt: 1 };
    let Outcome::Refused { fault, permanent: true } = Engine::perform(&engine, &p).await else { panic!() };
    assert_eq!(fault.code, "NoSuchExtension");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_is_named() {
    let b = start(&["--tmpfs", "/var/lib/postgresql:size=110m,mode=1777"]).await;
    let engine = b.engine();
    let mut run = Run::new(&engine, &b, new("a"));
    assert_eq!(run.settle().await, End::Settled);
    let fill = b.admin("a").await;
    fill.batch_execute("CREATE UNLOGGED TABLE f (x text)").await.unwrap();
    let mut size = 200_000;
    while size > 100 {
        let sql = format!("INSERT INTO f SELECT repeat(md5(g::text), 10) FROM generate_series(1, {size}) g");
        if fill.batch_execute(&sql).await.is_err() {
            size /= 2;
        }
    }
    let mut s = Run::new(&engine, &b, new("b")).subject();
    s.children = kermanich_conform::World::children(&b, &s.object, &names::server_children(&s.object)).await;
    s.children.extend(
        kermanich_conform::World::children(&b, &s.object, &{
            let mut l = names::server_children(&s.object);
            l.extend(names::login_children(&s.object, 1));
            l
        })
        .await
        .split_off(3),
    );
    let Step::Call(call) = engine.next(&s).step else { panic!() };
    let p = Perform { subject: s, call, token: "t".into(), fresh_name: "f".into(), attempt: 1 };
    let out = Engine::perform(&engine, &p).await;
    let Outcome::Refused { fault, permanent: false } = out else { panic!("{out:?}") };
    assert_eq!(fault.code, "StorageFull", "{fault:?}");
    // The database that was there is still there.
    assert!(matches!(Engine::read(&engine, &run.subject()).await, Reading::Found { .. }));
}

/// `external`: our roles come and go, the database and its tables stay.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_server() {
    let b = start(&[]).await;
    let engine = b.engine();
    b.admin("postgres").await.batch_execute("CREATE DATABASE theirs").await.unwrap();
    b.admin("theirs").await.batch_execute("CREATE TABLE t AS SELECT 7 AS x").await.unwrap();
    let spec = |tls: &str, create: bool, db: &str| {
        let e = [
            ("host", Value::text("db.example.org")),
            ("database", db.into()),
            ("adminSecret", "Secret/admin".into()),
            ("tls", tls.into()),
            ("create", create.into()),
        ];
        Value::map([("class", Value::text("external")), ("external", Value::map(e))])
    };
    for (n, create, db) in [(1, false, "theirs"), (2, true, "fresh")] {
        let o = object("Postgres", &format!("ext{n}"), &spec("off", create, db)).unwrap();
        assert_eq!(engine.check(&o), []);
        let admin = b.admin_secret(&o);
        let outside = Outside { engine: &engine, admin };
        let mut run = Run::new(&outside, &b, o);
        assert_eq!(run.settle().await, End::Settled, "{:?}", run.reading);
        let c = connection(&run);
        assert_eq!(c.roles["app"]["host"], Value::text("db.example.org"));
        let owner = login(&b, &c, "owner").await.unwrap();
        owner.batch_execute("CREATE TABLE mine (x int)").await.unwrap();
        if db == "theirs" {
            login(&b, &c, "app").await.unwrap().batch_execute("INSERT INTO t VALUES (8)").await.unwrap();
        }
        run.retire();
        assert_eq!(run.settle().await, End::Gone);
        assert_eq!(b.texts(db, "SELECT count(*)::text FROM pg_class WHERE relname = 'mine'").await, ["1"]);
        let sql = format!("SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'ext{n}%'");
        assert_eq!(b.texts("postgres", &sql).await, Vec::<String>::new());
        assert!(run.calls.iter().all(|c| c.loss == Loss::Nothing));
    }
    assert_eq!(b.texts("theirs", "SELECT count(*)::text FROM t").await, ["2"]);
    // A server without TLS is refused when TLS is wanted, and that is not absence.
    let o = object("Postgres", "tls", &spec("verify", false, "theirs")).unwrap();
    let mut s = Run::new(&engine, &b, o.clone()).subject();
    s.used.insert("Secret/admin".into(), b.admin_secret(&o));
    let Reading::CannotTell { why } = Engine::read(&engine, &s).await else { panic!() };
    assert!(why.contains("TLS"), "{why}");
}
/// Adds the used secret, as a core does.
struct Outside<'a> {
    engine: &'a Postgres,
    admin: Object,
}
impl Outside<'_> {
    fn with(&self, s: &Subject) -> Subject {
        let mut s = s.clone();
        s.used.insert("Secret/admin".into(), self.admin.clone());
        s
    }
}
impl Engine for Outside<'_> {
    fn describe(&self) -> Manifest {
        self.engine.describe()
    }
    fn check(&self, o: &Object) -> Vec<Fault> {
        self.engine.check(o)
    }
    fn next(&self, s: &Subject) -> Next {
        self.engine.next(&self.with(s))
    }
    fn read<'a>(&'a self, s: &'a Subject) -> BoxFuture<'a, Reading> {
        Box::pin(async { Engine::read(self.engine, &self.with(s)).await })
    }
    fn plan<'a>(&'a self, i: &'a PlanInput) -> BoxFuture<'a, Result<Vec<PlanLine>, Fault>> {
        Engine::plan(self.engine, i)
    }
    fn perform<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Outcome> {
        let mut p = p.clone();
        p.subject = self.with(&p.subject);
        Box::pin(async move { Engine::perform(self.engine, &p).await })
    }
    fn find<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        Engine::find(self.engine, p)
    }
    fn list<'a>(&'a self, i: &'a str) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        self.engine.list(i)
    }
}
