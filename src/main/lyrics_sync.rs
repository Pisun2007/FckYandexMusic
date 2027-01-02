use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::local::read_local_lyrics;
use crate::lyrics::fetch_lyrics;
use crate::models::{
    canonical_pair_key, compute_local_ms_per_syllable, estimate_line_vocal_window, format_time,
    LyricEntry, LyricsPayload, Track, WordTiming,
};
use crate::{LyricLine, LyricWord, LyricWordRow, MainWindow, Theme};

use super::state::{push_ui_event, AppState, KaraokeRowsCache, UiEvent};

const LYRICS_CACHE_PREFIX: &str = "v6::";

pub fn update_lyric_vec_model(model: &Rc<VecModel<LyricLine>>, new_items: Vec<LyricLine>) {
    let old_len = model.row_count();
    let new_len = new_items.len();
    if old_len == new_len {
        for (i, item) in new_items.into_iter().enumerate() {
            if let Some(old) = model.row_data(i) {
                if old.time_ms != item.time_ms
                    || old.is_gap != item.is_gap
                    || old.state != item.state
                    || (old.fill - item.fill).abs() > 0.002
                    || old.text != item.text
                    || old.has_word_sync != item.has_word_sync
                {
                    model.set_row_data(i, item);
                }
            } else {
                model.set_row_data(i, item);
            }
        }
    } else {
        model.set_vec(new_items);
    }
}

pub fn trigger_lyrics_fetch(st: &Rc<RefCell<AppState>>, track: &Track, is_preview: bool) {
    let (disp, _) = {
        let s = st.borrow();
        s.sources.display_track(track)
    };
    let pair = canonical_pair_key(&disp.title, &disp.artist);
    let cache_key = format!("{}{}", LYRICS_CACHE_PREFIX, pair);

    let (req_gen, http, genius_token, title, artist, dur, key, rt, delay_ms) = {
        let mut s = st.borrow_mut();
        if is_preview {
            if s.preview_lyrics_track_key.as_deref() == Some(track.key.as_str())
                && (s.preview_lyrics_loading
                    || s.preview_lyrics.has_synced
                    || !s.preview_lyrics.plain_lines.is_empty())
            {
                return;
            }
            s.preview_lyrics_track_key = Some(track.key.clone());
        } else {
            if s.lyrics_track_key.as_deref() == Some(track.key.as_str())
                && (s.lyrics_loading
                    || s.current_lyrics.has_synced
                    || !s.current_lyrics.plain_lines.is_empty())
            {
                return;
            }
            s.lyrics_track_key = Some(track.key.clone());
            let saved_offset = s
                .db
                .get_setting(&format!("lyric_offset::{}", pair))
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(0)
                .clamp(-10_000, 10_000);
            s.lyrics_offset_ms = saved_offset;
            s.lyrics_offset_pair = pair.clone();
        }

        if let Some(lp) = track.local_path.as_deref().map(PathBuf::from).filter(|p| p.exists()) {
            if let Some(local_lyr) = read_local_lyrics(&lp, disp.duration_secs) {
                if is_preview {
                    s.preview_lyrics = local_lyr;
                    s.preview_lyrics_loading = false;
                    s.preview_lyrics_status.clear();
                } else {
                    s.current_lyrics = local_lyr;
                    s.lyrics_loading = false;
                    s.lyrics_status.clear();
                    s.reset_karaoke_caches();
                }
                s.dirty.lyrics = true;
                return;
            }
        }

        if let Some(cached) = s.db.get_cached_lyrics(&cache_key) {
            let dur_ok = crate::lyrics::lyrics_duration_compatible(&cached, disp.duration_secs);
            if dur_ok {
                let has_word = cached.has_synced && cached.lines.iter().any(|l| !l.words.is_empty());
                let skip_fetch = has_word || (cached.has_synced && cached.word_sync_checked);
                if is_preview {
                    s.preview_lyrics = cached;
                    s.preview_lyrics_loading = false;
                    s.preview_lyrics_status.clear();
                } else {
                    s.current_lyrics = cached;
                    s.lyrics_loading = false;
                    s.lyrics_status.clear();
                    s.reset_karaoke_caches();
                }
                s.dirty.lyrics = true;
                if skip_fetch {
                    return;
                }
            } else if is_preview {
                s.preview_lyrics = LyricsPayload::default();
                s.preview_lyrics_loading = true;
                s.preview_lyrics_status.clear();
            } else {
                s.current_lyrics = LyricsPayload::default();
                s.lyrics_loading = true;
                s.lyrics_status.clear();
                s.reset_karaoke_caches();
            }
        } else {
            let has_g = !s.genius_token.trim().is_empty();
            let neg_key = format!("lyr::{}::{}", if has_g { "1" } else { "0" }, pair);
            if s.db.is_negative_cached(&neg_key) {
                if is_preview {
                    s.preview_lyrics = LyricsPayload::default();
                    s.preview_lyrics_loading = false;
                    s.preview_lyrics_status = "Текст для этого трека не найден".to_string();
                } else {
                    s.current_lyrics = LyricsPayload::default();
                    s.lyrics_loading = false;
                    s.lyrics_status = "Текст для этого трека не найден".to_string();
                    s.reset_karaoke_caches();
                }
                s.dirty.lyrics = true;
                return;
            }
            if is_preview {
                s.preview_lyrics = LyricsPayload::default();
                s.preview_lyrics_loading = true;
                s.preview_lyrics_status.clear();
            } else {
                s.current_lyrics = LyricsPayload::default();
                s.lyrics_loading = true;
                s.lyrics_status.clear();
                s.reset_karaoke_caches();
            }
        }

        let req_gen = if is_preview {
            s.preview_lyrics_gen.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            s.lyrics_gen.fetch_add(1, Ordering::SeqCst) + 1
        };
        let gt = (!s.genius_token.trim().is_empty()).then(|| s.genius_token.clone());
        let delay_ms = if !is_preview {
            if let Some(h) = s.active_lyrics_abort.take() {
                h.abort();
            }
            let rapid = s
                .last_play_start_at
                .map(|t| t.elapsed() < Duration::from_millis(200))
                .unwrap_or(false);
            if rapid { 220u64 } else { 0u64 }
        } else {
            if let Some(h) = s.preview_lyrics_abort.take() {
                h.abort();
            }
            0u64
        };
        (
            req_gen,
            s.sources.http().clone(),
            gt,
            disp.title,
            disp.artist,
            disp.duration_secs,
            track.key.clone(),
            Arc::clone(&s.rt),
            delay_ms,
        )
    };

    let handle = rt.spawn(async move {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let res = tokio::time::timeout(
            Duration::from_secs(12),
            fetch_lyrics(&http, &title, &artist, dur, genius_token.as_deref()),
        )
        .await
        .unwrap_or(Ok(None));
        push_ui_event(UiEvent::LyricsResult {
            req_gen,
            track_key: key,
            is_preview,
            res,
        });
    });
    if is_preview {
        st.borrow_mut().preview_lyrics_abort = Some(handle.abort_handle());
    } else {
        st.borrow_mut().active_lyrics_abort = Some(handle.abort_handle());
    }
}

