use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use image::imageops::{blur, FilterType};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use super::state::{push_ui_event, AppState, DecodedCover, DecodedPhoto, PhotoEntry, UiEvent};

pub fn decode_embedded_image(bytes: &[u8]) -> Image {
    if let Ok(dyn_img) = image::load_from_memory(bytes) {
        let rgba = dyn_img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
        return Image::from_rgba8(buf);
    }
    Image::default()
}

pub fn decode_cover_rgba_from_path(path: &Path) -> Option<DecodedCover> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    reader.limits(limits);
    let dyn_img = reader.decode().ok()?;
    let small_img = dyn_img.resize_to_fill(288, 288, FilterType::Triangle);
    let tiny_rgba = image::imageops::resize(&small_img, 48, 48, FilterType::Triangle);
    let small = small_img.to_rgba8();
    let (cw, ch) = small.dimensions();
    let (mut r_sum, mut g_sum, mut b_sum, mut cnt) = (0u64, 0u64, 0u64, 0u64);
    for px in tiny_rgba.pixels() {
        r_sum += px[0] as u64;
        g_sum += px[1] as u64;
        b_sum += px[2] as u64;
        cnt += 1;
    }
    let avg = if cnt > 0 {
        ((r_sum / cnt) as u8, (g_sum / cnt) as u8, (b_sum / cnt) as u8)
    } else {
        (110, 62, 130)
    };
    let blurred = blur(&tiny_rgba, 5.5);
    let (bw, bh) = blurred.dimensions();

    Some(DecodedCover {
        cover_rgba: small.into_raw(),
        cover_w: cw,
        cover_h: ch,
        backdrop_rgba: blurred.into_raw(),
        backdrop_w: bw,
        backdrop_h: bh,
        accent: avg,
    })
}

pub fn decode_fullres_rgba_from_path(path: &Path) -> Option<DecodedPhoto> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    reader.limits(limits);
    let dyn_img = reader.decode().ok()?;
    let (w, h) = (dyn_img.width(), dyn_img.height());
    let final_img = if w > 2048 || h > 2048 {
        dyn_img.resize(2048, 2048, FilterType::Lanczos3).to_rgba8()
    } else {
        dyn_img.to_rgba8()
    };
    let (fw, fh) = final_img.dimensions();
    Some(DecodedPhoto {
        rgba: final_img.into_raw(),
        width: fw,
        height: fh,
    })
}

pub fn decoded_cover_to_slint(d: DecodedCover) -> (Image, Image, (u8, u8, u8)) {
    let cov_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&d.cover_rgba, d.cover_w, d.cover_h);
    let bd_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&d.backdrop_rgba, d.backdrop_w, d.backdrop_h);
    (Image::from_rgba8(cov_buf), Image::from_rgba8(bd_buf), d.accent)
}

pub fn decoded_photo_to_slint(d: DecodedPhoto) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&d.rgba, d.width, d.height);
    Image::from_rgba8(buf)
}

pub struct ImageCache {
    entries: HashMap<String, (Image, Image, (u8, u8, u8))>,
    order: VecDeque<String>,
    pub inflight: HashMap<String, Instant>,
    max_entries: usize,
}

impl ImageCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashMap::new(),
            max_entries: 64,
        }
    }

    pub fn get(&self, key: &str) -> Option<&(Image, Image, (u8, u8, u8))> {
        self.entries.get(key)
    }

    pub fn touch(&mut self, key: &str) {
        if self.entries.contains_key(key) {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
            self.order.push_back(key.to_string());
        }
    }

    pub fn insert(&mut self, key: String, val: (Image, Image, (u8, u8, u8))) {
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, val);
        while self.entries.len() > self.max_entries {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
    }

    pub fn is_inflight(&mut self, key: &str) -> bool {
        if let Some(started) = self.inflight.get(key) {
            if started.elapsed() < Duration::from_secs(30) {
                return true;
            }
            self.inflight.remove(key);
        }
        false
    }

    pub fn shrink_for_tray(&mut self, keep_key: Option<&str>) {
        if let Some(kk) = keep_key {
            if let Some(val) = self.entries.remove(kk) {
                self.entries.clear();
                self.order.clear();
                self.entries.insert(kk.to_string(), val);
                self.order.push_back(kk.to_string());
            } else {
                self.entries.clear();
                self.order.clear();
            }
        } else {
            self.entries.clear();
            self.order.clear();
        }
        self.inflight.clear();
        self.entries.shrink_to_fit();
        self.order.shrink_to_fit();
        self.inflight.shrink_to_fit();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.inflight.clear();
    }
}

