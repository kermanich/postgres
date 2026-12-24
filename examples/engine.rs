//! Drives the engine for one production database against a copy agent that somebody else starts. For
//! `e2e/backup/agent.sh`: it plays the core, and the script plays the machine.
//!
//! `engine <folder> <name> <spec as JSON> <port of the agent> [<other object>...]`
//!
//! `<folder>/server/{password,agent}` is the secret of the server. It writes there `<name>.StatefulService.env`
//! and `<name>.Job.env` with the settings of the children, `<name>.json` with the object at the end, and for each role a
//! file with what `psql` needs to connect.
use kermanich_conform::{Destroyed, End, Remote, Run, World, object};
use kermanich_engine_postgres::{Postgres, names};
use kermanich_model::{Answer, Condition, Id, Loss, Object, Value};
use kermanich_proto::{
    BoxFuture, Fault,
    engine::{Again, Call, Child, Effect, Perform},
    secrets::{Hidden, Reply, Request, VersionRef},
    wire,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Any = Box<dyn std::error::Error + Send + Sync>;
type Values = Arc<Mutex<BTreeMap<VersionRef, Vec<(String, Hidden)>>>>;
struct Place {
    dir: PathBuf,
    name: String,
    address: String,
    port: u16,
    values: Values,
    made: Mutex<BTreeMap<(String, String), Object>>,
}
/// In one step, because the script waits for these files.
fn write(to: &Path, text: &str) {
    let draft = to.with_extension("draft");
    fs::write(&draft, text).and_then(|()| fs::rename(&draft, to)).expect("the folder can be written");
}
impl Place {
    fn child(&self, parent: &Object, c: &Child) -> Object {
        let mut o = object(&c.kind, &c.name, &c.spec).expect("a child that the core would take");
        o.owner = Some(parent.id.clone());
        let at = Value::text(self.address.clone());
        let addresses = Value::map([("0", at.clone())]);
        o.status = Value::map([("version", Value::Int(1)), ("addresses", addresses), ("address", at)]);
        o.set_condition(Condition {
            name: "Ready".into(),
            answer: Answer::Yes,
            reason: "Ready".into(),
            text: String::new(),
            fix: String::new(),
            since: 0,
        });
        if c.kind == "Secret" {
            let file = |k: &str| Hidden::new(fs::read(self.dir.join("server").join(k)).expect("the secret"));
            let new = || Hidden::new(Id::fresh().as_str().as_bytes().to_vec());
            let values = match c.name.ends_with("-admin") {
                true => vec![("password".into(), file("password")), ("agent".into(), file("agent"))],
                false => vec![("password".into(), new())],
            };
            self.values.lock().unwrap().insert(names::version_of(&o).unwrap(), values);
        }
        o
    }
}
impl World for Place {
    fn snapshot(&self) -> BoxFuture<'_, String> {
        Box::pin(async { String::new() })
    }
    fn count<'a>(&'a self, _: &'a Object) -> BoxFuture<'a, usize> {
        Box::pin(async { 1 })
    }
    fn destroyed(&self) -> BoxFuture<'_, Vec<Destroyed>> {
        Box::pin(async { vec![] })
    }
    fn set_broken(&self, _: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn by_hand<'a>(&'a self, _: &'a Object) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn children<'a>(&'a self, parent: &'a Object, list: &'a [Child]) -> BoxFuture<'a, Vec<Object>> {
        for c in list {
            for x in c.spec.get("pod.containers").and_then(Value::as_map).into_iter().flat_map(|m| m.values())
            {
                let env = x.get("env").and_then(Value::as_map).into_iter().flatten();
                let all: String =
                    env.map(|(k, v)| format!("{k}={}\n", v.as_text().unwrap_or_default())).collect();
                write(&self.dir.join(format!("{}.{}.env", self.name, c.kind)), &all);
            }
        }
        Box::pin(async move {
            let mut made = self.made.lock().unwrap();
            // What was there keeps its values and gets its new spec.
            let one = |c: &Child| {
                let o = made.entry((c.kind.clone(), c.name.clone())).or_insert_with(|| self.child(parent, c));
                o.spec = c.spec.clone();
                o.clone()
            };
            list.iter().map(one).collect()
        })
    }
}

/// The core for one object: its children, and the values of its secrets on a socket.
fn place(dir: &Path, name: &str, address: &str, port: u16) -> Result<Place, Any> {
    let values = Values::default();
    let listener = tokio::net::UnixListener::bind(dir.join(format!("{name}.sock")))?;
    let book = values.clone();
    tokio::spawn(wire::serve(listener, move |_, r: Request, _| {
        let book = book.clone();
        async move {
            let Request::Use { what, .. } = r else { return Err(Fault::new("Forbidden", "only Use")) };
            let v = book.lock().unwrap().get(&what).cloned();
            v.map(Reply::Values).ok_or_else(|| Fault::new("NotFound", "no value"))
        }
    }));
    let (dir, name, address) = (dir.to_owned(), name.to_owned(), address.to_owned());
    Ok(Place { dir, name, address, port, values, made: Mutex::default() })
}
fn production(p: &Place, port: &str) -> Result<Postgres, Any> {
    // The certificate is for this name, and the address comes from the status of the copy.
    let host = format!("{}-pg.conform.conform.internal", p.name);
    let mut engine = Postgres::new(p.dir.join(format!("{}.sock", p.name)), Some((host, 5432)));
    engine.image = Some(names::IMAGE.into());
    engine.agent = Some(format!("127.0.0.1:{port}").parse()?);
    Ok(engine)
}
/// One file for each role, with what `psql` needs.
fn logins(p: &Place, run: &Run) -> Result<(), Any> {
    let c = run.next.as_ref().and_then(|n| n.connection.as_ref()).ok_or("no connection")?;
    for (role, keys) in &c.roles {
        let text = |k: &str| keys.get(k).and_then(Value::as_text).unwrap_or_default();
        let Some(Value::Secret { secret, version, key }) = keys.get("password") else {
            return Err("no password".into());
        };
        let book = p.values.lock().unwrap();
        let of = book.iter().find(|(r, _)| r.secret == *secret && r.version == *version);
        let password = of.and_then(|(_, v)| v.iter().find(|(k, _)| k == key)).ok_or("no value")?.1.reveal();
        let ca = p.dir.join(format!("{}.ca", p.name));
        let tls = match text("ca") {
            "" => "sslmode=disable".into(),
            pem => {
                write(&ca, pem);
                format!("sslmode=verify-full sslrootcert={}", ca.display())
            }
        };
        let all = format!(
            "host={} hostaddr={} port={} dbname={} user={} password={} {tls}",
            text("host"),
            p.address,
            p.port,
            text("database"),
            text("username"),
            String::from_utf8_lossy(password),
        );
        write(&p.dir.join(format!("{}.{role}", p.name)), &all);
    }
    Ok(())
}
fn spec(text: &str) -> Result<Value, Any> {
    Ok(Value::from_json(&serde_json::from_str(text)?))
}
async fn settled(run: &mut Run<'_>) -> Result<(), Any> {
    let end = run.settle().await;
    let steps: Vec<&str> = run.calls.iter().map(|c| c.step.as_str()).collect();
    println!("{}: {end:?} after {}", run.object.name, steps.join(", "));
    if end == End::Settled { Ok(()) } else { Err("it did not settle".into()) }
}

#[tokio::main]
async fn main() -> Result<(), Any> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [word, dir, address, port] = &args[..]
        && word == "move"
    {
        return moving(Path::new(dir), address, port).await;
    }
    if let [word, dir, address, port, program] = &args[..]
        && word == "older"
    {
        return older(Path::new(dir), address, port, program).await;
    }
    let [dir, name, text, port, others @ ..] = &args[..] else { return Err("see the first lines".into()) };
    let place = place(Path::new(dir), name, "127.0.0.1", 5432)?;
    let engine = production(&place, port)?;
    let mut run = Run::new(&engine, &place, object("Postgres", name, &spec(text)?)?);
    for file in others {
        let o: Object = serde_json::from_slice(&fs::read(file)?)?;
        run.used.insert(o.label(), o);
    }
    settled(&mut run).await?;
    write(&place.dir.join(format!("{name}.json")), &serde_json::to_string(&run.object)?);
    logins(&place, &run)
}