pub fn lyrics_cache_key_for_pair(pair: &str) -> String {
    format!("{}{}", LYRICS_CACHE_PREFIX, pair)
}

fn has_clause_pause_punct(word: &str) -> bool {
    let t = word.trim();
    t.ends_with(',')
        || t.ends_with('.')
        || t.ends_with('!')
        || t.ends_with('?')
        || t.ends_with('…')
        || t.ends_with(';')
        || t.ends_with(':')
        || t.ends_with('—')
        || t.ends_with('–')
}

fn find_envelope_pause_split(
    env: &[(u64, f32)],
    line_start_ms: u64,
    first_burst_max_ms: u64,
    scan_end_ms: u64,
) -> Option<(u64, u64)> {
    if env.len() < 8 {
        return None;
    }
    let mut b1_end: Option<u64> = None;
    let mut saw_voice = false;
    let mut low_run = 0u32;
    let mut high_run = 0u32;
    let mut quiet_start = 0u64;
    for &(t, e) in env {
        if t < line_start_ms {
            continue;
        }
        if t > scan_end_ms {
            break;
        }
        if b1_end.is_none() {
            if !saw_voice {
                if e >= 0.22 {
                    high_run += 1;
                    if high_run >= 2 {
                        saw_voice = true;
                        low_run = 0;
                    }
                } else {
                    high_run = 0;
                }
            } else if e < 0.15 {
                if low_run == 0 {
                    quiet_start = t;
                }
                low_run += 1;
                if low_run >= 11 && t <= first_burst_max_ms.saturating_add(1600) {
                    b1_end = Some(quiet_start);
                    high_run = 0;
                }
            } else {
                low_run = 0;
                if t > first_burst_max_ms {
                    return None;
                }
            }
        } else if e >= 0.24 {
            high_run += 1;
            if high_run >= 3 {
                let b2_start = t.saturating_sub(80);
                let b1 = b1_end?;
                if b2_start >= b1.saturating_add(440) {
                    return Some((b1, b2_start));
                }
                return None;
            }
        } else {
            high_run = 0;
        }
    }
    None
}

