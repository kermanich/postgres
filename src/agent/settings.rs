//! How PostgreSQL is started. Everything that carries the promise stands on the command line: there it wins
//! over every file and over `ALTER SYSTEM`.
use std::path::Path;

const MIB: u64 = 1 << 20;
pub const PORT: u16 = 5432;
/// Connections that only administrators may use.
const RESERVED: u32 = 5;
pub const CONNECTIONS: u32 = 100;

/// What the container and the disk for the log offer.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub memory: u64,
    pub wal: u64,
}
pub struct Files<'a> {
    pub hba: &'a Path,
    pub socket: &'a Path,
    pub cert: &'a Path,
    pub key: &'a Path,
    pub ca: &'a Path,
}

/// The promise. `read_back` compares it with the running server.
pub const PROMISE: [(&str, &str); 9] = [
    ("fsync", "on"),
    ("full_page_writes", "on"),
    ("synchronous_commit", "on"),
    ("wal_level", "replica"),
    ("wal_log_hints", "on"),
    ("ssl", "on"),
    ("password_encryption", "scram-sha-256"),
    ("allow_alter_system", "off"),
    // Changing it later needs a restart, so it is on from the first start.
    ("archive_mode", "on"),
];

fn mib(bytes: u64) -> String {
    format!("{}MB", (bytes / MIB).max(1))
}
/// What happens with each finished piece of the log.
#[derive(Clone, Debug, PartialEq)]
pub enum Archive {
    /// There is no place for backups: it is thrown away, and the state says that there is no backup.
    Nowhere,
    /// The settings of the place are wrong: it is kept until somebody mends them.
    Hold,
    /// The settings of pgBackRest.
    Send(std::path::PathBuf),
}
impl Archive {
    fn command(&self) -> String {
        match self {
            Archive::Nowhere => "true".into(),
            Archive::Hold => "false".into(),
            Archive::Send(c) => format!(
                "pgbackrest --config={} --stanza={} archive-push \"%p\"",
                c.display(),
                super::backup::STANZA
            ),
        }
    }
}
pub fn arguments(room: Room, f: &Files, archive: &Archive) -> Vec<String> {
    let memory = room.memory.max(256 * MIB);
    let text = |p: &Path| p.display().to_string();
    let mut all: Vec<(&str, String)> = PROMISE.iter().map(|(k, v)| (*k, (*v).to_owned())).collect();
    all.extend([
        ("listen_addresses", "*".into()),
        ("port", PORT.to_string()),
        ("unix_socket_directories", text(f.socket)),
        ("hba_file", text(f.hba)),
        ("ssl_cert_file", text(f.cert)),
        ("ssl_key_file", text(f.key)),
        ("ssl_ca_file", text(f.ca)),
        ("ssl_min_protocol_version", "TLSv1.2".into()),
        ("max_connections", CONNECTIONS.to_string()),
        ("superuser_reserved_connections", RESERVED.to_string()),
        // A quarter for its own cache; the rest is the cache of the system and memory of the queries.
        ("shared_buffers", mib(memory / 4)),
        ("effective_cache_size", mib(memory / 4 * 3)),
        ("maintenance_work_mem", mib((memory / 16).clamp(16 * MIB, 2048 * MIB))),
        ("work_mem", mib((memory / 4 / u64::from(CONNECTIONS)).max(4 * MIB))),
        // /dev/shm of a container has only 64 MiB, and large parallel queries need more.
        ("dynamic_shared_memory_type", "sysv".into()),
        // Room is left for what waits to be sent away.
        ("max_wal_size", mib((room.wal / 5 * 2).clamp(64 * MIB, 16384 * MIB))),
        ("min_wal_size", mib((room.wal / 20).clamp(32 * MIB, 2048 * MIB))),
        ("checkpoint_timeout", "15min".into()),
        ("archive_command", archive.command()),
        // The most that is lost with the machine. Without a place for it this would only write for nothing.
        ("archive_timeout", if *archive == Archive::Nowhere { "0" } else { "60s" }.into()),
        ("idle_in_transaction_session_timeout", "5min".into()),
        // Notices a caller whose machine is gone.
        ("tcp_keepalives_idle", "60".into()),
        ("tcp_keepalives_interval", "10".into()),
        ("tcp_keepalives_count", "3".into()),
        ("log_destination", "stderr".into()),
        ("logging_collector", "off".into()),
        ("log_checkpoints", "on".into()),
        ("log_lock_waits", "on".into()),
        ("log_line_prefix", "%m [%p] %q%u@%d ".into()),
        ("cluster_name", "kermanich".into()),
    ]);
    all.into_iter().flat_map(|(k, v)| ["-c".to_owned(), format!("{k}={v}")]).collect()
}

/// Who may come in. On the socket only the user that runs the server, from outside only with TLS.
pub const HBA: &str = "\
local   all  postgres             peer
local   all  all                  reject
hostssl all  all       0.0.0.0/0  scram-sha-256
hostssl all  all       ::/0       scram-sha-256
host    all  all       0.0.0.0/0  reject
host    all  all       ::/0       reject
";
/// `C.UTF-8` of PostgreSQL itself: its order never changes with the libraries of the system.
pub fn initdb(data: &Path, wal: &Path, password: &Path) -> Vec<String> {
    let p = |k: &str, v: &Path| format!("--{k}={}", v.display());
    let mut all = vec![p("pgdata", data), p("waldir", wal), p("pwfile", password)];
    all.extend(
        [
            "--username=postgres",
            "--encoding=UTF8",
            "--locale-provider=builtin",
            "--builtin-locale=C.UTF-8",
            "--locale=C",
            "--data-checksums",
            "--auth-local=peer",
            "--auth-host=scram-sha-256",
        ]
        .map(String::from),
    );
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    fn of(memory: u64, wal: u64) -> Vec<String> {
        let p = Path::new("/x");
        arguments(
            Room { memory, wal },
            &Files { hba: p, socket: p, cert: p, key: p, ca: p },
            &Archive::Nowhere,
        )
    }
    #[test]
    fn every_setting_stands_once_and_fits() {
        for (memory, wal) in [(0, 0), (512 * MIB, 1024 * MIB), (1 << 40, 1 << 42)] {
            let all = of(memory, wal);
            let mut names: Vec<&str> =
                all.iter().filter(|a| *a != "-c").map(|a| a.split_once('=').unwrap().0).collect();
            let n = names.len();
            names.sort();
            names.dedup();
            assert_eq!(names.len(), n);
        }
        // PostgreSQL refuses to start when the log may grow by less than two segments.
        assert!(of(0, 0).contains(&"max_wal_size=64MB".into()));
        // The log may never be allowed to fill its disk by itself.
        assert!(of(512 * MIB, 1024 * MIB).contains(&"max_wal_size=409MB".into()));
    }
}
