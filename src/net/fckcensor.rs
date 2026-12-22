use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde_json::Value;

use crate::models::Track;
use crate::yandex::{normalize_cover_uri, val_to_string};

pub const ADDON_VERSION: &str = "2.1.2";
const LIST_URL_RAW: &str = "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/list_v2.json";
const LIST_URL_JSDELIVR: &str = "https://cdn.jsdelivr.net/gh/Hazzz895/FckCensorData@main/list_v2.json";
const CACHE_FILE_NAME: &str = "fckcensor_list_v2.json";

#[derive(Clone, Debug, Default)]
pub struct ArtistSpoof {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub struct TrackSpoof {
    pub title: Option<String>,
    pub artists: Vec<ArtistSpoof>,
    pub cover_uri: Option<String>,
    pub duration_ms: Option<i64>,
    pub insertion_index: Option<i64>,
}

impl TrackSpoof {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artists.is_empty()
            && self.cover_uri.is_none()
            && self.duration_ms.is_none()
            && self.insertion_index.is_none()
    }
}

#[derive(Clone, Debug, Default)]
pub struct AlbumSpoof {
    pub title: Option<String>,
    pub artists: Vec<ArtistSpoof>,
    pub cover_uri: Option<String>,
    pub volumes: Vec<String>,
    pub replace_artists_in_album_volumes: bool,
}

#[derive(Clone, Debug, Default)]
struct ResolvedStorage {
    replacements: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct FckCensorData {
    pub tracks: HashMap<String, TrackSpoof>,
    pub albums: HashMap<String, AlbumSpoof>,
    pub replacements: HashMap<String, String>,
    pub loaded: bool,
    pub updated_unix: u64,
    pub source_label: String,
}

impl FckCensorData {
    pub fn from_list_json(text: &str, updated_unix: u64, source_label: &str) -> Result<Self, String> {
        let val: Value = serde_json::from_str(text)
            .map_err(|e| format!("Некорректный JSON списка FckCensor: {}", e))?;
        let sources = val
            .get("sources")
            .and_then(|s| s.as_array())
            .ok_or_else(|| "В списке FckCensor нет поля sources".to_string())?;

        let mut data = FckCensorData {
            updated_unix,
            source_label: source_label.to_string(),
            ..Default::default()
        };
        let mut storages_final: Vec<ResolvedStorage> = Vec::new();

        for src in sources {
            if let Some(constraints_val) = src.get("supportedVersions") {
                let constraints = parse_constraints(constraints_val);
                if !constraints.is_empty() && !versions_satisfies(ADDON_VERSION, &constraints) {
                    continue;
                }
            }

            if let Some(obj) = src.get("tracks").and_then(|v| v.as_object()) {
                for (id, v) in obj {
                    if !data.tracks.contains_key(id) {
                        if let Some(sp) = parse_track_spoof(v) {
                            data.tracks.insert(id.clone(), sp);
                        }
                    }
                }
            }

            if let Some(obj) = src.get("albums").and_then(|v| v.as_object()) {
                for (id, v) in obj {
                    if !data.albums.contains_key(id) {
                        if let Some(a) = parse_album_spoof(v) {
                            data.albums.insert(id.clone(), a);
                        }
                    }
                }
            }

            if let Some(arr) = src.get("tracksStorages").and_then(|v| v.as_array()) {
                let mut new_storages = Vec::new();
                for sv in arr {
                    new_storages.push(parse_storage(sv, &mut data.tracks));
                }
                let mut merged = new_storages;
                merged.append(&mut storages_final);
                storages_final = merged;
            }
        }

        for st in &storages_final {
            for (id, url) in &st.replacements {
                if !url.is_empty() {
                    data.replacements
                        .entry(id.clone())
                        .or_insert_with(|| url.clone());
                }
            }
        }

        let albums_snapshot: Vec<(String, Vec<String>)> = data
            .albums
            .values()
            .filter_map(|a| {
                a.cover_uri
                    .as_ref()
                    .filter(|c| !c.trim().is_empty())
                    .map(|c| (c.clone(), a.volumes.clone()))
            })
            .collect();
        for (cover, ids) in albums_snapshot {
            for id in ids {
                if let Some(sp) = data.tracks.get_mut(&id) {
                    if !sp.is_empty() && sp.cover_uri.is_none() {
                        sp.cover_uri = Some(cover.clone());
                    }
                }
            }
        }

        data.loaded = true;
        Ok(data)
    }