fn apply_clause_pause_gate(
    words: &mut Vec<WordTiming>,
    entry_idx: usize,
    raw_end_ms: u64,
    local_mps: f32,
    now_ms: u64,
    env: &[(u64, f32)],
    track_key: &str,
    gate_slot: &RefCell<Option<(String, usize, usize, u64)>>,
) {
    if words.len() < 2 || env.is_empty() {
        return;
    }
    let (existing_si, existing_res) = gate_slot
        .borrow()
        .as_ref()
        .filter(|(k, i, _, _)| k.as_str() == track_key && *i == entry_idx)
        .map(|(_, _, si, r)| (*si as i32, *r))
        .unwrap_or((-1, 0));
    if let Some((gate_updated, out_si, out_res)) = crate::ffi::apply_clause_pause_gate(
        words.as_mut_slice(),
        entry_idx,
        raw_end_ms,
        local_mps,
        now_ms,
        env,
        existing_si,
        existing_res,
    ) {
        if gate_updated && out_si >= 0 {
            *gate_slot.borrow_mut() = Some((track_key.to_string(), entry_idx, out_si as usize, out_res));
        }
        return;
    }
    let line_start = words[0].start_ms;
    let raw_span = raw_end_ms.saturating_sub(line_start);
    if raw_span < 3000 {
        return;
    }
    let split_idx = words
        .iter()
        .take(words.len() - 1)
        .position(|w| has_clause_pause_punct(&w.text))
        .or_else(|| (entry_idx <= 1 && raw_span >= 4000).then_some(0));
    let Some(split_i) = split_idx else {
        return;
    };
    let rem_syll: f32 = words[split_i + 1..]
        .iter()
        .map(|w| crate::models::count_syllables(&w.text).max(0.5))
        .sum();
    let rem_dur = ((rem_syll * local_mps.clamp(95.0, 310.0)).round() as u64).max(360);
    let first_end = words[split_i].end_ms;
    let mut b2_start_opt: Option<u64> = None;

    if let Some((b1_e, b2_s)) = find_envelope_pause_split(
        env,
        line_start,
        first_end.saturating_add(500),
        raw_end_ms.min(line_start.saturating_add(9500)),
    ) {
        let head_end = b1_e.max(line_start.saturating_add(120)).min(b2_s);
        let head_span = head_end.saturating_sub(line_start).max(40) as f32;
        let head_w: f32 = words[..=split_i]
            .iter()
            .map(|w| crate::models::count_syllables(&w.text).max(0.5))
            .sum::<f32>()
            .max(0.5);
        let mut acc = 0.0f32;
        for w in &mut words[..=split_i] {
            let sw = crate::models::count_syllables(&w.text).max(0.5);
            w.start_ms = line_start.saturating_add((head_span * (acc / head_w)).round() as u64);
            acc += sw;
            w.end_ms = line_start
                .saturating_add((head_span * (acc / head_w)).round() as u64)
                .max(w.start_ms.saturating_add(40))
                .min(head_end);
        }
        b2_start_opt = Some(b2_s);
    } else if now_ms >= first_end.saturating_sub(40) {
        let existing_resume = gate_slot
            .borrow()
            .as_ref()
            .filter(|(k, i, si, _)| k.as_str() == track_key && *i == entry_idx && *si == split_i)
            .map(|(_, _, _, r)| *r);
        if let Some(resumed) = existing_resume.filter(|&r| r > 0) {
            b2_start_opt = Some(resumed);
        } else {
            let mut quiet_bins = 0u32;
            let mut voice_run = 0u32;
            let mut resumed_at = 0u64;
            let scan_from = first_end.saturating_sub(120);
            for &(t, e) in env {
                if t < scan_from || t > raw_end_ms {
                    continue;
                }
                if quiet_bins < 4 {
                    if e < 0.16 {
                        quiet_bins += 1;
                    } else if e >= 0.24 {
                        quiet_bins = 0;
                    }
                } else if e >= 0.24 {
                    voice_run += 1;
                    if voice_run >= 2 {
                        resumed_at = t.saturating_sub(40);
                        break;
                    }
                } else {
                    voice_run = 0;
                }
            }
            if quiet_bins >= 4 && raw_end_ms.saturating_sub(first_end) >= 1200 {
                let release_deadline = raw_end_ms.saturating_sub(rem_dur.max(600));
                if resumed_at > 0 {
                    *gate_slot.borrow_mut() = Some((track_key.to_string(), entry_idx, split_i, resumed_at));
                    b2_start_opt = Some(resumed_at);
                } else if now_ms < release_deadline {
                    *gate_slot.borrow_mut() = Some((track_key.to_string(), entry_idx, split_i, 0));
                    let hold_ts = release_deadline.max(now_ms.saturating_add(400));
                    for w in &mut words[split_i + 1..] {
                        w.start_ms = hold_ts;
                        w.end_ms = hold_ts.saturating_add(120);
                    }
                    return;
                }
            }
        }
    }

    if let Some(b2_s) = b2_start_opt {
        let avail = raw_end_ms.saturating_sub(b2_s).max((words.len() - split_i - 1) as u64 * 40);
        let tail_span = rem_dur.min(avail) as f32;
        let tail_w: f32 = words[split_i + 1..]
            .iter()
            .map(|w| crate::models::count_syllables(&w.text).max(0.5))
            .sum::<f32>()
            .max(0.5);
        let mut acc = 0.0f32;
        for w in &mut words[split_i + 1..] {
            let sw = crate::models::count_syllables(&w.text).max(0.5);
            w.start_ms = b2_s.saturating_add((tail_span * (acc / tail_w)).round() as u64);
            acc += sw;
            w.end_ms = b2_s
                .saturating_add((tail_span * (acc / tail_w)).round() as u64)
                .max(w.start_ms.saturating_add(40))
                .min(raw_end_ms);
        }
    }
}

