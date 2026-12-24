//! `next`: what is missing between the object and the last reading. No network, no clock.
use crate::names::*;
use kermanich_model::{Answer, Loss, Object, State, Value, value::Map};
use kermanich_proto::{
    Fault,
    engine::{Again, Call, Child, Connection, Effect, Next, Reading, Step, Subject},
};
use std::collections::BTreeMap;

/// The server runs no statement of ours longer than 25 s.
pub const LONGEST_CALL: u32 = 60;
/// Raised when `grant` gives out other rights. Databases with an older number are done again.
pub const GRANTS: i64 = 1;
/// How long an old login stays when the core does not say who still holds its password.
const OVERLAP: u64 = 300_000;
/// So long a restore is tried again by itself before a person is asked once more, in ms.
const TRIES: i64 = 3_600_000;

/// Stands in each plan and in the status.
pub const ONE_COPY: &str =
    "one copy and no backup: if its machine or a disk is lost, the database is lost with it";
const ONE_COPY_BACKUP: &str = "one copy: if its machine or a disk is lost, it has to be restored from the \
    backup, and what was not sent yet is lost";
pub fn warning(o: &Object) -> &'static str {
    let backup = o.spec.get("backup.to").is_some_and(|t| *t != Value::Null);
    if backup { ONE_COPY_BACKUP } else { ONE_COPY }
}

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
    /// A person agreed to bring the lost one back from its own backups: which state, and since when we try.
    restoring: Option<(String, i64)>,
    /// How often the database was made anew after it was lost, empty or from a backup. 1 for the first.
    made: i64,
    /// Production: the image of this database. A new release does not change it by itself.
    image: Option<String>,
    /// Production: the one of this release. Not kept.
    newest: Option<String>,
    /// Production: the number that PostgreSQL gave this database at its birth. Another number is another one.
    system: Option<String>,
    /// Production: what programs check the server with.
    ca: Option<String>,
    /// Production: when a test of the backup was last good, in ms of 1970.
    tested: Option<i64>,
    /// The number of the last copy of a living database, whether its order was given, and whether the old one
    /// was closed for it. Each try has its own number and begins with an empty database.
    copy: i64,
    ordered: i64,
    real: bool,
    /// The copy is done and was equal. From now on this is a database like any other.
    copied: bool,
    /// The number of the copy for which a person gave up a database that programs have had.
    given_up: i64,
    /// The folders of its backups. Another key needs another folder.
    backups: Vec<Folder>,
    /// Nothing of ours is left outside, and the children were let go. Without them the server
    /// cannot be read any more.
    released: bool,
}
impl Memory {
    fn of(v: &Value) -> Memory {
        let int = |k: &str| v.get(k).and_then(Value::as_int);
        let yes = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        let text = |k: &str| v.get(k).and_then(Value::as_text).map(str::to_owned);
        Memory {
            generation: int("generation").unwrap_or(1),
            finished: int("finished").unwrap_or(0),
            given_at: int("givenAt"),
            again: yes("again"),
            adopt: yes("adopt"),
            recreate: yes("recreate"),
            making: yes("making"),
            restoring: text("restoring.at").zip(int("restoring.since")),
            made: int("made").unwrap_or(1),
            image: text("image"),
            newest: None,
            system: text("system"),
            ca: text("ca"),
            tested: int("tested"),
            copy: int("copy").unwrap_or(0),
            ordered: int("ordered").unwrap_or(0),
            real: yes("real"),
            copied: yes("copied"),
            given_up: int("givenUp").unwrap_or(0),
            backups: folders(v).unwrap_or_default(),
            released: yes("released"),
        }
    }
    fn value(&self, o: &Object) -> Value {
        let mut m = Map::from([
            ("generation".into(), Value::Int(self.generation)),
            ("finished".into(), Value::Int(self.finished)),
        ]);
        if self.made > 1 {
            m.insert("made".into(), Value::Int(self.made));
        }
        for (k, v) in [("givenAt", self.given_at), ("tested", self.tested)] {
            if let Some(t) = v {
                m.insert(k.into(), Value::Int(t));
            }
        }
        for (k, v) in [("image", &self.image), ("system", &self.system), ("ca", &self.ca)] {
            if let Some(v) = v {
                m.insert(k.into(), Value::text(v.clone()));
            }
        }
        if let Some((at, since)) = &self.restoring {
            let of = [("at", Value::text(at.clone())), ("since", Value::Int(*since))];
            m.insert("restoring".into(), Value::map(of));
        }
        for (k, v) in [("copy", self.copy), ("ordered", self.ordered), ("givenUp", self.given_up)] {
            if v > 0 {
                m.insert(k.into(), Value::Int(v));
            }
        }
        let list = self.backups.iter().map(|f| {
            let all = [("number", Some(f.number)), ("since", f.since), ("first", f.first), ("last", f.last)];
            let all = all.into_iter().filter_map(|(k, v)| Some((k, Value::Int(v?))));
            // The core looks here when the database is deleted.
            Value::map(all.chain([("key", Value::text(backup_key(o, f.number)))]))
        });
        m.insert("backups".into(), Value::List(list.collect()));
        let flags = [
            ("real", self.real),
            ("copied", self.copied),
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
    /// What a person can do when this release brought another image.
    fn update(&self, o: &Object) -> Option<String> {
        self.newest.as_ref().filter(|n| self.image.as_ref().is_some_and(|i| i != *n))?;
        Some(format!(
            "this release of kermanich brought another image of PostgreSQL. `kermanich operate {} update` takes it, \
             and restarts the database once",
            o.label()
        ))
    }
    fn rotating(&self) -> bool {
        self.generation != self.finished
    }
}

/// `image`: that of production, if this engine may make such databases.
pub fn next(s: &Subject, image: Option<&str>) -> Next {
    let mut m = Memory::of(&s.object.engine_state);
    // An entry that is left out would be a folder whose key nobody asks for any more.
    if let Err(why) = folders(&s.object.engine_state) {
        let f = Fault::new("NotUnderstood", format!("{why}. Nothing is changed"));
        return Next {
            engine_state: s.object.engine_state.clone(),
            status: s.object.status.clone(),
            connection: if m.finished > 0 { connect(s, &m, m.finished) } else { None },
            ..Next::new(Step::Failed(f.fix("a newer release may have written it: go back to that one")))
        };
    }
    found_again(s, &mut m.backups);
    let fits = production(&s.object) && version(&s.object) == MAJOR;
    m.newest = image.filter(|_| fits).map(str::to_owned);
    if m.image.is_none() || s.operation.as_deref() == Some("update") && m.newest.is_some() {
        m.image = m.newest.clone();
    }
    if s.operation.as_deref() == Some("rotate") {
        if m.rotating() { m.again = true } else { m.generation += 1 }
    }
    if s.operation.as_deref() == Some("new-backup-key") && production(&s.object) {
        let number = m.backups.last().map_or(1, |f| f.number) + 1;
        m.backups.push(Folder { number, since: Some(s.now as i64), first: None, last: None });
    }
    m.adopt |= s.operation.as_deref() == Some("adopt") || answered(s, "NotOurs", "adopt");
    // An answer counts only while the database is gone.
    let gone = s.reading == Some(Reading::NotFound);
    for code in ["Missing", "RestoreFailed"].into_iter().filter(|_| gone) {
        let answer = s.answers.get(code).map(String::as_str).unwrap_or_default();
        if answer == "recreate" {
            (m.recreate, m.restoring) = (true, None);
        } else if let Some(at) = from_backup(answer).filter(|at| holder(&m.backups, at).is_some()) {
            if m.restoring.is_none() {
                // The one that was lost may still be alive somewhere. Two that write their log into one folder
                // destroy each other's history.
                let number = m.backups.last().map_or(1, |f| f.number) + 1;
                m.backups.push(Folder { number, since: Some(s.now as i64), first: None, last: None });
            }
            m.restoring = Some((at, s.now as i64));
        }
    }
    let mut connection = None;
    let step =
        if s.object.state == State::Wanted { wanted(s, &mut m, &mut connection) } else { retire(s, &mut m) };
    let mut status = Value::map([
        ("server", Value::text(if external(&s.object) { "external".into() } else { server(&s.object) })),
        ("database", database(&s.object).into()),
        ("passwords", Value::Int(m.generation)),
        ("rotating", Value::Bool(m.rotating())),
        // Jobs that run once for the data, such as migrations, are due again when this rises.
        ("dataGeneration", Value::Int(m.made)),
    ]);
    if let (Some(_), Value::Map(all)) = (moved(&s.object), &mut status) {
        let closed = match &s.reading {
            Some(Reading::Found { values, .. }) => values.get("closed").cloned().unwrap_or_default(),
            _ => Value::Null,
        };
        all.insert("closed".into(), closed);
    }
    if let (true, Value::Map(all)) = (production(&s.object), &mut status) {
        all.insert("copy".into(), copy_status(s, &m));
        all.insert("warning".into(), Value::text(warning(&s.object)));
        all.insert("update".into(), m.update(&s.object).map_or(Value::Null, Value::text));
        if let Some(from) = s.object.spec.get("from").filter(|f| **f != Value::Null) {
            all.insert("from".into(), from.clone());
        }
        all.insert("backup".into(), backup_status(s, &mut m));
        all.insert("backupTest".into(), backup_tested(s, &mut m));
    }
    Next { engine_state: m.value(&s.object), status, connection, ..Next::new(step) }
}
/// An engine of an earlier release writes down no folders. Their keys are still there, and the names of those say the
/// numbers. Without this the next backups would go to the first folder again, with another key.
fn found_again(s: &Subject, all: &mut Vec<Folder>) {
    let first = backup_key(&s.object, 1);
    let number = |c: &Object| match c.name.strip_prefix(&first)? {
        "" => Some(1),
        n => n.strip_prefix('-')?.parse::<i64>().ok(),
    };
    let keys = s.children.iter().filter(|c| c.kind == "Secret").filter_map(number);
    let mut keys: Vec<i64> = keys.collect();
    keys.sort_unstable();
    if s.object.engine_state.get("backups").is_none_or(|b| *b == Value::Null) && !keys.is_empty() {
        all.clear();
    }
    // Those before the first one that we know were given up in the ordinary way.
    let last = all.last().map_or(0, |f| f.number);
    let new = keys.into_iter().filter(|n| *n > last);
    all.extend(new.map(|number| Folder { number, since: None, first: None, last: None }));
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

/// What the agent says of the backups, and of all folders what can be restored.
fn backup_status(s: &Subject, m: &mut Memory) -> Value {
    let Some(Reading::Found { values, .. }) = &s.reading else {
        // Not "no backup": nobody could look.
        return Value::map([("word", Value::text("not known"))]);
    };
    let Some(Value::Map(mut all)) = values.get("backups").cloned() else { return Value::Null };
    // Right after a change the agent still speaks of the folder before.
    let folder = all.remove("folder");
    let of =
        |f: &Folder| folder.as_ref().and_then(Value::as_text) == Some(&backup_folder(&s.object, f.number));
    let same = m.backups.last().is_some_and(of);
    let (now, good) = (m.backups.last().map_or(1, |f| f.number), Value::text("good"));
    let first = all.get("from").and_then(Value::as_int);
    if let (Some(_), Some(f)) = (first, m.backups.iter_mut().find(|f| of(f))) {
        (f.first, f.last) = (first, all.get("last").and_then(Value::as_int));
    }
    let days = s.object.spec.get("backup.days").and_then(Value::as_int).unwrap_or(14);
    let begin = s.now as i64 / 1000 - days * 86_400;
    // A folder is needed until the one after it reaches back far enough. Its key goes with it.
    while m.backups.len() > 1 && m.backups[1].first.is_some_and(|t| t < begin) {
        m.backups.remove(0);
    }
    // All machines gone would mean this key gone, and then nobody could read what lies there.
    let key = child(s, "Secret", &backup_key(&s.object, now)).and_then(|c| c.condition("BackedUp"));
    if let Some(c) = key.filter(|c| c.answer != Answer::Yes && all.get("word").is_some_and(|w| *w == good)) {
        all.insert("word".into(), Value::text("never"));
        let why = format!("there are backups, but the key for them is not safe yet: {}", c.text);
        all.insert("trouble".into(), Value::text(why));
    }
    if m.backups.len() == 1 && m.backups[0].since.is_none() {
        return Value::Map(all);
    }
    if !same {
        all = Map::from([("word".into(), Value::text("never"))]);
    }
    if let Some(since) = m.backups.last().and_then(|f| f.since) {
        all.insert("since".into(), Value::Int(since));
    }
    if let Some(first) = m.backups.iter().find_map(|f| f.first) {
        all.insert("from".into(), Value::Int(first));
    }
    // Between the change and the first whole copy after it.
    let gaps = m.backups.iter().skip(1).filter_map(|f| {
        let to = f.first.map_or(Value::Null, Value::Int);
        Some(Value::map([("from", Value::Int(f.since? / 1000)), ("to", to)]))
    });
    all.insert("gaps".into(), Value::List(gaps.collect()));
    Value::Map(all)
}
/// What the weekly test says: `never`, `good`, `failed` or `not known`, and when it was last good.
fn backup_tested(s: &Subject, m: &mut Memory) -> Value {
    if s.object.spec.get("backup.to").is_none_or(|t| *t == Value::Null) {
        return Value::Null;
    }
    let run = child(s, "Job", &backup_test(&s.object)).and_then(|j| j.status.get("lastRun"));
    let text = |k: &str| run.and_then(|r| r.get(k)).and_then(Value::as_text).unwrap_or_default();
    if text("state") == "Succeeded" {
        m.tested = run.and_then(|r| r.get("endedAt")).and_then(Value::as_int).or(m.tested);
    }
    let failed = matches!(text("state"), "Failed" | "Unknown");
    let word = match text("state") {
        "Failed" => "failed",
        "Unknown" => "not known",
        _ => m.tested.map_or("never", |_| "good"),
    };
    let mut all = Map::from([("word".to_owned(), Value::text(word))]);
    if let Some(t) = m.tested {
        all.insert("lastGood".into(), Value::Int(t));
    }
    if failed {
        all.insert("text".into(), Value::text(text("text")));
    }
    Value::Map(all)
}

/// The database that this one begins with, if the core lets us have it.
fn source(s: &Subject) -> Option<&Object> {
    let (label, _) = from(&s.object)?.ok()?;
    s.used.get(&label).filter(|o| o.kind == "Postgres")
}
fn consent(s: &Subject, label: &str) -> String {
    let me = s.object.label();
    format!("{label} is not there, or does not list {me} in its `access` as `restore`")
}
/// Whether the old one is closed for us, and nobody writes to it any more.
fn closed(s: &Subject) -> bool {
    source(s).is_some_and(|old| {
        old.status.get("closed").and_then(Value::as_bool) == Some(true)
            && moved(old) == Some(s.object.label().as_str())
    })
}
/// The last copy, as the agent tells it, if it is the one that we want.
fn copy_of<'a>(s: &'a Subject, m: &Memory) -> Option<&'a Value> {
    let Some(Reading::Found { values, .. }) = &s.reading else { return None };
    values.get("copy").filter(|c| c.get("number").and_then(Value::as_int) == Some(m.copy))
}
/// For `status.copy`. The engine of the old one reads the word, and opens it again after a failure.
fn copy_status(s: &Subject, m: &Memory) -> Value {
    if !copies(&s.object) {
        return Value::Null;
    }
    let copy = copy_of(s, m);
    let text = |k: &str| copy.and_then(|c| c.get(k)).and_then(Value::as_text).unwrap_or_default();
    let word = match text("word") {
        _ if m.copied => "done",
        "" => "waiting",
        "running" => "running",
        "good" if m.real => "good",
        "good" => "rehearsed",
        _ => "failed",
    };
    let mut all = Map::from([("word".to_owned(), Value::text(word)), ("real".into(), m.real.into())]);
    if let Some(c) = copy {
        for k in ["text", "bytes", "seconds"] {
            all.insert(k.into(), c.get(k).cloned().unwrap_or_default());
        }
    }
    Value::Map(all)
}
/// Copies the living database: first as a rehearsal, and again when the old one is closed. `None`: it is done.
fn copying(s: &Subject, m: &mut Memory, values: &Value) -> Option<Step> {
    let Some(at) = values.get("copying").and_then(Value::as_int) else {
        // The mark is gone, so the last step has worked.
        m.copied = true;
        return None;
    };
    let old = source(s).map_or_else(|| "the old one".to_owned(), Object::label);
    if given(s, m, values, at) {
        return Some(half(s, m, at, &old));
    }
    // A person had given it up, and the empty one is there. Nobody has a login for that.
    (m.finished, m.given_at) = (0, None);
    let again = |m: &mut Memory| {
        (m.copy, m.real) = (m.copy + 1, closed(s));
        renew(s, m.copy)
    };
    if at != m.copy {
        return Some(renew(s, m.copy));
    }
    let Some(copy) = copy_of(s, m) else {
        if m.ordered == m.copy {
            // The agent has forgotten it, because it started anew. Half a copy is of no use.
            return Some(again(m));
        }
        if m.real && !closed(s) {
            return Some(again(m));
        }
        m.ordered = m.copy;
        let mut c = call(format!("copy {}", m.copy), Effect::Change, Again::Harmless, s);
        c.request = Value::map([("number", Value::Int(m.copy)), ("real", m.real.into())]);
        return Some(Step::Call(c));
    };
    let text = |k: &str| copy.get(k).and_then(Value::as_text).unwrap_or_default();
    Some(match (text("word"), m.real, closed(s)) {
        ("running", ..) => wait(5, format!("copies {old}")),
        ("good", true, true) => {
            let mut c = call("finish-copy", Effect::Change, Again::Harmless, s);
            c.request = Value::map([("number", Value::Int(m.copy))]);
            Step::Call(c)
        }
        // The old one was closed after the rehearsal, or opened again before we were done.
        ("good", false, true) => again(m),
        ("good", ..) => wait(
            15,
            format!(
                "the rehearsal was good: {}, in {} s. To move for good, write `movedTo: {}` into {old}",
                text("text"),
                copy.get("seconds").and_then(Value::as_int).unwrap_or_default(),
                s.object.label()
            ),
        ),
        _ if answered(s, "CopyFailed", "again") => again(m),
        (_, real, _) => Step::Ask {
            code: "CopyFailed".into(),
            question: format!(
                "The copy of {old} did not succeed: {}. {} Try it again?",
                text("text"),
                if real { "The old one is opened again." } else { "The old one was not touched." }
            ),
            answers: vec!["again".into()],
        },
    })
}
/// Whether programs may have written into a database that still has the mark of an unfinished copy. We open a login only
/// after the copy. An engine of a release before 2026-12-23 does not know the mark: it takes the half copy for its own
/// database and gives it to programs.
fn given(s: &Subject, m: &Memory, values: &Value, at: i64) -> bool {
    let open = |n: String| values.get("roles").and_then(|r| r.as_map()?.get(&n)?.get("login")?.as_bool());
    let logins = ACCESS.iter().flat_map(|a| [login(&s.object, a, 1), login(&s.object, a, 2)]);
    logins.into_iter().any(|n| open(n) == Some(true)) || m.finished > 0 && at != m.copy
}
/// Nobody but a person can say what such a database is worth.
fn half(s: &Subject, m: &mut Memory, at: i64, old: &str) -> Step {
    if answered(s, "HalfCopy", "keep") {
        m.given_up = 0;
        let mut c = call("finish-copy", Effect::Change, Again::Harmless, s);
        c.request = Value::map([("number", Value::Int(at))]);
        return Step::Call(c);
    }
    if answered(s, "HalfCopy", "again") {
        (m.copy, m.real) = (m.copy.max(at + 1), closed(s));
        m.given_up = m.copy;
    }
    if m.given_up > 0 && m.given_up == m.copy && at != m.copy {
        let Step::Call(mut c) = renew(s, m.copy) else { unreachable!("it is a call") };
        c.effect = Effect::Delete;
        c.loss = Loss::Named(format!(
            "the whole database {}, with everything that programs have written into it since an earlier release gave it \
             to them",
            database(&s.object)
        ));
        return Step::Call(c);
    }
    Step::Ask {
        code: "HalfCopy".into(),
        question: format!(
            "{} was not yet a whole copy of {old} when an earlier release of kermanich gave it to programs. What they have \
             written since then is only here, and a part of {old} may be missing. `keep` goes on with it as it is. \
             `again` throws it away and copies {old} anew, and somebody has to sign that",
            s.object.label()
        ),
        answers: vec!["keep".into(), "again".into()],
    }
}
/// Nothing is lost with a copy that nobody was ever given. The server looks once more itself, right before it drops it.
fn renew(s: &Subject, number: i64) -> Step {
    let mut c = call(format!("renew {number}"), Effect::Change, Again::Harmless, s);
    c.request = Value::map([("number", Value::Int(number))]);
    Step::Call(c)
}
/// The old one: closes it when another one copies it for good, and opens it again if that fails.
fn moving(s: &Subject, values: &Value) -> Option<Step> {
    let is = values.get("closed").and_then(Value::as_bool) == Some(true);
    let to = moved(&s.object);
    let new = to.and_then(|t| s.used.get(t)).filter(|n| n.kind == "Postgres");
    let failed = new.is_some_and(|n| {
        n.status.get("copy.word").and_then(Value::as_text) == Some("failed")
            && n.status.get("copy.real").and_then(Value::as_bool) == Some(true)
    });
    match (is, to) {
        (true, None) => Some(harmless("open", s)),
        (true, _) if failed => Some(harmless("open", s)),
        // Also if the other one cannot be seen: that is no reason to open it.
        (true, _) => None,
        (false, Some(to)) if new.is_some() && !failed => {
            let mut c = call("close", Effect::Change, Again::Harmless, s);
            c.request = Value::map([("to", Value::text(to))]);
            Some(Step::Call(c))
        }
        (false, _) => None,
    }
}
/// What `create-database` has to know to begin with the state of another database. `None`: with an empty one.
fn begin_with(s: &Subject, m: &Memory) -> Result<Option<Value>, String> {
    // It is read once. A database that was lost later begins empty, and a person has agreed to that.
    let Some(from) = from(&s.object).filter(|_| m.system.is_none() && !m.making) else { return Ok(None) };
    let (label, at) = from?;
    let Some(at) = at else {
        let old = source(s).ok_or_else(|| consent(s, &label))?;
        // It takes the login that only reads.
        let ready = old.engine_state.get("finished").and_then(Value::as_int).is_some_and(|g| g > 0);
        return if ready { Ok(None) } else { Err(format!("{label} is not ready yet")) };
    };
    // Both are written the same way, so the later one is also the greater text.
    if at != NEWEST && at > crate::agent::backup::moment(s.now / 1000) {
        return Err(format!("{at} lies in the future"));
    }
    let of = source(s).ok_or_else(|| consent(s, &label))?;
    folders(&of.engine_state).map_err(|why| format!("{label}: {why}"))?;
    if of.spec.get("backup.to").is_none_or(|t| *t == Value::Null) {
        return Err(format!("{label} has no backup"));
    }
    let system = of.engine_state.get("system").and_then(Value::as_text);
    let system = system.ok_or_else(|| format!("{label} was never made, so it has no backup"))?;
    Ok(Some(Value::map([
        ("system", Value::text(system)),
        ("at", at.into()),
        ("name", of.name.as_str().into()),
        ("id", of.id.as_str().into()),
    ])))
}

/// The complete list of children for the generations that are in use.
fn children(s: &Subject, m: &Memory) -> Vec<Child> {
    let o = &s.object;
    let mut all = match &m.image {
        _ if external(o) => vec![],
        Some(image) if production(o) => production_children(
            o,
            // The weekly test may run where only the image of this release is. It reads what an older one wrote.
            [image, m.newest.as_deref().unwrap_or(image)],
            &host(s),
            m.system.as_deref(),
            // Only until it is born. Then it no longer needs the backup of another one.
            &m.backups,
            match &m.restoring {
                Some((at, _)) => Some((o, at.clone())),
                None => source(s).filter(|_| m.system.is_none()).and_then(|old| match from(o) {
                    Some(Ok((_, Some(at)))) => Some((old, at)),
                    _ => None,
                }),
            },
            source(s).filter(|_| !m.copied && copies(o)).map(|old| (old, host_of(s, old))),
        ),
        _ => server_children(o),
    };
    if m.rotating() && m.finished > 0 {
        all.extend(login_children(o, m.finished));
    }
    all.extend(login_children(o, m.generation));
    all
}
/// The core leaves `processors` out of the pod of a part that was made without it, and during an upgrade out of every
/// pod: the word alone would restart the only copy, and the programs of the release before cannot read it. So a part
/// without it is as wanted.
fn as_the_core_keeps_it(want: &Value, there: &Value) -> Value {
    let mut want = want.clone();
    if there.get("pod.processors").and_then(Value::as_list).is_none_or(|l| l.is_empty())
        && let Value::Map(spec) = &mut want
        && let Some(Value::Map(pod)) = spec.get_mut("pod")
    {
        pod.remove("processors");
    }
    want
}
/// True when the core has exactly these children, defaults aside.
fn have(s: &Subject, want: &[Child]) -> bool {
    let full = |kind: &str, spec: &Value| kermanich_types::get(kind).and_then(|d| d.check(spec).ok());
    let same = want.iter().all(|w| {
        child(s, &w.kind, &w.name).is_some_and(|c| {
            let w = Child { spec: as_the_core_keeps_it(&w.spec, &c.spec), ..w.clone() };
            c.spec == w.spec || full(&w.kind, &w.spec) == full(&w.kind, &c.spec)
        })
    });
    same && s.children.iter().filter(|c| c.state == State::Wanted).count() == want.len()
}
fn not_ready(s: &Subject) -> Option<Step> {
    // The test of the backup never holds up the database. Nor does what it no longer needs, such as old passwords that
    // wait for a signature: the core shows that question by itself.
    let c = s.children.iter().find(|c| c.state == State::Wanted && !c.is_ready() && c.kind != "Job")?;
    let why = c.condition("Ready").filter(|r| r.answer != Answer::Yes).map_or("", |r| &r.text);
    Some(wait(2, format!("{} is not ready. {why}", c.label()).trim_end().to_owned()))
}

fn wanted(s: &Subject, m: &mut Memory, connection: &mut Option<Connection>) -> Step {
    let o = &s.object;
    // Users keep their connection whatever happens below.
    if m.finished > 0 {
        *connection = connect(s, m, m.finished);
    }
    if production(o) && m.image.is_none() {
        return wait(60, "this engine has no image for the class production");
    }
    if copies(o) && m.copy == 0 {
        (m.copy, m.real) = (1, closed(s));
    }
    let begin = if production(o) && s.handle.is_none() { begin_with(s, m) } else { Ok(None) };
    let begin = match begin {
        Ok(b) => b,
        // Before the first child, so nothing is made that would be empty.
        Err(why) => return wait(30, why),
    };
    let want = children(s, m);
    if !have(s, &want) {
        return Step::Children(want);
    }
    // The copy itself knows better than its machine why it is not ready.
    if let (true, Some(_), Some(Reading::CannotTell { why })) = (production(o), &s.handle, &s.reading) {
        return wait(5, why.clone());
    }
    if let Some(step) = not_ready(s) {
        return match (step, m.update(o)) {
            // The machine that it runs on now may never have had the old image.
            (Step::Wait { seconds, why }, Some(u)) => {
                wait(seconds, format!("{why}. If its image is missing: {u}"))
            }
            (step, _) => step,
        };
    }
    let values = match (&s.handle, &s.reading) {
        (None, _) => {
            let mut c = call("create-database", Effect::Create, Again::Name, s);
            if let Value::Map(r) = &mut c.request {
                r.extend(begin.map(|from| ("from".into(), from)));
                if copies(o) && !m.copied {
                    r.insert("copying".into(), Value::Int(m.copy));
                }
            }
            return Step::Call(c);
        }
        (_, None) => return wait(1, "it was not read yet"),
        (_, Some(Reading::CannotTell { why })) => return wait(10, why.clone()),
        (Some(h), Some(Reading::NotFound)) => {
            if m.recreate && !external(o) {
                m.making = true;
                return Step::Call(call("create-database", Effect::Create, Again::Name, s));
            }
            if let Some((at, since)) = &m.restoring {
                if s.now as i64 - since > TRIES {
                    return Step::Ask {
                        code: "RestoreFailed".into(),
                        question: format!(
                            "The restore of {h} did not succeed for an hour. `kermanich logs StatefulService/{}` \
                             says why. `from-backup` tries it again, also with an earlier moment. `recreate` makes \
                             an empty database",
                            server(o)
                        ),
                        answers: vec!["from-backup".into(), "recreate".into()],
                    };
                }
                // No `Create`: what comes is not empty, and the object knows its handle.
                let mut c = call("restore-database", Effect::Change, Again::Harmless, s);
                if let Value::Map(r) = &mut c.request {
                    let from = [
                        ("system", Value::text(m.system.clone().unwrap_or_default())),
                        ("at", at.as_str().into()),
                    ];
                    r.insert("from".into(), Value::map(from));
                }
                return Step::Call(c);
            }
            let first = m.backups.iter().find_map(|f| f.first).and_then(|t| u64::try_from(t).ok());
            let first = first.filter(|_| production(o) && m.system.is_some());
            let (ways, answers) = match first {
                _ if external(o) => ("Restore it under this name".to_owned(), vec!["wait"]),
                Some(t) => (
                    format!(
                        "`from-backup` brings back the newest state that arrived in its backups, and \
                         `from-backup@<moment>` an earlier one, such as 2026-12-22T14:20:00Z, back to {}. What was \
                         written after that is lost. `recreate` makes an empty one",
                        crate::agent::backup::moment(t)
                    ),
                    vec!["wait", "from-backup", "recreate"],
                ),
                None => {
                    ("Restore it under this name, or agree to an empty one".into(), vec!["wait", "recreate"])
                }
            };
            return Step::Ask {
                code: "Missing".into(),
                question: format!("The database {h} existed and is gone, with everything in it. {ways}."),
                answers: answers.into_iter().map(str::to_owned).collect(),
            };
        }
        (_, Some(Reading::Found { values, .. })) => values,
    };
    m.recreate = false;
    if production(o) {
        let is = |k: &str| values.get(k).and_then(Value::as_text).map(str::to_owned);
        if m.making || m.system.is_none() {
            m.system = is("server");
        }
        if m.system != is("server") {
            return wait(
                30,
                "another database lies on the disk of this one. Nothing is changed until the right disk is back",
            );
        }
        m.ca = is("ca").or(m.ca.take());
    }
    if m.restoring.take().is_some() {
        m.made += 1;
        // The passwords in the backup are of another day than those in the store, and somebody may have seen them.
        if m.rotating() { m.again = true } else { m.generation += 1 }
    }
    if m.making {
        // The empty one is there now. The answer stays with the object, so this counts only once.
        (m.making, m.made) = (false, m.made + 1);
    }
    if !external(o) && values.get("ours").and_then(Value::as_bool) != Some(true) {
        // In a test environment the disk began as a copy of the one that was captured, and says so itself.
        if m.adopt || values.get("captured").and_then(Value::as_bool) == Some(true) {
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
    if !external(o) && !production(o) {
        if let Some(step) = moving(s, values) {
            return step;
        }
        if values.get("closed").and_then(Value::as_bool) == Some(true) {
            // Nobody can log in, so there is nothing else to do for them.
            return Step::Settled { recheck_seconds: 15 };
        }
    }
    let role = |name: String| values.get("roles").and_then(|r| r.as_map()).and_then(|r| r.get(&name));
    let logins = |g: i64| ACCESS.map(|a| login(o, a, g));
    let names = ACCESS.map(|a| group(o, a)).into_iter().chain(logins(1)).chain(logins(2));
    // Those on the copy of a captured disk are there, and still have the mark of the other object.
    let ours = |n: String| role(n).and_then(|r| r.get("ours")).and_then(Value::as_bool) == Some(true);
    if names.into_iter().any(|n| role(n.clone()).is_none() || s.copied_from.is_some() && !ours(n)) {
        return harmless("create-roles", s);
    }
    if values.get("grants").and_then(Value::as_int) != Some(GRANTS) {
        return harmless("grant", s);
    }
    if copies(o)
        && !m.copied
        && let Some(step) = copying(s, m, values)
    {
        // Thrown away with a signature: the logins of before open nothing any more.
        if m.finished == 0 {
            *connection = None;
        }
        return step;
    }
    // The login of the old one is no longer needed.
    let want = children(s, m);
    if !have(s, &want) {
        return Step::Children(want);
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
    *connection = connect(s, m, m.generation);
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
        let want = children(s, m);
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

/// The definition names the same ones under `gives`.
fn keys(host: &str, port: i64, db: String, user: String, password: Value) -> [(&'static str, Value); 6] {
    let uri = format!("postgresql://{user}@{host}:{port}/{db}");
    [
        ("host", host.into()),
        ("port", Value::Int(port)),
        ("database", db.into()),
        ("username", user.into()),
        ("password", password),
        ("uri", uri.into()),
    ]
}
/// What programs get. The password is a reference, so `uri` has to be without it.
fn connect(s: &Subject, m: &Memory, generation: i64) -> Option<Connection> {
    let o = &s.object;
    let (host, port) = if external(o) {
        let host = o.spec.get("external.host").and_then(Value::as_text)?;
        (host.to_owned(), o.spec.get("external.port").and_then(Value::as_int).unwrap_or(5432))
    } else {
        (host(s), 5432)
    };
    let mut roles = BTreeMap::new();
    for a in ACCESS {
        // The object and not its value, which may be that of a capture. The core knows which one it gives.
        let its = child(s, "Secret", &secret(o, a, generation)).filter(|c| version_of(c).is_some())?;
        let version = u64::try_from(its.status.get("version")?.as_int()?).ok()?;
        let (user, db) = (login(o, a, generation), database(o));
        let password = Value::Secret { secret: its.id.clone(), version, key: "password".into() };
        let keys = keys(&host, port, db, user, password);
        let mut keys: BTreeMap<String, Value> = keys.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        if production(o) {
            // Without it programs could not tell the server from a stranger, so nothing is given out.
            keys.insert("ca".into(), Value::text(m.ca.clone()?));
        }
        roles.insert(a.to_owned(), keys);
    }
    Some(Connection { roles, default_role: "app".into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kermanich_model::{Condition, Id, Origin};

    const IMAGE: &str = "example.com/postgres@sha256:00";
    fn object(kind: &str, name: &str, spec: Value) -> Object {
        Object {
            id: Id::fresh(),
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
            conditions: vec![],
            revision: 1,
            created: 0,
        }
    }
    fn with_ready(mut o: Object, answer: Answer) -> Object {
        o.set_condition(Condition {
            name: "Ready".into(),
            answer,
            reason: "Test".into(),
            text: "its check is bad".into(),
            fix: String::new(),
            since: 0,
        });
        o
    }
    /// A production database whose children are as wanted.
    fn subject(reading: Option<Reading>, ready: Answer) -> Subject {
        let spec = Value::map([("class", Value::text("production")), ("version", "18".into())]);
        let mut s = Subject {
            object: object("Postgres", "orders", spec),
            installation: "laptop".into(),
            namespace_path: "/shop".into(),
            handle: reading.as_ref().map(|_| "orders".into()),
            reading,
            children: vec![],
            used: BTreeMap::new(),
            done: vec![],
            answers: BTreeMap::new(),
            operation: None,
            now: 0,
            cloud: None,
            machine: None,
            copied_from: None,
        };
        let Step::Children(all) = next(&s, Some(IMAGE)).step else { panic!("no children") };
        s.children = all
            .into_iter()
            .map(|c| {
                let answer = if c.kind == "StatefulService" { ready } else { Answer::Yes };
                with_ready(object(&c.kind, &c.name, c.spec), answer)
            })
            .collect();
        s
    }
    fn found(system: &str) -> Option<Reading> {
        let values = [("ours", true.into()), ("server", Value::text(system)), ("ca", "PEM".into())];
        Some(Reading::Found { handle: "orders".into(), values: Value::map(values) })
    }
    /// Lets the engine remember what `next` gave back.
    fn with_access(spec: &Value) -> Value {
        let Value::Map(mut m) = spec.clone() else { panic!() };
        let line = Value::map([("to", Value::text("Postgres/again")), ("role", "restore".into())]);
        m.insert("access".into(), Value::List(vec![line]));
        Value::Map(m)
    }
    fn turn(s: &mut Subject) -> Next {
        let n = next(s, Some(IMAGE));
        s.object.engine_state = n.engine_state.clone();
        n
    }

    #[test]
    fn production_waits_without_an_image_and_keeps_its_own() {
        let mut s = subject(None, Answer::Yes);
        s.children.clear();
        assert!(matches!(next(&s, None).step, Step::Wait { .. }));
        turn(&mut s);
        // A new release brings another image. The database keeps the one it has.
        let n = next(&s, Some("example.com/postgres@sha256:11"));
        assert_eq!(n.engine_state.get("image").and_then(Value::as_text), Some(IMAGE));
        assert!(n.status.get("update").and_then(Value::as_text).unwrap().contains("Postgres/orders update"));
        assert_eq!(turn(&mut s).status.get("update"), Some(&Value::Null));
        assert_eq!(n.status.get("warning").and_then(Value::as_text), Some(ONE_COPY));
    }
    #[test]
    fn an_update_is_an_order_and_the_weekly_test_needs_none() {
        const NEW: &str = "example.com/postgres@sha256:11";
        let mut s = subject(found("1"), Answer::Yes);
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        let Value::Map(spec) = &mut s.object.spec else { panic!() };
        spec.insert("backup".into(), Value::map([("to", to)]));
        let images = |n: &Next| {
            let Step::Children(all) = &n.step else { panic!("{:?}", n.step) };
            let of = |kind: &str, path: &str| {
                let c = all.iter().find(|c| c.kind == kind).unwrap();
                c.spec.get(path).and_then(Value::as_text).unwrap().to_owned()
            };
            (of("StatefulService", "pod.containers.postgres.image"), of("Job", "pod.containers.test.image"))
        };
        turn(&mut s);
        let Value::Map(state) = &mut s.object.engine_state else { panic!() };
        let first = Value::map([("number", Value::Int(1)), ("first", Value::Int(5))]);
        state.insert("backups".into(), Value::List(vec![first]));
        state.insert("system".into(), "1".into());
        let n = next(&s, Some(NEW));
        assert_eq!(images(&n), (IMAGE.into(), NEW.into()));
        s.operation = Some("update".into());
        let n = next(&s, Some(NEW));
        assert_eq!((images(&n), n.status.get("update")), ((NEW.into(), NEW.into()), Some(&Value::Null)));
        // An engine that was built without one takes nothing away.
        assert_eq!(images(&next(&s, None)), (IMAGE.into(), IMAGE.into()));
        // A machine that never had the old one cannot start it.
        let Step::Children(all) = n.step else { panic!() };
        (s.object.engine_state, s.operation) = (n.engine_state, None);
        let put = |all: Vec<Child>| -> Vec<Object> {
            all.iter().map(|c| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::No)).collect()
        };
        (s.children, s.reading) = (put(all), None);
        let waits = |s: &Subject, image| match next(s, Some(image)).step {
            Step::Wait { why, .. } => why,
            step => panic!("{step:?}"),
        };
        assert!(!waits(&s, NEW).contains("update"));
        let Step::Children(all) = next(&s, Some(IMAGE)).step else {
            panic!("the weekly test has another image")
        };
        s.children = put(all);
        let why = waits(&s, IMAGE);
        assert!(why.contains("operate Postgres/orders update"), "{why}");
    }
    #[test]
    fn the_copy_says_itself_why_it_is_not_ready() {
        let why = "the copy is unclear: the disk for its log is empty";
        let s = subject(Some(Reading::CannotTell { why: why.into() }), Answer::No);
        assert!(matches!(next(&s, Some(IMAGE)).step, Step::Wait { why: w, .. } if w == why));
    }
    /// After two rotations within an hour the old passwords can wait for a signature. The database works all the time.
    #[test]
    fn old_passwords_that_wait_do_not_hold_it_up() {
        let mut s = subject(found("1"), Answer::Yes);
        let mut old = with_ready(object("Secret", "orders-app-0", Value::Null), Answer::No);
        old.state = State::Retiring;
        s.children.insert(0, old);
        let step = turn(&mut s).step;
        assert!(matches!(&step, Step::Call(c) if c.step == "create-roles"), "{step:?}");
        // One that is wanted still does.
        let new = s.children.iter_mut().find(|c| c.name == "orders-app-1").unwrap();
        *new = with_ready(new.clone(), Answer::No);
        let step = turn(&mut s).step;
        assert!(matches!(&step, Step::Wait { why, .. } if why.contains("orders-app-1")), "{step:?}");
    }
    /// Empty disks where a database was: a person decides, and only then a new one is made.
    #[test]
    fn empty_disks_are_a_question() {
        let mut s = subject(found("1"), Answer::Yes);
        turn(&mut s);
        s.reading = Some(Reading::NotFound);
        assert!(matches!(turn(&mut s).step, Step::Ask { code, .. } if code == "Missing"));
        s.answers.insert("Missing".into(), "recreate".into());
        assert!(matches!(turn(&mut s).step, Step::Call(c) if c.step == "create-database"));
        // The new one has another number, and that is right this once.
        s.reading = found("2");
        assert!(matches!(turn(&mut s).step, Step::Call(c) if c.step == "create-roles"));
        assert_eq!(s.object.engine_state.get("system").and_then(Value::as_text), Some("2"));
    }
    /// The disk of a test environment began as a copy of a captured one. What has the mark of exactly that object is taken
    /// over without a question, and everything else is still a question.
    #[test]
    fn what_a_capture_brought_is_taken_over() {
        let seen = |ours: bool, captured: bool, roles_ours: bool| {
            let role = Value::map([
                ("login", true.into()),
                ("sessions", Value::Int(0)),
                ("ours", roles_ours.into()),
            ]);
            let o = object("Postgres", "orders", Value::Null);
            let names = ACCESS.iter().flat_map(|a| [group(&o, a), login(&o, a, 1), login(&o, a, 2)]);
            let values = [
                ("ours", ours.into()),
                ("captured", captured.into()),
                ("server", Value::text("1")),
                ("roles", Value::Map(names.map(|n| (n, role.clone())).collect())),
            ];
            Some(Reading::Found { handle: "orders".into(), values: Value::map(values) })
        };
        let step = |reading, from: Option<Id>| {
            let mut s = subject(reading, Answer::Yes);
            s.copied_from = from;
            match turn(&mut s).step {
                Step::Call(c) => c.step,
                Step::Ask { code, .. } => format!("asks {code}"),
                x => format!("{x:?}"),
            }
        };
        let from = Some(Id::from_parts(1, 77));
        assert_eq!(step(seen(false, true, false), from.clone()), "mark");
        assert_eq!(step(seen(true, false, false), from.clone()), "create-roles");
        assert_eq!(step(seen(true, false, true), from.clone()), "grant");
        assert_eq!(step(seen(false, false, false), from), "asks NotOurs");
        assert_eq!(step(seen(false, false, false), None), "asks NotOurs");
    }
    #[test]
    fn marks_of_another_capture_are_not_ours() {
        let mut s = subject(None, Answer::Yes);
        let (from, other) = (Id::from_parts(1, 77), Id::from_parts(1, 78));
        assert_eq!(captured(&mark("laptop", &from, ""), &s), None);
        s.copied_from = Some(from.clone());
        assert_eq!(captured(&mark("laptop", &from, ""), &s), Some(""));
        assert_eq!(captured(&mark("laptop", &from, "copying 3"), &s), Some("copying 3"));
        for other in [mark("laptop", &other, ""), mark("prod", &from, ""), String::new()] {
            assert_eq!(captured(&other, &s), None, "{other}");
        }
    }
    #[test]
    fn another_database_on_the_disk_is_not_touched() {
        let mut s = subject(found("1"), Answer::Yes);
        assert!(matches!(turn(&mut s).step, Step::Call(_)));
        s.reading = found("2");
        assert!(matches!(turn(&mut s).step, Step::Wait { why, .. } if why.contains("another database")));
        assert_eq!(s.object.engine_state.get("system").and_then(Value::as_text), Some("1"));
    }
    #[test]
    fn a_database_begins_with_the_backup_of_another_one() {
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        let production = ("class", Value::text("production"));
        let backup = Value::map([production.clone(), ("backup", Value::map([("to", to)]))]);
        let mut s = subject(None, Answer::Yes);
        s.object.name = "again".into();
        s.children.clear();
        s.object.spec =
            Value::map([production.clone(), ("from", Value::text("Postgres/orders@2026-12-22T14:20:00Z"))]);
        // Nothing is made while the other one is not there or does not agree: it would be empty.
        let waits = |s: &mut Subject, what: &str| {
            let step = turn(s).step;
            assert!(matches!(&step, Step::Wait { why, .. } if why.contains(what)), "{what}: {step:?}");
        };
        waits(&mut s, "in the future");
        s.now = 1_798_000_000_000;
        waits(&mut s, "as `restore`");
        let mut old = object("Postgres", "orders", Value::map([production]));
        s.used.insert("Postgres/orders".into(), old.clone());
        waits(&mut s, "has no backup");
        old.spec = backup;
        s.used.insert("Postgres/orders".into(), old.clone());
        waits(&mut s, "was never made");
        old.engine_state = Value::map([("system", Value::text("42"))]);
        s.used.insert("Postgres/orders".into(), old.clone());
        let become_ready = |s: &mut Subject| {
            let Step::Children(all) = turn(s).step else { panic!("no children") };
            let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
            s.children = all.iter().map(good).collect();
            let set = all.iter().find(|c| c.kind == "StatefulService").unwrap();
            format!("{:?}", set.spec)
        };
        let set = become_ready(&mut s);
        assert!(set.contains("KERMANICH_SOURCE_BUCKET") && set.contains("Secret/orders-pg-backup"), "{set}");
        let Step::Call(c) = turn(&mut s).step else { panic!("no call") };
        assert_eq!(c.request.get("from.system"), Some(&Value::text("42")));
        assert_eq!(c.request.get("from.at"), Some(&Value::text("2026-12-22 14:20:00+00")));
        // Once it is born, the other one may go.
        (s.handle, s.reading) = (Some("again".into()), found("42"));
        s.used.clear();
        turn(&mut s);
        let set = become_ready(&mut s);
        assert!(!set.contains("SOURCE") && !set.contains("orders-pg-backup"), "{set}");
        assert!(matches!(turn(&mut s).step, Step::Call(c) if c.step == "create-roles"));
        // Lost later: a person agrees to an empty one, and it is not restored a second time.
        s.reading = Some(Reading::NotFound);
        s.answers.insert("Missing".into(), "recreate".into());
        let Step::Call(c) = turn(&mut s).step else { panic!("no call") };
        assert!(c.step == "create-database" && c.request.get("from").is_none());
    }
    /// The core shows a deleted database as `past`. Its key belongs to nobody any more, so the new one has a `Secret` that
    /// leads to it, until it is born. In the old folder nothing but reading happens: the place for its own backups is
    /// another one.
    #[test]
    fn a_deleted_database_is_only_read() {
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        let mut old = object("Postgres", "orders", Value::Null);
        old.spec = with_access(&Value::map([
            ("class", Value::text("production")),
            ("backup", Value::map([("to", to.clone())])),
        ]));
        old.state = State::Retiring;
        let folder = |n: i64| {
            let all = [("number", n), ("first", 1_700_000_000 + n), ("last", 1_700_000_100 + n)];
            Value::map(all.map(|(k, v)| (k, Value::Int(v))))
        };
        old.engine_state = Value::map([
            ("system", Value::text("42")),
            ("past", true.into()),
            ("backups", Value::List(vec![folder(1), folder(2)])),
        ]);
        let label = format!("Postgres/{}", old.id);
        let mut s = subject(None, Answer::Yes);
        s.children.clear();
        s.object.id = Id::from_parts(1, 77);
        s.object.name = "again".into();
        s.object.spec = Value::map([
            ("class", Value::text("production")),
            ("from", Value::text(format!("{label}@newest"))),
            ("backup", Value::map([("to", to)])),
        ]);
        s.used.insert(label, old.clone());
        let Step::Children(all) = turn(&mut s).step else { panic!("no children") };
        let source = format!("again-pg-source-{}-2", s.object.id.short());
        let find = |n: &str| all.iter().find(|c| c.name == n).unwrap_or_else(|| panic!("{n}: {all:?}"));
        assert_eq!(find(&source).spec.get("onLoss"), Some(&Value::text("reissue")), "nothing goes with it");
        assert!(find(&source).spec.get("loses").is_none());
        find(&backup_key(&s.object, 1));
        let set = format!("{:?}", all.iter().find(|c| c.kind == "StatefulService").unwrap().spec);
        assert!(set.contains(&format!("Secret/{source}")) && !set.contains("orders-pg-backup"), "{set}");
        assert!(set.contains(&format!("{}-2", old.id)) && set.contains(&s.object.id.to_string()), "{set}");
        // What it reads with is the login that only reads. The other one is for its own folder.
        assert!(set.contains("Secret/reader") && set.contains("Secret/login"), "{set}");
        let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
        s.children = all.iter().map(good).collect();
        (s.handle, s.reading) = (Some("again".into()), found("42"));
        s.used.clear();
        let Step::Children(all) = turn(&mut s).step else { panic!("no children") };
        assert!(all.iter().all(|c| !c.name.contains("-source-")), "it is born: {all:?}");
    }
    #[test]
    fn an_image_of_another_major_version_is_never_offered() {
        const OLD: &str = "example.com/earlier@sha256:01";
        for (version, image) in [("18", IMAGE), ("17", OLD)] {
            let mut s = subject(found("42"), Answer::Yes);
            s.object.spec =
                Value::map([("class", Value::text("production")), ("version", Value::text(version))]);
            s.object.engine_state = Value::map([("image", Value::text(OLD))]);
            assert_eq!(turn(&mut s).status.get("update") == Some(&Value::Null), version == "17");
            s.operation = Some("update".into());
            turn(&mut s);
            assert_eq!(s.object.engine_state.get("image").and_then(Value::as_text), Some(image));
        }
    }
    /// Both disks are empty: the same object comes back from its own backups, with a new folder and new passwords.
    #[test]
    fn a_lost_database_comes_back_from_its_own_backups() {
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        let mut s = subject(found("42"), Answer::Yes);
        let backup = Value::map([("to", to)]);
        s.object.spec = Value::map([("class", Value::text("production")), ("backup", backup)]);
        let folder = Value::map([("number", Value::Int(1)), ("first", Value::Int(1_797_000_000))]);
        let state = [
            ("system", Value::text("42")),
            ("finished", Value::Int(1)),
            ("backups", Value::List(vec![folder])),
        ];
        s.object.engine_state = Value::map(state);
        s.now = 1_798_000_000_000;
        let answers = |step: Step| match step {
            Step::Ask { code, answers, .. } => (code, answers.join(" ")),
            x => panic!("{x:?}"),
        };
        let settle = |s: &mut Subject| {
            while let Step::Children(all) = turn(s).step {
                let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
                s.children = all.iter().map(good).collect();
                s.answers.clear();
            }
        };
        settle(&mut s);
        s.reading = Some(Reading::NotFound);
        assert_eq!(answers(turn(&mut s).step), ("Missing".into(), "wait from-backup recreate".into()));
        // Before the first backup there is nothing to bring back, so the question stays.
        s.answers.insert("Missing".into(), "from-backup@2020-01-01T00:00:00Z".into());
        assert_eq!(answers(turn(&mut s).step).0, "Missing");
        s.answers.insert("Missing".into(), "from-backup".into());
        settle(&mut s);
        let set = s.children.iter().find(|c| c.kind == "StatefulService").unwrap();
        let env = set.spec.get("pod.containers.postgres.env").unwrap();
        let of = |k: &str| env.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
        let id = s.object.id.to_string();
        assert!(of("KERMANICH_SOURCE_FOLDER").ends_with(&id), "it reads the old one");
        assert!(of("KERMANICH_BACKUP_FOLDER").ends_with(&format!("{id}-2")), "and writes into a new one");
        assert_eq!(of("KERMANICH_SOURCE_LOGIN"), "/secrets/backup-login");
        assert!(!format!("{:?}", set.spec).contains("Secret/reader"), "that one is not given to the server");
        // The core has forgotten the answer by now. No step makes anything that is empty.
        let Step::Call(c) = turn(&mut s).step else { panic!("no call") };
        assert_eq!((c.step.as_str(), &c.effect), ("restore-database", &Effect::Change));
        assert_eq!(c.request.get("from.at"), Some(&Value::text(NEWEST)));
        s.now += TRIES as u64 + 1;
        assert_eq!(answers(turn(&mut s).step), ("RestoreFailed".into(), "from-backup recreate".into()));
        s.answers.insert("RestoreFailed".into(), "from-backup@2026-12-22T14:20:00Z".into());
        settle(&mut s);
        let Step::Call(c) = turn(&mut s).step else { panic!("no call") };
        assert_eq!(c.request.get("from.at"), Some(&Value::text("2026-12-22 14:20:00+00")));
        assert_eq!(folders(&s.object.engine_state).unwrap().len(), 2, "the second try needs no third folder");
        s.reading = found("42");
        let n = turn(&mut s);
        assert_eq!(n.status.get("dataGeneration"), Some(&Value::Int(2)));
        assert_eq!(n.status.get("passwords"), Some(&Value::Int(2)));
        settle(&mut s);
        assert!(!format!("{:?}", s.children).contains("KERMANICH_SOURCE_LOGIN"));
        // Lost once more: it is a new question.
        s.reading = Some(Reading::NotFound);
        assert_eq!(answers(turn(&mut s).step).0, "Missing");
    }
    #[test]
    fn a_backup_is_good_only_with_its_key_in_a_safe_place() {
        let mut s = subject(found("42"), Answer::Yes);
        let word = |s: &Subject| {
            let b = backup_status(s, &mut Memory::of(&s.object.engine_state));
            b.get("word").and_then(Value::as_text).unwrap().to_owned()
        };
        let Some(Reading::Found { values: Value::Map(all), .. }) = &mut s.reading else { panic!() };
        all.insert("backups".into(), Value::map([("word", Value::text("good"))]));
        assert_eq!(word(&s), "good", "a core that says nothing about it is an older one");
        for (answer, want) in [(Answer::No, "never"), (Answer::Yes, "good")] {
            let mut key = with_ready(object("Secret", &backup_key(&s.object, 1), Value::Null), answer);
            key.conditions[0].name = "BackedUp".into();
            s.children.push(key);
            assert_eq!(word(&s), want);
            s.children.pop();
        }
    }
    /// The old folder and its key stay as long as a moment in the window needs them, and a restore takes the
    /// folder that holds its moment.
    #[test]
    fn a_new_key_begins_a_new_folder() {
        const DAY: i64 = 86_400;
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        let backup = Value::map([("to", to), ("days", Value::Int(14))]);
        let mut s = subject(found("42"), Answer::Yes);
        s.object.spec = Value::map([("class", Value::text("production")), ("backup", backup)]);
        s.object.engine_state = Value::map([("system", Value::text("42"))]);
        let id = s.object.id.to_string();
        let begin: i64 = 1_800_000_000;
        // `first`: the first moment that the agent finds in the folder that it uses.
        let at = |s: &mut Subject, day: i64, folder: &str, first: Option<i64>| {
            s.now = u64::try_from((begin + day * DAY) * 1000).unwrap();
            let mut b = vec![("folder", Value::text(folder)), ("word", Value::text("good"))];
            b.extend(first.map(|d| ("from", Value::Int(begin + d * DAY))));
            let Some(Reading::Found { values: Value::Map(all), .. }) = &mut s.reading else { panic!() };
            all.insert("backups".into(), Value::map(b));
            turn(s).status.get("backup").cloned().unwrap()
        };
        let place = |s: &Subject| {
            let all = children(s, &Memory::of(&s.object.engine_state));
            let keys = all.iter().filter(|c| c.name.contains("-backup")).map(|c| c.name.clone());
            let of = |kind: &str| format!("{:?}", all.iter().find(|c| c.kind == kind).unwrap().spec);
            (keys.collect::<Vec<_>>().join(" "), of("StatefulService"), of("Job"))
        };
        at(&mut s, 20, &id, Some(3));
        let one = format!("orders-pg-backup-{}", s.object.id.short());
        let two = format!("{one}-2");
        assert_eq!(place(&s).0, one);
        s.operation = Some("new-backup-key".into());
        at(&mut s, 21, &id, Some(4));
        s.operation = None;
        // The question before a key goes names the folder that nobody can read then.
        let all = children(&s, &Memory::of(&s.object.engine_state));
        let key = all.iter().find(|c| c.name == two).unwrap();
        let loses = key.spec.get("loses").and_then(Value::as_text).unwrap();
        assert!(loses.contains(&format!("bucket b at s3.example.com, folder {id}-2,")), "{loses}");
        let (keys, set, test) = place(&s);
        assert_eq!(keys, format!("{one} {two}"));
        assert!(set.contains(&format!("Secret/{two}")) && set.contains(&format!("{id}-2")), "{set}");
        assert!(!test.contains(&two), "nothing is there yet that could be tested");
        // The agent still speaks of the old folder: that is not the first backup in the new one.
        let status = at(&mut s, 21, &id, Some(4));
        assert_eq!(status.get("word"), Some(&Value::text("never")));
        assert_eq!(status.get("from"), Some(&Value::Int(begin + 4 * DAY)));
        let status = at(&mut s, 23, &format!("{id}-2"), Some(22));
        assert_eq!(status.get("word"), Some(&Value::text("good")));
        assert_eq!(status.get("from"), Some(&Value::Int(begin + 4 * DAY)), "the old folder is still there");
        let gap = Value::map([("from", Value::Int(begin + 21 * DAY)), ("to", Value::Int(begin + 22 * DAY))]);
        assert_eq!(status.get("gaps"), Some(&Value::List(vec![gap])));
        assert!(place(&s).2.contains(&two));
        let mut new = subject(None, Answer::Yes);
        new.object.name = "again".into();
        new.object.engine_state = Value::map([("image", Value::text(IMAGE))]);
        s.object.spec = with_access(&s.object.spec);
        let mut takes = |at: &str| {
            let from = Value::text(format!("Postgres/orders@{at}"));
            new.object.spec = Value::map([("class", Value::text("production")), ("from", from)]);
            new.used.insert("Postgres/orders".into(), s.object.clone());
            let all = children(&new, &Memory::of(&new.object.engine_state));
            format!("{:?}", all.iter().find(|c| c.kind == "StatefulService").unwrap().spec)
        };
        // Day 10 and day 22.5.
        assert!(!takes("2027-01-25T08:00:00Z").contains(&two));
        assert!(takes("2027-02-06T20:00:00Z").contains(&two));
        assert!(takes("newest").contains(&two));
        at(&mut s, 36, &format!("{id}-2"), Some(22));
        assert_eq!(place(&s).0, format!("{one} {two}"));
        let status = at(&mut s, 37, &format!("{id}-2"), Some(22));
        assert_eq!(status.get("from"), Some(&Value::Int(begin + 22 * DAY)));
        assert_eq!(place(&s).0, two, "nobody needs the old one any more");
    }
    /// An engine of the release before knows no copies: it saw our mark, took the half copy for its own database, gave
    /// logins to programs, and left out of the memory what it does not know. What they have written is in no other place.
    #[test]
    fn a_copy_that_programs_have_got_is_never_thrown_away() {
        let mut s = subject(None, Answer::Yes);
        s.object.name = "again".into();
        s.children.clear();
        let production = ("class", Value::text("production"));
        s.object.spec = Value::map([production, ("from", Value::text("Postgres/orders"))]);
        let mut old = object("Postgres", "orders", Value::map([("class", Value::text("dev"))]));
        old.engine_state = Value::map([("finished", Value::Int(1))]);
        s.used.insert("Postgres/orders".into(), old);
        // All that the older engine writes down.
        s.object.engine_state = Value::map([
            ("generation", Value::Int(1)),
            ("finished", Value::Int(1)),
            ("image", Value::text("i")),
            ("system", Value::text("1")),
            ("ca", "PEM".into()),
        ]);
        let mut roles = Map::new();
        for a in ACCESS {
            for r in [group(&s.object, a), login(&s.object, a, 1), login(&s.object, a, 2)] {
                roles.insert(r, Value::map([("login", true.into()), ("sessions", Value::Int(3))]));
            }
        }
        let values = [
            ("ours", true.into()),
            ("server", Value::text("1")),
            ("ca", "PEM".into()),
            ("grants", Value::Int(GRANTS)),
            ("roles", Value::Map(roles)),
            ("copying", Value::Int(2)),
        ];
        s.handle = Some("again".into());
        s.reading = Some(Reading::Found { handle: "again".into(), values: Value::map(values) });
        for _ in 0..5 {
            match turn(&mut s).step {
                Step::Children(all) => {
                    let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
                    s.children = all.iter().map(good).collect();
                }
                Step::Call(c) => assert!(!c.step.starts_with("renew"), "it drops the database: {c:?}"),
                _ => {}
            }
        }
    }
    /// The same, and a person decides. Only the way that drops something needs a signature.
    #[test]
    fn a_person_decides_about_a_copy_that_programs_have_got() {
        for (mark, answer) in [(1, "keep"), (2, "keep"), (1, "again"), (2, "again")] {
            let mut s = subject(None, Answer::Yes);
            s.object.name = "again".into();
            s.children.clear();
            let production = ("class", Value::text("production"));
            s.object.spec = Value::map([production, ("from", Value::text("Postgres/orders"))]);
            let mut old = object("Postgres", "orders", Value::map([("class", Value::text("dev"))]));
            old.engine_state = Value::map([("finished", Value::Int(1))]);
            s.used.insert("Postgres/orders".into(), old);
            s.object.engine_state = Value::map([
                ("generation", Value::Int(1)),
                ("finished", Value::Int(1)),
                ("image", Value::text(IMAGE)),
                ("system", Value::text("1")),
                ("ca", "PEM".into()),
            ]);
            let server = |s: &mut Subject, mark: Option<i64>, open: bool| {
                let mut roles = Map::new();
                for a in ACCESS {
                    let one = |yes: bool| Value::map([("login", yes.into())]);
                    roles.insert(group(&s.object, a), one(false));
                    roles.insert(login(&s.object, a, 1), one(open));
                    roles.insert(login(&s.object, a, 2), one(false));
                }
                let values = [
                    ("ours", true.into()),
                    ("server", Value::text("1")),
                    ("ca", "PEM".into()),
                    ("grants", Value::Int(GRANTS)),
                    ("roles", Value::Map(roles)),
                    ("copying", mark.map_or(Value::Null, Value::Int)),
                ];
                s.handle = Some("again".into());
                s.reading = Some(Reading::Found { handle: "again".into(), values: Value::map(values) });
            };
            server(&mut s, Some(mark), true);
            let Step::Children(all) = turn(&mut s).step else { panic!("no children") };
            let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
            s.children = all.iter().map(good).collect();
            s.children.iter_mut().for_each(|c| c.status = Value::map([("version", Value::Int(1))]));
            let n = turn(&mut s);
            assert!(matches!(&n.step, Step::Ask { code, .. } if code == "HalfCopy"), "{:?}", n.step);
            assert!(n.connection.is_some(), "programs go on meanwhile");
            s.answers.insert("HalfCopy".into(), answer.into());
            let Step::Call(c) = turn(&mut s).step else { panic!("no call") };
            s.answers.clear();
            if answer == "keep" {
                assert_eq!((c.step.as_str(), &c.loss), ("finish-copy", &Loss::Nothing));
                assert_eq!(c.request.get("number"), Some(&Value::Int(mark)));
                server(&mut s, None, true);
                assert!(!matches!(turn(&mut s).step, Step::Ask { .. }));
                continue;
            }
            let renew = format!("renew {}", mark + 1);
            assert_eq!((c.step.as_str(), c.effect), (renew.as_str(), Effect::Delete));
            assert!(matches!(&c.loss, Loss::Named(w) if w.contains("programs have written")), "{:?}", c.loss);
            // Until somebody has signed, the same question comes again, and programs go on.
            let n = turn(&mut s);
            assert!(n.connection.is_some() && matches!(n.step, Step::Call(again) if again == c));
            // Then it is a copy like any other.
            server(&mut s, Some(mark + 1), false);
            let n = turn(&mut s);
            assert!(n.connection.is_none(), "nobody gets a database that is not whole");
            assert!(matches!(n.step, Step::Call(c) if c.step == format!("copy {}", mark + 1)));
        }
    }
    /// The list says which keys are still needed, so nothing goes on without all of it.
    #[test]
    fn a_folder_that_cannot_be_read_stops_everything() {
        let entry = |n: Value| Value::map([("number", n), ("first", Value::Int(5))]);
        for bad in [
            Value::List(vec![entry(Value::Int(1)), entry(Value::text("2"))]),
            Value::List(vec![Value::Null]),
            Value::List(vec![Value::map([("number", Value::Int(1)), ("first", Value::text("then"))])]),
            Value::text("1, 2"),
        ] {
            for state in [State::Wanted, State::Retiring] {
                let mut s = subject(found("1"), Answer::Yes);
                s.children.iter_mut().for_each(|c| c.status = Value::map([("version", Value::Int(1))]));
                s.object.state = state;
                s.object.engine_state = Value::map([
                    ("system", Value::text("1")),
                    ("finished", Value::Int(1)),
                    ("ca", "PEM".into()),
                    ("backups", bad.clone()),
                ]);
                let n = next(&s, Some(IMAGE));
                assert!(
                    matches!(&n.step, Step::Failed(f) if f.text.contains("cannot be read")),
                    "{:?}",
                    n.step
                );
                assert_eq!(n.engine_state, s.object.engine_state, "and it stays as it was");
                assert!(n.connection.is_some());
            }
        }
    }
    /// An older engine has forgotten that there is a second folder.
    #[test]
    fn folders_are_known_by_their_keys() {
        let mut s = subject(found("1"), Answer::Yes);
        let numbers = |s: &Subject| {
            let mut all = folders(&s.object.engine_state).unwrap();
            found_again(s, &mut all);
            all.iter().map(|f| f.number).collect::<Vec<_>>()
        };
        s.object.engine_state = Value::Null;
        assert_eq!(numbers(&s), [1]);
        for n in [3, 2] {
            s.children.push(object("Secret", &backup_key(&s.object, n), Value::Null));
        }
        // The first one was given up long ago.
        assert_eq!(numbers(&s), [2, 3]);
        let known = Value::map([("number", Value::Int(3))]);
        s.object.engine_state = Value::map([("backups", Value::List(vec![known]))]);
        assert_eq!(numbers(&s), [3], "and 2 is not taken back");
    }
    /// A rehearsal, then the real copy once the old one is closed, and an open old one after a failure.
    #[test]
    fn a_living_database_is_copied_and_then_closed() {
        let production = ("class", Value::text("production"));
        let mut s = subject(None, Answer::Yes);
        s.object.name = "again".into();
        s.children.clear();
        s.object.spec = Value::map([production, ("from", Value::text("Postgres/orders"))]);
        assert!(matches!(turn(&mut s).step, Step::Wait { why, .. } if why.contains("as `restore`")));
        let mut old = object("Postgres", "orders", Value::map([("class", Value::text("dev"))]));
        old.engine_state = Value::map([("finished", Value::Int(1))]);
        s.used.insert("Postgres/orders".into(), old.clone());
        let become_ready = |s: &mut Subject| {
            let Step::Children(all) = turn(s).step else { panic!("no children") };
            let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
            s.children = all.iter().map(good).collect();
            format!("{:?}", all.iter().find(|c| c.kind == "StatefulService").unwrap().spec)
        };
        let set = become_ready(&mut s);
        assert!(set.contains("KERMANICH_LIVING_HOST") && set.contains("Secret/orders-reader-1"), "{set}");
        let called = |s: &mut Subject| {
            let Step::Call(c) = turn(s).step else { panic!("no call") };
            (c.step, c.request.get("real").and_then(Value::as_bool))
        };
        assert_eq!(called(&mut s).0, "create-database");
        // What the server says: the number in the mark of the database, and the agent about its copy.
        let mut roles = Map::new();
        for a in ACCESS {
            for r in [group(&s.object, a), login(&s.object, a, 1), login(&s.object, a, 2)] {
                roles.insert(r, Value::map([("login", false.into())]));
            }
        }
        let server = |s: &mut Subject, mark: i64, copy: Option<(i64, &str)>| {
            let copy = copy.map_or(Value::Null, |(n, w)| {
                Value::map([("number", Value::Int(n)), ("word", Value::text(w)), ("seconds", Value::Int(9))])
            });
            let values = [
                ("ours", true.into()),
                ("server", Value::text("1")),
                ("ca", "PEM".into()),
                ("grants", Value::Int(GRANTS)),
                ("roles", Value::Map(roles.clone())),
                ("copying", if mark > 0 { Value::Int(mark) } else { Value::Null }),
                ("copy", copy),
            ];
            s.handle = Some("again".into());
            s.reading = Some(Reading::Found { handle: "again".into(), values: Value::map(values) });
        };
        let word =
            |s: &Subject| s.object.status.get("copy.word").and_then(Value::as_text).unwrap().to_owned();
        let go = |s: &mut Subject, old: &Object, mark, copy| {
            s.used.insert("Postgres/orders".into(), old.clone());
            server(s, mark, copy);
            let n = turn(s);
            s.object.status = n.status.clone();
            assert!(n.connection.is_none(), "nobody gets a database that is not whole");
            n.step
        };
        let step = |s: Step| match s {
            Step::Call(c) => format!("{} {:?}", c.step, c.request.get("real").and_then(Value::as_bool)),
            Step::Wait { why, .. } => why,
            Step::Ask { code, .. } => code,
            x => format!("{x:?}"),
        };
        assert_eq!(step(go(&mut s, &old, 1, None)), "copy 1 Some(false)");
        assert_eq!(step(go(&mut s, &old, 1, Some((1, "running")))), "copies Postgres/orders");
        assert!(step(go(&mut s, &old, 1, Some((1, "good")))).contains("movedTo: Postgres/again"));
        assert_eq!(word(&s), "rehearsed");
        // Closed for somebody else is not closed for us.
        old.status = Value::map([("closed", Value::Bool(true))]);
        old.spec = Value::map([("movedTo", Value::text("Postgres/other"))]);
        assert!(step(go(&mut s, &old, 1, Some((1, "good")))).contains("the rehearsal was good"));
        old.spec = Value::map([("movedTo", Value::text("Postgres/again"))]);
        assert_eq!(step(go(&mut s, &old, 1, Some((1, "good")))), "renew 2 None");
        assert_eq!(step(go(&mut s, &old, 2, Some((1, "good")))), "copy 2 Some(true)");
        assert_eq!(step(go(&mut s, &old, 2, Some((2, "different")))), "CopyFailed");
        assert_eq!(word(&s), "failed");
        s.answers.insert("CopyFailed".into(), "again".into());
        assert_eq!(step(go(&mut s, &old, 2, Some((2, "different")))), "renew 3 None");
        s.answers.clear();
        assert_eq!(step(go(&mut s, &old, 3, None)), "copy 3 Some(true)");
        // The agent started anew in the middle. Half a copy is thrown away.
        assert_eq!(step(go(&mut s, &old, 3, None)), "renew 4 None");
        assert_eq!(step(go(&mut s, &old, 4, None)), "copy 4 Some(true)");
        assert_eq!(step(go(&mut s, &old, 4, Some((4, "good")))), "finish-copy None");
        server(&mut s, 0, Some((4, "good")));
        let set = become_ready(&mut s);
        assert!(!set.contains("LIVING"), "the login of the old one goes: {set}");
        assert!(matches!(turn(&mut s).step, Step::Call(c) if c.step == "set-passwords 1"));
    }
    #[test]
    fn the_old_one_is_closed_only_for_one_that_copies_it() {
        let step = |closed: bool, to: Option<&str>, new: Option<(&str, bool)>| {
            let mut s = subject(None, Answer::Yes);
            s.object.spec = Value::map(to.map(|t| ("movedTo", Value::text(t))));
            if let Some((word, real)) = new {
                let mut n = object("Postgres", "new", Value::Null);
                let copy = Value::map([("word", Value::text(word)), ("real", real.into())]);
                n.status = Value::map([("copy", copy)]);
                s.used.insert("Postgres/new".into(), n);
            }
            let step = moving(&s, &Value::map([("closed", Value::Bool(closed))]));
            step.map(|s| if let Step::Call(c) = s { c.step } else { panic!("{s:?}") })
        };
        let to = Some("Postgres/new");
        assert_eq!(step(false, None, None), None);
        assert_eq!(step(false, to, None), None, "it cannot be seen, so nothing is closed");
        assert_eq!(step(false, to, Some(("rehearsed", false))).as_deref(), Some("close"));
        assert_eq!(step(true, to, Some(("running", true))), None);
        assert_eq!(step(true, to, Some(("failed", true))).as_deref(), Some("open"));
        assert_eq!(step(false, to, Some(("failed", true))), None);
        assert_eq!(step(true, to, None), None, "it cannot be seen, and that is no reason to open");
        assert_eq!(step(true, None, None).as_deref(), Some("open"));
    }
    #[test]
    fn the_test_of_the_backup_never_holds_up_the_database() {
        let mut s = subject(found("1"), Answer::Yes);
        assert_eq!(turn(&mut s).status.get("backupTest"), Some(&Value::Null));
        let to = ["endpoint", "bucket", "login", "reader"].into_iter();
        let to = to.zip(["s3.example.com", "b", "Secret/login", "Secret/reader"]);
        let to = Value::map(to.map(|(k, v)| (k, Value::text(v))));
        s.object.spec = Value::map([
            ("class", Value::text("production")),
            ("version", "18".into()),
            ("backup", Value::map([("to", to)])),
        ]);
        let Step::Children(all) = turn(&mut s).step else { panic!("no children") };
        let good = |c: &Child| with_ready(object(&c.kind, &c.name, c.spec.clone()), Answer::Yes);
        s.children = all.iter().map(good).collect();
        let job = s.children.iter().position(|c| c.kind == "Job").expect("a test each week");
        s.children[job] = with_ready(s.children[job].clone(), Answer::No);
        let word = |n: &Next| n.status.get("backupTest.word").and_then(Value::as_text).unwrap().to_owned();
        let n = turn(&mut s);
        assert!(matches!(&n.step, Step::Call(c) if c.step == "create-roles"), "{:?}", n.step);
        assert_eq!(word(&n), "never");
        for (state, says) in
            [("Succeeded", "good"), ("Active", "good"), ("Failed", "failed"), ("Unknown", "not known")]
        {
            let run = Value::map([("state", Value::text(state)), ("endedAt", Value::Int(5))]);
            s.children[job].status = Value::map([("lastRun", run)]);
            let n = turn(&mut s);
            assert_eq!(word(&n), says);
            assert_eq!(n.status.get("backupTest.lastGood"), Some(&Value::Int(5)));
        }
    }
    #[test]
    fn the_definition_names_every_key() {
        let mut is = keys("h", 1, "d".into(), "u".into(), Value::Null).map(|k| k.0).to_vec();
        is.push("ca");
        assert_eq!(kermanich_types::get("Postgres").unwrap().gives, is);
    }
}