    pub fn replacement_url(&self, track_id: &str) -> Option<String> {
        self.replacements.get(track_id).cloned()
    }

    pub fn is_track_processed(&self, track_id: &str, album_id: &str) -> bool {
        if !self.loaded || track_id.is_empty() {
            return false;
        }
        if self.replacements.contains_key(track_id) {
            return true;
        }
        if let Some(sp) = self.tracks.get(track_id) {
            if !sp.is_empty() {
                return true;
            }
        }
        if !album_id.is_empty() {
            if let Some(al) = self.albums.get(album_id) {
                if al.title.is_some()
                    || al.cover_uri.is_some()
                    || (al.replace_artists_in_album_volumes && !al.artists.is_empty())
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn replacement_count(&self) -> usize {
        self.replacements.len()
    }

    pub fn spoof_count(&self) -> usize {
        self.tracks.values().filter(|s| !s.is_empty()).count()
    }

    pub fn status_line(&self) -> String {
        if !self.loaded {
            return "Список не загружен".to_string();
        }
        let date = if self.updated_unix > 0 {
            format!(" · список от {}", format_unix_date(self.updated_unix))
        } else {
            String::new()
        };
        let source = if self.source_label.is_empty() {
            String::new()
        } else {
            format!("{} · ", self.source_label)
        };
        format!(
            "{}Замен: {} · спуфов: {}{}",
            source,
            self.replacement_count(),
            self.spoof_count(),
            date
        )
    }

    pub fn apply_spoof_to_track(&self, track_id: &str, track: &mut Track) {
        let track_spoof = self.tracks.get(track_id);
        let album_spoof = if track.album_id.is_empty() {
            None
        } else {
            self.albums.get(&track.album_id)
        };

        let mut album_cover: Option<String> = None;
        let mut album_artists: Option<(String, String)> = None;
        if let Some(a) = album_spoof {
            if let Some(title) = &a.title {
                if !title.trim().is_empty() {
                    track.album = title.clone();
                }
            }
            if let Some(c) = &a.cover_uri {
                let u = normalize_cover_uri(c, "400x400");
                if !u.is_empty() {
                    album_cover = Some(u);
                }
            }
            if a.replace_artists_in_album_volumes && !a.artists.is_empty() {
                album_artists = Some(join_spoof_artists(&a.artists));
            }
        }

        let mut applied_artists = false;
        if let Some(sp) = track_spoof {
            if let Some(title) = &sp.title {
                if !title.trim().is_empty() {
                    track.title = title.clone();
                }
            }
            if !sp.artists.is_empty() {
                let (names, first_id) = join_spoof_artists(&sp.artists);
                track.artist = names;
                if !first_id.is_empty() {
                    track.artist_id = first_id;
                }
                applied_artists = true;
            }
            if let Some(c) = &sp.cover_uri {
                let u = normalize_cover_uri(c, "400x400");
                if !u.is_empty() {
                    track.artwork_url = u;
                } else if let Some(ac) = &album_cover {
                    track.artwork_url = ac.clone();
                }
            } else if let Some(ac) = &album_cover {
                track.artwork_url = ac.clone();
            }
            if let Some(d) = sp.duration_ms {
                if d > 0 {
                    track.duration_secs = (d / 1000) as i32;
                }
            }
        }

        if !applied_artists {
            if let Some((names, first_id)) = album_artists {
                track.artist = names;
                if !first_id.is_empty() {
                    track.artist_id = first_id;
                }
            }
        }
        if track_spoof.is_none() {
            if let Some(ac) = album_cover {
                track.artwork_url = ac;
            }
        }
    }

    pub fn load_from_cache_file() -> Option<Self> {
        let path = cache_file_path();
        let text = fs::read_to_string(&path).ok()?;
        let updated = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or_else(now_unix);
        Self::from_list_json(&text, updated, "кэш").ok()
    }

    pub fn save_to_cache_file(text: &str) -> Result<(), String> {
        let path = cache_file_path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("Не удалось создать папку кэша: {}", e))?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, text).map_err(|e| format!("Не удалось записать кэш FckCensor: {}", e))?;
        fs::rename(&tmp, &path).map_err(|e| format!("Не удалось сохранить кэш FckCensor: {}", e))
    }
}

pub async fn fetch_and_parse(http: &Client) -> Result<(FckCensorData, String), String> {
    let mut errors = Vec::new();
    for (label, url) in [("GitHub", LIST_URL_RAW), ("jsDelivr", LIST_URL_JSDELIVR)] {
        match http.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.text().await {
                Ok(text) => {
                    let now = now_unix();
                    match FckCensorData::from_list_json(&text, now, label) {
                        Ok(data) => return Ok((data, text)),
                        Err(e) => errors.push(format!("{}: {}", label, e)),
                    }
                }
                Err(e) => errors.push(format!("{}: {}", label, e)),
            },
            Ok(resp) => errors.push(format!("{}: HTTP {}", label, resp.status())),
            Err(e) => errors.push(format!("{}: {}", label, e)),
        }
    }
    Err(format!(
        "Не удалось загрузить список FckCensor ({})",
        errors.join("; ")
    ))
}

pub fn jsdelivr_mirror_url(url: &str) -> Option<String> {
    let u = url.trim();
    if let Some(rest) = u.strip_prefix("https://raw.githubusercontent.com/Hazzz895/FckCensorData/refs/heads/main/") {
        return Some(format!("https://cdn.jsdelivr.net/gh/Hazzz895/FckCensorData@main/{}", rest));
    }
    if let Some(rest) = u.strip_prefix("https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/") {
        return Some(format!("https://cdn.jsdelivr.net/gh/Hazzz895/FckCensorData@main/{}", rest));
    }
    None
}

pub fn cache_file_path() -> PathBuf {
    crate::hotkeys::app_data_dir().join(CACHE_FILE_NAME)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_track_spoof(v: &Value) -> Option<TrackSpoof> {
    let obj = v.as_object()?;
    let title = obj
        .get("title")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    let artists = parse_spoof_artists(obj.get("artists"));
    let cover_uri = obj
        .get("coverUri")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());
    let duration_ms = obj
        .get("durationMs")
        .and_then(|d| d.as_i64().or_else(|| d.as_f64().map(|f| f as i64)));
    let insertion_index = obj
        .get("__fckCensor")
        .and_then(|f| f.get("insertionIndex"))
        .and_then(|i| i.as_i64());
    Some(TrackSpoof {
        title,
        artists,
        cover_uri,
        duration_ms,
        insertion_index,
    })
}

fn parse_album_spoof(v: &Value) -> Option<AlbumSpoof> {
    let obj = v.as_object()?;
    let title = obj
        .get("title")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    let artists = parse_spoof_artists(obj.get("artists"));
    let cover_uri = obj
        .get("coverUri")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());
    let mut volumes = Vec::new();
    if let Some(vols) = obj.get("volumes").and_then(|x| x.as_array()) {
        for vol in vols {
            if let Some(tracks) = vol.as_array() {
                for t in tracks {
                    if let Some(id) = t.get("id").and_then(val_to_string) {
                        if !id.is_empty() {
                            volumes.push(id);
                        }
                    }
                }
            } else if let Some(id) = vol.get("id").and_then(val_to_string) {
                if !id.is_empty() {
                    volumes.push(id);
                }
            }
        }
    }
    let meta = obj.get("__fckCensor");
    let replace_artists_in_album_volumes = meta
        .and_then(|m| m.get("replaceArtistsInAlbumVolumes"))
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    Some(AlbumSpoof {
        title,
        artists,
        cover_uri,
        volumes,
        replace_artists_in_album_volumes,
    })
}

