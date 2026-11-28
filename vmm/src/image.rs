//! Root images from container images: `seedvm image import SOURCE IMAGE`.
//!
//! SOURCE is an OCI image layout directory, an OCI archive or a docker
//! archive (what `skopeo copy`, `podman save` and `docker save` write), or a
//! plain tar of a root filesystem (what rootfs/build.sh makes). The layers
//! (gzip-compressed or plain tars) are checked against the digests the image
//! gives, then applied in order into one tree, whiteouts and opaque
//! directories included. The tree is written as one tar sorted by path, and
//! mke2fs builds the ext4 image from it: it keeps every file's owner, mode,
//! type and extended attributes without root. The UUID and hash seed come
//! from the image's identity (a digest of its layers' digests and the
//! configuration kept) and every timestamp mke2fs sets is fixed, so the same
//! image gives the same root image byte for byte, in whichever format. The image is
//! then indexed (block.rs), and the container's configuration (entrypoint,
//! command, environment, working directory, user) is kept next to it in
//! IMAGE.config, which `seedvm run --image` reads.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tar::{EntryType, Header};

use crate::{block, cmos, run};

/// An image's size unless --size says otherwise: room for the guest to write.
const DEFAULT_SIZE_MIB: u64 = 2048;

/// Where an image's configuration lives: next to it, with ".config" appended.
pub fn config_path(image: &Path) -> PathBuf {
    let mut path = image.as_os_str().to_owned();
    path.push(".config");
    PathBuf::from(path)
}

/// What the container image says to run, and as whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    /// `KEY=VALUE`: the image's, with PATH and HOME added when it has none.
    pub env: Vec<String>,
    pub workdir: Option<String>,
    /// Numeric, resolved against the image's /etc/passwd and /etc/group at
    /// import; none means root.
    pub user: Option<(u32, u32)>,
}

impl Config {
    pub fn load(image: &Path) -> Result<Config> {
        let path = config_path(image);
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading {} (an image made by seedvm image import has one)", path.display()))?;
        let v: Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let strings = |key: &str| -> Result<Vec<String>> {
            match &v[key] {
                Value::Array(items) => items
                    .iter()
                    .map(|s| {
                        s.as_str()
                            .map(str::to_string)
                            .with_context(|| format!("{}: {key} holds a non-string", path.display()))
                    })
                    .collect(),
                _ => bail!("{}: {key} is not a list", path.display()),
            }
        };
        let user = match &v["user"] {
            Value::Null => None,
            u => Some((
                u["uid"].as_u64().and_then(|n| u32::try_from(n).ok()).context("bad user uid")?,
                u["gid"].as_u64().and_then(|n| u32::try_from(n).ok()).context("bad user gid")?,
            )),
        };
        Ok(Config {
            entrypoint: strings("entrypoint")?,
            cmd: strings("cmd")?,
            env: strings("env")?,
            workdir: v["workdir"].as_str().map(str::to_string),
            user,
        })
    }

    fn to_value(&self) -> Value {
        json!({
            "entrypoint": self.entrypoint,
            "cmd": self.cmd,
            "env": self.env,
            "workdir": self.workdir,
            "user": self.user.map(|(uid, gid)| json!({"uid": uid, "gid": gid})),
        })
    }

