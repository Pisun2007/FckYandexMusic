use std::ffi::c_void;
use std::sync::OnceLock;

use crate::models::{LyricEntry, Track, WordTiming};

const EXPECTED_ABI: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BloodLineSpan {
    start_ms: u64,
    end_ms: u64,
    text_off: u32,
    text_len: u32,
    word_start: u32,
    word_count: u32,
    has_explicit_end: u8,
    pad0: u8,
    pad1: u8,
    pad2: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BloodWordSpan {
    start_ms: u64,
    end_ms: u64,
    char_end: f32,
    pad0: u32,
    text_off: u32,
    text_len: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BloodTrackFilterFlags {
    duration_secs: i32,
    release_year: i32,
    liked: u8,
    disliked: u8,
    pad0: u8,
    pad1: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BloodTermWeight {
    pub hash: u64,
    pub weight: f32,
    pub pad0: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BloodTasteScoreInput {
    pub track_score: f32,
    pub has_track_score: u8,
    pub liked: u8,
    pub is_for_me: u8,
    pub pad0: u8,
    pub artist_score: f32,
    pub has_artist_score: u8,
    pub has_genre_score: u8,
    pub search_match_artist: u8,
    pub search_match_title: u8,
    pub genre_score: f32,
    pub pos_sim_boost: f32,
    pub neg_sim_penalty: f32,
    pub pos_artist_affinity: f32,
    pub neg_artist_affinity: f32,
    pub sem_pos: f32,
    pub sem_neg: f32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> isize;
    fn GetProcAddress(h_module: isize, lp_proc_name: *const u8) -> *const c_void;
}

type FnAbi = unsafe extern "C" fn() -> u32;
type FnThreadEnter = unsafe extern "C" fn() -> i32;
type FnThreadLeave = unsafe extern "C" fn();

type FnDspPreview = unsafe extern "C" fn(*const u8, usize, *mut f32, usize) -> i32;
type FnDspResample = unsafe extern "C" fn(*const f32, usize, *mut f32, usize) -> i32;

type FnLyrSyll = unsafe extern "C" fn(*const u8, usize) -> f32;
type FnLyrPause = unsafe extern "C" fn(*const u8, usize) -> f32;
type FnLyrPaywall = unsafe extern "C" fn(*const u8, usize) -> i32;
type FnLyrMismatch = unsafe extern "C" fn(*const u8, usize, *const u8, usize) -> i32;
type FnLyrSynth = unsafe extern "C" fn(
    *const u8,
    usize,
    u64,
    u64,
    u64,
    *mut BloodWordSpan,
    usize,
    *mut u8,
    usize,
    *mut u32,
    *mut u32,
) -> i32;
type FnLyrParse = unsafe extern "C" fn(
    *const u8,
    usize,
    i32,
    *mut BloodLineSpan,
    usize,
    *mut BloodWordSpan,
    usize,
    *mut u8,
    usize,
    *mut u32,
    *mut u32,
    *mut u32,
) -> i32;

type FnLyrStrOut = unsafe extern "C" fn(*const u8, usize, *mut u8, usize, *mut u32) -> i32;
type FnLyrAudsetScore = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
) -> i32;
type FnLyrDurCompat = unsafe extern "C" fn(u8, *const BloodLineSpan, usize, *const u8, usize, i32) -> i32;
type FnLyrPauseGate = unsafe extern "C" fn(
    *mut BloodWordSpan,
    usize,
    *const u8,
    usize,
    u64,
    u64,
    f32,
    u64,
    *const u64,
    usize,
    *const f32,
    usize,
    i32,
    u64,
    *mut u8,
    *mut i32,
    *mut u64,
) -> i32;

type FnWaveAllowed = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const BloodTrackFilterFlags,
    i32,
) -> i32;
type FnWaveDedup = unsafe extern "C" fn(u8, u8, u8, i32) -> i32;
type FnWaveSaturate = unsafe extern "C" fn(f32) -> f32;
type FnWaveScore = unsafe extern "C" fn(*const BloodTasteScoreInput) -> f32;
type FnWaveRawTerms = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    *const u8,
    usize,
    u8,
    i32,
    i32,
    *const u64,
    usize,
    *mut BloodTermWeight,
    usize,
    *mut u32,
) -> i32;
type FnWaveAppendSpaced = unsafe extern "C" fn(
    *const u64,
    usize,
    *const u64,
    usize,
    u32,
    *mut u32,
    usize,
    *mut u32,
) -> i32;
type FnWaveCapArtist = unsafe extern "C" fn(
    *const u64,
    usize,
    u32,
    u32,
    *mut u32,
    usize,
    *mut u32,
) -> i32;
type FnWavePickNext = unsafe extern "C" fn(
    *const u64,
    usize,
    *const u64,
    usize,
    *const u8,
    usize,
    i32,
    u64,
    *const u64,
    usize,
    *const u64,
    usize,
) -> i32;
type FnCensorVer = unsafe extern "C" fn(*const u8, usize, *const u8, usize) -> i32;
type FnCensorStrOut = unsafe extern "C" fn(*const u8, usize, *mut u8, usize, *mut u32) -> i32;

struct DspApi {
    enter: FnThreadEnter,
    leave: FnThreadLeave,
    preview: FnDspPreview,
    resample: FnDspResample,
}

struct LyricsApi {
    enter: FnThreadEnter,
    leave: FnThreadLeave,
    count_syllables: FnLyrSyll,
    pause_weight: FnLyrPause,
    is_paywall: FnLyrPaywall,
    version_mismatch: FnLyrMismatch,
    synthesize_words: FnLyrSynth,
    parse_lrc: FnLyrParse,
    parse_yrc: FnLyrParse,
    strip_html_tags: Option<FnLyrStrOut>,
    decode_html_entities: Option<FnLyrStrOut>,
    parse_genius_html: Option<FnLyrStrOut>,
    parse_audset_ru_lyrics_html: Option<FnLyrStrOut>,
    parse_lirik_web_id_html: Option<FnLyrStrOut>,
    parse_audset_ru_search_html: Option<FnLyrStrOut>,
    audset_match_score: Option<FnLyrAudsetScore>,
    clean_artist_noise: Option<FnLyrStrOut>,
    strip_title_parens: Option<FnLyrStrOut>,
    strip_title_noise: Option<FnLyrStrOut>,
    slugify_lirik: Option<FnLyrStrOut>,
    duration_compatible: Option<FnLyrDurCompat>,
    apply_clause_pause_gate: Option<FnLyrPauseGate>,
}

struct WaveApi {
    enter: FnThreadEnter,
    leave: FnThreadLeave,
    is_track_allowed: FnWaveAllowed,
    dedup_rank: FnWaveDedup,
    saturate_score: FnWaveSaturate,
    compute_taste_score: FnWaveScore,
    build_semantic_raw_terms: Option<FnWaveRawTerms>,
    append_spaced_deferred: Option<FnWaveAppendSpaced>,
    cap_per_artist: Option<FnWaveCapArtist>,
    pick_next_index: Option<FnWavePickNext>,
    censor_version_satisfies: Option<FnCensorVer>,
    censor_jsdelivr_mirror: Option<FnCensorStrOut>,
    censor_httpsify: Option<FnCensorStrOut>,
}

static DSP_API: OnceLock<Option<DspApi>> = OnceLock::new();
static LYRICS_API: OnceLock<Option<LyricsApi>> = OnceLock::new();
static WAVE_API: OnceLock<Option<WaveApi>> = OnceLock::new();

struct ThreadHookGuard {
    leaves: Vec<(usize, bool)>,
}

impl Drop for ThreadHookGuard {
    fn drop(&mut self) {
        for &(addr, ok) in &self.leaves {
            if ok {
                let f: FnThreadLeave = unsafe { std::mem::transmute(addr) };
                unsafe { f() };
            }
        }
    }
}

thread_local! {
    static BLOOD_THREAD_HOOKS: std::cell::RefCell<ThreadHookGuard> = const {
        std::cell::RefCell::new(ThreadHookGuard { leaves: Vec::new() })
    };
}

fn ensure_thread_hook(enter: FnThreadEnter, leave: FnThreadLeave) -> bool {
    BLOOD_THREAD_HOOKS.with(|cell| {
        let mut g = cell.borrow_mut();
        let target = leave as usize;
        if let Some(&(_, ok)) = g.leaves.iter().find(|&&(t, _)| t == target) {
            return ok;
        }
        let ok = unsafe { enter() } == 0;
        g.leaves.push((target, ok));
        ok
    })
}

#[cfg(windows)]
fn load_sibling_dll(name: &str) -> isize {
    use std::os::windows::ffi::OsStrExt;
    let mut candidates = Vec::with_capacity(2);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(name));
        }
    }
    candidates.push(std::path::PathBuf::from(name));
    for path in candidates {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let h = unsafe { LoadLibraryW(wide.as_ptr()) };
        if h != 0 {
            return h;
        }
    }
    0
}

