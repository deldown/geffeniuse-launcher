use crate::download::{download_all, safe_join, Job, Progress};
use crate::paths::Dirs;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const LIBRARIES_URL: &str = "https://libraries.minecraft.net/";
const ASSETS_URL: &str = "https://resources.download.minecraft.net/";
const MANIFEST_MEM_TTL: Duration = Duration::from_secs(10 * 60);
const MANIFEST_DISK_TTL: Duration = Duration::from_secs(60 * 60);
const ASSET_CACHE_MAGIC: &[u8; 8] = b"GNAI0001";
const NATIVES_STAMP: &str = ".geffeniuse-natives-stamp";

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ManifestEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub sha1: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Latest {
    pub release: String,
    pub snapshot: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Manifest {
    pub latest: Latest,
    pub versions: Vec<ManifestEntry>,
}

fn manifest_mem_cache() -> &'static tokio::sync::Mutex<Option<(Instant, Manifest)>> {
    static CACHE: OnceLock<tokio::sync::Mutex<Option<(Instant, Manifest)>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

pub async fn manifest(client: &reqwest::Client) -> Result<Manifest> {
    let mut guard = manifest_mem_cache().lock().await;
    if let Some((at, m)) = guard.as_ref() {
        if at.elapsed() < MANIFEST_MEM_TTL {
            return Ok(m.clone());
        }
    }
    let m: Manifest = client.get(MANIFEST_URL).send().await?.error_for_status()?.json().await?;
    *guard = Some((Instant::now(), m.clone()));
    Ok(m)
}

async fn fetch_and_cache_manifest(dirs: &Dirs, client: &reqwest::Client) -> Result<Manifest> {
    let mut guard = manifest_mem_cache().lock().await;
    let raw = client.get(MANIFEST_URL).send().await?.error_for_status()?.bytes().await?;
    let m: Manifest = serde_json::from_slice(&raw)?;
    *guard = Some((Instant::now(), m.clone()));
    drop(guard);
    let cache_path = dirs.cache().join("version_manifest_v2.json");
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(p) = cache_path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let tmp = cache_path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        if std::fs::write(&tmp, &raw).is_ok() && std::fs::rename(&tmp, &cache_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    })
    .await;
    Ok(m)
}

/// Like `manifest`, backed by a short-lived disk cache so opening the version picker or launching
/// does not wait on Mojang every time.
pub async fn manifest_cached(dirs: &Dirs, client: &reqwest::Client) -> Result<Manifest> {
    {
        let mut guard = manifest_mem_cache().lock().await;
        if let Some((at, m)) = guard.as_ref() {
            if at.elapsed() < MANIFEST_MEM_TTL {
                return Ok(m.clone());
            }
        }
        let cache_path = dirs.cache().join("version_manifest_v2.json");
        let cp = cache_path.clone();
        if let Ok(Some(m)) = tokio::task::spawn_blocking(move || -> Option<Manifest> {
            let meta = std::fs::metadata(&cp).ok()?;
            let age = meta.modified().ok()?.elapsed().ok()?;
            if age >= MANIFEST_DISK_TTL {
                return None;
            }
            serde_json::from_slice(&std::fs::read(&cp).ok()?).ok()
        })
        .await
        {
            *guard = Some((Instant::now(), m.clone()));
            return Ok(m);
        }
    }
    fetch_and_cache_manifest(dirs, client).await
}

