use std::sync::{Mutex, OnceLock};

use reqwest::Client;
use serde_json::{json, Value};

use crate::models::{is_paywall_lyrics, strip_ru_translation, LyricEntry, LyricsPayload, WordTiming};

static ZVUK_SESSION: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
static ZVUK_NO_REDIRECT_CLIENT: OnceLock<Client> = OnceLock::new();

fn zvuk_http_client() -> &'static Client {
    ZVUK_NO_REDIRECT_CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(6))
            .build()
            .expect("zvuk http client")
    })
}

fn collect_set_cookies(resp: &reqwest::Response, existing: &str) -> String {
    let mut parts: Vec<String> = existing
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next().map(|x| x.trim()).filter(|x| !x.is_empty()) {
                let name = pair.split('=').next().unwrap_or("");
                parts.retain(|p| p.split('=').next().unwrap_or("") != name);
                parts.push(pair.to_string());
            }
        }
    }
    parts.join("; ")
}

pub async fn fetch_lyrics(
    http: &Client,
    title: &str,
    artist: &str,
    duration_secs: i32,
) -> Result<Option<LyricsPayload>, String> {
    let clean_title = strip_title_noise(title);
    let alt_title = clean_title.trim_start_matches('#').trim().to_string();
    let bare_title = strip_title_parens(&alt_title);
    let primary_artist = clean_artist_noise(
        artist
            .split([',', '&', ';'])
            .next()
            .unwrap_or(artist)
            .trim(),
    );

    let artist_candidates = if !primary_artist.is_empty() && primary_artist != artist {
        vec![artist, primary_artist.as_str()]
    } else {
        vec![artist]
    };
    let mut title_candidates: Vec<&str> = vec![clean_title.as_str()];
    if !alt_title.is_empty() && alt_title != clean_title {
        title_candidates.push(alt_title.as_str());
    }
    if !bare_title.is_empty() && !title_candidates.contains(&bare_title.as_str()) {
        title_candidates.push(bare_title.as_str());
    }
    let (lrc_res, zvuk_res, audset_ru_res) = tokio::join!(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_lrclib_lyrics(
                http,
                &title_candidates,
                &artist_candidates,
                &bare_title,
                &primary_artist,
                artist,
                &clean_title,
                duration_secs,
            ),
        ),
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_zvuk_lyrics(&title_candidates, &primary_artist, duration_secs),
        ),
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_audset_ru_lyrics(http, &title_candidates, &primary_artist, duration_secs),
        )
    );
    let lrc_res = lrc_res.ok().flatten();
    let zvuk_res = zvuk_res.unwrap_or(Ok(None));
    let audset_ru_res = audset_ru_res.unwrap_or(Ok(None));

    if let Some(p) = lrc_res.as_ref().filter(|p| p.has_synced) {
        return Ok(Some(p.clone()));
    }
    if let Ok(Some(p)) = zvuk_res.as_ref() {
        if p.has_synced {
            return Ok(Some(p.clone()));
        }
    }
    if let Ok(Some(p)) = audset_ru_res.as_ref() {
        if p.has_synced {
            return Ok(Some(p.clone()));
        }
    }

    let audset_net_res = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        fetch_audset_net_lyrics(http, &title_candidates, &primary_artist, duration_secs),
    )
    .await
    .unwrap_or(Ok(None));
    if let Ok(Some(p)) = audset_net_res.as_ref() {
        if p.has_synced {
            return Ok(Some(p.clone()));
        }
    }

    if let Some(p) = lrc_res {
        return Ok(Some(p));
    }
    if let Ok(Some(p)) = zvuk_res {
        return Ok(Some(p));
    }
    if let Ok(Some(p)) = audset_ru_res {
        return Ok(Some(p));
    }
    if let Ok(Some(p)) = audset_net_res {
        return Ok(Some(p));
    }

    for cand_title in &title_candidates {
        if let Ok(Ok(Some(lirik_plain))) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            fetch_lirik_web_id(http, cand_title, &primary_artist),
        )
        .await
        {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: lirik_plain,
            }));
        }
    }

    for cand_title in &title_candidates {
        if let Ok(Ok(Some(ovh_plain))) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            fetch_lyrics_ovh(http, cand_title, &primary_artist),
        )
        .await
        {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: ovh_plain,
            }));
        }
    }

    Ok(None)
}

