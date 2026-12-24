//! What the weekly test tells a backup server of ours: "these backups are good". That server removes an old
//! version only if a good check began after it was hidden (`kermanich-setup`, `keeper.rs`). Any other place for
//! backups removes by its own rules and is told nothing.
//!
//! pgBackRest has no command that writes a file of somebody else, so this speaks S3 itself: two short requests,
//! each on a connection of its own.
use super::backup::{PUBLIC, Place, STANZA};
use ring::hmac;
use serde_json::Value as J;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::Arc,
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(20);

fn hex(b: impl AsRef<[u8]>) -> String {
    b.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
/// Headers of a request, signed as AWS asks (Signature Version 4). `time` is `20261222T100000Z`.
fn signed(p: &Place, [method, path]: [&str; 2], host: &str, body: &[u8], time: &str) -> String {
    let (hash, day, region) = (hex(Sha256::digest(body)), &time[..8], &p.region);
    let names = "host;x-amz-content-sha256;x-amz-date";
    let whole = format!(
        "{method}\n{path}\n\nhost:{host}\nx-amz-content-sha256:{hash}\nx-amz-date:{time}\n\n{names}\n{hash}"
    );
    let scope = format!("{day}/{region}/s3/aws4_request");
    let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", hex(Sha256::digest(whole)));
    let mac = |k: &[u8], t: &str| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, k), t.as_bytes());
    let (id, secret) = p.login();
    let mut key = mac(format!("AWS4{secret}").as_bytes(), day);
    for step in [region, "s3", "aws4_request"] {
        key = mac(key.as_ref(), step);
    }
    let signature = hex(mac(key.as_ref(), &text));
    format!(
        "Host: {host}\r\nx-amz-date: {time}\r\nx-amz-content-sha256: {hash}\r\nAuthorization: AWS4-HMAC-SHA256 \
         Credential={id}/{scope}, SignedHeaders={names}, Signature={signature}\r\n"
    )
}
/// A connection, or why there is none, in words for somebody who sets this up for the first time.
fn reach(p: &Place) -> Result<TcpStream, String> {
    let at = format!("{}:{}", p.endpoint, p.port);
    let to = (p.endpoint.as_str(), p.port).to_socket_addrs().map_err(|e| {
        format!(
            "nobody knows the address of {}: {e}. The name has to be in the DNS that this machine asks",
            p.endpoint
        )
    })?;
    let mut why = "it has no address".to_owned();
    for to in to {
        match TcpStream::connect_timeout(&to, WAIT) {
            Ok(s) => return Ok(s),
            Err(e) => why = e.to_string(),
        }
    }
    Err(format!(
        "{at} cannot be reached: {why}. kermanich lets this database out to exactly that server, so look at the \
         server itself, at firewalls between it and this machine, and whether the agent of this machine is up to date"
    ))
}
/// Asked after something went wrong, because pgBackRest only knows that it got no connection.
pub fn unreached(p: &Place) -> Option<String> {
    connect(p).err()
}
/// What a person can do when the certificate is not accepted.
fn untrusted(p: &Place, why: &std::io::Error) -> String {
    use rustls::{CertificateError as C, Error::InvalidCertificate};
    let why = why.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()).ok_or_else(|| why.to_string());
    let unknown = matches!(why, Ok(InvalidCertificate(C::UnknownIssuer)));
    let at = format!("the certificate of {}:{}", p.endpoint, p.port);
    match why {
        _ if unknown && p.ca == Path::new(PUBLIC) => format!(
            "{at} was signed by no public authority. If this server has an authority of its own, put its \
             certificate into the secret with the login, as `ca`"
        ),
        _ if unknown => format!(
            "{at} was not signed by the authority that stands as `ca` in the secret with the login. Without \
             `ca` there, the public authorities count"
        ),
        Ok(InvalidCertificate(e)) => format!("{at} is refused: {e}"),
        Ok(e) => format!("{}:{}: {e}", p.endpoint, p.port),
        Err(e) => format!("{}:{}: {e}", p.endpoint, p.port),
    }
}
type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;
fn connect(p: &Place) -> Result<Tls, String> {
    let e = |e: &dyn std::fmt::Display| format!("{}: {e}", p.endpoint);
    let mut tcp = reach(p)?;
    tcp.set_read_timeout(Some(WAIT)).and_then(|()| tcp.set_write_timeout(Some(WAIT))).map_err(|x| e(&x))?;
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(&p.ca).map_err(|x| format!("{}: {x}", p.ca.display()))?;
    use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
    let all: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(&pem).collect();
    // Among the public ones may be some that this library cannot use. The others count all the same.
    let (good, bad) = roots.add_parsable_certificates(all.map_err(|x| format!("{}: {x}", p.ca.display()))?);
    if good == 0 || bad > 0 && p.ca != Path::new(PUBLIC) {
        return Err(format!("{}: {good} certificates can be used, {bad} cannot", p.ca.display()));
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|x| e(&x))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(p.endpoint.clone()).map_err(|x| e(&x))?;
    let mut tls = rustls::ClientConnection::new(Arc::new(config), name).map_err(|x| e(&x))?;
    while tls.is_handshaking() {
        tls.complete_io(&mut tcp).map_err(|x| untrusted(p, &x))?;
    }
    Ok(rustls::StreamOwned::new(tls, tcp))
}
/// The status of the answer, and the answer itself up to `MOST`. `key` has only signs that nobody has to write in
/// another way.
fn ask(p: &Place, method: &str, key: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/-_.".contains(c);
    if !key.chars().all(plain) {
        return Err(format!("`{key}` cannot be asked for"));
    }
    let e = |e: &dyn std::fmt::Display| format!("{}: {e}", p.endpoint);
    let mut s = connect(p)?;
    let host = if p.port == 443 { p.endpoint.clone() } else { format!("{}:{}", p.endpoint, p.port) };
    let path = format!("/{}/{key}", p.bucket);
    let time = time::OffsetDateTime::now_utc();
    let time = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    );
    let head = format!(
        "{method} {path} HTTP/1.1\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        signed(p, [method, &path], &host, body, &time),
        body.len()
    );
    s.write_all(head.as_bytes()).and_then(|()| s.write_all(body)).map_err(|x| e(&x))?;
    s.flush().map_err(|x| e(&x))?;
    // Only the first line counts: `HTTP/1.1 200 OK`.
    let mut line = [0; 12];
    s.read_exact(&mut line).map_err(|x| e(&x))?;
    let code =
        std::str::from_utf8(&line).ok().and_then(|l| l.strip_prefix("HTTP/1.")?.get(2..)?.parse().ok());
    let code = code.ok_or_else(|| e(&"its answer is no HTTP"))?;
    let mut rest = vec![];
    // Many servers end the connection without saying so. What was read until then is looked at, not trusted.
    let _ = s.take(MOST).read_to_end(&mut rest);
    let head = rest.windows(4).position(|w| w == b"\r\n\r\n").map_or(rest.len(), |n| n + 4);
    rest.drain(..head);
    Ok((code, rest))
}
const MOST: u64 = 64 << 10;
/// What a backup server of ours says about the folder of this login, if this is one.
#[derive(Clone, Debug, PartialEq)]
pub struct Room {
    size: u64,
    free: u64,
    used: u64,
    limit: u64,
    /// Why nothing may be written.
    closed: Option<String>,
}
impl Room {
    /// What somebody should do something about. Early, because first the server is full, then the disk with the
    /// log of this database, and then the database stops.
    pub fn trouble(&self) -> Option<String> {
        let part = |n: u64, of: u64| (u128::from(n) * 100).checked_div(of.into()).unwrap_or(0);
        let (mine, disk) =
            (part(self.used, self.limit), part(self.size.saturating_sub(self.free), self.size));
        if let Some(why) = &self.closed {
            return Some(format!(
                "the backup server takes nothing more: {why}. The log stays on the disk of the database until \
                 that is full, and then the database stops"
            ));
        }
        (mine >= 80)
            .then(|| format!("{mine} % of what the backup server allows these backups is used"))
            .or_else(|| (disk >= 90).then(|| format!("{disk} % of the disk of the backup server is used")))
    }
}
pub fn room(p: &Place) -> Result<Option<Room>, String> {
    match ask(p, "GET", "server/status", b"")? {
        (200, body) => {
            // It may come in pieces with their lengths between them.
            let (from, to) = (body.iter().position(|b| *b == b'{'), body.iter().rposition(|b| *b == b'}'));
            let text = from.zip(to).and_then(|(a, b)| body.get(a..=b)).unwrap_or_default();
            let status: J = serde_json::from_slice(text).unwrap_or_default();
            let n = |k: &str| {
                status[k].as_u64().ok_or_else(|| format!("{}: its status is not clear", p.endpoint))
            };
            let closed = status["closed"].as_str().map(str::to_owned);
            let (size, free, used, limit) = (n("size")?, n("free")?, n("used")?, n("limit")?);
            Ok(Some(Room { size, free, used, limit, closed }))
        }
        (403 | 404, _) => Ok(None),
        (n, _) => Err(format!("{} answers with {n}", p.endpoint)),
    }
}
/// Whether this place is a backup server of ours.
pub fn is_ours(p: &Place) -> Result<bool, String> {
    match ask(p, "GET", "server/status", b"")?.0 {
        200 => Ok(true),
        // AWS says 403 if somebody may not know whether a file is there.
        403 | 404 => Ok(false),
        n => Err(format!("{} answers with {n}", p.endpoint)),
    }
}
/// `at` is the start of the check and `since` the oldest moment that can be restored, both in milliseconds.
pub fn is_good(p: &Place, system: u64, at: u64, since: u64) -> Result<(), String> {
    let key = format!("good{}/{system}", p.folder);
    let note = serde_json::json!({"at": at, "since": since, "of": p.name}).to_string();
    match ask(p, "PUT", &key, note.as_bytes())?.0 {
        200 => Ok(()),
        n => Err(format!("{} does not take the note about the good test: {n}", p.endpoint)),
    }
}

