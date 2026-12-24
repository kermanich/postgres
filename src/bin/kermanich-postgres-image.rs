//! `kermanich-postgres-image`: writes the image of a copy as an OCI layout. Without network.
//!
//! ```text
//! kermanich-postgres-image <version> <name of the base> <folder with licences> <out> \
//!     (<cpu> <manifest of the base> <config of the base> <agent> <folder with Debian packages>)...
//! ```
//! It prints the digest of the image. The layers of the base are named in the layout, but not in it.
//!
//! ```text
//! kermanich-postgres-image packages <cpu> <folder with Debian packages> <out>
//! ```
//! writes only the files that we take from the packages, for a test. Both need the program `xz`.
//!
//! ```text
//! kermanich-postgres-image hello <version> <folder with licences> <folder> (<cpu> <kermanich-hello>)...
//! ```
//! writes `images-<cpu>.tar` for each processor into this folder: the image of `kermanich-hello`, which has no base.
//!
//! ```text
//! kermanich-postgres-image postgres <version> <name of the base> <folder with licences> <folder> \
//!     (<cpu> <manifest of the base> <config of the base> <agent> <folder with Debian packages>)...
//! ```
//! adds the image of PostgreSQL to the files that `hello` wrote into this folder. Only the base that we know is taken.
//! The layers of the base are not in there: a machine fetches them from the registry of the base.
use kermanich_engine_postgres::image::{
    AGENT, Base, Blob, File, add, alone, build, files, known, pack, packages, unpack, write, xz,
};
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
fn from_packages(cpu: &str, folder: &str) -> io::Result<Vec<File>> {
    unpack(packages(cpu)?, Path::new(folder), &xz)
}
fn only_packages(cpu: &str, folder: &str, out: &str) -> io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let all = from_packages(cpu, folder)?;
    for f in &all {
        let to = Path::new(out).join(&f.path);
        fs::create_dir_all(to.parent().unwrap_or(Path::new(out)))?;
        fs::write(&to, &f.content)?;
        fs::set_permissions(&to, fs::Permissions::from_mode(f.mode))?;
    }
    Ok(format!("{} files", all.len()))
}
fn work(args: &[String]) -> io::Result<String> {
    if let ["hello", ..] = args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        return hello(&args[1..]);
    }
    if let [word, cpu, folder, out] = args
        && word == "packages"
    {
        return only_packages(cpu, folder, out);
    }
    if let Some((word, args)) = args.split_first()
        && word == "postgres"
    {
        let (out, images) = above(args, true)?;
        let mut done = vec![];
        // First all of them, then the files: no half release.
        for (cpu, _) in &images {
            let file = Path::new(out).join(format!("images-{cpu}.tar"));
            let old =
                fs::read(&file).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))?;
            done.push((file, add(&old, &images, cpu)?));
        }
        let digest = done.first().map(|d| d.1.0.clone()).unwrap_or_default();
        for (file, (_, tar)) in done {
            fs::write(file, tar)?;
        }
        return Ok(digest);
    }
    let (out, images) = above(args, false)?;
    write(Path::new(out), &images)
}
/// By processor.
type Images<'a> = Vec<(&'a str, Vec<Blob>)>;
/// Our layer on the base, for each processor, and the folder for the result.
fn above(args: &[String], release: bool) -> io::Result<(&str, Images<'_>)> {
    let [version, name, licences, out, rest @ ..] = args else { return Err(io::Error::other(USAGE)) };
    if rest.is_empty() || !rest.len().is_multiple_of(5) {
        return Err(io::Error::other(USAGE));
    }
    let read = |p: &String| fs::read(p).map_err(|e| io::Error::new(e.kind(), format!("{p}: {e}")));
    let mut images = vec![];
    for one in rest.chunks(5) {
        let base = Base { manifest: read(&one[1])?, config: read(&one[2])?, name: name.clone() };
        if release {
            known(&base, &one[0])?;
        }
        let mut files = files(AGENT, Path::new(&one[3]), Path::new(licences))?;
        files.extend(from_packages(&one[0], &one[4])?);
        images.push((one[0].as_str(), build(&base, &files, &one[0], version)?));
    }
    Ok((out, images))
}
const USAGE: &str = "usage: kermanich-postgres-image <version> <name of the base> <licences> <out> \
                     (<cpu> <manifest> <config> <agent> <packages>)...\n       \
                     kermanich-postgres-image hello <version> <licences> <folder> (<cpu> <program>)...\n       \
                     kermanich-postgres-image postgres <version> <name of the base> <licences> <folder> \
                     (<cpu> <manifest> <config> <agent> <packages>)...\n       \
                     kermanich-postgres-image packages <cpu> <packages> <out>";
