//! `kermanich-hello`: a small program to begin with. It answers each request with what it was asked, and says which copy
//! has answered. With a database or a folder it also counts its visits there, which shows that it can write and read.
//!
//! It never shows its environment, because secrets are in it.
use std::{fs, future::Future, io, io::Write, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
    time::timeout,
};
use tokio_postgres::Client;

const HEAD: usize = 16 << 10;
const BODY: usize = 64 << 10;
/// For one request, from its first byte to the last one of the answer.
const PATIENCE: Duration = Duration::from_secs(15);
const DATABASE: Duration = Duration::from_secs(5);
/// So many requests at once. The others wait for their turn.
const AT_ONCE: u32 = 256;

pub struct Hello {
    /// The first word of an answer.
    pub text: String,
    pub name: String,
    /// The name of the machine that a program sees. Each copy has its own.
    pub copy: String,
    pub version: String,
    pub database: Option<Database>,
    /// A folder on a volume.
    pub data: Option<Mutex<PathBuf>>,
}
/// Counts a visit in the file `visits`. It is written aside first, so a power cut leaves the old number or the new one.
fn count_in(folder: &std::path::Path) -> io::Result<u64> {
    let (file, new) = (folder.join("visits"), folder.join("visits.new"));
    // An old and a new copy may share the volume for a moment. They take turns, or a visit is lost.
    let turn = fs::OpenOptions::new().create(true).append(true).open(folder.join("visits.lock"))?;
    turn.lock()?;
    let old = match fs::read_to_string(&file) {
        Ok(t) => {
            t.trim().parse::<u64>().map_err(|_| io::Error::other("the file `visits` holds no number"))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let mut f = fs::File::create(&new)?;
    writeln!(f, "{}", old + 1)?;
    f.sync_all()?;
    fs::rename(&new, &file)?;
    fs::File::open(folder)?.sync_all()?;
    Ok(old + 1)
}
pub struct Database {
    /// With the password.
    pub config: tokio_postgres::Config,
    /// Certificate of the server. Without it the ones that this system trusts.
    pub ca: Option<String>,
    /// One connection for all requests, made again when it breaks.
    pub open: Mutex<Option<Client>>,
}
impl Database {
    /// The address never holds the password, so it comes on its own.
    pub fn new(uri: &str, password: Option<&str>, ca: Option<String>) -> Result<Database, String> {
        // The text of the error may hold the address, and the address may hold a password after all.
        let config = uri.parse::<tokio_postgres::Config>();
        let mut config =
            config.map_err(|_| "DATABASE_URI is no address of a Postgres database".to_owned())?;
        config.connect_timeout(DATABASE).application_name("kermanich-hello");
        if let Some(p) = password {
            config.password(p);
        }
        Ok(Database { config, ca, open: Mutex::new(None) })
    }
    /// Counts one visit of this copy, and says how many it had and how many all copies had.
    async fn visit(&self, copy: &str) -> Result<(i64, i64), String> {
        let mut open = self.open.lock().await;
        let old = open.take();
        let done = timeout(DATABASE, async {
            // A connection from before may have broken unseen.
            if let Some(c) = old
                && let Ok(n) = count(&c, copy).await
            {
                return Ok::<_, String>((c, n));
            }
            let c = self.connect().await?;
            let n = count(&c, copy).await.map_err(why)?;
            Ok((c, n))
        });
        let (c, n) = done.await.map_err(|_| "it does not answer".to_owned())??;
        *open = Some(c);
        Ok(n)
    }
    async fn connect(&self) -> Result<Client, String> {
        let tls = crate::server::tls(self.ca.as_deref()).map_err(|e| e.words())?;
        let (c, link) = self.config.connect(tls).await.map_err(why)?;
        tokio::spawn(async move { drop(link.await) });
        // Two copies that begin together may both try it, and one of them hears that the table is there.
        let made = c.batch_execute(
            "create table if not exists hello_visits (copy text primary key, visits bigint not null)",
        );
        let _ = made.await;
        Ok(c)
    }
}
/// One row per copy, so the table does not grow with the requests.
async fn count(c: &Client, copy: &str) -> Result<(i64, i64), tokio_postgres::Error> {
    let add = "insert into hello_visits values ($1, 1) \
               on conflict (copy) do update set visits = hello_visits.visits + 1 returning visits";
    let mine = c.query_one(add, &[&copy]).await?.get(0);
    let all = c.query_one("select sum(visits)::bigint from hello_visits", &[]).await?.get(0);
    Ok((mine, all))
}
fn why(e: tokio_postgres::Error) -> String {
    use std::error::Error;
    match (e.as_db_error(), e.source()) {
        (Some(d), _) => d.message().to_owned(),
        (None, Some(s)) => format!("{e}: {s}"),
        (None, None) => e.to_string(),
    }
}

/// Answers until `stop`, and then ends what has begun.
pub async fn serve(l: TcpListener, h: Arc<Hello>, stop: impl Future<Output = ()>) {
    let room = Arc::new(Semaphore::new(AT_ONCE as usize));
    tokio::pin!(stop);
    loop {
        let next = async {
            let permit = room.clone().acquire_owned().await.expect("never closed");
            (permit, l.accept().await)
        };
        let (permit, s) = tokio::select! {
            x = next => x,
            () = &mut stop => break,
        };
        let Ok((mut s, _)) = s else {
            // Too many open files, or a caller that left at once. Neither ends the program.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let h = h.clone();
        tokio::spawn(async move {
            let _ = timeout(PATIENCE, one(&mut s, &h)).await;
            drop(permit);
        });
    }
    drop(l);
    let _ = timeout(PATIENCE, room.acquire_many(AT_ONCE)).await;
}
async fn one(s: &mut TcpStream, h: &Hello) -> io::Result<()> {
    let (status, text) = match read(s).await? {
        Ok((head, body)) => answer(h, &head, body).await,
        Err((status, why)) => (status, format!("{why}\n")),
    };
    // `nosniff` and plain text: what somebody sends never becomes a page.
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    s.write_all(&[head.as_bytes(), text.as_bytes()].concat()).await?;
    s.shutdown().await
}
type Bad = (&'static str, &'static str);
/// The head of a request, and how long its body was. The body is read, or some callers would never see the answer.
async fn read(s: &mut TcpStream) -> io::Result<Result<(String, usize), Bad>> {
    let mut b = vec![];
    let end = loop {
        if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if b.len() > HEAD {
            return Ok(Err(("431 Request Header Fields Too Large", "the head is too long")));
        }
        if s.read_buf(&mut b).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    };
    let head = String::from_utf8_lossy(&b[..end]).into_owned();
    let field = |name: &str| {
        let mut all = head.split("\r\n").skip(1).filter_map(|l| l.split_once(':'));
        all.find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
    };
    if field("transfer-encoding").is_some() {
        return Ok(Err(("411 Length Required", "send the body with its length")));
    }
    let Ok(length) = field("content-length").unwrap_or("0").parse::<usize>() else {
        return Ok(Err(("400 Bad Request", "the length of the body is no number")));
    };
    if length > BODY {
        return Ok(Err(("413 Content Too Large", "the body is too long")));
    }
    if field("expect").is_some() {
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let mut left = length.saturating_sub(b.len() - end - 4);
    while left > 0 {
        b.clear();
        match s.read_buf(&mut b).await? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => left = left.saturating_sub(n),
        }
    }
    Ok(Ok((head, length)))
}
async fn answer(h: &Hello, head: &str, body: usize) -> (&'static str, String) {
    let path = head.split(' ').nth(1).unwrap_or_default();
    // Says nothing about the database: a new copy would not help against a database that is gone.
    if path == "/health" {
        return ("200 OK", "ok\n".into());
    }
    let mut out = format!("{} from {}\ncopy: {}\nversion: {}\n", h.text, h.name, h.copy, h.version);
    let mut status = "200 OK";
    if let Some(d) = &h.database {
        out += &match d.visit(&h.copy).await {
            Ok((mine, all)) => format!("database: visit {mine} of this copy, {all} of all copies\n"),
            Err(e) => {
                status = "503 Service Unavailable";
                format!("database: {e}\n")
            }
        };
    }
    if let Some(d) = &h.data {
        out += &match count_in(&d.lock().await) {
            Ok(n) => format!("volume: visit {n}\n"),
            Err(e) => {
                status = "503 Service Unavailable";
                format!("volume: {e}\n")
            }
        };
    }
    // Only the path: what follows the question mark may be private.
    let asked = head.split(['\r', '?']).next().unwrap_or_default().trim_end_matches(" HTTP/1.1");
    let _ = writeln!(io::stdout(), "{} {}", &status[..3], asked.escape_debug());
    out += &format!("\n{}\n", head.replace("\r\n", "\n"));
    if body > 0 {
        out += &format!("\nand a body of {body} bytes\n");
    }
    (status, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    async fn begin(
        database: Option<Database>,
    ) -> (std::net::SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let h = Hello {
            text: "Hello".into(),
            name: "shop".into(),
            copy: "shop-1".into(),
            version: "0.2.0".into(),
            database,
            data: None,
        };
        let t = tokio::spawn(serve(l, Arc::new(h), async { drop(rx.await) }));
        (at, tx, t)
    }
    async fn ask(at: std::net::SocketAddr, q: &str) -> String {
        let mut s = TcpStream::connect(at).await.unwrap();
        s.write_all(q.as_bytes()).await.unwrap();
        let mut b = String::new();
        s.read_to_string(&mut b).await.unwrap();
        b
    }
    #[tokio::test]
    async fn it_says_who_it_is_and_what_it_was_asked() {
        let (at, _stop, _t) = begin(None).await;
        let a = ask(at, "GET /a?b=<c> HTTP/1.1\r\nHost: shop.example.com\r\nX-One: 1\r\n\r\n").await;
        for part in [
            "HTTP/1.1 200 OK\r\n",
            "text/plain",
            "nosniff",
            "Hello from shop\ncopy: shop-1\nversion: 0.2.0\n",
            "\nGET /a?b=<c> HTTP/1.1\nHost: shop.example.com\nX-One: 1\n",
        ] {
            assert!(a.contains(part), "{part} is not in {a}");
        }
        assert!(ask(at, "GET /health HTTP/1.1\r\n\r\n").await.ends_with("\r\n\r\nok\n"));
        let a = ask(at, "POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello").await;
        assert!(a.contains("and a body of 5 bytes") && !a.contains("\nhello"), "{a}");
    }
    #[tokio::test]
    async fn it_shows_nothing_of_its_environment() {
        let (at, _stop, _t) = begin(None).await;
        let a = ask(at, "GET /env HTTP/1.1\r\n\r\n").await;
        for (k, v) in std::env::vars().filter(|(_, v)| v.len() > 12) {
            assert!(!a.contains(&v), "{k}");
        }
    }
    #[tokio::test]
    async fn odd_requests_get_an_answer_and_harm_nobody() {
        let (at, _stop, _t) = begin(None).await;
        let long = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "x".repeat(HEAD + 1));
        for (q, code) in [
            ("POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n", "413"),
            ("POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n", "400"),
            ("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n", "411"),
            ("\r\n\r\n", "200"),
        ] {
            assert!(ask(at, q).await.starts_with(&format!("HTTP/1.1 {code} ")), "{q}");
        }
        let mut s = TcpStream::connect(at).await.unwrap();
        let _ = s.write_all(long.as_bytes()).await;
        assert!(ask(at, "GET /health HTTP/1.1\r\n\r\n").await.ends_with("ok\n"));
    }
    #[tokio::test]
    async fn it_ends_what_it_has_begun() {
        let (at, stop, t) = begin(None).await;
        let mut s = TcpStream::connect(at).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(TcpStream::connect(at).await.is_err(), "it takes nothing new");
        s.write_all(b"\r\n").await.unwrap();
        let mut b = String::new();
        s.read_to_string(&mut b).await.unwrap();
        assert!(b.contains("Hello from shop"));
        t.await.unwrap();
    }
    #[test]
    fn it_counts_on_a_volume_and_never_begins_again_by_itself() {
        let d = std::env::temp_dir().join(format!("kerm-hello-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(count_in(&d).is_err(), "no volume");
        fs::create_dir(&d).unwrap();
        assert_eq!((count_in(&d).unwrap(), count_in(&d).unwrap()), (1, 2));
        fs::write(d.join("visits"), "").unwrap();
        assert!(count_in(&d).is_err(), "an empty file is not zero");
        fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn an_old_and_a_new_copy_lose_no_visit() {
        let d = std::env::temp_dir().join(format!("kerm-hello-two-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir(&d).unwrap();
        // Each call opens the files anew, as another process would.
        let copy = || (0..50).for_each(|_| assert!(count_in(&d).is_ok()));
        std::thread::scope(|s| (0..4).for_each(|_| drop(s.spawn(copy))));
        assert_eq!(count_in(&d).unwrap(), 201);
        fs::remove_dir_all(d).unwrap();
    }
    #[tokio::test]
    async fn without_its_database_it_says_so_without_the_password() {
        let d = Database::new("postgres://shop@127.0.0.1:1/shop", Some("very-secret"), None).unwrap();
        let (at, _stop, _t) = begin(Some(d)).await;
        let a = ask(at, "GET / HTTP/1.1\r\n\r\n").await;
        assert!(
            a.starts_with("HTTP/1.1 503") && a.contains("\ndatabase: ") && !a.contains("very-secret"),
            "{a}"
        );
        assert!(ask(at, "GET /health HTTP/1.1\r\n\r\n").await.contains("200 OK"));
        let e = Database::new("postgres://shop:very-secret@[/shop", None, None).err().unwrap();
        assert!(!e.contains("very-secret"));
    }
}
