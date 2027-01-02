mod callbacks;
mod images;
mod lyrics_sync;
mod playback;
mod pump;
mod state;
mod ui_sync;
mod wave;
mod win32;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use i_slint_core::context::MotionPreference;
use slint::winit_030::winit::dpi::LogicalSize;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{Color, ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tokio::runtime::Builder as RtBuilder;
use tray_icon::{Icon, TrayIconBuilder};

use crate::audio::{self, AudioCmd, AudioEngine};
use crate::cache::DiskCache;
use crate::catalog::{AlbumPageData, ArtistPageData};
use crate::db::Database;
use crate::hotkeys::{
    app_data_dir, load_bg_theme, load_cache_enabled, load_cache_limit_gb, load_fck_enabled,
    load_genius_token, load_hotkeys_enabled, load_hotkeys_strict, load_saved_hotkey,
    load_yandex_token, GlobalHotkeyManager, HotkeyAction,
};
use crate::media::{MediaSession, OsMediaAction};
use crate::models::{is_valid_wave_duration, LyricsPayload};
use crate::sources::SourceClient;
use crate::{MainWindow, Theme, TrayPopupWindow, WaveCategory};

use images::{decode_embedded_image_max, ImageCache};
use lyrics_sync::trigger_lyrics_fetch;
use playback::{trigger_auth_verify, trigger_local_scan};
use pump::{pump_tick, PumpCtx};
use state::{AppState, DirtyFlags, PhotoViewerState, PlaybackContext};
use wave::trigger_wave_fetch;
use win32::{
    apply_frameless_maximized_rect, apply_hwnd_icons, apply_window_corners, build_tray_icon_rgba,
    create_hidden_media_hwnd, force_window_repaint, is_frameless_maximized,
    is_frameless_maximized_flag, trim_process_memory, winit_hwnd_ptr, SingleInstanceGuard,
    THEME_SUGAR_SKY_WEBP,
};

fn reset_motion_preference() {
    if let Ok(ctx) = slint::private_unstable_api::ensure_context() {
        ctx.set_motion_preference(MotionPreference::NoPreference);
    }
}

pub fn run() -> Result<(), slint::PlatformError> {
    let Some(single_instance) = SingleInstanceGuard::acquire() else {
        return Ok(());
    };
    let single_instance = Rc::new(single_instance);
    let app_dir = app_data_dir();
    let _ = fs::create_dir_all(&app_dir);
    let panic_log = app_dir.join("last_panic.log");
    std::panic::set_hook(Box::new(move |info| {
        let _ = fs::write(&panic_log, format!("{}\n", info));
    }));

    let db = Database::open(&app_dir.join("FckYandex.db")).expect("SQLite open failed");
    let like_order = db.load_like_order();
    let cache = DiskCache::new(&app_dir);
    let saved_cache_limit_gb = load_cache_limit_gb();
    let saved_cache_enabled = load_cache_enabled();
    let saved_bg_theme = load_bg_theme();
    cache.set_limit_gb(saved_cache_limit_gb);
    cache.set_enabled(saved_cache_enabled);
    cache.reconcile_audio_cache(&db);

    let yandex_token = load_yandex_token().unwrap_or_default();
    let genius_token = load_genius_token().unwrap_or_default();
    let fck_enabled = load_fck_enabled();
    let sources = SourceClient::new((!yandex_token.is_empty()).then(|| yandex_token.clone()));
    sources.set_fck_enabled(fck_enabled);
    sources.seed_artist_meta_cache(db.load_artist_meta_cache(7 * 86_400));
    let _ = sources.load_fck_cache();
    let fck_status = sources.fck_status();

    let rt = Arc::new(
        RtBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime failed"),
    );

    let output_devices = audio::list_output_devices();
    let active_output_device = db.get_setting("output_device").unwrap_or_default();
    let initial_dev = (!active_output_device.is_empty() && output_devices.contains(&active_output_device))
        .then(|| active_output_device.clone());
    let audio = AudioEngine::start(initial_dev);

    let ui = MainWindow::new()?;
    reset_motion_preference();
    ui.window().on_winit_window_event(|_win, event| {
        if matches!(event, WindowEvent::Focused(true)) {
            Timer::single_shot(Duration::ZERO, reset_motion_preference);
        }
        EventResult::Propagate
    });
    ui.set_app_data_path(SharedString::from(app_dir.to_string_lossy().to_string()));

    let saved_vol = db
        .get_setting("volume")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.72)
        .clamp(0.0, 1.0);
    let saved_ambient = db.get_bool_setting("ambient_backdrop", true);
    let saved_reduced = db.get_bool_setting("reduced_motion", false);
    let saved_tray = db.get_bool_setting("close_to_tray", true);
    let saved_wave_id = db.get_setting("active_wave_id").unwrap_or_else(|| "ru-top".to_string());
    let saved_wave_title = db.get_setting("active_wave_title").unwrap_or_else(|| "Популярное в России".to_string());
    let last_track_key = db.get_setting("last_track_key");

    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let wave_session_seed = now_nanos ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9));
    let wave_session_id = format!("{:x}-{:x}", now_nanos, std::process::id());
    let wave_seen_prev = db.wave_seen_in_previous_sessions(&wave_session_id);
    db.prune_old_wave_history(7 * 24 * 3600);

    audio.send(AudioCmd::SetVolume(saved_vol));

    ui.set_ambient_backdrop(saved_ambient);
    ui.set_close_to_tray(saved_tray);
    ui.set_yandex_token(SharedString::from(yandex_token.as_str()));
    ui.set_genius_token(SharedString::from(genius_token.as_str()));
    ui.set_genius_token_configured(!genius_token.trim().is_empty());
    ui.set_auth_gate_open(true);
    ui.set_auth_token_input(SharedString::from(yandex_token.as_str()));
    ui.set_auth_allow_offline(false);
    ui.set_auth_error(SharedString::from(""));
    ui.set_cache_enabled(saved_cache_enabled);
    ui.set_cache_limit_gb(saved_cache_limit_gb as i32);
    ui.set_bg_theme(SharedString::from(saved_bg_theme.as_str()));
    if saved_bg_theme == "sugar-cloud" {
        ui.set_sugar_cloud_bg(decode_embedded_image_max(THEME_SUGAR_SKY_WEBP, 1280, 800));
    }

    let saved_mute_hk = load_saved_hotkey("mute");
    let saved_prev_hk = load_saved_hotkey("prev");
    let saved_next_hk = load_saved_hotkey("next");
    let saved_hotkeys_enabled = load_hotkeys_enabled();
    let saved_hotkeys_strict = load_hotkeys_strict();
    ui.set_hotkeys_enabled(saved_hotkeys_enabled);
    ui.set_hotkeys_strict(saved_hotkeys_strict);
    ui.set_mute_hotkey_label(SharedString::from(
        saved_mute_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));
    ui.set_prev_hotkey_label(SharedString::from(
        saved_prev_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));
    ui.set_next_hotkey_label(SharedString::from(
        saved_next_hk.as_ref().map(|h| h.label.as_str()).unwrap_or("Не задано"),
    ));

    let mut tracks_map = HashMap::new();
    let mut local_count = 0i32;
    if let Ok(existing) = db.load_all_tracks() {
        for t in existing {
            if t.local_path.is_some() {
                local_count += 1;
            }
            tracks_map.insert(t.key.clone(), t);
        }
    }

    let persisted_wave = db.load_all_wave_cat_cache(24 * 3600);
    let mut initial_wave_cat_cache = HashMap::new();
    for (cid, keys) in persisted_wave {
        let valid_keys: Vec<String> = keys
            .into_iter()
            .filter(|k| tracks_map.contains_key(k))
            .collect();
        if !valid_keys.is_empty() {
            let fset: HashSet<String> = valid_keys.iter().cloned().collect();
            let forder: HashMap<String, usize> = valid_keys
                .iter()
                .enumerate()
                .map(|(i, k)| (k.clone(), i))
                .collect();
            initial_wave_cat_cache.insert(cid, (valid_keys, fset, forder));
        }
    }

    let restored_current_key = last_track_key.filter(|k| {
        !wave_seen_prev.contains(k)
            && tracks_map
                .get(k)
                .map(|t| is_valid_wave_duration(t.duration_secs))
                .unwrap_or(false)
    });

    cache.prune_covers_if_needed();
    let state = Rc::new(RefCell::new(AppState {
        db,
        cache,
        rt,
        sources,
        fck_enabled,
        fck_status,
        fck_busy: false,
        fck_gen: Arc::new(AtomicU64::new(0)),
        yandex_token: yandex_token.clone(),
        genius_token,
        hotkeys_strict: saved_hotkeys_strict,
        output_devices,
        active_output_device,
        play_gen: Arc::new(AtomicU64::new(0)),
        active_audio_stream_id: 0,
        prefetch_gen: Arc::new(AtomicU64::new(0)),
        active_is_fck_replacement: false,
        active_fck_url: None,
        fck_mirror_tried_for_current: false,
        fck_failed_for_current: false,
        mp3_fallback_tried_for_current: false,
        pending_fallback_seek_ms: None,
        audio,
        images: ImageCache::new(),
        tracks: tracks_map,
        wave_keys: Vec::new(),
        wave_fetched_keys: HashSet::new(),
        wave_fetched_order: HashMap::new(),
        wave_cat_cache: initial_wave_cat_cache,
        history_playlist_keys: Vec::new(),
        search_result_keys: Vec::new(),
        playback_ctx: PlaybackContext::Wave,
        current_key: restored_current_key,
        current_lyrics: LyricsPayload::default(),
        lyrics_track_key: None,
        lyrics_model: Rc::new(VecModel::default()),
        home_lyrics_model: Rc::new(VecModel::default()),
        active_word_rows_model: Rc::new(VecModel::default()),
        home_active_word_rows_model: Rc::new(VecModel::default()),
        fs_word_row_models: RefCell::new(Vec::new()),
        fs_word_slots: RefCell::new(Vec::new()),
        fs_word_cache_key: RefCell::new(None),
        home_word_row_models: RefCell::new(Vec::new()),
        home_word_slots: RefCell::new(Vec::new()),
        home_word_cache_key: RefCell::new(None),
        karaoke_pause_gate: RefCell::new(None),
        karaoke_rows_cache: RefCell::new(None),
        karaoke_env_buf: RefCell::new(Vec::with_capacity(64)),
        lyrics_loading: false,
        lyrics_status: String::new(),
        preview_lyrics_track_key: None,
        preview_lyrics: LyricsPayload::default(),
        preview_lyrics_model: Rc::new(VecModel::default()),
        preview_lyrics_loading: false,
        preview_lyrics_status: String::new(),
        preview_lyrics_gen: Arc::new(AtomicU64::new(0)),
        preview_lyrics_abort: None,
        last_karaoke_active_idx: Cell::new(None),
        last_karaoke_disp_idx: Cell::new(None),
        last_karaoke_fill: Cell::new(0.0),
        last_karaoke_now_ms: Cell::new(0),
        lyrics_offset_ms: 0,
        lyrics_offset_pair: String::new(),
        last_ui_offset_ms: Cell::new(None),
        last_ui_time_secs: Cell::new(-1),
        last_ui_progress: Cell::new(-1.0),
        last_ui_bass: Cell::new(-1.0),
        last_ui_vocal: Cell::new(-1.0),
        last_ui_waveform_key: RefCell::new(String::new()),
        last_ui_waveform_len: Cell::new(0),
        cached_cache_bytes: Cell::new(0),
        cache_stats_dirty: Cell::new(true),
        theme_previews_loaded: Cell::new(false),
        waveform_gen: Arc::new(AtomicU64::new(0)),
        local_scan_gen: Arc::new(AtomicU64::new(0)),
        active_stream_buf: None,
        active_resolve_abort: None,
        active_download_abort: None,
        active_prefetch_abort: None,
        active_lyrics_abort: None,
        active_wave_abort: None,
        active_feedback_abort: None,
        last_play_start_at: None,
        prefetched_key: None,
        search_gen: Arc::new(AtomicU64::new(0)),
        wave_gen: Arc::new(AtomicU64::new(0)),
        lyrics_gen: Arc::new(AtomicU64::new(0)),
        cover_gen: Arc::new(AtomicU64::new(0)),
        cover_decode_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        is_playing: false,
        is_buffering: false,
        buffering_started_at: None,
        like_order,
        saved_session_pinned: HashMap::new(),
        is_shuffle: false,
        is_repeat: false,
        volume: saved_vol,
        is_muted: false,
        window_hidden: false,
        window_minimized: false,
        window_focused: true,
        dirty: DirtyFlags::all(),
        pending_ui_dirty: false,
        auth_gen: Arc::new(AtomicU64::new(0)),
        last_blocked_artist: None,
        active_page: 0,
        nav_history: vec![0],
        nav_index: 0,
        search_query: String::new(),
        searching: false,
        search_error: String::new(),
        wave_loading: false,
        wave_pending_refill: false,
        wave_session_id,
        wave_session_seed,
        wave_page: 1,
        wave_play_on_ready: false,
        wave_refill_mode: false,
        wave_topup_attempts: 0,
        wave_prewarm_idx: 0,
        wave_prewarm_last: Some(Instant::now()),
        wave_prewarm_inflight: false,
        wave_seen_prev,
        wave_played_keys: HashSet::new(),
        wave_played_pairs: HashSet::new(),
        wave_session_artist_delta: HashMap::new(),
        wave_session_genre_delta: HashMap::new(),
        wave_session_disliked_keys: HashSet::new(),
        taste_cache: RefCell::new(None),
        active_wave_id: saved_wave_id,
        active_wave_title: saved_wave_title,
        last_disliked: None,
        media: None,
        play_history_row_id: None,
        play_started_at: None,
        play_active_ms: Cell::new(0),
        play_resume_at: Cell::new(None),
        last_elapsed_secs_before_switch: 0,
        local_count,
        artist_page: ArtistPageData::default(),
        artist_loading: false,
        artist_error: String::new(),
        album_page: AlbumPageData::default(),
        album_loading: false,
        album_error: String::new(),
        artist_gen: Arc::new(AtomicU64::new(0)),
        album_gen: Arc::new(AtomicU64::new(0)),
        photo_viewer: PhotoViewerState::default(),
        saved_show_all: false,
        saved_search_query: String::new(),
        saved_limit: 80,
        history_limit: 80,
        search_limit: 80,
        local_limit: 80,
        artist_chips_cache: RefCell::new(HashMap::new()),
    }));

    let wave_row1 = vec![
        WaveCategory { id: "ru-top".into(), title: "Популярное в России".into(), subtitle: "Чарт России и ваша волна".into(), proposed: false, accent: Color::from_rgb_u8(244, 63, 94) },
        WaveCategory { id: "world-top".into(), title: "Слушают на западе".into(), subtitle: "Чарт США и западный поп".into(), proposed: false, accent: Color::from_rgb_u8(56, 189, 248) },
        WaveCategory { id: "for-me".into(), title: "Под меня".into(), subtitle: "На основе ваших лайков и вкуса".into(), proposed: false, accent: Color::from_rgb_u8(192, 132, 252) },
        WaveCategory { id: "happy".into(), title: "Весёлое".into(), subtitle: "Светлые подборки по настроению".into(), proposed: false, accent: Color::from_rgb_u8(245, 158, 11) },
        WaveCategory { id: "calm".into(), title: "Спокойное".into(), subtitle: "Эмбиент, инди и ночной чилл".into(), proposed: false, accent: Color::from_rgb_u8(52, 211, 153) },
    ];
    let wave_row2 = vec![
        WaveCategory { id: "gaming".into(), title: "Для игр".into(), subtitle: "Фонк, драйв и высокий темп".into(), proposed: false, accent: Color::from_rgb_u8(244, 63, 94) },
        WaveCategory { id: "weekly-new".into(), title: "Новинки недели".into(), subtitle: "Свежие релизы последних дней".into(), proposed: false, accent: Color::from_rgb_u8(56, 189, 248) },
        WaveCategory { id: "forgotten".into(), title: "Забытое".into(), subtitle: "Давно не слушали из сохранёнок".into(), proposed: false, accent: Color::from_rgb_u8(167, 139, 250) },
        WaveCategory { id: "pop".into(), title: "Поп".into(), subtitle: "Лёгкие мелодичные треки".into(), proposed: false, accent: Color::from_rgb_u8(251, 113, 133) },
        WaveCategory { id: "energetic".into(), title: "Энергичное".into(), subtitle: "Бодрый ритм без просадок".into(), proposed: false, accent: Color::from_rgb_u8(245, 158, 11) },
    ];
    ui.set_wave_categories_row1(ModelRc::new(VecModel::from(wave_row1)));
    ui.set_wave_categories_row2(ModelRc::new(VecModel::from(wave_row2)));
    ui.set_lyrics(ModelRc::from(state.borrow().lyrics_model.clone()));
    ui.set_fs_lyrics(ModelRc::from(state.borrow().lyrics_model.clone()));
    ui.set_home_lyrics(ModelRc::from(state.borrow().home_lyrics_model.clone()));
    ui.set_active_word_rows(ModelRc::from(state.borrow().active_word_rows_model.clone()));
    ui.set_home_active_word_rows(ModelRc::from(state.borrow().home_active_word_rows_model.clone()));
    ui.global::<Theme>().set_reduced_motion(saved_reduced);

    {
        let mut s = state.borrow_mut();
        let active_id = s.active_wave_id.clone();
        if active_id != "forgotten" {
            let _ = s.restore_wave_cache(&active_id);
        }
        s.rebuild_wave_ranking();
        if s.current_key.is_none() {
            s.current_key = s.wave_keys.first().cloned();
        }
        if s.active_wave_id == "world-top" && s.active_wave_title == "Популярное в мире" {
            s.active_wave_title = "Слушают на западе".to_string();
        }
        s.ensure_covers_loaded();
        s.refresh_ui(&ui);
        s.dirty.clear();
    }
    let init_cur = state.borrow().current_track().cloned();
    if let Some(cur_t) = init_cur {
        trigger_lyrics_fetch(&state, &cur_t, false);
    }

    let ui_hk_w = ui.as_weak();
    let hotkey_mgr = Rc::new(GlobalHotkeyManager::start(
        saved_mute_hk,
        saved_prev_hk,
        saved_next_hk,
        saved_hotkeys_strict,
        move |action| {
            let w = ui_hk_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = w.upgrade() {
                    match action {
                        HotkeyAction::Mute => win.invoke_toggle_mute(),
                        HotkeyAction::Prev => win.invoke_prev_track(),
                        HotkeyAction::Next => win.invoke_next_track(),
                    }
                }
            });
        },
    ));
    hotkey_mgr.set_enabled(saved_hotkeys_enabled);

    if let Some(media_hwnd) = create_hidden_media_hwnd() {
        let uw = ui.as_weak();
        if let Some(media) = MediaSession::new(Some(media_hwnd), move |action| {
            let uw2 = uw.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = uw2.upgrade() {
                    match action {
                        OsMediaAction::Toggle => win.invoke_play_pause(),
                        OsMediaAction::Play => {
                            if !win.get_is_playing() {
                                win.invoke_play_pause();
                            }
                        }
                        OsMediaAction::Pause => {
                            if win.get_is_playing() {
                                win.invoke_play_pause();
                            }
                        }
                        OsMediaAction::Next => win.invoke_next_track(),
                        OsMediaAction::Prev => win.invoke_prev_track(),
                    }
                }
            });
        }) {
            state.borrow_mut().media = Some(media);
        }
    }

    let tray_popup_slot: Rc<RefCell<Option<TrayPopupWindow>>> = Rc::new(RefCell::new(None));
    let tray_open_flag = Rc::new(RefCell::new(false));
    let tray_opened_at = Rc::new(RefCell::new(None::<Instant>));
    let last_win_geom = Rc::new(RefCell::new((0u32, 0u32, false)));
    let window_icons_applied = Rc::new(Cell::new(false));
    let pump_timer = Rc::new(Timer::default());
    let progress_timer = Rc::new(Timer::default());
    let progress_interval_ms = Rc::new(Cell::new(0u64));
    let karaoke_timer = Rc::new(Timer::default());
    let karaoke_interval_ms = Rc::new(Cell::new(0u64));
    let tray_trim_timer = Rc::new(Timer::default());
    let pump_interval_ms = Rc::new(Cell::new(40u64));
    let restart_pump: Rc<RefCell<Option<Rc<dyn Fn(u64)>>>> = Rc::new(RefCell::new(None));

    let sync_tray: Rc<dyn Fn()> = {
        let st = Rc::clone(&state);
        let tp_slot = Rc::clone(&tray_popup_slot);
        Rc::new(move || {
            let slot_b = tp_slot.borrow();
            let Some(tp) = slot_b.as_ref() else { return };
            let s = st.borrow();
            tp.set_is_playing(s.is_playing);
            if let Some(cur) = s.current_track() {
                let (disp, spoofed) = s.sources.display_track(cur);
                tp.set_track_title(SharedString::from(disp.title.as_str()));
                tp.set_track_artist(SharedString::from(disp.artist.as_str()));
                let ck = if spoofed {
                    format!("fck_{}", cur.key)
                } else {
                    cur.key.clone()
                };
                if let Some((cov, _, _)) = s.images.get(&ck).or_else(|| s.images.get(&cur.key)) {
                    tp.set_has_cover(true);
                    tp.set_cover(cov.clone());
                } else {
                    tp.set_has_cover(false);
                }
            } else {
                tp.set_track_title(SharedString::from("FckYandex"));
                tp.set_track_artist(SharedString::from("Ничего не играет"));
                tp.set_has_cover(false);
            }
        })
    };

    let hide_tray_popup: Rc<dyn Fn()> = {
        let st = Rc::clone(&state);
        let tp_slot = Rc::clone(&tray_popup_slot);
        let tof = Rc::clone(&tray_open_flag);
        let toa = Rc::clone(&tray_opened_at);
        let ttt = Rc::clone(&tray_trim_timer);
        Rc::new(move || {
            *tof.borrow_mut() = false;
            *toa.borrow_mut() = None;
            if let Some(tp) = tp_slot.borrow().as_ref() {
                tp.set_cover(Image::default());
                tp.set_has_cover(false);
                let _ = tp.hide();
            }
            if st.borrow().window_hidden {
                let st_t = Rc::clone(&st);
                ttt.start(TimerMode::SingleShot, Duration::from_millis(400), move || {
                    let s = st_t.borrow();
                    if s.window_hidden && !s.is_playing && !s.is_buffering {
                        trim_process_memory();
                    }
                });
            }
        })
    };

    let restore_main: Rc<dyn Fn()> = {
        let st = Rc::clone(&state);
        let ui_w = ui.as_weak();
        let htp = Rc::clone(&hide_tray_popup);
        let ttt = Rc::clone(&tray_trim_timer);
        let wia = Rc::clone(&window_icons_applied);
        let lwg = Rc::clone(&last_win_geom);
        let pms = Rc::clone(&pump_interval_ms);
        let rp = Rc::clone(&restart_pump);
        let hkm = Rc::clone(&hotkey_mgr);
        Rc::new(move || {
            htp();
            ttt.stop();
            hkm.set_in_tray(false);
            let Some(w) = ui_w.upgrade() else { return };
            wia.set(false);
            *lwg.borrow_mut() = (0, 0, false);
            {
                let mut s = st.borrow_mut();
                s.window_hidden = false;
                w.set_lyrics(ModelRc::from(s.lyrics_model.clone()));
                w.set_fs_lyrics(ModelRc::from(s.lyrics_model.clone()));
                w.set_home_lyrics(ModelRc::from(s.home_lyrics_model.clone()));
                w.set_active_word_rows(ModelRc::from(s.active_word_rows_model.clone()));
                w.set_home_active_word_rows(ModelRc::from(s.home_active_word_rows_model.clone()));
                if w.get_bg_theme().as_str() == "sugar-cloud" {
                    w.set_sugar_cloud_bg(decode_embedded_image_max(THEME_SUGAR_SKY_WEBP, 1280, 800));
                }
                s.mark_all_dirty();
                s.ensure_covers_loaded();
                s.refresh_ui(&w);
                s.dirty.clear();
            }
            let _ = w.show();
            reset_motion_preference();
            w.window().with_winit_window(|ww| {
                ww.set_min_inner_size(Some(LogicalSize::new(1120.0, 660.0)));
                ww.set_visible(true);
                ww.set_minimized(false);
                ww.focus_window();
                if let Some(hp) = winit_hwnd_ptr(ww) {
                    let is_max = is_frameless_maximized_flag() || is_frameless_maximized(hp);
                    if is_frameless_maximized_flag() {
                        apply_frameless_maximized_rect(hp);
                    }
                    apply_window_corners(hp, is_max);
                    w.set_window_maximized(is_max);
                    if apply_hwnd_icons(hp) {
                        wia.set(true);
                    }
                    force_window_repaint(hp);
                }
                ww.request_redraw();
            });
            pms.set(40);
            let maybe_fn = rp.borrow().clone();
            if let Some(restart) = maybe_fn {
                restart(40);
            }
        })
    };

    let ensure_tray_popup: Rc<dyn Fn() -> Option<slint::Weak<TrayPopupWindow>>> = {
        let tp_slot = Rc::clone(&tray_popup_slot);
        let rm_base = Rc::clone(&restore_main);
        let ui_w_base = ui.as_weak();
        let sync_base = Rc::clone(&sync_tray);
        let st_base = Rc::clone(&state);
        let htp_base = Rc::clone(&hide_tray_popup);
        Rc::new(move || {
            if let Some(existing) = tp_slot.borrow().as_ref() {
                return Some(existing.as_weak());
            }
            let tp = TrayPopupWindow::new().ok()?;
            let weak = tp.as_weak();
            let rm = Rc::clone(&rm_base);
            tp.on_open_app(move || rm());
            let ui_w = ui_w_base.clone();
            let sync = Rc::clone(&sync_base);
            tp.on_prev_track(move || {
                if let Some(w) = ui_w.upgrade() {
                    w.invoke_prev_track();
                }
                sync();
            });
            let ui_w = ui_w_base.clone();
            let sync = Rc::clone(&sync_base);
            tp.on_play_pause(move || {
                if let Some(w) = ui_w.upgrade() {
                    w.invoke_play_pause();
                }
                sync();
            });
            let ui_w = ui_w_base.clone();
            let sync = Rc::clone(&sync_base);
            tp.on_next_track(move || {
                if let Some(w) = ui_w.upgrade() {
                    w.invoke_next_track();
                }
                sync();
            });
            let st = Rc::clone(&st_base);
            let htp = Rc::clone(&htp_base);
            tp.on_quit_app(move || {
                htp();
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
            let htp = Rc::clone(&htp_base);
            tp.on_dismiss(move || htp());
            *tp_slot.borrow_mut() = Some(tp);
            Some(weak)
        })
    };

    let (rgba, iw, ih) = build_tray_icon_rgba();
    let _tray = Icon::from_rgba(rgba, iw, ih).ok().and_then(|icon| {
        TrayIconBuilder::new()
            .with_tooltip("FckYandex")
            .with_icon(icon)
            .build()
            .ok()
    });

    let toast_timer = Rc::new(Timer::default());
    let search_debounce = Rc::new(Timer::default());

    callbacks::wire_callbacks(
        &ui,
        &state,
        &toast_timer,
        &search_debounce,
        &hotkey_mgr,
        &progress_timer,
        &karaoke_timer,
        &tray_trim_timer,
        &pump_interval_ms,
        &restart_pump,
    );

    let pump_ctx = Rc::new(PumpCtx {
        state: Rc::clone(&state),
        ui_w: ui.as_weak(),
        tp_slot: Rc::clone(&tray_popup_slot),
        ensure_tray_popup,
        toast_timer: Rc::clone(&toast_timer),
        restore_main: Rc::clone(&restore_main),
        sync_tray: Rc::clone(&sync_tray),
        hide_tray_popup: Rc::clone(&hide_tray_popup),
        tray_open_flag: Rc::clone(&tray_open_flag),
        tray_opened_at: Rc::clone(&tray_opened_at),
        last_win_geom: Rc::clone(&last_win_geom),
        window_icons_applied: Rc::clone(&window_icons_applied),
        single_instance,
        hotkey_mgr,
        progress_timer: Rc::clone(&progress_timer),
        progress_interval_ms: Rc::clone(&progress_interval_ms),
        karaoke_timer: Rc::clone(&karaoke_timer),
        karaoke_interval_ms: Rc::clone(&karaoke_interval_ms),
        pump_interval_ms: Rc::clone(&pump_interval_ms),
        restart_pump: Rc::clone(&restart_pump),
    });

    let restart_fn: Rc<dyn Fn(u64)> = {
        let pt = Rc::clone(&pump_timer);
        let pc_weak = Rc::downgrade(&pump_ctx);
        Rc::new(move |ms: u64| {
            if let Some(pc) = pc_weak.upgrade() {
                let pc_tick_w = Rc::downgrade(&pc);
                pt.start(TimerMode::Repeated, Duration::from_millis(ms), move || {
                    if let Some(pc_live) = pc_tick_w.upgrade() {
                        pump_tick(&pc_live);
                    }
                });
            }
        })
    };
    *restart_pump.borrow_mut() = Some(Rc::clone(&restart_fn));
    restart_fn(40);

    trigger_local_scan(&state);
    if !yandex_token.trim().is_empty() {
        ui.set_auth_checking(true);
        trigger_auth_verify(&state, yandex_token, false);
        trigger_wave_fetch(&state, &ui, false, false);
    }

    ui.show()?;
    ui.window().with_winit_window(|ww| {
        ww.set_min_inner_size(Some(slint::winit_030::winit::dpi::LogicalSize::new(1120.0, 660.0)));
        if let Some(hp) = winit_hwnd_ptr(ww) {
            apply_window_corners(hp, is_frameless_maximized(hp));
            if apply_hwnd_icons(hp) {
                window_icons_applied.set(true);
            }
        }
    });
    slint::run_event_loop_until_quit()
}
