use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde_json::{json, Value};

use crate::models::{is_paywall_lyrics, strip_ru_translation, LyricEntry, LyricsPayload, WordTiming};

static ZVUK_SESSION: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
static ZVUK_NO_REDIRECT_CLIENT: OnceLock<Client> = OnceLock::new();
static NETEASE_SEARCH_ENCRYPTED_UNTIL: AtomicU64 = AtomicU64::new(0);

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_allowed_zvuk_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    h == "zvuk.com" || h.ends_with(".zvuk.com")
}

fn zvuk_http_client() -> &'static Client {
    ZVUK_NO_REDIRECT_CLIENT.get_or_init(|| {
        Client::builder()
            .https_only(true)
            .tcp_nodelay(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(6))
            .connect_timeout(std::time::Duration::from_secs(3))
            .build()
            .expect("zvuk http client")
    })
}

fn collect_set_cookies(resp: &reqwest::Response, existing: &str) -> String {
    let req_host = resp.url().host_str().map(|h| h.to_ascii_lowercase());
    let mut parts: Vec<String> = existing
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            let mut segs = s.split(';').map(|x| x.trim());
            let Some(pair) = segs.next().filter(|x| !x.is_empty()) else {
                continue;
            };
            let mut domain_ok = true;
            for attr in segs {
                if let Some((ak, av)) = attr.split_once('=') {
                    if ak.trim().eq_ignore_ascii_case("domain") {
                        let d = av.trim().trim_start_matches('.').to_ascii_lowercase();
                        if d != "zvuk.com" && !d.ends_with(".zvuk.com") {
                            domain_ok = false;
                            break;
                        }
                        if let Some(ref rh) = req_host {
                            if rh != &d && !rh.ends_with(&format!(".{d}")) {
                                domain_ok = false;
                                break;
                            }
                        }
                    }
                }
            }
            if !domain_ok {
                continue;
            }
            let name = pair.split('=').next().unwrap_or("");
            parts.retain(|p| p.split('=').next().unwrap_or("") != name);
            parts.push(pair.to_string());
        }
    }
    parts.join("; ")
}

fn has_word_sync(p: &LyricsPayload) -> bool {
    p.has_synced && p.lines.iter().any(|l| !l.words.is_empty())
}

fn is_metadata_credit_line(text: &str) -> bool {
    let low = text.trim().to_lowercase();
    for kw in [
        "lyrics by",
        "produced by",
        "written by",
        "mixed by",
        "mastered by",
        "lrc by",
        "sync by",
        "synced by",
        "lrcgenerator",
        "musixmatch",
        "www.",
        "http://",
        "https://",
        "作词",
        "作曲",
        "编曲",
        "混音",
        "制作人",
        "母带",
    ] {
        if low.contains(kw) {
            return true;
        }
    }
    if low.starts_with("текст песни")
        || low.starts_with("слова:")
        || low.starts_with("музыка:")
        || low.starts_with("перевод:")
        || low.starts_with("исполнитель:")
    {
        return true;
    }
    low.contains("слова:") && low.contains("музыка:")
}

fn is_instrumental_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().any(|c| c.is_alphanumeric()) {
        return true;
    }
    let low = trimmed.to_lowercase();
    let inner = if (low.starts_with('[') && low.ends_with(']'))
        || (low.starts_with('(') && low.ends_with(')'))
    {
        low[1..low.len() - 1].trim()
    } else {
        low.as_str()
    };
    matches!(inner, "instrumental" | "инструментал" | "проигрыш")
}

fn is_section_header_line(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() < 3 || trimmed.len() > 56 {
        return false;
    }
    let wrapped = (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('(') && trimmed.ends_with(')'));
    if !wrapped {
        return false;
    }
    let inner = trimmed[1..trimmed.len() - 1].trim().to_lowercase();
    [
        "припев",
        "куплет",
        "интро",
        "аутро",
        "бридж",
        "предприпев",
        "пре-припев",
        "вступление",
        "концовка",
        "chorus",
        "verse",
        "intro",
        "outro",
        "bridge",
        "hook",
        "pre-chorus",
        "post-chorus",
        "interlude",
    ]
    .iter()
    .any(|kw| inner.starts_with(kw))
}