/// Which group a version belongs to in the version picker. Mojang's manifest only says "release" or "snapshot",
/// so April Fools' versions and experimental snapshots are recognised by their ids.
pub fn category(entry: &ManifestEntry) -> Option<&'static str> {
    const APRIL_FOOLS: [&str; 9] = ["15w14a", "3D Shareware v1.34", "1.RV-Pre1", "20w14infinite", "22w13oneblockatatime", "23w13a_or_b", "24w14potato", "25w14craftmine", "2.0"];
    match entry.kind.as_str() {
        "release" => Some("release"),
        "snapshot" if APRIL_FOOLS.contains(&entry.id.as_str()) => Some("aprilfools"),
        "snapshot" if entry.id.contains("experimental") || entry.id.contains("combat") => Some("experimental"),
        "snapshot" => Some("snapshot"),
        _ => None,
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct VersionJson {
    pub id: String,
    pub inherits_from: Option<String>,
    pub main_class: String,
    pub minecraft_arguments: Option<String>,
    pub arguments: Option<Arguments>,
    pub libraries: Vec<Library>,
    pub asset_index: Option<AssetIndexRef>,
    pub assets: Option<String>,
    pub downloads: Option<Downloads>,
    pub java_version: Option<JavaVersion>,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Arguments {
    pub game: Vec<Arg>,
    pub jvm: Vec<Arg>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum Arg {
    Plain(String),
    Ruled { rules: Vec<Rule>, value: OneOrMany },
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Rule {
    pub action: String,
    #[serde(default)]
    pub os: Option<OsRule>,
    #[serde(default)]
    pub features: Option<HashMap<String, bool>>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct OsRule {
    pub name: Option<String>,
    pub arch: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Library {
    pub name: String,
    pub downloads: Option<LibDownloads>,
    pub rules: Vec<Rule>,
    pub natives: Option<HashMap<String, String>>,
    pub url: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct LibDownloads {
    pub artifact: Option<Artifact>,
    pub classifiers: Option<HashMap<String, Artifact>>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Artifact {
    pub path: Option<String>,
    pub url: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexRef {
    pub id: String,
    pub url: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Downloads {
    pub client: Option<Artifact>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct JavaVersion {
    pub major_version: u32,
    #[serde(default)]
    pub component: Option<String>,
}

pub fn os_name() -> &'static str {
    if cfg!(target_os = "windows") { "windows" } else if cfg!(target_os = "macos") { "osx" } else { "linux" }
}

fn arch_name() -> &'static str {
    if cfg!(target_arch = "x86") { "x86" } else if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" }
}

#[derive(Clone, Debug, Default)]
pub struct Features {
    pub has_custom_resolution: bool,
}

pub fn rules_allow(rules: &[Rule], f: &Features) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut allowed = false;
    for r in rules {
        let mut m = true;
        if let Some(os) = &r.os {
            if os.name.as_deref().is_some_and(|n| n != os_name()) {
                m = false;
            }
            if os.arch.as_deref().is_some_and(|a| a != arch_name()) {
                m = false;
            }
        }
        if let Some(feat) = &r.features {
            for (k, v) in feat {
                let have = match k.as_str() {
                    "has_custom_resolution" => f.has_custom_resolution,
                    _ => false,
                };
                if have != *v {
                    m = false;
                }
            }
        }
        if m {
            allowed = r.action == "allow";
        }
    }
    allowed
}

pub fn expand_args(args: &[Arg], f: &Features) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        match a {
            Arg::Plain(s) => out.push(s.clone()),
            Arg::Ruled { rules, value } if rules_allow(rules, f) => match value {
                OneOrMany::One(s) => out.push(s.clone()),
                OneOrMany::Many(v) => out.extend(v.iter().cloned()),
            },
            _ => {}
        }
    }
    out
}

/// `group:artifact:version[:classifier][@ext]` -> maven relative path.
pub fn maven_path(name: &str) -> Result<String> {
    let (coords, ext) = name.split_once('@').unwrap_or((name, "jar"));
    let p: Vec<&str> = coords.split(':').collect();
    if p.len() < 3 {
        bail!("bad maven name {name}");
    }
    let file = match p.get(3) {
        Some(c) => format!("{}-{}-{}.{}", p[1], p[2], c, ext),
        None => format!("{}-{}.{}", p[1], p[2], ext),
    };
    Ok(format!("{}/{}/{}/{}", p[0].replace('.', "/"), p[1], p[2], file))
}

#[derive(Clone, Debug)]
pub struct LibFile {
    pub job: Job,
    pub on_classpath: bool,
    /// Needs to be unpacked into the natives directory.
    pub native: bool,
}

pub fn library_files(dirs: &Dirs, libs: &[Library], f: &Features) -> Result<Vec<LibFile>> {
    let mut out = Vec::new();
    for lib in libs {
        if !rules_allow(&lib.rules, f) {
            continue;
        }
        let lib_dir = dirs.libraries();
        let mk = |a: &Artifact, fallback_path: Option<String>| -> Result<Job> {
            let rel = a.path.clone().or(fallback_path).context("library without path")?;
            Ok(Job {
                url: a.url.clone(),
                dest: safe_join(&lib_dir, &rel)?,
                sha1: a.sha1.clone(),
                size: a.size,
            })
        };
        // legacy natives: classifier chosen by os
        if let Some(natives) = &lib.natives {
            if let Some(cls) = natives.get(os_name()) {
                let cls = cls.replace("${arch}", if cfg!(target_pointer_width = "32") { "32" } else { "64" });
                if let Some(a) = lib.downloads.as_ref().and_then(|d| d.classifiers.as_ref()).and_then(|c| c.get(&cls)) {
                    out.push(LibFile { job: mk(a, None)?, on_classpath: false, native: true });
                }
            }
            if lib.downloads.as_ref().and_then(|d| d.artifact.as_ref()).is_none() {
                continue;
            }
        }
        let job = if let Some(a) = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref()) { mk(a, None)? } else {
            // Fabric/Quilt style: only a name and maybe a maven base url.
            let rel = maven_path(&lib.name)?;
            let base = lib.url.clone().unwrap_or_else(|| LIBRARIES_URL.into());
            let a = Artifact { path: Some(rel.clone()), url: format!("{base}{rel}"), sha1: None, size: None };
            mk(&a, None)?
        };
        let native = lib.name.split(':').nth(3).is_some_and(|c| c.starts_with("natives-"));
        out.push(LibFile { job, on_classpath: true, native });
    }
    Ok(out)
}

/// `group:artifact[:classifier]` without the version, so a child's library replaces the parent's.
fn lib_key(name: &str) -> String {
    let base = name.split('@').next().unwrap_or(name);
    let mut it = base.split(':');
    let (g, a) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let rest: Vec<&str> = it.skip(1).collect();
    format!("{g}:{a}:{}", rest.join(":"))
}

fn merge(parent: VersionJson, child: VersionJson) -> VersionJson {
    let mut libs = child.libraries.clone();
    libs.extend(parent.libraries);
    let mut seen = std::collections::HashSet::new();
    libs.retain(|l| seen.insert(lib_key(&l.name)));
    let arguments = match (parent.arguments, child.arguments) {
        (Some(mut p), Some(c)) => {
            p.game.extend(c.game);
            p.jvm.extend(c.jvm);
            Some(p)
        }
        (p, c) => c.or(p),
    };
    VersionJson {
        id: child.id,
        inherits_from: None,
        main_class: if child.main_class.is_empty() { parent.main_class } else { child.main_class },
        minecraft_arguments: child.minecraft_arguments.or(parent.minecraft_arguments),
        arguments,
        libraries: libs,
        asset_index: child.asset_index.or(parent.asset_index),
        assets: child.assets.or(parent.assets),
        downloads: child.downloads.or(parent.downloads),
        java_version: child.java_version.or(parent.java_version),
        kind: if child.kind.is_empty() { parent.kind } else { child.kind },
    }
}

fn version_file(dirs: &Dirs, id: &str) -> Result<PathBuf> {
    if !crate::paths::file_name_ok(id) {
        bail!("bad version id");
    }
    Ok(dirs.versions().join(id).join(format!("{id}.json")))
}

/// Load a version json (downloading vanilla ones), resolving `inheritsFrom`.
pub async fn resolve_version(dirs: &Dirs, client: &reqwest::Client, id: &str) -> Result<VersionJson> {
    let mut chain = Vec::new();
    let mut cur = id.to_string();
    for _ in 0..5 {
        let path = version_file(dirs, &cur)?;
        if !path.exists() {
            let m = manifest_cached(dirs, client).await?;
            let entry = match m.versions.into_iter().find(|v| v.id == cur) {
                Some(e) => e,
                None => {
                    // Refresh live once so newly released Minecraft versions work immediately.
                    let fresh = fetch_and_cache_manifest(dirs, client).await?;
                    fresh.versions.into_iter().find(|v| v.id == cur).with_context(|| format!("unknown version {cur}"))?
                }
            };
            let job = Job { url: entry.url, dest: path.clone(), sha1: Some(entry.sha1), size: None };
            crate::download::download_one(client, &job).await?;
        }
        let v: VersionJson = serde_json::from_slice(&tokio::fs::read(&path).await?)
            .with_context(|| format!("parse {}", path.display()))?;
        let next = v.inherits_from.clone();
        chain.push(v);
        match next {
            Some(n) => cur = n,
            None => break,
        }
    }
    let mut it = chain.into_iter().rev();
    let mut acc = it.next().context("empty chain")?;
    for child in it {
        acc = merge(acc, child);
    }
    Ok(acc)
}

#[derive(Deserialize)]
struct AssetIndex {
    objects: HashMap<String, AssetObject>,
    #[serde(default, rename = "virtual")]
    is_virtual: bool,
    #[serde(default)]
    map_to_resources: bool,
}

#[derive(Deserialize)]
struct AssetObject {
    hash: String,
    size: u64,
}

fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_sha1_bytes(s: &str) -> Result<[u8; 20]> {
    let b = s.as_bytes();
    if b.len() != 40 {
        bail!("bad asset hash");
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        let hi = hex_nibble(b[2 * i]).context("bad asset hash")?;
        let lo = hex_nibble(b[2 * i + 1]).context("bad asset hash")?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn encode_sha1_stack(bytes: &[u8; 20]) -> [u8; 40] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 40];
    for (i, &b) in bytes.iter().enumerate() {
        out[2 * i] = HEX[(b >> 4) as usize];
        out[2 * i + 1] = HEX[(b & 0x0f) as usize];
    }
    out
}

type AssetSidecarKey = (PathBuf, u64, u128);
type AssetSidecarItems = Arc<Vec<([u8; 20], u64)>>;

fn asset_sidecar_mem_cache() -> &'static Mutex<HashMap<AssetSidecarKey, AssetSidecarItems>> {
    static CACHE: OnceLock<Mutex<HashMap<AssetSidecarKey, AssetSidecarItems>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_asset_sidecar(path: &Path, idx_len: u64, idx_mtime: u128) -> Option<AssetSidecarItems> {
    let key = (path.to_path_buf(), idx_len, idx_mtime);
    if let Ok(guard) = asset_sidecar_mem_cache().lock() {
        if let Some(items) = guard.get(&key) {
            return Some(Arc::clone(items));
        }
    }
    let data = std::fs::read(path).ok()?;
    if data.len() < 37 || &data[..8] != ASSET_CACHE_MAGIC {
        return None;
    }
    let stored_len = u64::from_le_bytes(data[8..16].try_into().ok()?);
    let stored_mtime = u128::from_le_bytes(data[16..32].try_into().ok()?);
    let flags = data[32];
    let count = u32::from_le_bytes(data[33..37].try_into().ok()?) as usize;
    if stored_len != idx_len || stored_mtime != idx_mtime || flags != 0 || data.len() != 37 + count * 28 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    let mut pos = 37;
    for _ in 0..count {
        let mut h = [0u8; 20];
        h.copy_from_slice(&data[pos..pos + 20]);
        let sz = u64::from_le_bytes(data[pos + 20..pos + 28].try_into().ok()?);
        out.push((h, sz));
        pos += 28;
    }
    let arc = Arc::new(out);
    if let Ok(mut guard) = asset_sidecar_mem_cache().lock() {
        if guard.len() >= 8 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&arc));
    }
    Some(arc)
}

fn write_asset_sidecar(path: &Path, idx_len: u64, idx_mtime: u128, items: &AssetSidecarItems) {
    let Ok(count) = u32::try_from(items.len()) else { return };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let mut buf = Vec::with_capacity(37 + items.len() * 28);
    buf.extend_from_slice(ASSET_CACHE_MAGIC);
    buf.extend_from_slice(&idx_len.to_le_bytes());
    buf.extend_from_slice(&idx_mtime.to_le_bytes());
    buf.push(0); // non-virtual modern index
    buf.extend_from_slice(&count.to_le_bytes());
    for (h, sz) in items.iter() {
        buf.extend_from_slice(h);
        buf.extend_from_slice(&sz.to_le_bytes());
    }
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    if std::fs::write(&tmp, &buf).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    if let Ok(mut guard) = asset_sidecar_mem_cache().lock() {
        if guard.len() >= 8 {
            guard.clear();
        }
        guard.insert((path.to_path_buf(), idx_len, idx_mtime), Arc::clone(items));
    }
}

fn find_missing_assets(objects_dir: &Path, items: &[([u8; 20], u64)]) -> Vec<Job> {
    let check_slice = |slice: &[([u8; 20], u64)]| -> Vec<Job> {
        let mut missing = Vec::new();
        if let Some(base) = objects_dir.to_str() {
            let mut buf = String::with_capacity(base.len() + 45);
            buf.push_str(base);
            if !buf.ends_with(std::path::MAIN_SEPARATOR) {
                buf.push(std::path::MAIN_SEPARATOR);
            }
            let base_len = buf.len();
            for &(hash, size) in slice {
                let hex = encode_sha1_stack(&hash);
                let hex_str = std::str::from_utf8(&hex).unwrap();
                let sub = &hex_str[..2];
                buf.truncate(base_len);
                buf.push_str(sub);
                buf.push(std::path::MAIN_SEPARATOR);
                buf.push_str(hex_str);
                if !std::fs::metadata(&buf).is_ok_and(|m| m.len() == size) {
                    missing.push(Job {
                        url: format!("{ASSETS_URL}{sub}/{hex_str}"),
                        dest: PathBuf::from(&buf),
                        sha1: Some(hex_str.to_string()),
                        size: Some(size),
                    });
                }
            }
        } else {
            let mut path = objects_dir.to_path_buf();
            for &(hash, size) in slice {
                let hex = encode_sha1_stack(&hash);
                let hex_str = std::str::from_utf8(&hex).unwrap();
                let sub = &hex_str[..2];
                path.push(sub);
                path.push(hex_str);
                if !std::fs::metadata(&path).is_ok_and(|m| m.len() == size) {
                    missing.push(Job {
                        url: format!("{ASSETS_URL}{sub}/{hex_str}"),
                        dest: path.clone(),
                        sha1: Some(hex_str.to_string()),
                        size: Some(size),
                    });
                }
                path.pop();
                path.pop();
            }
        }
        missing
    };
    if items.len() < 256 {
        return check_slice(items);
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8);
    let chunk_size = items.len().div_ceil(workers);
    std::thread::scope(|s| {
        let handles: Vec<_> = items.chunks(chunk_size).map(|c| s.spawn(move || check_slice(c))).collect();
        let mut out = Vec::new();
        for h in handles {
            out.extend(h.join().unwrap_or_default());
        }
        out
    })
}

/// Download client jar, libraries and assets. Returns the file list needed for launching.
pub async fn install_version(
    dirs: &Dirs,
    client: &reqwest::Client,
    v: &VersionJson,
    game_dir: &std::path::Path,
    concurrency: usize,
    on_progress: impl Fn(&str, Progress) + Send + Sync,
) -> Result<Vec<LibFile>> {
    // client jar lives under the *vanilla* id; loader versions inherit it.
    let client_dl = v.downloads.as_ref().and_then(|d| d.client.clone()).context("no client download")?;
    let jar = client_jar(dirs, v)?;
    let jar_job = Job { url: client_dl.url, dest: jar, sha1: client_dl.sha1, size: client_dl.size };
    let libs = library_files(dirs, &v.libraries, &Features::default())?;

    let mut lib_jobs: Vec<Job> = libs.iter().map(|l| l.job.clone()).collect();
    lib_jobs.push(jar_job);
    // Forge/NeoForge list installer-built libraries without a url; the installer already wrote them.
    lib_jobs.retain(|j| !j.url.is_empty());

    let on_progress = &on_progress;
    let libs_fut = download_all(client, lib_jobs, concurrency, |p| on_progress("libraries", p));

    let assets_fut = async {
        let Some(ai) = &v.asset_index else { return Ok(()) };
        let asset_id = crate::paths::asset_id_ok(&ai.id).then_some(ai.id.as_str()).context("bad asset id")?;
        let idx_path = dirs.assets().join("indexes").join(format!("{asset_id}.json"));
        crate::download::download_one(
            client,
            &Job { url: ai.url.clone(), dest: idx_path.clone(), sha1: ai.sha1.clone(), size: ai.size },
        )
        .await?;

        let objects_dir = dirs.assets().join("objects");
        let sidecar_path = dirs.cache().join(format!("asset-index-{asset_id}.bin"));
        let gdir = game_dir.to_path_buf();
        let assets_root = dirs.assets();
        let ai_id = ai.id.clone();

        type VirtualAssets = (PathBuf, Vec<(String, String)>);
        let (total, missing, virtual_copy) = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<Job>, Option<VirtualAssets>)> {
            let meta = std::fs::metadata(&idx_path)?;
            let idx_len = meta.len();
            let idx_mtime = mtime_nanos(&meta);

            if let Some(items) = read_asset_sidecar(&sidecar_path, idx_len, idx_mtime) {
                let total = items.len();
                let missing = find_missing_assets(&objects_dir, &items);
                return Ok((total, missing, None));
            }

            let idx: AssetIndex = serde_json::from_slice(&std::fs::read(&idx_path)?)?;
            let mut items = Vec::with_capacity(idx.objects.len());
            let mut virt = if idx.is_virtual || idx.map_to_resources {
                Some(Vec::with_capacity(idx.objects.len()))
            } else {
                None
            };
            for (name, o) in idx.objects {
                let hash_bytes = parse_sha1_bytes(&o.hash)?;
                items.push((hash_bytes, o.size));
                if let Some(vlist) = &mut virt {
                    vlist.push((name, o.hash));
                }
            }
            let items = Arc::new(items);
            if virt.is_none() {
                write_asset_sidecar(&sidecar_path, idx_len, idx_mtime, &items);
            }
            let total = items.len();
            let missing = find_missing_assets(&objects_dir, &items);
            let virtual_copy = virt.map(|list| {
                let target = if idx.map_to_resources { gdir.join("resources") } else { assets_root.join("virtual").join(&ai_id) };
                (target, list)
            });
            Ok((total, missing, virtual_copy))
        })
        .await??;

        let existing = total - missing.len();
        if missing.is_empty() {
            on_progress("assets", Progress { done: total, total });
        } else {
            download_all(client, missing, concurrency, |p| {
                on_progress("assets", Progress { done: existing + p.done, total });
            })
            .await?;
        }

        if let Some((target, entries)) = virtual_copy {
            let objects_dir = dirs.assets().join("objects");
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut created_dirs: HashSet<PathBuf> = HashSet::new();
                let mut to_copy = Vec::new();
                for (name, hash) in entries {
                    let dest = safe_join(&target, &name)?;
                    if dest.exists() {
                        continue;
                    }
                    if let Some(p) = dest.parent() {
                        if created_dirs.insert(p.to_path_buf()) {
                            std::fs::create_dir_all(p)?;
                        }
                    }
                    let src = objects_dir.join(&hash[..2]).join(&hash);
                    to_copy.push((src, dest));
                }
                if to_copy.is_empty() {
                    return Ok(());
                }
                let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).min(to_copy.len());
                let chunk = to_copy.len().div_ceil(workers);
                std::thread::scope(|s| {
                    let handles: Vec<_> = to_copy
                        .chunks(chunk)
                        .map(|slice| {
                            s.spawn(move || -> Result<()> {
                                for (src, dest) in slice {
                                    std::fs::copy(src, dest)?;
                                }
                                Ok(())
                            })
                        })
                        .collect();
                    for h in handles {
                        h.join().map_err(|_| anyhow::anyhow!("virtual asset copy panicked"))??;
                    }
                    Ok(())
                })
            })
            .await??;
        }
        Ok(())
    };

    tokio::try_join!(libs_fut, assets_fut)?;
    Ok(libs)
}

