use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Track {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub version: String,
    pub duration_secs: i32,
    pub source: String,
    pub source_id: String,
    pub stream_url: String,
    pub artwork_url: String,
    pub page_url: String,
    pub bitrate_kbps: i32,
    pub codec: String,
    pub lossless: bool,
    pub explicit: bool,
    pub cache_allowed: bool,
    pub local_path: Option<String>,
    pub genre: String,
    pub region: String,
    pub availability: String,
    pub release_year: i32,
    pub album: String,
    pub album_type: String,
    pub label: String,
    pub artist_id: String,
    pub album_id: String,
    pub waveform_48: Vec<f32>,
    pub waveform_76: Vec<f32>,
    pub loudness_gain: f32,
    pub liked: bool,
    pub disliked: bool,
    pub cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WordTiming {
    pub start_ms: u64,
    pub end_ms: u64,
    pub char_end: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LyricEntry {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default)]
    pub words: Vec<WordTiming>,
}

impl LyricEntry {
    fn char_weight(c: char) -> (f32, f32) {
        let lc = c.to_lowercase().next().unwrap_or(c);
        match lc {
            'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я'
            | 'a' | 'e' | 'i' | 'o' | 'u' | 'y' => (1.12, 1.0),
            ',' | ';' | ':' | '.' | '!' | '?' | '—' | '–' => (1.0, 0.0),
            ' ' => (0.35, 0.0),
            '-' => (0.50, 0.0),
            _ if lc.is_alphabetic() => (0.92, 0.0),
            _ => (0.45, 0.0),
        }
    }

    fn text_weight_stats(text: &str) -> (usize, f32, f32) {
        let mut count = 0usize;
        let mut sum_w = 0.0f32;
        let mut syllables = 0.0f32;
        for c in text.chars() {
            let (w, v) = Self::char_weight(c);
            count += 1;
            sum_w += w;
            syllables += v;
        }
        (count, sum_w.max(1.0), syllables)
    }

    fn weight_to_char_frac(text: &str, char_count: usize, sum_w: f32, target_w: f32) -> f32 {
        if char_count == 0 {
            return target_w.clamp(0.0, 1.0);
        }
        let total_chars = char_count as f32;
        let mut acc_w = 0.0f32;
        let mut pos_c = target_w;
        for (idx, c) in text.chars().enumerate() {
            let (w, _) = Self::char_weight(c);
            let step = w / sum_w;
            let next_w = acc_w + step;
            if target_w <= next_w {
                let frac = (target_w - acc_w) / step.max(0.0001);
                pos_c = (idx as f32 + frac) / total_chars;
                break;
            }
            acc_w = next_w;
            pos_c = (idx + 1) as f32 / total_chars;
        }
        pos_c.clamp(0.0, 1.0)
    }

    pub fn active_span_ms(&self) -> u64 {
        let raw_span = self.end_ms.saturating_sub(self.start_ms).max(1);
        let span = raw_span as f32;
        let (char_count, _, syllables) = Self::text_weight_stats(&self.text);
        let max_speak_ms = (syllables.max(1.5) * 380.0 + char_count.max(1) as f32 * 54.0).max(1900.0);
        let target = (span * 0.97).min(max_speak_ms);
        (target.round() as u64).clamp(1, raw_span)
    }

    pub fn line_progress_at(&self, now_ms: u64) -> f32 {
        if now_ms <= self.start_ms {
            return 0.0;
        }
        if now_ms >= self.end_ms {
            return 1.0;
        }
        let span = self.end_ms.saturating_sub(self.start_ms).max(1) as f32;
        (now_ms.saturating_sub(self.start_ms) as f32 / span).clamp(0.0, 1.0)
    }

