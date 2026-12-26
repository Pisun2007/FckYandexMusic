use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;

use crate::cache::DiskCache;
use crate::fckcensor::{fetch_and_parse, FckCensorData};
use crate::hotkeys::atomic_replace_file;
use crate::models::{
    artist_names_norm, canonical_pair_key, dedup_rank, is_wave_track_allowed, Track,
};
use crate::yandex::{
    parse_track, verify_token, AccountInfo, ResolvedStream, TokenCheckError, YandexClient,
    NO_TOKEN_MESSAGE,
};

const MAX_TRACK_ORIGINS: usize = 2000;
const MAX_LISTENER_CACHE: usize = 500;
const MAX_SEED_WAVE_CACHE: usize = 20;
const LISTENER_CACHE_TTL_SECS: u64 = 6 * 3600;
static COVER_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default)]
struct SeedWaveContext {
    artist_id: String,
    monthly_listeners: i64,
    popular_tracks: Vec<Track>,
    similar_artist_ids: Vec<String>,
    extra_tracks_loaded: bool,
}

#[derive(Clone, Debug)]
struct ActiveRotorSession {
    radio_session_id: String,
    batch_id: Option<String>,
    station_fallback: String,
    is_v2: bool,
}

#[derive(Clone, Debug)]
struct TrackRotorOrigin {
    radio_session_id: Option<String>,
    station: String,
    batch_id: Option<String>,
    track_id: String,
    album_id: String,
    is_v2: bool,
}

#[derive(Default)]
struct OriginMap {
    map: HashMap<String, TrackRotorOrigin>,
    order: VecDeque<String>,
}

