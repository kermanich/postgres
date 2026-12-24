//! Every name is computed from the object, so a restarted engine finds its own work again.
use kermanich_model::{Id, Object, State, Value, value::Map};
use kermanich_proto::{
    Fault,
    engine::{Child, Subject},
    secrets::VersionRef,
};
use std::net::IpAddr;

/// All that arrived in the backup.
pub const NEWEST: &str = "newest";

/// `postgres:18` (18.7, arm64 and amd64), pulled on 2026-12-19.
pub const IMAGE: &str = "docker.io/library/postgres@sha256:\
    5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579";
pub const ACCESS: [&str; 3] = ["app", "reader", "owner"];

pub fn external(o: &Object) -> bool {
    o.spec.get("class").and_then(Value::as_text) == Some("external")
}
/// A server of its own, with our copy agent.
pub fn production(o: &Object) -> bool {
    o.spec.get("class").and_then(Value::as_text) == Some("production")
}
/// Name of the database on its server.
pub fn database(o: &Object) -> String {
    match o.spec.get("external.database").and_then(Value::as_text) {
        Some(d) if external(o) => d.to_owned(),
        _ => o.name.clone(),
    }
}
/// The role that holds the rights and cannot log in.
pub fn group(o: &Object, access: &str) -> String {
    format!("{}_{access}", o.name)
}
/// One of two logins. Rotations alternate between them.
pub fn login(o: &Object, access: &str, generation: i64) -> String {
    format!("{}_{access}_{}", o.name, if generation % 2 == 1 { 'a' } else { 'b' })
}
/// Child names have at most 50 characters.
fn short(o: &Object) -> String {
    if o.name.len() > 32 { format!("{}-{}", &o.name[..23], o.id.short()) } else { o.name.clone() }
}
/// The child `Secret` with the password of one login in one generation.
pub fn secret(o: &Object, access: &str, generation: i64) -> String {
    format!("{}-{access}-{generation}", short(o))
}
/// The one of our image. A server of another one cannot read the files of this one, so an image with another one is
/// never offered to a database that is there: that needs a way of its own (planned).
pub const MAJOR: &str = "18";
pub fn version(o: &Object) -> &str {
    o.spec.get("version").and_then(Value::as_text).unwrap_or(MAJOR)
}
/// `pg18`: one server per namespace and major version. In production each database has its own: `orders-pg`.
pub fn server(o: &Object) -> String {
    if production(o) { format!("{}-pg", short(o)) } else { format!("pg{}", version(o)) }
}
/// Its kind.
pub fn server_kind(o: &Object) -> &'static str {
    if production(o) { "StatefulService" } else { "Service" }
}
pub fn admin_secret(o: &Object) -> String {
    format!("{}-admin", server(o))
}
/// `pg18.payments.shop.laptop.internal`
pub fn host(s: &Subject) -> String {
    host_of(s, &s.object)
}
/// The same for another one in the same namespace.
pub fn host_of(s: &Subject, o: &Object) -> String {
    let mut parts = vec![server(o)];
    parts.extend(s.namespace_path.split('/').filter(|p| !p.is_empty()).rev().map(str::to_owned));
    format!("{}.{}.internal", parts.join("."), s.installation)
}

