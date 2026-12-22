use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use image::imageops::FilterType;
use reqwest::Client;
use serde_json::Value;

use crate::cache::DiskCache;
use crate::fckcensor::{fetch_and_parse, FckCensorData};
use crate::models::{
    artist_names_norm, canonical_pair_key, dedup_rank, is_wave_track_allowed, Track,
};
use crate::yandex::{parse_track, verify_token, AccountInfo, ResolvedStream, TokenCheckError, YandexClient, NO_TOKEN_MESSAGE};

#[derive(Clone)]
pub struct SourceClient {
    http: Client,
    media: Client,
    yandex: YandexClient,
    fck: Arc<RwLock<FckCensorData>>,
    fck_enabled: Arc<AtomicBool>,
    rotor_last_ids: Arc<Mutex<HashMap<String, String>>>,
    rotor_batch_ids: Arc<Mutex<HashMap<String, String>>>,
    cover_sem: Arc<tokio::sync::Semaphore>,
}

impl SourceClient {
    pub fn new(token: Option<String>) -> Self {
        let http = Client::builder()
            .user_agent("FckYandex/3.1.1 (Windows desktop player)")
            .pool_max_idle_per_host(6)
            .pool_idle_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(7))
            .build()
            .expect("reqwest client init");
        let media = Client::builder()
            .user_agent("FckYandex/3.1.1 (Windows desktop player)")
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest media client init");
        Self {
            yandex: YandexClient::new(http.clone(), token),
            http,
            media,
            fck: Arc::new(RwLock::new(FckCensorData::default())),
            fck_enabled: Arc::new(AtomicBool::new(true)),
            rotor_last_ids: Arc::new(Mutex::new(HashMap::new())),
            rotor_batch_ids: Arc::new(Mutex::new(HashMap::new())),
            cover_sem: Arc::new(tokio::sync::Semaphore::new(6)),
        }
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn media_http(&self) -> &Client {
        &self.media
    }

    pub fn yandex(&self) -> &YandexClient {
        &self.yandex
    }

    pub fn set_token(&self, token: Option<String>) {
        self.yandex.set_token(token);
        self.clear_rotor_state();
    }

