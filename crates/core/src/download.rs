use anyhow::{bail, Context, Result};
use futures_util::{stream, StreamExt};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

const SMALL_IN_MEM_LIMIT: u64 = 2 * 1024 * 1024;
const STREAM_WRITE_BUF: usize = 256 * 1024;
const SHA1_CACHE_CAP: usize = 4096;
const SHA1_MIN_AGE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// Join an untrusted relative path (from a modpack, zip or JSON) onto `base`.
/// Rejects `..`, absolute paths and drive prefixes so nothing escapes `base`.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let rel = rel.replace('\\', "/");
    let mut out = base.to_path_buf();
    let mut any = false;
    for c in Path::new(&rel).components() {
        match c {
            Component::Normal(p) => {
                out.push(p);
                any = true;
            }
            Component::CurDir => {}
            _ => bail!("unsafe path: {rel}"),
        }
    }
    if !any {
        bail!("empty path");
    }
    Ok(out)
}

/// Hosts a modpack file is allowed to be downloaded from (Modrinth spec + CurseForge CDN).
pub fn pack_host_allowed(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    if u.scheme() != "https" {
        return false;
    }
    matches!(
        u.host_str().unwrap_or(""),
        "cdn.modrinth.com" | "github.com" | "raw.githubusercontent.com" | "gitlab.com"
            | "edge.forgecdn.net" | "mediafilez.forgecdn.net" | "media.forgecdn.net"
    )
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Sha1Stamp {
    len: u64,
    mtime: u128,
    dev: u64,
    ino: u64,
    ctime: i128,
}

fn sha1_cache() -> &'static Mutex<HashMap<PathBuf, (Sha1Stamp, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Sha1Stamp, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn invalidate_sha1(path: &Path) {
    if let Ok(mut cache) = sha1_cache().lock() {
        cache.remove(path);
    }
}

fn file_stamp(meta: &std::fs::Metadata) -> Option<Sha1Stamp> {
    if !meta.is_file() || meta.len() < 4096 {
        return None;
    }
    let modified = meta.modified().ok()?;
    // Skip caching files written within the coarse filesystem mtime tick (~15 ms on NTFS, ~10 ms on Linux).
    if SystemTime::now().duration_since(modified).ok()? < SHA1_MIN_AGE {
        return None;
    }
    let mtime = modified.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    #[cfg(unix)]
    let (dev, ino, ctime) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let (dev, ino, ctime) = (0u64, 0u64, 0i128);
    Some(Sha1Stamp { len: meta.len(), mtime, dev, ino, ctime })
}

pub(crate) fn sha1_file_sync_with_buf(path: &Path, buf: &mut [u8]) -> Result<String> {
    let meta = std::fs::metadata(path)?;
    if let Some(stamp) = file_stamp(&meta) {
        if let Ok(cache) = sha1_cache().lock() {
            if let Some((cached_stamp, hit)) = cache.get(path) {
                if *cached_stamp == stamp {
                    return Ok(hit.clone());
                }
            }
        }
    }
    let mut f = std::fs::File::open(path)?;
    let pre_stamp = f.metadata().ok().and_then(|m| file_stamp(&m));
    let mut h = Sha1::new();
    let mut total_read = 0u64;
    loop {
        let n = f.read(buf)?;
        if n == 0 {
            break;
        }
        total_read += n as u64;
        h.update(&buf[..n]);
    }
    let digest = hex::encode(h.finalize());
    let post_stamp = f.metadata().ok().and_then(|m| file_stamp(&m));
    if let (Some(pre), Some(post)) = (pre_stamp, post_stamp) {
        if pre == post && total_read == pre.len {
            if let Ok(mut cache) = sha1_cache().lock() {
                if cache.len() >= SHA1_CACHE_CAP && !cache.contains_key(path) {
                    cache.clear();
                }
                cache.insert(path.to_path_buf(), (post, digest.clone()));
            }
        }
    }
    Ok(digest)
}

pub fn sha1_file_sync(path: &Path) -> Result<String> {
    let mut buf = vec![0u8; 256 * 1024];
    sha1_file_sync_with_buf(path, &mut buf)
}

pub async fn sha1_file(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha1_file_sync(&path)).await?
}

