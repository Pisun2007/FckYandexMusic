use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::db::Database;

pub const DEFAULT_CACHE_LIMIT_GB: u32 = 3;
pub const MIN_CACHE_LIMIT_GB: u32 = 1;
pub const MAX_CACHE_LIMIT_GB: u32 = 10;

#[derive(Clone)]
pub struct DiskCache {
    pub audio_dir: PathBuf,
    pub covers_dir: PathBuf,
    limit_bytes: Arc<AtomicU64>,
    enabled: Arc<AtomicBool>,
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
        self.audio_dir.join(format!("{}.{}", track_key, safe_ext))
    }

    pub fn temp_audio_path(&self, track_key: &str, ext: &str) -> PathBuf {
        let mut p = self.audio_path(track_key, ext);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("track.mp3")
            .to_string();
        p.set_file_name(format!("{}.part", name));
        p
    }

    pub fn cover_path(&self, track_key: &str) -> PathBuf {
        self.covers_dir.join(format!("{}.jpg", track_key))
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

    pub fn evict_lru_to_fit(&self, db: &Database, incoming_bytes: u64) {
        let covers_bytes = dir_size(&self.covers_dir);
        let mut current = db.cache_total_bytes().saturating_add(covers_bytes);
        let target = self.limit_bytes().saturating_sub(incoming_bytes);
        if current <= target {
            return;
        }
        for (key, path_str, size) in db.cache_entries_lru() {
            if current <= target {
                break;
            }
            let _ = fs::remove_file(&path_str);
            db.remove_cache_entry(&key);
            current = current.saturating_sub(size);
        }
    }

    pub fn commit_audio(&self, db: &Database, track_key: &str, final_path: &Path) {
        if !self.is_enabled() {
            let _ = fs::remove_file(final_path);
            return;
        }
        if let Ok(meta) = fs::metadata(final_path) {
            let size = meta.len();
            self.evict_lru_to_fit(db, size);
            db.upsert_cache_entry(track_key, &final_path.to_string_lossy(), size);
        }
    }

    pub fn clear_all(&self, db: &Database) {
        clear_dir(&self.audio_dir);
        clear_dir(&self.covers_dir);
        db.clear_cache_entries();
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