fn strip_leading_section_tag(text: &str) -> String {
    let trimmed = text.trim();
    let close_ch = if trimmed.starts_with('[') {
        ']'
    } else if trimmed.starts_with('(') {
        ')'
    } else {
        return trimmed.to_string();
    };
    if let Some(close_pos) = trimmed.find(close_ch) {
        if close_pos <= 28 && close_pos + 1 < trimmed.len() {
            let tag = &trimmed[..=close_pos];
            if is_section_header_line(tag) {
                let rest = trimmed[close_pos + 1..].trim();
                if !rest.is_empty() && rest.chars().any(|c| c.is_alphanumeric()) {
                    return rest.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

pub fn lyrics_duration_compatible(p: &LyricsPayload, duration_secs: i32) -> bool {
    if let Some(v) = crate::ffi::lyrics_duration_compatible(p.has_synced, &p.lines, duration_secs) {
        return v;
    }
    if !p.has_synced {
        return true;
    }
    if p.lines.is_empty() || p.lines.iter().all(|l| is_instrumental_placeholder(&l.text)) {
        return false;
    }
    if duration_secs < 30 {
        return true;
    }
    let dur_ms = (duration_secs as u64).saturating_mul(1000);
    let last_start = p.lines.iter().map(|l| l.start_ms).max().unwrap_or(0);
    if last_start > dur_ms.saturating_add(8_000) {
        return false;
    }
    true
}

fn has_version_mismatch(want_title: &str, cand_title: &str) -> bool {
    if let Some(v) = crate::ffi::has_version_mismatch(want_title, cand_title) {
        return v;
    }
    let wt = want_title.to_lowercase();
    let ct = cand_title.to_lowercase();
    for kw in [
        "remix",
        "ремикс",
        "slowed",
        "slow",
        "sped up",
        "speed up",
        "sped",
        "nightcore",
        "reverb",
        "acoustic",
        "акуст",
        "live",
        "лайв",
        "vip",
        "radio edit",
        "instrumental",
        "инструментал",
        "demo",
        "демо",
        "karaoke",
        "караоке",
        "hardtekk",
        "hardstyle",
        "phonk",
        "8d",
        "mashup",
        "мешап",
        "bass boosted",
        "эдит",
    ] {
        if wt.contains(kw) != ct.contains(kw) {
            return true;
        }
    }
    false
}

pub async fn fetch_lyrics(
    http: &Client,
    title: &str,
    artist: &str,
    duration_secs: i32,
    genius_token: Option<&str>,
) -> Result<Option<LyricsPayload>, String> {
    let clean_title = strip_title_noise(title);
    let alt_title = clean_title.trim_start_matches('#').trim().to_string();
    let bare_title = strip_title_parens(&alt_title);

    let primary_artist_owned = clean_artist_noise(
        artist
            .split([',', '&', ';'])
            .next()
            .unwrap_or(artist)
            .trim(),
    );
    let bare_title_owned = bare_title.clone();

    let mut artist_candidates: Vec<String> = Vec::new();
    for cand in [artist, primary_artist_owned.as_str()] {
        if !cand.is_empty() && !artist_candidates.iter().any(|s| s == cand) {
            artist_candidates.push(cand.to_string());
        }
    }
    let mut title_candidates: Vec<String> = Vec::new();
    for cand in [clean_title.as_str(), alt_title.as_str(), bare_title.as_str()] {
        if !cand.is_empty() && !title_candidates.iter().any(|s| s == cand) {
            title_candidates.push(cand.to_string());
        }
    }

    let title_refs: Vec<&str> = title_candidates.iter().map(|s| s.as_str()).collect();
    let primary_artist = primary_artist_owned.as_str();
    let version_want = clean_title.as_str();

    struct AbortOnDrop(Vec<tokio::task::AbortHandle>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    enum ProviderMsg {
        Synced {
            rank: u8,
            res: Option<(LyricsPayload, i32)>,
        },
        Genius(Option<Vec<String>>),
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ProviderMsg>();
    let mut guards = AbortOnDrop(Vec::with_capacity(5));

    let has_genius = genius_token
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let mut synced_remaining: usize = 4;
    let mut genius_pending = has_genius;

    {
        let tx_z = tx.clone();
        let tc = title_candidates.clone();
        let pa = primary_artist_owned.clone();
        let vw = clean_title.clone();
        let h = tokio::spawn(async move {
            let refs: Vec<&str> = tc.iter().map(|s| s.as_str()).collect();
            let res = tokio::time::timeout(
                std::time::Duration::from_millis(2800),
                fetch_zvuk_lyrics(&refs, &pa, &vw, duration_secs),
            )
            .await
            .unwrap_or(Ok(None))
            .ok()
            .flatten();
            let _ = tx_z.send(ProviderMsg::Synced { rank: 0, res });
        });
        guards.0.push(h.abort_handle());
    }

    {
        let tx_l = tx.clone();
        let http_l = http.clone();
        let tc = title_candidates.clone();
        let ac = artist_candidates.clone();
        let bt = bare_title_owned.clone();
        let pa = primary_artist_owned.clone();
        let ar = artist.to_string();
        let ct = clean_title.clone();
        let h = tokio::spawn(async move {
            let t_refs: Vec<&str> = tc.iter().map(|s| s.as_str()).collect();
            let a_refs: Vec<&str> = ac.iter().map(|s| s.as_str()).collect();
            let res = tokio::time::timeout(
                std::time::Duration::from_millis(3200),
                fetch_lrclib_lyrics(
                    &http_l,
                    &t_refs,
                    &a_refs,
                    &bt,
                    &pa,
                    &ar,
                    &ct,
                    duration_secs,
                ),
            )
            .await
            .ok()
            .flatten();
            let _ = tx_l.send(ProviderMsg::Synced { rank: 1, res });
        });
        guards.0.push(h.abort_handle());
    }

    {
        let tx_n = tx.clone();
        let http_n = http.clone();
        let bt = bare_title_owned.clone();
        let pa = primary_artist_owned.clone();
        let vw = clean_title.clone();
        let h = tokio::spawn(async move {
            let res = tokio::time::timeout(
                std::time::Duration::from_millis(1500),
                fetch_netease_yrc_lyrics(&http_n, &bt, &pa, &vw, duration_secs),
            )
            .await
            .ok()
            .flatten();
            let _ = tx_n.send(ProviderMsg::Synced { rank: 2, res });
        });
        guards.0.push(h.abort_handle());
    }

    {
        let tx_a = tx.clone();
        let http_a = http.clone();
        let tc = title_candidates.clone();
        let pa = primary_artist_owned.clone();
        let vw = clean_title.clone();
        let h = tokio::spawn(async move {
            let refs: Vec<&str> = tc.iter().map(|s| s.as_str()).collect();
            let res = tokio::time::timeout(
                std::time::Duration::from_millis(2500),
                fetch_audset_ru_lyrics(&http_a, &refs, &pa, &vw, duration_secs),
            )
            .await
            .unwrap_or(Ok(None))
            .ok()
            .flatten();
            let _ = tx_a.send(ProviderMsg::Synced { rank: 3, res });
        });
        guards.0.push(h.abort_handle());
    }

    if let Some(tok) = genius_token.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let tx_g = tx.clone();
        let http_g = http.clone();
        let tok_s = tok.to_string();
        let bt = bare_title_owned.clone();
        let pa = primary_artist_owned.clone();
        let h = tokio::spawn(async move {
            let found = async {
                let (_, _, page_url) = tokio::time::timeout(
                    std::time::Duration::from_millis(2500),
                    resolve_genius_hit(&http_g, &tok_s, &bt, &pa),
                )
                .await
                .ok()
                .flatten()?;
                tokio::time::timeout(
                    std::time::Duration::from_millis(2500),
                    fetch_genius_page_lyrics(&http_g, &page_url),
                )
                .await
                .ok()
                .flatten()
            }
            .await;
            let _ = tx_g.send(ProviderMsg::Genius(found));
        });
        guards.0.push(h.abort_handle());
    }
    drop(tx);

    let mut genius_res: Option<Vec<String>> = None;
    let mut synced_cands: Vec<(u8, i32, LyricsPayload)> = Vec::new();
    let mut plain_cands: Vec<(u8, LyricsPayload)> = Vec::new();
    let mut grace_deadline: Option<tokio::time::Instant> = None;

    while synced_remaining > 0 || genius_pending {
        let msg = if let Some(dl) = grace_deadline {
            tokio::select! {
                biased;
                m = rx.recv() => m,
                _ = tokio::time::sleep_until(dl) => None,
            }
        } else {
            rx.recv().await
        };
        let Some(msg) = msg else {
            break;
        };
        match msg {
            ProviderMsg::Genius(g) => {
                genius_pending = false;
                genius_res = g;
            }
            ProviderMsg::Synced { rank, res } => {
                synced_remaining = synced_remaining.saturating_sub(1);
                if let Some((p, diff)) = res {
                    if p.has_synced && lyrics_duration_compatible(&p, duration_secs) {
                        let instant_win = has_word_sync(&p) && diff <= 1;
                        synced_cands.push((rank, diff, p));
                        if instant_win {
                            break;
                        }
                        if grace_deadline.is_none() {
                            grace_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(280),
                            );
                        }
                    } else if !p.plain_lines.is_empty() {
                        plain_cands.push((rank, p));
                    }
                }
            }
        }
        if synced_remaining == 0 && !synced_cands.is_empty() {
            break;
        }
    }
    drop(guards);

    let exact_line_synced = synced_cands.iter().any(|(_, diff, _)| *diff <= 1);
    let mut best_synced: Option<LyricsPayload> = synced_cands
        .iter()
        .filter(|(_, _, p)| has_word_sync(p))
        .filter(|(_, diff, _)| !exact_line_synced || *diff <= 2)
        .min_by_key(|(rank, diff, _)| (*diff, *rank))
        .map(|(_, _, p)| p.clone());

    if best_synced.is_none() {
        best_synced = synced_cands
            .iter()
            .min_by_key(|(rank, diff, _)| (*diff, *rank))
            .map(|(_, _, p)| p.clone());
    }

    if best_synced.is_none() {
        let audset_net_res = tokio::time::timeout(
            std::time::Duration::from_millis(2500),
            fetch_audset_net_lyrics(http, &title_refs, primary_artist, version_want, duration_secs),
        )
        .await
        .unwrap_or(Ok(None))
        .ok()
        .flatten();
        if let Some((mut p, _)) = audset_net_res {
            if p.has_synced && lyrics_duration_compatible(&p, duration_secs) {
                best_synced = Some(p);
            } else if genius_res.is_none() && plain_cands.is_empty() {
                p.word_sync_checked = true;
                return Ok(Some(p));
            }
        }
    }

    if let Some(mut synced) = best_synced {
        synced.word_sync_checked = true;
        if let Some(genius_plain) = genius_res {
            if !genius_plain.is_empty() {
                synced.plain_lines = genius_plain;
            }
        }
        return Ok(Some(synced));
    }

    if let Some(genius_plain) = genius_res {
        if !genius_plain.is_empty() {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: genius_plain,
                word_sync_checked: true,
            }));
        }
    }

    plain_cands.sort_by_key(|(rank, _)| *rank);
    for (_, mut p) in plain_cands {
        if !p.plain_lines.is_empty() {
            p.word_sync_checked = true;
            return Ok(Some(p));
        }
    }

    if let Some(&cand_title) = title_refs.first() {
        if let Ok(Ok(Some(lirik_plain))) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fetch_lirik_web_id(http, cand_title, primary_artist),
        )
        .await
        {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: lirik_plain,
                word_sync_checked: true,
            }));
        }
    }

    if let Some(&cand_title) = title_refs.first() {
        if let Ok(Ok(Some(ovh_plain))) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fetch_lyrics_ovh(http, cand_title, primary_artist),
        )
        .await
        {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: ovh_plain,
                word_sync_checked: true,
            }));
        }
    }

    Ok(None)
}

