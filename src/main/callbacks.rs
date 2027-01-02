use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::winit_030::winit::window::ResizeDirection;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, SharedString, Timer};

use crate::audio::{self, AudioCmd};
use crate::catalog::{fetch_album_page, fetch_artist_page, AlbumPageData, ArtistPageData};
use crate::hotkeys::{
    load_saved_hotkey, sanitize_token, save_genius_token, save_hotkey, save_setting,
    GlobalHotkeyManager, HotkeyAction, HotkeyRecordEvent, HotkeyRecorder,
};
use crate::local::{default_music_folder, ensure_default_music_folder};
use crate::models::{artist_names_norm, parse_playlist_backup_json, Track};
use crate::{MainWindow, Theme};

use super::images::load_fullres_photo_async;
use super::lyrics_sync::trigger_lyrics_fetch;
use super::playback::{start_playing_track, trigger_fck_refresh, trigger_local_scan, trigger_search};
use super::state::{
    push_ui_event, AppState, AuthResultMsg, AuthResultOrigin, PhotoEntry, PlaybackContext, UiEvent,
};
use super::ui_sync::{release_ui_memory_for_tray, show_toast};
use super::wave::trigger_wave_fetch;
use super::win32::{
    begin_resize_drag, copy_text_to_clipboard, is_alt_f4_pressed,
    open_folder_in_shell, open_html_guide_in_browser, pick_open_playlist_file,
    pick_save_playlist_file, read_text_from_clipboard, restore_frameless_for_drag,
    toggle_frameless_maximize, trim_process_memory, winit_hwnd_ptr, GENIUS_GUIDE_HTML,
    OAUTH_GUIDE_HTML,
};

fn show_photo_at(st: &Rc<RefCell<AppState>>, ui: &MainWindow, idx: usize) {
    let to_load = {
        let mut s = st.borrow_mut();
        let len = s.photo_viewer.entries.len();
        if len == 0 {
            return;
        }
        let i = idx % len;
        s.photo_viewer.index = i;
        s.photo_viewer.open = true;
        let photo_gen = s.photo_viewer.photo_gen.wrapping_add(1);
        s.photo_viewer.photo_gen = photo_gen;
        s.photo_viewer.photo_gen_atomic.store(photo_gen, Ordering::SeqCst);
        let entry = s.photo_viewer.entries[i].clone();
        if let Some(cached) = s.photo_viewer.cache.get(&entry.key).cloned() {
            s.photo_viewer.current_image = Some(cached);
            s.photo_viewer.loading = false;
            (None, photo_gen, Vec::new())
        } else {
            s.photo_viewer.current_image = None;
            s.photo_viewer.loading = true;
            let mut adjacent = Vec::new();
            if len > 1 {
                let prev_e = s.photo_viewer.entries[(i + len - 1) % len].clone();
                let prev_key = prev_e.key.clone();
                if !s.photo_viewer.cache.contains_key(&prev_key) {
                    adjacent.push(prev_e);
                }
                let next_e = s.photo_viewer.entries[(i + 1) % len].clone();
                if next_e.key != prev_key && !s.photo_viewer.cache.contains_key(&next_e.key) {
                    adjacent.push(next_e);
                }
            }
            (Some(entry), photo_gen, adjacent)
        }
    };
    st.borrow().sync_photo_viewer_ui(ui);
    let s = st.borrow();
    if let Some(entry) = to_load.0 {
        load_fullres_photo_async(&s, entry, to_load.1);
    }
    for adj in to_load.2 {
        load_fullres_photo_async(&s, adj, to_load.1);
    }
}

fn current_hwnd_owner(ui: &MainWindow) -> isize {
    let mut owner = 0isize;
    ui.window().with_winit_window(|ww| {
        if let Some(hp) = winit_hwnd_ptr(ww) {
            owner = hp as isize;
        }
    });
    owner
}

fn toggle_like_for_key(
    st: &Rc<RefCell<AppState>>,
    ui: &MainWindow,
    tt: &Timer,
    key: &str,
    from_current: bool,
) {
    let mut ya_fav: Option<(String, bool)> = None;
    let toast_msg: Option<&'static str>;
    {
        let mut s = st.borrow_mut();
        let on_saved = s.active_page == 3;
        let next_ord = s.db.next_like_order();
        let now_ts = crate::db::now_unix();
        let (new_liked, artist, genre, was_disliked, is_ya, sid) = {
            let Some(t) = s.tracks.get_mut(key) else { return };
            let nl = !t.liked;
            let wd = t.disliked;
            t.liked = nl;
            if nl {
                t.disliked = false;
            }
            (
                nl,
                t.artist.clone(),
                t.genre.clone(),
                wd,
                t.source == "yandex" && !t.source_id.is_empty(),
                t.source_id.clone(),
            )
        };
        if new_liked {
            s.saved_session_pinned.remove(key);
            s.like_order.insert(key.to_string(), (0, next_ord, now_ts));
            toast_msg = Some("Добавлено в «Сохранённое»");
        } else {
            if on_saved {
                let ord = s.like_order.get(key).copied().unwrap_or((0, 0, now_ts));
                s.saved_session_pinned.insert(key.to_string(), ord);
            }
            s.like_order.remove(key);
            toast_msg = Some("Убрано из «Сохранённого»");
        }
        if new_liked {
            let _ = s.db.set_like_ordered(key, &artist, &genre, next_ord, 0, true);
            s.wave_session_disliked_keys.remove(key);
            s.invalidate_taste_cache();
            s.record_wave_session_like(&artist, &genre);
        } else {
            let _ = s.db.set_like(key, &artist, &genre, false);
            s.invalidate_taste_cache();
        }
        if was_disliked && new_liked {
            let _ = s.db.set_dislike(key, &artist, &genre, false);
        }
        if is_ya {
            ya_fav = Some((sid, new_liked));
        }
        s.dirty.saved = true;
        s.dirty.current = true;
        s.dirty.queue = true;
        s.dirty.catalog = true;
        s.dirty.search = true;
        s.dirty.history = true;
        s.dirty.local = true;
        s.dirty.disliked = true;
        let _ = from_current;
    }
    if let Some((sid, liked)) = ya_fav {
        let s = st.borrow();
        let src = s.sources.clone();
        let rt = Arc::clone(&s.rt);
        let cat = s.active_wave_id.clone();
        let tk = key.to_string();
        rt.spawn(async move {
            if liked {
                src.send_rotor_feedback(&cat, "like", Some(&tk), Some(&sid), None, None).await;
            }
        });
    }
    st.borrow().refresh_ui(ui);
    st.borrow_mut().dirty.clear();
    if let Some(m) = toast_msg {
        show_toast(ui, tt, m, false);
    }
}

