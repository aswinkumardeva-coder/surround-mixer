//! Device output, test signals and multitrack file playback.
//! The cpal stream is !Send, so it lives on its own thread; the UI talks to the
//! audio callback through atomics and one command channel. The audio callback
//! never locks or allocates: tracks are preloaded and handed over as Arcs, and
//! removed tracks are kept alive on the main thread until the audio thread lets go.
//! Devices with 6+ channels get true 5.1. Stereo devices get binaural or ITU downmix monitoring.

mod decode;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SampleRate, SupportedStreamConfig};
use dsp::{downmix_stereo, pan_gains, Binaural, CHANNELS, LFE};
use serde::Serialize;
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const MAX_TRACKS: usize = 16;
const MON_BINAURAL: u32 = 0; // default for stereo devices
const MON_DOWNMIX: u32 = 1;
const MODE_OFF: u32 = 0;
const MODE_CHANNEL: u32 = 1;
const MODE_PAN: u32 = 2;
const TARGET_RATE: u32 = 48_000;
const LEVEL: f32 = 0.1; // test tones, about -20 dBFS
const MONITOR_GAIN: f32 = 2.0; // makes up for the downmix's headroom scaling
const MONITOR_LFE: f32 = 1.0; // LFE is normally dropped; monitor it so the test is audible
const DEFAULT_GAIN: f32 = 0.35; // about -9 dB

/// Decoded audio: interleaved stereo at the device sample rate.
struct Track {
    data: Vec<f32>,
}

enum Cmd {
    Add(usize, Arc<Track>),
    Remove(usize),
}

#[derive(Default)]
struct TrackCtl {
    gain_bits: AtomicU32,
    center_bits: AtomicU32,
    width_bits: AtomicU32,
    mute: AtomicU32,
    solo: AtomicU32,
}

#[derive(Default)]
struct Shared {
    mode: AtomicU32,
    channel: AtomicU32,
    azimuth_bits: AtomicU32,
    monitor: AtomicU32,
    playing: AtomicU32,
    seek: AtomicI64, // frame to jump to, or -1
    pos: AtomicU64,  // current frame, written by the audio thread
    len: AtomicU64,  // longest track, in frames
    ctl: [TrackCtl; MAX_TRACKS],
}

#[derive(Default)]
struct TrackBook {
    slots: [Option<Arc<Track>>; MAX_TRACKS],
    graveyard: Vec<Arc<Track>>, // removed tracks, freed here once the audio thread is done
}

#[derive(Serialize, Clone)]
pub struct DeviceInfo {
    pub name: String,
    pub max_channels: u16,
}

#[derive(Serialize, Clone)]
pub struct OutputInfo {
    pub device: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub stereo_monitor: bool,
}

#[derive(Serialize, Clone)]
pub struct TrackInfo {
    pub id: usize,
    pub name: String,
    pub duration: f64,
    pub source_rate: u32,
}

#[derive(Serialize, Clone)]
pub struct TrackStatus {
    pub position: f64,
    pub playing: bool,
}

pub struct Engine {
    shared: Arc<Shared>,
    stop_tx: mpsc::Sender<()>,
    cmd_tx: mpsc::Sender<Cmd>,
    book: Mutex<TrackBook>,
    thread: Option<JoinHandle<()>>,
    pub info: OutputInfo,
}

pub fn list_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else { return vec![] };
    devices
        .filter_map(|d| {
            let name = d.name().ok()?;
            let max_channels = d
                .supported_output_configs()
                .ok()?
                .map(|c| c.channels())
                .max()
                .unwrap_or(0);
            Some(DeviceInfo { name, max_channels })
        })
        .collect()
}