pub async fn verify_genius_token(http: &Client, raw_token: &str) -> Result<(), String> {
    let token = raw_token.trim();
    if token.is_empty() {
        return Err("Введите Genius API токен".to_string());
    }
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        http.get("https://api.genius.com/search")
            .query(&[("q", "test")])
            .header("Authorization", format!("Bearer {}", token))
            .send(),
    )
    .await
    .map_err(|_| "Таймаут проверки Genius API".to_string())?
    .map_err(|e| format!("Ошибка сети Genius API: {}", e))?;
    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else if status.as_u16() == 401 || status.as_u16() == 403 {
        Err(format!("Неверный Genius API токен (HTTP {})", status.as_u16()))
    } else {
        Err(format!("Genius API вернул HTTP {}", status.as_u16()))
    }
}

async fn resolve_genius_hit(
    http: &Client,
    token: &str,
    bare_title: &str,
    primary_artist: &str,
) -> Option<(String, String, String)> {
    let q = if !primary_artist.is_empty() {
        format!("{} {}", primary_artist.trim(), bare_title.trim())
    } else {
        bare_title.trim().to_string()
    };
    if q.trim().is_empty() {
        return None;
    }
    let resp = http
        .get("https://api.genius.com/search")
        .query(&[("q", q.as_str())])
        .header("Authorization", format!("Bearer {}", token.trim()))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let hits = val
        .get("response")
        .and_then(|r| r.get("hits"))
        .and_then(|h| h.as_array())?;
    let want_title = fold_ru_yo(bare_title);
    let want_artist = fold_ru_yo(primary_artist);
    let mut best_hit: Option<(i32, String, String, String)> = None;
    for hit in hits {
        let Some(res) = hit.get("result") else { continue };
        let url = res.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !url.starts_with("https://genius.com/") {
            continue;
        }
        let raw_title = res.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let raw_artist = res
            .get("primary_artist")
            .and_then(|a| a.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(score) = audset_match_score(raw_title, raw_artist, &want_title, &want_artist) else {
            continue;
        };
        if best_hit.as_ref().map(|(bs, _, _, _)| score > *bs).unwrap_or(true) {
            best_hit = Some((
                score,
                raw_title.to_string(),
                raw_artist.to_string(),
                url.to_string(),
            ));
        }
    }
    best_hit.map(|(_, t, a, u)| (t, a, u))
}

async fn fetch_genius_page_lyrics(http: &Client, page_url: &str) -> Option<Vec<String>> {
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let html_resp = http
        .get(page_url)
        .header("User-Agent", ua)
        .send()
        .await
        .ok()?;
    if !html_resp.status().is_success() {
        return None;
    }
    let html = html_resp.text().await.ok()?;
    parse_genius_html(&html)
}

fn parse_genius_html(html: &str) -> Option<Vec<String>> {
    if let Some(v) = crate::ffi::parse_genius_html(html) {
        return v;
    }
    let mut out = Vec::new();
    let mut rest = html;
    let marker = "data-lyrics-container=\"true\"";
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let mut depth = 1i32;
        let mut idx = 0usize;
        let bytes = body.as_bytes();
        let mut end = body.len();
        let mut exclude_depth = 0i32;
        let mut kept = String::new();
        while idx < bytes.len() {
            if bytes[idx] == b'<' {
                let slice = &body[idx..];
                if slice.starts_with("<div")
                    && slice
                        .as_bytes()
                        .get(4)
                        .map(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace())
                        .unwrap_or(true)
                {
                    depth += 1;
                    let tag_end = slice.find('>').unwrap_or(slice.len());
                    let open_tag = &slice[..tag_end];
                    if exclude_depth > 0 || open_tag.contains("data-exclude-from-selection=\"true\"") {
                        exclude_depth += 1;
                    } else {
                        kept.push_str(&slice[..tag_end.min(slice.len())]);
                        if tag_end < slice.len() {
                            kept.push('>');
                        }
                    }
                    idx += if tag_end < slice.len() { tag_end + 1 } else { slice.len() };
                    continue;
                } else if slice.starts_with("</div>") {
                    depth -= 1;
                    if depth == 0 {
                        end = idx;
                        break;
                    }
                    if exclude_depth > 0 {
                        exclude_depth -= 1;
                    } else {
                        kept.push_str("</div>");
                    }
                    idx += 6;
                    continue;
                }
            }
            if exclude_depth == 0 {
                let ch = body[idx..].chars().next().unwrap();
                kept.push(ch);
                idx += ch.len_utf8();
            } else {
                let ch = body[idx..].chars().next().unwrap();
                idx += ch.len_utf8();
            }
        }
        let chunk = kept
            .replace("<br/>", "\n")
            .replace("<br />", "\n")
            .replace("<br>", "\n")
            .replace("</p>", "\n");
        let cleaned = decode_html_entities(&strip_html_tags(&chunk));
        for line in cleaned.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.ends_with("Contributors") || (t.ends_with("Lyrics") && t.len() < 48) {
                continue;
            }
            if t.starts_with("You might also like") || t.starts_with("Embed") {
                continue;
            }
            out.push(t.to_string());
        }
        rest = if end + 6 <= body.len() { &body[end + 6..] } else { "" };
    }
    if out.len() >= 2 { Some(out) } else { None }
}

