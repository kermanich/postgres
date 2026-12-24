//! The life of one copy: look at the disks, wait for an order if they are empty, run PostgreSQL, stop it.
//!
//! If PostgreSQL ends by itself, the agent ends as well. Then the container is over with everything in it,
//! and the machine starts a clean one. So no half-dead process of the old server is ever left beside a new.
use super::{
    backup::{self, Known, NEWEST, Place, STANZA, Source},
    copy::{Copying, Living},
    disk::{self, Disks, Holds},
    http, keeper,
    keys::Keys,
    settings::{self, Archive, Files, Room},
};
use kermanich_model::Value;
use postgres_protocol::password::scram_sha_256;
use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::{Notify, watch},
};
use tokio_postgres::{Client, NoTls};

const LOOK: Duration = Duration::from_secs(2);
/// PostgreSQL answers a question to itself in this time, or it counts as not answering.
const ANSWER: Duration = Duration::from_secs(10);
const PROMISE: Duration = Duration::from_secs(60);
const CERTIFICATE: Duration = Duration::from_secs(30 * 86_400);

#[derive(Clone)]
pub struct Setup {
    pub disks: Disks,
    /// Folder of the shared `Secret`, with `password` and `agent`.
    pub secret: PathBuf,
    /// For the socket and the certificate. In memory.
    pub run: PathBuf,
    /// Where the programs of PostgreSQL are.
    pub bin: PathBuf,
    pub port: u16,
    /// Names under which programs reach the server.
    pub names: Vec<String>,
    /// How long an orderly end may take.
    pub grace: Duration,
    /// Where backups go. `Err`: it was meant, but the settings are wrong.
    pub backup: Result<Option<Place>, String>,
    /// Where a restore reads from, with a login of its own that only needs to read.
    pub source: Result<Option<Place>, String>,
    /// A living database that this one begins with.
    pub living: Result<Option<Living>, String>,
}
impl Setup {
    pub fn from_env() -> Result<Setup, String> {
        let env = |k: &str, or: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or(or.into());
        let number = |k: &str, or: &str| env(k, or).parse::<u64>().map_err(|_| format!("{k} is no number"));
        let names: Vec<String> =
            env("KERMANICH_NAMES", "localhost").split(',').map(|n| n.trim().to_owned()).collect();
        // `/secrets/backup-login` and `/secrets/backup/cipher`, and the same with `source`.
        let place = |what: &str| {
            let low = what.to_lowercase();
            let login = env(&format!("KERMANICH_{what}_LOGIN"), &format!("/secrets/{low}-login"));
            let cipher = env(&format!("KERMANICH_{what}_CIPHER"), &format!("/secrets/{low}/cipher"));
            let get = |k: &str| std::env::var(format!("KERMANICH_{what}_{k}")).ok();
            Place::read(get, Path::new(&login), Path::new(&cipher))
        };
        let living = |k: &str| std::env::var(format!("KERMANICH_LIVING_{k}")).ok().filter(|v| !v.is_empty());
        let password = env("KERMANICH_LIVING_PASSWORD_FILE", "/secrets/living/password");
        Ok(Setup {
            living: Living::read(living, password.into()),
            backup: place("BACKUP"),
            source: place("SOURCE"),
            disks: Disks {
                data: env("KERMANICH_DATA", "/data").into(),
                wal: env("KERMANICH_WAL", "/wal").into(),
            },
            secret: env("KERMANICH_SECRET", "/secrets/server").into(),
            run: env("KERMANICH_RUN", "/run/kermanich-postgres").into(),
            bin: env("KERMANICH_BIN", "/usr/lib/postgresql/18/bin").into(),
            port: u16::try_from(number("KERMANICH_PORT", "8099")?).map_err(|e| e.to_string())?,
            names,
            grace: Duration::from_secs(number("KERMANICH_GRACE", "110")?),
        })
    }
}

/// Words that the engine reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// Looks at the disks.
    Looking,
    /// Both disks are empty. It waits for the order to make a new database.
    Empty,
    /// The disks hold something that it does not touch, or cannot be read.
    Unclear,
    Making,
    /// PostgreSQL was started and does not answer yet, for example because it reads its log again.
    Starting,
    Running,
    Stopping,
}
impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Phase::Looking => "looking",
            Phase::Empty => "empty",
            Phase::Unclear => "unclear",
            Phase::Making => "making",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
        }
    }
}
pub(super) struct State {
    phase: Phase,
    /// Since when, in milliseconds of 1970.
    since: u64,
    /// Why it is in this phase, or what went wrong last.
    text: String,
    /// Why the last try to make or restore the database failed, until one works.
    failed: Option<String>,
    system: Option<u64>,
    /// The last good answer of PostgreSQL.
    seen: Option<Seen>,
    /// The first question that it left open.
    silent: Option<Instant>,
    /// Settings of the promise that are not as they have to be.
    broken: Vec<String>,
    backup: Known,
    pub(super) copy: Option<Copying>,
}
/// How a new database comes to the empty disks.
#[derive(Clone, Debug, PartialEq)]
enum Birth {
    Empty,
    From(Source),
}
/// In the folder of a restored database, for as long as it still reads the log of its source.
const SOURCE: &str = "kermanich-source";
#[derive(Clone)]
struct Seen {
    timeline: i64,
    standby: bool,
    position: String,
    version: String,
}

