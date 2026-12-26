use std::cell::UnsafeCell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::models::resample_waveform;

pub enum AudioSourceInput {
    LocalFile {
        track_key: String,
        path: PathBuf,
        ext: String,
    },
    Streaming {
        track_key: String,
        stream: Arc<StreamBuffer>,
        ext: String,
    },
}

pub enum AudioCmd {
    Play { stream_id: u64, input: AudioSourceInput },
    Pause,
    Resume,
    Stop,
    SeekMs(u64),
    SetVolume(f32),
    SetOutputDevice(Option<String>),
}

pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let t = name.trim();
                if !t.is_empty() && !out.iter().any(|x| x == t) {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioErrorKind {
    Codec,
    Network,
    Device,
    NotFound,
}

#[derive(Clone, Debug)]
pub enum AudioEvent {
    StateChanged { stream_id: u64, track_key: String, playing: bool, buffering: bool },
    Duration { stream_id: u64, track_key: String, duration_secs: i32 },
    Waveform { track_key: String, peaks_48: Vec<f32>, gain: f32, duration_secs: i32 },
    Ended { stream_id: u64, track_key: String },
    Error { stream_id: u64, track_key: String, kind: AudioErrorKind, message: String },
}

pub struct StreamInner {
    pub data: Vec<u8>,
    pub shared_done: Option<Arc<Vec<u8>>>,
    pub total_len: Option<u64>,
    pub done: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

impl StreamInner {
    fn bytes(&self) -> &[u8] {
        if let Some(ref arc) = self.shared_done {
            arc.as_slice()
        } else {
            self.data.as_slice()
        }
    }
}

pub struct StreamBuffer {
    inner: Mutex<StreamInner>,
    cv: Condvar,
    interrupt_pending: AtomicBool,
}

impl StreamBuffer {
    pub fn new(total_len: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StreamInner {
                data: Vec::with_capacity(256 * 1024),
                shared_done: None,
                total_len,
                done: false,
                cancelled: false,
                error: None,
            }),
            cv: Condvar::new(),
            interrupt_pending: AtomicBool::new(false),
        })
    }

    pub fn notify_interrupt(&self) {
        self.interrupt_pending.store(true, Ordering::Release);
        self.cv.notify_all();
    }

    pub fn clear_interrupt(&self) {
        self.interrupt_pending.store(false, Ordering::Release);
    }

    pub fn set_total_len(&self, total_len: Option<u64>) {
        if let Some(len) = total_len {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.total_len = Some(len);
            self.cv.notify_all();
        }
    }

    pub fn push(&self, chunk: &[u8]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.data.extend_from_slice(chunk);
        self.cv.notify_all();
    }

    pub fn finish(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.done = true;
        if g.shared_done.is_none() && !g.data.is_empty() {
            let moved = std::mem::take(&mut g.data);
            g.shared_done = Some(Arc::new(moved));
        }
        if g.total_len.is_none() {
            g.total_len = Some(g.bytes().len() as u64);
        }
        self.cv.notify_all();
    }

    pub fn fail(&self, err: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.error = Some(err);
        g.done = true;
        self.cv.notify_all();
    }

    pub fn cancel(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.cancelled = true;
        self.cv.notify_all();
    }

    pub fn take_bytes_if_complete(&self) -> Option<Arc<Vec<u8>>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.done && g.error.is_none() && !g.cancelled {
            g.shared_done.as_ref().filter(|a| !a.is_empty()).cloned()
        } else {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).bytes().len()
    }

    pub fn peek_head(&self, max_len: usize) -> Vec<u8> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = g.bytes();
        let n = bytes.len().min(max_len);
        bytes[..n].to_vec()
    }

    pub fn is_done(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).done
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).cancelled
    }

    pub fn error(&self) -> Option<String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).error.clone()
    }
}

struct StreamReader {
    buf: Arc<StreamBuffer>,
    pos: u64,
    in_probe: Arc<AtomicBool>,
    is_mp4: bool,
}

