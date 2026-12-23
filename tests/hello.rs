//! `kermanich-hello` as a program: what it takes from its environment, and how it ends.
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Command, Stdio},
};

fn hello(env: &[(&str, &str)]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kermanich-hello"));
    c.env_clear().envs(env.iter().copied()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}
#[test]
fn it_ends_with_the_code_that_it_was_given() {
    for (env, code, says) in [
        (&[("EXIT", "0")][..], 0, "Hello from hello\n"),
        (&[("EXIT", "3"), ("TEXT", "Bye"), ("NAME", "job")], 3, "Bye from job\n"),
        (&[("EXIT", "many")], 1, ""),
        (&[("PORT", "many")], 1, ""),
        (&[("DATABASE_URI", "nowhere")], 1, ""),
    ] {
        let o = hello(env).output().unwrap();
        assert_eq!((o.status.code(), &*String::from_utf8_lossy(&o.stdout)), (Some(code), says), "{env:?}");
        assert_eq!(o.stderr.is_empty(), !says.is_empty(), "{env:?}");
    }
}
#[test]
fn it_serves_and_ends_at_sigterm() {
    // A free port, asked for a moment before.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string();
    let mut p = hello(&[("PORT", &port), ("NAME", "shop"), ("SECRET", "very-secret")]).spawn().unwrap();
    let mut out = BufReader::new(p.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, format!("kermanich-hello: listening on {port}\n"));
    let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    s.write_all(b"GET /a?token=x HTTP/1.1\r\n\r\n").unwrap();
    let mut a = String::new();
    s.read_to_string(&mut a).unwrap();
    assert!(a.contains("\r\n\r\nHello from shop\n") && !a.contains("very-secret"), "{a}");
    assert!(Command::new("kill").arg(p.id().to_string()).status().unwrap().success());
    assert_eq!(p.wait().unwrap().code(), Some(0));
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "200 GET /a\nkermanich-hello: ended\n", "what follows `?` is in no log");
}