fn rebuild_word_rows_cache(
    entry: &LyricEntry,
    entry_idx: usize,
    raw_end_ms: u64,
    local_mps: f32,
    env: &[(u64, f32)],
    track_key: &str,
    gate_slot: &RefCell<Option<(String, usize, usize, u64)>>,
    window: (u64, u64),
    max_row_chars: usize,
    now_ms: u64,
    reduced: bool,
    rows_model: &Rc<VecModel<LyricWordRow>>,
    row_models_slot: &RefCell<Vec<Rc<VecModel<LyricWord>>>>,
    slots_out: &RefCell<Vec<(usize, usize, WordTiming)>>,
) {
    let mut words = entry.synthesized_words_with_window(window);
    if entry.words.is_empty() && !reduced {
        apply_clause_pause_gate(
            &mut words,
            entry_idx,
            raw_end_ms,
            local_mps,
            now_ms,
            env,
            track_key,
            gate_slot,
        );
    }
    if words.is_empty() {
        row_models_slot.borrow_mut().clear();
        slots_out.borrow_mut().clear();
        rows_model.set_vec(Vec::new());
        return;
    }
    let mut clusters: Vec<Vec<WordTiming>> = Vec::new();
    let mut cur_cluster: Vec<WordTiming> = Vec::new();
    for w in words {
        if w.text.is_empty() {
            continue;
        }
        let ends_ws = w.text.ends_with(|c: char| c.is_whitespace());
        cur_cluster.push(w);
        if ends_ws {
            clusters.push(std::mem::take(&mut cur_cluster));
        }
    }
    if !cur_cluster.is_empty() {
        clusters.push(cur_cluster);
    }

    let mut rows: Vec<Vec<(WordTiming, String)>> = Vec::new();
    let mut cur_row: Vec<(WordTiming, String)> = Vec::new();
    let mut cur_chars: usize = 0;

    for cluster in clusters {
        let cluster_len: usize = cluster.iter().map(|w| w.text.chars().count()).sum();
        if !cur_row.is_empty() && cur_chars + cluster_len > max_row_chars {
            rows.push(std::mem::take(&mut cur_row));
            cur_chars = 0;
        }
        for w in cluster {
            let disp = if cur_row.is_empty() {
                w.text.trim_start().to_string()
            } else {
                w.text.clone()
            };
            if disp.is_empty() {
                continue;
            }
            cur_chars += disp.chars().count();
            cur_row.push((w, disp));
        }
    }
    if !cur_row.is_empty() {
        rows.push(cur_row);
    }

    let mut new_row_models: Vec<Rc<VecModel<LyricWord>>> = Vec::with_capacity(rows.len());
    let mut new_slots: Vec<(usize, usize, WordTiming)> = Vec::new();
    let mut new_rows: Vec<LyricWordRow> = Vec::with_capacity(rows.len());

    for (ri, r) in rows.into_iter().enumerate() {
        let mut items: Vec<LyricWord> = Vec::with_capacity(r.len());
        for (ci, (wt, disp)) in r.into_iter().enumerate() {
            let fill = if reduced {
                1.0
            } else {
                LyricEntry::word_progress(&wt, now_ms)
            };
            items.push(LyricWord {
                text: SharedString::from(disp.as_str()),
                fill,
            });
            new_slots.push((ri, ci, wt));
        }
        let rm = Rc::new(VecModel::from(items));
        new_rows.push(LyricWordRow {
            words: ModelRc::from(Rc::clone(&rm)),
        });
        new_row_models.push(rm);
    }

    *row_models_slot.borrow_mut() = new_row_models;
    *slots_out.borrow_mut() = new_slots;
    rows_model.set_vec(new_rows);
}

fn update_word_rows_in_place(
    now_ms: u64,
    reduced: bool,
    row_models_slot: &RefCell<Vec<Rc<VecModel<LyricWord>>>>,
    slots: &RefCell<Vec<(usize, usize, WordTiming)>>,
) {
    let rms = row_models_slot.borrow();
    let sl = slots.borrow();
    for (ri, ci, wt) in sl.iter() {
        let Some(rm) = rms.get(*ri) else { continue };
        let fill = if reduced {
            1.0
        } else {
            LyricEntry::word_progress(wt, now_ms)
        };
        if let Some(mut old) = rm.row_data(*ci) {
            if (old.fill - fill).abs() > 0.004 {
                old.fill = fill;
                rm.set_row_data(*ci, old);
            }
        }
    }
}

fn estimate_line_height(text: &str, is_active: bool) -> f32 {
    let chars = text.chars().count();
    let per_line = if is_active { 30 } else { 36 };
    let wrapped = (chars.max(1) + per_line - 1) / per_line;
    if is_active {
        (wrapped as f32 * 40.0 + 12.0).max(52.0)
    } else {
        (wrapped as f32 * 30.0 + 16.0).max(48.0)
    }
}

impl AppState {
    pub fn reset_karaoke_caches(&self) {
        self.last_karaoke_active_idx.set(None);
        self.last_karaoke_disp_idx.set(None);
        self.last_karaoke_fill.set(0.0);
        self.last_karaoke_now_ms.set(0);
        *self.fs_word_cache_key.borrow_mut() = None;
        *self.home_word_cache_key.borrow_mut() = None;
        *self.karaoke_pause_gate.borrow_mut() = None;
        *self.karaoke_rows_cache.borrow_mut() = None;
        if !self.fs_word_row_models.borrow().is_empty() {
            self.fs_word_row_models.borrow_mut().clear();
            self.fs_word_slots.borrow_mut().clear();
            self.active_word_rows_model.set_vec(Vec::new());
        }
        if !self.home_word_row_models.borrow().is_empty() {
            self.home_word_row_models.borrow_mut().clear();
            self.home_word_slots.borrow_mut().clear();
            self.home_active_word_rows_model.set_vec(Vec::new());
        }
    }