pub struct Agent {
    pub(super) setup: Setup,
    pub(super) state: Mutex<State>,
    /// The order to make a new database was given.
    make: watch::Sender<Option<Birth>>,
    pub(super) ended: Arc<Ended>,
    /// Both disks, locked for as long as the agent lives.
    held: Mutex<Vec<fs::File>>,
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}
pub(super) fn say(text: &str) {
    eprintln!("kermanich-postgres-agent: {text}");
}
impl Agent {
    pub fn new(setup: Setup) -> Agent {
        let state = State {
            phase: Phase::Looking,
            since: now(),
            text: String::new(),
            failed: None,
            system: None,
            seen: None,
            silent: None,
            broken: vec![],
            backup: Known::default(),
            copy: None,
        };
        let make = watch::Sender::new(None);
        Agent { setup, state: Mutex::new(state), make, ended: Arc::default(), held: Mutex::default() }
    }
    fn enter(&self, phase: Phase, text: impl Into<String>) {
        let (mut s, text) = (self.state.lock().unwrap(), text.into());
        if s.phase != phase || s.text != text {
            say(&format!("{}. {text}", phase.word()));
            (s.phase, s.since, s.text) = (phase, now(), text);
            if phase == Phase::Running {
                s.failed = None;
            }
        }
    }
    fn value(&self) -> Value {
        let s = self.state.lock().unwrap();
        let mut m = BTreeMap::from([
            ("format".to_owned(), Value::Int(1)),
            ("agent".into(), Value::text(kermanich_proto::version::NAME)),
            ("phase".into(), Value::text(s.phase.word())),
            ("since".into(), Value::Int(s.since as i64)),
            ("text".into(), Value::text(s.text.clone())),
            (
                "backup".into(),
                match &self.setup.backup {
                    Ok(None) => Value::map([("word", Value::text("none"))]),
                    Ok(Some(p)) => {
                        let mut v = s.backup.value();
                        if let Value::Map(m) = &mut v {
                            m.insert("folder".into(), p.folder.rsplit('/').next().unwrap_or_default().into());
                        }
                        v
                    }
                    Err(why) => {
                        Value::map([("word", Value::text("not known")), ("trouble", why.as_str().into())])
                    }
                },
            ),
        ]);
        if let Some(why) = &s.failed {
            m.insert("failed".into(), Value::text(why.clone()));
        }
        if let Some(n) = s.system {
            // As text: it has 64 bits without a sign.
            m.insert("system".into(), Value::text(n.to_string()));
        }
        if let Some(x) = &s.seen {
            m.insert("timeline".into(), Value::Int(x.timeline));
            m.insert("standby".into(), Value::Bool(x.standby));
            m.insert("position".into(), Value::text(x.position.clone()));
            m.insert("version".into(), Value::text(x.version.clone()));
        }
        if let Some(c) = &s.copy {
            m.insert("copy".into(), c.value());
        }
        if let Some(t) = s.silent {
            m.insert("silentSeconds".into(), Value::Int(t.elapsed().as_secs() as i64));
        }
        if !s.broken.is_empty() {
            let l = s.broken.iter().map(|b| Value::text(b.clone())).collect();
            m.insert("brokenSettings".into(), Value::List(l));
        }
        for (k, dir) in [("dataDisk", &self.setup.disks.data), ("walDisk", &self.setup.disks.wal)] {
            // Left out if it cannot be read. A 0 would look like a full disk.
            if let Ok((size, free)) = space(dir) {
                let v = Value::map([("size", Value::Int(size as i64)), ("free", Value::Int(free as i64))]);
                m.insert(k.into(), v);
            }
        }
        Value::Map(m)
    }
}
fn space(dir: &Path) -> io::Result<(u64, u64)> {
    let s = rustix::fs::statvfs(dir)?;
    Ok((s.f_blocks * s.f_frsize, s.f_bavail * s.f_frsize))
}

impl http::Answers for Arc<Agent> {
    fn open(&self, path: &str) -> (u16, String) {
        let s = self.state.lock().unwrap();
        match path {
            // An empty copy is ready too: ready for the order.
            "/ready" if matches!(s.phase, Phase::Empty | Phase::Running) && s.silent.is_none() => {
                (200, s.phase.word().into())
            }
            "/ready" => (503, format!("{}. {}", s.phase.word(), s.text)),
            "/live" => (200, "yes".into()),
            _ => (404, String::new()),
        }
    }
    async fn order(&self, body: Value) -> Result<Value, String> {
        match body.get("order").and_then(Value::as_text) {
            Some("state") => {}
            Some(word @ ("make" | "restore")) => {
                let birth = if word == "make" {
                    Birth::Empty
                } else {
                    let source = Source::of(&body)?;
                    let from = self.source()?;
                    if let Ok(Some(own)) = &self.setup.backup
                        && own.folder == from.folder
                    {
                        return Err("a restored database needs a folder of its own for its backups".into());
                    }
                    Birth::From(source)
                };
                let phase = self.state.lock().unwrap().phase;
                match phase {
                    Phase::Empty => drop(self.make.send_replace(Some(birth))),
                    // The same order again. The engine reads what came of it.
                    Phase::Making | Phase::Starting | Phase::Running => {}
                    p => {
                        return Err(format!(
                            "a new database is made only on empty disks, not when {}",
                            p.word()
                        ));
                    }
                }
            }
            Some("copy") => {
                let number = body.get("number").and_then(Value::as_int).ok_or("the order has no number")?;
                let database = body.get("database").and_then(Value::as_text).ok_or("which database?")?;
                let real = body.get("real").and_then(Value::as_bool) == Some(true);
                if self.state.lock().unwrap().phase != Phase::Running {
                    return Err("PostgreSQL does not run yet".into());
                }
                self.copy(number, database.to_owned(), real)?;
            }
            x => return Err(format!("no such order: {x:?}")),
        }
        Ok(self.value())
    }
}