/// The vanilla client jar for this (possibly loader-wrapped) version.
pub fn client_jar(dirs: &Dirs, v: &VersionJson) -> Result<PathBuf> {
    // After merging, `assets` name is not the mc version; use the version id of the root vanilla json.
    // The merged id is the leaf; the jar is always stored as versions/<leaf>/<leaf>.jar to keep it simple.
    if !crate::paths::file_name_ok(&v.id) {
        bail!("bad version id");
    }
    Ok(dirs.versions().join(&v.id).join(format!("{}.jar", v.id)))
}

fn is_native_lib_name(name: &str) -> bool {
    [".so", ".dll", ".dylib", ".jnilib"].iter().any(|x| name.ends_with(x))
}

fn natives_jar_fingerprint(jars: &[PathBuf]) -> Result<String> {
    let mut rows: Vec<(String, u64, u128)> = Vec::with_capacity(jars.len());
    for jar in jars {
        let meta = std::fs::metadata(jar)?;
        rows.push((jar.to_string_lossy().into_owned(), meta.len(), mtime_nanos(&meta)));
    }
    rows.sort();
    let mut h = Sha256::new();
    for (p, len, mt) in rows {
        h.update(p.as_bytes());
        h.update(b"\0");
        h.update(len.to_le_bytes());
        h.update(mt.to_le_bytes());
    }
    Ok(hex::encode(h.finalize()))
}