fn parse_spoof_artists(v: Option<&Value>) -> Vec<ArtistSpoof> {
    let Some(arr) = v.and_then(|a| a.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|a| {
            let name = a
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                return None;
            }
            let id = a.get("id").and_then(val_to_string).unwrap_or_default();
            Some(ArtistSpoof { id, name })
        })
        .collect()
}

fn join_spoof_artists(artists: &[ArtistSpoof]) -> (String, String) {
    let names = artists
        .iter()
        .map(|a| a.name.clone())
        .collect::<Vec<_>>()
        .join(", ");
    let first_id = artists
        .iter()
        .find(|a| !a.id.is_empty())
        .map(|a| a.id.clone())
        .unwrap_or_default();
    (names, first_id)
}

fn parse_storage(sv: &Value, tracks: &mut HashMap<String, TrackSpoof>) -> ResolvedStorage {
    let template = sv
        .get("urlTemplate")
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut replacements = Vec::new();

    let mut track_id_urls: Vec<(String, String)> = Vec::new();
    if let Some(ids) = sv.get("trackIds").and_then(|v| v.as_array()) {
        for item in ids {
            let (tid, dur) = match item {
                Value::Object(o) => {
                    let id = o.get("id").and_then(val_to_string).unwrap_or_default();
                    let dur = o
                        .get("durationMs")
                        .and_then(|d| d.as_i64().or_else(|| d.as_f64().map(|f| f as i64)));
                    (id, dur)
                }
                Value::String(s) => (s.clone(), None),
                Value::Number(n) => (n.to_string(), None),
                _ => continue,
            };
            if tid.is_empty() {
                continue;
            }
            if let Some(d) = dur {
                set_track_duration(tracks, &tid, d);
            }
            if let Some(t) = &template {
                track_id_urls.push((tid.clone(), httpsify(&t.replace("%%", &tid))));
            }
        }
    }

    let mut explicit_urls: Vec<(String, String)> = Vec::new();
    if let Some(obj) = sv.get("tracks").and_then(|v| v.as_object()) {
        for (tid, val) in obj {
            match val {
                Value::Object(o) => {
                    let dur = o
                        .get("durationMs")
                        .and_then(|d| d.as_i64().or_else(|| d.as_f64().map(|f| f as i64)));
                    if let Some(d) = dur {
                        set_track_duration(tracks, tid, d);
                    }
                    if let Some(raw) = o.get("url") {
                        if let Some(url) = resolve_url_value(raw, template.as_deref()) {
                            explicit_urls.push((tid.clone(), url));
                        }
                    }
                }
                Value::Number(_) | Value::String(_) => {
                    if let Some(url) = resolve_url_value(val, template.as_deref()) {
                        explicit_urls.push((tid.clone(), url));
                    }
                }
                _ => {}
            }
        }
    }

    replacements.append(&mut explicit_urls);
    replacements.append(&mut track_id_urls);
    ResolvedStorage { replacements }
}

