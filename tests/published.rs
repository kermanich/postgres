//! An upgrade of the engine never restarts a database that nobody asked to restart.
//!
//! `published/<commit>/` holds databases as the engine of that release made them: the object, what the engine remembers,
//! and all its parts. This engine takes them over, and no pod may change. For the next release, before it is published:
//! `KERM_RELEASE=<commit> cargo test --test published -- --ignored`, and the folder stays for ever.
use kermanich_engine_postgres::{
    decide::{GRANTS, next, secret_mark},
    names::{ACCESS, child, group, login, secret, version_of},
};
use kermanich_model::{Answer, Condition, Id, Object, Origin, State, Value};
use kermanich_proto::engine::{Child, Reading, Step, Subject};
use std::{collections::BTreeMap, path::PathBuf};

const THEN: &str = "example.com/postgres@sha256:00";
const NOW: &str = "example.com/postgres@sha256:11";

fn object(n: u128, kind: &str, name: &str, spec: Value) -> Object {
    let ready = Condition {
        name: "Ready".into(),
        answer: Answer::Yes,
        reason: "Test".into(),
        text: String::new(),
        fix: String::new(),
        since: 0,
    };
    Object {
        id: Id::from_parts(1, n as _),
        kind: kind.into(),
        definition: String::new(),
        namespace: Id::from_parts(1, 1),
        name: name.into(),
        owner: None,
        origin: Origin::default(),
        spec,
        spec_version: 1,
        status: Value::map([("version", Value::Int(1))]),
        engine_state: Value::Null,
        state: State::Wanted,
        conditions: vec![ready],
        revision: 1,
        created: 0,
    }
}
/// As a server answers after this step, if every call so far has worked.
fn reading(s: &Subject, step: &str) -> Reading {
    let o = &s.object;
    let open = |role: &str, g: i64| match &s.reading {
        _ if step == format!("lock {g}") => false,
        _ if step == format!("set-passwords {g}") => true,
        Some(Reading::Found { values, .. }) => {
            let roles = values.get("roles").and_then(Value::as_map);
            roles.and_then(|r| r.get(role)?.get("login")?.as_bool()) == Some(true)
        }
        _ => false,
    };
    let mut roles = BTreeMap::new();
    for a in ACCESS {
        roles.insert(group(o, a), Value::map([("ours", Value::Bool(true))]));
        for g in [1, 2] {
            let name = login(o, a, g);
            let can = Value::Bool(open(&name, g));
            let mut role = vec![("ours", Value::Bool(true)), ("login", can), ("sessions", Value::Int(0))];
            if let Some(v) = child(s, "Secret", &secret(o, a, g)).and_then(version_of) {
                role.push(("secret", Value::text(secret_mark(&v))));
            }
            roles.insert(name, Value::map(role));
        }
    }
    let extensions = o.spec.get("extensions").and_then(Value::as_list).unwrap_or_default();
    let extensions = extensions.iter().filter_map(|e| Some((e.as_text()?.to_owned(), Value::Bool(true))));
    let values = [
        ("ours", Value::Bool(true)),
        ("server", "7".into()),
        ("ca", "PEM".into()),
        ("grants", Value::Int(GRANTS)),
        ("roles", Value::Map(roles)),
        ("extensions", Value::Map(extensions.collect())),
    ];
    Reading::Found { handle: "orders".into(), values: Value::map(values) }
}
fn processors(spec: &mut Value) -> Option<Value> {
    let Value::Map(spec) = spec else { return None };
    let Some(Value::Map(pod)) = spec.get_mut("pod") else { return None };
    pod.remove("processors")
}
/// Works on it until nothing is left to do, and gives every order for a part. `made`: the number of the last object.
fn settle(s: &mut Subject, image: &str, made: &mut u128) -> Vec<Child> {
    let mut ordered = vec![];
    for _ in 0..60 {
        let n = next(s, Some(image));
        s.object.engine_state = n.engine_state;
        match n.step {
            Step::Children(all) => {
                let there = std::mem::take(&mut s.children);
                for mut c in all {
                    ordered.push(c.clone());
                    let old = there.iter().find(|o| o.kind == c.kind && o.name == c.name);
                    // This is what the core does, see `as_the_core_keeps_it`.
                    if old.is_some_and(|o| processors(&mut o.spec.clone()).is_none()) {
                        processors(&mut c.spec);
                    }
                    *made += 1;
                    let new = object(*made, &c.kind, &c.name, c.spec.clone());
                    s.children.push(old.map_or(new, |o| Object { spec: c.spec, ..o.clone() }));
                }
            }
            Step::Call(c) => (s.handle, s.reading) = (Some("orders".into()), Some(reading(s, &c.step))),
            Step::Settled { .. } => return ordered,
            // Such as the time in which programs may still use the old password.
            Step::Wait { seconds, .. } => s.now += u64::from(seconds) * 1000,
            other => panic!("{}: {other:?}", s.object.name),
        }
        s.operation = None;
    }
    panic!("{} never settles: {:?}", s.object.name, ordered.last())
}
/// Those that the definition of this release knows.
fn databases() -> Vec<(&'static str, Subject)> {
    let production = ("class", Value::text("production"));
    let extensions = ("extensions", Value::List(vec!["pg_trgm".into()]));
    let to = ["endpoint", "bucket", "login", "reader"].into_iter();
    let to =
        to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]).map(|(k, v)| (k, Value::text(v)));
    let backup = ("backup", Value::map([("to", Value::map(to))]));
    let list = [
        ("dev", vec![]),
        ("dev-extensions", vec![extensions.clone()]),
        ("dev-rotated", vec![]),
        ("production", vec![production.clone()]),
        ("production-extensions", vec![production.clone(), extensions]),
        ("production-rotated", vec![production.clone()]),
        ("production-backup", vec![production.clone(), backup.clone()]),
        ("production-three-copies", vec![production.clone(), ("copies", Value::Int(3))]),
        ("production-pooler", vec![production, ("pooler", Value::map([("copies", Value::Int(2))]))]),
    ];
    let known = |(name, spec): (&'static str, Vec<(&str, Value)>)| {
        let spec = kermanich_types::get("Postgres")?.check(&Value::map(spec)).ok()?;
        let s = serde_json::json!({
            "object": object(2, "Postgres", "orders", spec), "installation": "laptop", "namespace_path": "/shop",
            "handle": null, "reading": null, "children": [], "used": {}, "done": [], "now": 0,
        });
        Some((name, serde_json::from_value(s).unwrap()))
    };
    list.into_iter().filter_map(known).collect()
}
fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/published")
}

