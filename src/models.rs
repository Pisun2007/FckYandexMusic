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
    #[serde(default)]
    pub has_explicit_end: bool,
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
        if self.has_explicit_end || raw_span <= 8_500 {
            let trimmed = raw_span.saturating_sub(60).max((raw_span * 97) / 100).max(1);
            return self.start_ms.saturating_add(trimmed).min(self.end_ms);
        }
        let (char_count, _, syllables) = Self::text_weight_stats(&self.text);
        let cap = ((syllables.max(2.0) * 520.0 + char_count.max(1) as f32 * 45.0).round() as u64)
            .clamp(3_200, 9_500)
            .min(raw_span);
        self.start_ms.saturating_add(cap)
    }

    pub fn synthesized_words_with_window(&self, window: (u64, u64)) -> Vec<WordTiming> {
        if !self.words.is_empty() {
            return self.words.clone();
        }
        if let Some(words) = crate::ffi::synthesized_words_with_window(&self.text, self.start_ms, window) {
            return words;
        }
        let text = self.text.as_str();
        if text.trim().is_empty() {
            return Vec::new();
        }
        let mut raw_segs: Vec<String> = Vec::new();
        let mut chars = text.chars().peekable();
        while chars.peek().is_some() {
            let mut seg = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                seg.push(c);
                chars.next();
            }
            while let Some(&c) = chars.peek() {
                if !c.is_whitespace() {
                    break;
                }
                seg.push(c);
                chars.next();
            }
            if !seg.is_empty() {
                raw_segs.push(seg);
            }
        }
        let mut merged_segs: Vec<String> = Vec::with_capacity(raw_segs.len());
        let mut pending_prefix = String::new();
        for seg in raw_segs {
            if !seg.chars().any(|c| c.is_alphanumeric()) {
                if let Some(prev) = merged_segs.last_mut() {
                    prev.push_str(&seg);
                } else {
                    pending_prefix.push_str(&seg);
                }
            } else if !pending_prefix.is_empty() {
                let mut combined = std::mem::take(&mut pending_prefix);
                combined.push_str(&seg);
                merged_segs.push(combined);
            } else {
                merged_segs.push(seg);
            }
        }
        if !pending_prefix.is_empty() {
            merged_segs.push(pending_prefix);
        }
        let mut tokens: Vec<(String, f32)> = Vec::with_capacity(merged_segs.len());
        let push_tok = |tokens: &mut Vec<(String, f32)>, seg: String| {
            let syll = count_syllables(&seg).max(0.5);
            let pause = (punctuation_pause_weight(&seg) * 0.45).min(syll * 0.35);
            let clen = seg.trim().chars().count() as f32 * 0.08;
            tokens.push((seg, (syll + pause + clen).max(0.35)));
        };
        for seg in merged_segs {
            let trimmed = seg.trim();
            let mut sep_count = 0usize;
            let mut prev_alnum = false;
            let mut pending_sep = false;
            for c in trimmed.chars() {
                if c.is_alphanumeric() {
                    if pending_sep {
                        sep_count += 1;
                        pending_sep = false;
                    }
                    prev_alnum = true;
                } else if matches!(c, '-' | '—' | '–' | '/' | ',') && prev_alnum {
                    pending_sep = true;
                } else {
                    prev_alnum = false;
                    pending_sep = false;
                }
            }
            let should_split = trimmed.chars().count() >= 10
                && (sep_count >= 2 || (sep_count == 1 && count_syllables(trimmed) >= 4.0));
            if !should_split {
                push_tok(&mut tokens, seg);
            } else {
                let mut parts: Vec<String> = Vec::new();
                let mut cur = String::with_capacity(seg.len());
                let mut saw_alnum = false;
                for c in seg.chars() {
                    cur.push(c);
                    if c.is_alphanumeric() {
                        saw_alnum = true;
                    } else if matches!(c, '-' | '—' | '–' | '/' | ',') && saw_alnum {
                        parts.push(std::mem::take(&mut cur));
                        saw_alnum = false;
                    }
                }
                if !cur.is_empty() {
                    if cur.chars().any(|c| c.is_alphanumeric()) || parts.is_empty() {
                        parts.push(cur);
                    } else if let Some(last) = parts.last_mut() {
                        last.push_str(&cur);
                    }
                }
                for p in parts {
                    push_tok(&mut tokens, p);
                }
            }
        }
        if tokens.is_empty() {
            return Vec::new();
        }
        let total_w: f32 = tokens.iter().map(|(_, w)| *w).sum::<f32>().max(0.35);
        let total_chars = text.chars().count().max(1) as f32;
        let start_ms = window.0.max(self.start_ms);
        let min_end = start_ms.saturating_add(tokens.len() as u64 * 40);
        let end_ms = window.1.max(min_end);
        let span_f = end_ms.saturating_sub(start_ms).max(1) as f32;
        let mut acc_w = 0.0f32;
        let mut acc_chars = 0usize;
        let mut out = Vec::with_capacity(tokens.len());
        let last_idx = tokens.len() - 1;
        for (i, (seg, w)) in tokens.into_iter().enumerate() {
            let w_start = start_ms.saturating_add((span_f * (acc_w / total_w)).round() as u64);
            acc_w += w;
            let syll = count_syllables(&seg).max(0.5);
            let pause_share = (punctuation_pause_weight(&seg) * 0.45).min(syll * 0.35);
            let speak_w = (w - pause_share).max(0.25);
            let speak_end = if i == last_idx {
                end_ms
            } else {
                start_ms.saturating_add((span_f * ((acc_w - w + speak_w) / total_w)).round() as u64)
            };
            let w_end = speak_end.max(w_start.saturating_add(40)).min(end_ms);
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

    pub fn fill_at_with_window(&self, now_ms: u64, window: (u64, u64)) -> f32 {
        let start_ms = window.0;
        if now_ms <= start_ms {
            return 0.0;
        }
        let eff_end = window.1.max(start_ms.saturating_add(1));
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
                    let t = lin * 0.65 + ease * 0.35;
                    return (prev_frac + (w.char_end - prev_frac) * t).clamp(0.0, 1.0);
                }
                prev_frac = w.char_end;
            }
            return 1.0;
        }

        let elapsed = now_ms.saturating_sub(start_ms) as f32;
        let (char_count, sum_w, _) = Self::text_weight_stats(&self.text);
        let active_span = eff_end.saturating_sub(start_ms).max(1) as f32;
        let target_w = (elapsed / active_span).clamp(0.0, 1.0);
        Self::weight_to_char_frac(&self.text, char_count, sum_w, target_w)
    }
}

