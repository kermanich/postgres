//! The image of a copy: the published image of PostgreSQL, byte for byte, and one layer of ours on top.
//!
//! No network, no clock, no container builder. The same files give the same bytes, so everybody can build it
//! again and compare. Written after the OCI image specification 1.1 (image-layout.md, manifest.md, config.md).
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

#[cfg(test)]
mod tests {
    use super::*;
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