    /// Writes IMAGE.config: this configuration and the image's `id`.
    fn save(&self, image: &Path, id: &str) -> Result<()> {
        let mut doc = self.to_value();
        doc["id"] = json!(id);
        let path = config_path(image);
        fs::write(&path, serde_json::to_string_pretty(&doc)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }

    /// From an OCI or docker image configuration (its "config" object), or
    /// null for a plain root filesystem.
    fn from_image(config: &Value, tree: &Tree) -> Result<Config> {
        let c = &config["config"];
        let strings = |key: &str| -> Result<Vec<String>> {
            match &c[key] {
                Value::Null => Ok(Vec::new()),
                Value::Array(items) => items
                    .iter()
                    .map(|s| {
                        s.as_str().map(str::to_string).with_context(|| format!("the image's {key} holds a non-string"))
                    })
                    .collect(),
                _ => bail!("the image's {key} is not a list"),
            }
        };
        let workdir = c["WorkingDir"].as_str().filter(|w| !w.is_empty()).map(str::to_string);
        let user = match c["User"].as_str().unwrap_or("") {
            "" => None,
            spec => Some(tree.resolve_user(spec)?),
        };
        // As docker does: a PATH when the image sets none, and HOME, the
        // user's home directory.
        let mut env = strings("Env")?;
        if !env.iter().any(|e| e.starts_with("PATH=")) {
            env.insert(0, format!("PATH={}", run::DEFAULT_PATH));
        }
        if !env.iter().any(|e| e.starts_with("HOME=")) {
            env.push(format!("HOME={}", tree.home(user.map_or(0, |(uid, _)| uid))));
        }
        Ok(Config { entrypoint: strings("Entrypoint")?, cmd: strings("Cmd")?, env, workdir, user })
    }
}

/// Removes the scratch directory when the import ends, however it ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).with_context(|| format!("reading {}", path.display()))?;
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))
}

/// A path inside an image, without a leading "/" or "./"; None for the root.
/// ".." is refused.
fn normalize(raw: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut parts = Vec::new();
    for part in raw.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => bail!("the path {:?} climbs out of the image", String::from_utf8_lossy(raw)),
            p => parts.push(p),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join(&b'/')))
}

/// Where a file's contents are: in which layer tar, at what offset, how long.
#[derive(Clone, Copy, Debug)]
struct Data {
    layer: usize,
    offset: u64,
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Char,
    Block,
    Fifo,
}

#[derive(Clone, Debug)]
struct Node {
    layer: usize,
    kind: Kind,
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: u64,
    data: Option<Data>,
    /// A symlink's target as written, or a hardlink's target path.
    link: Option<Vec<u8>>,
    device: (u32, u32),
    xattrs: Vec<(String, Vec<u8>)>,
}

/// The image's files, by path, as the layers so far leave them.
struct Tree {
    nodes: BTreeMap<Vec<u8>, Node>,
    layers: Vec<File>,
}

impl Tree {
    /// Removes `path`'s descendants that came from layers below `layer`.
    fn remove_below(&mut self, path: &[u8], layer: usize) {
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        let doomed: Vec<Vec<u8>> = self
            .nodes
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .filter(|(_, n)| n.layer < layer)
            .map(|(k, _)| k.clone())
            .collect();
        for k in doomed {
            self.nodes.remove(&k);
        }
    }