    pub fn clear_lyrics_preview_state(&mut self) {
        if let Some(h) = self.preview_lyrics_abort.take() {
            h.abort();
        }
        self.preview_lyrics_track_key = None;
        self.preview_lyrics = LyricsPayload::default();
        self.preview_lyrics_loading = false;
        self.preview_lyrics_status.clear();
        self.preview_lyrics_gen.fetch_add(1, Ordering::SeqCst);
        update_lyric_vec_model(&self.preview_lyrics_model, Vec::new());
    }

    pub fn format_lyrics_offset(ms: i64) -> String {
        if ms == 0 {
            return "0.00 с".to_string();
        }
        let sign = if ms > 0 { "+" } else { "−" };
        let abs = ms.unsigned_abs();
        format!("{}{}.{:02} с", sign, abs / 1000, (abs % 1000) / 10)
    }

    pub fn sync_offset_ui(&self, ui: &MainWindow) {
        if self.last_ui_offset_ms.get() == Some(self.lyrics_offset_ms) {
            return;
        }
        self.last_ui_offset_ms.set(Some(self.lyrics_offset_ms));
        ui.set_lyrics_offset_label(SharedString::from(Self::format_lyrics_offset(self.lyrics_offset_ms)));
        ui.set_lyrics_offset_nonzero(self.lyrics_offset_ms != 0);
    }

    pub fn compute_line_fill(
        &self,
        entry: &LyricEntry,
        window: (u64, u64),
        now_ms: u64,
        reduced: bool,
    ) -> f32 {
        if reduced {
            return 1.0;
        }
        entry.fill_at_with_window(now_ms, window).clamp(0.0, 1.0)
    }

    pub fn sync_lyrics_models(&self, ui: &MainWindow, update_plain: bool) {
        let raw_pos_ms = self.audio.interpolated_position_ms();
        self.sync_lyrics_models_at(ui, update_plain, raw_pos_ms);
    }