pub fn count_syllables(text: &str) -> f32 {
    if let Some(v) = crate::ffi::count_syllables(text) {
        return v;
    }
    let is_vowel = |lc: char| {
        matches!(
            lc,
            'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я'
                | 'a' | 'e' | 'i' | 'o' | 'u' | 'y'
        )
    };
    let mut normal_total = 0.0f32;
    let mut paren_total = 0.0f32;
    let mut paren_depth = 0u32;
    for raw_word in text.split_whitespace() {
        let mut word_vowels = 0usize;
        let mut prev_vowel = false;
        let mut has_alpha = false;
        let mut has_cyr = false;
        let mut digit_count = 0usize;
        let mut last_alpha = '\0';
        let mut prev_alpha = '\0';
        let mut prev2_alpha = '\0';
        let mut word_in_paren = false;
        let mut started = false;
        for c in raw_word.chars() {
            if c == '(' {
                paren_depth += 1;
            }
            if !started {
                started = true;
                word_in_paren = paren_depth > 0;
            }
            let lc = c.to_lowercase().next().unwrap_or(c);
            if lc.is_alphabetic() {
                has_alpha = true;
                if ('а'..='я').contains(&lc) || lc == 'ё' {
                    has_cyr = true;
                }
                prev2_alpha = prev_alpha;
                prev_alpha = last_alpha;
                last_alpha = lc;
            } else if c.is_ascii_digit() {
                digit_count += 1;
            }
            if is_vowel(lc) {
                if has_cyr || !prev_vowel {
                    word_vowels += 1;
                }
                prev_vowel = true;
            } else {
                prev_vowel = false;
            }
            if c == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            }
        }
        let wv = if has_alpha {
            let mut v = word_vowels.max(1);
            if !has_cyr && v > 1 && last_alpha == 'e' {
                let is_le_cons = prev_alpha == 'l' && prev2_alpha != '\0' && !is_vowel(prev2_alpha);
                let prev_is_v = prev_alpha != '\0' && is_vowel(prev_alpha);
                if !is_le_cons && !prev_is_v {
                    v -= 1;
                }
            }
            v as f32
        } else if digit_count > 0 {
            digit_count.min(4) as f32
        } else {
            0.0
        };
        if wv > 0.0 {
            if word_in_paren {
                paren_total += wv;
            } else {
                normal_total += wv;
            }
        }
    }
    if normal_total > 0.0 {
        normal_total + paren_total * 0.6
    } else {
        paren_total
    }
}