async fn fetch_lrclib_lyrics(
    http: &Client,
    title_candidates: &[&str],
    artist_candidates: &[&str],
    bare_title: &str,
    primary_artist: &str,
    artist: &str,
    clean_title: &str,
    duration_secs: i32,
) -> Option<LyricsPayload> {
    if let Some(&cand_title) = title_candidates.first() {
        if let Some(&cand_artist) = artist_candidates.first() {
            if !cand_title.is_empty() && !cand_artist.is_empty() {
                let mut req = http.get("https://lrclib.net/api/get").query(&[
                    ("track_name", cand_title),
                    ("artist_name", cand_artist),
                ]);
                if duration_secs > 0 {
                    req = req.query(&[("duration", &duration_secs.to_string())]);
                }
                if let Ok(resp) = req.send().await {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            if let Some(payload) = parse_lrclib_object(&val, duration_secs) {
                                return Some(payload);
                            }
                        }
                    }
                }
            }
        }
    }

    let mut best_plain_lrclib: Option<LyricsPayload> = None;
    let title_norm = crate::models::normalize_text(bare_title);
    let artist_norm = crate::models::normalize_text(primary_artist);
    for cand_title in title_candidates.iter().take(2) {
        if cand_title.is_empty() || primary_artist.is_empty() {
            continue;
        }
        if let Ok(resp) = http
            .get("https://lrclib.net/api/search")
            .query(&[
                ("track_name", *cand_title),
                ("artist_name", primary_artist),
            ])
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.as_array() {
                        if let Some(p) = pick_best_lrclib_item(arr, &title_norm, &artist_norm, duration_secs, &mut best_plain_lrclib) {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }

    let q = if !primary_artist.is_empty() {
        format!("{} {}", primary_artist, bare_title)
    } else {
        format!("{} {}", artist, clean_title)
    };
    let q = q.trim();
    if !q.is_empty() {
        if let Ok(resp) = http.get("https://lrclib.net/api/search").query(&[("q", q)]).send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.as_array() {
                        if let Some(p) = pick_best_lrclib_item(arr, &title_norm, &artist_norm, duration_secs, &mut best_plain_lrclib) {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }

    best_plain_lrclib
}

fn pick_best_lrclib_item(
    arr: &[Value],
    title_norm: &str,
    artist_norm: &str,
    duration_secs: i32,
    best_plain: &mut Option<LyricsPayload>,
) -> Option<LyricsPayload> {
    let mut best_synced: Option<(i32, LyricsPayload)> = None;
    for item in arr {
        let it_title = crate::models::normalize_text(
            item.get("trackName").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let it_artist = crate::models::normalize_text(
            item.get("artistName").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let title_ok = title_norm.is_empty()
            || it_title == title_norm
            || it_title.contains(title_norm)
            || title_norm.contains(&it_title);
        let artist_ok = artist_norm.is_empty()
            || it_artist.contains(artist_norm)
            || artist_norm.contains(&it_artist);
        if !title_ok || !artist_ok {
            continue;
        }
        let Some(p) = parse_lrclib_object(item, duration_secs) else { continue };
        let d = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0).round() as i32;
        let diff = if duration_secs > 0 && d > 0 {
            (duration_secs - d).abs()
        } else {
            60
        };
        if p.has_synced {
            if best_synced.as_ref().map(|(bd, _)| diff < *bd).unwrap_or(true) {
                best_synced = Some((diff, p));
            }
        } else if best_plain.is_none() && !p.plain_lines.is_empty() {
            *best_plain = Some(p);
        }
    }
    best_synced.map(|(_, p)| p)
}

fn strip_title_parens(title: &str) -> String {
    let mut s = title.trim().to_string();
    for sep in [" - ", " — ", " | "] {
        if let Some(pos) = s.find(sep) {
            let head = s[..pos].trim();
            if head.chars().count() >= 2 {
                s = head.to_string();
            }
        }
    }
    loop {
        let trimmed = s.trim();
        if trimmed.ends_with(')') {
            if let Some(open) = trimmed.rfind('(') {
                let head = trimmed[..open].trim();
                if head.chars().count() >= 2 {
                    s = head.to_string();
                    continue;
                }
            }
        }
        if trimmed.ends_with(']') {
            if let Some(open) = trimmed.rfind('[') {
                let head = trimmed[..open].trim();
                if head.chars().count() >= 2 {
                    s = head.to_string();
                    continue;
                }
            }
        }
        break;
    }
    s.trim().to_string()
}

fn payload_is_paywall(p: &LyricsPayload) -> bool {
    p.plain_lines.iter().any(|l| is_paywall_lyrics(l))
        || p.lines.iter().any(|l| is_paywall_lyrics(&l.text))
}

fn clean_artist_noise(artist: &str) -> String {
    let mut s = artist.trim().to_string();
    for suffix in [" archive", " Archive", " music", " Music", " official", " Official"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            let t = stripped.trim();
            if !t.is_empty() {
                s = t.to_string();
            }
        }
    }
    s
}

fn fold_ru_yo(s: &str) -> String {
    crate::models::normalize_text(s).replace('ё', "е")
}

async fn get_zvuk_guest_session(force_refresh: bool) -> Option<(String, String)> {
    let lock = ZVUK_SESSION.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        if let Some(pair) = lock.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if !pair.0.is_empty() {
                return Some(pair);
            }
        }
    }
    let client = zvuk_http_client();
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let mut cookies = String::new();
    let mut url = "https://zvuk.com/api/tiny/profile".to_string();
    for _ in 0..4 {
        let mut req = client.get(&url).header("User-Agent", ua);
        if !cookies.is_empty() {
            req = req.header("Cookie", &cookies);
        }
        let resp = req.send().await.ok()?;
        cookies = collect_set_cookies(&resp, &cookies);
        let status = resp.status();
        if status.is_redirection() {
            if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
                if loc.starts_with("http://") || loc.starts_with("https://") {
                    url = loc.to_string();
                } else if loc.starts_with('/') {
                    url = format!("https://zvuk.com{}", loc);
                }
            }
            continue;
        }
        if !status.is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        let tok = val
            .get("result")
            .and_then(|r| r.get("token"))
            .and_then(|t| t.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let pair = (tok, cookies);
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(pair.clone());
        return Some(pair);
    }
    None
}

async fn fetch_zvuk_lyrics(
    title_candidates: &[&str],
    primary_artist: &str,
    duration_secs: i32,
) -> Result<Option<LyricsPayload>, String> {
    let (mut token, mut cookies) = match get_zvuk_guest_session(false).await {
        Some(p) => p,
        None => return Ok(None),
    };
    let client = zvuk_http_client();
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let want_artist = fold_ru_yo(primary_artist);
    let mut queries: Vec<String> = Vec::new();
    if let Some(&first_t) = title_candidates.first() {
        if !primary_artist.is_empty() && !first_t.trim().is_empty() {
            queries.push(format!("{} {}", primary_artist.trim(), first_t.trim()));
        }
    }
    for &t in title_candidates {
        let t = t.trim();
        if !t.is_empty() && !queries.iter().any(|x| x == t) {
            queries.push(t.to_string());
        }
    }

    let mut matched_ids: Vec<String> = Vec::new();
    let gql_query = "query search($query: String!, $limit: Int) { search(query: $query) { tracks(limit: $limit) { items { id title artists { title } } } } }";
    for q in &queries {
        let want_title = fold_ru_yo(title_candidates.first().copied().unwrap_or(q));
        let body = json!({
            "operationName": "search",
            "variables": { "query": q, "limit": 10 },
            "query": gql_query
        });
        let mut req = client
            .post("https://zvuk.com/api/v1/graphql")
            .header("User-Agent", ua)
            .header("x-auth-token", &token)
            .json(&body);
        if !cookies.is_empty() {
            req = req.header("Cookie", &cookies);
        }
        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(_) => continue,
        };
        cookies = collect_set_cookies(&resp, &cookies);
        if resp.status().is_redirection()
            || resp.status().as_u16() == 401
            || resp.status().as_u16() == 403
        {
            if let Some((fresh_tok, fresh_ck)) = get_zvuk_guest_session(true).await {
                token = fresh_tok;
                cookies = fresh_ck;
                let mut r2 = client
                    .post("https://zvuk.com/api/v1/graphql")
                    .header("User-Agent", ua)
                    .header("x-auth-token", &token)
                    .json(&body);
                if !cookies.is_empty() {
                    r2 = r2.header("Cookie", &cookies);
                }
                if let Ok(ok_r) = r2.send().await {
                    resp = ok_r;
                }
            }
        }
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        let Some(items) = val
            .get("data")
            .and_then(|d| d.get("search"))
            .and_then(|s| s.get("tracks"))
            .and_then(|t| t.get("items"))
            .and_then(|c| c.as_array())
        else {
            continue;
        };
        for item in items {
            let tid = match item.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => continue,
            };
            if tid.is_empty() || matched_ids.contains(&tid) {
                continue;
            }
            let ht = fold_ru_yo(item.get("title").and_then(|v| v.as_str()).unwrap_or(""));
            let ha: String = item
                .get("artists")
                .and_then(|a| a.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.get("title").and_then(|v| v.as_str()))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let ha_norm = fold_ru_yo(&ha);
            let title_ok = !want_title.is_empty()
                && (ht == want_title || ht.contains(&want_title) || want_title.contains(&ht));
            let artist_ok = want_artist.is_empty()
                || ha_norm.contains(&want_artist)
                || want_artist.contains(&ha_norm);
            if title_ok && artist_ok {
                matched_ids.push(tid);
                if matched_ids.len() >= 3 {
                    break;
                }
            }
        }
        if !matched_ids.is_empty() {
            break;
        }
    }

    let mut plain_fallback: Option<LyricsPayload> = None;
    for track_id in matched_ids {
        let mut req = client
            .get("https://zvuk.com/api/tiny/lyrics")
            .query(&[("track_id", track_id.as_str())])
            .header("User-Agent", ua)
            .header("x-auth-token", &token);
        if !cookies.is_empty() {
            req = req.header("Cookie", &cookies);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(_) => continue,
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        let Some(res) = val.get("result") else {
            continue;
        };
        let raw = res
            .get("lyrics")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() || is_paywall_lyrics(raw) {
            continue;
        }
        let ltype = res.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ltype == "subtitle" || raw.contains('[') {
            let parsed = parse_lrc(raw, duration_secs);
            if !parsed.is_empty() {
                let plain_lines = parsed.iter().map(|l| l.text.clone()).collect();
                return Ok(Some(LyricsPayload {
                    has_synced: true,
                    lines: parsed,
                    plain_lines,
                }));
            }
        }
        let plain_lines: Vec<String> = raw
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if !plain_lines.is_empty() && plain_fallback.is_none() {
            plain_fallback = Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines,
            });
        }
    }
    Ok(plain_fallback)
}

