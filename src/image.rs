//! The image of a copy: the published image of PostgreSQL, byte for byte, and one layer of ours on top.
//!
//! No network, no clock, no container builder. The same files give the same bytes, so everybody can build it
//! again and compare. Written after the OCI image specification 1.1 (image-layout.md, manifest.md, config.md).
use crate::names::MAJOR;
use serde_json::{Value as J, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
/// Not compressed: then no version of a compressor changes the bytes.
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
pub const AGENT: &str = "usr/local/bin/kermanich-postgres-agent";

/// The base of a release, for x86-64: the manifest and the configuration that the registry gives for `postgres:18.7-trixie`.
/// The release takes both names from here. Each one stands on a line of its own.
pub const BASE_MANIFEST_X86_64: &str =
    "sha256:07315615d76e42127d2030b527f049d8a0af49e64f2b6fe6fcde26f9ce4bf786";
pub const BASE_CONFIG_X86_64: &str =
    "sha256:d476eb14946f8bdb46d61e914fdba97ba0d471db07f0d96b111235dff4b1489c";
/// The agent of a machine reads a part of `images.tar` into memory, and refuses a larger one.
const LARGEST: usize = 64 << 20;

/// A blob of a layout: its digest and its content.
pub type Blob = (String, Vec<u8>);

pub struct File {
    /// Path in the image, without `/` at the beginning.
    pub path: String,
    pub content: Vec<u8>,
    pub mode: u32,
}
pub struct Base {
    /// The manifest for one processor, exactly as the registry gave it.
    pub manifest: Vec<u8>,
    pub config: Vec<u8>,
    /// What the base is called, for the label: `docker.io/library/postgres:18.7-trixie`.
    pub name: String,
}
fn odd(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}
fn digest(b: &[u8]) -> String {
    let hex: String = Sha256::digest(b).iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Only the base that we know may go into a release.
pub fn known(base: &Base, cpu: &str) -> io::Result<()> {
    let want = match cpu {
        "amd64" => [BASE_MANIFEST_X86_64, BASE_CONFIG_X86_64],
        _ => return Err(odd(format!("no base is listed for {cpu} yet"))),
    };
    for (what, b, want) in [("manifest", &base.manifest, want[0]), ("configuration", &base.config, want[1])] {
        if digest(b) != want {
            return Err(odd(format!("the {what} of the base is {}, and not {want}", digest(b))));
        }
    }
    Ok(())
}

/// All folders above the files, then the files, in the order of their names. Everything belongs to root.
pub fn layer(files: &[File]) -> io::Result<Vec<u8>> {
    let mut all: BTreeMap<String, Option<&File>> = BTreeMap::new();
    for f in files {
        let parts: Vec<&str> = f.path.split('/').collect();
        if parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
            return Err(odd(format!("{} is no path in an image", f.path)));
        }
        for i in 1..parts.len() {
            all.entry(format!("{}/", parts[..i].join("/"))).or_insert(None);
        }
        if all.insert(f.path.clone(), Some(f)).is_some() {
            return Err(odd(format!("{} is there twice", f.path)));
        }
    }
    let mut out = tar::Builder::new(vec![]);
    out.mode(tar::HeaderMode::Deterministic);
    for (path, f) in &all {
        let mut h = tar::Header::new_gnu();
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mode(f.map_or(0o755, |f| f.mode));
        h.set_entry_type(if f.is_some() { tar::EntryType::Regular } else { tar::EntryType::Directory });
        let content: &[u8] = f.map_or(&[], |f| &f.content);
        h.set_size(content.len() as u64);
        out.append_data(&mut h, path, content)?;
    }
    out.into_inner()
}

/// Our image as parts of an OCI layout: name of the blob and content. The first one is the manifest.
pub fn build(base: &Base, files: &[File], cpu: &str, version: &str) -> io::Result<Vec<Blob>> {
    let read = |what: &str, b: &[u8]| -> io::Result<J> {
        serde_json::from_slice(b).map_err(|e| odd(format!("the {what} of the base: {e}")))
    };
    let (mut manifest, mut config) = (read("manifest", &base.manifest)?, read("config", &base.config)?);
    // A manifest and a config that do not belong together would give an image of two halves.
    if manifest["config"]["digest"] != digest(&base.config).as_str() {
        return Err(odd("the config does not belong to the manifest of the base"));
    }
    if config["architecture"] != cpu || config["os"] != "linux" {
        return Err(odd(format!("the base is for {}, not for {cpu}", config["architecture"])));
    }
    let major = format!("PG_MAJOR={MAJOR}");
    if !config["config"]["Env"].as_array().is_some_and(|e| e.iter().any(|v| *v == major.as_str())) {
        return Err(odd(format!(
            "the base is not PostgreSQL {MAJOR}: databases that are there could not start"
        )));
    }
    let layer = layer(files)?;
    let count = |v: &J| v.as_array().map(Vec::len);
    let below = count(&manifest["layers"]);
    if below.is_none() || below != count(&config["rootfs"]["diff_ids"]) {
        return Err(odd("the layers of the base are not all named"));
    }
    let push = |v: &mut J, x: J| match v {
        J::Array(a) => a.push(x),
        v => *v = json!([x]),
    };
    let created = config["created"].clone();
    push(&mut config["rootfs"]["diff_ids"], digest(&layer).into());
    push(&mut config["history"], json!({"created": created, "created_by": format!("kermanich {version}")}));
    let c = config["config"].as_object_mut().ok_or_else(|| odd("the base has no settings"))?;
    // The start program of the base makes a database by itself on every empty disk.
    c.remove("Cmd");
    c.remove("Volumes");
    c.insert("Entrypoint".into(), json!([format!("/{AGENT}")]));
    c.insert("User".into(), "999:999".into());
    c.insert("StopSignal".into(), "SIGTERM".into());
    c.insert(
        "Labels".into(),
        json!({
            "org.opencontainers.image.title": "kermanich-postgres",
            "org.opencontainers.image.version": version,
            "org.opencontainers.image.source": "https://github.com/kermanich/postgres",
            "org.opencontainers.image.base.name": base.name,
            "org.opencontainers.image.base.digest": digest(&base.manifest),
        }),
    );
    let config = config.to_string().into_bytes();
    push(&mut manifest["layers"], json!({"mediaType": LAYER, "digest": digest(&layer), "size": layer.len()}));
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST,
        "config": {"mediaType": CONFIG, "digest": digest(&config), "size": config.len()},
        "layers": manifest["layers"],
    });
    let manifest = manifest.to_string().into_bytes();
    Ok([manifest, config, layer].into_iter().map(|b| (digest(&b), b)).collect())
}