    pub fn sync_lyrics_models_at(&self, ui: &MainWindow, update_plain: bool, raw_pos_ms: u64) {
        let now_ms = (raw_pos_ms as i64 - self.lyrics_offset_ms).max(0) as u64;
        self.sync_offset_ui(ui);
        let reduced = ui.global::<Theme>().get_reduced_motion();

        if self.current_lyrics.has_synced && !self.current_lyrics.lines.is_empty() {
            let lines = &self.current_lyrics.lines;
            let active_entry_idx: i32 = if now_ms < lines[0].start_ms {
                -1
            } else {
                lines
                    .partition_point(|e| e.start_ms <= now_ms)
                    .saturating_sub(1) as i32
            };

            let track_key_ref = self.lyrics_track_key.as_deref().unwrap_or("");
            let need_rebuild_rows = {
                let g = self.karaoke_rows_cache.borrow();
                match g.as_ref() {
                    Some(c) => c.track_key.as_str() != track_key_ref || c.lines_len != lines.len(),
                    None => true,
                }
            };
            if need_rebuild_rows {
                let local_mps_list = compute_local_ms_per_syllable(lines);
                let mut rows: Vec<(bool, Option<usize>, u64, f32, f32, u64)> =
                    Vec::with_capacity(lines.len() + 6);
                let mut entry_to_disp = vec![0usize; lines.len()];
                let mut disp_to_non_gap = Vec::with_capacity(lines.len() + 6);
                let mut total_non_gap = 0usize;
                if lines[0].start_ms >= 3500 {
                    rows.push((true, None, 0, 34.0, 34.0, lines[0].start_ms));
                    disp_to_non_gap.push(None);
                }
                for (i, e) in lines.iter().enumerate() {
                    let (_, est_end) = estimate_line_vocal_window(lines, i, local_mps_list[i], &[]);
                    let gap_ref_end = if e.has_explicit_end || !e.words.is_empty() {
                        e.effective_end_ms()
                    } else {
                        est_end
                    };
                    entry_to_disp[i] = rows.len();
                    disp_to_non_gap.push(Some(total_non_gap));
                    total_non_gap += 1;
                    rows.push((
                        false,
                        Some(i),
                        e.start_ms,
                        estimate_line_height(&e.text, false),
                        estimate_line_height(&e.text, true),
                        gap_ref_end,
                    ));
                    if i + 1 < lines.len() && lines[i + 1].start_ms.saturating_sub(gap_ref_end) >= 3800 {
                        rows.push((true, None, gap_ref_end, 34.0, 34.0, lines[i + 1].start_ms));
                        disp_to_non_gap.push(None);
                    }
                }
                let mut prefix_y_inact = Vec::with_capacity(rows.len() + 1);
                let mut acc_y = 40.0f32;
                prefix_y_inact.push(acc_y);
                for r in &rows {
                    acc_y += r.3 + 18.0;
                    prefix_y_inact.push(acc_y);
                }
                *self.karaoke_rows_cache.borrow_mut() = Some(KaraokeRowsCache {
                    track_key: track_key_ref.to_string(),
                    lines_len: lines.len(),
                    rows,
                    local_mps: local_mps_list,
                    entry_to_disp,
                    disp_to_non_gap,
                    total_non_gap,
                    prefix_y_inact,
                });
            }
            let rows_borrow = self.karaoke_rows_cache.borrow();
            let cache = rows_borrow.as_ref().unwrap();
            let display_rows = &cache.rows;
            let local_mps_list = &cache.local_mps;

            let mut env_buf = self.karaoke_env_buf.borrow_mut();
            env_buf.clear();
            let active_window = if active_entry_idx >= 0 {
                let ae = active_entry_idx as usize;
                let line_raw_span = lines[ae].end_ms.saturating_sub(lines[ae].start_ms);
                if lines[ae].words.is_empty() && (!lines[ae].has_explicit_end || line_raw_span >= 2200) {
                    let raw_end = lines[ae].end_ms.min(lines[ae].start_ms.saturating_add(10_000));
                    self.audio.vocal_envelope_slice(lines[ae].start_ms, raw_end, &mut env_buf);
                }
                estimate_line_vocal_window(lines, ae, local_mps_list.get(ae).copied().flatten(), &env_buf)
            } else {
                (0, 0)
            };

            let mut active_disp_idx: i32 = -1;
            let mut gap_active = false;
            if active_entry_idx < 0 {
                if !display_rows.is_empty() && display_rows[0].0 {
                    active_disp_idx = 0;
                    gap_active = !reduced;
                }
            } else {
                let ae = active_entry_idx as usize;
                let pos = cache.entry_to_disp.get(ae).copied().unwrap_or(0);
                let gap_end = display_rows.get(pos).map(|r| r.5).unwrap_or(active_window.1);
                let in_gap = ae + 1 < lines.len()
                    && lines[ae + 1].start_ms.saturating_sub(gap_end) >= 3800
                    && now_ms >= gap_end;
                gap_active = !reduced && in_gap;
                if !display_rows.is_empty() {
                    active_disp_idx = if in_gap && pos + 1 < display_rows.len() && display_rows[pos + 1].0 {
                        (pos + 1) as i32
                    } else {
                        pos as i32
                    };
                }
            }
            if ui.get_karaoke_gap_active() != gap_active {
                ui.set_karaoke_gap_active(gap_active);
            }

            let scroll_idx = active_disp_idx.max(0) as usize;
            let scroll_y = if let Some(row) = display_rows.get(scroll_idx) {
                let base_y = cache.prefix_y_inact.get(scroll_idx).copied().unwrap_or(40.0);
                let h = if row.1 == (active_entry_idx >= 0).then_some(active_entry_idx as usize) {
                    row.4
                } else {
                    row.3
                };
                base_y + h * 0.5
            } else {
                40.0
            };
            if self.preview_lyrics_track_key.is_none() {
                if (ui.get_karaoke_scroll_y() - scroll_y).abs() > 0.25 {
                    ui.set_karaoke_scroll_y(scroll_y);
                }
                if ui.get_fs_active_lyric_index() != scroll_idx as i32 {
                    ui.set_fs_active_lyric_index(scroll_idx as i32);
                }
            }

            let active_fill = if active_entry_idx >= 0 && !gap_active {
                let ae = active_entry_idx as usize;
                self.compute_line_fill(&lines[ae], active_window, now_ms, reduced)
            } else {
                0.0
            };

            let win_sz = ui.window().size();
            let sf = ui.window().scale_factor().max(0.5);
            let win_logical_w = win_sz.width as f32 / sf;
            let fs_max_chars = (((win_logical_w - 480.0) / 17.5).clamp(24.0, 52.0)).round() as usize;

            if active_entry_idx >= 0 && !gap_active && !reduced {
                let ae = active_entry_idx as usize;
                let raw_end_ms = if lines[ae].has_explicit_end {
                    lines[ae].end_ms
                } else if ae + 1 < lines.len() {
                    lines[ae].end_ms.min(lines[ae + 1].start_ms.saturating_sub(40))
                } else {
                    lines[ae].end_ms
                };
                let lmps_ae = local_mps_list.get(ae).copied().flatten().unwrap_or(205.0);
                let live_gate_tag = if lines[ae].words.is_empty() && !env_buf.is_empty() && raw_end_ms.saturating_sub(lines[ae].start_ms) >= 3000 {
                    let existing_r = self
                        .karaoke_pause_gate
                        .borrow()
                        .as_ref()
                        .filter(|(k, i, _, _)| k.as_str() == track_key_ref && *i == ae)
                        .map(|(_, _, _, r)| *r)
                        .unwrap_or(u64::MAX);
                    let mut gate_state = existing_r;
                    if existing_r == 0 || (existing_r == u64::MAX && now_ms >= active_window.1.saturating_sub(600) && raw_end_ms > active_window.1.saturating_add(1200)) {
                        let scan_from = active_window.1.saturating_sub(600).max(lines[ae].start_ms);
                        let mut quiet_bins = 0u32;
                        let mut voice_run = 0u32;
                        let mut resumed_at = 0u64;
                        for &(t, e) in env_buf.iter() {
                            if t < scan_from || t > raw_end_ms {
                                continue;
                            }
                            if quiet_bins < 4 {
                                if e < 0.16 {
                                    quiet_bins += 1;
                                } else if e >= 0.24 {
                                    quiet_bins = 0;
                                }
                            } else if e >= 0.24 {
                                voice_run += 1;
                                if voice_run >= 2 {
                                    resumed_at = t.saturating_sub(40);
                                    break;
                                }
                            } else {
                                voice_run = 0;
                            }
                        }
                        if resumed_at > 0 {
                            gate_state = resumed_at;
                        } else if quiet_bins >= 4 {
                            gate_state = 1;
                        }
                    }
                    let win_bucket = active_window.1 / 250;
                    if gate_state == u64::MAX {
                        win_bucket
                    } else {
                        gate_state.wrapping_add(1) ^ (win_bucket << 16)
                    }
                } else {
                    active_window.1 / 250
                };
                let in_fs_view = ui.get_fullscreen_open() && ui.get_fullscreen_mode() == 2;
                let in_home_view = !ui.get_fullscreen_open()
                    && ui.get_active_page() == 0
                    && ui.get_home_karaoke_open();
                if in_fs_view {
                    let fs_hit = self
                        .fs_word_cache_key
                        .borrow()
                        .as_ref()
                        .map(|(k, i, tag)| k.as_str() == track_key_ref && *i == ae && *tag == live_gate_tag)
                        .unwrap_or(false);
                    if fs_hit {
                        update_word_rows_in_place(now_ms, reduced, &self.fs_word_row_models, &self.fs_word_slots);
                    } else {
                        rebuild_word_rows_cache(
                            &lines[ae],
                            ae,
                            raw_end_ms,
                            lmps_ae,
                            &env_buf,
                            track_key_ref,
                            &self.karaoke_pause_gate,
                            active_window,
                            fs_max_chars,
                            now_ms,
                            reduced,
                            &self.active_word_rows_model,
                            &self.fs_word_row_models,
                            &self.fs_word_slots,
                        );
                        *self.fs_word_cache_key.borrow_mut() = Some((track_key_ref.to_string(), ae, live_gate_tag));
                    }
                }
                if in_home_view {
                    let home_hit = self
                        .home_word_cache_key
                        .borrow()
                        .as_ref()
                        .map(|(k, i, tag)| k.as_str() == track_key_ref && *i == ae && *tag == live_gate_tag)
                        .unwrap_or(false);
                    if home_hit {
                        update_word_rows_in_place(now_ms, reduced, &self.home_word_row_models, &self.home_word_slots);
                    } else {
                        rebuild_word_rows_cache(
                            &lines[ae],
                            ae,
                            raw_end_ms,
                            lmps_ae,
                            &env_buf,
                            track_key_ref,
                            &self.karaoke_pause_gate,
                            active_window,
                            22,
                            now_ms,
                            reduced,
                            &self.home_active_word_rows_model,
                            &self.home_word_row_models,
                            &self.home_word_slots,
                        );
                        *self.home_word_cache_key.borrow_mut() = Some((track_key_ref.to_string(), ae, live_gate_tag));
                    }
                }
            } else {
                *self.fs_word_cache_key.borrow_mut() = None;
                *self.home_word_cache_key.borrow_mut() = None;
                if !self.fs_word_row_models.borrow().is_empty() {
                    self.fs_word_row_models.borrow_mut().clear();
                    self.fs_word_slots.borrow_mut().clear();
                    self.active_word_rows_model.set_vec(Vec::new());
                }
                if !self.home_word_row_models.borrow().is_empty() {
                    self.home_word_row_models.borrow_mut().clear();
                    self.home_word_slots.borrow_mut().clear();
                    self.home_active_word_rows_model.set_vec(Vec::new());
                }
            }

            let same_active = !update_plain
                && self.lyrics_model.row_count() == display_rows.len()
                && self.last_karaoke_active_idx.get() == Some(active_entry_idx)
                && self.last_karaoke_disp_idx.get() == Some(active_disp_idx);

            self.last_karaoke_active_idx.set(Some(active_entry_idx));
            self.last_karaoke_disp_idx.set(Some(active_disp_idx));
            self.last_karaoke_fill.set(active_fill);
            self.last_karaoke_now_ms.set(now_ms);

            if same_active && active_disp_idx >= 0 && !gap_active {
                let word_mode_active = !reduced
                    && (!self.fs_word_row_models.borrow().is_empty()
                        || !self.home_word_row_models.borrow().is_empty());
                if word_mode_active {
                    return;
                }
                let ad = active_disp_idx as usize;
                if let Some(mut old) = self.lyrics_model.row_data(ad) {
                    if (old.fill - active_fill).abs() > 0.002 || old.state != 0 {
                        old.state = 0;
                        old.fill = active_fill;
                        self.lyrics_model.set_row_data(ad, old);
                    }
                }
                if let Some(np) = cache.disp_to_non_gap.get(ad).copied().flatten() {
                    let win_start = np.saturating_sub(4);
                    let win_end = (win_start + 9).min(cache.total_non_gap);
                    let win_start = win_end.saturating_sub(9);
                    let h_idx = np - win_start;
                    if let Some(mut old_h) = self.home_lyrics_model.row_data(h_idx) {
                        if (old_h.fill - active_fill).abs() > 0.002 || old_h.state != 0 {
                            old_h.state = 0;
                            old_h.fill = active_fill;
                            self.home_lyrics_model.set_row_data(h_idx, old_h);
                        }
                    }
                }
                return;
            }

            let all: Vec<LyricLine> = display_rows
                .iter()
                .enumerate()
                .map(|(di, (is_gap, entry_idx, ts_ms, _, _, _))| {
                    let diff = (di as i32) - active_disp_idx;
                    let state = match diff {
                        d if d <= -2 => -2,
                        -1 => -1,
                        0 => 0,
                        1 => 1,
                        _ => 2,
                    };
                    if *is_gap {
                        LyricLine {
                            time_secs: (*ts_ms / 1000) as i32,
                            time_ms: (*ts_ms).min(i32::MAX as u64) as i32,
                            time_label: SharedString::from(format_time((*ts_ms / 1000) as i32)),
                            text: SharedString::default(),
                            state,
                            fill: 0.0,
                            has_word_sync: false,
                            is_gap: true,
                        }
                    } else {
                        let Some(e) = entry_idx.and_then(|ei| lines.get(ei)) else {
                            return LyricLine {
                                time_secs: (*ts_ms / 1000) as i32,
                                time_ms: (*ts_ms).min(i32::MAX as u64) as i32,
                                time_label: SharedString::from(format_time((*ts_ms / 1000) as i32)),
                                text: SharedString::default(),
                                state,
                                fill: 0.0,
                                has_word_sync: false,
                                is_gap: true,
                            };
                        };
                        let fill = if active_disp_idx >= 0 && (di as i32) < active_disp_idx {
                            1.0
                        } else if active_disp_idx >= 0 && (di as i32) == active_disp_idx {
                            active_fill
                        } else {
                            0.0
                        };
                        LyricLine {
                            time_secs: (e.start_ms / 1000) as i32,
                            time_ms: e.start_ms.min(i32::MAX as u64) as i32,
                            time_label: SharedString::from(format_time((e.start_ms / 1000) as i32)),
                            text: SharedString::from(e.text.as_str()),
                            state,
                            fill,
                            has_word_sync: !e.words.is_empty(),
                            is_gap: false,
                        }
                    }
                })
                .collect();

            let home_candidates: Vec<LyricLine> = all.iter().filter(|l| !l.is_gap).cloned().collect();
            let home_active = if active_entry_idx >= 0 { active_entry_idx as usize } else { 0 };
            let win_start = home_active.saturating_sub(4);
            let win_end = (win_start + 9).min(home_candidates.len());
            let win_start = win_end.saturating_sub(9);
            let home_win = if home_candidates.is_empty() {
                Vec::new()
            } else {
                home_candidates[win_start..win_end].to_vec()
            };

            update_lyric_vec_model(&self.lyrics_model, all);
            update_lyric_vec_model(&self.home_lyrics_model, home_win);
        } else {
            self.reset_karaoke_caches();
            ui.set_karaoke_gap_active(false);
            ui.set_karaoke_scroll_y(0.0);
            update_lyric_vec_model(&self.lyrics_model, Vec::new());
            update_lyric_vec_model(&self.home_lyrics_model, Vec::new());
        }

        if update_plain {
            let plain: Vec<SharedString> = self
                .current_lyrics
                .plain_lines
                .iter()
                .map(|s| SharedString::from(s.as_str()))
                .collect();
            let plain_model = ModelRc::new(VecModel::from(plain));
            ui.set_plain_lyrics(plain_model.clone());
            let want_pv = self.preview_lyrics_track_key.is_some();
            let was_pv = ui.get_fs_is_preview();
            if want_pv {
                let pv_lines: Vec<LyricLine> = if self.preview_lyrics.has_synced {
                    self.preview_lyrics
                        .lines
                        .iter()
                        .map(|e| LyricLine {
                            time_secs: (e.start_ms / 1000) as i32,
                            time_ms: e.start_ms.min(i32::MAX as u64) as i32,
                            time_label: SharedString::from(format_time((e.start_ms / 1000) as i32)),
                            text: SharedString::from(e.text.as_str()),
                            state: -1,
                            fill: 0.0,
                            has_word_sync: !e.words.is_empty(),
                            is_gap: false,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                update_lyric_vec_model(&self.preview_lyrics_model, pv_lines);
                if !was_pv {
                    ui.set_fs_lyrics(ModelRc::from(self.preview_lyrics_model.clone()));
                }
                ui.set_fs_active_lyric_index(0);
                let pv_plain: Vec<SharedString> = self
                    .preview_lyrics
                    .plain_lines
                    .iter()
                    .map(|s| SharedString::from(s.as_str()))
                    .collect();
                ui.set_fs_plain_lyrics(ModelRc::new(VecModel::from(pv_plain)));
            } else {
                if was_pv {
                    ui.set_fs_lyrics(ModelRc::from(self.lyrics_model.clone()));
                }
                ui.set_fs_plain_lyrics(plain_model);
            }
        }
    }
}