fn natives_stamp_valid(dir: &Path, expected_sig: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(NATIVES_STAMP)) else { return false };
    let mut lines = text.lines();
    if lines.next() != Some(expected_sig) {
        return false;
    }
    let mut expected: HashMap<&str, u64> = HashMap::new();
    for line in lines {
        let Some((name, sz)) = line.split_once('\t') else { return false };
        let Ok(sz) = sz.parse::<u64>() else { return false };
        if !crate::paths::file_name_ok(name) {
            return false;
        }
        expected.insert(name, sz);
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut seen = 0usize;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == NATIVES_STAMP {
            continue;
        }
        if let Some(&want_sz) = expected.get(name.as_str()) {
            if e.metadata().is_ok_and(|m| m.is_file() && m.len() == want_sz) {
                seen += 1;
                continue;
            }
            return false;
        }
        if is_native_lib_name(&name) {
            return false;
        }
    }
    seen == expected.len()
}

pub async fn extract_natives(files: &[LibFile], natives_dir: &std::path::Path) -> Result<()> {
    let jars: Vec<PathBuf> = files.iter().filter(|f| f.native).map(|f| f.job.dest.clone()).collect();
    let dir = natives_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir_all(&dir)?;
        let sig = natives_jar_fingerprint(&jars)?;
        if natives_stamp_valid(&dir, &sig) {
            return Ok(());
        }
        // Clean stale extracted files before unpacking fresh ones.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir_all(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        // Scan central directories once so later jars win deterministically and each output file is
        // written by at most one worker thread.
        let mut winners: HashMap<String, (usize, usize)> = HashMap::new();
        for (jar_idx, jar) in jars.iter().enumerate() {
            let z = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(jar)?))?;
            for i in 0..z.len() {
                let e = z.by_index_data(i)?;
                let name = e.name()?;
                if e.is_dir() || name.starts_with("META-INF") || !is_native_lib_name(&name) {
                    continue;
                }
                let leaf = name.rsplit('/').next().unwrap_or(&name).to_string();
                let _ = safe_join(&dir, &leaf)?;
                winners.insert(leaf, (jar_idx, i));
            }
        }
        let mut by_jar: Vec<Vec<(usize, String)>> = vec![Vec::new(); jars.len()];
        for (leaf, (jar_idx, entry_idx)) in winners {
            by_jar[jar_idx].push((entry_idx, leaf));
        }
        let active: Vec<(PathBuf, Vec<(usize, String)>)> = jars
            .into_iter()
            .zip(by_jar)
            .filter(|(_, entries)| !entries.is_empty())
            .collect();

        let extracted: Vec<(String, u64)> = if active.len() <= 1 {
            let mut list = Vec::new();
            let mut copy_buf = vec![0u8; 64 * 1024];
            for (jar, entries) in active {
                let mut z = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(&jar)?))?;
                for (entry_idx, leaf) in entries {
                    let mut e = z.by_index(entry_idx)?;
                    let out = safe_join(&dir, &leaf)?;
                    let mut w = std::fs::File::create(&out)?;
                    let mut written = 0u64;
                    loop {
                        let n = e.read(&mut copy_buf)?;
                        if n == 0 {
                            break;
                        }
                        w.write_all(&copy_buf[..n])?;
                        written += n as u64;
                    }
                    list.push((leaf, written));
                }
            }
            list
        } else {
            let dir_ref = &dir;
            std::thread::scope(|s| -> Result<Vec<(String, u64)>> {
                let handles: Vec<_> = active
                    .into_iter()
                    .map(|(jar, entries)| {
                        s.spawn(move || -> Result<Vec<(String, u64)>> {
                            let mut z = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(&jar)?))?;
                            let mut copy_buf = vec![0u8; 64 * 1024];
                            let mut list = Vec::with_capacity(entries.len());
                            for (entry_idx, leaf) in entries {
                                let mut e = z.by_index(entry_idx)?;
                                let out = safe_join(dir_ref, &leaf)?;
                                let mut w = std::fs::File::create(&out)?;
                                let mut written = 0u64;
                                loop {
                                    let n = e.read(&mut copy_buf)?;
                                    if n == 0 {
                                        break;
                                    }
                                    w.write_all(&copy_buf[..n])?;
                                    written += n as u64;
                                }
                                list.push((leaf, written));
                            }
                            Ok(list)
                        })
                    })
                    .collect();
                let mut all = Vec::new();
                for h in handles {
                    all.extend(h.join().map_err(|_| anyhow::anyhow!("native extraction panicked"))??);
                }
                Ok(all)
            })?
        };

        let mut stamp = String::with_capacity(64 + extracted.len() * 32);
        stamp.push_str(&sig);
        stamp.push('\n');
        for (leaf, sz) in extracted {
            stamp.push_str(&leaf);
            stamp.push('\t');
            stamp.push_str(&sz.to_string());
            stamp.push('\n');
        }
        let tmp = dir.join(format!("{NATIVES_STAMP}.{}.tmp", uuid::Uuid::new_v4()));
        if std::fs::write(&tmp, stamp.as_bytes()).is_ok() && std::fs::rename(&tmp, dir.join(NATIVES_STAMP)).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    })
    .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn library_keys_ignore_version() {
        use super::lib_key;
        assert_eq!(lib_key("org.apache.commons:commons-lang3:3.14.0"), lib_key("org.apache.commons:commons-lang3:3.12.0"));
        assert_ne!(lib_key("org.lwjgl:lwjgl:3.3.3"), lib_key("org.lwjgl:lwjgl:3.3.3:natives-linux"));
        assert_eq!(lib_key("a:b:1@zip"), "a:b:");
    }

    use super::*;

    #[test]
    fn maven_paths() {
        assert_eq!(maven_path("net.fabricmc:fabric-loader:0.15.0").unwrap(), "net/fabricmc/fabric-loader/0.15.0/fabric-loader-0.15.0.jar");
        assert_eq!(maven_path("org.lwjgl:lwjgl:3.3.3:natives-linux").unwrap(), "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar");
        assert!(maven_path("bad").is_err());
    }

    #[test]
    fn rules_last_match_wins() {
        let r = |a: &str, os: Option<&str>| Rule {
            action: a.into(),
            os: os.map(|n| OsRule { name: Some(n.into()), arch: None }),
            features: None,
        };
        let f = Features::default();
        assert!(rules_allow(&[], &f));
        assert!(rules_allow(&[r("allow", None), r("disallow", Some("nonexistent"))], &f));
        assert!(!rules_allow(&[r("allow", Some("nonexistent"))], &f));
        assert!(!rules_allow(&[r("allow", None), r("disallow", Some(os_name()))], &f));
    }

    #[test]
    fn merge_prefers_child_main_class() {
        let p = VersionJson { id: "1.20.1".into(), main_class: "net.minecraft.client.main.Main".into(), ..Default::default() };
        let c = VersionJson { id: "fabric".into(), main_class: "net.fabricmc.loader.impl.launch.knot.KnotClient".into(), ..Default::default() };
        let m = merge(p, c);
        assert_eq!(m.id, "fabric");
        assert!(m.main_class.contains("Knot"));
    }

    #[tokio::test]
    async fn extract_natives_reuses_valid_stamp_and_invalidates_on_change() {
        let root = std::env::temp_dir().join(format!("gn-nat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let jar = root.join("lwjgl-natives.jar");
        let write_jar = |payload: &[u8]| {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
            zw.start_file("linux/x64/libtest.so", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(payload).unwrap();
            zw.finish().unwrap();
        };
        write_jar(b"native-v1");
        let files = vec![LibFile {
            job: Job { url: String::new(), dest: jar.clone(), sha1: None, size: None },
            on_classpath: false,
            native: true,
        }];
        let natives_dir = root.join("natives");
        extract_natives(&files, &natives_dir).await.unwrap();
        assert_eq!(std::fs::read(natives_dir.join("libtest.so")).unwrap(), b"native-v1");

        // Deleting an extracted native must trigger re-extraction.
        std::fs::remove_file(natives_dir.join("libtest.so")).unwrap();
        extract_natives(&files, &natives_dir).await.unwrap();
        assert_eq!(std::fs::read(natives_dir.join("libtest.so")).unwrap(), b"native-v1");

        // Changing the jar size/contents must invalidate the stamp and re-extract.
        write_jar(b"native-version-2-longer");
        extract_natives(&files, &natives_dir).await.unwrap();
        assert_eq!(std::fs::read(natives_dir.join("libtest.so")).unwrap(), b"native-version-2-longer");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn asset_sidecar_roundtrips_and_detects_missing_objects() {
        let root = std::env::temp_dir().join(format!("gn-sidecar-{}", uuid::Uuid::new_v4()));
        let objects = root.join("objects");
        let sidecar = root.join("sidecar.bin");
        let h1 = parse_sha1_bytes("0123456789abcdef0123456789abcdef01234567").unwrap();
        let h2 = parse_sha1_bytes("fedcba9876543210fedcba9876543210fedcba98").unwrap();
        std::fs::create_dir_all(objects.join("01")).unwrap();
        std::fs::write(objects.join("01/0123456789abcdef0123456789abcdef01234567"), b"hello").unwrap();

        let items = Arc::new(vec![(h1, 5u64), (h2, 10u64)]);
        write_asset_sidecar(&sidecar, 123, 456, &items);
        let loaded = read_asset_sidecar(&sidecar, 123, 456).unwrap();
        assert_eq!(*loaded, *items);
        assert!(read_asset_sidecar(&sidecar, 999, 456).is_none());

        let missing = find_missing_assets(&objects, &loaded);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].sha1.as_deref(), Some("fedcba9876543210fedcba9876543210fedcba98"));
        assert_eq!(missing[0].size, Some(10));

        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod category_tests {
    use super::*;

    fn entry(id: &str, kind: &str) -> ManifestEntry {
        ManifestEntry { id: id.into(), kind: kind.into(), url: String::new(), sha1: String::new() }
    }

    #[test]
    fn versions_fall_into_their_groups() {
        assert_eq!(category(&entry("1.21.1", "release")), Some("release"));
        assert_eq!(category(&entry("24w14a", "snapshot")), Some("snapshot"));
        assert_eq!(category(&entry("1.21-pre1", "snapshot")), Some("snapshot"));
        assert_eq!(category(&entry("24w14potato", "snapshot")), Some("aprilfools"));
        assert_eq!(category(&entry("1.RV-Pre1", "snapshot")), Some("aprilfools"));
        assert_eq!(category(&entry("1.19_deep_dark_experimental_snapshot-1", "snapshot")), Some("experimental"));
        assert_eq!(category(&entry("1_15_combat-6", "snapshot")), Some("experimental"));
        assert_eq!(category(&entry("b1.7.3", "old_beta")), None);
    }
}