impl Engine {
    pub fn start(device_name: Option<String>) -> Result<Engine, String> {
        let shared = Arc::new(Shared { seek: AtomicI64::new(-1), ..Default::default() });
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<OutputInfo, String>>();
        let sh = shared.clone();

        let thread = thread::spawn(move || match open_stream(device_name, sh, cmd_rx) {
            Ok((stream, info)) => {
                let _ = ready_tx.send(Ok(info));
                let _ = stop_rx.recv(); // keep the stream alive until stop/drop
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        });

        let info = ready_rx.recv().map_err(|e| e.to_string())??;
        Ok(Engine {
            shared,
            stop_tx,
            cmd_tx,
            book: Mutex::new(TrackBook::default()),
            thread: Some(thread),
            info,
        })
    }

    // ----- test signals -----
    pub fn silence(&self) {
        self.shared.mode.store(MODE_OFF, Relaxed);
    }

    /// Tone on a single channel (SMPTE index 0..5). LFE gets 60 Hz, others 440 Hz.
    pub fn test_channel(&self, ch: u32) {
        self.shared.channel.store(ch.min(CHANNELS as u32 - 1), Relaxed);
        self.shared.mode.store(MODE_CHANNEL, Relaxed);
    }

    /// 440 Hz tone placed with the surround panner.
    pub fn pan_test(&self, azimuth_deg: f32) {
        self.shared.azimuth_bits.store(azimuth_deg.to_bits(), Relaxed);
        self.shared.mode.store(MODE_PAN, Relaxed);
    }

    /// true = headphone virtualizer, false = plain ITU downmix (stereo devices only).
    pub fn set_monitor(&self, binaural: bool) {
        self.shared
            .monitor
            .store(if binaural { MON_BINAURAL } else { MON_DOWNMIX }, Relaxed);
    }

    // ----- tracks -----
    fn update_len(&self, book: &TrackBook) {
        let max = book.slots.iter().flatten().map(|t| t.data.len() / 2).max().unwrap_or(0);
        self.shared.len.store(max as u64, Relaxed);
    }

    /// Decode, resample to the device rate and add as a new track.
    /// Slow for long files, so call it off the UI thread.
    pub fn add_track(&self, path: &str) -> Result<TrackInfo, String> {
        let (data, src_rate) = decode::decode_file(path)?;
        let data = decode::resample_stereo(data, src_rate, self.info.sample_rate);
        let frames = data.len() / 2;
        let track = Arc::new(Track { data });
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let mut book = self.book.lock().map_err(|e| e.to_string())?;
        book.graveyard.retain(|a| Arc::strong_count(a) > 1);
        let id = book
            .slots
            .iter()
            .position(|s| s.is_none())
            .ok_or_else(|| format!("At most {MAX_TRACKS} tracks are supported"))?;

        let c = &self.shared.ctl[id];
        c.gain_bits.store(DEFAULT_GAIN.to_bits(), Relaxed);
        c.center_bits.store(0.0f32.to_bits(), Relaxed);
        c.width_bits.store(30.0f32.to_bits(), Relaxed);
        c.mute.store(0, Relaxed);
        c.solo.store(0, Relaxed);

        book.slots[id] = Some(track.clone());
        self.update_len(&book);
        self.cmd_tx.send(Cmd::Add(id, track)).map_err(|e| e.to_string())?;
        Ok(TrackInfo {
            id,
            name,
            duration: frames as f64 / self.info.sample_rate as f64,
            source_rate: src_rate,
        })
    }

    pub fn remove_track(&self, id: usize) -> Result<(), String> {
        if id >= MAX_TRACKS {
            return Err("Invalid track".into());
        }
        let mut book = self.book.lock().map_err(|e| e.to_string())?;
        book.graveyard.retain(|a| Arc::strong_count(a) > 1);
        if let Some(t) = book.slots[id].take() {
            book.graveyard.push(t);
        }
        self.update_len(&book);
        self.cmd_tx.send(Cmd::Remove(id)).map_err(|e| e.to_string())
    }

    /// Per-track level (dB), stereo image centre and half-width (degrees), mute and solo.
    pub fn set_track(&self, id: usize, gain_db: f32, center_deg: f32, width_deg: f32, mute: bool, solo: bool) {
        if let Some(c) = self.shared.ctl.get(id) {
            c.gain_bits.store(10f32.powf(gain_db / 20.0).to_bits(), Relaxed);
            c.center_bits.store(center_deg.to_bits(), Relaxed);
            c.width_bits.store(width_deg.to_bits(), Relaxed);
            c.mute.store(mute as u32, Relaxed);
            c.solo.store(solo as u32, Relaxed);
        }
    }

    // ----- transport (shared by all tracks) -----
    pub fn play(&self) {
        let len = self.shared.len.load(Relaxed);
        if len > 0 && self.shared.pos.load(Relaxed) >= len {
            self.shared.seek.store(0, Relaxed); // restart after the end
        }
        self.shared.playing.store(1, Relaxed);
    }

    pub fn pause(&self) {
        self.shared.playing.store(0, Relaxed);
    }

    pub fn seek(&self, seconds: f64) {
        let len = self.shared.len.load(Relaxed) as i64;
        let frame = (seconds.max(0.0) * self.info.sample_rate as f64) as i64;
        self.shared.seek.store(frame.min(len), Relaxed);
    }

    pub fn status(&self) -> TrackStatus {
        TrackStatus {
            position: self.shared.pos.load(Relaxed) as f64 / self.info.sample_rate as f64,
            playing: self.shared.playing.load(Relaxed) != 0,
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Audio-thread state for one track slot.
struct Slot {
    track: Option<Arc<Track>>,
    init: bool,
    sg: f32,                 // smoothed gain (handles mute/solo without clicks)
    sml: [f32; CHANNELS],    // smoothed pan gains for the track's left channel
    smr: [f32; CHANNELS],    // smoothed pan gains for the track's right channel
}

impl Slot {
    fn empty() -> Self {
        Slot { track: None, init: false, sg: 0.0, sml: [0.0; CHANNELS], smr: [0.0; CHANNELS] }
    }
}

fn open_stream(
    device_name: Option<String>,
    shared: Arc<Shared>,
    cmd_rx: mpsc::Receiver<Cmd>,
) -> Result<(cpal::Stream, OutputInfo), String> {
    let host = cpal::default_host();
    let device = match &device_name {
        Some(n) => host
            .output_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().map(|x| &x == n).unwrap_or(false))
            .ok_or_else(|| format!("Device not found: {n}"))?,
        None => host.default_output_device().ok_or("No default output device")?,
    };
    let name = device.name().unwrap_or_default();

    let configs: Vec<_> = device.supported_output_configs().map_err(|e| e.to_string())?.collect();
    let max_ch = configs.iter().map(|c| c.channels()).max().unwrap_or(0);

    // Prefer real 5.1 (6+ channels); otherwise fall back to stereo monitoring.
    let pick = |min_ch: u16, exact: bool| -> Option<SupportedStreamConfig> {
        let mut best = None;
        for c in &configs {
            let ch_ok = if exact { c.channels() == min_ch } else { c.channels() >= min_ch };
            if ch_ok && c.sample_format() == SampleFormat::F32 {
                let rate = TARGET_RATE.clamp(c.min_sample_rate().0, c.max_sample_rate().0);
                if best.is_none() || rate == TARGET_RATE {
                    best = Some(c.clone().with_sample_rate(SampleRate(rate)));
                }
            }
        }
        best
    };
    let (config, stereo_monitor) = match pick(CHANNELS as u16, false) {
        Some(c) => (c, false),
        None => match pick(2, true) {
            Some(c) => (c, true),
            None => {
                return Err(format!(
                    "{name} has {max_ch} channel(s) and no 32-bit float format. Pick another device."
                ))
            }
        },
    };

    let channels = config.channels() as usize;
    let sr = config.sample_rate().0 as f32;
    let info = OutputInfo {
        device: name,
        channels: channels as u16,
        sample_rate: sr as u32,
        stereo_monitor,
    };

    // Audio-thread state
    let mut phase = 0.0f32;
    let mut smooth = [0.0f32; CHANNELS]; // test-tone gain smoothing, avoids clicks
    let mut bin = Binaural::new(sr);
    let mut slots: [Slot; MAX_TRACKS] = std::array::from_fn(|_| Slot::empty());
    let mut pos: usize = 0;
    let mut pg = 0.0f32; // play/pause fade

    let stream = device
        .build_output_stream(
            &config.config(),
            move |data: &mut [f32], _| {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        Cmd::Add(i, t) => slots[i] = Slot { track: Some(t), ..Slot::empty() },
                        Cmd::Remove(i) => slots[i] = Slot::empty(),
                    }
                }
                let n = shared.len.load(Relaxed) as usize;
                let sk = shared.seek.swap(-1, Relaxed);
                if sk >= 0 {
                    pos = sk as usize;
                }
                pos = pos.min(n);
                let playing = shared.playing.load(Relaxed) != 0;
                let pg_target = if playing { 1.0 } else { 0.0 };

                let mode = shared.mode.load(Relaxed);
                let ch = shared.channel.load(Relaxed) as usize;
                let az = f32::from_bits(shared.azimuth_bits.load(Relaxed));
                let mon = shared.monitor.load(Relaxed);

                // Per-block track targets (mute/solo resolved here)
                let any_solo = shared.ctl.iter().any(|c| c.solo.load(Relaxed) != 0);
                let mut tg = [0.0f32; MAX_TRACKS];
                let mut tl = [[0.0f32; CHANNELS]; MAX_TRACKS];
                let mut tr = [[0.0f32; CHANNELS]; MAX_TRACKS];
                for (i, s) in slots.iter_mut().enumerate() {
                    if s.track.is_none() {
                        continue;
                    }
                    let c = &shared.ctl[i];
                    let audible = c.mute.load(Relaxed) == 0 && (!any_solo || c.solo.load(Relaxed) != 0);
                    tg[i] = if audible { f32::from_bits(c.gain_bits.load(Relaxed)) } else { 0.0 };
                    let center = f32::from_bits(c.center_bits.load(Relaxed));
                    let width = f32::from_bits(c.width_bits.load(Relaxed));
                    tl[i] = pan_gains(center - width); // the track's left channel
                    tr[i] = pan_gains(center + width); // the track's right channel
                    if !s.init {
                        s.sml = tl[i];
                        s.smr = tr[i];
                        s.sg = tg[i];
                        s.init = true;
                    }
                }

                let mut target = [0.0f32; CHANNELS];
                match mode {
                    MODE_CHANNEL => target[ch.min(CHANNELS - 1)] = 1.0,
                    MODE_PAN => target = pan_gains(az),
                    _ => {}
                }
                let freq = if mode == MODE_CHANNEL && ch == LFE { 60.0 } else { 440.0 };
                let step = freq / sr;

                for frame in data.chunks_mut(channels) {
                    let s = (phase * TAU).sin() * LEVEL;
                    phase += step;
                    if phase >= 1.0 {
                        phase -= 1.0;
                    }
                    let mut f = [0.0f32; CHANNELS];
                    for i in 0..CHANNELS {
                        smooth[i] += (target[i] - smooth[i]) * 0.002;
                        f[i] = s * smooth[i];
                    }

                    pg += (pg_target - pg) * 0.005;
                    if playing || pg > 0.0005 {
                        for (i, sl) in slots.iter_mut().enumerate() {
                            let Some(t) = &sl.track else { continue };
                            if pos >= t.data.len() / 2 {
                                continue; // this track has ended
                            }
                            let xl = t.data[2 * pos];
                            let xr = t.data[2 * pos + 1];
                            sl.sg += (tg[i] - sl.sg) * 0.005;
                            let g = sl.sg * pg;
                            for k in 0..CHANNELS {
                                sl.sml[k] += (tl[i][k] - sl.sml[k]) * 0.002;
                                sl.smr[k] += (tr[i][k] - sl.smr[k]) * 0.002;
                                f[k] += (xl * sl.sml[k] + xr * sl.smr[k]) * g;
                            }
                        }
                        if pos < n {
                            pos += 1;
                        }
                    }

                    if stereo_monitor {
                        let (l, r) = if mon == MON_DOWNMIX {
                            let (l, r) = downmix_stereo(&f);
                            (l * MONITOR_GAIN, r * MONITOR_GAIN)
                        } else {
                            bin.process(&f)
                        };
                        let lfe = f[LFE] * MONITOR_LFE;
                        frame[0] = (l + lfe).clamp(-1.0, 1.0);
                        frame[1] = (r + lfe).clamp(-1.0, 1.0);
                        for o in frame.iter_mut().skip(2) {
                            *o = 0.0;
                        }
                    } else {
                        for (i, o) in frame.iter_mut().enumerate() {
                            *o = if i < CHANNELS { f[i].clamp(-1.0, 1.0) } else { 0.0 };
                        }
                    }
                }

                if n > 0 && pos >= n && playing {
                    shared.playing.store(0, Relaxed); // reached the end
                }
                shared.pos.store(pos as u64, Relaxed);
            },
            |err| eprintln!("audio stream error: {err}"),
            None,
        )
        .map_err(|e| e.to_string())?;

    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, info))
}