    /// Applies one layer: its whiteouts first, then its files.
    fn apply(&mut self, layer: usize) -> Result<()> {
        let file = self.layers[layer].try_clone()?;
        let mut archive = tar::Archive::new(file);
        let mut nodes = Vec::new();
        for entry in archive.entries().context("reading a layer")? {
            let mut entry = entry.context("reading a layer")?;
            let Some(path) = normalize(&entry.path_bytes())? else { continue };
            let (name, parent) = match path.iter().rposition(|b| *b == b'/') {
                Some(i) => (&path[i + 1..], &path[..i]),
                None => (&path[..], &b""[..]),
            };
            if name == b".wh..wh..opq" {
                // Opaque: the directory hides everything lower layers put in it.
                self.remove_below(parent, layer);
                continue;
            }
            if let Some(hidden) = name.strip_prefix(b".wh.") {
                let hidden = if parent.is_empty() { hidden.to_vec() } else { [parent, b"/", hidden].concat() };
                if self.nodes.get(&hidden).is_some_and(|n| n.layer < layer) {
                    self.nodes.remove(&hidden);
                }
                self.remove_below(&hidden, layer);
                continue;
            }
            let header = entry.header();
            if header.entry_type() == EntryType::XGlobalHeader {
                continue;
            }
            let kind = match header.entry_type() {
                EntryType::Regular | EntryType::Continuous => Kind::File,
                EntryType::Directory => Kind::Dir,
                EntryType::Symlink => Kind::Symlink,
                EntryType::Link => Kind::Hardlink,
                EntryType::Char => Kind::Char,
                EntryType::Block => Kind::Block,
                EntryType::Fifo => Kind::Fifo,
                other => bail!("{}: tar entry type {other:?} is not supported", String::from_utf8_lossy(&path)),
            };
            let (mut uid, mut gid, mut mtime) = (header.uid()?, header.gid()?, header.mtime()?);
            let mode = header.mode()?;
            let device = match kind {
                Kind::Char | Kind::Block => (header.device_major()?.unwrap_or(0), header.device_minor()?.unwrap_or(0)),
                _ => (0, 0),
            };
            let link = match kind {
                Kind::Symlink => entry.link_name_bytes().map(|l| l.to_vec()),
                Kind::Hardlink => {
                    let target = entry.link_name_bytes().context("a hardlink without a target")?;
                    Some(normalize(&target)?.context("a hardlink to the root")?)
                }
                _ => None,
            };
            let mut xattrs = Vec::new();
            if let Some(pax) = entry.pax_extensions()? {
                for ext in pax {
                    let ext = ext?;
                    let (key, value) = (ext.key().context("a PAX key that is not UTF-8")?, ext.value_bytes());
                    let number = || -> Result<u64> {
                        let text = std::str::from_utf8(value)?;
                        Ok(text.split('.').next().unwrap_or("").parse()?)
                    };
                    match key {
                        "uid" => uid = number()?,
                        "gid" => gid = number()?,
                        "mtime" => mtime = number()?,
                        k if k.starts_with("SCHILY.xattr.") => xattrs.push((k.to_string(), value.to_vec())),
                        _ => {}
                    }
                }
            }
            let data =
                (kind == Kind::File).then(|| Data { layer, offset: entry.raw_file_position(), size: entry.size() });
            nodes.push((path, Node { layer, kind, mode, uid, gid, mtime, data, link, device, xattrs }));
        }
        for (path, node) in nodes {
            if node.kind != Kind::Dir {
                // A file over a directory hides the directory's contents.
                self.remove_below(&path, layer);
            }
            self.nodes.insert(path, node);
        }
        Ok(())
    }

    fn contents(&self, path: &[u8]) -> Result<Vec<u8>> {
        let node =
            self.nodes.get(path).with_context(|| format!("the image has no /{}", String::from_utf8_lossy(path)))?;
        let data = node.data.with_context(|| format!("/{} is not a regular file", String::from_utf8_lossy(path)))?;
        let mut buf = vec![0u8; data.size as usize];
        self.layers[data.layer].read_exact_at(&mut buf, data.offset)?;
        Ok(buf)
    }

    /// The lines of a colon-separated table such as /etc/passwd, split into
    /// fields; none when the image has no such file.
    fn table(&self, path: &str) -> Vec<Vec<String>> {
        match self.contents(path.as_bytes()) {
            Ok(text) => {
                String::from_utf8_lossy(&text).lines().map(|l| l.split(':').map(str::to_string).collect()).collect()
            }
            Err(_) => Vec::new(),
        }
    }

    /// The home directory /etc/passwd gives `uid`, or / without one.
    fn home(&self, uid: u32) -> String {
        let uid = uid.to_string();
        let entry = self.table("etc/passwd").into_iter().find(|f| f.len() > 5 && f[2] == uid);
        entry.map_or_else(|| "/".to_string(), |f| f[5].clone())
    }

    /// A container user ("name", "uid", with ":group" or ":gid") as numbers,
    /// through the image's /etc/passwd and /etc/group.
    fn resolve_user(&self, spec: &str) -> Result<(u32, u32)> {
        let (passwd, group) = (self.table("etc/passwd"), self.table("etc/group"));
        let (user, group_spec) = spec.split_once(':').map_or((spec, None), |(u, g)| (u, Some(g)));
        let entry = passwd.iter().find(|f| f.len() > 3 && (f[0] == user || f[2] == user));
        let uid: u32 = match (user.parse(), entry) {
            (Ok(uid), _) => uid,
            (Err(_), Some(f)) => f[2].parse().context("a bad uid in /etc/passwd")?,
            (Err(_), None) => bail!("the image's user {user:?} is not in its /etc/passwd"),
        };
        let gid: u32 = match group_spec {
            Some(g) => match (g.parse(), group.iter().find(|f| f.len() > 2 && f[0] == g)) {
                (Ok(gid), _) => gid,
                (Err(_), Some(f)) => f[2].parse().context("a bad gid in /etc/group")?,
                (Err(_), None) => bail!("the image's group {g:?} is not in its /etc/group"),
            },
            None => entry.map_or(Ok(0), |f| f[3].parse()).context("a bad gid in /etc/passwd")?,
        };
        Ok((uid, gid))
    }

