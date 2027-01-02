use serde_json::Value;

use crate::models::{canonical_pair_key, normalize_text, Track};
use crate::sources::SourceClient;
use crate::yandex::{map_genre_tag, map_release_type, normalize_cover_uri, parse_track, val_to_string, NO_TOKEN_MESSAGE};

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub album_id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: String,
    pub release_type: String,
    pub year: i32,
    pub track_count: i32,
    pub artwork_url: String,
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct ArtistPageData {
    pub artist_id: String,
    pub name: String,
    pub genre: String,
    pub monthly_listeners: i64,
    pub cover_url: String,
    pub photo_urls_orig: Vec<String>,
    pub photo_urls_fallback: Vec<String>,
    pub top_tracks: Vec<Track>,
    pub releases: Vec<ReleaseInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct AlbumPageData {
    pub album_id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: String,
    pub release_type: String,
    pub year: i32,
    pub track_count: i32,
    pub label: String,
    pub genre: String,
    pub artwork_url: String,
    pub artwork_url_hq: String,
    pub artwork_url_orig: String,
    pub tracks: Vec<Track>,
}

fn artist_names(v: &Value) -> String {
    v.get("artists")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn first_artist_id(v: &Value) -> String {
    v.get("artists")
        .and_then(|a| a.as_array())
        .and_then(|arr| arr.first())
        .and_then(|a| a.get("id"))
        .and_then(val_to_string)
        .unwrap_or_default()
}

fn labels_text(v: &Value) -> String {
    v.get("labels")
        .and_then(|l| l.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    l.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| l.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn year_of(v: &Value) -> i32 {
    v.get("year")
        .and_then(|y| y.as_i64())
        .or_else(|| {
            v.get("releaseDate")
                .and_then(|d| d.as_str())
                .and_then(|s| s.get(..4))
                .and_then(|s| s.parse::<i64>().ok())
        })
        .unwrap_or(0) as i32
}

fn cover_of_size(v: &Value, size: &str) -> String {
    let raw = v
        .get("coverUri")
        .and_then(|c| c.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| v.get("ogImage").and_then(|c| c.as_str()))
        .or_else(|| v.get("cover").and_then(|c| c.get("uri")).and_then(|c| c.as_str()))
        .unwrap_or("");
    normalize_cover_uri(raw, size)
}

fn cover_of(v: &Value) -> String {
    cover_of_size(v, "600x600")
}

fn cover_stem(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("https://").trim_start_matches("http://");
    if let Some((stem, _)) = trimmed.rsplit_once('/') {
        stem.to_ascii_lowercase()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn push_unique_photo(
    raw: &str,
    seen: &mut std::collections::HashSet<String>,
    orig_out: &mut Vec<String>,
    fallback_out: &mut Vec<String>,
) {
    let r = raw.trim();
    if r.is_empty() {
        return;
    }
    let stem = cover_stem(r);
    if stem.is_empty() || !seen.insert(stem) {
        return;
    }
    let orig = normalize_cover_uri(r, "orig");
    let fb = normalize_cover_uri(r, "1000x1000");
    if !orig.is_empty() {
        orig_out.push(orig);
        fallback_out.push(fb);
    }
}

fn extract_artist_photos(val: &Value, artist_val: &Value) -> (Vec<String>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut orig_out = Vec::new();
    let mut fallback_out = Vec::new();

    if let Some(u) = artist_val.get("cover").and_then(|c| c.get("uri")).and_then(|v| v.as_str()) {
        push_unique_photo(u, &mut seen, &mut orig_out, &mut fallback_out);
    }
    if let Some(u) = artist_val.get("coverUri").and_then(|v| v.as_str()) {
        push_unique_photo(u, &mut seen, &mut orig_out, &mut fallback_out);
    }
    if let Some(u) = artist_val.get("ogImage").and_then(|v| v.as_str()) {
        push_unique_photo(u, &mut seen, &mut orig_out, &mut fallback_out);
    }
    for key in ["allCovers", "covers"] {
        if let Some(arr) = val.get(key).and_then(|c| c.as_array()) {
            for item in arr {
                if let Some(u) = item
                    .get("uri")
                    .or_else(|| item.get("url"))
                    .and_then(|v| v.as_str())
                {
                    push_unique_photo(u, &mut seen, &mut orig_out, &mut fallback_out);
                }
            }
        }
    }
    if let Some(arr) = artist_val.get("extraCovers").and_then(|c| c.as_array()) {
        for item in arr {
            if let Some(u) = item.get("uri").and_then(|v| v.as_str()) {
                push_unique_photo(u, &mut seen, &mut orig_out, &mut fallback_out);
            }
        }
    }
    (orig_out, fallback_out)
}

fn genre_text_from_genres(v: &Value) -> String {
    v.get("genres")
        .and_then(|g| g.as_array())
        .map(|arr| {
            let mut mapped = Vec::new();
            for g in arr {
                if let Some(s) = g.as_str() {
                    let m = map_genre_tag(s);
                    if !m.is_empty() && !mapped.iter().any(|x: &String| x == &m) {
                        mapped.push(m);
                    }
                }
            }
            mapped.join(", ")
        })
        .unwrap_or_default()
}

pub async fn fetch_artist_page(
    client: &SourceClient,
    artist_name: &str,
    known_artist_id: &str,
) -> Result<ArtistPageData, String> {
    if !client.has_token() {
        return Err(NO_TOKEN_MESSAGE.to_string());
    }
    let yx = client.yandex();
    let mut artist_id = known_artist_id.trim().to_string();

    if artist_id.is_empty() {
        let results = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            yx.search_artists(artist_name),
        )
        .await
        .map_err(|_| "Таймаут поиска исполнителя".to_string())??;
        let needle = normalize_text(artist_name);
        let mut chosen: Option<&Value> = None;
        for r in &results {
            let name = r.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if !needle.is_empty() && normalize_text(name) == needle {
                chosen = Some(r);
                break;
            }
        }
        if chosen.is_none() {
            chosen = results.first();
        }
        let Some(first) = chosen else {
            return Err(format!("Исполнитель «{}» не найден в Яндекс Музыке", artist_name));
        };
        artist_id = first.get("id").and_then(val_to_string).unwrap_or_default();
    }
    if artist_id.is_empty() {
        return Err(format!("Исполнитель «{}» не найден в Яндекс Музыке", artist_name));
    }

    let (brief_res, tracks_res) = tokio::join!(
        tokio::time::timeout(std::time::Duration::from_secs(6), yx.artist_raw(&artist_id)),
        tokio::time::timeout(
            std::time::Duration::from_secs(6),
            yx.artist_tracks_raw(&artist_id, 0, 50),
        )
    );
    let val = match brief_res {
        Ok(Ok(v)) => v,
        _ => tokio::time::timeout(
            std::time::Duration::from_secs(5),
            yx.artist_fallback_raw(&artist_id),
        )
        .await
        .map_err(|_| "Таймаут загрузки страницы исполнителя".to_string())??,
    };
    let artist_val = val.get("artist").unwrap_or(&Value::Null);
    let name = artist_val
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or(artist_name)
        .trim()
        .to_string();
    let genre = genre_text_from_genres(artist_val);
    let monthly_listeners = val
        .get("stats")
        .and_then(|s| s.get("lastMonthListeners"))
        .and_then(|n| n.as_i64())
        .or_else(|| {
            artist_val
                .get("stats")
                .and_then(|s| s.get("lastMonthListeners"))
                .and_then(|n| n.as_i64())
        })
        .or_else(|| {
            val.get("lastMonthListeners").and_then(|n| n.as_i64())
        })
        .unwrap_or(0);
    let cover_url = cover_of(artist_val);
    let (photo_urls_orig, photo_urls_fallback) = extract_artist_photos(&val, artist_val);

    let mut top_tracks = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    let raw_popular: Vec<Value> = val
        .get("popularTracks")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    for item in &raw_popular {
        if let Some(mut t) = parse_track(item) {
            if t.artist_id.is_empty() {
                t.artist_id = artist_id.clone();
            }
            if seen_keys.insert(t.key.clone()) {
                top_tracks.push(t);
            }
        }
    }
    if let Ok(Ok(tv)) = tracks_res {
        if let Some(arr) = tv.get("tracks").and_then(|t| t.as_array()) {
            for item in arr {
                if top_tracks.len() >= 50 {
                    break;
                }
                if let Some(mut t) = parse_track(item) {
                    if t.artist_id.is_empty() {
                        t.artist_id = artist_id.clone();
                    }
                    if seen_keys.insert(t.key.clone()) {
                        top_tracks.push(t);
                    }
                }
            }
        }
    }

    let mut raw_albums: Vec<Value> = val
        .get("albums")
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or_default();
    if raw_albums.is_empty() {
        if let Ok(Ok(av)) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            yx.artist_direct_albums_raw(&artist_id, 0, 24),
        )
        .await
        {
            raw_albums = av
                .get("albums")
                .and_then(|a| a.as_array())
                .cloned()
                .unwrap_or_default();
        }
    }

    let mut releases = Vec::new();
    for a in &raw_albums {
        let album_id = a.get("id").and_then(val_to_string).unwrap_or_default();
        let title = a
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if album_id.is_empty() || title.is_empty() {
            continue;
        }
        let track_count = a.get("trackCount").and_then(|t| t.as_i64()).unwrap_or(0) as i32;
        let kind = a.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let release_type = map_release_type(kind, track_count as i64);
        let year = year_of(a);
        let artwork_url = cover_of(a);
        let label = labels_text(a);
        let alb_artist = {
            let n = artist_names(a);
            if n.is_empty() { name.clone() } else { n }
        };
        let alb_artist_id = {
            let id = first_artist_id(a);
            if id.is_empty() { artist_id.clone() } else { id }
        };
        releases.push(ReleaseInfo {
            album_id,
            title,
            artist: alb_artist,
            artist_id: alb_artist_id,
            release_type,
            year,
            track_count,
            artwork_url,
            label,
        });
    }
    releases.sort_by(|a, b| b.year.cmp(&a.year));

    Ok(ArtistPageData {
        artist_id,
        name,
        genre,
        monthly_listeners,
        cover_url,
        photo_urls_orig,
        photo_urls_fallback,
        top_tracks,
        releases,
    })
}

pub async fn fetch_album_page(
    client: &SourceClient,
    album_id: &str,
    fallback_title: &str,
    fallback_artist: &str,
) -> Result<AlbumPageData, String> {
    if !client.has_token() {
        return Err(NO_TOKEN_MESSAGE.to_string());
    }
    let yx = client.yandex();
    let mut resolved_id = album_id.trim().to_string();
    if resolved_id.is_empty() {
        let q = if fallback_artist.trim().is_empty() {
            fallback_title.trim().to_string()
        } else {
            format!("{} {}", fallback_artist.trim(), fallback_title.trim())
        };
        if q.is_empty() {
            return Err("Не указан релиз для открытия".to_string());
        }
        let results = yx.search_albums(&q).await?;
        let needle = normalize_text(fallback_title);
        let mut chosen: Option<&Value> = None;
        for r in &results {
            let title = r.get("title").and_then(|t| t.as_str()).unwrap_or("");
            if !needle.is_empty() && normalize_text(title) == needle {
                chosen = Some(r);
                break;
            }
        }
        if chosen.is_none() {
            chosen = results.first();
        }
        let Some(first) = chosen else {
            return Err(format!("Релиз для «{}» не найден в Яндекс Музыке", fallback_title));
        };
        resolved_id = first.get("id").and_then(val_to_string).unwrap_or_default();
    }
    if resolved_id.is_empty() {
        return Err(format!("Релиз для «{}» не найден в Яндекс Музыке", fallback_title));
    }

    let val = yx.album_with_tracks_raw(&resolved_id).await?;
    let title = val
        .get("title")
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string());
    let artist = {
        let n = artist_names(&val);
        if n.is_empty() {
            fallback_artist.to_string()
        } else {
            n
        }
    };
    let artist_id = first_artist_id(&val);
    let kind = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let mut track_count = val.get("trackCount").and_then(|t| t.as_i64()).unwrap_or(0) as i32;
    let release_type = map_release_type(kind, track_count as i64);
    let year = year_of(&val);
    let label = labels_text(&val);
    let genre = val
        .get("genre")
        .and_then(|g| g.as_str())
        .map(map_genre_tag)
        .unwrap_or_default();
    let artwork_url = cover_of(&val);
    let artwork_url_hq = cover_of_size(&val, "1000x1000");
    let artwork_url_orig = cover_of_size(&val, "orig");

    let mut tracks: Vec<Track> = Vec::new();
    let mut pair_idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Some(vols) = val.get("volumes").and_then(|v| v.as_array()) {
        for vol in vols {
            if let Some(arr) = vol.as_array() {
                for item in arr {
                    if let Some(mut t) = parse_track(item) {
                        if t.album.is_empty() {
                            t.album = title.clone();
                        }
                        if t.album_id.is_empty() {
                            t.album_id = resolved_id.clone();
                        }
                        if t.album_type.is_empty() {
                            t.album_type = release_type.clone();
                        }
                        if t.release_year == 0 && year > 0 {
                            t.release_year = year;
                        }
                        if t.artwork_url.is_empty() {
                            t.artwork_url = artwork_url.clone();
                        }
                        if t.genre.is_empty() {
                            t.genre = genre.clone();
                        }
                        if t.artist_id.is_empty() {
                            t.artist_id = artist_id.clone();
                        }
                        if t.artist == "Unknown" && !artist.is_empty() {
                            t.artist = artist.clone();
                        }
                        if t.label.is_empty() {
                            t.label = label.clone();
                        }
                        let pk = canonical_pair_key(&t.title, &t.artist);
                        if let Some(&existing_i) = pair_idx.get(&pk) {
                            let ex = &tracks[existing_i];
                            let replace = (t.explicit && !ex.explicit)
                                || (t.explicit == ex.explicit && t.duration_secs > ex.duration_secs);
                            if replace {
                                tracks[existing_i] = t;
                            }
                        } else {
                            pair_idx.insert(pk, tracks.len());
                            tracks.push(t);
                        }
                    }
                }
            }
        }
    }
    let dedup_count = tracks.len() as i32;
    if track_count == 0 || dedup_count < track_count {
        track_count = dedup_count;
    }

    Ok(AlbumPageData {
        album_id: resolved_id,
        title,
        artist,
        artist_id,
        release_type,
        year,
        track_count,
        label,
        genre,
        artwork_url,
        artwork_url_hq,
        artwork_url_orig,
        tracks,
    })
}
