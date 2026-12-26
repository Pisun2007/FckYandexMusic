use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio::{self, AudioCmd, AudioSourceInput, StreamBuffer};
use crate::cache::DiskCache;
use crate::hotkeys::atomic_replace_file;
use crate::local::{default_music_folder, scan_local_folders_checked};
use crate::models::{normalize_text, Track};
use crate::MainWindow;

use super::lyrics_sync::trigger_lyrics_fetch;
use super::state::{push_ui_event, AppState, AuthResultMsg, AuthResultOrigin, PlaybackContext, UiEvent};
use super::ui_sync::show_toast;
use super::wave::trigger_wave_fetch;

pub fn infer_audio_ext_from_url(url: &str) -> String {
    let base = url.split('?').next().unwrap_or(url).to_lowercase();
    for ext in ["flac", "mp3", "m4a", "aac", "ogg", "wav"] {
        if base.ends_with(&format!(".{}", ext)) {
            return ext.to_string();
        }
    }
    "mp3".to_string()
}

pub fn path_ext(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
}

pub fn begin_remote_stream(
    st: &Rc<RefCell<AppState>>,
    track_key: String,
    urls: Vec<String>,
    ext: String,
    allow_cache: bool,
) {
    let (sb, sources, cache, rt, wf_gen_arc, wf_gen) = {
        let mut s = st.borrow_mut();
        if let Some(h) = s.active_download_abort.take() {
            h.abort();
        }
        if let Some(old) = s.active_stream_buf.take() {
            old.cancel();
        }
        let sb = StreamBuffer::new(None);
        s.active_stream_buf = Some(Arc::clone(&sb));
        s.is_buffering = true;
        s.buffering_started_at = Some(Instant::now());
        let stream_id = s.audio.next_stream_id();
        s.active_audio_stream_id = stream_id;
        s.audio.send(AudioCmd::Play {
            stream_id,
            input: AudioSourceInput::Streaming {
                track_key: track_key.clone(),
                ext: ext.clone(),
                stream: Arc::clone(&sb),
            },
        });
        let g = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (
            sb,
            s.sources.clone(),
            s.cache.clone(),
            Arc::clone(&s.rt),
            Arc::clone(&s.waveform_gen),
            g,
        )
    };

    let handle = rt.spawn(async move {
        download_into_buffer(sources, urls, sb, allow_cache, cache, track_key, ext, wf_gen_arc, wf_gen)
            .await;
    });
    st.borrow_mut().active_download_abort = Some(handle.abort_handle());
}

