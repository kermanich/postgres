//! `kermanich-postgres-agent`: the first program in the container of a copy.
//! `kermanich-postgres-agent test [<moment>|newest]` restores a backup into empty folders and reads all of it.
//! For tests and by hand, beside a running one:
//! `kermanich-postgres-agent check /ready`, and `kermanich-postgres-agent order state|make` with its secret,
//! or `… order restore <number of the database> <moment>`.
use kermanich_engine_postgres::agent::{http, keys::Keys, run};
use kermanich_model::Value;

fn main() -> std::process::ExitCode {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let end = rt.map_err(|e| e.to_string()).and_then(|rt| rt.block_on(work()));
    match end {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kermanich-postgres-agent: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
async fn work() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let setup = run::Setup::from_env()?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["run"] => run::run(setup).await,
        ["test", ref at @ ..] if at.len() < 2 => {
            let system = std::env::var("KERMANICH_SOURCE_SYSTEM").ok().and_then(|s| s.parse().ok());
            let system = system.ok_or("KERMANICH_SOURCE_SYSTEM is no number")?;
            run::test(setup, system, at.first().copied().unwrap_or_default()).await
        }
        ["check", path] => {
            let to = ([127, 0, 0, 1], setup.port).into();
            let (good, text) = http::look(to, path).await.map_err(|e| e.to_string())?;
            println!("{text}");
            if good { Ok(()) } else { Err("not good".into()) }
        }
        ["order", word, ref more @ ..] if more.is_empty() || (word == "restore" && more.len() == 2) => {
            let keys = std::fs::read(setup.secret.join("agent")).and_then(|b| Keys::new(&b));
            let keys = keys.map_err(|e| format!("{}/agent: {e}", setup.secret.display()))?;
            let to = ([127, 0, 0, 1], setup.port).into();
            let names = ["system", "at"].into_iter().zip(more.iter().map(|m| Value::text(*m)));
            let order = Value::map(names.chain([("order", Value::text(word))]));
            match http::ask(to, &keys.orders(), &order).await {
                Ok(v) => println!("{}", v.to_json().map_err(|e| e.to_string())?),
                Err(http::Trouble::Refused(e) | http::Trouble::Unclear(e)) => return Err(e),
            }
            Ok(())
        }
        _ => {
            Err("usage: kermanich-postgres-agent [run | test [<moment>] | check <path> | order <word>]"
                .into())
        }
    }
}
