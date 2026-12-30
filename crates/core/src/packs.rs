use crate::curseforge::{self, CurseForge};
use crate::download::{download_all, pack_host_allowed, safe_join, Job, Progress};
use crate::instance::{self, Instance, Loader};
use crate::paths::Dirs;
use anyhow::{bail, Context, Result};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// Cooperative cancellation token shared across async steps and blocking extraction.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl Cancel {
    pub fn trigger(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    pub async fn run<T>(&self, fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        if self.is_cancelled() {
            bail!("cancelled");
        }
        tokio::select! {
            biased;
            () = self.cancelled() => bail!("cancelled"),
            r = fut => r,
        }
    }
}

const MAX_ENTRIES: usize = 250_000;
const MIN_UNPACK_BUDGET: u64 = 1024 * 1024 * 1024;
const MAX_UNPACKED: u64 = 64 * 1024 * 1024 * 1024;
const MAX_UNPACK_RATIO: u64 = 100;
const MAX_INDEX: u64 = 16 * 1024 * 1024;

fn unpack_limit(archive_bytes: u64) -> u64 {
    archive_bytes.saturating_mul(MAX_UNPACK_RATIO).clamp(MIN_UNPACK_BUDGET, MAX_UNPACKED)
}

fn read_entry(path: &Path, name: &str) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(path)?))?;
    let mut e = z.by_name(name).with_context(|| format!("{name} missing in archive"))?;
    if e.size() > MAX_INDEX {
        bail!("{name} too large");
    }
    let mut buf = Vec::with_capacity(e.size().min(MAX_INDEX) as usize);
    (&mut e).take(MAX_INDEX).read_to_end(&mut buf)?;
    Ok(buf)
}

struct ExtractPlan {
    /// Winning entries deduplicated by destination path (later prefixes override earlier ones).
    winners: Vec<(usize, PathBuf, u64)>,
    total_files: usize,
    total_bytes: u64,
}

#[cfg(any(windows, target_os = "macos"))]
fn dest_key(out: &Path) -> String {
    out.to_string_lossy().to_lowercase()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn dest_key(out: &Path) -> PathBuf {
    out.to_path_buf()
}

fn plan_extraction<R: Read + std::io::Seek>(
    z: &zip::ZipArchive<R>,
    prefixes: &[&str],
    dest: &Path,
    cancel: &Cancel,
) -> Result<ExtractPlan> {
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    // Map normalised destination key -> (out_path, prefix_idx, entry_idx, size) so later prefixes
    // deterministically win and case-colliding entries on Windows/macOS never race.
    let mut by_dest: HashMap<_, (PathBuf, usize, usize, u64)> = HashMap::new();
    for i in 0..z.len() {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let e = z.by_index_data(i)?;
        if e.is_dir() || e.is_symlink() {
            continue;
        }
        let raw_name = e.name()?;
        let normalized;
        let name: &str = if raw_name.contains('\\') {
            normalized = raw_name.replace('\\', "/");
            &normalized
        } else {
            &raw_name
        };
        for (p_idx, prefix) in prefixes.iter().enumerate() {
            let Some(rel) = name.strip_prefix(prefix).and_then(|r| r.strip_prefix('/')) else { continue };
            if rel.is_empty() {
                continue;
            }
            // Validate every matching entry even if a later prefix shadows it.
            let out = safe_join(dest, rel)?;
            let sz = e.size();
            total_files += 1;
            total_bytes = total_bytes.saturating_add(sz);
            let key = dest_key(&out);
            match by_dest.get_mut(&key) {
                Some(slot) if slot.1 <= p_idx => *slot = (out, p_idx, i, sz),
                Some(_) => {}
                None => {
                    by_dest.insert(key, (out, p_idx, i, sz));
                }
            }
        }
    }
    let mut winners: Vec<(usize, PathBuf, u64)> = by_dest.into_values().map(|(out, _, idx, sz)| (idx, out, sz)).collect();
    // Destinations are now strictly disjoint; keep sequential archive order for disk read-ahead locality.
    winners.sort_unstable_by_key(|(idx, _, _)| *idx);
    Ok(ExtractPlan { winners, total_files, total_bytes })
}

fn ensure_parent_dirs(winners: &[(usize, PathBuf, u64)]) -> Result<()> {
    let mut created: HashSet<&Path> = HashSet::new();
    for (_, out, _) in winners {
        if let Some(p) = out.parent() {
            if created.insert(p) {
                std::fs::create_dir_all(p)?;
            }
        }
    }
    Ok(())
}

/// Extract `<prefix>/...` entries in order into `dest`, with zip-slip, symlink, count and actual-size limits.
fn extract_prefixes(
    path: &Path,
    prefixes: &[&str],
    dest: &Path,
    cancel: &Cancel,
    on_progress: &(impl Fn(&str, Progress) + Sync),
) -> Result<u64> {
    let file = std::fs::File::open(path)?;
    let limit = unpack_limit(file.metadata()?.len());
    let mut z = zip::ZipArchive::new(BufReader::with_capacity(256 * 1024, file))?;
    if z.len() > MAX_ENTRIES {
        bail!("archive has too many entries");
    }
    let plan = plan_extraction(&z, prefixes, dest, cancel)?;
    if plan.winners.len() < 8 {
        return extract_plan_serial(&mut z, &plan, limit, cancel, on_progress);
    }
    const MIB: u64 = 1024 * 1024;
    let by_mb = plan.total_bytes >= MIB;
    let total_units = if by_mb { plan.total_bytes.div_ceil(MIB).min(usize::MAX as u64) as usize } else { plan.total_files };
    let stage = if by_mb { "unpack-mb" } else { "unpack" };
    if total_units > 0 {
        on_progress(stage, Progress { done: 0, total: total_units });
    }
    ensure_parent_dirs(&plan.winners)?;

    let meta = z.metadata();
    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, 8)
        .min(plan.winners.len());
    let chunk_size = plan.winners.len().div_ceil(workers);
    let written = AtomicU64::new(0);
    let done_files = AtomicUsize::new(0);
    let last_mb = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);

    let res: Result<()> = std::thread::scope(|s| {
        let handles: Vec<_> = plan
            .winners
            .chunks(chunk_size)
            .map(|slice| {
                let meta = meta.clone();
                let written = &written;
                let done_files = &done_files;
                let last_mb = &last_mb;
                let failed = &failed;
                s.spawn(move || -> Result<()> {
                    let run = (|| -> Result<()> {
                        let mut reader = BufReader::with_capacity(128 * 1024, std::fs::File::open(path)?);
                        let mut buf = vec![0u8; 64 * 1024];
                        for (entry_idx, out, declared_size) in slice {
                            if cancel.is_cancelled() {
                                bail!("cancelled");
                            }
                            if failed.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            let cur = written.load(Ordering::Relaxed);
                            if *declared_size > limit.saturating_sub(cur) {
                                bail!("archive too large when unpacked");
                            }
                            let mut e = meta
                                .entry(*entry_idx)?
                                .with_reader(&mut reader, zip::read::ZipReadOptions::default())?;
                            let mut f = std::fs::File::create(out)?;
                            let write_res: Result<()> = (|| {
                                loop {
                                    if cancel.is_cancelled() {
                                        bail!("cancelled");
                                    }
                                    if failed.load(Ordering::Acquire) {
                                        return Ok(());
                                    }
                                    let n = e.read(&mut buf)?;
                                    if n == 0 {
                                        break;
                                    }
                                    let new_total = written.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                                    if new_total > limit {
                                        bail!("archive too large when unpacked");
                                    }
                                    f.write_all(&buf[..n])?;
                                    if by_mb {
                                        let mb = (new_total / MIB).min(total_units as u64) as usize;
                                        let prev = last_mb.load(Ordering::Relaxed);
                                        if mb > prev && last_mb.compare_exchange(prev, mb, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                                            on_progress(stage, Progress { done: mb, total: total_units });
                                        }
                                    }
                                }
                                Ok(())
                            })();
                            if write_res.is_err() || failed.load(Ordering::Acquire) {
                                drop(f);
                                let _ = std::fs::remove_file(out);
                                write_res?;
                                return Ok(());
                            }
                            let done = done_files.fetch_add(1, Ordering::Relaxed) + 1;
                            if !by_mb && total_units > 0 {
                                on_progress(stage, Progress { done: done.min(total_units), total: total_units });
                            }
                        }
                        Ok(())
                    })();
                    if run.is_err() {
                        failed.store(true, Ordering::Release);
                    }
                    run
                })
            })
            .collect();
        let mut first_err: Option<anyhow::Error> = None;
        for h in handles {
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                Ok(Err(_)) => {}
                Err(_) if first_err.is_none() => first_err = Some(anyhow::anyhow!("unpack thread panicked")),
                Err(_) => {}
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    });
    res?;
    if total_units > 0 {
        on_progress(stage, Progress { done: total_units, total: total_units });
    }
    Ok(written.load(Ordering::Relaxed))
}