/// Hashes many files in parallel across CPU cores, reusing one buffer per worker thread and
/// skipping files whose `(path, size, mtime)` is already cached in memory.
pub async fn sha1_files(paths: Vec<PathBuf>) -> Vec<(PathBuf, Result<String>)> {
    if paths.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || {
        let workers = std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(1, 8)
            .min(paths.len());
        if workers <= 1 {
            let mut buf = vec![0u8; 256 * 1024];
            return paths
                .into_iter()
                .map(|p| {
                    let r = sha1_file_sync_with_buf(&p, &mut buf);
                    (p, r)
                })
                .collect();
        }
        let chunk_size = paths.len().div_ceil(workers);
        std::thread::scope(|s| {
            let handles: Vec<_> = paths
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut buf = vec![0u8; 256 * 1024];
                        chunk
                            .iter()
                            .map(|p| (p.clone(), sha1_file_sync_with_buf(p, &mut buf)))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(paths.len());
            for h in handles {
                out.extend(h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
            }
            out
        })
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

pub(crate) fn is_valid_sync(job: &Job, buf: &mut Vec<u8>) -> bool {
    let Ok(meta) = std::fs::metadata(&job.dest) else { return false };
    if job.size.is_some_and(|s| s != meta.len()) {
        return false;
    }
    // Existing files are only size-checked: Mojang's assets and libraries are content-addressed and
    // every fresh download is hashed, so re-hashing thousands of files on each launch only burns CPU
    // and disk. The hash is still used when no size is known.
    match (&job.sha1, job.size) {
        (Some(h), None) => {
            if buf.is_empty() {
                buf.resize(256 * 1024, 0);
            }
            sha1_file_sync_with_buf(&job.dest, buf).is_ok_and(|x| x.eq_ignore_ascii_case(h))
        }
        _ => true,
    }
}

fn part_path(dest: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    match dest.file_name().and_then(|f| f.to_str()) {
        Some(name) => dest.with_file_name(format!("{name}.{n}.part")),
        None => dest.with_extension("part"),
    }
}

async fn download_missing_one(client: &reqwest::Client, job: &Job) -> Result<()> {
    if !job.url.starts_with("https://") {
        bail!("refusing non-https url: {}", job.url);
    }
    let mut last = None;
    for attempt in 0..5u32 {
        match try_download(client, job).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
            }
        }
    }
    Err(last.unwrap()).with_context(|| format!("download {}", job.url))
}

pub async fn download_one(client: &reqwest::Client, job: &Job) -> Result<()> {
    if !job.url.starts_with("https://") {
        bail!("refusing non-https url: {}", job.url);
    }
    let job_check = job.clone();
    let valid = tokio::task::spawn_blocking(move || {
        let mut buf = Vec::new();
        if is_valid_sync(&job_check, &mut buf) {
            return Ok(true);
        }
        if let Some(parent) = job_check.dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok::<bool, std::io::Error>(false)
    })
    .await??;
    if valid {
        return Ok(());
    }
    download_missing_one(client, job).await
}

async fn try_download(client: &reqwest::Client, job: &Job) -> Result<()> {
    let resp = client.get(&job.url).send().await?.error_for_status()?;
    if let Some(known_size) = job.size.filter(|&s| s <= SMALL_IN_MEM_LIMIT) {
        let mut data = Vec::with_capacity(known_size as usize);
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            if (data.len() as u64).saturating_add(chunk.len() as u64) > known_size {
                bail!("size mismatch");
            }
            data.extend_from_slice(&chunk);
        }
        if data.len() as u64 != known_size {
            bail!("size mismatch");
        }
        if let Some(want) = &job.sha1 {
            if !hex::encode(Sha1::digest(&data)).eq_ignore_ascii_case(want) {
                bail!("sha1 mismatch");
            }
        }
        let dest = job.dest.clone();
        let part = part_path(&dest);
        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Err(e) = std::fs::write(&part, &data) {
                let _ = std::fs::remove_file(&part);
                return Err(e.into());
            }
            if let Err(e) = std::fs::rename(&part, &dest) {
                let _ = std::fs::remove_file(&part);
                return Err(e.into());
            }
            invalidate_sha1(&dest);
            Ok(())
        })
        .await??;
        return Ok(());
    }

    // Declared before `file` so `file` closes before the guard removes `&part` on error or cancellation.
    struct PartGuard(Option<PathBuf>);
    impl Drop for PartGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let part = part_path(&job.dest);
    let mut part_guard = PartGuard(Some(part.clone()));
    let mut file = tokio::fs::File::create(&part).await?;
    let mut hasher = Sha1::new();
    let mut total = 0u64;
    let mut pending = Vec::with_capacity(STREAM_WRITE_BUF);
    let mut body = resp.bytes_stream();
    let write_res: Result<()> = async {
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            if job.size.is_some_and(|s| total > s) {
                bail!("size mismatch");
            }
            hasher.update(&chunk);
            if pending.len() + chunk.len() >= STREAM_WRITE_BUF {
                if !pending.is_empty() {
                    file.write_all(&pending).await?;
                    pending.clear();
                }
                if chunk.len() >= STREAM_WRITE_BUF {
                    file.write_all(&chunk).await?;
                } else {
                    pending.extend_from_slice(&chunk);
                }
            } else {
                pending.extend_from_slice(&chunk);
            }
        }
        if !pending.is_empty() {
            file.write_all(&pending).await?;
        }
        file.flush().await?;
        Ok(())
    }
    .await;
    drop(file);
    write_res?;
    if job.size.is_some_and(|s| s != total) {
        bail!("size mismatch");
    }
    if let Some(want) = &job.sha1 {
        if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(want) {
            bail!("sha1 mismatch");
        }
    }
    tokio::fs::rename(&part, &job.dest).await?;
    part_guard.0 = None;
    invalidate_sha1(&job.dest);
    Ok(())
}

