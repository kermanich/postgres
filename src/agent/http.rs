//! The small HTTP/1.1 between a copy and those who ask it: the machine (`/ready`, `/live`) without a key,
//! the engine (`/order`) with one. An order carries a number that the copy has just made, so nobody can
//! send an old one again, and the answer is signed as well: a stranger cannot claim that a disk is empty.
use kermanich_model::Value;
use ring::{hmac, rand::SecureRandom};
use std::{
    collections::VecDeque,
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

const HEAD: usize = 8 << 10;
const BODY: usize = 256 << 10;
const PATIENCE: Duration = Duration::from_secs(10);
/// So long a number may be used, once.
const FRESH: Duration = Duration::from_secs(30);

fn random() -> String {
    let mut b = [0; 16];
    ring::rand::SystemRandom::new().fill(&mut b).expect("the system gives random numbers");
    hex(&b)
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Option<Vec<u8>> {
    let pair = |i| s.get(i..i + 2).and_then(|p| u8::from_str_radix(p, 16).ok());
    s.len().is_multiple_of(2).then(|| (0..s.len()).step_by(2).map(pair).collect()).flatten()
}
fn message(what: &str, theirs: &str, ours: &str, body: &[u8]) -> Vec<u8> {
    [what.as_bytes(), b"\n", theirs.as_bytes(), b"\n", ours.as_bytes(), b"\n", body].concat()
}
fn odd(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

struct Message {
    /// `GET /ready HTTP/1.1` or `HTTP/1.1 200 OK`.
    first: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}
impl Message {
    fn header(&self, name: &str) -> &str {
        self.headers.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v)
    }
}
async fn read(s: &mut (impl AsyncRead + Unpin)) -> io::Result<Message> {
    let mut b = vec![];
    let end = loop {
        if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if b.len() > HEAD {
            return Err(odd("the head is too long"));
        }
        if s.read_buf(&mut b).await? == 0 {
            return Err(odd("it ended in the head"));
        }
    };
    let head = String::from_utf8(b[..end].to_vec()).map_err(|_| odd("the head is no text"))?;
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let mut m = Message { first, headers, body: b.split_off(end + 4) };
    let length = m.header("content-length");
    let length: usize = if length.is_empty() { 0 } else { length.parse().map_err(|_| odd("no length"))? };
    if length > BODY {
        return Err(odd("the body is too long"));
    }
    while m.body.len() < length {
        if s.read_buf(&mut m.body).await? == 0 {
            return Err(odd("it ended in the body"));
        }
    }
    m.body.truncate(length);
    Ok(m)
}
async fn write(
    s: &mut (impl AsyncWrite + Unpin),
    first: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut out = format!("{first}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        out += &format!("{k}: {v}\r\n");
    }
    out += "\r\n";
    s.write_all(&[out.as_bytes(), body].concat()).await?;
    s.shutdown().await
}

/// Numbers that were given out and not used yet.
#[derive(Default)]
struct Given(Mutex<VecDeque<(String, Instant)>>);
impl Given {
    fn give(&self) -> String {
        let (n, mut all) = (random(), self.0.lock().unwrap());
        all.retain(|(_, t)| t.elapsed() < FRESH);
        if all.len() >= 256 {
            all.pop_front();
        }
        all.push_back((n.clone(), Instant::now()));
        n
    }
    fn take(&self, n: &str) -> bool {
        let mut all = self.0.lock().unwrap();
        all.retain(|(_, t)| t.elapsed() < FRESH);
        all.iter().position(|(x, _)| x == n).and_then(|i| all.remove(i)).is_some()
    }
}

/// What a copy answers with.
pub trait Answers: Send + Sync + 'static {
    /// For everybody: status and a line of text.
    fn open(&self, path: &str) -> (u16, String);
    /// Only for who has the key.
    fn order(&self, body: Value) -> impl Future<Output = Result<Value, String>> + Send;
}

pub async fn serve<A: Answers>(l: TcpListener, key: hmac::Key, a: Arc<A>) -> io::Result<()> {
    let (given, room) = (Arc::new(Given::default()), Arc::new(Semaphore::new(64)));
    loop {
        let permit = room.clone().acquire_owned().await.expect("never closed");
        let mut s = match l.accept().await {
            Ok((s, _)) => s,
            // Too many open files, or a caller that left at once. Neither ends the agent.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (a, key, given) = (a.clone(), key.clone(), given.clone());
        tokio::spawn(async move {
            let _ = tokio::time::timeout(PATIENCE, one(&mut s, &key, &given, &*a)).await;
            drop(permit);
        });
    }
}
async fn one<A: Answers>(s: &mut TcpStream, key: &hmac::Key, given: &Given, a: &A) -> io::Result<()> {
    let m = read(s).await?;
    let mut parts = m.first.split(' ');
    let (method, path) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    match (method, path) {
        ("GET", "/number") => write(s, "HTTP/1.1 200 OK", &[], given.give().as_bytes()).await,
        ("GET", p) => {
            let (status, text) = a.open(p);
            write(s, &format!("HTTP/1.1 {status} -"), &[], format!("{text}\n").as_bytes()).await
        }
        ("POST", "/order") => {
            let (ours, theirs) = (m.header("x-number"), m.header("x-caller"));
            let mac = unhex(m.header("x-mac")).unwrap_or_default();
            let signed = hmac::verify(key, &message("order", theirs, ours, &m.body), &mac).is_ok();
            // Used up only by who has the key, or a stranger could burn the numbers of others.
            if !signed || !given.take(ours) {
                return write(s, "HTTP/1.1 403 -", &[], b"not signed, or too late\n").await;
            }
            let body: Result<serde_json::Value, _> = serde_json::from_slice(&m.body);
            let done = match body {
                Ok(j) => a.order(Value::from_json(&j)).await,
                Err(e) => Err(format!("the order cannot be read: {e}")),
            };
            let (status, v) = match done {
                Ok(v) => (200, v),
                Err(why) => (409, Value::map([("error", Value::text(why))])),
            };
            let text = v.to_json().map_err(|e| odd(e.to_string()))?.to_string();
            let mac = hex(hmac::sign(key, &message("answer", theirs, ours, text.as_bytes())).as_ref());
            write(s, &format!("HTTP/1.1 {status} -"), &[("X-Mac", &mac)], text.as_bytes()).await
        }
        _ => write(s, "HTTP/1.1 404 -", &[], b"").await,
    }
}

#[derive(Debug)]
pub enum Trouble {
    /// Nobody answered, or a stranger did. An order may still have arrived.
    Unclear(String),
    /// The copy said no, and nothing has changed.
    Refused(String),
}
async fn send(to: SocketAddr, first: &str, headers: &[(&str, &str)], body: &[u8]) -> io::Result<Message> {
    let mut s = TcpStream::connect(to).await?;
    write(&mut s, first, headers, body).await?;
    read(&mut s).await
}
/// Sends an order to a copy and checks who answers.
pub async fn ask(to: SocketAddr, key: &hmac::Key, order: &Value) -> Result<Value, Trouble> {
    let unclear = |e: io::Error| Trouble::Unclear(format!("the copy at {to} does not answer: {e}"));
    let body = order.to_json().map_err(|e| Trouble::Refused(e.to_string()))?.to_string();
    let work = async {
        let number = send(to, "GET /number HTTP/1.1", &[], b"").await.map_err(unclear)?;
        let ours = String::from_utf8(number.body).unwrap_or_default();
        if unhex(&ours).is_none_or(|n| n.len() != 16) {
            return Err(Trouble::Unclear(format!("what listens at {to} is no copy of ours")));
        }
        let mine = random();
        let mac = hex(hmac::sign(key, &message("order", &mine, &ours, body.as_bytes())).as_ref());
        let headers = [("X-Number", &*ours), ("X-Caller", &*mine), ("X-Mac", &*mac)];
        let m = send(to, "POST /order HTTP/1.1", &headers, body.as_bytes()).await.map_err(unclear)?;
        let mac = unhex(m.header("x-mac")).unwrap_or_default();
        if hmac::verify(key, &message("answer", &mine, &ours, &m.body), &mac).is_err() {
            return Err(Trouble::Unclear(format!("the answer from {to} is not signed by a copy of ours")));
        }
        let j = serde_json::from_slice(&m.body).map_err(|e| Trouble::Unclear(e.to_string()))?;
        let v = Value::from_json(&j);
        match v.get("error").and_then(Value::as_text) {
            Some(e) if m.first.contains(" 409 ") => Err(Trouble::Refused(e.to_owned())),
            _ => Ok(v),
        }
    };
    tokio::time::timeout(PATIENCE, work)
        .await
        .unwrap_or_else(|_| Err(Trouble::Unclear(format!("the copy at {to} does not answer in time"))))
}
/// `/ready` or `/live`, for the check in the container: the first line of the answer.
pub async fn look(to: SocketAddr, path: &str) -> io::Result<(bool, String)> {
    let m = tokio::time::timeout(PATIENCE, send(to, &format!("GET {path} HTTP/1.1"), &[], b"")).await??;
    Ok((m.first.contains(" 200 "), String::from_utf8_lossy(&m.body).trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Copy;
    impl Answers for Copy {
        fn open(&self, path: &str) -> (u16, String) {
            if path == "/ready" { (200, "yes".into()) } else { (404, String::new()) }
        }
        async fn order(&self, body: Value) -> Result<Value, String> {
            match body.get("order").and_then(Value::as_text) {
                Some("echo") => Ok(body),
                _ => Err("no such order".into()),
            }
        }
    }
    fn key(b: u8) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &[b; 32])
    }
    async fn copy() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(serve(l, key(1), Arc::new(Copy)));
        at
    }
    fn echo() -> Value {
        Value::map([("order", Value::text("echo")), ("n", Value::Int(7))])
    }

    #[tokio::test]
    async fn only_the_key_gives_orders() {
        let at = copy().await;
        assert_eq!(ask(at, &key(1), &echo()).await.unwrap(), echo());
        assert!(matches!(ask(at, &key(1), &Value::map::<&str>([])).await, Err(Trouble::Refused(_))));
        assert!(matches!(ask(at, &key(2), &echo()).await, Err(Trouble::Unclear(_))));
        assert_eq!(look(at, "/ready").await.unwrap(), (true, "yes".into()));
        assert!(!look(at, "/other").await.unwrap().0);
    }
    #[tokio::test]
    async fn an_order_counts_once() {
        let at = copy().await;
        let ours = String::from_utf8(send(at, "GET /number HTTP/1.1", &[], b"").await.unwrap().body).unwrap();
        let body = echo().to_json().unwrap().to_string();
        let mac = hex(hmac::sign(&key(1), &message("order", "me", &ours, body.as_bytes())).as_ref());
        let headers = [("X-Number", &*ours), ("X-Caller", "me"), ("X-Mac", &*mac)];
        let mut firsts = vec![];
        for _ in 0..2 {
            firsts.push(send(at, "POST /order HTTP/1.1", &headers, body.as_bytes()).await.unwrap().first);
        }
        assert!(firsts[0].contains(" 200 ") && firsts[1].contains(" 403 "), "{firsts:?}");
        // The same order with another content.
        let ours = String::from_utf8(send(at, "GET /number HTTP/1.1", &[], b"").await.unwrap().body).unwrap();
        let headers = [("X-Number", &*ours), ("X-Caller", "me"), ("X-Mac", &*mac)];
        let m = send(at, "POST /order HTTP/1.1", &headers, body.as_bytes()).await.unwrap();
        assert!(m.first.contains(" 403 "));
    }
    /// Who stands in the way can neither make up an answer nor repeat an old one.
    #[tokio::test]
    async fn a_strangers_answer_is_unclear() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let m = read(&mut s).await.unwrap();
                let body: &[u8] =
                    if m.first.starts_with("GET") { &[b'a'; 32] } else { b"{\"phase\":\"empty\"}" };
                write(&mut s, "HTTP/1.1 200 OK", &[("X-Mac", "00")], body).await.unwrap();
            }
        });
        assert!(matches!(ask(at, &key(1), &echo()).await, Err(Trouble::Unclear(_))));
    }
    #[tokio::test]
    async fn nonsense_does_not_stop_it() {
        let at = copy().await;
        for junk in [
            &b"\r\n\r\n"[..],
            b"GET",
            b"POST /order HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
            &[0xff; 9000],
        ] {
            let mut s = TcpStream::connect(at).await.unwrap();
            let _ = s.write_all(junk).await;
            let _ = s.shutdown().await;
            let _ = s.read_to_end(&mut vec![]).await;
        }
        assert!(look(at, "/ready").await.unwrap().0);
    }
}
