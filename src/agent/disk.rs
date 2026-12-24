//! What lies on the two disks of a copy, and the one way to put a new database there.
//!
//! ```text
//! /data/pg              the database          /wal/<name>       its log, `pg_wal` points there
//! /data/new             one in the making     /wal/unfinished   names the log of one in the making
//! ```
//! `/wal/unfinished` is written first and removed last. So whatever a power cut leaves can be told from a
//! disk that was lost, and only the leavings of our own unfinished work are ever removed.
//!
//! Compared with CloudNativePG a2a22c88, internal/cmd/manager/instance/initdb and docs/src/failover.md:
//! there the operator decides from the Kubernetes API whether a volume is new. Here the disks say what
//! they hold, and without an order nothing is made.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Disks {
    pub data: PathBuf,
    pub wal: PathBuf,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Holds {
    /// Nothing at all, or the leavings of an `initdb` that never ended.
    Nothing,
    Database {
        system: u64,
    },
    /// Something that we neither use nor touch.
    Unclear(String),
}
/// The filesystem makes this one.
const OF_THE_DISK: &str = "lost+found";

/// Names in a folder. An error is an error, and never an empty folder.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut all = vec![];
    for e in fs::read_dir(dir).map_err(|e| told(dir, e))? {
        let name = e.map_err(|e| told(dir, e))?.file_name().to_string_lossy().into_owned();
        if name != OF_THE_DISK {
            all.push(name);
        }
    }
    all.sort();
    Ok(all)
}
fn told(p: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", p.display()))
}
fn sync(dir: &Path) -> io::Result<()> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(|e| told(dir, e))
}
/// Written, flushed, and only then under its name. The other name is fixed, so nothing piles up after power cuts.
/// Two writers cannot meet: only `make_new` comes here, once, and only with the lock on both disks.
pub fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    let mut f = File::create(&new).map_err(|e| told(&new, e))?;
    f.write_all(content).and_then(|()| f.sync_all()).map_err(|e| told(&new, e))?;
    fs::rename(&new, path).map_err(|e| told(path, e))?;
    path.parent().map_or(Ok(()), sync)
}
/// `None` only if the file is certainly not there.
fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(told(path, e)),
    }
}
/// A name that we made: letters and digits.
fn good(name: &str) -> bool {
    (4..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Disks {
    pub fn database(&self) -> PathBuf {
        self.data.join("pg")
    }
    fn making(&self) -> PathBuf {
        self.data.join("new")
    }
    fn unfinished(&self) -> PathBuf {
        self.wal.join("unfinished")
    }

    /// Changes nothing.
    pub fn look(&self) -> io::Result<Holds> {
        // `unfinished.new` is the same mark, cut off while it was written.
        let data = names(&self.data)?;
        let wal: Vec<String> = names(&self.wal)?.into_iter().filter(|n| n != "unfinished.new").collect();
        let mark = read(&self.unfinished())?;
        let has = |l: &[String], n: &str| l.iter().any(|x| x == n);
        let others = |l: &[String], known: &[&str]| -> Vec<String> {
            l.iter().filter(|n| !known.contains(&n.as_str())).cloned().collect()
        };
        let unclear = |why: String| Ok(Holds::Unclear(why));
        if has(&data, "pg") {
            let link = self.database().join("pg_wal");
            let to = fs::read_link(&link).map_err(|e| told(&link, e))?;
            if to.parent() != Some(&self.wal) {
                return unclear(format!("the log of the database lies in {}, not on its disk", to.display()));
            }
            let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !has(&wal, &name) {
                return unclear(format!(
                    "the database is there, but the disk for its log does not hold {name}. Without it the \
                     newest changes are gone"
                ));
            }
            return Ok(Holds::Database { system: self.system()? });
        }
        let odd = others(&data, &["new"]);
        if !odd.is_empty() {
            return unclear(format!("the disk for the data holds something else: {}", odd.join(", ")));
        }
        let ours = mark.as_deref().map(str::trim).filter(|m| good(m));
        let odd = others(&wal, &["unfinished", ours.unwrap_or_default()]);
        if !odd.is_empty() {
            return unclear(format!(
                "the disk for the data is empty, but that for the log is not ({}). A database was here",
                odd.join(", ")
            ));
        }
        Ok(Holds::Nothing)
    }

    /// The number that PostgreSQL gives each database at its birth: the first field of `pg_control`.
    fn system(&self) -> io::Result<u64> {
        let p = self.database().join("global/pg_control");
        let mut b = [0; 8];
        File::open(&p).and_then(|mut f| f.read_exact(&mut b)).map_err(|e| told(&p, e))?;
        // Both processors that we build for put the low byte first.
        match u64::from_le_bytes(b) {
            0 => Err(io::Error::other(format!("{} holds no identity", p.display()))),
            n => Ok(n),
        }
    }

    /// Removes the leavings of an unfinished one and gives the two folders for `initdb`.
    /// Refuses if anything else is there.
    pub fn prepare(&self, name: &str) -> io::Result<(PathBuf, PathBuf)> {
        if !good(name) {
            return Err(io::Error::other(format!("`{name}` is no name for a log")));
        }
        match self.look()? {
            Holds::Nothing => {}
            Holds::Database { .. } => return Err(io::Error::other("there is a database already")),
            Holds::Unclear(why) => return Err(io::Error::other(why)),
        }
        let gone = |p: PathBuf| match fs::remove_dir_all(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(told(&p, e)),
            _ => Ok(()),
        };
        gone(self.making())?;
        sync(&self.data)?;
        if let Some(old) = read(&self.unfinished())?.map(|m| m.trim().to_owned()).filter(|m| good(m)) {
            gone(self.wal.join(old))?;
        }
        write(&self.unfinished(), name.as_bytes())?;
        Ok((self.making(), self.wal.join(name)))
    }
    /// After `initdb`, which flushes what it wrote.
    pub fn finish(&self) -> io::Result<()> {
        sync(&self.making())?;
        sync(&self.wal)?;
        fs::rename(self.making(), self.database()).map_err(|e| told(&self.database(), e))?;
        sync(&self.data)?;
        self.tidy()
    }
    /// A power cut can come between the last two steps, so this runs before each start as well.
    pub fn tidy(&self) -> io::Result<()> {
        match fs::remove_file(self.unfinished()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(told(&self.unfinished(), e)),
            Ok(()) => sync(&self.wal),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Place(Disks);
    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.data.parent().unwrap());
        }
    }
    fn place() -> Place {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let at = std::env::temp_dir().join(format!("kerm-disk-{}-{n}", std::process::id()));
        let d = Disks { data: at.join("data"), wal: at.join("wal") };
        fs::create_dir_all(d.data.join(OF_THE_DISK)).unwrap();
        fs::create_dir_all(d.wal.join(OF_THE_DISK)).unwrap();
        Place(d)
    }
    /// What `initdb` leaves, in the order in which it does it.
    fn initdb(d: &Disks, pg: &Path, wal: &Path, steps: usize) {
        let all: [&dyn Fn(); 4] = [
            &|| fs::create_dir(pg).unwrap(),
            &|| fs::create_dir(wal).unwrap(),
            &|| std::os::unix::fs::symlink(wal, pg.join("pg_wal")).unwrap(),
            &|| {
                fs::create_dir(pg.join("global")).unwrap();
                fs::write(pg.join("global/pg_control"), 77u64.to_le_bytes()).unwrap();
            },
        ];
        all.iter().take(steps).for_each(|f| f());
        let _ = d;
    }
    fn made(d: &Disks) {
        let (pg, wal) = d.prepare("first1").unwrap();
        initdb(d, &pg, &wal, 4);
        d.finish().unwrap();
    }

    #[test]
    fn a_new_database_and_its_identity() {
        let p = place();
        assert_eq!(p.0.look().unwrap(), Holds::Nothing);
        made(&p.0);
        assert_eq!(p.0.look().unwrap(), Holds::Database { system: 77 });
        assert!(p.0.prepare("second").is_err(), "never a second time");
        assert_eq!(p.0.look().unwrap(), Holds::Database { system: 77 });
    }
    #[test]
    fn cut_off_at_every_step_it_starts_again_and_never_twice() {
        for steps in 0..=4 {
            let p = place();
            let (pg, wal) = p.0.prepare("first1").unwrap();
            initdb(&p.0, &pg, &wal, steps);
            assert_eq!(p.0.look().unwrap(), Holds::Nothing, "after {steps}");
            let (pg, wal) = p.0.prepare("other2").unwrap();
            assert!(!pg.exists() && !wal.exists() && !p.0.wal.join("first1").exists());
            initdb(&p.0, &pg, &wal, 4);
            // The power goes between the new name and the end of the mark.
            fs::rename(p.0.making(), p.0.database()).unwrap();
            assert_eq!(p.0.look().unwrap(), Holds::Database { system: 77 });
            p.0.tidy().unwrap();
            assert_eq!(p.0.look().unwrap(), Holds::Database { system: 77 });
            assert!(!p.0.unfinished().exists());
        }
    }
    #[test]
    fn a_lost_disk_is_not_an_empty_one() {
        // The data are gone, the log is there.
        let p = place();
        made(&p.0);
        fs::remove_dir_all(p.0.database()).unwrap();
        assert!(matches!(p.0.look().unwrap(), Holds::Unclear(_)));
        assert!(p.0.prepare("second").is_err());
        assert!(p.0.wal.join("first1").exists());
        // The log is gone, the data are there.
        let p = place();
        made(&p.0);
        fs::remove_dir_all(p.0.wal.join("first1")).unwrap();
        assert!(matches!(p.0.look().unwrap(), Holds::Unclear(_)));
        assert!(p.0.prepare("second").is_err());
        assert!(p.0.database().exists());
    }
    #[test]
    fn files_of_others_stay() {
        for on_data in [true, false] {
            let p = place();
            let file = if on_data { &p.0.data } else { &p.0.wal }.join("notes.txt");
            fs::write(&file, "mine").unwrap();
            assert!(matches!(p.0.look().unwrap(), Holds::Unclear(_)));
            assert!(p.0.prepare("first1").is_err());
            assert!(file.exists());
        }
    }
    #[test]
    fn what_cannot_be_read_is_an_error() {
        let p = place();
        made(&p.0);
        fs::write(p.0.database().join("global/pg_control"), [1, 2]).unwrap();
        assert!(p.0.look().is_err());
        fs::remove_dir_all(&p.0.wal).unwrap();
        assert!(p.0.look().is_err(), "a disk that is not mounted");
        let p = place();
        fs::remove_dir_all(&p.0.data).unwrap();
        assert!(p.0.look().is_err());
        assert!(p.0.prepare("first1").is_err());
    }
    /// A mark that names something strange must not lead to a deletion elsewhere.
    #[test]
    fn a_damaged_mark_removes_nothing() {
        for mark in ["", "../data", "/", "a/b", "lost+found"] {
            let p = place();
            fs::create_dir(p.0.wal.join("keep")).unwrap();
            fs::write(p.0.unfinished(), mark).unwrap();
            assert!(matches!(p.0.look().unwrap(), Holds::Unclear(_)), "{mark}");
            assert!(p.0.prepare("first1").is_err());
            assert!(p.0.wal.join("keep").exists() && p.0.data.exists());
        }
    }
}
