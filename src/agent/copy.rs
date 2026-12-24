//! Copies a living database into this one, and compares every table. The old one is only read, with a login that
//! can only read. Both are compared in the state of one moment, so writes during a rehearsal are no difference.
use super::run::{Agent, say, words};
use kermanich_model::Value;
use rustix::process::Pid;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_postgres::{Client, NoTls};

/// Here lies what closes a database that has moved. It is not copied.
pub const MOVED: &str = "kermanich_moved";

/// The database to copy, and a login for it.
#[derive(Clone)]
pub struct Living {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    /// The file with the password.
    pub password: PathBuf,
}
impl Living {
    /// `None` only if nothing was named.
    pub fn read(get: impl Fn(&str) -> Option<String>, password: PathBuf) -> Result<Option<Living>, String> {
        let need = |k: &str| get(k).ok_or_else(|| format!("the database to copy has no {k}"));
        if get("HOST").is_none() {
            return Ok(None);
        }
        let port = get("PORT").map_or(Ok(super::settings::PORT), |p| p.parse());
        let port = port.map_err(|_| "the port of the database to copy is no port")?;
        Ok(Some(Living {
            host: need("HOST")?,
            port,
            database: need("DATABASE")?,
            user: need("USER")?,
            password,
        }))
    }
    fn secret(&self) -> Result<String, String> {
        let p = std::fs::read_to_string(&self.password)
            .map_err(|e| format!("{}: {e}", self.password.display()))?;
        Ok(p.trim_end_matches('\n').to_owned())
    }
    async fn connect(&self) -> Result<Client, String> {
        let mut c = tokio_postgres::Config::new();
        c.host(&self.host).port(self.port).user(&self.user).password(self.secret()?).dbname(&self.database);
        c.application_name("kermanich copy").connect_timeout(Duration::from_secs(10)).options(SAME);
        let (client, link) = c.connect(NoTls).await.map_err(|e| words(&e))?;
        tokio::spawn(link);
        Ok(client)
    }
}
/// Both sides write values as text in the same way.
const SAME: &str = "-c statement_timeout=0 -c idle_in_transaction_session_timeout=0 -c TimeZone=UTC -c DateStyle=ISO \
                    -c IntervalStyle=postgres -c extra_float_digits=1 -c bytea_output=hex -c search_path=pg_catalog";

/// One copy, as the engine gets to see it.
#[derive(Clone, Debug)]
pub struct Copying {
    pub number: i64,
    /// `running`, `good`, `different` or `failed`.
    pub word: &'static str,
    pub text: String,
    pub bytes: i64,
    pub seconds: u64,
}
impl Copying {
    pub fn value(&self) -> Value {
        Value::map([
            ("number", Value::Int(self.number)),
            ("word", Value::text(self.word)),
            ("text", Value::text(self.text.clone())),
            ("bytes", Value::Int(self.bytes)),
            ("seconds", Value::Int(self.seconds as i64)),
        ])
    }
}
enum Bad {
    Different(String),
    Failed(String),
}
impl From<String> for Bad {
    fn from(e: String) -> Bad {
        Bad::Failed(e)
    }
}

/// Tables with their number of rows and a sum over all rows that does not depend on their order.
type Tables = Vec<(String, i64, String)>;
const OURS: &str =
    "n.nspname NOT LIKE 'pg\\_%' AND n.nspname NOT IN ('information_schema', 'kermanich_moved')
    AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                    AND d.deptype = 'e')";
async fn names(c: &Client) -> Result<Vec<String>, String> {
    let sql = format!(
        "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind = 'r' AND c.relpersistence <> 't' AND {OURS} ORDER BY 1"
    );
    Ok(c.query(&sql, &[]).await.map_err(|e| words(&e))?.iter().map(|r| r.get(0)).collect())
}
async fn sums(c: &Client, names: &[String]) -> Result<Tables, String> {
    let mut all = vec![];
    for t in names {
        let sql = format!(
            "SELECT count(*), coalesce(sum(hashtextextended((t.*)::text, 0)), 0)::text FROM ONLY {t} AS t"
        );
        let r = c.query_one(&sql, &[]).await.map_err(|e| format!("{t}: {}", words(&e)))?;
        all.push((t.clone(), r.get(0), r.get(1)));
    }
    Ok(all)
}
/// Sequences stand outside of transactions, so they are equal only when nobody writes.
async fn sequences(c: &Client) -> Result<Vec<String>, String> {
    let sql =
        "SELECT format('%I.%I is at %s', schemaname, sequencename, coalesce(last_value::text, 'its start'))
               FROM pg_sequences ORDER BY 1";
    Ok(c.query(sql, &[]).await.map_err(|e| words(&e))?.iter().map(|r| r.get(0)).collect())
}
fn compare(old: &Tables, new: &Tables) -> Result<(), String> {
    for (t, rows, sum) in old {
        match new.iter().find(|n| n.0 == *t) {
            None => return Err(format!("the table {t} is missing")),
            Some((_, r, _)) if r != rows => return Err(format!("the table {t} has {r} rows and not {rows}")),
            Some((_, _, s)) if s != sum => return Err(format!("the rows of the table {t} differ")),
            _ => {}
        }
    }
    match new.iter().find(|n| !old.iter().any(|o| o.0 == n.0)) {
        Some(more) => Err(format!("there is a table {} that the old one does not have", more.0)),
        None => Ok(()),
    }
}

