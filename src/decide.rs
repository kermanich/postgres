//! `next`: what is missing between the object and the last reading. No network, no clock.
use crate::names::*;
use kermanich_model::{Answer, Loss, Object, State, Value, value::Map};
use kermanich_proto::engine::{Again, Call, Child, Connection, Effect, Next, Reading, Step, Subject};
use std::collections::BTreeMap;

/// The server runs no statement of ours longer than 25 s.
pub const LONGEST_CALL: u32 = 60;
/// Raised when `grant` gives out other rights. Databases with an older number are done again.
pub const GRANTS: i64 = 1;
/// How long an old login stays when the core does not say who still holds its password.
const OVERLAP: u64 = 300_000;

/// What the engine remembers through the core. Never a secret.
struct Memory {
    /// Passwords belong to this generation. Each rotation starts the next one.
    generation: i64,
    /// The last generation whose predecessor is locked. 0 before the first is ready.
    finished: i64,
    /// When the new generation was first given out.
    given_at: Option<i64>,
    /// Another rotation was asked for during this one.
    again: bool,
    /// A person agreed to take over a database without our mark.
    adopt: bool,
    /// A person agreed to an empty database in place of a vanished one.
    recreate: bool,
    /// An empty one is being made in place of a lost one.
    making: bool,
    /// How often the database was made anew, empty, after it was lost. 1 for the first.
    made: i64,
    /// Nothing of ours is left outside, and the children were let go. Without them the server
    /// cannot be read any more.
    released: bool,
}
impl Memory {
    fn of(v: &Value) -> Memory {
        let int = |k: &str| v.get(k).and_then(Value::as_int);
        let yes = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        Memory {
            generation: int("generation").unwrap_or(1),
            finished: int("finished").unwrap_or(0),
            given_at: int("givenAt"),
            again: yes("again"),
            adopt: yes("adopt"),
            recreate: yes("recreate"),
            making: yes("making"),
            made: int("made").unwrap_or(1),
            released: yes("released"),
        }
    }
    fn value(&self) -> Value {
        let mut m = Map::from([
            ("generation".into(), Value::Int(self.generation)),
            ("finished".into(), Value::Int(self.finished)),
        ]);
        if self.made > 1 {
            m.insert("made".into(), Value::Int(self.made));
        }
        if let Some(t) = self.given_at {
            m.insert("givenAt".into(), Value::Int(t));
        }
        let flags = [
            ("again", self.again),
            ("adopt", self.adopt),
            ("recreate", self.recreate),
            ("making", self.making),
            ("released", self.released),
        ];
        for (k, yes) in flags {
            if yes {
                m.insert(k.into(), true.into());
            }
        }
        Value::Map(m)
    }
    fn rotating(&self) -> bool {
        self.generation != self.finished
    }
}

pub fn next(s: &Subject) -> Next {
    let mut m = Memory::of(&s.object.engine_state);
    if s.operation.as_deref() == Some("rotate") {
        if m.rotating() { m.again = true } else { m.generation += 1 }
    }
    m.adopt |= s.operation.as_deref() == Some("adopt") || answered(s, "NotOurs", "adopt");
    m.recreate |= answered(s, "Missing", "recreate");
    let mut connection = None;
    let step =
        if s.object.state == State::Wanted { wanted(s, &mut m, &mut connection) } else { retire(s, &mut m) };
    let status = Value::map([
        ("server", Value::text(if external(&s.object) { "external".into() } else { server(&s.object) })),
        ("database", database(&s.object).into()),
        ("passwords", Value::Int(m.generation)),
        ("rotating", Value::Bool(m.rotating())),
        // Jobs that run once for the data, such as migrations, are due again when this rises.
        ("dataGeneration", Value::Int(m.made)),
    ]);
    Next { step, engine_state: m.value(), status, connection, drift: vec![] }
}
fn answered(s: &Subject, code: &str, answer: &str) -> bool {
    s.answers.get(code).is_some_and(|a| a == answer)
}
fn call(step: impl Into<String>, effect: Effect, again: Again, s: &Subject) -> Call {
    Call {
        step: step.into(),
        effect,
        again,
        target: s.handle.clone(),
        loss: Loss::Nothing,
        longest_seconds: LONGEST_CALL,
        request: Value::map([("database", Value::text(database(&s.object)))]),
    }
}
fn harmless(step: impl Into<String>, s: &Subject) -> Step {
    Step::Call(call(step, Effect::Change, Again::Harmless, s))
}
fn wait(seconds: u32, why: impl Into<String>) -> Step {
    Step::Wait { seconds, why: why.into() }
}