impl Read for StreamReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut g = self.buf.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stall_start = Instant::now();
        let probing = self.in_probe.load(Ordering::Relaxed);
        let max_wait = if probing && !self.is_mp4 {
            Duration::from_secs(4)
        } else {
            Duration::from_secs(8)
        };
        loop {
            if g.cancelled {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if !self.in_probe.load(Ordering::Relaxed)
                && self.buf.interrupt_pending.swap(false, Ordering::AcqRel)
            {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
            }
            let bytes = g.bytes();
            let p = self.pos as usize;
            if p < bytes.len() {
                let n = (bytes.len() - p).min(out.len());
                out[..n].copy_from_slice(&bytes[p..p + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            if g.done {
                if let Some(err) = &g.error {
                    return Err(io::Error::new(io::ErrorKind::Other, err.clone()));
                }
                return Ok(0);
            }
            if self.in_probe.load(Ordering::Relaxed)
                && !self.is_mp4
                && p > bytes.len().saturating_add(64 * 1024)
            {
                return Ok(0);
            }
            if stall_start.elapsed() >= max_wait {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Таймаут буферизации аудиопотока",
                ));
            }
            let (ng, _) = self
                .buf
                .cv
                .wait_timeout(g, Duration::from_millis(80))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let g = self.buf.inner.lock().unwrap_or_else(|e| e.into_inner());
        let known_len = match from {
            SeekFrom::End(_) if g.total_len.is_none() && !g.done => {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "unknown stream length"));
            }
            _ => g.total_len.unwrap_or(g.bytes().len() as u64) as i64,
        };
        let next = match from {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(d) => self.pos as i64 + d,
            SeekFrom::End(d) => known_len + d,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

impl MediaSource for StreamReader {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.buf.inner.lock().unwrap_or_else(|e| e.into_inner()).total_len
    }
}

fn sniff_audio_ext(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 4 && &head[..4] == b"fLaC" {
        return Some("flac");
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if head.len() >= 4 && &head[..4] == b"OggS" {
        return Some("ogg");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return Some("wav");
    }
    if head.len() >= 3 && &head[..3] == b"ID3" {
        return Some("mp3");
    }
    if head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0 {
        let layer = (head[1] >> 1) & 0x03;
        return Some(if layer == 0 { "aac" } else { "mp3" });
    }
    None
}

#[repr(align(64))]
struct AlignedAtomicUsize(AtomicUsize);

struct SpscRing {
    buf: Box<[UnsafeCell<f32>]>,
    cap: usize,
    head: AlignedAtomicUsize,
    tail: AlignedAtomicUsize,
    flush_epoch: AtomicU64,
    consumer_epoch: AtomicU64,
}

unsafe impl Send for SpscRing {}
unsafe impl Sync for SpscRing {}

impl SpscRing {
    fn new(capacity: usize) -> Self {
        let cap = capacity.saturating_add(1).max(2);
        let buf: Vec<UnsafeCell<f32>> = (0..cap).map(|_| UnsafeCell::new(0.0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            cap,
            head: AlignedAtomicUsize(AtomicUsize::new(0)),
            tail: AlignedAtomicUsize(AtomicUsize::new(0)),
            flush_epoch: AtomicU64::new(0),
            consumer_epoch: AtomicU64::new(0),
        }
    }

    fn check_flush(&self) {
        let fe = self.flush_epoch.load(Ordering::Acquire);
        if self.consumer_epoch.load(Ordering::Relaxed) != fe {
            let h = self.head.0.load(Ordering::Acquire);
            self.tail.0.store(h, Ordering::Release);
            self.consumer_epoch.store(fe, Ordering::Release);
        }
    }

    fn pop_slice(&self, dst: &mut [f32]) -> usize {
        self.check_flush();
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        let avail = if h >= t { h - t } else { self.cap - t + h };
        let n = avail.min(dst.len());
        let mut idx = t;
        for out in &mut dst[..n] {
            *out = unsafe { *self.buf[idx].get() };
            idx += 1;
            if idx == self.cap {
                idx = 0;
            }
        }
        if n > 0 {
            self.tail.0.store(idx, Ordering::Release);
        }
        n
    }

    fn len(&self) -> usize {
        let h = self.head.0.load(Ordering::Relaxed);
        let t = self.tail.0.load(Ordering::Acquire);
        if h >= t { h - t } else { self.cap - t + h }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn free(&self) -> usize {
        (self.cap - 1).saturating_sub(self.len())
    }

    fn clear(&self) {
        self.flush_epoch.fetch_add(1, Ordering::Release);
    }

    fn push_slice(&self, src: &[f32]) -> usize {
        let ep_before = self.flush_epoch.load(Ordering::Acquire);
        let n = src.len().min(self.free());
        let mut h = self.head.0.load(Ordering::Relaxed);
        for &s in &src[..n] {
            unsafe {
                *self.buf[h].get() = s;
            }
            h += 1;
            if h == self.cap {
                h = 0;
            }
        }
        if self.flush_epoch.load(Ordering::Acquire) != ep_before {
            return n;
        }
        self.head.0.store(h, Ordering::Release);
        n
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VocalTelemetry {
    pub vocal_energy: f32,
    pub vocal_onset: f32,
    pub bass_energy: f32,
}

#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn lowpass(sample_rate: f32, freq_hz: f32, q: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        let f = freq_hz.clamp(20.0, sr * 0.45);
        let w0 = 2.0 * std::f32::consts::PI * f / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w) * 0.5) / a0,
            b1: (1.0 - cos_w) / a0,
            b2: ((1.0 - cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn highpass(sample_rate: f32, freq_hz: f32, q: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        let f = freq_hz.clamp(20.0, sr * 0.45);
        let w0 = 2.0 * std::f32::consts::PI * f / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w) * 0.5) / a0,
            b1: (-(1.0 + cos_w)) / a0,
            b2: ((1.0 + cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if y.is_finite() { y } else { 0.0 }
    }
}

pub struct VocalAnalyzer {
    sample_rate: f32,
    hp_vocal: Biquad,
    lp_vocal: Biquad,
    lp_bass: Biquad,
    env_vocal: f32,
    env_bass: f32,
    env_onset: f32,
    peak_vocal: f32,
    peak_bass: f32,
    prev_vocal_norm: f32,
}

impl VocalAnalyzer {
    pub fn new(sample_rate: u32) -> Self {
        let sr = (sample_rate.max(8000)) as f32;
        Self {
            sample_rate: sr,
            hp_vocal: Biquad::highpass(sr, 300.0, 0.7071),
            lp_vocal: Biquad::lowpass(sr, 3400.0, 0.7071),
            lp_bass: Biquad::lowpass(sr, 150.0, 0.7071),
            env_vocal: 0.0,
            env_bass: 0.0,
            env_onset: 0.0,
            peak_vocal: 0.08,
            peak_bass: 0.12,
            prev_vocal_norm: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.hp_vocal.reset();
        self.lp_vocal.reset();
        self.lp_bass.reset();
        self.env_vocal = 0.0;
        self.env_bass = 0.0;
        self.env_onset = 0.0;
        self.prev_vocal_norm = 0.0;
    }

    pub fn process_interleaved(&mut self, samples: &[f32], channels: usize) -> VocalTelemetry {
        let ch = channels.max(1);
        let frames = samples.len() / ch;
        if frames == 0 {
            return VocalTelemetry {
                vocal_energy: self.env_vocal,
                vocal_onset: self.env_onset,
                bass_energy: self.env_bass,
            };
        }
        let mut mid_sq = 0.0f32;
        let mut side_sq = 0.0f32;
        let mut bass_sq = 0.0f32;
        for f in samples.chunks_exact(ch) {
            let (mid, side) = if ch >= 2 {
                let l = f[0];
                let r = f[1];
                (0.5 * (l + r), 0.5 * (l - r))
            } else {
                (f[0], 0.0)
            };
            let v = self.lp_vocal.process(self.hp_vocal.process(mid));
            let b = self.lp_bass.process(mid);
            mid_sq += v * v;
            side_sq += side * side;
            bass_sq += b * b;
        }
        let inv_n = 1.0 / (frames as f32);
        let mid_rms = (mid_sq * inv_n).sqrt();
        let side_rms = (side_sq * inv_n).sqrt();
        let bass_rms = (bass_sq * inv_n).sqrt();
        let vocal_raw = (mid_rms - 0.55 * side_rms).max(0.0);

        let dt = (frames as f32) / self.sample_rate;
        let peak_decay = (-dt / 6.0).exp();
        self.peak_vocal = (self.peak_vocal * peak_decay).max(vocal_raw).max(0.04);
        self.peak_bass = (self.peak_bass * peak_decay).max(bass_rms).max(0.06);

        let v_norm = (vocal_raw / self.peak_vocal).clamp(0.0, 1.0);
        let b_norm = (bass_rms / self.peak_bass).clamp(0.0, 1.0);

        let atk_v = 1.0 - (-dt / 0.022).exp();
        let rel_v = 1.0 - (-dt / 0.140).exp();
        let k_v = if v_norm > self.env_vocal { atk_v } else { rel_v };
        self.env_vocal += (v_norm - self.env_vocal) * k_v;

        let atk_b = 1.0 - (-dt / 0.020).exp();
        let rel_b = 1.0 - (-dt / 0.160).exp();
        let k_b = if b_norm > self.env_bass { atk_b } else { rel_b };
        self.env_bass += (b_norm - self.env_bass) * k_b;

        let rise = (v_norm - self.prev_vocal_norm).max(0.0);
        self.prev_vocal_norm = v_norm;
        let onset_decay = (-dt / 0.110).exp();
        self.env_onset = (self.env_onset * onset_decay).max((rise * 3.0).clamp(0.0, 1.0));

        VocalTelemetry {
            vocal_energy: self.env_vocal.clamp(0.0, 1.0),
            vocal_onset: self.env_onset.clamp(0.0, 1.0),
            bass_energy: self.env_bass.clamp(0.0, 1.0),
        }
    }

}

struct SharedOutput {
    ring: SpscRing,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    paused: AtomicBool,
    device_broken: AtomicBool,
    played_frames: AtomicU64,
    base_seek_ms: AtomicU64,
    last_live_ms: AtomicU64,
    output_latency_ms: AtomicU64,
    callback_ticks: AtomicU64,
    created_at: Instant,
    last_cb_ms: AtomicU64,
    vocal_energy_bits: Arc<AtomicU32>,
    vocal_onset_bits: Arc<AtomicU32>,
    bass_energy_bits: Arc<AtomicU32>,
    out_rate: u32,
    out_channels: usize,
}

impl SharedOutput {
    fn callback_stalled(&self, max_idle_ms: u64) -> bool {
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        if now_ms < max_idle_ms {
            return false;
        }
        let last = self.last_cb_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last) >= max_idle_ms
    }
    fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }
    fn set_volume(&self, v: f32) {
        self.volume_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    fn live_position_ms(&self) -> u64 {
        let base = self.base_seek_ms.load(Ordering::Acquire);
        let played = (self.played_frames.load(Ordering::Acquire) * 1000) / (self.out_rate.max(1) as u64);
        let latency = self.output_latency_ms.load(Ordering::Relaxed);
        let raw = base.saturating_add(played).saturating_sub(latency);
        let prev = self.last_live_ms.fetch_max(raw, Ordering::AcqRel);
        prev.max(raw)
    }
    fn set_telemetry(&self, t: VocalTelemetry) {
        self.vocal_energy_bits.store(t.vocal_energy.to_bits(), Ordering::Relaxed);
        self.vocal_onset_bits.store(t.vocal_onset.to_bits(), Ordering::Relaxed);
        self.bass_energy_bits.store(t.bass_energy.to_bits(), Ordering::Relaxed);
    }
}

pub struct AudioEngine {
    cmd_tx: Sender<AudioCmd>,
    pub event_rx: Receiver<AudioEvent>,
    position_ms: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
    has_track: Arc<AtomicBool>,
    pending_seek: Arc<AtomicU64>,
    vocal_energy_bits: Arc<AtomicU32>,
    vocal_onset_bits: Arc<AtomicU32>,
    bass_energy_bits: Arc<AtomicU32>,
    shared_output: Arc<Mutex<Option<Arc<SharedOutput>>>>,
    active_stream: Arc<Mutex<Option<Arc<StreamBuffer>>>>,
    latest_stream_id: Arc<AtomicU64>,
}

const NO_PENDING_SEEK: u64 = u64::MAX;

impl AudioEngine {
    pub fn start(initial_device: Option<String>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();
        let (event_tx, event_rx) = mpsc::channel::<AudioEvent>();
        let position_ms = Arc::new(AtomicU64::new(0));
        let playing = Arc::new(AtomicBool::new(false));
        let has_track = Arc::new(AtomicBool::new(false));
        let pending_seek = Arc::new(AtomicU64::new(NO_PENDING_SEEK));
        let vocal_energy_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let vocal_onset_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let bass_energy_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let shared_output: Arc<Mutex<Option<Arc<SharedOutput>>>> = Arc::new(Mutex::new(None));
        let active_stream: Arc<Mutex<Option<Arc<StreamBuffer>>>> = Arc::new(Mutex::new(None));
        let latest_stream_id = Arc::new(AtomicU64::new(0));

        let pos_bg = Arc::clone(&position_ms);
        let play_bg = Arc::clone(&playing);
        let has_bg = Arc::clone(&has_track);
        let seek_bg = Arc::clone(&pending_seek);
        let ve_bg = Arc::clone(&vocal_energy_bits);
        let vo_bg = Arc::clone(&vocal_onset_bits);
        let be_bg = Arc::clone(&bass_energy_bits);
        let so_bg = Arc::clone(&shared_output);
        let as_bg = Arc::clone(&active_stream);
        let lsid_bg = Arc::clone(&latest_stream_id);

        thread::Builder::new()
            .name("FckYandex-audio".into())
            .spawn(move || {
                run_audio_thread(
                    cmd_rx,
                    event_tx,
                    pos_bg,
                    play_bg,
                    has_bg,
                    seek_bg,
                    ve_bg,
                    vo_bg,
                    be_bg,
                    so_bg,
                    as_bg,
                    lsid_bg,
                    initial_device,
                )
            })
            .expect("audio thread spawn failed");

        Self {
            cmd_tx,
            event_rx,
            position_ms,
            playing,
            has_track,
            pending_seek,
            vocal_energy_bits,
            vocal_onset_bits,
            bass_energy_bits,
            shared_output,
            active_stream,
            latest_stream_id,
        }
    }

    pub fn next_stream_id(&self) -> u64 {
        self.latest_stream_id.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn stop(&self) -> u64 {
        let next_id = self.latest_stream_id.fetch_add(1, Ordering::AcqRel) + 1;
        self.pending_seek.store(NO_PENDING_SEEK, Ordering::Release);
        self.playing.store(false, Ordering::Relaxed);
        if let Some(sb) = self.active_stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            sb.cancel();
        }
        if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            sh.paused.store(true, Ordering::Relaxed);
            sh.last_live_ms.store(0, Ordering::Release);
            sh.ring.clear();
        }
        let _ = self.cmd_tx.send(AudioCmd::Stop);
        next_id
    }

    pub fn vocal_telemetry(&self) -> VocalTelemetry {
        VocalTelemetry {
            vocal_energy: f32::from_bits(self.vocal_energy_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0),
            vocal_onset: f32::from_bits(self.vocal_onset_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0),
            bass_energy: f32::from_bits(self.bass_energy_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0),
        }
    }

    pub fn send(&self, cmd: AudioCmd) {
        match &cmd {
            AudioCmd::Pause => {
                self.playing.store(false, Ordering::Relaxed);
                if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sh.paused.store(true, Ordering::Relaxed);
                }
            }
            AudioCmd::Resume => {
                self.playing.store(true, Ordering::Relaxed);
                if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sh.paused.store(false, Ordering::Relaxed);
                }
            }
            AudioCmd::SeekMs(ms) => {
                self.pending_seek.store(*ms, Ordering::Release);
                self.position_ms.store(*ms, Ordering::Relaxed);
                if let Some(sb) = self.active_stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sb.notify_interrupt();
                }
            }
            AudioCmd::Stop => {
                self.latest_stream_id.fetch_add(1, Ordering::AcqRel);
                self.pending_seek.store(NO_PENDING_SEEK, Ordering::Release);
                self.playing.store(false, Ordering::Relaxed);
                if let Some(sb) = self.active_stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sb.cancel();
                }
                if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sh.paused.store(true, Ordering::Relaxed);
                    sh.last_live_ms.store(0, Ordering::Release);
                    sh.ring.clear();
                }
            }
            AudioCmd::Play { stream_id, .. } => {
                self.latest_stream_id.fetch_max(*stream_id, Ordering::AcqRel);
                if let Some(sb) = self.active_stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sb.cancel();
                }
            }
            _ => {}
        }
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn clear_pending_seek(&self) {
        self.pending_seek.store(NO_PENDING_SEEK, Ordering::Release);
    }

    pub fn has_loaded_track(&self) -> bool {
        self.has_track.load(Ordering::Relaxed)
    }

    pub fn position_ms(&self) -> u64 {
        let ps = self.pending_seek.load(Ordering::Acquire);
        if ps != NO_PENDING_SEEK {
            return ps;
        }
        if self.has_track.load(Ordering::Relaxed) {
            if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let live = sh.live_position_ms();
                self.position_ms.store(live, Ordering::Relaxed);
                return live;
            }
        }
        self.position_ms.load(Ordering::Relaxed)
    }
}

fn find_output_device(preferred: Option<&str>) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    if let Some(want) = preferred.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Ok(devs) = host.output_devices() {
            for d in devs {
                if d.name().ok().as_deref() == Some(want) {
                    return Ok(d);
                }
            }
        }
    }
    host.default_output_device()
        .ok_or_else(|| "Не найдено аудиоустройство вывода".to_string())
}