fn dislike_for_key(st: &Rc<RefCell<AppState>>, ui: &MainWindow, tt: &Timer, key: &str) {
    let (next_key, was_current, ya_sid, tk_copy, aid_copy, cat_copy) = {
        let mut s = st.borrow_mut();
        let Some(t) = s.tracks.get_mut(key) else { return };
        let artist = t.artist.clone();
        let genre = t.genre.clone();
        let sid = t.source_id.clone();
        let aid = t.album_id.clone();
        let is_ya = t.source == "yandex" && !sid.is_empty();
        let was_liked = t.liked;
        t.disliked = true;
        t.liked = false;
        s.saved_session_pinned.remove(key);
        s.like_order.remove(key);
        let _ = s.db.set_dislike(key, &artist, &genre, true);
        if was_liked {
            let _ = s.db.set_like(key, &artist, &genre, false);
        }
        let sim_neighbors = s.db.similar_neighbors_for_key(key);
        s.remove_from_wave(key, None, Some(&sim_neighbors));
        s.record_wave_session_dislike(key, &artist, &genre);
        let was_cur = s.current_key.as_deref() == Some(key);
        let next_k = if was_cur { s.next_track_key() } else { None };
        s.last_disliked = Some((key.to_string(), next_k.clone()));
        s.dirty.disliked = true;
        s.dirty.saved = true;
        s.dirty.queue = true;
        s.dirty.current = true;
        s.dirty.catalog = true;
        s.dirty.search = true;
        s.dirty.history = true;
        s.dirty.local = true;
        (
            next_k,
            was_cur,
            is_ya.then_some(sid),
            key.to_string(),
            aid,
            s.active_wave_id.clone(),
        )
    };
    if let Some(sid) = ya_sid {
        let s = st.borrow();
        let src = s.sources.clone();
        let db_path = s.db.path().to_path_buf();
        let rt = Arc::clone(&s.rt);
        rt.spawn(async move {
            let fb_fut = src.send_rotor_feedback(&cat_copy, "dislike", Some(&tk_copy), Some(&sid), Some(&aid_copy), None);
            let sim_fut = src.fetch_track_similar_keys(&sid);
            let (_, nkeys) = tokio::join!(fb_fut, sim_fut);
            if !nkeys.is_empty() {
                let tk_db = tk_copy.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(bg_db) = crate::db::Database::open_bg(&db_path) {
                        bg_db.save_similar_edges(&tk_db, &nkeys);
                    }
                })
                .await;
                push_ui_event(UiEvent::SimilarEdgesSaved);
            }
        });
    }
    show_toast(ui, tt, "Исключено из рекомендаций", true);
    if was_current {
        if let Some(nk) = next_key {
            start_playing_track(st, ui, tt, nk, false, false);
        } else {
            trigger_wave_fetch(st, ui, true, false);
        }
    } else {
        st.borrow().refresh_ui(ui);
        st.borrow_mut().dirty.clear();
    }
}