    /// Writes the tree as one tar, sorted by path, hardlinks last (after
    /// their targets).
    fn write_tar(&self, path: &Path) -> Result<u64> {
        let mut builder = tar::Builder::new(BufWriter::new(File::create(path)?));
        let mut content = 0u64;
        let (links, others): (Vec<_>, Vec<_>) = self.nodes.iter().partition(|(_, n)| n.kind == Kind::Hardlink);
        for (name, node) in others.into_iter().chain(links) {
            if !node.xattrs.is_empty() {
                builder.append_pax_extensions(node.xattrs.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
            }
            let mut header = Header::new_gnu();
            header.set_mode(node.mode);
            header.set_uid(node.uid);
            header.set_gid(node.gid);
            header.set_mtime(node.mtime);
            header.set_size(0);
            let name = Path::new(OsStr::from_bytes(name));
            match node.kind {
                Kind::File => {
                    let data = node.data.expect("a file has data");
                    header.set_entry_type(EntryType::Regular);
                    header.set_size(data.size);
                    content += data.size.div_ceil(4096) * 4096;
                    let reader = At { file: &self.layers[data.layer], pos: data.offset, end: data.offset + data.size };
                    builder.append_data(&mut header, name, reader)?;
                }
                Kind::Symlink | Kind::Hardlink => {
                    let target = node.link.as_deref().expect("a link has a target");
                    if node.kind == Kind::Hardlink && !self.nodes.contains_key(target) {
                        bail!("/{} links to /{}, which no layer left", name.display(), String::from_utf8_lossy(target));
                    }
                    header.set_entry_type(if node.kind == Kind::Symlink {
                        EntryType::Symlink
                    } else {
                        EntryType::Link
                    });
                    builder.append_link(&mut header, name, Path::new(OsStr::from_bytes(target)))?;
                }
                Kind::Dir | Kind::Char | Kind::Block | Kind::Fifo => {
                    header.set_entry_type(match node.kind {
                        Kind::Dir => EntryType::Directory,
                        Kind::Char => EntryType::Char,
                        Kind::Block => EntryType::Block,
                        _ => EntryType::Fifo,
                    });
                    header.set_device_major(node.device.0)?;
                    header.set_device_minor(node.device.1)?;
                    builder.append_data(&mut header, name, io::empty())?;
                }
            }
            content += 4096;
        }
        builder.into_inner()?.flush()?;
        Ok(content)
    }
}

/// Reads a stretch of a file by offset.
struct At<'a> {
    file: &'a File,
    pos: u64,
    end: u64,
}

