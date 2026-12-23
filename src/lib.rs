//! The engine for `postgres/Postgres`, classes `dev` and `external`. `production` is in the making: it is
//! refused unless a setting for tests names its image.
pub mod agent;
pub mod decide;
pub mod hello;
pub mod image;
pub mod names;
pub mod server;

pub use server::Postgres;

use kermanich_model::{Action, Certainty, Loss, Object, PlanLine, Value};
use kermanich_proto::{
    BoxFuture, Fault,
    engine::{Engine, Found, Manifest, Next, Outcome, Perform, PlanInput, Reading, Subject, TypeInfo},
};

const DEV: &str = "class dev: no backup, not for production";

impl Engine for Postgres {
    fn describe(&self) -> Manifest {
        Manifest {
            name: "postgres".into(),
            version: kermanich_proto::version::NAME.into(),
            types: vec![TypeInfo {
                kind: "Postgres".into(),
                classes: ["dev", "external"]
                    .into_iter()
                    .chain(self.image.as_ref().map(|_| "production"))
                    .map(String::from)
                    .collect(),
                longest_call_seconds: decide::LONGEST_CALL,
                listing_delay_seconds: 0,
                maturity: None,
            }],
            child_kinds: ["Volume", "Service", "StatefulService", "Secret"].map(String::from).into(),
            needs_network: true,
            in_cloud: false,
        }
    }
    fn check(&self, o: &Object) -> Vec<Fault> {
        let mut bad = vec![];
        if ["postgres", "template0", "template1", "pg"].contains(&o.name.as_str()) {
            bad.push(Fault::new("ReservedName", format!("PostgreSQL keeps the name {}", o.name)));
        }
        let has_external = o.spec.get("external").is_some_and(|e| *e != Value::Null);
        match (names::external(o), has_external) {
            (true, false) => bad
                .push(Fault::new("Missing", "class external needs `external`: host, database, adminSecret")),
            (false, true) => {
                bad.push(Fault::new("Contradiction", "`external` is set").fix("add `class: external`"))
            }
            _ => {}
        }
        if names::production(o) && self.image.is_none() {
            let f = Fault::new("NotYet", "the class production cannot be used yet");
            bad.push(f.fix("use `class: dev`, or `class: external` with a server that you run"));
        }
        let version = o.spec.get("version").and_then(Value::as_text);
        if !names::external(o) && version != Some("18") {
            let f = Fault::new("NoSuchVersion", format!("there is no version {version:?}"));
            bad.push(f.fix("use version \"18\""));
        }
        bad
    }
    fn next(&self, s: &Subject) -> Next {
        decide::next(s, self.image.as_deref())
    }
    fn read<'a>(&'a self, s: &'a Subject) -> BoxFuture<'a, Reading> {
        Box::pin(self.read(s))
    }
    fn plan<'a>(&'a self, i: &'a PlanInput) -> BoxFuture<'a, Result<Vec<PlanLine>, Fault>> {
        Box::pin(async { Ok(plan(i)) })
    }
    fn perform<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Outcome> {
        Box::pin(self.perform(p))
    }
    fn find<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        Box::pin(self.find(p))
    }
    /// An error and not an empty list: without a subject the engine knows no server.
    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        let f = Fault::new("CannotList", "databases live on servers that only an object names");
        Box::pin(async { Err(f.fix("ask `find` with the object")) })
    }
}

/// From the specs alone, so it also works while the server is down.
fn plan(i: &PlanInput) -> Vec<PlanLine> {
    let line = |o: &Object, a: Action| {
        let mut l = PlanLine::new(o.label(), a);
        l.why = match o.spec.get("class").and_then(Value::as_text) {
            Some("external") => "on a server that you run",
            Some("production") => decide::ONE_COPY,
            _ => DEV,
        }
        .into();
        l
    };
    match (&i.before, &i.after) {
        (None, None) => vec![],
        (None, Some(o)) => vec![line(o, Action::Create)],
        (Some(b), None) => {
            let o = &b.object;
            let mut l = line(o, Action::Delete);
            if names::external(o) {
                l.why = "removes our roles. The database and its tables stay".into();
            } else {
                l.loss = Loss::Named(format!("the whole database {}", names::database(o)));
            }
            vec![l]
        }
        (Some(b), Some(o)) => {
            let (old, new) = (decide::extensions(&b.object), decide::extensions(o));
            let mut out = vec![];
            for e in new.iter().filter(|e| !old.contains(e)) {
                let mut l = line(o, Action::Change);
                l.path = format!("spec.extensions.{e}");
                (l.before, l.after) = (Value::Bool(false), Value::Bool(true));
                out.push(l);
            }
            for e in old.iter().filter(|e| !new.contains(e)) {
                let mut l = line(o, Action::None);
                l.path = format!("spec.extensions.{e}");
                (l.before, l.after) = (Value::Bool(true), Value::Bool(true));
                l.why = "stays installed, because dropping it could take tables with it".into();
                l.certainty = Certainty::Estimated;
                out.push(l);
            }
            if b.object.spec.get("access") != o.spec.get("access") {
                let mut l = line(o, Action::Change);
                l.path = "spec.access".into();
                l.before = b.object.spec.get("access").cloned().unwrap_or_default();
                l.after = o.spec.get("access").cloned().unwrap_or_default();
                l.certainty =
                    Certainty::CannotCheck("the core enforces it, the server does not know it".into());
                out.push(l);
            }
            out
        }
    }
}
