use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::db::Database;

pub const DEFAULT_CACHE_LIMIT_GB: u32 = 3;
pub const MIN_CACHE_LIMIT_GB: u32 = 1;
pub const MAX_CACHE_LIMIT_GB: u32 = 10;
const MAX_COVERS_BYTES: u64 = 150 * 1024 * 1024;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct DiskCache {
    pub audio_dir: PathBuf,
    pub covers_dir: PathBuf,
    limit_bytes: Arc<AtomicU64>,
    enabled: Arc<AtomicBool>,
    cover_saves: Arc<AtomicUsize>,
}

pub fn safe_cache_key(track_key: &str) -> String {
    let trimmed = track_key.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 96
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return trimmed.to_string();
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for b in trimmed.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("k_{:016x}", h)
}

impl DiskCache {
    pub fn new(app_data_dir: &Path) -> Self {
        let root = app_data_dir.join("cache");
        let audio_dir = root.join("audio");
        let covers_dir = root.join("covers");
        let _ = fs::create_dir_all(&audio_dir);
        let _ = fs::create_dir_all(&covers_dir);
        Self {
            audio_dir,
            covers_dir,
            limit_bytes: Arc::new(AtomicU64::new(
                (DEFAULT_CACHE_LIMIT_GB as u64) * 1024 * 1024 * 1024,
            )),
            enabled: Arc::new(AtomicBool::new(true)),
            cover_saves: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn maybe_prune_covers(&self) {
        let count = self.cover_saves.fetch_add(1, Ordering::Relaxed) + 1;
        if count % 24 == 0 {
            self.prune_covers_if_needed();
        }
    }

    pub fn set_limit_gb(&self, gb: u32) {
        let clamped = gb.clamp(MIN_CACHE_LIMIT_GB, MAX_CACHE_LIMIT_GB) as u64;
        self.limit_bytes
            .store(clamped * 1024 * 1024 * 1024, Ordering::Relaxed);
    }

    pub fn limit_bytes(&self) -> u64 {
        self.limit_bytes.load(Ordering::Relaxed)
    }

    pub fn limit_gb(&self) -> u32 {
        (self.limit_bytes() / (1024 * 1024 * 1024)) as u32
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn audio_path(&self, track_key: &str, ext: &str) -> PathBuf {
        let safe_ext = match ext.to_ascii_lowercase().as_str() {
            "flac" | "ogg" | "wav" | "m4a" | "aac" => ext.to_ascii_lowercase(),
            _ => "mp3".to_string(),
        };
        let safe_key = safe_cache_key(track_key);
        self.audio_dir.join(format!("{}.{}", safe_key, safe_ext))
    }

    pub fn temp_audio_path(&self, track_key: &str, ext: &str) -> PathBuf {
        let mut p = self.audio_path(track_key, ext);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("track.mp3")
            .to_string();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        p.set_file_name(format!("{}.{}.{}.part", name, std::process::id(), seq));
        p
    }

    pub fn cover_path(&self, track_key: &str) -> PathBuf {
        let safe_key = safe_cache_key(track_key);
        self.covers_dir.join(format!("{}.jpg", safe_key))
    }

    pub fn existing_audio(&self, db: &Database, track_key: &str) -> Option<PathBuf> {
        let p = PathBuf::from(db.get_cache_file(track_key)?);
        if p.exists() && fs::metadata(&p).map(|m| m.len() > 16 * 1024).unwrap_or(false) {
            db.touch_cache_entry(track_key);
            Some(p)
        } else {
            db.remove_cache_entry(track_key);
            None
        }
    }

    pub fn total_bytes(&self, db: &Database) -> u64 {
        let db_bytes = db.cache_total_bytes();
        let covers_bytes = dir_size(&self.covers_dir);
        db_bytes.saturating_add(covers_bytes)
    }

    pub fn evict_lru_to_fit(
        &self,
        db: &Database,
        incoming_bytes: u64,
        keep_key: Option<&str>,
    ) -> Vec<String> {
        let covers_bytes = self.prune_covers_if_needed();
        let mut current = db.cache_total_bytes().saturating_add(covers_bytes);
        let target = self.limit_bytes().saturating_sub(incoming_bytes);
        let mut evicted = Vec::new();
        if current <= target {
            return evicted;
        }
        for (key, path_str, size) in db.cache_entries_lru() {
            if current <= target {
                break;
            }
            if keep_key == Some(key.as_str()) {
                continue;
            }
            match fs::remove_file(&path_str) {
                Ok(()) => {
                    db.remove_cache_entry(&key);
                    current = current.saturating_sub(size);
                    evicted.push(key);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    db.remove_cache_entry(&key);
                    current = current.saturating_sub(size);
                    evicted.push(key);
                }
                Err(_) => {}
            }
        }
        evicted
    }

    pub fn prune_covers_if_needed(&self) -> u64 {
        let Ok(rd) = fs::read_dir(&self.covers_dir) else { return 0 };
        let mut files: Vec<(PathBuf, u64, u64)> = Vec::new();
        let mut total = 0u64;
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let sz = meta.len();
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    total = total.saturating_add(sz);
                    files.push((p, sz, mtime));
                }
            }
        }
        if total <= MAX_COVERS_BYTES {
            return total;
        }
        files.sort_by_key(|(_, _, m)| *m);
        let target = MAX_COVERS_BYTES * 3 / 4;
        for (p, sz, _) in files {
            if total <= target {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(sz);
            }
        }
        total
    }

    pub fn commit_audio(&self, db: &Database, track_key: &str, final_path: &Path) -> Vec<String> {
        if !self.is_enabled() {
            let _ = fs::remove_file(final_path);
            return Vec::new();
        }
        if let Some(old_path) = db.get_cache_file(track_key) {
            if Path::new(&old_path) != final_path {
                let _ = fs::remove_file(&old_path);
            }
        }
        if let Ok(meta) = fs::metadata(final_path) {
            let size = meta.len();
            let evicted = self.evict_lru_to_fit(db, size, Some(track_key));
            db.upsert_cache_entry(track_key, &final_path.to_string_lossy(), size);
            evicted
        } else {
            Vec::new()
        }
    }

    pub fn clear_all(&self, db: &Database) {
        clear_dir(&self.audio_dir);
        clear_dir(&self.covers_dir);
        db.clear_cache_entries();
    }

    pub fn reconcile_audio_cache(&self, db: &Database) {
        let mut valid_paths = std::collections::HashSet::new();
        for (key, path_str, _) in db.cache_entries_lru() {
            let p = PathBuf::from(&path_str);
            if p.exists() {
                valid_paths.insert(p);
            } else {
                db.remove_cache_entry(&key);
            }
        }
        let my_pid = std::process::id().to_string();
        let now = std::time::SystemTime::now();
        if let Ok(rd) = fs::read_dir(&self.audio_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                if p.extension().and_then(|e| e.to_str()) == Some("part") {
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    let from_other_pid = !fname.contains(&format!(".{}.", my_pid));
                    let is_stale = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| now.duration_since(t).ok())
                        .map(|d| d.as_secs() > 3600)
                        .unwrap_or(false);
                    if from_other_pid || is_stale {
                        let _ = fs::remove_file(&p);
                    }
                    continue;
                }
                if !valid_paths.contains(&p) {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut sum = 0u64;
    for entry in rd.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                sum = sum.saturating_add(meta.len());
            }
        }
    }
    sum
}

fn clear_dir(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                let _ = fs::remove_file(p);
            }
        }
    }
}