#[cfg(test)]
fn extract_from_archive<R: Read + std::io::Seek>(
    z: &mut zip::ZipArchive<R>,
    prefixes: &[&str],
    dest: &Path,
    limit: u64,
    cancel: &Cancel,
    on_progress: &(impl Fn(&str, Progress) + Sync),
) -> Result<u64> {
    let plan = plan_extraction(z, prefixes, dest, cancel)?;
    extract_plan_serial(z, &plan, limit, cancel, on_progress)
}

fn extract_plan_serial<R: Read + std::io::Seek>(
    z: &mut zip::ZipArchive<R>,
    plan: &ExtractPlan,
    limit: u64,
    cancel: &Cancel,
    on_progress: &(impl Fn(&str, Progress) + Sync),
) -> Result<u64> {
    const MIB: u64 = 1024 * 1024;
    let by_mb = plan.total_bytes >= MIB;
    let total_units = if by_mb { plan.total_bytes.div_ceil(MIB).min(usize::MAX as u64) as usize } else { plan.total_files };
    let stage = if by_mb { "unpack-mb" } else { "unpack" };
    if total_units > 0 {
        on_progress(stage, Progress { done: 0, total: total_units });
    }
    ensure_parent_dirs(&plan.winners)?;

    let mut written = 0u64;
    let mut done_files = 0usize;
    let mut last_mb = 0usize;
    let mut buf = [0u8; 64 * 1024];
    for (entry_idx, out, declared_size) in &plan.winners {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let remaining = limit.saturating_sub(written);
        if *declared_size > remaining {
            bail!("archive too large when unpacked");
        }
        let mut e = z.by_index(*entry_idx)?;
        let mut f = std::fs::File::create(out)?;
        let mut limited = (&mut e).take(remaining.saturating_add(1));
        let mut entry_written = 0u64;
        loop {
            if cancel.is_cancelled() {
                drop(f);
                let _ = std::fs::remove_file(out);
                bail!("cancelled");
            }
            let n = limited.read(&mut buf)?;
            if n == 0 {
                break;
            }
            entry_written += n as u64;
            if entry_written > remaining {
                drop(f);
                let _ = std::fs::remove_file(out);
                bail!("archive too large when unpacked");
            }
            f.write_all(&buf[..n])?;
            if by_mb {
                let mb = ((written + entry_written) / MIB).min(total_units as u64) as usize;
                if mb != last_mb {
                    last_mb = mb;
                    on_progress(stage, Progress { done: mb, total: total_units });
                }
            }
        }
        written += entry_written;
        done_files += 1;
        if !by_mb && total_units > 0 {
            on_progress(stage, Progress { done: done_files.min(total_units), total: total_units });
        }
    }
    if total_units > 0 {
        on_progress(stage, Progress { done: total_units, total: total_units });
    }
    Ok(written)
}

#[derive(Deserialize)]
struct MrIndex {
    name: String,
    #[serde(default)]
    files: Vec<MrFile>,
    dependencies: HashMap<String, String>,
}

#[derive(Deserialize)]
struct MrFile {
    path: String,
    hashes: HashMap<String, String>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    file_size: Option<u64>,
}