#[test]
#[ignore = "writes the files of a release"]
fn write_what_this_release_makes() {
    let to = folder().join(std::env::var("KERM_RELEASE").expect("KERM_RELEASE: the commit"));
    std::fs::create_dir_all(&to).unwrap();
    for (name, mut s) in databases() {
        let mut made = 10;
        settle(&mut s, THEN, &mut made);
        if name.ends_with("rotated") {
            s.operation = Some("rotate".into());
            settle(&mut s, THEN, &mut made);
        }
        std::fs::write(to.join(format!("{name}.json")), serde_json::to_string_pretty(&s).unwrap() + "\n")
            .unwrap();
    }
}

#[test]
fn an_upgrade_changes_no_pod() {
    let (mut seen, mut wrong) = (0, vec![]);
    for release in std::fs::read_dir(folder()).unwrap().map(|f| f.unwrap().path()) {
        for file in std::fs::read_dir(&release).unwrap().map(|f| f.unwrap().path()) {
            let mut s: Subject = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let before = s.clone();
            let name = file.strip_prefix(folder()).unwrap().display().to_string();
            seen += 1;
            settle(&mut s, NOW, &mut 1000);
            for old in &before.children {
                let Some(new) = s.children.iter().find(|c| (&c.kind, &c.name) == (&old.kind, &old.name))
                else {
                    wrong.push(format!("{name}: {} is gone", old.label()));
                    continue;
                };
                // With all defaults: a default of today that is another one than then would also be a change.
                let full = |v: &Value| kermanich_types::get(&old.kind).unwrap().check(v).unwrap();
                if full(&new.spec) != full(&old.spec) {
                    wrong.push(format!(
                        "{name}: {}\n  was {:?}\n  is  {:?}",
                        old.label(),
                        old.spec,
                        new.spec
                    ));
                }
            }
            if s.children.len() != before.children.len() {
                wrong.push(format!(
                    "{name}: {} parts, and before {}",
                    s.children.len(),
                    before.children.len()
                ));
            }
        }
    }
    assert!(seen > 0, "there are no files");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What the engine asks for itself, before the core leaves anything out. Only the word that the core knows may be new.
#[test]
fn a_new_word_in_a_pod_is_noticed() {
    for file in std::fs::read_dir(folder().join("528fa67")).unwrap().map(|f| f.unwrap().path()) {
        let mut s: Subject = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let old = std::mem::take(&mut s.children);
        let Step::Children(all) = next(&s, Some(NOW)).step else { panic!("no parts") };
        for mut c in all.into_iter().filter(|c| c.spec.get("pod").is_some()) {
            let there =
                old.iter().find(|o| o.kind == c.kind && o.name == c.name).expect("a new kind of part");
            let word = processors(&mut c.spec);
            assert_eq!(word.is_some(), c.kind == "StatefulService", "{}", c.name);
            assert_eq!(c.spec.get("pod"), there.spec.get("pod"), "{}: {}", file.display(), c.name);
        }
    }
}
