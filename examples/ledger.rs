//! The checker of spec5.md, section 12. It knows PostgreSQL and nothing of what runs it.
//!
//! `ledger write <connection> <file> <clients> <seconds>` writes numbered rows and notes in the file what was
//! sent, what was confirmed and what is unknown. Run it on another machine than the database.
//! `ledger verify <connection> <file>` compares. Exit code 1: something confirmed is gone, or came back older.
//! `ledger prepare <connection>` makes the tables.
//!
//! Each client has its own rows, and one row that it changes again and again. A commit counts as confirmed only
//! if the server said so without the warning that it did not wait for a second copy.
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_postgres::{AsyncMessage, Client, Config, NoTls, config::SslMode};

type Any = Box<dyn std::error::Error + Send + Sync>;

/// The certificate is not checked: this program looks for lost rows, not for strangers.
#[derive(Debug)]
struct Whoever(rustls::crypto::CryptoProvider);
impl rustls::client::danger::ServerCertVerifier for Whoever {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        s: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, s, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        s: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, s, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// The client, and whether the server has warned since the last look.
async fn connect(c: &Config) -> Result<(Client, Arc<AtomicBool>), Any> {
    async fn drive<S, T>(mut link: tokio_postgres::Connection<S, T>, warned: Arc<AtomicBool>)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        while let Some(Ok(m)) = std::future::poll_fn(|cx| link.poll_message(cx)).await {
            if let AsyncMessage::Notice(n) = m
                && n.code().code().starts_with("01")
            {
                warned.store(true, Ordering::SeqCst);
            }
        }
    }
    let warned = Arc::new(AtomicBool::new(false));
    let mut c = c.clone();
    c.connect_timeout(Duration::from_secs(3)).tcp_user_timeout(Duration::from_secs(10));
    let client = if c.get_ssl_mode() == SslMode::Disable {
        let (client, link) = c.connect(NoTls).await?;
        tokio::spawn(drive(link, warned.clone()));
        client
    } else {
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Whoever(provider())))
            .with_no_client_auth();
        let (client, link) = c.connect(tokio_postgres_rustls::MakeRustlsConnect::new(tls)).await?;
        tokio::spawn(drive(link, warned.clone()));
        client
    };
    Ok((client, warned))
}

#[derive(Clone, Copy, Default, Debug)]
struct Mine {
    /// The highest number that was sent, and the highest that was confirmed.
    sent: i64,
    confirmed: i64,
}
#[derive(Default)]
struct Book {
    /// For each client: what became of each number. `true` is confirmed, `false` unknown.
    all: BTreeMap<i32, BTreeMap<i64, bool>>,
}
impl Book {
    fn read(path: &str) -> Result<Book, Any> {
        let mut b = Book::default();
        let Ok(f) = File::open(path) else { return Ok(b) };
        for l in std::io::BufReader::new(f).lines() {
            let l = l?;
            let mut w = l.split(' ');
            let (Some(what), Some(c), Some(n)) = (w.next(), w.next(), w.next()) else {
                // The last line may be cut off.
                continue;
            };
            let (Ok(c), Ok(n)) = (c.parse(), n.parse()) else { continue };
            match what {
                "sent" => drop(b.all.entry(c).or_default().entry(n).or_insert(false)),
                "confirmed" => drop(b.all.entry(c).or_default().insert(n, true)),
                _ => {}
            }
        }
        Ok(b)
    }
    fn mine(&self, c: i32) -> Mine {
        let Some(all) = self.all.get(&c) else { return Mine::default() };
        let confirmed = all.iter().rev().find(|(_, yes)| **yes).map_or(0, |(n, _)| *n);
        Mine { sent: all.keys().next_back().copied().unwrap_or(0), confirmed }
    }
}