pub async fn download_all(
    client: &reqwest::Client,
    jobs: Vec<Job>,
    concurrency: usize,
    on_progress: impl Fn(Progress) + Send + Sync,
) -> Result<()> {
    let total = jobs.len();
    on_progress(Progress { done: 0, total });
    if total == 0 {
        return Ok(());
    }
    // Check all files in a single blocking pass (parallelised across cores for large batches)
    // instead of spawning thousands of individual async metadata tasks on Tokio's blocking pool.
    let (existing, missing) = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<Job>)> {
        let workers = if jobs.len() >= 128 {
            std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8)
        } else {
            1
        };
        let missing: Vec<Job> = if workers <= 1 {
            let mut buf = Vec::new();
            jobs.into_iter().filter(|j| !is_valid_sync(j, &mut buf)).collect()
        } else {
            let chunk_size = jobs.len().div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = jobs
                    .chunks(chunk_size)
                    .map(|chunk| {
                        s.spawn(move || {
                            let mut buf = Vec::new();
                            chunk.iter().filter(|j| !is_valid_sync(j, &mut buf)).cloned().collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut out = Vec::new();
                for h in handles {
                    out.extend(h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
                }
                out
            })
        };
        let existing = total - missing.len();
        if !missing.is_empty() {
            let mut parents: HashSet<&Path> = HashSet::new();
            for j in &missing {
                if let Some(p) = j.dest.parent() {
                    if parents.insert(p) {
                        std::fs::create_dir_all(p)?;
                    }
                }
            }
        }
        Ok((existing, missing))
    })
    .await??;

    let done = Arc::new(AtomicUsize::new(existing));
    on_progress(Progress { done: existing, total });
    if missing.is_empty() {
        return Ok(());
    }
    let mut results = stream::iter(missing)
        .map(|job| {
            let client = client.clone();
            async move { download_missing_one(&client, &job).await }
        })
        .buffer_unordered(concurrency.max(1));
    while let Some(r) = results.next().await {
        r?;
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        on_progress(Progress { done: d, total });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_blocks_escape() {
        let b = Path::new("/base");
        assert!(safe_join(b, "../x").is_err());
        assert!(safe_join(b, "a/../../x").is_err());
        assert!(safe_join(b, "/etc/passwd").is_err());
        assert!(safe_join(b, "..\\x").is_err());
        assert!(safe_join(b, "").is_err());
        assert_eq!(safe_join(b, "mods/a.jar").unwrap(), PathBuf::from("/base/mods/a.jar"));
        assert_eq!(safe_join(b, "mods\\a.jar").unwrap(), PathBuf::from("/base/mods/a.jar"));
    }

    #[test]
    fn host_allowlist() {
        assert!(pack_host_allowed("https://cdn.modrinth.com/data/x/y.jar"));
        assert!(!pack_host_allowed("http://cdn.modrinth.com/x"));
        assert!(!pack_host_allowed("https://evil.example/x"));
        assert!(!pack_host_allowed("https://cdn.modrinth.com.evil.example/x"));
    }

    #[tokio::test]
    async fn existing_files_are_skipped_without_any_request() {
        let dir = std::env::temp_dir().join(format!("gn-dl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut jobs = Vec::new();
        for i in 0..400 {
            let dest = dir.join(format!("f{i}.bin"));
            std::fs::write(&dest, vec![7u8; 10]).unwrap();
            // The URL cannot be reached: if any job were downloaded, this test would fail.
            jobs.push(Job { url: "https://unreachable.invalid/x".into(), dest, sha1: Some("0".repeat(40)), size: Some(10) });
        }
        let last = std::sync::atomic::AtomicUsize::new(0);
        let client = reqwest::Client::new();
        download_all(&client, jobs, 8, |p| last.store(p.done * 1000 + p.total, std::sync::atomic::Ordering::Relaxed)).await.unwrap();
        assert_eq!(last.load(std::sync::atomic::Ordering::Relaxed), 400 * 1000 + 400, "progress must end at total/total");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_missing_file_is_still_fetched_and_a_wrong_size_counts_as_missing() {
        let dir = std::env::temp_dir().join(format!("gn-dl2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let wrong = dir.join("wrong.bin");
        std::fs::write(&wrong, b"abc").unwrap();
        // http is refused instantly, which proves a download was attempted without waiting for retries
        let job = Job { url: "http://example.invalid/x".into(), dest: wrong, sha1: None, size: Some(10) };
        assert!(download_all(&reqwest::Client::new(), vec![job], 2, |_| {}).await.is_err(), "a wrong-sized file must be re-downloaded");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sha1_files_matches_single_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!("gn-sha-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..8u8 {
            let p = dir.join(format!("f{i}.bin"));
            std::fs::write(&p, vec![i; 8192 + i as usize]).unwrap();
            paths.push(p);
        }
        let batch1 = sha1_files(paths.clone()).await;
        assert_eq!(batch1.len(), paths.len());
        for (p, (got_p, got_h)) in paths.iter().zip(batch1.iter()) {
            assert_eq!(got_p, p);
            assert_eq!(got_h.as_ref().unwrap(), &sha1_file(p).await.unwrap());
        }
        // Modifying a cached file (>= 4096 bytes) must produce the new SHA-1, not a stale hit.
        let before = batch1[0].1.as_ref().unwrap().clone();
        std::fs::write(&paths[0], vec![99u8; 9000]).unwrap();
        let after = sha1_files(vec![paths[0].clone()]).await.pop().unwrap().1.unwrap();
        assert_ne!(before, after);
        assert_eq!(after, sha1_file(&paths[0]).await.unwrap());
        // Same-size in-place overwrite right after hashing must also return the new SHA-1.
        let before_same = batch1[1].1.as_ref().unwrap().clone();
        let len_same = std::fs::metadata(&paths[1]).unwrap().len() as usize;
        std::fs::write(&paths[1], vec![42u8; len_same]).unwrap();
        let after_same = sha1_files(vec![paths[1].clone()]).await.pop().unwrap().1.unwrap();
        assert_ne!(before_same, after_same);
        assert_eq!(after_same, sha1_file(&paths[1]).await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    #[ignore = "benchmark: prints timings"]
    async fn bench_prevalidation_old_vs_new() {
        let dir = std::env::temp_dir().join(format!("gn-bench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jobs: Vec<Job> = (0..4000)
            .map(|i| {
                let dest = dir.join(format!("f{i}.bin"));
                std::fs::write(&dest, vec![1u8; 2048]).unwrap();
                Job { url: "https://unreachable.invalid/x".into(), dest, sha1: Some("0".repeat(40)), size: Some(2048) }
            })
            .collect();
        let client = reqwest::Client::new();
        // old behaviour: every job goes through download_one at concurrency 8
        let t = std::time::Instant::now();
        let mut results = stream::iter(jobs.clone()).map(|j| { let c = client.clone(); async move { download_one(&c, &j).await } }).buffer_unordered(8);
        while let Some(r) = results.next().await {
            r.unwrap();
        }
        let old = t.elapsed();
        let t = std::time::Instant::now();
        download_all(&client, jobs, 8, |_| {}).await.unwrap();
        println!("4000 existing files: old path {old:?}, new path {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(dir);
    }
}
