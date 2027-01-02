use std::fs;
use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};

use crate::cache::DiskCache;
use crate::lyrics::parse_lrc;
use crate::models::{make_track_key, LyricsPayload, Track};

const AUDIO_EXTS: [&str; 6] = ["mp3", "flac", "ogg", "wav", "m4a", "aac"];

pub fn default_music_folder() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(home).join("Music");
        if p.exists() && p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub fn ensure_default_music_folder() -> Option<PathBuf> {
    let home = std::env::var("USERPROFILE").ok()?;
    let p = PathBuf::from(home).join("Music");
    let _ = fs::create_dir_all(&p);
    Some(p)
}

pub fn read_local_lyrics(audio_path: &Path, duration_secs: i32) -> Option<LyricsPayload> {
    let lrc_path = audio_path.with_extension("lrc");
    if let Ok(raw) = fs::read_to_string(&lrc_path) {
        let lines = parse_lrc(&raw, duration_secs);
        if !lines.is_empty() {
            let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
            return Some(LyricsPayload {
                has_synced: true,
                lines,
                plain_lines,
                word_sync_checked: false,
            });
        }
        let plain: Vec<String> = raw
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if !plain.is_empty() {
            return Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: plain,
                word_sync_checked: false,
            });
        }
    }
    if let Ok(tagged) = Probe::open(audio_path).and_then(|p| p.read()) {
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(raw) = tag.get_string(&ItemKey::Lyrics) {
                let raw = raw.trim();
                if !raw.is_empty() {
                    let lines = parse_lrc(raw, duration_secs);
                    if !lines.is_empty() {
                        let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
                        return Some(LyricsPayload {
                            has_synced: true,
                            lines,
                            plain_lines,
                            word_sync_checked: false,
                        });
                    }
                    let plain: Vec<String> = raw
                        .lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect();
                    if !plain.is_empty() {
                        return Some(LyricsPayload {
                            has_synced: false,
                            lines: Vec::new(),
                            plain_lines: plain,
                            word_sync_checked: false,
                        });
                    }
                }
            }
        }
    }
    None
}

pub struct LocalScanResult {
    pub tracks: Vec<Track>,
    pub accessible_roots: Vec<PathBuf>,
}

pub fn scan_local_folders_checked(folders: &[PathBuf], cache: &DiskCache) -> LocalScanResult {
    let mut tracks = Vec::new();
    let mut accessible_roots = Vec::new();
    for folder in folders {
        if fs::read_dir(folder).is_ok() {
            accessible_roots.push(folder.clone());
            walk_dir(folder, 0, 4, cache, &mut tracks);
        }
    }
    LocalScanResult {
        tracks,
        accessible_roots,
    }
}

fn walk_dir(dir: &Path, depth: usize, max_depth: usize, cache: &DiskCache, out: &mut Vec<Track>) {
    if depth > max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_dir(&path, depth + 1, max_depth, cache, out);
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !AUDIO_EXTS.contains(&ext.as_str()) {
            continue;
        }
        if let Some(track) = read_local_track(&path, &ext, cache) {
            out.push(track);
        }
    }
}

fn read_local_track(path: &Path, ext: &str, cache: &DiskCache) -> Option<Track> {
    let path_str = path.to_string_lossy().to_string();
    let key = make_track_key("local", &path_str);

    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Без названия")
        .to_string();

    let mut title = fallback_title;
    let mut artist = "Локальный файл".to_string();
    let mut album = String::new();
    let mut label = String::new();
    let mut genre = String::new();
    let mut duration_secs = 0i32;
    let mut bitrate_kbps = 0i32;
    let mut release_year = 0i32;
    let mut artwork_url = String::new();

    if let Ok(tagged) = Probe::open(path).and_then(|p| p.read()) {
        let props = tagged.properties();
        duration_secs = props.duration().as_secs() as i32;
        bitrate_kbps = props.audio_bitrate().unwrap_or(0) as i32;

        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(t) = tag.title() {
                if !t.trim().is_empty() {
                    title = t.trim().to_string();
                }
            }
            if let Some(a) = tag.artist() {
                if !a.trim().is_empty() {
                    artist = a.trim().to_string();
                }
            }
            if let Some(al) = tag.album() {
                if !al.trim().is_empty() {
                    album = al.trim().to_string();
                }
            }
            if let Some(pub_lbl) = tag.get_string(&ItemKey::Publisher) {
                if !pub_lbl.trim().is_empty() {
                    label = pub_lbl.trim().to_string();
                }
            }
            if let Some(g) = tag.genre() {
                genre = g.trim().to_string();
            }
            if let Some(y) = tag.year() {
                release_year = y as i32;
            }
            let cover_file = cache.cover_path(&key);
            if !cover_file.exists() {
                let pic = tag
                    .get_picture_type(PictureType::CoverFront)
                    .or_else(|| tag.pictures().first());
                if let Some(p) = pic {
                    let mut limits = image::Limits::default();
                    limits.max_image_width = Some(4096);
                    limits.max_image_height = Some(4096);
                    limits.max_alloc = Some(64 * 1024 * 1024);
                    if let Ok(mut reader) = image::ImageReader::new(std::io::Cursor::new(p.data()))
                        .with_guessed_format()
                    {
                        reader.limits(limits);
                        if let Ok(img) = reader.decode() {
                            let resized = if img.width() > 640 || img.height() > 640 {
                                img.resize(640, 640, FilterType::CatmullRom)
                            } else {
                                img
                            };
                            let mut buf = Vec::new();
                            if resized
                                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
                                .is_ok()
                            {
                                let tmp = cover_file.with_extension(format!("jpg.{}.tmp", std::process::id()));
                                if std::fs::write(&tmp, &buf).is_ok() {
                                    if crate::platform::hotkeys::atomic_replace_file_fast(&tmp, &cover_file) {
                                        cache.maybe_prune_covers();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if cover_file.exists() {
                artwork_url = cover_file.to_string_lossy().to_string();
            }
        }
    }

    let lossless = ext == "flac" || ext == "wav";

    Some(Track {
        key,
        title,
        artist,
        version: String::new(),
        duration_secs,
        source: "local".to_string(),
        source_id: path_str.clone(),
        stream_url: String::new(),
        artwork_url,
        page_url: String::new(),
        bitrate_kbps,
        codec: ext.to_string(),
        lossless,
        explicit: false,
        cache_allowed: false,
        local_path: Some(path_str),
        genre,
        region: "LOCAL".to_string(),
        availability: "local".to_string(),
        release_year,
        album_type: if album.is_empty() { String::new() } else { "Альбом".to_string() },
        album,
        label,
        artist_id: String::new(),
        album_id: String::new(),
        waveform_48: Vec::new(),
        loudness_gain: 1.0,
        liked: false,
        disliked: false,
        cached: false,
    })
}