/// The first program of a container inherits every process whose parent has ended, and has to collect it.
/// So all of them are collected here, ours included.
#[derive(Default)]
pub(super) struct Ended {
    codes: Mutex<BTreeMap<i32, String>>,
    news: Notify,
}
impl Ended {
    fn collect(self: &Arc<Self>) -> io::Result<()> {
        let (me, mut child) = (self.clone(), signal(SignalKind::child())?);
        tokio::spawn(async move {
            loop {
                while let Ok(Some((pid, status))) = waitpid(None, WaitOptions::NOHANG) {
                    let how = match (status.exit_status(), status.terminating_signal()) {
                        (Some(0), _) => String::new(),
                        (Some(c), _) => format!("it ended with {c}"),
                        (_, Some(s)) => format!("it was ended by signal {s}"),
                        _ => continue,
                    };
                    me.codes.lock().unwrap().insert(pid.as_raw_nonzero().get(), how);
                }
                me.news.notify_waiters();
                // The time is a second line, should a signal get lost.
                let _ = tokio::time::timeout(Duration::from_secs(5), child.recv()).await;
            }
        });
        Ok(())
    }
    /// `Err` holds how it ended, if not well.
    pub(super) async fn of(&self, pid: Pid) -> Result<(), String> {
        loop {
            let news = self.news.notified();
            if let Some(how) = self.codes.lock().unwrap().remove(&pid.as_raw_nonzero().get()) {
                return if how.is_empty() { Ok(()) } else { Err(how) };
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), news).await;
        }
    }
}
fn start(program: &Path, args: &[String]) -> io::Result<Pid> {
    let c = Command::new(program).args(args).env("LC_ALL", "C.UTF-8").env("TZ", "UTC").spawn();
    let c = c.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", program.display())))?;
    Pid::from_raw(c.id() as i32).ok_or_else(|| io::Error::other("no process"))
}

/// Until the container ends. `Ok` after an orderly stop.
pub async fn run(setup: Setup) -> Result<(), String> {
    let e = |e: io::Error| e.to_string();
    let keys = fs::read(setup.secret.join("agent")).and_then(|b| Keys::new(&b));
    let keys = keys.map_err(|e| format!("{}/agent: {e}", setup.secret.display()))?;
    let mut stop = signal(SignalKind::terminate()).map_err(e)?;
    let listener = TcpListener::bind(("0.0.0.0", setup.port)).await.map_err(e)?;
    let agent = Arc::new(Agent::new(setup));
    let ended = agent.ended.clone();
    ended.collect().map_err(e)?;
    tokio::spawn(http::serve(listener, keys.orders(), Arc::new(agent.clone())));
    // Before PostgreSQL runs there is nothing to end in order. A half-made database starts again.
    let pid = tokio::select! {
        p = agent.prepare(&keys) => p?,
        _ = stop.recv() => return Ok(()),
    };
    let watching = tokio::spawn(agent.clone().watch());
    let backups = tokio::spawn(agent.clone().backups());
    let ends = ended.of(pid);
    tokio::pin!(ends);
    let how = tokio::select! {
        how = &mut ends => {
            let how = how.err().unwrap_or("it ended by itself".into());
            return Err(format!("PostgreSQL is no longer there: {how}"));
        }
        _ = stop.recv() => {
            watching.abort();
            backups.abort();
            agent.enter(Phase::Stopping, "it was asked to stop");
            // Ends the sessions, then writes a checkpoint.
            let _ = kill_process(pid, Signal::INT);
            match tokio::time::timeout(agent.setup.grace, &mut ends).await {
                Ok(how) => how,
                Err(_) => {
                    say("it takes too long, so it stops without a checkpoint and reads its log at the next start");
                    let _ = kill_process(pid, Signal::QUIT);
                    tokio::time::timeout(Duration::from_secs(5), &mut ends).await.unwrap_or(Ok(()))
                }
            }
        }
    };
    if let Err(how) = how {
        say(&format!("PostgreSQL stopped, but {how}"));
    }
    Ok(())
}