async fn fetch_netease_yrc_lyrics(
    http: &Client,
    bare_title: &str,
    primary_artist: &str,
    version_want: &str,
    duration_secs: i32,
) -> Option<(LyricsPayload, i32)> {
    let now_s = unix_now_secs();
    if NETEASE_SEARCH_ENCRYPTED_UNTIL.load(Ordering::Relaxed) > now_s {
        return None;
    }
    let q = if !primary_artist.is_empty() {
        format!("{} {}", primary_artist.trim(), bare_title.trim())
    } else {
        bare_title.trim().to_string()
    };
    if q.trim().is_empty() {
        return None;
    }
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let resp = http
        .get("https://music.163.com/api/search/get/web")
        .query(&[("s", q.as_str()), ("type", "1"), ("limit", "8")])
        .header("User-Agent", ua)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    if val.get("result").and_then(|r| r.as_str()).is_some() {
        NETEASE_SEARCH_ENCRYPTED_UNTIL.store(now_s.saturating_add(900), Ordering::Relaxed);
        return None;
    }
    let songs = val
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(|s| s.as_array())?;
    let want_title = fold_ru_yo(bare_title);
    let want_artist = fold_ru_yo(primary_artist);
    let mut cands: Vec<(i32, i32, u64)> = Vec::new();
    for song in songs {
        let Some(id) = song.get("id").and_then(|v| v.as_u64()) else { continue };
        let st = song.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if has_version_mismatch(version_want, st) {
            continue;
        }
        let sa = song
            .get("artists")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.get("name").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let Some(score) = audset_match_score(st, &sa, &want_title, &want_artist) else {
            continue;
        };
        let dur_s = song
            .get("duration")
            .and_then(|v| v.as_u64())
            .map(|d| (d / 1000) as i32)
            .unwrap_or(0);
        let diff = if duration_secs > 0 && dur_s > 0 {
            (duration_secs - dur_s).abs()
        } else {
            60
        };
        if duration_secs > 0 && dur_s > 0 && diff > 4 {
            continue;
        }
        if !cands.iter().any(|(_, _, existing)| *existing == id) {
            cands.push((score, diff, id));
        }
    }
    cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut lrc_fallback: Option<(LyricsPayload, i32)> = None;
    for (_, best_diff, song_id) in cands.into_iter().take(3) {
        let norm_diff = if best_diff == 60 { 99 } else { best_diff };
        let Ok(lresp) = http
            .get("https://music.163.com/api/song/lyric/v1")
            .query(&[
                ("id", song_id.to_string()),
                ("lv", "1".to_string()),
                ("yv", "1".to_string()),
                ("tv", "-1".to_string()),
            ])
            .header("User-Agent", ua)
            .header("Referer", "https://music.163.com/")
            .send()
            .await
        else {
            continue;
        };
        if !lresp.status().is_success() {
            continue;
        }
        let Ok(lval) = lresp.json::<Value>().await else {
            continue;
        };
        if let Some(yrc_raw) = lval
            .get("yrc")
            .and_then(|y| y.get("lyric"))
            .and_then(|v| v.as_str())
        {
            let lines = parse_netease_yrc(yrc_raw, duration_secs);
            if !lines.is_empty() {
                let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
                return Some((
                    LyricsPayload {
                        has_synced: true,
                        lines,
                        plain_lines,
                        word_sync_checked: true,
                    },
                    norm_diff,
                ));
            }
        }
        if lrc_fallback.is_none() {
            if let Some(lrc_raw) = lval
                .get("lrc")
                .and_then(|y| y.get("lyric"))
                .and_then(|v| v.as_str())
            {
                let lines = parse_lrc(lrc_raw, duration_secs);
                if !lines.is_empty() {
                    let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
                    lrc_fallback = Some((
                        LyricsPayload {
                            has_synced: true,
                            lines,
                            plain_lines,
                            word_sync_checked: false,
                        },
                        norm_diff,
                    ));
                }
            }
        }
    }
    lrc_fallback
}

