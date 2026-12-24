//! Backup with pgBackRest: where to, when, and what a person gets to see of it.
//!
//! pgBackRest (MIT) is run as a program, unmodified. The log goes away all the time through `archive_command`;
//! whole copies and differences are started from here. What the bucket holds is read again each time, and an
//! answer that cannot be read is "not known", never "nothing there".
use kermanich_model::Value;
use serde_json::Value as J;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const STANZA: &str = "main";
const DAY: u64 = 86_400;

/// Where the backups of one database lie, and with which login. Never printed.
#[derive(Clone)]
pub struct Place {
    pub endpoint: String,
    pub port: u16,
    pub bucket: String,
    pub region: String,
    /// Below it each database has a folder named by its number, so two histories never mix.
    pub folder: String,
    /// The authorities that may have signed the certificate of the server: its own one, or the public ones.
    pub ca: PathBuf,
    /// For how many days any moment can be restored.
    pub days: u32,
    /// `Postgres/orders`, for people at the backup server.
    pub name: Option<String>,
    key: String,
    secret: String,
    /// Everything is encrypted with it before it leaves the machine.
    cipher: String,
}
/// The public authorities in our image, as `image::AUTHORITIES` puts them there.
pub(super) const PUBLIC: &str = "/etc/ssl/certs/ca-certificates.crt";
const NO_CA: &str = "the login for backups has no `ca`, and this image knows no public authorities. Put the \
                     certificate of the authority that signed the one of the S3 server into the secret, as `ca`";
/// One line, without anything that could begin a new setting.
fn line(what: &str, s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err(format!("{what} is empty or holds a character that it may not"));
    }
    Ok(s.to_owned())
}
impl Place {
    /// `login` is the folder with the files `key` and `secret`, and `ca` if the server has an authority of its
    /// own. `cipher` is the file with our key. `None` only if no place was named: half a place is a mistake and
    /// not "no backup".
    pub fn read(
        env: impl Fn(&str) -> Option<String>,
        login: &Path,
        cipher: &Path,
    ) -> Result<Option<Place>, String> {
        let get = |k: &str| env(k).filter(|v| !v.is_empty());
        let Some(bucket) = get("BUCKET") else { return Ok(None) };
        let need = |k: &str| {
            get(k).ok_or_else(|| format!("the place for backups has no {k}")).and_then(|v| line(k, &v))
        };
        let file = |p: &Path| {
            let s = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
            line(&p.display().to_string(), &s)
        };
        let number =
            |k: &str, or: u32| get(k).map_or(Ok(or), |v| v.parse().map_err(|_| format!("{k} is no number")));
        let folder = need("FOLDER")?;
        if !folder.starts_with('/') || folder.split('/').any(|p| p == "..") {
            return Err("the folder for backups is no full path".into());
        }
        let cipher = file(cipher)?;
        if cipher.len() < 32 {
            return Err("the key of the backups is too short".into());
        }
        Ok(Some(Place {
            endpoint: need("ENDPOINT")?,
            port: u16::try_from(number("PORT", 443)?).map_err(|e| e.to_string())?,
            bucket: line("BUCKET", &bucket)?,
            region: get("REGION").unwrap_or("us-east-1".into()),
            folder: folder.trim_end_matches('/').to_owned(),
            // "Not there" is an answer. "Not readable" is none.
            ca: match login.join("ca").try_exists() {
                Ok(true) => login.join("ca"),
                Ok(false) if Path::new(PUBLIC).exists() => PUBLIC.into(),
                Ok(false) => return Err(NO_CA.into()),
                Err(e) => return Err(format!("{}/ca: {e}", login.display())),
            },
            days: number("DAYS", 14)?.max(1),
            name: get("NAME"),
            key: file(&login.join("key"))?,
            secret: file(&login.join("secret"))?,
            cipher,
        }))
    }
    pub(super) fn login(&self) -> (&str, &str) {
        (&self.key, &self.secret)
    }
    /// The settings of pgBackRest. Never `archive-push-queue-max`: it throws the log away and says that all is well.
    pub fn config(&self, system: u64, data: &Path, socket: &Path, run: &Path) -> String {
        let run = run.display();
        format!(
            "[global]\nrepo1-type=s3\nrepo1-path={}/{system}\nrepo1-s3-bucket={}\nrepo1-s3-endpoint={}\n\
             repo1-storage-port={}\nrepo1-s3-region={}\nrepo1-s3-uri-style=path\nrepo1-s3-key={}\n\
             repo1-s3-key-secret={}\nrepo1-storage-ca-file={}\nrepo1-cipher-type=aes-256-cbc\nrepo1-cipher-pass={}\n\
             repo1-retention-full-type=time\nrepo1-retention-full={}\nrepo1-bundle=y\nrepo1-block=y\nstart-fast=y\nprocess-max=2\n\
             compress-type=zst\nlog-level-console=off\nlog-level-stderr=error\nlog-level-file=off\nlock-path={run}/lock\n\
             spool-path={run}/spool\n\n[{STANZA}]\npg1-path={}\npg1-port={}\npg1-socket-path={}\n",
            self.folder,
            self.bucket,
            self.endpoint,
            self.port,
            self.region,
            self.key,
            self.secret,
            self.ca.display(),
            self.cipher,
            self.days,
            data.display(),
            super::settings::PORT,
            socket.display(),
        )
    }
}