fn password(name: String, access: Vec<Value>, shared: bool, keep_for: Option<String>) -> Child {
    let keys = Value::map([("password", Value::map([("password", Value::Int(32))]))]);
    generated(name, keys, access, shared, keep_for)
}
fn generated(name: String, keys: Value, access: Vec<Value>, shared: bool, keep_for: Option<String>) -> Child {
    let mut spec = vec![
        ("source", Value::map([("generate", Value::map([("keys", keys)]))])),
        ("access", Value::List(access)),
        ("onLoss", Value::text("reissue")),
    ];
    spec.extend(keep_for.map(|k| ("keepFor", k.into())));
    let spec = Value::map(spec);
    Child { kind: "Secret".into(), name, spec, shared }
}
/// Disk, server and administrator password, shared by all databases of the namespace.
pub fn server_children(o: &Object) -> Vec<Child> {
    let (name, admin, data) = (server(o), admin_secret(o), format!("{}-data", server(o)));
    let texts = |l: &[&str]| Value::List(l.iter().map(|t| Value::text(*t)).collect());
    let use_of = |to: String, at: &str| Value::map([("ref", Value::text(to)), ("at", Value::text(at))]);
    let container = Value::map([
        ("image", Value::text(IMAGE)),
        ("user", "999:999".into()),
        ("args", texts(&["-c", "shared_buffers=32MB", "-c", "max_connections=100"])),
        (
            "env",
            Value::map([
                ("POSTGRES_PASSWORD_FILE", Value::text("/secrets/admin/password")),
                ("POSTGRES_INITDB_ARGS", "--auth-host=scram-sha-256 --data-checksums".into()),
            ]),
        ),
        ("ports", Value::map([("postgres", Value::Int(5432))])),
        (
            "scratch",
            Value::map([
                ("/tmp", Value::map([("size", Value::text("64Mi"))])),
                ("/var/run/postgresql", Value::map([("size", Value::text("1Mi"))])),
            ]),
        ),
        ("resources", Value::map([("cpu", Value::text("100m")), ("memory", "512Mi".into())])),
        (
            "checks",
            Value::map([(
                "ready",
                // Over TCP: the image's first start answers on its own socket before it is done.
                Value::map([("exec", texts(&["pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]))]),
            )]),
        ),
        // A fast shutdown: ends sessions and writes a checkpoint.
        ("stop", Value::map([("signal", Value::text("SIGINT")), ("grace", "60s".into())])),
    ]);
    let service = Value::map([
        ("copies", Value::Int(1)),
        ("oneVersionOnly", true.into()),
        (
            "ports",
            Value::List(vec![Value::map([
                ("name", Value::text("postgres")),
                ("port", Value::Int(5432)),
                ("to", "postgres".into()),
            ])]),
        ),
        ("pod", Value::map([("containers", Value::map([("postgres", container)]))])),
        (
            "uses",
            Value::List(vec![
                use_of(format!("Volume/{data}"), "/var/lib/postgresql"),
                use_of(format!("Secret/{admin}"), "/secrets/admin"),
            ]),
        ),
    ]);
    let reader = Value::map([("to", Value::text(format!("Service/{name}")))]);
    vec![
        Child {
            kind: "Volume".into(),
            name: data.clone(),
            spec: Value::map([("size", Value::text("10Gi"))]),
            shared: true,
        },
        password(admin, vec![reader], true, Some(format!("Volume/{data}"))),
        Child { kind: "Service".into(), name, spec: service, shared: true },
    ]
}
/// One folder of backups with the key that encrypts them. The key of a folder never changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub number: i64,
    /// When it was begun, in ms of 1970. `None`: with the database.
    pub since: Option<i64>,
    /// The first and the last moment that can be restored from it, in seconds of 1970.
    pub first: Option<i64>,
    pub last: Option<i64>,
}
/// From the oldest that is still needed to the one in use, which is always there. An entry that cannot be read is no
/// folder that does not exist: then there is no list at all.
pub fn folders(state: &Value) -> Result<Vec<Folder>, String> {
    let read = |v: &Value| {
        let int = |k: &str| match v.get(k) {
            None | Some(Value::Null) => Some(None),
            Some(x) => x.as_int().map(Some),
        };
        let (since, first, last) = (int("since")?, int("first")?, int("last")?);
        Some(Folder { number: int("number")??, since, first, last })
    };
    let all = match state.get("backups") {
        None | Some(Value::Null) => &[][..],
        Some(all) => all.as_list().ok_or("the list of the folders of its backups cannot be read")?,
    };
    let bad = |i: usize| format!("entry {} in the list of the folders of its backups cannot be read", i + 1);
    let all = all.iter().enumerate().map(|(i, v)| read(v).ok_or_else(|| bad(i)));
    let all = all.collect::<Result<Vec<Folder>, String>>()?;
    Ok(if all.is_empty() { vec![Folder { number: 1, since: None, first: None, last: None }] } else { all })
}
/// Our image exists for these only. A copy, its disks and the weekly test go to no other machine.
fn runs_on() -> Value {
    Value::List(kermanich_types::pod::POSTGRES_RUNS_ON.iter().map(|p| Value::text(*p)).collect())
}
/// No other database ever has a child of this name. It has at most 50 characters, with a number after it.
fn own_name(o: &Object, what: &str) -> String {
    let name = &o.name[..o.name.len().min(23)];
    format!("{name}-pg-{what}-{}", o.id.short())
}
/// The `Secret` with the key that encrypts the backups in this folder. With a part of the ID: a later database of the
/// same name must not take the key of this one for its own.
pub fn backup_key(o: &Object, folder: i64) -> String {
    let end = if folder > 1 { format!("-{folder}") } else { String::new() };
    own_name(o, "backup") + &end
}
/// It was deleted, and only its backups are left. Its key belongs to nobody any more, so the new one gets a `Secret` that
/// leads to it: the core knows it by this name.
fn past(o: &Object) -> bool {
    o.engine_state.get("past").and_then(Value::as_bool) == Some(true)
}
fn past_key(o: &Object, folder: i64) -> String {
    format!("{}-{folder}", own_name(o, "source"))
}
/// The last part of the folder of these backups.
pub fn backup_folder(o: &Object, folder: i64) -> String {
    if folder > 1 { format!("{}-{folder}", o.id) } else { o.id.to_string() }
}
/// The folder that surely holds the state of `at`, a moment as PostgreSQL reads it or `newest`.
pub fn holder<'a>(all: &'a [Folder], at: &str) -> Option<&'a Folder> {
    let fits = |f: &&Folder| {
        let first = f.first.and_then(|t| u64::try_from(t).ok());
        first.is_some_and(|t| at == NEWEST || crate::agent::backup::moment(t).as_str() <= at)
    };
    all.iter().rev().find(fits)
}
fn holds(all: &[Folder], at: &str) -> i64 {
    holder(all, at).or(all.first()).map_or(1, |f| f.number)
}
/// Where the copy agent listens.
pub const AGENT_PORT: u16 = 8099;
/// `2026-12-22T14:20:00Z` as PostgreSQL reads it.
fn moment(at: &str) -> Option<String> {
    let (day, time) = at.strip_suffix('Z')?.split_once('T')?;
    let digits = |s: &str, sign: char, parts: &[usize]| {
        s.split(sign).map(str::len).eq(parts.iter().copied())
            && s.chars().all(|c| c == sign || c.is_ascii_digit())
    };
    let good = digits(day, '-', &[4, 2, 2]) && digits(time, ':', &[2, 2, 2]);
    good.then(|| format!("{day} {time}+00"))
}
/// The state that the answer `from-backup` or `from-backup@2026-12-22T14:20:00Z` means.
pub fn from_backup(answer: &str) -> Option<String> {
    match answer.strip_prefix("from-backup")? {
        "" => Some(NEWEST.into()),
        at => moment(at.strip_prefix('@')?),
    }
}
/// The other database that this one begins with, and the state of it, as PostgreSQL reads the time. `None`: the
/// living one.
pub fn from(o: &Object) -> Option<Result<(String, Option<String>), String>> {
    let t = o.spec.get("from").and_then(Value::as_text)?;
    let read = || {
        let (label, at) = t.split_once('@').map_or((t, None), |(l, at)| (l, Some(at)));
        label.strip_prefix("Postgres/").filter(|n| !n.is_empty())?;
        let Some(at) = at.filter(|a| *a != NEWEST) else {
            return Some((label.to_owned(), at.map(str::to_owned)));
        };
        Some((label.to_owned(), Some(moment(at)?)))
    };
    Some(
        read().ok_or_else(|| {
            "`from` is not like Postgres/orders@2026-12-22T14:20:00Z or Postgres/orders".into()
        }),
    )
}
/// Whether it begins with a living database.
pub fn copies(o: &Object) -> bool {
    matches!(from(o), Some(Ok((_, None))))
}
/// The one that this one has moved to.
pub fn moved(o: &Object) -> Option<&str> {
    o.spec.get("movedTo").and_then(Value::as_text)
}
/// The servers of those that may begin with the data of this one. Their names are short, or they would be
/// refused.
fn restorers(o: &Object) -> Vec<Value> {
    let all = o.spec.get("access").and_then(Value::as_list).unwrap_or_default().iter();
    all.filter(|a| a.get("role").and_then(Value::as_text) == Some("restore"))
        .filter_map(|a| a.get("to")?.as_text()?.strip_prefix("Postgres/"))
        .map(|name| Value::map([("to", Value::text(format!("StatefulService/{name}-pg")))]))
        .collect()
}
/// The `Job` that restores a backup each week and reads all of it.
pub fn backup_test(o: &Object) -> String {
    format!("{}-test", server(o))
}
fn used(secret: &str, at: String) -> Value {
    Value::map([("ref", Value::text(format!("Secret/{secret}"))), ("at", at.into())])
}
/// Where the backups of this database lie, for the agent: settings that begin with `what`, and two secrets.
/// `None` if there are none.
fn place(o: &Object, what: &str, folder: i64) -> Option<(Map, [Value; 2])> {
    let to = o.spec.get("backup.to").filter(|t| **t != Value::Null)?;
    let word = |k: &str| match to.get(k) {
        Some(Value::Int(n)) => n.to_string(),
        v => v.and_then(Value::as_text).unwrap_or_default().to_owned(),
    };
    let days = o.spec.get("backup.days").and_then(Value::as_int).unwrap_or(14);
    let settings = [
        ("BUCKET", word("bucket")),
        ("ENDPOINT", word("endpoint")),
        ("PORT", word("port")),
        ("REGION", word("region")),
        ("FOLDER", format!("{}/postgres/{}", word("folder").trim_end_matches('/'), backup_folder(o, folder))),
        ("DAYS", days.to_string()),
        ("NAME", o.label()),
    ];
    let settings = settings.map(|(k, v)| (format!("KERMANICH_{what}_{k}"), Value::text(v)));
    let low = what.to_lowercase();
    // What only reads gets a login that can only read.
    let login = word(if what == "SOURCE" { "reader" } else { "login" });
    let login = used(login.trim_start_matches("Secret/"), format!("/secrets/{low}-login"));
    Some((Map::from(settings), [login, used(&backup_key(o, folder), format!("/secrets/{low}"))]))
}
/// One copy with two disks, and the secret that it shares with us. The sizes cannot be chosen yet (planned).
/// `system`: the number of this database, once it is known. `backups`: its folders. `source`: the one whose
/// backup this one begins with, and the state. `living`: the one that it copies, and where that is.
pub fn production_children(
    o: &Object,
    // The one that it runs, and the one of this release.
    [image, newest]: [&str; 2],
    host: &str,
    system: Option<&str>,
    backups: &[Folder],
    source: Option<(&Object, String)>,
    living: Option<(&Object, String)>,
) -> Vec<Child> {
    let (name, admin) = (server(o), admin_secret(o));
    let int = |n: i64| Value::Int(n);
    let mut settings = Map::from([("KERMANICH_NAMES".to_owned(), Value::text(host))]);
    let mut uses = vec![used(&admin, "/secrets/server".into())];
    let backup = place(o, "BACKUP", backups.last().map_or(1, |f| f.number));
    let has_backup = backup.is_some();
    if let Some((more, secrets)) = backup {
        settings.extend(more);
        uses.extend(secrets);
    }
    let own = source.as_ref().is_some_and(|(s, _)| s.id == o.id);
    let folder =
        // `begin_with` has read the list of the other one before.
        |s: &Object, at: &str| {
            holds(&if own { backups.to_vec() } else { folders(&s.engine_state).unwrap_or_default() }, at)
        };
    let gone = source.as_ref().filter(|(s, _)| past(s)).map(|(s, at)| past_key(o, folder(s, at)));
    if let Some((more, [login, key])) = source.and_then(|(s, at)| place(s, "SOURCE", folder(s, &at))) {
        settings.extend(more);
        if own {
            // It comes back from its own backups, and has a login for them already.
            settings.insert("KERMANICH_SOURCE_LOGIN".into(), Value::text("/secrets/backup-login"));
        } else {
            uses.push(login);
        }
        uses.push(gone.as_ref().map_or(key, |name| used(name, "/secrets/source".into())));
    }
    if let Some((old, host)) = living {
        let generation = old.engine_state.get("finished").and_then(Value::as_int).unwrap_or(1);
        for (k, v) in
            [("HOST", host), ("DATABASE", database(old)), ("USER", login(old, "reader", generation))]
        {
            settings.insert(format!("KERMANICH_LIVING_{k}"), Value::text(v));
        }
        uses.push(used(&secret(old, "reader", generation), "/secrets/living".into()));
    }
    let folder =
        |size: &str, memory: bool| Value::map([("size", Value::text(size)), ("memory", memory.into())]);
    let disk = |size: &str, mount: &str| {
        Value::map([("size", Value::text(size)), ("mount", mount.into()), ("filesystem", "ext4".into())])
    };
    let ready = Value::map([("http", Value::text("/ready")), ("port", "agent".into())]);
    let resources = Value::map([("cpu", Value::text("500m")), ("memory", "1Gi".into())]);
    let small = [("/tmp", folder("64Mi", true)), ("/run/kermanich-postgres", folder("1Mi", true))];
    // The agent needs up to 115 s to end the server in order.
    let stop = Value::map([("signal", Value::text("SIGTERM")), ("grace", "120s".into())]);
    let container = Value::map([
        ("image", Value::text(image)),
        ("user", "999:999".into()),
        ("env", Value::Map(settings)),
        ("ports", Value::map([("postgres", int(5432)), ("agent", int(AGENT_PORT.into()))])),
        ("scratch", Value::map(small.clone())),
        ("resources", resources.clone()),
        ("checks", Value::map([("ready", ready)])),
        ("stop", stop),
    ]);
    let port =
        Value::map([("name", Value::text("postgres")), ("port", int(5432)), ("to", "postgres".into())]);
    let set = Value::map([
        ("copies", int(1)),
        ("ports", Value::List(vec![port])),
        (
            "pod",
            Value::map([("containers", Value::map([("postgres", container)])), ("processors", runs_on())]),
        ),
        ("uses", Value::List(uses)),
        ("volumes", Value::map([("data", disk("10Gi", "/data")), ("wal", disk("5Gi", "/wal"))])),
    ]);
    let keys = Value::map([
        ("password", Value::map([("password", int(32))])),
        ("agent", Value::map([("base64", int(32))])),
    ]);
    let reader = Value::map([("to", Value::text(format!("StatefulService/{name}")))]);
    let mut all = vec![
        generated(admin, keys, vec![reader.clone()], false, Some(format!("Volume/{name}-data-0"))),
        Child { kind: "StatefulService".into(), name, spec: set, shared: false },
    ];
    // Never made anew by itself: without the old one the backups cannot be read.
    let key = Value::map([("cipher", Value::map([("base64", int(48))]))]);
    if let Some(name) = gone {
        let spec = Value::map([
            ("source", Value::map([("generate", Value::map([("keys", key.clone())]))])),
            ("access", Value::List(vec![reader.clone()])),
            // Nothing is lost with it: the key itself stays where it is.
            ("onLoss", "reissue".into()),
        ]);
        all.push(Child { kind: "Secret".into(), name, spec, shared: false });
    }
    if has_backup {
        let tester = Value::map([("to", Value::text(format!("Job/{}", backup_test(o))))]);
        let readers: Vec<_> = [reader, tester].into_iter().chain(restorers(o)).collect();
        let spec = |folder: i64| {
            let to =
                |k: &str| o.spec.get(&format!("backup.to.{k}")).and_then(Value::as_text).unwrap_or_default();
            let (server, bucket) = (to("endpoint"), to("bucket"));
            // It goes only after the database, with a question of its own.
            let loses = format!(
                "all backups of Postgres/{} in the bucket {bucket} at {server}, folder {}, and in every place that \
                 `backup.to` named before. Nobody can ever read them without it",
                o.name,
                backup_folder(o, folder)
            );
            Value::map([
                ("source", Value::map([("generate", Value::map([("keys", key.clone())]))])),
                ("access", Value::List(readers.clone())),
                ("onLoss", "ask".into()),
                ("loses", Value::text(loses)),
            ])
        };
        all.extend(backups.iter().map(|f| {
            let name = backup_key(o, f.number);
            Child { kind: "Secret".into(), name, spec: spec(f.number), shared: false }
        }));
    }
    if let (Some(system), Some((mut settings, secrets))) =
        (system, place(o, "SOURCE", holds(backups, NEWEST)))
    {
        settings.insert("KERMANICH_SOURCE_SYSTEM".into(), Value::text(system));
        // Room for the whole database, as large as its disks, and thrown away at the end.
        let large = [("/data", folder("10Gi", false)), ("/wal", folder("5Gi", false))];
        let container = Value::map([
            ("image", Value::text(newest)),
            ("user", "999:999".into()),
            ("args", Value::List(vec!["test".into()])),
            ("env", Value::Map(settings)),
            ("scratch", Value::map(small.into_iter().chain(large))),
            ("resources", resources),
        ]);
        // At night, and not all databases at once.
        let n: u32 = o.id.to_string().bytes().fold(0, |n, b| n.wrapping_mul(31).wrapping_add(b.into()));
        let cron = format!("{} {} * * {}", n % 60, 1 + n / 60 % 5, n / 300 % 7);
        let job = Value::map([
            (
                "pod",
                Value::map([("containers", Value::map([("test", container)])), ("processors", runs_on())]),
            ),
            ("uses", Value::List(secrets.to_vec())),
            ("schedule", Value::map([("cron", Value::text(cron)), ("startWithin", "1d".into())])),
            ("deadline", "12h".into()),
            // A second one, because the network may fail. Not more: a bad backup should be told soon.
            ("attempts", int(2)),
            ("keepRuns", int(10)),
        ]);
        all.push(Child { kind: "Job".into(), name: backup_test(o), spec: job, shared: false });
    }
    all
}
pub fn login_children(o: &Object, generation: i64) -> Vec<Child> {
    // Who may copy this one gets the login that only reads.
    let readers = |a: &str| if a == "reader" { restorers(o) } else { vec![] };
    ACCESS.iter().map(|a| password(secret(o, a, generation), readers(a), false, None)).collect()
}

pub fn child<'a>(s: &'a Subject, kind: &str, name: &str) -> Option<&'a Object> {
    s.children.iter().find(|c| c.kind == kind && c.name == name && c.state == State::Wanted)
}
/// The value that a `Secret` gives now, once it has one. In a test environment it is that of the capture.
pub fn version_of(secret: &Object) -> Option<VersionRef> {
    VersionRef::of(secret)
}

