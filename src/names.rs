//! Every name is computed from the object, so a restarted engine finds its own work again.
use kermanich_model::{Id, Object, State, Value};
use kermanich_proto::{
    Fault,
    engine::{Child, Subject},
    secrets::VersionRef,
};
use std::net::IpAddr;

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
fn version(o: &Object) -> &str {
    o.spec.get("version").and_then(Value::as_text).unwrap_or("18")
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
    let mut parts = vec![server(&s.object)];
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
/// Where the copy agent listens.
pub const AGENT_PORT: u16 = 8099;
/// One copy with two disks, and the secret that it shares with us. The sizes cannot be chosen yet (planned).
pub fn production_children(o: &Object, image: &str, host: &str) -> Vec<Child> {
    let (name, admin) = (server(o), admin_secret(o));
    let int = |n: i64| Value::Int(n);
    let folder = |size: &str| Value::map([("size", Value::text(size)), ("memory", true.into())]);
    let disk = |size: &str, mount: &str| {
        Value::map([("size", Value::text(size)), ("mount", mount.into()), ("filesystem", "ext4".into())])
    };
    let ready = Value::map([("http", Value::text("/ready")), ("port", "agent".into())]);
    let container = Value::map([
        ("image", Value::text(image)),
        ("user", "999:999".into()),
        ("env", Value::map([("KERMANICH_NAMES", Value::text(host))])),
        ("ports", Value::map([("postgres", int(5432)), ("agent", int(AGENT_PORT.into()))])),
        ("scratch", Value::map([("/tmp", folder("64Mi")), ("/run/kermanich-postgres", folder("1Mi"))])),
        ("resources", Value::map([("cpu", Value::text("500m")), ("memory", "1Gi".into())])),
        ("checks", Value::map([("ready", ready)])),
        // The agent needs up to 115 s to end the server in order.
        ("stop", Value::map([("signal", Value::text("SIGTERM")), ("grace", "120s".into())])),
    ]);
    let port =
        Value::map([("name", Value::text("postgres")), ("port", int(5432)), ("to", "postgres".into())]);
    let secret =
        Value::map([("ref", Value::text(format!("Secret/{admin}"))), ("at", "/secrets/server".into())]);
    let set = Value::map([
        ("copies", int(1)),
        ("ports", Value::List(vec![port])),
        ("pod", Value::map([("containers", Value::map([("postgres", container)]))])),
        ("uses", Value::List(vec![secret])),
        ("volumes", Value::map([("data", disk("10Gi", "/data")), ("wal", disk("5Gi", "/wal"))])),
    ]);
    let keys = Value::map([
        ("password", Value::map([("password", int(32))])),
        ("agent", Value::map([("base64", int(32))])),
    ]);
    let reader = Value::map([("to", Value::text(format!("StatefulService/{name}")))]);
    vec![
        generated(admin, keys, vec![reader], false, Some(format!("Volume/{name}-data-0"))),
        Child { kind: "StatefulService".into(), name, spec: set, shared: false },
    ]
}
pub fn login_children(o: &Object, generation: i64) -> Vec<Child> {
    ACCESS.iter().map(|a| password(secret(o, a, generation), vec![], false, None)).collect()
}

pub fn child<'a>(s: &'a Subject, kind: &str, name: &str) -> Option<&'a Object> {
    s.children.iter().find(|c| c.kind == kind && c.name == name && c.state == State::Wanted)
}
/// The present version of a `Secret`, once it has one.
pub fn version_of(secret: &Object) -> Option<VersionRef> {
    let version = u64::try_from(secret.status.get("version")?.as_int()?).ok().filter(|v| *v > 0)?;
    Some(VersionRef { namespace: secret.namespace.clone(), secret: secret.id.clone(), version })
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
        for name in ["orders".to_owned(), "x".repeat(50)] {
            let o = postgres(&name);
            let mut own = o.clone();
            own.spec = Value::map([("class", Value::text("production"))]);
            let own = production_children(&own, IMAGE, "orders-pg.shop.laptop.internal");
            for c in server_children(&o).into_iter().chain(login_children(&o, 1234)).chain(own) {
                let d = kermanich_types::get(&c.kind).unwrap();
                let spec = d.check(&c.spec).unwrap_or_else(|e| panic!("{}: {e:?}", c.name));
                assert!(c.name.len() <= d.name_max, "{}", c.name);
                if c.kind.ends_with("Service") {
                    kermanich_types::pod::read(&spec).unwrap_or_else(|e| panic!("{e:?}"));
                }
            }
            // PostgreSQL cuts names after 63 bytes without a word.
            assert!(login(&o, "reader", 2).len() <= 63);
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
