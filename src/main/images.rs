use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::imageops::{blur, FilterType};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use super::state::{push_ui_event, AppState, DecodedCover, DecodedPhoto, PhotoEntry, PlaybackContext, UiEvent};

pub fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return false;
    };
    let Ok(canon_path) = fs::canonicalize(path) else {
        return false;
    };
    canon_path.starts_with(&canon_dir)
}

pub fn decode_embedded_image_max(bytes: &[u8], max_w: u32, max_h: u32) -> Image {
    if let Ok(dyn_img) = image::load_from_memory(bytes) {
        let resized = if dyn_img.width() > max_w || dyn_img.height() > max_h {
            dyn_img.resize(max_w, max_h, FilterType::Triangle)
        } else {
            dyn_img
        };
        let rgba = resized.to_rgba8();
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
    let small_img = dyn_img.resize_to_fill(224, 224, FilterType::Triangle);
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
    let cover_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&small, cw, ch);
    let backdrop_buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&blurred, bw, bh);

    Some(DecodedCover {
        cover_buf,
        backdrop_buf,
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
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&final_img, fw, fh);
    Some(DecodedPhoto { buf })
}

pub fn decoded_cover_to_slint(d: DecodedCover) -> (Image, Image, (u8, u8, u8)) {
    (Image::from_rgba8(d.cover_buf), Image::from_rgba8(d.backdrop_buf), d.accent)
}

pub fn decoded_photo_to_slint(d: DecodedPhoto) -> Image {
    Image::from_rgba8(d.buf)
}

pub struct ImageCache {
    entries: HashMap<String, (Image, Image, (u8, u8, u8))>,
    order: VecDeque<String>,
    pub inflight: HashMap<String, Instant>,
    pinned: HashSet<String>,
    max_entries: usize,
}

