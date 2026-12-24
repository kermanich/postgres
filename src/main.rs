//! `kermanich-engine-postgres`: answers the core on a Unix socket.
use kermanich_engine_postgres::Postgres;
use kermanich_proto::{engine, wire};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};
use tokio::{net::UnixListener, sync::mpsc::Receiver};

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let end = rt.map_err(|e| e.to_string()).and_then(|rt| rt.block_on(run()));
    if let Err(e) = end {
        eprintln!("kermanich-engine-postgres: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let run = PathBuf::from(env("KERMANICH_RUN").unwrap_or("/run/kermanich".into()));
    let dial = match env("KERMANICH_POSTGRES_DIAL") {
        None => None,
        Some(d) => {
            let parts = d.rsplit_once(':').and_then(|(h, p)| Some((h.to_owned(), p.parse().ok()?)));
            Some(parts.ok_or("KERMANICH_POSTGRES_DIAL is not `host:port`")?)
        }
    };
    let socket = run.join("engines/postgres.sock");
    std::fs::create_dir_all(run.join("engines")).map_err(|e| format!("{}: {e}", socket.display()))?;
    // A socket that nobody answers is left over from a kill.
    if tokio::net::UnixStream::connect(&socket).await.is_ok() {
        return Err(format!("{} is in use by another engine", socket.display()));
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    // Who may call is decided by the user ID below, not by the file.
    let open = std::fs::Permissions::from_mode(0o666);
    std::fs::set_permissions(&socket, open).map_err(|e| format!("{}: {e}", socket.display()))?;

    let callers = callers(env("KERMANICH_CALLERS"))?;
    let mut engine = Postgres::new(run.join("courier.sock"), dial);
    // The image of the class production. A release is built with its name. The setting is only for tests.
    let built = option_env!("KERMANICH_POSTGRES").filter(|i| !i.is_empty()).map(str::to_owned);
    engine.image = env("KERMANICH_POSTGRES_TEST_IMAGE").or(built);
    if engine.image.as_ref().is_some_and(|i| !i.contains("@sha256:")) {
        return Err("the image of the class production is not named by its digest".into());
    }
    let engine = Arc::new(engine);
    eprintln!("kermanich-engine-postgres: listening on {}", socket.display());
    let may = move |uid| callers.contains(&uid);
    let serve =
        wire::serve_some(listener, may, wire::MAX_FRAME, move |_, r: engine::Request, _, _: Receiver<()>| {
            let engine = engine.clone();
            async move { engine::answer(&*engine, r).await }
        });
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    tokio::select! {
        e = serve => e.map_err(|e| e.to_string()),
        _ = stop.recv() => Ok(()),
    }
}

/// User IDs that may call: the list in the setting, or the user `kermanich` and ourselves.
fn callers(setting: Option<String>) -> Result<Vec<u32>, String> {
    if let Some(s) = setting {
        let ids = s.split(',').map(|u| u.trim().parse::<u32>()).collect::<Result<_, _>>();
        return ids.map_err(|_| "KERMANICH_CALLERS is not a list of user IDs".into());
    }
    let mut ids: Vec<u32> = std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            (f.next()? == "kermanich").then(|| f.nth(1)?.parse().ok()).flatten()
        })
        .collect();
    if let Ok(own) = std::fs::metadata("/proc/self") {
        ids.push(std::os::unix::fs::MetadataExt::uid(&own));
    }
    Ok(ids)
}