pub fn parse_netease_yrc(raw: &str, duration_secs: i32) -> Vec<LyricEntry> {
    if let Some(v) = crate::ffi::parse_netease_yrc(raw, duration_secs) {
        return v;
    }
    let mut out = Vec::new();
    let dur_ms = (duration_secs.max(0) as u64) * 1000;
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('[') {
            continue;
        }
        let Some(end_bracket) = trimmed.find(']') else { continue };
        let header = &trimmed[1..end_bracket];
        let Some((ls_str, ld_str)) = header.split_once(',') else { continue };
        let (Ok(line_start), Ok(line_dur)) = (ls_str.trim().parse::<u64>(), ld_str.trim().parse::<u64>()) else {
            continue;
        };
        let mut rest = &trimmed[end_bracket + 1..];
        let mut words: Vec<(u64, u64, String)> = Vec::new();
        let mut full_text = String::new();
        let mut cur_ws: Option<u64> = None;
        let mut cur_we: Option<u64> = None;
        let mut cur_seg = String::new();
        while !rest.is_empty() {
            if let Some(open) = rest.find('(') {
                let before = &rest[..open];
                if !before.is_empty() {
                    cur_seg.push_str(before);
                }
                let after_open = &rest[open + 1..];
                let maybe_timing = after_open.find(')').and_then(|close| {
                    let meta = &after_open[..close];
                    let mut parts = meta.split(',');
                    let p0 = parts.next()?.trim().parse::<u64>().ok()?;
                    let p1 = parts.next()?.trim().parse::<u64>().ok()?;
                    Some((close, p0, p1))
                });
                if let Some((close, ws, wd)) = maybe_timing {
                    if let Some(prev_ws) = cur_ws.take() {
                        if !cur_seg.is_empty() {
                            let prev_we = cur_we.take().unwrap_or(prev_ws.saturating_add(40));
                            full_text.push_str(&cur_seg);
                            words.push((prev_ws, prev_we, std::mem::take(&mut cur_seg)));
                        }
                    } else if !cur_seg.is_empty() {
                        let clean_prefix = std::mem::take(&mut cur_seg);
                        full_text.push_str(&clean_prefix);
                        words.push((ws, ws.saturating_add(40), clean_prefix));
                    }
                    cur_ws = Some(ws);
                    cur_we = Some(ws.saturating_add(wd.max(40)));
                    rest = &after_open[close + 1..];
                } else {
                    cur_seg.push('(');
                    rest = after_open;
                }
            } else {
                cur_seg.push_str(rest);
                break;
            }
        }
        if let Some(prev_ws) = cur_ws.take() {
            if !cur_seg.is_empty() {
                let prev_we = cur_we.take().unwrap_or(prev_ws.saturating_add(40));
                full_text.push_str(&cur_seg);
                words.push((prev_ws, prev_we, cur_seg));
            }
        }
        let clean = full_text.trim().to_string();
        if clean.is_empty()
            || is_paywall_lyrics(&clean)
            || is_metadata_credit_line(&clean)
            || is_instrumental_placeholder(&clean)
            || is_section_header_line(&clean)
        {
            continue;
        }
        let total_chars = full_text.chars().count().max(1) as f32;
        let mut consumed = 0usize;
        let mut word_timings = Vec::with_capacity(words.len());
        for (ws, we, seg) in words {
            consumed += seg.chars().count();
            word_timings.push(WordTiming {
                text: seg,
                start_ms: ws,
                end_ms: we.max(ws.saturating_add(40)),
                char_end: (consumed as f32 / total_chars).clamp(0.0, 1.0),
            });
        }
        let mut end_ms = line_start.saturating_add(line_dur.max(300));
        if dur_ms > line_start && end_ms > dur_ms {
            end_ms = dur_ms;
        }
        out.push(LyricEntry {
            start_ms: line_start,
            end_ms,
            text: clean,
            words: word_timings,
            has_explicit_end: true,
        });
    }
    out.sort_by_key(|l| l.start_ms);
    for i in 0..out.len() {
        if i + 1 < out.len() && out[i].end_ms > out[i + 1].start_ms && out[i + 1].start_ms > out[i].start_ms + 120 {
            out[i].end_ms = out[i + 1].start_ms;
        }
        let line_end = out[i].end_ms;
        out[i].words.retain(|w| w.start_ms < line_end);
        for w in &mut out[i].words {
            if w.end_ms > line_end {
                w.end_ms = line_end;
            }
        }
    }
    out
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
) -> Option<(LyricsPayload, i32)> {
    let mut best_plain_lrclib: Option<LyricsPayload> = None;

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
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    std::time::Duration::from_millis(1600),
                    req.send(),
                )
                .await
                {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            if let Some(payload) = parse_lrclib_object(&val, duration_secs) {
                                if payload.has_synced {
                                    let d = val
                                        .get("duration")
                                        .and_then(|v| v.as_f64())
                                        .unwrap_or(0.0)
                                        .round() as i32;
                                    let diff = if duration_secs > 0 && d > 0 {
                                        (duration_secs - d).abs()
                                    } else {
                                        99
                                    };
                                    if duration_secs == 0 || d == 0 || diff <= 4 {
                                        return Some((payload, diff));
                                    }
                                } else {
                                    best_plain_lrclib = Some(payload);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let title_norm = crate::models::normalize_text(bare_title);
    let artist_norm = crate::models::normalize_text(primary_artist);
    for cand_title in title_candidates.iter().take(1) {
        if cand_title.is_empty() || primary_artist.is_empty() {
            continue;
        }
        if let Ok(Ok(resp)) = tokio::time::timeout(
            std::time::Duration::from_millis(1600),
            http.get("https://lrclib.net/api/search")
                .query(&[
                    ("track_name", *cand_title),
                    ("artist_name", primary_artist),
                ])
                .send(),
        )
        .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.as_array() {
                        if let Some(p) = pick_best_lrclib_item(
                            arr,
                            &title_norm,
                            &artist_norm,
                            clean_title,
                            duration_secs,
                            &mut best_plain_lrclib,
                        ) {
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
        if let Ok(Ok(resp)) = tokio::time::timeout(
            std::time::Duration::from_millis(1600),
            http.get("https://lrclib.net/api/search")
                .query(&[("q", q)])
                .send(),
        )
        .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.as_array() {
                        if let Some(p) = pick_best_lrclib_item(
                            arr,
                            &title_norm,
                            &artist_norm,
                            clean_title,
                            duration_secs,
                            &mut best_plain_lrclib,
                        ) {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }

    best_plain_lrclib.map(|p| (p, 99))
}

fn pick_best_lrclib_item(
    arr: &[Value],
    title_norm: &str,
    artist_norm: &str,
    version_want: &str,
    duration_secs: i32,
    best_plain: &mut Option<LyricsPayload>,
) -> Option<(LyricsPayload, i32)> {
    let mut best_word: Option<(i32, LyricsPayload)> = None;
    let mut best_synced: Option<(i32, LyricsPayload)> = None;
    for item in arr {
        let raw_t = item.get("trackName").and_then(|v| v.as_str()).unwrap_or("");
        if has_version_mismatch(version_want, raw_t) {
            continue;
        }
        let it_title = crate::models::normalize_text(raw_t);
        let it_artist = crate::models::normalize_text(
            item.get("artistName").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let title_ok = title_norm.is_empty()
            || (!it_title.is_empty()
                && (it_title == title_norm
                    || it_title.contains(title_norm)
                    || title_norm.contains(&it_title)));
        let artist_ok = artist_norm.is_empty()
            || (!it_artist.is_empty()
                && (it_artist.contains(artist_norm) || artist_norm.contains(&it_artist)));
        if !title_ok || !artist_ok {
            continue;
        }
        let Some(p) = parse_lrclib_object(item, duration_secs) else { continue };
        let d = item
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .round() as i32;
        let diff = if duration_secs > 0 && d > 0 {
            (duration_secs - d).abs()
        } else {
            99
        };
        if p.has_synced {
            if duration_secs > 0 && d > 0 && diff > 4 {
                continue;
            }
            if has_word_sync(&p) && diff <= 2 {
                if best_word.as_ref().map(|(bd, _)| diff < *bd).unwrap_or(true) {
                    best_word = Some((diff, p));
                }
            } else if best_synced.as_ref().map(|(bd, _)| diff < *bd).unwrap_or(true) {
                best_synced = Some((diff, p));
            }
        } else if best_plain.is_none() && !p.plain_lines.is_empty() {
            *best_plain = Some(p);
        }
    }
    best_word
        .or(best_synced)
        .map(|(d, p)| (p, d))
}

fn strip_title_parens(title: &str) -> String {
    if let Some(v) = crate::ffi::strip_title_parens(title) {
        return v;
    }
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
    if let Some(v) = crate::ffi::clean_artist_noise(artist) {
        return v;
    }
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
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return None;
            };
            let base = reqwest::Url::parse(&url).ok()?;
            let next = base.join(loc).ok()?;
            if !is_allowed_zvuk_url(next.as_str()) {
                return None;
            }
            url = next.to_string();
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
    version_want: &str,
    duration_secs: i32,
) -> Result<Option<(LyricsPayload, i32)>, String> {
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

    let mut matched_ids: Vec<(String, i32)> = Vec::new();
    let gql_query = "query search($query: String!, $limit: Int) { search(query: $query) { tracks(limit: $limit) { items { id title duration artists { title } } } } }";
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
            if tid.is_empty() || matched_ids.iter().any(|(x, _)| x == &tid) {
                continue;
            }
            let raw_title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
            if has_version_mismatch(version_want, raw_title) {
                continue;
            }
            let ht = fold_ru_yo(raw_title);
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
                && !ht.is_empty()
                && (ht == want_title || ht.contains(&want_title) || want_title.contains(&ht));
            let artist_ok = want_artist.is_empty()
                || (!ha_norm.is_empty()
                    && (ha_norm.contains(&want_artist) || want_artist.contains(&ha_norm)));
            let raw_d = item
                .get("duration")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|x| x.round() as i64)))
                .unwrap_or(0);
            let dur_s = if raw_d > 3600 { (raw_d / 1000) as i32 } else { raw_d as i32 };
            let diff = if duration_secs > 0 && dur_s > 0 {
                (duration_secs - dur_s).abs()
            } else {
                99
            };
            if duration_secs > 0 && dur_s > 0 && diff > 4 {
                continue;
            }
            if title_ok && artist_ok {
                matched_ids.push((tid, diff));
            }
        }
        if !matched_ids.is_empty() {
            break;
        }
    }

    matched_ids.sort_by_key(|(_, d)| *d);
    matched_ids.truncate(3);
    let mut plain_fallback: Option<LyricsPayload> = None;
    for (track_id, diff) in matched_ids {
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
                return Ok(Some((
                    LyricsPayload {
                        has_synced: true,
                        lines: parsed,
                        plain_lines,
                        word_sync_checked: false,
                    },
                    diff,
                )));
            }
            if ltype == "subtitle" {
                continue;
            }
        }
        let plain_lines: Vec<String> = raw
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !is_instrumental_placeholder(l))
            .collect();
        if plain_lines.len() >= 2 && plain_fallback.is_none() {
            plain_fallback = Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines,
                word_sync_checked: false,
            });
        }
    }
    Ok(plain_fallback.map(|p| (p, 99)))
}