/// Tests the backups of another database: restores one state into empty folders that are thrown away, and reads
/// all of it. `at`: a moment, `newest`, or empty for one that nobody chose.
pub async fn test(setup: Setup, system: u64, at: &str) -> Result<(), String> {
    let e = |e: io::Error| e.to_string();
    let mut stop = signal(SignalKind::terminate()).map_err(e)?;
    let agent = Arc::new(Agent::new(Setup { backup: Ok(None), ..setup }));
    let ended = agent.ended.clone();
    ended.collect().map_err(e)?;
    // Nobody else ever talks to this one. More than is needed, because white space at the ends is cut off.
    let mut key = [0; 64];
    fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut key)).map_err(e)?;
    let keys = Keys::new(&key).map_err(e)?;
    let (began, at_ms) = (Instant::now(), now());
    let work = async {
        let mut source = Source { system, at: at.to_owned() };
        if at.is_empty() {
            let config = agent.source_config(&source)?;
            let args = [
                format!("--config={}", config.display()),
                format!("--stanza={STANZA}"),
                "--output=json".into(),
                "info".into(),
            ];
            source.at = backup::held(&agent.tool(&args).await?)?.any(now() / 1000, now())?;
        }
        say(&format!("tests the backup: restores the state of {}", source.at));
        agent.lock()?;
        if !matches!(agent.setup.disks.look().map_err(e)?, Holds::Nothing) {
            return Err("the folders for the test are not empty".into());
        }
        agent.make_new(&Birth::From(source)).await?;
        let restored = began.elapsed().as_secs();
        let pid = agent.start(&keys).map_err(e)?;
        let proof = tokio::select! {
            p = agent.proof() => p,
            how = ended.of(pid) => {
                return Err(format!("PostgreSQL ended: {}", how.err().unwrap_or("without a word".into())));
            }
        };
        let _ = kill_process(pid, Signal::INT);
        let _ = tokio::time::timeout(Duration::from_secs(60), ended.of(pid)).await;
        let last = proof?;
        let all = began.elapsed().as_secs();
        say(&format!(
            "the backup is good: every index and every row was read. Its last change is of {last}. \
             Files restored after {restored} s, all of it took {all} s"
        ));
        agent.tell(system, at_ms).await?;
        Ok(())
    };
    tokio::select! {
        done = work => match done {
            Ok(()) => Ok(()),
            Err(why) => {
                let why = plainly(agent.source().ok(), why).await;
                Err(format!("the test of the backup failed: {why}"))
            }
        },
        _ = stop.recv() => Err("the test of the backup was stopped before its end".into()),
    }
}

/// pgBackRest only knows that it got no connection. If that is the cause, this says what to do about it.
async fn plainly(place: Option<&Place>, why: String) -> String {
    let Some(p) = place.cloned() else { return why };
    let found = tokio::task::spawn_blocking(move || keeper::unreached(&p)).await;
    found.ok().flatten().unwrap_or(why)
}