fn parse_audset_ru_search_html(html: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    let marker = "class=\"track-name\"";
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        let Some(href_rel) = after.find("href=\"/track/") else {
            rest = after;
            continue;
        };
        let id_start = href_rel + "href=\"/track/".len();
        let after_id = &after[id_start..];
        let Some(id_end) = after_id.find('"') else {
            rest = after_id;
            continue;
        };
        let id = after_id[..id_end].trim();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            rest = &after_id[id_end..];
            continue;
        }
        let Some(gt) = after_id[id_end..].find('>') else {
            rest = &after_id[id_end..];
            continue;
        };
        let title_start = &after_id[id_end + gt + 1..];
        let Some(title_end) = title_start.find("</a>") else {
            rest = title_start;
            continue;
        };
        let title = decode_html_entities(&strip_html_tags(&title_start[..title_end]))
            .trim()
            .to_string();
        let tail = &title_start[title_end + 4..];
        let next_track = tail.find(marker).unwrap_or(tail.len());
        let artists = match tail[..next_track].find("class=\"track-artists\"") {
            Some(ap) if ap < 1600 => {
                let a_after = &tail[ap..];
                if let Some(agt) = a_after.find('>') {
                    let a_inner = &a_after[agt + 1..];
                    if let Some(a_end) = a_inner.find("</div>") {
                        decode_html_entities(&strip_html_tags(&a_inner[..a_end]))
                            .trim()
                            .to_string()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        if !title.is_empty() {
            out.push((id.to_string(), title, artists));
        }
        rest = tail;
    }
    out
}

fn parse_audset_ru_karaoke_json(val: &Value, duration_secs: i32) -> Option<LyricsPayload> {
    let arr = val.as_array()?;
    let dur_ms = (duration_secs.max(0) as u64) * 1000;
    let mut rows: Vec<(u64, u64, String)> = Vec::new();
    for item in arr {
        let Some(pair) = item.as_array() else { continue };
        if pair.len() < 3 {
            continue;
        }
        let start_ms = pair[0]
            .as_u64()
            .or_else(|| pair[0].as_f64().map(|x| x.max(0.0).round() as u64));
        let Some(start_ms) = start_ms else { continue };
        let end_ms = pair[1]
            .as_u64()
            .or_else(|| pair[1].as_f64().map(|x| x.max(0.0).round() as u64))
            .unwrap_or(start_ms + 3000);
        let text = pair[2].as_str().unwrap_or("").trim();
        if text.is_empty() || is_paywall_lyrics(text) {
            continue;
        }
        rows.push((start_ms, end_ms, text.to_string()));
    }
    if rows.is_empty() {
        return None;
    }
    rows.sort_by_key(|(s, _, _)| *s);
    let mut lines = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let (start_ms, raw_end, ref text) = rows[i];
        let mut end_ms = raw_end.max(start_ms + 300);
        if i + 1 < rows.len() {
            let next_start = rows[i + 1].0;
            if next_start > start_ms + 300 && end_ms > next_start {
                end_ms = next_start;
            }
        } else if dur_ms > start_ms && end_ms > dur_ms {
            end_ms = dur_ms;
        }
        lines.push(LyricEntry {
            start_ms,
            end_ms,
            text: text.clone(),
            words: Vec::new(),
        });
    }
    let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
    Some(LyricsPayload {
        has_synced: true,
        lines,
        plain_lines,
    })
}

fn parse_audset_ru_lyrics_html(html: &str) -> Option<Vec<String>> {
    let pos = html
        .find("class=\"track-lyrics-text\"")
        .or_else(|| html.find("class='track-lyrics-text'"))?;
    let after = &html[pos..];
    let gt = after.find('>')?;
    let inner = &after[gt + 1..];
    let end = inner.find("</p>")?;
    let with_nl = inner[..end]
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n");
    let cleaned = decode_html_entities(&strip_html_tags(&with_nl));
    let lines: Vec<String> = cleaned
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !is_paywall_lyrics(l))
        .collect();
    if lines.len() >= 2 { Some(lines) } else { None }
}