fn parse_audset_ru_search_html(html: &str) -> Vec<(String, String, String)> {
    if let Some(v) = crate::ffi::parse_audset_ru_search_html(html) {
        return v;
    }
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
            .unwrap_or(start_ms.saturating_add(3000));
        let text = pair[2].as_str().unwrap_or("").trim();
        if text.is_empty()
            || is_paywall_lyrics(text)
            || is_metadata_credit_line(text)
            || is_instrumental_placeholder(text)
            || is_section_header_line(text)
        {
            continue;
        }
        rows.push((start_ms, end_ms, text.to_string()));
    }
    if rows.is_empty() {
        return None;
    }
    let max_ts = rows.iter().map(|(s, e, _)| (*s).max(*e)).max().unwrap_or(0);
    if max_ts < 1000 && duration_secs > 30 {
        for (s, e, _) in &mut rows {
            *s = s.saturating_mul(1000);
            *e = e.saturating_mul(1000);
        }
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
            has_explicit_end: true,
        });
    }
    let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
    Some(LyricsPayload {
        has_synced: true,
        lines,
        plain_lines,
        word_sync_checked: false,
    })
}

fn parse_audset_ru_lyrics_html(html: &str) -> Option<Vec<String>> {
    if let Some(v) = crate::ffi::parse_audset_ru_lyrics_html(html) {
        return v;
    }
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
    if let Some(v) = crate::ffi::audset_match_score(cand_title, cand_artist, want_title, want_artist) {
        return v;
    }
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
    let mut score = if title_exact { 4 } else { 1 };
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
    version_want: &str,
    duration_secs: i32,
) -> Result<Option<(LyricsPayload, i32)>, String> {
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
            if has_version_mismatch(version_want, &title) {
                continue;
            }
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
                        return Ok(Some((p, 99)));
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
                                word_sync_checked: false,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(plain_fallback.map(|p| (p, 99)))
}