/// Which history of the source, and up to when.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub system: u64,
    /// `2026-12-22 14:20:00+00`, or `newest`.
    pub at: String,
}
pub use crate::names::NEWEST;
impl Source {
    pub fn of(v: &Value) -> Result<Source, String> {
        let text =
            |k: &str| v.get(k).and_then(Value::as_text).ok_or_else(|| format!("the order has no `{k}`"));
        let at = line("at", text("at")?)?;
        // Digits and signs of a moment, with its zone: without one it would mean another hour on another machine.
        let shape =
            at.len() >= 20 && at.starts_with("20") && at.bytes().all(|b| b"0123456789-:. +".contains(&b));
        if at != NEWEST && (!shape || !at.ends_with("+00")) {
            return Err(format!("`{at}` is no moment such as 2026-12-22 14:20:00+00"));
        }
        let system = text("system")?.parse().map_err(|_| "the number of the source is no number")?;
        Ok(Source { system, at })
    }
    pub fn value(&self) -> Value {
        Value::map([("system", Value::text(self.system.to_string())), ("at", Value::text(self.at.clone()))])
    }
    /// What PostgreSQL runs for each piece of the log that it needs.
    pub fn restore_command(config: &Path) -> String {
        format!("pgbackrest --config={} --stanza={STANZA} archive-get %f \"%p\"", config.display())
    }
}

/// Seconds of 1970 as PostgreSQL reads them.
pub fn moment(t: u64) -> String {
    // Days to a date after Howard Hinnant, "chrono-Compatible Low-Level Date Algorithms" (public domain).
    let (z, s) = (t / DAY + 719_468, t % DAY);
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year}-{month:02}-{day:02} {:02}:{:02}:{:02}+00", s / 3600, s / 60 % 60, s % 60)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Full,
    Diff,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    pub label: String,
    pub full: bool,
    /// Seconds of 1970, when it was whole.
    pub stop: u64,
    /// Bytes of the database.
    pub size: u64,
    /// pgBackRest found damaged pages in the database while it copied.
    pub damaged: bool,
}
/// What the bucket holds, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Held(pub Vec<Copy>);