pub fn start_playing_track(
    st: &Rc<RefCell<AppState>>,
    ui: &MainWindow,
    toast_timer: &slint::Timer,
    key: String,
    from_search: bool,
    auto_skip_penalty: bool,
) {
    let (track, prev_track_info, prev_elapsed, local_path, cached_path, play_gen, rapid_skip) = {
        let mut s = st.borrow_mut();
        let now = Instant::now();
        let rapid_skip = s
            .last_play_start_at
            .map(|t| now.saturating_duration_since(t) < Duration::from_millis(200))
            .unwrap_or(false);
        s.last_play_start_at = Some(now);
        let play_gen = s.play_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let prev_elapsed = (s.audio.position_ms() / 1000) as i32;
        let prev_row_id = s.play_history_row_id.take();
        let prev_info = s.current_track().map(|t| {
            (
                t.key.clone(),
                t.source_id.clone(),
                t.album_id.clone(),
                t.artist.clone(),
                t.genre.clone(),
                t.liked,
                t.source == "yandex",
            )
        });

        if let Some(h) = s.active_resolve_abort.take() {
            h.abort();
        }
        if let Some(h) = s.active_download_abort.take() {
            h.abort();
        }
        if let Some(h) = s.active_prefetch_abort.take() {
            h.abort();
        }
        if let Some(h) = s.active_feedback_abort.take() {
            h.abort();
        }
        if let Some(old_sb) = s.active_stream_buf.take() {
            old_sb.cancel();
        }
        s.prefetch_gen.fetch_add(1, Ordering::SeqCst);
        s.prefetched_key = None;
        let Some(tr) = s.tracks.get(&key).cloned() else {
            return;
        };

        let skipped_early = auto_skip_penalty && prev_elapsed > 1 && prev_elapsed < 30;
        if let Some(rid) = prev_row_id {
            s.db.finalize_play(rid, prev_elapsed.max(0), skipped_early);
        }

        if skipped_early {
            if let Some((pk, _, _, artist, genre, liked, _)) = &prev_info {
                if pk != &tr.key && !liked {
                    let _ = s.db.bump_artist_weight(artist, -0.6);
                    let _ = s.db.bump_genre_weight(genre, -0.2);
                }
            }
        }

        if prev_info.as_ref().map(|(pk, _, _, _, _, _, _)| pk.as_str()) != Some(tr.key.as_str()) {
            s.audio.clear_pending_seek();
        }
        if s.preview_lyrics_track_key.as_deref() == Some(tr.key.as_str()) {
            s.clear_lyrics_preview_state();
        }
        s.current_key = Some(tr.key.clone());
        s.reset_karaoke_caches();
        s.lyrics_offset_ms = 0;
        s.lyrics_offset_pair.clear();
        s.is_playing = true;
        let buffering_now = tr.local_path.is_none() && !tr.cached;
        s.is_buffering = buffering_now;
        s.buffering_started_at = buffering_now.then(Instant::now);
        s.active_is_fck_replacement = false;
        s.active_fck_url = None;
        s.fck_mirror_tried_for_current = false;
        s.fck_failed_for_current = false;
        s.mp3_fallback_tried_for_current = false;
        s.pending_fallback_seek_ms = None;
        s.last_elapsed_secs_before_switch = prev_elapsed;
        s.wave_topup_attempts = 0;
        s.mark_wave_played(&tr.key);
        let row_id = s.db.record_play_return_id(&tr.key, from_search);
        s.play_history_row_id = (row_id > 0).then_some(row_id);
        s.play_started_at = Some(Instant::now());
        s.db.set_setting("last_track_key", &tr.key);
        s.dirty.current = true;
        s.dirty.queue = true;
        s.dirty.lyrics = true;

        let local_p = tr
            .local_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.exists());
        let cached_p = s.cache.existing_audio(&s.db, &tr.key);
        (tr, prev_info, prev_elapsed, local_p, cached_p, play_gen, rapid_skip)
    };
    let started_from_disk = local_path.is_some() || cached_path.is_some();

    {
        let mut s = st.borrow_mut();
        let (disp, cover_spoofed) = s.sources.display_track(&track);
        let ck = if cover_spoofed {
            format!("fck_{}", track.key)
        } else {
            track.key.clone()
        };
        let cover_p = s.cache.cover_path(&ck);
        let cover_url = cover_p
            .exists()
            .then(|| format!("file:///{}", cover_p.to_string_lossy().replace('\\', "/")))
            .or_else(|| {
                let orig = s.cache.cover_path(&track.key);
                orig.exists()
                    .then(|| format!("file:///{}", orig.to_string_lossy().replace('\\', "/")))
            });
        if let Some(m) = &mut s.media {
            m.update_metadata(
                &disp.title,
                &disp.artist,
                &disp.album,
                disp.duration_secs,
                cover_url.as_deref(),
            );
            m.update_playback(true, 0);
        }
    }

    let (prev_feedback, start_feedback) = {
        let s = st.borrow();
        let is_wave_mode = s.playback_ctx == PlaybackContext::Wave
            || (!s.is_history_locked_ctx() && s.active_playlist_keys().len() <= 1);
        let pf = if is_wave_mode && auto_skip_penalty && prev_elapsed > 1 && prev_elapsed < 30 {
            prev_track_info.as_ref().and_then(|(pk, sid, aid, _, _, liked, is_ya)| {
                if pk != &track.key && !liked && *is_ya && !sid.is_empty() {
                    Some((
                        s.active_wave_id.clone(),
                        pk.clone(),
                        sid.clone(),
                        aid.clone(),
                        prev_elapsed as f32,
                    ))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let sf = (is_wave_mode && track.source == "yandex" && !track.source_id.is_empty()).then(|| {
            (
                s.active_wave_id.clone(),
                track.key.clone(),
                track.source_id.clone(),
                track.album_id.clone(),
            )
        });
        (pf, sf)
    };
    {
        let mut s = st.borrow_mut();
        let src = s.sources.clone();
        let rt = Arc::clone(&s.rt);
        if prev_feedback.is_some() || start_feedback.is_some() {
            let handle = rt.spawn(async move {
                if rapid_skip {
                    tokio::time::sleep(Duration::from_millis(220)).await;
                }
                if let Some((cat, tk, sid, aid, secs)) = prev_feedback {
                    src.send_rotor_feedback(&cat, "skip", Some(&tk), Some(&sid), Some(&aid), Some(secs))
                        .await;
                }
                if let Some((cat, tk, sid, aid)) = start_feedback {
                    src.send_rotor_feedback(&cat, "trackStarted", Some(&tk), Some(&sid), Some(&aid), None)
                        .await;
                }
            });
            s.active_feedback_abort = Some(handle.abort_handle());
        }
    }

    if let Some(lp) = local_path {
        let ext = path_ext(&lp).unwrap_or_else(|| track.codec.clone());
        let wf_path = lp.clone();
        let wf_key = track.key.clone();
        let wf_ext = ext.clone();
        let (wf_gen_arc, wf_gen, rt) = {
            let s = st.borrow();
            let g = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
            (Arc::clone(&s.waveform_gen), g, Arc::clone(&s.rt))
        };
        rt.spawn_blocking(move || {
            if let Some((peaks_48, dur)) =
                audio::compute_file_waveform(&wf_path, &wf_ext, Some((&wf_gen_arc, wf_gen)))
            {
                push_ui_event(UiEvent::WaveformResult {
                    track_key: wf_key,
                    peaks_48,
                    dur,
                });
            }
        });
        let mut s = st.borrow_mut();
        let stream_id = s.audio.next_stream_id();
        s.active_audio_stream_id = stream_id;
        s.audio.send(AudioCmd::Play {
            stream_id,
            input: AudioSourceInput::LocalFile {
                track_key: track.key.clone(),
                path: lp,
                ext,
            },
        });
    } else if track.source == "yandex" {
        let sources = st.borrow().sources.clone();
        if let Some(url) = sources.fck_replacement(&track.source_id) {
            let ext = infer_audio_ext_from_url(&url);
            {
                let mut s = st.borrow_mut();
                s.active_is_fck_replacement = true;
                s.active_fck_url = Some(url.clone());
            }
            begin_remote_stream(st, track.key.clone(), vec![url], ext, false);
        } else if let Some(cp) = cached_path {
            let ext = path_ext(&cp).unwrap_or_else(|| track.codec.clone());
            let wf_path = cp.clone();
            let wf_key = track.key.clone();
            let wf_ext = ext.clone();
            let (wf_gen_arc, wf_gen, rt) = {
                let s = st.borrow();
                let g = s.waveform_gen.fetch_add(1, Ordering::SeqCst) + 1;
                (Arc::clone(&s.waveform_gen), g, Arc::clone(&s.rt))
            };
            rt.spawn_blocking(move || {
                if let Some((peaks_48, dur)) =
                    audio::compute_file_waveform(&wf_path, &wf_ext, Some((&wf_gen_arc, wf_gen)))
                {
                    push_ui_event(UiEvent::WaveformResult {
                        track_key: wf_key,
                        peaks_48,
                        dur,
                    });
                }
            });
            let mut s = st.borrow_mut();
            let stream_id = s.audio.next_stream_id();
            s.active_audio_stream_id = stream_id;
            s.audio.send(AudioCmd::Play {
                stream_id,
                input: AudioSourceInput::LocalFile {
                    track_key: track.key.clone(),
                    path: cp,
                    ext,
                },
            });
        } else {
            {
                let mut s = st.borrow_mut();
                s.active_audio_stream_id = s.audio.stop();
                s.is_buffering = true;
                s.buffering_started_at = Some(Instant::now());
            }
            let client = sources;
            let rt = Arc::clone(&st.borrow().rt);
            let key = track.key.clone();
            let sid = track.source_id.clone();
            let handle = rt.spawn(async move {
                if rapid_skip {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                }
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
                    req_gen: play_gen,
                    track_key: key,
                    res,
                });
            });
            st.borrow_mut().active_resolve_abort = Some(handle.abort_handle());
        }
    } else if let Some(cp) = cached_path {
        let ext = path_ext(&cp).unwrap_or_else(|| track.codec.clone());
        let mut s = st.borrow_mut();
        let stream_id = s.audio.next_stream_id();
        s.active_audio_stream_id = stream_id;
        s.audio.send(AudioCmd::Play {
            stream_id,
            input: AudioSourceInput::LocalFile {
                track_key: track.key.clone(),
                path: cp,
                ext,
            },
        });
    } else if !track.stream_url.is_empty() {
        let allow_cache = track.cache_allowed && st.borrow().cache.is_enabled();
        begin_remote_stream(
            st,
            track.key.clone(),
            vec![track.stream_url.clone()],
            track.codec.clone(),
            allow_cache,
        );
    } else {
        show_toast(ui, toast_timer, "Нет доступной ссылки на поток", false);
    }

    trigger_lyrics_fetch(st, &track, false);

    let need_more_wave = {
        let mut s = st.borrow_mut();
        s.ensure_covers_loaded();
        s.refresh_ui(ui);
        let is_wave_mode = s.playback_ctx == PlaybackContext::Wave
            || (!s.is_history_locked_ctx() && s.active_playlist_keys().len() <= 1);
        is_wave_mode
            && s.active_wave_id != "forgotten"
            && (s.remaining_wave_tracks() <= 10 || s.unplayed_wave_tracks() <= 6)
    };
    if need_more_wave {
        {
            let mut s = st.borrow_mut();
            s.wave_page = s.wave_page.wrapping_add(1).max(1);
        }
        trigger_wave_fetch(st, ui, false, true);
    }
    if started_from_disk {
        trigger_prefetch_next(st);
    }
}

pub fn trigger_prefetch_next(st: &Rc<RefCell<AppState>>) {
    let maybe_next = {
        let mut s = st.borrow_mut();
        if s.is_buffering || !s.cache.is_enabled() {
            return;
        }
        let mut candidates: Vec<String> = Vec::with_capacity(3);
        if !s.is_playing {
            if let Some(ck) = s.current_key.clone() {
                candidates.push(ck);
            }
        }
        let list = {
            let ctx = s.active_playlist_keys();
            let locked_history = s.is_history_locked_ctx() && !ctx.is_empty();
            if !locked_history && ctx.len() <= 1 && !s.wave_keys.is_empty() {
                s.wave_keys.clone()
            } else {
                ctx
            }
        };
        if let Some(cur_pos) = s
            .current_key
            .as_deref()
            .and_then(|ck| list.iter().position(|k| k == ck))
        {
            for offset in 1..=2 {
                if cur_pos + offset < list.len() {
                    candidates.push(list[cur_pos + offset].clone());
                }
            }
        } else if let Some(nk) = s.next_track_key() {
            candidates.push(nk);
        }

        let mut picked: Option<Track> = None;
        for cand_key in candidates {
            if s.prefetched_key.as_deref() == Some(cand_key.as_str()) {
                return;
            }
            let Some(tr) = s.tracks.get(&cand_key).cloned() else {
                continue;
            };
            if tr.disliked || !tr.cache_allowed || tr.local_path.is_some() || tr.cached {
                continue;
            }
            if tr.source == "yandex" && s.sources.fck_replacement(&tr.source_id).is_some() {
                continue;
            }
            if tr.source != "yandex" && tr.stream_url.is_empty() {
                continue;
            }
            if s.cache.existing_audio(&s.db, &tr.key).is_some() {
                continue;
            }
            picked = Some(tr);
            break;
        }
        let Some(tr) = picked else { return };
        s.prefetched_key = Some(tr.key.clone());
        let pf_gen = s.prefetch_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (
            tr,
            s.sources.clone(),
            s.cache.clone(),
            Arc::clone(&s.rt),
            Arc::clone(&s.prefetch_gen),
            pf_gen,
        )
    };

    let (tr, client, cache, rt, pf_gen_arc, pf_gen) = maybe_next;
    let handle = rt.spawn(async move {
        let key_fail = tr.key.clone();
        let (urls, ext, bitrate_kbps) = if tr.source == "yandex" {
            match tokio::time::timeout(Duration::from_secs(12), client.resolve_stream(&tr.source_id)).await {
                Ok(Ok(r)) => {
                    let list = if r.urls.is_empty() { vec![r.url] } else { r.urls };
                    (list, r.ext, r.bitrate_kbps)
                }
                _ => {
                    push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
                    return;
                }
            }
        } else {
            (vec![tr.stream_url.clone()], tr.codec.clone(), tr.bitrate_kbps)
        };
        if pf_gen_arc.load(Ordering::SeqCst) != pf_gen {
            return;
        }
        let mut resp_opt = None;
        for u in &urls {
            if let Ok(Ok(r)) = tokio::time::timeout(Duration::from_secs(8), client.media_http().get(u).send()).await {
                if r.status().is_success() {
                    client.record_warm_cdn_host(u);
                    resp_opt = Some(r);
                    break;
                }
            }
        }
        let Some(mut resp) = resp_opt else {
            push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
            return;
        };
        let tmp = cache.temp_audio_path(&tr.key, &ext);
        let final_p = cache.audio_path(&tr.key, &ext);
        let mut file = match fs::File::create(&tmp) {
            Ok(f) => f,
            Err(_) => {
                push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
                return;
            }
        };
        let mut total_bytes: usize = 0;
        use std::io::Write;
        loop {
            if pf_gen_arc.load(Ordering::SeqCst) != pf_gen {
                drop(file);
                let _ = fs::remove_file(&tmp);
                return;
            }
            match tokio::time::timeout(Duration::from_secs(15), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    if file.write_all(&chunk).is_err() {
                        drop(file);
                        let _ = fs::remove_file(&tmp);
                        push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
                        return;
                    }
                    total_bytes += chunk.len();
                }
                Ok(Ok(None)) => break,
                _ => {
                    drop(file);
                    let _ = fs::remove_file(&tmp);
                    push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
                    return;
                }
            }
        }
        let _ = file.flush();
        drop(file);
        if total_bytes >= 16 * 1024 && atomic_replace_file(&tmp, &final_p) {
            push_ui_event(UiEvent::CacheCommit {
                key: tr.key,
                path: final_p,
                codec: ext,
                bitrate_kbps,
            });
        } else {
            let _ = fs::remove_file(&tmp);
            push_ui_event(UiEvent::PrefetchFailed { pf_gen, key: key_fail });
        }
    });
    st.borrow_mut().active_prefetch_abort = Some(handle.abort_handle());
}