/// Our mark in comments: `kermanich laptop 01k9… <more>`.
pub fn mark(installation: &str, object: &Id, more: &str) -> String {
    format!("kermanich {installation} {object} {more}").trim_end().to_owned()
}
/// What follows our mark, or `None` when the comment is somebody else's.
pub fn marked<'a>(comment: &'a str, installation: &str, object: &Id) -> Option<&'a str> {
    let rest = comment.strip_prefix(&mark(installation, object, ""))?;
    if rest.is_empty() { Some("") } else { rest.strip_prefix(' ') }
}
/// The same for the object of a capture that this one stands for: what lies on its disk was made for that one.
pub fn captured<'a>(comment: &'a str, s: &Subject) -> Option<&'a str> {
    marked(comment, &s.installation, s.copied_from.as_ref()?)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tls {
    Off,
    /// Checked against the roots of this machine.
    Roots,
    /// Checked against the authority of this one database.
    Own,
}
/// Where the server is and who administers it. Only names, no secret.
pub struct Server {
    /// The name in its certificate, or its address.
    pub host: String,
    /// Where to connect, if not by the name.
    pub address: Option<IpAddr>,
    pub port: u16,
    pub admin: VersionRef,
    pub tls: Tls,
}
impl Server {
    pub fn of(s: &Subject) -> Result<Server, Fault> {
        let o = &s.object;
        let no = |what: String| Fault::new("ServerNotReady", what);
        if production(o) {
            let set = child(s, "StatefulService", &server(o))
                .ok_or_else(|| no(format!("StatefulService/{} does not exist yet", server(o))))?;
            // The address of the copy itself: it also answers while it gets no callers.
            let own = set.status.get("addresses").and_then(|a| a.as_map()?.get("0")?.as_text()?.parse().ok());
            let admin = child(s, "Secret", &admin_secret(o)).and_then(version_of);
            return Ok(Server {
                host: host(s),
                address: Some(own.ok_or_else(|| no("the copy has no address yet".into()))?),
                port: 5432,
                admin: admin.ok_or_else(|| no(format!("Secret/{} has no value yet", admin_secret(o))))?,
                tls: Tls::Own,
            });
        }
        if !external(o) {
            let service = child(s, "Service", &server(o))
                .ok_or_else(|| no(format!("Service/{} does not exist yet", server(o))))?;
            let address = service.status.get("address").and_then(Value::as_text);
            let admin = child(s, "Secret", &admin_secret(o)).and_then(version_of);
            return Ok(Server {
                host: address.map_or_else(|| host(s), str::to_owned),
                address: None,
                port: 5432,
                admin: admin.ok_or_else(|| no(format!("Secret/{} has no value yet", admin_secret(o))))?,
                tls: Tls::Off,
            });
        }
        let text = |k: &str| o.spec.get(&format!("external.{k}")).and_then(Value::as_text);
        let label = text("adminSecret").unwrap_or_default();
        let admin = s.used.get(label).and_then(version_of);
        Ok(Server {
            host: text("host").unwrap_or_default().into(),
            address: None,
            port: o.spec.get("external.port").and_then(Value::as_int).unwrap_or(5432) as u16,
            admin: admin.ok_or_else(|| no(format!("{label} has no value yet")))?,
            tls: if text("tls") == Some("off") { Tls::Off } else { Tls::Roots },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kermanich_model::Origin;

    pub fn postgres(name: &str) -> Object {
        Object {
            id: Id::from_parts(1, 7),
            kind: "Postgres".into(),
            definition: "postgres/Postgres@1.0.0".into(),
            namespace: Id::from_parts(1, 1),
            name: name.into(),
            owner: None,
            origin: Origin::default(),
            spec: kermanich_types::get("Postgres").unwrap().check(&Value::map::<&str>([])).unwrap(),
            spec_version: 1,
            status: Value::Null,
            engine_state: Value::Null,
            state: State::Wanted,
            conditions: vec![],
            revision: 1,
            created: 0,
        }
    }
    #[test]
    fn children_are_valid_objects() {
        for name in ["orders".to_owned(), "x".repeat(23), "x".repeat(32), "x".repeat(50)] {
            let o = postgres(&name);
            let mut own = o.clone();
            let to = ["endpoint", "bucket", "login", "reader"].into_iter();
            let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
            let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
            let spec = [("class", Value::text("production")), ("backup", Value::map([("to", to)]))];
            own.spec = kermanich_types::get("Postgres").unwrap().check(&Value::map(spec)).unwrap();
            let past = Object {
                id: Id::from_parts(1, 8),
                engine_state: Value::map([("past", true.into())]),
                ..own.clone()
            };
            let own = production_children(
                &own,
                [IMAGE, IMAGE],
                "orders-pg.shop.laptop.internal",
                Some("7"),
                &[Folder { number: 12, since: None, first: Some(1), last: Some(2) }],
                Some((&past, NEWEST.into())),
                None,
            );
            assert_eq!(own.len(), 5);
            for c in server_children(&o).into_iter().chain(login_children(&o, 1234)).chain(own) {
                let d = kermanich_types::get(&c.kind).unwrap();
                let spec = d.check(&c.spec).unwrap_or_else(|e| panic!("{}: {e:?}", c.name));
                assert!(c.name.len() <= d.name_max, "{}", c.name);
                if c.kind.ends_with("Service") || c.kind == "Job" {
                    kermanich_types::pod::read(&spec).unwrap_or_else(|e| panic!("{e:?}"));
                }
            }
            // PostgreSQL cuts names after 63 bytes without a word.
            assert!(login(&o, "reader", 2).len() <= 63);
        }
    }
    /// Until 2026-12-23 both keys had the name `orders-pg-backup`. The new database took the key of the deleted one for its
    /// own, and whoever signed that one away afterwards would have lost the backups of both.
    #[test]
    fn a_database_made_again_never_has_the_key_of_the_deleted_one() {
        for name in ["orders".to_owned(), "x".repeat(50)] {
            let old = postgres(&name);
            let new = Object { id: Id::from_parts(2, 9), ..old.clone() };
            for folder in [1, 2] {
                assert_ne!(backup_key(&old, folder), backup_key(&new, folder));
            }
        }
    }
    #[test]
    fn the_state_to_begin_with() {
        let of = |t: &str| {
            let mut o = postgres("again");
            o.spec = Value::map([("from", Value::text(t))]);
            from(&o).unwrap()
        };
        let at = |t: &str| Ok(("Postgres/orders".to_owned(), Some(t.to_owned())));
        assert_eq!(of("Postgres/orders@2026-12-22T14:20:00Z"), at("2026-12-22 14:20:00+00"));
        assert_eq!(of("Postgres/orders@newest"), at("newest"));
        assert_eq!(of("Postgres/orders"), Ok(("Postgres/orders".to_owned(), None)));
        for bad in [
            "Postgres/",
            "Postgres/@newest",
            "Volume/orders@newest",
            "Postgres/orders@yesterday",
            "Postgres/orders@2026-12-22T14:20:00",
            "Postgres/orders@2026-12-22T14:20:00+01:00",
            "Postgres/orders@2026-12-22T14:20:00' Z",
        ] {
            assert!(of(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn marks_of_others_are_not_ours() {
        let (a, b) = (Id::from_parts(1, 1), Id::from_parts(1, 2));
        assert_eq!(marked(&mark("laptop", &a, ""), "laptop", &a), Some(""));
        assert_eq!(marked(&mark("laptop", &a, "grants 5 1"), "laptop", &a), Some("grants 5 1"));
        assert_eq!(marked(&mark("laptop", &a, ""), "laptop", &b), None);
        assert_eq!(marked(&mark("laptop2", &a, ""), "laptop", &a), None);
        assert_eq!(marked("", "laptop", &a), None);
    }

    /// The disk cannot be used without it, and the disk waits for a person and then in the trash.
    #[test]
    fn the_administrators_password_stays_as_long_as_the_disk() {
        let o = postgres("orders");
        let all = server_children(&o);
        let disk = all.iter().find(|c| c.kind == "Volume").unwrap();
        let admin = all.iter().find(|c| c.kind == "Secret").unwrap();
        let kept = admin.spec.get("keepFor").and_then(Value::as_text);
        assert_eq!(kept, Some(format!("Volume/{}", disk.name).as_str()));
    }
}