impl OriginMap {
    fn insert(&mut self, key: String, origin: TrackRotorOrigin) {
        if !self.map.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.map.insert(key, origin);
        while self.order.len() > MAX_TRACK_ORIGINS {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }

    fn get(&self, key: &str) -> Option<TrackRotorOrigin> {
        self.map.get(key).cloned()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

#[derive(Clone)]
pub struct SourceClient {
    http: Client,
    images_http: Client,
    media: Client,
    yandex: YandexClient,
    fck: Arc<RwLock<FckCensorData>>,
    fck_enabled: Arc<AtomicBool>,
    v2_supported: Arc<AtomicBool>,
    sessions: Arc<Mutex<HashMap<String, ActiveRotorSession>>>,
    rotor_last_ids: Arc<Mutex<HashMap<String, String>>>,
    last_station_settings: Arc<Mutex<Option<(String, String, String)>>>,
    track_origins: Arc<Mutex<OriginMap>>,
    artist_listeners_cache: Arc<Mutex<HashMap<String, (i64, std::time::Instant)>>>,
    track_wave_seed_cache: Arc<Mutex<HashMap<String, SeedWaveContext>>>,
    warm_cdn_host: Arc<Mutex<Option<String>>>,
    cover_sem: Arc<tokio::sync::Semaphore>,
}

fn prefer_ipv4_only() -> bool {
    std::net::UdpSocket::bind("[::]:0")
        .and_then(|s| s.connect("[2001:4860:4860::8888]:80"))
        .is_err()
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host_port = rest.split('/').next()?;
    let host = host_port.split(':').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

impl SourceClient {
    pub fn new(token: Option<String>) -> Self {
        let ipv4_only = prefer_ipv4_only();
        let mut hb = Client::builder()
            .user_agent("FckYandex/5.0.0 (Windows desktop player)")
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(5));
        let mut ib = Client::builder()
            .user_agent("FckYandex/5.0.0 (Windows desktop player)")
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(12))
            .connect_timeout(Duration::from_secs(5));
        let mut mb = Client::builder()
            .user_agent("FckYandex/5.0.0 (Windows desktop player)")
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(8));
        if ipv4_only {
            let v4 = std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
            hb = hb.local_address(v4);
            ib = ib.local_address(v4);
            mb = mb.local_address(v4);
        }
        let http = hb.build().expect("reqwest client init");
        let images_http = ib.build().expect("reqwest images client init");
        let media = mb.build().expect("reqwest media client init");
        Self {
            yandex: YandexClient::new(http.clone(), token),
            http,
            images_http,
            media,
            fck: Arc::new(RwLock::new(FckCensorData::default())),
            fck_enabled: Arc::new(AtomicBool::new(true)),
            v2_supported: Arc::new(AtomicBool::new(true)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            rotor_last_ids: Arc::new(Mutex::new(HashMap::new())),
            last_station_settings: Arc::new(Mutex::new(None)),
            track_origins: Arc::new(Mutex::new(OriginMap::default())),
            artist_listeners_cache: Arc::new(Mutex::new(HashMap::new())),
            track_wave_seed_cache: Arc::new(Mutex::new(HashMap::new())),
            warm_cdn_host: Arc::new(Mutex::new(None)),
            cover_sem: Arc::new(tokio::sync::Semaphore::new(6)),
        }
    }

    pub fn record_warm_cdn_host(&self, url: &str) {
        if let Some(h) = extract_url_host(url) {
            *self.warm_cdn_host.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
        }
    }

    fn reorder_stream_urls(&self, mut rs: ResolvedStream) -> ResolvedStream {
        if rs.urls.is_empty() && !rs.url.is_empty() {
            rs.urls.push(rs.url.clone());
        }
        let warm = self
            .warm_cdn_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(wh) = warm {
            if let Some(pos) = rs
                .urls
                .iter()
                .position(|u| extract_url_host(u).as_deref() == Some(wh.as_str()))
            {
                if pos > 0 {
                    let chosen = rs.urls.remove(pos);
                    rs.urls.insert(0, chosen);
                }
                rs.url = rs.urls[0].clone();
            }
        }
        rs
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
        self.v2_supported.store(true, Ordering::Relaxed);
        self.clear_rotor_state();
    }

    pub fn clear_rotor_state(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .last_station_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.track_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.track_wave_seed_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn reset_wave_session(&self, category_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(category_id);
        let station = Self::category_station(category_id);
        self.rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&station);
        if category_id != "gaming" && category_id != "pop" && !category_id.starts_with("track:") {
            self.rotor_last_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove("user:onyourwave");
        }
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
        let text_bg = text;
        let saved = tokio::task::spawn_blocking(move || FckCensorData::save_to_cache_file(&text_bg))
            .await
            .map_err(|e| e.to_string())?;
        saved?;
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
        self.yandex
            .resolve_stream(track_id)
            .await
            .map(|r| self.reorder_stream_urls(r))
    }

    pub async fn resolve_stream_mp3(&self, track_id: &str) -> Result<ResolvedStream, String> {
        self.yandex
            .resolve_stream_mp3(track_id)
            .await
            .map(|r| self.reorder_stream_urls(r))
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

    pub fn category_station(category_id: &str) -> String {
        if let Some(tid) = category_id.strip_prefix("track:") {
            let clean = tid.trim();
            if !clean.is_empty() {
                return format!("track:{}", clean);
            }
        }
        match category_id {
            "pop" => "genre:pop",
            "gaming" => "genre:phonkgenre",
            "happy" => "mood:happy",
            "calm" => "mood:calm",
            "energetic" => "mood:energetic",
            _ => "user:onyourwave",
        }
        .to_string()
    }

    fn category_seeds(
        category_id: &str,
        genre: &str,
        seed: u64,
        liked_artist_ids: &[(String, String)],
    ) -> Vec<String> {
        if let Some(tid) = category_id.strip_prefix("track:") {
            let clean = tid.trim();
            if !clean.is_empty() {
                return vec![format!("track:{}", clean)];
            }
        }
        let mut seeds: Vec<String> = match category_id {
            "ru-top" => vec![
                "user:onyourwave".to_string(),
                "language:russian".to_string(),
                "diversity:popular".to_string(),
            ],
            "world-top" => vec![
                "user:onyourwave".to_string(),
                "language:not-russian".to_string(),
                "diversity:popular".to_string(),
            ],
            "happy" => vec!["user:onyourwave".to_string(), "mood-energy:fun".to_string()],
            "calm" => vec!["user:onyourwave".to_string(), "mood-energy:calm".to_string()],
            "energetic" => vec!["user:onyourwave".to_string(), "mood-energy:active".to_string()],
            "gaming" => vec!["genre:phonkgenre".to_string(), "mood-energy:active".to_string()],
            "weekly-new" => vec![
                "user:onyourwave".to_string(),
                "diversity:discover".to_string(),
            ],
            "pop" => vec!["genre:pop".to_string()],
            _ => {
                if !liked_artist_ids.is_empty() && (seed & 1) == 0 {
                    let idx = (seed as usize) % liked_artist_ids.len();
                    vec![format!("artist:{}", liked_artist_ids[idx].0)]
                } else {
                    vec!["user:onyourwave".to_string()]
                }
            }
        };
        if let Some(st) = genre_to_station(genre) {
            if !seeds.iter().any(|s| s == st) {
                seeds.push(st.to_string());
            }
        }
        seeds
    }

    fn category_settings(category_id: &str) -> Option<(&'static str, &'static str, &'static str)> {
        match category_id {
            "ru-top" => Some(("all", "popular", "russian")),
            "world-top" => Some(("all", "popular", "not-russian")),
            "happy" => Some(("fun", "default", "any")),
            "calm" => Some(("calm", "default", "any")),
            "energetic" | "gaming" => Some(("active", "default", "any")),
            "weekly-new" => Some(("all", "discover", "any")),
            "for-me" => Some(("all", "default", "any")),
            _ => None,
        }
    }

    fn record_origins(
        &self,
        tracks: &[Track],
        radio_session_id: Option<&str>,
        station: &str,
        batch_id: Option<&str>,
        is_v2: bool,
    ) {
        let mut map = self.track_origins.lock().unwrap_or_else(|e| e.into_inner());
        for t in tracks {
            map.insert(
                t.key.clone(),
                TrackRotorOrigin {
                    radio_session_id: radio_session_id.map(|s| s.to_string()),
                    station: station.to_string(),
                    batch_id: batch_id.map(|s| s.to_string()),
                    track_id: t.source_id.clone(),
                    album_id: t.album_id.clone(),
                    is_v2,
                },
            );
        }
    }

    pub async fn send_rotor_feedback(
        &self,
        category_id: &str,
        event_type: &str,
        track_key: Option<&str>,
        track_source_id: Option<&str>,
        album_id: Option<&str>,
        played_secs: Option<f32>,
    ) {
        if !self.has_token() {
            return;
        }
        let origin = track_key.and_then(|k| {
            self.track_origins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(k)
        });
        if let Some(orig) = origin {
            let formatted_tid = if !orig.album_id.is_empty() {
                Some(format!("{}:{}", orig.track_id, orig.album_id))
            } else if !orig.track_id.is_empty() {
                Some(orig.track_id.clone())
            } else {
                None
            };
            if orig.is_v2 {
                if let Some(ref sid) = orig.radio_session_id {
                    let _ = self
                        .yandex
                        .rotor_session_feedback(
                            sid,
                            orig.batch_id.as_deref(),
                            event_type,
                            formatted_tid.as_deref(),
                            played_secs,
                        )
                        .await;
                    return;
                }
            }
            let _ = self
                .yandex
                .rotor_feedback(
                    &orig.station,
                    orig.batch_id.as_deref(),
                    event_type,
                    formatted_tid.as_deref(),
                    played_secs,
                )
                .await;
            return;
        }

        let active_sess = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(category_id)
            .cloned();
        let formatted_tid = match (track_source_id, album_id) {
            (Some(tid), Some(aid)) if !tid.is_empty() && !aid.is_empty() => {
                Some(format!("{}:{}", tid, aid))
            }
            (Some(tid), _) if !tid.is_empty() => Some(tid.to_string()),
            _ => None,
        };
        if let Some(sess) = active_sess {
            if sess.is_v2 {
                let _ = self
                    .yandex
                    .rotor_session_feedback(
                        &sess.radio_session_id,
                        sess.batch_id.as_deref(),
                        event_type,
                        formatted_tid.as_deref(),
                        played_secs,
                    )
                    .await;
                return;
            }
            let _ = self
                .yandex
                .rotor_feedback(
                    &sess.station_fallback,
                    sess.batch_id.as_deref(),
                    event_type,
                    formatted_tid.as_deref(),
                    played_secs,
                )
                .await;
            return;
        }
        let station = Self::category_station(category_id);
        let _ = self
            .yandex
            .rotor_feedback(&station, None, event_type, formatted_tid.as_deref(), played_secs)
            .await;
    }

    async fn rotor_v2_pull(
        &self,
        category_id: &str,
        seeds: &[String],
        recent_queue_ids: &[String],
        is_refill: bool,
    ) -> Result<(Vec<Track>, bool), String> {
        if !self.v2_supported.load(Ordering::Relaxed) {
            return Err("v2 disabled".to_string());
        }
        let existing = if is_refill {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(category_id)
                .cloned()
        } else {
            None
        };
        if let Some(sess) = existing {
            if sess.is_v2 {
                let batch = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.yandex
                        .rotor_session_tracks(&sess.radio_session_id, recent_queue_ids),
                )
                .await
                .map_err(|_| "Rotor v2 timeout".to_string())??;
                let bid = batch.batch_id.clone().or(sess.batch_id.clone());
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        category_id.to_string(),
                        ActiveRotorSession {
                            radio_session_id: sess.radio_session_id.clone(),
                            batch_id: bid.clone(),
                            station_fallback: sess.station_fallback.clone(),
                            is_v2: true,
                        },
                    );
                self.record_origins(
                    &batch.tracks,
                    Some(&sess.radio_session_id),
                    &sess.station_fallback,
                    bid.as_deref(),
                    true,
                );
                return Ok((batch.tracks, false));
            }
        }

        let created = match tokio::time::timeout(
            Duration::from_secs(4),
            self.yandex.rotor_session_new(seeds),
        )
        .await
        {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                let is_unsupported = is_v2_unsupported_err(&e);
                if seeds.len() > 1 || seeds.first().map(|s| s.as_str()) != Some("user:onyourwave") {
                    let fallback_seed = vec![Self::category_station(category_id)];
                    match tokio::time::timeout(
                        Duration::from_secs(4),
                        self.yandex.rotor_session_new(&fallback_seed),
                    )
                    .await
                    {
                        Ok(Ok(b2)) => b2,
                        Ok(Err(e2)) => {
                            if is_unsupported || is_v2_unsupported_err(&e2) {
                                self.v2_supported.store(false, Ordering::Relaxed);
                            }
                            return Err(e2);
                        }
                        Err(_) => return Err("Rotor v2 timeout".to_string()),
                    }
                } else {
                    if is_unsupported {
                        self.v2_supported.store(false, Ordering::Relaxed);
                    }
                    return Err(e);
                }
            }
            Err(_) => return Err("Rotor v2 timeout".to_string()),
        };
        let fallback_station = Self::category_station(category_id);
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                category_id.to_string(),
                ActiveRotorSession {
                    radio_session_id: created.radio_session_id.clone(),
                    batch_id: created.batch_id.clone(),
                    station_fallback: fallback_station.clone(),
                    is_v2: true,
                },
            );
        self.record_origins(
            &created.tracks,
            Some(&created.radio_session_id),
            &fallback_station,
            created.batch_id.as_deref(),
            true,
        );
        Ok((created.tracks, true))
    }

    async fn rotor_station_legacy(
        &self,
        category_id: &str,
        station: &str,
        exclude_keys: &HashSet<String>,
        max_extra: usize,
    ) -> Result<Vec<Track>, String> {
        let existing = self
            .rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(station)
            .cloned();
        let mut batch = self.yandex.rotor_tracks(station, existing.as_deref()).await?;
        let mut last_bid = batch.batch_id.clone();
        self.record_origins(&batch.tracks, None, station, last_bid.as_deref(), false);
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
                    last_bid = Some(bid2.clone());
                }
                if next_batch.tracks.is_empty() {
                    break;
                }
                self.record_origins(&next_batch.tracks, None, station, last_bid.as_deref(), false);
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
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(category_id.to_string())
            .or_insert_with(|| ActiveRotorSession {
                radio_session_id: String::new(),
                batch_id: last_bid,
                station_fallback: station.to_string(),
                is_v2: false,
            });
        Ok(batch.tracks)
    }

    async fn add_legacy_station(
        &self,
        category_id: &str,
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
        match self
            .rotor_station_legacy(category_id, station, exclude_keys, max_extra)
            .await
        {
            Ok(mut items) => collected.append(&mut items),
            Err(e) => errors.push(e),
        }
    }

    fn cached_artist_listeners(&self, artist_id: &str) -> Option<i64> {
        let now = std::time::Instant::now();
        let mut guard = self
            .artist_listeners_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&(cnt, at)) = guard.get(artist_id) {
            if now.saturating_duration_since(at) < Duration::from_secs(LISTENER_CACHE_TTL_SECS) {
                return Some(cnt);
            }
            guard.remove(artist_id);
        }
        None
    }

    fn store_artist_listeners(&self, artist_id: &str, count: i64) {
        if artist_id.is_empty() {
            return;
        }
        let mut guard = self
            .artist_listeners_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_LISTENER_CACHE {
            let now = std::time::Instant::now();
            guard.retain(|_, (_, at)| {
                now.saturating_duration_since(*at) < Duration::from_secs(LISTENER_CACHE_TTL_SECS)
            });
            if guard.len() >= MAX_LISTENER_CACHE {
                let drop_keys: Vec<String> = guard.keys().take(MAX_LISTENER_CACHE / 2).cloned().collect();
                for k in drop_keys {
                    guard.remove(&k);
                }
            }
        }
        guard.insert(artist_id.to_string(), (count.max(0), std::time::Instant::now()));
    }

    async fn fetch_artist_brief_summary(
        &self,
        artist_id: &str,
        timeout_secs: u64,
    ) -> Option<(i64, Vec<Track>, Vec<String>)> {
        let aid = artist_id.trim();
        if aid.is_empty() {
            return None;
        }
        let val = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            self.yandex.artist_raw(aid),
        )
        .await
        .ok()
        .and_then(|r| r.ok())?;
        let listeners = extract_artist_listeners(&val);
        self.store_artist_listeners(aid, listeners);
        let mut popular = Vec::new();
        if let Some(arr) = val.get("popularTracks").and_then(|p| p.as_array()) {
            for item in arr {
                if let Some(mut t) = parse_track(item) {
                    if t.artist_id.is_empty() {
                        t.artist_id = aid.to_string();
                    }
                    popular.push(t);
                }
            }
        }
        let sim_ids = extract_similar_artist_ids(&val);
        Some((listeners, popular, sim_ids))
    }

    async fn fetch_listeners_batch(&self, artist_ids: Vec<String>) -> HashMap<String, i64> {
        let mut out = HashMap::new();
        let mut missing = Vec::new();
        for aid in artist_ids {
            if aid.is_empty() {
                continue;
            }
            if let Some(cnt) = self.cached_artist_listeners(&aid) {
                out.insert(aid, cnt);
            } else if !missing.iter().any(|x: &String| x == &aid) && missing.len() < 8 {
                missing.push(aid);
            }
        }
        if !missing.is_empty() {
            let mut join_set = tokio::task::JoinSet::new();
            for aid in missing {
                let this = self.clone();
                join_set.spawn(async move {
                    let res = this.fetch_artist_brief_summary(&aid, 4).await;
                    (aid, res.map(|(l, _, _)| l))
                });
            }
            while let Some(joined) = join_set.join_next().await {
                if let Ok((aid, Some(cnt))) = joined {
                    out.insert(aid, cnt);
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_track_wave_candidates(
        &self,
        category_id: &str,
        track_seed_id: &str,
        seed_artist_id: Option<&str>,
        seed_artist_name: Option<&str>,
        page: u32,
        seed: u64,
        blocked_artists: &HashSet<String>,
        exclude_keys: &HashSet<String>,
        exclude_pairs: &HashSet<String>,
        session_exclude_keys: &HashSet<String>,
        session_exclude_pairs: &HashSet<String>,
        recent_queue_ids: &[String],
        is_refill: bool,
    ) -> Result<Vec<Track>, String> {
        let safe_page = page.max(1);
        let seeds = vec![format!("track:{}", track_seed_id)];
        let seed_key = format!("yandex:{}", track_seed_id);

        let mut resolved_aid = seed_artist_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if resolved_aid.is_none() {
            if let Some(cached) = self
                .track_wave_seed_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(track_seed_id)
                .cloned()
            {
                if !cached.artist_id.is_empty() {
                    resolved_aid = Some(cached.artist_id);
                }
            }
        }
        if resolved_aid.is_none() {
            if let Some(name) = seed_artist_name.map(str::trim).filter(|s| !s.is_empty()) {
                let primary_name = name.split([',', '&']).next().unwrap_or(name).trim();
                if let Ok(Ok(found)) = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.yandex.search_artists(primary_name),
                )
                .await
                {
                    let needle = primary_name.to_lowercase();
                    resolved_aid = found
                        .iter()
                        .find(|v| {
                            v.get("name")
                                .and_then(|n| n.as_str())
                                .map(|s| s.trim().to_lowercase() == needle)
                                .unwrap_or(false)
                        })
                        .or_else(|| found.first())
                        .and_then(|v| v.get("id"))
                        .and_then(|id| match id {
                            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        });
                }
            }
        }

        let cached_seed_ctx = self
            .track_wave_seed_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(track_seed_id)
            .cloned();

        let need_seed_brief = cached_seed_ctx.is_none() && resolved_aid.is_some();
        let primary_fut = self.rotor_v2_pull(category_id, &seeds, recent_queue_ids, is_refill);
        let track_sim_fut = async {
            if !is_refill {
                tokio::time::timeout(
                    Duration::from_secs(4),
                    self.yandex.track_similar_raw(track_seed_id),
                )
                .await
                .ok()
                .and_then(|r| r.ok())
            } else {
                None
            }
        };
        let seed_brief_fut = async {
            if need_seed_brief {
                if let Some(ref aid) = resolved_aid {
                    self.fetch_artist_brief_summary(aid, 4).await
                } else {
                    None
                }
            } else {
                None
            }
        };

        let (v2_res, track_sim_opt, seed_brief_opt) =
            tokio::join!(primary_fut, track_sim_fut, seed_brief_fut);

        let mut errors = Vec::new();
        let (v2_tracks, started_new_session) = match v2_res {
            Ok((items, is_new)) => (items, is_new),
            Err(e) => {
                errors.push(e);
                (Vec::new(), !is_refill)
            }
        };
        let mut ext_raw = v2_tracks;
        if let Some(sim_val) = track_sim_opt {
            ext_raw.extend(extract_similar_tracks(&sim_val));
        }

        let mut seed_ctx = if let Some(ctx) = cached_seed_ctx {
            ctx
        } else {
            let aid = resolved_aid.clone().unwrap_or_default();
            let (listeners, popular, sim_ids) = seed_brief_opt.unwrap_or_default();
            let mut ctx = SeedWaveContext {
                artist_id: aid.clone(),
                monthly_listeners: listeners,
                popular_tracks: popular,
                similar_artist_ids: sim_ids,
                extra_tracks_loaded: false,
            };
            if ctx.similar_artist_ids.is_empty() && !aid.is_empty() {
                if let Ok(Ok(sv)) = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.yandex.artist_similar_raw(&aid),
                )
                .await
                {
                    ctx.similar_artist_ids = extract_similar_artist_ids(&sv);
                }
            }
            ctx
        };

        let min_listeners = min_listeners_for_seed(seed_ctx.monthly_listeners);
        let seed_aid = seed_ctx.artist_id.clone();

        let sim_batch_ids: Vec<String> = if !seed_ctx.similar_artist_ids.is_empty() {
            let total = seed_ctx.similar_artist_ids.len();
            let take_n = 5usize.min(total);
            let start = if is_refill {
                ((safe_page as usize).saturating_sub(1) * 5) % total
            } else {
                0
            };
            let mut picked = Vec::with_capacity(take_n);
            for i in 0..take_n {
                let id = &seed_ctx.similar_artist_ids[(start + i) % total];
                if id != &seed_aid && !picked.iter().any(|x| x == id) {
                    picked.push(id.clone());
                }
            }
            picked
        } else {
            Vec::new()
        };

        let is_blocked_artist = |t: &Track| -> bool {
            artist_names_norm(&t.artist)
                .iter()
                .any(|a| blocked_artists.contains(a))
        };
        let is_seed_artist_track = |t: &Track| -> bool {
            !seed_aid.is_empty() && t.artist_id == seed_aid
        };

        let mut ext_artist_ids = Vec::new();
        for t in &ext_raw {
            if !t.artist_id.is_empty()
                && t.artist_id != seed_aid
                && !sim_batch_ids.iter().any(|id| id == &t.artist_id)
                && !ext_artist_ids.iter().any(|id: &String| id == &t.artist_id)
                && ext_artist_ids.len() < 8
            {
                ext_artist_ids.push(t.artist_id.clone());
            }
        }

        let sim_futs = async {
            let mut join_set = tokio::task::JoinSet::new();
            for aid in sim_batch_ids {
                let this = self.clone();
                join_set.spawn(async move {
                    let res = this.fetch_artist_brief_summary(&aid, 4).await;
                    (aid, res)
                });
            }
            let mut out = Vec::new();
            while let Some(joined) = join_set.join_next().await {
                if let Ok((aid, Some((listeners, tracks, hops)))) = joined {
                    out.push((aid, listeners, tracks, hops));
                }
            }
            out
        };
        let ext_listeners_fut = self.fetch_listeners_batch(ext_artist_ids);
        let (sim_results, mut listener_map) = tokio::join!(sim_futs, ext_listeners_fut);

        let mut sim_quality_by_artist: Vec<Vec<Track>> = Vec::new();
        let mut sim_low_fallback: Vec<Track> = Vec::new();
        let mut discovered_hops: Vec<String> = Vec::new();

        for (aid, listeners, tracks, hops) in sim_results {
            listener_map.insert(aid.clone(), listeners);
            for h in hops {
                if h != seed_aid
                    && !seed_ctx.similar_artist_ids.iter().any(|x| x == &h)
                    && !discovered_hops.iter().any(|x| x == &h)
                    && seed_ctx.similar_artist_ids.len() + discovered_hops.len() < 40
                {
                    discovered_hops.push(h);
                }
            }
            let mut fresh_tracks = Vec::new();
            let mut cooldown_tracks = Vec::new();
            for t in tracks {
                if t.key == seed_key
                    || t.source_id == track_seed_id
                    || !is_wave_track_allowed(&t, category_id)
                    || is_blocked_artist(&t)
                    || session_exclude_keys.contains(&t.key)
                    || session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
                {
                    continue;
                }
                let in_cd = exclude_keys.contains(&t.key)
                    || exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist));
                if in_cd {
                    cooldown_tracks.push(t);
                } else {
                    fresh_tracks.push(t);
                }
            }
            let top_slice_len = fresh_tracks.len().min(8);
            if top_slice_len > 1 {
                shuffle_seeded(
                    &mut fresh_tracks[..top_slice_len],
                    seed ^ (safe_page as u64).wrapping_mul(0x517C_C1B7),
                );
            }
            let mut chosen = fresh_tracks;
            if chosen.len() < 3 {
                chosen.extend(cooldown_tracks.into_iter().take(3 - chosen.len()));
            }
            chosen.truncate(3);
            if chosen.is_empty() {
                continue;
            }
            if min_listeners == 0 || listeners == 0 || listeners >= min_listeners {
                sim_quality_by_artist.push(chosen);
            } else {
                sim_low_fallback.extend(chosen);
            }
        }
        seed_ctx.similar_artist_ids.extend(discovered_hops);

        let mut seed_candidates = seed_ctx.popular_tracks.clone();
        let mut ext_quality_fresh = Vec::new();
        let mut ext_quality_cd = Vec::new();
        let mut ext_unknown = Vec::new();
        let mut ext_low = Vec::new();

        for t in ext_raw {
            if t.key == seed_key
                || t.source_id == track_seed_id
                || !is_wave_track_allowed(&t, category_id)
                || is_blocked_artist(&t)
                || session_exclude_keys.contains(&t.key)
                || session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
            {
                continue;
            }
            if is_seed_artist_track(&t) {
                seed_candidates.push(t);
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            let in_cd = exclude_keys.contains(&t.key) || exclude_pairs.contains(&pk);
            let known_listeners = listener_map
                .get(&t.artist_id)
                .copied()
                .or_else(|| self.cached_artist_listeners(&t.artist_id));
            match known_listeners {
                Some(cnt) if min_listeners > 0 && cnt > 0 && cnt < min_listeners => {
                    ext_low.push(t);
                }
                Some(_) if !in_cd => ext_quality_fresh.push(t),
                Some(_) => ext_quality_cd.push(t),
                None if min_listeners == 0 && !in_cd => ext_quality_fresh.push(t),
                None if min_listeners == 0 => ext_quality_cd.push(t),
                None => ext_unknown.push(t),
            }
        }

        let seed_cap = if is_refill { 2usize } else { 4usize };
        if !seed_aid.is_empty() && !seed_ctx.extra_tracks_loaded {
            let valid_seed_count = seed_candidates
                .iter()
                .filter(|t| {
                    t.key != seed_key
                        && t.source_id != track_seed_id
                        && is_wave_track_allowed(t, category_id)
                        && !is_blocked_artist(t)
                        && !session_exclude_keys.contains(&t.key)
                        && !session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
                })
                .count();
            if valid_seed_count < seed_cap {
                seed_ctx.extra_tracks_loaded = true;
                if let Ok(Ok(tv)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.yandex.artist_tracks_raw(&seed_aid, 0, 20),
                )
                .await
                {
                    if let Some(arr) = tv.get("tracks").and_then(|x| x.as_array()) {
                        for item in arr {
                            if let Some(mut t) = parse_track(item) {
                                if t.artist_id.is_empty() {
                                    t.artist_id = seed_aid.clone();
                                }
                                seed_ctx.popular_tracks.push(t.clone());
                                seed_candidates.push(t);
                            }
                        }
                    }
                }
            }
        }

        {
            let mut guard = self
                .track_wave_seed_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.len() >= MAX_SEED_WAVE_CACHE && !guard.contains_key(track_seed_id) {
                if let Some(old_k) = guard.keys().next().cloned() {
                    guard.remove(&old_k);
                }
            }
            guard.insert(track_seed_id.to_string(), seed_ctx);
        }

        let seed_dedup = Self::dedup_tracks(seed_candidates);
        let mut seed_fresh = Vec::new();
        let mut seed_cd = Vec::new();
        for t in seed_dedup {
            if t.key == seed_key
                || t.source_id == track_seed_id
                || !is_wave_track_allowed(&t, category_id)
                || is_blocked_artist(&t)
                || session_exclude_keys.contains(&t.key)
                || session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
            {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            if exclude_keys.contains(&t.key) || exclude_pairs.contains(&pk) {
                seed_cd.push(t);
            } else {
                seed_fresh.push(t);
            }
        }
        let sf_len = seed_fresh.len().min(12);
        if sf_len > 1 {
            shuffle_seeded(&mut seed_fresh[..sf_len], seed ^ (safe_page as u64).wrapping_mul(0x85EB_CA6B));
        }
        let sc_len = seed_cd.len().min(10);
        if sc_len > 1 {
            shuffle_seeded(&mut seed_cd[..sc_len], seed ^ (safe_page as u64).wrapping_mul(0xC2B2_AE35));
        }
        let mut seed_picks = Vec::with_capacity(seed_cap);
        for t in seed_fresh.into_iter().chain(seed_cd.into_iter()) {
            if seed_picks.len() >= seed_cap {
                break;
            }
            seed_picks.push(t);
        }

        let mut sim_rr: Vec<Track> = Vec::new();
        let max_round = sim_quality_by_artist.iter().map(|v| v.len()).max().unwrap_or(0);
        for r in 0..max_round {
            for bucket in &sim_quality_by_artist {
                if let Some(t) = bucket.get(r) {
                    sim_rr.push(t.clone());
                }
            }
        }

        let mut seen_keys: HashSet<String> = seed_picks.iter().map(|t| t.key.clone()).collect();
        let mut seen_pairs: HashSet<String> = seed_picks
            .iter()
            .map(|t| canonical_pair_key(&t.title, &t.artist))
            .collect();
        let mut artist_counts: HashMap<String, usize> = HashMap::new();
        let mut other_tracks: Vec<Track> = Vec::new();
        let push_other = |t: Track,
                          seen_keys: &mut HashSet<String>,
                          seen_pairs: &mut HashSet<String>,
                          artist_counts: &mut HashMap<String, usize>,
                          out: &mut Vec<Track>| {
            let pk = canonical_pair_key(&t.title, &t.artist);
            let a_norm = t.artist.split([',', '&']).next().unwrap_or(&t.artist).trim().to_lowercase();
            if seen_keys.contains(&t.key) || seen_pairs.contains(&pk) {
                return;
            }
            let cnt = artist_counts.get(&a_norm).copied().unwrap_or(0);
            if !a_norm.is_empty() && cnt >= 2 {
                return;
            }
            seen_keys.insert(t.key.clone());
            seen_pairs.insert(pk);
            if !a_norm.is_empty() {
                artist_counts.insert(a_norm, cnt + 1);
            }
            out.push(t);
        };

        let primary_interleaved = interleave_tracks(sim_rr, ext_quality_fresh);
        for t in primary_interleaved {
            if other_tracks.len() >= 24 {
                break;
            }
            push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
        }
        if other_tracks.len() < 12 {
            for t in ext_quality_cd {
                if other_tracks.len() >= 20 {
                    break;
                }
                push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
            }
        }
        if other_tracks.len() < 10 {
            for t in ext_unknown.into_iter().chain(sim_low_fallback.into_iter()) {
                if other_tracks.len() >= 18 {
                    break;
                }
                push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
            }
        }
        if other_tracks.len() < 6 {
            for t in ext_low {
                if other_tracks.len() >= 12 {
                    break;
                }
                push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
            }
        }

        if other_tracks.len() + seed_picks.len() < 6 {
            if let Ok(Ok(more_v1)) = tokio::time::timeout(
                Duration::from_secs(4),
                self.rotor_station_legacy(category_id, &format!("track:{}", track_seed_id), exclude_keys, 0),
            )
            .await
            {
                for t in more_v1 {
                    if t.key == seed_key
                        || t.source_id == track_seed_id
                        || !is_wave_track_allowed(&t, category_id)
                        || is_blocked_artist(&t)
                        || session_exclude_keys.contains(&t.key)
                        || session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
                    {
                        continue;
                    }
                    if is_seed_artist_track(&t) {
                        if seed_picks.len() < seed_cap && seen_keys.insert(t.key.clone()) {
                            seed_picks.push(t);
                        }
                        continue;
                    }
                    push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
                }
            }
        }

        let mut final_out = Vec::with_capacity(other_tracks.len() + seed_picks.len());
        let mut s_iter = seed_picks.into_iter();
        let mut o_iter = other_tracks.into_iter();
        let mut step = 0usize;
        let stride = if is_refill { 6usize } else { 5usize };
        loop {
            let take_seed = step % stride == 2;
            if take_seed {
                if let Some(st) = s_iter.next() {
                    final_out.push(st);
                    step += 1;
                    continue;
                }
            }
            match o_iter.next() {
                Some(ot) => {
                    final_out.push(ot);
                    step += 1;
                }
                None => {
                    final_out.extend(s_iter);
                    break;
                }
            }
        }

        if started_new_session {
            let bg_self = self.clone();
            let bg_cat = category_id.to_string();
            tokio::spawn(async move {
                bg_self
                    .send_rotor_feedback(&bg_cat, "radioStarted", None, None, None, None)
                    .await;
            });
        }

        if final_out.is_empty() && !errors.is_empty() {
            return Err(errors.join(" · "));
        }
        Ok(final_out)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_wave_category(
        &self,
        category_id: &str,
        genre: &str,
        page: u32,
        seed: u64,
        seed_artist_id: Option<&str>,
        seed_artist_name: Option<&str>,
        liked_artist_ids: &[(String, String)],
        liked_genres: &[String],
        blocked_artists: &HashSet<String>,
        exclude_keys: &HashSet<String>,
        exclude_pairs: &HashSet<String>,
        session_exclude_keys: &HashSet<String>,
        session_exclude_pairs: &HashSet<String>,
        recent_queue_ids: &[String],
        is_refill: bool,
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

        if !is_refill {
            self.reset_wave_session(category_id);
        }

        let track_seed_id = category_id
            .strip_prefix("track:")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(tid) = track_seed_id {
            return self
                .fetch_track_wave_candidates(
                    category_id,
                    tid,
                    seed_artist_id,
                    seed_artist_name,
                    safe_page,
                    seed,
                    blocked_artists,
                    exclude_keys,
                    exclude_pairs,
                    session_exclude_keys,
                    session_exclude_pairs,
                    recent_queue_ids,
                    is_refill,
                )
                .await;
        }
        let seeds = Self::category_seeds(category_id, genre, seed, liked_artist_ids);
        let need_chart = matches!(category_id, "ru-top" | "world-top") && (!is_refill || safe_page <= 1);
        let chart_region = if category_id == "world-top" { "US" } else { "RU" };
        let need_weekly = category_id == "weekly-new";
        let maybe_for_me_aid = if category_id == "for-me" && !liked_artist_ids.is_empty() {
            let idx = (seed as usize + safe_page as usize) % liked_artist_ids.len();
            Some(liked_artist_ids[idx].0.clone())
        } else {
            None
        };

        let primary_fut = self.rotor_v2_pull(category_id, &seeds, recent_queue_ids, is_refill);
        let chart_fut = async {
            if need_chart {
                tokio::time::timeout(Duration::from_secs(5), self.yandex.chart_tracks(chart_region))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
            } else {
                None
            }
        };
        let weekly_fut = async {
            if !need_weekly {
                return Vec::new();
            }
            let Ok(Ok(mut ids)) = tokio::time::timeout(
                Duration::from_secs(4),
                self.yandex.new_release_album_ids("RU"),
            )
            .await
            else {
                return Vec::new();
            };
            shuffle_seeded(&mut ids, seed ^ (safe_page as u64).wrapping_mul(0x9E37));
            let batch_ids: Vec<String> = ids.into_iter().take(4).collect();
            let f0 = async {
                match batch_ids.first() {
                    Some(id) => tokio::time::timeout(Duration::from_secs(4), self.yandex.album_with_tracks_raw(id)).await.ok().and_then(|r| r.ok()),
                    None => None,
                }
            };
            let f1 = async {
                match batch_ids.get(1) {
                    Some(id) => tokio::time::timeout(Duration::from_secs(4), self.yandex.album_with_tracks_raw(id)).await.ok().and_then(|r| r.ok()),
                    None => None,
                }
            };
            let f2 = async {
                match batch_ids.get(2) {
                    Some(id) => tokio::time::timeout(Duration::from_secs(4), self.yandex.album_with_tracks_raw(id)).await.ok().and_then(|r| r.ok()),
                    None => None,
                }
            };
            let f3 = async {
                match batch_ids.get(3) {
                    Some(id) => tokio::time::timeout(Duration::from_secs(4), self.yandex.album_with_tracks_raw(id)).await.ok().and_then(|r| r.ok()),
                    None => None,
                }
            };
            let (r0, r1, r2, r3) = tokio::join!(f0, f1, f2, f3);
            let mut album_tracks = Vec::new();
            for (i, opt) in [r0, r1, r2, r3].into_iter().enumerate() {
                if let Some(v) = opt {
                    let mut parsed = parse_album_volumes(&v);
                    shuffle_seeded(&mut parsed, seed.wrapping_add(i as u64 * 31));
                    album_tracks.extend(parsed.into_iter().take(2));
                }
            }
            album_tracks
        };
        let similar_fut = async {
            match maybe_for_me_aid.as_deref() {
                Some(aid) => tokio::time::timeout(Duration::from_secs(4), self.yandex.artist_similar_raw(aid))
                    .await
                    .ok()
                    .and_then(|r| r.ok()),
                None => None,
            }
        };

        let (v2_res, chart_opt, weekly_tracks, sim_opt) =
            tokio::join!(primary_fut, chart_fut, weekly_fut, similar_fut);

        let (v2_tracks, started_new_session) = match v2_res {
            Ok((items, is_new)) => (items, is_new),
            Err(e) => {
                errors.push(e);
                (Vec::new(), !is_refill)
            }
        };
        let v2_ok = !v2_tracks.is_empty();
        let v2_len = v2_tracks.len();
        collected.extend(v2_tracks);

        if !v2_ok {
            if let Some((me, div, lang)) = Self::category_settings(category_id) {
                let desired = (me.to_string(), div.to_string(), lang.to_string());
                let needs_settings = !is_refill
                    && *self
                        .last_station_settings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        != Some(desired.clone());
                if needs_settings {
                    let _ = self
                        .yandex
                        .rotor_settings2("user:onyourwave", me, div, lang)
                        .await;
                    *self
                        .last_station_settings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(desired);
                }
            }
            let primary_station = Self::category_station(category_id);
            self.add_legacy_station(
                category_id,
                &mut collected,
                &mut errors,
                &mut used,
                &primary_station,
                exclude_keys,
                0,
            )
            .await;
        }

        match category_id {
            "ru-top" | "world-top" => {
                if let Some(mut chart) = chart_opt {
                    let salt = if category_id == "world-top" { 0xB0B0 } else { 0xA11CE };
                    shuffle_seeded(&mut chart, seed ^ salt);
                    let fresh_chart: Vec<Track> = chart
                        .into_iter()
                        .filter(|t| {
                            !exclude_keys.contains(&t.key)
                                && !exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
                        })
                        .take(12)
                        .collect();
                    collected = interleave_tracks(collected, fresh_chart);
                }
            }
            "weekly-new" => {
                if !weekly_tracks.is_empty() {
                    collected = interleave_tracks(collected, weekly_tracks);
                }
            }
            "for-me" => {
                if collected.len() < 10 {
                    if let Some(sim_val) = sim_opt {
                        let sim_ids = extract_similar_artist_ids(&sim_val);
                        if !sim_ids.is_empty() {
                            let pick = &sim_ids[(seed as usize) % sim_ids.len()];
                            let sim_station = format!("artist:{}", pick);
                            self.add_legacy_station(
                                category_id,
                                &mut collected,
                                &mut errors,
                                &mut used,
                                &sim_station,
                                exclude_keys,
                                0,
                            )
                            .await;
                        }
                    } else if let Some(aid) = maybe_for_me_aid.as_deref() {
                        let art_station = format!("artist:{}", aid);
                        self.add_legacy_station(
                            category_id,
                            &mut collected,
                            &mut errors,
                            &mut used,
                            &art_station,
                            exclude_keys,
                            0,
                        )
                        .await;
                    }
                }
            }
            "happy" if v2_len < 8 => {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    "mood:happy",
                    exclude_keys,
                    0,
                )
                .await;
            }
            "calm" if v2_len < 8 => {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    "mood:calm",
                    exclude_keys,
                    0,
                )
                .await;
            }
            "energetic" if v2_len < 8 => {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    "mood:energetic",
                    exclude_keys,
                    0,
                )
                .await;
            }
            "gaming" if v2_len < 8 => {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    "genre:phonkgenre",
                    exclude_keys,
                    0,
                )
                .await;
            }
            "pop" if v2_len < 8 => {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    "genre:ruspop",
                    exclude_keys,
                    0,
                )
                .await;
            }
            _ => {}
        }

        if started_new_session {
            let bg_self = self.clone();
            let bg_cat = category_id.to_string();
            tokio::spawn(async move {
                bg_self
                    .send_rotor_feedback(&bg_cat, "radioStarted", None, None, None, None)
                    .await;
            });
        }

        if let Some(station) = genre_to_station(genre) {
            if category_id == "gaming" || station != "genre:phonkgenre" {
                self.add_legacy_station(
                    category_id,
                    &mut collected,
                    &mut errors,
                    &mut used,
                    station,
                    exclude_keys,
                    0,
                )
                .await;
            }
        }

        let is_blocked_artist = |t: &Track| -> bool {
            artist_names_norm(&t.artist)
                .iter()
                .any(|a| blocked_artists.contains(a))
        };
        let filter_with = |items: &[Track], ek: &HashSet<String>, ep: &HashSet<String>| -> Vec<Track> {
            let mut dedup = Self::dedup_tracks(items.to_vec());
            dedup.retain(|t| {
                (t.source == "yandex" || t.local_path.is_some())
                    && is_wave_track_allowed(t, category_id)
                    && !is_blocked_artist(t)
                    && !ek.contains(&t.key)
                    && !ep.contains(&canonical_pair_key(&t.title, &t.artist))
            });
            dedup
        };

        let mut raw_pool = collected;
        let mut unseen = filter_with(&raw_pool, exclude_keys, exclude_pairs);
        if unseen.len() < 6 {
            let mut extra = Vec::new();
            let fallback_station: String = if category_id == "for-me" && genre.trim() == "Все жанры" && !liked_genres.is_empty() {
                let gi = (seed as usize + safe_page as usize + 1) % liked_genres.len();
                genre_to_station(&liked_genres[gi]).unwrap_or("user:onyourwave").to_string()
            } else if category_id == "ru-top" {
                "genre:rusrap".to_string()
            } else if category_id == "world-top" {
                "genre:pop".to_string()
            } else {
                "user:onyourwave".to_string()
            };
            let mut pull_queue: Vec<String> = recent_queue_ids.to_vec();
            for t in unseen.iter().rev().take(6) {
                if !pull_queue.contains(&t.source_id) {
                    pull_queue.push(t.source_id.clone());
                }
            }
            if self.v2_supported.load(Ordering::Relaxed) {
                if let Ok(Ok((more_v2, _))) = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.rotor_v2_pull(category_id, &seeds, &pull_queue, true),
                )
                .await
                {
                    extra.extend(more_v2);
                }
            }
            if extra.is_empty() {
                if let Ok(Ok(more_v1)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.rotor_station_legacy(category_id, &fallback_station, exclude_keys, 0),
                )
                .await
                {
                    extra.extend(more_v1);
                }
            }
            if !extra.is_empty() {
                raw_pool.extend(extra);
                unseen = filter_with(&raw_pool, exclude_keys, exclude_pairs);
            }
        }
        if unseen.len() < 6 {
            let alt_stations: [&str; 6] = if category_id == "world-top" {
                ["genre:pop", "genre:hiphop", "genre:rock", "genre:electronics", "genre:indie", "user:onyourwave"]
            } else {
                ["user:onyourwave", "genre:rusrap", "genre:rusrock", "genre:ruspop", "genre:indie", "genre:dance"]
            };
            let start_idx = ((seed as usize).wrapping_add(safe_page as usize)) % alt_stations.len();
            for step in 0..2 {
                if unseen.len() >= 10 {
                    break;
                }
                let st_name = alt_stations[(start_idx + step) % alt_stations.len()];
                if let Ok(Ok(more_alt)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.rotor_station_legacy(category_id, st_name, exclude_keys, 0),
                )
                .await
                {
                    if !more_alt.is_empty() {
                        raw_pool.extend(more_alt);
                        unseen = filter_with(&raw_pool, exclude_keys, exclude_pairs);
                    }
                }
            }
        }
        if unseen.len() < 6 && !raw_pool.is_empty() {
            let relaxed = filter_with(&raw_pool, session_exclude_keys, session_exclude_pairs);
            let mut have_keys: HashSet<String> = unseen.iter().map(|t| t.key.clone()).collect();
            let mut have_pairs: HashSet<String> = unseen
                .iter()
                .map(|t| canonical_pair_key(&t.title, &t.artist))
                .collect();
            for t in relaxed {
                let pk = canonical_pair_key(&t.title, &t.artist);
                if have_keys.insert(t.key.clone()) && have_pairs.insert(pk) {
                    unseen.push(t);
                }
            }
        }

        if unseen.is_empty() && !errors.is_empty() {
            return Err(errors.join(" · "));
        }
        Ok(unseen)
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
            if dest.starts_with(&cache.covers_dir) {
                let _ = fs::remove_file(&dest);
            }
        }
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed.starts_with("https://") {
            let local = PathBuf::from(trimmed);
            if local.exists() && local.starts_with(&cache.covers_dir) {
                return Some(local);
            }
            return None;
        }
        self.download_validated_image(trimmed, &dest, 4096, 64 * 1024 * 1024)
            .await
    }

    pub async fn fetch_fullres_photo(
        &self,
        cache: &DiskCache,
        key: &str,
        orig_url: &str,
        fallback_url: &str,
    ) -> Option<PathBuf> {
        let dest = cache.cover_path(&format!("full_{}", key));
        if dest.exists() {
            if fs::metadata(&dest).map(|m| m.len() > 512).unwrap_or(false) {
                return Some(dest);
            }
            if dest.starts_with(&cache.covers_dir) {
                let _ = fs::remove_file(&dest);
            }
        }
        let orig = orig_url.trim();
        if orig.starts_with("https://") {
            if let Some(p) = self
                .download_validated_image(orig, &dest, 8192, 128 * 1024 * 1024)
                .await
            {
                return Some(p);
            }
        }
        let fb = fallback_url.trim();
        if fb.starts_with("https://") && fb != orig {
            if let Some(p) = self
                .download_validated_image(fb, &dest, 8192, 128 * 1024 * 1024)
                .await
            {
                return Some(p);
            }
        }
        None
    }

    async fn download_validated_image(
        &self,
        url: &str,
        dest: &std::path::Path,
        max_dim: u32,
        max_alloc: u64,
    ) -> Option<PathBuf> {
        let _permit = self.cover_sem.acquire().await.ok()?;
        let mut bytes_opt = None;
        for attempt in 0..2 {
            let req = tokio::time::timeout(Duration::from_secs(10), self.images_http.get(url).send()).await;
            if let Ok(Ok(resp)) = req {
                if resp.status().is_success() {
                    if let Ok(Ok(b)) =
                        tokio::time::timeout(Duration::from_secs(15), resp.bytes()).await
                    {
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
        let dest_bg = dest.to_path_buf();
        let seq = COVER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(max_dim);
            limits.max_image_height = Some(max_dim);
            limits.max_alloc = Some(max_alloc);
            let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .ok()?;
            reader.limits(limits);
            let (w, h) = reader.into_dimensions().ok()?;
            if w == 0 || h == 0 || w > max_dim || h > max_dim {
                return None;
            }
            let tmp = dest_bg.with_extension(format!("img.{}.{}.tmp", std::process::id(), seq));
            if fs::write(&tmp, &bytes).is_ok() {
                if atomic_replace_file(&tmp, &dest_bg) {
                    return Some(dest_bg);
                }
                let _ = fs::remove_file(&tmp);
            }
            None
        })
        .await
        .ok()
        .flatten()
    }
}

fn extract_artist_listeners(val: &Value) -> i64 {
    val.get("stats")
        .and_then(|s| s.get("lastMonthListeners"))
        .and_then(|n| n.as_i64())
        .or_else(|| {
            val.get("artist")
                .and_then(|a| a.get("stats"))
                .and_then(|s| s.get("lastMonthListeners"))
                .and_then(|n| n.as_i64())
        })
        .or_else(|| val.get("lastMonthListeners").and_then(|n| n.as_i64()))
        .unwrap_or(0)
}

fn min_listeners_for_seed(seed_listeners: i64) -> i64 {
    if seed_listeners >= 500_000 {
        25_000
    } else if seed_listeners >= 100_000 {
        10_000
    } else if seed_listeners >= 20_000 {
        3_000
    } else if seed_listeners >= 5_000 {
        1_000
    } else {
        0
    }
}

fn is_v2_unsupported_err(msg: &str) -> bool {
    msg.contains("HTTP 400")
        || msg.contains("HTTP 404")
        || msg.contains("HTTP 405")
        || msg.contains("HTTP 501")
        || msg.contains("radioSessionId")
}

fn shuffle_seeded<T>(items: &mut [T], seed: u64) {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    for i in (1..items.len()).rev() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (state as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn interleave_tracks(a: Vec<Track>, b: Vec<Track>) -> Vec<Track> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut ia = a.into_iter();
    let mut ib = b.into_iter();
    loop {
        match (ia.next(), ib.next()) {
            (Some(ta), Some(tb)) => {
                out.push(ta);
                out.push(tb);
            }
            (Some(ta), None) => {
                out.push(ta);
                out.extend(ia);
                break;
            }
            (None, Some(tb)) => {
                out.push(tb);
                out.extend(ib);
                break;
            }
            (None, None) => break,
        }
    }
    out
}

fn extract_similar_tracks(val: &Value) -> Vec<Track> {
    let mut out = Vec::new();
    let arr = val
        .get("similarTracks")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("tracks").and_then(|v| v.as_array()))
        .or_else(|| val.as_array());
    if let Some(items) = arr {
        for item in items {
            let tobj = item.get("track").unwrap_or(item);
            if let Some(t) = parse_track(tobj) {
                out.push(t);
            }
        }
    }
    out
}

fn extract_similar_artist_ids(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let arr = val
        .get("similarArtists")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    if let Some(items) = arr {
        for item in items {
            let id = item.get("id").and_then(|v| match v {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            if let Some(s) = id {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out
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
