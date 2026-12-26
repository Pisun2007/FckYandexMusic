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
    pub loudness_gain: f32,
    pub liked: bool,
    pub disliked: bool,
    pub cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WordTiming {
    #[serde(default)]
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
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

    pub fn word_progress(w: &WordTiming, now_ms: u64) -> f32 {
        if now_ms <= w.start_ms {
            return 0.0;
        }
        if now_ms >= w.end_ms {
            return 1.0;
        }
        let span = w.end_ms.saturating_sub(w.start_ms).max(1) as f32;
        ((now_ms.saturating_sub(w.start_ms) as f32) / span).clamp(0.0, 1.0)
    }

    pub fn effective_end_ms(&self) -> u64 {
        if !self.words.is_empty() {
            return self
                .words
                .last()
                .map(|w| w.end_ms)
                .unwrap_or(self.end_ms)
                .max(self.start_ms.saturating_add(100));
        }
        let raw_span = self.end_ms.saturating_sub(self.start_ms).max(1);
        if raw_span <= 8_500 {
            let trimmed = raw_span.saturating_sub(80).max((raw_span * 97) / 100).max(1);
            return self.start_ms.saturating_add(trimmed).min(self.end_ms);
        }
        let (char_count, _, syllables) = Self::text_weight_stats(&self.text);
        let cap = ((syllables.max(2.0) * 650.0 + char_count.max(1) as f32 * 90.0).round() as u64)
            .clamp(5_500, 9_500)
            .min(raw_span);
        self.start_ms.saturating_add(cap)
    }

    pub fn synthesized_words_with_end(&self, override_end_ms: Option<u64>) -> Vec<WordTiming> {
        if !self.words.is_empty() {
            return self.words.clone();
        }
        let text = self.text.as_str();
        if text.trim().is_empty() {
            return Vec::new();
        }
        let mut tokens: Vec<(String, f32)> = Vec::new();
        let mut chars = text.chars().peekable();
        while chars.peek().is_some() {
            let mut seg = String::new();
            let mut weight = 0.0f32;
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                let (w, _) = Self::char_weight(c);
                weight += w;
                seg.push(c);
                chars.next();
            }
            while let Some(&c) = chars.peek() {
                if !c.is_whitespace() {
                    break;
                }
                let (w, _) = Self::char_weight(c);
                weight += w;
                seg.push(c);
                chars.next();
            }
            if !seg.is_empty() {
                tokens.push((seg, weight.max(0.25)));
            }
        }
        if tokens.is_empty() {
            return Vec::new();
        }
        let total_w: f32 = tokens.iter().map(|(_, w)| *w).sum::<f32>().max(0.25);
        let total_chars = text.chars().count().max(1) as f32;
        let start_ms = self.start_ms;
        let base_end = self.effective_end_ms();
        let end_ms = override_end_ms
            .map(|oe| oe.min(base_end))
            .unwrap_or(base_end)
            .max(start_ms.saturating_add(tokens.len() as u64 * 40));
        let raw_span = end_ms.saturating_sub(start_ms);
        let lead_in = (raw_span / 14).min(180);
        let sweep_start = start_ms
            .saturating_add(lead_in)
            .min(end_ms.saturating_sub(tokens.len() as u64 * 40).max(start_ms));
        let span_f = end_ms.saturating_sub(sweep_start).max(1) as f32;
        let mut acc_w = 0.0f32;
        let mut acc_chars = 0usize;
        let mut out = Vec::with_capacity(tokens.len());
        let last_idx = tokens.len() - 1;
        for (i, (seg, w)) in tokens.into_iter().enumerate() {
            let w_start = sweep_start.saturating_add((span_f * (acc_w / total_w)).round() as u64);
            acc_w += w;
            let raw_end = if i == last_idx {
                end_ms
            } else {
                sweep_start.saturating_add((span_f * (acc_w / total_w)).round() as u64)
            };
            let w_end = raw_end.max(w_start.saturating_add(40));
            acc_chars += seg.chars().count();
            out.push(WordTiming {
                text: seg,
                start_ms: w_start,
                end_ms: w_end,
                char_end: (acc_chars as f32 / total_chars).clamp(0.0, 1.0),
            });
        }
        out
    }

    pub fn fill_at_with_end(&self, now_ms: u64, override_end_ms: Option<u64>) -> f32 {
        if now_ms <= self.start_ms {
            return 0.0;
        }
        let base_end = self.effective_end_ms();
        let eff_end = override_end_ms
            .map(|oe| oe.min(base_end))
            .unwrap_or(base_end)
            .max(self.start_ms.saturating_add(1));
        if now_ms >= eff_end {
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
        let (char_count, sum_w, _) = Self::text_weight_stats(&self.text);
        let active_span = eff_end.saturating_sub(self.start_ms).max(1) as f32;
        let target_w = (elapsed / active_span).clamp(0.0, 1.0);
        Self::weight_to_char_frac(&self.text, char_count, sum_w, target_w)
    }
}

