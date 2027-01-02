use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::models::{contains_cyrillic, is_public_https_url, is_safe_api_segment, make_track_key, Track};

const BASE_URL: &str = "https://api.music.yandex.net";
const SIGN_SECRET: &str = "kzqU4XhfCaY6B6JTHODeq5";
const CLIENT_HEADER: &str = "YandexMusicDesktopAppWindows/5.42.0";
const PREFERRED_CODECS: [&str; 3] = ["mp3", "flac", "flac-mp4"];
const AUDIO_CODECS: [&str; 5] = ["mp3", "flac", "aac", "aac-mp4", "flac-mp4"];

pub const NO_TOKEN_MESSAGE: &str =
    "Токен Яндекс Музыки не указан. Войдите с помощью OAuth-токена.";

#[derive(Clone, Debug)]
pub struct AccountInfo {
    pub login: String,
    pub has_plus: bool,
}

#[derive(Clone, Debug)]
pub enum TokenCheckError {
    Unauthorized(String),
    Network(String),
}

impl TokenCheckError {
    pub fn message(&self) -> &str {
        match self {
            TokenCheckError::Unauthorized(m) | TokenCheckError::Network(m) => m.as_str(),
        }
    }
}

pub async fn verify_token(http: &Client, raw_token: &str) -> Result<AccountInfo, TokenCheckError> {
    let token = raw_token.trim();
    if token.is_empty() {
        return Err(TokenCheckError::Unauthorized(
            "Введите OAuth-токен Яндекс Музыки.".to_string(),
        ));
    }
    if token.len() < 16 || !token.is_ascii() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(TokenCheckError::Unauthorized(
            "Неверный формат токена. Вставьте сам токен (y0_...) или полную ссылку с access_token=.".to_string(),
        ));
    }

    let url = format!("{}/account/status", BASE_URL);
    let resp = http
        .get(&url)
        .header("Authorization", format!("OAuth {}", token))
        .header("X-Yandex-Music-Client", CLIENT_HEADER)
        .header("X-Yandex-Music-Frontend", "new")
        .header("X-Yandex-Music-Without-Invocation-Info", "1")
        .send()
        .await
        .map_err(|e| {
            TokenCheckError::Network(format!(
                "Нет связи с Яндекс Музыкой: проверьте интернет и повторите ({})",
                e
            ))
        })?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| TokenCheckError::Network(format!("Ошибка чтения ответа Яндекс Музыки: {}", e)))?;

    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(TokenCheckError::Unauthorized(format!(
            "Токен недействителен или истёк (HTTP {}). Проверьте токен или получите новый по инструкции ниже.",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        let detail = extract_error_detail(&text);
        return Err(TokenCheckError::Network(format!(
            "Яндекс Музыка вернула HTTP {}{}{}",
            status.as_u16(),
            if detail.is_empty() { "" } else { " — " },
            detail
        )));
    }

    let val: Value = serde_json::from_str(&text)
        .map_err(|_| TokenCheckError::Network("Некорректный ответ от сервера Яндекс Музыки.".to_string()))?;
    let res = unwrap_result(val);
    let acct = res.get("account");
    let uid = acct
        .and_then(|a| a.get("uid"))
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    let login = acct
        .and_then(|a| a.get("login"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let has_plus = res
        .get("plus")
        .and_then(|p| p.get("hasPlus"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if uid == 0 && login.is_empty() {
        return Err(TokenCheckError::Unauthorized(
            "Этот токен не привязан к аккаунту Яндекс Музыки (проверьте, что скопировали его полностью)."
                .to_string(),
        ));
    }

    let shown = if !login.is_empty() {
        login
    } else {
        format!("uid {uid}")
    };
    Ok(AccountInfo {
        login: shown,
        has_plus,
    })
}

#[derive(Clone, Debug)]
pub struct ResolvedStream {
    pub url: String,
    pub urls: Vec<String>,
    pub ext: String,
    pub lossless: bool,
    pub bitrate_kbps: i32,
}

#[derive(Clone, Debug, Default)]
pub struct RotorBatch {
    pub tracks: Vec<Track>,
    pub batch_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RotorSessionBatch {
    pub radio_session_id: String,
    pub batch_id: Option<String>,
    pub tracks: Vec<Track>,
}

#[derive(Clone)]
pub struct YandexClient {
    http: Client,
    token: Arc<RwLock<Option<String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaylistRef {
    Uuid(String),
    UserKind { owner: String, kind: String },
}

pub fn parse_playlist_ref(raw: &str) -> Option<PlaylistRef> {
    let s = raw.trim().split('?').next()?.split('#').next()?.trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    let path_part = if s.contains("://") {
        let parsed = reqwest::Url::parse(s).ok()?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
            return None;
        }
        let host = parsed.host_str()?.to_ascii_lowercase();
        if !matches!(
            host.as_str(),
            "music.yandex.ru" | "music.yandex.by" | "music.yandex.kz" | "music.yandex.com"
        ) {
            return None;
        }
        parsed.path().trim_end_matches('/').to_string()
    } else {
        s.to_string()
    };
    if let Some(pos) = path_part.find("/users/") {
        let rest = &path_part[pos + "/users/".len()..];
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 3 && parts[1].eq_ignore_ascii_case("playlists") {
            let owner = parts[0];
            let kind = parts[2];
            if is_safe_api_segment(owner) && is_safe_api_segment(kind) {
                return Some(PlaylistRef::UserKind {
                    owner: owner.to_string(),
                    kind: kind.to_string(),
                });
            }
            return None;
        }
    }
    if let Some(pos) = path_part.find("/playlists/") {
        let after = &path_part[pos + "/playlists/".len()..];
        let id = after.split('/').next().unwrap_or("").trim();
        if id.len() >= 8 && is_safe_api_segment(id) {
            return Some(PlaylistRef::Uuid(id.to_string()));
        }
        return None;
    }
    if path_part.len() >= 8 && !path_part.contains('/') && !path_part.contains(' ') && is_safe_api_segment(&path_part) {
        return Some(PlaylistRef::Uuid(path_part));
    }
    None
}

impl YandexClient {
    pub fn new(http: Client, token: Option<String>) -> Self {
        Self {
            http,
            token: Arc::new(RwLock::new(token.filter(|t| !t.trim().is_empty()))),
        }
    }

    pub fn set_token(&self, token: Option<String>) {
        let cleaned = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = cleaned;
    }

    pub fn has_token(&self) -> bool {
        self.token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn token_value(&self) -> Result<String, String> {
        self.token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| NO_TOKEN_MESSAGE.to_string())
    }

    pub async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
        let token = self.token_value()?;
        let url = format!("{}{}", BASE_URL, path);
        let mut req = self
            .http
            .get(&url)
            .header("Authorization", format!("OAuth {}", token))
            .header("X-Yandex-Music-Client", CLIENT_HEADER)
            .header("X-Yandex-Music-Frontend", "new")
            .header("X-Yandex-Music-Without-Invocation-Info", "1");
        if !query.is_empty() {
            req = req.query(query);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("Яндекс Музыка: сеть недоступна ({})", e))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("Яндекс Музыка: {}", e))?;
        if !status.is_success() {
            let detail = extract_error_detail(&text);
            let msg = if status.as_u16() == 401 {
                format!(
                    "Яндекс Музыка: неверный или просроченный токен (HTTP 401){}{}",
                    if detail.is_empty() { "" } else { " — " },
                    detail
                )
            } else {
                format!(
                    "Яндекс Музыка: HTTP {}{}{}",
                    status.as_u16(),
                    if detail.is_empty() { "" } else { " — " },
                    detail
                )
            };
            return Err(msg);
        }
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| format!("Яндекс Музыка: некорректный ответ ({})", e))?;
        Ok(unwrap_result(val))
    }

    pub async fn post_json(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: &Value,
    ) -> Result<Value, String> {
        let token = self.token_value()?;
        let url = format!("{}{}", BASE_URL, path);
        let mut req = self
            .http
            .post(&url)
            .header("Authorization", format!("OAuth {}", token))
            .header("X-Yandex-Music-Client", CLIENT_HEADER)
            .header("X-Yandex-Music-Frontend", "new")
            .header("X-Yandex-Music-Without-Invocation-Info", "1")
            .json(body);
        if !query.is_empty() {
            req = req.query(query);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("Яндекс Музыка: сеть недоступна ({})", e))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("Яндекс Музыка: не удалось прочитать ответ ({})", e))?;
        parse_post_json_body(status.as_u16(), &text)
    }

    pub async fn rotor_session_new(
        &self,
        seeds: &[String],
        settings: Option<(&str, &str, &str)>,
    ) -> Result<RotorSessionBatch, String> {
        let mut payload = serde_json::json!({
            "seeds": seeds,
            "includeTracksInResponse": true,
        });
        if let Some((me, div, lang)) = settings {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "settings".to_string(),
                    serde_json::json!({
                        "moodEnergy": me,
                        "diversity": div,
                        "language": lang,
                    }),
                );
            }
        }
        let val = self.post_json("/rotor/session/new", &[], &payload).await?;
        let radio_session_id = val
            .get("radioSessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if radio_session_id.is_empty() {
            return Err("Rotor v2 не вернул radioSessionId".to_string());
        }
        let batch_id = val
            .get("batchId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let mut tracks = Vec::new();
        if let Some(seq) = val.get("sequence").and_then(|s| s.as_array()) {
            for item in seq {
                if item.get("type").and_then(|t| t.as_str()) == Some("track") {
                    if let Some(t) = item.get("track").and_then(parse_track) {
                        tracks.push(t);
                    }
                }
            }
        }
        Ok(RotorSessionBatch {
            radio_session_id,
            batch_id,
            tracks,
        })
    }

    pub async fn rotor_session_tracks(
        &self,
        session_id: &str,
        queue: &[String],
    ) -> Result<RotorBatch, String> {
        if !crate::models::is_safe_api_segment(session_id) {
            return Err("Некорректный идентификатор сессии".to_string());
        }
        let payload = serde_json::json!({
            "queue": queue,
        });
        let path = format!("/rotor/session/{}/tracks", session_id);
        let val = self.post_json(&path, &[], &payload).await?;
        let mut tracks = Vec::new();
        if let Some(seq) = val.get("sequence").and_then(|s| s.as_array()) {
            for item in seq {
                if item.get("type").and_then(|t| t.as_str()) == Some("track") {
                    if let Some(t) = item.get("track").and_then(parse_track) {
                        tracks.push(t);
                    }
                }
            }
        }
        let batch_id = val
            .get("batchId")
            .and_then(|b| b.as_str())
            .map(|s| s.to_string());
        Ok(RotorBatch { tracks, batch_id })
    }

    pub async fn rotor_session_feedback(
        &self,
        session_id: &str,
        batch_id: Option<&str>,
        event_type: &str,
        track_id: Option<&str>,
        total_played_secs: Option<f32>,
    ) -> Result<(), String> {
        if !crate::models::is_safe_api_segment(session_id) {
            return Err("Некорректный идентификатор сессии".to_string());
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let ts = unix_to_iso8601(now_secs);
        let mut event = serde_json::json!({
            "type": event_type,
            "timestamp": ts,
        });
        if let Some(obj) = event.as_object_mut() {
            if let Some(tid) = track_id {
                if !tid.is_empty() {
                    obj.insert("trackId".to_string(), Value::String(tid.to_string()));
                }
            }
            if let Some(secs) = total_played_secs {
                obj.insert("totalPlayedSeconds".to_string(), serde_json::json!(secs.max(0.0)));
            }
            if event_type == "radioStarted" {
                obj.insert(
                    "from".to_string(),
                    Value::String("desktop_win-home-rup_main-radio-default".to_string()),
                );
            }
        }
        let mut body = serde_json::json!({ "event": event });
        if let Some(bid) = batch_id {
            if !bid.is_empty() {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("batchId".to_string(), Value::String(bid.to_string()));
                }
            }
        }
        let path = format!("/rotor/session/{}/feedback", session_id);
        let _ = self.post_json(&path, &[], &body).await?;
        Ok(())
    }

    pub async fn rotor_feedback(
        &self,
        station: &str,
        batch_id: Option<&str>,
        event_type: &str,
        track_id: Option<&str>,
        total_played_secs: Option<f32>,
    ) -> Result<(), String> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let ts = unix_to_iso8601(now_secs);
        let mut payload = serde_json::json!({
            "type": event_type,
            "timestamp": ts,
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(tid) = track_id {
                if !tid.is_empty() {
                    obj.insert("trackId".to_string(), Value::String(tid.to_string()));
                }
            }
            if let Some(secs) = total_played_secs {
                obj.insert(
                    "totalPlayedSeconds".to_string(),
                    serde_json::json!(secs.max(0.0)),
                );
            }
            if event_type == "radioStarted" {
                obj.insert(
                    "from".to_string(),
                    Value::String("desktop_win-home-rup_main-radio-default".to_string()),
                );
            }
        }
        let mut query = Vec::new();
        if let Some(bid) = batch_id {
            if !bid.is_empty() {
                query.push(("batch-id", bid.to_string()));
            }
        }
        if !is_safe_api_segment(station) {
            return Err("Некорректный идентификатор станции".to_string());
        }
        let path = format!("/rotor/station/{}/feedback", station);
        let _ = self.post_json(&path, &query, &payload).await?;
        Ok(())
    }

    pub async fn search_tracks(&self, text: &str) -> Result<Vec<Track>, String> {
        let val = self
            .get_json(
                "/search",
                &[
                    ("text", text.to_string()),
                    ("type", "track".to_string()),
                    ("page", "0".to_string()),
                    ("nocorrect", "false".to_string()),
                ],
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val
            .get("tracks")
            .and_then(|t| t.get("results"))
            .and_then(|r| r.as_array())
        {
            for item in arr {
                if let Some(t) = parse_track(item) {
                    out.push(t);
                }
            }
        }
        Ok(out)
    }

    pub async fn search_artists(&self, text: &str) -> Result<Vec<Value>, String> {
        let val = self
            .get_json(
                "/search",
                &[
                    ("text", text.to_string()),
                    ("type", "artist".to_string()),
                    ("page", "0".to_string()),
                    ("nocorrect", "false".to_string()),
                ],
            )
            .await?;
        Ok(val
            .get("artists")
            .and_then(|a| a.get("results"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn search_albums(&self, text: &str) -> Result<Vec<Value>, String> {
        let val = self
            .get_json(
                "/search",
                &[
                    ("text", text.to_string()),
                    ("type", "album".to_string()),
                    ("page", "0".to_string()),
                    ("nocorrect", "false".to_string()),
                ],
            )
            .await?;
        Ok(val
            .get("albums")
            .and_then(|a| a.get("results"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn chart_tracks(&self, _region: &str) -> Result<Vec<Track>, String> {
        let val = self.get_json("/landing3/chart/russia", &[]).await?;
        let mut out = Vec::new();
        if let Some(arr) = val
            .get("chart")
            .and_then(|c| c.get("tracks"))
            .and_then(|t| t.as_array())
        {
            for pos in arr {
                let obj = pos.get("track").unwrap_or(pos);
                if is_ugc_track(obj) {
                    continue;
                }
                if let Some(t) = parse_track(obj) {
                    out.push(t);
                }
            }
        } else if let Some(arr) = val.get("chartPositions").and_then(|c| c.as_array()) {
            for pos in arr {
                let obj = pos.get("track").unwrap_or(pos);
                if is_ugc_track(obj) {
                    continue;
                }
                if let Some(t) = parse_track(obj) {
                    out.push(t);
                }
            }
        }
        Ok(out)
    }

    pub async fn new_release_album_ids(&self, _region: &str) -> Result<Vec<String>, String> {
        let val = self.get_json("/landing3/new-releases", &[]).await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("newReleases").and_then(|n| n.as_array()) {
            for item in arr {
                let id_opt = val_to_string(item).or_else(|| {
                    item.get("album")
                        .and_then(|a| a.get("id"))
                        .and_then(val_to_string)
                });
                if let Some(id) = id_opt {
                    if !id.is_empty() && !out.contains(&id) {
                        out.push(id);
                    }
                }
            }
        }
        Ok(out)
    }

    pub async fn playlist_tracks_raw(&self, owner: &str, kind: &str) -> Result<Vec<Track>, String> {
        if !is_safe_api_segment(owner) || !is_safe_api_segment(kind) {
            return Err("Некорректный идентификатор плейлиста".to_string());
        }
        let path = format!("/users/{}/playlists/{}", owner, kind);
        let val = self.get_json(&path, &[]).await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("tracks").and_then(|t| t.as_array()) {
            for item in arr {
                let obj = item.get("track").unwrap_or(item);
                if is_ugc_track(obj) {
                    continue;
                }
                if let Some(t) = parse_track(obj) {
                    out.push(t);
                }
            }
        }
        Ok(out)
    }

    pub async fn rotor_tracks(&self, station: &str, queue_track_id: Option<&str>) -> Result<RotorBatch, String> {
        if !is_safe_api_segment(station) {
            return Err("Некорректный идентификатор станции".to_string());
        }
        let path = format!("/rotor/station/{}/tracks", station);
        let mut query: Vec<(&str, String)> = vec![("settings2", "true".to_string())];
        if let Some(q) = queue_track_id {
            if !q.is_empty() {
                query.push(("queue", q.to_string()));
            }
        }
        let val = self.get_json(&path, &query).await?;
        let mut out = Vec::new();
        if let Some(seq) = val.get("sequence").and_then(|s| s.as_array()) {
            for item in seq {
                if item.get("type").and_then(|t| t.as_str()) == Some("track") {
                    if let Some(t) = item.get("track").and_then(parse_track) {
                        out.push(t);
                    }
                }
            }
        }
        let batch = val
            .get("batchId")
            .and_then(|b| b.as_str())
            .map(|s| s.to_string());
        Ok(RotorBatch {
            tracks: out,
            batch_id: batch,
        })
    }

    pub async fn artist_raw(&self, artist_id: &str) -> Result<Value, String> {
        if !is_safe_api_segment(artist_id) {
            return Err("Некорректный идентификатор артиста".to_string());
        }
        self.get_json(&format!("/artists/{}/brief-info", artist_id), &[])
            .await
    }

    pub async fn artist_fallback_raw(&self, artist_id: &str) -> Result<Value, String> {
        if !is_safe_api_segment(artist_id) {
            return Err("Некорректный идентификатор артиста".to_string());
        }
        self.get_json(&format!("/artists/{}", artist_id), &[]).await
    }

    pub async fn artist_tracks_raw(&self, artist_id: &str, page: u32, page_size: u32) -> Result<Value, String> {
        if !is_safe_api_segment(artist_id) {
            return Err("Некорректный идентификатор артиста".to_string());
        }
        self.get_json(
            &format!("/artists/{}/tracks", artist_id),
            &[
                ("page", page.to_string()),
                ("pageSize", page_size.to_string()),
            ],
        )
        .await
    }

    pub async fn artist_similar_raw(&self, artist_id: &str) -> Result<Value, String> {
        if !is_safe_api_segment(artist_id) {
            return Err("Некорректный идентификатор артиста".to_string());
        }
        self.get_json(&format!("/artists/{}/similar", artist_id), &[])
            .await
    }

    pub async fn track_similar_raw(&self, track_id: &str) -> Result<Value, String> {
        if !is_safe_api_segment(track_id) {
            return Err("Некорректный идентификатор трека".to_string());
        }
        self.get_json(&format!("/tracks/{}/similar", track_id), &[])
            .await
    }

    pub async fn artist_direct_albums_raw(
        &self,
        artist_id: &str,
        page: u32,
        page_size: u32,
    ) -> Result<Value, String> {
        if !is_safe_api_segment(artist_id) {
            return Err("Некорректный идентификатор артиста".to_string());
        }
        self.get_json(
            &format!("/artists/{}/direct-albums", artist_id),
            &[
                ("page", page.to_string()),
                ("pageSize", page_size.to_string()),
            ],
        )
        .await
    }

    pub async fn album_with_tracks_raw(&self, album_id: &str) -> Result<Value, String> {
        if !is_safe_api_segment(album_id) {
            return Err("Некорректный идентификатор альбома".to_string());
        }
        self.get_json(
            &format!("/albums/{}/with-tracks", album_id),
            &[
                ("resumeStream", "false".to_string()),
                ("richTracks", "true".to_string()),
                ("withListeningFinished", "false".to_string()),
            ],
        )
        .await
    }

    pub async fn fetch_playlist_tracks(&self, raw_url: &str) -> Result<(String, Vec<Track>), String> {
        let pref = parse_playlist_ref(raw_url).ok_or_else(|| {
            "Неверная ссылка на плейлист. Пример: https://music.yandex.ru/playlists/lk.b7322ceb-..."
                .to_string()
        })?;
        let val = match pref {
            PlaylistRef::UserKind { owner, kind } => {
                self.get_json(
                    &format!("/users/{owner}/playlists/{kind}"),
                    &[("rich-tracks", "true".to_string())],
                )
                .await?
            }
            PlaylistRef::Uuid(uuid) => {
                let first = self
                    .get_json(
                        &format!("/playlist/{uuid}"),
                        &[("rich-tracks", "true".to_string())],
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(e) => {
                        if let Some(stripped) = uuid.strip_prefix("lk.") {
                            self.get_json(
                                &format!("/playlist/{stripped}"),
                                &[("rich-tracks", "true".to_string())],
                            )
                            .await
                            .map_err(|_| e)?
                        } else {
                            return Err(e);
                        }
                    }
                }
            }
        };
        let title = val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Плейлист")
            .trim()
            .to_string();
        let mut tracks = Vec::new();
        if let Some(arr) = val.get("tracks").and_then(|v| v.as_array()) {
            for item in arr {
                let track_obj = item.get("track").unwrap_or(item);
                if let Some(t) = parse_track(track_obj) {
                    tracks.push(t);
                }
            }
        }
        Ok((title, tracks))
    }

    pub async fn resolve_stream(&self, track_id: &str) -> Result<ResolvedStream, String> {
        let first_err = match self.resolve_stream_with_codecs(track_id, &["mp3"], &["nq", "lq"]).await {
            Ok(s) => return Ok(s),
            Err(e) => {
                if is_fatal_stream_err(&e) {
                    return Err(e);
                }
                e
            }
        };
        match self.resolve_stream_with_codecs(track_id, &PREFERRED_CODECS, &["nq", "lq"]).await {
            Ok(s) => return Ok(s),
            Err(e) if is_fatal_stream_err(&e) => return Err(e),
            Err(_) => {}
        }
        match self.resolve_stream_with_codecs(track_id, &AUDIO_CODECS, &["nq", "lq"]).await {
            Ok(s) => Ok(s),
            Err(e) if is_fatal_stream_err(&e) => Err(e),
            Err(primary_err) => self
                .resolve_stream_legacy(track_id, false)
                .await
                .map_err(|_| if primary_err.is_empty() { first_err } else { primary_err }),
        }
    }

    pub async fn resolve_stream_mp3(&self, track_id: &str) -> Result<ResolvedStream, String> {
        match self.resolve_stream_with_codecs(track_id, &["mp3"], &["nq", "lq"]).await {
            Ok(s) => Ok(s),
            Err(primary_err) => self
                .resolve_stream_legacy(track_id, true)
                .await
                .map_err(|_| primary_err),
        }
    }

    async fn resolve_stream_legacy(&self, track_id: &str, mp3_only: bool) -> Result<ResolvedStream, String> {
        let _ = self.token_value()?;
        if !is_safe_api_segment(track_id) {
            return Err("Некорректный идентификатор трека".to_string());
        }
        let path = format!("/tracks/{}/download-info", track_id);
        let val = self.get_json(&path, &[]).await?;
        let arr = val
            .as_array()
            .ok_or_else(|| "Пустой download-info".to_string())?;
        let mut best: Option<(i32, String, String)> = None;
        for item in arr {
            let codec = item
                .get("codec")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if mp3_only && codec != "mp3" {
                continue;
            }
            if !matches!(codec.as_str(), "mp3" | "aac" | "he-aac" | "flac") {
                continue;
            }
            let bitrate = item
                .get("bitrateInKbps")
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as i32;
            let info_url = item
                .get("downloadInfoUrl")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if info_url.is_empty() {
                continue;
            }
            if best.as_ref().map(|(b, _, _)| bitrate > *b).unwrap_or(true) {
                best = Some((bitrate, codec, info_url));
            }
        }
        let (bitrate, codec, raw_info_url) = best.ok_or_else(|| "Нет подходящего download-info".to_string())?;
        let info_url = if let Some(rest) = raw_info_url.strip_prefix("http://") {
            format!("https://{}", rest)
        } else {
            raw_info_url
        };
        if !crate::models::is_public_https_url(&info_url) {
            return Err("Небезопасный URL download-info".to_string());
        }
        let xml = self
            .http
            .get(&info_url)
            .send()
            .await
            .map_err(|e| format!("Ошибка загрузки XML download-info: {}", e))?
            .text()
            .await
            .map_err(|e| format!("Ошибка чтения XML download-info: {}", e))?;
        let host = extract_xml_tag(&xml, "host").ok_or_else(|| "Нет host в download-info".to_string())?;
        let host_ok = !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        if !host_ok {
            return Err("Некорректный host в download-info".to_string());
        }
        let dpath = extract_xml_tag(&xml, "path").ok_or_else(|| "Нет path в download-info".to_string())?;
        let ts = extract_xml_tag(&xml, "ts").ok_or_else(|| "Нет ts в download-info".to_string())?;
        let s_val = extract_xml_tag(&xml, "s").ok_or_else(|| "Нет s в download-info".to_string())?;
        let path_trimmed = dpath.strip_prefix('/').unwrap_or(&dpath);
        let sign_src = format!("XGRlBW9FXlekgbPrRHuSiA{}{}", path_trimmed, s_val);
        let sign = md5_hex(sign_src.as_bytes());
        let url = format!("https://{}/get-{}/{}/{}{}", host, codec, sign, ts, dpath);
        Ok(ResolvedStream {
            urls: vec![url.clone()],
            url,
            ext: map_codec_ext(&codec).to_string(),
            lossless: codec.starts_with("flac"),
            bitrate_kbps: bitrate.max(0),
        })
    }

    async fn resolve_stream_with_codecs(
        &self,
        track_id: &str,
        codecs: &[&str],
        qualities: &[&str],
    ) -> Result<ResolvedStream, String> {
        let _ = self.token_value()?;
        let codecs_joined = codecs.join(",");
        let codecs_sign: String = codecs.concat();
        let mut last_err = String::from("Яндекс Музыка: не удалось получить ссылку на трек");

        for &quality in qualities {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let sign_data = format!("{}{}{}{}{}", ts, track_id, quality, codecs_sign, "raw");
            let sign = base64_encode(&hmac_sha256(SIGN_SECRET.as_bytes(), sign_data.as_bytes()));
            let sign = sign.trim_end_matches('=').to_string();

            for attempt in 0..2 {
                let query = vec![
                    ("ts", ts.to_string()),
                    ("trackId", track_id.to_string()),
                    ("quality", quality.to_string()),
                    ("codecs", codecs_joined.clone()),
                    ("transports", "raw".to_string()),
                    ("sign", sign.clone()),
                ];
                let val = match self.get_json("/get-file-info", &query).await {
                    Ok(v) => v,
                    Err(e) => {
                        let fatal = e.contains("HTTP 400")
                            || e.contains("HTTP 401")
                            || e.contains("HTTP 403")
                            || e.contains("HTTP 404");
                        last_err = e;
                        if !fatal && attempt == 0 {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            continue;
                        }
                        break;
                    }
                };
                let Some(info) = val.get("downloadInfo") else {
                    last_err = format!("Яндекс Музыка: пустой ответ get-file-info ({})", quality);
                    break;
                };
                let returned_id = info.get("trackId").and_then(val_to_string).unwrap_or_default();
                if returned_id != track_id {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    last_err = format!(
                        "Яндекс Музыка: вместо трека {} получен рекламный поток {}",
                        track_id, returned_id
                    );
                    continue;
                }
                let mut urls: Vec<String> = Vec::new();
                if let Some(s) = info.get("url").and_then(|u| u.as_str()).map(str::trim) {
                    if is_public_https_url(s) {
                        urls.push(s.to_string());
                    }
                }
                if let Some(arr) = info.get("urls").and_then(|u| u.as_array()) {
                    for u in arr {
                        if let Some(s) = u.as_str().map(str::trim) {
                            if is_public_https_url(s) && !urls.iter().any(|x| x == s) {
                                urls.push(s.to_string());
                            }
                        }
                    }
                }
                let Some(url) = urls.first().cloned() else {
                    last_err = format!("Яндекс Музыка: пустая ссылка потока ({})", quality);
                    break;
                };
                let codec_raw = info.get("codec").and_then(|c| c.as_str()).unwrap_or("mp3");
                let ext = map_codec_ext(codec_raw).to_string();
                let lossless = codec_raw.to_ascii_lowercase().starts_with("flac");
                let bitrate = info
                    .get("bitrate")
                    .or_else(|| info.get("bitrateInKbps"))
                    .and_then(|b| b.as_i64())
                    .unwrap_or(0) as i32;
                return Ok(ResolvedStream {
                    url,
                    urls,
                    ext,
                    lossless,
                    bitrate_kbps: bitrate.max(0),
                });
            }
        }
        Err(last_err)
    }
}

fn is_fatal_stream_err(e: &str) -> bool {
    e.contains("HTTP 401")
        || e.contains("HTTP 403")
        || e.contains("HTTP 404")
        || e == NO_TOKEN_MESSAGE
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let val = xml[start..end].trim();
    if val.is_empty() { None } else { Some(val.to_string()) }
}

fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let orig_bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&orig_bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for w in [a0, b0, c0, d0] {
        for b in w.to_le_bytes() {
            out.push_str(&format!("{:02x}", b));
        }
    }
    out
}

fn parse_post_json_body(status: u16, text: &str) -> Result<Value, String> {
    if !(200..300).contains(&status) {
        let msg = match status {
            401 => "Яндекс Музыка: недействительный или истёкший OAuth-токен (HTTP 401)".to_string(),
            403 => "Яндекс Музыка: доступ запрещён (HTTP 403)".to_string(),
            429 => "Яндекс Музыка: превышен лимит запросов (HTTP 429)".to_string(),
            500..=599 => format!("Яндекс Музыка: ошибка сервера (HTTP {})", status),
            _ => format!("Яндекс Музыка: HTTP {}", status),
        };
        return Err(msg);
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let val: Value = serde_json::from_str(text)
        .map_err(|e| format!("Яндекс Музыка: некорректный JSON ответа ({})", e))?;
    Ok(unwrap_result(val))
}

fn unwrap_result(val: Value) -> Value {
    match val {
        Value::Object(mut m) => m.remove("result").unwrap_or(Value::Object(m)),
        other => other,
    }
}

fn extract_error_detail(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(e) = v.get("error") {
            if let Some(m) = e.get("message").and_then(|m| m.as_str()) {
                let n = e.get("name").and_then(|n| n.as_str()).unwrap_or("");
                return if n.is_empty() {
                    m.to_string()
                } else {
                    format!("{}: {}", n, m)
                };
            }
        }
        if let Some(m) = v.get("errorMessage").and_then(|m| m.as_str()) {
            return m.to_string();
        }
        if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            return m.to_string();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.chars().take(160).collect()
    }
}

pub fn val_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn normalize_cover_uri(raw: &str, size: &str) -> String {
    let r = raw.trim();
    if r.is_empty() {
        return String::new();
    }
    let size = if size.is_empty() { "600x600" } else { size };
    let mut s = if r.starts_with("http://") {
        format!("https://{}", &r["http://".len()..])
    } else if r.starts_with("https://") {
        r.to_string()
    } else {
        format!("https://{}", r.trim_start_matches("//"))
    };
    if s.contains("%%") {
        s = s.replace("%%", size);
    }
    s
}

pub fn map_release_type(kind: &str, track_count: i64) -> String {
    match kind.trim().to_ascii_lowercase().as_str() {
        "single" => "Сингл".to_string(),
        "ep" => "EP".to_string(),
        "album" | "compilation" | "live" | "mixtape" => "Альбом".to_string(),
        "" => {
            if track_count <= 1 {
                "Сингл".to_string()
            } else {
                "Альбом".to_string()
            }
        }
        _ => {
            if track_count <= 1 {
                "Сингл".to_string()
            } else {
                "Альбом".to_string()
            }
        }
    }
}

pub fn map_genre_tag(tag: &str) -> String {
    let low = tag.trim().to_ascii_lowercase();
    match low.as_str() {
        "" => String::new(),
        "phonk" | "phonkgenre" | "drift phonk" => "Фонк".to_string(),
        "electronic" | "electronics" | "edm" | "edmgenre" | "dance" | "house" | "techno" | "trance"
        | "dnb" | "drum and bass" | "dubstep" | "dancepop" | "electro" => "Электроника".to_string(),
        "postpunk" | "post-punk" | "post rock" | "postrock" => "Пост-панк".to_string(),
        "ambient" | "ambientgenre" | "chillout" => "Эмбиент".to_string(),
        "synthwave" | "retrowave" => "Синтвейв".to_string(),
        "ruspop" | "pop" | "poprock" => "Поп".to_string(),
        "rusrap" | "foreignrap" | "rap" | "hip-hop" | "hiphop" | "hip hop" | "trap" => "Рэп".to_string(),
        "rock" | "rusrock" => "Рок".to_string(),
        "alternative" => "Альт-рок".to_string(),
        "indie" | "indierock" | "local-indie" => "Инди".to_string(),
        "metal" | "hardrock" | "punk" => "Метал".to_string(),
        "jazz" => "Джаз".to_string(),
        "classical" | "classic" => "Классика".to_string(),
        _ => tag.trim().to_string(),
    }
}

pub fn map_codec_ext(codec: &str) -> &'static str {
    match codec.trim().to_ascii_lowercase().as_str() {
        "flac-mp4" | "aac-mp4" | "he-aac-mp4" | "mp4" | "m4a" => "m4a",
        "flac" => "flac",
        "aac" | "he-aac" => "aac",
        "ogg" | "vorbis" => "ogg",
        "wav" => "wav",
        _ => "mp3",
    }
}

fn unix_to_iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if mo <= 2 { 1 } else { 0 };
    format!("{year:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn is_ugc_track(v: &Value) -> bool {
    v.get("trackSource")
        .and_then(|s| s.as_str())
        .map(|s| s.eq_ignore_ascii_case("UGC"))
        .unwrap_or(false)
}

pub fn parse_track(v: &Value) -> Option<Track> {
    if v.get("available").and_then(|b| b.as_bool()) == Some(false) {
        return None;
    }
    if let Some(kind) = v.get("type").and_then(|t| t.as_str()) {
        let kl = kind.trim().to_ascii_lowercase();
        if !kl.is_empty() && kl != "music" {
            return None;
        }
    }
    let id = val_to_string(v.get("id")?)?;
    if id.is_empty() {
        return None;
    }
    let raw_title = v
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim();
    let title = crate::models::strip_ru_translation(raw_title);
    if title.is_empty() {
        return None;
    }

    let mut artist_names: Vec<String> = Vec::new();
    let mut artist_id = String::new();
    if let Some(arr) = v.get("artists").and_then(|a| a.as_array()) {
        for a in arr {
            let name = a
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !name.is_empty() {
                artist_names.push(name);
            }
            if artist_id.is_empty() {
                if let Some(aid) = a.get("id").and_then(val_to_string) {
                    artist_id = aid;
                }
            }
        }
    }
    let artist = if artist_names.is_empty() {
        "Unknown".to_string()
    } else {
        artist_names.join(", ")
    };

    let album_val = v
        .get("albums")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first());
    let album = album_val
        .and_then(|a| a.get("title"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let album_id = album_val
        .and_then(|a| a.get("id"))
        .and_then(val_to_string)
        .unwrap_or_default();
    let album_kind = album_val
        .and_then(|a| a.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    let track_count = album_val
        .and_then(|a| a.get("trackCount"))
        .and_then(|t| t.as_i64())
        .unwrap_or(0);
    let album_type = map_release_type(album_kind, track_count);
    let release_year = album_val
        .and_then(|a| {
            a.get("year")
                .and_then(|y| y.as_i64())
                .or_else(|| {
                    a.get("releaseDate")
                        .and_then(|d| d.as_str())
                        .and_then(|s| s.get(..4))
                        .and_then(|s| s.parse::<i64>().ok())
                })
                .map(|y| y as i32)
        })
        .unwrap_or(0);

    let raw_genre = album_val
        .and_then(|a| a.get("genre"))
        .and_then(|g| g.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let genre = map_genre_tag(&raw_genre);

    let cover_raw = v
        .get("coverUri")
        .and_then(|c| c.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| v.get("ogImage").and_then(|c| c.as_str()))
        .or_else(|| {
            album_val.and_then(|a| {
                a.get("coverUri")
                    .and_then(|c| c.as_str())
                    .or_else(|| a.get("ogImage").and_then(|c| c.as_str()))
                    .or_else(|| a.get("cover").and_then(|c| c.get("uri")).and_then(|c| c.as_str()))
            })
        })
        .unwrap_or("");
    let artwork_url = normalize_cover_uri(cover_raw, "600x600");

    let label = album_val
        .and_then(|a| a.get("labels"))
        .and_then(|l| l.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    l.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| l.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let duration_ms = v
        .get("durationMs")
        .and_then(|d| d.as_i64().or_else(|| d.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let duration_secs = (duration_ms / 1000) as i32;

    let explicit = v.get("contentWarning").and_then(|c| c.as_str()) == Some("explicit")
        || album_val
            .and_then(|a| a.get("contentWarning"))
            .and_then(|c| c.as_str())
            == Some("explicit")
        || v.get("disclaimers")
            .and_then(|d| d.as_array())
            .map(|arr| arr.iter().any(|d| d.as_str() == Some("explicit")))
            .unwrap_or(false);

    let region = if contains_cyrillic(&title)
        || contains_cyrillic(&artist)
        || raw_genre.to_ascii_lowercase().starts_with("rus")
    {
        "RU"
    } else {
        "GLOBAL"
    };

    Some(Track {
        key: make_track_key("yandex", &id),
        title,
        artist,
        version: v
            .get("version")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        duration_secs,
        source: "yandex".to_string(),
        source_id: id.clone(),
        stream_url: String::new(),
        artwork_url,
        page_url: format!("https://music.yandex.ru/track/{}", id),
        bitrate_kbps: 0,
        codec: "mp3".to_string(),
        lossless: false,
        explicit,
        cache_allowed: true,
        local_path: None,
        genre,
        region: region.to_string(),
        availability: "full".to_string(),
        release_year,
        album,
        album_type,
        label,
        artist_id,
        album_id,
        waveform_48: Vec::new(),
        loudness_gain: 1.0,
        liked: false,
        disliked: false,
        cached: false,
    })
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let mut h = Sha256::new();
        h.update(key);
        let digest = h.finalize();
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_key = [0u8; 64];
    let mut outer_key = [0u8; 64];
    for i in 0..64 {
        inner_key[i] = key_block[i] ^ 0x36;
        outer_key[i] = key_block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(inner_key);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_key);
    outer.update(inner_digest);
    let outer_digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_digest);
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