/// Reads `info --output=json`. Anything that is not understood is an error.
pub fn held(text: &str) -> Result<Held, String> {
    let j: J =
        serde_json::from_str(text).map_err(|e| format!("the list of the backups cannot be read: {e}"))?;
    let all = j.as_array().ok_or("the list of the backups is no list")?;
    let Some(one) = all.iter().find(|s| s["name"] == STANZA) else {
        // Nothing was ever written there: pgBackRest says so with an empty list.
        return if all.is_empty() {
            Ok(Held::default())
        } else {
            Err("the backups there are of another kind".into())
        };
    };
    // 0 good, 1 no such place yet, 2 no backup yet. Everything else is trouble, and then the list is not whole.
    match one["status"]["code"].as_i64() {
        Some(0) => {}
        Some(1 | 2) => return Ok(Held::default()),
        c => {
            return Err(format!(
                "the place says: {} ({c:?})",
                one["status"]["message"].as_str().unwrap_or("?")
            ));
        }
    }
    let copy = |b: &J| {
        Some(Copy {
            label: b["label"].as_str()?.to_owned(),
            full: b["type"].as_str()? == "full",
            stop: b["timestamp"]["stop"].as_u64()?,
            size: b["info"]["size"].as_u64()?,
            damaged: b["error"].as_bool().unwrap_or(false),
        })
    };
    let mut l = one["backup"]
        .as_array()
        .and_then(|l| l.iter().map(copy).collect::<Option<Vec<_>>>())
        .ok_or("the list of the backups misses something")?;
    l.sort_by_key(|c| c.stop);
    Ok(Held(l))
}
impl Held {
    /// A moment for the weekly test. One time in two it is the newest state, else any moment between the first
    /// whole copy and the last copy. `chance` is any number.
    pub fn any(&self, now: u64, chance: u64) -> Result<String, String> {
        let first = self.0.iter().find(|c| c.full).ok_or("there is no backup to test")?.stop;
        let last = self.0.last().map_or(first, |c| c.stop).min(now);
        // The first minute has perhaps no change after it.
        let room = last.saturating_sub(first + 60);
        if room == 0 || chance.is_multiple_of(2) {
            return Ok(NEWEST.into());
        }
        Ok(moment(first + chance / 2 % room))
    }
    /// The oldest moment that can be restored, in seconds since 1970.
    pub fn since(&self) -> Option<u64> {
        self.0.iter().find(|c| c.full).map(|c| c.stop)
    }
    /// What is due now: a whole copy each week, a difference each day.
    pub fn due(&self, now: u64) -> Option<Kind> {
        // A clock that was wrong once must not stop backups for years, so a copy of the future does not count.
        let age = |full: bool| {
            self.0
                .iter()
                .filter(|c| c.stop <= now + 3600 && (c.full || !full))
                .map(|c| now.saturating_sub(c.stop))
                .min()
        };
        match (age(true), age(false)) {
            (Some(f), _) if f >= 7 * DAY => Some(Kind::Full),
            (None, _) => Some(Kind::Full),
            (_, Some(any)) if any >= DAY => Some(Kind::Diff),
            _ => None,
        }
    }
}