async fn download_into_buffer(
    sources: crate::sources::SourceClient,
    urls: Vec<String>,
    sb: Arc<StreamBuffer>,
    allow_cache: bool,
    cache: DiskCache,
    track_key: String,
    ext: String,
    wf_gen_arc: Arc<AtomicU64>,
    wf_gen: u64,
) {
    if urls.is_empty() {
        sb.fail("Нет доступных ссылок на аудиопоток".to_string());
        return;
    }
    let mut last_err = String::from("Ошибка подключения к аудиосерверу");
    let mut completed = false;
    let per_url_timeout = if urls.len() > 1 {
        Duration::from_secs(7)
    } else {
        Duration::from_secs(10)
    };
    for url in &urls {
        if sb.is_cancelled() {
            return;
        }
        let mut resp = match tokio::time::timeout(per_url_timeout, sources.media_http().get(url).send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                last_err = format!("Ошибка сети: {}", e);
                continue;
            }
            Err(_) => {
                last_err = "Таймаут подключения к аудиосерверу".to_string();
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = format!("Источник вернул HTTP {}", resp.status());
            continue;
        }
        sources.record_warm_cdn_host(url);
        sb.set_total_len(resp.content_length());
        let mut stream_err: Option<String> = None;
        loop {
            if sb.is_cancelled() {
                return;
            }
            match tokio::time::timeout(Duration::from_secs(12), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => sb.push(&chunk),
                Ok(Ok(None)) => {
                    sb.finish();
                    completed = true;
                    break;
                }
                Ok(Err(e)) => {
                    stream_err = Some(format!("Обрыв потока: {}", e));
                    break;
                }
                Err(_) => {
                    stream_err = Some("Таймаут загрузки аудиопотока (12 с)".to_string());
                    break;
                }
            }
        }
        if completed {
            break;
        }
        if let Some(err) = stream_err {
            if sb.len() == 0 {
                last_err = err;
                continue;
            }
            sb.fail(err);
            return;
        }
    }
    if !completed {
        sb.fail(last_err);
        return;
    }
    if let Some(all_bytes) = sb.take_bytes_if_complete() {
        let wf_bytes = Arc::clone(&all_bytes);
        let wf_key = track_key.clone();
        let wf_ext = ext.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some((peaks_48, dur)) =
                audio::compute_bytes_waveform(wf_bytes, &wf_ext, Some((&wf_gen_arc, wf_gen)))
            {
                push_ui_event(UiEvent::WaveformResult {
                    track_key: wf_key,
                    peaks_48,
                    dur,
                });
            }
        });
        if allow_cache {
            let tmp = cache.temp_audio_path(&track_key, &ext);
            let final_p = cache.audio_path(&track_key, &ext);
            let save_bytes = all_bytes;
            let _ = tokio::task::spawn_blocking(move || {
                if fs::write(&tmp, save_bytes.as_slice()).is_ok() {
                    if atomic_replace_file(&tmp, &final_p) {
                        push_ui_event(UiEvent::CacheCommit {
                            key: track_key,
                            path: final_p,
                            codec: ext,
                            bitrate_kbps: 0,
                        });
                    } else {
                        let _ = fs::remove_file(&tmp);
                    }
                }
            })
            .await;
        }
    }
}