fn audset_match_score(cand_title: &str, cand_artist: &str, want_title: &str, want_artist: &str) -> Option<i32> {
    let ht = fold_ru_yo(cand_title);
    let ha = fold_ru_yo(cand_artist);
    if want_title.is_empty() || ht.is_empty() {
        return None;
    }
    let title_exact = ht == want_title;
    let title_ok = title_exact || ht.contains(want_title) || want_title.contains(&ht);
    if !title_ok {
        return None;
    }
    let artist_exact = !want_artist.is_empty() && ha == want_artist;
    let artist_token = !want_artist.is_empty()
        && ha
            .split([',', '&', ';'])
            .any(|p| p.trim() == want_artist);
    let artist_ok = want_artist.is_empty()
        || artist_exact
        || artist_token
        || (!ha.is_empty() && (ha.contains(want_artist) || want_artist.contains(&ha)));
    if !artist_ok {
        return None;
    }
    let mut score = 0;
    if title_exact {
        score += 4;
    } else {
        score += 1;
    }
    if artist_exact {
        score += 4;
    } else if artist_token {
        score += 3;
    } else if !want_artist.is_empty() {
        score += 1;
    }
    Some(score)
}

async fn fetch_audset_ru_lyrics(
    http: &Client,
    title_candidates: &[&str],
    primary_artist: &str,
    duration_secs: i32,
) -> Result<Option<LyricsPayload>, String> {
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let want_artist = fold_ru_yo(primary_artist);
    let mut queries: Vec<String> = Vec::new();
    if let Some(&first_t) = title_candidates.first() {
        if !primary_artist.is_empty() && !first_t.trim().is_empty() {
            queries.push(format!("{} {}", primary_artist.trim(), first_t.trim()));
        }
    }
    for &t in title_candidates {
        let t = t.trim();
        if !t.is_empty() && !queries.iter().any(|x| x == t) {
            queries.push(t.to_string());
        }
    }
    let mut scored_ids: Vec<(i32, String)> = Vec::new();
    for q in &queries {
        let resp = match http
            .get("https://audset.ru/search.php")
            .query(&[("q", q.as_str())])
            .header("User-Agent", ua)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => continue,
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(html) = resp.text().await else {
            continue;
        };
        for (id, title, artists) in parse_audset_ru_search_html(&html) {
            let best = title_candidates
                .iter()
                .filter_map(|t| audset_match_score(&title, &artists, &fold_ru_yo(t), &want_artist))
                .max();
            if let Some(sc) = best {
                if !scored_ids.iter().any(|(_, existing)| existing == &id) {
                    scored_ids.push((sc, id));
                }
            }
        }
        if !scored_ids.is_empty() {
            break;
        }
    }
    scored_ids.sort_by(|a, b| b.0.cmp(&a.0));
    let mut plain_fallback: Option<LyricsPayload> = None;
    for (_, id) in scored_ids.into_iter().take(3) {
        let k_url = format!("https://audset.ru/karaoke/{}", id);
        if let Ok(resp) = http.get(&k_url).header("User-Agent", ua).send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(p) = parse_audset_ru_karaoke_json(&val, duration_secs) {
                        return Ok(Some(p));
                    }
                }
            }
        }
        if plain_fallback.is_none() {
            let p_url = format!("https://audset.ru/track/{}", id);
            if let Ok(resp) = http.get(&p_url).header("User-Agent", ua).send().await {
                if resp.status().is_success() {
                    if let Ok(html) = resp.text().await {
                        if let Some(lines) = parse_audset_ru_lyrics_html(&html) {
                            plain_fallback = Some(LyricsPayload {
                                has_synced: false,
                                lines: Vec::new(),
                                plain_lines: lines,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(plain_fallback)
}

fn parse_audset_net_lyrics_json(val: &Value, duration_secs: i32) -> Option<LyricsPayload> {
    let dur_ms = (duration_secs.max(0) as u64) * 1000;
    if let Some(arr) = val.get("synchronized_lyrics").and_then(|v| v.as_array()) {
        let mut rows: Vec<(u64, u64, String)> = Vec::new();
        for item in arr {
            let Some(start_s) = item.get("time").and_then(|v| v.as_f64()) else {
                continue;
            };
            let start_ms = (start_s.max(0.0) * 1000.0).round() as u64;
            let end_ms = item
                .get("end")
                .and_then(|v| v.as_f64())
                .map(|e| (e.max(0.0) * 1000.0).round() as u64)
                .unwrap_or(start_ms + 3000);
            let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty() || is_paywall_lyrics(text) {
                continue;
            }
            rows.push((start_ms, end_ms, text.to_string()));
        }
        if !rows.is_empty() {
            rows.sort_by_key(|(s, _, _)| *s);
            let mut lines = Vec::with_capacity(rows.len());
            for i in 0..rows.len() {
                let (start_ms, raw_end, ref text) = rows[i];
                let mut end_ms = raw_end.max(start_ms + 300);
                if i + 1 < rows.len() {
                    let next_start = rows[i + 1].0;
                    if next_start > start_ms + 300 && end_ms > next_start {
                        end_ms = next_start;
                    }
                } else if dur_ms > start_ms && end_ms > dur_ms {
                    end_ms = dur_ms;
                }
                lines.push(LyricEntry {
                    start_ms,
                    end_ms,
                    text: text.clone(),
                    words: Vec::new(),
                });
            }
            let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
            return Some(LyricsPayload {
                has_synced: true,
                lines,
                plain_lines,
            });
        }
    }
    let raw = val.get("lyrics").and_then(|v| v.as_str()).unwrap_or("").trim();
    if raw.is_empty() || is_paywall_lyrics(raw) {
        return None;
    }
    let plain_lines: Vec<String> = raw
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !is_paywall_lyrics(l))
        .collect();
    if plain_lines.is_empty() {
        None
    } else {
        Some(LyricsPayload {
            has_synced: false,
            lines: Vec::new(),
            plain_lines,
        })
    }
}

async fn fetch_audset_net_lyrics(
    http: &Client,
    title_candidates: &[&str],
    primary_artist: &str,
    duration_secs: i32,
) -> Result<Option<LyricsPayload>, String> {
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let want_artist = fold_ru_yo(primary_artist);
    let mut queries: Vec<String> = Vec::new();
    if let Some(&first_t) = title_candidates.first() {
        if !primary_artist.is_empty() && !first_t.trim().is_empty() {
            queries.push(format!("{} {}", primary_artist.trim(), first_t.trim()));
        }
    }
    for &t in title_candidates {
        let t = t.trim();
        if !t.is_empty() && !queries.iter().any(|x| x == t) {
            queries.push(t.to_string());
        }
    }
    let mut scored_ids: Vec<(i32, i32, String)> = Vec::new();
    for q in &queries {
        let resp = match http
            .get("https://audset.net/api/v1/search")
            .query(&[("q", q.as_str())])
            .header("User-Agent", ua)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => continue,
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        let Some(arr) = val.get("data").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in arr {
            let id = match item.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => continue,
            };
            let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let mut artists = item
                .get("artists")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if artists.is_empty() {
                artists = item
                    .get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            let best = title_candidates
                .iter()
                .filter_map(|t| audset_match_score(title, &artists, &fold_ru_yo(t), &want_artist))
                .max();
            if let Some(sc) = best {
                let d = item.get("duration").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let diff = if duration_secs > 0 && d > 0 {
                    (duration_secs - d).abs()
                } else {
                    60
                };
                if !scored_ids.iter().any(|(_, _, existing)| existing == &id) {
                    scored_ids.push((sc, diff, id));
                }
            }
        }
        if !scored_ids.is_empty() {
            break;
        }
    }
    scored_ids.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut plain_fallback: Option<LyricsPayload> = None;
    for (_, _, id) in scored_ids.into_iter().take(3) {
        let url = format!("https://audset.net/api/v1/tracks/{}/lyrics", id);
        let Ok(resp) = http.get(&url).header("User-Agent", ua).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        if let Some(p) = parse_audset_net_lyrics_json(&val, duration_secs) {
            if p.has_synced {
                return Ok(Some(p));
            }
            if plain_fallback.is_none() {
                plain_fallback = Some(p);
            }
        }
    }
    Ok(plain_fallback)
}

fn slugify_lirik(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn percent_encode_path_seg(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(b as char),
            _ => out.push_str(&format!("%{:02x}", b)),
        }
    }
    out
}

fn parse_lirik_web_id_html(html: &str) -> Option<Vec<String>> {
    let body_start = html.find("<body")?;
    let body = &html[body_start..];
    let end = body.find("<div id=\"konten\">").or_else(|| body.find("<div id='konten'>"))?;
    let chunk = &body[..end];
    let p_start = chunk.find("<p>")?;
    let relevant = &chunk[p_start..];
    let mut out = Vec::new();
    for piece in relevant.split("</p>") {
        let piece = match piece.find("<p") {
            Some(i) => {
                let after = &piece[i..];
                match after.find('>') {
                    Some(g) => &after[g + 1..],
                    None => continue,
                }
            }
            None => continue,
        };
        let with_nl = piece
            .replace("<br />", "\n")
            .replace("<br/>", "\n")
            .replace("<br>", "\n");
        let cleaned = decode_html_entities(&strip_html_tags(&with_nl));
        for line in cleaned.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let low = t.to_lowercase();
            if low.starts_with("[текст песни") || low.starts_with("lirik lagu ") {
                continue;
            }
            out.push(t.to_string());
        }
    }
    if out.len() >= 3 { Some(out) } else { None }
}

async fn fetch_lirik_web_id(
    http: &Client,
    title: &str,
    artist: &str,
) -> Result<Option<Vec<String>>, String> {
    let a_slug = slugify_lirik(artist);
    let t_slug = slugify_lirik(title);
    if a_slug.is_empty() || t_slug.is_empty() {
        return Ok(None);
    }
    let first_ch = a_slug.chars().next().unwrap_or('a');
    let first_seg = if first_ch.is_ascii_alphabetic() {
        first_ch.to_string()
    } else if first_ch.is_ascii_digit() {
        "0-9".to_string()
    } else {
        percent_encode_path_seg(&first_ch.to_string())
    };
    let a_enc = percent_encode_path_seg(&a_slug);
    let t_enc = percent_encode_path_seg(&t_slug);
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

    let direct_url = format!(
        "https://lirik.web.id/{}/{}/lirik-lagu-{}-{}/",
        first_seg, a_enc, a_enc, t_enc
    );
    if let Ok(resp) = http.get(&direct_url).header("User-Agent", ua).send().await {
        if resp.status().is_success() {
            if let Ok(html) = resp.text().await {
                if let Some(lines) = parse_lirik_web_id_html(&html) {
                    return Ok(Some(lines));
                }
            }
        }
    }

    let artist_url = format!("https://lirik.web.id/{}/{}/", first_seg, a_enc);
    if let Ok(resp) = http.get(&artist_url).header("User-Agent", ua).send().await {
        if resp.status().is_success() {
            if let Ok(html) = resp.text().await {
                let prefix = format!("https://lirik.web.id/{}/{}/lirik-lagu-", first_seg, a_enc);
                let mut rest = html.as_str();
                while let Some(pos) = rest.find(&prefix) {
                    let tail = &rest[pos..];
                    let end = tail.find('"').or_else(|| tail.find('\'')).unwrap_or(tail.len());
                    let cand_url = &tail[..end];
                    rest = &tail[end..];
                    if cand_url.contains(&t_enc) {
                        if let Ok(pr) = http.get(cand_url).header("User-Agent", ua).send().await {
                            if pr.status().is_success() {
                                if let Ok(phtml) = pr.text().await {
                                    if let Some(lines) = parse_lirik_web_id_html(&phtml) {
                                        return Ok(Some(lines));
                                    }
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
    Ok(None)
}

async fn fetch_lyrics_ovh(
    http: &Client,
    title: &str,
    artist: &str,
) -> Result<Option<Vec<String>>, String> {
    if title.is_empty() || artist.is_empty() {
        return Ok(None);
    }
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{:02X}", b),
            })
            .collect::<String>()
    };
    let url = format!("https://api.lyrics.ovh/v1/{}/{}", enc(artist), enc(title));
    let Ok(resp) = http.get(&url).send().await else {
        return Ok(None);
    };
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(val) = resp.json::<Value>().await else {
        return Ok(None);
    };
    let Some(raw) = val.get("lyrics").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let lines: Vec<String> = raw
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with("Paroles de la chanson"))
        .collect();
    if lines.is_empty() { Ok(None) } else { Ok(Some(lines)) }
}

fn strip_title_noise(title: &str) -> String {
    let mut s = strip_ru_translation(title);
    for marker in ["(feat.", "(ft.", "[feat.", "[ft.", "(prod.", "[prod."] {
        if let Some(pos) = s.to_ascii_lowercase().find(marker) {
            s.truncate(pos);
        }
    }
    s.trim().to_string()
}

#[allow(dead_code)]
async fn fetch_genius_lyrics(
    http: &Client,
    title: &str,
    artist: &str,
) -> Result<Option<Vec<String>>, String> {
    if title.is_empty() {
        return Ok(None);
    }
    let q = if artist.is_empty() {
        title.to_string()
    } else {
        format!("{} {}", artist, title)
    };
    let resp = http
        .get("https://genius.com/api/search/multi")
        .query(&[("q", q.as_str())])
        .header("Accept", "application/json")
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let val: Value = resp.json().await.map_err(|e| e.to_string())?;
    let title_norm = crate::models::normalize_text(title);
    let artist_norm = crate::models::normalize_text(artist);
    let mut song_url: Option<String> = None;
    let mut fallback_url: Option<String> = None;
    if let Some(sections) = val
        .get("response")
        .and_then(|r| r.get("sections"))
        .and_then(|s| s.as_array())
    {
        for sec in sections {
            let stype = sec.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if stype != "song" && stype != "top_hit" {
                continue;
            }
            if let Some(hits) = sec.get("hits").and_then(|h| h.as_array()) {
                for hit in hits {
                    if stype == "top_hit"
                        && hit.get("type").and_then(|v| v.as_str()) != Some("song")
                    {
                        continue;
                    }
                    let Some(res) = hit.get("result") else { continue };
                    let url = res.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if !url.starts_with("https://genius.com/") {
                        continue;
                    }
                    let ht = crate::models::normalize_text(
                        res.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    let ha = crate::models::normalize_text(
                        res.get("artist_names")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                res.get("primary_artist")
                                    .and_then(|p| p.get("name"))
                                    .and_then(|v| v.as_str())
                            })
                            .unwrap_or(""),
                    );
                    let title_match = !title_norm.is_empty()
                        && (ht == title_norm || ht.contains(&title_norm) || title_norm.contains(&ht));
                    let artist_match = artist_norm.is_empty()
                        || ha.contains(&artist_norm)
                        || artist_norm.contains(&ha);
                    if title_match && artist_match {
                        song_url = Some(url.to_string());
                        break;
                    }
                    if title_match && fallback_url.is_none() {
                        fallback_url = Some(url.to_string());
                    }
                }
            }
            if song_url.is_some() {
                break;
            }
        }
    }
    let Some(url) = song_url.or(fallback_url) else { return Ok(None) };
    let page = http
        .get(&url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !page.status().is_success() {
        return Ok(None);
    }
    let html = page.text().await.map_err(|e| e.to_string())?;
    let lines = extract_genius_lyrics_from_html(&html);
    if lines.is_empty() {
        Ok(None)
    } else {
        Ok(Some(lines))
    }
}

pub fn extract_genius_lyrics_from_html(html: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut search_from = 0usize;
    while search_from < html.len() {
        let next_dq = html[search_from..].find("data-lyrics-container=\"true\"");
        let next_sq = html[search_from..].find("data-lyrics-container='true'");
        let Some(rel) = (match (next_dq, next_sq) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }) else {
            break;
        };
        let start_attr = search_from + rel;
        let Some(gt_rel) = html[start_attr..].find('>') else { break };
        let body_start = start_attr + gt_rel + 1;
        let mut depth = 1i32;
        let mut cursor = body_start;
        let mut body_end = html.len();
        while cursor < html.len() && depth > 0 {
            let next_open = html[cursor..].find("<div").map(|p| cursor + p);
            let next_close = html[cursor..].find("</div>").map(|p| cursor + p);
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    cursor = o + 4;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        body_end = c;
                        cursor = c + 6;
                        break;
                    }
                    cursor = c + 6;
                }
                _ => break,
            }
        }
        let chunk = &html[body_start..body_end];
        let mut with_nl = chunk
            .replace("<br/>", "\n")
            .replace("<br />", "\n")
            .replace("<br>", "\n");
        with_nl = strip_html_tags(&with_nl);
        let decoded = decode_html_entities(&with_nl);
        for line in decoded.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.contains("Contributors") && t.contains("Lyrics") {
                continue;
            }
            if t == "Read More" || t.ends_with("Embed") && t.len() <= 16 || t.starts_with("You might also like") {
                continue;
            }
            lines.push(t.to_string());
        }
        search_from = cursor;
    }
    lines
}

fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#039;", "'")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&#x2019;", "’")
        .replace("&#8217;", "’")
        .replace("&#x2014;", "—")
        .replace("&#8212;", "—")
}

fn parse_lrclib_object(val: &Value, duration_secs: i32) -> Option<LyricsPayload> {
    let synced_raw = val.get("syncedLyrics").and_then(|v| v.as_str()).unwrap_or("");
    let plain_raw = val.get("plainLyrics").and_then(|v| v.as_str()).unwrap_or("");

    let synced_lines = parse_lrc(synced_raw, duration_secs);
    let plain_lines: Vec<String> = if !plain_raw.trim().is_empty() {
        plain_raw
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        synced_lines.iter().map(|l| l.text.clone()).collect()
    };

    if synced_lines.is_empty() && plain_lines.is_empty() {
        return None;
    }

    let payload = LyricsPayload {
        has_synced: !synced_lines.is_empty(),
        lines: synced_lines,
        plain_lines,
    };
    if payload_is_paywall(&payload) {
        None
    } else {
        Some(payload)
    }
}

pub fn parse_lrc(raw: &str, duration_secs: i32) -> Vec<LyricEntry> {
    let mut offset_ms: i64 = 0;
    for line in raw.lines() {
        let trimmed = line.trim();
        let low = trimmed.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("[offset:") {
            if let Some(end) = rest.find(']') {
                if let Ok(v) = rest[..end].trim().parse::<i64>() {
                    offset_ms = v.clamp(-10_000, 10_000);
                }
            }
        }
    }
    let apply_offset = |ms: u64| -> u64 { (ms as i64 - offset_ms).max(0) as u64 };

    let mut stamped: Vec<(u64, String, Vec<(u64, String)>)> = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim();
        let mut line_timestamps: Vec<u64> = Vec::new();
        while rest.starts_with('[') {
            let Some(end_bracket) = rest.find(']') else { break };
            let ts_str = &rest[1..end_bracket];
            if let Some(ms) = parse_lrc_timestamp(ts_str) {
                line_timestamps.push(apply_offset(ms));
                rest = rest[end_bracket + 1..].trim_start();
            } else {
                break;
            }
        }
        if line_timestamps.is_empty() {
            continue;
        }
        let content = rest.trim();
        if content.is_empty() {
            continue;
        }
        for line_ms in line_timestamps {
            let (clean_text, mut word_marks) = parse_enhanced_words(content, line_ms);
            if clean_text.trim().is_empty() {
                continue;
            }
            if offset_ms != 0 {
                for (wms, _) in &mut word_marks {
                    if *wms != line_ms {
                        *wms = apply_offset(*wms);
                    }
                }
            }
            stamped.push((line_ms, clean_text, word_marks));
        }
    }
    stamped.sort_by_key(|(ms, _, _)| *ms);
    let dur_ms = (duration_secs.max(0) as u64) * 1000;

    let mut out = Vec::with_capacity(stamped.len());
    for (i, (start_ms, text, word_marks)) in stamped.iter().enumerate() {
        let end_ms = if i + 1 < stamped.len() {
            stamped[i + 1].0.max(*start_ms + 500)
        } else if dur_ms > *start_ms {
            dur_ms
        } else {
            *start_ms + 4000
        };
        let words = build_word_timings(text, word_marks, end_ms);
        out.push(LyricEntry {
            start_ms: *start_ms,
            end_ms,
            text: text.clone(),
            words,
        });
    }
    out
}