/// How long the oldest piece of the log waits to be sent, from the marks that PostgreSQL makes.
pub fn waits(pg: &Path, now: SystemTime) -> io::Result<Option<Duration>> {
    let mut oldest = None;
    for e in fs::read_dir(pg.join("pg_wal/archive_status"))? {
        let e = e?;
        if e.path().extension().is_some_and(|x| x == "ready") {
            let made = match e.metadata().and_then(|m| m.modified()) {
                Ok(t) => t,
                // Sent in this moment.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            oldest = Some(oldest.map_or(made, |o: SystemTime| o.min(made)));
        }
    }
    Ok(oldest.map(|t| now.duration_since(t).unwrap_or_default()))
}

/// What the agent knows, for the engine.
#[derive(Clone, Debug, Default)]
pub struct Known {
    /// Of the last answer of the place, and when it came.
    pub held: Option<(Held, u64)>,
    pub waits: Option<Duration>,
    /// The last thing that went wrong and is not mended.
    pub trouble: Option<String>,
    pub busy: Option<Kind>,
}
/// So long the log may wait before somebody should know.
pub const BEHIND: Duration = Duration::from_secs(300);
impl Known {
    /// `good`, `behind`, `not known` or `never`: the same words as for a `Volume`.
    pub fn word(&self) -> &'static str {
        match &self.held {
            None => "not known",
            Some((h, _)) if h.0.is_empty() => "never",
            _ if self.trouble.is_some() || self.waits.is_some_and(|w| w > BEHIND) => "behind",
            _ => "good",
        }
    }
    pub fn value(&self) -> Value {
        let mut m = std::collections::BTreeMap::from([("word".to_owned(), Value::text(self.word()))]);
        let mut put = |k: &str, v: Value| drop(m.insert(k.to_owned(), v));
        if let Some((h, at)) = &self.held {
            put("asked", Value::Int(*at as i64));
            if let (Some(first), Some(last)) = (h.0.iter().find(|c| c.full), h.0.last()) {
                put("from", Value::Int(first.stop as i64));
                put("last", Value::Int(last.stop as i64));
                put("size", Value::Int(last.size as i64));
                put("damaged", Value::Bool(last.damaged));
            }
            if let Some(f) = h.0.iter().rfind(|c| c.full) {
                put("lastFull", Value::Int(f.stop as i64));
            }
        }
        if let Some(w) = self.waits {
            put("logWaitsSeconds", Value::Int(w.as_secs() as i64));
        }
        if let Some(t) = &self.trouble {
            put("trouble", Value::text(t.clone()));
        }
        if let Some(k) = self.busy {
            put("busy", Value::text(if k == Kind::Full { "full" } else { "difference" }));
        }
        Value::Map(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn info(code: i64, backups: &str) -> String {
        format!(r#"[{{"name":"main","status":{{"code":{code},"message":"x"}},"backup":[{backups}]}}]"#)
    }
    fn one(kind: &str, stop: u64) -> String {
        format!(
            r#"{{"label":"L{stop}","type":"{kind}","error":false,"timestamp":{{"start":1,"stop":{stop}}},"info":{{"size":7}}}}"#
        )
    }
    #[test]
    fn what_is_not_understood_is_never_nothing() {
        assert_eq!(held("[]"), Ok(Held::default()));
        assert_eq!(held(&info(2, "")), Ok(Held::default()));
        assert_eq!(held(&info(0, &one("full", 5))).unwrap().0.len(), 1);
        for bad in
            ["", "{}", "[{}]", &info(99, ""), &info(0, r#"{"label":"L"}"#), &info(0, &one("full", 5))[..40]]
        {
            assert!(held(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn a_whole_copy_each_week_and_a_difference_each_day() {
        let now = 100 * DAY;
        let due = |l: &[(&str, u64)]| {
            let l: Vec<String> = l.iter().map(|(k, days)| one(k, now - days * DAY)).collect();
            held(&info(0, &l.join(","))).unwrap().due(now)
        };
        assert_eq!(due(&[]), Some(Kind::Full));
        assert_eq!(due(&[("full", 0)]), None);
        assert_eq!(due(&[("full", 1)]), Some(Kind::Diff));
        assert_eq!(due(&[("full", 3), ("diff", 0)]), None);
        assert_eq!(due(&[("full", 7), ("diff", 0)]), Some(Kind::Full));
        let future = held(&info(0, &one("full", now + 9 * DAY))).unwrap();
        assert_eq!(future.due(now), Some(Kind::Full), "a wrong clock does not stop backups");
    }
    #[test]
    fn words_never_promise_what_nobody_knows() {
        let mut k = Known::default();
        assert_eq!(k.word(), "not known");
        k.held = Some((Held::default(), 1));
        assert_eq!(k.word(), "never");
        k.held = Some((held(&info(0, &one("full", 5))).unwrap(), 1));
        assert_eq!(k.word(), "good");
        k.waits = Some(BEHIND + Duration::from_secs(1));
        assert_eq!(k.word(), "behind");
    }
    #[test]
    fn a_source_is_exact() {
        let v = |at: &str| Value::map([("system", Value::text("42")), ("at", at.into())]);
        let s = Source::of(&v("2026-12-22 14:20:00+00")).unwrap();
        assert_eq!(s.system, 42);
        assert_eq!(Source::of(&s.value()), Ok(s));
        for bad in ["", "2026-12-22 14:20:00", "yesterday", "2026-12-22 14:20:00+00' --x"] {
            assert!(Source::of(&v(bad)).is_err(), "{bad}");
        }
    }
    #[test]
    fn a_test_takes_a_moment_that_is_there() {
        assert_eq!(moment(951_782_399), "2000-02-28 23:59:59+00");
        assert_eq!(moment(951_782_400), "2000-02-29 00:00:00+00");
        assert_eq!(moment(1_798_761_599), "2026-12-31 23:59:59+00");
        assert!(Held::default().any(9, 1).is_err(), "no backup is no good backup");
        let two = held(&info(0, &[one("full", 951_782_000), one("diff", 951_783_000)].join(","))).unwrap();
        let now = 951_790_000;
        assert_eq!(two.any(now, 4).unwrap(), NEWEST);
        assert_eq!(two.any(now, 2 * 400 + 1).unwrap(), "2000-02-29 00:00:00+00");
        for chance in 0..5000 {
            let at = two.any(now, chance).unwrap();
            assert!(at == NEWEST || (*moment(951_782_000) <= *at && *at < *moment(951_783_000)), "{at}");
            assert!(Source::of(&Value::map([("system", "1".into()), ("at", at.as_str().into())])).is_ok());
        }
    }
    #[test]
    fn half_a_place_is_a_mistake() {
        let dir = std::env::temp_dir().join(format!("kerm-pg-place-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (k, v) in [
            ("ca", "PEM"),
            ("key", "K\n"),
            ("secret", "S\n"),
            ("cipher", "0123456789012345678901234567890123\n"),
        ] {
            fs::write(dir.join(k), v).unwrap();
        }
        let env = |l: &'static [(&'static str, &'static str)]| {
            move |k: &str| l.iter().find(|(n, _)| k == *n).map(|(_, v)| (*v).to_owned())
        };
        assert!(Place::read(env(&[]), &dir, &dir.join("cipher")).unwrap().is_none());
        assert!(Place::read(env(&[("BUCKET", "b")]), &dir, &dir.join("cipher")).is_err());
        let all = &[("BUCKET", "b"), ("ENDPOINT", "s3.example.com"), ("FOLDER", "/x/postgres/1/")];
        let p = Place::read(env(all), &dir, &dir.join("cipher")).unwrap().unwrap();
        let c = p.config(42, Path::new("/data/pg"), Path::new("/run/s"), Path::new("/run"));
        assert!(
            c.contains("repo1-path=/x/postgres/1/42\n") && c.contains("repo1-retention-full=14\n"),
            "{c}"
        );
        assert!(!c.contains("queue-max"));
        let more = &[("BUCKET", "b\nrepo1-cipher-type=none"), ("ENDPOINT", "s"), ("FOLDER", "/x")];
        assert!(
            Place::read(env(more), &dir, &dir.join("cipher")).is_err(),
            "nobody adds a setting through a name"
        );
        assert!(c.contains("/ca\n"));
        assert_eq!(PUBLIC, format!("/{}", crate::image::AUTHORITIES), "where the image puts them");
        fs::remove_file(dir.join("ca")).unwrap();
        if !Path::new(PUBLIC).exists() {
            assert_eq!(Place::read(env(all), &dir, &dir.join("cipher")).err().unwrap(), NO_CA);
        }
        fs::write(dir.join("ca"), "PEM").unwrap();
        fs::write(dir.join("cipher"), "").unwrap();
        assert!(Place::read(env(all), &dir, &dir.join("cipher")).is_err(), "never without encryption");
        fs::remove_dir_all(&dir).unwrap();
    }
}