pub fn punctuation_pause_weight(s: &str) -> f32 {
    if let Some(v) = crate::ffi::punctuation_pause_weight(s) {
        return v;
    }
    let mut w = 0.0f32;
    for c in s.chars() {
        w += match c {
            ',' | ';' | ':' => 0.45,
            '.' | '!' | '?' => 0.75,
            '…' => 0.85,
            '—' | '–' => 0.50,
            _ => 0.0,
        };
    }
    w
}

pub fn compute_local_ms_per_syllable(lines: &[LyricEntry]) -> Vec<Option<f32>> {
    let n = lines.len();
    let per_line: Vec<Option<f32>> = lines
        .iter()
        .map(|l| {
            if !l.words.is_empty() {
                return None;
            }
            let syll = count_syllables(&l.text);
            let span = l.end_ms.saturating_sub(l.start_ms);
            if (2.0..=22.0).contains(&syll) && (600..=7000).contains(&span) {
                Some(((span as f32) / syll).clamp(85.0, 340.0))
            } else {
                None
            }
        })
        .collect();
    let mut global_rates: Vec<f32> = per_line.iter().copied().flatten().collect();
    let global_med = if global_rates.len() >= 3 {
        global_rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Some(global_rates[global_rates.len() / 2])
    } else {
        None
    };
    let mut out = Vec::with_capacity(n);
    let mut local_buf = Vec::with_capacity(13);
    for i in 0..n {
        local_buf.clear();
        let lo = i.saturating_sub(6);
        let hi = (i + 7).min(n);
        for &rate in &per_line[lo..hi] {
            if let Some(r) = rate {
                local_buf.push(r);
            }
        }
        if local_buf.len() >= 3 {
            local_buf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            out.push(Some(local_buf[local_buf.len() / 2]));
        } else {
            out.push(global_med);
        }
    }
    out
}