/// An image of one static program and nothing below it: no shell, no libraries, no files of a system.
pub fn alone(program: &str, files: &[File], cpu: &str, version: &str) -> io::Result<Vec<Blob>> {
    if !files.iter().any(|f| f.path == program && f.mode & 0o111 != 0) {
        return Err(odd(format!("{program} is not among the files, or nobody may run it")));
    }
    let name = program.rsplit('/').next().unwrap_or(program);
    let layer = layer(files)?;
    let config = json!({
        "architecture": cpu, "os": "linux",
        "config": {
            "Entrypoint": [format!("/{program}")],
            // Not root, also where nobody says who runs it.
            "User": "10001:10001",
            "StopSignal": "SIGTERM",
            "Labels": {
                "org.opencontainers.image.title": name,
                "org.opencontainers.image.version": version,
                "org.opencontainers.image.source": "https://github.com/kermanich/postgres",
                "org.opencontainers.image.licenses": "Apache-2.0",
            },
        },
        "rootfs": {"type": "layers", "diff_ids": [digest(&layer)]},
        "history": [{"created_by": format!("kermanich {version}")}],
    });
    let config = config.to_string().into_bytes();
    let manifest = json!({
        "schemaVersion": 2, "mediaType": MANIFEST,
        "config": {"mediaType": CONFIG, "digest": digest(&config), "size": config.len()},
        "layers": [{"mediaType": LAYER, "digest": digest(&layer), "size": layer.len()}],
    });
    let manifest = manifest.to_string().into_bytes();
    Ok([manifest, config, layer].into_iter().map(|b| (digest(&b), b)).collect())
}
/// A layout for the machines of one processor, as one file. The index names the images for all of them, because its digest
/// is the name of the image, and has to be the same everywhere. The others are named and not there.
pub fn pack(images: &[(&str, Vec<Blob>)], cpu: &str) -> io::Result<(String, Vec<u8>)> {
    let (name, index) = index(images)?;
    let mine = images.iter().find(|i| i.0 == cpu).ok_or_else(|| odd(format!("no image for {cpu}")))?;
    let mut blobs: BTreeMap<&str, &[u8]> = mine.1.iter().map(|(n, b)| (&n[..], &b[..])).collect();
    blobs.insert(&name, &index);
    let file = |path: String, content: &[u8]| File { path, content: content.to_vec(), mode: 0o644 };
    let mut files: Vec<File> =
        blobs.iter().map(|(n, b)| file(format!("blobs/{}", n.replace(':', "/")), b)).collect();
    for (n, b) in heads(&name, index.len()) {
        files.push(file(n.into(), b.as_bytes()));
    }
    let tar = layer(&files)?;
    Ok((name, tar))
}
/// The same file with one more image in it. A second time changes nothing.
pub fn add(tar: &[u8], images: &[(&str, Vec<Blob>)], cpu: &str) -> io::Result<(String, Vec<u8>)> {
    if let Some((name, b)) = images.iter().flat_map(|i| &i.1).find(|b| b.1.len() > LARGEST) {
        return Err(odd(format!("{name} has {} bytes, and an agent reads at most {LARGEST}", b.len())));
    }
    let (name, more) = pack(images, cpu)?;
    let (mut all, more) = (opened(tar)?, opened(&more)?);
    let list = |of: &BTreeMap<String, Vec<u8>>| -> io::Result<Vec<J>> {
        let text = of.get("index.json").ok_or_else(|| odd("the file is no layout of images"))?;
        let index: J = serde_json::from_slice(text).map_err(|e| odd(format!("index.json: {e}")))?;
        index["manifests"].as_array().cloned().ok_or_else(|| odd("index.json names no images"))
    };
    let mut both = list(&all)?;
    both.retain(|m| m["digest"] != name.as_str());
    both.extend(list(&more)?);
    all.extend(more);
    let index = json!({"schemaVersion": 2, "mediaType": INDEX, "manifests": both}).to_string();
    all.insert("index.json".into(), index.into_bytes());
    let files: Vec<File> =
        all.into_iter().map(|(path, content)| File { path, content, mode: 0o644 }).collect();
    Ok((name, layer(&files)?))
}
/// The files of a layout. A part whose content does not fit its name is refused.
fn opened(tar: &[u8]) -> io::Result<BTreeMap<String, Vec<u8>>> {
    use io::Read;
    let mut all = BTreeMap::new();
    for e in tar::Archive::new(tar).entries()? {
        let mut e = e?;
        if !e.header().entry_type().is_file() {
            continue;
        }
        let (path, mut b) = (e.path()?.to_string_lossy().into_owned(), vec![]);
        e.read_to_end(&mut b)?;
        if path.strip_prefix("blobs/").is_some_and(|p| p.replace('/', ":") != digest(&b)) {
            return Err(odd(format!("{path} is damaged")));
        }
        all.insert(path, b);
    }
    Ok(all)
}
/// The list of the images for all processors, and its digest.
fn index(images: &[(&str, Vec<Blob>)]) -> io::Result<(String, Vec<u8>)> {
    let (mut list, mut cpus) = (vec![], BTreeSet::new());
    for (cpu, parts) in images {
        if !cpus.insert(cpu) {
            return Err(odd(format!("{cpu} is there twice")));
        }
        let (name, b) = parts.first().ok_or_else(|| odd("an image without a manifest"))?;
        list.push(json!({"mediaType": MANIFEST, "digest": name, "size": b.len(),
                         "platform": {"architecture": cpu, "os": "linux"}}));
    }
    let index = json!({"schemaVersion": 2, "mediaType": INDEX, "manifests": list}).to_string().into_bytes();
    Ok((digest(&index), index))
}
/// The two files that make a folder an OCI layout.
fn heads(name: &str, size: usize) -> [(&'static str, String); 2] {
    let entry = json!({"mediaType": INDEX, "digest": name, "size": size});
    [
        ("index.json", json!({"schemaVersion": 2, "mediaType": INDEX, "manifests": [entry]}).to_string()),
        ("oci-layout", json!({"imageLayoutVersion": "1.0.0"}).to_string()),
    ]
}

/// Writes a layout with the images of all processors and gives the digest of its index, which is the name of
/// the image. The layers of the base are named in it, but they are not there.
pub fn write(out: &Path, images: &[(&str, Vec<Blob>)]) -> io::Result<String> {
    let blobs = out.join("blobs/sha256");
    if out.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is there already", out.display()),
        ));
    }
    fs::create_dir_all(&blobs)?;
    let put = |name: &str, b: &[u8]| fs::write(blobs.join(name.trim_start_matches("sha256:")), b);
    let (name, index) = index(images)?;
    for (name, b) in images.iter().flat_map(|i| &i.1) {
        put(name, b)?;
    }
    put(&name, &index)?;
    for (file, text) in heads(&name, index.len()) {
        fs::write(out.join(file), text)?;
    }
    Ok(name)
}

