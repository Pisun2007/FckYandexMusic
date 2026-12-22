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
    Play(AudioSourceInput),
    Pause,
    Resume,
    Stop,
    SeekMs(u64),
    SetVolume(f32),
    SetMuted(bool),
}

#[derive(Clone, Debug)]
pub enum AudioEvent {
    StateChanged { track_key: String, playing: bool, buffering: bool },
    Duration { track_key: String, duration_secs: i32 },
    Waveform { track_key: String, peaks_48: Vec<f32>, gain: f32, duration_secs: i32 },
    Ended { track_key: String },
    Error { track_key: String, message: String },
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
            if self.buf.interrupt_pending.swap(false, Ordering::AcqRel) {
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

struct SpscRing {
    buf: Box<[UnsafeCell<f32>]>,
    cap: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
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
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            flush_epoch: AtomicU64::new(0),
            consumer_epoch: AtomicU64::new(0),
        }
    }

    fn check_flush(&self) {
        let fe = self.flush_epoch.load(Ordering::Acquire);
        if self.consumer_epoch.load(Ordering::Relaxed) != fe {
            let h = self.head.load(Ordering::Acquire);
            self.tail.store(h, Ordering::Release);
            self.consumer_epoch.store(fe, Ordering::Release);
        }
    }

    fn available(&self) -> usize {
        self.check_flush();
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Relaxed);
        if h >= t { h - t } else { self.cap - t + h }
    }

    fn pop_sample(&self) -> Option<f32> {
        self.check_flush();
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        if t == h {
            return None;
        }
        let v = unsafe { *self.buf[t].get() };
        let next = if t + 1 == self.cap { 0 } else { t + 1 };
        self.tail.store(next, Ordering::Release);
        Some(v)
    }

    fn len(&self) -> usize {
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Acquire);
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
        let mut h = self.head.load(Ordering::Relaxed);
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
        self.head.store(h, Ordering::Release);
        n
    }
}

struct SharedOutput {
    ring: SpscRing,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    paused: AtomicBool,
    device_broken: AtomicBool,
    played_frames: AtomicU64,
    callback_ticks: AtomicU64,
    out_rate: u32,
    out_channels: usize,
}

impl SharedOutput {
    fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }
    fn set_volume(&self, v: f32) {
        self.volume_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
}

pub struct AudioEngine {
    cmd_tx: Sender<AudioCmd>,
    pub event_rx: Receiver<AudioEvent>,
    position_ms: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
    has_track: Arc<AtomicBool>,
    pending_seek: Arc<AtomicU64>,
    shared_output: Arc<Mutex<Option<Arc<SharedOutput>>>>,
    active_stream: Arc<Mutex<Option<Arc<StreamBuffer>>>>,
}

const NO_PENDING_SEEK: u64 = u64::MAX;

impl AudioEngine {
    pub fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();
        let (event_tx, event_rx) = mpsc::channel::<AudioEvent>();
        let position_ms = Arc::new(AtomicU64::new(0));
        let playing = Arc::new(AtomicBool::new(false));
        let has_track = Arc::new(AtomicBool::new(false));
        let pending_seek = Arc::new(AtomicU64::new(NO_PENDING_SEEK));
        let shared_output: Arc<Mutex<Option<Arc<SharedOutput>>>> = Arc::new(Mutex::new(None));
        let active_stream: Arc<Mutex<Option<Arc<StreamBuffer>>>> = Arc::new(Mutex::new(None));

        let pos_bg = Arc::clone(&position_ms);
        let play_bg = Arc::clone(&playing);
        let has_bg = Arc::clone(&has_track);
        let seek_bg = Arc::clone(&pending_seek);
        let so_bg = Arc::clone(&shared_output);
        let as_bg = Arc::clone(&active_stream);

        thread::Builder::new()
            .name("FckYandex-audio".into())
            .spawn(move || {
                run_audio_thread(cmd_rx, event_tx, pos_bg, play_bg, has_bg, seek_bg, so_bg, as_bg)
            })
            .expect("audio thread spawn failed");