pub fn estimate_line_vocal_window(
    lines: &[LyricEntry],
    entry_idx: usize,
    local_mps: Option<f32>,
    envelope: &[(u64, f32)],
) -> (u64, u64) {
    let Some(entry) = lines.get(entry_idx) else {
        return (0, 0);
    };
    if !entry.words.is_empty() {
        return (entry.start_ms, entry.effective_end_ms());
    }
    let raw_end = if entry.has_explicit_end {
        entry.end_ms.max(entry.start_ms.saturating_add(180))
    } else if entry_idx + 1 < lines.len() {
        entry
            .end_ms
            .min(lines[entry_idx + 1].start_ms.saturating_sub(40))
            .max(entry.start_ms.saturating_add(180))
    } else {
        entry.end_ms.max(entry.start_ms.saturating_add(180))
    };
    let raw_span = raw_end.saturating_sub(entry.start_ms).max(180);

    let mut onset = entry.start_ms;
    let onset_cap = entry.start_ms.saturating_add(raw_span.min(340));
    if !envelope.is_empty() {
        let mut saw_low = false;
        for &(t, e) in envelope {
            if t < entry.start_ms {
                continue;
            }
            if t > onset_cap {
                break;
            }
            if e < 0.18 {
                saw_low = true;
            } else if saw_low && e >= 0.24 {
                onset = t;
                break;
            } else if e >= 0.24 {
                break;
            }
        }
    }

    let syll = count_syllables(&entry.text).max(1.0);
    let pause_eff = (punctuation_pause_weight(&entry.text) * 0.45).min(syll * 0.30);
    let mps = local_mps.unwrap_or(205.0).clamp(95.0, 310.0);
    let est_dur = ((syll + pause_eff) * mps).round() as u64;
    let short_cap = if syll <= 1.5 {
        ((est_dur as f32 * 1.40).round() as u64).max(950)
    } else {
        raw_span
    };

    if entry.has_explicit_end {
        let by_est = ((est_dur as f32 * 1.30).round() as u64).max(1_800);
        let by_syll = (syll * 390.0 + 600.0).round() as u64;
        let explicit_limit = by_est.min(by_syll);
        if raw_span <= explicit_limit.min(short_cap) {
            return (onset, raw_end.max(onset.saturating_add(180)));
        }
    }

    let capped_span = raw_span.min(short_cap).max(280);
    let base_dur = est_dur.clamp(280, capped_span);
    let mut end_ms = onset.saturating_add(base_dur).min(raw_end);

    if !envelope.is_empty() && raw_span > base_dur.saturating_add(300) {
        let search_from = entry.start_ms.saturating_add(base_dur.saturating_sub(240));
        let ext_cap = entry
            .start_ms
            .saturating_add(((est_dur as f32) * 1.45).round() as u64)
            .min(raw_end);
        let mut low_run = 0u32;
        let mut found_end = None;
        let mut sustained_high = false;
        for &(t, e) in envelope {
            if t < search_from {
                continue;
            }
            if t > ext_cap {
                break;
            }
            if e < 0.14 {
                low_run += 1;
                if low_run >= 2 {
                    found_end = Some(t.saturating_sub(40));
                    break;
                }
            } else {
                low_run = 0;
                if t >= end_ms && e >= 0.30 {
                    sustained_high = true;
                }
            }
        }
        if let Some(fe) = found_end {
            let best_end = fe.clamp(onset.saturating_add(250), raw_end);
            let scan_limit = raw_end.min(entry.start_ms.saturating_add(9_000));
            if scan_limit > best_end.saturating_add(560) {
                let mut b2_start = 0u64;
                let mut b2_end = 0u64;
                let mut high_run = 0u32;
                let mut tail_low = 0u32;
                let mut in_b2 = false;
                for &(tj, ej) in envelope {
                    if tj < best_end.saturating_add(360) {
                        continue;
                    }
                    if tj > scan_limit {
                        break;
                    }
                    if !in_b2 {
                        if ej >= 0.24 {
                            high_run += 1;
                            if high_run >= 3 {
                                in_b2 = true;
                                b2_start = tj.saturating_sub(80);
                                b2_end = tj;
                                tail_low = 0;
                            }
                        } else {
                            high_run = 0;
                        }
                    } else if ej < 0.14 {
                        tail_low += 1;
                        if tail_low >= 3 {
                            b2_end = tj.saturating_sub(80);
                            break;
                        }
                    } else {
                        tail_low = 0;
                        b2_end = tj;
                    }
                }
                if in_b2 && b2_end >= b2_start.saturating_add(120) {
                    end_ms = b2_end
                        .saturating_add(80)
                        .clamp(best_end, raw_end.min(entry.start_ms.saturating_add(9_500)));
                } else {
                    end_ms = best_end;
                }
            } else {
                end_ms = best_end;
            }
        } else if sustained_high {
            end_ms = ext_cap.max(end_ms);
        }
    }

    (onset, end_ms.max(onset.saturating_add(220)).min(raw_end.max(onset.saturating_add(220))))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LyricsPayload {
    pub has_synced: bool,
    pub lines: Vec<LyricEntry>,
    pub plain_lines: Vec<String>,
    #[serde(default)]
    pub word_sync_checked: bool,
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
        "islamic",
        "islamicgenre",
    ] {
        if g.contains(kw) {
            return true;
        }
    }
    let hay = format!("{} {} {}", t.title, t.artist, t.album).to_lowercase();
    for kw in [
        "surah",
        "surat",
        "quran",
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
        "маша и медведь",
        "смешарики",
        "фиксики",
        "барбарики",
        "синий трактор",
        "государственный гимн",
        "гимн россии",
    ] {
        if hay.contains(kw) {
            return true;
        }
    }
    false
}