/// The files of our layer: a program with its path in the image, and every file of the folder with the licences.
pub fn files(path: &str, program: &Path, licences: &Path) -> io::Result<Vec<File>> {
    let told = |p: &Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", p.display()));
    let read = |p: &PathBuf| fs::read(p).map_err(|e| told(p, e));
    let mut all = vec![File { path: path.into(), content: read(&program.to_owned())?, mode: 0o755 }];
    for e in fs::read_dir(licences).map_err(|e| told(licences, e))? {
        let p = e?.path();
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        all.push(File { path: format!("usr/share/doc/kermanich/{name}"), content: read(&p)?, mode: 0o644 });
    }
    if all.len() < 2 {
        return Err(odd(format!("{} holds no licence", licences.display())));
    }
    Ok(all)
}

/// A package of Debian, and what we take from it: its path there, and the one in our image.
pub struct Package {
    pub file: &'static str,
    pub sha256: &'static str,
    pub take: Take,
}
pub enum Take {
    Files(&'static [(&'static str, &'static str, u32)]),
    /// All of it as it is, where Debian puts it, and one file with all its certificates.
    Authorities,
}
/// Where Debian keeps the public authorities, in one file. Its package does not hold it: the script
/// `update-ca-certificates` makes it when the package is installed, and we make the same.
pub const AUTHORITIES: &str = "etc/ssl/certs/ca-certificates.crt";
/// libxml2 is in the base already. A new base or a new version changes this list, and `e2e/backup/run.sh` shows
/// whether pgBackRest still starts.
const AMD64: [Package; 3] = [
    Package {
        file: "pgbackrest_2.60.2-1.pgdg13+1_amd64.deb",
        sha256: "d970dfff4f7a2860c13e953b3c8f1fd9ae9d486328b980f8389d28f0d2714ef9",
        take: Take::Files(&[
            ("usr/bin/pgbackrest", "usr/bin/pgbackrest", 0o755),
            ("usr/share/doc/pgbackrest/copyright", "usr/share/doc/pgbackrest/copyright", 0o644),
        ]),
    },
    Package {
        file: "libssh2-1t64_1.11.1-1+deb13u2_amd64.deb",
        sha256: "dbb1024c192d4d292b7cfa902b96076cfe81b56a5eed4fb28da36e8bf543e49a",
        take: Take::Files(&[
            // Under the name that programs ask for. There it is a link.
            ("usr/lib/x86_64-linux-gnu/libssh2.so.1.0.1", "usr/lib/x86_64-linux-gnu/libssh2.so.1", 0o644),
            ("usr/share/doc/libssh2-1t64/copyright", "usr/share/doc/libssh2-1t64/copyright", 0o644),
        ]),
    },
    Package {
        file: "ca-certificates_20250419+deb13u1_all.deb",
        sha256: "c10585ac22c7f617a73d394eea29ba71d0356f350ae973b19043d1b017f80f54",
        take: Take::Authorities,
    },
];
pub fn packages(cpu: &str) -> io::Result<&'static [Package]> {
    match cpu {
        "amd64" => Ok(&AMD64),
        _ => Err(odd(format!("no packages are listed for {cpu} yet"))),
    }
}
/// The parts of a Debian package: an `ar` archive (deb(5)).
fn parts(deb: &[u8]) -> io::Result<BTreeMap<String, &[u8]>> {
    let short = || odd("this is no whole Debian package");
    let mut rest = deb.strip_prefix(b"!<arch>\n").ok_or_else(short)?;
    let mut all = BTreeMap::new();
    while !rest.is_empty() {
        let (head, more) = rest.split_at_checked(60).ok_or_else(short)?;
        let text = |b: &[u8]| std::str::from_utf8(b).map(|t| t.trim_end().to_owned()).map_err(|_| short());
        let size: usize = text(&head[48..58])?.parse().map_err(|_| short())?;
        if &head[58..] != b"`\n" || size > more.len() {
            return Err(short());
        }
        all.insert(text(&head[..16])?.trim_end_matches('/').to_owned(), &more[..size]);
        // The next one begins at an even place.
        rest = more.get(size + size % 2..).unwrap_or_default();
    }
    Ok(all)
}
/// The files that we take from these packages. One that is missing, or has other bytes than we know, is refused.
pub fn unpack(
    list: &[Package],
    folder: &Path,
    open: &dyn Fn(&[u8]) -> io::Result<Vec<u8>>,
) -> io::Result<Vec<File>> {
    let mut all = vec![];
    for p in list {
        let deb = fs::read(folder.join(p.file))
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", folder.join(p.file).display())))?;
        if digest(&deb) != format!("sha256:{}", p.sha256) {
            return Err(odd(format!("{} is not the package that we know", p.file)));
        }
        let parts = parts(&deb)?;
        let data = parts.get("data.tar.xz").ok_or_else(|| odd(format!("{} holds no data.tar.xz", p.file)))?;
        let mut there = BTreeMap::new();
        for e in tar::Archive::new(&open(data)?[..]).entries()? {
            let mut e = e?;
            let path = e.path()?.to_string_lossy().trim_start_matches("./").to_owned();
            let (kind, mode) = (e.header().entry_type(), e.header().mode()?);
            let wanted = match p.take {
                Take::Files(l) => l.iter().any(|t| t.0 == path),
                Take::Authorities if kind.is_file() || kind.is_dir() => true,
                Take::Authorities => return Err(odd(format!("{}: {path} is no plain file", p.file))),
            };
            if kind.is_file() && wanted {
                let mut content = vec![];
                io::Read::read_to_end(&mut e, &mut content)?;
                there.insert(path, (content, mode & 0o755));
            }
        }
        match p.take {
            Take::Files(l) => {
                for (from, to, mode) in l {
                    let (content, _) =
                        there.remove(*from).ok_or_else(|| odd(format!("{} holds no {from}", p.file)))?;
                    all.push(File { path: (*to).into(), content, mode: *mode });
                }
            }
            Take::Authorities => {
                let one =
                    authorities(&there).ok_or_else(|| odd(format!("{} holds no certificate", p.file)))?;
                all.push(File { path: AUTHORITIES.into(), content: one, mode: 0o644 });
                all.extend(there.into_iter().map(|(path, (content, mode))| File { path, content, mode }));
            }
        }
    }
    Ok(all)
}
/// All certificates one after the other, in the order of their names, as `update-ca-certificates` does it.
fn authorities(files: &BTreeMap<String, (Vec<u8>, u32)>) -> Option<Vec<u8>> {
    let mut out = vec![];
    let is = |p: &str| p.starts_with("usr/share/ca-certificates/") && p.ends_with(".crt");
    for (content, _) in files.iter().filter(|(p, _)| is(p)).map(|(_, f)| f) {
        out.extend(content);
        if !content.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    (!out.is_empty()).then_some(out)
}
/// With the program `xz` of the machine that builds. The packages were checked before, and what comes out of them
/// is always the same.
pub fn xz(packed: &[u8]) -> io::Result<Vec<u8>> {
    use std::process::{Command, Stdio};
    let mut c = Command::new("xz").arg("-dc").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let c = c.as_mut().map_err(|e| io::Error::new(e.kind(), format!("xz: {e}")))?;
    let (mut to, mut from) = (c.stdin.take().expect("piped"), c.stdout.take().expect("piped"));
    let mut out = vec![];
    std::thread::scope(|s| {
        // The end of this one closes the input.
        s.spawn(move || io::Write::write_all(&mut to, packed));
        io::Read::read_to_end(&mut from, &mut out)
    })?;
    if c.wait()?.success() { Ok(out) } else { Err(odd("xz did not understand a package")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A package as `dpkg-deb` writes it, but not compressed.
    fn deb(files: &[(&str, &str)]) -> Vec<u8> {
        let mut t = tar::Builder::new(vec![]);
        for (path, content) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(content.len() as u64);
            h.set_mode(0o600);
            t.append_data(&mut h, path, content.as_bytes()).unwrap();
        }
        let tar = t.into_inner().unwrap();
        let mut out = b"!<arch>\n".to_vec();
        for (name, b) in [("debian-binary", &b"2.0\n!"[..]), ("control.tar.xz", b"x"), ("data.tar.xz", &tar)]
        {
            out.extend(format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 0, 100644, b.len()).bytes());
            out.extend(b);
            out.extend(vec![b'\n'; b.len() % 2]);
        }
        out
    }
    #[test]
    fn only_packages_that_we_know() {
        let d = std::env::temp_dir().join(format!("kerm-debs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir(&d).unwrap();
        let good = deb(&[("usr/bin/a", "program"), ("usr/bin/other", "no"), ("etc/a.conf", "no")]);
        let sum: &'static str = Box::leak(digest(&good)["sha256:".len()..].to_owned().into_boxed_str());
        let list = |take| [Package { file: "a.deb", sha256: sum, take: Take::Files(take) }];
        let plain = |b: &[u8]| Ok(b.to_vec());
        let get = |take| unpack(&list(take), &d, &plain).map_err(|e| e.to_string());
        let one: &'static [(&str, &str, u32)] = &[("usr/bin/a", "usr/bin/b", 0o755)];
        assert!(get(one).err().unwrap().contains("a.deb"), "it is missing");
        fs::write(d.join("a.deb"), &good).unwrap();
        let files = get(one).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            (&*files[0].path, &*files[0].content, files[0].mode),
            ("usr/bin/b", &b"program"[..], 0o755)
        );
        assert!(get(&[("usr/bin/c", "c", 0o755)]).err().unwrap().contains("holds no usr/bin/c"));
        let mut bad = good.clone();
        bad[200] ^= 1;
        fs::write(d.join("a.deb"), bad).unwrap();
        assert!(get(one).err().unwrap().contains("not the package that we know"));
        for n in [0, 7, 30, 100, good.len() - 600] {
            assert!(parts(&good[..n]).is_err() || n == 8, "cut after {n}");
        }
        assert!(packages("arm64").is_err() && packages("amd64").is_ok());
        // The one with the authorities: all of it, and one file more.
        let whole = |files: &[(&str, &str)]| {
            let b = deb(files);
            let sum: &'static str = Box::leak(digest(&b)["sha256:".len()..].to_owned().into_boxed_str());
            fs::write(d.join("a.deb"), b).unwrap();
            unpack(&[Package { file: "a.deb", sha256: sum, take: Take::Authorities }], &d, &plain)
        };
        let (b, a) = ("usr/share/ca-certificates/mozilla/B.crt", "usr/share/ca-certificates/mozilla/A.crt");
        let all = whole(&[(b, "two"), (a, "one\n"), ("usr/share/doc/x/copyright", "MPL-2.0")]).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!((&*all[0].path, &*all[0].content), (AUTHORITIES, &b"one\ntwo\n"[..]));
        assert!(all.iter().any(|f| f.path == b && f.content == b"two"), "each one stays as it is");
        assert!(whole(&[("usr/share/doc/x/copyright", "MPL-2.0")]).is_err(), "never an empty list");
        fs::remove_dir_all(d).unwrap();
    }
    fn base(cpu: &str) -> Base {
        let config = json!({
            "architecture": cpu, "os": "linux", "created": "2026-11-13T00:00:00Z",
            "config": {"Env": ["PG_MAJOR=18"], "Cmd": ["postgres"], "Entrypoint": ["docker-entrypoint.sh"],
                       "Volumes": {"/var/lib/postgresql": {}}},
            "rootfs": {"type": "layers", "diff_ids": ["sha256:aa"]}, "history": [{"created_by": "base"}],
        });
        let config = config.to_string().into_bytes();
        let manifest = json!({
            "schemaVersion": 2, "mediaType": MANIFEST,
            "config": {"mediaType": CONFIG, "digest": digest(&config), "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": "sha256:bb", "size": 9}],
        });
        Base { manifest: manifest.to_string().into_bytes(), config, name: "example.com/postgres:18".into() }
    }
    fn some() -> Vec<File> {
        let f = |path: &str, mode| File { path: path.into(), content: path.as_bytes().to_vec(), mode };
        vec![f("usr/share/doc/kermanich/LICENSE", 0o644), f(AGENT, 0o755)]
    }
    #[test]
    fn the_same_files_give_the_same_bytes() {
        let one = build(&base("amd64"), &some(), "amd64", "0.4.0").unwrap();
        let mut other = some();
        other.reverse();
        assert_eq!(one, build(&base("amd64"), &other, "amd64", "0.4.0").unwrap());
        assert_ne!(one, build(&base("amd64"), &other, "amd64", "0.4.1").unwrap());
    }
    #[test]
    fn a_base_of_another_major_version_is_refused() {
        let mut b = base("amd64");
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        let was = digest(&b.config);
        b.config = text(&b.config).replace("PG_MAJOR=18", "PG_MAJOR=19").into_bytes();
        b.manifest = text(&b.manifest).replace(&was, &digest(&b.config)).into_bytes();
        let e = build(&b, &some(), "amd64", "0.4.0").unwrap_err().to_string();
        assert!(e.contains("not PostgreSQL 18"), "{e}");
    }
    #[test]
    fn the_base_stays_and_ours_comes_last() {
        let b = base("arm64");
        let all = build(&b, &some(), "arm64", "0.4.0").unwrap();
        let m: J = serde_json::from_slice(&all[0].1).unwrap();
        let c: J = serde_json::from_slice(&all[1].1).unwrap();
        assert_eq!(m["layers"][0]["digest"], "sha256:bb");
        assert_eq!(m["layers"][1]["digest"], all[2].0.as_str());
        assert_eq!(c["rootfs"]["diff_ids"], json!(["sha256:aa", all[2].0]));
        assert_eq!(c["config"]["Env"], json!(["PG_MAJOR=18"]));
        assert!(c["config"].get("Cmd").is_none() && c["config"].get("Volumes").is_none());
        for (name, b) in &all {
            assert_eq!(*name, digest(b));
        }
        let mut tar = tar::Archive::new(&all[2].1[..]);
        let names: Vec<String> =
            tar.entries().unwrap().map(|e| e.unwrap().path().unwrap().display().to_string()).collect();
        assert_eq!(names[0], "usr/", "folders come before what is in them: {names:?}");
        assert!(names.contains(&AGENT.to_owned()));
    }
    #[test]
    fn a_program_alone_is_an_image_for_both_processors() {
        let f = |path: &str, mode| File { path: path.into(), content: path.as_bytes().to_vec(), mode };
        let some = || vec![f("usr/share/doc/kermanich/LICENSE", 0o644), f("usr/local/bin/hello", 0o755)];
        let one = |cpu: &str| alone("usr/local/bin/hello", &some(), cpu, "0.4.0").unwrap();
        let both = [("amd64", one("amd64")), ("arm64", one("arm64"))];
        let (name, tar) = pack(&both, "arm64").unwrap();
        assert_eq!(pack(&both, "arm64").unwrap(), (name.clone(), tar.clone()), "the same bytes again");
        let (other, _) = pack(&both, "amd64").unwrap();
        assert_eq!(name, other, "one name for both");
        let mut there = BTreeMap::new();
        for e in tar::Archive::new(&tar[..]).entries().unwrap() {
            let (mut e, mut b) = (e.unwrap(), vec![]);
            io::Read::read_to_end(&mut e, &mut b).unwrap();
            there.insert(e.path().unwrap().display().to_string(), b);
        }
        let blob = |n: &str| there.get(&format!("blobs/{}", n.replace(':', "/")));
        let index: J = serde_json::from_slice(blob(&name).unwrap()).unwrap();
        let of = |i: usize| index["manifests"][i]["digest"].as_str().unwrap();
        assert!(blob(of(0)).is_none() && blob(of(1)).is_some(), "only its own processor");
        for (n, b) in &both[1].1 {
            assert_eq!(blob(n), Some(b));
        }
        let c: J = serde_json::from_slice(&both[1].1[1].1).unwrap();
        assert_eq!((&c["config"]["User"], &c["architecture"]), (&json!("10001:10001"), &json!("arm64")));
        assert!(alone("usr/local/bin/other", &some(), "arm64", "0.4.0").is_err());
        assert!(pack(&both, "s390x").is_err());
    }
    #[test]
    fn a_release_holds_both_images() {
        let f = |path: &str, mode| File { path: path.into(), content: path.as_bytes().to_vec(), mode };
        let hello = [f("usr/share/doc/kermanich/LICENSE", 0o644), f("usr/local/bin/hello", 0o755)];
        let hello = [("amd64", alone("usr/local/bin/hello", &hello, "amd64", "0.4.0").unwrap())];
        let (first, file) = pack(&hello, "amd64").unwrap();
        let ours = [("amd64", build(&base("amd64"), &some(), "amd64", "0.4.0").unwrap())];
        let (second, both) = add(&file, &ours, "amd64").unwrap();
        let all = opened(&both).unwrap();
        for (name, b) in hello.iter().chain(&ours).flat_map(|i| &i.1) {
            assert_eq!(all.get(&format!("blobs/{}", name.replace(':', "/"))), Some(b));
        }
        let index: J = serde_json::from_slice(&all["index.json"]).unwrap();
        let names: Vec<_> =
            index["manifests"].as_array().unwrap().iter().map(|m| m["digest"].as_str()).collect();
        assert_eq!(names, [Some(&*first), Some(&*second)]);
        assert_eq!(
            add(&both, &ours, "amd64").unwrap(),
            (second, both.clone()),
            "a second time changes nothing"
        );
        let mut bad = both.clone();
        let at = bad.windows(3).position(|w| w == b"usr").unwrap();
        bad[at] ^= 1;
        assert!(add(&bad, &ours, "amd64").is_err() && add(b"", &ours, "amd64").is_err());
        assert!(known(&base("amd64"), "amd64").unwrap_err().to_string().contains(BASE_MANIFEST_X86_64));
        assert!(known(&base("arm64"), "arm64").is_err());
        let large = [("amd64", vec![("sha256:00".into(), vec![0; LARGEST + 1])])];
        assert!(add(&file, &large, "amd64").unwrap_err().to_string().contains("at most"));
    }
    #[test]
    fn halves_of_two_images_are_refused() {
        let mut b = base("amd64");
        assert!(build(&b, &some(), "arm64", "0.4.0").is_err());
        b.config = base("arm64").config;
        assert!(build(&b, &some(), "arm64", "0.4.0").is_err());
        let mut twice = some();
        twice.extend(some());
        assert!(layer(&twice).is_err());
        let out = File { path: "../etc/passwd".into(), content: vec![], mode: 0o644 };
        assert!(layer(&[out]).is_err());
    }
}