fn loader_from_deps(deps: &HashMap<String, String>) -> (Loader, Option<String>) {
    for (key, l) in [("fabric-loader", Loader::Fabric), ("quilt-loader", Loader::Quilt), ("neoforge", Loader::Neoforge), ("forge", Loader::Forge)] {
        if let Some(v) = deps.get(key) {
            return (l, Some(v.clone()));
        }
    }
    (Loader::Vanilla, None)
}

pub async fn import_mrpack(
    dirs: &Dirs,
    client: &reqwest::Client,
    file: &Path,
    concurrency: usize,
    cancel: Cancel,
    on_progress: impl Fn(&str, Progress) + Send + Sync + 'static,
) -> Result<Instance> {
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let on_progress = Arc::new(on_progress);
    on_progress("prepare", Progress { done: 0, total: 0 });
    let f = file.to_path_buf();
    let raw = tokio::task::spawn_blocking(move || read_entry(&f, "modrinth.index.json")).await??;
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let idx: MrIndex = serde_json::from_slice(&raw).context("invalid modrinth.index.json")?;
    let mc = idx.dependencies.get("minecraft").context("pack has no minecraft version")?.clone();
    let (loader, lv) = loader_from_deps(&idx.dependencies);
    let inst = instance::create(dirs, &idx.name, &mc, loader, lv, Some("mrpack".into())).await?;
    let game = instance::game_dir(dirs, &inst.id);

    let res: Result<()> = async {
        let mut jobs = Vec::new();
        let mut hash_to_file: HashMap<String, String> = HashMap::new();
        for f in &idx.files {
            if f.env.as_ref().and_then(|e| e.get("client")).is_some_and(|c| c == "unsupported") {
                continue;
            }
            let url = f.downloads.iter().find(|u| pack_host_allowed(u)).with_context(|| format!("no allowed download host for {}", f.path))?;
            let sha1 = f.hashes.get("sha1").context("file without sha1")?.clone();
            let dest = safe_join(&game, &f.path)?;
            if let Some(leaf) = dest.file_name().and_then(|n| n.to_str()) {
                hash_to_file.insert(sha1.to_ascii_lowercase(), crate::paths::base_name(leaf).to_string());
            }
            jobs.push(Job { url: url.clone(), dest, sha1: Some(sha1), size: f.file_size });
        }
        let (a, g, c, cb) = (file.to_path_buf(), game.clone(), cancel.clone(), on_progress.clone());
        tokio::task::spawn_blocking(move || extract_prefixes(&a, &["overrides", "client-overrides"], &g, &c, cb.as_ref())).await??;
        if !jobs.is_empty() {
            // We already have every file's SHA-1 in modrinth.index.json: resolve Modrinth titles
            // and icons in parallel with the downloads so mods.json is ready immediately without
            // re-hashing every jar from disk afterwards.
            let meta_cancel = Cancel::default();
            let dl_cancel = meta_cancel.clone();
            let dl_fut = async {
                let r = cancel.run(download_all(client, jobs, concurrency, |p| on_progress("pack", p))).await;
                if r.is_err() {
                    dl_cancel.trigger();
                }
                r
            };
            let meta_fut = async {
                let _ = cancel
                    .run(meta_cancel.run(async {
                        let hashes: Vec<String> = hash_to_file.keys().cloned().collect();
                        let chunks: Vec<Vec<String>> = hashes.chunks(400).map(|ch| ch.to_vec()).collect();
                        let mut found_stream = stream::iter(chunks)
                            .map(|ch| async move { crate::modrinth::projects_by_hash(client, &ch).await.unwrap_or_default() })
                            .buffer_unordered(4);
                        let mut project_of = HashMap::new();
                        while let Some(m) = found_stream.next().await {
                            project_of.extend(m);
                        }
                        let ids: Vec<String> = project_of.values().cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
                        if ids.is_empty() {
                            return Ok(());
                        }
                        let Ok(infos) = crate::modrinth::projects(client, &ids).await else { return Ok(()) };
                        let info_map: HashMap<String, crate::modrinth::Project> = infos.into_iter().map(|p| (p.id.clone(), p)).collect();
                        let mut mod_idx = crate::mods::Index::new();
                        for (hash, pid) in project_of {
                            if let (Some(file), Some(p)) = (hash_to_file.get(&hash.to_ascii_lowercase()), info_map.get(&pid)) {
                                mod_idx.insert(file.clone(), crate::mods::Entry { project_id: pid, title: p.title.clone(), icon: p.icon_url.clone(), manual: false });
                            }
                        }
                        if !mod_idx.is_empty() {
                            let _ = crate::mods::write_index(dirs, &inst.id, &mod_idx).await;
                        }
                        Ok(())
                    }))
                    .await;
            };
            let (dl_res, ()) = tokio::join!(dl_fut, meta_fut);
            dl_res?;
        }
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        let _ = instance::delete(dirs, &inst.id).await;
        return Err(e);
    }
    Ok(inst)
}

#[derive(Deserialize)]
struct CfManifest {
    minecraft: CfMc,
    name: String,
    #[serde(default)]
    files: Vec<CfFile>,
    #[serde(default = "default_overrides")]
    overrides: String,
}
fn default_overrides() -> String { "overrides".into() }

#[derive(Deserialize)]
struct CfMc {
    version: String,
    #[serde(rename = "modLoaders", default)]
    mod_loaders: Vec<CfLoader>,
}
#[derive(Deserialize)]
struct CfLoader {
    id: String,
    #[serde(default)]
    primary: bool,
}
#[derive(Deserialize)]
struct CfFile {
    #[serde(rename = "projectID")]
    project_id: u32,
    #[serde(rename = "fileID")]
    file_id: u32,
    #[serde(default = "yes")]
    required: bool,
}
fn yes() -> bool { true }

/// Files CurseForge does not let third-party launchers download.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ManualFile {
    pub name: String,
    pub project_id: u32,
    /// Where the file belongs inside the game folder (mods, resourcepacks, shaderpacks).
    pub folder: String,
}

fn missing_path(dirs: &Dirs, id: &str) -> std::path::PathBuf {
    dirs.instance(id).join("missing.json")
}

async fn write_missing(dirs: &Dirs, id: &str, list: &[ManualFile]) {
    let p = missing_path(dirs, id);
    if list.is_empty() {
        let _ = tokio::fs::remove_file(p).await;
    } else if let Ok(b) = serde_json::to_vec(list) {
        let _ = tokio::fs::write(p, b).await;
    }
}