fn parse_audset_net_lyrics_json(val: &Value, duration_secs: i32) -> Option<LyricsPayload> {
    let dur_ms = (duration_secs.max(0) as u64) * 1000;
    if let Some(arr) = val.get("synchronized_lyrics").and_then(|v| v.as_array()) {
        let mut rows: Vec<(u64, u64, String, bool)> = Vec::new();
        for item in arr {
            let Some(start_s) = item.get("time").and_then(|v| v.as_f64()) else {
                continue;
            };
            let start_ms = (start_s.max(0.0) * 1000.0).round() as u64;
            let end_opt = item.get("end").and_then(|v| v.as_f64());
            let end_ms = end_opt
                .map(|e| (e.max(0.0) * 1000.0).round() as u64)
                .unwrap_or(start_ms.saturating_add(3000));
            let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty()
                || is_paywall_lyrics(text)
                || is_metadata_credit_line(text)
                || is_instrumental_placeholder(text)
                || is_section_header_line(text)
            {
                continue;
            }
            rows.push((start_ms, end_ms, text.to_string(), end_opt.is_some()));
        }
        if !rows.is_empty() {
            rows.sort_by_key(|(s, _, _, _)| *s);
            let mut lines = Vec::with_capacity(rows.len());
            for i in 0..rows.len() {
                let (start_ms, raw_end, ref text, has_end) = rows[i];
                let mut end_ms = raw_end.max(start_ms.saturating_add(300));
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
                    has_explicit_end: has_end,
                });
            }
            let plain_lines = lines.iter().map(|l| l.text.clone()).collect();
            return Some(LyricsPayload {
                has_synced: true,
                lines,
                plain_lines,
                word_sync_checked: false,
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
            word_sync_checked: false,
        })
    }
}

async fn fetch_audset_net_lyrics(
    http: &Client,
    title_candidates: &[&str],
    primary_artist: &str,
    version_want: &str,
    duration_secs: i32,
) -> Result<Option<(LyricsPayload, i32)>, String> {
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
            if has_version_mismatch(version_want, title) {
                continue;
            }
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
    for (_, diff, id) in scored_ids.into_iter().take(3) {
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
                if duration_secs > 0 && diff != 60 && diff > 4 {
                    continue;
                }
                let norm_d = if diff == 60 { 99 } else { diff };
                return Ok(Some((p, norm_d)));
            }
            if plain_fallback.is_none() {
                plain_fallback = Some(p);
            }
        }
    }
    Ok(plain_fallback.map(|p| (p, 99)))
}

fn slugify_lirik(s: &str) -> String {
    if let Some(v) = crate::ffi::slugify_lirik(s) {
        return v;
    }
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
    if let Some(v) = crate::ffi::parse_lirik_web_id_html(html) {
        return v;
    }
    let body_start = html.find("<body")?;
    let body = &html[body_start..];
    let end = body
        .find("<div id=\"konten\">")
        .or_else(|| body.find("<div id='konten'>"))?;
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
    if let Some(v) = crate::ffi::strip_title_noise(title) {
        return v;
    }
    let mut s = strip_ru_translation(title);
    for marker in ["(feat.", "(ft.", "[feat.", "[ft.", "(prod.", "[prod."] {
        if let Some(pos) = s.to_ascii_lowercase().find(marker) {
            s.truncate(pos);
        }
    }
    s.trim().to_string()
}

fn strip_html_tags(s: &str) -> String {
    if let Some(v) = crate::ffi::strip_html_tags(s) {
        return v;
    }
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
    if let Some(v) = crate::ffi::decode_html_entities(s) {
        return v;
    }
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
            .filter(|l| !l.is_empty() && !is_instrumental_placeholder(l))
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
        word_sync_checked: false,
    };
    if payload_is_paywall(&payload) {
        None
    } else {
        Some(payload)
    }
}

