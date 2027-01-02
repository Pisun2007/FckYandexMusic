use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Instant;

use slint::{Image, VecModel};
use tokio::runtime::Runtime;

use crate::audio::{AudioEngine, StreamBuffer};
use crate::cache::DiskCache;
use crate::catalog::{AlbumPageData, ArtistPageData};
use crate::db::Database;
use crate::local::LocalScanResult;
use crate::media::MediaSession;
use crate::models::{LyricsPayload, Track, WordTiming};
use crate::sources::SourceClient;
use crate::yandex::{AccountInfo, ResolvedStream, TokenCheckError};
use crate::{LyricLine, LyricWord, LyricWordRow};

pub struct DecodedCover {
    pub cover_buf: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    pub backdrop_buf: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    pub accent: (u8, u8, u8),
}

pub struct DecodedPhoto {
    pub buf: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
}

pub enum AuthResultOrigin {
    Gate { save_on_ok: bool },
    Settings,
}

pub struct AuthResultMsg {
    pub req_gen: u64,
    pub token: String,
    pub origin: AuthResultOrigin,
    pub res: Result<AccountInfo, TokenCheckError>,
}

pub enum UiEvent {
    CoverLoaded { key: String, cover_gen: u64, decoded: Option<DecodedCover>, path: Option<PathBuf> },
    FullresPhotoLoaded { key: String, photo_gen: u64, decoded: Option<DecodedPhoto> },
    CacheCommit { key: String, path: PathBuf, codec: String, bitrate_kbps: i32 },
    PrefetchFailed { pf_gen: u64, key: String },
    WaveResult { req_gen: u64, cat_id: String, res: Result<Vec<Track>, String>, edges: Vec<(String, Vec<String>)> },
    WavePrewarmResult { cat_id: String, res: Result<Vec<Track>, String>, edges: Vec<(String, Vec<String>)> },
    SimilarEdgesSaved,
    SearchResult { req_gen: u64, query: String, res: Result<Vec<Track>, String> },
    LyricsResult { req_gen: u64, track_key: String, is_preview: bool, res: Result<Option<LyricsPayload>, String> },
    LocalScanDone { req_gen: u64, result: LocalScanResult },
    ArtistResult { req_gen: u64, res: Result<ArtistPageData, String> },
    AlbumResult { req_gen: u64, res: Result<AlbumPageData, String> },
    FckResult { req_gen: u64, res: Result<(), String> },
    AuthResult(AuthResultMsg),
    GeniusCheckResult { token: String, res: Result<(), String> },
    WaveformResult { track_key: String, peaks_48: Vec<f32>, dur: i32 },
    PlaylistImportResult(Result<(String, Vec<Track>), String>),
    BackupImportResult(Result<(String, crate::models::ImportedPlaylistBackup), String>),
    StreamResolved { req_gen: u64, track_key: String, res: Result<ResolvedStream, String> },
}

thread_local! {
    pub static UI_EVENTS: RefCell<Vec<UiEvent>> = const { RefCell::new(Vec::new()) };
}

pub fn push_ui_event(ev: UiEvent) {
    let _ = slint::invoke_from_event_loop(move || {
        UI_EVENTS.with(|q| q.borrow_mut().push(ev));
    });
}

#[derive(Clone, Copy, Default)]
pub struct DirtyFlags {
    pub current: bool,
    pub queue: bool,
    pub saved: bool,
    pub disliked: bool,
    pub search: bool,
    pub history: bool,
    pub local: bool,
    pub catalog: bool,
    pub lyrics: bool,
    pub cache: bool,
    pub settings: bool,
    pub photo: bool,
}

impl DirtyFlags {
    pub fn all() -> Self {
        Self {
            current: true,
            queue: true,
            saved: true,
            disliked: true,
            search: true,
            history: true,
            local: true,
            catalog: true,
            lyrics: true,
            cache: true,
            settings: true,
            photo: true,
        }
    }