fn parse_enhanced_words(content: &str, line_start_ms: u64) -> (String, Vec<(u64, String)>) {
    if !content.contains('<') || !content.contains('>') {
        return (content.to_string(), Vec::new());
    }
    let mut clean = String::new();
    let mut marks: Vec<(u64, String)> = Vec::new();
    let mut cur_ts = line_start_ms;
    let mut rest = content;
    let mut found_tag = false;
    while let Some(open) = rest.find('<') {
        let before = &rest[..open];
        if !before.is_empty() {
            clean.push_str(before);
            marks.push((cur_ts, before.to_string()));
        }
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            clean.push_str(&rest[open..]);
            marks.push((cur_ts, rest[open..].to_string()));
            rest = "";
            break;
        };
        let tag = &after_open[..close];
        if let Some(ts) = parse_lrc_timestamp(tag) {
            cur_ts = ts;
            found_tag = true;
        } else {
            clean.push('<');
            clean.push_str(tag);
            clean.push('>');
        }
        rest = &after_open[close + 1..];
    }
    if !rest.is_empty() {
        clean.push_str(rest);
        if found_tag {
            marks.push((cur_ts, rest.to_string()));
        }
    }
    if !found_tag {
        return (content.to_string(), Vec::new());
    }
    (clean.trim().to_string(), marks)
}