pub fn trigger_fck_refresh(st: &Rc<RefCell<AppState>>, ui: &MainWindow) {
    let (req_gen, client, rt) = {
        let mut s = st.borrow_mut();
        let req_gen = s.fck_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.fck_busy = true;
        s.fck_status = "Загрузка списка FckCensor…".to_string();
        s.dirty.settings = true;
        (req_gen, s.sources.clone(), Arc::clone(&s.rt))
    };
    st.borrow().refresh_ui(ui);
    rt.spawn(async move {
        let res = client.refresh_fck().await;
        push_ui_event(UiEvent::FckResult { req_gen, res });
    });
}

pub fn trigger_search(st: &Rc<RefCell<AppState>>, ui: &MainWindow, query: &str) {
    let q = query.trim().to_string();
    if q.is_empty() {
        let mut s = st.borrow_mut();
        s.search_gen.fetch_add(1, Ordering::SeqCst);
        s.searching = false;
        s.search_error.clear();
        s.search_result_keys.clear();
        s.dirty.search = true;
        s.refresh_ui(ui);
        return;
    }

    let q_norm = normalize_text(&q);
    let (req_gen, local_matches, client, rt, neg_cached) = {
        let mut s = st.borrow_mut();
        let req_gen = s.search_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.searching = true;
        s.search_error.clear();
        s.dirty.search = true;
        let neg = s.db.is_negative_cached(&q_norm);
        let ql = q.to_lowercase();
        let local_matches: Vec<Track> = s
            .tracks
            .values()
            .filter(|t| !t.disliked)
            .filter(|t| {
                t.title.to_lowercase().contains(&ql)
                    || t.artist.to_lowercase().contains(&ql)
                    || t.genre.to_lowercase().contains(&ql)
            })
            .cloned()
            .collect();
        (req_gen, local_matches, s.sources.clone(), Arc::clone(&s.rt), neg)
    };
    st.borrow().refresh_ui(ui);

    if neg_cached && local_matches.is_empty() {
        let mut s = st.borrow_mut();
        s.searching = false;
        s.search_result_keys.clear();
        s.dirty.search = true;
        s.refresh_ui(ui);
        return;
    }

    rt.spawn(async move {
        let res = client.search(&q, local_matches).await;
        push_ui_event(UiEvent::SearchResult {
            req_gen,
            query: q,
            res,
        });
    });
}

pub fn trigger_local_scan(st: &Rc<RefCell<AppState>>) {
    let (mut folders, cache, rt) = {
        let s = st.borrow();
        let mut f: Vec<PathBuf> = s.db.local_folders().into_iter().map(PathBuf::from).collect();
        if let Some(def) = default_music_folder() {
            if !f.contains(&def) {
                f.push(def);
            }
        }
        (f, s.cache.clone(), Arc::clone(&s.rt))
    };
    folders.retain(|p| p.exists());
    rt.spawn_blocking(move || {
        let scan = scan_local_folders_checked(&folders, &cache);
        push_ui_event(UiEvent::LocalScanDone(scan));
    });
}

pub fn trigger_auth_verify(st: &Rc<RefCell<AppState>>, token: String, save_on_ok: bool) {
    let (sources, rt, req_gen) = {
        let s = st.borrow();
        let req_gen = s.auth_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (s.sources.clone(), Arc::clone(&s.rt), req_gen)
    };
    rt.spawn(async move {
        let res = sources.verify_yandex_token(&token).await;
        push_ui_event(UiEvent::AuthResult(AuthResultMsg {
            req_gen,
            token,
            origin: AuthResultOrigin::Gate { save_on_ok },
            res,
        }));
    });
}
