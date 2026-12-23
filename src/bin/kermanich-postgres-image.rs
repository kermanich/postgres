//! `kermanich-postgres-image`: writes the image of a copy as an OCI layout. Without network.
//!
//! ```text
//! kermanich-postgres-image <version> <name of the base> <folder with licences> <out> \
//!     (<cpu> <manifest of the base> <config of the base> <agent>)...
//! ```
//! It prints the digest of the image. The layers of the base are named in the layout, but not in it.
//!
//! ```text
//! kermanich-postgres-image hello <version> <folder with licences> <folder> (<cpu> <kermanich-hello>)...
//! ```
//! writes `images-<cpu>.tar` for each processor into this folder: the image of `kermanich-hello`, which has no base.
use kermanich_engine_postgres::image::{AGENT, Base, alone, build, files, pack, write};
use std::{fs, io, path::Path};

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match work(&args) {
        Ok(digest) => {
            println!("{digest}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kermanich-postgres-image: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
fn hello(args: &[String]) -> io::Result<String> {
    const HELLO: &str = "usr/local/bin/kermanich-hello";
    let [version, licences, out, rest @ ..] = args else { return Err(io::Error::other(USAGE)) };
    if rest.is_empty() || !rest.len().is_multiple_of(2) {
        return Err(io::Error::other(USAGE));
    }
    let mut images = vec![];
    for one in rest.chunks(2) {
        let files = files(HELLO, Path::new(&one[1]), Path::new(licences))?;
        images.push((one[0].as_str(), alone(HELLO, &files, &one[0], version)?));
    }
    let mut digest = String::new();
    for one in rest.chunks(2) {
        let (name, tar) = pack(&images, &one[0])?;
        fs::write(Path::new(out).join(format!("images-{}.tar", one[0])), tar)?;
        digest = name;
    }
    Ok(digest)
}
fn work(args: &[String]) -> io::Result<String> {
    if let ["hello", ..] = args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        return hello(&args[1..]);
    }
    let [version, name, licences, out, rest @ ..] = args else { return Err(io::Error::other(USAGE)) };
    if rest.is_empty() || !rest.len().is_multiple_of(4) {
        return Err(io::Error::other(USAGE));
    }
    let read = |p: &String| fs::read(p).map_err(|e| io::Error::new(e.kind(), format!("{p}: {e}")));
    let mut images = vec![];
    for one in rest.chunks(4) {
        let base = Base { manifest: read(&one[1])?, config: read(&one[2])?, name: name.clone() };
        let files = files(AGENT, Path::new(&one[3]), Path::new(licences))?;
        images.push((one[0].as_str(), build(&base, &files, &one[0], version)?));
    }
    write(Path::new(out), &images)
}
const USAGE: &str = "usage: kermanich-postgres-image <version> <name of the base> <licences> <out> \
                     (<cpu> <manifest> <config> <agent>)...\n       \
                     kermanich-postgres-image hello <version> <licences> <folder> (<cpu> <program>)...";
