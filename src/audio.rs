use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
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
    #[allow(dead_code)]
    SetNormalize(bool),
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
    pub total_len: Option<u64>,
    pub done: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub struct StreamBuffer {
    inner: Mutex<StreamInner>,
    cv: Condvar,
}

impl StreamBuffer {
    pub fn new(total_len: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StreamInner {
                data: Vec::with_capacity(256 * 1024),
                total_len,
                done: false,
                cancelled: false,
                error: None,
            }),
            cv: Condvar::new(),
        })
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
        if g.total_len.is_none() {
            g.total_len = Some(g.data.len() as u64);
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
        if g.done && g.error.is_none() && !g.cancelled && !g.data.is_empty() {
            Some(Arc::new(g.data.clone()))
        } else {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).data.len()
    }

    pub fn peek_head(&self, max_len: usize) -> Vec<u8> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.data.len().min(max_len);
        g.data[..n].to_vec()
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
            let p = self.pos as usize;
            if p < g.data.len() {
                let n = (g.data.len() - p).min(out.len());
                out[..n].copy_from_slice(&g.data[p..p + n]);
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
                && p > g.data.len().saturating_add(64 * 1024)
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
            _ => g.total_len.unwrap_or(g.data.len() as u64) as i64,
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

struct SharedOutput {
    ring: Mutex<VecDeque<f32>>,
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

        let pos_bg = Arc::clone(&position_ms);
        let play_bg = Arc::clone(&playing);
        let has_bg = Arc::clone(&has_track);
        let seek_bg = Arc::clone(&pending_seek);

        thread::Builder::new()
            .name("FckYandex-audio".into())
            .spawn(move || run_audio_thread(cmd_rx, event_tx, pos_bg, play_bg, has_bg, seek_bg))
            .expect("audio thread spawn failed");

        Self {
            cmd_tx,
            event_rx,
            position_ms,
            playing,
            has_track,
            pending_seek,
        }
    }

    pub fn send(&self, cmd: AudioCmd) {
        if let AudioCmd::SeekMs(ms) = &cmd {
            self.pending_seek.store(*ms, Ordering::Release);
            self.position_ms.store(*ms, Ordering::Relaxed);
        } else if matches!(cmd, AudioCmd::Stop) {
            self.pending_seek.store(NO_PENDING_SEEK, Ordering::Release);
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
            let mut scratch: Vec<f32> = Vec::with_capacity(4096);
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    if scratch.len() < data.len() {
                        scratch.resize(data.len(), 0.0);
                    }
                    let slice = &mut scratch[..data.len()];
                    fill_output_f32(slice, &sh_f, channels);
                    for (d, s) in data.iter_mut().zip(slice.iter()) {
                        *d = (*s * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut scratch: Vec<f32> = Vec::with_capacity(4096);
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    if scratch.len() < data.len() {
                        scratch.resize(data.len(), 0.0);
                    }
                    let slice = &mut scratch[..data.len()];
                    fill_output_f32(slice, &sh_f, channels);
                    for (d, s) in data.iter_mut().zip(slice.iter()) {
                        *d = ((*s * 0.5 + 0.5) * u16::MAX as f32).clamp(0.0, u16::MAX as f32) as u16;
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
    if shared.paused.load(Ordering::Relaxed) {
        data.fill(0.0);
        return;
    }
    let muted = shared.muted.load(Ordering::Relaxed);
    let gain = if muted { 0.0 } else { shared.volume() };

    let mut ring = shared.ring.lock().unwrap_or_else(|e| e.into_inner());
    let mut frames_popped = 0usize;
    for chunk in data.chunks_mut(channels.max(1)) {
        if ring.len() >= channels {
            for sample in chunk.iter_mut() {
                let v = ring.pop_front().unwrap_or(0.0) * gain;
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
    let fixed = Arc::new(SharedOutput {
        ring: Mutex::new(VecDeque::with_capacity(
            (cfg.sample_rate.0 as usize) * (cfg.channels as usize).max(1),
        )),
        volume_bits: AtomicU32::new(current_vol.to_bits()),
        muted: AtomicBool::new(current_muted),
        paused: AtomicBool::new(true),
        device_broken: AtomicBool::new(false),
        played_frames: AtomicU64::new(0),
        callback_ticks: AtomicU64::new(0),
        out_rate: cfg.sample_rate.0,
        out_channels: (cfg.channels as usize).max(1),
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
            AudioCmd::SetNormalize(_) => {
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
                has_track_flag.store(false, Ordering::Relaxed);
                playing_flag.store(false, Ordering::Relaxed);
                pending_seek_atomic.store(NO_PENDING_SEEK, Ordering::Release);
                position_ms.store(0, Ordering::Relaxed);
                if let Some((_, sh)) = &output_holder {
                    sh.paused.store(true, Ordering::Relaxed);
                    sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
                        Ok(new_out) => output_holder = Some(new_out),
                        Err(e) => {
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
                sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
                sh.played_frames.store(0, Ordering::Relaxed);
                sh.paused.store(false, Ordering::Relaxed);
                let ps_init = pending_seek_atomic.load(Ordering::Acquire);
                position_ms.store(if ps_init != NO_PENDING_SEEK { ps_init } else { 0 }, Ordering::Relaxed);

                let (track_key, ext, maybe_stream, local_path_opt): (String, String, Option<Arc<StreamBuffer>>, Option<PathBuf>) = match input {
                    AudioSourceInput::LocalFile { track_key, path, ext } => {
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
                                    AudioCmd::SetNormalize(_) => {}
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
                            AudioCmd::SetNormalize(_) => {}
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
                        sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
                let mut base_seek_ms = 0u64;
                let mut peak_buckets = Vec::<f32>::with_capacity(256);
                let mut ended_naturally = false;
                let mut consecutive_decode_errs = 0u32;
                let mut consecutive_resets = 0u32;
                let mut consecutive_zero_frames = 0u32;
                let mut last_cb_ticks = sh.callback_ticks.load(Ordering::Relaxed);
                let mut stall_since: Option<Instant> = None;

                let initial_seek = pending_seek_atomic.swap(NO_PENDING_SEEK, Ordering::AcqRel);
                if initial_seek != NO_PENDING_SEEK && initial_seek > 0 {
                    if let Some(actual_ms) = perform_format_seek(
                        &mut format,
                        &mut decoder,
                        &track,
                        track_id,
                        initial_seek,
                        0,
                    ) {
                        sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        sh.played_frames.store(0, Ordering::Relaxed);
                        base_seek_ms = actual_ms;
                        position_ms.store(actual_ms, Ordering::Relaxed);
                    }
                }

                'decode: loop {
                    let mut queued_seek_ms: Option<u64> = None;
                    while let Ok(c) = cmd_rx.try_recv() {
                        match c {
                            AudioCmd::SetVolume(v) => { current_vol = v; sh.set_volume(v); }
                            AudioCmd::SetMuted(m) => { current_muted = m; sh.muted.store(m, Ordering::Relaxed); }
                            AudioCmd::SetNormalize(_) => {}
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
                            }
                        }
                    }

                    if let Some(target_ms) = queued_seek_ms {
                        let cur_played_ms = (sh.played_frames.load(Ordering::Relaxed) * 1000) / (sh.out_rate.max(1) as u64);
                        if let Some(actual_ms) = perform_format_seek(
                            &mut format,
                            &mut decoder,
                            &track,
                            track_id,
                            target_ms,
                            base_seek_ms + cur_played_ms,
                        ) {
                            sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
                            sh.played_frames.store(0, Ordering::Relaxed);
                            base_seek_ms = actual_ms;
                            position_ms.store(actual_ms, Ordering::Relaxed);
                        }
                        let cur_pending = pending_seek_atomic.load(Ordering::Acquire);
                        if cur_pending == target_ms {
                            pending_seek_atomic.store(NO_PENDING_SEEK, Ordering::Release);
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
                        let len = sh.ring.lock().unwrap_or_else(|e| e.into_inner()).len();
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
                                        new_sh.paused.store(false, Ordering::Relaxed);
                                        new_sh.played_frames.store(0, Ordering::Relaxed);
                                        base_seek_ms = cur_pos;
                                        last_cb_ticks = new_sh.callback_ticks.load(Ordering::Relaxed);
                                        stall_since = None;
                                        sh = new_sh;
                                        max_ring = (sh.out_rate as usize) * sh.out_channels * 2;
                                        output_holder = Some(new_out);
                                        continue;
                                    }
                                    Err(e) => {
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
                            break 'decode;
                        }
                        Err(SymphoniaError::IoError(e)) if e.kind() == io::ErrorKind::TimedOut => {
                            if let Some(sb) = active_stream_buf.take() {
                                sb.cancel();
                            }
                            sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
                            let out_ch = sh.out_channels.max(1);
                            let ratio = (pkt_rate as f64) / (sh.out_rate.max(1) as f64);
                            let out_frames = ((frame_count as f64) / ratio).ceil().max(1.0) as usize;
                            let mut ring = sh.ring.lock().unwrap_or_else(|e| e.into_inner());
                            for of in 0..out_frames {
                                let sf = ((of as f64) * ratio) as usize;
                                let sf_idx = sf.min(frame_count - 1);
                                let base = sf_idx * pkt_channels;
                                for ch in 0..out_ch {
                                    let src_ch = if pkt_channels == 1 { 0 } else { ch.min(pkt_channels - 1) };
                                    if let Some(&sample) = samples.get(base + src_ch) {
                                        ring.push_back(sample);
                                    } else {
                                        ring.push_back(0.0);
                                    }
                                }
                            }
                        }
                        Err(SymphoniaError::DecodeError(_)) => {
                            consecutive_decode_errs += 1;
                            if consecutive_decode_errs >= 30 {
                                if let Some(sb) = active_stream_buf.take() {
                                    sb.cancel();
                                }
                                sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
                            sh.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
                        let empty = sh.ring.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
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
                                AudioCmd::SetNormalize(_) => {}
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
                for &s in samples.iter().step_by(2) {
                    let f = s as f64;
                    sum_sq += f * f;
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
}