fn update_output_latency(shared: &SharedOutput, info: &cpal::OutputCallbackInfo) {
    let ts = info.timestamp();
    if let Some(lat) = ts.playback.duration_since(&ts.callback) {
        let ms = ((lat.as_secs_f64() * 1000.0).clamp(0.0, 340.0) as u64).saturating_add(110);
        let prev = shared.output_latency_ms.load(Ordering::Relaxed);
        let next = if prev == 0 {
            ms
        } else {
            (prev * 7 + ms * 3) / 10
        };
        shared.output_latency_ms.store(next.clamp(110, 450), Ordering::Relaxed);
    }
}

struct GainRamp {
    current: f32,
    step_per_frame: f32,
    last_target: f32,
}

impl GainRamp {
    fn new(sample_rate: u32) -> Self {
        let ramp_frames = (sample_rate as f32 * 0.008).max(64.0);
        Self {
            current: 0.0,
            step_per_frame: 1.0 / ramp_frames,
            last_target: 0.0,
        }
    }

    fn next(&mut self, target: f32) -> f32 {
        if (target - self.last_target).abs() > 0.0005 {
            self.last_target = target;
        }
        let diff = self.last_target - self.current;
        if diff.abs() <= self.step_per_frame {
            self.current = self.last_target;
        } else {
            self.current += diff.signum() * self.step_per_frame;
        }
        self.current
    }
}

