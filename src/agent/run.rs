//! The life of one copy: look at the disks, wait for an order if they are empty, run PostgreSQL, stop it.
//!
//! If PostgreSQL ends by itself, the agent ends as well. Then the container is over with everything in it,
//! and the machine starts a clean one. So no half-dead process of the old server is ever left beside a new.
use super::{
    disk::{Disks, Holds},
    http,
    keys::Keys,
    settings::{self, Files, Room},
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
}
impl Setup {
    pub fn from_env() -> Result<Setup, String> {
        let env = |k: &str, or: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or(or.into());
        let number = |k: &str, or: &str| env(k, or).parse::<u64>().map_err(|_| format!("{k} is no number"));
        let names: Vec<String> =
            env("KERMANICH_NAMES", "localhost").split(',').map(|n| n.trim().to_owned()).collect();
        Ok(Setup {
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
struct State {
    phase: Phase,
    /// Since when, in milliseconds of 1970.
    since: u64,
    /// Why it is in this phase, or what went wrong last.
    text: String,
    system: Option<u64>,
    /// The last good answer of PostgreSQL.
    seen: Option<Seen>,
    /// The first question that it left open.
    silent: Option<Instant>,
    /// Settings of the promise that are not as they have to be.
    broken: Vec<String>,
}
#[derive(Clone)]
struct Seen {
    timeline: i64,
    standby: bool,
    position: String,
    version: String,
}

pub struct Agent {
    setup: Setup,
    state: Mutex<State>,
    /// The order to make a new database was given.
    make: watch::Sender<bool>,
    /// Both disks, locked for as long as the agent lives.
    held: Mutex<Vec<fs::File>>,
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}
fn say(text: &str) {
    eprintln!("kermanich-postgres-agent: {text}");
}
impl Agent {
    pub fn new(setup: Setup) -> Agent {
        let state = State {
            phase: Phase::Looking,
            since: now(),
            text: String::new(),
            system: None,
            seen: None,
            silent: None,
            broken: vec![],
        };
        Agent { setup, state: Mutex::new(state), make: watch::Sender::new(false), held: Mutex::default() }
    }
    fn enter(&self, phase: Phase, text: impl Into<String>) {
        let (mut s, text) = (self.state.lock().unwrap(), text.into());
        if s.phase != phase || s.text != text {
            say(&format!("{}. {text}", phase.word()));
            (s.phase, s.since, s.text) = (phase, now(), text);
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
            ("backup".into(), Value::text("none")),
        ]);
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

impl http::Answers for Agent {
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
            Some("make") => {
                let phase = self.state.lock().unwrap().phase;
                match phase {
                    Phase::Empty => drop(self.make.send_replace(true)),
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
            x => return Err(format!("no such order: {x:?}")),
        }
        Ok(self.value())
    }
}

/// The first program of a container inherits every process whose parent has ended, and has to collect it.
/// So all of them are collected here, ours included.
#[derive(Default)]
struct Ended {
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
    async fn of(&self, pid: Pid) -> Result<(), String> {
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
    let ended = Arc::new(Ended::default());
    ended.collect().map_err(e)?;
    let mut stop = signal(SignalKind::terminate()).map_err(e)?;
    let listener = TcpListener::bind(("0.0.0.0", setup.port)).await.map_err(e)?;
    let agent = Arc::new(Agent::new(setup));
    tokio::spawn(http::serve(listener, keys.orders(), agent.clone()));
    // Before PostgreSQL runs there is nothing to end in order. A half-made database starts again.
    let pid = tokio::select! {
        p = agent.prepare(&keys, &ended) => p?,
        _ = stop.recv() => return Ok(()),
    };
    let watching = tokio::spawn(agent.clone().watch());
    let ends = ended.of(pid);
    tokio::pin!(ends);
    let how = tokio::select! {
        how = &mut ends => {
            let how = how.err().unwrap_or("it ended by itself".into());
            return Err(format!("PostgreSQL is no longer there: {how}"));
        }
        _ = stop.recv() => {
            watching.abort();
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

impl Agent {
    /// Returns when PostgreSQL was started.
    async fn prepare(&self, keys: &Keys, ended: &Ended) -> Result<Pid, String> {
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
                    let _ = order.wait_for(|yes| *yes).await;
                    self.enter(Phase::Making, "makes a new database");
                    if let Err(why) = self.make_new(ended).await {
                        // The next order tries it again.
                        self.make.send_replace(false);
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
    async fn make_new(&self, ended: &Ended) -> Result<(), String> {
        let s = &self.setup;
        let name = format!("wal{:x}", now());
        let (data, wal) = s.disks.prepare(&name).map_err(|e| e.to_string())?;
        let args = settings::initdb(&data, &wal, &s.secret.join("password"));
        let pid = start(&s.bin.join("initdb"), &args).map_err(|e| e.to_string())?;
        ended.of(pid).await?;
        s.disks.finish().map_err(|e| e.to_string())
    }
    fn socket(&self) -> PathBuf {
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
        fs::create_dir_all(self.socket())?;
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
        let room = Room { memory: memory(), wal: space(&s.disks.wal)?.0 };
        let files = Files {
            hba: &hba,
            socket: &self.socket(),
            cert: &s.run.join("server.crt"),
            key: &s.run.join("server.key"),
            ca: &s.run.join("ca.crt"),
        };
        let mut args = vec!["-D".to_owned(), pg.display().to_string()];
        args.extend(settings::arguments(room, &files));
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
                    self.enter(Phase::Running, "");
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
        let mut c = tokio_postgres::Config::new();
        c.host_path(self.socket()).port(settings::PORT).user("postgres").dbname("postgres");
        c.application_name("kermanich agent").options("-c statement_timeout=8s -c lock_timeout=5s");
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
/// A file that only we can read.
fn private(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let new = path.with_extension("new");
    let _ = fs::remove_file(&new);
    fs::write(&new, b"")?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o600))?;
    fs::write(&new, content)?;
    fs::rename(&new, path)
}
fn words(e: &tokio_postgres::Error) -> String {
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