    pub fn fill_at(&self, now_ms: u64) -> f32 {
        if now_ms <= self.start_ms {
            return 0.0;
        }
        if now_ms >= self.end_ms {
            return 1.0;
        }
        if !self.words.is_empty() {
            let mut prev_frac = 0.0f32;
            for w in &self.words {
                if now_ms < w.start_ms {
                    return prev_frac;
                }
                if now_ms <= w.end_ms {
                    let span = w.end_ms.saturating_sub(w.start_ms).max(1) as f32;
                    let lin = ((now_ms.saturating_sub(w.start_ms) as f32) / span).clamp(0.0, 1.0);
                    let ease = lin * lin * (3.0 - 2.0 * lin);
                    let t = lin * 0.6 + ease * 0.4;
                    return (prev_frac + (w.char_end - prev_frac) * t).clamp(0.0, 1.0);
                }
                prev_frac = w.char_end;
            }
            return 1.0;
        }

        let elapsed = now_ms.saturating_sub(self.start_ms) as f32;
        let (char_count, sum_w, syllables) = Self::text_weight_stats(&self.text);
        let raw_span = self.end_ms.saturating_sub(self.start_ms).max(1);
        let max_speak_ms = (syllables.max(1.5) * 380.0 + char_count.max(1) as f32 * 54.0).max(1900.0);
        let active_span = ((raw_span as f32 * 0.97).min(max_speak_ms)).max(1.0);
        let target_w = (elapsed / active_span).clamp(0.0, 1.0);
        Self::weight_to_char_frac(&self.text, char_count, sum_w, target_w)
    }

