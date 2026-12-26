use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::winit_030::winit::dpi::LogicalSize;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::audio::{AudioCmd, AudioErrorKind, AudioEvent};
use crate::fckcensor;
use crate::hotkeys::{save_yandex_token, GlobalHotkeyManager};
use crate::local::LocalScanResult;
use crate::models::{artist_names_norm, canonical_pair_key, normalize_text, LyricsPayload};
use crate::yandex::TokenCheckError;
use crate::{MainWindow, Theme, TrayPopupWindow};

use super::images::{decoded_cover_to_slint, decoded_photo_to_slint};
use super::lyrics_sync::lyrics_cache_key_for_pair;
use super::playback::{
    begin_remote_stream, infer_audio_ext_from_url, start_playing_track, trigger_fck_refresh,
    trigger_prefetch_next,
};
use super::state::{
    push_ui_event, AppState, AuthResultOrigin, PlaybackContext, UiEvent, UI_EVENTS,
};
use super::ui_sync::show_toast;
use super::wave::trigger_wave_fetch;
use super::win32::{
    apply_hwnd_icons, apply_window_corners, is_hwnd_foreground, position_tray_popup_win32,
    winit_hwnd_ptr, SingleInstanceGuard,
};
use crate::models::format_time;

pub struct PumpCtx {
    pub state: Rc<RefCell<AppState>>,
    pub ui_w: slint::Weak<MainWindow>,
    pub tp_w: slint::Weak<TrayPopupWindow>,
    pub toast_timer: Rc<Timer>,
    pub restore_main: Rc<dyn Fn()>,
    pub sync_tray: Rc<dyn Fn()>,
    pub hide_tray_popup: Rc<dyn Fn()>,
    pub tray_open_flag: Rc<RefCell<bool>>,
    pub tray_opened_at: Rc<RefCell<Option<Instant>>>,
    pub last_win_geom: Rc<RefCell<(u32, u32, bool)>>,
    pub window_icons_applied: Rc<Cell<bool>>,
    pub single_instance: Rc<SingleInstanceGuard>,
    pub hotkey_mgr: Rc<GlobalHotkeyManager>,
    pub progress_timer: Rc<Timer>,
    pub progress_interval_ms: Rc<Cell<u64>>,
    pub karaoke_timer: Rc<Timer>,
    pub pump_interval_ms: Rc<Cell<u64>>,
    pub restart_pump: Rc<RefCell<Option<Rc<dyn Fn(u64)>>>>,
}

pub fn sync_timers(ctx: &PumpCtx, w: &MainWindow) {
    let (win_hidden, is_playing, busy) = {
        let s = ctx.state.borrow();
        let b = s.is_buffering
            || s.wave_loading
            || s.searching
            || s.artist_loading
            || s.album_loading
            || s.fck_busy
            || s.photo_viewer.loading;
        (s.window_hidden, s.is_playing, b)
    };
    let in_fs_karaoke = w.get_fullscreen_open() && w.get_fullscreen_mode() == 2;
    let in_home_karaoke =
        !w.get_fullscreen_open() && w.get_active_page() == 0 && w.get_home_karaoke_open();
    let want_karaoke = !win_hidden && is_playing && (in_fs_karaoke || in_home_karaoke);
    let want_progress = !win_hidden && is_playing && !want_karaoke;

    if want_karaoke {
        if !ctx.karaoke_timer.running() {
            let st = Rc::clone(&ctx.state);
            let ui_w = ctx.ui_w.clone();
            ctx.karaoke_timer
                .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                    karaoke_tick(&st, &ui_w);
                });
        }
    } else if ctx.karaoke_timer.running() {
        ctx.karaoke_timer.stop();
    }

    if want_progress {
        let want_prog_ms = if w.global::<Theme>().get_reduced_motion() {
            250
        } else {
            16
        };
        if !ctx.progress_timer.running() || ctx.progress_interval_ms.get() != want_prog_ms {
            ctx.progress_interval_ms.set(want_prog_ms);
            let st = Rc::clone(&ctx.state);
            let ui_w = ctx.ui_w.clone();
            ctx.progress_timer
                .start(TimerMode::Repeated, Duration::from_millis(want_prog_ms), move || {
                    progress_tick(&st, &ui_w);
                });
        }
    } else if ctx.progress_timer.running() {
        ctx.progress_interval_ms.set(0);
        ctx.progress_timer.stop();
    }

    if !want_progress && !want_karaoke {
        let s = ctx.state.borrow();
        s.last_audio_pos_at.set(None);
        if s.last_ui_bass.get() != 0.0 {
            s.last_ui_bass.set(0.0);
            w.set_bass_energy(0.0);
        }
        if s.last_ui_vocal.get() != 0.0 {
            s.last_ui_vocal.set(0.0);
            w.set_vocal_energy(0.0);
        }
    }

    let want_ms = if win_hidden {
        if *ctx.tray_open_flag.borrow() {
            60
        } else if busy || is_playing {
            150
        } else {
            250
        }
    } else if busy || is_playing {
        40
    } else {
        100
    };
    if ctx.pump_interval_ms.get() != want_ms {
        ctx.pump_interval_ms.set(want_ms);
        let maybe_fn = ctx.restart_pump.borrow().clone();
        if let Some(restart) = maybe_fn {
            restart(want_ms);
        }
    }
}