impl Read for At<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min((self.end - self.pos) as usize);
        let n = self.file.read_at(&mut buf[..n], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// The source's layers (as plain tars in the scratch directory, or the
/// source itself), their digests (`sha256:HEX` of each plain tar), and its
/// configuration.
struct Source {
    layers: Vec<PathBuf>,
    diff_ids: Vec<String>,
    /// Null for a plain root filesystem.
    config: Value,
}

/// Extracts the regular files of the archive `path` into `dir`.
fn extract(path: &Path, dir: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(File::open(path).with_context(|| format!("opening {}", path.display()))?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type() != EntryType::Regular {
            continue;
        }
        let Some(name) = normalize(&entry.path_bytes())? else { continue };
        let target = dir.join(OsStr::from_bytes(&name));
        fs::create_dir_all(target.parent().unwrap())?;
        io::copy(&mut entry, &mut File::create(&target)?)?;
    }
    Ok(())
}

/// Writes the layer `blob` (gzip-compressed or plain) to `out` as a plain
/// tar, checking it against `diff_id`, the digest of its plain form.
fn unpack_layer(blob: &Path, diff_id: &str, out: &Path) -> Result<()> {
    let mut file = File::open(blob).with_context(|| format!("opening {}", blob.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    let file = File::open(blob)?;
    let mut reader: Box<dyn Read> = match &magic[..n] {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::MultiGzDecoder::new(file)),
        [0x28, 0xb5, 0x2f, 0xfd] => bail!("{} is zstd-compressed, which seedvm does not read yet", blob.display()),
        _ => Box::new(file),
    };
    let mut hasher = Sha256::new();
    let mut writer = BufWriter::new(File::create(out)?);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = reader.read(&mut buf).with_context(|| format!("decompressing {}", blob.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
    }
    writer.flush()?;
    let digest = format!("sha256:{:x}", hasher.finalize());
    if digest != diff_id {
        bail!("{} unpacks to {digest}, but the image says {diff_id}", blob.display());
    }
    Ok(())
}

/// An OCI layout's blob, checked against its digest.
fn blob(dir: &Path, digest: &str) -> Result<PathBuf> {
    let hex = digest.strip_prefix("sha256:").with_context(|| format!("digest {digest} is not sha256"))?;
    let path = dir.join("blobs/sha256").join(hex);
    if sha256_file(&path)? != digest {
        bail!("{} does not match its digest", path.display());
    }
    Ok(path)
}

/// The linux/amd64 image manifest an OCI index (or manifest list) leads to.
fn pick_manifest(dir: &Path, index: &Value) -> Result<Value> {
    let manifests = index["manifests"].as_array().context("an OCI index without manifests")?;
    let fits = |m: &&Value| {
        let p = &m["platform"];
        p.is_null() || (p["os"] == "linux" && p["architecture"] == "amd64")
    };
    let chosen = manifests.iter().find(fits).context("the image has no linux/amd64 manifest")?;
    let digest = chosen["digest"].as_str().context("a manifest without a digest")?;
    let manifest = read_json(&blob(dir, digest)?)?;
    if manifest["manifests"].is_array() { pick_manifest(dir, &manifest) } else { Ok(manifest) }
}

fn diff_ids(config: &Value, layers: usize) -> Result<Vec<String>> {
    let ids: Vec<String> = config["rootfs"]["diff_ids"]
        .as_array()
        .context("the image configuration has no rootfs.diff_ids")?
        .iter()
        .map(|d| d.as_str().map(str::to_string).context("a diff_id that is not a string"))
        .collect::<Result<_>>()?;
    if ids.len() != layers {
        bail!("the image has {layers} layers and {} diff_ids", ids.len());
    }
    Ok(ids)
}

fn read_source(source: &Path, scratch: &Path) -> Result<Source> {
    let dir = if source.is_dir() {
        source.to_path_buf()
    } else {
        let mut names = tar::Archive::new(File::open(source).with_context(|| format!("opening {}", source.display()))?);
        let is_image = names.entries()?.any(|e| {
            e.ok()
                .and_then(|e| normalize(&e.path_bytes()).ok().flatten())
                .is_some_and(|n| n == b"oci-layout" || n == b"manifest.json")
        });
        if !is_image {
            // A plain root filesystem: one layer, no configuration.
            return Ok(Source {
                layers: vec![source.to_path_buf()],
                diff_ids: vec![sha256_file(source)?],
                config: Value::Null,
            });
        }
        let dir = scratch.join("archive");
        extract(source, &dir)?;
        dir
    };
    let (config_path, blobs) = if dir.join("oci-layout").exists() {
        let manifest = pick_manifest(&dir, &read_json(&dir.join("index.json"))?)?;
        let config = blob(&dir, manifest["config"]["digest"].as_str().context("a manifest without a config")?)?;
        let layers = manifest["layers"].as_array().context("a manifest without layers")?;
        let blobs = layers
            .iter()
            .map(|l| blob(&dir, l["digest"].as_str().context("a layer without a digest")?))
            .collect::<Result<Vec<_>>>()?;
        (config, blobs)
    } else if dir.join("manifest.json").exists() {
        let manifest = read_json(&dir.join("manifest.json"))?;
        let image = &manifest[0];
        let config = dir.join(image["Config"].as_str().context("a docker manifest without Config")?);
        let layers = image["Layers"].as_array().context("a docker manifest without Layers")?;
        let blobs = layers
            .iter()
            .map(|l| Ok(dir.join(l.as_str().context("a layer that is not a path")?)))
            .collect::<Result<Vec<_>>>()?;
        (config, blobs)
    } else {
        bail!("{} is neither an OCI layout (oci-layout) nor a docker archive (manifest.json)", source.display());
    };
    let config = read_json(&config_path)?;
    let ids = diff_ids(&config, blobs.len())?;
    let mut layers = Vec::new();
    for (i, (blob, id)) in blobs.iter().zip(&ids).enumerate() {
        let out = scratch.join(format!("layer{i}.tar"));
        unpack_layer(blob, id, &out)?;
        layers.push(out);
    }
    Ok(Source { layers, diff_ids: ids, config })
}

/// What identifies an image, `sha256:HEX`: a digest of its layers' digests and
/// the configuration kept, which make it. Not the source's configuration
/// digest, which changes with the format: skopeo rewrites the configuration
/// when it converts a docker image to OCI, and keeps the layers.
fn identity(diff_ids: &[String], config: &Config) -> Result<String> {
    let doc = serde_json::to_vec(&json!({"layers": diff_ids, "config": config.to_value()}))?;
    Ok(format!("sha256:{:x}", Sha256::digest(doc)))
}

/// A UUID made from an image's identity.
fn uuid(identity: &str) -> String {
    let h = format!("{:x}", Sha256::digest(identity.as_bytes()));
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `seedvm image import`: makes IMAGE (an ext4 image), IMAGE.index and
/// IMAGE.config from SOURCE.
pub fn import(source: &Path, image: &Path, size_mib: Option<u64>) -> Result<()> {
    let scratch = Scratch(PathBuf::from(format!("{}.import", image.display())));
    let _ = fs::remove_dir_all(&scratch.0);
    fs::create_dir_all(&scratch.0).with_context(|| format!("creating {}", scratch.0.display()))?;
    let src = read_source(source, &scratch.0)?;
    let layers = src.layers.iter().map(File::open).collect::<io::Result<Vec<_>>>()?;
    let mut tree = Tree { nodes: BTreeMap::new(), layers };
    for layer in 0..tree.layers.len() {
        tree.apply(layer).with_context(|| format!("applying layer {} of {}", layer + 1, src.layers.len()))?;
    }
    let config = Config::from_image(&src.config, &tree)?;
    let tar = scratch.0.join("root.tar");
    let content = tree.write_tar(&tar)?;
    let size = size_mib.unwrap_or(DEFAULT_SIZE_MIB.max((2 * content).div_ceil(64 << 20) * 64));
    let part = scratch.0.join("image.part");
    let identity = identity(&src.diff_ids, &config)?;
    let id = uuid(&identity);
    let epoch = cmos::EPOCH.to_string();
    let status = Process::new("mke2fs")
        .args(["-q", "-F", "-t", "ext4", "-L", "seedvm-root", "-U", &id, "-E"])
        .arg(format!("hash_seed={id},root_owner=0:0"))
        .arg("-d")
        .arg(&tar)
        .arg(&part)
        .arg(format!("{size}M"))
        .env("SOURCE_DATE_EPOCH", &epoch)
        .env("E2FSPROGS_FAKE_TIME", &epoch)
        .status()
        .context("running mke2fs (e2fsprogs 1.47.1 or later, which reads tar files)")?;
    if !status.success() {
        bail!("mke2fs failed ({status})");
    }
    fs::rename(&part, image).with_context(|| format!("moving the image to {}", image.display()))?;
    block::write_index(image)?;
    config.save(image, &identity)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layer tar of `entries`: a path ending in / is a directory, any other a
    /// file with those contents.
    fn layer(entries: &[(&str, &str)]) -> File {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        fs::create_dir_all(&dir).unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("layer-{}-{n}.tar", std::process::id()));
        let mut builder = tar::Builder::new(File::create(&path).unwrap());
        for (name, contents) in entries {
            let mut header = Header::new_gnu();
            header.set_mode(0o755);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            match name.strip_suffix('/') {
                Some(dir) => {
                    header.set_entry_type(EntryType::Directory);
                    header.set_size(0);
                    builder.append_data(&mut header, dir, io::empty()).unwrap();
                }
                None => {
                    header.set_size(contents.len() as u64);
                    builder.append_data(&mut header, name, contents.as_bytes()).unwrap();
                }
            }
        }
        builder.into_inner().unwrap();
        let file = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        file
    }

    fn tree(layers: Vec<File>) -> Tree {
        let mut tree = Tree { nodes: BTreeMap::new(), layers };
        for i in 0..tree.layers.len() {
            tree.apply(i).unwrap();
        }
        tree
    }

    fn paths(tree: &Tree) -> Vec<String> {
        tree.nodes.keys().map(|k| String::from_utf8_lossy(k).into_owned()).collect()
    }

    #[test]
    fn whiteouts_hide_what_lower_layers_put() {
        let lower = layer(&[
            ("a/", ""),
            ("a/x", "1"),
            ("a/y", "2"),
            ("b", "3"),
            ("d/", ""),
            ("d/k", "4"),
            ("e/", ""),
            ("e/f", "5"),
        ]);
        let upper =
            layer(&[("a/.wh.x", ""), (".wh.b", ""), ("d/", ""), ("d/.wh..wh..opq", ""), ("d/n", "6"), ("e", "7")]);
        let tree = tree(vec![lower, upper]);
        assert_eq!(paths(&tree), ["a", "a/y", "d", "d/n", "e"]);
        assert_eq!(tree.contents(b"e").unwrap(), b"7");
        assert_eq!(tree.contents(b"a/y").unwrap(), b"2");
    }

    #[test]
    fn paths_are_normalized_and_may_not_climb() {
        assert_eq!(normalize(b"./a//b/").unwrap(), Some(b"a/b".to_vec()));
        assert_eq!(normalize(b"./").unwrap(), None);
        assert!(normalize(b"a/../../etc").is_err());
    }

    #[test]
    fn users_resolve_through_the_image() {
        let etc = layer(&[
            ("etc/", ""),
            ("etc/passwd", "root:x:0:0::/root:/bin/sh\nnonroot:x:65532:65530::/home/nonroot:/sbin/nologin\n"),
            ("etc/group", "root:x:0:\nstaff:x:50:\n"),
        ]);
        let tree = tree(vec![etc]);
        assert_eq!(tree.resolve_user("nonroot").unwrap(), (65532, 65530));
        assert_eq!(tree.resolve_user("nonroot:staff").unwrap(), (65532, 50));
        assert_eq!(tree.resolve_user("1000").unwrap(), (1000, 0));
        assert_eq!(tree.resolve_user("1000:7").unwrap(), (1000, 7));
        assert!(tree.resolve_user("nobody").is_err());
    }

    #[test]
    fn the_environment_gains_path_and_home_as_in_docker() {
        let etc = layer(&[("etc/", ""), ("etc/passwd", "root:x:0:0::/root:/bin/sh\napp:x:10:10::/srv/app:/bin/sh\n")]);
        let tree = tree(vec![etc]);
        let config = |c: Value| Config::from_image(&json!({ "config": c }), &tree).unwrap().env;
        let path = format!("PATH={}", run::DEFAULT_PATH);
        assert_eq!(config(json!({"Env": ["A=1"], "User": "app"})), [path.as_str(), "A=1", "HOME=/srv/app"]);
        assert_eq!(config(json!({"Env": ["PATH=/x", "HOME=/h"]})), ["PATH=/x", "HOME=/h"]);
        assert_eq!(config(json!({"User": "7"})), [path.as_str(), "HOME=/"]);
        assert_eq!(Config::from_image(&Value::Null, &tree).unwrap().env, [path.as_str(), "HOME=/root"]);
    }
}