fn open_wasapi_stream(
    shared: &Arc<SharedOutput>,
    device: &cpal::Device,
) -> Result<(cpal::Stream, StreamConfig), String> {
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Ошибка конфигурации аудио: {}", e))?;
    let config: StreamConfig = supported.config();
    let sample_format = supported.sample_format();
    let channels = config.channels as usize;

    let sh_f = Arc::clone(shared);
    let sh_err = Arc::clone(shared);
    let err_fn = move |_err| {
        sh_err.device_broken.store(true, Ordering::Relaxed);
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut vocal = VocalAnalyzer::new(config.sample_rate.0);
            let mut ramp = GainRamp::new(config.sample_rate.0);
            let mut raw_scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    update_output_latency(&sh_f, info);
                    let cap = raw_scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let raw_slice = &mut raw_scratch[..chunk.len()];
                        fill_output_f32(chunk, raw_slice, &sh_f, channels, &mut vocal, &mut ramp);
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut vocal = VocalAnalyzer::new(config.sample_rate.0);
            let mut ramp = GainRamp::new(config.sample_rate.0);
            let mut scratch = vec![0.0f32; 4096];
            let mut raw_scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                    update_output_latency(&sh_f, info);
                    let cap = scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let slice = &mut scratch[..chunk.len()];
                        let raw_slice = &mut raw_scratch[..chunk.len()];
                        fill_output_f32(slice, raw_slice, &sh_f, channels, &mut vocal, &mut ramp);
                        for (d, s) in chunk.iter_mut().zip(slice.iter()) {
                            *d = (*s * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut vocal = VocalAnalyzer::new(config.sample_rate.0);
            let mut ramp = GainRamp::new(config.sample_rate.0);
            let mut scratch = vec![0.0f32; 4096];
            let mut raw_scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [i32], info: &cpal::OutputCallbackInfo| {
                    update_output_latency(&sh_f, info);
                    let cap = scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let slice = &mut scratch[..chunk.len()];
                        let raw_slice = &mut raw_scratch[..chunk.len()];
                        fill_output_f32(slice, raw_slice, &sh_f, channels, &mut vocal, &mut ramp);
                        for (d, s) in chunk.iter_mut().zip(slice.iter()) {
                            *d = ((*s as f64) * (i32::MAX as f64))
                                .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut vocal = VocalAnalyzer::new(config.sample_rate.0);
            let mut ramp = GainRamp::new(config.sample_rate.0);
            let mut scratch = vec![0.0f32; 4096];
            let mut raw_scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [u16], info: &cpal::OutputCallbackInfo| {
                    update_output_latency(&sh_f, info);
                    let cap = scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let slice = &mut scratch[..chunk.len()];
                        let raw_slice = &mut raw_scratch[..chunk.len()];
                        fill_output_f32(slice, raw_slice, &sh_f, channels, &mut vocal, &mut ramp);
                        for (d, s) in chunk.iter_mut().zip(slice.iter()) {
                            *d = ((*s * 0.5 + 0.5) * u16::MAX as f32).clamp(0.0, u16::MAX as f32) as u16;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        other => return Err(format!("Неподдерживаемый формат вывода: {:?}", other)),
    }
    .map_err(|e| format!("Не удалось открыть аудиопоток: {}", e))?;

    stream
        .play()
        .map_err(|e| format!("Не удалось запустить аудиопоток: {}", e))?;
    Ok((stream, config))
}

#[cfg(windows)]
fn boost_wasapi_callback_thread() {
    thread_local! {
        static BOOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if BOOSTED.with(|b| b.get()) {
        return;
    }
    BOOSTED.with(|b| b.set(true));
    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> isize;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
    }
    const PRO_AUDIO: [u16; 10] = [
        b'P' as u16,
        b'r' as u16,
        b'o' as u16,
        b' ' as u16,
        b'A' as u16,
        b'u' as u16,
        b'd' as u16,
        b'i' as u16,
        b'o' as u16,
        0,
    ];
    const AUDIO: [u16; 6] = [
        b'A' as u16,
        b'u' as u16,
        b'd' as u16,
        b'i' as u16,
        b'o' as u16,
        0,
    ];
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
    unsafe {
        let mut idx = 0u32;
        let h = AvSetMmThreadCharacteristicsW(PRO_AUDIO.as_ptr(), &mut idx);
        if h == 0 {
            let mut idx2 = 0u32;
            let h2 = AvSetMmThreadCharacteristicsW(AUDIO.as_ptr(), &mut idx2);
            if h2 == 0 {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
        }
    }
}

#[cfg(not(windows))]
fn boost_wasapi_callback_thread() {}

fn fill_output_f32(
    data: &mut [f32],
    raw_out: &mut [f32],
    shared: &SharedOutput,
    channels: usize,
    vocal: &mut VocalAnalyzer,
    ramp: &mut GainRamp,
) {
    boost_wasapi_callback_thread();
    shared.callback_ticks.fetch_add(1, Ordering::Relaxed);
    shared
        .last_cb_ms
        .store(shared.created_at.elapsed().as_millis() as u64, Ordering::Relaxed);
    shared.ring.check_flush();
    if shared.paused.load(Ordering::Relaxed) {
        let ch = channels.max(1);
        for chunk in data.chunks_mut(ch) {
            let _ = ramp.next(0.0);
            chunk.fill(0.0);
        }
        vocal.reset();
        shared.set_telemetry(VocalTelemetry::default());
        return;
    }
    let muted = shared.muted.load(Ordering::Relaxed);
    let target_gain = if muted { 0.0 } else { shared.volume().powf(1.8) };
    let ch = channels.max(1);
    let want_samples = (data.len() / ch) * ch;
    let take_len = want_samples.min(raw_out.len());
    let got = shared.ring.pop_slice(&mut raw_out[..take_len]);
    let frames_popped = got / ch;
    let used = frames_popped * ch;
    for f in 0..frames_popped {
        let g = ramp.next(target_gain);
        let base = f * ch;
        for c in 0..ch {
            data[base + c] = (raw_out[base + c] * g).clamp(-1.0, 1.0);
        }
    }
    if used < data.len() {
        for sample in &mut data[used..] {
            *sample = 0.0;
        }
        if used < raw_out.len() {
            let end = raw_out.len().min(data.len());
            raw_out[used..end].fill(0.0);
        }
    }
    if frames_popped > 0 {
        let tel = vocal.process_interleaved(&raw_out[..used], ch);
        shared.set_telemetry(tel);
        shared
            .played_frames
            .fetch_add(frames_popped as u64, Ordering::Release);
    } else {
        shared.set_telemetry(VocalTelemetry::default());
    }
}

fn mix_packet_to_planar(
    samples: &[f32],
    frames: usize,
    in_ch: usize,
    out_ch: usize,
    planar: &mut [Vec<f32>],
) {
    if in_ch == 0 || out_ch == 0 || frames == 0 {
        return;
    }
    for f in 0..frames {
        let base = f * in_ch;
        let get = |c: usize| samples.get(base + c).copied().unwrap_or(0.0);
        if out_ch == 1 {
            let v = match in_ch {
                1 => get(0),
                2 => 0.5 * (get(0) + get(1)),
                3 => (get(0) + get(1) + 0.7071 * get(2)) * 0.5,
                4 => 0.25 * (get(0) + get(1) + get(2) + get(3)),
                6 | 7 => (0.5 * (get(0) + get(1)) + 0.7071 * get(2) + 0.5 * (get(4) + get(5))) * 0.55,
                n if n >= 8 => {
                    (0.5 * (get(0) + get(1))
                        + 0.7071 * get(2)
                        + 0.35 * (get(4) + get(5))
                        + 0.35 * (get(6) + get(7)))
                        * 0.5
                }
                _ => {
                    let mut sum = 0.0f32;
                    for ch in 0..in_ch {
                        sum += get(ch);
                    }
                    sum / (in_ch as f32)
                }
            };
            planar[0].push(v.clamp(-1.0, 1.0));
        } else if out_ch == 2 {
            let (l, r) = match in_ch {
                1 => {
                    let m = get(0);
                    (m, m)
                }
                2 => (get(0), get(1)),
                3 => {
                    let fc = 0.7071 * get(2);
                    ((get(0) + fc) * 0.7071, (get(1) + fc) * 0.7071)
                }
                4 => ((get(0) + 0.7071 * get(2)) * 0.7071, (get(1) + 0.7071 * get(3)) * 0.7071),
                6 | 7 => {
                    let fc = 0.7071 * get(2);
                    (
                        (get(0) + fc + 0.7071 * get(4)) * 0.7071,
                        (get(1) + fc + 0.7071 * get(5)) * 0.7071,
                    )
                }
                n if n >= 8 => {
                    let fc = 0.7071 * get(2);
                    (
                        (get(0) + fc + 0.5 * get(4) + 0.5 * get(6)) * 0.65,
                        (get(1) + fc + 0.5 * get(5) + 0.5 * get(7)) * 0.65,
                    )
                }
                _ => {
                    let mut l_acc = get(0);
                    let mut r_acc = get(1);
                    let extra = in_ch - 2;
                    for ch in 2..in_ch {
                        let s = get(ch) / (extra as f32).max(1.0);
                        l_acc += s * 0.5;
                        r_acc += s * 0.5;
                    }
                    (l_acc, r_acc)
                }
            };
            planar[0].push(l.clamp(-1.0, 1.0));
            planar[1].push(r.clamp(-1.0, 1.0));
        } else {
            for ch in 0..out_ch {
                let v = if in_ch == 1 {
                    if ch < 2 { get(0) } else { 0.0 }
                } else if in_ch == 2 {
                    if ch < 2 { get(ch) } else { 0.0 }
                } else if ch < in_ch {
                    get(ch)
                } else {
                    0.0
                };
                planar[ch].push(v);
            }
        }
    }
}

struct AudioResampler {
    in_rate: u32,
    out_rate: u32,
    out_ch: usize,
    chunk_size: usize,
    in_buf: Vec<Vec<f32>>,
    inner: Option<SincFixedIn<f32>>,
    chunk_buf: Vec<Vec<f32>>,
}

impl AudioResampler {
    fn new(in_rate: u32, out_rate: u32, out_ch: usize) -> Self {
        let out_ch = out_ch.max(1);
        let chunk_size = 1024usize;
        let inner = if in_rate > 0 && out_rate > 0 && in_rate != out_rate {
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Cubic,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            SincFixedIn::<f32>::new(
                (out_rate as f64) / (in_rate as f64),
                1.0,
                params,
                chunk_size,
                out_ch,
            )
            .ok()
        } else {
            None
        };
        Self {
            in_rate,
            out_rate: out_rate.max(1),
            out_ch,
            chunk_size,
            in_buf: (0..out_ch).map(|_| Vec::with_capacity(chunk_size * 2)).collect(),
            inner,
            chunk_buf: (0..out_ch).map(|_| vec![0.0f32; chunk_size]).collect(),
        }
    }

    fn reset(&mut self) {
        for ch in &mut self.in_buf {
            ch.clear();
        }
        if let Some(ref mut r) = self.inner {
            r.reset();
        }
    }

    fn push_linear_fallback(&mut self, out_interleaved: &mut Vec<f32>) {
        let in_frames = self.in_buf[0].len();
        if in_frames == 0 {
            return;
        }
        let ratio = (self.in_rate as f64) / (self.out_rate as f64);
        let out_frames = ((in_frames as f64) / ratio).round().max(1.0) as usize;
        out_interleaved.reserve(out_frames * self.out_ch);
        for of in 0..out_frames {
            let pos = (of as f64) * ratio;
            let i0 = (pos.floor() as usize).min(in_frames - 1);
            let i1 = (i0 + 1).min(in_frames - 1);
            let frac = (pos - (i0 as f64)) as f32;
            for ch in 0..self.out_ch {
                let s0 = self.in_buf[ch][i0];
                let s1 = self.in_buf[ch][i1];
                out_interleaved.push(s0 + (s1 - s0) * frac);
            }
        }
        for ch in &mut self.in_buf {
            ch.clear();
        }
    }

    fn process_packet(
        &mut self,
        samples: &[f32],
        frames: usize,
        in_ch: usize,
        out_interleaved: &mut Vec<f32>,
    ) {
        out_interleaved.clear();
        if self.inner.is_none() {
            for ch in &mut self.in_buf {
                ch.clear();
            }
            mix_packet_to_planar(samples, frames, in_ch, self.out_ch, &mut self.in_buf);
            if self.in_rate != self.out_rate && self.in_rate > 0 {
                self.push_linear_fallback(out_interleaved);
                return;
            }
            let n = self.in_buf[0].len();
            out_interleaved.reserve(n * self.out_ch);
            for f in 0..n {
                for ch in 0..self.out_ch {
                    out_interleaved.push(self.in_buf[ch][f]);
                }
            }
            for ch in &mut self.in_buf {
                ch.clear();
            }
            return;
        }
        mix_packet_to_planar(samples, frames, in_ch, self.out_ch, &mut self.in_buf);
        let mut fallback = false;
        if let Some(ref mut resampler) = self.inner {
            while self.in_buf[0].len() >= self.chunk_size {
                for ch in 0..self.out_ch {
                    self.chunk_buf[ch].copy_from_slice(&self.in_buf[ch][..self.chunk_size]);
                    self.in_buf[ch].drain(..self.chunk_size);
                }
                match resampler.process(&self.chunk_buf, None) {
                    Ok(out_planar) => {
                        let out_frames = out_planar.first().map(|v| v.len()).unwrap_or(0);
                        out_interleaved.reserve(out_frames * self.out_ch);
                        for f in 0..out_frames {
                            for ch in 0..self.out_ch {
                                out_interleaved.push(out_planar[ch][f]);
                            }
                        }
                    }
                    Err(_) => {
                        fallback = true;
                        break;
                    }
                }
            }
        }
        if fallback {
            self.push_linear_fallback(out_interleaved);
        }
    }

    fn finish(&mut self, out_interleaved: &mut Vec<f32>) {
        out_interleaved.clear();
        let rem = self.in_buf.first().map(|v| v.len()).unwrap_or(0);
        if rem == 0 {
            return;
        }
        let ratio = (self.out_rate as f64) / (self.in_rate.max(1) as f64);
        let expected = ((rem as f64) * ratio).round().max(1.0) as usize;
        let mut used_sinc = false;
        if let Some(ref mut resampler) = self.inner {
            for ch in 0..self.out_ch {
                self.chunk_buf[ch].fill(0.0);
                let n = self.in_buf[ch].len().min(self.chunk_size);
                self.chunk_buf[ch][..n].copy_from_slice(&self.in_buf[ch][..n]);
                self.in_buf[ch].clear();
            }
            if let Ok(out_planar) = resampler.process(&self.chunk_buf, None) {
                let avail = out_planar.first().map(|v| v.len()).unwrap_or(0);
                let take = avail.min(expected);
                out_interleaved.reserve(take * self.out_ch);
                for f in 0..take {
                    for ch in 0..self.out_ch {
                        out_interleaved.push(out_planar[ch][f]);
                    }
                }
                used_sinc = true;
            }
        }
        if !used_sinc {
            self.push_linear_fallback(out_interleaved);
        }
        for ch in &mut self.in_buf {
            ch.clear();
        }
    }
}

fn perform_format_seek(
    format: &mut Box<dyn symphonia::core::formats::FormatReader>,
    decoder: &mut Box<dyn symphonia::core::codecs::Decoder>,
    track: &symphonia::core::formats::Track,
    track_id: u32,
    target_ms: u64,
    current_ms: u64,
) -> Option<u64> {
    let target_s = target_ms / 1000;
    let target_f = ((target_ms % 1000) as f64) / 1000.0;
    let seek_res = format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(target_s, target_f),
                track_id: Some(track_id),
            },
        )
        .or_else(|_| {
            format.seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time: Time::new(target_s, target_f),
                    track_id: Some(track_id),
                },
            )
        })
        .or_else(|_| {
            format.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(target_s, target_f),
                    track_id: None,
                },
            )
        });
    if let Ok(seeked) = seek_res {
        decoder.reset();
        let actual_ms = if let Some(tb) = track.codec_params.time_base {
            let t = tb.calc_time(seeked.actual_ts);
            t.seconds * 1000 + (t.frac * 1000.0) as u64
        } else {
            target_ms
        };
        return Some(actual_ms);
    }
    if target_ms >= current_ms {
        if let Some(tb) = track.codec_params.time_base {
            let mut skipped_to: Option<u64> = None;
            for _ in 0..2_500 {
                match format.next_packet() {
                    Ok(p) => {
                        if p.track_id() != track_id {
                            continue;
                        }
                        let t = tb.calc_time(p.ts());
                        let p_ms = t.seconds * 1000 + (t.frac * 1000.0) as u64;
                        skipped_to = Some(p_ms);
                        if p_ms >= target_ms {
                            decoder.reset();
                            return Some(p_ms);
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(ms) = skipped_to {
                decoder.reset();
                return Some(ms);
            }
        }
    }
    None
}

struct OwnedOutput {
    stop_tx: Sender<()>,
}

impl Drop for OwnedOutput {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
    }
}

fn drop_output_async(holder: Option<(OwnedOutput, Arc<SharedOutput>)>) {
    if let Some((owned, sh)) = holder {
        sh.paused.store(true, Ordering::Relaxed);
        sh.device_broken.store(true, Ordering::Relaxed);
        drop(sh);
        drop(owned);
    }
}

fn reopen_wasapi_output(
    preferred_device: Option<&str>,
    current_vol: f32,
    current_muted: bool,
    vocal_energy_bits: &Arc<AtomicU32>,
    vocal_onset_bits: &Arc<AtomicU32>,
    bass_energy_bits: &Arc<AtomicU32>,
) -> Result<(OwnedOutput, Arc<SharedOutput>), String> {
    let device_name = preferred_device.map(|s| s.to_string());
    let ve = Arc::clone(vocal_energy_bits);
    let vo = Arc::clone(vocal_onset_bits);
    let be = Arc::clone(bass_energy_bits);
    let (ready_tx, ready_rx) = mpsc::channel::<Result<Arc<SharedOutput>, String>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("FckYandex-wasapi".into())
        .spawn(move || {
            let init = (|| -> Result<(cpal::Stream, Arc<SharedOutput>), String> {
                let device = find_output_device(device_name.as_deref())?;
                let supported = device
                    .default_output_config()
                    .map_err(|e| format!("Ошибка конфигурации аудио: {}", e))?;
                let cfg: StreamConfig = supported.config();
                let out_ch = (cfg.channels as usize).max(1);
                let ring_cap = (cfg.sample_rate.0 as usize) * out_ch * 2;
                let fixed = Arc::new(SharedOutput {
                    ring: SpscRing::new(ring_cap),
                    volume_bits: AtomicU32::new(current_vol.to_bits()),
                    muted: AtomicBool::new(current_muted),
                    paused: AtomicBool::new(true),
                    device_broken: AtomicBool::new(false),
                    played_frames: AtomicU64::new(0),
                    base_seek_ms: AtomicU64::new(0),
                    last_live_ms: AtomicU64::new(0),
                    output_latency_ms: AtomicU64::new(120),
                    callback_ticks: AtomicU64::new(0),
                    created_at: Instant::now(),
                    last_cb_ms: AtomicU64::new(0),
                    vocal_energy_bits: ve,
                    vocal_onset_bits: vo,
                    bass_energy_bits: be,
                    out_rate: cfg.sample_rate.0,
                    out_channels: out_ch,
                });
                let (st2, _) = open_wasapi_stream(&fixed, &device)?;
                Ok((st2, fixed))
            })();
            match init {
                Ok((stream, fixed)) => {
                    if ready_tx.send(Ok(fixed)).is_ok() {
                        let _ = stop_rx.recv();
                    }
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })
        .map_err(|e| format!("Ошибка запуска аудиопотока: {}", e))?;
    match ready_rx.recv_timeout(Duration::from_secs(4)) {
        Ok(Ok(fixed)) => Ok((OwnedOutput { stop_tx }, fixed)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            drop(stop_tx);
            Err("Таймаут инициализации аудиоустройства".to_string())
        }
    }
}

#[cfg(windows)]
fn boost_audio_thread_priority() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
    }
    const THREAD_PRIORITY_HIGHEST: i32 = 2;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(not(windows))]
fn boost_audio_thread_priority() {}

fn run_audio_thread(
    cmd_rx: Receiver<AudioCmd>,
    event_tx: Sender<AudioEvent>,
    position_ms: Arc<AtomicU64>,
    playing_flag: Arc<AtomicBool>,
    has_track_flag: Arc<AtomicBool>,
    pending_seek_atomic: Arc<AtomicU64>,
    vocal_energy_bits: Arc<AtomicU32>,
    vocal_onset_bits: Arc<AtomicU32>,
    bass_energy_bits: Arc<AtomicU32>,
    shared_output_slot: Arc<Mutex<Option<Arc<SharedOutput>>>>,
    active_stream_slot: Arc<Mutex<Option<Arc<StreamBuffer>>>>,
    latest_stream_id: Arc<AtomicU64>,
    initial_device: Option<String>,
) {
    boost_audio_thread_priority();
    let mut current_vol = 0.72f32;
    let current_muted = false;
    let mut current_device: Option<String> = initial_device.filter(|s| !s.trim().is_empty());

    let mut output_holder: Option<(OwnedOutput, Arc<SharedOutput>)> = None;

    let mut active_stream_buf: Option<Arc<StreamBuffer>> = None;
    let mut pending_cmd: Option<AudioCmd> = None;

    loop {
        let cmd = match pending_cmd.take() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            AudioCmd::SetOutputDevice(dev) => {
                current_device = dev.filter(|s| !s.trim().is_empty());
                if output_holder.is_some() {
                    drop_output_async(output_holder.take());
                    if let Ok(new_out) = reopen_wasapi_output(
                        current_device.as_deref(),
                        current_vol,
                        current_muted,
                        &vocal_energy_bits,
                        &vocal_onset_bits,
                        &bass_energy_bits,
                    ) {
                        *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::clone(&new_out.1));
                        output_holder = Some(new_out);
                    } else {
                        *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
            }
            AudioCmd::SetVolume(v) => {
                current_vol = v.clamp(0.0, 1.0);
                if let Some((_, sh)) = &output_holder {
                    sh.set_volume(current_vol);
                }
            }
            AudioCmd::Pause => {
                playing_flag.store(false, Ordering::Relaxed);
                if let Some((_, sh)) = &output_holder {
                    sh.paused.store(true, Ordering::Relaxed);
                }
            }
            AudioCmd::Resume => {
                playing_flag.store(true, Ordering::Relaxed);
                if let Some((_, sh)) = &output_holder {
                    sh.paused.store(false, Ordering::Relaxed);
                }
            }
            AudioCmd::Stop => {
                if let Some(sb) = active_stream_buf.take() {
                    sb.cancel();
                }
                *active_stream_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                has_track_flag.store(false, Ordering::Relaxed);
                playing_flag.store(false, Ordering::Relaxed);
                pending_seek_atomic.store(NO_PENDING_SEEK, Ordering::Release);
                position_ms.store(0, Ordering::Relaxed);
                if let Some((_, sh)) = &output_holder {
                    sh.paused.store(true, Ordering::Relaxed);
                    sh.last_live_ms.store(0, Ordering::Release);
                    sh.ring.clear();
                }
            }
            AudioCmd::SeekMs(ms) => {
                pending_seek_atomic.store(ms, Ordering::Release);
                position_ms.store(ms, Ordering::Relaxed);
            }
            AudioCmd::Play { stream_id, input } => {
                let active_stream_id = stream_id;
                if active_stream_id != latest_stream_id.load(Ordering::Acquire) {
                    if let AudioSourceInput::Streaming { stream, .. } = input {
                        stream.cancel();
                    }
                    continue;
                }
                if let Some(sb) = active_stream_buf.take() {
                    sb.cancel();
                }
                has_track_flag.store(false, Ordering::Relaxed);

                let need_reopen = match &output_holder {
                    None => true,
                    Some((_, sh)) => {
                        sh.device_broken.load(Ordering::Relaxed)
                            || (!sh.paused.load(Ordering::Relaxed) && sh.callback_stalled(2500))
                    }
                };
                if need_reopen {
                    if active_stream_id != latest_stream_id.load(Ordering::Acquire) {
                        if let AudioSourceInput::Streaming { stream, .. } = input {
                            stream.cancel();
                        }
                        continue;
                    }
                    drop_output_async(output_holder.take());
                    match reopen_wasapi_output(
                        current_device.as_deref(),
                        current_vol,
                        current_muted,
                        &vocal_energy_bits,
                        &vocal_onset_bits,
                        &bass_energy_bits,
                    ) {
                        Ok(new_out) => {
                            *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(Arc::clone(&new_out.1));
                            output_holder = Some(new_out);
                        }
                        Err(e) => {
                            *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                let key = match &input {
                                    AudioSourceInput::LocalFile { track_key, .. } => track_key.clone(),
                                    AudioSourceInput::Streaming { track_key, .. } => track_key.clone(),
                                };
                                let _ = event_tx.send(AudioEvent::Error {
                                    stream_id: active_stream_id,
                                    track_key: key,
                                    kind: AudioErrorKind::Device,
                                    message: e,
                                });
                            }
                            continue;
                        }
                    }
                }

                if active_stream_id != latest_stream_id.load(Ordering::Acquire) {
                    if let AudioSourceInput::Streaming { stream, .. } = input {
                        stream.cancel();
                    }
                    continue;
                }

                let mut sh = Arc::clone(&output_holder.as_ref().unwrap().1);
                sh.ring.clear();
                sh.played_frames.store(0, Ordering::Relaxed);
                sh.paused.store(false, Ordering::Relaxed);
                let ps_init = pending_seek_atomic.load(Ordering::Acquire);
                position_ms.store(if ps_init != NO_PENDING_SEEK { ps_init } else { 0 }, Ordering::Relaxed);

                let (track_key, ext, maybe_stream, local_path_opt): (String, String, Option<Arc<StreamBuffer>>, Option<PathBuf>) = match input {
                    AudioSourceInput::LocalFile { track_key, path, ext } => {
                        *active_stream_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        if !path.exists() {
                            sh.paused.store(true, Ordering::Relaxed);
                            if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                let _ = event_tx.send(AudioEvent::Error {
                                    stream_id: active_stream_id,
                                    track_key,
                                    kind: AudioErrorKind::NotFound,
                                    message: "Локальный файл не найден".to_string(),
                                });
                            }
                            continue;
                        }
                        (track_key, ext, None, Some(path))
                    }
                    AudioSourceInput::Streaming { track_key, stream, ext } => {
                        active_stream_buf = Some(Arc::clone(&stream));
                        *active_stream_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::clone(&stream));
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            stream_id: active_stream_id,
                            track_key: track_key.clone(),
                            playing: true,
                            buffering: true,
                        });
                        let min_bytes = if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4") {
                            64 * 1024
                        } else {
                            12 * 1024
                        };
                        let mut waited = 0u32;
                        while stream.len() < min_bytes
                            && !stream.is_done()
                            && !stream.is_cancelled()
                            && active_stream_id == latest_stream_id.load(Ordering::Acquire)
                            && waited < 2000
                        {
                            while let Ok(c) = cmd_rx.try_recv() {
                                match c {
                                    AudioCmd::Play { .. } | AudioCmd::Stop => {
                                        stream.cancel();
                                        pending_cmd = Some(c);
                                        break;
                                    }
                                    AudioCmd::SetOutputDevice(dev) => {
                                        current_device = dev.filter(|s| !s.trim().is_empty());
                                    }
                                    AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                    AudioCmd::Pause => { playing_flag.store(false, Ordering::Relaxed); sh.paused.store(true, Ordering::Relaxed); }
                                    AudioCmd::Resume => { playing_flag.store(true, Ordering::Relaxed); sh.paused.store(false, Ordering::Relaxed); }
                                    AudioCmd::SeekMs(ms) => {
                                        pending_seek_atomic.store(ms, Ordering::Release);
                                        position_ms.store(ms, Ordering::Relaxed);
                                    }
                                }
                            }
                            if pending_cmd.is_some()
                                || stream.is_cancelled()
                                || active_stream_id != latest_stream_id.load(Ordering::Acquire)
                            {
                                break;
                            }
                            thread::sleep(Duration::from_millis(5));
                            waited += 1;
                        }
                        if pending_cmd.is_some()
                            || stream.is_cancelled()
                            || active_stream_id != latest_stream_id.load(Ordering::Acquire)
                        {
                            stream.cancel();
                            sh.paused.store(true, Ordering::Relaxed);
                            continue;
                        }
                        if let Some(err) = stream.error() {
                            stream.cancel();
                            active_stream_buf = None;
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            let _ = event_tx.send(AudioEvent::Error {
                                stream_id: active_stream_id,
                                track_key,
                                kind: AudioErrorKind::Network,
                                message: err,
                            });
                            continue;
                        }
                        if (stream.len() < 4096 && !stream.is_done()) || stream.len() == 0 {
                            stream.cancel();
                            active_stream_buf = None;
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            let _ = event_tx.send(AudioEvent::Error {
                                stream_id: active_stream_id,
                                track_key,
                                kind: AudioErrorKind::Network,
                                message: "Таймаут подключения к аудиопотоку".to_string(),
                            });
                            continue;
                        }
                        (track_key, ext, Some(stream), None)
                    }
                };

                let head = if let Some(ref sb) = maybe_stream {
                    sb.peek_head(32)
                } else if let Some(ref lp) = local_path_opt {
                    File::open(lp)
                        .ok()
                        .map(|mut f| {
                            let mut b = [0u8; 32];
                            let n = f.read(&mut b).unwrap_or(0);
                            b[..n].to_vec()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut hints: Vec<Option<String>> = Vec::new();
                if let Some(sniffed) = sniff_audio_ext(&head) {
                    hints.push(Some(sniffed.to_string()));
                }
                if !ext.is_empty() && !hints.iter().any(|h| h.as_deref() == Some(ext.as_str())) {
                    hints.push(Some(ext.clone()));
                }
                hints.push(None);

                let is_mp4_stream = hints
                    .iter()
                    .flatten()
                    .any(|e| e.eq_ignore_ascii_case("m4a") || e.eq_ignore_ascii_case("mp4"));
                let in_probe = Arc::new(AtomicBool::new(true));
                let mut probed_opt = None;
                let mut last_probe_err = String::new();
                let mut aborted_probe = false;
                for cand in &hints {
                    if maybe_stream.as_ref().map(|s| s.is_cancelled()).unwrap_or(false) {
                        aborted_probe = true;
                        break;
                    }
                    while let Ok(c) = cmd_rx.try_recv() {
                        match c {
                            AudioCmd::Play { .. } | AudioCmd::Stop => {
                                if let Some(ref sb) = maybe_stream {
                                    sb.cancel();
                                }
                                pending_cmd = Some(c);
                                aborted_probe = true;
                                break;
                            }
                            AudioCmd::SetOutputDevice(dev) => {
                                current_device = dev.filter(|s| !s.trim().is_empty());
                            }
                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                            AudioCmd::Pause => { playing_flag.store(false, Ordering::Relaxed); sh.paused.store(true, Ordering::Relaxed); }
                            AudioCmd::Resume => { playing_flag.store(true, Ordering::Relaxed); sh.paused.store(false, Ordering::Relaxed); }
                            AudioCmd::SeekMs(ms) => {
                                pending_seek_atomic.store(ms, Ordering::Release);
                                position_ms.store(ms, Ordering::Relaxed);
                            }
                        }
                    }
                    if aborted_probe {
                        break;
                    }
                    let media_src: Box<dyn MediaSource> = if let Some(ref sb) = maybe_stream {
                        Box::new(StreamReader {
                            buf: Arc::clone(sb),
                            pos: 0,
                            in_probe: Arc::clone(&in_probe),
                            is_mp4: is_mp4_stream,
                        })
                    } else if let Some(ref lp) = local_path_opt {
                        match File::open(lp) {
                            Ok(f) => Box::new(f),
                            Err(e) => {
                                last_probe_err = format!("Не удалось открыть файл: {}", e);
                                break;
                            }
                        }
                    } else {
                        break;
                    };
                    let mss = MediaSourceStream::new(media_src, Default::default());
                    let mut hint = Hint::new();
                    if let Some(e) = cand {
                        hint.with_extension(e);
                    }
                    match symphonia::default::get_probe().format(
                        &hint,
                        mss,
                        &FormatOptions::default(),
                        &MetadataOptions::default(),
                    ) {
                        Ok(p) => {
                            probed_opt = Some(p);
                            break;
                        }
                        Err(e) => {
                            last_probe_err = e.to_string();
                        }
                    }
                }
                in_probe.store(false, Ordering::Relaxed);
                if aborted_probe || active_stream_id != latest_stream_id.load(Ordering::Acquire) {
                    sh.paused.store(true, Ordering::Relaxed);
                    continue;
                }

                let probed = match probed_opt {
                    Some(p) => p,
                    None => {
                        if let Some(sb) = active_stream_buf.take() {
                            sb.cancel();
                        }
                        sh.ring.clear();
                        sh.paused.store(true, Ordering::Relaxed);
                        playing_flag.store(false, Ordering::Relaxed);
                        if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                            let _ = event_tx.send(AudioEvent::Error {
                                stream_id: active_stream_id,
                                track_key,
                                kind: AudioErrorKind::Codec,
                                message: format!("Не удалось разобрать аудиоформат: {}", last_probe_err),
                            });
                        }
                        continue;
                    }
                };

                let mut format = probed.format;
                let track = match format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL) {
                    Some(t) => t.clone(),
                    None => {
                        if let Some(sb) = active_stream_buf.take() {
                            sb.cancel();
                        }
                        sh.paused.store(true, Ordering::Relaxed);
                        playing_flag.store(false, Ordering::Relaxed);
                        if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                            let _ = event_tx.send(AudioEvent::Error {
                                stream_id: active_stream_id,
                                track_key,
                                kind: AudioErrorKind::Codec,
                                message: "Аудиодорожка не найдена".into(),
                            });
                        }
                        continue;
                    }
                };
                let track_id = track.id;
                let src_rate = track.codec_params.sample_rate.unwrap_or(44100);
                let duration_secs = match (track.codec_params.n_frames, track.codec_params.time_base) {
                    (Some(frames), Some(tb)) => {
                        let t = tb.calc_time(frames);
                        t.seconds as i32
                    }
                    _ => 0,
                };
                if duration_secs > 0 && active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                    let _ = event_tx.send(AudioEvent::Duration {
                        stream_id: active_stream_id,
                        track_key: track_key.clone(),
                        duration_secs,
                    });
                }

                let mut decoder = match symphonia::default::get_codecs()
                    .make(&track.codec_params, &DecoderOptions::default())
                {
                    Ok(d) => d,
                    Err(e) => {
                        if let Some(sb) = active_stream_buf.take() {
                            sb.cancel();
                        }
                        sh.paused.store(true, Ordering::Relaxed);
                        playing_flag.store(false, Ordering::Relaxed);
                        if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                            let _ = event_tx.send(AudioEvent::Error {
                                stream_id: active_stream_id,
                                track_key,
                                kind: AudioErrorKind::Codec,
                                message: format!("Ошибка декодера: {}", e),
                            });
                        }
                        continue;
                    }
                };

                if active_stream_id != latest_stream_id.load(Ordering::Acquire) {
                    if let Some(sb) = active_stream_buf.take() {
                        sb.cancel();
                    }
                    sh.paused.store(true, Ordering::Relaxed);
                    continue;
                }

                let start_paused = sh.paused.load(Ordering::Relaxed);
                has_track_flag.store(true, Ordering::Relaxed);
                playing_flag.store(!start_paused, Ordering::Relaxed);
                let _ = event_tx.send(AudioEvent::StateChanged {
                    stream_id: active_stream_id,
                    track_key: track_key.clone(),
                    playing: !start_paused,
                    buffering: false,
                });

                let mut max_ring = (sh.out_rate as usize) * sh.out_channels * 2;
                let mut resampler = AudioResampler::new(src_rate, sh.out_rate, sh.out_channels);
                let mut resampled_buf: Vec<f32> = Vec::with_capacity(4096);
                let mut pending_samples_offset: usize = 0;
                let mut anchor_next_packet_ts = true;
                let mut decode_sample_buf: Option<(usize, symphonia::core::audio::SignalSpec, SampleBuffer<f32>)> = None;
                let mut base_seek_ms = 0u64;
                sh.base_seek_ms.store(0, Ordering::Release);
                sh.last_live_ms.store(0, Ordering::Release);
                sh.played_frames.store(0, Ordering::Release);
                let mut peak_buckets = Vec::<f32>::with_capacity(256);
                let mut ended_naturally = false;
                let mut consecutive_decode_errs = 0u32;
                let mut consecutive_resets = 0u32;
                let mut consecutive_zero_frames = 0u32;
                let mut last_cb_ticks = sh.callback_ticks.load(Ordering::Relaxed);
                let mut stall_since: Option<Instant> = None;
                let mut reopen_attempts = 0u32;

                let mut deferred_seek_ms: Option<u64> = None;
                let mut deferred_seek_retries = 0u32;
                let mut deferred_seek_last = Instant::now();
                let initial_seek = pending_seek_atomic.swap(NO_PENDING_SEEK, Ordering::AcqRel);
                if initial_seek != NO_PENDING_SEEK && initial_seek > 0 {
                    if let Some(ref sb) = active_stream_buf {
                        sb.clear_interrupt();
                    }
                    if let Some(actual_ms) = perform_format_seek(
                        &mut format,
                        &mut decoder,
                        &track,
                        track_id,
                        initial_seek,
                        0,
                    ) {
                        sh.ring.clear();
                        resampler.reset();
                        pending_samples_offset = resampled_buf.len();
                        anchor_next_packet_ts = true;
                        sh.played_frames.store(0, Ordering::Release);
                        base_seek_ms = actual_ms;
                        sh.base_seek_ms.store(actual_ms, Ordering::Release);
                        sh.last_live_ms.store(actual_ms, Ordering::Release);
                        position_ms.store(actual_ms, Ordering::Relaxed);
                    } else if active_stream_buf
                        .as_ref()
                        .map(|sb| !sb.is_done() && !sb.is_cancelled())
                        .unwrap_or(false)
                    {
                        pending_seek_atomic.store(initial_seek, Ordering::Release);
                        position_ms.store(initial_seek, Ordering::Relaxed);
                        deferred_seek_ms = Some(initial_seek);
                        deferred_seek_last = Instant::now();
                    }
                }

                'decode: loop {
                    let mut queued_seek_ms: Option<u64> = None;
                    loop {
                        let c = match pending_cmd.take() {
                            Some(p) => p,
                            None => match cmd_rx.try_recv() {
                                Ok(c) => c,
                                Err(_) => break,
                            },
                        };
                        let mut switch_device_to: Option<Option<String>> = None;
                        match c {
                            AudioCmd::SetOutputDevice(dev) => {
                                current_device = dev.filter(|s| !s.trim().is_empty());
                                switch_device_to = Some(current_device.clone());
                            }
                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                            AudioCmd::Pause => {
                                playing_flag.store(false, Ordering::Relaxed);
                                sh.paused.store(true, Ordering::Relaxed);
                                let _ = event_tx.send(AudioEvent::StateChanged {
                                    stream_id: active_stream_id,
                                    track_key: track_key.clone(),
                                    playing: false,
                                    buffering: false,
                                });
                            }
                            AudioCmd::Resume => {
                                playing_flag.store(true, Ordering::Relaxed);
                                sh.paused.store(false, Ordering::Relaxed);
                                let _ = event_tx.send(AudioEvent::StateChanged {
                                    stream_id: active_stream_id,
                                    track_key: track_key.clone(),
                                    playing: true,
                                    buffering: false,
                                });
                            }
                            AudioCmd::Stop | AudioCmd::Play { .. } => {
                                pending_cmd = Some(c);
                                break 'decode;
                            }
                            AudioCmd::SeekMs(target_ms) => {
                                queued_seek_ms = Some(target_ms);
                                deferred_seek_ms = None;
                                deferred_seek_retries = 0;
                            }
                        }
                        if let Some(target_dev) = switch_device_to {
                            let cur_pos = sh.live_position_ms();
                            let was_paused = sh.paused.load(Ordering::Relaxed);
                            sh.paused.store(true, Ordering::Relaxed);
                            drop_output_async(output_holder.take());
                            if let Ok(new_out) = reopen_wasapi_output(
                                target_dev.as_deref(),
                                current_vol,
                                current_muted,
                                &vocal_energy_bits,
                                &vocal_onset_bits,
                                &bass_energy_bits,
                            ) {
                                let new_sh = Arc::clone(&new_out.1);
                                *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(Arc::clone(&new_sh));
                                new_sh.base_seek_ms.store(cur_pos, Ordering::Release);
                                new_sh.last_live_ms.store(cur_pos, Ordering::Release);
                                new_sh.played_frames.store(0, Ordering::Release);
                                new_sh.paused.store(was_paused, Ordering::Relaxed);
                                last_cb_ticks = new_sh.callback_ticks.load(Ordering::Relaxed);
                                stall_since = None;
                                sh = new_sh;
                                max_ring = (sh.out_rate as usize) * sh.out_channels * 2;
                                resampler = AudioResampler::new(resampler.in_rate, sh.out_rate, sh.out_channels);
                                pending_samples_offset = resampled_buf.len();
                                queued_seek_ms = Some(cur_pos);
                                output_holder = Some(new_out);
                            } else {
                                *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                playing_flag.store(false, Ordering::Relaxed);
                                if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                    let _ = event_tx.send(AudioEvent::Error {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        kind: AudioErrorKind::Device,
                                        message: "Не удалось переключить аудиоустройство".into(),
                                    });
                                }
                                break 'decode;
                            }
                        }
                    }

                    if queued_seek_ms.is_none() {
                        if let Some(ds) = deferred_seek_ms {
                            if deferred_seek_last.elapsed() >= Duration::from_millis(120) {
                                queued_seek_ms = Some(ds);
                                deferred_seek_last = Instant::now();
                            }
                        }
                    }

                    if let Some(target_ms) = queued_seek_ms {
                        if let Some(ref sb) = active_stream_buf {
                            sb.clear_interrupt();
                        }
                        let cur_played_ms = (sh.played_frames.load(Ordering::Relaxed) * 1000) / (sh.out_rate.max(1) as u64);
                        if let Some(actual_ms) = perform_format_seek(
                            &mut format,
                            &mut decoder,
                            &track,
                            track_id,
                            target_ms,
                            base_seek_ms + cur_played_ms,
                        ) {
                            sh.ring.clear();
                            resampler.reset();
                            pending_samples_offset = resampled_buf.len();
                            anchor_next_packet_ts = true;
                            sh.played_frames.store(0, Ordering::Release);
                            base_seek_ms = actual_ms;
                            sh.base_seek_ms.store(actual_ms, Ordering::Release);
                            sh.last_live_ms.store(actual_ms, Ordering::Release);
                            position_ms.store(actual_ms, Ordering::Relaxed);
                            deferred_seek_ms = None;
                            deferred_seek_retries = 0;
                            if pending_seek_atomic.load(Ordering::Acquire) == target_ms {
                                pending_seek_atomic.store(NO_PENDING_SEEK, Ordering::Release);
                            }
                        } else if active_stream_buf
                            .as_ref()
                            .map(|sb| !sb.is_done() && !sb.is_cancelled())
                            .unwrap_or(false)
                            && deferred_seek_retries < 50
                        {
                            deferred_seek_ms = Some(target_ms);
                            deferred_seek_retries += 1;
                            deferred_seek_last = Instant::now();
                            position_ms.store(target_ms, Ordering::Relaxed);
                        } else {
                            deferred_seek_ms = None;
                            deferred_seek_retries = 0;
                            if pending_seek_atomic.load(Ordering::Acquire) == target_ms {
                                pending_seek_atomic.store(NO_PENDING_SEEK, Ordering::Release);
                            }
                        }
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            stream_id: active_stream_id,
                            track_key: track_key.clone(),
                            playing: !sh.paused.load(Ordering::Relaxed),
                            buffering: false,
                        });
                    }

                    let live_ms = sh.live_position_ms();
                    if pending_seek_atomic.load(Ordering::Acquire) == NO_PENDING_SEEK {
                        position_ms.store(live_ms, Ordering::Relaxed);
                    }

                    if sh.paused.load(Ordering::Relaxed) {
                        if let Ok(c) = cmd_rx.recv_timeout(Duration::from_millis(250)) {
                            match c {
                                AudioCmd::SetOutputDevice(dev) => {
                                    pending_cmd = Some(AudioCmd::SetOutputDevice(dev));
                                }
                                AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                    AudioCmd::Pause => {
                                    playing_flag.store(false, Ordering::Relaxed);
                                    sh.paused.store(true, Ordering::Relaxed);
                                }
                                AudioCmd::Resume => {
                                    playing_flag.store(true, Ordering::Relaxed);
                                    sh.paused.store(false, Ordering::Relaxed);
                                    let _ = event_tx.send(AudioEvent::StateChanged {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        playing: true,
                                        buffering: false,
                                    });
                                }
                                AudioCmd::Stop | AudioCmd::Play { .. } | AudioCmd::SeekMs(_) => {
                                    pending_cmd = Some(c);
                                }
                            }
                        }
                        continue;
                    }

                    let mut pending_blocked = false;
                    if pending_samples_offset < resampled_buf.len() {
                        let pushed = sh.ring.push_slice(&resampled_buf[pending_samples_offset..]);
                        pending_samples_offset += pushed;
                        pending_blocked = pending_samples_offset < resampled_buf.len();
                    }

                    {
                        let ticks = sh.callback_ticks.load(Ordering::Relaxed);
                        if ticks != last_cb_ticks {
                            last_cb_ticks = ticks;
                            stall_since = None;
                            reopen_attempts = 0;
                        }
                        let device_broken_now = sh.device_broken.load(Ordering::Relaxed);
                        let len = sh.ring.len();
                        let ring_full = pending_blocked || len >= max_ring;
                        let stalled_now = device_broken_now
                            || sh.callback_stalled(1500)
                            || (ring_full
                                && stall_since
                                    .get_or_insert_with(Instant::now)
                                    .elapsed()
                                    >= Duration::from_millis(1500));
                        if stalled_now {
                            if reopen_attempts >= 3 {
                                *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                drop_output_async(output_holder.take());
                                playing_flag.store(false, Ordering::Relaxed);
                                if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                    let _ = event_tx.send(AudioEvent::Error {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        kind: AudioErrorKind::Device,
                                        message: "Аудиоустройство не отвечает — выберите устройство в настройках".into(),
                                    });
                                }
                                break 'decode;
                            }
                            reopen_attempts += 1;
                            let cur_pos = sh.live_position_ms();
                            sh.device_broken.store(true, Ordering::Relaxed);
                            sh.paused.store(true, Ordering::Relaxed);
                            drop_output_async(output_holder.take());
                            match reopen_wasapi_output(
                                current_device.as_deref(),
                                current_vol,
                                current_muted,
                                &vocal_energy_bits,
                                &vocal_onset_bits,
                                &bass_energy_bits,
                            ) {
                                Ok(new_out) => {
                                    let new_sh = Arc::clone(&new_out.1);
                                    *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(Arc::clone(&new_sh));
                                    let re_ms = perform_format_seek(
                                        &mut format,
                                        &mut decoder,
                                        &track,
                                        track_id,
                                        cur_pos,
                                        cur_pos,
                                    )
                                    .unwrap_or(cur_pos);
                                    new_sh.base_seek_ms.store(re_ms, Ordering::Release);
                                    new_sh.last_live_ms.store(re_ms, Ordering::Release);
                                    new_sh.played_frames.store(0, Ordering::Release);
                                    new_sh.paused.store(false, Ordering::Relaxed);
                                    base_seek_ms = re_ms;
                                    anchor_next_packet_ts = true;
                                    pending_samples_offset = resampled_buf.len();
                                    last_cb_ticks = new_sh.callback_ticks.load(Ordering::Relaxed);
                                    stall_since = None;
                                    sh = new_sh;
                                    max_ring = (sh.out_rate as usize) * sh.out_channels * 2;
                                    resampler = AudioResampler::new(resampler.in_rate, sh.out_rate, sh.out_channels);
                                    output_holder = Some(new_out);
                                    continue;
                                }
                                Err(e) => {
                                    *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                    playing_flag.store(false, Ordering::Relaxed);
                                    if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                        let _ = event_tx.send(AudioEvent::Error {
                                            stream_id: active_stream_id,
                                            track_key: track_key.clone(),
                                            kind: AudioErrorKind::Device,
                                            message: e,
                                        });
                                    }
                                    break 'decode;
                                }
                            }
                        }
                        if ring_full {
                            thread::sleep(Duration::from_millis(8));
                            continue;
                        }
                    }

                    let packet = match format.next_packet() {
                        Ok(p) => {
                            consecutive_resets = 0;
                            p
                        }
                        Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                            ended_naturally = true;
                            break 'decode;
                        }
                        Err(SymphoniaError::ResetRequired) => {
                            consecutive_resets += 1;
                            if consecutive_resets >= 4 {
                                ended_naturally = true;
                                break 'decode;
                            }
                            decoder.reset();
                            continue;
                        }
                        Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::Interrupted => {
                            if active_stream_buf
                                .as_ref()
                                .map(|sb| sb.is_cancelled())
                                .unwrap_or(false)
                            {
                                break 'decode;
                            }
                            continue 'decode;
                        }
                        Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::TimedOut => {
                            if let Some(sb) = active_stream_buf.take() {
                                sb.cancel();
                            }
                            sh.ring.clear();
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                let _ = event_tx.send(AudioEvent::Error {
                                    stream_id: active_stream_id,
                                    track_key: track_key.clone(),
                                    kind: AudioErrorKind::Network,
                                    message: "Таймаут загрузки аудиопотока".into(),
                                });
                            }
                            break 'decode;
                        }
                        Err(SymphoniaError::IoError(e)) => {
                            if let Some(sb) = active_stream_buf.take() {
                                sb.cancel();
                            }
                            sh.ring.clear();
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                let _ = event_tx.send(AudioEvent::Error {
                                    stream_id: active_stream_id,
                                    track_key: track_key.clone(),
                                    kind: AudioErrorKind::Network,
                                    message: format!("Ошибка чтения потока: {}", e),
                                });
                            }
                            break 'decode;
                        }
                        Err(_) => {
                            ended_naturally = true;
                            break 'decode;
                        }
                    };

                    if packet.track_id() != track_id {
                        continue;
                    }

                    match decoder.decode(&packet) {
                        Ok(decoded) => {
                            consecutive_decode_errs = 0;
                            let spec = *decoded.spec();
                            let frame_count = decoded.frames();
                            if frame_count == 0 {
                                consecutive_zero_frames += 1;
                                if consecutive_zero_frames >= 64 {
                                    thread::sleep(Duration::from_millis(5));
                                    consecutive_zero_frames = 0;
                                }
                                continue;
                            }
                            consecutive_zero_frames = 0;
                            let need_new_sb = match decode_sample_buf.as_ref() {
                                Some((cap, sp, _)) => *cap < frame_count || *sp != spec,
                                None => true,
                            };
                            if need_new_sb {
                                let alloc_cap = frame_count.max(1152);
                                decode_sample_buf = Some((alloc_cap, spec, SampleBuffer::<f32>::new(alloc_cap as u64, spec)));
                            }
                            let (_, _, sb) = decode_sample_buf.as_mut().unwrap();
                            sb.copy_interleaved_ref(decoded);
                            let samples = sb.samples();

                            let mut sum_sq = 0.0f64;
                            for &s in samples {
                                let sf = s as f64;
                                sum_sq += sf * sf;
                            }
                            let rms = (sum_sq / (samples.len().max(1) as f64)).sqrt() as f32;
                            if peak_buckets.len() < 8000 {
                                peak_buckets.push(rms.min(1.0));
                            }

                            let pkt_channels = spec.channels.count().max(1);
                            let pkt_rate = if spec.rate > 0 { spec.rate } else { src_rate };
                            if pkt_rate != resampler.in_rate || sh.out_channels != resampler.out_ch {
                                resampler = AudioResampler::new(pkt_rate, sh.out_rate, sh.out_channels);
                            }
                            if anchor_next_packet_ts {
                                anchor_next_packet_ts = false;
                                if let Some(tb) = track.codec_params.time_base {
                                    let t = tb.calc_time(packet.ts());
                                    let p_ms = t.seconds * 1000 + (t.frac * 1000.0) as u64;
                                    base_seek_ms = p_ms;
                                    sh.base_seek_ms.store(p_ms, Ordering::Release);
                                    sh.last_live_ms.store(p_ms, Ordering::Release);
                                    sh.played_frames.store(0, Ordering::Release);
                                    position_ms.store(p_ms, Ordering::Relaxed);
                                }
                            }
                            resampler.process_packet(
                                samples,
                                frame_count,
                                pkt_channels,
                                &mut resampled_buf,
                            );
                            pending_samples_offset = 0;
                            let mut abort_packet = false;
                            while pending_samples_offset < resampled_buf.len() {
                                let pushed = sh.ring.push_slice(&resampled_buf[pending_samples_offset..]);
                                pending_samples_offset += pushed;
                                if pending_samples_offset < resampled_buf.len() {
                                    while let Ok(c) = cmd_rx.try_recv() {
                                        match c {
                                            AudioCmd::SetOutputDevice(dev) => {
                                                pending_cmd = Some(AudioCmd::SetOutputDevice(dev));
                                                abort_packet = true;
                                                break;
                                            }
                                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                                            AudioCmd::Pause => {
                                                playing_flag.store(false, Ordering::Relaxed);
                                                sh.paused.store(true, Ordering::Relaxed);
                                                let _ = event_tx.send(AudioEvent::StateChanged {
                                                    stream_id: active_stream_id,
                                                    track_key: track_key.clone(),
                                                    playing: false,
                                                    buffering: false,
                                                });
                                                abort_packet = true;
                                            }
                                            AudioCmd::Resume => {
                                                playing_flag.store(true, Ordering::Relaxed);
                                                sh.paused.store(false, Ordering::Relaxed);
                                                let _ = event_tx.send(AudioEvent::StateChanged {
                                                    stream_id: active_stream_id,
                                                    track_key: track_key.clone(),
                                                    playing: true,
                                                    buffering: false,
                                                });
                                            }
                                            AudioCmd::Stop | AudioCmd::Play { .. } | AudioCmd::SeekMs(_) => {
                                                pending_cmd = Some(c);
                                                abort_packet = true;
                                                break;
                                            }
                                        }
                                    }
                                    if abort_packet || sh.paused.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(4));
                                }
                            }
                            if abort_packet {
                                continue 'decode;
                            }
                        }
                        Err(SymphoniaError::ResetRequired) => {
                            consecutive_resets += 1;
                            if consecutive_resets >= 4 {
                                if let Some(sb) = active_stream_buf.take() {
                                    sb.cancel();
                                }
                                sh.ring.clear();
                                sh.paused.store(true, Ordering::Relaxed);
                                playing_flag.store(false, Ordering::Relaxed);
                                if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                    let _ = event_tx.send(AudioEvent::Error {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        kind: AudioErrorKind::Codec,
                                        message: "Ошибка декодирования: сброс декодера".into(),
                                    });
                                }
                                break 'decode;
                            }
                            decoder.reset();
                            continue;
                        }
                        Err(SymphoniaError::DecodeError(_)) => {
                            consecutive_decode_errs += 1;
                            if consecutive_decode_errs >= 30 {
                                if let Some(sb) = active_stream_buf.take() {
                                    sb.cancel();
                                }
                                sh.ring.clear();
                                sh.paused.store(true, Ordering::Relaxed);
                                playing_flag.store(false, Ordering::Relaxed);
                                if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                    let _ = event_tx.send(AudioEvent::Error {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        kind: AudioErrorKind::Codec,
                                        message: "Повреждённый аудиопоток — декодирование остановлено".into(),
                                    });
                                }
                                break 'decode;
                            }
                            continue;
                        }
                        Err(e) => {
                            if let Some(sb) = active_stream_buf.take() {
                                sb.cancel();
                            }
                            sh.ring.clear();
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            if active_stream_id == latest_stream_id.load(Ordering::Acquire) {
                                let _ = event_tx.send(AudioEvent::Error {
                                    stream_id: active_stream_id,
                                    track_key: track_key.clone(),
                                    kind: AudioErrorKind::Codec,
                                    message: format!("Ошибка декодирования: {}", e),
                                });
                            }
                            break 'decode;
                        }
                    }
                }

                if ended_naturally {
                    resampler.finish(&mut resampled_buf);
                    if !resampled_buf.is_empty() {
                        let _ = sh.ring.push_slice(&resampled_buf);
                    }
                    if !peak_buckets.is_empty() {
                        let _ = event_tx.send(AudioEvent::Waveform {
                            track_key: track_key.clone(),
                            peaks_48: resample_waveform(&peak_buckets, 48),
                            gain: 1.0,
                            duration_secs,
                        });
                    }
                    let mut drain_start = Instant::now();
                    let mut drain_cb = sh.callback_ticks.load(Ordering::Relaxed);
                    let mut drain_stall: Option<Instant> = None;
                    loop {
                        if sh.ring.is_empty() {
                            break;
                        }
                        if sh.paused.load(Ordering::Relaxed) {
                            if let Ok(c) = cmd_rx.recv_timeout(Duration::from_millis(80)) {
                                match c {
                                    AudioCmd::SetOutputDevice(dev) => {
                                        current_device = dev.filter(|s| !s.trim().is_empty());
                                    }
                                    AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                            AudioCmd::Pause => {
                                        playing_flag.store(false, Ordering::Relaxed);
                                        sh.paused.store(true, Ordering::Relaxed);
                                    }
                                    AudioCmd::Resume => {
                                        playing_flag.store(true, Ordering::Relaxed);
                                        sh.paused.store(false, Ordering::Relaxed);
                                        drain_start = Instant::now();
                                        drain_stall = None;
                                        let _ = event_tx.send(AudioEvent::StateChanged {
                                            stream_id: active_stream_id,
                                            track_key: track_key.clone(),
                                            playing: true,
                                            buffering: false,
                                        });
                                    }
                                    AudioCmd::Stop | AudioCmd::Play { .. } | AudioCmd::SeekMs(_) => {
                                        pending_cmd = Some(c);
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        if drain_start.elapsed() >= Duration::from_secs(3) {
                            sh.device_broken.store(true, Ordering::Relaxed);
                            break;
                        }
                        let ticks = sh.callback_ticks.load(Ordering::Relaxed);
                        if ticks != drain_cb {
                            drain_cb = ticks;
                            drain_stall = None;
                        } else if drain_stall
                            .get_or_insert_with(Instant::now)
                            .elapsed()
                            >= Duration::from_millis(1200)
                        {
                            sh.device_broken.store(true, Ordering::Relaxed);
                            break;
                        }
                        let mut break_drain = false;
                        while let Ok(c) = cmd_rx.try_recv() {
                            match c {
                                AudioCmd::SetOutputDevice(dev) => {
                                    current_device = dev.filter(|s| !s.trim().is_empty());
                                }
                                AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                    AudioCmd::Pause => {
                                    playing_flag.store(false, Ordering::Relaxed);
                                    sh.paused.store(true, Ordering::Relaxed);
                                    let _ = event_tx.send(AudioEvent::StateChanged {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        playing: false,
                                        buffering: false,
                                    });
                                }
                                AudioCmd::Resume => {
                                    playing_flag.store(true, Ordering::Relaxed);
                                    sh.paused.store(false, Ordering::Relaxed);
                                    let _ = event_tx.send(AudioEvent::StateChanged {
                                        stream_id: active_stream_id,
                                        track_key: track_key.clone(),
                                        playing: true,
                                        buffering: false,
                                    });
                                }
                                AudioCmd::Stop | AudioCmd::Play { .. } | AudioCmd::SeekMs(_) => {
                                    pending_cmd = Some(c);
                                    break_drain = true;
                                    break;
                                }
                            }
                        }
                        if break_drain {
                            break;
                        }
                        position_ms.store(sh.live_position_ms(), Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(20));
                    }
                    if pending_cmd.is_none()
                        && active_stream_id == latest_stream_id.load(Ordering::Acquire)
                    {
                        has_track_flag.store(false, Ordering::Relaxed);
                        playing_flag.store(false, Ordering::Relaxed);
                        let _ = event_tx.send(AudioEvent::Ended {
                            stream_id: active_stream_id,
                            track_key,
                        });
                    }
                }
                has_track_flag.store(false, Ordering::Relaxed);
            }
        }
    }
}