#[cfg(not(windows))]
fn load_sibling_dll(_name: &str) -> isize {
    0
}

#[cfg(windows)]
unsafe fn sym<T: Copy>(h: isize, name: &[u8]) -> Option<T> {
    let ptr = unsafe { GetProcAddress(h, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

#[cfg(not(windows))]
unsafe fn sym<T: Copy>(_h: isize, _name: &[u8]) -> Option<T> {
    None
}

fn dsp_api() -> Option<&'static DspApi> {
    DSP_API
        .get_or_init(|| {
            let h = load_sibling_dll("fck_dsp.dll");
            if h == 0 {
                return None;
            }
            unsafe {
                let abi: FnAbi = sym(h, b"fck_dsp_abi_version\0")?;
                if abi() != EXPECTED_ABI {
                    return None;
                }
                Some(DspApi {
                    enter: sym(h, b"blood_thread_enter\0")?,
                    leave: sym(h, b"blood_thread_leave\0")?,
                    preview: sym(h, b"fck_dsp_preview_waveform\0")?,
                    resample: sym(h, b"fck_dsp_resample_waveform\0")?,
                })
            }
        })
        .as_ref()
}

fn lyrics_api() -> Option<&'static LyricsApi> {
    LYRICS_API
        .get_or_init(|| {
            let h = load_sibling_dll("fck_lyrics.dll");
            if h == 0 {
                return None;
            }
            unsafe {
                let abi: FnAbi = sym(h, b"fck_lyrics_abi_version\0")?;
                if abi() != EXPECTED_ABI {
                    return None;
                }
                Some(LyricsApi {
                    enter: sym(h, b"blood_thread_enter\0")?,
                    leave: sym(h, b"blood_thread_leave\0")?,
                    count_syllables: sym(h, b"fck_lyrics_count_syllables\0")?,
                    pause_weight: sym(h, b"fck_lyrics_punctuation_pause_weight\0")?,
                    is_paywall: sym(h, b"fck_lyrics_is_paywall\0")?,
                    version_mismatch: sym(h, b"fck_lyrics_has_version_mismatch\0")?,
                    synthesize_words: sym(h, b"fck_lyrics_synthesize_words\0")?,
                    parse_lrc: sym(h, b"fck_lyrics_parse_lrc\0")?,
                    parse_yrc: sym(h, b"fck_lyrics_parse_netease_yrc\0")?,
                    strip_html_tags: sym(h, b"fck_lyrics_strip_html_tags\0"),
                    decode_html_entities: sym(h, b"fck_lyrics_decode_html_entities\0"),
                    parse_genius_html: sym(h, b"fck_lyrics_parse_genius_html\0"),
                    parse_audset_ru_lyrics_html: sym(h, b"fck_lyrics_parse_audset_ru_lyrics_html\0"),
                    parse_lirik_web_id_html: sym(h, b"fck_lyrics_parse_lirik_web_id_html\0"),
                    parse_audset_ru_search_html: sym(h, b"fck_lyrics_parse_audset_ru_search_html\0"),
                    audset_match_score: sym(h, b"fck_lyrics_audset_match_score\0"),
                    clean_artist_noise: sym(h, b"fck_lyrics_clean_artist_noise\0"),
                    strip_title_parens: sym(h, b"fck_lyrics_strip_title_parens\0"),
                    strip_title_noise: sym(h, b"fck_lyrics_strip_title_noise\0"),
                    slugify_lirik: sym(h, b"fck_lyrics_slugify_lirik\0"),
                    duration_compatible: sym(h, b"fck_lyrics_duration_compatible\0"),
                    apply_clause_pause_gate: sym(h, b"fck_lyrics_apply_clause_pause_gate\0"),
                })
            }
        })
        .as_ref()
}

fn wave_api() -> Option<&'static WaveApi> {
    WAVE_API
        .get_or_init(|| {
            let h = load_sibling_dll("fck_wave_core.dll");
            if h == 0 {
                return None;
            }
            unsafe {
                let abi: FnAbi = sym(h, b"fck_wave_abi_version\0")?;
                if abi() != EXPECTED_ABI {
                    return None;
                }
                Some(WaveApi {
                    enter: sym(h, b"blood_thread_enter\0")?,
                    leave: sym(h, b"blood_thread_leave\0")?,
                    is_track_allowed: sym(h, b"fck_wave_is_track_allowed_for_taste\0")?,
                    dedup_rank: sym(h, b"fck_wave_dedup_rank\0")?,
                    saturate_score: sym(h, b"fck_wave_saturate_score\0")?,
                    compute_taste_score: sym(h, b"fck_wave_compute_taste_score\0")?,
                    build_semantic_raw_terms: sym(h, b"fck_wave_build_semantic_raw_terms\0"),
                    append_spaced_deferred: sym(h, b"fck_wave_append_spaced_deferred\0"),
                    cap_per_artist: sym(h, b"fck_wave_cap_per_artist\0"),
                    pick_next_index: sym(h, b"fck_wave_pick_next_index\0"),
                    censor_version_satisfies: sym(h, b"fck_censor_version_satisfies\0"),
                    censor_jsdelivr_mirror: sym(h, b"fck_censor_jsdelivr_mirror_url\0"),
                    censor_httpsify: sym(h, b"fck_censor_httpsify\0"),
                })
            }
        })
        .as_ref()
}