pub fn is_wave_track_allowed(t: &Track, category_id: &str) -> bool {
    if category_id == "forgotten" {
        return !t.disliked;
    }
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

pub fn is_wave_holiday_or_nonmusic_genre(t: &Track) -> bool {
    let g = t.genre.to_lowercase();
    for kw in [
        "rusestrada",
        "estrada",
        "shanson",
        "chanson",
        "rusfolk",
        "folkrock",
        "country",
        "bard",
        "author",
        "romance",
        "holiday",
        "christmas",
        "newyear",
        "children",
        "kids",
        "шансон",
        "эстрад",
        "романс",
        "авторск",
        "народн",
        "новогод",
        "рождеств",
    ] {
        if g.contains(kw) {
            return true;
        }
    }
    if g == "folk" {
        return true;
    }
    let hay = format!("{} {} {}", t.title, t.artist, t.album).to_lowercase();
    for kw in [
        "last christmas",
        "jingle bell",
        "jingle",
        "let it snow",
        "winter wonderland",
        "white christmas",
        "rockin' around",
        "sleigh ride",
        "frosty the snowman",
        "it's beginning to look",
        "happy holidays",
        "holy night",
        "silent night",
        "deck the halls",
        "blue christmas",
        "happy new year",
        "merry christmas",
        "christmas",
        "xmas",
        "santa claus",
        "santa tell me",
        "oh santa",
        "santa doesn't know",
        "santa doesn’t know",
        "santa's got",
        "natal 202",
        "feliz navidad",
        "santa claoz",
        "с днём рождения",
        "с днем рождения",
        "новогодн",
        "с новым годом",
        "новый год",
        "дед мороз",
        "снегурочк",
        "рождествен",
        "снежинк",
        "мандарин",
        "бой курант",
        "кабы не было зимы",
        "ёлочк",
        "елочк",
        "январская вьюга",
        "три белых коня",
        "в лесу родилась",
        "маленькой ёлочке",
        "шансон",
        "блатняк",
    ] {
        if hay.contains(kw) {
            return true;
        }
    }
    false
}

pub fn is_wave_bad_version(t: &Track) -> bool {
    let hay = format!("{} {}", t.title, t.version).to_lowercase();
    for kw in [
        "extended version",
        "extended mix",
        "karaoke",
        "караоке",
        "instrumental",
        "инструментал",
        "минус",
        "минусовка",
        "bass boosted",
        "8d audio",
        "(8d)",
        "[8d]",
        "кавер",
        "(cover)",
        "[cover]",
        "cover version",
        "re-recording",
        "re-recorded",
        "tribute",
        "in the style of",
        "originally performed by",
        "as performed by",
        "αs performed by",
        "Αs performed by",
        "(slowed",
        "[slowed",
        "- slowed",
        "slowed +",
        "slowed &",
        "slowed and",
        "slowed reverb",
        "slowed)",
        "super slowed",
        "ultra slowed",
        "slowed down",
        "(speed up",
        "[speed up",
        "- speed up",
        "speed up)",
        " speed up",
        "(sped up",
        "[sped up",
        "- sped up",
        "sped up)",
        "sped-up",
        "speed-up",
        " cover)",
        " cover]",
        "nightcore",
        "hardtekk",
        "hardstyle",
        "шансон версия",
        "(пародия",
        "[пародия",
        "пародия на",
        "ai edition",
        "ai cover",
        "ai version",
    ] {
        if hay.contains(kw) {
            return true;
        }
    }
    false
}

pub fn has_unsupported_script(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x0530..=0x058F
                | 0x0590..=0x06FF
                | 0x0750..=0x077F
                | 0x08A0..=0x08FF
                | 0x0900..=0x0D7F
                | 0x0E00..=0x0EFF
                | 0x0F00..=0x0FFF
                | 0x1000..=0x10FF
                | 0x1780..=0x17FF
                | 0x3040..=0x30FF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
        )
    })
}