pub(crate) fn missing_sync(dirs: &Dirs, id: &str) -> Vec<ManualFile> {
    if !crate::paths::valid_id(id) {
        return Vec::new();
    }
    let Ok(b) = std::fs::read(missing_path(dirs, id)) else { return Vec::new() };
    let all: Vec<ManualFile> = serde_json::from_slice(&b).unwrap_or_default();
    let game = instance::game_dir(dirs, id);
    let mut still = Vec::new();
    for m in &all {
        let dir = game.join(&m.folder);
        let present = crate::paths::file_name_ok(&m.name) && (dir.join(&m.name).exists() || dir.join(format!("{}.disabled", m.name)).exists());
        if !present {
            still.push(m.clone());
        }
    }
    if still.len() != all.len() {
        let p = missing_path(dirs, id);
        if still.is_empty() {
            let _ = std::fs::remove_file(p);
        } else if let Ok(bytes) = serde_json::to_vec(&still) {
            let _ = std::fs::write(p, bytes);
        }
    }
    still
}

/// Files of the modpack that still have to be added by hand. A file drops off the list as soon as it is in its folder.
pub async fn missing(dirs: &Dirs, id: &str) -> Vec<ManualFile> {
    let dirs = dirs.clone();
    let id = id.to_string();
    tokio::task::spawn_blocking(move || missing_sync(&dirs, &id)).await.unwrap_or_default()
}

/// Stops listing a file as missing (the user does not want it).
pub async fn dismiss_missing(dirs: &Dirs, id: &str, name: &str) {
    let mut all = missing(dirs, id).await;
    all.retain(|m| m.name != name);
    write_missing(dirs, id, &all).await;
}

pub struct CfImport {
    pub instance: Instance,
    pub manual: Vec<ManualFile>,
}

pub async fn import_curseforge_zip(
    dirs: &Dirs,
    client: &reqwest::Client,
    cf: &CurseForge,
    file: &Path,
    concurrency: usize,
    cancel: Cancel,
    on_progress: impl Fn(&str, Progress) + Send + Sync + 'static,
) -> Result<CfImport> {
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let on_progress = Arc::new(on_progress);
    on_progress("prepare", Progress { done: 0, total: 0 });
    let f = file.to_path_buf();
    let raw = tokio::task::spawn_blocking(move || read_entry(&f, "manifest.json")).await??;
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let m: CfManifest = serde_json::from_slice(&raw).context("invalid manifest.json")?;
    let primary = m.minecraft.mod_loaders.iter().find(|l| l.primary).or(m.minecraft.mod_loaders.first());
    let (loader, lv) = match primary.and_then(|l| l.id.split_once('-')) {
        Some(("fabric", v)) => (Loader::Fabric, Some(v.to_string())),
        Some(("quilt", v)) => (Loader::Quilt, Some(v.to_string())),
        Some(("neoforge", v)) => (Loader::Neoforge, Some(v.to_string())),
        Some(("forge", v)) => (Loader::Forge, Some(v.to_string())),
        _ => (Loader::Vanilla, None),
    };
    let inst = instance::create(dirs, &m.name, &m.minecraft.version, loader, lv, Some("curseforge".into())).await?;
    let game = instance::game_dir(dirs, &inst.id);

    let res: Result<Vec<ManualFile>> = async {
        let req: Vec<&CfFile> = m.files.iter().filter(|f| f.required).collect();
        let file_chunks: Vec<Vec<u32>> = req.iter().map(|f| f.file_id).collect::<Vec<_>>().chunks(200).map(|c| c.to_vec()).collect();
        let mut unique_proj: Vec<u32> = req.iter().map(|f| f.project_id).collect();
        unique_proj.sort_unstable();
        unique_proj.dedup();
        let proj_chunks: Vec<Vec<u32>> = unique_proj.chunks(200).map(|c| c.to_vec()).collect();

        let local_cancel = Cancel::default();
        let fwd = tokio::spawn({
            let c = cancel.clone();
            let u = local_cancel.clone();
            async move {
                c.cancelled().await;
                u.trigger();
            }
        });
        let files_fut = local_cancel.run(async {
            let mut results = stream::iter(file_chunks)
                .map(|chunk| async move { cf.files(client, &chunk).await })
                .buffer_unordered(4);
            let mut out = Vec::new();
            while let Some(r) = results.next().await {
                out.extend(r?);
            }
            Ok(out)
        });
        let mods_fut = local_cancel.run(async {
            let mut results = stream::iter(proj_chunks)
                .map(|chunk| async move { cf.mods(client, &chunk).await })
                .buffer_unordered(4);
            let mut out = HashMap::new();
            while let Some(r) = results.next().await {
                for md in r? {
                    out.insert(md.id, md);
                }
            }
            Ok(out)
        });
        let (a, g, ov, u_c, cb) = (file.to_path_buf(), game.clone(), m.overrides.clone(), local_cancel.clone(), on_progress.clone());
        let unpack_handle = tokio::task::spawn_blocking(move || extract_prefixes(&a, &[ov.as_str()], &g, &u_c, cb.as_ref()));

        // Always await `unpack_handle` to completion (after signalling `local_cancel` on API failure)
        // so background extraction threads never race with `instance::delete`.
        let api_cancel = local_cancel.clone();
        let api_fut = async {
            let r = tokio::try_join!(files_fut, mods_fut);
            if r.is_err() {
                api_cancel.trigger();
            }
            r
        };
        let unpack_fut = async {
            let r = unpack_handle.await;
            if !matches!(r, Ok(Ok(_))) {
                local_cancel.trigger();
            }
            r
        };
        let (api_res, unpack_res) = tokio::join!(api_fut, unpack_fut);
        fwd.abort();
        let (infos, mods_by_id) = api_res?;
        unpack_res??;

        let (mut jobs, mut manual) = (Vec::new(), Vec::new());
        let mut mod_idx = crate::mods::Index::new();
        for fi in infos {
            let md = mods_by_id.get(&fi.mod_id);
            let folder = curseforge::folder_for_class(md.and_then(|m| m.class_id));
            match &fi.download_url {
                Some(u) if pack_host_allowed(u) => {
                    let dest = safe_join(&game.join(folder), &fi.file_name)?;
                    if let Some(m) = md {
                        mod_idx.insert(
                            crate::paths::base_name(&fi.file_name).to_string(),
                            crate::mods::Entry {
                                project_id: format!("cf:{}", m.id),
                                title: m.name.clone(),
                                icon: m.logo.as_ref().map(|l| l.thumbnail_url.clone()),
                                manual: false,
                            },
                        );
                    }
                    jobs.push(Job { url: u.clone(), dest, sha1: fi.sha1(), size: Some(fi.file_length) });
                }
                _ => manual.push(ManualFile { name: fi.file_name.clone(), project_id: fi.mod_id, folder: folder.to_string() }),
            }
        }
        if !mod_idx.is_empty() {
            let _ = crate::mods::write_index(dirs, &inst.id, &mod_idx).await;
        }
        if !jobs.is_empty() {
            cancel.run(download_all(client, jobs, concurrency, |p| on_progress("pack", p))).await?;
        }
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        Ok(manual)
    }
    .await;
    match res {
        Ok(manual) => {
            write_missing(dirs, &inst.id, &manual).await;
            Ok(CfImport { instance: inst, manual })
        }
        Err(e) => {
            let _ = instance::delete(dirs, &inst.id).await;
            Err(e)
        }
    }
}