pub fn load_fullres_photo_async(state: &AppState, entry: PhotoEntry, photo_gen: u64) {
    let client = state.sources.clone();
    let cache = state.cache.clone();
    state.rt.spawn(async move {
        let path = client
            .fetch_fullres_photo(&cache, &entry.key, &entry.orig_url, &entry.fallback_url)
            .await;
        let decoded = match path.clone() {
            Some(p) => tokio::task::spawn_blocking(move || decode_fullres_rgba_from_path(&p))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        push_ui_event(UiEvent::FullresPhotoLoaded {
            key: entry.key,
            photo_gen,
            decoded,
        });
    });
}

impl AppState {
    pub fn queue_cover_key(&mut self, key: String, url: String, out: &mut Vec<(String, String)>) {
        if key.is_empty() || self.images.get(&key).is_some() || self.images.is_inflight(&key) {
            return;
        }
        let cached_path = self.cache.cover_path(&key);
        if cached_path.exists() {
            self.images.inflight.insert(key.clone(), Instant::now());
            let k = key;
            let p = cached_path;
            let covers_dir = self.cache.covers_dir.clone();
            self.rt.spawn_blocking(move || {
                let decoded = decode_cover_rgba_from_path(&p);
                let out_path = if decoded.is_some() {
                    Some(p)
                } else {
                    if p.starts_with(&covers_dir) {
                        let _ = fs::remove_file(&p);
                    }
                    None
                };
                push_ui_event(UiEvent::CoverLoaded {
                    key: k,
                    decoded,
                    path: out_path,
                });
            });
            return;
        }
        if !url.is_empty() {
            self.images.inflight.insert(key.clone(), Instant::now());
            out.push((key, url));
        }
    }

    pub fn ensure_covers_loaded(&mut self) {
        if self.window_hidden {
            return;
        }
        let mut to_fetch = Vec::new();
        let mut candidates: Vec<(String, String)> = Vec::new();

        let ctx_raw = self.active_playlist_keys();
        let locked_history = self.is_history_locked_ctx() && !ctx_raw.is_empty();
        let ctx_keys = if !locked_history && ctx_raw.len() <= 1 && !self.wave_keys.is_empty() {
            self.wave_keys.clone()
        } else if ctx_raw.is_empty() {
            self.wave_keys.clone()
        } else {
            ctx_raw
        };
        let cur_ctx_pos = self
            .current_key
            .as_deref()
            .and_then(|ck| ctx_keys.iter().position(|k| k == ck))
            .unwrap_or(0);
        let queue_keys: Vec<String> = (1..=10)
            .filter_map(|offset| {
                if ctx_keys.len() <= 1 || offset >= ctx_keys.len() {
                    None
                } else {
                    Some(ctx_keys[(cur_ctx_pos + offset) % ctx_keys.len()].clone())
                }
            })
            .collect();

        let base_keys: Vec<String> = self
            .current_key
            .iter()
            .cloned()
            .chain(self.preview_lyrics_track_key.iter().cloned())
            .chain(queue_keys)
            .chain(self.wave_keys.iter().take(10).cloned())
            .chain(self.search_result_keys.iter().take(20).cloned())
            .collect();
        for key in base_keys {
            if let Some(t) = self.tracks.get(&key) {
                let (disp, spoofed) = self.sources.display_track(t);
                candidates.push((key.clone(), t.artwork_url.clone()));
                if spoofed && !disp.artwork_url.is_empty() {
                    candidates.push((format!("fck_{}", key), disp.artwork_url));
                }
            }
        }

        match self.active_page {
            2 => {
                for key in self
                    .db
                    .recent_listened_keys(40)
                    .into_iter()
                    .chain(self.db.recent_search_played_keys(40))
                {
                    if let Some(t) = self.tracks.get(&key) {
                        let (disp, spoofed) = self.sources.display_track(t);
                        candidates.push((key.clone(), t.artwork_url.clone()));
                        if spoofed && !disp.artwork_url.is_empty() {
                            candidates.push((format!("fck_{}", key), disp.artwork_url));
                        }
                    }
                }
            }
            3 => {
                let take_n = if self.saved_show_all { 40 } else { 20 };
                let liked: Vec<_> = self
                    .sorted_liked_tracks()
                    .into_iter()
                    .take(take_n)
                    .cloned()
                    .collect();
                for t in liked {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
            }
            4 => {
                let disliked: Vec<_> = self
                    .tracks
                    .values()
                    .filter(|t| t.disliked)
                    .take(40)
                    .cloned()
                    .collect();
                for t in disliked {
                    candidates.push((t.key, t.artwork_url));
                }
            }
            7 => {
                if !self.artist_page.artist_id.is_empty() && !self.artist_page.cover_url.is_empty() {
                    candidates.push((
                        format!("art_{}", self.artist_page.artist_id),
                        self.artist_page.cover_url.clone(),
                    ));
                }
                let t_list: Vec<_> = self.artist_page.top_tracks.iter().take(50).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
                let r_list: Vec<(String, String)> = self
                    .artist_page
                    .releases
                    .iter()
                    .take(40)
                    .map(|r| (format!("rel_{}", r.album_id), r.artwork_url.clone()))
                    .collect();
                candidates.extend(r_list);
            }
            8 => {
                if !self.album_page.album_id.is_empty() && !self.album_page.artwork_url.is_empty() {
                    candidates.push((
                        format!("rel_{}", self.album_page.album_id),
                        self.album_page.artwork_url.clone(),
                    ));
                }
                let t_list: Vec<_> = self.album_page.tracks.iter().take(60).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    candidates.push((t.key.clone(), t.artwork_url.clone()));
                    if spoofed && !disp.artwork_url.is_empty() {
                        candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    }
                }
            }
            9 => {
                let loc: Vec<_> = self
                    .tracks
                    .values()
                    .filter(|t| t.local_path.is_some())
                    .take(60)
                    .cloned()
                    .collect();
                for t in loc {
                    candidates.push((t.key, t.artwork_url));
                }
            }
            _ => {}
        }

        let mut seen_ck = HashSet::new();
        let mut touch_order: Vec<String> = Vec::with_capacity(candidates.len());
        for (ck, curl) in candidates {
            if seen_ck.insert(ck.clone()) {
                touch_order.push(ck.clone());
                self.queue_cover_key(ck, curl, &mut to_fetch);
            }
        }
        for ck in touch_order.into_iter().rev() {
            self.images.touch(&ck);
        }

        if to_fetch.is_empty() {
            return;
        }
        let client = self.sources.clone();
        let cache = self.cache.clone();
        for (k, url) in to_fetch {
            let cl = client.clone();
            let ca = cache.clone();
            self.rt.spawn(async move {
                let saved = cl.fetch_and_cache_cover(&ca, &k, &url).await;
                let decoded = match saved.clone() {
                    Some(p) => tokio::task::spawn_blocking(move || decode_cover_rgba_from_path(&p))
                        .await
                        .ok()
                        .flatten(),
                    None => None,
                };
                push_ui_event(UiEvent::CoverLoaded {
                    key: k,
                    decoded,
                    path: saved,
                });
            });
        }
    }
}
