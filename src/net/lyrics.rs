use reqwest::Client;
use serde_json::Value;

use crate::models::{is_paywall_lyrics, strip_ru_translation, LyricEntry, LyricsPayload, WordTiming};

pub async fn fetch_lyrics(
    http: &Client,
    title: &str,
    artist: &str,
    duration_secs: i32,
) -> Result<Option<LyricsPayload>, String> {
    let clean_title = strip_title_noise(title);
    let alt_title = clean_title.trim_start_matches('#').trim().to_string();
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
    let title_candidates = if !alt_title.is_empty() && alt_title != clean_title {
        vec![clean_title.as_str(), alt_title.as_str()]
    } else {
        vec![clean_title.as_str()]
    };
    for cand_title in &title_candidates {
        for cand_artist in &artist_candidates {
            if !cand_title.is_empty() && !cand_artist.is_empty() {
                let mut req = http.get("https://lrclib.net/api/get").query(&[
                    ("track_name", *cand_title),
                    ("artist_name", *cand_artist),
                ]);
                if duration_secs > 0 {
                    req = req.query(&[("duration", &duration_secs.to_string())]);
                }
                if let Ok(resp) = req.send().await {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            if let Some(payload) = parse_lrclib_object(&val, duration_secs) {
                                return Ok(Some(payload));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut best_plain_lrclib: Option<LyricsPayload> = None;
    let mut queries = vec![format!("{} {}", artist, clean_title)];
    if !primary_artist.is_empty() && primary_artist != artist {
        queries.push(format!("{} {}", primary_artist, clean_title));
    }
    if !alt_title.is_empty() && alt_title != clean_title {
        queries.push(format!("{} {}", primary_artist, alt_title));
        queries.push(alt_title.clone());
    }

    for q in &queries {
        let q = q.trim();
        if q.is_empty() {
            continue;
        }
        let Ok(resp) = http
            .get("https://lrclib.net/api/search")
            .query(&[("q", q)])
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        let Some(arr) = val.as_array() else {
            continue;
        };

        let mut best_synced: Option<(i32, LyricsPayload)> = None;
        for item in arr {
            let Some(p) = parse_lrclib_object(item, duration_secs) else { continue };
            let d = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0).round() as i32;
            let diff = if duration_secs > 0 && d > 0 {
                (duration_secs - d).abs()
            } else {
                0
            };
            if p.has_synced {
                if best_synced.as_ref().map(|(bd, _)| diff < *bd).unwrap_or(true) {
                    best_synced = Some((diff, p));
                }
            } else if best_plain_lrclib.is_none() && !p.plain_lines.is_empty() {
                best_plain_lrclib = Some(p);
            }
        }
        if let Some((_, p)) = best_synced {
            return Ok(Some(p));
        }
    }

    if best_plain_lrclib.is_some() {
        return Ok(best_plain_lrclib);
    }

    for cand_title in &title_candidates {
        if let Ok(Some(genius_plain)) = fetch_genius_lyrics(http, cand_title, &primary_artist).await {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: genius_plain,
            }));
        }
    }

    for cand_title in &title_candidates {
        if let Ok(Some(ovh_plain)) = fetch_lyrics_ovh(http, cand_title, &primary_artist).await {
            return Ok(Some(LyricsPayload {
                has_synced: false,
                lines: Vec::new(),
                plain_lines: ovh_plain,
            }));
        }
    }

    Ok(None)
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
    let title_low = title.to_lowercase();
    let mut song_url: Option<String> = None;
    if let Some(sections) = val
        .get("response")
        .and_then(|r| r.get("sections"))
        .and_then(|s| s.as_array())
    {
        for sec in sections {
            if sec.get("type").and_then(|v| v.as_str()) != Some("song") {
                continue;
            }
            if let Some(hits) = sec.get("hits").and_then(|h| h.as_array()) {
                for hit in hits {
                    let Some(res) = hit.get("result") else { continue };
                    let url = res.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if !url.starts_with("https://genius.com/") {
                        continue;
                    }
                    let ht = res
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if ht == title_low || ht.contains(&title_low) || title_low.contains(&ht) {
                        song_url = Some(url.to_string());
                        break;
                    }
                    if song_url.is_none() {
                        song_url = Some(url.to_string());
                    }
                }
            }
            if song_url.is_some() {
                break;
            }
        }
    }
    let Some(url) = song_url else { return Ok(None) };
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
    let marker = "data-lyrics-container=\"true\"";
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find(marker) {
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
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&#x2019;", "’")
        .replace("&#8217;", "’")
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
    let mut stamped: Vec<(u64, String, Vec<(u64, String)>)> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('[') {
            continue;
        }
        let Some(end_bracket) = trimmed.find(']') else { continue };
        let ts_str = &trimmed[1..end_bracket];
        let content = trimmed[end_bracket + 1..].trim();
        if content.is_empty() {
            continue;
        }
        let Some(line_ms) = parse_lrc_timestamp(ts_str) else { continue };
        let (clean_text, word_marks) = parse_enhanced_words(content, line_ms);
        if clean_text.trim().is_empty() {
            continue;
        }
        stamped.push((line_ms, clean_text, word_marks));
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
            if found_tag {
                marks.push((cur_ts, before.to_string()));
            }
        }
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            clean.push_str(&rest[open..]);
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
}