/// An engine of an earlier release takes a half copy for its own database: `engine older <folder> <address:port of a
/// server of class dev> <port of the agent> <program of that engine>`. That one finds the agent only at its usual port.
async fn older(dir: &Path, address: &str, port: &str, program: &str) -> Result<(), Any> {
    let (address, its_port) = address.split_once(':').ok_or("the address has no port")?;
    let its_port = its_port.parse()?;
    let (a, b) = (place(dir, "store", address, its_port)?, place(dir, "half", "127.0.0.1", 5432)?);
    let (dev, new) =
        (Postgres::new(dir.join("store.sock"), Some((address.into(), its_port))), production(&b, port)?);
    let access = spec(r#"{"access": [{"to": "Postgres/half", "role": "restore"}]}"#)?;
    let mut store = Run::new(&dev, &a, object("Postgres", "store", &access)?);
    settled(&mut store).await?;
    for (what, values) in a.values.lock().unwrap().iter() {
        let made = a.made.lock().unwrap();
        if made.iter().any(|((_, n), o)| n.contains("-reader-") && o.id == what.secret) {
            write(&dir.join("living.password"), &String::from_utf8_lossy(values[0].1.reveal()));
        }
    }
    let must = |what: &str, good: bool, seen: String| -> Result<(), Any> {
        println!("{} {what}", if good { "good:" } else { "BAD: " });
        if good { Ok(()) } else { Err(format!("{what}: {seen}").into()) }
    };
    let ask = |sql: &str| {
        let login = fs::read_to_string(dir.join("half.app")).unwrap_or_default();
        let out = std::process::Command::new("psql").args(["-XAtq", &login, "-c", sql]).output();
        let out = out.expect("psql runs");
        let all = if out.status.success() { out.stdout } else { out.stderr };
        String::from_utf8_lossy(&all).trim().to_owned()
    };
    let half = spec(r#"{"class": "production", "from": "Postgres/store"}"#)?;
    let mut run = Run::new(&new, &b, object("Postgres", "half", &half)?);
    run.used.insert("Postgres/store".into(), store.object.clone());
    // As far as the first copy, and no further: it is not compared and not finished.
    for _ in 0..300 {
        if run.calls.iter().any(|c| c.step == "copy 1") {
            break;
        }
        run.step().await.map_err(|e| format!("before the copy: {e:?}"))?;
    }
    let done = |r: &Run| r.calls.iter().map(|c| c.step.clone()).collect::<Vec<_>>().join(", ");
    must("the new engine begins a copy", run.calls.iter().any(|c| c.step == "copy 1"), done(&run))?;

    std::os::unix::fs::symlink(dir.join("half.sock"), dir.join("courier.sock"))?;
    let mut old = tokio::process::Command::new(program)
        .env("KERMANICH_RUN", dir)
        .env("KERMANICH_POSTGRES_DIAL", "half-pg.conform.conform.internal:5432")
        .env("KERMANICH_POSTGRES_TEST_IMAGE", names::IMAGE)
        .kill_on_drop(true)
        .spawn()?;
    let socket = dir.join("engines/postgres.sock");
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(&socket).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let remote = Remote(socket);
    let mut before = Run::new(&remote, &b, run.object.clone());
    (before.handle, before.children) = (run.handle.clone(), run.children.clone());
    before.used = run.used.clone();
    let end = before.settle().await;
    must("the older engine takes the half copy for its own", end == End::Settled, format!("{end:?}"))?;
    println!("  it did {}", done(&before));
    logins(&b, &before)?;
    old.kill().await?;
    // The authority of that engine allows no certificate in between, and the copies of today send one. OpenSSL refuses
    // that, rustls does not. A program with rustls gets in, so these logins do not check the certificate.
    for role in ["app", "owner"] {
        let file = dir.join(format!("half.{role}"));
        let login = fs::read_to_string(&file)?;
        let (all, _) = login.split_once(" sslmode=verify-full").ok_or("a login without its authority")?;
        write(&file, &format!("{all} sslmode=require"));
    }
    let wrote = ask("CREATE TEMP TABLE x (n int); SELECT 'in'");
    must("a program has a login", wrote == "in", wrote.clone())?;
    // The owner makes a table there, as a program that begins.
    let owner = fs::read_to_string(dir.join("half.owner"))?;
    let made = std::process::Command::new("psql")
        .args(["-XAtq", &owner, "-c", "CREATE TABLE only_here AS SELECT 4711 AS n"])
        .output()?;
    must("and writes", made.status.success(), String::from_utf8_lossy(&made.stderr).into())?;

    let mut after = Run::new(&new, &b, before.object.clone());
    (after.handle, after.children) = (before.handle.clone(), before.children.clone());
    after.used = run.used.clone();
    let end = after.settle().await;
    must(
        "the new engine asks",
        end == End::Asked("HalfCopy".into()),
        format!("{end:?} after {}", done(&after)),
    )?;
    must("and has called nothing that drops", !done(&after).contains("renew"), done(&after))?;
    // What it did until now, straight to the server.
    let call = Call {
        step: "renew 9".into(),
        effect: Effect::Change,
        again: Again::Harmless,
        target: after.handle.clone(),
        loss: Loss::Nothing,
        longest_seconds: 60,
        request: spec(r#"{"number": 9}"#)?,
    };
    let p = Perform { subject: after.subject(), call, token: "t".into(), fresh_name: "f".into(), attempt: 1 };
    let r = format!("{:?}", new.perform(&p).await);
    must(
        "the server refuses to drop it without a signature",
        r.contains("programs have had logins"),
        r.clone(),
    )?;
    let row = ask("SELECT n FROM only_here");
    must("the row of the program is there", row == "4711", row.clone())?;
    after.answers.insert("HalfCopy".into(), "keep".into());
    settled(&mut after).await?;
    let row = ask("SELECT n FROM only_here");
    must("and after `keep`, with the same login", row == "4711", row.clone())
}

/// The way from `dev` to `production`, with both databases at once: `engine move <folder> <address:port of a server of
/// class dev> <port of the agent>`. The script starts the agent of `moved` when its settings are there.
async fn moving(dir: &Path, address: &str, port: &str) -> Result<(), Any> {
    let (address, its_port) = address.split_once(':').ok_or("the address has no port")?;
    let its_port = its_port.parse()?;
    let (a, b) = (place(dir, "shop", address, its_port)?, place(dir, "moved", "127.0.0.1", 5432)?);
    let (dev, new) =
        (Postgres::new(dir.join("shop.sock"), Some((address.into(), its_port))), production(&b, port)?);
    let access = r#""access": [{"to": "Postgres/moved", "role": "restore"}]"#;
    let mut old = Run::new(&dev, &a, object("Postgres", "shop", &spec(&format!("{{{access}}}"))?)?);
    settled(&mut old).await?;
    logins(&a, &old)?;
    for (what, values) in a.values.lock().unwrap().iter() {
        // The secret that the agent gets.
        let made = a.made.lock().unwrap();
        if made.iter().any(|((_, n), o)| n.contains("-reader-") && o.id == what.secret) {
            write(&dir.join("living.password"), &String::from_utf8_lossy(values[0].1.reveal()));
        }
    }
    let ask = |name: &str, role: &str, sql: &str| {
        let login = fs::read_to_string(dir.join(format!("{name}.{role}"))).unwrap_or_default();
        let out = std::process::Command::new("psql")
            .args(["-XAtq", "-v", "ON_ERROR_STOP=1", &login, "-c", sql])
            .output();
        let out = out.expect("psql runs");
        let all = String::from_utf8_lossy(if out.status.success() { &out.stdout } else { &out.stderr });
        if out.status.success() { Ok(all.trim().to_owned()) } else { Err(all.trim().to_owned()) }
    };
    let must = |what: &str, good: bool, seen: String| -> Result<(), Any> {
        println!("{} {what}", if good { "good:" } else { "BAD: " });
        if good { Ok(()) } else { Err(format!("{what}: {seen}").into()) }
    };
    ask(
        "shop",
        "owner",
        "CREATE SCHEMA more; CREATE TABLE more.x (a text, b jsonb, c bytea, d float8, e timestamptz);
         INSERT INTO more.x SELECT n, jsonb_build_object('n', n), decode(md5(n::text), 'hex'), sqrt(n), now()
         FROM generate_series(1, 5000) n;
         CREATE TABLE t (id serial PRIMARY KEY, x int CHECK (x > 0)); CREATE INDEX ON t (x); INSERT INTO t (x) VALUES (1);
         CREATE VIEW v AS SELECT count(*) FROM t; CREATE TABLE empty (x int)",
    )?;
    let mut run = Run::new(
        &new,
        &b,
        object("Postgres", "moved", &spec(r#"{"class": "production", "from": "Postgres/shop"}"#)?)?,
    );
    let word =
        |r: &Run| r.object.status.get("copy.word").and_then(Value::as_text).unwrap_or("none").to_owned();
    let is_closed = |r: &Run| r.object.status.get("closed").and_then(Value::as_bool) == Some(true);
    let mut writes = 1;
    // Both engines take turns, and each sees the other as the core would show it.
    let mut end = None;
    for turn in 0..300 {
        run.used.insert("Postgres/shop".into(), old.object.clone());
        end = run.step().await.err();
        if word(&run) == "rehearsed" || end.is_some() {
            break;
        }
        if ask("shop", "app", "INSERT INTO t (x) VALUES (2)").is_ok() {
            writes += 1;
        }
        println!("turn {turn}: {}", word(&run));
    }
    must(
        "a rehearsal while a program writes",
        word(&run) == "rehearsed",
        format!("{end:?} {:?}", run.object.status),
    )?;
    must(
        "the old one takes writes all the time",
        ask("shop", "app", "INSERT INTO t (x) VALUES (3)").is_ok(),
        String::new(),
    )?;
    writes += 1;

    // The real run must fail once: large objects cannot be copied.
    ask("shop", "owner", "SELECT lo_create(4711)")?;
    old.change(spec(&format!("{{{access}, \"movedTo\": \"Postgres/moved\"}}"))?);
    old.object.spec = object("Postgres", "shop", &old.object.spec)?.spec;
    let (mut refused, mut opened, mut again) = (String::new(), false, false);
    let mut done = false;
    for _ in 0..300 {
        old.used.insert("Postgres/moved".into(), run.object.clone());
        let _ = old.step().await;
        if is_closed(&old) && refused.is_empty() {
            refused =
                ask("shop", "app", "INSERT INTO t (x) VALUES (4)").err().unwrap_or("it was taken".into());
        }
        if word(&run) == "failed" && !is_closed(&old) && !again {
            opened = ask("shop", "app", "INSERT INTO t (x) VALUES (5)").is_ok();
            writes += 1;
            ask("shop", "owner", "SELECT lo_unlink(4711)")?;
            run.answers.insert("CopyFailed".into(), "again".into());
            again = true;
        }
        run.used.insert("Postgres/shop".into(), old.object.clone());
        if run.step().await == Err(End::Settled) {
            done = true;
            break;
        }
    }
    must("a program gets a clear refusal", refused.contains("moved to Postgres/moved"), refused.clone())?;
    must("after a failed copy the old one is open again", opened, word(&run))?;
    must("the second one succeeds", done && word(&run) == "done", format!("{:?}", run.object.status))?;
    logins(&b, &run)?;
    let rows =
        ask("moved", "app", "SELECT (SELECT count(*) FROM t) || ' ' || (SELECT count(*) FROM more.x)")?;
    must("every row is there", rows == format!("{writes} 5000"), format!("{rows}, not {writes}"))?;
    must(
        "a program writes to the new one",
        ask("moved", "app", "INSERT INTO t (x) VALUES (6)").is_ok(),
        String::new(),
    )?;
    must(
        "the owner changes a table",
        ask("moved", "owner", "ALTER TABLE more.x ADD f int").is_ok(),
        String::new(),
    )?;
    let still = ask("shop", "app", "SELECT 1").err().unwrap_or("it was let in".into());
    must("the old one stays closed", still.contains("moved to"), still.clone())?;

    // Given up: one line less, and the old one is open again.
    old.object.spec = object("Postgres", "shop", &spec(&format!("{{{access}}}"))?)?.spec;
    for _ in 0..10 {
        if old.step().await == Err(End::Settled) {
            break;
        }
    }
    let back = ask("shop", "app", "INSERT INTO t (x) VALUES (7)");
    must("without `movedTo` the old one takes writes again", back.is_ok(), format!("{back:?}"))
}
