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
    adaptive_line_end_ms, canonical_pair_key, format_time, LyricEntry, LyricsPayload, Track,
    WordTiming,
};
use crate::{LyricLine, LyricWord, LyricWordRow, MainWindow, Theme};

use super::state::{push_ui_event, AppState, UiEvent};

const LYRICS_CACHE_PREFIX: &str = "v5c::";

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
            let has_word = cached.has_synced && cached.lines.iter().any(|l| !l.words.is_empty());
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
            if has_word {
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
    if !is_preview {
        st.borrow_mut().active_lyrics_abort = Some(handle.abort_handle());
    }
}

pub fn lyrics_cache_key_for_pair(pair: &str) -> String {
    format!("{}{}", LYRICS_CACHE_PREFIX, pair)
}

fn rebuild_word_rows_cache(
    entry: &LyricEntry,
    override_end_ms: Option<u64>,
    max_row_chars: usize,
    now_ms: u64,
    reduced: bool,
    rows_model: &Rc<VecModel<LyricWordRow>>,
    row_models_slot: &RefCell<Vec<Rc<VecModel<LyricWord>>>>,
    slots_out: &RefCell<Vec<(usize, usize, WordTiming)>>,
) {
    let words = entry.synthesized_words_with_end(override_end_ms);
    if words.is_empty() {
        row_models_slot.borrow_mut().clear();
        slots_out.borrow_mut().clear();
        rows_model.set_vec(Vec::new());
        return;
    }
    let mut rows: Vec<Vec<(WordTiming, String)>> = Vec::new();
    let mut cur_row: Vec<(WordTiming, String)> = Vec::new();
    let mut cur_chars: usize = 0;

    for w in words {
        if w.text.is_empty() {
            continue;
        }
        let w_len = w.text.chars().count();
        if !cur_row.is_empty() && cur_chars + w_len > max_row_chars {
            rows.push(std::mem::take(&mut cur_row));
            cur_chars = 0;
        }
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
    let line_h = if is_active { 36.0 } else { 30.0 };
    (wrapped as f32 * line_h + 16.0).max(48.0)
}

impl AppState {
    pub fn reset_karaoke_caches(&self) {
        self.last_karaoke_active_idx.set(None);
        self.last_karaoke_disp_idx.set(None);
        self.last_karaoke_fill.set(0.0);
        self.last_karaoke_now_ms.set(0);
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

    pub fn clear_lyrics_preview_state(&mut self) {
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
        override_end_ms: Option<u64>,
        now_ms: u64,
        reduced: bool,
    ) -> f32 {
        if reduced {
            return 1.0;
        }
        entry.fill_at_with_end(now_ms, override_end_ms).clamp(0.0, 1.0)
    }

    pub fn sync_lyrics_models(&self, ui: &MainWindow, update_plain: bool) {
        let now_ms = (self.audio.position_ms() as i64 - self.lyrics_offset_ms).max(0) as u64;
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

            let mut display_rows: Vec<(bool, Option<usize>, u64, f32)> = Vec::with_capacity(lines.len() + 4);
            if lines[0].start_ms >= 3500 {
                display_rows.push((true, None, 0, 34.0));
            }
            for (i, e) in lines.iter().enumerate() {
                display_rows.push((false, Some(i), e.start_ms, estimate_line_height(&e.text, i as i32 == active_entry_idx)));
                if i + 1 < lines.len() && lines[i + 1].start_ms.saturating_sub(e.end_ms) >= 4000 {
                    display_rows.push((true, None, e.end_ms, 34.0));
                }
            }

            let mut active_disp_idx: i32 = -1;
            let mut gap_active = false;
            if active_entry_idx < 0 {
                if !display_rows.is_empty() && display_rows[0].0 {
                    active_disp_idx = 0;
                    gap_active = !reduced;
                }
            } else {
                let ae = active_entry_idx as usize;
                let in_gap = ae + 1 < lines.len()
                    && lines[ae + 1].start_ms.saturating_sub(lines[ae].end_ms) >= 4000
                    && now_ms >= lines[ae].end_ms;
                gap_active = !reduced && in_gap;
                if let Some(pos) = display_rows.iter().position(|(is_gap, idx, _, _)| !*is_gap && *idx == Some(ae)) {
                    active_disp_idx = if in_gap && pos + 1 < display_rows.len() && display_rows[pos + 1].0 {
                        (pos + 1) as i32
                    } else {
                        pos as i32
                    };
                }
            }
            ui.set_karaoke_gap_active(gap_active);

            let scroll_idx = active_disp_idx.max(0) as usize;
            let mut scroll_y = 40.0f32;
            for (di, (_, _, _, h)) in display_rows.iter().enumerate() {
                if di < scroll_idx {
                    scroll_y += *h + 18.0;
                } else if di == scroll_idx {
                    scroll_y += *h * 0.5;
                    break;
                }
            }
            if self.preview_lyrics_track_key.is_none() {
                ui.set_karaoke_scroll_y(scroll_y);
                ui.set_fs_active_lyric_index(scroll_idx as i32);
            }

            let active_override_end = if active_entry_idx >= 0 && !gap_active {
                adaptive_line_end_ms(lines, active_entry_idx as usize)
            } else {
                None
            };

            let active_fill = if active_entry_idx >= 0 && !gap_active {
                let ae = active_entry_idx as usize;
                self.compute_line_fill(&lines[ae], active_override_end, now_ms, reduced)
            } else {
                0.0
            };

            if active_entry_idx >= 0 && !gap_active && !reduced {
                let ae = active_entry_idx as usize;
                let cache_k = (self.lyrics_track_key.clone().unwrap_or_default(), ae);
                let fs_hit = self.fs_word_cache_key.borrow().as_ref() == Some(&cache_k);
                if fs_hit {
                    update_word_rows_in_place(now_ms, reduced, &self.fs_word_row_models, &self.fs_word_slots);
                } else {
                    rebuild_word_rows_cache(
                        &lines[ae],
                        active_override_end,
                        30,
                        now_ms,
                        reduced,
                        &self.active_word_rows_model,
                        &self.fs_word_row_models,
                        &self.fs_word_slots,
                    );
                    *self.fs_word_cache_key.borrow_mut() = Some(cache_k.clone());
                }
                let home_hit = self.home_word_cache_key.borrow().as_ref() == Some(&cache_k);
                if home_hit {
                    update_word_rows_in_place(now_ms, reduced, &self.home_word_row_models, &self.home_word_slots);
                } else {
                    rebuild_word_rows_cache(
                        &lines[ae],
                        active_override_end,
                        22,
                        now_ms,
                        reduced,
                        &self.home_active_word_rows_model,
                        &self.home_word_row_models,
                        &self.home_word_slots,
                    );
                    *self.home_word_cache_key.borrow_mut() = Some(cache_k);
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
                let ad = active_disp_idx as usize;
                if let Some(mut old) = self.lyrics_model.row_data(ad) {
                    if (old.fill - active_fill).abs() > 0.002 || old.state != 0 {
                        old.state = 0;
                        old.fill = active_fill;
                        self.lyrics_model.set_row_data(ad, old);
                    }
                }
                let non_gap_entries: Vec<usize> = display_rows
                    .iter()
                    .enumerate()
                    .filter_map(|(di, (g, _, _, _))| (!*g).then_some(di))
                    .collect();
                if let Some(np) = non_gap_entries.iter().position(|&di| di == ad) {
                    let win_start = np.saturating_sub(4);
                    let win_end = (win_start + 9).min(non_gap_entries.len());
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
                .map(|(di, (is_gap, entry_idx, ts_ms, _))| {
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