pub fn wire_callbacks(
    ui: &MainWindow,
    state: &Rc<RefCell<AppState>>,
    toast_timer: &Rc<Timer>,
    search_debounce: &Rc<Timer>,
    hotkey_mgr: &Rc<GlobalHotkeyManager>,
    progress_timer: &Rc<Timer>,
    karaoke_timer: &Rc<Timer>,
    tray_trim_timer: &Rc<Timer>,
    pump_interval_ms: &Rc<std::cell::Cell<u64>>,
    restart_pump: &Rc<std::cell::RefCell<Option<Rc<dyn Fn(u64)>>>>,
) {
    let hotkey_recorder: Rc<RefCell<Option<(String, HotkeyRecorder)>>> = Rc::new(RefCell::new(None));
    let record_timer: Rc<Timer> = Rc::new(Timer::default());

    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_navigate(move |page| {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.navigate_to(page);
            if page == 6 {
                s.ensure_theme_previews_loaded(&w);
                s.output_devices = audio::list_output_devices();
            }
            s.ensure_covers_loaded();
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_nav_back(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if s.nav_index > 0 {
                if s.active_page == 3 && s.nav_history[s.nav_index - 1] != 3 {
                    s.saved_session_pinned.clear();
                }
                s.nav_index -= 1;
                let ap = s.nav_history[s.nav_index];
                s.active_page = ap;
                s.mark_page_dirty(ap);
                if s.active_page == 6 {
                    s.ensure_theme_previews_loaded(&w);
                    s.output_devices = audio::list_output_devices();
                }
                s.ensure_covers_loaded();
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_nav_forward(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if s.nav_index + 1 < s.nav_history.len() {
                if s.active_page == 3 && s.nav_history[s.nav_index + 1] != 3 {
                    s.saved_session_pinned.clear();
                }
                s.nav_index += 1;
                let ap = s.nav_history[s.nav_index];
                s.active_page = ap;
                s.mark_page_dirty(ap);
                if s.active_page == 6 {
                    s.ensure_theme_previews_loaded(&w);
                    s.output_devices = audio::list_output_devices();
                }
                s.ensure_covers_loaded();
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_pause(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let action = {
                let mut s = st.borrow_mut();
                if s.current_key.is_none() {
                    s.wave_keys.first().cloned()
                } else if s.is_playing {
                    s.is_playing = false;
                    s.pause_play_clock();
                    s.audio.send(AudioCmd::Pause);
                    let pos_ms = s.audio.position_ms();
                    if let Some(m) = &mut s.media {
                        m.update_playback(false, pos_ms);
                    }
                    s.dirty.current = true;
                    None
                } else if !s.audio.has_loaded_track() && !s.is_buffering {
                    s.current_key.clone()
                } else {
                    s.is_playing = true;
                    s.resume_play_clock();
                    s.audio.send(AudioCmd::Resume);
                    let pos_ms = s.audio.position_ms();
                    if let Some(m) = &mut s.media {
                        m.update_playback(true, pos_ms);
                    }
                    s.dirty.current = true;
                    None
                }
            };
            if let Some(k) = action {
                start_playing_track(&st, &w, &tt, k, false, false);
            } else {
                st.borrow().refresh_ui(&w);
                st.borrow_mut().dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_next_track(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let next_k = st.borrow().next_track_key();
            if let Some(nk) = next_k {
                start_playing_track(&st, &w, &tt, nk, false, true);
            } else if st.borrow().uses_wave_queue(st.borrow().active_playlist_keys().len()) {
                {
                    let mut s = st.borrow_mut();
                    let cur = s.current_key.clone();
                    s.wave_page = s.wave_page.wrapping_add(1).max(1);
                    s.wave_fetched_keys.clear();
                    s.wave_fetched_order.clear();
                    s.wave_topup_attempts = 0;
                    s.wave_played_keys.clear();
                    s.wave_played_pairs.clear();
                    if let Some(c) = cur {
                        s.wave_played_keys.insert(c);
                    }
                }
                trigger_wave_fetch(&st, &w, true, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_prev_track(move || {
            let Some(w) = ui_w.upgrade() else { return };
            if st.borrow().audio.position_ms() > 3500 {
                st.borrow().audio.send(AudioCmd::SeekMs(0));
                st.borrow().sync_lyrics_models(&w, false);
                return;
            }
            let prev_k = st.borrow().prev_track_key();
            if let Some(pk) = prev_k {
                start_playing_track(&st, &w, &tt, pk, false, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_shuffle(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.is_shuffle = !s.is_shuffle;
            s.dirty.current = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_repeat(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.is_repeat = !s.is_repeat;
            s.dirty.current = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_toggle_like_current(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let cur = st.borrow().current_key.clone();
            if let Some(k) = cur {
                toggle_like_for_key(&st, &w, &tt, &k, true);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_dislike_current(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let cur = st.borrow().current_key.clone();
            if let Some(k) = cur {
                dislike_for_key(&st, &w, &tt, &k);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_toggle_like_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            toggle_like_for_key(&st, &w, &tt, key.as_str(), false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_dislike_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            dislike_for_key(&st, &w, &tt, key.as_str());
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_toast_undo(move || {
            let Some(w) = ui_w.upgrade() else { return };
            w.set_toast_visible(false);
            let blocked_undo = st.borrow_mut().last_blocked_artist.take();
            if let Some((artist_name, _)) = blocked_undo {
                let mut s = st.borrow_mut();
                let _ = s.db.unblock_artist(&artist_name);
                s.invalidate_taste_cache();
                s.dirty.disliked = true;
                s.dirty.queue = true;
                s.dirty.current = true;
                s.dirty.saved = true;
                s.dirty.search = true;
                s.dirty.history = true;
                s.dirty.local = true;
                s.dirty.catalog = true;
                s.refresh_ui(&w);
                s.dirty.clear();
                return;
            }
            let disliked_undo = st.borrow_mut().last_disliked.take();
            if let Some((k, _)) = disliked_undo {
                let mut s = st.borrow_mut();
                if let Some(t) = s.tracks.get_mut(&k) {
                    let artist = t.artist.clone();
                    let genre = t.genre.clone();
                    t.disliked = false;
                    let _ = s.db.set_dislike(&k, &artist, &genre, false);
                }
                s.wave_session_disliked_keys.remove(&k);
                s.invalidate_taste_cache();
                s.dirty.disliked = true;
                s.dirty.queue = true;
                s.dirty.current = true;
                s.dirty.saved = true;
                s.dirty.search = true;
                s.dirty.history = true;
                s.dirty.local = true;
                s.dirty.catalog = true;
                s.refresh_ui(&w);
                s.dirty.clear();
                show_toast(&w, &tt, "Трек возвращён", false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_toast_dismiss(move || {
            if let Some(w) = ui_w.upgrade() {
                w.set_toast_visible(false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_open_track_lyrics(move |key, mode| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let tr_opt = st.borrow().tracks.get(&k).cloned();
            if let Some(tr) = tr_opt {
                let is_cur = st.borrow().current_key.as_deref() == Some(k.as_str());
                if is_cur {
                    st.borrow_mut().clear_lyrics_preview_state();
                    trigger_lyrics_fetch(&st, &tr, false);
                } else {
                    trigger_lyrics_fetch(&st, &tr, true);
                }
                st.borrow_mut().dirty.lyrics = true;
                st.borrow().refresh_ui(&w);
                st.borrow_mut().dirty.clear();
                let fs_mode = if mode == 1 { 1 } else { 2 };
                w.set_fullscreen_mode(fs_mode);
                w.set_fullscreen_open(true);
            } else {
                show_toast(&w, &tt, "Трек не найден", false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_clear_lyrics_preview(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.clear_lyrics_preview_state();
            s.dirty.lyrics = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_lyrics_preview(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let key = st.borrow().preview_lyrics_track_key.clone();
            if let Some(k) = key {
                st.borrow_mut().clear_lyrics_preview_state();
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_copy_track_text(move |text| {
            if let Some(w) = ui_w.upgrade() {
                if copy_text_to_clipboard(text.as_str()) {
                    show_toast(&w, &tt, "Скопировано в буфер обмена", false);
                }
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_restore_disliked(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let mut s = st.borrow_mut();
            if let Some(t) = s.tracks.get_mut(&k) {
                let artist = t.artist.clone();
                let genre = t.genre.clone();
                t.disliked = false;
                let _ = s.db.set_dislike(&k, &artist, &genre, false);
            }
            s.wave_session_disliked_keys.remove(&k);
            s.invalidate_taste_cache();
            s.dirty.disliked = true;
            s.dirty.queue = true;
            s.dirty.current = true;
            s.dirty.saved = true;
            s.dirty.search = true;
            s.dirty.history = true;
            s.dirty.local = true;
            s.dirty.catalog = true;
            s.refresh_ui(&w);
            s.dirty.clear();
            show_toast(&w, &tt, "Трек возвращён в волну", false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_unblock_artist(move |artist_name| {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let _ = s.db.unblock_artist(artist_name.as_str());
            s.invalidate_taste_cache();
            s.dirty.disliked = true;
            s.dirty.queue = true;
            s.refresh_ui(&w);
            s.dirty.clear();
            show_toast(&w, &tt, "Исполнитель разблокирован", false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_block_track_artist(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let (next_k, was_cur, artist_name, dislike_fb, enrich_aid) = {
                let mut s = st.borrow_mut();
                let Some(tr) = s.tracks.get(&k).cloned() else { return };
                let primary = tr
                    .artist
                    .split([',', ';', '&'])
                    .next()
                    .unwrap_or(&tr.artist)
                    .trim()
                    .to_string();
                let _ = s.db.block_artist_with_id(&primary, &tr.artist_id);
                s.db.delete_wave_cat_cache_all();
                s.wave_cat_cache.clear();
                s.invalidate_taste_cache();
                s.remove_from_wave(&k, Some(&primary), None);
                let was_c = s
                    .current_track()
                    .map(|t| {
                        artist_names_norm(&t.artist)
                            .iter()
                            .any(|n| artist_names_norm(&primary).contains(n))
                    })
                    .unwrap_or(false);
                let nk = if was_c { s.next_track_key() } else { None };
                s.last_blocked_artist = Some((primary.clone(), nk.clone()));
                s.dirty.disliked = true;
                s.dirty.queue = true;
                s.dirty.search = true;
                let dfb = (tr.source == "yandex" && !tr.source_id.is_empty())
                    .then(|| (s.active_wave_id.clone(), tr.key.clone(), tr.source_id.clone(), tr.album_id.clone(), s.sources.clone(), Arc::clone(&s.rt)));
                let aid = (!tr.artist_id.is_empty()).then(|| (tr.artist_id.clone(), s.db.path().to_path_buf(), s.sources.clone(), Arc::clone(&s.rt)));
                (nk, was_c, primary, dfb, aid)
            };
            if let Some((cat, tk, sid, aid, src, rt)) = dislike_fb {
                rt.spawn(async move {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(4),
                        src.send_rotor_feedback(&cat, "dislike", Some(&tk), Some(&sid), Some(&aid), None),
                    )
                    .await;
                });
            }
            if let Some((aid, db_path, src, rt)) = enrich_aid {
                rt.spawn(async move {
                    let (aedges, ameta) = src.enrich_artist_similar_edges(&aid).await;
                    if !aedges.is_empty() || !ameta.is_empty() {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(bg_db) = crate::db::Database::open_bg(&db_path) {
                                bg_db.save_artist_similar_edges_batch(&aedges);
                                bg_db.save_artist_meta_batch(&ameta);
                            }
                        })
                        .await;
                        push_ui_event(UiEvent::SimilarEdgesSaved);
                    }
                });
            }
            show_toast(&w, &tt, &format!("Скрыт исполнитель: {}", artist_name), true);
            if was_cur {
                if let Some(n) = next_k {
                    start_playing_track(&st, &w, &tt, n, false, false);
                } else {
                    trigger_wave_fetch(&st, &w, true, false);
                }
            } else {
                st.borrow().refresh_ui(&w);
                st.borrow_mut().dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.playback_ctx = match s.active_page {
                    2 => {
                        if w.get_history_tab() == 1 {
                            s.history_playlist_keys = s.db.recent_search_played_keys(100);
                            PlaybackContext::HistorySearch
                        } else {
                            s.history_playlist_keys = s.db.recent_listened_keys(100);
                            PlaybackContext::HistoryListened
                        }
                    }
                    3 => PlaybackContext::Saved,
                    5 => PlaybackContext::Search,
                    9 => PlaybackContext::Local,
                    _ => s.playback_ctx,
                };
            }
            start_playing_track(&st, &w, &tt, key.to_string(), false, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_track_from_search(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.playback_ctx = PlaybackContext::Search;
                let q = s.search_query.clone();
                if !q.trim().is_empty() {
                    s.db.record_search_query(&q);
                }
            }
            start_playing_track(&st, &w, &tt, key.to_string(), true, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_open_artist(move |artist_name, artist_id| {
            let Some(w) = ui_w.upgrade() else { return };
            let name = artist_name.trim().to_string();
            let id = artist_id.trim().to_string();
            if name.is_empty() && id.is_empty() {
                return;
            }
            let (req_gen, client, rt) = {
                let mut s = st.borrow_mut();
                let req_gen = s.artist_gen.fetch_add(1, Ordering::SeqCst) + 1;
                s.artist_loading = true;
                s.artist_error.clear();
                s.artist_page = ArtistPageData {
                    artist_id: id.clone(),
                    name: name.clone(),
                    ..Default::default()
                };
                s.navigate_to(7);
                s.dirty.catalog = true;
                s.refresh_ui(&w);
                s.dirty.clear();
                (req_gen, s.sources.clone(), Arc::clone(&s.rt))
            };
            rt.spawn(async move {
                let res = tokio::time::timeout(
                    std::time::Duration::from_secs(12),
                    fetch_artist_page(&client, &name, &id),
                )
                .await
                .unwrap_or_else(|_| Err("Таймаут загрузки страницы исполнителя".to_string()));
                push_ui_event(UiEvent::ArtistResult { req_gen, res });
            });
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_open_album(move |album_id, title, artist| {
            let Some(w) = ui_w.upgrade() else { return };
            let id = album_id.trim().to_string();
            let t = title.trim().to_string();
            let a = artist.trim().to_string();
            let (req_gen, client, rt) = {
                let mut s = st.borrow_mut();
                let req_gen = s.album_gen.fetch_add(1, Ordering::SeqCst) + 1;
                s.album_loading = true;
                s.album_error.clear();
                s.album_page = AlbumPageData {
                    album_id: id.clone(),
                    title: t.clone(),
                    artist: a.clone(),
                    ..Default::default()
                };
                s.navigate_to(8);
                s.dirty.catalog = true;
                s.refresh_ui(&w);
                s.dirty.clear();
                (req_gen, s.sources.clone(), Arc::clone(&s.rt))
            };
            rt.spawn(async move {
                let res = match tokio::time::timeout(
                    Duration::from_secs(12),
                    fetch_album_page(&client, &id, &t, &a),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => Err("Таймаут загрузки альбома (12 с)".to_string()),
                };
                push_ui_event(UiEvent::AlbumResult { req_gen, res });
            });
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_catalog_track(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.playback_ctx = if s.active_page == 8 {
                    PlaybackContext::Album
                } else {
                    PlaybackContext::Artist
                };
            }
            start_playing_track(&st, &w, &tt, key.to_string(), false, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_seek(move |frac| {
            let Some(w) = ui_w.upgrade() else { return };
            let f = frac.clamp(0.0, 1.0);
            let s = st.borrow();
            if let Some(cur) = s.current_track() {
                let ms = ((cur.duration_secs.max(1) as f64) * 1000.0 * f as f64) as u64;
                s.audio.send(AudioCmd::SeekMs(ms));
                s.last_ui_progress.set(f);
                w.set_progress(f);
                w.set_current_time(SharedString::from(crate::models::format_time((ms / 1000) as i32)));
                s.reset_karaoke_caches();
                s.sync_lyrics_models(&w, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_seek_ms(move |ms| {
            let Some(w) = ui_w.upgrade() else { return };
            let target_ms = ms.max(0) as u64;
            let s = st.borrow();
            s.audio.send(AudioCmd::SeekMs(target_ms));
            if let Some(cur) = s.current_track() {
                let dur_ms = (cur.duration_secs.max(1) as u64) * 1000;
                let frac = (target_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
                s.last_ui_progress.set(frac);
                w.set_progress(frac);
                w.set_current_time(SharedString::from(crate::models::format_time((target_ms / 1000) as i32)));
            }
            s.reset_karaoke_caches();
            s.sync_lyrics_models(&w, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_set_volume(move |v| {
            let Some(w) = ui_w.upgrade() else { return };
            let clamped = v.clamp(0.0, 1.0);
            let mut s = st.borrow_mut();
            s.volume = clamped;
            if clamped > 0.001 && s.is_muted {
                s.is_muted = false;
            }
            s.audio.send(AudioCmd::SetVolume(if s.is_muted { 0.0 } else { clamped }));
            s.db.set_setting("volume", &format!("{:.3}", clamped));
            w.set_volume(clamped);
            w.set_is_muted(s.is_muted);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_mute(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.is_muted = !s.is_muted;
            s.audio.send(AudioCmd::SetVolume(if s.is_muted { 0.0 } else { s.volume }));
            w.set_is_muted(s.is_muted);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_select_output_device(move |dev| {
            let Some(w) = ui_w.upgrade() else { return };
            let name = dev.trim().to_string();
            let mut s = st.borrow_mut();
            s.active_output_device = name.clone();
            s.db.set_setting("output_device", &name);
            let cmd_dev = (!name.is_empty()).then_some(name.clone());
            s.audio.send(AudioCmd::SetOutputDevice(cmd_dev));
            s.sync_output_devices_ui(&w);
            let label = if name.is_empty() {
                "Устройство вывода: по умолчанию".to_string()
            } else {
                format!("Вывод звука: {}", name)
            };
            show_toast(&w, &tt, &label, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_refresh_output_devices(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.output_devices = audio::list_output_devices();
            s.sync_output_devices_ui(&w);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let sd = Rc::clone(search_debounce);
        ui.on_search_changed(move |q| {
            let query = q.to_string();
            st.borrow_mut().search_query = query.clone();
            let st2 = Rc::clone(&st);
            let uw2 = ui_w.clone();
            sd.start(slint::TimerMode::SingleShot, Duration::from_millis(320), move || {
                if let Some(w) = uw2.upgrade() {
                    trigger_search(&st2, &w, &query);
                }
            });
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_search_submitted(move |q| {
            let Some(w) = ui_w.upgrade() else { return };
            let query = q.to_string();
            {
                let mut s = st.borrow_mut();
                s.search_query = query.clone();
                if !query.trim().is_empty() {
                    s.db.record_search_query(&query);
                }
            }
            trigger_search(&st, &w, &query);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_clear_search_history(move || {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.db.clear_search_history();
                s.history_playlist_keys.clear();
                if s.is_history_locked_ctx() {
                    s.playback_ctx = PlaybackContext::Wave;
                }
                s.invalidate_taste_cache();
                s.dirty.history = true;
                s.dirty.queue = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
            show_toast(&w, &tt, "История поиска очищена", false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_refresh_wave(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let now_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            {
                let mut s = st.borrow_mut();
                let cur = s.current_key.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.wave_session_seed = now_nanos ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9));
                s.wave_page = 1;
                s.wave_fetched_keys.clear();
                s.wave_fetched_order.clear();
                s.wave_played_keys.clear();
                s.wave_played_pairs.clear();
                if let Some(c) = cur {
                    s.wave_played_keys.insert(c);
                }
                s.wave_topup_attempts = 0;
            }
            if st.borrow().active_wave_id == "forgotten" {
                let next_k = {
                    let mut s = st.borrow_mut();
                    s.rebuild_wave_ranking();
                    s.wave_keys.first().cloned()
                };
                if let Some(k) = next_k {
                    start_playing_track(&st, &w, &tt, k, false, false);
                }
            } else {
                trigger_wave_fetch(&st, &w, true, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_select_wave_category(move |id, title| {
            let Some(w) = ui_w.upgrade() else { return };
            let cid = id.to_string();
            let ctitle = title.to_string();
            let now_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let (instant_key, need_bg_refill) = {
                let mut s = st.borrow_mut();
                s.save_active_wave_cache();
                let prev_cur = s.current_key.clone();
                s.active_wave_id = cid.clone();
                s.active_wave_title = ctitle.clone();
                s.db.set_setting("active_wave_id", &cid);
                s.db.set_setting("active_wave_title", &ctitle);
                s.playback_ctx = PlaybackContext::Wave;
                s.wave_session_seed = now_nanos ^ ((std::process::id() as u64).wrapping_mul(0x517C_C1B7));
                s.wave_page = 1;
                s.wave_topup_attempts = 0;
                if cid == "forgotten" {
                    s.wave_fetched_keys.clear();
                    s.wave_fetched_order.clear();
                    s.rebuild_wave_ranking();
                    s.dirty.queue = true;
                    s.dirty.current = true;
                    let nk = s
                        .wave_keys
                        .iter()
                        .find(|k| prev_cur.as_deref() != Some(k.as_str()) && !s.wave_played_keys.contains(*k))
                        .or_else(|| s.wave_keys.iter().find(|k| prev_cur.as_deref() != Some(k.as_str())))
                        .or_else(|| s.wave_keys.first())
                        .cloned();
                    (nk, false)
                } else if s.restore_wave_cache(&cid) {
                    s.rebuild_wave_ranking();
                    s.dirty.queue = true;
                    s.dirty.current = true;
                    let nk = s
                        .wave_keys
                        .iter()
                        .find(|k| prev_cur.as_deref() != Some(k.as_str()) && !s.wave_played_keys.contains(*k))
                        .or_else(|| s.wave_keys.iter().find(|k| prev_cur.as_deref() != Some(k.as_str())))
                        .or_else(|| s.wave_keys.first())
                        .cloned();
                    let need_rf = s.wave_keys.len() < 12;
                    (nk, need_rf)
                } else {
                    s.wave_fetched_keys.clear();
                    s.wave_fetched_order.clear();
                    (None, false)
                }
            };
            if cid == "forgotten" {
                if let Some(k) = instant_key {
                    start_playing_track(&st, &w, &tt, k, false, false);
                } else {
                    st.borrow().refresh_ui(&w);
                    st.borrow_mut().dirty.clear();
                }
            } else if let Some(k) = instant_key {
                start_playing_track(&st, &w, &tt, k, false, false);
                if need_bg_refill {
                    st.borrow_mut().wave_page = 2;
                    trigger_wave_fetch(&st, &w, false, true);
                }
            } else {
                trigger_wave_fetch(&st, &w, true, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_open_track_photo(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                let k = key.to_string();
                let cur_opt = if !k.is_empty() {
                    s.tracks.get(&k).cloned()
                } else {
                    s.current_track().cloned()
                };
                let Some(cur) = cur_opt else { return };
                let (disp, _) = s.sources.display_track(&cur);
                let raw = if !disp.artwork_url.is_empty() {
                    disp.artwork_url.as_str()
                } else {
                    cur.artwork_url.as_str()
                };
                if raw.is_empty() {
                    return;
                }
                let orig = crate::yandex::normalize_cover_uri(raw, "orig");
                let fb = crate::yandex::normalize_cover_uri(raw, "1000x1000");
                let orig = if orig.contains("400x400") || orig.contains("600x600") {
                    orig.replace("400x400", "orig").replace("600x600", "orig")
                } else {
                    orig
                };
                let fb = if fb.contains("400x400") || fb.contains("600x600") {
                    fb.replace("400x400", "1000x1000").replace("600x600", "1000x1000")
                } else {
                    fb
                };
                s.photo_viewer.entries = vec![PhotoEntry {
                    key: format!("trk_{}", cur.key),
                    orig_url: orig,
                    fallback_url: fb,
                }];
                s.photo_viewer.caption = format!("{} — {}", disp.artist, disp.title);
                s.photo_viewer.cache.clear();
            }
            show_photo_at(&st, &w, 0);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_start_track_wave(move |key| {
            let Some(w) = ui_w.upgrade() else { return };
            let k = key.to_string();
            let now_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let (should_play_seed, title_label) = {
                let mut s = st.borrow_mut();
                let Some(tr) = s.tracks.get(&k).cloned() else { return };
                if tr.source != "yandex" || tr.source_id.is_empty() {
                    return;
                }
                let (disp, _) = s.sources.display_track(&tr);
                let seed_id = format!("track:{}", tr.source_id);
                let title_lbl = format!("Волна · {}", disp.title);
                let already_current = s.current_key.as_deref() == Some(k.as_str());
                s.active_wave_id = seed_id;
                s.active_wave_title = title_lbl.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.wave_session_seed = now_nanos ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9));
                s.wave_page = 1;
                s.wave_fetched_keys.clear();
                s.wave_fetched_order.clear();
                s.wave_played_keys.clear();
                s.wave_played_pairs.clear();
                s.wave_topup_attempts = 0;
                s.wave_keys = vec![k.clone()];
                s.mark_wave_played(&k);
                s.dirty.queue = true;
                s.dirty.current = true;
                s.navigate_to(0);
                (!already_current, title_lbl)
            };
            if should_play_seed {
                st.borrow_mut().wave_loading = true;
                start_playing_track(&st, &w, &tt, k, false, false);
                let mut s = st.borrow_mut();
                s.wave_loading = false;
                s.wave_pending_refill = false;
                s.wave_page = 1;
            }
            trigger_wave_fetch(&st, &w, false, false);
            st.borrow_mut().wave_pending_refill = false;
            show_toast(&w, &tt, &format!("Запущена {}", title_label), false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_open_artist_photo(move || {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                let mut entries = Vec::new();
                for (i, orig) in s.artist_page.photo_urls_orig.iter().enumerate() {
                    let fb = s
                        .artist_page
                        .photo_urls_fallback
                        .get(i)
                        .cloned()
                        .unwrap_or_default();
                    entries.push(PhotoEntry {
                        key: format!("art_{}_{}", s.artist_page.artist_id, i),
                        orig_url: orig.clone(),
                        fallback_url: fb,
                    });
                }
                if entries.is_empty() && !s.artist_page.cover_url.is_empty() {
                    entries.push(PhotoEntry {
                        key: format!("art_{}_0", s.artist_page.artist_id),
                        orig_url: s.artist_page.cover_url.clone(),
                        fallback_url: s.artist_page.cover_url.clone(),
                    });
                }
                if entries.is_empty() {
                    return;
                }
                s.photo_viewer.entries = entries;
                s.photo_viewer.caption = s.artist_page.name.clone();
                s.photo_viewer.cache.clear();
            }
            show_photo_at(&st, &w, 0);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_open_album_photo(move || {
            let Some(w) = ui_w.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                let orig = if !s.album_page.artwork_url_orig.is_empty() {
                    s.album_page.artwork_url_orig.clone()
                } else {
                    s.album_page.artwork_url.clone()
                };
                if orig.is_empty() {
                    return;
                }
                let fb = if !s.album_page.artwork_url_hq.is_empty() {
                    s.album_page.artwork_url_hq.clone()
                } else {
                    s.album_page.artwork_url.clone()
                };
                s.photo_viewer.entries = vec![PhotoEntry {
                    key: format!("alb_{}", s.album_page.album_id),
                    orig_url: orig,
                    fallback_url: fb,
                }];
                s.photo_viewer.caption = s.album_page.title.clone();
                s.photo_viewer.cache.clear();
            }
            show_photo_at(&st, &w, 0);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_photo_viewer_prev(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (len, idx) = {
                let s = st.borrow();
                (s.photo_viewer.entries.len(), s.photo_viewer.index)
            };
            if len > 1 {
                show_photo_at(&st, &w, (idx + len - 1) % len);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_photo_viewer_next(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (len, idx) = {
                let s = st.borrow();
                (s.photo_viewer.entries.len(), s.photo_viewer.index)
            };
            if len > 1 {
                show_photo_at(&st, &w, (idx + 1) % len);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_photo_viewer_close(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.photo_viewer.open = false;
            s.photo_viewer.loading = false;
            let photo_gen = s.photo_viewer.photo_gen.wrapping_add(1);
            s.photo_viewer.photo_gen = photo_gen;
            s.photo_viewer.photo_gen_atomic.store(photo_gen, Ordering::SeqCst);
            s.photo_viewer.cache.clear();
            s.photo_viewer.cache.shrink_to_fit();
            s.photo_viewer.current_image = None;
            s.photo_viewer.entries.clear();
            s.sync_photo_viewer_ui(&w);
            w.set_photo_viewer_image(slint::Image::default());
        });
    }
    {
        let st = Rc::clone(state);
        ui.on_toggle_ambient_backdrop(move |v| {
            st.borrow().db.set_bool_setting("ambient_backdrop", v);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_reduced_motion(move |v| {
            let Some(w) = ui_w.upgrade() else { return };
            st.borrow().db.set_bool_setting("reduced_motion", v);
            w.global::<Theme>().set_reduced_motion(v);
            st.borrow().sync_lyrics_models(&w, false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_adjust_lyrics_offset(move |delta_ms| {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if delta_ms == 0 {
                s.lyrics_offset_ms = 0;
            } else {
                s.lyrics_offset_ms = (s.lyrics_offset_ms + delta_ms as i64).clamp(-10_000, 10_000);
            }
            if !s.lyrics_offset_pair.is_empty() {
                let k = format!("lyric_offset::{}", s.lyrics_offset_pair);
                s.db.set_setting(&k, &s.lyrics_offset_ms.to_string());
            }
            s.reset_karaoke_caches();
            s.sync_lyrics_models(&w, false);
        });
    }
    {
        let st = Rc::clone(state);
        ui.on_toggle_close_to_tray(move |v| {
            st.borrow().db.set_bool_setting("close_to_tray", v);
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_open_oauth_guide(move || {
            if !open_html_guide_in_browser("oauth-guide.html", OAUTH_GUIDE_HTML) {
                if let Some(w) = ui_w.upgrade() {
                    show_toast(&w, &tt, "Не удалось открыть инструкцию", false);
                }
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_open_genius_guide(move || {
            if !open_html_guide_in_browser("genius-guide.html", GENIUS_GUIDE_HTML) {
                if let Some(w) = ui_w.upgrade() {
                    show_toast(&w, &tt, "Не удалось открыть инструкцию Genius", false);
                }
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_save_genius_token(move |raw| {
            let Some(w) = ui_w.upgrade() else { return };
            let tok = raw.trim().to_string();
            if tok.is_empty() {
                save_genius_token("");
                {
                    let mut s = st.borrow_mut();
                    s.genius_token.clear();
                    s.dirty.settings = true;
                    s.refresh_ui(&w);
                    s.dirty.clear();
                }
                show_toast(&w, &tt, "Genius API токен удалён", false);
                return;
            }
            let (http, rt) = {
                let s = st.borrow();
                (s.sources.http().clone(), Arc::clone(&s.rt))
            };
            show_toast(&w, &tt, "Проверяю Genius API…", false);
            rt.spawn(async move {
                let res = crate::lyrics::verify_genius_token(&http, &tok).await;
                push_ui_event(UiEvent::GeniusCheckResult { token: tok, res });
            });
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_clear_genius_token(move || {
            let Some(w) = ui_w.upgrade() else { return };
            save_genius_token("");
            let mut s = st.borrow_mut();
            s.genius_token.clear();
            s.dirty.settings = true;
            s.refresh_ui(&w);
            s.dirty.clear();
            show_toast(&w, &tt, "Genius API токен очищен", false);
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_auth_submit_token(move |raw| {
            let Some(w) = ui_w.upgrade() else { return };
            let tok = sanitize_token(raw.as_str());
            if tok.is_empty() {
                w.set_auth_error("Вставьте корректный OAuth-токен (y0_...).".into());
                return;
            }
            w.set_auth_checking(true);
            w.set_auth_error("".into());
            super::playback::trigger_auth_verify(&st, tok, true);
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_auth_paste_token(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_auth_token_input(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_auth_retry(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let tok = sanitize_token(w.get_auth_token_input().as_str());
            if tok.is_empty() {
                return;
            }
            w.set_auth_checking(true);
            w.set_auth_error("".into());
            let save_on_ok = tok != st.borrow().yandex_token;
            super::playback::trigger_auth_verify(&st, tok, save_on_ok);
        });
    }
    {
        let ui_w = ui.as_weak();
        let st = Rc::clone(state);
        ui.on_auth_continue_offline(move || {
            let Some(w) = ui_w.upgrade() else { return };
            w.set_auth_gate_open(false);
            let mut s = st.borrow_mut();
            s.navigate_to(9);
            s.mark_all_dirty();
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_paste_saved_search(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_saved_search_query(SharedString::from(txt.as_str()));
                w.invoke_saved_search_changed(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_paste_search(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_search_query(SharedString::from(txt.as_str()));
                w.invoke_search_changed(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_paste_playlist_url(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_playlist_import_url(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_paste_yandex_token(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_yandex_token(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_paste_genius_token(move || {
            if let (Some(w), Some(txt)) = (ui_w.upgrade(), read_text_from_clipboard()) {
                w.set_genius_token(SharedString::from(txt.as_str()));
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_export_playlist(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let owner = current_hwnd_owner(&w);
            let Some(path) = pick_save_playlist_file(owner, "FckYandex-playlist.json") else {
                return;
            };
            let (tracks, disliked_tracks, blocked_artists) = {
                let s = st.borrow();
                let liked: Vec<Track> = s.sorted_liked_tracks().into_iter().cloned().collect();
                let mut disliked: Vec<Track> = s
                    .tracks
                    .values()
                    .filter(|t| t.disliked)
                    .cloned()
                    .collect();
                disliked.sort_by(|a, b| a.title.cmp(&b.title));
                let blocked = s.db.blocked_artists_list();
                (liked, disliked, blocked)
            };
            let payload = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "tracks": tracks,
                "disliked_tracks": disliked_tracks,
                "blocked_artists": blocked_artists,
            });
            match serde_json::to_string_pretty(&payload)
                .map_err(|e| e.to_string())
                .and_then(|s| fs::write(&path, s).map_err(|e| e.to_string()))
            {
                Ok(()) => show_toast(&w, &tt, "Сохранено: треки, дизлайки и блокировки", false),
                Err(e) => show_toast(&w, &tt, &format!("Ошибка сохранения: {}", e), false),
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_import_playlist_file(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let owner = current_hwnd_owner(&w);
            let Some(path) = pick_open_playlist_file(owner) else {
                return;
            };
            const MAX_BACKUP_BYTES: u64 = 25 * 1024 * 1024;
            match fs::metadata(&path) {
                Ok(meta) if meta.len() > MAX_BACKUP_BYTES => {
                    show_toast(&w, &tt, "Файл плейлиста превышает 25 МиБ", false);
                    return;
                }
                Err(e) => {
                    show_toast(&w, &tt, &format!("Не удалось прочитать файл: {}", e), false);
                    return;
                }
                Ok(_) => {}
            }
            let raw = match fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    show_toast(&w, &tt, &format!("Не удалось прочитать файл: {}", e), false);
                    return;
                }
            };
            match parse_playlist_backup_json(&raw) {
                Ok(backup) => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("файл")
                        .to_string();
                    push_ui_event(UiEvent::BackupImportResult(Ok((fname, backup))));
                }
                Err(e) => {
                    show_toast(&w, &tt, &e, false);
                }
            }
            let _ = st;
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_import_playlist(move |raw_url| {
            let Some(w) = ui_w.upgrade() else { return };
            let url = raw_url.trim().to_string();
            if url.is_empty() {
                return;
            }
            w.set_playlist_import_busy(true);
            w.set_playlist_import_status("Загрузка плейлиста…".into());
            let (client, rt) = {
                let s = st.borrow();
                (s.sources.clone(), Arc::clone(&s.rt))
            };
            rt.spawn(async move {
                let res = client.import_playlist(&url).await;
                push_ui_event(UiEvent::PlaylistImportResult(res));
            });
        });
    }
    {
        let st = Rc::clone(state);
        ui.on_save_yandex_token(move |token| {
            let tok = sanitize_token(token.as_str());
            if tok.is_empty() {
                return;
            }
            let (sources, rt, req_gen) = {
                let s = st.borrow();
                let req_gen = s.auth_gen.fetch_add(1, Ordering::SeqCst) + 1;
                (s.sources.clone(), Arc::clone(&s.rt), req_gen)
            };
            rt.spawn(async move {
                let res = sources.verify_yandex_token(&tok).await;
                push_ui_event(UiEvent::AuthResult(AuthResultMsg {
                    req_gen,
                    token: tok,
                    origin: AuthResultOrigin::Settings,
                    res,
                }));
            });
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_fck_enabled(move |v| {
            let Some(w) = ui_w.upgrade() else { return };
            save_setting("fckcensor_enabled", if v { "1" } else { "0" });
            let mut s = st.borrow_mut();
            s.fck_enabled = v;
            s.sources.set_fck_enabled(v);
            s.fck_status = s.sources.fck_status();
            s.dirty.settings = true;
            s.dirty.current = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_refresh_fck_list(move || {
            if let Some(w) = ui_w.upgrade() {
                trigger_fck_refresh(&st, &w);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_clear_cache(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cover_gen.fetch_add(1, Ordering::SeqCst);
            s.prefetch_gen.fetch_add(1, Ordering::SeqCst);
            if let Some(h) = s.active_prefetch_abort.take() {
                h.abort();
            }
            s.prefetched_key = None;
            s.cache.clear_all(&s.db);
            s.images.clear();
            for t in s.tracks.values_mut() {
                t.cached = false;
            }
            s.cache_stats_dirty.set(true);
            s.dirty.cache = true;
            s.dirty.current = true;
            s.refresh_ui(&w);
            s.dirty.clear();
            show_toast(&w, &tt, "Кэш очищен", false);
        });
    }
    {
        let st = Rc::clone(state);
        ui.on_rescan_local_music(move || {
            trigger_local_scan(&st);
        });
    }
    {
        ui.on_open_local_folder(move || {
            if let Some(folder) = ensure_default_music_folder().or_else(default_music_folder) {
                open_folder_in_shell(&folder);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_set_cache_limit_gb(move |gb| {
            let Some(w) = ui_w.upgrade() else { return };
            let clamped = gb.clamp(1, 10) as u32;
            save_setting("cache_limit_gb", &clamped.to_string());
            let mut s = st.borrow_mut();
            s.cache.set_limit_gb(clamped);
            s.cache_stats_dirty.set(true);
            s.dirty.cache = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_toggle_cache_enabled(move |v| {
            let Some(w) = ui_w.upgrade() else { return };
            save_setting("cache_enabled", if v { "1" } else { "0" });
            let mut s = st.borrow_mut();
            s.cache.set_enabled(v);
            s.cache_stats_dirty.set(true);
            s.dirty.cache = true;
            s.refresh_ui(&w);
            s.dirty.clear();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_select_bg_theme(move |id| {
            let Some(w) = ui_w.upgrade() else { return };
            let theme_id = id.to_string();
            save_setting("bg_theme", &theme_id);
            if theme_id == "sugar-cloud" {
                w.set_sugar_cloud_bg(super::images::decode_embedded_image_max(
                    super::win32::THEME_SUGAR_SKY_WEBP,
                    1280,
                    800,
                ));
            } else {
                w.set_sugar_cloud_bg(slint::Image::default());
            }
            w.set_bg_theme(SharedString::from(theme_id.as_str()));
            let _ = st;
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_clear_playback_ctx(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let (was_track_wave, instant_key, need_bg_refill) = {
                let mut s = st.borrow_mut();
                let is_tw = s.active_wave_id.starts_with("track:");
                let prev_cur = s.current_key.clone();
                s.playback_ctx = PlaybackContext::Wave;
                s.history_playlist_keys.clear();
                if let Some(c) = prev_cur.clone() {
                    s.wave_played_keys.insert(c);
                }
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                s.wave_session_seed = s
                    .wave_session_seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(nanos ^ 0x9E37_79B9_7F4A_7C15);
                s.dirty.queue = true;
                s.dirty.current = true;
                if is_tw {
                    let saved_id = s
                        .db
                        .get_setting("active_wave_id")
                        .filter(|v| !v.is_empty() && !v.starts_with("track:"))
                        .unwrap_or_else(|| "ru-top".to_string());
                    let saved_title = s
                        .db
                        .get_setting("active_wave_title")
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "Популярное в России".to_string());
                    s.active_wave_id = saved_id.clone();
                    s.active_wave_title = saved_title;
                    s.wave_topup_attempts = 0;
                    s.wave_page = 1;
                    if s.restore_wave_cache(&saved_id) {
                        s.rebuild_wave_ranking();
                        let nk = s.next_track_key();
                        let nr = s.unplayed_wave_tracks() < 10;
                        (true, nk, nr)
                    } else {
                        s.wave_fetched_keys.clear();
                        s.wave_fetched_order.clear();
                        (true, None, false)
                    }
                } else {
                    s.rebuild_wave_ranking();
                    let nk = s.next_track_key();
                    let nr = s.unplayed_wave_tracks() < 10;
                    (false, nk, nr)
                }
            };
            if let Some(nk) = instant_key {
                start_playing_track(&st, &w, &tt, nk, false, false);
                if need_bg_refill {
                    let next_page = st.borrow().wave_page.wrapping_add(1).max(1);
                    st.borrow_mut().wave_page = next_page;
                    trigger_wave_fetch(&st, &w, false, true);
                }
            } else if was_track_wave || st.borrow().active_wave_id != "forgotten" {
                trigger_wave_fetch(&st, &w, true, false);
            } else {
                st.borrow().refresh_ui(&w);
                st.borrow_mut().dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_ensure_current_lyrics(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let cur = st.borrow().current_track().cloned();
            if let Some(t) = cur {
                trigger_lyrics_fetch(&st, &t, false);
                st.borrow_mut().dirty.lyrics = true;
                st.borrow().refresh_ui(&w);
                st.borrow_mut().dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let tt = Rc::clone(toast_timer);
        ui.on_play_album(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let first_k = {
                let mut s = st.borrow_mut();
                s.playback_ctx = PlaybackContext::Album;
                s.album_page.tracks.first().map(|t| t.key.clone())
            };
            if let Some(k) = first_k {
                start_playing_track(&st, &w, &tt, k, false, false);
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_set_saved_show_all(move |show| {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.saved_show_all = show;
                s.saved_limit = 80;
                if !show {
                    s.saved_search_query.clear();
                    w.set_saved_search_query("".into());
                    w.set_saved_search_focused(false);
                }
                s.ensure_covers_loaded();
                s.dirty.saved = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_saved_search_changed(move |query| {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.saved_search_query = query.to_string();
                s.saved_limit = 80;
                s.ensure_covers_loaded();
                s.dirty.saved = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_load_more_saved(move || {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.saved_limit += 80;
                s.ensure_covers_loaded();
                s.dirty.saved = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_load_more_history(move || {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.history_limit += 80;
                s.ensure_covers_loaded();
                s.dirty.history = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_load_more_search(move || {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.search_limit += 80;
                s.ensure_covers_loaded();
                s.dirty.search = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        ui.on_load_more_local(move || {
            if let Some(w) = ui_w.upgrade() {
                let mut s = st.borrow_mut();
                s.local_limit += 80;
                s.ensure_covers_loaded();
                s.dirty.local = true;
                s.refresh_ui(&w);
                s.dirty.clear();
            }
        });
    }
    {
        let hr = Rc::clone(&hotkey_recorder);
        let rt = Rc::clone(&record_timer);
        let hk = Rc::clone(hotkey_mgr);
        let ui_w = ui.as_weak();
        ui.on_toggle_record_hotkey(move |slot| {
            let Some(w) = ui_w.upgrade() else { return };
            let slot_s = slot.to_string();
            let already = hr.borrow().as_ref().map(|(s, _)| s == &slot_s).unwrap_or(false);
            if already {
                *hr.borrow_mut() = None;
                rt.stop();
                hk.set_paused(false);
                w.set_recording_hotkey_slot("".into());
                w.set_recording_hotkey_label("".into());
                return;
            }
            let mut rec = HotkeyRecorder::new();
            rec.begin();
            *hr.borrow_mut() = Some((slot_s.clone(), rec));
            hk.set_paused(true);
            w.set_recording_hotkey_slot(SharedString::from(slot_s.as_str()));
            w.set_recording_hotkey_label("Нажмите клавишу…".into());
            let hr_t = Rc::clone(&hr);
            let hk_t = Rc::clone(&hk);
            let uw_t = ui_w.clone();
            let rt_t = Rc::clone(&rt);
            rt.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
                let Some(win) = uw_t.upgrade() else { return };
                let (slot_name, ev) = {
                    let mut g = hr_t.borrow_mut();
                    let Some((sn, rec)) = g.as_mut() else {
                        rt_t.stop();
                        return;
                    };
                    (sn.clone(), rec.poll())
                };
                match ev {
                    HotkeyRecordEvent::Idle => {}
                    HotkeyRecordEvent::Pending(lbl) => {
                        win.set_recording_hotkey_label(SharedString::from(lbl.as_str()));
                    }
                    HotkeyRecordEvent::Finished(spec) => {
                        *hr_t.borrow_mut() = None;
                        rt_t.stop();
                        hk_t.set_paused(false);
                        let act = match slot_name.as_str() {
                            "mute" => HotkeyAction::Mute,
                            "prev" => HotkeyAction::Prev,
                            _ => HotkeyAction::Next,
                        };
                        save_hotkey(&slot_name, Some(&spec));
                        hk_t.set(act, Some(spec.clone()));
                        match act {
                            HotkeyAction::Mute => win.set_mute_hotkey_label(SharedString::from(spec.label.as_str())),
                            HotkeyAction::Prev => win.set_prev_hotkey_label(SharedString::from(spec.label.as_str())),
                            HotkeyAction::Next => win.set_next_hotkey_label(SharedString::from(spec.label.as_str())),
                        }
                        win.set_recording_hotkey_slot("".into());
                        win.set_recording_hotkey_label("".into());
                    }
                    HotkeyRecordEvent::Cleared | HotkeyRecordEvent::Canceled => {
                        *hr_t.borrow_mut() = None;
                        rt_t.stop();
                        hk_t.set_paused(false);
                        win.set_recording_hotkey_slot("".into());
                        win.set_recording_hotkey_label("".into());
                    }
                }
            });
        });
    }
    {
        let hr = Rc::clone(&hotkey_recorder);
        let rt = Rc::clone(&record_timer);
        let hk = Rc::clone(hotkey_mgr);
        let ui_w = ui.as_weak();
        ui.on_cancel_record_hotkey(move || {
            *hr.borrow_mut() = None;
            rt.stop();
            hk.set_paused(false);
            if let Some(w) = ui_w.upgrade() {
                w.set_recording_hotkey_slot("".into());
                w.set_recording_hotkey_label("".into());
            }
        });
    }
    {
        let hk = Rc::clone(hotkey_mgr);
        ui.on_toggle_hotkeys_enabled(move |on| {
            save_setting("hotkeys_enabled", if on { "1" } else { "0" });
            hk.set_enabled(on);
        });
    }
    {
        let st = Rc::clone(state);
        let hk = Rc::clone(hotkey_mgr);
        let ui_w = ui.as_weak();
        ui.on_toggle_hotkeys_strict(move |on| {
            save_setting("hotkeys_strict", if on { "1" } else { "0" });
            hk.set_strict(on);
            st.borrow_mut().hotkeys_strict = on;
            if let Some(w) = ui_w.upgrade() {
                w.set_hotkeys_strict(on);
            }
        });
    }
    {
        let hk = Rc::clone(hotkey_mgr);
        let ui_w = ui.as_weak();
        ui.on_clear_hotkey(move |slot| {
            let Some(w) = ui_w.upgrade() else { return };
            let slot_s = slot.to_string();
            let act = match slot_s.as_str() {
                "mute" => HotkeyAction::Mute,
                "prev" => HotkeyAction::Prev,
                _ => HotkeyAction::Next,
            };
            save_hotkey(&slot_s, None);
            hk.set(act, None);
            match act {
                HotkeyAction::Mute => w.set_mute_hotkey_label("Не задано".into()),
                HotkeyAction::Prev => w.set_prev_hotkey_label("Не задано".into()),
                HotkeyAction::Next => w.set_next_hotkey_label("Не задано".into()),
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_drag(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    if let Some(hp) = winit_hwnd_ptr(ww) {
                        if restore_frameless_for_drag(hp) {
                            w.set_window_maximized(false);
                        }
                    }
                    let _ = ww.drag_window();
                });
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_resize(move |dir| {
            let rd = match dir {
                0 => ResizeDirection::North,
                1 => ResizeDirection::South,
                2 => ResizeDirection::East,
                3 => ResizeDirection::West,
                4 => ResizeDirection::NorthEast,
                5 => ResizeDirection::NorthWest,
                6 => ResizeDirection::SouthEast,
                7 => ResizeDirection::SouthWest,
                _ => return,
            };
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    if let Some(hp) = winit_hwnd_ptr(ww) {
                        begin_resize_drag(hp);
                    }
                    let _ = ww.drag_resize_window(rd);
                });
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_toggle_maximize(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    if let Some(hp) = winit_hwnd_ptr(ww) {
                        let next = toggle_frameless_maximize(hp);
                        w.set_window_maximized(next);
                    }
                });
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_window_minimize(move || {
            if let Some(w) = ui_w.upgrade() {
                w.window().with_winit_window(|ww| {
                    ww.set_minimized(true);
                });
            }
        });
    }
    {
        let st = Rc::clone(state);
        ui.on_window_force_quit(move || {
            {
                let mut s = st.borrow_mut();
                if let Some(rid) = s.play_history_row_id.take() {
                    let elapsed = s.take_play_elapsed_secs();
                    s.db.finalize_play(rid, elapsed, false);
                }
                s.audio.send(AudioCmd::Stop);
                s.db.checkpoint_wal();
            }
            let _ = slint::quit_event_loop();
        });
    }
    {
        let st = Rc::clone(state);
        let ui_w = ui.as_weak();
        let prt = Rc::clone(progress_timer);
        let kt = Rc::clone(karaoke_timer);
        let ttt = Rc::clone(tray_trim_timer);
        let pms = Rc::clone(pump_interval_ms);
        let rp = Rc::clone(restart_pump);
        let hkm = Rc::clone(hotkey_mgr);
        ui.on_window_close_requested(move || {
            let Some(w) = ui_w.upgrade() else { return };
            let to_tray = w.get_close_to_tray();
            if to_tray {
                let target_ms = {
                    let mut s = st.borrow_mut();
                    s.window_hidden = true;
                    release_ui_memory_for_tray(&w, &mut s);
                    if s.is_playing || s.is_buffering { 250 } else { 500 }
                };
                hkm.set_in_tray(true);
                kt.stop();
                prt.stop();
                if pms.get() != target_ms {
                    pms.set(target_ms);
                    let maybe_fn = rp.borrow().clone();
                    if let Some(restart) = maybe_fn {
                        restart(target_ms);
                    }
                }
                let ui_hide = ui_w.clone();
                let st_trim = Rc::clone(&st);
                let ttt_hide = Rc::clone(&ttt);
                Timer::single_shot(Duration::from_millis(1), move || {
                    if let Some(win) = ui_hide.upgrade() {
                        if st_trim.borrow().window_hidden {
                            let _ = win.hide();
                            let st_t = Rc::clone(&st_trim);
                            ttt_hide.start(
                                slint::TimerMode::SingleShot,
                                Duration::from_millis(400),
                                move || {
                                    let s = st_t.borrow();
                                    if s.window_hidden && !s.is_playing && !s.is_buffering {
                                        trim_process_memory();
                                    }
                                },
                            );
                        }
                    }
                });
            } else {
                w.invoke_window_force_quit();
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(w) = ui_w.upgrade() {
                if is_alt_f4_pressed() {
                    w.invoke_window_force_quit();
                } else {
                    w.invoke_window_close_requested();
                }
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    let _ = load_saved_hotkey;
    let _ = Instant::now;
}