fn bytes_ptr(s: &[u8]) -> (*const u8, usize) {
    if s.is_empty() {
        (std::ptr::null(), 0)
    } else {
        (s.as_ptr(), s.len())
    }
}

pub fn preview_waveform(seed_key: &str, target_len: usize) -> Option<Vec<f32>> {
    if target_len == 0 {
        return Some(Vec::new());
    }
    let api = dsp_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (sp, sl) = bytes_ptr(seed_key.as_bytes());
    let mut out = vec![0.0_f32; target_len];
    let rc = unsafe { (api.preview)(sp, sl, out.as_mut_ptr(), out.len()) };
    (rc == 0).then_some(out)
}

pub fn resample_waveform(peaks: &[f32], target_len: usize) -> Option<Vec<f32>> {
    if target_len == 0 {
        return Some(Vec::new());
    }
    let api = dsp_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let pp = if peaks.is_empty() { std::ptr::null() } else { peaks.as_ptr() };
    let mut out = vec![0.0_f32; target_len];
    let rc = unsafe { (api.resample)(pp, peaks.len(), out.as_mut_ptr(), out.len()) };
    (rc == 0).then_some(out)
}

pub fn count_syllables(text: &str) -> Option<f32> {
    let api = lyrics_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (tp, tl) = bytes_ptr(text.as_bytes());
    Some(unsafe { (api.count_syllables)(tp, tl) })
}