    pub fn fill_at_with_vocal(
        &self,
        now_ms: u64,
        vocal_env: Option<&[f32]>,
        env_step_ms: u64,
    ) -> f32 {
        if now_ms <= self.start_ms {
            return 0.0;
        }
        if now_ms >= self.end_ms {
            return 1.0;
        }
        if !self.words.is_empty() {
            return self.fill_at(now_ms);
        }
        let raw_span = self.end_ms.saturating_sub(self.start_ms).max(1);
        let (char_count, sum_w, syllables) = Self::text_weight_stats(&self.text);
        let max_speak_ms = (syllables.max(1.5) * 380.0 + char_count.max(1) as f32 * 54.0).max(1900.0);
        let base_span = ((raw_span as f32 * 0.97).min(max_speak_ms).round() as u64).clamp(1, raw_span);
        let cap_end_ms = self.start_ms.saturating_add(base_span).min(self.end_ms);
        if now_ms >= cap_end_ms {
            return 1.0;
        }
        let mut effective_span = base_span;
        let mut vocal_progress: Option<f32> = None;
        if let Some(env) = vocal_env {
            if !env.is_empty() && env_step_ms > 0 {
                let start_idx = (self.start_ms / env_step_ms) as usize;
                let raw_end_idx = (cap_end_ms / env_step_ms) as usize;
                if start_idx < env.len() && raw_end_idx > start_idx {
                    let raw_end_clamped = raw_end_idx.min(env.len() - 1);
                    let mut last_voiced = None;
                    for i in (start_idx..=raw_end_clamped).rev() {
                        if env[i] >= 0.08 {
                            last_voiced = Some(i);
                            break;
                        }
                    }
                    if let Some(lv) = last_voiced {
                        let voiced_ms = (lv as u64 + 1)
                            .saturating_mul(env_step_ms)
                            .saturating_add(320);
                        let min_span = ((base_span as f32 * 0.90).round() as u64)
                            .max(1000)
                            .min(base_span);
                        effective_span = voiced_ms
                            .saturating_sub(self.start_ms)
                            .clamp(min_span, base_span);
                    }
                    let end_clamped = ((self.start_ms.saturating_add(effective_span) / env_step_ms) as usize)
                        .min(raw_end_clamped)
                        .max(start_idx + 1)
                        .min(env.len() - 1);
                    let eps = 0.85f32;
                    let mut total = 0.0f32;
                    let smooth_at = |idx: usize| -> f32 {
                        let a = env[idx.saturating_sub(1)].clamp(0.0, 1.0);
                        let b = env[idx].clamp(0.0, 1.0);
                        let c = env[(idx + 1).min(env.len() - 1)].clamp(0.0, 1.0);
                        (a + b * 2.0 + c) * 0.25
                    };
                    for i in start_idx..=end_clamped {
                        total += smooth_at(i) + eps;
                    }
                    if total > 0.001 {
                        let rel = now_ms.saturating_sub(self.start_ms) as f32;
                        let step_f = env_step_ms as f32;
                        let mut acc = 0.0f32;
                        for i in start_idx..=end_clamped {
                            let b_start = (i as u64 * env_step_ms).saturating_sub(self.start_ms) as f32;
                            let b_end = b_start + step_f;
                            let w = smooth_at(i) + eps;
                            if rel >= b_end {
                                acc += w;
                            } else if rel > b_start {
                                acc += w * ((rel - b_start) / step_f).clamp(0.0, 1.0);
                                break;
                            } else {
                                break;
                            }
                        }
                        vocal_progress = Some((acc / total).clamp(0.0, 1.0));
                    }
                }
            }
        }
        let effective_end_ms = self.start_ms.saturating_add(effective_span).min(self.end_ms);
        if now_ms >= effective_end_ms {
            return 1.0;
        }
        let elapsed = now_ms.saturating_sub(self.start_ms) as f32;
        let lin_t = (elapsed / effective_span.max(1) as f32).clamp(0.0, 1.0);
        let target_w = match vocal_progress {
            Some(vp) => (lin_t * 0.82 + vp * 0.18).clamp(0.0, 1.0),
            None => lin_t,
        };
        Self::weight_to_char_frac(&self.text, char_count, sum_w, target_w)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LyricsPayload {
    pub has_synced: bool,
    pub lines: Vec<LyricEntry>,
    pub plain_lines: Vec<String>,
}

pub const MAX_WAVE_DURATION_SECS: i32 = 360;

pub fn is_valid_wave_duration(duration_secs: i32) -> bool {
    duration_secs >= 60 && duration_secs <= MAX_WAVE_DURATION_SECS
}

pub fn is_phonk_track(t: &Track) -> bool {
    let g = t.genre.to_lowercase();
    if g.contains("phonk") || g.contains("фонк") {
        return true;
    }
    let hay = format!("{} {} {}", t.title, t.artist, t.album).to_lowercase();
    [
        "phonk",
        "фонк",
        "phonkgenre",
        "drift phonk",
        "brazilian phonk",
        "memphis phonk",
        "cowbell",
    ]
    .iter()
    .any(|kw| hay.contains(kw))
}

pub fn is_blocked_wave_theme(t: &Track) -> bool {
    let g = t.genre.to_lowercase();
    for kw in [
        "religious",
        "religion",
        "spiritual",
        "sacred",
        "christian",
        "gospel",
        "orthodox",
        "choral",
        "liturgy",
        "church",
        "audiobook",
        "podcast",
        "fairy",
        "lullaby",
        "meditation",
        "asmr",
        "white noise",
        "spoken",
        "религи",
        "православ",
        "молитв",
        "духовн",
        "церков",
        "частушк",
        "аудиокниг",
        "подкаст",
        "сказк",
        "детск",
        "колыбельн",
        "медитац",
        "асмр",
        "караоке",
    ] {
        if g.contains(kw) {
            return true;
        }
    }
    let hay = format!("{} {} {}", t.title, t.artist, t.album).to_lowercase();
    for kw in [
        "тропар",
        "акафист",
        "литург",
        "псалм",
        "молитв",
        "молитвослов",
        "православ",
        "пасх",
        "христос",
        "воскресе!",
        "воистину воскресе",
        "воскресенский скит",
        "монастыр",
        "церков",
        "богослуж",
        "богородиц",
        "благовест",
        "праздничный звон",
        "колокольный звон",
        "певчие голоса",
        "духовная музыка",
        "свято-елисавет",
        "любовь святая",
        "праздничный хор",
        "праздничный мужской хор",
        "мужской камерный хор",
        "частушк",
        "слушать утром",
        "аудиокниг",
        "сказка",
        "сказки",
        "подкаст",
        "белый шум",
        "звуки природы",
        "звуки дождя",
        "для сна",
        "медитац",
        "асмр",
        "asmr",
        "колыбельн",
        "детские песни",
        "поздравление с",
        "минусовка",
        "karaoke",
        "караоке",
        "white noise",
        "rain sounds",
        "sleep sounds",
        "audiobook",
        "podcast",
        "troparion",
        "liturgy",
        "psalm",
        "orthodox",
        "gregorian",
        "religious",
        "sacred choir",
        "church choir",
        "gospel choir",
        "lullaby",
    ] {
        if hay.contains(kw) {
            return true;
        }
    }
    false
}

pub fn is_wave_track_allowed(t: &Track, category_id: &str) -> bool {
    if !is_valid_wave_duration(t.duration_secs) {
        return false;
    }
    if is_blocked_wave_theme(t) {
        return false;
    }
    if category_id != "gaming" && is_phonk_track(t) {
        return false;
    }
    true
}

pub fn artist_names_norm(artist: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (name, _, _) in split_artist_chips(artist, "") {
        let mut rest = name.to_lowercase();
        for sep in [" feat. ", " ft. ", " feat ", " ft ", " x "] {
            while let Some(pos) = rest.find(sep) {
                let left = normalize_text(&rest[..pos]);
                if !left.is_empty() && !out.contains(&left) {
                    out.push(left);
                }
                rest = rest[pos + sep.len()..].to_string();
            }
        }
        let norm = normalize_text(&rest);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    if out.is_empty() {
        let norm = normalize_text(artist);
        if !norm.is_empty() {
            out.push(norm);
        }
    }
    out
}

pub fn chunk_saved_tracks<T: Clone>(items: Vec<T>, per_col: usize) -> Vec<(Vec<T>, Vec<T>)> {
    if per_col == 0 || items.is_empty() {
        return Vec::new();
    }
    let chunk_size = per_col * 2;
    items
        .chunks(chunk_size)
        .map(|chunk| {
            let split = chunk.len().min(per_col);
            (chunk[..split].to_vec(), chunk[split..].to_vec())
        })
        .collect()
}

pub fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.trim().chars() {
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        if lower.is_alphanumeric() {
            out.push(lower);
            prev_space = false;
        } else if !prev_space && !out.is_empty() {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_string()
}

pub fn canonical_pair_key(title: &str, artist: &str) -> String {
    format!("{}||{}", normalize_text(title), normalize_text(artist))
}

pub fn make_track_key(source: &str, source_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.update(b"::");
    hasher.update(source_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        hex.push_str(&format!("{:02x}", b));
    }
    hex
}

pub fn dedup_rank(t: &Track) -> i32 {
    let mut score = 0;
    if t.local_path.is_some() {
        score += 5000;
    }
    if t.cached {
        score += 2000;
    }
    if t.lossless {
        score += 900;
    } else if t.bitrate_kbps >= 320 {
        score += 500;
    } else if t.bitrate_kbps >= 192 {
        score += 340;
    } else if t.bitrate_kbps > 0 {
        score += 100;
    }
    score
}

pub fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h1), Some(h2)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h1 << 4) | h2);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn clean_display_title(raw: &str) -> String {
    let decoded = percent_decode_utf8(raw);
    let mut s = decoded.trim().to_string();
    for ext in [".mp3", ".flac", ".ogg", ".wav", ".m4a", ".aac"] {
        if s.to_ascii_lowercase().ends_with(ext) {
            let new_len = s.len() - ext.len();
            s.truncate(new_len);
        }
    }
    if let Some((prefix, rest)) = s.split_once('-') {
        if prefix.len() >= 10
            && prefix.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && !prefix.chars().all(|c| c.is_ascii_digit())
            && !rest.trim().is_empty()
        {
            s = rest.trim().to_string();
        }
    }
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.trim().to_string()
}

pub fn format_time(secs: i32) -> String {
    let s = secs.max(0);
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn format_gb(bytes: u64) -> String {
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    format!("{:.2} ГБ", gb).replace('.', ",")
}

pub fn preview_waveform(seed_key: &str, target_len: usize) -> Vec<f32> {
    if target_len == 0 {
        return Vec::new();
    }
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for b in seed_key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    let mut out = Vec::with_capacity(target_len);
    for i in 0..target_len {
        let pos = i as f32 / (target_len.max(2) - 1) as f32;
        let env = 0.42 + 0.58 * (pos * std::f32::consts::PI).sin().powf(0.65);
        h = h.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let n = ((h >> 40) as f32) / ((1u64 << 24) as f32);
        let val = (env * (0.36 + 0.64 * n)).clamp(0.18, 0.96);
        out.push(val);
    }
    out
}

pub fn resample_waveform(peaks: &[f32], target_len: usize) -> Vec<f32> {
    if target_len == 0 {
        return Vec::new();
    }
    if peaks.is_empty() {
        return vec![0.24; target_len];
    }
    let mut raw = Vec::with_capacity(target_len);
    for i in 0..target_len {
        let start = i * peaks.len() / target_len;
        let end = ((i + 1) * peaks.len() / target_len).max(start + 1).min(peaks.len());
        let mut sum = 0.0f32;
        let mut cnt = 0usize;
        for &p in &peaks[start..end] {
            sum += p.max(0.0);
            cnt += 1;
        }
        raw.push(if cnt > 0 { sum / cnt as f32 } else { 0.0 });
    }
    let min_p = raw.iter().copied().fold(f32::INFINITY, f32::min);
    let max_p = raw.iter().copied().fold(0.0f32, f32::max);
    let span = max_p - min_p;
    if span > 0.008 {
        raw.into_iter()
            .map(|v| {
                let norm = ((v - min_p) / span).clamp(0.0, 1.0);
                (0.16 + 0.84 * norm.powf(1.2)).clamp(0.16, 1.0)
            })
            .collect()
    } else {
        raw.into_iter().map(|v| v.clamp(0.24, 0.90)).collect()
    }
}

pub fn contains_cyrillic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

pub fn strip_ru_translation(title: &str) -> String {
    let t = title.trim();
    if !t.ends_with(')') {
        return t.to_string();
    }
    let Some(open_idx) = t.rfind('(') else {
        return t.to_string();
    };
    let base = t[..open_idx].trim();
    let inner = t[open_idx + 1..t.len() - 1].trim();
    if base.is_empty() || inner.is_empty() {
        return t.to_string();
    }
    let inner_low = inner.to_ascii_lowercase();
    if inner_low.starts_with("feat.")
        || inner_low.starts_with("ft.")
        || inner_low.starts_with("feat ")
        || inner_low.starts_with("ft ")
        || inner_low.starts_with("prod.")
        || inner_low.starts_with("prod ")
    {
        return t.to_string();
    }
    let base_has_latin = base.chars().any(|c| c.is_ascii_alphabetic());
    if base_has_latin && !contains_cyrillic(base) && contains_cyrillic(inner) {
        return base.to_string();
    }
    t.to_string()
}

pub fn is_paywall_lyrics(text: &str) -> bool {
    let low = text.to_lowercase();
    low.contains("подписку на плюс")
        || low.contains("подписка на плюс")
        || low.contains("подписка плюс")
        || low.contains("чтобы видеть тексты")
        || low.contains("оформите плюс")
        || low.contains("яндекс плюс")
}

pub fn parse_playlist_json(raw: &str) -> Result<Vec<Track>, String> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("Файл плейлиста пуст".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Некорректный JSON: {e}"))?;
    let tracks_val = if value.is_array() {
        value
    } else if let Some(arr) = value.get("tracks") {
        arr.clone()
    } else {
        return Err("В файле нет списка tracks".to_string());
    };
    let parsed: Vec<Track> = serde_json::from_value(tracks_val)
        .map_err(|e| format!("Не удалось прочитать треки: {e}"))?;
    let mut out = Vec::with_capacity(parsed.len());
    for mut t in parsed {
        if t.title.trim().is_empty() {
            continue;
        }
        if !t.source.trim().is_empty() && !t.source_id.trim().is_empty() {
            t.key = make_track_key(t.source.trim(), t.source_id.trim());
        } else {
            let trimmed_k = t.key.trim();
            if trimmed_k.is_empty() {
                continue;
            }
            if trimmed_k.len() > 96
                || !trimmed_k
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                t.key = make_track_key("import", trimmed_k);
            }
        }
        t.title = strip_ru_translation(&clean_display_title(&t.title));
        t.artist = clean_display_title(&t.artist);
        t.cached = false;
        t.local_path = None;
        if t.waveform_76.is_empty() && !t.waveform_48.is_empty() {
            t.waveform_76 = resample_waveform(&t.waveform_48, 76);
        }
        out.push(t);
    }
    Ok(out)
}

pub fn split_artist_chips(artist: &str, primary_id: &str) -> Vec<(String, String, String)> {
    let trimmed = artist.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut rest = trimmed;
    loop {
        let mut best: Option<(usize, usize, &'static str)> = None;
        for (pat, sep) in [(", ", ", "), ("; ", "; "), (" & ", " & ")] {
            if let Some(pos) = rest.find(pat) {
                if best.map(|(bp, _, _)| pos < bp).unwrap_or(true) {
                    best = Some((pos, pat.len(), sep));
                }
            }
        }
        if let Some((pos, plen, sep)) = best {
            let chunk = rest[..pos].trim();
            if !chunk.is_empty() {
                parts.push((chunk.to_string(), sep.to_string()));
            }
            rest = &rest[pos + plen..];
        } else {
            let chunk = rest.trim();
            if !chunk.is_empty() {
                parts.push((chunk.to_string(), String::new()));
            }
            break;
        }
    }
    if let Some(last) = parts.last_mut() {
        last.1.clear();
    }
    if parts.is_empty() {
        return vec![(trimmed.to_string(), primary_id.trim().to_string(), String::new())];
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, (name, sep))| {
            let id = if i == 0 {
                primary_id.trim().to_string()
            } else {
                String::new()
            };
            (name, id, sep)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(source: &str, title: &str, bitrate: i32, lossless: bool) -> Track {
        Track {
            key: make_track_key(source, title),
            title: title.to_string(),
            artist: "Test".to_string(),
            version: String::new(),
            duration_secs: 200,
            source: source.to_string(),
            source_id: title.to_string(),
            stream_url: String::new(),
            artwork_url: String::new(),
            page_url: String::new(),
            bitrate_kbps: bitrate,
            codec: "mp3".to_string(),
            lossless,
            explicit: false,
            cache_allowed: true,
            local_path: None,
            genre: String::new(),
            region: "RU".to_string(),
            availability: "full".to_string(),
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
    fn dedup_rank_prefers_local_cached_lossless_bitrate() {
        let low = mk("yandex", "Song", 192, false);
        let hi = mk("yandex", "Song", 320, false);
        let flac = mk("yandex", "Song", 0, true);
        let mut cached = flac.clone();
        cached.cached = true;
        let mut local = hi.clone();
        local.local_path = Some("C:/song.mp3".into());
        assert!(dedup_rank(&hi) > dedup_rank(&low));
        assert!(dedup_rank(&flac) > dedup_rank(&hi));
        assert!(dedup_rank(&cached) > dedup_rank(&flac));
        assert!(dedup_rank(&local) > dedup_rank(&cached));
    }

    #[test]
    fn canonical_key_and_formatting() {
        assert_eq!(canonical_pair_key("  Song!! ", "Artist"), canonical_pair_key("song", "artist"));
        assert_eq!(format_time(125), "2:05");
        assert_eq!(format_gb(3 * 1024 * 1024 * 1024), "3,00 ГБ");
        assert_eq!(resample_waveform(&[], 48).len(), 48);
        assert!(is_valid_wave_duration(180));
        assert!(is_valid_wave_duration(240));
        assert!(is_valid_wave_duration(360));
        assert!(!is_valid_wave_duration(361));
        assert!(!is_valid_wave_duration(45));
        assert_eq!(
            clean_display_title("eilirjmebw4nqcd-MORGENSHTERN%2C%20AK47%20x%20J.D.mp3"),
            "MORGENSHTERN, AK47 x J.D"
        );
    }

    #[test]
    fn split_artist_chips_handles_collabs() {
        let single = split_artist_chips("ENZRO", "42");
        assert_eq!(single, vec![("ENZRO".into(), "42".into(), "".into())]);

        let duo = split_artist_chips("OSA, BUSHIDO ZHO", "100");
        assert_eq!(
            duo,
            vec![
                ("OSA".into(), "100".into(), ", ".into()),
                ("BUSHIDO ZHO".into(), "".into(), "".into()),
            ]
        );

        let quad = split_artist_chips("OSA, old honda, ЛСП, SELFISH", "7");
        assert_eq!(quad.len(), 4);
        assert_eq!(quad[0].1, "7");
        assert_eq!(quad[1].0, "old honda");
        assert_eq!(quad[1].1, "");
        assert_eq!(quad[2].0, "ЛСП");
        assert_eq!(quad[3].2, "");
    }

    #[test]
    fn strips_ru_translation_only_on_foreign_titles() {
        assert_eq!(strip_ru_translation("BlastZone (ЗонаПоражения)"), "BlastZone");
        assert_eq!(
            strip_ru_translation("Another24HoursOfConvincingYourselfEverythingIsOkay (Еще24ЧасаСамоубеждения,ВсеОкей)"),
            "Another24HoursOfConvincingYourselfEverythingIsOkay"
        );
        assert_eq!(strip_ru_translation("Песня (Акустика)"), "Песня (Акустика)");
        assert_eq!(strip_ru_translation("Track (Remix)"), "Track (Remix)");
        assert_eq!(strip_ru_translation("Track (Slowed + Reverb)"), "Track (Slowed + Reverb)");
        assert_eq!(strip_ru_translation("Track (feat. Баста)"), "Track (feat. Баста)");
        assert_eq!(strip_ru_translation("8 миля"), "8 миля");
    }

    #[test]
    fn detects_paywall_lyrics_and_roundtrips_playlist_json() {
        assert!(is_paywall_lyrics("Подключите подписку на Плюс, чтобы видеть тексты"));
        assert!(!is_paywall_lyrics("Мы тусим до утра"));

        let t1 = mk("yandex", "BlastZone (ЗонаПоражения)", 320, false);
        let t2 = mk("yandex", "Second Track", 320, false);
        let wrapped = serde_json::json!({
            "app": "FckYandex",
            "version": "2.1.2",
            "count": 2,
            "tracks": [t1, t2],
        });
        let loaded = parse_playlist_json(&wrapped.to_string()).expect("wrapped parse");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title, "BlastZone");
        assert_eq!(loaded[1].title, "Second Track");

        let bare = serde_json::to_string(&vec![mk("yandex", "Bare", 192, false)]).unwrap();
        let loaded_bare = parse_playlist_json(&bare).expect("bare parse");
        assert_eq!(loaded_bare.len(), 1);
        assert_eq!(loaded_bare[0].title, "Bare");
    }

    #[test]
    fn filters_religious_spam_and_limits_phonk_to_gaming() {
        let mut easter = mk("yandex", "Тропарь Пасхи (Христос Воскресе): Слушать утром", 320, false);
        easter.artist = "Певчие Голоса, Праздничный хор Свято-Елисаветинского монастыря".into();
        assert!(is_blocked_wave_theme(&easter));
        assert!(!is_wave_track_allowed(&easter, "ru-top"));
        assert!(!is_wave_track_allowed(&easter, "gaming"));

        let mut bell = mk("yandex", "Воскресенский скит. Праздничный звон", 320, false);
        bell.artist = "Завьялов Николай Иванович".into();
        assert!(is_blocked_wave_theme(&bell));

        let mut phonk = mk("yandex", "DRIFT NIGHT", 320, false);
        phonk.genre = "Фонк".into();
        assert!(is_phonk_track(&phonk));
        assert!(!is_wave_track_allowed(&phonk, "ru-top"));
        assert!(!is_wave_track_allowed(&phonk, "for-me"));
        assert!(is_wave_track_allowed(&phonk, "gaming"));

        let mut explicit_rap = mk("yandex", "8 миля", 320, false);
        explicit_rap.artist = "madk1d, VILLIAN".into();
        explicit_rap.genre = "Рэп".into();
        explicit_rap.explicit = true;
        assert!(is_wave_track_allowed(&explicit_rap, "ru-top"));
        assert!(is_wave_track_allowed(&explicit_rap, "for-me"));
    }

    #[test]
    fn chunk_saved_tracks_splits_eight_left_eight_right() {
        let items: Vec<i32> = (1..=20).collect();
        let chunks = chunk_saved_tracks(items, 8);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, (1..=8).collect::<Vec<_>>());
        assert_eq!(chunks[0].1, (9..=16).collect::<Vec<_>>());
        assert_eq!(chunks[1].0, (17..=20).collect::<Vec<_>>());
        assert!(chunks[1].1.is_empty());
    }

    #[test]
    fn artist_names_norm_handles_unicode_case_expansion_and_feats() {
        let parts = artist_names_norm("İbrahim Tatlıses feat. MACAN x Полка");
        assert!(parts.iter().any(|p| p == "macan"));
        assert!(parts.iter().any(|p| p == "полка"));
        assert!(!parts.is_empty());
    }

    #[test]
    fn line_progress_is_exact_linear_countdown_and_clamped() {
        let entry = LyricEntry {
            start_ms: 1000,
            end_ms: 5000,
            text: "Проверка линейного прогресса".into(),
            words: Vec::new(),
        };
        assert_eq!(entry.line_progress_at(500), 0.0);
        assert_eq!(entry.line_progress_at(1000), 0.0);
        assert!((entry.line_progress_at(2000) - 0.25).abs() < 1e-4);
        assert!((entry.line_progress_at(3000) - 0.50).abs() < 1e-4);
        assert!((entry.line_progress_at(4000) - 0.75).abs() < 1e-4);
        assert_eq!(entry.line_progress_at(5000), 1.0);
        assert_eq!(entry.line_progress_at(9000), 1.0);
    }

    #[test]
    fn fill_at_with_vocal_is_steady_monotonic_and_trims_tail_silence() {
        let entry = LyricEntry {
            start_ms: 0,
            end_ms: 2000,
            text: "Проверка ровного темпа".into(),
            words: Vec::new(),
        };
        let mut env = vec![0.75f32; 41];
        for i in 22..=40 {
            env[i] = 0.02;
        }
        let mut prev = 0.0f32;
        for t in (0..=2000).step_by(50) {
            let f = entry.fill_at_with_vocal(t, Some(&env), 50);
            assert!(f + 1e-4 >= prev, "non-monotonic at t={t}: prev={prev} f={f}");
            prev = f;
        }
        assert!(entry.fill_at_with_vocal(1800, Some(&env), 50) >= 0.99);

        let loud_env = vec![0.80f32; 41];
        let at_25 = entry.fill_at_with_vocal(485, Some(&loud_env), 50);
        let at_50 = entry.fill_at_with_vocal(970, Some(&loud_env), 50);
        assert!(at_25 > 0.18 && at_25 < 0.34, "at_25={at_25}");
        assert!(at_50 > 0.42 && at_50 < 0.60, "at_50={at_50}");
    }

    #[test]
    fn short_line_finishes_smoothly_and_full_line_stays_on_tempo() {
        let short_line = LyricEntry {
            start_ms: 0,
            end_ms: 7600,
            text: "I am alive".into(),
            words: Vec::new(),
        };
        let env_loud = vec![0.85f32; 153];
        assert!(short_line.fill_at_with_vocal(1000, Some(&env_loud), 50) < 0.55);
        assert!(short_line.fill_at_with_vocal(2500, Some(&env_loud), 50) >= 0.99);

        let full_line = LyricEntry {
            start_ms: 0,
            end_ms: 3150,
            text: "Спит в падике вся синяя, зову её к себе".into(),
            words: Vec::new(),
        };
        let env_full = vec![0.85f32; 64];
        let at_half = full_line.fill_at_with_vocal(1530, Some(&env_full), 50);
        assert!(at_half > 0.44 && at_half < 0.58, "at_half={at_half}");
    }
}