/// The number of a piece of the log, of 16 MiB, and its line of history.
fn piece(name: &str) -> Option<(u64, u64)> {
    let n = |r| name.get(r).and_then(|t| u64::from_str_radix(t, 16).ok());
    (name.len() == 24).then_some(())?;
    Some((n(0..8)?, n(8..16)? * 0x100 + n(16..24)?))
}
/// Whether the log goes on without a gap from the first backup on. pgBackRest reads every file, but does not call
/// it an error if a whole piece of the log is missing: it only begins a new range in its report.
/// `info` is what `info --output=json` prints, `report` what `verify` prints with all details.
pub fn whole(info: &str, report: &str) -> Result<(), String> {
    let after = |l: &str, word: &str| {
        let t = l.split_once(word)?.1;
        piece(t.get(..24)?)
    };
    let mut ranges = vec![];
    for l in report.lines().filter(|l| l.contains("wal start: ")) {
        let (from, to) =
            after(l, "wal start: ").zip(after(l, "wal stop: ")).ok_or("its report is not clear")?;
        ranges.push((from.0, from.1, to.1));
    }
    ranges.sort_unstable();
    for w in ranges.windows(2) {
        // A new line of history begins inside of the one before.
        let (old, new) = (w[0], w[1]);
        if old.0 == new.0 || new.1 > old.2 + 1 {
            return Err(format!("the log has a gap after piece {:08X}{:016X}", old.0, old.2));
        }
    }
    let j: J =
        serde_json::from_str(info).map_err(|e| format!("the list of the backups cannot be read: {e}"))?;
    let one = j.as_array().and_then(|l| l.iter().find(|s| s["name"] == STANZA));
    let backups =
        one.and_then(|o| o["backup"].as_array()).ok_or("the list of the backups misses something")?;
    for b in backups {
        let name = b["label"].as_str().unwrap_or("?");
        let end = |k: &str| b["archive"][k].as_str().and_then(piece);
        let (from, to) = end("start").zip(end("stop")).ok_or("the list of the backups misses something")?;
        let there = |p: (u64, u64)| ranges.iter().any(|r| r.0 == p.0 && r.1 <= p.1 && p.1 <= r.2);
        if !there(from) || !there(to) {
            return Err(format!("the log that belongs to the backup {name} is not there"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn range(line: u64, from: u64, to: u64) -> String {
        let n = |x: u64| format!("{line:08X}{:08X}{:08X}", x / 0x100, x % 0x100);
        format!("P00 DETAIL: archiveId: 18-1, wal start: {}, wal stop: {}\n", n(from), n(to))
    }
    fn info(from: &str, to: &str) -> String {
        serde_json::json!([{"name": STANZA, "backup": [{"label": "1F", "archive": {"start": from, "stop": to}}]}])
            .to_string()
    }
    #[test]
    fn a_missing_piece_of_the_log_is_found() {
        let i = info("0000000100000000000000FE", "000000010000000100000001");
        assert_eq!(whole(&i, &range(1, 0xF0, 0x120)), Ok(()));
        assert!(whole(&i, &(range(1, 0xF0, 0x110) + &range(1, 0x112, 0x120))).unwrap_err().contains("gap"));
        assert!(whole(&i, &range(1, 0xFF, 0x120)).unwrap_err().contains("belongs to the backup 1F"));
        assert!(whole(&i, "").is_err(), "nothing at all");
        assert_eq!(whole(&i, &(range(2, 0x111, 0x120) + &range(1, 0xF0, 0x110))), Ok(()), "a new line");
        assert!(whole(&i, &(range(2, 0x112, 0x120) + &range(1, 0xF0, 0x110))).is_err());
        assert!(whole(&i, "wal start: x, wal stop: y").is_err());
        assert!(whole("[]", &range(1, 0xF0, 0x120)).is_err());
    }
    #[test]
    fn a_full_server_is_told_before_it_is_full() {
        let of = |used, free, closed: Option<&str>| {
            Room { size: 1000, free, used, limit: 200, closed: closed.map(Into::into) }.trouble()
        };
        assert_eq!(of(159, 500, None), None);
        assert!(of(160, 500, None).unwrap().starts_with("80 % of what"));
        assert!(of(10, 90, None).unwrap().starts_with("91 % of the disk"));
        assert!(of(200, 500, Some("it holds much")).unwrap().contains("nothing more: it holds much"));
        assert_eq!(Room { size: 0, free: 0, used: 0, limit: 0, closed: None }.trouble(), None);
    }
}