pub fn punctuation_pause_weight(text: &str) -> Option<f32> {
    let api = lyrics_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (tp, tl) = bytes_ptr(text.as_bytes());
    Some(unsafe { (api.pause_weight)(tp, tl) })
}

pub fn is_paywall_lyrics(text: &str) -> Option<bool> {
    let api = lyrics_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (tp, tl) = bytes_ptr(text.as_bytes());
    let rc = unsafe { (api.is_paywall)(tp, tl) };
    (rc >= 0).then_some(rc != 0)
}

pub fn has_version_mismatch(want: &str, cand: &str) -> Option<bool> {
    let api = lyrics_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (wp, wl) = bytes_ptr(want.as_bytes());
    let (cp, cl) = bytes_ptr(cand.as_bytes());
    let rc = unsafe { (api.version_mismatch)(wp, wl, cp, cl) };
    (rc >= 0).then_some(rc != 0)
}

pub fn synthesized_words_with_window(
    text: &str,
    line_start_ms: u64,
    window: (u64, u64),
) -> Option<Vec<WordTiming>> {
    let api = lyrics_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (tp, tl) = bytes_ptr(text.as_bytes());
    let mut w_cap = (text.split_whitespace().count() + 8).max(32);
    let mut t_cap = (text.len() + 64).max(256);
    for _ in 0..3 {
        let mut words = vec![BloodWordSpan::default(); w_cap];
        let mut tbuf = vec![0u8; t_cap];
        let mut wc = 0u32;
        let mut tlen = 0u32;
        let rc = unsafe {
            (api.synthesize_words)(
                tp,
                tl,
                line_start_ms,
                window.0,
                window.1,
                words.as_mut_ptr(),
                words.len(),
                tbuf.as_mut_ptr(),
                tbuf.len(),
                &mut wc,
                &mut tlen,
            )
        };
        if rc == 0 {
            let mut out = Vec::with_capacity(wc as usize);
            for w in &words[..wc as usize] {
                let s = w.text_off as usize;
                let e = s.saturating_add(w.text_len as usize);
                if e > tlen as usize || e > tbuf.len() {
                    return None;
                }
                let seg = std::str::from_utf8(&tbuf[s..e]).ok()?.to_string();
                out.push(WordTiming {
                    text: seg,
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                    char_end: w.char_end,
                });
            }
            return Some(out);
        }
        if rc != -2 {
            return None;
        }
        w_cap *= 2;
        t_cap *= 2;
    }
    None
}