pub fn adaptive_line_end_ms(lines: &[LyricEntry], entry_idx: usize) -> Option<u64> {
    let entry = lines.get(entry_idx)?;
    if !entry.words.is_empty() {
        return None;
    }
    let mut rates: Vec<f32> = Vec::new();
    for l in lines {
        if !l.words.is_empty() {
            continue;
        }
        let chars = l.text.trim().chars().count();
        let span = l.end_ms.saturating_sub(l.start_ms);
        if chars >= 10 && (800..=6500).contains(&span) {
            rates.push((span as f32) / (chars as f32));
        }
    }
    if rates.len() < 5 {
        return None;
    }
    rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = rates[rates.len() / 2];
    let chars = entry.text.trim().chars().count().max(1) as f32;
    let est_ms = (chars * median * 1.18).round() as u64;
    let raw_span = entry.end_ms.saturating_sub(entry.start_ms);
    if raw_span > est_ms.saturating_add(450) && est_ms >= 900 {
        Some(entry.start_ms.saturating_add(est_ms.max(950)))
    } else {
        None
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
    if category_id != "gaming" && !category_id.starts_with("track:") && is_phonk_track(t) {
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

pub fn format_tracks_count(n: usize) -> String {
    let m100 = n % 100;
    let m10 = n % 10;
    let word = if (11..=14).contains(&m100) {
        "треков"
    } else if m10 == 1 {
        "трек"
    } else if (2..=4).contains(&m10) {
        "трека"
    } else {
        "треков"
    };
    format!("{} {}", n, word)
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

pub struct ImportedPlaylistBackup {
    pub tracks: Vec<Track>,
    pub disliked_tracks: Vec<Track>,
    pub blocked_artists: Vec<String>,
}

fn normalize_imported_tracks(parsed: Vec<Track>) -> Vec<Track> {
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
        t.source = "yandex".to_string();
        t.stream_url.clear();
        let art_trimmed = t.artwork_url.trim();
        if art_trimmed.starts_with("https://") {
            t.artwork_url = art_trimmed.to_string();
        } else {
            t.artwork_url.clear();
        }
        t.cache_allowed = true;
        t.cached = false;
        t.local_path = None;
        out.push(t);
    }
    out
}

pub fn parse_playlist_backup_json(raw: &str) -> Result<ImportedPlaylistBackup, String> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("Файл плейлиста пуст".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Некорректный JSON: {e}"))?;
    let tracks_val = if value.is_array() {
        value.clone()
    } else if let Some(arr) = value.get("tracks") {
        arr.clone()
    } else if value.get("disliked_tracks").is_some() || value.get("blocked_artists").is_some() {
        serde_json::Value::Array(Vec::new())
    } else {
        return Err("В файле нет списка tracks".to_string());
    };
    let parsed_tracks: Vec<Track> = serde_json::from_value(tracks_val)
        .map_err(|e| format!("Не удалось прочитать треки: {e}"))?;
    let parsed_disliked: Vec<Track> = match value.get("disliked_tracks") {
        Some(v) if v.is_array() => serde_json::from_value(v.clone()).unwrap_or_default(),
        _ => Vec::new(),
    };
    let blocked_artists: Vec<String> = match value.get("blocked_artists") {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    Ok(ImportedPlaylistBackup {
        tracks: normalize_imported_tracks(parsed_tracks),
        disliked_tracks: normalize_imported_tracks(parsed_disliked),
        blocked_artists,
    })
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