async fn prepare(c: &Config) -> Result<(), Any> {
    let (db, _) = connect(c).await?;
    db.batch_execute(
        "CREATE TABLE IF NOT EXISTS ledger (client int, n bigint, filler text, PRIMARY KEY (client, n));
         CREATE TABLE IF NOT EXISTS newest (client int PRIMARY KEY, n bigint NOT NULL);",
    )
    .await?;
    Ok(())
}
async fn write(c: Config, path: &str, clients: i32, seconds: u64) -> Result<(), Any> {
    let old = Book::read(path)?;
    let file = Arc::new(Mutex::new(OpenOptions::new().create(true).append(true).open(path)?));
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut all = vec![];
    for k in 1..=clients {
        let (c, file, first) = (c.clone(), file.clone(), old.mine(k).sent + 1);
        all.push(tokio::spawn(async move {
            let note = |what: &str, n: i64| {
                // One call, so lines of two clients never mix.
                file.lock().unwrap().write_all(format!("{what} {k} {n}\n").as_bytes()).expect("the notes");
            };
            let (mut db, mut n, mut good) = (None, first, 0u64);
            let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
            while Instant::now() < end {
                if db.is_none() {
                    db = connect(&c).await.ok();
                }
                let Some((client, warned)) = &db else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                warned.store(false, Ordering::SeqCst);
                note("sent", n);
                let filler = "x".repeat((n % 700) as usize);
                let sql = format!(
                    "BEGIN; INSERT INTO ledger VALUES ({k}, {n}, '{filler}');
                     INSERT INTO newest VALUES ({k}, {n}) ON CONFLICT (client) DO UPDATE SET n = {n}; COMMIT"
                );
                let done = tokio::time::timeout(Duration::from_secs(15), client.batch_execute(&sql)).await;
                if matches!(done, Ok(Ok(()))) && !warned.load(Ordering::SeqCst) {
                    note("confirmed", n);
                    good += 1;
                    longest = longest.max(last.elapsed());
                    last = Instant::now();
                } else {
                    db = None;
                }
                n += 1;
            }
            (good, longest.max(last.elapsed()))
        }));
    }
    let (mut good, mut longest) = (0, Duration::ZERO);
    for a in all {
        let (g, l) = a.await?;
        (good, longest) = (good + g, longest.max(l));
    }
    println!("confirmed {good}, longest pause {} ms", longest.as_millis());
    Ok(())
}
/// What is wrong, in words. Empty if all is well.
fn compare(b: &Book, rows: &BTreeMap<i32, Vec<i64>>, newest: &BTreeMap<i32, i64>) -> Vec<String> {
    let mut bad = vec![];
    for (c, mine) in &b.all {
        let none = vec![];
        let there: std::collections::BTreeSet<i64> = rows.get(c).unwrap_or(&none).iter().copied().collect();
        let lost: Vec<i64> =
            mine.iter().filter(|(n, yes)| **yes && !there.contains(n)).map(|(n, _)| *n).collect();
        if let (Some(a), Some(z)) = (lost.first(), lost.last()) {
            bad.push(format!("client {c}: {} confirmed rows are gone, {a} to {z}", lost.len()));
        }
        let (m, is) = (b.mine(*c), newest.get(c).copied().unwrap_or(0));
        if is < m.confirmed || is > m.sent {
            bad.push(format!(
                "client {c}: the changed row says {is}, confirmed was {}, sent {}",
                m.confirmed, m.sent
            ));
        }
        // Each transaction writes both tables, so they agree or one was torn.
        if there.last().copied().unwrap_or(0) != is {
            bad.push(format!("client {c}: half a transaction, {:?} and {is}", there.last()));
        }
    }
    for (c, there) in rows {
        let strange = there.iter().filter(|n| b.all.get(c).is_none_or(|m| !m.contains_key(n))).count();
        if strange > 0 {
            bad.push(format!("client {c}: {strange} rows that nobody has sent"));
        }
    }
    bad
}
async fn verify(c: &Config, path: &str) -> Result<bool, Any> {
    let b = Book::read(path)?;
    let (db, _) = connect(c).await?;
    let mut rows: BTreeMap<i32, Vec<i64>> = BTreeMap::new();
    for r in db.query("SELECT client, n FROM ledger", &[]).await? {
        rows.entry(r.get(0)).or_default().push(r.get(1));
    }
    let newest = db.query("SELECT client, n FROM newest", &[]).await?;
    let newest = newest.iter().map(|r| (r.get(0), r.get(1))).collect();
    let bad = compare(&b, &rows, &newest);
    let confirmed: usize = b.all.values().map(|m| m.values().filter(|y| **y).count()).sum();
    // An empty note would find nothing wrong with anything.
    if confirmed == 0 {
        println!("BAD nothing was ever confirmed, so this proves nothing");
        return Ok(false);
    }
    bad.iter().for_each(|l| println!("BAD {l}"));
    println!("{confirmed} confirmed, {} rows there", rows.values().map(Vec::len).sum::<usize>());
    Ok(bad.is_empty())
}

#[tokio::main]
async fn main() -> Result<(), Any> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let config = |i: usize| -> Result<Config, Any> { Ok(a.get(i).ok_or("no connection")?.parse()?) };
    match a.first().map(String::as_str) {
        Some("prepare") => prepare(&config(1)?).await,
        Some("write") if a.len() == 5 => write(config(1)?, &a[2], a[3].parse()?, a[4].parse()?).await,
        Some("verify") if a.len() == 3 => {
            if verify(&config(1)?, &a[2]).await? {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        _ => Err("usage: ledger prepare|write|verify <connection> <file> [<clients> <seconds>]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn book() -> Book {
        let mut b = Book::default();
        b.all.insert(1, BTreeMap::from([(1, true), (2, false), (3, true), (4, false)]));
        b
    }
    fn bad(rows: &[i64], newest: i64) -> usize {
        compare(&book(), &BTreeMap::from([(1, rows.to_vec())]), &BTreeMap::from([(1, newest)])).len()
    }
    /// A checker that finds nothing proves nothing, so each kind of loss is shown to it.
    #[test]
    fn it_finds_every_kind_of_loss() {
        assert_eq!(bad(&[1, 3], 3), 0);
        assert_eq!(bad(&[1, 2, 3, 4], 4), 0, "unknown ones may be there");
        assert!(bad(&[1], 1) > 0, "a confirmed one is gone");
        assert!(bad(&[1, 3], 2) > 0, "an older value came back");
        assert!(bad(&[1, 3, 4], 3) > 0, "half a transaction");
        assert!(bad(&[1, 3, 9], 9) > 0, "nobody sent it");
        assert!(!compare(&book(), &BTreeMap::new(), &BTreeMap::new()).is_empty(), "all gone");
    }
}