fn call_parse_lyrics(func: FnLyrParse, enter: FnThreadEnter, leave: FnThreadLeave, raw: &str, duration_secs: i32) -> Option<Vec<LyricEntry>> {
    if !ensure_thread_hook(enter, leave) { return None; }
    let (rp, rl) = bytes_ptr(raw.as_bytes());
    let mut l_cap = (raw.lines().count() + 16).max(64);
    let mut w_cap = (l_cap * 10).max(256);
    let mut t_cap = (raw.len().saturating_mul(2) + 512).max(4096);
    for _ in 0..3 {
        let mut lines = vec![BloodLineSpan::default(); l_cap];
        let mut words = vec![BloodWordSpan::default(); w_cap];
        let mut tbuf = vec![0u8; t_cap];
        let mut lc = 0u32;
        let mut wc = 0u32;
        let mut tlen = 0u32;
        let rc = unsafe {
            func(
                rp,
                rl,
                duration_secs,
                lines.as_mut_ptr(),
                lines.len(),
                words.as_mut_ptr(),
                words.len(),
                tbuf.as_mut_ptr(),
                tbuf.len(),
                &mut lc,
                &mut wc,
                &mut tlen,
            )
        };
        if rc == 0 {
            let mut out = Vec::with_capacity(lc as usize);
            let t_used = (tlen as usize).min(tbuf.len());
            let w_used = (wc as usize).min(words.len());
            for l in &lines[..lc as usize] {
                let ls = l.text_off as usize;
                let le = ls.saturating_add(l.text_len as usize);
                if le > t_used {
                    return None;
                }
                let text = std::str::from_utf8(&tbuf[ls..le]).ok()?.to_string();
                let ws = l.word_start as usize;
                let we = ws.saturating_add(l.word_count as usize);
                if we > w_used {
                    return None;
                }
                let mut w_vec = Vec::with_capacity(l.word_count as usize);
                for w in &words[ws..we] {
                    let s = w.text_off as usize;
                    let e = s.saturating_add(w.text_len as usize);
                    if e > t_used {
                        return None;
                    }
                    let wt = std::str::from_utf8(&tbuf[s..e]).ok()?.to_string();
                    w_vec.push(WordTiming {
                        text: wt,
                        start_ms: w.start_ms,
                        end_ms: w.end_ms,
                        char_end: w.char_end,
                    });
                }
                out.push(LyricEntry {
                    start_ms: l.start_ms,
                    end_ms: l.end_ms,
                    text,
                    words: w_vec,
                    has_explicit_end: l.has_explicit_end != 0,
                });
            }
            return Some(out);
        }
        if rc != -2 {
            return None;
        }
        l_cap *= 2;
        w_cap *= 2;
        t_cap *= 2;
    }
    None
}

pub fn parse_lrc(raw: &str, duration_secs: i32) -> Option<Vec<LyricEntry>> {
    let api = lyrics_api()?;
    call_parse_lyrics(api.parse_lrc, api.enter, api.leave, raw, duration_secs)
}

pub fn parse_netease_yrc(raw: &str, duration_secs: i32) -> Option<Vec<LyricEntry>> {
    let api = lyrics_api()?;
    call_parse_lyrics(api.parse_yrc, api.enter, api.leave, raw, duration_secs)
}

pub fn is_wave_track_allowed_for_taste(t: &Track, category_id: &str, current_year: i32) -> Option<bool> {
    let api = wave_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (tp, tl) = bytes_ptr(t.title.as_bytes());
    let (ap, al) = bytes_ptr(t.artist.as_bytes());
    let (alp, all) = bytes_ptr(t.album.as_bytes());
    let (vp, vl) = bytes_ptr(t.version.as_bytes());
    let (gp, gl) = bytes_ptr(t.genre.as_bytes());
    let (rp, rl) = bytes_ptr(t.region.as_bytes());
    let (cp, cl) = bytes_ptr(category_id.as_bytes());
    let flags = BloodTrackFilterFlags {
        duration_secs: t.duration_secs,
        release_year: t.release_year,
        liked: if t.liked { 1 } else { 0 },
        disliked: if t.disliked { 1 } else { 0 },
        pad0: 0,
        pad1: 0,
    };
    let rc = unsafe {
        (api.is_track_allowed)(
            tp, tl, ap, al, alp, all, vp, vl, gp, gl, rp, rl, cp, cl, &flags, current_year,
        )
    };
    (rc >= 0).then_some(rc != 0)
}

pub fn dedup_rank(t: &Track) -> Option<i32> {
    let api = wave_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    Some(unsafe {
        (api.dedup_rank)(
            if t.local_path.is_some() { 1 } else { 0 },
            if t.cached { 1 } else { 0 },
            if t.lossless { 1 } else { 0 },
            t.bitrate_kbps,
        )
    })
}

