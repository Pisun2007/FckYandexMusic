use std::collections::HashSet;
use std::time::Duration;

use slint::{Color, ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::models::{
    canonical_pair_key, format_gb, format_time, format_tracks_count, preview_waveform,
    resample_waveform, split_artist_chips, Track,
};
use crate::{ArtistChip, MainWindow, ReleaseItem, TrackItem};

use super::images::decode_embedded_image_max;
use super::state::{AppState, PlaybackContext};
use super::win32::{
    format_monthly_listeners, THEME_BONBON_WEBP, THEME_CARBON_WEBP, THEME_MIDNIGHT_WEBP,
    THEME_NIGHT_WEBP, THEME_SUGAR_WEBP,
};

pub fn show_toast(ui: &MainWindow, timer: &Timer, msg: &str, has_undo: bool) {
    ui.set_toast_text(SharedString::from(msg));
    ui.set_toast_has_undo(has_undo);
    ui.set_toast_visible(true);
    let ui_w = ui.as_weak();
    timer.start(TimerMode::SingleShot, Duration::from_secs(4), move || {
        if let Some(w) = ui_w.upgrade() {
            w.set_toast_visible(false);
        }
    });
}

pub fn release_ui_memory_for_tray(ui: &MainWindow, s: &mut AppState) {
    let keep_key = s.current_track().map(|cur| {
        let (_, cover_spoofed) = s.sources.display_track(cur);
        if cover_spoofed {
            format!("fck_{}", cur.key)
        } else {
            cur.key.clone()
        }
    });
    s.images.shrink_for_tray(keep_key.as_deref());
    s.photo_viewer.cache.clear();
    s.photo_viewer.cache.shrink_to_fit();
    s.photo_viewer.current_image = None;
    s.taste_cache.borrow_mut().take();
    s.artist_page = crate::catalog::ArtistPageData::default();
    s.album_page = crate::catalog::AlbumPageData::default();
    if s.nav_history.len() > 64 {
        let drop_n = s.nav_history.len() - 64;
        s.nav_history.drain(..drop_n);
        s.nav_index = s.nav_index.saturating_sub(drop_n);
    }
    if let Some(cur_pos) = s.current_key.as_deref().and_then(|ck| s.wave_keys.iter().position(|k| k == ck)) {
        if cur_pos > 100 {
            let trim_n = cur_pos - 100;
            let dropped: Vec<String> = s.wave_keys.drain(..trim_n).collect();
            for dk in dropped {
                s.wave_fetched_keys.remove(&dk);
                s.wave_fetched_order.remove(&dk);
            }
        }
    }
    if s.tracks.len() > 500 {
        let mut keep: HashSet<String> = HashSet::with_capacity(
            s.wave_keys.len() + s.history_playlist_keys.len() + s.search_result_keys.len() + 8,
        );
        if let Some(ck) = s.current_key.as_ref() {
            keep.insert(ck.clone());
        }
        for k in &s.wave_keys {
            keep.insert(k.clone());
        }
        for k in &s.history_playlist_keys {
            keep.insert(k.clone());
        }
        for k in &s.search_result_keys {
            keep.insert(k.clone());
        }
        let before = s.tracks.len();
        s.tracks.retain(|k, t| {
            t.liked || t.disliked || t.local_path.is_some() || keep.contains(k)
        });
        if before.saturating_sub(s.tracks.len()) > 64 {
            s.tracks.shrink_to_fit();
        }
    }
    s.karaoke_env_buf.borrow_mut().clear();
    s.karaoke_env_buf.borrow_mut().shrink_to_fit();
    s.artist_chips_cache.borrow_mut().clear();
    s.artist_chips_cache.borrow_mut().shrink_to_fit();
    s.fs_word_row_models.borrow_mut().clear();
    s.fs_word_row_models.borrow_mut().shrink_to_fit();
    s.fs_word_slots.borrow_mut().clear();
    s.fs_word_slots.borrow_mut().shrink_to_fit();
    *s.fs_word_cache_key.borrow_mut() = None;
    s.home_word_row_models.borrow_mut().clear();
    s.home_word_row_models.borrow_mut().shrink_to_fit();
    s.home_word_slots.borrow_mut().clear();
    s.home_word_slots.borrow_mut().shrink_to_fit();
    *s.home_word_cache_key.borrow_mut() = None;
    s.last_ui_bass.set(-1.0);
    s.last_ui_vocal.set(-1.0);
    s.theme_previews_loaded.set(false);

    ui.set_bass_energy(0.0);
    ui.set_vocal_energy(0.0);
    ui.set_karaoke_gap_active(false);
    ui.set_lyrics(ModelRc::default());
    ui.set_fs_lyrics(ModelRc::default());
    ui.set_home_lyrics(ModelRc::default());
    ui.set_plain_lyrics(ModelRc::default());
    ui.set_fs_plain_lyrics(ModelRc::default());
    s.reset_karaoke_caches();
    ui.set_active_word_rows(ModelRc::default());
    ui.set_home_active_word_rows(ModelRc::default());

    ui.set_current_track(TrackItem::default());
    ui.set_fs_track(TrackItem::default());
    ui.set_track_menu_item(TrackItem::default());
    ui.set_track_info_item(TrackItem::default());
    ui.set_backdrop_image(Image::default());
    ui.set_has_backdrop(false);
    ui.set_fs_backdrop_image(Image::default());
    ui.set_fs_has_backdrop(false);
    ui.set_sugar_cloud_bg(Image::default());
    ui.set_theme_preview_bonbon(Image::default());
    ui.set_theme_preview_sugar(Image::default());
    ui.set_theme_preview_night(Image::default());
    ui.set_theme_preview_carbon(Image::default());
    ui.set_theme_preview_midnight(Image::default());
    ui.set_photo_viewer_image(Image::default());
    ui.set_photo_viewer_has_image(false);
    ui.set_fs_is_preview(false);
    ui.set_artist_view_cover(Image::default());
    ui.set_artist_view_has_cover(false);
    ui.set_album_view_cover(Image::default());
    ui.set_album_view_has_cover(false);

    ui.set_upcoming_tracks(ModelRc::default());
    ui.set_saved_left(ModelRc::default());
    ui.set_saved_right(ModelRc::default());
    ui.set_saved_all_tracks(ModelRc::default());
    ui.set_disliked_tracks(ModelRc::default());
    ui.set_search_results(ModelRc::default());
    ui.set_history_listened(ModelRc::default());
    ui.set_history_search_played(ModelRc::default());
    ui.set_local_tracks(ModelRc::default());
    ui.set_artist_view_tracks(ModelRc::default());
    ui.set_artist_view_releases(ModelRc::default());
    ui.set_album_view_tracks(ModelRc::default());

    s.db.shrink_for_tray();
    let db_path = s.db.path().to_path_buf();
    s.rt.spawn_blocking(move || {
        if let Ok(bg_db) = crate::db::Database::open_bg(&db_path) {
            bg_db.checkpoint_wal_passive();
        }
    });
    s.mark_all_dirty();
    s.pending_ui_dirty = true;
}

impl AppState {
    pub fn to_item(&self, t: &Track) -> TrackItem {
        let (disp, cover_spoofed) = self.sources.display_track(t);
        let img_key = if cover_spoofed {
            format!("fck_{}", t.key)
        } else {
            t.key.clone()
        };
        let img_entry = self.images.get(&img_key).or_else(|| self.images.get(&t.key));
        let (has_cover, cover, accent) = match img_entry {
            Some((cov, _, rgb)) => (true, cov.clone(), Color::from_rgb_u8(rgb.0, rgb.1, rgb.2)),
            None => (false, Image::default(), Color::from_rgb_u8(244, 63, 94)),
        };
        let cache_key = (disp.artist.clone(), disp.artist_id.clone());
        let artists = {
            let mut cache = self.artist_chips_cache.borrow_mut();
            if let Some(m) = cache.get(&cache_key) {
                m.clone()
            } else {
                if cache.len() > 1000 {
                    cache.clear();
                }
                let artist_chips: Vec<ArtistChip> = split_artist_chips(&disp.artist, &disp.artist_id)
                    .into_iter()
                    .map(|(name, id, sep)| ArtistChip {
                        name: SharedString::from(name),
                        id: SharedString::from(id),
                        sep: SharedString::from(sep),
                    })
                    .collect();
                let model = ModelRc::new(VecModel::from(artist_chips));
                cache.insert(cache_key, model.clone());
                model
            }
        };
        TrackItem {
            key: SharedString::from(disp.key.as_str()),
            title: SharedString::from(disp.title.as_str()),
            artist: SharedString::from(disp.artist.as_str()),
            artists,
            duration: SharedString::from(if disp.duration_secs > 0 {
                format_time(disp.duration_secs)
            } else {
                "—:—".to_string()
            }),
            duration_secs: disp.duration_secs,
            source: SharedString::from(disp.source.as_str()),
            quality: SharedString::from(if disp.lossless {
                "FLAC".to_string()
            } else if disp.bitrate_kbps > 0 {
                format!("{} kbps", disp.bitrate_kbps)
            } else {
                String::new()
            }),
            cached: disp.cached,
            liked: disp.liked,
            disliked: disp.disliked,
            explicit: disp.explicit,
            fck_replaced: self.sources.is_fck_processed(t),
            genre: SharedString::from(disp.genre.as_str()),
            region: SharedString::from(disp.region.as_str()),
            album: SharedString::from(disp.album.as_str()),
            album_type: SharedString::from(disp.album_type.as_str()),
            label: SharedString::from(disp.label.as_str()),
            release_year: disp.release_year,
            artist_id: SharedString::from(disp.artist_id.as_str()),
            album_id: SharedString::from(disp.album_id.as_str()),
            local_path: SharedString::from(disp.local_path.as_deref().unwrap_or("")),
            codec: SharedString::from(disp.codec.as_str()),
            bitrate_kbps: disp.bitrate_kbps,
            has_cover,
            cover,
            cover_accent: accent,
        }
    }

    pub fn ensure_theme_previews_loaded(&self, ui: &MainWindow) {
        if self.theme_previews_loaded.get() {
            return;
        }
        self.theme_previews_loaded.set(true);
        ui.set_theme_preview_bonbon(decode_embedded_image_max(THEME_BONBON_WEBP, 320, 200));
        ui.set_theme_preview_sugar(decode_embedded_image_max(THEME_SUGAR_WEBP, 320, 200));
        ui.set_theme_preview_night(decode_embedded_image_max(THEME_NIGHT_WEBP, 320, 200));
        ui.set_theme_preview_carbon(decode_embedded_image_max(THEME_CARBON_WEBP, 320, 200));
        ui.set_theme_preview_midnight(decode_embedded_image_max(THEME_MIDNIGHT_WEBP, 320, 200));
    }

    pub fn refresh_cache_ui(&self, ui: &MainWindow) {
        if self.active_page == 6 && self.cache_stats_dirty.get() {
            self.cached_cache_bytes.set(self.cache.total_bytes(&self.db));
            self.cache_stats_dirty.set(false);
        }
        let used = self.cached_cache_bytes.get();
        let limit_gb = self.cache.limit_gb();
        let limit_bytes = self.cache.limit_bytes().max(1);
        let enabled = self.cache.is_enabled();
        let ratio = (used as f64 / limit_bytes as f64).clamp(0.0, 1.0) as f32;
        ui.set_cache_enabled(enabled);
        ui.set_cache_limit_gb(limit_gb as i32);
        ui.set_cache_fill_ratio(if enabled { ratio } else { 0.0 });
        ui.set_cache_usage_label(SharedString::from(if enabled {
            format!("{} / {},00 ГБ", format_gb(used), limit_gb)
        } else {
            format!("Выключен · {}", format_gb(used))
        }));
    }

    pub fn sync_output_devices_ui(&self, ui: &MainWindow) {
        let items: Vec<SharedString> = self
            .output_devices
            .iter()
            .map(|d| SharedString::from(d.as_str()))
            .collect();
        ui.set_output_devices(ModelRc::new(VecModel::from(items)));
        ui.set_active_output_device(SharedString::from(self.active_output_device.as_str()));
    }

    pub fn sync_photo_viewer_ui(&self, ui: &MainWindow) {
        let pv = &self.photo_viewer;
        ui.set_photo_viewer_open(pv.open);
        ui.set_photo_viewer_loading(pv.loading);
        ui.set_photo_viewer_index(pv.index as i32);
        ui.set_photo_viewer_count(pv.entries.len().max(1) as i32);
        ui.set_photo_viewer_caption(SharedString::from(pv.caption.as_str()));
        if let Some(ref img) = pv.current_image {
            ui.set_photo_viewer_has_image(true);
            ui.set_photo_viewer_image(img.clone());
        } else {
            ui.set_photo_viewer_has_image(false);
        }
    }

    pub fn mark_page_dirty(&mut self, page: i32) {
        match page {
            2 => self.dirty.history = true,
            3 => self.dirty.saved = true,
            4 => self.dirty.disliked = true,
            5 => self.dirty.search = true,
            6 => {
                self.dirty.settings = true;
                self.dirty.cache = true;
            }
            7 | 8 => self.dirty.catalog = true,
            9 => self.dirty.local = true,
            _ => {
                self.dirty.current = true;
                self.dirty.queue = true;
            }
        }
    }

    pub fn navigate_to(&mut self, page: i32) {
        if self.active_page == page {
            return;
        }
        if self.active_page == 3 && page != 3 {
            self.saved_session_pinned.clear();
        }
        self.active_page = page;
        if self.nav_index + 1 < self.nav_history.len() {
            self.nav_history.truncate(self.nav_index + 1);
        }
        self.nav_history.push(page);
        if self.nav_history.len() > 64 {
            let drop_n = self.nav_history.len() - 64;
            self.nav_history.drain(..drop_n);
        }
        self.nav_index = self.nav_history.len() - 1;
        self.mark_page_dirty(page);
    }

    pub fn refresh_ui(&self, ui: &MainWindow) {
        let d = self.dirty;
        let all_pages = !d.any();
        ui.set_active_page(self.active_page);

        if d.current || all_pages {
            if let Some(cur) = self.current_track() {
                ui.set_has_current_track(true);
                ui.set_current_track(self.to_item(cur));
                let (_disp, cover_spoofed) = self.sources.display_track(cur);
                let bd_key = if cover_spoofed {
                    format!("fck_{}", cur.key)
                } else {
                    cur.key.clone()
                };
                if let Some((_, bd, _)) = self.images.get(&bd_key).or_else(|| self.images.get(&cur.key)) {
                    ui.set_has_backdrop(true);
                    ui.set_backdrop_image(bd.clone());
                } else {
                    ui.set_has_backdrop(false);
                }
                let wf_len = cur.waveform_48.len();
                if self.last_ui_waveform_key.borrow().as_str() != cur.key.as_str()
                    || self.last_ui_waveform_len.get() != wf_len
                {
                    let (wf64, wf112) = if cur.waveform_48.is_empty() {
                        (preview_waveform(&cur.key, 64), preview_waveform(&cur.key, 112))
                    } else {
                        (
                            resample_waveform(&cur.waveform_48, 64),
                            resample_waveform(&cur.waveform_48, 112),
                        )
                    };
                    ui.set_waveform_bars(ModelRc::new(VecModel::from(wf64)));
                    ui.set_bar_waveform_bars(ModelRc::new(VecModel::from(wf112)));
                    *self.last_ui_waveform_key.borrow_mut() = cur.key.clone();
                    self.last_ui_waveform_len.set(wf_len);
                }
                let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
                let pos_ms = self.audio.position_ms();
                let frac = (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
                self.last_ui_progress.set(frac);
                ui.set_progress(frac);
                let pos_s = (pos_ms / 1000) as i32;
                if self.last_ui_time_secs.get() != pos_s {
                    self.last_ui_time_secs.set(pos_s);
                    ui.set_current_time(SharedString::from(format_time(pos_s)));
                }
            } else {
                ui.set_has_current_track(false);
                ui.set_has_backdrop(false);
                if !self.last_ui_waveform_key.borrow().is_empty() {
                    ui.set_waveform_bars(ModelRc::new(VecModel::from(vec![0.24f32; 64])));
                    ui.set_bar_waveform_bars(ModelRc::new(VecModel::from(vec![0.24f32; 112])));
                    self.last_ui_waveform_key.borrow_mut().clear();
                    self.last_ui_waveform_len.set(0);
                }
                self.last_ui_progress.set(0.0);
                ui.set_progress(0.0);
                if self.last_ui_time_secs.get() != 0 {
                    self.last_ui_time_secs.set(0);
                    ui.set_current_time(SharedString::from("0:00"));
                }
            }
            ui.set_is_playing(self.is_playing);
            ui.set_is_buffering(self.is_buffering);
            ui.set_is_shuffle(self.is_shuffle);
            ui.set_is_repeat(self.is_repeat);
            ui.set_volume(self.volume);
            ui.set_is_muted(self.is_muted);
            ui.set_active_page(self.active_page);
            ui.set_wave_loading(self.wave_loading);
            ui.set_active_wave_id(SharedString::from(self.active_wave_id.as_str()));
            ui.set_active_wave_title(SharedString::from(self.active_wave_title.as_str()));
        }

        if d.settings || all_pages {
            ui.set_fck_enabled(self.fck_enabled);
            ui.set_fck_status(SharedString::from(self.fck_status.as_str()));
            ui.set_fck_busy(self.fck_busy);
            ui.set_hotkeys_strict(self.hotkeys_strict);
            ui.set_genius_token_configured(!self.genius_token.trim().is_empty());
            ui.set_local_tracks_count(self.local_count);
            self.sync_output_devices_ui(ui);
        }

        if d.cache || all_pages {
            self.refresh_cache_ui(ui);
        }

        if d.queue || all_pages {
            let ctx_raw = self.active_playlist_keys();
            let ctx_raw_len = ctx_raw.len();
            let use_wave_q = self.uses_wave_queue(ctx_raw_len);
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
            let ctx_label = match self.playback_ctx {
                PlaybackContext::Wave => {
                    if self.active_wave_id.starts_with("track:") {
                        self.active_wave_title.clone()
                    } else {
                        String::new()
                    }
                }
                PlaybackContext::Saved => "Мне нравится".to_string(),
                PlaybackContext::Album => {
                    if self.album_page.tracks.len() <= 1 {
                        String::new()
                    } else if !self.album_page.title.is_empty() {
                        format!("Альбом · {}", self.album_page.title)
                    } else {
                        "Альбом".to_string()
                    }
                }
                PlaybackContext::Artist => {
                    if !self.artist_page.name.is_empty() {
                        format!("Артист · {}", self.artist_page.name)
                    } else {
                        "Артист".to_string()
                    }
                }
                PlaybackContext::Local => "Локальные песни".to_string(),
                PlaybackContext::HistoryListened => "История".to_string(),
                PlaybackContext::HistorySearch => "История поиска".to_string(),
                PlaybackContext::Search => "Из поиска".to_string(),
            };
            ui.set_playback_ctx_label(SharedString::from(ctx_label.as_str()));
            let is_wave_ctx = use_wave_q;
            let mut seen_upcoming_pairs: HashSet<String> = HashSet::new();
            if let Some(cur_t) = self.current_track() {
                seen_upcoming_pairs.insert(canonical_pair_key(&cur_t.title, &cur_t.artist));
            }
            let cur_k_ref = self.current_key.as_deref();
            let mut upcoming_items: Vec<TrackItem> = Vec::with_capacity(6);
            if ctx_keys.len() > 1 {
                for offset in 1..ctx_keys.len() {
                    if upcoming_items.len() >= 6 {
                        break;
                    }
                    let idx = if is_wave_ctx {
                        let next = cur_ctx_pos + offset;
                        if next >= ctx_keys.len() {
                            break;
                        }
                        next
                    } else {
                        (cur_ctx_pos + offset) % ctx_keys.len()
                    };
                    let k = &ctx_keys[idx];
                    if Some(k.as_str()) == cur_k_ref
                        || (is_wave_ctx && self.wave_played_keys.contains(k))
                    {
                        continue;
                    }
                    if let Some(t) = self.tracks.get(k) {
                        if t.disliked {
                            continue;
                        }
                        let pk = canonical_pair_key(&t.title, &t.artist);
                        if is_wave_ctx && self.wave_played_pairs.contains(&pk) {
                            continue;
                        }
                        if seen_upcoming_pairs.insert(pk) {
                            upcoming_items.push(self.to_item(t));
                        }
                    }
                }
                if is_wave_ctx && upcoming_items.len() < 6 {
                    for k in ctx_keys.iter().take(cur_ctx_pos) {
                        if upcoming_items.len() >= 6 {
                            break;
                        }
                        if Some(k.as_str()) == cur_k_ref || self.wave_played_keys.contains(k) {
                            continue;
                        }
                        if let Some(t) = self.tracks.get(k) {
                            if t.disliked {
                                continue;
                            }
                            let pk = canonical_pair_key(&t.title, &t.artist);
                            if self.wave_played_pairs.contains(&pk) {
                                continue;
                            }
                            if seen_upcoming_pairs.insert(pk) {
                                upcoming_items.push(self.to_item(t));
                            }
                        }
                    }
                }
            }
            ui.set_upcoming_tracks(ModelRc::new(VecModel::from(upcoming_items)));
        }

        let page = self.active_page;
        if (d.saved && page == 3) || all_pages {
            let liked_all = self.sorted_liked_tracks();
            let total_liked = liked_all.iter().filter(|t| t.liked && !t.disliked).count();
            ui.set_liked_total_count(total_liked as i32);
            ui.set_liked_total_label(SharedString::from(format_tracks_count(total_liked)));
            ui.set_saved_show_all(self.saved_show_all);
            if self.saved_show_all {
                let q = self.saved_search_query.trim().to_lowercase();
                let filtered: Vec<&Track> = liked_all
                    .into_iter()
                    .filter(|t| {
                        if q.is_empty() {
                            return true;
                        }
                        let (disp, _) = self.sources.display_track(t);
                        t.title.to_lowercase().contains(&q)
                            || t.artist.to_lowercase().contains(&q)
                            || t.album.to_lowercase().contains(&q)
                            || disp.title.to_lowercase().contains(&q)
                            || disp.artist.to_lowercase().contains(&q)
                    })
                    .collect();
                let has_more = filtered.len() > self.saved_limit;
                ui.set_saved_has_more(has_more);
                let all_items: Vec<TrackItem> = filtered
                    .into_iter()
                    .take(self.saved_limit)
                    .map(|t| self.to_item(t))
                    .collect();
                ui.set_saved_all_tracks(ModelRc::new(VecModel::from(all_items)));
                ui.set_saved_left(ModelRc::default());
                ui.set_saved_right(ModelRc::default());
            } else {
                ui.set_saved_has_more(false);
                let shown_liked: Vec<TrackItem> = liked_all
                    .into_iter()
                    .take(16)
                    .map(|t| self.to_item(t))
                    .collect();
                let split = shown_liked.len().min(8);
                let left = shown_liked[..split].to_vec();
                let right = shown_liked[split..].to_vec();
                ui.set_saved_left(ModelRc::new(VecModel::from(left)));
                ui.set_saved_right(ModelRc::new(VecModel::from(right)));
                ui.set_saved_all_tracks(ModelRc::default());
            }
        }

        if (d.disliked && page == 4) || all_pages {
            let mut disliked_items: Vec<TrackItem> = self
                .tracks
                .values()
                .filter(|t| t.disliked)
                .map(|t| self.to_item(t))
                .collect();
            disliked_items.sort_by(|a, b| a.title.cmp(&b.title));
            ui.set_disliked_tracks(ModelRc::new(VecModel::from(disliked_items)));
            let blocked_items: Vec<SharedString> = self
                .db
                .blocked_artists_list()
                .into_iter()
                .map(SharedString::from)
                .collect();
            ui.set_blocked_artists(ModelRc::new(VecModel::from(blocked_items)));
        }

        if (d.search && page == 5) || all_pages {
            ui.set_searching(self.searching);
            ui.set_search_error(SharedString::from(self.search_error.as_str()));
            let search_all: Vec<&Track> = self
                .search_result_keys
                .iter()
                .filter_map(|k| self.tracks.get(k))
                .filter(|t| !t.disliked)
                .collect();
            let total_search = search_all.len();
            let search_items: Vec<TrackItem> = search_all
                .into_iter()
                .take(self.search_limit)
                .map(|t| self.to_item(t))
                .collect();
            ui.set_search_results(ModelRc::new(VecModel::from(search_items)));
            ui.set_search_has_more(total_search > self.search_limit);
        }

        if (d.history && page == 2) || all_pages {
            let listened_keys = self.db.recent_listened_keys(100);
            let total_hist = listened_keys.len();
            let listened_items: Vec<TrackItem> = listened_keys
                .into_iter()
                .take(self.history_limit)
                .filter_map(|k| self.tracks.get(&k))
                .map(|t| self.to_item(t))
                .collect();
            ui.set_history_listened(ModelRc::new(VecModel::from(listened_items)));
            ui.set_history_has_more(total_hist > self.history_limit);

            let query_items: Vec<SharedString> = self
                .db
                .recent_search_queries(12)
                .into_iter()
                .map(SharedString::from)
                .collect();
            ui.set_history_queries(ModelRc::new(VecModel::from(query_items)));

            let search_played_items: Vec<TrackItem> = self
                .db
                .recent_search_played_keys(100)
                .into_iter()
                .take(self.history_limit)
                .filter_map(|k| self.tracks.get(&k))
                .map(|t| self.to_item(t))
                .collect();
            ui.set_history_search_played(ModelRc::new(VecModel::from(search_played_items)));
        }

        if (d.local && page == 9) || all_pages {
            let mut local_all: Vec<&Track> = self
                .tracks
                .values()
                .filter(|t| t.local_path.is_some())
                .collect();
            local_all.sort_by(|a, b| a.title.cmp(&b.title));
            let total_local = local_all.len();
            let local_items: Vec<TrackItem> = local_all
                .into_iter()
                .take(self.local_limit)
                .map(|t| self.to_item(t))
                .collect();
            ui.set_local_tracks(ModelRc::new(VecModel::from(local_items)));
            ui.set_local_has_more(total_local > self.local_limit);
            ui.set_local_tracks_count(self.local_count);
        }

        if d.lyrics || d.current || all_pages {
            ui.set_lyrics_loading(self.lyrics_loading);
            ui.set_lyrics_status(SharedString::from(self.lyrics_status.as_str()));
            if d.lyrics || all_pages || ui.get_home_karaoke_open() || ui.get_fullscreen_open() {
                self.sync_lyrics_models(ui, d.lyrics || all_pages);
            }
            if let Some(pt) = self
                .preview_lyrics_track_key
                .as_deref()
                .and_then(|pk| self.tracks.get(pk))
            {
                ui.set_fs_is_preview(true);
                ui.set_fs_track(self.to_item(pt));
                let (_disp, cover_spoofed) = self.sources.display_track(pt);
                let bd_key = if cover_spoofed {
                    format!("fck_{}", pt.key)
                } else {
                    pt.key.clone()
                };
                if let Some((_, bd, _)) = self.images.get(&bd_key).or_else(|| self.images.get(&pt.key)) {
                    ui.set_fs_has_backdrop(true);
                    ui.set_fs_backdrop_image(bd.clone());
                } else {
                    ui.set_fs_has_backdrop(false);
                }
                let pwf = if pt.waveform_48.is_empty() {
                    preview_waveform(&pt.key, 48)
                } else {
                    resample_waveform(&pt.waveform_48, 48)
                };
                ui.set_fs_waveform_bars(ModelRc::new(VecModel::from(pwf)));
                ui.set_fs_lyrics_loading(self.preview_lyrics_loading);
                ui.set_fs_lyrics_status(SharedString::from(self.preview_lyrics_status.as_str()));
            } else {
                ui.set_fs_is_preview(false);
                ui.set_fs_track(ui.get_current_track());
                ui.set_fs_has_backdrop(ui.get_has_backdrop());
                ui.set_fs_backdrop_image(ui.get_backdrop_image());
                ui.set_fs_waveform_bars(ui.get_waveform_bars());
                ui.set_fs_lyrics_loading(self.lyrics_loading);
                ui.set_fs_lyrics_status(SharedString::from(self.lyrics_status.as_str()));
            }
        }

        if (d.catalog && matches!(page, 7 | 8)) || all_pages {
            ui.set_artist_view_name(SharedString::from(self.artist_page.name.as_str()));
            ui.set_artist_view_genre(SharedString::from(self.artist_page.genre.as_str()));
            ui.set_artist_view_listeners(SharedString::from(format_monthly_listeners(
                self.artist_page.monthly_listeners,
            )));
            ui.set_artist_view_photo_count(self.artist_page.photo_urls_orig.len() as i32);
            ui.set_artist_view_loading(self.artist_loading);
            ui.set_artist_view_error(SharedString::from(self.artist_error.as_str()));
            let art_ck = format!("art_{}", self.artist_page.artist_id);
            if let Some((cov, _, _)) = self.images.get(&art_ck) {
                ui.set_artist_view_has_cover(true);
                ui.set_artist_view_cover(cov.clone());
            } else if let Some(first_k) = self.artist_page.top_tracks.first().map(|t| &t.key) {
                if let Some((cov, _, _)) = self.images.get(first_k) {
                    ui.set_artist_view_has_cover(true);
                    ui.set_artist_view_cover(cov.clone());
                } else {
                    ui.set_artist_view_has_cover(false);
                }
            } else {
                ui.set_artist_view_has_cover(false);
            }
            let artist_items: Vec<TrackItem> = self
                .artist_page
                .top_tracks
                .iter()
                .map(|t| self.to_item(self.tracks.get(&t.key).unwrap_or(t)))
                .collect();
            ui.set_artist_view_tracks(ModelRc::new(VecModel::from(artist_items)));
            let rel_items: Vec<ReleaseItem> = self
                .artist_page
                .releases
                .iter()
                .map(|r| {
                    let rk = format!("rel_{}", r.album_id);
                    let (hc, cv) = match self.images.get(&rk) {
                        Some((img, _, _)) => (true, img.clone()),
                        None => (false, Image::default()),
                    };
                    ReleaseItem {
                        album_id: SharedString::from(r.album_id.as_str()),
                        title: SharedString::from(r.title.as_str()),
                        artist: SharedString::from(r.artist.as_str()),
                        artist_id: SharedString::from(r.artist_id.as_str()),
                        release_type: SharedString::from(r.release_type.as_str()),
                        year: r.year,
                        track_count: r.track_count,
                        label: SharedString::from(r.label.as_str()),
                        has_cover: hc,
                        cover: cv,
                    }
                })
                .collect();
            ui.set_artist_view_releases(ModelRc::new(VecModel::from(rel_items)));

            ui.set_album_view_title(SharedString::from(self.album_page.title.as_str()));
            ui.set_album_view_artist(SharedString::from(self.album_page.artist.as_str()));
            let alb_chips: Vec<ArtistChip> = split_artist_chips(
                self.album_page.artist.as_str(),
                self.album_page.artist_id.as_str(),
            )
            .into_iter()
            .map(|(name, id, sep)| ArtistChip {
                name: SharedString::from(name),
                id: SharedString::from(id),
                sep: SharedString::from(sep),
            })
            .collect();
            ui.set_album_view_artists(ModelRc::new(VecModel::from(alb_chips)));
            ui.set_album_view_type(SharedString::from(self.album_page.release_type.as_str()));
            ui.set_album_view_year(self.album_page.year);
            ui.set_album_view_track_count(self.album_page.track_count);
            ui.set_album_view_label(SharedString::from(self.album_page.label.as_str()));
            ui.set_album_view_genre(SharedString::from(self.album_page.genre.as_str()));
            ui.set_album_view_loading(self.album_loading);
            ui.set_album_view_error(SharedString::from(self.album_error.as_str()));
            let alb_ck = format!("rel_{}", self.album_page.album_id);
            if let Some((cov, _, _)) = self.images.get(&alb_ck) {
                ui.set_album_view_has_cover(true);
                ui.set_album_view_cover(cov.clone());
            } else {
                ui.set_album_view_has_cover(false);
            }
            let alb_items: Vec<TrackItem> = self
                .album_page
                .tracks
                .iter()
                .map(|t| self.to_item(self.tracks.get(&t.key).unwrap_or(t)))
                .collect();
            ui.set_album_view_tracks(ModelRc::new(VecModel::from(alb_items)));
        }

        if d.photo || all_pages {
            self.sync_photo_viewer_ui(ui);
        }
    }
}