impl Agent {
    /// Returns when PostgreSQL was started.
    async fn prepare(&self, keys: &Keys) -> Result<Pid, String> {
        let s = &self.setup;
        loop {
            // Two agents on the same disks cannot be, because the core gives a disk to one copy. If there
            // are two on one machine all the same, the second one stays away.
            if let Err(why) = self.lock() {
                self.enter(Phase::Unclear, why);
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
            match s.disks.look() {
                Ok(Holds::Database { system }) => {
                    self.state.lock().unwrap().system = Some(system);
                    break;
                }
                Ok(Holds::Nothing) => {
                    self.enter(
                        Phase::Empty,
                        "both disks are empty, it waits for the order to make a new one",
                    );
                    let mut order = self.make.subscribe();
                    let birth = match order.wait_for(Option::is_some).await {
                        Ok(b) => b.clone().expect("waited for it"),
                        Err(_) => return Err("the orders ended".into()),
                    };
                    self.enter(
                        Phase::Making,
                        match &birth {
                            Birth::Empty => "makes a new database".into(),
                            Birth::From(s) => format!("restores the state of {} from a backup", s.at),
                        },
                    );
                    if let Err(why) = self.make_new(&birth).await {
                        let from = matches!(birth, Birth::From(_)).then(|| self.source().ok()).flatten();
                        let why = plainly(from, why).await;
                        // The next order tries it again.
                        self.make.send_replace(None);
                        self.state.lock().unwrap().failed = Some(why.clone());
                        self.enter(Phase::Unclear, format!("the new database could not be made: {why}"));
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
                Ok(Holds::Unclear(why)) => {
                    self.enter(Phase::Unclear, why);
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
                Err(e) => {
                    self.enter(Phase::Unclear, format!("the disks cannot be read: {e}"));
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
        self.start(keys).map_err(|e| e.to_string())
    }
    fn lock(&self) -> Result<(), String> {
        let mut held = self.held.lock().unwrap();
        if held.is_empty() {
            let mut all = vec![];
            for dir in [&self.setup.disks.data, &self.setup.disks.wal] {
                let f = fs::File::open(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                f.try_lock().map_err(|e| format!("another agent uses {}: {e}", dir.display()))?;
                all.push(f);
            }
            *held = all;
        }
        Ok(())
    }
    async fn make_new(&self, birth: &Birth) -> Result<(), String> {
        let s = &self.setup;
        let name = format!("wal{:x}", now());
        let (data, wal) = s.disks.prepare(&name).map_err(|e| e.to_string())?;
        match birth {
            Birth::Empty => {
                let args = settings::initdb(&data, &wal, &s.secret.join("password"));
                let pid = start(&s.bin.join("initdb"), &args).map_err(|e| e.to_string())?;
                self.ended.of(pid).await?;
            }
            Birth::From(source) => self.restore(source, &data, &wal).await?,
        }
        s.disks.finish().map_err(|e| e.to_string())
    }
    /// Fills the two folders. PostgreSQL reads the rest of the log when it starts.
    async fn restore(&self, source: &Source, data: &Path, wal: &Path) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;
        for dir in [data, wal] {
            fs::DirBuilder::new().mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        for dir in ["lock", "spool"] {
            fs::create_dir_all(self.setup.run.join(dir)).map_err(|e| e.to_string())?;
        }
        // pgBackRest would try for two minutes before it says so.
        let place = self.source()?.clone();
        let found = tokio::task::spawn_blocking(move || keeper::unreached(&place)).await;
        if let Some(why) = found.ok().flatten() {
            return Err(why);
        }
        let config = self.source_config(source)?;
        let mut args = vec![
            format!("--config={}", config.display()),
            format!("--stanza={STANZA}"),
            format!("--pg1-path={}", data.display()),
            format!("--link-map=pg_wal={}", wal.display()),
            format!("--recovery-option=restore_command={}", Source::restore_command(&config)),
        ];
        if source.at == NEWEST {
            args.push("--type=default".into());
        } else {
            args.extend(["--type=time", "--target-action=promote"].map(str::to_owned));
            args.push(format!("--target={}", source.at));
        }
        args.push("restore".into());
        self.tool(&args).await?;
        let text = source.value().to_json().map_err(|e| e.to_string())?.to_string();
        disk::write(&data.join(SOURCE), text.as_bytes()).map_err(|e| e.to_string())
    }
    /// The settings to read from the source, with the login for the source.
    fn source_config(&self, source: &Source) -> Result<PathBuf, String> {
        let to = self.setup.run.join("source.conf");
        self.write_config(self.source()?, source.system, &to)?;
        Ok(to)
    }
    fn source(&self) -> Result<&Place, String> {
        match &self.setup.source {
            Ok(Some(p)) => Ok(p),
            Ok(None) => Err("this copy was given no source to restore from".into()),
            Err(why) => Err(why.clone()),
        }
    }
    fn write_config(&self, p: &Place, system: u64, to: &Path) -> Result<(), String> {
        let text = p.config(system, &self.setup.disks.database(), &self.socket(), &self.setup.run);
        private(to, text.as_bytes()).map_err(|e| format!("{}: {e}", to.display()))
    }
    /// Reads every file of all backups and tells a backup server of ours that they are good. A restore reads only
    /// what one moment needs. Elsewhere it would cost money each week and nobody would use the answer.
    async fn tell(&self, system: u64, at: u64) -> Result<(), String> {
        let place = self.source()?.clone();
        let p = place.clone();
        let ours = tokio::task::spawn_blocking(move || keeper::is_ours(&p)).await;
        match ours.map_err(|e| e.to_string())? {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            // The restore was good all the same.
            Err(why) => {
                say(&format!("nobody knows whether this is a backup server of ours: {why}"));
                return Ok(());
            }
        }
        let config = self.source_config(&Source { system, at: String::new() })?;
        let run = |words: &[&str]| {
            let mut args = vec![format!("--config={}", config.display()), format!("--stanza={STANZA}")];
            args.extend(words.iter().map(|w| (*w).to_owned()));
            args
        };
        let look = async || {
            let info = self.tool(&run(&["--output=json", "info"])).await?;
            let report = self.tool(&run(&["--log-level-console=detail", "verify"])).await?;
            if let Some(n) = report.lines().position(|l| l.trim_start().starts_with("status: error")) {
                let more: Vec<_> = report.lines().skip(n + 1).take(4).map(str::trim).collect();
                return Err(format!("files of the backups are missing or damaged: {}", more.join(", ")));
            }
            keeper::whole(&info, &report)?;
            backup::held(&info)?.since().ok_or_else(|| "there is no backup".to_owned())
        };
        let since = match look().await {
            Ok(s) => s,
            // The database may have removed old backups while this one read them.
            Err(_) => look().await?,
        };
        let told =
            tokio::task::spawn_blocking(move || keeper::is_good(&place, system, at, since * 1000)).await;
        match told.map_err(|e| e.to_string())? {
            Ok(()) => say("every file of all backups was read, and the backup server knows it"),
            Err(why) => say(&why),
        }
        Ok(())
    }
    async fn tool(&self, args: &[String]) -> Result<String, String> {
        self.ask(Path::new("pgbackrest"), args).await
    }
    /// Runs a program to its end and gives what it printed.
    pub(super) async fn ask(&self, program: &Path, args: &[String]) -> Result<String, String> {
        use std::{io::Read, process::Stdio};
        let name = program.file_name().unwrap_or_default().to_string_lossy();
        let c = Command::new(program)
            .args(args)
            .env("LC_ALL", "C.UTF-8")
            .env("TZ", "UTC")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut c = c.map_err(|e| format!("{name}: {e}"))?;
        let pid = Pid::from_raw(c.id() as i32).ok_or("no process")?;
        let read = |mut from: Box<dyn Read + Send>| {
            tokio::task::spawn_blocking(move || {
                let mut all = vec![];
                // A list of backups is small; what is longer is cut and then not understood.
                let _ = from.by_ref().take(16 << 20).read_to_end(&mut all);
                String::from_utf8_lossy(&all).into_owned()
            })
        };
        let out = read(Box::new(c.stdout.take().ok_or("no output")?));
        let err = read(Box::new(c.stderr.take().ok_or("no output")?));
        let how = self.ended.of(pid).await;
        let (out, err) = (out.await.unwrap_or_default(), err.await.unwrap_or_default());
        how.map_err(|how| {
            // Some programs say on the wrong side what is wrong.
            let words = if err.trim().is_empty() { &out } else { &err };
            let last: Vec<&str> = words.lines().filter(|l| !l.trim().is_empty()).take(4).collect();
            if last.is_empty() { format!("{name}: {how}") } else { last.join(" ") }
        })?;
        Ok(out)
    }

    /// Reads everything that was restored. Gives the time of its last change.
    async fn proof(&self) -> Result<String, String> {
        let c = loop {
            tokio::time::sleep(LOOK).await;
            // It reads its log first, and that can take hours.
            if let Ok(c) = self.connect().await
                && look(&c).await.is_ok_and(|s| !s.standby)
            {
                break c;
            }
        };
        let sql = "SELECT coalesce(to_char(pg_last_xact_replay_timestamp() AT TIME ZONE 'UTC',
                                           'YYYY-MM-DD HH24:MI:SS') || '+00', '')";
        let last = c.query_one(sql, &[]).await.map_err(|e| words(&e))?.get(0);
        // Every index against its table, then every row.
        let tools: [(&str, &[&str]); 2] = [
            ("pg_amcheck", &["--all", "--install-missing", "--heapallindexed"]),
            ("pg_dumpall", &["--file=/dev/null", "--no-sync"]),
        ];
        for (name, more) in tools {
            let mut args = vec![
                format!("--host={}", self.socket().display()),
                format!("--port={}", settings::PORT),
                "--username=postgres".into(),
                "--no-password".into(),
            ];
            args.extend(more.iter().map(|m| (*m).to_owned()));
            self.ask(&self.setup.bin.join(name), &args).await?;
        }
        Ok(last)
    }

    /// Sends whole copies and differences, and looks at what is there. Never touches the database.
    async fn backups(self: Arc<Self>) {
        let Ok(Some(place)) = &self.setup.backup else { return };
        let config = self.setup.run.join("backup.conf");
        let run = |words: &[&str]| {
            let mut args = vec![format!("--config={}", config.display()), format!("--stanza={STANZA}")];
            args.extend(words.iter().map(|w| (*w).to_owned()));
            args
        };
        let (mut ready, mut next, mut beat) = (false, Instant::now(), None::<Instant>);
        let mut awake = false;
        loop {
            tokio::time::sleep(LOOK).await;
            let own;
            let waits = backup::waits(&self.setup.disks.database(), SystemTime::now());
            {
                let mut s = self.state.lock().unwrap();
                match waits {
                    Ok(w) => s.backup.waits = w,
                    Err(e) => s.backup.trouble = Some(format!("the log cannot be looked at: {e}")),
                }
                // While it still reads the log of its source, it is not yet the database that it will be.
                own = s.phase == Phase::Running && s.silent.is_none();
            }
            if own && beat.is_none_or(|b| b.elapsed() >= Duration::from_secs(60)) {
                beat = Some(Instant::now());
                // Without a change after it, PostgreSQL cannot restore to a moment: it does not know that it
                // is there. So an idle database gets an empty one each minute, and the log always moves.
                let sql = "SELECT pg_logical_emit_message(true, 'kermanich', '')";
                if let Ok(c) = self.connect().await {
                    let _ = c.query(sql, &[]).await;
                    // PostgreSQL 18 starts its checkpointer before the recovery ends. If that one lies down
                    // to sleep before then, it does so for `checkpoint_timeout` and does not know of
                    // `archive_timeout`: after a restart the log would stay here for 15 minutes. This wakes it.
                    // Only this process: a reload for all of them says that the settings "contain errors",
                    // because those on the command line win over the file.
                    awake = awake || {
                        let sql = "SELECT pid FROM pg_stat_activity WHERE backend_type = 'checkpointer'";
                        let pid = c.query_one(sql, &[]).await.ok().and_then(|r| Pid::from_raw(r.get(0)));
                        pid.is_some_and(|p| kill_process(p, Signal::HUP).is_ok())
                    };
                }
            }
            if !own || Instant::now() < next {
                continue;
            }
            let work = async {
                if !ready {
                    // Does nothing if it is there already and belongs to this database, and refuses otherwise.
                    self.tool(&run(&["stanza-create"])).await?;
                    self.tool(&run(&["check"])).await?;
                    ready = true;
                }
                let held = backup::held(&self.tool(&run(&["--output=json", "info"])).await?)?;
                let due = held.due(now() / 1000);
                self.state.lock().unwrap().backup.held = Some((held, now() / 1000));
                if let Some(kind) = due {
                    self.state.lock().unwrap().backup.busy = Some(kind);
                    say(&format!("starts a backup: {kind:?}"));
                    let kind = if kind == backup::Kind::Full { "--type=full" } else { "--type=diff" };
                    self.tool(&run(&[kind, "backup"])).await?;
                    let held = backup::held(&self.tool(&run(&["--output=json", "info"])).await?)?;
                    self.state.lock().unwrap().backup.held = Some((held, now() / 1000));
                }
                Ok::<_, String>(())
            };
            let mut done = work.await;
            if let Err(why) = done {
                done = Err(plainly(Some(place), why).await);
            }
            // The place may be new and empty, after a backup server lost its disk. Then it has to be made again.
            ready &= done.is_ok();
            // Reading still works at a server that is full, so nothing above would have failed yet. A server
            // that does not answer has failed above already, and any other place has no such status.
            let p = place.clone();
            let room = tokio::task::spawn_blocking(move || keeper::room(&p)).await;
            if let Some(why) = room.ok().and_then(Result::ok).flatten().and_then(|r| r.trouble()) {
                done = Err(why);
            }
            let mut s = self.state.lock().unwrap();
            s.backup.busy = None;
            if let Err(why) = &done
                && s.backup.trouble.as_ref() != Some(why)
            {
                say(&format!("backup: {why}"));
            }
            next = Instant::now()
                + if done.is_ok() { Duration::from_secs(300) } else { Duration::from_secs(60) };
            s.backup.trouble = done.err();
        }
    }
    pub(super) fn socket(&self) -> PathBuf {
        self.setup.run.join("socket")
    }
    fn certificate(&self, keys: &Keys) -> io::Result<()> {
        let (cert, key) = keys.server(self.setup.names.clone())?;
        private(&self.setup.run.join("server.key"), key.as_bytes())?;
        private(&self.setup.run.join("server.crt"), cert.as_bytes())?;
        private(&self.setup.run.join("ca.crt"), keys.authority_pem()?.as_bytes())
    }
    fn start(&self, keys: &Keys) -> io::Result<Pid> {
        let s = &self.setup;
        s.disks.tidy()?;
        for dir in ["socket", "lock", "spool"] {
            fs::create_dir_all(s.run.join(dir))?;
        }
        let hba = s.run.join("hba.conf");
        private(&hba, settings::HBA.as_bytes())?;
        self.certificate(keys)?;
        let pg = s.disks.database();
        // The number in it belongs to a process of a container that is over. In this one another program
        // may have the same number, and then PostgreSQL would not start.
        match fs::remove_file(pg.join("postmaster.pid")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let system = self.state.lock().unwrap().system.unwrap_or_default();
        let archive = match &s.backup {
            Ok(None) => Archive::Nowhere,
            Err(why) => {
                say(&format!("the settings for backups are wrong, so the log is kept: {why}"));
                Archive::Hold
            }
            Ok(Some(p)) => {
                let to = s.run.join("backup.conf");
                self.write_config(p, system, &to).map_err(io::Error::other)?;
                Archive::Send(to)
            }
        };
        if pg.join("recovery.signal").exists() {
            // Cut off while it read the log of its source: it goes on there.
            let text = fs::read(pg.join(SOURCE))?;
            let j: serde_json::Value = serde_json::from_slice(&text).map_err(io::Error::other)?;
            let source = Source::of(&Value::from_json(&j)).map_err(io::Error::other)?;
            self.source_config(&source).map_err(io::Error::other)?;
        }
        let room = Room { memory: memory(), wal: space(&s.disks.wal)?.0 };
        let files = Files {
            hba: &hba,
            socket: &self.socket(),
            cert: &s.run.join("server.crt"),
            key: &s.run.join("server.key"),
            ca: &s.run.join("ca.crt"),
        };
        let mut args = vec!["-D".to_owned(), pg.display().to_string()];
        args.extend(settings::arguments(room, &files, &archive));
        self.enter(Phase::Starting, "PostgreSQL was started");
        start(&s.bin.join("postgres"), &args)
    }

    async fn watch(self: Arc<Self>) {
        let (mut client, mut promise, mut password): (Option<Client>, Option<Instant>, bool) =
            (None, None, false);
        let made = Instant::now();
        let mut certificate = made;
        loop {
            let asked = Instant::now();
            let work = async {
                if client.as_ref().is_none_or(Client::is_closed) {
                    client = Some(self.connect().await?);
                }
                let c = client.as_ref().expect("connected");
                let seen = look(c).await?;
                if !seen.standby && !password {
                    // A restored database comes with the password of its past.
                    self.set_password(c).await?;
                    password = true;
                }
                let broken = if promise.is_none_or(|t| t.elapsed() > PROMISE) {
                    promise = Some(Instant::now());
                    Some(broken(c).await?)
                } else {
                    None
                };
                if certificate.elapsed() > CERTIFICATE {
                    let secret = fs::read(self.setup.secret.join("agent")).map_err(|e| e.to_string())?;
                    let keys = Keys::new(&secret).map_err(|e| e.to_string())?;
                    self.certificate(&keys).map_err(|e| e.to_string())?;
                    c.batch_execute("SELECT pg_reload_conf()").await.map_err(|e| e.to_string())?;
                    certificate = Instant::now();
                }
                Ok::<_, String>((seen, broken))
            };
            let done = tokio::time::timeout(ANSWER, work).await;
            match done.unwrap_or_else(|_| Err("it does not answer in time".into())) {
                Ok((seen, broken)) => {
                    if seen.standby {
                        self.enter(Phase::Starting, "reads the log from the backup");
                    } else {
                        self.enter(Phase::Running, "");
                    }
                    let mut s = self.state.lock().unwrap();
                    (s.seen, s.silent) = (Some(seen), None);
                    if let Some(b) = broken {
                        if !b.is_empty() && s.broken != b {
                            say(&format!("settings that carry the promise are wrong: {}", b.join(", ")));
                        }
                        s.broken = b;
                    }
                }
                Err(why) => {
                    client = None;
                    let mut s = self.state.lock().unwrap();
                    if s.phase == Phase::Running && s.silent.is_none() {
                        say(&format!("PostgreSQL does not answer: {why}"));
                    }
                    // Nobody ends it for that: with one copy there is no other, and a slow disk would
                    // only get slower by reading the log again.
                    if s.phase == Phase::Running {
                        s.silent.get_or_insert(asked);
                    } else {
                        s.text = why;
                    }
                }
            }
            tokio::time::sleep(LOOK).await;
        }
    }
    async fn connect(&self) -> Result<Client, String> {
        self.connect_to("postgres", "-c statement_timeout=8s -c lock_timeout=5s").await
    }
    pub(super) async fn connect_to(&self, database: &str, options: &str) -> Result<Client, String> {
        let mut c = tokio_postgres::Config::new();
        c.host_path(self.socket()).port(settings::PORT).user("postgres").dbname(database);
        c.application_name("kermanich agent").options(options);
        let (client, link) = c.connect(NoTls).await.map_err(|e| words(&e))?;
        tokio::spawn(link);
        Ok(client)
    }
    async fn set_password(&self, c: &Client) -> Result<(), String> {
        let p = fs::read(self.setup.secret.join("password")).map_err(|e| e.to_string())?;
        // Only a verifier goes to the server. It holds letters, digits and `$:+/=`, never a quote.
        let sql = format!("ALTER ROLE postgres PASSWORD '{}'", scram_sha_256(p.trim_ascii()));
        c.batch_execute(&sql).await.map_err(|e| words(&e))
    }
}
/// A file that only we can read. Two writers cannot meet: the folder is in the memory of this container, `start`
/// is over before the tasks begin that write later, and only one copy of a living database runs at a time.
pub(super) fn private(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let new = path.with_extension("new");
    let _ = fs::remove_file(&new);
    fs::write(&new, b"")?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o600))?;
    fs::write(&new, content)?;
    fs::rename(&new, path)
}
pub(super) fn words(e: &tokio_postgres::Error) -> String {
    e.as_db_error().map_or_else(|| e.to_string(), |d| format!("{} ({})", d.message(), d.code().code()))
}
async fn look(c: &Client) -> Result<Seen, String> {
    let sql = "SELECT pg_is_in_recovery(), t.timeline_id::bigint, current_setting('server_version'),
                      CASE WHEN pg_is_in_recovery() THEN coalesce(pg_last_wal_replay_lsn()::text, '')
                           ELSE pg_current_wal_flush_lsn()::text END
               FROM pg_control_checkpoint() t";
    let r = c.query_one(sql, &[]).await.map_err(|e| words(&e))?;
    Ok(Seen { standby: r.get(0), timeline: r.get(1), version: r.get(2), position: r.get(3) })
}
async fn broken(c: &Client) -> Result<Vec<String>, String> {
    let mut out = vec![];
    for (name, want) in settings::PROMISE.into_iter().chain([("data_checksums", "on")]) {
        let sql = "SELECT setting FROM pg_settings WHERE name = $1";
        let is: Option<String> = c.query_opt(sql, &[&name]).await.map_err(|e| words(&e))?.map(|r| r.get(0));
        if is.as_deref() != Some(want) {
            out.push(format!("{name} is {}", is.unwrap_or("missing".into())));
        }
    }
    Ok(out)
}
/// The limit of the container, or the memory of the machine.
fn memory() -> u64 {
    let limit = fs::read_to_string("/sys/fs/cgroup/memory.max").ok().and_then(|s| s.trim().parse().ok());
    let all = || {
        let s = fs::read_to_string("/proc/meminfo").ok()?;
        let line = s.lines().find(|l| l.starts_with("MemTotal:"))?.to_owned();
        line.split_whitespace().nth(1)?.parse::<u64>().ok().map(|k| k * 1024)
    };
    limit.or_else(all).unwrap_or(512 << 20)
}