pub fn saturate_score(v: f32) -> Option<f32> {
    let api = wave_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    Some(unsafe { (api.saturate_score)(v) })
}

pub fn compute_taste_score(input: &BloodTasteScoreInput) -> Option<f32> {
    let api = wave_api()?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    Some(unsafe { (api.compute_taste_score)(input as *const BloodTasteScoreInput) })
}

pub fn fnv1a_u64(s: &str) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    h
}

fn call_str_out(
    func: FnLyrStrOut,
    enter: FnThreadEnter,
    leave: FnThreadLeave,
    input: &str,
    opt_mode: bool,
) -> Option<Option<String>> {
    if !ensure_thread_hook(enter, leave) {
        return None;
    }
    let (ip, il) = bytes_ptr(input.as_bytes());
    let mut cap = (input.len() + 64).max(256);
    for _ in 0..4 {
        let mut buf = vec![0u8; cap];
        let mut out_len = 0u32;
        let rc = unsafe { func(ip, il, buf.as_mut_ptr(), buf.len(), &mut out_len) };
        if opt_mode {
            if rc == 0 {
                return Some(None);
            }
            if rc == 1 {
                let n = (out_len as usize).min(buf.len());
                return std::str::from_utf8(&buf[..n]).ok().map(|s| Some(s.to_string()));
            }
        } else if rc == 0 {
            let n = (out_len as usize).min(buf.len());
            return std::str::from_utf8(&buf[..n]).ok().map(|s| Some(s.to_string()));
        }
        if rc != -2 {
            return None;
        }
        cap = cap.saturating_mul(2);
    }
    None
}

pub fn strip_html_tags(s: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.strip_html_tags?;
    call_str_out(func, api.enter, api.leave, s, false).flatten()
}

pub fn decode_html_entities(s: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.decode_html_entities?;
    call_str_out(func, api.enter, api.leave, s, false).flatten()
}

pub fn parse_genius_html(html: &str) -> Option<Option<Vec<String>>> {
    let api = lyrics_api()?;
    let func = api.parse_genius_html?;
    let res = call_str_out(func, api.enter, api.leave, html, true)?;
    Some(res.map(|s| s.lines().map(|l| l.to_string()).collect()))
}

pub fn parse_audset_ru_lyrics_html(html: &str) -> Option<Option<Vec<String>>> {
    let api = lyrics_api()?;
    let func = api.parse_audset_ru_lyrics_html?;
    let res = call_str_out(func, api.enter, api.leave, html, true)?;
    Some(res.map(|s| s.lines().map(|l| l.to_string()).collect()))
}

pub fn parse_lirik_web_id_html(html: &str) -> Option<Option<Vec<String>>> {
    let api = lyrics_api()?;
    let func = api.parse_lirik_web_id_html?;
    let res = call_str_out(func, api.enter, api.leave, html, true)?;
    Some(res.map(|s| s.lines().map(|l| l.to_string()).collect()))
}

pub fn parse_audset_ru_search_html(html: &str) -> Option<Vec<(String, String, String)>> {
    let api = lyrics_api()?;
    let func = api.parse_audset_ru_search_html?;
    let res = call_str_out(func, api.enter, api.leave, html, true)?;
    let Some(raw) = res else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.splitn(3, '\t');
        let id = parts.next().unwrap_or("").to_string();
        let title = parts.next().unwrap_or("").to_string();
        let artists = parts.next().unwrap_or("").to_string();
        if !id.is_empty() && !title.is_empty() {
            out.push((id, title, artists));
        }
    }
    Some(out)
}

pub fn audset_match_score(ct: &str, ca: &str, wt: &str, wa: &str) -> Option<Option<i32>> {
    let api = lyrics_api()?;
    let func = api.audset_match_score?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (p1, l1) = bytes_ptr(ct.as_bytes());
    let (p2, l2) = bytes_ptr(ca.as_bytes());
    let (p3, l3) = bytes_ptr(wt.as_bytes());
    let (p4, l4) = bytes_ptr(wa.as_bytes());
    let rc = unsafe { func(p1, l1, p2, l2, p3, l3, p4, l4) };
    Some((rc >= 0).then_some(rc))
}

pub fn clean_artist_noise(artist: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.clean_artist_noise?;
    call_str_out(func, api.enter, api.leave, artist, false).flatten()
}

pub fn strip_title_parens(title: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.strip_title_parens?;
    call_str_out(func, api.enter, api.leave, title, false).flatten()
}