fn build_word_timings(clean_text: &str, marks: &[(u64, String)], line_end_ms: u64) -> Vec<WordTiming> {
    if marks.is_empty() {
        return Vec::new();
    }
    let total_chars = clean_text.chars().count().max(1) as f32;
    let mut consumed = 0usize;
    let mut out = Vec::with_capacity(marks.len());
    for (i, (start_ms, seg)) in marks.iter().enumerate() {
        consumed += seg.chars().count();
        let end_ms = if i + 1 < marks.len() {
            marks[i + 1].0.max(*start_ms + 80)
        } else {
            line_end_ms.max(*start_ms + 180)
        };
        out.push(WordTiming {
            start_ms: *start_ms,
            end_ms,
            char_end: (consumed as f32 / total_chars).clamp(0.0, 1.0),
        });
    }
    out
}

fn parse_lrc_timestamp(ts: &str) -> Option<u64> {
    let (m_str, rest) = ts.split_once(':')?;
    let mins: u64 = m_str.trim().parse().ok()?;
    let (s_str, frac_str) = if let Some((s, f)) = rest.split_once('.') {
        (s, f)
    } else {
        (rest, "0")
    };
    let secs: u64 = s_str.trim().parse().ok()?;
    let ms: u64 = match frac_str.len() {
        0 => 0,
        1 => frac_str.parse::<u64>().ok()? * 100,
        2 => frac_str.parse::<u64>().ok()? * 10,
        _ => frac_str.get(..3)?.parse::<u64>().ok()?,
    };
    Some(mins * 60_000 + secs * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_lrc_with_spans() {
        let raw = "[00:10.50] Первая строка\n[00:15.00] Вторая строка\n[00:22.250] Третья";
        let lines = parse_lrc(raw, 40);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].start_ms, 10_500);
        assert_eq!(lines[0].end_ms, 15_000);
        assert_eq!(lines[1].text, "Вторая строка");
        assert_eq!(lines[2].start_ms, 22_250);
        assert_eq!(lines[2].end_ms, 40_000);
    }

    #[test]
    fn skips_empty_or_invalid_lrc_lines() {
        let raw = "no tag\n[ar:Kino]\n[00:05.00]   \n[00:12.5] Ok";
        let lines = parse_lrc(raw, 0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].start_ms, 12_500);
        assert_eq!(lines[0].end_ms, 16_500);
    }

    #[test]
    fn parses_enhanced_lrc_word_timings_and_fill() {
        let raw = "[00:10.00] <00:10.00>Привет <00:11.00>мир <00:12.00>мой\n[00:14.00] Дальше";
        let lines = parse_lrc(raw, 20);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Привет мир мой");
        assert_eq!(lines[0].words.len(), 3);
        let f_start = lines[0].fill_at(10_000);
        let f_mid = lines[0].fill_at(11_500);
        let f_end = lines[0].fill_at(13_900);
        assert!(f_start < 0.05);
        assert!(f_mid > f_start && f_mid < f_end);
        assert!(f_end > 0.9);
    }

    #[test]
    fn extracts_genius_lyrics_container() {
        let html = r#"<div data-lyrics-container="true">[Куплет 1]<br/>Мы тусим до утра<br/><span>Свет &amp; звук</span></div>"#;
        let lines = extract_genius_lyrics_from_html(html);
        assert_eq!(lines, vec!["[Куплет 1]", "Мы тусим до утра", "Свет & звук"]);
    }

    #[test]
    fn cleans_artist_and_title_noise_and_rejects_paywall() {
        assert_eq!(clean_artist_noise("doxxxelll archive"), "doxxxelll");
        assert_eq!(clean_artist_noise("Artist Music"), "Artist");
        assert_eq!(strip_title_noise("BlastZone (ЗонаПоражения)"), "BlastZone");
        assert_eq!(strip_title_noise("Track (feat. Someone)"), "Track");
        let paywall = serde_json::json!({
            "plainLyrics": "Подключите подписку на Плюс, чтобы видеть тексты"
        });
        assert!(parse_lrclib_object(&paywall, 120).is_none());
    }

    #[test]
    fn parses_audset_ru_search_karaoke_and_plain() {
        let html = r#"<div class="track-title-row"><a class="track-name" href="/track/13756897">февральские холода</a></div><div class="track-artists"><a href="/artist/460892">nexizes</a></div>"#;
        let items = parse_audset_ru_search_html(html);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "13756897");
        assert_eq!(items[0].1, "февральские холода");
        assert_eq!(items[0].2, "nexizes");
        assert!(audset_match_score(&items[0].1, &items[0].2, "февральские холода", "nexizes").is_some());

        let kj = serde_json::json!([
            [14378, 18070, "Ты мой никотин, моя аллергия"],
            [18157, 21872, "Скипаю с собою, меняю все города"]
        ]);
        let p = parse_audset_ru_karaoke_json(&kj, 109).unwrap();
        assert!(p.has_synced);
        assert_eq!(p.lines.len(), 2);
        assert_eq!(p.lines[0].start_ms, 14378);
        assert_eq!(p.lines[1].text, "Скипаю с собою, меняю все города");

        let ph = r#"<p class="track-lyrics-text">Строка 1<br>Строка 2 &amp; 3</p>"#;
        let pl = parse_audset_ru_lyrics_html(ph).unwrap();
        assert_eq!(pl, vec!["Строка 1", "Строка 2 & 3"]);

        let pad = format!("{}и{}", "a".repeat(599), "b".repeat(40));
        let utf8_html = format!(
            r#"<a class="track-name" href="/track/42">Тест</a>{}<div class="track-artists"><a>Артист</a></div>"#,
            pad
        );
        let parsed_utf8 = parse_audset_ru_search_html(&utf8_html);
        assert_eq!(parsed_utf8.len(), 1);
        assert_eq!(parsed_utf8[0].2, "Артист");
    }

    #[test]
    fn parses_audset_net_synced_and_plain_json() {
        let v = serde_json::json!({
            "lyrics": "Строка 1\nСтрока 2",
            "synchronized_lyrics": [
                {"time": 14.439, "end": 18.18, "text": "Строка 1"},
                {"time": 18.18, "end": 22.0, "text": "Строка 2"}
            ]
        });
        let p = parse_audset_net_lyrics_json(&v, 109).unwrap();
        assert!(p.has_synced);
        assert_eq!(p.lines.len(), 2);
        assert_eq!(p.lines[0].start_ms, 14439);
        assert_eq!(p.lines[0].end_ms, 18180);
    }
}