pub fn pump_tick(ctx: &PumpCtx) {
    let Some(w) = ctx.ui_w.upgrade() else { return };
    let st = &ctx.state;
    let tt = &ctx.toast_timer;

    let win_hidden_start = st.borrow().window_hidden;
    if !win_hidden_start {
        let typing = w.get_auth_gate_open()
            || w.get_search_input_focused()
            || (w.get_active_page() == 6
                && (w.get_settings_token_focused()
                    || w.get_settings_genius_focused()
                    || w.get_settings_playlist_focused()));
        ctx.hotkey_mgr
            .set_suppress_plain(typing && st.borrow().window_focused);
    } else {
        ctx.hotkey_mgr.set_suppress_plain(false);
    }
    if ctx.single_instance.poll_activated() {
        (ctx.restore_main)();
    }

    let mut regained_focus = false;
    if !st.borrow().window_hidden {
        let mut now_focused = true;
        w.window().with_winit_window(|ww| {
            let sz = ww.inner_size();
            let mx = ww.is_maximized();
            let cur_g = (sz.width, sz.height, mx);
            if let Some(hp) = winit_hwnd_ptr(ww) {
                if !ctx.window_icons_applied.get() {
                    if apply_hwnd_icons(hp) {
                        ctx.window_icons_applied.set(true);
                    }
                    ww.set_min_inner_size(Some(LogicalSize::new(1120.0, 660.0)));
                    apply_window_corners(hp, mx);
                }
                if *ctx.last_win_geom.borrow() != cur_g && sz.width > 0 && sz.height > 0 {
                    *ctx.last_win_geom.borrow_mut() = cur_g;
                    apply_window_corners(hp, mx);
                }
                if w.get_window_maximized() != mx {
                    w.set_window_maximized(mx);
                }
                now_focused = is_hwnd_foreground(hp);
            }
        });
        let mut s = st.borrow_mut();
        if now_focused && !s.window_focused {
            regained_focus = true;
        }
        s.window_focused = now_focused;
    }
    if regained_focus {
        st.borrow_mut().ensure_covers_loaded();
        st.borrow_mut().dirty.current = true;
    }

    let mut dirty = regained_focus;
    let mut ended_auto = false;

    loop {
        let ev = match st.borrow().audio.event_rx.try_recv() {
            Ok(e) => e,
            Err(_) => break,
        };
        match ev {
            AudioEvent::StateChanged { stream_id, track_key, playing, buffering } => {
                let mut s = st.borrow_mut();
                if stream_id != s.active_audio_stream_id
                    || s.current_key.as_deref() != Some(track_key.as_str())
                {
                    continue;
                }
                s.is_playing = playing;
                s.is_buffering = buffering;
                if buffering {
                    if s.buffering_started_at.is_none() {
                        s.buffering_started_at = Some(Instant::now());
                    }
                } else {
                    s.buffering_started_at = None;
                }
                let pos_ms = s.audio.position_ms();
                if let Some(m) = &mut s.media {
                    m.update_playback(playing, pos_ms);
                }
                s.dirty.current = true;
                dirty = true;
            }
            AudioEvent::Duration { stream_id, track_key, duration_secs } => {
                let mut s = st.borrow_mut();
                if stream_id != s.active_audio_stream_id {
                    continue;
                }
                if let Some(t) = s.tracks.get_mut(&track_key) {
                    t.duration_secs = duration_secs;
                    let clone = t.clone();
                    let _ = s.db.upsert_track(&clone);
                }
                s.dirty.current = true;
                dirty = true;
            }
            AudioEvent::Waveform { track_key, peaks_48, gain, duration_secs } => {
                let mut s = st.borrow_mut();
                if let Some(t) = s.tracks.get_mut(&track_key) {
                    t.waveform_48 = peaks_48.clone();
                    t.loudness_gain = gain;
                    if duration_secs > 0 && t.duration_secs == 0 {
                        t.duration_secs = duration_secs;
                    }
                    s.db.update_track_waveform_and_gain(&track_key, &peaks_48, gain, duration_secs);
                }
                s.dirty.current = true;
                dirty = true;
            }
            AudioEvent::Ended { stream_id, track_key } => {
                let s = st.borrow();
                if stream_id == s.active_audio_stream_id
                    && s.current_key.as_deref() == Some(track_key.as_str())
                {
                    ended_auto = true;
                }
            }
            AudioEvent::Error { stream_id, track_key, kind: err_kind, message } => {
                enum FallbackKind {
                    FckMirror(String),
                    FckToOriginal(String),
                    RetryMp3(String),
                    Fail,
                }
                let kind = {
                    let mut s = st.borrow_mut();
                    if stream_id != s.active_audio_stream_id
                        || s.current_key.as_deref() != Some(track_key.as_str())
                    {
                        continue;
                    }
                    if let Some(sb) = s.active_stream_buf.take() {
                        sb.cancel();
                    }
                    let is_codec_err = err_kind == AudioErrorKind::Codec;
                    if is_codec_err {
                        if let Some(cp) = s.db.get_cache_file(&track_key) {
                            let cp_path = PathBuf::from(&cp);
                            if cp_path.starts_with(&s.cache.audio_dir) {
                                let _ = fs::remove_file(&cp_path);
                            }
                            s.db.remove_cache_entry(&track_key);
                        }
                        if let Some(t) = s.tracks.get_mut(&track_key) {
                            t.cached = false;
                        }
                    }
                    if s.active_is_fck_replacement && !s.fck_mirror_tried_for_current {
                        s.fck_mirror_tried_for_current = true;
                        if let Some(mirror) = s
                            .active_fck_url
                            .as_deref()
                            .and_then(fckcensor::jsdelivr_mirror_url)
                        {
                            s.active_fck_url = Some(mirror.clone());
                            s.is_buffering = true;
                            s.buffering_started_at = Some(Instant::now());
                            FallbackKind::FckMirror(mirror)
                        } else if !s.fck_failed_for_current {
                            s.fck_failed_for_current = true;
                            s.active_is_fck_replacement = false;
                            s.is_buffering = true;
                            s.buffering_started_at = Some(Instant::now());
                            match s.tracks.get(&track_key).map(|t| t.source_id.clone()) {
                                Some(sid) if !sid.is_empty() => FallbackKind::FckToOriginal(sid),
                                _ => FallbackKind::Fail,
                            }
                        } else {
                            FallbackKind::Fail
                        }
                    } else if s.active_is_fck_replacement && !s.fck_failed_for_current {
                        s.fck_failed_for_current = true;
                        s.active_is_fck_replacement = false;
                        s.is_buffering = true;
                        s.buffering_started_at = Some(Instant::now());
                        match s.tracks.get(&track_key).map(|t| t.source_id.clone()) {
                            Some(sid) if !sid.is_empty() => FallbackKind::FckToOriginal(sid),
                            _ => FallbackKind::Fail,
                        }
                    } else if !s.mp3_fallback_tried_for_current && is_codec_err {
                        let info = s.tracks.get(&track_key).and_then(|t| {
                            (t.source == "yandex" && !t.source_id.is_empty())
                                .then(|| t.source_id.clone())
                        });
                        if let Some(sid) = info {
                            s.mp3_fallback_tried_for_current = true;
                            let pos = s.audio.position_ms();
                            s.pending_fallback_seek_ms = (pos > 1500).then_some(pos);
                            s.is_buffering = true;
                            s.buffering_started_at = Some(Instant::now());
                            FallbackKind::RetryMp3(sid)
                        } else {
                            s.is_buffering = false;
                            s.buffering_started_at = None;
                            s.is_playing = false;
                            let pos_ms = s.audio.position_ms();
                            if let Some(m) = &mut s.media {
                                m.update_playback(false, pos_ms);
                            }
                            FallbackKind::Fail
                        }
                    } else {
                        s.is_buffering = false;
                        s.buffering_started_at = None;
                        s.is_playing = false;
                        let pos_ms = s.audio.position_ms();
                        if let Some(m) = &mut s.media {
                            m.update_playback(false, pos_ms);
                        }
                        FallbackKind::Fail
                    }
                };
                match kind {
                    FallbackKind::FckMirror(mirror_url) => {
                        let ext = infer_audio_ext_from_url(&mirror_url);
                        begin_remote_stream(st, track_key, vec![mirror_url], ext, false);
                    }
                    FallbackKind::FckToOriginal(sid) => {
                        show_toast(&w, tt, "Подмена FckCensor недоступна — включаю оригинал", false);
                        let (client, rt, pg) = {
                            let mut s = st.borrow_mut();
                            if let Some(h) = s.active_resolve_abort.take() {
                                h.abort();
                            }
                            (s.sources.clone(), Arc::clone(&s.rt), s.play_gen.load(Ordering::SeqCst))
                        };
                        let key_c = track_key.clone();
                        let handle = rt.spawn(async move {
                            let res = match tokio::time::timeout(
                                Duration::from_secs(12),
                                client.resolve_stream(&sid),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err("Таймаут получения аудиопотока (12 с)".to_string()),
                            };
                            push_ui_event(UiEvent::StreamResolved {
                                req_gen: pg,
                                track_key: key_c,
                                res,
                            });
                        });
                        st.borrow_mut().active_resolve_abort = Some(handle.abort_handle());
                    }
                    FallbackKind::RetryMp3(sid) => {
                        show_toast(&w, tt, "Формат не подошёл — переключаю на MP3…", false);
                        let (client, rt, pg) = {
                            let mut s = st.borrow_mut();
                            if let Some(h) = s.active_resolve_abort.take() {
                                h.abort();
                            }
                            (s.sources.clone(), Arc::clone(&s.rt), s.play_gen.load(Ordering::SeqCst))
                        };
                        let key_c = track_key.clone();
                        let handle = rt.spawn(async move {
                            let res = match tokio::time::timeout(
                                Duration::from_secs(12),
                                client.resolve_stream_mp3(&sid),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err("Таймаут получения MP3-потока (12 с)".to_string()),
                            };
                            push_ui_event(UiEvent::StreamResolved {
                                req_gen: pg,
                                track_key: key_c,
                                res,
                            });
                        });
                        st.borrow_mut().active_resolve_abort = Some(handle.abort_handle());
                    }
                    FallbackKind::Fail => {
                        show_toast(&w, tt, &message, false);
                    }
                }
                st.borrow_mut().dirty.current = true;
                dirty = true;
            }
        }
    }

    if ended_auto {
        let (repeat, cur_k, next_k, finished_fb, prev_rid) = {
            let mut s = st.borrow_mut();
            let is_wave = s.playback_ctx == PlaybackContext::Wave
                || (!s.is_history_locked_ctx() && s.active_playlist_keys().len() <= 1);
            let rid = s.play_history_row_id.take();
            let fb = s.current_track().and_then(|t| {
                (is_wave && t.source == "yandex" && !t.source_id.is_empty()).then(|| {
                    (
                        s.active_wave_id.clone(),
                        t.key.clone(),
                        t.source_id.clone(),
                        t.album_id.clone(),
                        t.duration_secs.max(0) as f32,
                    )
                })
            });
            (s.is_repeat, s.current_key.clone(), s.next_track_key(), fb, rid)
        };
        if let Some(rid) = prev_rid {
            let dur = finished_fb.as_ref().map(|x| x.4 as i32).unwrap_or(0);
            st.borrow().db.finalize_play(rid, dur, false);
        }
        if let Some((cat, tk, sid, aid, secs)) = finished_fb {
            let s = st.borrow();
            let src = s.sources.clone();
            let rt = Arc::clone(&s.rt);
            rt.spawn(async move {
                src.send_rotor_feedback(&cat, "trackFinished", Some(&tk), Some(&sid), Some(&aid), Some(secs))
                    .await;
            });
        }
        if repeat {
            if let Some(k) = cur_k {
                start_playing_track(st, &w, tt, k, false, false);
            }
        } else if let Some(nk) = next_k {
            start_playing_track(st, &w, tt, nk, false, false);
        } else {
            {
                let mut s = st.borrow_mut();
                let cur = s.current_key.clone();
                s.wave_page = s.wave_page.wrapping_add(1).max(1);
                s.wave_played_keys.clear();
                s.wave_played_pairs.clear();
                if let Some(c) = cur {
                    s.wave_played_keys.insert(c);
                }
            }
            trigger_wave_fetch(st, &w, true, false);
        }
        return;
    }

    let mut pending_start_key: Option<String> = None;
    let events: Vec<UiEvent> = UI_EVENTS.with(|q| q.borrow_mut().drain(..).collect());
    for ev in events {
        match ev {
            UiEvent::CoverLoaded { key, decoded, path } => {
                let mut s = st.borrow_mut();
                s.images.inflight.remove(&key);
                if let Some(d) = decoded {
                    let entry = decoded_cover_to_slint(d);
                    s.images.insert(key, entry);
                    s.cache_stats_dirty.set(true);
                    s.dirty.current = true;
                    s.dirty.queue = true;
                    s.dirty.catalog = true;
                    s.dirty.saved = true;
                    s.dirty.search = true;
                    s.dirty.history = true;
                    dirty = true;
                } else if let Some(p) = path {
                    if p.starts_with(&s.cache.covers_dir) {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
            UiEvent::FullresPhotoLoaded { key, photo_gen, decoded } => {
                let mut s = st.borrow_mut();
                if let Some(d) = decoded {
                    let img = decoded_photo_to_slint(d);
                    s.photo_viewer.cache.insert(key.clone(), img.clone());
                    let cur_match = s
                        .photo_viewer
                        .entries
                        .get(s.photo_viewer.index)
                        .map(|e| e.key == key)
                        .unwrap_or(false);
                    if s.photo_viewer.open && s.photo_viewer.photo_gen == photo_gen && cur_match {
                        s.photo_viewer.current_image = Some(img);
                        s.photo_viewer.loading = false;
                        s.dirty.photo = true;
                        dirty = true;
                    }
                } else if s.photo_viewer.open && s.photo_viewer.photo_gen == photo_gen {
                    s.photo_viewer.loading = false;
                    s.dirty.photo = true;
                    dirty = true;
                }
            }
            UiEvent::CacheCommit { key, path, codec, bitrate_kbps } => {
                let mut s = st.borrow_mut();
                let evicted = s.cache.commit_audio(&s.db, &key, &path);
                for ek in evicted {
                    if let Some(et) = s.tracks.get_mut(&ek) {
                        et.cached = false;
                    }
                }
                if let Some(t) = s.tracks.get_mut(&key) {
                    t.cached = true;
                    let mut changed_meta = false;
                    if !codec.is_empty() && t.codec != codec {
                        t.codec = codec;
                        changed_meta = true;
                    }
                    if bitrate_kbps > 0 && t.bitrate_kbps != bitrate_kbps {
                        t.bitrate_kbps = bitrate_kbps;
                        changed_meta = true;
                    }
                    if changed_meta {
                        let mut db_copy = t.clone();
                        db_copy.stream_url.clear();
                        let _ = s.db.upsert_track(&db_copy);
                    }
                }
                if s.prefetched_key.as_deref() == Some(key.as_str()) {
                    s.prefetched_key = None;
                }
                s.cache_stats_dirty.set(true);
                s.dirty.cache = true;
                s.dirty.current = true;
                dirty = true;
                drop(s);
                trigger_prefetch_next(st);
            }
            UiEvent::PrefetchFailed { pf_gen, key } => {
                let mut s = st.borrow_mut();
                if s.prefetch_gen.load(Ordering::SeqCst) == pf_gen
                    && s.prefetched_key.as_deref() == Some(key.as_str())
                {
                    s.prefetched_key = None;
                }
            }
            UiEvent::LocalScanDone(LocalScanResult {
                tracks: local_tracks,
                accessible_roots,
            }) => {
                let mut s = st.borrow_mut();
                let mut local_keys = Vec::with_capacity(local_tracks.len());
                let mut valid_local_set = HashSet::with_capacity(local_tracks.len());
                let mut to_upsert = Vec::with_capacity(local_tracks.len());
                for mut t in local_tracks {
                    if let Some(ex) = s.tracks.get(&t.key) {
                        t.liked = ex.liked;
                        t.disliked = ex.disliked;
                        if !ex.waveform_48.is_empty() {
                            t.waveform_48 = ex.waveform_48.clone();
                            t.loudness_gain = ex.loudness_gain;
                        }
                    }
                    to_upsert.push(t.clone());
                    valid_local_set.insert(t.key.clone());
                    local_keys.push(t.key.clone());
                    s.tracks.insert(t.key.clone(), t);
                }
                let _ = s.db.upsert_tracks_batch(&to_upsert);
                if !accessible_roots.is_empty() {
                    s.tracks.retain(|k, t| {
                        let Some(lp) = t.local_path.as_deref() else {
                            return true;
                        };
                        let p = Path::new(lp);
                        let under_accessible = accessible_roots.iter().any(|r| p.starts_with(r));
                        !under_accessible || valid_local_set.contains(k)
                    });
                    s.db.delete_missing_local_tracks_in_roots(&valid_local_set, &accessible_roots);
                }
                s.local_count = s.tracks.values().filter(|t| t.local_path.is_some()).count() as i32;
                if s.wave_keys.is_empty() {
                    s.rebuild_wave_ranking();
                } else if s.playback_ctx == PlaybackContext::Wave {
                    s.append_wave_candidates(local_keys);
                }
                s.ensure_covers_loaded();
                s.dirty.local = true;
                s.dirty.settings = true;
                s.dirty.queue = true;
                dirty = true;
            }
            UiEvent::WaveResult { req_gen, res } => {
                let latest = st.borrow().wave_gen.load(Ordering::SeqCst);
                if req_gen != latest {
                    continue;
                }
                let mut start_key_now: Option<String> = None;
                let mut need_topup_now = false;
                let mut show_empty_wave_toast = false;
                let pending_refill;
                {
                    let mut s = st.borrow_mut();
                    s.wave_loading = false;
                    let auto_play = s.wave_play_on_ready;
                    let is_refill = s.wave_refill_mode;
                    s.wave_play_on_ready = false;
                    s.wave_refill_mode = false;
                    pending_refill = s.wave_pending_refill;
                    s.wave_pending_refill = false;
                    match res {
                        Ok(items) => {
                            let prev_cur = s.current_key.clone();
                            let mut fetched_keys = Vec::with_capacity(items.len());
                            let mut fetched_set = HashSet::with_capacity(items.len());
                            let mut fetched_order = HashMap::with_capacity(items.len());
                            let mut to_upsert = Vec::with_capacity(items.len());
                            for (idx, mut t) in items.into_iter().enumerate() {
                                to_upsert.push(t.clone());
                                if let Some(ex) = s.tracks.get(&t.key) {
                                    t.liked = ex.liked;
                                    t.disliked = ex.disliked;
                                    t.cached = ex.cached;
                                    if !ex.waveform_48.is_empty() {
                                        t.waveform_48 = ex.waveform_48.clone();
                                    }
                                }
                                fetched_order.entry(t.key.clone()).or_insert(idx);
                                fetched_keys.push(t.key.clone());
                                fetched_set.insert(t.key.clone());
                                s.tracks.insert(t.key.clone(), t);
                            }
                            let _ = s.db.upsert_tracks_batch(&to_upsert);

                            if is_refill {
                                s.wave_fetched_keys.extend(fetched_set);
                                s.append_wave_candidates(fetched_keys);
                            } else {
                                if !fetched_set.is_empty() {
                                    s.wave_fetched_keys = fetched_set;
                                    s.wave_fetched_order = fetched_order;
                                }
                                s.rebuild_wave_ranking();

                                let sid = s.wave_session_id.clone();
                                let shown: Vec<String> = s.wave_keys.iter().take(5).cloned().collect();
                                s.db.record_wave_shown(&sid, &shown);

                                if auto_play {
                                    start_key_now = s
                                        .wave_keys
                                        .iter()
                                        .find(|k| {
                                            prev_cur.as_deref() != Some(k.as_str())
                                                && !s.wave_played_keys.contains(*k)
                                        })
                                        .or_else(|| s.wave_keys.iter().find(|k| prev_cur.as_deref() != Some(k.as_str())))
                                        .or_else(|| s.wave_keys.first())
                                        .cloned();
                                    if start_key_now.is_none() {
                                        show_empty_wave_toast = true;
                                    }
                                } else if s.current_key.is_none() {
                                    s.current_key = s.wave_keys.first().cloned();
                                    if let Some(init_k) = s.current_key.clone() {
                                        s.mark_wave_played(&init_k);
                                    }
                                }
                            }
                            s.ensure_covers_loaded();
                            if start_key_now.is_none()
                                && s.playback_ctx == PlaybackContext::Wave
                                && s.remaining_wave_tracks() < 6
                                && s.wave_topup_attempts < 3
                            {
                                s.wave_topup_attempts += 1;
                                s.wave_page = s.wave_page.wrapping_add(1).max(1);
                                need_topup_now = true;
                            } else if s.remaining_wave_tracks() >= 6 {
                                s.wave_topup_attempts = 0;
                            }
                        }
                        Err(_) => {
                            if auto_play {
                                show_empty_wave_toast = true;
                            }
                            if (pending_refill && s.wave_topup_attempts < 2)
                                || (s.wave_keys.is_empty()
                                    && s.sources.has_token()
                                    && s.wave_topup_attempts < 1)
                            {
                                s.wave_topup_attempts += 1;
                                need_topup_now = true;
                            }
                        }
                    }
                    s.dirty.queue = true;
                    s.dirty.current = true;
                }
                if show_empty_wave_toast {
                    show_toast(&w, tt, "Не удалось подобрать новые треки — обновите волну", false);
                }
                if let Some(nk) = start_key_now {
                    pending_start_key = Some(nk);
                    continue;
                }
                if need_topup_now || pending_refill {
                    trigger_wave_fetch(st, &w, false, true);
                } else if !st.borrow().is_playing {
                    trigger_prefetch_next(st);
                }
                dirty = true;
            }
            UiEvent::SearchResult { req_gen, query, res } => {
                let latest = st.borrow().search_gen.load(Ordering::SeqCst);
                if req_gen != latest {
                    continue;
                }
                let mut s = st.borrow_mut();
                s.searching = false;
                match res {
                    Ok(items) => {
                        if items.is_empty() {
                            s.db.set_negative_cache(&normalize_text(&query), 900);
                        }
                        let blocked = s.db.blocked_artists();
                        let mut keys = Vec::new();
                        let mut to_upsert = Vec::with_capacity(items.len());
                        for mut t in items {
                            to_upsert.push(t.clone());
                            if let Some(ex) = s.tracks.get(&t.key) {
                                t.liked = ex.liked;
                                t.disliked = ex.disliked;
                                t.cached = ex.cached;
                                if !ex.waveform_48.is_empty() {
                                    t.waveform_48 = ex.waveform_48.clone();
                                    t.loudness_gain = ex.loudness_gain;
                                }
                            }
                            let is_blocked = artist_names_norm(&t.artist)
                                .iter()
                                .any(|a| blocked.contains(a));
                            if !is_blocked {
                                keys.push(t.key.clone());
                            }
                            s.tracks.insert(t.key.clone(), t);
                        }
                        let _ = s.db.upsert_tracks_batch(&to_upsert);
                        s.search_result_keys = keys;
                        s.search_error.clear();
                        s.ensure_covers_loaded();
                    }
                    Err(e) => {
                        s.search_error = e;
                        s.search_result_keys.clear();
                    }
                }
                s.dirty.search = true;
                dirty = true;
            }
            UiEvent::LyricsResult { req_gen, track_key, is_preview, res } => {
                let mut s = st.borrow_mut();
                let latest = if is_preview {
                    s.preview_lyrics_gen.load(Ordering::SeqCst)
                } else {
                    s.lyrics_gen.load(Ordering::SeqCst)
                };
                if req_gen != latest {
                    continue;
                }
                let expected_key = if is_preview {
                    s.preview_lyrics_track_key.as_deref()
                } else {
                    s.lyrics_track_key.as_deref()
                };
                if expected_key != Some(track_key.as_str()) {
                    continue;
                }
                if is_preview {
                    s.preview_lyrics_loading = false;
                } else {
                    s.lyrics_loading = false;
                }
                match res {
                    Ok(Some(payload)) => {
                        let cur_has_word = if is_preview {
                            s.preview_lyrics.has_synced && s.preview_lyrics.lines.iter().any(|l| !l.words.is_empty())
                        } else {
                            s.current_lyrics.has_synced && s.current_lyrics.lines.iter().any(|l| !l.words.is_empty())
                        };
                        let cur_empty = if is_preview {
                            !s.preview_lyrics.has_synced && s.preview_lyrics.plain_lines.is_empty()
                        } else {
                            !s.current_lyrics.has_synced && s.current_lyrics.plain_lines.is_empty()
                        };
                        if payload.has_synced || (!cur_has_word && cur_empty) {
                            if let Some(t) = s.tracks.get(&track_key).cloned() {
                                let (disp, _) = s.sources.display_track(&t);
                                let pk = canonical_pair_key(&disp.title, &disp.artist);
                                s.db.save_cached_lyrics(&lyrics_cache_key_for_pair(&pk), &payload);
                            }
                            if is_preview {
                                s.preview_lyrics = payload;
                                s.preview_lyrics_status.clear();
                            } else {
                                s.current_lyrics = payload;
                                s.lyrics_status.clear();
                                s.reset_karaoke_caches();
                            }
                        }
                    }
                    Ok(None) => {
                        if is_preview {
                            if !s.preview_lyrics.has_synced && s.preview_lyrics.plain_lines.is_empty() {
                                s.preview_lyrics = LyricsPayload::default();
                                s.preview_lyrics_status = "Текст для этого трека не найден".to_string();
                            }
                        } else if !s.current_lyrics.has_synced && s.current_lyrics.plain_lines.is_empty() {
                            s.current_lyrics = LyricsPayload::default();
                            s.lyrics_status = "Текст для этого трека не найден".to_string();
                        }
                    }
                    Err(e) => {
                        if is_preview {
                            if !s.preview_lyrics.has_synced && s.preview_lyrics.plain_lines.is_empty() {
                                s.preview_lyrics = LyricsPayload::default();
                                s.preview_lyrics_status = format!("Не удалось загрузить текст: {}", e);
                            }
                        } else if !s.current_lyrics.has_synced && s.current_lyrics.plain_lines.is_empty() {
                            s.current_lyrics = LyricsPayload::default();
                            s.lyrics_status = format!("Не удалось загрузить текст: {}", e);
                        }
                    }
                }
                s.dirty.lyrics = true;
                dirty = true;
            }
            UiEvent::ArtistResult { req_gen, res } => {
                let latest = st.borrow().artist_gen.load(Ordering::SeqCst);
                if req_gen != latest {
                    continue;
                }
                let mut s = st.borrow_mut();
                s.artist_loading = false;
                match res {
                    Ok(mut data) => {
                        let mut cover_jobs = Vec::new();
                        if !data.artist_id.is_empty() && !data.cover_url.is_empty() {
                            let ak = format!("art_{}", data.artist_id);
                            if s.images.get(&ak).is_none() {
                                cover_jobs.push((ak, data.cover_url.clone()));
                            }
                        }
                        let mut to_upsert = Vec::with_capacity(data.top_tracks.len());
                        for t in data.top_tracks.iter_mut() {
                            if let Some(ex) = s.tracks.get(&t.key) {
                                t.liked = ex.liked;
                                t.disliked = ex.disliked;
                                t.cached = ex.cached;
                                if !ex.waveform_48.is_empty() {
                                    t.waveform_48 = ex.waveform_48.clone();
                                }
                            }
                            to_upsert.push(t.clone());
                            s.tracks.insert(t.key.clone(), t.clone());
                            let (disp, spoofed) = s.sources.display_track(t);
                            if !t.artwork_url.is_empty() && s.images.get(&t.key).is_none() {
                                cover_jobs.push((t.key.clone(), t.artwork_url.clone()));
                            }
                            if spoofed && !disp.artwork_url.is_empty() {
                                let fk = format!("fck_{}", t.key);
                                if s.images.get(&fk).is_none() {
                                    cover_jobs.push((fk, disp.artwork_url));
                                }
                            }
                        }
                        let _ = s.db.upsert_tracks_batch(&to_upsert);
                        for r in &data.releases {
                            let rk = format!("rel_{}", r.album_id);
                            if !r.artwork_url.is_empty() && s.images.get(&rk).is_none() {
                                cover_jobs.push((rk, r.artwork_url.clone()));
                            }
                        }
                        let client = s.sources.clone();
                        let cache = s.cache.clone();
                        let mut queued = Vec::new();
                        for (ck, curl) in cover_jobs.into_iter().take(24) {
                            s.queue_cover_key(ck, curl, &mut queued);
                        }
                        for (ck, curl) in queued {
                            let cl = client.clone();
                            let ca = cache.clone();
                            s.rt.spawn(async move {
                                let p = cl.fetch_and_cache_cover(&ca, &ck, &curl).await;
                                let decoded = match p.clone() {
                                    Some(pp) => tokio::task::spawn_blocking(move || {
                                        super::images::decode_cover_rgba_from_path(&pp)
                                    })
                                    .await
                                    .ok()
                                    .flatten(),
                                    None => None,
                                };
                                push_ui_event(UiEvent::CoverLoaded {
                                    key: ck,
                                    decoded,
                                    path: p,
                                });
                            });
                        }
                        s.artist_page = data;
                        s.artist_error.clear();
                    }
                    Err(e) => {
                        s.artist_error = e;
                    }
                }
                s.dirty.catalog = true;
                dirty = true;
            }
            UiEvent::AlbumResult { req_gen, res } => {
                let latest = st.borrow().album_gen.load(Ordering::SeqCst);
                if req_gen != latest {
                    continue;
                }
                let mut s = st.borrow_mut();
                s.album_loading = false;
                match res {
                    Ok(mut data) => {
                        let mut cover_jobs = Vec::new();
                        let ak = format!("rel_{}", data.album_id);
                        if !data.artwork_url.is_empty() && s.images.get(&ak).is_none() {
                            cover_jobs.push((ak, data.artwork_url.clone()));
                        }
                        let mut to_upsert = Vec::with_capacity(data.tracks.len());
                        for t in data.tracks.iter_mut() {
                            if let Some(ex) = s.tracks.get(&t.key) {
                                t.liked = ex.liked;
                                t.disliked = ex.disliked;
                                t.cached = ex.cached;
                                if !ex.waveform_48.is_empty() {
                                    t.waveform_48 = ex.waveform_48.clone();
                                }
                            }
                            to_upsert.push(t.clone());
                            s.tracks.insert(t.key.clone(), t.clone());
                            let (disp, spoofed) = s.sources.display_track(t);
                            if !t.artwork_url.is_empty() && s.images.get(&t.key).is_none() {
                                cover_jobs.push((t.key.clone(), t.artwork_url.clone()));
                            }
                            if spoofed && !disp.artwork_url.is_empty() {
                                let fk = format!("fck_{}", t.key);
                                if s.images.get(&fk).is_none() {
                                    cover_jobs.push((fk, disp.artwork_url));
                                }
                            }
                        }
                        let _ = s.db.upsert_tracks_batch(&to_upsert);
                        let client = s.sources.clone();
                        let cache = s.cache.clone();
                        let mut queued = Vec::new();
                        for (ck, curl) in cover_jobs.into_iter().take(60) {
                            s.queue_cover_key(ck, curl, &mut queued);
                        }
                        for (ck, curl) in queued {
                            let cl = client.clone();
                            let ca = cache.clone();
                            s.rt.spawn(async move {
                                let p = cl.fetch_and_cache_cover(&ca, &ck, &curl).await;
                                let decoded = match p.clone() {
                                    Some(pp) => tokio::task::spawn_blocking(move || {
                                        super::images::decode_cover_rgba_from_path(&pp)
                                    })
                                    .await
                                    .ok()
                                    .flatten(),
                                    None => None,
                                };
                                push_ui_event(UiEvent::CoverLoaded {
                                    key: ck,
                                    decoded,
                                    path: p,
                                });
                            });
                        }
                        s.album_page = data;
                        s.album_error.clear();
                    }
                    Err(e) => {
                        s.album_error = e;
                    }
                }
                s.dirty.catalog = true;
                dirty = true;
            }
            UiEvent::StreamResolved { req_gen, track_key, res } => {
                let latest_gen = st.borrow().play_gen.load(Ordering::SeqCst);
                if req_gen != latest_gen {
                    continue;
                }
                if st.borrow().current_key.as_deref() != Some(track_key.as_str()) {
                    continue;
                }
                match res {
                    Ok(r) => {
                        let allow_cache = {
                            let mut s = st.borrow_mut();
                            if let Some(t) = s.tracks.get_mut(&track_key) {
                                t.codec = r.ext.clone();
                                t.lossless = r.lossless;
                                t.bitrate_kbps = r.bitrate_kbps;
                                let mut db_copy = t.clone();
                                db_copy.stream_url.clear();
                                let _ = s.db.upsert_track(&db_copy);
                            }
                            s.is_buffering = true;
                            if let Some(resume_ms) = s.pending_fallback_seek_ms.take() {
                                s.audio.send(AudioCmd::SeekMs(resume_ms));
                            }
                            s.cache.is_enabled()
                        };
                        let urls = if r.urls.is_empty() {
                            vec![r.url]
                        } else {
                            r.urls
                        };
                        begin_remote_stream(st, track_key, urls, r.ext, allow_cache);
                        st.borrow_mut().dirty.current = true;
                        dirty = true;
                    }
                    Err(e) => {
                        {
                            let mut s = st.borrow_mut();
                            s.is_buffering = false;
                            s.buffering_started_at = None;
                            s.is_playing = false;
                            let pos_ms = s.audio.position_ms();
                            if let Some(m) = &mut s.media {
                                m.update_playback(false, pos_ms);
                            }
                            s.dirty.current = true;
                        }
                        show_toast(&w, tt, &format!("Не удалось получить поток: {}", e), false);
                        dirty = true;
                    }
                }
            }
            UiEvent::AuthResult(msg) => {
                let latest_auth = st.borrow().auth_gen.load(Ordering::SeqCst);
                if msg.req_gen != latest_auth {
                    continue;
                }
                match msg.origin {
                    AuthResultOrigin::Gate { save_on_ok } => {
                        w.set_auth_checking(false);
                        match msg.res {
                            Ok(acct) => {
                                if save_on_ok {
                                    save_yandex_token(&msg.token);
                                }
                                let (need_fck, need_wave) = {
                                    let mut s = st.borrow_mut();
                                    s.yandex_token = msg.token.clone();
                                    s.sources.set_token(Some(msg.token.clone()));
                                    s.mark_all_dirty();
                                    let nf = s.fck_enabled && !s.sources.fck_loaded() && !s.fck_busy;
                                    let nw = save_on_ok || (!s.wave_loading && s.wave_fetched_keys.is_empty());
                                    (nf, nw)
                                };
                                w.set_yandex_token(SharedString::from(msg.token.as_str()));
                                w.set_auth_error("".into());
                                w.set_auth_allow_offline(false);
                                w.set_auth_gate_open(false);
                                st.borrow().refresh_ui(&w);
                                if need_fck {
                                    trigger_fck_refresh(st, &w);
                                }
                                if need_wave {
                                    trigger_wave_fetch(st, &w, false, false);
                                }
                                let plus_tag = if acct.has_plus { " · Плюс" } else { "" };
                                show_toast(&w, tt, &format!("Вход выполнен: {}{}", acct.login, plus_tag), false);
                            }
                            Err(TokenCheckError::Unauthorized(err_msg)) => {
                                w.set_auth_allow_offline(false);
                                w.set_auth_error(SharedString::from(err_msg.as_str()));
                                w.set_auth_gate_open(true);
                            }
                            Err(TokenCheckError::Network(err_msg)) => {
                                w.set_auth_allow_offline(!save_on_ok);
                                w.set_auth_error(SharedString::from(err_msg.as_str()));
                                w.set_auth_gate_open(true);
                            }
                        }
                    }
                    AuthResultOrigin::Settings => match msg.res {
                        Ok(acct) => {
                            save_yandex_token(&msg.token);
                            {
                                let mut s = st.borrow_mut();
                                s.yandex_token = msg.token.clone();
                                s.sources.set_token(Some(msg.token.clone()));
                                s.dirty.settings = true;
                            }
                            w.set_yandex_token(SharedString::from(msg.token.as_str()));
                            st.borrow().refresh_ui(&w);
                            trigger_wave_fetch(st, &w, false, false);
                            show_toast(&w, tt, &format!("Токен подтверждён: {}", acct.login), false);
                        }
                        Err(e) => {
                            show_toast(&w, tt, e.message(), false);
                        }
                    },
                }
            }
            UiEvent::GeniusCheckResult { token, res } => {
                match res {
                    Ok(()) => {
                        crate::hotkeys::save_genius_token(&token);
                        {
                            let mut s = st.borrow_mut();
                            s.genius_token = token.clone();
                            s.dirty.settings = true;
                        }
                        w.set_genius_token(SharedString::from(token.as_str()));
                        st.borrow().refresh_ui(&w);
                        show_toast(&w, tt, "Genius API работает — приоритет №1 выставлен!", false);
                    }
                    Err(msg) => {
                        show_toast(&w, tt, &msg, false);
                    }
                }
            }
            UiEvent::WaveformResult { track_key, peaks_48, dur } => {
                let is_current = {
                    let mut s = st.borrow_mut();
                    if let Some(t) = s.tracks.get_mut(&track_key) {
                        t.waveform_48 = peaks_48.clone();
                        if dur > 0 && t.duration_secs == 0 {
                            t.duration_secs = dur;
                        }
                        let gain = t.loudness_gain;
                        s.db.update_track_waveform_and_gain(&track_key, &peaks_48, gain, dur);
                    }
                    if s.current_key.as_deref() == Some(track_key.as_str()) {
                        s.dirty.current = true;
                        dirty = true;
                        true
                    } else {
                        false
                    }
                };
                if is_current {
                    trigger_prefetch_next(st);
                }
            }
            UiEvent::BackupImportResult(res) => {
                w.set_playlist_import_busy(false);
                match res {
                    Ok((title, backup)) => {
                        let liked_total = backup.tracks.len();
                        let disliked_total = backup.disliked_tracks.len();
                        let blocked_total = backup.blocked_artists.len();
                        let (liked_added, disliked_added, blocked_added) = {
                            let mut s = st.borrow_mut();
                            let added_cnt = s.db.import_likes_batch(&backup.tracks, 1).unwrap_or(0);
                            for mut tr in backup.tracks {
                                tr.liked = true;
                                tr.disliked = false;
                                if let Some(ex) = s.tracks.get_mut(&tr.key) {
                                    ex.liked = true;
                                    ex.disliked = false;
                                } else {
                                    s.tracks.insert(tr.key.clone(), tr);
                                }
                            }
                            let mut dl_cnt = 0usize;
                            for mut tr in backup.disliked_tracks {
                                let _ = s.db.upsert_track(&tr);
                                let _ = s.db.set_dislike(&tr.key, &tr.artist, &tr.genre, true);
                                s.saved_session_pinned.remove(&tr.key);
                                s.like_order.remove(&tr.key);
                                s.remove_from_wave(&tr.key, Some(&tr.artist));
                                tr.liked = false;
                                tr.disliked = true;
                                if let Some(ex) = s.tracks.get_mut(&tr.key) {
                                    ex.liked = false;
                                    ex.disliked = true;
                                } else {
                                    s.tracks.insert(tr.key.clone(), tr);
                                }
                                dl_cnt += 1;
                            }
                            let existing_blocked = s.db.blocked_artists();
                            let mut bl_cnt = 0usize;
                            for name in backup.blocked_artists {
                                let norm = artist_names_norm(&name)
                                    .into_iter()
                                    .next()
                                    .unwrap_or_else(|| normalize_text(&name));
                                if !norm.is_empty() && !existing_blocked.contains(&norm) {
                                    if s.db.block_artist(&name).is_ok() {
                                        bl_cnt += 1;
                                    }
                                }
                            }
                            s.like_order = s.db.load_like_order();
                            s.ensure_covers_loaded();
                            s.dirty.saved = true;
                            s.dirty.disliked = true;
                            s.dirty.queue = true;
                            s.dirty.current = true;
                            (added_cnt, dl_cnt, bl_cnt)
                        };
                        let msg = if liked_total == 0 && disliked_total == 0 && blocked_total == 0 {
                            format!("Файл «{title}» пуст")
                        } else {
                            format!(
                                "Импорт «{title}»: +{liked_added} лайков, {disliked_added} дизлайков, +{blocked_added} блокировок"
                            )
                        };
                        w.set_playlist_import_status(SharedString::from(msg.as_str()));
                        show_toast(&w, tt, &msg, false);
                        dirty = true;
                    }
                    Err(e) => {
                        w.set_playlist_import_status(SharedString::from(e.as_str()));
                        show_toast(&w, tt, &e, false);
                    }
                }
            }
            UiEvent::PlaylistImportResult(res) => {
                w.set_playlist_import_busy(false);
                match res {
                    Ok((title, tracks)) => {
                        let total = tracks.len();
                        let added = {
                            let mut s = st.borrow_mut();
                            let added_cnt = s.db.import_likes_batch(&tracks, 1).unwrap_or(0);
                            let base_order = s.db.load_like_order();
                            s.like_order = base_order;
                            for mut tr in tracks {
                                tr.liked = true;
                                tr.disliked = false;
                                if let Some(ex) = s.tracks.get_mut(&tr.key) {
                                    ex.liked = true;
                                    ex.disliked = false;
                                } else {
                                    s.tracks.insert(tr.key.clone(), tr);
                                }
                            }
                            s.ensure_covers_loaded();
                            s.dirty.saved = true;
                            s.dirty.current = true;
                            added_cnt
                        };
                        let msg = if total == 0 {
                            format!("Плейлист «{title}» пуст или недоступен")
                        } else {
                            format!("Импортировано «{title}»: +{added} новых (всего {total})")
                        };
                        w.set_playlist_import_status(SharedString::from(msg.as_str()));
                        show_toast(&w, tt, &msg, false);
                        dirty = true;
                    }
                    Err(e) => {
                        w.set_playlist_import_status(SharedString::from(e.as_str()));
                        show_toast(&w, tt, &e, false);
                    }
                }
            }
            UiEvent::FckResult { req_gen, res } => {
                let latest = st.borrow().fck_gen.load(Ordering::SeqCst);
                if req_gen != latest {
                    continue;
                }
                let (toast_msg, reload_covers) = {
                    let mut s = st.borrow_mut();
                    s.fck_busy = false;
                    s.dirty.settings = true;
                    match res {
                        Ok(()) => {
                            let status = s.sources.fck_status();
                            s.fck_status = status;
                            ("Список FckCensor обновлён".to_string(), true)
                        }
                        Err(e) => {
                            s.fck_status = format!("Ошибка загрузки: {}", e);
                            (format!("FckCensor: {}", e), false)
                        }
                    }
                };
                if reload_covers {
                    st.borrow_mut().ensure_covers_loaded();
                }
                show_toast(&w, tt, &toast_msg, false);
                dirty = true;
            }
        }
    }

    if let Some(nk) = pending_start_key {
        start_playing_track(st, &w, tt, nk, false, false);
    }

    while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
        match ev {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => {
                (ctx.restore_main)();
            }
            TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } => {
                if *ctx.tray_open_flag.borrow() {
                    (ctx.hide_tray_popup)();
                } else if let Some(tp) = ctx.tp_w.upgrade() {
                    (ctx.sync_tray)();
                    *ctx.tray_open_flag.borrow_mut() = true;
                    *ctx.tray_opened_at.borrow_mut() = Some(Instant::now());
                    let _ = tp.show();
                    tp.window().with_winit_window(|ww| {
                        ww.set_visible(true);
                        ww.focus_window();
                        if let Some(hp) = winit_hwnd_ptr(ww) {
                            position_tray_popup_win32(hp, 280, 184);
                            apply_window_corners(hp, false);
                        }
                        ww.request_redraw();
                    });
                }
            }
            _ => {}
        }
    }

    if *ctx.tray_open_flag.borrow() {
        let past_grace = ctx
            .tray_opened_at
            .borrow()
            .map(|t| t.elapsed() >= Duration::from_millis(280))
            .unwrap_or(true);
        if past_grace {
            let focused = ctx
                .tp_w
                .upgrade()
                .map(|tp| {
                    let mut fg = true;
                    tp.window().with_winit_window(|ww| {
                        if let Some(hp) = winit_hwnd_ptr(ww) {
                            fg = is_hwnd_foreground(hp);
                        }
                    });
                    fg
                })
                .unwrap_or(false);
            if !focused {
                (ctx.hide_tray_popup)();
            }
        }
    }

    let buf_timeout = {
        let mut s = st.borrow_mut();
        if s.is_buffering && s.audio.position_ms() > 0 {
            s.is_buffering = false;
            s.buffering_started_at = None;
            s.dirty.current = true;
            dirty = true;
            false
        } else if s.is_buffering
            && s.buffering_started_at
                .map(|t| t.elapsed() >= Duration::from_secs(18))
                .unwrap_or(false)
        {
            s.play_gen.fetch_add(1, Ordering::SeqCst);
            if let Some(h) = s.active_resolve_abort.take() {
                h.abort();
            }
            if let Some(h) = s.active_download_abort.take() {
                h.abort();
            }
            if let Some(sb) = s.active_stream_buf.take() {
                sb.cancel();
            }
            s.active_audio_stream_id = s.audio.stop();
            s.is_buffering = false;
            s.buffering_started_at = None;
            s.is_playing = false;
            if let Some(m) = &mut s.media {
                m.update_playback(false, 0);
            }
            s.dirty.current = true;
            dirty = true;
            true
        } else {
            false
        }
    };
    if buf_timeout {
        show_toast(&w, tt, "Таймаут буферизации — попробуйте другой трек", false);
    }

    if dirty && *ctx.tray_open_flag.borrow() {
        (ctx.sync_tray)();
    }

    let (win_hidden, win_focused, pending_dirty) = {
        let s = st.borrow();
        (s.window_hidden, s.window_focused, s.pending_ui_dirty)
    };
    if dirty || pending_dirty || st.borrow().dirty.any() {
        if !win_hidden {
            st.borrow_mut().pending_ui_dirty = false;
            st.borrow().refresh_ui(&w);
            st.borrow_mut().dirty.clear();
            if regained_focus && win_focused {
                w.window().with_winit_window(|ww| {
                    ww.request_redraw();
                });
            }
        } else if !pending_dirty {
            st.borrow_mut().pending_ui_dirty = true;
        }
    }
    if !win_hidden
        || dirty
        || *ctx.tray_open_flag.borrow()
        || ctx.karaoke_timer.running()
        || ctx.progress_timer.running()
    {
        sync_timers(ctx, &w);
    }
}

pub fn progress_tick(st: &Rc<RefCell<AppState>>, ui_w: &slint::Weak<MainWindow>) {
    let Some(w) = ui_w.upgrade() else { return };
    let s = st.borrow();
    if s.window_hidden || !s.is_playing {
        return;
    }
    if w.get_fullscreen_open() && w.get_fullscreen_mode() == 2 {
        return;
    }
    if let Some(cur) = s.current_track() {
        let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
        let raw_pos_ms = s.audio.position_ms();
        let now = Instant::now();
        let pos_ms = if raw_pos_ms != s.last_audio_pos_ms.get() || s.last_audio_pos_at.get().is_none() {
            s.last_audio_pos_ms.set(raw_pos_ms);
            s.last_audio_pos_at.set(Some(now));
            raw_pos_ms
        } else if let Some(at) = s.last_audio_pos_at.get() {
            let delta = (now.saturating_duration_since(at).as_millis() as u64).min(120);
            raw_pos_ms.saturating_add(delta)
        } else {
            raw_pos_ms
        };
        if w.global::<Theme>().get_reduced_motion() {
            if s.last_ui_bass.get() != 0.0 {
                s.last_ui_bass.set(0.0);
                w.set_bass_energy(0.0);
            }
            if s.last_ui_vocal.get() != 0.0 {
                s.last_ui_vocal.set(0.0);
                w.set_vocal_energy(0.0);
            }
        } else {
            let vt = s.audio.vocal_telemetry();
            if (vt.bass_energy - s.last_ui_bass.get()).abs() >= 0.015 {
                s.last_ui_bass.set(vt.bass_energy);
                w.set_bass_energy(vt.bass_energy);
            }
            if (vt.vocal_energy - s.last_ui_vocal.get()).abs() >= 0.015 {
                s.last_ui_vocal.set(vt.vocal_energy);
                w.set_vocal_energy(vt.vocal_energy);
            }
        }
        let new_p = (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
        if (new_p - s.last_ui_progress.get()).abs() > f32::EPSILON {
            s.last_ui_progress.set(new_p);
            w.set_progress(new_p);
        }
        let pos_s = (pos_ms / 1000) as i32;
        if s.last_ui_time_secs.get() != pos_s {
            s.last_ui_time_secs.set(pos_s);
            w.set_current_time(SharedString::from(format_time(pos_s)));
        }
    }
}

pub fn karaoke_tick(st: &Rc<RefCell<AppState>>, ui_w: &slint::Weak<MainWindow>) {
    let Some(w) = ui_w.upgrade() else { return };
    let in_fs_karaoke = w.get_fullscreen_open() && w.get_fullscreen_mode() == 2;
    let in_home_karaoke = !w.get_fullscreen_open() && w.get_active_page() == 0 && w.get_home_karaoke_open();
    if !in_fs_karaoke && !in_home_karaoke {
        return;
    }
    let s = st.borrow();
    if s.window_hidden || !s.is_playing {
        return;
    }
    if !in_home_karaoke && s.preview_lyrics_track_key.is_some() {
        return;
    }
    if let Some(cur) = s.current_track() {
        let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
        let pos_ms = s.audio.position_ms();
        let reduced = w.global::<Theme>().get_reduced_motion();
        if reduced {
            w.set_vocal_energy(0.0);
            w.set_bass_energy(0.0);
            w.set_karaoke_gap_active(false);
        } else {
            let vt = s.audio.vocal_telemetry();
            w.set_vocal_energy(vt.vocal_energy);
            w.set_bass_energy(vt.bass_energy);
        }
        let new_p = (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
        if (new_p - s.last_ui_progress.get()).abs() >= 0.0002 {
            s.last_ui_progress.set(new_p);
            w.set_progress(new_p);
        }
        let pos_s = (pos_ms / 1000) as i32;
        if s.last_ui_time_secs.get() != pos_s {
            s.last_ui_time_secs.set(pos_s);
            w.set_current_time(SharedString::from(format_time(pos_s)));
        }
        s.sync_lyrics_models(&w, false);
    }
}