pub fn strip_title_noise(title: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.strip_title_noise?;
    call_str_out(func, api.enter, api.leave, title, false).flatten()
}

pub fn slugify_lirik(s: &str) -> Option<String> {
    let api = lyrics_api()?;
    let func = api.slugify_lirik?;
    call_str_out(func, api.enter, api.leave, s, false).flatten()
}

pub fn lyrics_duration_compatible(has_synced: bool, lines: &[LyricEntry], duration_secs: i32) -> Option<bool> {
    let api = lyrics_api()?;
    let func = api.duration_compatible?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let mut meta = Vec::with_capacity(lines.len());
    let mut blob = Vec::new();
    for l in lines {
        let off = blob.len() as u32;
        blob.extend_from_slice(l.text.as_bytes());
        meta.push(BloodLineSpan {
            start_ms: l.start_ms,
            end_ms: l.end_ms,
            text_off: off,
            text_len: l.text.len() as u32,
            word_start: 0,
            word_count: l.words.len() as u32,
            has_explicit_end: if l.has_explicit_end { 1 } else { 0 },
            pad0: 0,
            pad1: 0,
            pad2: 0,
        });
    }
    let mp = if meta.is_empty() { std::ptr::null() } else { meta.as_ptr() };
    let (bp, bl) = bytes_ptr(&blob);
    let rc = unsafe { func(if has_synced { 1 } else { 0 }, mp, meta.len(), bp, bl, duration_secs) };
    (rc >= 0).then_some(rc != 0)
}

pub fn apply_clause_pause_gate(
    words: &mut [WordTiming],
    entry_idx: usize,
    raw_end_ms: u64,
    local_mps: f32,
    now_ms: u64,
    env: &[(u64, f32)],
    existing_split_idx: i32,
    existing_resumed_ms: u64,
) -> Option<(bool, i32, u64)> {
    let api = lyrics_api()?;
    let func = api.apply_clause_pause_gate?;
    if words.len() < 2 || env.is_empty() {
        return Some((false, -1, 0));
    }
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let mut meta = Vec::with_capacity(words.len());
    let mut blob = Vec::new();
    for w in words.iter() {
        let off = blob.len() as u32;
        blob.extend_from_slice(w.text.as_bytes());
        meta.push(BloodWordSpan {
            start_ms: w.start_ms,
            end_ms: w.end_ms,
            char_end: w.char_end,
            pad0: 0,
            text_off: off,
            text_len: w.text.len() as u32,
        });
    }
    let env_ms: Vec<u64> = env.iter().map(|(t, _)| *t).collect();
    let env_val: Vec<f32> = env.iter().map(|(_, e)| *e).collect();
    let (bp, bl) = bytes_ptr(&blob);
    let mut out_upd = 0u8;
    let mut out_si = -1i32;
    let mut out_res = 0u64;
    let rc = unsafe {
        func(
            meta.as_mut_ptr(),
            meta.len(),
            bp,
            bl,
            entry_idx as u64,
            raw_end_ms,
            local_mps,
            now_ms,
            env_ms.as_ptr(),
            env_ms.len(),
            env_val.as_ptr(),
            env_val.len(),
            existing_split_idx,
            existing_resumed_ms,
            &mut out_upd,
            &mut out_si,
            &mut out_res,
        )
    };
    if rc != 0 {
        return None;
    }
    for (w, m) in words.iter_mut().zip(meta.iter()) {
        w.start_ms = m.start_ms;
        w.end_ms = m.end_ms;
    }
    Some((out_upd != 0, out_si, out_res))
}

pub fn build_semantic_raw_terms(
    title: &str,
    version: &str,
    album: &str,
    label: &str,
    genre: &str,
    explicit: bool,
    release_year: i32,
    duration_secs: i32,
    lyrics_tokens: &[u64],
) -> Option<Vec<(u64, f32)>> {
    let api = wave_api()?;
    let func = api.build_semantic_raw_terms?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (p1, l1) = bytes_ptr(title.as_bytes());
    let (p2, l2) = bytes_ptr(version.as_bytes());
    let (p3, l3) = bytes_ptr(album.as_bytes());
    let (p4, l4) = bytes_ptr(label.as_bytes());
    let (p5, l5) = bytes_ptr(genre.as_bytes());
    let lp = if lyrics_tokens.is_empty() { std::ptr::null() } else { lyrics_tokens.as_ptr() };
    let mut cap = (lyrics_tokens.len() + 48).max(64);
    for _ in 0..3 {
        let mut out = vec![BloodTermWeight::default(); cap];
        let mut out_len = 0u32;
        let rc = unsafe {
            func(
                p1, l1, p2, l2, p3, l3, p4, l4, p5, l5,
                if explicit { 1 } else { 0 },
                release_year,
                duration_secs,
                lp,
                lyrics_tokens.len(),
                out.as_mut_ptr(),
                out.len(),
                &mut out_len,
            )
        };
        if rc == 0 {
            let n = (out_len as usize).min(out.len());
            return Some(out[..n].iter().map(|tw| (tw.hash, tw.weight)).collect());
        }
        if rc != -2 {
            return None;
        }
        cap *= 2;
    }
    None
}

