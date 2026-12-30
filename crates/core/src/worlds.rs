use crate::instance;
use crate::paths::Dirs;
use anyhow::Result;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WORLD_SIZE_TTL: Duration = Duration::from_secs(30);

#[derive(Serialize, Clone, Debug)]
pub struct World {
    pub instance_id: String,
    pub folder: String,
    pub modified: u64,
    pub size: u64,
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct SizeKey {
    path: PathBuf,
    level_len: u64,
    level_mtime: u128,
    dir_mtime: u128,
    region_mtime: u128,
    datapacks_mtime: u128,
    nether_mtime: u128,
    end_mtime: u128,
}

fn size_cache() -> &'static Mutex<HashMap<SizeKey, (Instant, u64)>> {
    static CACHE: OnceLock<Mutex<HashMap<SizeKey, (Instant, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// Size of a directory tree, capped on depth and entry count so a hostile save cannot stall the UI.
fn dir_size(path: &std::path::Path, depth: u8, budget: &mut u32) -> u64 {
    if depth > 8 {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0;
    for e in rd.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total += dir_size(&e.path(), depth + 1, budget);
        } else if let Ok(m) = e.metadata() {
            total += m.len();
        }
    }
    total
}

fn world_size_cached(path: &Path, level_meta: Option<&std::fs::Metadata>) -> u64 {
    let level_len = level_meta.map_or(0, std::fs::Metadata::len);
    let level_mtime = level_meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let key = SizeKey {
        path: path.to_path_buf(),
        level_len,
        level_mtime,
        dir_mtime: mtime_nanos(path),
        region_mtime: mtime_nanos(&path.join("region")),
        datapacks_mtime: mtime_nanos(&path.join("datapacks")),
        nether_mtime: mtime_nanos(&path.join("DIM-1/region")),
        end_mtime: mtime_nanos(&path.join("DIM1/region")),
    };
    if let Ok(cache) = size_cache().lock() {
        if let Some(&(at, sz)) = cache.get(&key) {
            if at.elapsed() < WORLD_SIZE_TTL {
                return sz;
            }
        }
    }
    let mut budget = 50_000;
    let sz = dir_size(path, 0, &mut budget);
    if let Ok(mut cache) = size_cache().lock() {
        if cache.len() >= 2048 {
            cache.clear();
        }
        cache.insert(key, (Instant::now(), sz));
    }
    sz
}

pub fn is_world(dir: &std::path::Path) -> bool {
    dir.join("level.dat").is_file()
}

fn collect_world_dirs(saves: &Path, instance_id: &str) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(saves) else { return out };
    for e in rd.flatten().take(500) {
        let p = e.path();
        if !e.file_type().is_ok_and(|t| t.is_dir()) || !is_world(&p) {
            continue;
        }
        out.push((instance_id.to_string(), e.file_name().to_string_lossy().into_owned(), p));
    }
    out
}

fn measure_worlds(entries: Vec<(String, String, PathBuf)>) -> Vec<World> {
    let measure_one = |(instance_id, folder, p): (String, String, PathBuf)| {
        let level_meta = std::fs::metadata(p.join("level.dat")).ok();
        let modified = level_meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let size = world_size_cached(&p, level_meta.as_ref());
        World { instance_id, folder, modified, size }
    };
    if entries.len() < 4 {
        return entries.into_iter().map(measure_one).collect();
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).min(entries.len());
    let chunk = entries.len().div_ceil(workers);
    std::thread::scope(|s| {
        let handles: Vec<_> = entries
            .chunks(chunk)
            .map(|slice| {
                s.spawn(move || slice.iter().cloned().map(measure_one).collect::<Vec<_>>())
            })
            .collect();
        let mut out = Vec::with_capacity(entries.len());
        for h in handles {
            out.extend(h.join().unwrap_or_default());
        }
        out
    })
}

pub async fn list_instance(dirs: &Dirs, id: &str) -> Result<Vec<World>> {
    if !crate::paths::valid_id(id) {
        anyhow::bail!("bad instance id");
    }
    let saves = instance::game_dir(dirs, id).join("saves");
    let id = id.to_string();
    let mut found = tokio::task::spawn_blocking(move || measure_worlds(collect_world_dirs(&saves, &id))).await?;
    found.sort_by_key(|x| std::cmp::Reverse(x.modified));
    Ok(found)
}

pub async fn list(dirs: &Dirs) -> Result<Vec<World>> {
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<World>> {
        let instances = instance::list_sync(&dirs)?;
        let mut entries = Vec::new();
        for inst in instances {
            let saves = instance::game_dir(&dirs, &inst.id).join("saves");
            entries.extend(collect_world_dirs(&saves, &inst.id));
        }
        let mut out = measure_worlds(entries);
        out.sort_by_key(|x| std::cmp::Reverse(x.modified));
        Ok(out)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_detection_and_size() {
        let d = std::env::temp_dir().join(format!("geff-world-{}", std::process::id()));
        std::fs::create_dir_all(d.join("region")).unwrap();
        assert!(!is_world(&d));
        std::fs::write(d.join("level.dat"), [0u8; 10]).unwrap();
        std::fs::write(d.join("region/r.0.0.mca"), [0u8; 90]).unwrap();
        assert!(is_world(&d));
        let mut budget = 100;
        assert_eq!(dir_size(&d, 0, &mut budget), 100);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn size_budget_stops() {
        let d = std::env::temp_dir().join(format!("geff-budget-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..5 {
            std::fs::write(d.join(format!("f{i}")), [0u8; 1]).unwrap();
        }
        let mut budget = 2;
        assert_eq!(dir_size(&d, 0, &mut budget), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