impl Agent {
    /// Starts a copy. The same number again changes nothing.
    pub(super) fn copy(self: &Arc<Self>, number: i64, database: String, real: bool) -> Result<(), String> {
        let from = match &self.setup.living {
            Ok(Some(l)) => l.clone(),
            Ok(None) => return Err("this copy was given no database to copy".into()),
            Err(why) => return Err(why.clone()),
        };
        {
            let mut s = self.state.lock().unwrap();
            match &s.copy {
                Some(c) if c.number == number => return Ok(()),
                Some(c) if c.word == "running" => return Err(format!("the copy {} still runs", c.number)),
                _ => {}
            }
            s.copy = Some(Copying { number, word: "running", text: String::new(), bytes: 0, seconds: 0 });
        }
        let me = self.clone();
        tokio::spawn(async move {
            let began = Instant::now();
            let done = me.copy_all(&from, &database, real).await;
            let mut s = me.state.lock().unwrap();
            let Some(c) = s.copy.as_mut() else { return };
            c.seconds = began.elapsed().as_secs().max(1);
            (c.word, c.text) = match done {
                Ok(tables) => ("good", format!("{tables} tables are equal")),
                Err(Bad::Different(why)) => ("different", why),
                Err(Bad::Failed(why)) => ("failed", why),
            };
            say(&format!("copy {number}: {}. {}", c.word, c.text));
        });
        Ok(())
    }
    async fn copy_all(&self, from: &Living, database: &str, real: bool) -> Result<usize, Bad> {
        let new = self.connect_to(database, SAME).await?;
        if !names(&new).await?.is_empty() {
            return Err(Bad::Failed(format!("the database {database} is not empty")));
        }
        let old = from.connect().await?;
        let e = |e: tokio_postgres::Error| words(&e);
        old.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(e)?;
        let sql = "SELECT pg_export_snapshot(), pg_database_size(current_database()),
                          (SELECT count(*) FROM pg_largeobject_metadata)";
        let r = old.query_one(sql, &[]).await.map_err(e)?;
        let (snapshot, bytes, large): (String, i64, i64) = (r.get(0), r.get(1), r.get(2));
        if let Some(c) = self.state.lock().unwrap().copy.as_mut() {
            c.bytes = bytes;
        }
        if large > 0 {
            // Our login cannot read them, and nothing may be missing without a word.
            return Err(Bad::Failed(format!(
                "it holds {large} large objects, and those cannot be copied yet"
            )));
        }
        // Most extensions may only be made by the administrator, and the rest is restored as the owner.
        let sql = "SELECT extname::text FROM pg_extension WHERE extname <> 'plpgsql'";
        for r in old.query(sql, &[]).await.map_err(e)? {
            let name: String = r.get(0);
            let sql =
                format!("CREATE EXTENSION IF NOT EXISTS \"{}\" SCHEMA public", name.replace('"', "\"\""));
            new.batch_execute(&sql).await.map_err(|e| format!("extension {name}: {}", words(&e)))?;
        }
        let pass = self.setup.run.join("living.pgpass");
        super::run::private(&pass, format!("*:*:*:*:{}\n", from.secret()?).as_bytes())
            .map_err(|e| e.to_string())?;
        let names_old = names(&old).await?;
        for section in ["pre-data", "data", "post-data"] {
            let dump = self.dump(from, &snapshot, &pass, section);
            self.section(dump, database, section).await?;
        }
        let _ = std::fs::remove_file(&pass);
        let (a, b) = tokio::join!(sums(&old, &names_old), async { sums(&new, &names(&new).await?).await });
        compare(&a?, &b?).map_err(Bad::Different)?;
        if real {
            let (a, b) = (sequences(&old).await?, sequences(&new).await?);
            if let Some(x) = a.iter().find(|x| !b.contains(x)) {
                return Err(Bad::Different(format!("in the old one the sequence {x}")));
            }
        }
        new.batch_execute("ANALYZE").await.map_err(e)?;
        Ok(names_old.len())
    }
    fn dump(&self, from: &Living, snapshot: &str, pass: &Path, section: &str) -> Command {
        let mut c = Command::new(self.setup.bin.join("pg_dump"));
        c.args(["--format=custom", "--no-owner", "--no-acl", "--no-password", "--no-publications"]);
        c.args(["--no-subscriptions", "--compress=none"]).arg(format!("--section={section}"));
        c.arg(format!("--exclude-schema={MOVED}")).arg(format!("--snapshot={snapshot}"));
        c.arg(format!("--host={}", from.host)).arg(format!("--port={}", from.port));
        c.arg(format!("--username={}", from.user));
        c.arg(format!("--dbname={}", from.database)).env("PGPASSFILE", pass);
        c
    }
    /// The rows go straight over. The other two parts are small, and lines that only an administrator may
    /// restore are left out.
    async fn section(&self, mut dump: Command, database: &str, section: &str) -> Result<(), String> {
        let restore = |more: &[String]| {
            let mut c = Command::new(self.setup.bin.join("pg_restore"));
            c.arg(format!("--host={}", self.socket().display()));
            c.arg(format!("--port={}", super::settings::PORT)).arg(format!("--dbname={database}"));
            c.args(["--username=postgres", "--no-password", "--exit-on-error", "--no-owner", "--no-acl"]);
            c.arg(format!("--role={database}_owner")).args(more);
            c
        };
        if section == "data" {
            let mut d = spawn(dump.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
            let from = d.0.stdout.take().ok_or("no output")?;
            let mut r = spawn(restore(&[]).stdin(from).stdout(Stdio::null()).stderr(Stdio::piped()))?;
            let (a, b) = tokio::join!(self.end(&mut d), self.end(&mut r));
            // The first one says what is wrong. The other one then only misses its input.
            return a.and(b);
        }
        let file = self.setup.disks.wal.join("copy.dump");
        let list = self.setup.run.join("copy.list");
        let mut d = spawn(dump.arg(format!("--file={}", file.display())).stderr(Stdio::piped()))?;
        self.end(&mut d).await?;
        let shown = file.display().to_string();
        let all = self.ask(&self.setup.bin.join("pg_restore"), &["--list".into(), shown.clone()]).await?;
        let ours = |l: &&str| ![" EVENT TRIGGER ", " EXTENSION "].iter().any(|x| l.contains(x));
        let all: Vec<&str> = all.lines().filter(ours).collect();
        std::fs::write(&list, all.join("\n") + "\n").map_err(|e| e.to_string())?;
        let mut r = spawn(
            restore(&[format!("--use-list={}", list.display()), shown])
                .stdout(Stdio::null())
                .stderr(Stdio::piped()),
        )?;
        let done = self.end(&mut r).await;
        for f in [&file, &list] {
            let _ = std::fs::remove_file(f);
        }
        done
    }
    async fn end(&self, c: &mut (std::process::Child, Pid)) -> Result<(), String> {
        let mut err = c.0.stderr.take().ok_or("no output")?;
        let text = tokio::task::spawn_blocking(move || {
            let mut all = vec![];
            let _ = err.by_ref().take(1 << 20).read_to_end(&mut all);
            // Read to the end, or the program would wait for us.
            let _ = std::io::copy(&mut err, &mut std::io::sink());
            String::from_utf8_lossy(&all).into_owned()
        });
        let how = self.ended.of(c.1).await;
        let text = text.await.unwrap_or_default();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).take(4).collect();
        how.map_err(|how| if lines.is_empty() { how } else { lines.join(" ") })
    }
}
fn spawn(c: &mut Command) -> Result<(std::process::Child, Pid), String> {
    let name = Path::new(c.get_program()).file_name().unwrap_or_default().to_string_lossy().into_owned();
    let child = c.env("LC_ALL", "C.UTF-8").env("TZ", "UTC").spawn().map_err(|e| format!("{name}: {e}"))?;
    let pid = Pid::from_raw(child.id() as i32).ok_or("no process")?;
    Ok((child, pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_difference_is_named() {
        let t = |l: &[(&str, i64, &str)]| -> Tables {
            l.iter().map(|(n, r, s)| ((*n).to_owned(), *r, (*s).to_owned())).collect()
        };
        let old = t(&[("public.a", 2, "7"), ("public.b", 0, "0")]);
        assert_eq!(compare(&old, &old), Ok(()));
        let says = |new: &[(&str, i64, &str)], what: &str| {
            let why = compare(&old, &t(new)).unwrap_err();
            assert!(why.contains(what), "{why}");
        };
        says(&[("public.a", 2, "7")], "public.b is missing");
        says(&[("public.a", 1, "7"), ("public.b", 0, "0")], "public.a has 1 rows and not 2");
        says(&[("public.a", 2, "8"), ("public.b", 0, "0")], "rows of the table public.a differ");
        says(&[("public.a", 2, "7"), ("public.b", 0, "0"), ("public.c", 0, "0")], "public.c");
    }
    #[test]
    fn half_a_source_is_a_mistake() {
        let get = |l: &'static [(&'static str, &'static str)]| {
            move |k: &str| l.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
        };
        assert!(Living::read(get(&[]), "x".into()).unwrap().is_none());
        assert!(Living::read(get(&[("HOST", "h")]), "x".into()).is_err());
        let all = &[("HOST", "h"), ("DATABASE", "d"), ("USER", "u")];
        assert!(Living::read(get(all), "x".into()).unwrap().is_some());
    }
}