impl ImageCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashMap::new(),
            pinned: HashSet::new(),
            max_entries: 96,
        }
    }

    pub fn set_pinned(&mut self, pins: HashSet<String>) {
        self.pinned = pins;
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
            let evict_pos = self
                .order
                .iter()
                .position(|k| !self.pinned.contains(k))
                .unwrap_or(0);
            if let Some(evicted) = self.order.remove(evict_pos) {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
    }

    pub fn is_inflight(&mut self, key: &str) -> bool {
        if let Some(started) = self.inflight.get(key) {
            if started.elapsed() < Duration::from_secs(60) {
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
        self.pinned.clear();
        self.entries.shrink_to_fit();
        self.order.shrink_to_fit();
        self.inflight.shrink_to_fit();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.inflight.clear();
        self.pinned.clear();
    }
}

pub fn load_fullres_photo_async(state: &AppState, entry: PhotoEntry, photo_gen: u64) {
    let client = state.sources.clone();
    let cache = state.cache.clone();
    let gen_atomic = Arc::clone(&state.photo_viewer.photo_gen_atomic);
    state.rt.spawn(async move {
        if gen_atomic.load(Ordering::SeqCst) != photo_gen {
            return;
        }
        let path = client
            .fetch_fullres_photo(&cache, &entry.key, &entry.orig_url, &entry.fallback_url)
            .await;
        if gen_atomic.load(Ordering::SeqCst) != photo_gen {
            return;
        }
        let decoded = match path.clone() {
            Some(p) => tokio::task::spawn_blocking(move || decode_fullres_rgba_from_path(&p))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if gen_atomic.load(Ordering::SeqCst) != photo_gen {
            return;
        }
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
            let cover_gen_arc = Arc::clone(&self.cover_gen);
            let cover_gen = cover_gen_arc.load(Ordering::SeqCst);
            let sem = Arc::clone(&self.cover_decode_sem);
            self.rt.spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                if cover_gen_arc.load(Ordering::SeqCst) != cover_gen {
                    push_ui_event(UiEvent::CoverLoaded {
                        key: k,
                        cover_gen,
                        decoded: None,
                        path: None,
                    });
                    return;
                }
                let decoded = tokio::task::spawn_blocking(move || {
                    let dec = decode_cover_rgba_from_path(&p);
                    let out_path = if dec.is_some() {
                        Some(p)
                    } else {
                        if is_path_inside_dir(&p, &covers_dir) {
                            let _ = fs::remove_file(&p);
                        }
                        None
                    };
                    (dec, out_path)
                })
                .await
                .ok();
                let (dec, out_path) = decoded.unwrap_or((None, None));
                push_ui_event(UiEvent::CoverLoaded {
                    key: k,
                    cover_gen,
                    decoded: dec,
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
        if self.window_hidden || self.window_minimized || !self.window_focused {
            return;
        }
        let mut to_fetch = Vec::new();
        let mut base_candidates: Vec<(String, String)> = Vec::new();
        let mut page_candidates: Vec<(String, String)> = Vec::new();

        let ctx_raw = self.active_playlist_keys();
        let use_wave_q = self.uses_wave_queue(ctx_raw.len());
        let ctx_keys = if use_wave_q && !self.wave_keys.is_empty() {
            self.wave_keys.clone()
        } else {
            ctx_raw
        };
        let cur_ctx_pos = self
            .current_key
            .as_deref()
            .and_then(|ck| ctx_keys.iter().position(|k| k == ck))
            .unwrap_or(0);
        let queue_keys: Vec<String> = (1..=6)
            .filter_map(|offset| {
                if ctx_keys.len() <= 1 || offset >= ctx_keys.len() {
                    None
                } else {
                    Some(ctx_keys[(cur_ctx_pos + offset) % ctx_keys.len()].clone())
                }
            })
            .collect();

        let mut base_keys: Vec<String> = self
            .current_key
            .iter()
            .cloned()
            .chain(self.preview_lyrics_track_key.iter().cloned())
            .chain(queue_keys)
            .collect();
        if self.active_page == 0 || self.playback_ctx == PlaybackContext::Wave {
            base_keys.extend(self.wave_keys.iter().take(10).cloned());
        }
        if self.active_page == 5 {
            base_keys.extend(self.search_result_keys.iter().take(self.search_limit.min(60)).cloned());
        }
        for key in base_keys {
            if let Some(t) = self.tracks.get(&key) {
                let (disp, spoofed) = self.sources.display_track(t);
                if spoofed && !disp.artwork_url.is_empty() {
                    base_candidates.push((format!("fck_{}", key), disp.artwork_url));
                } else {
                    base_candidates.push((key.clone(), t.artwork_url.clone()));
                }
            }
        }

        let mut pins = HashSet::new();
        if let Some(ck) = &self.current_key {
            pins.insert(ck.clone());
            pins.insert(format!("fck_{}", ck));
        }
        if let Some(pk) = &self.preview_lyrics_track_key {
            pins.insert(pk.clone());
            pins.insert(format!("fck_{}", pk));
        }
        if self.active_page == 7 && !self.artist_page.artist_id.is_empty() {
            pins.insert(format!("art_{}", self.artist_page.artist_id));
        }
        if self.active_page == 8 && !self.album_page.album_id.is_empty() {
            pins.insert(format!("rel_{}", self.album_page.album_id));
        }

        match self.active_page {
            2 => {
                let lim = self.history_limit.min(40);
                for key in self
                    .db
                    .recent_listened_keys(lim)
                    .into_iter()
                    .chain(self.db.recent_search_played_keys(lim))
                {
                    if let Some(t) = self.tracks.get(&key) {
                        let (disp, spoofed) = self.sources.display_track(t);
                        if spoofed && !disp.artwork_url.is_empty() {
                            page_candidates.push((format!("fck_{}", key), disp.artwork_url));
                        } else {
                            page_candidates.push((key.clone(), t.artwork_url.clone()));
                        }
                    }
                }
            }
            3 => {
                let q = self.saved_search_query.trim().to_lowercase();
                let take_n = if self.saved_show_all {
                    self.saved_limit.min(84)
                } else {
                    16
                };
                let liked: Vec<_> = self
                    .sorted_liked_tracks()
                    .into_iter()
                    .filter(|t| {
                        if !self.saved_show_all || q.is_empty() {
                            return true;
                        }
                        let (disp, _) = self.sources.display_track(t);
                        t.title.to_lowercase().contains(&q)
                            || t.artist.to_lowercase().contains(&q)
                            || t.album.to_lowercase().contains(&q)
                            || disp.title.to_lowercase().contains(&q)
                            || disp.artist.to_lowercase().contains(&q)
                    })
                    .take(take_n)
                    .cloned()
                    .collect();
                for t in liked {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    if spoofed && !disp.artwork_url.is_empty() {
                        page_candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    } else {
                        page_candidates.push((t.key.clone(), t.artwork_url.clone()));
                    }
                }
            }
            4 => {
                let mut disliked: Vec<_> = self
                    .tracks
                    .values()
                    .filter(|t| t.disliked)
                    .cloned()
                    .collect();
                disliked.sort_by(|a, b| a.title.cmp(&b.title));
                for t in disliked.into_iter().take(48) {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    if spoofed && !disp.artwork_url.is_empty() {
                        page_candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    } else {
                        page_candidates.push((t.key, t.artwork_url));
                    }
                }
            }
            7 => {
                if !self.artist_page.artist_id.is_empty() && !self.artist_page.cover_url.is_empty() {
                    page_candidates.push((
                        format!("art_{}", self.artist_page.artist_id),
                        self.artist_page.cover_url.clone(),
                    ));
                }
                let t_list: Vec<_> = self.artist_page.top_tracks.iter().take(50).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    if spoofed && !disp.artwork_url.is_empty() {
                        page_candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    } else {
                        page_candidates.push((t.key.clone(), t.artwork_url.clone()));
                    }
                }
                let r_list: Vec<(String, String)> = self
                    .artist_page
                    .releases
                    .iter()
                    .take(36)
                    .map(|r| (format!("rel_{}", r.album_id), r.artwork_url.clone()))
                    .collect();
                page_candidates.extend(r_list);
            }
            8 => {
                if !self.album_page.album_id.is_empty() && !self.album_page.artwork_url.is_empty() {
                    page_candidates.push((
                        format!("rel_{}", self.album_page.album_id),
                        self.album_page.artwork_url.clone(),
                    ));
                }
                let t_list: Vec<_> = self.album_page.tracks.iter().take(60).cloned().collect();
                for t in t_list {
                    let (disp, spoofed) = self.sources.display_track(&t);
                    if spoofed && !disp.artwork_url.is_empty() {
                        page_candidates.push((format!("fck_{}", t.key), disp.artwork_url));
                    } else {
                        page_candidates.push((t.key.clone(), t.artwork_url.clone()));
                    }
                }
            }
            9 => {
                let mut loc: Vec<_> = self
                    .tracks
                    .values()
                    .filter(|t| t.local_path.is_some())
                    .cloned()
                    .collect();
                loc.sort_by(|a, b| a.title.cmp(&b.title));
                for t in loc.into_iter().take(self.local_limit.min(72)) {
                    page_candidates.push((t.key, t.artwork_url));
                }
            }
            _ => {}
        }

        let mut seen_ck = HashSet::new();
        let mut base_touch: Vec<String> = Vec::with_capacity(base_candidates.len());
        let mut page_touch: Vec<String> = Vec::with_capacity(page_candidates.len());
        for (ck, curl) in base_candidates {
            if seen_ck.insert(ck.clone()) {
                base_touch.push(ck.clone());
                self.queue_cover_key(ck, curl, &mut to_fetch);
            }
        }
        for (ck, curl) in page_candidates {
            if seen_ck.insert(ck.clone()) {
                if page_touch.len() < 76 {
                    pins.insert(ck.clone());
                }
                page_touch.push(ck.clone());
                self.queue_cover_key(ck, curl, &mut to_fetch);
            }
        }
        self.images.set_pinned(pins);
        for ck in base_touch.into_iter().rev() {
            self.images.touch(&ck);
        }
        for ck in page_touch.into_iter().rev() {
            self.images.touch(&ck);
        }

        if to_fetch.is_empty() {
            return;
        }
        let client = self.sources.clone();
        let cache = self.cache.clone();
        let cover_gen_arc = Arc::clone(&self.cover_gen);
        let cover_gen = cover_gen_arc.load(Ordering::SeqCst);
        let decode_sem = Arc::clone(&self.cover_decode_sem);
        for (k, url) in to_fetch {
            let cl = client.clone();
            let ca = cache.clone();
            let sem = Arc::clone(&decode_sem);
            let gen_c = Arc::clone(&cover_gen_arc);
            self.rt.spawn(async move {
                if gen_c.load(Ordering::SeqCst) != cover_gen {
                    push_ui_event(UiEvent::CoverLoaded {
                        key: k,
                        cover_gen,
                        decoded: None,
                        path: None,
                    });
                    return;
                }
                let saved = cl.fetch_and_cache_cover(&ca, &k, &url).await;
                if saved.is_some() {
                    ca.maybe_prune_covers();
                }
                if gen_c.load(Ordering::SeqCst) != cover_gen {
                    push_ui_event(UiEvent::CoverLoaded {
                        key: k,
                        cover_gen,
                        decoded: None,
                        path: None,
                    });
                    return;
                }
                let decoded = match saved.clone() {
                    Some(p) => {
                        let _permit = sem.acquire_owned().await.ok();
                        tokio::task::spawn_blocking(move || decode_cover_rgba_from_path(&p))
                            .await
                            .ok()
                            .flatten()
                    }
                    None => None,
                };
                push_ui_event(UiEvent::CoverLoaded {
                    key: k,
                    cover_gen,
                    decoded,
                    path: saved,
                });
            });
        }
    }
}