pub fn append_spaced_deferred(
    tail_hashes: &[u64],
    deferred_hashes: &[u64],
    artist_gap: usize,
) -> Option<Vec<usize>> {
    if deferred_hashes.is_empty() {
        return Some(Vec::new());
    }
    let api = wave_api()?;
    let func = api.append_spaced_deferred?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let tp = if tail_hashes.is_empty() { std::ptr::null() } else { tail_hashes.as_ptr() };
    let mut out = vec![0u32; deferred_hashes.len()];
    let mut out_len = 0u32;
    let rc = unsafe {
        func(
            tp,
            tail_hashes.len(),
            deferred_hashes.as_ptr(),
            deferred_hashes.len(),
            artist_gap as u32,
            out.as_mut_ptr(),
            out.len(),
            &mut out_len,
        )
    };
    if rc != 0 {
        return None;
    }
    let n = (out_len as usize).min(out.len());
    Some(out[..n].iter().map(|&i| i as usize).collect())
}

pub fn cap_per_artist_indices(
    artist_hashes: &[u64],
    max_per_artist: usize,
    limit: usize,
) -> Option<Vec<usize>> {
    if artist_hashes.is_empty() || limit == 0 {
        return Some(Vec::new());
    }
    let api = wave_api()?;
    let func = api.cap_per_artist?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let mut out = vec![0u32; limit.min(artist_hashes.len())];
    let mut out_len = 0u32;
    let rc = unsafe {
        func(
            artist_hashes.as_ptr(),
            artist_hashes.len(),
            max_per_artist as u32,
            limit as u32,
            out.as_mut_ptr(),
            out.len(),
            &mut out_len,
        )
    };
    if rc != 0 {
        return None;
    }
    let n = (out_len as usize).min(out.len());
    Some(out[..n].iter().map(|&i| i as usize).collect())
}

pub fn pick_next_from_wave_index(
    key_hashes: &[u64],
    pair_hashes: &[u64],
    disliked_flags: &[u8],
    current_idx: i32,
    cur_pair_hash: u64,
    played_keys: &[u64],
    played_pairs: &[u64],
) -> Option<Option<usize>> {
    let api = wave_api()?;
    let func = api.pick_next_index?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let kp = if key_hashes.is_empty() { std::ptr::null() } else { key_hashes.as_ptr() };
    let pp = if pair_hashes.is_empty() { std::ptr::null() } else { pair_hashes.as_ptr() };
    let dp = if disliked_flags.is_empty() { std::ptr::null() } else { disliked_flags.as_ptr() };
    let pkp = if played_keys.is_empty() { std::ptr::null() } else { played_keys.as_ptr() };
    let ppp = if played_pairs.is_empty() { std::ptr::null() } else { played_pairs.as_ptr() };
    let rc = unsafe {
        func(
            kp, key_hashes.len(),
            pp, pair_hashes.len(),
            dp, disliked_flags.len(),
            current_idx,
            cur_pair_hash,
            pkp, played_keys.len(),
            ppp, played_pairs.len(),
        )
    };
    Some((rc >= 0).then_some(rc as usize))
}

pub fn censor_version_satisfies(actual: &str, constraint: &str) -> Option<bool> {
    let api = wave_api()?;
    let func = api.censor_version_satisfies?;
    if !ensure_thread_hook(api.enter, api.leave) { return None; }
    let (p1, l1) = bytes_ptr(actual.as_bytes());
    let (p2, l2) = bytes_ptr(constraint.as_bytes());
    let rc = unsafe { func(p1, l1, p2, l2) };
    (rc >= 0).then_some(rc != 0)
}

pub fn censor_jsdelivr_mirror_url(url: &str) -> Option<Option<String>> {
    let api = wave_api()?;
    let func = api.censor_jsdelivr_mirror?;
    call_str_out(func, api.enter, api.leave, url, true)
}

pub fn censor_httpsify(url: &str) -> Option<String> {
    let api = wave_api()?;
    let func = api.censor_httpsify?;
    call_str_out(func, api.enter, api.leave, url, false).flatten()
}