const MAX_PACK_DOWNLOAD: u64 = 512 * 1024 * 1024;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PackEntry {
    pub title: String,
    pub icon: Option<String>,
    /// "mod", "resourcepack", "shader" or "other"
    pub kind: &'static str,
    pub file: String,
    /// Project id on the platform the pack comes from, when the file could be matched.
    pub project_id: Option<String>,
}

fn kind_of_folder(path: &str) -> &'static str {
    match path.split('/').next() {
        Some("mods") => "mod",
        Some("resourcepacks") => "resourcepack",
        Some("shaderpacks") => "shader",
        _ => "other",
    }
}

fn file_title(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".jar").or_else(|| name.strip_suffix(".zip")).unwrap_or(name).to_string()
}

fn mr_files(raw: &[u8]) -> Result<Vec<(String, Option<String>)>> {
    let idx: MrIndex = serde_json::from_slice(raw).context("invalid modrinth.index.json")?;
    Ok(idx
        .files
        .into_iter()
        .filter(|f| f.env.as_ref().and_then(|e| e.get("client")).is_none_or(|c| c != "unsupported"))
        .map(|f| (f.path, f.hashes.get("sha1").cloned()))
        .collect())
}

fn cf_project_ids(raw: &[u8]) -> Result<Vec<u32>> {
    let m: CfManifest = serde_json::from_slice(raw).context("invalid manifest.json")?;
    let mut ids: Vec<u32> = m.files.iter().filter(|f| f.required).map(|f| f.project_id).collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn sorted(mut v: Vec<PackEntry>) -> Vec<PackEntry> {
    v.sort_by(|a, b| a.kind.cmp(b.kind).then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())));
    v
}

async fn fetch_pack(client: &reqwest::Client, dirs: &Dirs, name: String, job: Job) -> Result<std::path::PathBuf> {
    let dest = dirs.cache().join(name);
    crate::download::download_one(client, &Job { dest: dest.clone(), ..job }).await?;
    Ok(dest)
}

/// Downloads the newest version of a Modrinth modpack and lists what it installs.
pub async fn contents_modrinth(dirs: &Dirs, client: &reqwest::Client, project: &str) -> Result<Vec<PackEntry>> {
    let versions = crate::modrinth::versions(client, project).await?;
    let v = crate::modrinth::pick_version(&versions).context("no version")?;
    let f = crate::modrinth::primary_file(v).context("version has no file")?;
    if !pack_host_allowed(&f.url) || !f.filename.ends_with(".mrpack") || f.size > MAX_PACK_DOWNLOAD || !crate::paths::asset_id_ok(&v.id) {
        bail!("unexpected pack file");
    }
    let job = Job { url: f.url.clone(), dest: Default::default(), sha1: f.hashes.sha1.clone(), size: Some(f.size) };
    let path = fetch_pack(client, dirs, format!("list-{}.mrpack", v.id), job).await?;
    let p = path.clone();
    let raw = tokio::task::spawn_blocking(move || read_entry(&p, "modrinth.index.json")).await?;
    let _ = tokio::fs::remove_file(&path).await;
    let files = mr_files(&raw?)?;
    let hashes: Vec<String> = files.iter().filter_map(|(_, h)| h.clone()).collect();
    let hash_chunks: Vec<Vec<String>> = hashes.chunks(400).map(|c| c.to_vec()).collect();
    let hash_results: Vec<Result<HashMap<String, String>>> = stream::iter(hash_chunks)
        .map(|chunk| async move { crate::modrinth::projects_by_hash(client, &chunk).await })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut project_of = HashMap::new();
    for res in hash_results {
        project_of.extend(res?);
    }
    let ids: Vec<String> = project_of.values().cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let infos: HashMap<String, crate::modrinth::Project> = crate::modrinth::projects(client, &ids).await?.into_iter().map(|p| (p.id.clone(), p)).collect();
    Ok(sorted(
        files
            .into_iter()
            .map(|(path, hash)| {
                let info = hash.and_then(|h| project_of.get(&h)).and_then(|id| infos.get(id));
                PackEntry { title: info.map_or_else(|| file_title(&path), |p| p.title.clone()), icon: info.and_then(|p| p.icon_url.clone()), kind: kind_of_folder(&path), file: path, project_id: info.map(|p| p.id.clone()) }
            })
            .collect(),
    ))
}