    pub fn clear_rotor_state(&self) {
        self.rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.rotor_batch_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn has_token(&self) -> bool {
        self.yandex.has_token()
    }

    pub async fn verify_yandex_token(&self, raw_token: &str) -> Result<AccountInfo, TokenCheckError> {
        verify_token(&self.http, raw_token).await
    }

    pub async fn import_playlist(&self, raw_url: &str) -> Result<(String, Vec<Track>), String> {
        self.yandex.fetch_playlist_tracks(raw_url).await
    }

    pub fn set_fck_enabled(&self, enabled: bool) {
        self.fck_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn fck_enabled(&self) -> bool {
        self.fck_enabled.load(Ordering::Relaxed)
    }

    pub fn fck_loaded(&self) -> bool {
        self.fck.read().unwrap_or_else(|e| e.into_inner()).loaded
    }

    pub fn load_fck_cache(&self) -> bool {
        if let Some(data) = FckCensorData::load_from_cache_file() {
            *self.fck.write().unwrap_or_else(|e| e.into_inner()) = data;
            true
        } else {
            false
        }
    }

    pub async fn refresh_fck(&self) -> Result<(), String> {
        let (data, text) = fetch_and_parse(&self.http).await?;
        FckCensorData::save_to_cache_file(&text)?;
        *self.fck.write().unwrap_or_else(|e| e.into_inner()) = data;
        Ok(())
    }

    pub fn fck_status(&self) -> String {
        let data = self.fck.read().unwrap_or_else(|e| e.into_inner());
        if !self.fck_enabled() {
            if data.loaded {
                format!("Выключен · {}", data.status_line())
            } else {
                "Выключен".to_string()
            }
        } else {
            data.status_line()
        }
    }

    pub fn fck_replacement(&self, track_id: &str) -> Option<String> {
        if !self.fck_enabled() {
            return None;
        }
        self.fck
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .replacement_url(track_id)
    }

    pub fn is_fck_processed(&self, track: &Track) -> bool {
        if !self.fck_enabled() || track.source != "yandex" {
            return false;
        }
        self.fck
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_track_processed(&track.source_id, &track.album_id)
    }

    pub fn display_track(&self, track: &Track) -> (Track, bool) {
        if !self.fck_enabled() || track.source != "yandex" {
            return (track.clone(), false);
        }
        let mut copy = track.clone();
        let data = self.fck.read().unwrap_or_else(|e| e.into_inner());
        if !data.loaded {
            return (copy, false);
        }
        let orig_art = copy.artwork_url.clone();
        data.apply_spoof_to_track(&copy.source_id.clone(), &mut copy);
        let cover_changed = copy.artwork_url != orig_art;
        (copy, cover_changed)
    }

    pub async fn resolve_stream(&self, track_id: &str) -> Result<ResolvedStream, String> {
        self.yandex.resolve_stream(track_id).await
    }

    pub async fn resolve_stream_mp3(&self, track_id: &str) -> Result<ResolvedStream, String> {
        self.yandex.resolve_stream_mp3(track_id).await
    }

    pub fn dedup_tracks(candidates: Vec<Track>) -> Vec<Track> {
        let mut order: Vec<String> = Vec::new();
        let mut best: HashMap<String, Track> = HashMap::new();
        for t in candidates {
            if t.title.trim().is_empty() {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            match best.get(&pk) {
                Some(cur) if dedup_rank(cur) >= dedup_rank(&t) => {}
                Some(_) => {
                    best.insert(pk, t);
                }
                None => {
                    order.push(pk.clone());
                    best.insert(pk, t);
                }
            }
        }
        order.into_iter().filter_map(|pk| best.remove(&pk)).collect()
    }

    pub async fn search(&self, query: &str, local_matches: Vec<Track>) -> Result<Vec<Track>, String> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(local_matches);
        }
        let mut results: Vec<Track> = Vec::new();
        match self.yandex.search_tracks(q).await {
            Ok(mut items) => {
                results.append(&mut items);
                results.extend(local_matches);
            }
            Err(e) => {
                if local_matches.is_empty() {
                    return Err(e);
                }
                results = local_matches;
            }
        }
        Ok(Self::dedup_tracks(results))
    }

    pub fn category_station(category_id: &str) -> &'static str {
        match category_id {
            "pop" => "genre:pop",
            "gaming" => "genre:phonkgenre",
            _ => "user:onyourwave",
        }
    }

    pub async fn send_rotor_feedback(
        &self,
        category_id: &str,
        event_type: &str,
        track_id: Option<&str>,
        played_secs: Option<f32>,
    ) {
        if !self.has_token() {
            return;
        }
        let station = Self::category_station(category_id);
        let bid = self
            .rotor_batch_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(station)
            .cloned();
        let _ = self
            .yandex
            .rotor_feedback(station, bid.as_deref(), event_type, track_id, played_secs)
            .await;
    }

    async fn rotor_station(&self, station: &str, exclude_keys: &HashSet<String>, max_extra: usize) -> Result<Vec<Track>, String> {
        let existing = self
            .rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(station)
            .cloned();
        let mut batch = self.yandex.rotor_tracks(station, existing.as_deref()).await?;
        if let Some(ref bid) = batch.batch_id {
            self.rotor_batch_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(station.to_string(), bid.clone());
        }
        let mut last_cursor = existing;
        for _ in 0..max_extra {
            let Some(last_id) = batch
                .tracks
                .last()
                .map(|t| t.source_id.clone())
                .filter(|id| !id.is_empty())
            else {
                break;
            };
            let changed = last_cursor.as_deref() != Some(last_id.as_str());
            self.rotor_last_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(station.to_string(), last_id.clone());
            last_cursor = Some(last_id.clone());
            let fresh_count = batch
                .tracks
                .iter()
                .filter(|t| !exclude_keys.contains(&t.key))
                .count();
            if fresh_count >= 8 || !changed {
                break;
            }
            if let Ok(next_batch) = self.yandex.rotor_tracks(station, Some(&last_id)).await {
                if let Some(ref bid2) = next_batch.batch_id {
                    self.rotor_batch_ids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(station.to_string(), bid2.clone());
                }
                if next_batch.tracks.is_empty() {
                    break;
                }
                batch.tracks.extend(next_batch.tracks);
            } else {
                break;
            }
        }
        if let Some(last_id) = batch
            .tracks
            .last()
            .map(|t| t.source_id.clone())
            .filter(|id| !id.is_empty())
        {
            self.rotor_last_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(station.to_string(), last_id);
        }
        Ok(batch.tracks)
    }

