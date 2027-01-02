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
use crate::hotkeys::atomic_replace_file_fast;
use crate::models::{
    artist_names_norm, canonical_pair_key, contains_cyrillic, dedup_rank, has_unsupported_script,
    is_artist_blocked_for_wave, is_wave_niche_or_regional_genre, is_wave_track_allowed,
    is_wave_track_allowed_for_taste, make_track_key, normalize_text, Track,
};
use crate::yandex::{
    parse_track, verify_token, AccountInfo, ResolvedStream, TokenCheckError, YandexClient,
    NO_TOKEN_MESSAGE,
};

const MAX_TRACK_ORIGINS: usize = 2000;
const MAX_TRACK_SESSIONS: usize = 20;
const MAX_LISTENER_CACHE: usize = 1000;
const MAX_SEED_WAVE_CACHE: usize = 20;
const LISTENER_CACHE_TTL_SECS: u64 = 6 * 3600;
static COVER_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_path_inside_dir(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return false;
    };
    let Ok(canon_path) = fs::canonicalize(path) else {
        return false;
    };
    canon_path.starts_with(&canon_dir)
}

fn cap_track_map<V>(map: &mut HashMap<String, V>, keep_key: &str, max_track: usize) {
    let count = map.keys().filter(|k| k.starts_with("track:")).count();
    if count > max_track {
        let to_drop = count - max_track;
        let drop_keys: Vec<String> = map
            .keys()
            .filter(|k| k.starts_with("track:") && k.as_str() != keep_key)
            .take(to_drop)
            .cloned()
            .collect();
        for k in drop_keys {
            map.remove(&k);
        }
    }
    let max_total = max_track.saturating_mul(4).max(80);
    if map.len() > max_total {
        let to_drop = map.len() - max_total;
        let drop_keys: Vec<String> = map
            .keys()
            .filter(|k| !k.starts_with(keep_key) && k.as_str() != keep_key)
            .take(to_drop)
            .cloned()
            .collect();
        for k in drop_keys {
            map.remove(&k);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct WaveFetchResult {
    pub tracks: Vec<Track>,
    pub similar_edges: Vec<(String, Vec<String>)>,
    pub similar_artist_edges: Vec<(String, Vec<String>)>,
    pub artist_meta: Vec<(String, i64, Vec<String>)>,
}

#[derive(Clone, Debug, Default)]
struct SeedWaveContext {
    artist_id: String,
    monthly_listeners: i64,
    similar_artist_ids: Vec<String>,
}

#[derive(Clone, Debug)]
struct ActiveRotorSession {
    radio_session_id: String,
    batch_id: Option<String>,
    station_fallback: String,
    is_v2: bool,
    exact_seeds: bool,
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
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        self.order.push_back(key.clone());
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
    v2_disabled_cats: Arc<Mutex<HashSet<String>>>,
    sessions: Arc<Mutex<HashMap<String, ActiveRotorSession>>>,
    rotor_last_ids: Arc<Mutex<HashMap<String, String>>>,
    track_origins: Arc<Mutex<OriginMap>>,
    artist_listeners_cache: Arc<Mutex<HashMap<String, (i64, Vec<String>, std::time::Instant)>>>,
    pending_artist_edges: Arc<Mutex<Vec<(String, Vec<String>)>>>,
    pending_artist_meta: Arc<Mutex<Vec<(String, i64, Vec<String>)>>>,
    track_wave_seed_cache: Arc<Mutex<HashMap<String, SeedWaveContext>>>,
    warm_cdn_host: Arc<Mutex<Option<String>>>,
    cover_sem: Arc<tokio::sync::Semaphore>,
    bg_wave_sem: Arc<tokio::sync::Semaphore>,
    listener_sem: Arc<tokio::sync::Semaphore>,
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
            .https_only(true)
            .user_agent(concat!("FckYandex/", env!("CARGO_PKG_VERSION"), " (Windows desktop player)"))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(5));
        let mut ib = Client::builder()
            .https_only(true)
            .user_agent(concat!("FckYandex/", env!("CARGO_PKG_VERSION"), " (Windows desktop player)"))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(12))
            .connect_timeout(Duration::from_secs(5));
        let mut mb = Client::builder()
            .https_only(true)
            .user_agent(concat!("FckYandex/", env!("CARGO_PKG_VERSION"), " (Windows desktop player)"))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(60))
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
            v2_disabled_cats: Arc::new(Mutex::new(HashSet::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            rotor_last_ids: Arc::new(Mutex::new(HashMap::new())),
            track_origins: Arc::new(Mutex::new(OriginMap::default())),
            artist_listeners_cache: Arc::new(Mutex::new(HashMap::new())),
            pending_artist_edges: Arc::new(Mutex::new(Vec::new())),
            pending_artist_meta: Arc::new(Mutex::new(Vec::new())),
            track_wave_seed_cache: Arc::new(Mutex::new(HashMap::new())),
            warm_cdn_host: Arc::new(Mutex::new(None)),
            cover_sem: Arc::new(tokio::sync::Semaphore::new(6)),
            bg_wave_sem: Arc::new(tokio::sync::Semaphore::new(1)),
            listener_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }

    pub fn seed_artist_meta_cache(&self, metas: HashMap<String, (i64, Vec<String>)>) {
        if metas.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut guard = self
            .artist_listeners_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (aid, (cnt, top_keys)) in metas.into_iter().take(MAX_LISTENER_CACHE) {
            if !aid.is_empty() && cnt >= 0 {
                guard.entry(aid).or_insert((cnt, top_keys, now));
            }
        }
    }

    fn drain_artist_artifacts(&self) -> (Vec<(String, Vec<String>)>, Vec<(String, i64, Vec<String>)>) {
        let edges = std::mem::take(
            &mut *self
                .pending_artist_edges
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let metas = std::mem::take(
            &mut *self
                .pending_artist_meta
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        (edges, metas)
    }

    pub async fn enrich_artist_similar_edges(
        &self,
        artist_id: &str,
    ) -> (Vec<(String, Vec<String>)>, Vec<(String, i64, Vec<String>)>) {
        let aid = artist_id.trim();
        if aid.is_empty() || !self.has_token() {
            return (Vec::new(), Vec::new());
        }
        let _ = self.fetch_artist_brief_summary(aid, 4).await;
        self.drain_artist_artifacts()
    }

    pub fn try_acquire_bg_wave(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.bg_wave_sem.clone().try_acquire_owned().ok()
    }

    pub async fn fetch_track_similar_keys(&self, track_id: &str) -> Vec<String> {
        let tid = track_id.trim();
        if tid.is_empty() || !self.has_token() {
            return Vec::new();
        }
        tokio::time::timeout(Duration::from_secs(4), self.yandex.track_similar_raw(tid))
            .await
            .ok()
            .and_then(|r| r.ok())
            .map(|v| {
                extract_similar_tracks(&v)
                    .into_iter()
                    .map(|t| t.key)
                    .collect()
            })
            .unwrap_or_default()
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
        self.v2_disabled_cats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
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
        let prefix = format!("{}:", category_id);
        self.rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| !k.starts_with(&prefix));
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
        let data = self.fck.read().unwrap_or_else(|e| e.into_inner());
        if !data.loaded {
            return (track.clone(), false);
        }
        let mut copy = track.clone();
        let orig_art = copy.artwork_url.clone();
        let sid = copy.source_id.clone();
        data.apply_spoof_to_track(&sid, &mut copy);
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

    async fn fetch_curated_playlist_tracks(&self, owner: &str, kind: &str, timeout_secs: u64) -> Vec<Track> {
        tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            self.yandex.playlist_tracks_raw(owner, kind),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default()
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
    ) -> Result<(Vec<Track>, bool, bool), String> {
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
                            exact_seeds: sess.exact_seeds,
                        },
                    );
                self.record_origins(
                    &batch.tracks,
                    Some(&sess.radio_session_id),
                    &sess.station_fallback,
                    bid.as_deref(),
                    true,
                );
                return Ok((batch.tracks, false, sess.exact_seeds));
            }
        }

        let is_multi_seed = seeds.len() > 1 || seeds.first().map(|s| s.as_str()) != Some("user:onyourwave");
        let skip_multi = seeds.len() > 1
            && self
                .v2_disabled_cats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(category_id);
        let settings = match category_id {
            "for-me" => Some(("all", "default", "any")),
            "happy" => Some(("fun", "default", "any")),
            "calm" => Some(("calm", "default", "any")),
            "energetic" => Some(("active", "default", "any")),
            "world-top" => Some(("all", "default", "not-russian")),
            "ru-top" => Some(("all", "default", "russian")),
            _ => None,
        };
        let mut used_exact_seeds = !skip_multi;
        let try_new_session = |target_seeds: &[String]| {
            let yandex = self.yandex.clone();
            let s_vec = target_seeds.to_vec();
            async move {
                let res = tokio::time::timeout(
                    Duration::from_secs(4),
                    yandex.rotor_session_new(&s_vec, settings),
                )
                .await;
                match res {
                    Ok(Ok(b)) => Ok(b),
                    Ok(Err(e)) if settings.is_some() && e.contains("400") => {
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            yandex.rotor_session_new(&s_vec, None),
                        )
                        .await
                        .map_err(|_| "Rotor v2 timeout".to_string())?
                    }
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("Rotor v2 timeout".to_string()),
                }
            }
        };
        let created = if skip_multi {
            let fallback_seed = vec![Self::category_station(category_id)];
            match try_new_session(&fallback_seed).await {
                Ok(b2) => b2,
                Err(e2) => {
                    if is_v2_unsupported_err(&e2) {
                        self.v2_supported.store(false, Ordering::Relaxed);
                    }
                    return Err(e2);
                }
            }
        } else {
            match try_new_session(seeds).await {
                Ok(b) => b,
                Err(e) => {
                    let is_unsupported = is_v2_unsupported_err(&e);
                    if is_multi_seed {
                        if seeds.len() > 1 && is_unsupported {
                            self.v2_disabled_cats
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(category_id.to_string());
                        }
                        used_exact_seeds = false;
                        let fallback_seed = vec![Self::category_station(category_id)];
                        match try_new_session(&fallback_seed).await {
                            Ok(b2) => b2,
                            Err(e2) => {
                                if is_unsupported && is_v2_unsupported_err(&e2) {
                                    self.v2_supported.store(false, Ordering::Relaxed);
                                }
                                return Err(e2);
                            }
                        }
                    } else {
                        if is_unsupported {
                            self.v2_supported.store(false, Ordering::Relaxed);
                        }
                        return Err(e);
                    }
                }
            }
        };
        let fallback_station = Self::category_station(category_id);
        {
            let mut sm = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sm.insert(
                category_id.to_string(),
                ActiveRotorSession {
                    radio_session_id: created.radio_session_id.clone(),
                    batch_id: created.batch_id.clone(),
                    station_fallback: fallback_station.clone(),
                    is_v2: true,
                    exact_seeds: used_exact_seeds,
                },
            );
            cap_track_map(&mut sm, category_id, MAX_TRACK_SESSIONS);
        }
        self.record_origins(
            &created.tracks,
            Some(&created.radio_session_id),
            &fallback_station,
            created.batch_id.as_deref(),
            true,
        );
        Ok((created.tracks, true, used_exact_seeds))
    }

    async fn rotor_station_legacy(
        &self,
        category_id: &str,
        station: &str,
        exclude_keys: &HashSet<String>,
        max_extra: usize,
    ) -> Result<Vec<Track>, String> {
        let cursor_key = format!("{}:{}", category_id, station);
        let existing = self
            .rotor_last_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cursor_key)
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
                .insert(cursor_key.clone(), last_id.clone());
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
            let mut lm = self.rotor_last_ids.lock().unwrap_or_else(|e| e.into_inner());
            lm.insert(cursor_key, last_id);
            cap_track_map(&mut lm, &format!("{}:", category_id), MAX_TRACK_SESSIONS * 2);
        }
        {
            let mut sm = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sm.entry(category_id.to_string())
                .or_insert_with(|| ActiveRotorSession {
                    radio_session_id: String::new(),
                    batch_id: last_bid,
                    station_fallback: station.to_string(),
                    is_v2: false,
                    exact_seeds: false,
                });
            cap_track_map(&mut sm, category_id, MAX_TRACK_SESSIONS);
        }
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

    fn cached_artist_info(&self, artist_id: &str) -> Option<Option<(i64, Vec<String>)>> {
        let now = std::time::Instant::now();
        let mut guard = self
            .artist_listeners_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cnt, top_keys, at)) = guard.get(artist_id) {
            let ttl = if *cnt < 0 {
                Duration::from_secs(600)
            } else {
                Duration::from_secs(LISTENER_CACHE_TTL_SECS)
            };
            if now.saturating_duration_since(*at) < ttl {
                return if *cnt < 0 {
                    Some(None)
                } else {
                    Some(Some((*cnt, top_keys.clone())))
                };
            }
            guard.remove(artist_id);
        }
        None
    }

    fn store_artist_info(&self, artist_id: &str, count: i64, top_keys: Vec<String>) {
        if artist_id.is_empty() {
            return;
        }
        let mut guard = self
            .artist_listeners_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_LISTENER_CACHE {
            let now = std::time::Instant::now();
            guard.retain(|_, (cnt, _, at)| {
                let ttl = if *cnt < 0 {
                    Duration::from_secs(600)
                } else {
                    Duration::from_secs(LISTENER_CACHE_TTL_SECS)
                };
                now.saturating_duration_since(*at) < ttl
            });
            if guard.len() >= MAX_LISTENER_CACHE {
                let mut by_age: Vec<(String, std::time::Instant)> = guard
                    .iter()
                    .map(|(k, (_, _, at))| (k.clone(), *at))
                    .collect();
                by_age.sort_by_key(|(_, at)| *at);
                for (k, _) in by_age.into_iter().take(MAX_LISTENER_CACHE / 4) {
                    guard.remove(&k);
                }
            }
        }
        guard.insert(
            artist_id.to_string(),
            (count, top_keys, std::time::Instant::now()),
        );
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
        let _permit = self.listener_sem.acquire().await.ok()?;
        let val = match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            self.yandex.artist_raw(aid),
        )
        .await
        {
            Ok(Ok(v)) => v,
            _ => {
                self.store_artist_info(aid, -1, Vec::new());
                return None;
            }
        };
        let listeners = extract_artist_listeners(&val);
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
        let top_keys: Vec<String> = popular.iter().take(3).map(|t| t.key.clone()).collect();
        self.store_artist_info(aid, listeners.max(0), top_keys.clone());
        let sim_ids = extract_similar_artist_ids(&val);
        {
            let mut m = self
                .pending_artist_meta
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if m.len() < 400 {
                m.push((aid.to_string(), listeners.max(0), top_keys));
            }
        }
        if !sim_ids.is_empty() {
            let mut e = self
                .pending_artist_edges
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if e.len() < 200 {
                e.push((aid.to_string(), sim_ids.clone()));
            }
        }
        Some((listeners, popular, sim_ids))
    }

    async fn fetch_artist_info_batch(&self, artist_ids: Vec<String>) -> HashMap<String, (i64, Vec<String>)> {
        let mut out = HashMap::new();
        let mut missing = Vec::new();
        for aid in artist_ids {
            if aid.is_empty() {
                continue;
            }
            match self.cached_artist_info(&aid) {
                Some(Some(info)) => {
                    out.insert(aid, info);
                }
                Some(None) => {}
                None => {
                    if !missing.iter().any(|x: &String| x == &aid) && missing.len() < 40 {
                        missing.push(aid);
                    }
                }
            }
        }
        if !missing.is_empty() {
            let mut join_set = tokio::task::JoinSet::new();
            for aid in missing {
                let this = self.clone();
                join_set.spawn(async move {
                    let res = this.fetch_artist_brief_summary(&aid, 3).await;
                    (
                        aid,
                        res.map(|(l, pop, _)| {
                            let top_k: Vec<String> = pop.into_iter().take(3).map(|t| t.key).collect();
                            (l, top_k)
                        }),
                    )
                });
            }
            while let Some(joined) = join_set.join_next().await {
                if let Ok((aid, Some(info))) = joined {
                    out.insert(aid, info);
                }
            }
        }
        out
    }

    fn is_track_popular_enough(
        &self,
        t: &Track,
        info_map: &HashMap<String, (i64, Vec<String>)>,
        liked_artist_norms: &HashSet<String>,
        base_min: i64,
        popular_hit_min: i64,
    ) -> bool {
        if t.liked {
            return true;
        }
        if !liked_artist_norms.is_empty()
            && artist_names_norm(&t.artist)
                .iter()
                .any(|a| liked_artist_norms.contains(a))
        {
            return true;
        }
        if has_unsupported_script(&t.title) || has_unsupported_script(&t.artist) {
            return false;
        }
        if t.artist_id.is_empty() {
            return false;
        }
        let info = info_map
            .get(&t.artist_id)
            .cloned()
            .or_else(|| self.cached_artist_info(&t.artist_id).flatten());
        match info {
            Some((cnt, _)) if cnt >= base_min => true,
            Some((cnt, top_keys))
                if cnt >= popular_hit_min && top_keys.iter().any(|k| k == &t.key) =>
            {
                true
            }
            Some(_) => false,
            None => false,
        }
    }

    async fn filter_popular_candidates(
        &self,
        tracks: Vec<Track>,
        liked_artist_norms: &HashSet<String>,
        base_min: i64,
        popular_hit_min: i64,
    ) -> Vec<Track> {
        if tracks.is_empty() {
            return tracks;
        }
        let aids: Vec<String> = tracks
            .iter()
            .filter(|t| {
                !t.liked
                    && !t.artist_id.is_empty()
                    && !has_unsupported_script(&t.title)
                    && !has_unsupported_script(&t.artist)
                    && !( !liked_artist_norms.is_empty()
                        && artist_names_norm(&t.artist)
                            .iter()
                            .any(|a| liked_artist_norms.contains(a)) )
            })
            .map(|t| t.artist_id.clone())
            .collect();
        let info_map = self.fetch_artist_info_batch(aids).await;
        tracks
            .into_iter()
            .filter(|t| {
                self.is_track_popular_enough(
                    t,
                    &info_map,
                    liked_artist_norms,
                    base_min,
                    popular_hit_min,
                )
            })
            .collect()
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
        disliked_artists: &HashSet<String>,
        exclude_keys: &HashSet<String>,
        exclude_pairs: &HashSet<String>,
        session_exclude_keys: &HashSet<String>,
        session_exclude_pairs: &HashSet<String>,
        recent_queue_ids: &[String],
        is_refill: bool,
    ) -> Result<WaveFetchResult, String> {
        let safe_page = page.max(1);
        let seeds = vec![format!("track:{}", track_seed_id)];
        let seed_key = make_track_key("yandex", track_seed_id);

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
            Ok((items, is_new, _)) => (items, is_new),
            Err(e) => {
                errors.push(e);
                (Vec::new(), !is_refill)
            }
        };
        let mut ext_raw = v2_tracks;
        let mut similar_edges: Vec<(String, Vec<String>)> = Vec::new();
        let mut raw_sim_tracks: Vec<Track> = Vec::new();
        if let Some(sim_val) = track_sim_opt {
            let sim_tracks = extract_similar_tracks(&sim_val);
            raw_sim_tracks = sim_tracks.clone();
            ext_raw.extend(sim_tracks);
        }

        let mut seed_ctx = if let Some(ctx) = cached_seed_ctx {
            ctx
        } else {
            let aid = resolved_aid.clone().unwrap_or_default();
            let (listeners, _popular, sim_ids) = seed_brief_opt.unwrap_or_default();
            let mut ctx = SeedWaveContext {
                artist_id: aid.clone(),
                monthly_listeners: listeners,
                similar_artist_ids: sim_ids,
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
            is_artist_blocked_for_wave(&t.artist, blocked_artists)
        };
        let is_seed_artist_track = |t: &Track| -> bool {
            !seed_aid.is_empty() && t.artist_id == seed_aid
        };

        let mut ext_artist_ids = Vec::new();
        for t in &ext_raw {
            if !t.artist_id.is_empty()
                && t.artist_id != seed_aid
                && !has_unsupported_script(&t.title)
                && !has_unsupported_script(&t.artist)
                && !sim_batch_ids.iter().any(|id| id == &t.artist_id)
                && !ext_artist_ids.iter().any(|id: &String| id == &t.artist_id)
                && ext_artist_ids.len() < 24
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
        let ext_listeners_fut = self.fetch_artist_info_batch(ext_artist_ids);
        let (sim_results, mut listener_map) = tokio::join!(sim_futs, ext_listeners_fut);

        let mut sim_quality_by_artist: Vec<Vec<Track>> = Vec::new();
        let mut sim_low_fallback: Vec<Track> = Vec::new();
        let mut discovered_hops: Vec<String> = Vec::new();

        for (aid, listeners, tracks, hops) in sim_results {
            let top_k: Vec<String> = tracks.iter().take(3).map(|t| t.key.clone()).collect();
            listener_map.insert(aid.clone(), (listeners, top_k));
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
                    || has_unsupported_script(&t.title)
                    || has_unsupported_script(&t.artist)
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
            if listeners > 0 && listeners >= min_listeners {
                sim_quality_by_artist.push(chosen);
            } else if listeners >= 5_000 {
                sim_low_fallback.extend(chosen);
            }
        }
        seed_ctx.similar_artist_ids.extend(discovered_hops);

        if !raw_sim_tracks.is_empty() {
            let empty_norms = HashSet::new();
            let edge_min = min_listeners.max(10_000);
            let nkeys: Vec<String> = raw_sim_tracks
                .iter()
                .filter(|t| {
                    is_seed_artist_track(t)
                        || self.is_track_popular_enough(t, &listener_map, &empty_norms, edge_min, 5_000)
                })
                .map(|t| t.key.clone())
                .collect();
            if !nkeys.is_empty() {
                similar_edges.push((seed_key.clone(), nkeys));
            }
        }

        let mut ext_quality_fresh = Vec::new();
        let mut ext_quality_cd = Vec::new();
        let mut ext_unknown = Vec::new();
        let mut ext_low = Vec::new();

        for t in ext_raw {
            if t.key == seed_key
                || t.source_id == track_seed_id
                || !is_wave_track_allowed(&t, category_id)
                || has_unsupported_script(&t.title)
                || has_unsupported_script(&t.artist)
                || is_blocked_artist(&t)
                || session_exclude_keys.contains(&t.key)
                || session_exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
            {
                continue;
            }
            if is_seed_artist_track(&t) {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            let in_cd = exclude_keys.contains(&t.key) || exclude_pairs.contains(&pk);
            let known_info = listener_map
                .get(&t.artist_id)
                .cloned()
                .or_else(|| self.cached_artist_info(&t.artist_id).flatten());
            match known_info {
                Some((cnt, top_keys))
                    if cnt >= min_listeners
                        || (cnt >= 5_000 && top_keys.iter().any(|k| k == &t.key)) =>
                {
                    if !in_cd {
                        ext_quality_fresh.push(t);
                    } else {
                        ext_quality_cd.push(t);
                    }
                }
                Some((cnt, _)) if cnt >= 2_000 => {
                    ext_low.push(t);
                }
                Some(_) => {}
                None => ext_unknown.push(t),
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

        let mut sim_rr: Vec<Track> = Vec::new();
        let max_round = sim_quality_by_artist.iter().map(|v| v.len()).max().unwrap_or(0);
        for r in 0..max_round {
            for bucket in &sim_quality_by_artist {
                if let Some(t) = bucket.get(r) {
                    sim_rr.push(t.clone());
                }
            }
        }

        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut seen_pairs: HashSet<String> = HashSet::new();
        let mut artist_counts: HashMap<String, usize> = HashMap::new();
        let mut other_tracks: Vec<Track> = Vec::new();
        let push_other = |t: Track,
                          seen_keys: &mut HashSet<String>,
                          seen_pairs: &mut HashSet<String>,
                          artist_counts: &mut HashMap<String, usize>,
                          out: &mut Vec<Track>| {
            if !t.liked
                && artist_names_norm(&t.artist)
                    .iter()
                    .any(|a| disliked_artists.contains(a))
            {
                return;
            }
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
        if other_tracks.len() < 8 {
            for t in sim_low_fallback {
                if other_tracks.len() >= 14 {
                    break;
                }
                push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
            }
        }
        if other_tracks.len() < 4 {
            for t in ext_low.into_iter().chain(ext_unknown.into_iter()) {
                if other_tracks.len() >= 8 {
                    break;
                }
                push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
            }
        }

        if other_tracks.len() < 6 {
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
                        continue;
                    }
                    push_other(t, &mut seen_keys, &mut seen_pairs, &mut artist_counts, &mut other_tracks);
                }
            }
        }

        let final_out = other_tracks;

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
        let (similar_artist_edges, artist_meta) = self.drain_artist_artifacts();
        Ok(WaveFetchResult {
            tracks: final_out,
            similar_edges,
            similar_artist_edges,
            artist_meta,
        })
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
        seed_tracks: &[(String, String)],
        neg_seed_tracks: &[(String, String)],
        cached_similar_seeds: &HashSet<String>,
        cached_artist_seeds: &HashSet<String>,
        pos_similar_boost: &HashMap<String, f32>,
        neg_similar_keys: &HashSet<String>,
        pos_artist_affinity: &HashMap<String, f32>,
        neg_artist_affinity: &HashMap<String, f32>,
        hard_neg_artist_ids: &HashSet<String>,
        liked_genres: &[String],
        preferred_genres: &HashSet<String>,
        allowed_niche_genres: &HashSet<String>,
        search_tokens: &HashSet<String>,
        user_median_listeners: i64,
        top_pos_artist_ids: &[(String, String)],
        neg_artist_ids_to_enrich: &[String],
        current_year: i32,
        blocked_artists: &HashSet<String>,
        disliked_artists: &HashSet<String>,
        exclude_keys: &HashSet<String>,
        exclude_pairs: &HashSet<String>,
        session_exclude_keys: &HashSet<String>,
        session_exclude_pairs: &HashSet<String>,
        recent_queue_ids: &[String],
        is_refill: bool,
        skip_enrich: bool,
    ) -> Result<WaveFetchResult, String> {
        if category_id == "forgotten" {
            return Ok(WaveFetchResult::default());
        }
        if !self.has_token() {
            return Err(NO_TOKEN_MESSAGE.to_string());
        }

        let safe_page = page.max(1);
        let mut errors: Vec<String> = Vec::new();
        let mut used: Vec<String> = Vec::new();
        let mut similar_edges: Vec<(String, Vec<String>)> = Vec::new();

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
                    disliked_artists,
                    exclude_keys,
                    exclude_pairs,
                    session_exclude_keys,
                    session_exclude_pairs,
                    recent_queue_ids,
                    is_refill,
                )
                .await;
        }
        let mut started_new_session = false;
        let mut consensus: HashMap<String, f32> = HashMap::new();
        let mut personal_hit_keys: HashSet<String> = HashSet::new();
        let liked_artist_norms: HashSet<String> = liked_artist_ids
            .iter()
            .chain(top_pos_artist_ids.iter())
            .flat_map(|(_, name)| artist_names_norm(name))
            .collect();
        let salt = seed ^ (safe_page as u64).wrapping_mul(0x9E37_79B9);
        let enrich_pos_opt = (!skip_enrich)
            .then(|| {
                seed_tracks
                    .iter()
                    .find(|(tk, _)| !cached_similar_seeds.contains(tk))
                    .cloned()
            })
            .flatten();
        let enrich_neg_opt = (!skip_enrich)
            .then(|| {
                neg_seed_tracks
                    .iter()
                    .find(|(tk, _)| !cached_similar_seeds.contains(tk))
                    .cloned()
            })
            .flatten();
        let enrich_pos_art_opt = (!skip_enrich)
            .then(|| {
                top_pos_artist_ids
                    .iter()
                    .find(|(aid, _)| !aid.is_empty() && !cached_artist_seeds.contains(aid))
                    .map(|(aid, _)| aid.clone())
            })
            .flatten();
        let enrich_neg_art_opt = (!skip_enrich)
            .then(|| neg_artist_ids_to_enrich.first().cloned())
            .flatten();
        let enrich_fut = async {
            let pf = async {
                match enrich_pos_opt {
                    Some((tk, sid)) => {
                        let raw_tracks = tokio::time::timeout(
                            Duration::from_secs(4),
                            self.yandex.track_similar_raw(&sid),
                        )
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .map(|v| extract_similar_tracks(&v))
                        .unwrap_or_default();
                        let filtered = self
                            .filter_popular_candidates(raw_tracks, &liked_artist_norms, 15_000, 8_000)
                            .await;
                        let keys: Vec<String> = filtered.into_iter().map(|t| t.key).collect();
                        (!keys.is_empty()).then_some((tk, keys))
                    }
                    None => None,
                }
            };
            let nf = async {
                match enrich_neg_opt {
                    Some((tk, sid)) => {
                        let keys = self.fetch_track_similar_keys(&sid).await;
                        (!keys.is_empty()).then_some((tk, keys))
                    }
                    None => None,
                }
            };
            let paf = async {
                if let Some(aid) = enrich_pos_art_opt {
                    let _ = self.fetch_artist_brief_summary(&aid, 4).await;
                }
            };
            let naf = async {
                if let Some(aid) = enrich_neg_art_opt {
                    let _ = self.fetch_artist_brief_summary(&aid, 4).await;
                }
            };
            let (ep, en, _, _) = tokio::join!(pf, nf, paf, naf);
            (ep, en)
        };
        let min_strict = (user_median_listeners / 4).clamp(15_000, 60_000);
        let min_hit = (min_strict / 2).clamp(12_000, 25_000);
        let cat_fut = async {
            let mut collected: Vec<Track> = Vec::new();
            match category_id {
                "ru-top" => {
                    let seed_pair = (!seed_tracks.is_empty()).then(|| {
                        seed_tracks[(seed as usize + safe_page as usize) % seed_tracks.len()].clone()
                    });
                    let seed_aid = (!liked_artist_ids.is_empty()).then(|| {
                        liked_artist_ids[(seed as usize + safe_page as usize) % liked_artist_ids.len()].0.clone()
                    });
                    let chart_fut = async {
                        match tokio::time::timeout(Duration::from_secs(6), self.yandex.chart_tracks("RU")).await {
                            Ok(Ok(c)) if !c.is_empty() => c,
                            Ok(Err(e)) => {
                                errors.push(e);
                                self.fetch_curated_playlist_tracks("yamusic-top", "1076", 6).await
                            }
                            _ => self.fetch_curated_playlist_tracks("yamusic-top", "1076", 6).await,
                        }
                    };
                    let personal_wave_fut = async {
                        if liked_artist_ids.is_empty() && seed_tracks.is_empty() {
                            return (Vec::new(), false);
                        }
                        let seeds = vec!["user:onyourwave".to_string()];
                        match self.rotor_v2_pull("ru-top", &seeds, recent_queue_ids, is_refill).await {
                            Ok((items, is_new, _)) => (items, is_new),
                            Err(_) => (Vec::new(), false),
                        }
                    };
                    let sim_track_fut = async {
                        match seed_pair {
                            Some((tk, tid)) => {
                                let tracks = tokio::time::timeout(
                                    Duration::from_secs(4),
                                    self.yandex.track_similar_raw(&tid),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .map(|v| extract_similar_tracks(&v))
                                .unwrap_or_default();
                                (Some(tk), tracks)
                            }
                            None => (None, Vec::new()),
                        }
                    };
                    let sim_artist_fut = async {
                        match seed_aid.as_deref() {
                            Some(aid) => {
                                let brief = self.fetch_artist_brief_summary(aid, 4).await;
                                let Some((_, _, sim_ids)) = brief else { return Vec::new() };
                                let mut out = Vec::new();
                                for off in 0..2usize {
                                    if let Some(pick) = sim_ids.get((seed as usize + safe_page as usize + off) % sim_ids.len().max(1)) {
                                        if let Some((listeners, pop, _)) = self.fetch_artist_brief_summary(pick, 3).await {
                                            if listeners >= 50_000 {
                                                out.extend(pop.into_iter().take(5));
                                            } else if listeners >= 15_000 {
                                                out.extend(pop.into_iter().take(3));
                                            }
                                        }
                                    }
                                }
                                out
                            }
                            None => Vec::new(),
                        }
                    };
                    let (mut chart, (p_wave, is_new), (sim_tk_opt, sim_tracks), sim_art_tracks) =
                        tokio::join!(chart_fut, personal_wave_fut, sim_track_fut, sim_artist_fut);
                    if let Some(stk) = sim_tk_opt {
                        let nkeys: Vec<String> = sim_tracks.iter().map(|t| t.key.clone()).collect();
                        if !nkeys.is_empty() {
                            similar_edges.push((stk, nkeys));
                        }
                    }
                    started_new_session = is_new;
                    chart.truncate(80);
                    for t in p_wave.iter().chain(sim_tracks.iter()).chain(sim_art_tracks.iter()) {
                        personal_hit_keys.insert(t.key.clone());
                    }
                    add_consensus(&mut consensus, &chart, 1.8);
                    add_consensus(&mut consensus, &p_wave, 1.2);
                    add_consensus(&mut consensus, &sim_art_tracks, 1.1);
                    add_consensus(&mut consensus, &sim_tracks, 0.9);
                    collected.extend(chart);
                    collected.extend(p_wave);
                    collected.extend(sim_art_tracks);
                    collected.extend(sim_tracks);
                }
                "world-top" => {
                    let (mut p_pop, mut p_rap, mut p_rock) = tokio::join!(
                        self.fetch_curated_playlist_tracks("yamusic-top", "1084", 6),
                        self.fetch_curated_playlist_tracks("yamusic-top", "1089", 6),
                        self.fetch_curated_playlist_tracks("yamusic-top", "1083", 6),
                    );
                    shuffle_seeded(&mut p_pop, salt ^ 0xB0B0_0001);
                    shuffle_seeded(&mut p_rap, salt ^ 0xB0B0_0002);
                    shuffle_seeded(&mut p_rock, salt ^ 0xB0B0_0003);
                    add_consensus(&mut consensus, &p_pop, 1.0);
                    add_consensus(&mut consensus, &p_rap, 1.2);
                    add_consensus(&mut consensus, &p_rock, 1.0);
                    collected = interleave_tracks(interleave_tracks(p_pop, p_rap), p_rock);
                    collected.retain(|t| {
                        t.region != "RU" && !contains_cyrillic(&t.title) && !contains_cyrillic(&t.artist)
                    });
                }
                "weekly-new" => {
                    let albums_fut = async {
                        let Ok(Ok(mut ids)) = tokio::time::timeout(
                            Duration::from_secs(5),
                            self.yandex.new_release_album_ids("RU"),
                        )
                        .await
                        else {
                            return Vec::new();
                        };
                        shuffle_seeded(&mut ids, salt ^ 0xC0C0_0001);
                        let batch_ids: Vec<String> = ids.into_iter().take(6).collect();
                        let mut join_set = tokio::task::JoinSet::new();
                        for (i, id) in batch_ids.into_iter().enumerate() {
                            let y = self.yandex.clone();
                            join_set.spawn(async move {
                                let res = tokio::time::timeout(Duration::from_secs(4), y.album_with_tracks_raw(&id))
                                    .await
                                    .ok()
                                    .and_then(|r| r.ok());
                                (i, res)
                            });
                        }
                        let mut album_tracks = Vec::new();
                        while let Some(joined) = join_set.join_next().await {
                            if let Ok((i, Some(v))) = joined {
                                let mut parsed = parse_album_volumes(&v);
                                shuffle_seeded(&mut parsed, salt.wrapping_add(i as u64 * 31));
                                album_tracks.extend(parsed.into_iter().take(2));
                            }
                        }
                        album_tracks
                    };
                    let fav_new_fut = async {
                        let Some((aid, _)) = top_pos_artist_ids.get((seed as usize + safe_page as usize) % top_pos_artist_ids.len().max(1)) else {
                            return Vec::new();
                        };
                        let Ok(Ok(v)) = tokio::time::timeout(
                            Duration::from_secs(4),
                            self.yandex.artist_raw(aid),
                        )
                        .await
                        else {
                            return Vec::new();
                        };
                        let mut recent_tracks = Vec::new();
                        if let Some(arr) = v.get("popularTracks").and_then(|p| p.as_array()) {
                            for item in arr.iter().take(12) {
                                if let Some(t) = parse_track(item) {
                                    if t.release_year >= current_year {
                                        recent_tracks.push(t);
                                    }
                                }
                            }
                        }
                        recent_tracks
                    };
                    let (album_tracks, fav_new, mut p_rap, mut p_pop, mut p_mc) = tokio::join!(
                        albums_fut,
                        fav_new_fut,
                        self.fetch_curated_playlist_tracks("yamusic-new", "1000", 6),
                        self.fetch_curated_playlist_tracks("yamusic-new", "1006", 6),
                        self.fetch_curated_playlist_tracks("yamusic-new", "1053", 6),
                    );
                    shuffle_seeded(&mut p_rap, salt ^ 0xC0C0_0002);
                    shuffle_seeded(&mut p_pop, salt ^ 0xC0C0_0003);
                    shuffle_seeded(&mut p_mc, salt ^ 0xC0C0_0004);
                    add_consensus(&mut consensus, &fav_new, 2.0);
                    add_consensus(&mut consensus, &album_tracks, 1.3);
                    add_consensus(&mut consensus, &p_rap, 1.2);
                    add_consensus(&mut consensus, &p_pop, 0.9);
                    add_consensus(&mut consensus, &p_mc, 1.0);
                    let pl_mix = interleave_tracks(interleave_tracks(p_rap, p_pop), p_mc);
                    collected = interleave_tracks(interleave_tracks(fav_new, album_tracks), pl_mix);
                }
                "gaming" => {
                    let seeds = vec!["mood:energetic".to_string()];
                    let (mut p_phonk, mut p_dnb, en_res) = tokio::join!(
                        self.fetch_curated_playlist_tracks("yamusic-top", "1173", 6),
                        self.fetch_curated_playlist_tracks("yamusic-top", "1055", 6),
                        self.rotor_v2_pull("gaming", &seeds, recent_queue_ids, is_refill),
                    );
                    shuffle_seeded(&mut p_phonk, salt ^ 0xD0D0_0001);
                    shuffle_seeded(&mut p_dnb, salt ^ 0xD0D0_0002);
                    add_consensus(&mut consensus, &p_phonk, 1.2);
                    add_consensus(&mut consensus, &p_dnb, 1.1);
                    collected = interleave_tracks(p_phonk, p_dnb);
                    if let Ok((en_tracks, is_new, _)) = en_res {
                        started_new_session = is_new;
                        add_consensus(&mut consensus, &en_tracks, 1.3);
                        collected = interleave_tracks(en_tracks, collected);
                    }
                }
                "pop" => {
                    let seeds = vec!["genre:ruspop".to_string()];
                    let (mut p_ru, mut p_all, v2_res) = tokio::join!(
                        self.fetch_curated_playlist_tracks("yamusic-top", "1019", 6),
                        self.fetch_curated_playlist_tracks("yamusic-top", "1010", 6),
                        self.rotor_v2_pull("pop", &seeds, recent_queue_ids, is_refill),
                    );
                    shuffle_seeded(&mut p_ru, salt ^ 0xE0E0_0001);
                    shuffle_seeded(&mut p_all, salt ^ 0xE0E0_0002);
                    add_consensus(&mut consensus, &p_ru, 1.1);
                    add_consensus(&mut consensus, &p_all, 1.0);
                    collected = interleave_tracks(p_ru, p_all);
                    if let Ok((v2_tracks, is_new, _)) = v2_res {
                        started_new_session = is_new;
                        add_consensus(&mut consensus, &v2_tracks, 1.2);
                        collected = interleave_tracks(collected, v2_tracks);
                    }
                }
                "energetic" => {
                    let matched_station = preferred_genres
                        .iter()
                        .chain(liked_genres.iter())
                        .find_map(|g| {
                            let st = genre_to_station(g)?;
                            matches!(st, "genre:rusrap" | "genre:rock" | "genre:alternative" | "genre:electronics" | "genre:phonkgenre" | "genre:metal")
                                .then_some(st)
                        })
                        .unwrap_or("genre:electronics");
                    let seeds = vec!["mood:energetic".to_string()];
                    let (v2_res, g_res) = tokio::join!(
                        self.rotor_v2_pull("energetic", &seeds, recent_queue_ids, is_refill),
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            self.rotor_station_legacy("energetic", matched_station, exclude_keys, 2),
                        ),
                    );
                    if let Ok((v2_tracks, is_new, _)) = v2_res {
                        started_new_session = is_new;
                        add_consensus(&mut consensus, &v2_tracks, 1.6);
                        collected.extend(v2_tracks);
                    }
                    if let Ok(Ok(g_tracks)) = g_res {
                        add_consensus(&mut consensus, &g_tracks, 1.1);
                        collected = interleave_tracks(collected, g_tracks);
                    }
                }
                "happy" => {
                    let seeds = vec!["mood:happy".to_string()];
                    let (v2_res, leg_res, dance_res) = tokio::join!(
                        self.rotor_v2_pull("happy", &seeds, recent_queue_ids, is_refill),
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            self.rotor_station_legacy("happy", "genre:pop", exclude_keys, 1),
                        ),
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            self.rotor_station_legacy("happy", "genre:dance", exclude_keys, 1),
                        ),
                    );
                    if let Ok((v2_tracks, is_new, _)) = v2_res {
                        started_new_session = is_new;
                        add_consensus(&mut consensus, &v2_tracks, 1.6);
                        collected.extend(v2_tracks);
                    }
                    if let Ok(Ok(l_tracks)) = leg_res {
                        add_consensus(&mut consensus, &l_tracks, 1.1);
                        collected = interleave_tracks(collected, l_tracks);
                    }
                    if let Ok(Ok(d_tracks)) = dance_res {
                        add_consensus(&mut consensus, &d_tracks, 1.0);
                        collected = interleave_tracks(collected, d_tracks);
                    }
                }
                "calm" => {
                    let seeds = vec!["mood:calm".to_string()];
                    let (v2_res, mut p_indie, amb_res) = tokio::join!(
                        self.rotor_v2_pull("calm", &seeds, recent_queue_ids, is_refill),
                        self.fetch_curated_playlist_tracks("yamusic-top", "1036", 6),
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            self.rotor_station_legacy("calm", "genre:ambientgenre", exclude_keys, 1),
                        ),
                    );
                    shuffle_seeded(&mut p_indie, salt ^ 0x2222_0003);
                    if let Ok((v2_tracks, is_new, _)) = v2_res {
                        started_new_session = is_new;
                        add_consensus(&mut consensus, &v2_tracks, 1.6);
                        collected.extend(v2_tracks);
                    }
                    add_consensus(&mut consensus, &p_indie, 1.2);
                    collected = interleave_tracks(collected, p_indie);
                    if let Ok(Ok(a_tracks)) = amb_res {
                        add_consensus(&mut consensus, &a_tracks, 1.0);
                        collected = interleave_tracks(collected, a_tracks);
                    }
                }
                _ => {
                    let seeds = vec!["user:onyourwave".to_string()];
                    let maybe_for_me_aid = if !liked_artist_ids.is_empty() {
                        let idx = (seed as usize + safe_page as usize) % liked_artist_ids.len();
                        Some(liked_artist_ids[idx].0.clone())
                    } else {
                        top_pos_artist_ids.first().map(|(aid, _)| aid.clone())
                    };
                    let seed_pair_0 = (!seed_tracks.is_empty()).then(|| {
                        seed_tracks[(seed as usize + safe_page as usize) % seed_tracks.len()].clone()
                    });
                    let seed_pair_1 = (seed_tracks.len() > 1).then(|| {
                        seed_tracks[(seed as usize + safe_page as usize + 1) % seed_tracks.len()].clone()
                    });
                    let primary_fut = self.rotor_v2_pull(category_id, &seeds, recent_queue_ids, is_refill);
                    let sim_t0_fut = async {
                        match seed_pair_0 {
                            Some((tk, tid)) => {
                                let tracks = tokio::time::timeout(
                                    Duration::from_secs(4),
                                    self.yandex.track_similar_raw(&tid),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .map(|v| extract_similar_tracks(&v))
                                .unwrap_or_default();
                                (Some(tk), tracks)
                            }
                            None => (None, Vec::new()),
                        }
                    };
                    let sim_t1_fut = async {
                        match seed_pair_1 {
                            Some((tk, tid)) => {
                                let tracks = tokio::time::timeout(
                                    Duration::from_secs(4),
                                    self.yandex.track_similar_raw(&tid),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .map(|v| extract_similar_tracks(&v))
                                .unwrap_or_default();
                                (Some(tk), tracks)
                            }
                            None => (None, Vec::new()),
                        }
                    };
                    let similar_fut = async {
                        match maybe_for_me_aid.as_deref() {
                            Some(aid) => self.fetch_artist_brief_summary(aid, 4).await,
                            None => None,
                        }
                    };
                    let (v2_res, (tk0, sim_t0), (tk1, sim_t1), brief_opt) =
                        tokio::join!(primary_fut, sim_t0_fut, sim_t1_fut, similar_fut);
                    let v2_tracks = match v2_res {
                        Ok((items, is_new, _)) => {
                            started_new_session = is_new;
                            items
                        }
                        Err(e) => {
                            errors.push(e);
                            Vec::new()
                        }
                    };
                    if let Some(tk) = tk0 {
                        let nkeys: Vec<String> = sim_t0.iter().map(|t| t.key.clone()).collect();
                        if !nkeys.is_empty() {
                            similar_edges.push((tk, nkeys));
                        }
                    }
                    if let Some(tk) = tk1 {
                        let nkeys: Vec<String> = sim_t1.iter().map(|t| t.key.clone()).collect();
                        if !nkeys.is_empty() {
                            similar_edges.push((tk, nkeys));
                        }
                    }
                    if v2_tracks.is_empty() {
                        let primary_station = Self::category_station(category_id);
                        let mut leg = Vec::new();
                        let _ = tokio::time::timeout(
                            Duration::from_secs(4),
                            self.add_legacy_station(
                                category_id,
                                &mut leg,
                                &mut errors,
                                &mut used,
                                &primary_station,
                                exclude_keys,
                                2,
                            ),
                        )
                        .await;
                        add_consensus(&mut consensus, &leg, 1.5);
                        collected.extend(leg);
                    } else {
                        add_consensus(&mut consensus, &v2_tracks, 2.0);
                        collected.extend(v2_tracks);
                    }
                    add_consensus(&mut consensus, &sim_t0, 1.5);
                    add_consensus(&mut consensus, &sim_t1, 1.4);
                    collected.extend(sim_t0);
                    collected.extend(sim_t1);
                    let sim_station_opt = brief_opt.and_then(|(_, _, sim_ids)| {
                        if sim_ids.is_empty() {
                            None
                        } else {
                            let pick = &sim_ids[(seed as usize + safe_page as usize) % sim_ids.len()];
                            Some(format!("artist:{}", pick))
                        }
                    });
                    let fav_station_opt = if liked_artist_ids.len() > 1 {
                        let alt_idx = (seed as usize + safe_page as usize + 1) % liked_artist_ids.len();
                        Some(format!("artist:{}", liked_artist_ids[alt_idx].0))
                    } else {
                        maybe_for_me_aid.as_deref().map(|aid| format!("artist:{}", aid))
                    };
                    let sim_fut = async {
                        match sim_station_opt.as_deref() {
                            Some(st_name) => {
                                let mut items = Vec::new();
                                let mut errs = Vec::new();
                                let mut u = Vec::new();
                                self.add_legacy_station(category_id, &mut items, &mut errs, &mut u, st_name, exclude_keys, 1).await;
                                (items, errs)
                            }
                            None => (Vec::new(), Vec::new()),
                        }
                    };
                    let fav_fut = async {
                        match fav_station_opt.as_deref() {
                            Some(st_name) => {
                                let mut items = Vec::new();
                                let mut errs = Vec::new();
                                let mut u = Vec::new();
                                self.add_legacy_station(category_id, &mut items, &mut errs, &mut u, st_name, exclude_keys, 1).await;
                                (items, errs)
                            }
                            None => (Vec::new(), Vec::new()),
                        }
                    };
                    let ((sim_tracks, sim_errs), (fav_tracks, fav_errs)) = tokio::join!(sim_fut, fav_fut);
                    errors.extend(sim_errs);
                    errors.extend(fav_errs);
                    if !sim_tracks.is_empty() {
                        add_consensus(&mut consensus, &sim_tracks, 1.6);
                        collected = interleave_tracks(collected, sim_tracks);
                    }
                    if !fav_tracks.is_empty() {
                        add_consensus(&mut consensus, &fav_tracks, 1.4);
                        collected = interleave_tracks(collected, fav_tracks);
                    }
                }
            }
            collected
        };
        let (mut collected, (enrich_pos, enrich_neg)) = tokio::join!(cat_fut, enrich_fut);
        if let Some(ep) = enrich_pos {
            similar_edges.push(ep);
        }
        if let Some(en) = enrich_neg {
            similar_edges.push(en);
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
                    1,
                )
                .await;
            }
        }

        let is_blocked_artist = |t: &Track| -> bool {
            is_artist_blocked_for_wave(&t.artist, blocked_artists)
        };
        let is_disliked_artist = |t: &Track| -> bool {
            !t.liked
                && artist_names_norm(&t.artist)
                    .iter()
                    .any(|a| disliked_artists.contains(a))
        };
        let is_hard_neg_artist = |t: &Track| -> bool {
            !t.liked && !t.artist_id.is_empty() && hard_neg_artist_ids.contains(&t.artist_id)
        };
        let filter_local = |items: &[Track], ek: &HashSet<String>, ep: &HashSet<String>, drop_neg_sim: bool| -> Vec<Track> {
            let mut dedup = Self::dedup_tracks(items.to_vec());
            dedup.retain(|t| {
                (t.source == "yandex" || t.local_path.is_some())
                    && is_wave_track_allowed_for_taste(t, category_id, current_year)
                    && (t.liked || !is_wave_niche_or_regional_genre(t, allowed_niche_genres))
                    && !is_blocked_artist(t)
                    && !is_disliked_artist(t)
                    && !is_hard_neg_artist(t)
                    && !(drop_neg_sim && !t.liked && neg_similar_keys.contains(&t.key))
                    && !ek.contains(&t.key)
                    && !ep.contains(&canonical_pair_key(&t.title, &t.artist))
            });
            dedup
        };

        let mut raw_pool = collected;
        let mut local_survivors = filter_local(&raw_pool, exclude_keys, exclude_pairs, true);
        if category_id == "weekly-new" && local_survivors.len() < 12 {
            let mut fallback_items = Self::dedup_tracks(raw_pool.clone());
            fallback_items.retain(|t| {
                (t.source == "yandex" || t.local_path.is_some())
                    && is_wave_track_allowed_for_taste(t, "for-me", current_year)
                    && t.release_year >= current_year - 1
                    && (t.liked || !is_wave_niche_or_regional_genre(t, allowed_niche_genres))
                    && !is_blocked_artist(t)
                    && !is_disliked_artist(t)
                    && !is_hard_neg_artist(t)
                    && !exclude_keys.contains(&t.key)
                    && !exclude_pairs.contains(&canonical_pair_key(&t.title, &t.artist))
            });
            let mut have_keys: HashSet<String> = local_survivors.iter().map(|t| t.key.clone()).collect();
            let mut have_pairs: HashSet<String> = local_survivors
                .iter()
                .map(|t| canonical_pair_key(&t.title, &t.artist))
                .collect();
            for t in fallback_items {
                let pk = canonical_pair_key(&t.title, &t.artist);
                if have_keys.insert(t.key.clone()) && have_pairs.insert(pk) {
                    local_survivors.push(t);
                }
            }
        }
        if local_survivors.len() < 16 && !raw_pool.is_empty() {
            let relaxed_first = filter_local(&raw_pool, session_exclude_keys, session_exclude_pairs, true);
            let mut have_keys: HashSet<String> = local_survivors.iter().map(|t| t.key.clone()).collect();
            let mut have_pairs: HashSet<String> = local_survivors
                .iter()
                .map(|t| canonical_pair_key(&t.title, &t.artist))
                .collect();
            for t in relaxed_first {
                let pk = canonical_pair_key(&t.title, &t.artist);
                if have_keys.insert(t.key.clone()) && have_pairs.insert(pk) {
                    local_survivors.push(t);
                }
            }
        }
        if local_survivors.len() < 16 && category_id != "ru-top" {
            let alt_stations: Vec<String> = match category_id {
                "world-top" => vec!["genre:foreignrap".to_string()],
                "calm" => vec!["mood:calm".to_string(), "genre:ambientgenre".to_string(), "genre:indie".to_string()],
                "happy" => vec!["mood:happy".to_string(), "genre:dance".to_string(), "genre:pop".to_string()],
                "energetic" => vec!["mood:energetic".to_string(), "genre:electronics".to_string(), "genre:dnb".to_string()],
                "gaming" => vec!["genre:phonkgenre".to_string(), "genre:dnb".to_string(), "genre:electronics".to_string()],
                "pop" => vec!["genre:ruspop".to_string(), "genre:pop".to_string()],
                "weekly-new" => vec!["genre:rusrap".to_string(), "genre:ruspop".to_string()],
                _ => {
                    let mut v = Vec::new();
                    if !liked_artist_ids.is_empty() {
                        let idx = (seed as usize + safe_page as usize + 2) % liked_artist_ids.len();
                        v.push(format!("artist:{}", liked_artist_ids[idx].0));
                    }
                    if v.is_empty() {
                        v.push("user:onyourwave".to_string());
                    }
                    v
                }
            };
            let start_idx = ((seed as usize).wrapping_add(safe_page as usize)) % alt_stations.len();
            let steps = alt_stations.len().min(3);
            let mut have_keys: HashSet<String> = local_survivors.iter().map(|t| t.key.clone()).collect();
            let mut have_pairs: HashSet<String> = local_survivors
                .iter()
                .map(|t| canonical_pair_key(&t.title, &t.artist))
                .collect();
            for step in 0..steps {
                if local_survivors.len() >= 28 {
                    break;
                }
                let st_name = alt_stations[(start_idx + step) % alt_stations.len()].as_str();
                if let Ok(Ok(more_alt)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    self.rotor_station_legacy(category_id, st_name, exclude_keys, 2),
                )
                .await
                {
                    if !more_alt.is_empty() {
                        let fresh_alt = filter_local(&more_alt, exclude_keys, exclude_pairs, true);
                        raw_pool.extend(more_alt);
                        for t in fresh_alt {
                            let pk = canonical_pair_key(&t.title, &t.artist);
                            if have_keys.insert(t.key.clone()) && have_pairs.insert(pk) {
                                local_survivors.push(t);
                            }
                        }
                    }
                }
            }
        }
        if local_survivors.len() < 12 && !raw_pool.is_empty() {
            let relaxed = filter_local(&raw_pool, session_exclude_keys, session_exclude_pairs, false);
            let mut have_keys: HashSet<String> = local_survivors.iter().map(|t| t.key.clone()).collect();
            let mut have_pairs: HashSet<String> = local_survivors
                .iter()
                .map(|t| canonical_pair_key(&t.title, &t.artist))
                .collect();
            for t in relaxed {
                let pk = canonical_pair_key(&t.title, &t.artist);
                if have_keys.insert(t.key.clone()) && have_pairs.insert(pk) {
                    local_survivors.push(t);
                }
            }
        }

        let unique_aids: Vec<String> = local_survivors
            .iter()
            .filter(|t| {
                !t.liked
                    && !t.artist_id.is_empty()
                    && !( !liked_artist_norms.is_empty()
                        && artist_names_norm(&t.artist)
                            .iter()
                            .any(|a| liked_artist_norms.contains(a)) )
            })
            .map(|t| t.artist_id.clone())
            .collect();
        let info_map = self.fetch_artist_info_batch(unique_aids).await;

        let mut unseen: Vec<Track> = local_survivors
            .iter()
            .filter(|t| self.is_track_popular_enough(t, &info_map, &liked_artist_norms, min_strict, min_hit))
            .cloned()
            .collect();
        if unseen.len() < 16 {
            let mut have_keys: HashSet<String> = unseen.iter().map(|t| t.key.clone()).collect();
            for t in &local_survivors {
                if unseen.len() >= 28 {
                    break;
                }
                if !have_keys.contains(&t.key)
                    && self.is_track_popular_enough(t, &info_map, &liked_artist_norms, 12_000, 10_000)
                {
                    have_keys.insert(t.key.clone());
                    unseen.push(t.clone());
                }
            }
        }
        if unseen.is_empty() && !local_survivors.is_empty() {
            unseen = local_survivors;
        }

        if unseen.is_empty() && !errors.is_empty() {
            return Err(errors.join(" · "));
        }
        let taste_rank = |t: &Track| -> f32 {
            let mut s = consensus.get(&t.key).copied().unwrap_or(0.0);
            s += pos_similar_boost.get(&t.key).copied().unwrap_or(0.0) * 0.45;
            if !t.liked && neg_similar_keys.contains(&t.key) {
                s -= 8.0;
            }
            if !t.artist_id.is_empty() {
                if let Some(&pa) = pos_artist_affinity.get(&t.artist_id) {
                    s += pa * if category_id == "for-me" { 0.85 } else { 0.45 };
                }
                if !t.liked {
                    if let Some(&na) = neg_artist_affinity.get(&t.artist_id) {
                        s -= na * 0.9;
                    }
                }
            }
            let art_norms = artist_names_norm(&t.artist);
            if art_norms.iter().any(|a| liked_artist_norms.contains(a)) {
                s += if category_id == "for-me" { 5.0 } else { 2.5 };
            }
            let gn = normalize_text(&t.genre);
            if !gn.is_empty() && preferred_genres.contains(&gn) {
                s += if category_id == "for-me" { 3.0 } else { 1.4 };
            }
            if !search_tokens.is_empty() {
                let hay_t = normalize_text(&t.title);
                let hay_a = normalize_text(&t.artist);
                if search_tokens.contains(&hay_a) || art_norms.iter().any(|a| search_tokens.contains(a)) {
                    s += if category_id == "for-me" { 3.5 } else { 1.8 };
                } else if search_tokens.contains(&hay_t) {
                    s += 1.5;
                }
            }
            if category_id == "ru-top" && personal_hit_keys.contains(&t.key) {
                s += 1.2;
            }
            s
        };
        let mut scored: Vec<(f32, Track)> = unseen
            .into_iter()
            .map(|t| (taste_rank(&t), t))
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let unseen: Vec<Track> = scored.into_iter().map(|(_, t)| t).collect();
        let unseen = cap_per_artist(unseen, if category_id == "for-me" { 3 } else { 2 }, 40);
        let mut seen_edge_seeds = HashSet::new();
        similar_edges.retain(|(sk, nks)| !sk.is_empty() && !nks.is_empty() && seen_edge_seeds.insert(sk.clone()));
        let (similar_artist_edges, artist_meta) = self.drain_artist_artifacts();
        Ok(WaveFetchResult {
            tracks: unseen,
            similar_edges,
            similar_artist_edges,
            artist_meta,
        })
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
            if is_path_inside_dir(&dest, &cache.covers_dir) {
                let _ = fs::remove_file(&dest);
            }
        }
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed.starts_with("https://") {
            let local = PathBuf::from(trimmed);
            if local.exists() && is_path_inside_dir(&local, &cache.covers_dir) {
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
            if is_path_inside_dir(&dest, &cache.covers_dir) {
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
        const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
        let _permit = self.cover_sem.acquire().await.ok()?;
        let mut bytes_opt = None;
        for attempt in 0..2 {
            let req = tokio::time::timeout(Duration::from_secs(10), self.images_http.get(url).send()).await;
            if let Ok(Ok(mut resp)) = req {
                if resp.status().is_success() {
                    if resp.content_length().unwrap_or(0) > MAX_IMAGE_BYTES as u64 {
                        return None;
                    }
                    let mut buf = Vec::new();
                    let mut ok = true;
                    loop {
                        match tokio::time::timeout(Duration::from_secs(15), resp.chunk()).await {
                            Ok(Ok(Some(chunk))) => {
                                if buf.len() + chunk.len() > MAX_IMAGE_BYTES {
                                    ok = false;
                                    break;
                                }
                                buf.extend_from_slice(&chunk);
                            }
                            Ok(Ok(None)) => break,
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok && buf.len() > 128 {
                        bytes_opt = Some(buf);
                        break;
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
                if atomic_replace_file_fast(&tmp, &dest_bg) {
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
        50_000
    } else if seed_listeners >= 100_000 {
        25_000
    } else if seed_listeners >= 20_000 {
        10_000
    } else if seed_listeners >= 5_000 {
        5_000
    } else {
        2_000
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

fn add_consensus(scores: &mut HashMap<String, f32>, tracks: &[Track], weight: f32) {
    for (idx, t) in tracks.iter().enumerate() {
        let boost = weight / (idx as f32 + 2.0).log2();
        *scores.entry(t.key.clone()).or_insert(0.0) += boost;
    }
}

fn cap_per_artist(tracks: Vec<Track>, max_per_artist: usize, limit: usize) -> Vec<Track> {
    let hashes: Vec<u64> = tracks
        .iter()
        .map(|t| {
            artist_names_norm(&t.artist)
                .into_iter()
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| crate::ffi::fnv1a_u64(&s))
                .unwrap_or(0)
        })
        .collect();
    if let Some(indices) = crate::ffi::cap_per_artist_indices(&hashes, max_per_artist, limit) {
        let mut slots: Vec<Option<Track>> = tracks.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(indices.len());
        for idx in indices {
            if let Some(slot) = slots.get_mut(idx) {
                if let Some(t) = slot.take() {
                    out.push(t);
                }
            }
        }
        return out;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(limit.min(tracks.len()));
    let mut overflow = Vec::new();
    for t in tracks {
        let primary = artist_names_norm(&t.artist).into_iter().next().unwrap_or_default();
        if !primary.is_empty() {
            let c = counts.entry(primary).or_insert(0);
            if *c >= max_per_artist {
                overflow.push(t);
                continue;
            }
            *c += 1;
        }
        kept.push(t);
        if kept.len() >= limit {
            break;
        }
    }
    if kept.len() < limit {
        for t in overflow {
            kept.push(t);
            if kept.len() >= limit {
                break;
            }
        }
    }
    kept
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
        "поп" | "pop" => Some("genre:ruspop"),
        "рок" | "rock" => Some("genre:rock"),
        "альт-рок" | "альт рок" | "alternative" => Some("genre:alternative"),
        "инди" | "indie" => Some("genre:indie"),
        "джаз" | "jazz" => Some("genre:jazz"),
        "классика" | "classical" => Some("genre:classical"),
        "метал" | "metal" => Some("genre:metal"),
        _ => None,
    }
}