fn set_track_duration(tracks: &mut HashMap<String, TrackSpoof>, id: &str, dur_ms: i64) {
    let sp = tracks.entry(id.to_string()).or_default();
    sp.duration_ms = Some(dur_ms);
}

fn resolve_url_value(v: &Value, template: Option<&str>) -> Option<String> {
    match v {
        Value::String(s) => {
            let raw = s.trim();
            if raw.is_empty() {
                return None;
            }
            if raw.starts_with("https://") || raw.starts_with("http://") {
                Some(raw.to_string())
            } else if raw.contains("://") {
                None
            } else if let Some(t) = template {
                let candidate = httpsify(&t.replace("%%", raw));
                if candidate.starts_with("https://") || candidate.starts_with("http://") {
                    Some(candidate)
                } else {
                    None
                }
            } else {
                let candidate = httpsify(raw);
                if candidate.starts_with("https://") || candidate.starts_with("http://") {
                    Some(candidate)
                } else {
                    None
                }
            }
        }
        Value::Number(n) => {
            let raw = n.to_string();
            template.and_then(|t| {
                let candidate = httpsify(&t.replace("%%", &raw));
                if candidate.starts_with("https://") || candidate.starts_with("http://") {
                    Some(candidate)
                } else {
                    None
                }
            })
        }
        _ => None,
    }
}