/// Downloads the newest file of a CurseForge modpack and lists the projects in its manifest.
pub async fn contents_curseforge(dirs: &Dirs, client: &reqwest::Client, cf: &CurseForge, project: u32) -> Result<Vec<PackEntry>> {
    let files = cf.mod_files(client, project).await?;
    let f = curseforge::pick_file(&files).context("no version")?;
    let url = f.download_url.clone().context("The author does not allow downloads outside curseforge.com")?;
    if !pack_host_allowed(&url) || !f.file_name.ends_with(".zip") || f.file_length > MAX_PACK_DOWNLOAD {
        bail!("unexpected pack file");
    }
    let job = Job { url, dest: Default::default(), sha1: f.sha1(), size: Some(f.file_length) };
    let path = fetch_pack(client, dirs, format!("list-cf-{}.zip", f.id), job).await?;
    let p = path.clone();
    let raw = tokio::task::spawn_blocking(move || read_entry(&p, "manifest.json")).await?;
    let _ = tokio::fs::remove_file(&path).await;
    let ids = cf_project_ids(&raw?)?;
    let chunks: Vec<Vec<u32>> = ids.chunks(200).map(|c| c.to_vec()).collect();
    let results: Vec<Result<Vec<curseforge::Mod>>> = stream::iter(chunks)
        .map(|chunk| async move { cf.mods(client, &chunk).await })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut out = Vec::with_capacity(ids.len());
    for res in results {
        for m in res? {
            let kind = match curseforge::folder_for_class(m.class_id) {
                "resourcepacks" => "resourcepack",
                "shaderpacks" => "shader",
                "datapacks" => "other",
                _ => "mod",
            };
            out.push(PackEntry { title: m.name, icon: m.logo.map(|l| l.thumbnail_url), kind, file: String::new(), project_id: Some(m.id.to_string()) });
        }
    }
    Ok(sorted(out))
}