/// The complete list of children for the generations that are in use.
fn children(o: &Object, m: &Memory) -> Vec<Child> {
    let mut all = if external(o) { vec![] } else { server_children(o) };
    if m.rotating() && m.finished > 0 {
        all.extend(login_children(o, m.finished));
    }
    all.extend(login_children(o, m.generation));
    all
}
/// True when the core has exactly these children, defaults aside.
fn have(s: &Subject, want: &[Child]) -> bool {
    let full = |kind: &str, spec: &Value| kermanich_types::get(kind).and_then(|d| d.check(spec).ok());
    let same = want.iter().all(|w| {
        child(s, &w.kind, &w.name)
            .is_some_and(|c| c.spec == w.spec || full(&w.kind, &w.spec) == full(&w.kind, &c.spec))
    });
    same && s.children.iter().filter(|c| c.state == State::Wanted).count() == want.len()
}
fn not_ready(s: &Subject) -> Option<Step> {
    let c = s.children.iter().find(|c| !c.is_ready())?;
    let why = c.condition("Ready").filter(|r| r.answer != Answer::Yes).map_or("", |r| &r.text);
    Some(wait(2, format!("{} is not ready. {why}", c.label()).trim_end().to_owned()))
}

fn wanted(s: &Subject, m: &mut Memory, connection: &mut Option<Connection>) -> Step {
    let o = &s.object;
    // Users keep their connection whatever happens below.
    if m.finished > 0 {
        *connection = connect(s, m.finished);
    }
    let want = children(o, m);
    if !have(s, &want) {
        return Step::Children(want);
    }
    if let Some(step) = not_ready(s) {
        return step;
    }
    let values = match (&s.handle, &s.reading) {
        (None, _) => return Step::Call(call("create-database", Effect::Create, Again::Name, s)),
        (_, None) => return wait(1, "it was not read yet"),
        (_, Some(Reading::CannotTell { why })) => return wait(10, why.clone()),
        (Some(h), Some(Reading::NotFound)) => {
            if m.recreate && !external(o) {
                m.making = true;
                return Step::Call(call("create-database", Effect::Create, Again::Name, s));
            }
            return Step::Ask {
                code: "Missing".into(),
                question: format!(
                    "The database {h} existed and is gone, with everything in it. Restore it under this \
                     name, or agree to an empty one."
                ),
                answers: if external(o) {
                    vec!["wait".into()]
                } else {
                    vec!["wait".into(), "recreate".into()]
                },
            };
        }
        (_, Some(Reading::Found { values, .. })) => values,
    };
    m.recreate = false;
    if m.making {
        // The empty one is there now. The answer stays with the object, so this counts only once.
        (m.making, m.made) = (false, m.made + 1);
    }
    if !external(o) && values.get("ours").and_then(Value::as_bool) != Some(true) {
        if m.adopt {
            return harmless("mark", s);
        }
        return Step::Ask {
            code: "NotOurs".into(),
            question: format!(
                "A database {} exists already and is not ours. Take it over as it is?",
                database(o)
            ),
            answers: vec!["adopt".into(), "leave".into()],
        };
    }
    let role = |name: String| values.get("roles").and_then(|r| r.as_map()).and_then(|r| r.get(&name));
    let logins = |g: i64| ACCESS.map(|a| login(o, a, g));
    let names = ACCESS.map(|a| group(o, a)).into_iter().chain(logins(1)).chain(logins(2));
    if names.into_iter().any(|n| role(n).is_none()) {
        return harmless("create-roles", s);
    }
    if values.get("grants").and_then(Value::as_int) != Some(GRANTS) {
        return harmless("grant", s);
    }
    let set = |access: &str, g: i64| {
        let want = child(s, "Secret", &secret(o, access, g)).and_then(version_of);
        let has = role(login(o, access, g)).and_then(|r| r.get("secret")).and_then(Value::as_text);
        want.is_some_and(|w| has == Some(&secret_mark(&w)))
    };
    if !ACCESS.iter().all(|a| set(a, m.generation)) {
        let mut c = call(format!("set-passwords {}", m.generation), Effect::Change, Again::Harmless, s);
        c.request = Value::map([("generation", Value::Int(m.generation))]);
        return Step::Call(c);
    }
    *connection = connect(s, m.generation);
    for e in extensions(o) {
        if values.get("extensions").and_then(|x| x.as_map()).is_none_or(|x| !x.contains_key(&e)) {
            let mut c = call(format!("extension {e}"), Effect::Change, Again::Harmless, s);
            c.request = Value::map([("extension", Value::text(e))]);
            return Step::Call(c);
        }
    }
    if m.rotating() {
        if m.finished > 0
            && let Some(step) = lock_old(s, m, &role)
        {
            return step;
        }
        (m.finished, m.given_at) = (m.generation, None);
        if std::mem::take(&mut m.again) {
            m.generation += 1;
        }
        // Either the old passwords can go, or the next generation starts.
        let want = children(o, m);
        if !have(s, &want) {
            return Step::Children(want);
        }
    }
    Step::Settled { recheck_seconds: 300 }
}