    pub fn any(&self) -> bool {
        self.current
            || self.queue
            || self.saved
            || self.disliked
            || self.search
            || self.history
            || self.local
            || self.catalog
            || self.lyrics
            || self.cache
            || self.settings
            || self.photo
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[derive(Clone, Debug)]
pub struct PhotoEntry {
    pub key: String,
    pub orig_url: String,
    pub fallback_url: String,
}

pub struct PhotoViewerState {
    pub open: bool,
    pub entries: Vec<PhotoEntry>,
    pub index: usize,
    pub caption: String,
    pub loading: bool,
    pub current_image: Option<Image>,
    pub photo_gen: u64,
    pub photo_gen_atomic: Arc<AtomicU64>,
    pub cache: HashMap<String, Image>,
}

impl Default for PhotoViewerState {
    fn default() -> Self {
        Self {
            open: false,
            entries: Vec::new(),
            index: 0,
            caption: String::new(),
            loading: false,
            current_image: None,
            photo_gen: 0,
            photo_gen_atomic: Arc::new(AtomicU64::new(0)),
            cache: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PlaybackContext {
    Wave,
    Saved,
    HistoryListened,
    HistorySearch,
    Search,
    Artist,
    Album,
    Local,
}

pub struct KaraokeRowsCache {
    pub track_key: String,
    pub lines_len: usize,
    pub rows: Vec<(bool, Option<usize>, u64, f32, f32, u64)>,
    pub local_mps: Vec<Option<f32>>,
    pub entry_to_disp: Vec<usize>,
    pub disp_to_non_gap: Vec<Option<usize>>,
    pub total_non_gap: usize,
    pub prefix_y_inact: Vec<f32>,
}

pub struct AppState {
    pub db: Database,
    pub cache: DiskCache,
    pub rt: Arc<Runtime>,
    pub sources: SourceClient,
    pub fck_enabled: bool,
    pub fck_status: String,
    pub fck_busy: bool,
    pub fck_gen: Arc<AtomicU64>,
    pub yandex_token: String,
    pub genius_token: String,
    pub hotkeys_strict: bool,
    pub output_devices: Vec<String>,
    pub active_output_device: String,
    pub play_gen: Arc<AtomicU64>,
    pub active_audio_stream_id: u64,
    pub prefetch_gen: Arc<AtomicU64>,
    pub active_is_fck_replacement: bool,
    pub active_fck_url: Option<String>,
    pub fck_mirror_tried_for_current: bool,
    pub fck_failed_for_current: bool,
    pub mp3_fallback_tried_for_current: bool,
    pub pending_fallback_seek_ms: Option<u64>,
    pub audio: AudioEngine,
    pub images: super::images::ImageCache,
    pub tracks: HashMap<String, Track>,
    pub wave_keys: Vec<String>,
    pub wave_fetched_keys: HashSet<String>,
    pub wave_fetched_order: HashMap<String, usize>,
    pub wave_cat_cache: HashMap<String, (Vec<String>, HashSet<String>, HashMap<String, usize>)>,
    pub history_playlist_keys: Vec<String>,
    pub search_result_keys: Vec<String>,
    pub playback_ctx: PlaybackContext,
    pub current_key: Option<String>,
    pub current_lyrics: LyricsPayload,
    pub lyrics_track_key: Option<String>,
    pub lyrics_model: Rc<VecModel<LyricLine>>,
    pub home_lyrics_model: Rc<VecModel<LyricLine>>,
    pub active_word_rows_model: Rc<VecModel<LyricWordRow>>,
    pub home_active_word_rows_model: Rc<VecModel<LyricWordRow>>,
    pub fs_word_row_models: RefCell<Vec<Rc<VecModel<LyricWord>>>>,
    pub fs_word_slots: RefCell<Vec<(usize, usize, WordTiming)>>,
    pub fs_word_cache_key: RefCell<Option<(String, usize, u64)>>,
    pub home_word_row_models: RefCell<Vec<Rc<VecModel<LyricWord>>>>,
    pub home_word_slots: RefCell<Vec<(usize, usize, WordTiming)>>,
    pub home_word_cache_key: RefCell<Option<(String, usize, u64)>>,
    pub karaoke_pause_gate: RefCell<Option<(String, usize, usize, u64)>>,
    pub karaoke_rows_cache: RefCell<Option<KaraokeRowsCache>>,
    pub karaoke_env_buf: RefCell<Vec<(u64, f32)>>,
    pub lyrics_loading: bool,
    pub lyrics_status: String,
    pub preview_lyrics_track_key: Option<String>,
    pub preview_lyrics: LyricsPayload,
    pub preview_lyrics_model: Rc<VecModel<LyricLine>>,
    pub preview_lyrics_loading: bool,
    pub preview_lyrics_status: String,
    pub preview_lyrics_gen: Arc<AtomicU64>,
    pub preview_lyrics_abort: Option<tokio::task::AbortHandle>,
    pub last_karaoke_active_idx: Cell<Option<i32>>,
    pub last_karaoke_disp_idx: Cell<Option<i32>>,
    pub last_karaoke_fill: Cell<f32>,
    pub last_karaoke_now_ms: Cell<u64>,
    pub lyrics_offset_ms: i64,
    pub lyrics_offset_pair: String,
    pub last_ui_offset_ms: Cell<Option<i64>>,
    pub last_ui_time_secs: Cell<i32>,
    pub last_ui_progress: Cell<f32>,
    pub last_ui_bass: Cell<f32>,
    pub last_ui_vocal: Cell<f32>,
    pub last_ui_waveform_key: RefCell<String>,
    pub last_ui_waveform_len: Cell<usize>,
    pub cached_cache_bytes: Cell<u64>,
    pub cache_stats_dirty: Cell<bool>,
    pub theme_previews_loaded: Cell<bool>,
    pub waveform_gen: Arc<AtomicU64>,
    pub local_scan_gen: Arc<AtomicU64>,
    pub active_stream_buf: Option<Arc<StreamBuffer>>,
    pub active_resolve_abort: Option<tokio::task::AbortHandle>,
    pub active_download_abort: Option<tokio::task::AbortHandle>,
    pub active_prefetch_abort: Option<tokio::task::AbortHandle>,
    pub active_lyrics_abort: Option<tokio::task::AbortHandle>,
    pub active_wave_abort: Option<tokio::task::AbortHandle>,
    pub active_feedback_abort: Option<tokio::task::AbortHandle>,
    pub last_play_start_at: Option<Instant>,
    pub prefetched_key: Option<String>,
    pub search_gen: Arc<AtomicU64>,
    pub wave_gen: Arc<AtomicU64>,
    pub lyrics_gen: Arc<AtomicU64>,
    pub cover_gen: Arc<AtomicU64>,
    pub cover_decode_sem: Arc<tokio::sync::Semaphore>,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub buffering_started_at: Option<Instant>,
    pub like_order: HashMap<String, (i32, i64, i64)>,
    pub saved_session_pinned: HashMap<String, (i32, i64, i64)>,
    pub is_shuffle: bool,
    pub is_repeat: bool,
    pub volume: f32,
    pub is_muted: bool,
    pub window_hidden: bool,
    pub window_minimized: bool,
    pub window_focused: bool,
    pub dirty: DirtyFlags,
    pub pending_ui_dirty: bool,
    pub auth_gen: Arc<AtomicU64>,
    pub last_blocked_artist: Option<(String, Option<String>)>,
    pub active_page: i32,
    pub nav_history: Vec<i32>,
    pub nav_index: usize,
    pub search_query: String,
    pub searching: bool,
    pub search_error: String,
    pub wave_loading: bool,
    pub wave_pending_refill: bool,
    pub wave_session_id: String,
    pub wave_session_seed: u64,
    pub wave_page: u32,
    pub wave_play_on_ready: bool,
    pub wave_refill_mode: bool,
    pub wave_topup_attempts: u8,
    pub wave_prewarm_idx: usize,
    pub wave_prewarm_last: Option<Instant>,
    pub wave_prewarm_inflight: bool,
    pub wave_seen_prev: HashSet<String>,
    pub wave_played_keys: HashSet<String>,
    pub wave_played_pairs: HashSet<String>,
    pub wave_session_artist_delta: HashMap<String, f32>,
    pub wave_session_genre_delta: HashMap<String, f32>,
    pub wave_session_disliked_keys: HashSet<String>,
    pub taste_cache: RefCell<Option<(Instant, Rc<crate::db::TasteProfile>)>>,
    pub active_wave_id: String,
    pub active_wave_title: String,
    pub last_disliked: Option<(String, Option<String>)>,
    pub media: Option<MediaSession>,
    pub play_history_row_id: Option<i64>,
    pub play_started_at: Option<Instant>,
    pub play_active_ms: Cell<u64>,
    pub play_resume_at: Cell<Option<Instant>>,
    pub last_elapsed_secs_before_switch: i32,
    pub local_count: i32,
    pub artist_page: ArtistPageData,
    pub artist_loading: bool,
    pub artist_error: String,
    pub album_page: AlbumPageData,
    pub album_loading: bool,
    pub album_error: String,
    pub artist_gen: Arc<AtomicU64>,
    pub album_gen: Arc<AtomicU64>,
    pub photo_viewer: PhotoViewerState,
    pub saved_show_all: bool,
    pub saved_search_query: String,
    pub saved_limit: usize,
    pub history_limit: usize,
    pub search_limit: usize,
    pub local_limit: usize,
    pub artist_chips_cache: RefCell<HashMap<(String, String), slint::ModelRc<crate::ArtistChip>>>,
}

impl AppState {
    pub fn current_track(&self) -> Option<&Track> {
        self.current_key.as_deref().and_then(|k| self.tracks.get(k))
    }

    pub fn uses_wave_queue(&self, ctx_len: usize) -> bool {
        matches!(self.playback_ctx, PlaybackContext::Wave)
            || (matches!(self.playback_ctx, PlaybackContext::Album) && ctx_len <= 1)
    }

    pub fn mark_all_dirty(&mut self) {
        self.dirty = DirtyFlags::all();
    }

    pub fn reset_play_clock(&self, playing: bool) {
        self.play_active_ms.set(0);
        self.play_resume_at.set(playing.then(Instant::now));
    }

    pub fn pause_play_clock(&self) {
        if let Some(at) = self.play_resume_at.take() {
            let add = at.elapsed().as_millis() as u64;
            self.play_active_ms.set(self.play_active_ms.get().saturating_add(add));
        }
    }

    pub fn resume_play_clock(&self) {
        if self.play_resume_at.get().is_none() {
            self.play_resume_at.set(Some(Instant::now()));
        }
    }

    pub fn take_play_elapsed_secs(&self) -> i32 {
        let mut ms = self.play_active_ms.get();
        if let Some(at) = self.play_resume_at.take() {
            ms = ms.saturating_add(at.elapsed().as_millis() as u64);
        }
        self.play_active_ms.set(0);
        (ms / 1000) as i32
    }
}