/// Decide by content, not by extension, which pack format a file is.
pub fn detect(file: &Path) -> Result<&'static str> {
    let z = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(file)?))?;
    if z.index_for_name("modrinth.index.json").is_some() {
        return Ok("mrpack");
    }
    if z.index_for_name("manifest.json").is_some() {
        return Ok("curseforge");
    }
    bail!("not a Modrinth or CurseForge modpack")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(entries: &[(&str, &[u8])]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("gn-{}.zip", uuid::Uuid::new_v4()));
        let mut w = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        for (n, d) in entries {
            w.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(d).unwrap();
        }
        w.finish().unwrap();
        p
    }

    #[test]
    fn detects_formats() {
        let a = make_zip(&[("modrinth.index.json", b"{}")]);
        let b = make_zip(&[("manifest.json", b"{}")]);
        let c = make_zip(&[("x.txt", b"")]);
        assert_eq!(detect(&a).unwrap(), "mrpack");
        assert_eq!(detect(&b).unwrap(), "curseforge");
        assert!(detect(&c).is_err());
    }

    #[test]
    fn zip_slip_is_rejected() {
        let z = make_zip(&[("overrides/../../evil.txt", b"x")]);
        let dest = std::env::temp_dir().join(format!("gn-{}", uuid::Uuid::new_v4()));
        assert!(extract_prefixes(&z, &["overrides"], &dest, &Cancel::default(), &|_, _| {}).is_err());
    }

    #[test]
    fn extracts_overrides() {
        let z = make_zip(&[("client-overrides/config/a.toml", b"client"), ("overrides/config/a.toml", b"base"), ("other/b", b"no")]);
        let dest = std::env::temp_dir().join(format!("gn-{}", uuid::Uuid::new_v4()));
        let seen = std::sync::Mutex::new(Vec::new());
        extract_prefixes(&z, &["overrides", "client-overrides"], &dest, &Cancel::default(), &|s, p| {
            seen.lock().unwrap().push((s.to_string(), p.done, p.total));
        }).unwrap();
        assert_eq!(std::fs::read(dest.join("config/a.toml")).unwrap(), b"client");
        assert!(!dest.join("other").exists());
        let events = seen.into_inner().unwrap();
        assert_eq!(events.first().map(|e| (e.0.as_str(), e.1, e.2)), Some(("unpack", 0, 2)));
        assert_eq!(events.last().map(|e| (e.0.as_str(), e.1, e.2)), Some(("unpack", 2, 2)));
    }

    #[test]
    fn unpack_budget_scales_with_archive_size_and_enforces_limit() {
        assert_eq!(unpack_limit(1024 * 1024), MIN_UNPACK_BUDGET);
        assert_eq!(unpack_limit(50 * 1024 * 1024), 50 * 1024 * 1024 * MAX_UNPACK_RATIO);
        assert_eq!(unpack_limit(3 * 1024 * 1024 * 1024), MAX_UNPACKED);

        let z = make_zip(&[("overrides/a.bin", b"123456"), ("overrides/b.bin", b"789012")]);
        let mut arch = zip::ZipArchive::new(std::fs::File::open(&z).unwrap()).unwrap();
        let dest = std::env::temp_dir().join(format!("gn-{}", uuid::Uuid::new_v4()));
        assert!(extract_from_archive(&mut arch, &["overrides"], &dest, 10, &Cancel::default(), &|_, _| {}).is_err());

        let cancelled = Cancel::default();
        cancelled.trigger();
        let mut arch2 = zip::ZipArchive::new(std::fs::File::open(&z).unwrap()).unwrap();
        assert!(extract_from_archive(&mut arch2, &["overrides"], &dest, 1024, &cancelled, &|_, _| {}).is_err());
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn loader_mapping() {
        let mut d = HashMap::new();
        d.insert("minecraft".to_string(), "1.20.1".to_string());
        d.insert("fabric-loader".to_string(), "0.15.0".to_string());
        assert_eq!(loader_from_deps(&d), (Loader::Fabric, Some("0.15.0".into())));
    }

    /// Minimal HTTP server that answers every request from a path -> JSON table.
    async fn mock_cf(routes: Vec<(&'static str, String)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { return };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let line = head.lines().next().unwrap_or("");
                    let key_ok = head.to_ascii_lowercase().contains("x-api-key: k3y");
                    let body = routes.iter().find(|(p, _)| line.contains(p)).map(|(_, b)| b.clone());
                    let (code, body) = match (key_ok, body) {
                        (false, _) => ("401 Unauthorized", "{}".to_string()),
                        (true, Some(b)) => ("200 OK", b),
                        (true, None) => ("404 Not Found", "{}".to_string()),
                    };
                    let resp = format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn curseforge_search_and_import_against_mock() {
        let search = r#"{"data":[{"id":7,"name":"Pack","summary":"s","downloadCount":1234.0,"logo":{"thumbnailUrl":"https://media.forgecdn.net/x.png"},"classId":4471}]}"#;
        let files = r#"{"data":[
            {"id":11,"modId":100,"fileName":"blocked.jar","downloadUrl":null,"fileLength":5,"hashes":[],"gameVersions":["1.20.1","Forge"]},
            {"id":12,"modId":101,"fileName":"evil.jar","downloadUrl":"https://evil.example/x.jar","fileLength":5,"hashes":[],"gameVersions":[]}]}"#;
        let mods = r#"{"data":[{"id":100,"name":"A","summary":"","downloadCount":1.0,"classId":6},{"id":101,"name":"B","summary":"","downloadCount":1.0,"classId":6}]}"#;
        let base = mock_cf(vec![("/mods/search", search.into()), ("POST /v1/mods/files", files.into()), ("POST /v1/mods ", mods.into())]).await;
        let cf = CurseForge { base, key: "k3y".into() };
        let client = reqwest::Client::new();

        let hits = cf.search_modpacks(&client, "pack", 0, 20).await.unwrap();
        assert_eq!((hits[0].id, hits[0].name.as_str()), (7, "Pack"));
        let wrong_key = CurseForge { base: cf.base.clone(), key: "nope".into() };
        assert!(wrong_key.search_modpacks(&client, "pack", 0, 20).await.is_err());

        let manifest = br#"{"minecraft":{"version":"1.20.1","modLoaders":[{"id":"forge-47.3.0","primary":true}]},"name":"Mock Pack","overrides":"overrides",
            "files":[{"projectID":100,"fileID":11,"required":true},{"projectID":101,"fileID":12,"required":true}]}"#;
        let zip = make_zip(&[("manifest.json", manifest), ("overrides/config/a.toml", b"x=1")]);
        let root = std::env::temp_dir().join(format!("gn-cf-{}", uuid::Uuid::new_v4()));
        let dirs = Dirs::new(&root);
        dirs.ensure().await.unwrap();
        let r = import_curseforge_zip(&dirs, &client, &cf, &zip, 4, Cancel::default(), |_, _| {}).await.unwrap();
        assert_eq!(r.instance.name, "Mock Pack");
        assert_eq!(r.instance.loader, Loader::Forge);
        let mut names: Vec<_> = r.manual.iter().map(|m| m.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["blocked.jar", "evil.jar"], "null and foreign-host downloads must go to the manual list");
        assert!(instance::game_dir(&dirs, &r.instance.id).join("config/a.toml").is_file());
        let _ = std::fs::remove_file(zip);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    #[ignore = "needs CURSEFORGE_API_KEY and talks to the live CurseForge API"]
    async fn live_curseforge_search_pack_and_manifest() {
        let key = std::env::var("CURSEFORGE_API_KEY").expect("CURSEFORGE_API_KEY");
        let cf = CurseForge::new(key);
        let client = crate::http_client();
        let hits = cf.search_modpacks(&client, "all the mods", 0, 5).await.unwrap();
        assert!(!hits.is_empty(), "search returned nothing");
        let mut zip = None;
        for hit in &hits {
            let files = cf.mod_files(&client, hit.id).await.unwrap();
            if let Some(f) = files.into_iter().find(|f| f.download_url.as_deref().is_some_and(pack_host_allowed) && f.file_name.ends_with(".zip") && f.file_length < 20_000_000) {
                zip = Some(f);
                break;
            }
        }
        let f = zip.expect("a downloadable pack zip among the first hits");
        let dest = std::env::temp_dir().join(format!("gn-cf-live-{}.zip", uuid::Uuid::new_v4()));
        let job = Job { url: f.download_url.clone().unwrap(), dest: dest.clone(), sha1: f.sha1(), size: Some(f.file_length) };
        crate::download::download_one(&client, &job).await.unwrap();
        assert_eq!(detect(&dest).unwrap(), "curseforge");
        let raw = read_entry(&dest, "manifest.json").unwrap();
        let m: CfManifest = serde_json::from_slice(&raw).unwrap();
        assert!(!m.files.is_empty());
        let ids: Vec<u32> = m.files.iter().take(8).map(|f| f.file_id).collect();
        let projects: Vec<u32> = m.files.iter().take(8).map(|f| f.project_id).collect();
        let infos = cf.files(&client, &ids).await.unwrap();
        let mods = cf.mods(&client, &projects).await.unwrap();
        assert!(!infos.is_empty() && !mods.is_empty());
        let direct = infos.iter().filter(|i| i.download_url.as_deref().is_some_and(pack_host_allowed)).count();
        println!("pack={} files={} sampled_infos={} sampled_mods={} direct_downloads={}", m.name, m.files.len(), infos.len(), mods.len(), direct);
        let _ = std::fs::remove_file(dest);
    }

    #[tokio::test]
    #[ignore = "needs CURSEFORGE_API_KEY and downloads a small real modpack"]
    async fn live_curseforge_import_small_pack() {
        let key = std::env::var("CURSEFORGE_API_KEY").expect("CURSEFORGE_API_KEY");
        let cf = CurseForge::new(key);
        let client = crate::http_client();
        let root = std::env::temp_dir().join(format!("gn-cf-import-{}", uuid::Uuid::new_v4()));
        let dirs = Dirs::new(&root);
        dirs.ensure().await.unwrap();
        let mut chosen = None;
        'search: for query in ["lite", "starter", "small", "vanilla"] {
            for hit in cf.search_modpacks(&client, query, 0, 20).await.unwrap() {
                let Ok(files) = cf.mod_files(&client, hit.id).await else { continue };
                let Some(f) = files.into_iter().find(|f| f.download_url.as_deref().is_some_and(pack_host_allowed) && f.file_name.ends_with(".zip") && f.file_length < 3_000_000) else { continue };
                let dest = dirs.cache().join(format!("{}.zip", f.id));
                let job = Job { url: f.download_url.clone().unwrap(), dest: dest.clone(), sha1: f.sha1(), size: Some(f.file_length) };
                crate::download::download_one(&client, &job).await.unwrap();
                let Ok(raw) = read_entry(&dest, "manifest.json") else { continue };
                let Ok(m) = serde_json::from_slice::<CfManifest>(&raw) else { continue };
                if (1..=12).contains(&m.files.len()) {
                    chosen = Some((dest, m.name, m.files.len()));
                    break 'search;
                }
            }
        }
        let (zip, name, expected) = chosen.expect("a small CurseForge pack");
        let r = import_curseforge_zip(&dirs, &client, &cf, &zip, 4, Cancel::default(), |_, _| {}).await.unwrap();
        let game = instance::game_dir(&dirs, &r.instance.id);
        let mut downloaded = 0;
        for folder in ["mods", "resourcepacks", "shaderpacks", "datapacks"] {
            if let Ok(rd) = std::fs::read_dir(game.join(folder)) {
                downloaded += rd.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jar" || x == "zip")).count();
            }
        }
        println!("pack={name} manifest_files={expected} downloaded={downloaded} manual={} loader={:?}", r.manual.len(), r.instance.loader);
        assert_eq!(downloaded + r.manual.len(), expected, "every manifest file is either downloaded or listed for manual download");
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod contents_tests {
    #[tokio::test]
    async fn missing_files_leave_the_list_once_they_are_added() {
        let root = std::env::temp_dir().join(format!("gn-missing-{}", uuid::Uuid::new_v4()));
        let dirs = Dirs::new(&root);
        let inst = instance::create(&dirs, "P", "1.21.1", Loader::Fabric, None, None).await.unwrap();
        let list = vec![
            ManualFile { name: "a.jar".into(), project_id: 1, folder: "mods".into() },
            ManualFile { name: "b.jar".into(), project_id: 2, folder: "mods".into() },
            ManualFile { name: "../c.jar".into(), project_id: 3, folder: "mods".into() },
        ];
        write_missing(&dirs, &inst.id, &list).await;
        assert_eq!(missing(&dirs, &inst.id).await.len(), 3);
        let mods = instance::game_dir(&dirs, &inst.id).join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("a.jar"), b"x").unwrap();
        std::fs::write(mods.join("b.jar.disabled"), b"x").unwrap();
        let left = missing(&dirs, &inst.id).await;
        assert_eq!(left.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["../c.jar"], "a bad name is never treated as present");
        dismiss_missing(&dirs, &inst.id, "../c.jar").await;
        assert!(missing(&dirs, &inst.id).await.is_empty());
        assert!(!missing_path(&dirs, &inst.id).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    use super::*;

    #[test]
    fn folders_map_to_kinds() {
        assert_eq!(kind_of_folder("mods/sodium.jar"), "mod");
        assert_eq!(kind_of_folder("resourcepacks/x.zip"), "resourcepack");
        assert_eq!(kind_of_folder("shaderpacks/x.zip"), "shader");
        assert_eq!(kind_of_folder("config/x.toml"), "other");
        assert_eq!(file_title("mods/sodium-1.0.jar"), "sodium-1.0");
    }

    #[test]
    fn mrpack_index_lists_client_files() {
        let raw = br#"{"name":"p","dependencies":{"minecraft":"1.21"},"files":[
            {"path":"mods/a.jar","hashes":{"sha1":"aa"},"downloads":["https://cdn.modrinth.com/a"]},
            {"path":"mods/server.jar","hashes":{"sha1":"bb"},"env":{"client":"unsupported"},"downloads":["https://cdn.modrinth.com/b"]}]}"#;
        assert_eq!(mr_files(raw).unwrap(), [("mods/a.jar".to_string(), Some("aa".to_string()))]);
    }

    #[test]
    fn curseforge_manifest_lists_required_projects_once() {
        let raw = br#"{"minecraft":{"version":"1.20.1","modLoaders":[]},"name":"p","files":[
            {"projectID":5,"fileID":1},{"projectID":5,"fileID":2},{"projectID":3,"fileID":9,"required":false},{"projectID":2,"fileID":4}]}"#;
        assert_eq!(cf_project_ids(raw).unwrap(), [2, 5]);
    }

    #[test]
    fn parallel_extract_preserves_override_order_and_limits() {
        let dir = std::env::temp_dir().join(format!("gn-par-unpack-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("pack.zip");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            // Put client-overrides FIRST in zip order to verify prefix precedence still beats entry order.
            zw.start_file("client-overrides/config/shared.txt", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(b"client-wins").unwrap();
            for i in 0..16 {
                zw.start_file(format!("overrides/config/f{i}.txt"), zip::write::SimpleFileOptions::default()).unwrap();
                zw.write_all(format!("val-{i}").as_bytes()).unwrap();
            }
            zw.start_file("overrides/config/shared.txt", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(b"base-loses").unwrap();
            zw.finish().unwrap();
        }
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        extract_prefixes(&archive, &["overrides", "client-overrides"], &out, &Cancel::default(), &|_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("config/shared.txt")).unwrap(), "client-wins");
        for i in 0..16 {
            assert_eq!(std::fs::read_to_string(out.join(format!("config/f{i}.txt"))).unwrap(), format!("val-{i}"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entries_sort_by_kind_then_name() {
        let e = |t: &str, k| PackEntry { title: t.into(), icon: None, kind: k, file: String::new(), project_id: None };
        let v = sorted(vec![e("b", "mod"), e("Z", "resourcepack"), e("A", "mod")]);
        assert_eq!(v.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), ["A", "b", "Z"]);
    }

    #[tokio::test]
    #[ignore = "talks to the live Modrinth API"]
    async fn live_modrinth_pack_contents() {
        let root = std::env::temp_dir().join(format!("gn-contents-{}", uuid::Uuid::new_v4()));
        let dirs = Dirs::new(&root);
        dirs.ensure().await.unwrap();
        let list = contents_modrinth(&dirs, &crate::http_client(), "fabulously-optimized").await.unwrap();
        println!("{} entries, first: {:?}", list.len(), list.first());
        assert!(list.iter().any(|e| e.kind == "mod" && e.title.to_lowercase().contains("sodium")), "{list:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}