struct ArcBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for ArcBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub fn compute_bytes_waveform(
    bytes: Arc<Vec<u8>>,
    ext: &str,
    cancel_gen: Option<(&Arc<AtomicU64>, u64)>,
) -> Option<(Vec<f32>, i32)> {
    let cursor = io::Cursor::new(ArcBytes(bytes));
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());
    compute_mss_waveform(mss, ext, cancel_gen)
}

pub fn compute_file_waveform(
    path: &std::path::Path,
    ext: &str,
    cancel_gen: Option<(&Arc<AtomicU64>, u64)>,
) -> Option<(Vec<f32>, i32)> {
    if let Some((g, expected)) = cancel_gen {
        if g.load(Ordering::Relaxed) != expected {
            return None;
        }
    }
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    compute_mss_waveform(mss, ext, cancel_gen)
}

fn compute_mss_waveform(
    mss: MediaSourceStream,
    ext: &str,
    cancel_gen: Option<(&Arc<AtomicU64>, u64)>,
) -> Option<(Vec<f32>, i32)> {
    if let Some((g, expected)) = cancel_gen {
        if g.load(Ordering::Relaxed) != expected {
            return None;
        }
    }
    let mut hint = Hint::new();
    if !ext.is_empty() {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .or_else(|_| Err(SymphoniaError::Unsupported("probe failed")))
        .ok()?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?
        .clone();
    let track_id = track.id;
    let duration_secs = match (track.codec_params.n_frames, track.codec_params.time_base) {
        (Some(frames), Some(tb)) => tb.calc_time(frames).seconds as i32,
        _ => 0,
    };
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;
    let mut scan_sample_buf: Option<(usize, symphonia::core::audio::SignalSpec, SampleBuffer<f32>)> = None;
    let mut rms_list = Vec::<f32>::with_capacity(512);
    let mut pkt_idx = 0usize;
    let mut bad_errs = 0u32;
    loop {
        if pkt_idx % 32 == 0 {
            if let Some((g, expected)) = cancel_gen {
                if g.load(Ordering::Relaxed) != expected {
                    return None;
                }
            }
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        pkt_idx += 1;
        match decoder.decode(&packet) {
            Ok(decoded) => {
                bad_errs = 0;
                let spec = *decoded.spec();
                let frames = decoded.frames();
                if frames == 0 {
                    continue;
                }
                let need_new_sb = match scan_sample_buf.as_ref() {
                    Some((cap, sp, _)) => *cap < frames || *sp != spec,
                    None => true,
                };
                if need_new_sb {
                    let alloc_cap = frames.max(1152);
                    scan_sample_buf = Some((alloc_cap, spec, SampleBuffer::<f32>::new(alloc_cap as u64, spec)));
                }
                let (_, _, sb) = scan_sample_buf.as_mut().unwrap();
                sb.copy_interleaved_ref(decoded);
                let samples = sb.samples();
                let ch = spec.channels.count().max(1);
                if pkt_idx % 4 == 1 && rms_list.len() < 2400 {
                    let mut sum_sq = 0.0f64;
                    let mut cnt = 0usize;
                    for frame in samples.chunks_exact(ch) {
                        let mut mono = 0.0f64;
                        for &s in frame {
                            mono += s as f64;
                        }
                        mono /= ch as f64;
                        sum_sq += mono * mono;
                        cnt += 1;
                    }
                    let rms = (sum_sq / (cnt.max(1) as f64)).sqrt() as f32;
                    rms_list.push(rms.min(1.0));
                }
            }
            Err(SymphoniaError::DecodeError(_)) => {
                bad_errs += 1;
                if bad_errs > 20 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if rms_list.len() < 8 {
        return None;
    }
    Some((resample_waveform(&rms_list, 48), duration_secs))
}