pub fn is_wave_niche_or_regional_genre(
    t: &Track,
    allowed_niche_genres: &std::collections::HashSet<String>,
) -> bool {
    let gn = normalize_text(&t.genre);
    if gn.is_empty() || allowed_niche_genres.contains(&gn) {
        return false;
    }
    let low = t.genre.to_lowercase();
    const NICHE_TAGS: &[&str] = &[
        "caucasus",
        "caucasian",
        "dagestan",
        "chechen",
        "lezg",
        "shanson",
        "chanson",
        "uzbek",
        "kazakh",
        "tatar",
        "armen",
        "azer",
        "georg",
        "persian",
        "animated",
        "estrada",
        "bard",
        "romance",
        "country",
        "blues",
        "lounge",
        "easy listening",
        "easylistening",
        "jazz",
        "swing",
        "crooner",
        "bossa",
        "classical",
        "classic",
        "opera",
        "schlager",
        "reggae",
        "afro",
        "kpop",
        "k-pop",
        "jpop",
        "j-pop",
        "anime",
        "latino",
        "latin",
        "samba",
        "flamenco",
        "turkish",
        "arab",
        "indian",
        "bollywood",
        "oldies",
        "disco",
        "retro",
        "soviet",
        "ussr",
        "60s",
        "70s",
        "80s",
        "шансон",
        "эстрад",
        "кавказ",
        "дагест",
        "лезгин",
        "советск",
        "ретро",
        "диско",
        "бард",
        "романс",
        "лаунж",
        "джаз",
        "блюз",
        "кантри",
        "классик",
        "опер",
        "регги",
        "кей-поп",
        "аниме",
        "латино",
    ];
    NICHE_TAGS.iter().any(|kw| low.contains(kw)) || low == "folk"
}

pub fn is_wave_track_allowed_for_taste(
    t: &Track,
    category_id: &str,
    current_year: i32,
) -> bool {
    if let Some(v) = crate::ffi::is_wave_track_allowed_for_taste(t, category_id, current_year) {
        return v;
    }
    if !is_wave_track_allowed(t, category_id) {
        return false;
    }
    if !t.liked
        && category_id != "forgotten"
        && (is_wave_holiday_or_nonmusic_genre(t)
            || is_wave_bad_version(t)
            || has_unsupported_script(&t.title)
            || has_unsupported_script(&t.artist))
    {
        return false;
    }
    match category_id {
        "world-top" => {
            if t.region == "RU" || contains_cyrillic(&t.title) || contains_cyrillic(&t.artist) {
                return false;
            }
        }
        "weekly-new" => {
            if t.release_year < current_year {
                return false;
            }
        }
        _ => {}
    }
    true
}

pub fn is_artist_blocked_for_wave(artist: &str, blocked: &std::collections::HashSet<String>) -> bool {
    if blocked.is_empty() {
        return false;
    }
    let norms = artist_names_norm(artist);
    !norms.is_empty() && norms.iter().all(|a| blocked.contains(a))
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
    if let Some(v) = crate::ffi::dedup_rank(t) {
        return v;
    }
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
    if let Some(v) = crate::ffi::preview_waveform(seed_key, target_len) {
        return v;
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
    if let Some(v) = crate::ffi::resample_waveform(peaks, target_len) {
        return v;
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
    if let Some(v) = crate::ffi::is_paywall_lyrics(text) {
        return v;
    }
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

pub fn is_safe_api_segment(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 128
        && !t.contains("..")
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            let cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || cgnat)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let unique_local = (seg0 & 0xFE00) == 0xFC00;
            let link_local = (seg0 & 0xFFC0) == 0xFE80;
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || unique_local
                || link_local)
        }
    }
}

pub fn is_public_https_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
    {
        return false;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return is_public_ip(ip);
    }
    true
}

fn normalize_imported_tracks(parsed: Vec<Track>) -> Vec<Track> {
    let mut out = Vec::with_capacity(parsed.len());
    for mut t in parsed {
        if t.title.trim().is_empty() {
            continue;
        }
        let sid_owned = t.source_id.trim().to_string();
        if !sid_owned.is_empty() && !is_safe_api_segment(&sid_owned) {
            continue;
        }
        if !t.source.trim().is_empty() && !sid_owned.is_empty() {
            t.key = make_track_key(t.source.trim(), &sid_owned);
            t.source_id = sid_owned;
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
        if !t.artist_id.trim().is_empty() && !is_safe_api_segment(t.artist_id.trim()) {
            t.artist_id.clear();
        } else {
            t.artist_id = t.artist_id.trim().to_string();
        }
        if !t.album_id.trim().is_empty() && !is_safe_api_segment(t.album_id.trim()) {
            t.album_id.clear();
        } else {
            t.album_id = t.album_id.trim().to_string();
        }
        t.title = strip_ru_translation(&clean_display_title(&t.title));
        t.artist = clean_display_title(&t.artist);
        t.source = "yandex".to_string();
        t.stream_url.clear();
        let art_trimmed = t.artwork_url.trim();
        if is_public_https_url(art_trimmed) {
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