/// The last part of a rotation: nobody may need the old logins any more.
fn lock_old<'a>(s: &Subject, m: &mut Memory, role: &dyn Fn(String) -> Option<&'a Value>) -> Option<Step> {
    let o = &s.object;
    let old = m.finished;
    let roles: Vec<&Value> = ACCESS.iter().filter_map(|a| role(login(o, a, old))).collect();
    if roles.iter().all(|r| r.get("login").and_then(Value::as_bool) == Some(false)) {
        return None;
    }
    let given = *m.given_at.get_or_insert(s.now as i64);
    let holders: Vec<Option<i64>> = ACCESS
        .iter()
        .map(|a| child(s, "Secret", &secret(o, a, old))?.status.get("holders")?.as_int())
        .collect();
    let left = (given as u64 + OVERLAP).saturating_sub(s.now);
    match holders.iter().copied().sum::<Option<i64>>() {
        Some(0) => {}
        Some(n) => return Some(wait(5, format!("{n} copies still hold the old password"))),
        None if left == 0 => {}
        None => return Some(wait((left / 1000 + 1) as u32, "programs may still use the old password")),
    }
    let sessions: i64 = roles.iter().filter_map(|r| r.get("sessions")?.as_int()).sum();
    if sessions > 0 {
        return Some(wait(5, format!("{sessions} sessions still use the old login")));
    }
    let mut c = call(format!("lock {old}"), Effect::Change, Again::Harmless, s);
    c.request = Value::map([("generation", Value::Int(old))]);
    Some(Step::Call(c))
}

fn retire(s: &Subject, m: &mut Memory) -> Step {
    let o = &s.object;
    let finished = |step: &str| s.done.iter().any(|d| d.step == step);
    let drop_roles = || Step::Call(call("drop-roles", Effect::Delete, Again::Harmless, s));
    if s.handle.is_some() && !m.released {
        match &s.reading {
            None => return wait(1, "it was not read yet"),
            Some(Reading::CannotTell { why }) => return wait(10, why.clone()),
            Some(Reading::NotFound) if !finished("drop-roles") => return drop_roles(),
            Some(Reading::NotFound) => {}
            Some(Reading::Found { values, .. }) => {
                let ours = values.get("ours").and_then(Value::as_bool) == Some(true);
                if ours && !external(o) {
                    let mut c = call("drop-database", Effect::Delete, Again::Harmless, s);
                    c.loss = Loss::Named(format!("the whole database {}", database(o)));
                    return Step::Call(c);
                }
                // Not ours to drop. Our roles still go.
                let empty = Map::new();
                let roles = values.get("roles").and_then(Value::as_map).unwrap_or(&empty);
                if roles.values().any(|r| r.get("ours").and_then(Value::as_bool) == Some(true)) {
                    return drop_roles();
                }
            }
        }
    }
    m.released = true;
    if s.children.iter().any(|c| c.state == State::Wanted) { Step::Children(vec![]) } else { Step::Gone }
}

pub fn extensions(o: &Object) -> Vec<String> {
    let l = o.spec.get("extensions").and_then(Value::as_list).unwrap_or_default();
    l.iter().filter_map(|e| e.as_text().map(str::to_owned)).collect()
}
pub fn secret_mark(v: &kermanich_proto::secrets::VersionRef) -> String {
    format!("{}.{}", v.secret, v.version)
}

/// What programs get. The password is a reference, so `uri` has to be without it.
fn connect(s: &Subject, generation: i64) -> Option<Connection> {
    let o = &s.object;
    let (host, port) = if external(o) {
        let host = o.spec.get("external.host").and_then(Value::as_text)?;
        (host.to_owned(), o.spec.get("external.port").and_then(Value::as_int).unwrap_or(5432))
    } else {
        (host(s), 5432)
    };
    let mut roles = BTreeMap::new();
    for a in ACCESS {
        let v = child(s, "Secret", &secret(o, a, generation)).and_then(version_of)?;
        let (user, db) = (login(o, a, generation), database(o));
        let uri = format!("postgresql://{user}@{host}:{port}/{db}");
        let keys = [
            ("host", Value::text(host.clone())),
            ("port", Value::Int(port)),
            ("database", db.into()),
            ("username", user.into()),
            ("password", Value::Secret { secret: v.secret, version: v.version, key: "password".into() }),
            ("uri", uri.into()),
        ];
        roles.insert(a.to_owned(), keys.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
    }
    Some(Connection { roles, default_role: "app".into() })
}