        Self {
            cmd_tx,
            event_rx,
            position_ms,
            playing,
            has_track,
            pending_seek,
            shared_output,
            active_stream,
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
                self.pending_seek.store(NO_PENDING_SEEK, Ordering::Release);
                self.playing.store(false, Ordering::Relaxed);
                if let Some(sb) = self.active_stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sb.cancel();
                }
                if let Some(sh) = self.shared_output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    sh.paused.store(true, Ordering::Relaxed);
                    sh.ring.clear();
                }
            }
            AudioCmd::Play(_) => {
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

    pub fn position_ms(&self) -> u64 {
        let ps = self.pending_seek.load(Ordering::Acquire);
        if ps != NO_PENDING_SEEK {
            return ps;
        }
        self.position_ms.load(Ordering::Relaxed)
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn has_active_track(&self) -> bool {
        self.has_track.load(Ordering::Relaxed)
    }
}

fn open_wasapi_stream(shared: &Arc<SharedOutput>) -> Result<(cpal::Stream, StreamConfig), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "Не найдено аудиоустройство вывода".to_string())?;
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
        SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                fill_output_f32(data, &sh_f, channels);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => {
            let mut scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let cap = scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let slice = &mut scratch[..chunk.len()];
                        fill_output_f32(slice, &sh_f, channels);
                        for (d, s) in chunk.iter_mut().zip(slice.iter()) {
                            *d = (*s * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut scratch = vec![0.0f32; 4096];
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let cap = scratch.len();
                    for chunk in data.chunks_mut(cap) {
                        let slice = &mut scratch[..chunk.len()];
                        fill_output_f32(slice, &sh_f, channels);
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

fn fill_output_f32(data: &mut [f32], shared: &SharedOutput, channels: usize) {
    shared.callback_ticks.fetch_add(1, Ordering::Relaxed);
    shared.ring.check_flush();
    if shared.paused.load(Ordering::Relaxed) {
        data.fill(0.0);
        return;
    }
    let muted = shared.muted.load(Ordering::Relaxed);
    let gain = if muted { 0.0 } else { shared.volume() };
    let ch = channels.max(1);
    let mut frames_popped = 0usize;
    for chunk in data.chunks_mut(ch) {
        if shared.ring.available() >= ch {
            for sample in chunk.iter_mut() {
                let v = shared.ring.pop_sample().unwrap_or(0.0) * gain;
                *sample = v.clamp(-1.0, 1.0);
            }
            frames_popped += 1;
        } else {
            for sample in chunk.iter_mut() {
                *sample = 0.0;
            }
        }
    }
    if frames_popped > 0 {
        shared
            .played_frames
            .fetch_add(frames_popped as u64, Ordering::Relaxed);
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
            let v = if in_ch == 1 {
                get(0)
            } else if in_ch == 2 {
                0.5 * (get(0) + get(1))
            } else if in_ch >= 6 {
                let l = get(0);
                let r = get(1);
                let c = get(2);
                let ls = get(4);
                let rs = get(5);
                (0.5 * (l + r) + 0.7071 * c + 0.5 * (ls + rs)) * 0.6
            } else {
                let mut sum = 0.0f32;
                for ch in 0..in_ch {
                    sum += get(ch);
                }
                sum / (in_ch as f32)
            };
            planar[0].push(v.clamp(-1.0, 1.0));
        } else if out_ch == 2 {
            let (l, r) = if in_ch == 1 {
                let m = get(0);
                (m, m)
            } else if in_ch == 2 {
                (get(0), get(1))
            } else if in_ch >= 6 {
                let fl = get(0);
                let fr = get(1);
                let fc = get(2);
                let rl = get(4);
                let rr = get(5);
                (
                    ((fl + 0.7071 * fc + 0.7071 * rl) * 0.7071).clamp(-1.0, 1.0),
                    ((fr + 0.7071 * fc + 0.7071 * rr) * 0.7071).clamp(-1.0, 1.0),
                )
            } else {
                let mut l_acc = get(0);
                let mut r_acc = get(1);
                let extra = in_ch - 2;
                for ch in 2..in_ch {
                    let s = get(ch) / (extra as f32).max(1.0);
                    l_acc += s * 0.5;
                    r_acc += s * 0.5;
                }
                (l_acc.clamp(-1.0, 1.0), r_acc.clamp(-1.0, 1.0))
            };
            planar[0].push(l);
            planar[1].push(r);
        } else {
            for ch in 0..out_ch {
                let v = if in_ch == 1 {
                    get(0)
                } else {
                    get(ch.min(in_ch - 1))
                };
                planar[ch].push(v);
            }
        }
    }
}

struct AudioResampler {
    in_rate: u32,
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
        let Some(ref mut resampler) = self.inner else {
            return;
        };
        while self.in_buf[0].len() >= self.chunk_size {
            for ch in 0..self.out_ch {
                self.chunk_buf[ch].copy_from_slice(&self.in_buf[ch][..self.chunk_size]);
                self.in_buf[ch].drain(..self.chunk_size);
            }
            if let Ok(out_planar) = resampler.process(&self.chunk_buf, None) {
                let out_frames = out_planar.first().map(|v| v.len()).unwrap_or(0);
                out_interleaved.reserve(out_frames * self.out_ch);
                for f in 0..out_frames {
                    for ch in 0..self.out_ch {
                        out_interleaved.push(out_planar[ch][f]);
                    }
                }
            }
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
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::new(target_s, target_f),
                track_id: Some(track_id),
            },
        )
        .or_else(|_| {
            format.seek(
                SeekMode::Accurate,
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

fn reopen_wasapi_output(
    current_vol: f32,
    current_muted: bool,
) -> Result<(cpal::Stream, Arc<SharedOutput>), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "Не найдено аудиоустройство вывода".to_string())?;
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
        callback_ticks: AtomicU64::new(0),
        out_rate: cfg.sample_rate.0,
        out_channels: out_ch,
    });
    let (st2, _) = open_wasapi_stream(&fixed)?;
    Ok((st2, fixed))
}

#[cfg(windows)]
fn boost_audio_thread_priority() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
    }
    const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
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
    shared_output_slot: Arc<Mutex<Option<Arc<SharedOutput>>>>,
    active_stream_slot: Arc<Mutex<Option<Arc<StreamBuffer>>>>,
) {
    boost_audio_thread_priority();
    let mut current_vol = 0.72f32;
    let mut current_muted = false;

    let mut output_holder: Option<(cpal::Stream, Arc<SharedOutput>)> = None;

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
            AudioCmd::SetVolume(v) => {
                current_vol = v.clamp(0.0, 1.0);
                if let Some((_, sh)) = &output_holder {
                    sh.set_volume(current_vol);
                }
            }
            AudioCmd::SetMuted(m) => {
                current_muted = m;
                if let Some((_, sh)) = &output_holder {
                    sh.muted.store(current_muted, Ordering::Relaxed);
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
                    sh.ring.clear();
                }
            }
            AudioCmd::SeekMs(ms) => {
                pending_seek_atomic.store(ms, Ordering::Release);
                position_ms.store(ms, Ordering::Relaxed);
            }
            AudioCmd::Play(input) => {
                if let Some(sb) = active_stream_buf.take() {
                    sb.cancel();
                }
                has_track_flag.store(false, Ordering::Relaxed);

                let need_reopen = match &output_holder {
                    None => true,
                    Some((_, sh)) => sh.device_broken.load(Ordering::Relaxed),
                };
                if need_reopen {
                    output_holder = None;
                    match reopen_wasapi_output(current_vol, current_muted) {
                        Ok(new_out) => {
                            *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(Arc::clone(&new_out.1));
                            output_holder = Some(new_out);
                        }
                        Err(e) => {
                            *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            let key = match &input {
                                AudioSourceInput::LocalFile { track_key, .. } => track_key.clone(),
                                AudioSourceInput::Streaming { track_key, .. } => track_key.clone(),
                            };
                            let _ = event_tx.send(AudioEvent::Error { track_key: key, message: e });
                            continue;
                        }
                    }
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
                            let _ = event_tx.send(AudioEvent::Error {
                                track_key,
                                message: "Локальный файл не найден".to_string(),
                            });
                            continue;
                        }
                        (track_key, ext, None, Some(path))
                    }
                    AudioSourceInput::Streaming { track_key, stream, ext } => {
                        active_stream_buf = Some(Arc::clone(&stream));
                        *active_stream_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::clone(&stream));
                        let _ = event_tx.send(AudioEvent::StateChanged {
                            track_key: track_key.clone(),
                            playing: true,
                            buffering: true,
                        });
                        let min_bytes = if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4") {
                            64 * 1024
                        } else {
                            20 * 1024
                        };
                        let mut waited = 0u32;
                        while stream.len() < min_bytes && !stream.is_done() && !stream.is_cancelled() && waited < 240 {
                            thread::sleep(Duration::from_millis(25));
                            waited += 1;
                            if let Ok(c) = cmd_rx.try_recv() {
                                match c {
                                    AudioCmd::Play(_) | AudioCmd::Stop => {
                                        stream.cancel();
                                        pending_cmd = Some(c);
                                        break;
                                    }
                                    AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                    AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
                                    AudioCmd::Pause => { playing_flag.store(false, Ordering::Relaxed); sh.paused.store(true, Ordering::Relaxed); }
                                    AudioCmd::Resume => { playing_flag.store(true, Ordering::Relaxed); sh.paused.store(false, Ordering::Relaxed); }
                                    AudioCmd::SeekMs(ms) => {
                                        pending_seek_atomic.store(ms, Ordering::Release);
                                        position_ms.store(ms, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        if pending_cmd.is_some() || stream.is_cancelled() {
                            sh.paused.store(true, Ordering::Relaxed);
                            continue;
                        }
                        if let Some(err) = stream.error() {
                            stream.cancel();
                            active_stream_buf = None;
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            let _ = event_tx.send(AudioEvent::Error { track_key, message: err });
                            continue;
                        }
                        if stream.len() < 4096 && !stream.is_done() {
                            stream.cancel();
                            active_stream_buf = None;
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            let _ = event_tx.send(AudioEvent::Error {
                                track_key,
                                message: "Таймаут подключения к аудиопотоку".to_string(),
                            });
                            continue;
                        }
                        if stream.len() == 0 {
                            stream.cancel();
                            active_stream_buf = None;
                            sh.paused.store(true, Ordering::Relaxed);
                            playing_flag.store(false, Ordering::Relaxed);
                            let _ = event_tx.send(AudioEvent::Error {
                                track_key,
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
                            AudioCmd::Play(_) | AudioCmd::Stop => {
                                if let Some(ref sb) = maybe_stream {
                                    sb.cancel();
                                }
                                pending_cmd = Some(c);
                                aborted_probe = true;
                                break;
                            }
                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                            AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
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
                if aborted_probe {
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
                        let _ = event_tx.send(AudioEvent::Error {
                            track_key,
                            message: format!("Не удалось разобрать аудиоформат: {}", last_probe_err),
                        });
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
                        let _ = event_tx.send(AudioEvent::Error {
                            track_key,
                            message: "Аудиодорожка не найдена".into(),
                        });
                        continue;
                    }
                };
                let track_id = track.id;
                let src_rate = track.codec_params.sample_rate.unwrap_or(44100);
                let src_channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(2).max(1);
                let duration_secs = match (track.codec_params.n_frames, track.codec_params.time_base) {
                    (Some(frames), Some(tb)) => {
                        let t = tb.calc_time(frames);
                        t.seconds as i32
                    }
                    _ => 0,
                };
                if duration_secs > 0 {
                    let _ = event_tx.send(AudioEvent::Duration {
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
                        let _ = event_tx.send(AudioEvent::Error {
                            track_key,
                            message: format!("Ошибка декодера: {}", e),
                        });
                        continue;
                    }
                };

                let start_paused = sh.paused.load(Ordering::Relaxed);
                has_track_flag.store(true, Ordering::Relaxed);
                playing_flag.store(!start_paused, Ordering::Relaxed);
                let _ = event_tx.send(AudioEvent::StateChanged {
                    track_key: track_key.clone(),
                    playing: !start_paused,
                    buffering: false,
                });

                let mut max_ring = (sh.out_rate as usize) * sh.out_channels * 2;
                let mut resampler = AudioResampler::new(src_rate, sh.out_rate, sh.out_channels);
                let mut resampled_buf: Vec<f32> = Vec::with_capacity(4096);
                let mut base_seek_ms = 0u64;
                let mut peak_buckets = Vec::<f32>::with_capacity(256);
                let mut ended_naturally = false;
                let mut consecutive_decode_errs = 0u32;
                let mut consecutive_resets = 0u32;
                let mut consecutive_zero_frames = 0u32;
                let mut last_cb_ticks = sh.callback_ticks.load(Ordering::Relaxed);
                let mut stall_since: Option<Instant> = None;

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
                        sh.played_frames.store(0, Ordering::Relaxed);
                        base_seek_ms = actual_ms;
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
                        match c {
                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                            AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
                            AudioCmd::Pause => {
                                playing_flag.store(false, Ordering::Relaxed);
                                sh.paused.store(true, Ordering::Relaxed);
                                let _ = event_tx.send(AudioEvent::StateChanged {
                                    track_key: track_key.clone(),
                                    playing: false,
                                    buffering: false,
                                });
                            }
                            AudioCmd::Resume => {
                                playing_flag.store(true, Ordering::Relaxed);
                                sh.paused.store(false, Ordering::Relaxed);
                                let _ = event_tx.send(AudioEvent::StateChanged {
                                    track_key: track_key.clone(),
                                    playing: true,
                                    buffering: false,
                                });
                            }
                            AudioCmd::Stop | AudioCmd::Play(_) => {
                                pending_cmd = Some(c);
                                break 'decode;
                            }
                            AudioCmd::SeekMs(target_ms) => {
                                queued_seek_ms = Some(target_ms);
                                deferred_seek_ms = None;
                                deferred_seek_retries = 0;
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
                            sh.played_frames.store(0, Ordering::Relaxed);
                            base_seek_ms = actual_ms;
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
                            track_key: track_key.clone(),
                            playing: !sh.paused.load(Ordering::Relaxed),
                            buffering: false,
                        });
                    }

                    let played_ms = (sh.played_frames.load(Ordering::Relaxed) * 1000) / (sh.out_rate.max(1) as u64);
                    if pending_seek_atomic.load(Ordering::Acquire) == NO_PENDING_SEEK {
                        position_ms.store(base_seek_ms + played_ms, Ordering::Relaxed);
                    }

                    if sh.paused.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }

                    {
                        let len = sh.ring.len();
                        if len >= max_ring {
                            let ticks = sh.callback_ticks.load(Ordering::Relaxed);
                            if ticks != last_cb_ticks {
                                last_cb_ticks = ticks;
                                stall_since = None;
                            } else if stall_since
                                .get_or_insert_with(Instant::now)
                                .elapsed()
                                >= Duration::from_millis(2500)
                            {
                                let cur_pos = position_ms.load(Ordering::Relaxed);
                                sh.device_broken.store(true, Ordering::Relaxed);
                                sh.paused.store(true, Ordering::Relaxed);
                                output_holder = None;
                                match reopen_wasapi_output(current_vol, current_muted) {
                                    Ok(new_out) => {
                                        let new_sh = Arc::clone(&new_out.1);
                                        *shared_output_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(Arc::clone(&new_sh));
                                        new_sh.paused.store(false, Ordering::Relaxed);
                                        new_sh.played_frames.store(0, Ordering::Relaxed);
                                        base_seek_ms = cur_pos;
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
                                        let _ = event_tx.send(AudioEvent::Error {
                                            track_key: track_key.clone(),
                                            message: e,
                                        });
                                        break 'decode;
                                    }
                                }
                            }
                            thread::sleep(Duration::from_millis(12));
                            continue;
                        } else {
                            let ticks = sh.callback_ticks.load(Ordering::Relaxed);
                            if ticks != last_cb_ticks {
                                last_cb_ticks = ticks;
                                stall_since = None;
                            }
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
                            let _ = event_tx.send(AudioEvent::Error {
                                track_key: track_key.clone(),
                                message: "Таймаут загрузки аудиопотока".into(),
                            });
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
                            let mut sb = SampleBuffer::<f32>::new(frame_count as u64, spec);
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
                            let _ = src_channels;
                            if pkt_rate != resampler.in_rate || sh.out_channels != resampler.out_ch {
                                resampler = AudioResampler::new(pkt_rate, sh.out_rate, sh.out_channels);
                            }
                            resampler.process_packet(
                                samples,
                                frame_count,
                                pkt_channels,
                                &mut resampled_buf,
                            );
                            let mut offset = 0usize;
                            let mut abort_packet = false;
                            while offset < resampled_buf.len() {
                                let pushed = sh.ring.push_slice(&resampled_buf[offset..]);
                                offset += pushed;
                                if offset < resampled_buf.len() {
                                    while let Ok(c) = cmd_rx.try_recv() {
                                        match c {
                                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                            AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
                                            AudioCmd::Pause => {
                                                playing_flag.store(false, Ordering::Relaxed);
                                                sh.paused.store(true, Ordering::Relaxed);
                                                let _ = event_tx.send(AudioEvent::StateChanged {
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
                                                    track_key: track_key.clone(),
                                                    playing: true,
                                                    buffering: false,
                                                });
                                            }
                                            AudioCmd::Stop | AudioCmd::Play(_) | AudioCmd::SeekMs(_) => {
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
                                let _ = event_tx.send(AudioEvent::Error {
                                    track_key: track_key.clone(),
                                    message: "Ошибка декодирования: сброс декодера".into(),
                                });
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
                                let _ = event_tx.send(AudioEvent::Error {
                                    track_key: track_key.clone(),
                                    message: "Повреждённый аудиопоток — декодирование остановлено".into(),
                                });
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
                            let _ = event_tx.send(AudioEvent::Error {
                                track_key: track_key.clone(),
                                message: format!("Ошибка декодирования: {}", e),
                            });
                            break 'decode;
                        }
                    }
                }

                if ended_naturally {
                    if !peak_buckets.is_empty() {
                        let _ = event_tx.send(AudioEvent::Waveform {
                            track_key: track_key.clone(),
                            peaks_48: resample_waveform(&peak_buckets, 48),
                            gain: 1.0,
                            duration_secs,
                        });
                    }
                    let drain_start = Instant::now();
                    let mut drain_cb = sh.callback_ticks.load(Ordering::Relaxed);
                    let mut drain_stall: Option<Instant> = None;
                    loop {
                        let empty = sh.ring.is_empty();
                        if empty || sh.paused.load(Ordering::Relaxed) {
                            break;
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
                                AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                                AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
                                AudioCmd::Pause => {
                                    playing_flag.store(false, Ordering::Relaxed);
                                    sh.paused.store(true, Ordering::Relaxed);
                                }
                                AudioCmd::Resume => {
                                    playing_flag.store(true, Ordering::Relaxed);
                                    sh.paused.store(false, Ordering::Relaxed);
                                }
                                AudioCmd::Stop | AudioCmd::Play(_) | AudioCmd::SeekMs(_) => {
                                    pending_cmd = Some(c);
                                    break_drain = true;
                                    break;
                                }
                            }
                        }
                        if break_drain {
                            break;
                        }
                        let played_ms = (sh.played_frames.load(Ordering::Relaxed) * 1000) / (sh.out_rate.max(1) as u64);
                        position_ms.store(base_seek_ms + played_ms, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(20));
                    }
                    if pending_cmd.is_none() {
                        has_track_flag.store(false, Ordering::Relaxed);
                        playing_flag.store(false, Ordering::Relaxed);
                        let _ = event_tx.send(AudioEvent::Ended { track_key });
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

pub fn compute_bytes_rms_waveform(bytes: Arc<Vec<u8>>, ext: &str) -> Option<(Vec<f32>, i32)> {
    let cursor = io::Cursor::new(ArcBytes(bytes));
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());
    let mut hint = Hint::new();
    if !ext.is_empty() {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .or_else(|_| {
            Err(SymphoniaError::Unsupported("probe failed"))
        })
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
    let mut rms_list = Vec::<f32>::with_capacity(512);
    let mut pkt_idx = 0usize;
    let mut bad_errs = 0u32;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        pkt_idx += 1;
        if pkt_idx % 4 != 1 {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                bad_errs = 0;
                let spec = *decoded.spec();
                let frames = decoded.frames();
                if frames == 0 {
                    continue;
                }
                let mut sb = SampleBuffer::<f32>::new(frames as u64, spec);
                sb.copy_interleaved_ref(decoded);
                let samples = sb.samples();
                let mut sum_sq = 0.0f64;
                let mut cnt = 0usize;
                let ch = spec.channels.count().max(1);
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
                if rms_list.len() >= 2400 {
                    break;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_wav(secs: u32, rate: u32) -> Vec<u8> {
        let samples = secs * rate;
        let data_len = samples * 2;
        let mut buf = Vec::with_capacity(44 + data_len as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_len).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * 2).to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..samples {
            let v = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf
    }

    #[test]
    fn perform_format_seek_lands_on_target_ms() {
        let wav = make_test_wav(3, 8000);
        let mss = MediaSourceStream::new(Box::new(io::Cursor::new(wav)), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("wav");
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .expect("probe wav");
        let mut format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .expect("wav track")
            .clone();
        let tid = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .expect("wav decoder");
        let actual = perform_format_seek(&mut format, &mut decoder, &track, tid, 1500, 0)
            .expect("seek ok");
        assert!((1400..=1600).contains(&actual), "actual_ms={actual}");
    }

    #[test]
    fn stream_reader_rejects_end_seek_when_length_unknown() {
        let sb = StreamBuffer::new(None);
        sb.push(&[0u8; 1024]);
        let mut r = StreamReader {
            buf: sb,
            pos: 0,
            in_probe: Arc::new(AtomicBool::new(false)),
            is_mp4: false,
        };
        assert!(r.seek(SeekFrom::End(-16)).is_err());
        assert_eq!(r.seek(SeekFrom::Start(128)).unwrap(), 128);
    }

    #[test]
    fn spsc_ring_push_pop_and_flush() {
        let r = SpscRing::new(4);
        assert_eq!(r.push_slice(&[1.0, 2.0, 3.0]), 3);
        assert_eq!(r.available(), 3);
        assert_eq!(r.pop_sample(), Some(1.0));
        r.clear();
        assert_eq!(r.available(), 0);
        assert_eq!(r.pop_sample(), None);
        assert_eq!(r.push_slice(&[9.0, 8.0]), 2);
        assert_eq!(r.pop_sample(), Some(9.0));
    }

    #[test]
    fn mix_downmix_stereo_to_mono_and_51_to_stereo() {
        let stereo_right = [0.0f32, 1.0, 0.0, 0.8];
        let mut mono = vec![Vec::new()];
        mix_packet_to_planar(&stereo_right, 2, 2, 1, &mut mono);
        assert!((mono[0][0] - 0.5).abs() < 1e-5);
        assert!((mono[0][1] - 0.4).abs() < 1e-5);

        let ch51 = [0.0f32, 0.0, 1.0, 0.0, 0.0, 0.0];
        let mut st = vec![Vec::new(), Vec::new()];
        mix_packet_to_planar(&ch51, 1, 6, 2, &mut st);
        assert!(st[0][0] > 0.4 && st[1][0] > 0.4);
    }

    #[test]
    fn resampler_converts_44100_to_48000_cleanly() {
        let mut r = AudioResampler::new(44100, 48000, 2);
        let frames = 2048;
        let mut input = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = ((i as f32 * 2.0 * std::f32::consts::PI * 1000.0) / 44100.0).sin() * 0.5;
            input.push(s);
            input.push(s);
        }
        let mut out = Vec::new();
        r.process_packet(&input, frames, 2, &mut out);
        assert!(out.len() > 2000);
        assert!(out.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn stream_reader_interrupts_immediately() {
        let sb = StreamBuffer::new(None);
        let sb_notify = Arc::clone(&sb);
        let mut r = StreamReader {
            buf: sb,
            pos: 0,
            in_probe: Arc::new(AtomicBool::new(false)),
            is_mp4: false,
        };
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            sb_notify.notify_interrupt();
        });
        let start = Instant::now();
        let mut buf = [0u8; 64];
        let err = r.read(&mut buf).unwrap_err();
        t.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn stream_reader_reads_after_clear_interrupt() {
        let sb = StreamBuffer::new(None);
        sb.push(&[42u8; 32]);
        sb.notify_interrupt();
        sb.clear_interrupt();
        let mut r = StreamReader {
            buf: sb,
            pos: 0,
            in_probe: Arc::new(AtomicBool::new(false)),
            is_mp4: false,
        };
        let mut buf = [0u8; 16];
        let n = r.read(&mut buf).expect("read should succeed after clear_interrupt");
        assert_eq!(n, 16);
        assert_eq!(buf[0], 42);
    }

    #[test]
    fn compute_bytes_rms_waveform_includes_right_channel() {
        let rate = 8000u32;
        let frames = rate * 6;
        let data_len = frames * 4;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let l = 0i16;
            let r = ((i as f32 * 0.1).sin() * 12000.0) as i16;
            wav.extend_from_slice(&l.to_le_bytes());
            wav.extend_from_slice(&r.to_le_bytes());
        }
        let (peaks, _) = compute_bytes_rms_waveform(Arc::new(wav), "wav").expect("waveform");
        assert!(peaks.iter().any(|&p| p > 0.05));
    }
}