pub fn parse_lrc(raw: &str, duration_secs: i32) -> Vec<LyricEntry> {
    if let Some(v) = crate::ffi::parse_lrc(raw, duration_secs) {
        return v;
    }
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

    let mut stamped: Vec<(u64, String, Vec<(u64, String)>, Option<u64>)> = Vec::new();
    let mut end_markers: Vec<u64> = Vec::new();

    for line in raw.lines() {
        let mut rest = line.trim();
        let mut line_timestamps: Vec<u64> = Vec::new();
        while rest.starts_with('[') {
            let Some(end_bracket) = rest.find(']') else { break };
            let ts_str = &rest[1..end_bracket];
            if let Some(ms) = parse_lrc_timestamp(ts_str) {
                line_timestamps.push(ms);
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
            for ms in line_timestamps {
                end_markers.push(apply_offset(ms));
            }
            continue;
        }
        for raw_line_ms in line_timestamps {
            let (raw_clean, mut word_marks, mut closing_ts) =
                parse_enhanced_words(content, raw_line_ms);
            let clean_text = if word_marks.is_empty() {
                strip_leading_section_tag(&raw_clean)
            } else {
                raw_clean
            };
            if clean_text.trim().is_empty()
                || is_paywall_lyrics(&clean_text)
                || is_metadata_credit_line(&clean_text)
                || is_instrumental_placeholder(&clean_text)
                || is_section_header_line(&clean_text)
            {
                end_markers.push(apply_offset(closing_ts.unwrap_or(raw_line_ms)));
                continue;
            }
            let line_ms = apply_offset(raw_line_ms);
            if offset_ms != 0 {
                for (wms, _) in &mut word_marks {
                    *wms = apply_offset(*wms);
                }
                if let Some(cts) = closing_ts {
                    closing_ts = Some(apply_offset(cts));
                }
            }
            stamped.push((line_ms, clean_text, word_marks, closing_ts));
        }
    }

    stamped.sort_by_key(|(ms, _, _, _)| *ms);
    let mut deduped: Vec<(u64, String, Vec<(u64, String)>, Option<u64>)> = Vec::with_capacity(stamped.len());
    for item in stamped {
        let same_ts = deduped.last().map(|prev| prev.0 == item.0).unwrap_or(false);
        if same_ts {
            let same_key = deduped
                .last()
                .map(|prev| crate::models::normalize_text(&prev.1) == crate::models::normalize_text(&item.1))
                .unwrap_or(false);
            if same_key {
                let keep_new = deduped
                    .last()
                    .map(|prev| item.2.len() > prev.2.len() || (item.2.len() == prev.2.len() && item.1.len() > prev.1.len()))
                    .unwrap_or(false);
                if keep_new {
                    if let Some(last) = deduped.last_mut() {
                        *last = item;
                    }
                }
            } else if let Some(last) = deduped.last_mut() {
                if last.2.is_empty()
                    && item.2.is_empty()
                    && last.1.chars().count() + item.1.chars().count() <= 120
                {
                    last.1.push_str(" / ");
                    last.1.push_str(&item.1);
                    if item.3.is_some() {
                        last.3 = match (last.3, item.3) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (None, Some(b)) => Some(b),
                            (a, None) => a,
                        };
                    }
                } else {
                    deduped.push(item);
                }
            }
        } else {
            deduped.push(item);
        }
    }
    let stamped = deduped;
    end_markers.sort_unstable();
    let dur_ms = (duration_secs.max(0) as u64) * 1000;

    let mut out = Vec::with_capacity(stamped.len());
    for (i, (start_ms, text, word_marks, closing_ts)) in stamped.iter().enumerate() {
        let next_start = if i + 1 < stamped.len() {
            Some(stamped[i + 1].0)
        } else {
            None
        };
        let marker_end = end_markers.iter().copied().find(|&em| {
            em > start_ms.saturating_add(200) && next_start.map(|ns| em <= ns).unwrap_or(true)
        });
        let has_explicit_end = closing_ts.is_some() || marker_end.is_some();
        let raw_end = if let Some(cts) = *closing_ts {
            let bounded = next_start
                .filter(|&ns| ns >= *start_ms)
                .map(|ns| cts.min(ns))
                .unwrap_or(cts);
            bounded.max(start_ms.saturating_add(120))
        } else if let Some(me) = marker_end {
            me.max(start_ms.saturating_add(120))
        } else if let Some(ns) = next_start {
            ns
        } else if dur_ms > *start_ms {
            dur_ms
        } else {
            start_ms.saturating_add(4000)
        };
        let end_ms = if let Some(ns) = next_start.filter(|&ns| ns >= *start_ms) {
            raw_end.min(ns)
        } else if dur_ms > *start_ms {
            raw_end.min(dur_ms)
        } else {
            raw_end
        };
        let words = build_word_timings(text, word_marks, end_ms, closing_ts.is_some());
        out.push(LyricEntry {
            start_ms: *start_ms,
            end_ms,
            text: text.clone(),
            words,
            has_explicit_end,
        });
    }
    out
}

fn parse_enhanced_words(content: &str, line_start_ms: u64) -> (String, Vec<(u64, String)>, Option<u64>) {
    if !content.contains('<') || !content.contains('>') {
        return (content.to_string(), Vec::new(), None);
    }
    let mut clean = String::new();
    let mut marks: Vec<(u64, String)> = Vec::new();
    let mut cur_ts = line_start_ms;
    let mut last_tag_ts: Option<u64> = None;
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
            last_tag_ts = Some(ts);
            found_tag = true;
        } else {
            clean.push('<');
            clean.push_str(tag);
            clean.push('>');
        }
        rest = &after_open[close + 1..];
    }
    let mut closing_ts = None;
    if !rest.is_empty() {
        clean.push_str(rest);
        if found_tag {
            marks.push((cur_ts, rest.to_string()));
        }
    } else if found_tag {
        closing_ts = last_tag_ts;
    }
    if !found_tag {
        return (content.to_string(), Vec::new(), None);
    }
    (clean.trim().to_string(), marks, closing_ts)
}

fn build_word_timings(
    clean_text: &str,
    marks: &[(u64, String)],
    line_end_ms: u64,
    has_closing_ts: bool,
) -> Vec<WordTiming> {
    if marks.is_empty() {
        return Vec::new();
    }
    let total_chars = clean_text.chars().count().max(1) as f32;
    let mut consumed = 0usize;
    let mut out = Vec::with_capacity(marks.len());
    for (i, (start_ms, seg)) in marks.iter().enumerate() {
        consumed += seg.chars().count();
        let end_ms = if i + 1 < marks.len() {
            marks[i + 1].0.max(*start_ms + 40)
        } else if has_closing_ts {
            line_end_ms.max(*start_ms + 120)
        } else {
            let char_cap = (seg.trim().chars().count().max(2) as u64).saturating_mul(140).clamp(320, 1200);
            line_end_ms.min(start_ms.saturating_add(char_cap)).max(*start_ms + 120)
        };
        out.push(WordTiming {
            text: seg.clone(),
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
        (s, f.trim())
    } else if let Some((s, f)) = rest.split_once(':') {
        (s, f.trim())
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
    Some(mins.saturating_mul(60_000).saturating_add(secs.saturating_mul(1000)).saturating_add(ms))
}