fn httpsify(url: &str) -> String {
    let u = url.trim();
    if u.starts_with("http://") || u.starts_with("https://") {
        u.to_string()
    } else {
        format!("https://{}", u.trim_start_matches("//"))
    }
}

fn parse_constraints(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match v {
        Value::String(s) => {
            for part in s.split('&') {
                let p = part.trim();
                if !p.is_empty() {
                    out.push(p.to_string());
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    for part in s.split('&') {
                        let p = part.trim();
                        if !p.is_empty() {
                            out.push(p.to_string());
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_version_nums(v: &str) -> Option<Vec<u64>> {
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in trimmed.split('.') {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        out.push(part.parse::<u64>().ok()?);
    }
    Some(out)
}

fn compare_versions(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let na = *a.get(i).unwrap_or(&0);
        let nb = *b.get(i).unwrap_or(&0);
        match na.cmp(&nb) {
            std::cmp::Ordering::Equal => continue,
            ord => return ord,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn version_satisfies(actual: &str, constraint: &str) -> bool {
    let c = constraint.trim();
    const OPS: [&str; 8] = [">=", "<=", "!=", ">", "<", "=", "^", "~"];
    let mut op = ">=";
    let mut rest = c;
    for candidate in OPS {
        if let Some(r) = c.strip_prefix(candidate) {
            op = candidate;
            rest = r.trim();
            break;
        }
    }
    let Some(actual_parts) = parse_version_nums(actual) else {
        return false;
    };
    let Some(target_parts) = parse_version_nums(rest) else {
        return false;
    };
    let cmp = compare_versions(&actual_parts, &target_parts);
    match op {
        ">" => cmp == std::cmp::Ordering::Greater,
        ">=" => cmp != std::cmp::Ordering::Less,
        "<" => cmp == std::cmp::Ordering::Less,
        "<=" => cmp != std::cmp::Ordering::Greater,
        "=" => cmp == std::cmp::Ordering::Equal,
        "!=" => cmp != std::cmp::Ordering::Equal,
        "^" | "~" => {
            if cmp == std::cmp::Ordering::Less {
                return false;
            }
            let major = *target_parts.first().unwrap_or(&0);
            let minor = *target_parts.get(1).unwrap_or(&0);
            let patch = *target_parts.get(2).unwrap_or(&0);
            let upper: Vec<u64> = if op == "^" {
                if major > 0 || target_parts.len() == 1 {
                    vec![major + 1, 0, 0]
                } else if minor > 0 || target_parts.len() == 2 {
                    vec![0, minor + 1, 0]
                } else {
                    vec![0, 0, patch + 1]
                }
            } else if target_parts.len() == 1 {
                vec![major + 1, 0, 0]
            } else {
                vec![major, minor + 1, 0]
            };
            compare_versions(&actual_parts, &upper) == std::cmp::Ordering::Less
        }
        _ => false,
    }
}

pub fn versions_satisfies(actual: &str, constraints: &[String]) -> bool {
    constraints.iter().all(|c| version_satisfies(actual, c))
}

pub fn format_unix_date(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::make_track_key;

    #[test]
    fn versions_match_like_addon() {
        assert!(version_satisfies("2.1.2", ">=2.0.0"));
        assert!(version_satisfies("2.1.2", ">0.0.0"));
        assert!(!version_satisfies("2.1.2", "<2.0.0"));
        assert!(version_satisfies("2.1.2", "2.0.0"));
        assert!(version_satisfies("2.1.2", "^2.0.0"));
        assert!(!version_satisfies("2.1.2", "^2.2.0"));
        assert!(versions_satisfies("2.1.2", &[">=2.0.0".into(), "!=2.1.3".into()]));
        assert!(!versions_satisfies("2.1.2", &[">=2.0.0".into(), "!=2.1.2".into()]));
    }

    #[test]
    fn date_formats_from_unix() {
        assert_eq!(format_unix_date(0), "1970-01-01");
        assert_eq!(format_unix_date(1797792977), "2026-12-20");
    }

    #[test]
    fn list_parses_spoofs_replacements_and_covers() {
        let json = serde_json::json!({
            "sources": [
                {
                    "supportedVersions": [">=2.0.0"],
                    "tracks": {
                        "100": {"title": "Чистое название", "artists": [{"id": 5, "name": "Автор"}], "coverUri": "t2.genius.com/unsafe/%%/x"},
                        "200": {"title": "Без обложки"},
                        "300": {"coverUri": "avatars.yandex.net/x/%%"}
                    },
                    "albums": {
                        "alb1": {
                            "volumes": [[{"id": "200"}, {"id": "250"}]],
                            "coverUri": "avatars.yandex.net/album/%%",
                            "title": "Спуф-альбом",
                            "artists": [{"id": 7, "name": "Новый Артист"}],
                            "__fckCensor": {"replaceArtistsInAlbumVolumes": true}
                        }
                    },
                    "tracksStorages": [
                        {"urlTemplate": "raw.githubusercontent.com/Hazzz895/FckCensorData/main/tracks/%%", "trackIds": [100, {"id": 200, "durationMs": 123000}]}
                    ]
                },
                {
                    "supportedVersions": ">0.0.0",
                    "tracksStorages": [
                        {"urlTemplate": "raw.githubusercontent.com/Hazzz895/FckCensorData/main/tracks/%%", "trackIds": [300]}
                    ]
                }
            ]
        });
        let data = FckCensorData::from_list_json(&json.to_string(), 0, "test").unwrap();
        assert!(data.loaded);
        assert_eq!(data.replacement_url("100").unwrap(), "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/tracks/100");
        assert_eq!(data.replacement_url("200").unwrap(), "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/tracks/200");
        assert_eq!(data.replacement_url("300").unwrap(), "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/tracks/300");
        assert_eq!(data.replacement_count(), 3);
        assert!(data.tracks.get("200").unwrap().cover_uri.as_deref().unwrap().contains("album"));
        assert!(!data.tracks.contains_key("250"));
        assert_eq!(data.tracks.get("200").unwrap().duration_ms, Some(123000));

        let mut t = Track {
            key: make_track_key("yandex", "100"),
            title: "Цензурное".into(),
            artist: "Старый".into(),
            version: String::new(),
            duration_secs: 200,
            source: "yandex".into(),
            source_id: "100".into(),
            stream_url: String::new(),
            artwork_url: String::new(),
            page_url: String::new(),
            bitrate_kbps: 0,
            codec: "mp3".into(),
            lossless: false,
            explicit: false,
            cache_allowed: true,
            local_path: None,
            genre: String::new(),
            region: "RU".into(),
            availability: "full".into(),
            release_year: 0,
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
        };
        data.apply_spoof_to_track("100", &mut t);
        assert_eq!(t.title, "Чистое название");
        assert_eq!(t.artist, "Автор");
        assert_eq!(t.artist_id, "5");
        assert_eq!(t.artwork_url, "https://t2.genius.com/unsafe/400x400/x");

        let mut t2 = t.clone();
        t2.source_id = "200".into();
        t2.album_id = "alb1".into();
        t2.album = "Старый альбом".into();
        data.apply_spoof_to_track("200", &mut t2);
        assert_eq!(t2.title, "Без обложки");
        assert_eq!(t2.artist, "Новый Артист");
        assert_eq!(t2.album, "Спуф-альбом");
        assert_eq!(t2.duration_secs, 123);
        assert!(t2.artwork_url.contains("album"));
    }
}