    fn append_fetched(&self, collected: &mut Vec<Track>, mut items: Vec<Track>) {
        collected.append(&mut items);
    }

    async fn add_station(
        &self,
        collected: &mut Vec<Track>,
        errors: &mut Vec<String>,
        used: &mut Vec<String>,
        station: &str,
        exclude_keys: &HashSet<String>,
        max_extra: usize,
    ) {
        if used.iter().any(|s| s == station) {
            return;
        }
        used.push(station.to_string());
        match self.rotor_station(station, exclude_keys, max_extra).await {
            Ok(items) => self.append_fetched(collected, items),
            Err(e) => errors.push(e),
        }
    }

    pub async fn fetch_wave_category(
        &self,
        category_id: &str,
        genre: &str,
        page: u32,
        seed: u64,
        liked_artist_ids: &[(String, String)],
        liked_genres: &[String],
        blocked_artists: &HashSet<String>,
        exclude_keys: &HashSet<String>,
    ) -> Result<Vec<Track>, String> {
        if category_id == "forgotten" {
            return Ok(Vec::new());
        }
        if !self.has_token() {
            return Err(NO_TOKEN_MESSAGE.to_string());
        }

        let safe_page = page.max(1);
        let mut collected: Vec<Track> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut used: Vec<String> = Vec::new();

        let mut apply_wave_settings = false;
        let (mood_energy, diversity, language) = match category_id {
            "ru-top" => {
                apply_wave_settings = true;
                ("all", "popular", "russian")
            }
            "world-top" => {
                apply_wave_settings = true;
                ("all", "popular", "not-russian")
            }
            "happy" => {
                apply_wave_settings = true;
                ("fun", "default", "any")
            }
            "calm" => {
                apply_wave_settings = true;
                ("calm", "default", "any")
            }
            "energetic" | "gaming" => {
                apply_wave_settings = true;
                ("active", "default", "any")
            }
            "weekly-new" => {
                apply_wave_settings = true;
                ("all", "discover", "any")
            }
            "for-me" => {
                apply_wave_settings = true;
                ("all", "default", "any")
            }
            _ => ("all", "default", "any"),
        };
        if apply_wave_settings {
            let _ = self
                .yandex
                .rotor_settings2("user:onyourwave", mood_energy, diversity, language)
                .await;
        }

        let extra_rounds = if safe_page <= 1 { 0 } else { 1 };
        match category_id {
            "ru-top" => {
                if safe_page <= 1 {
                    used.push("user:onyourwave".to_string());
                    let (chart_res, wave_res) = tokio::join!(
                        self.yandex.chart_tracks("RU"),
                        self.rotor_station("user:onyourwave", exclude_keys, 0)
                    );
                    match chart_res {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                    match wave_res {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                } else {
                    self.add_station(&mut collected, &mut errors, &mut used, "user:onyourwave", exclude_keys, extra_rounds)
                        .await;
                }
                let fresh_cnt = collected.iter().filter(|t| !exclude_keys.contains(&t.key)).count();
                if fresh_cnt < 8 {
                    used.push("genre:rusrap".to_string());
                    used.push("genre:ruspop".to_string());
                    let (r1, r2) = tokio::join!(
                        self.rotor_station("genre:rusrap", exclude_keys, 0),
                        self.rotor_station("genre:ruspop", exclude_keys, 0)
                    );
                    if let Ok(items) = r1 { self.append_fetched(&mut collected, items); }
                    if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
                }
            }
            "world-top" => {
                if safe_page <= 1 {
                    used.push("user:onyourwave".to_string());
                    let (chart_res, wave_res) = tokio::join!(
                        self.yandex.chart_tracks("US"),
                        self.rotor_station("user:onyourwave", exclude_keys, 0)
                    );
                    match chart_res {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                    match wave_res {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                } else {
                    self.add_station(&mut collected, &mut errors, &mut used, "user:onyourwave", exclude_keys, extra_rounds)
                        .await;
                }
                let fresh_cnt = collected.iter().filter(|t| !exclude_keys.contains(&t.key)).count();
                if fresh_cnt < 8 {
                    self.add_station(&mut collected, &mut errors, &mut used, "genre:pop", exclude_keys, 0)
                        .await;
                }
            }
            "happy" => {
                used.push("user:onyourwave".to_string());
                used.push("mood:happy".to_string());
                let (r1, r2) = tokio::join!(
                    self.rotor_station("user:onyourwave", exclude_keys, extra_rounds),
                    self.rotor_station("mood:happy", exclude_keys, 0)
                );
                match r1 {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
                if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
            }
            "calm" => {
                used.push("user:onyourwave".to_string());
                used.push("mood:calm".to_string());
                let (r1, r2) = tokio::join!(
                    self.rotor_station("user:onyourwave", exclude_keys, extra_rounds),
                    self.rotor_station("mood:calm", exclude_keys, 0)
                );
                match r1 {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
                if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
            }
            "gaming" => {
                used.push("genre:phonkgenre".to_string());
                used.push("user:onyourwave".to_string());
                let (r1, r2) = tokio::join!(
                    self.rotor_station("genre:phonkgenre", exclude_keys, extra_rounds),
                    self.rotor_station("user:onyourwave", exclude_keys, 0)
                );
                match r1 {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
                if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
            }
            "weekly-new" => {
                used.push("user:onyourwave".to_string());
                let (ids_res, wave_res) = tokio::join!(
                    self.yandex.new_release_album_ids("RU"),
                    self.rotor_station("user:onyourwave", exclude_keys, 0)
                );
                if let Ok(ids) = ids_res {
                    let offset = ((safe_page - 1) as usize) * 3;
                    let batch_ids: Vec<String> = ids.into_iter().skip(offset).take(3).collect();
                    let f0 = async {
                        match batch_ids.first() {
                            Some(id) => self.yandex.album_with_tracks_raw(id).await.ok(),
                            None => None,
                        }
                    };
                    let f1 = async {
                        match batch_ids.get(1) {
                            Some(id) => self.yandex.album_with_tracks_raw(id).await.ok(),
                            None => None,
                        }
                    };
                    let f2 = async {
                        match batch_ids.get(2) {
                            Some(id) => self.yandex.album_with_tracks_raw(id).await.ok(),
                            None => None,
                        }
                    };
                    let (a0, a1, a2) = tokio::join!(f0, f1, f2);
                    for v in [a0, a1, a2].into_iter().flatten() {
                        self.append_fetched(&mut collected, parse_album_volumes(&v));
                    }
                }
                match wave_res {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
            }
            "pop" => {
                used.push("genre:pop".to_string());
                used.push("genre:ruspop".to_string());
                let (r1, r2) = tokio::join!(
                    self.rotor_station("genre:pop", exclude_keys, extra_rounds),
                    self.rotor_station("genre:ruspop", exclude_keys, 0)
                );
                match r1 {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
                if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
            }
            "energetic" => {
                used.push("user:onyourwave".to_string());
                used.push("mood:energetic".to_string());
                let (r1, r2) = tokio::join!(
                    self.rotor_station("user:onyourwave", exclude_keys, extra_rounds),
                    self.rotor_station("mood:energetic", exclude_keys, 0)
                );
                match r1 {
                    Ok(items) => self.append_fetched(&mut collected, items),
                    Err(e) => errors.push(e),
                }
                if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
            }
            "for-me" | _ => {
                used.push("user:onyourwave".to_string());
                if !liked_artist_ids.is_empty() {
                    let idx = (seed as usize + safe_page as usize) % liked_artist_ids.len();
                    let (aid, _) = &liked_artist_ids[idx];
                    let art_station = format!("artist:{}", aid);
                    used.push(art_station.clone());
                    let (r1, r2) = tokio::join!(
                        self.rotor_station("user:onyourwave", exclude_keys, extra_rounds),
                        self.rotor_station(&art_station, exclude_keys, 0)
                    );
                    match r1 {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                    if let Ok(items) = r2 { self.append_fetched(&mut collected, items); }
                } else {
                    match self.rotor_station("user:onyourwave", exclude_keys, extra_rounds).await {
                        Ok(items) => self.append_fetched(&mut collected, items),
                        Err(e) => errors.push(e),
                    }
                }
            }
        }
        if safe_page <= 1 {
            let bg_self = self.clone();
            let bg_cat = category_id.to_string();
            tokio::spawn(async move {
                bg_self.send_rotor_feedback(&bg_cat, "radioStarted", None, None).await;
            });
        }

        if let Some(station) = genre_to_station(genre) {
            if category_id == "gaming" || station != "genre:phonkgenre" {
                self.add_station(&mut collected, &mut errors, &mut used, station, exclude_keys, 0)
                    .await;
            }
        }

        if category_id == "for-me" && genre.trim() == "Все жанры" && !liked_genres.is_empty() && collected.len() < 10 {
            let gi = (seed as usize + safe_page as usize) % liked_genres.len();
            if let Some(station) = genre_to_station(&liked_genres[gi]) {
                if station != "genre:phonkgenre" {
                    self.add_station(&mut collected, &mut errors, &mut used, station, exclude_keys, 0)
                        .await;
                }
            }
        }

        let is_blocked_artist = |t: &Track| -> bool {
            artist_names_norm(&t.artist)
                .iter()
                .any(|a| blocked_artists.contains(a))
        };

        let mut dedup = Self::dedup_tracks(collected);
        dedup.retain(|t| {
            (t.source == "yandex" || t.local_path.is_some())
                && is_wave_track_allowed(t, category_id)
                && !is_blocked_artist(t)
        });
        let fresh_after_dedup = dedup.iter().filter(|t| !exclude_keys.contains(&t.key)).count();
        if fresh_after_dedup < 5 && !used.iter().any(|s| s == "user:onyourwave") {
            self.add_station(&mut dedup, &mut errors, &mut used, "user:onyourwave", exclude_keys, 0)
                .await;
            dedup = Self::dedup_tracks(dedup);
            dedup.retain(|t| {
                (t.source == "yandex" || t.local_path.is_some())
                    && is_wave_track_allowed(t, category_id)
                    && !is_blocked_artist(t)
            });
        }
        let unseen: Vec<Track> = dedup
            .iter()
            .filter(|t| !exclude_keys.contains(&t.key))
            .cloned()
            .collect();
        let result = if !unseen.is_empty() { unseen } else { dedup };
        if result.is_empty() && !errors.is_empty() {
            return Err(errors.join(" · "));
        }
        Ok(result)
    }

    pub async fn fetch_and_cache_cover(
        &self,
        cache: &DiskCache,
        track_key: &str,
        url: &str,
    ) -> Option<PathBuf> {
        let dest = cache.cover_path(track_key);
        if dest.exists() {
            if fs::metadata(&dest).map(|m| m.len() > 256).unwrap_or(false) {
                return Some(dest);
            }
            let _ = fs::remove_file(&dest);
        }
        if url.is_empty() {
            return None;
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            let local = PathBuf::from(url);
            return if local.exists() { Some(local) } else { None };
        }
        let _permit = self.cover_sem.acquire().await.ok()?;
        let mut bytes_opt = None;
        for attempt in 0..2 {
            let req = tokio::time::timeout(Duration::from_secs(10), self.http.get(url).send()).await;
            if let Ok(Ok(resp)) = req {
                if resp.status().is_success() {
                    if let Ok(Ok(b)) = tokio::time::timeout(Duration::from_secs(10), resp.bytes()).await {
                        if b.len() > 128 {
                            bytes_opt = Some(b);
                            break;
                        }
                    }
                }
            }
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }
        let bytes = bytes_opt?;
        let dest_bg = dest.clone();
        static COVER_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = COVER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(4096);
            limits.max_image_height = Some(4096);
            limits.max_alloc = Some(64 * 1024 * 1024);
            let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .ok()?;
            reader.limits(limits);
            let img = reader.decode().ok()?;
            let resized = img.resize_to_fill(512, 512, FilterType::Triangle);
            let tmp = dest_bg.with_extension(format!("jpg.{}.{}.tmp", std::process::id(), seq));
            if resized.save_with_format(&tmp, image::ImageFormat::Jpeg).is_ok() {
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    #[link(name = "kernel32")]
                    unsafe extern "system" {
                        fn MoveFileExW(
                            lp_existing_file_name: *const u16,
                            lp_new_file_name: *const u16,
                            dw_flags: u32,
                        ) -> i32;
                    }
                    let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                    let dst_w: Vec<u16> = dest_bg.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0x1 | 0x8) != 0 };
                    if ok {
                        return Some(dest_bg);
                    }
                    let _ = fs::remove_file(&tmp);
                    None
                }
                #[cfg(not(windows))]
                {
                    if fs::rename(&tmp, &dest_bg).is_ok() {
                        Some(dest_bg)
                    } else {
                        let _ = fs::remove_file(&tmp);
                        None
                    }
                }
            } else {
                let _ = fs::remove_file(&tmp);
                None
            }
        })
        .await
        .ok()
        .flatten()
    }
}

fn parse_album_volumes(val: &Value) -> Vec<Track> {
    let mut out = Vec::new();
    if let Some(vols) = val.get("volumes").and_then(|v| v.as_array()) {
        for vol in vols {
            if let Some(tracks) = vol.as_array() {
                for t in tracks {
                    if let Some(parsed) = parse_track(t) {
                        out.push(parsed);
                    }
                }
            }
        }
    }
    out
}

pub fn genre_to_station(genre: &str) -> Option<&'static str> {
    let low = genre.trim().to_lowercase();
    match low.as_str() {
        "фонк" | "phonk" => Some("genre:phonkgenre"),
        "электроника" | "electronic" => Some("genre:electronics"),
        "пост-панк" | "пост панк" | "post-punk" | "postpunk" => Some("genre:postpunk"),
        "эмбиент" | "ambient" => Some("genre:ambientgenre"),
        "синтвейв" | "synthwave" => Some("genre:synthwave"),
        "рэп" | "rap" => Some("genre:rusrap"),
        "поп" | "pop" => Some("genre:pop"),
        "рок" | "rock" => Some("genre:rock"),
        "джаз" | "jazz" => Some("genre:jazz"),
        "классика" | "classical" => Some("genre:classical"),
        "метал" | "metal" => Some("genre:metal"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::make_track_key;

    fn mk(id: &str, title: &str, artist: &str, bitrate: i32, lossless: bool) -> Track {
        Track {
            key: make_track_key("yandex", id),
            title: title.into(),
            artist: artist.into(),
            version: String::new(),
            duration_secs: 200,
            source: "yandex".into(),
            source_id: id.into(),
            stream_url: String::new(),
            artwork_url: String::new(),
            page_url: String::new(),
            bitrate_kbps: bitrate,
            codec: "mp3".into(),
            lossless,
            explicit: false,
            cache_allowed: true,
            local_path: None,
            genre: String::new(),
            region: "RU".into(),
            availability: "full".into(),
            release_year: 2024,
            album: String::new(),
            album_type: String::new(),
            label: String::new(),
            artist_id: String::new(),
            album_id: String::new(),
            waveform_48: Vec::new(),
            waveform_76: Vec::new(),
            loudness_gain: 1.0,
            liked: false,
            disliked: false,
            cached: false,
        }
    }

    #[test]
    fn dedup_keeps_highest_rank_single_match() {
        let t1 = mk("1", "Night Drive", "Synth", 128, false);
        let mut t2 = mk("2", "Night Drive", "Synth", 320, false);
        let mut t3 = mk("3", "Night Drive", "Synth", 0, true);
        t2.cached = true;
        t3.cached = false;
        let out = SourceClient::dedup_tracks(vec![t1, t2, t3]);
        assert_eq!(out.len(), 1);
        assert!(out[0].cached);
    }

    #[test]
    fn genre_station_mapping() {
        assert_eq!(genre_to_station("Фонк"), Some("genre:phonkgenre"));
        assert_eq!(genre_to_station("Электроника"), Some("genre:electronics"));
        assert_eq!(genre_to_station("Пост-панк"), Some("genre:postpunk"));
        assert_eq!(genre_to_station("Эмбиент"), Some("genre:ambientgenre"));
        assert_eq!(genre_to_station("Синтвейв"), Some("genre:synthwave"));
        assert_eq!(genre_to_station("Все жанры"), None);
    }
}
