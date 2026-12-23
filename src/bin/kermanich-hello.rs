//! `kermanich-hello`: a small program to begin with, see `hello.rs`. Everything comes from the environment:
//!
//! - `PORT`: where it listens. Without it 8080.
//! - `TEXT` and `NAME`: it answers `<TEXT> from <NAME>`. Without them `Hello from hello`.
//! - `EXIT`: it says its line and ends at once with this code, as a job does, or a version that does not work.
//! - `DATA`: a folder on a volume, if there is one.
//! - `DATABASE_URI`, `DATABASE_PASSWORD`, `DATABASE_CA`: a Postgres database, if there is one. The same names come from
//!   `uses: [{ref: Postgres/shop, as: DATABASE, access: owner}]`.
use kermanich_engine_postgres::hello::{Database, Hello, serve};
use std::{process::ExitCode, sync::Arc};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("kermanich-hello: {e}");
            ExitCode::FAILURE
        }
    }
}
async fn run() -> Result<u8, String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let version = kermanich_proto::version::shown();
    if std::env::args().nth(1).is_some_and(|a| a == "--version") {
        println!("kermanich-hello {version}");
        return Ok(0);
    }
    let (text, name) = (env("TEXT").unwrap_or("Hello".into()), env("NAME").unwrap_or("hello".into()));
    if let Some(code) = env("EXIT") {
        let code = code.parse().map_err(|_| "EXIT is no number from 0 to 255")?;
        println!("{text} from {name}");
        return Ok(code);
    }
    // First of all, so that no signal is missed. As the first program of a container it would have no effect otherwise.
    let bad = |e: std::io::Error| e.to_string();
    let mut term = signal(SignalKind::terminate()).map_err(bad)?;
    let mut int = signal(SignalKind::interrupt()).map_err(bad)?;
    let port: u16 =
        env("PORT").unwrap_or("8080".into()).parse().map_err(|_| "PORT is no number of a port")?;
    let database = env("DATABASE_URI")
        .map(|uri| Database::new(&uri, env("DATABASE_PASSWORD").as_deref(), env("DATABASE_CA")))
        .transpose()?;
    let copy = std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_owned();
    let h = Hello {
        text,
        name,
        copy,
        version,
        database,
        data: env("DATA").map(|d| tokio::sync::Mutex::new(d.into())),
    };
    let l = TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("port {port}: {e}"))?;
    println!("kermanich-hello: listening on {port}");
    serve(l, Arc::new(h), async {
        tokio::select! { _ = term.recv() => (), _ = int.recv() => () }
    })
    .await;
    println!("kermanich-hello: ended");
    Ok(0)
}
