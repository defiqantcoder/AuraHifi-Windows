//! Direct hardware exclusive real-time output engine.
//!
//! - On **Windows**: Native WASAPI Exclusive (`AUDCLNT_SHAREMODE_EXCLUSIVE`) & Shared
//!   (`AUDCLNT_SHAREMODE_SHARED`) event-driven output via Windows Core Audio (`IAudioClient` /
//!   `IAudioRenderClient`), with MMCSS `Pro Audio` thread promotion (`audio_thread_priority`).
//! - On **Linux**: Direct ALSA hardware exclusive (`hw:CARD=<ID>,DEV=0`) with RTKit promotion.
//!
//! Real-time invariants:
//! - Zero heap allocations, zero blocking I/O, and zero `Mutex::lock()` calls on the
//!   dedicated audio write thread.
//! - Communicates exclusively via lock-free `rtrb` SPSC ring buffer and atomics.
//! - Enforces strict `0.0 dB` volume lock in Bit-Perfect and DSD/DoP modes.
//! - Immediately pauses and zeroes the output buffer on USB DAC disconnect
//!   (`AUDCLNT_E_DEVICE_INVALIDATED` on Windows / `-ENODEV` on Linux) with zero fallback
//!   to internal laptop speakers.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(target_os = "linux")]
use alsa::pcm::{Access, Format, HwParams, PCM};
#[cfg(target_os = "linux")]
use alsa::{Direction, ValueOr};
use audio_thread_priority::promote_current_thread_to_real_time;
use rtrb::{Consumer, Producer, RingBuffer};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::models::{AudioMode, DsdCapability, SpatialConfig, TelemetryFrame};
use crate::spatial::SpatialDspPipeline;

/// Transport format negotiated for a hardware audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFormat {
    Pcm {
        sample_rate_hz: u32,
        bit_depth: u16,
        channels: u16,
    },
    NativeDsdU32Be {
        dsd_multiplier: u16,
        channels: u16,
    },
    DsdOverPcm {
        pcm_container_rate_hz: u32,
        dsd_multiplier: u16,
        channels: u16,
    },
}

impl StreamFormat {
    pub fn sample_rate_hz(&self) -> u32 {
        match *self {
            StreamFormat::Pcm { sample_rate_hz, .. } => sample_rate_hz,
            StreamFormat::NativeDsdU32Be { dsd_multiplier, .. } => {
                // DSD_U32_BE packs 32 1-bit DSD samples per 32-bit word:
                // DSD64 = 2,822,400 / 32 = 88,200 Hz word rate.
                (44_100 * dsd_multiplier as u32) / 32
            }
            StreamFormat::DsdOverPcm {
                pcm_container_rate_hz,
                ..
            } => pcm_container_rate_hz,
        }
    }

    pub fn channels(&self) -> u16 {
        match *self {
            StreamFormat::Pcm { channels, .. }
            | StreamFormat::NativeDsdU32Be { channels, .. }
            | StreamFormat::DsdOverPcm { channels, .. } => channels,
        }
    }

    pub fn bit_depth(&self) -> u16 {
        match *self {
            StreamFormat::Pcm { bit_depth, .. } => bit_depth,
            StreamFormat::NativeDsdU32Be { .. } => 32,
            StreamFormat::DsdOverPcm { .. } => 24,
        }
    }

    #[cfg(target_os = "linux")]
    pub fn alsa_format(&self) -> Format {
        match *self {
            StreamFormat::Pcm { bit_depth: 16, .. } => Format::s16(),
            StreamFormat::Pcm { .. } => Format::s32(),
            StreamFormat::NativeDsdU32Be { .. } => Format::DSDU32BE,
            StreamFormat::DsdOverPcm { .. } => Format::s32(),
        }
    }
}

/// Extracts the raw Windows MMDevice endpoint GUID from a prefixed `wasapi:` identifier.
pub fn strip_wasapi_prefix(device_id: &str) -> &str {
    let trimmed = device_id.trim();
    if let Some(rest) = trimmed.strip_prefix("wasapi:HDMI:") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("wasapi:USB:") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("wasapi:") {
        rest
    } else {
        trimmed
    }
}

/// Validates that a hardware device identifier obeys Bit-Perfect hardware discipline.
/// Rejects `default`, `wasapi:default`, `plughw:`, and unstable numeric indices in Bit-Perfect mode.
pub fn validate_exclusive_alsa_id(
    alsa_id: &str,
    bit_perfect_exclusive: bool,
) -> Result<(), String> {
    if !bit_perfect_exclusive {
        return Ok(());
    }
    let trimmed = alsa_id.trim();
    if trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("wasapi:default")
        || trimmed.starts_with("plughw:")
    {
        return Err(format!(
            "Rejected non-exclusive audio device '{trimmed}' in Bit-Perfect Mode; select a dedicated WASAPI endpoint or hardware DAC ID."
        ));
    }
    let valid_linux_id = trimmed.starts_with("hw:CARD=") || trimmed.starts_with("hdmi:CARD=");
    let valid_windows_id = trimmed.starts_with("wasapi:") || trimmed.starts_with("{0.0.0.");
    if !valid_linux_id && !valid_windows_id {
        return Err(format!(
            "Audio device '{trimmed}' must use a stable hardware endpoint ID (wasapi:<GUID> or hw:CARD=<ID>,DEV=0), never a numeric card index."
        ));
    }
    Ok(())
}

/// Negotiates the highest-integrity transport format for a track on the target DAC.
/// Returns `(negotiated_format, fell_back_to_pcm)`.
pub fn negotiate_dsd_transport(
    dsd_multiplier: u16,
    channels: u16,
    dac_dsd: DsdCapability,
    supported_rates: &[u32],
) -> (StreamFormat, bool) {
    match dac_dsd {
        DsdCapability::Native => (
            StreamFormat::NativeDsdU32Be {
                dsd_multiplier,
                channels,
            },
            false,
        ),
        DsdCapability::Dop => {
            // DoP packs 16 DSD bits per 24-bit PCM sample -> container rate = (44100 * mult) / 16
            let dop_rate = (44_100 * dsd_multiplier as u32) / 16;
            if supported_rates.contains(&dop_rate) {
                (
                    StreamFormat::DsdOverPcm {
                        pcm_container_rate_hz: dop_rate,
                        dsd_multiplier,
                        channels,
                    },
                    false,
                )
            } else {
                let fallback_rate = supported_rates
                    .iter()
                    .copied()
                    .filter(|&r| r <= 176_400)
                    .max()
                    .unwrap_or(48_000);
                (
                    StreamFormat::Pcm {
                        sample_rate_hz: fallback_rate,
                        bit_depth: 24,
                        channels,
                    },
                    true,
                )
            }
        }
        DsdCapability::PcmFallback | DsdCapability::None => {
            let fallback_rate = supported_rates
                .iter()
                .copied()
                .filter(|&r| r <= 176_400)
                .max()
                .unwrap_or(48_000);
            (
                StreamFormat::Pcm {
                    sample_rate_hz: fallback_rate,
                    bit_depth: 24,
                    channels,
                },
                true,
            )
        }
    }
}

/// Packs 16-bit DSD chunks into 32-bit MSB-aligned DoP samples with alternating `0x05` / `0xFA` markers.
pub fn pack_dop_sample(dsd_hi: u8, dsd_lo: u8, marker_toggle: bool) -> i32 {
    let marker: u32 = if marker_toggle { 0xFA } else { 0x05 };
    let word24: u32 = (marker << 16) | ((dsd_hi as u32) << 8) | (dsd_lo as u32);
    // Align 24-bit DoP frame into S32_LE MSB position (zero-padded LSB)
    (word24 << 8) as i32
}

/// Returns `true` when two consecutive tracks can transition gaplessly without reopening the hardware stream.
pub fn can_transition_gapless(current: StreamFormat, next: StreamFormat) -> bool {
    current == next
}

/// Lock-free atomic control block shared between UI/decoder threads and the real-time audio thread.
pub struct RtAudioControl {
    pub playing: AtomicBool,
    pub stop_requested: AtomicBool,
    pub unplug_halted: AtomicBool,
    pub volume_locked_zero_db: AtomicBool,
    pub volume_normalized_bits: AtomicU32,
    pub is_muted: AtomicBool,
    pub active_sample_rate: AtomicU32,
    pub frames_written: AtomicU64,
    pub xrun_count: AtomicU32,
    pub seek_requested: AtomicBool,
    pub seek_target_ms: AtomicU64,
    pub cue_start_ms: AtomicU64,
    pub cue_end_ms: AtomicU64,
    pub stream_eof: AtomicBool,
    pub rms_l_bits: AtomicU32,
    pub rms_r_bits: AtomicU32,
    pub peak_l_bits: AtomicU32,
    pub peak_r_bits: AtomicU32,
    pub fft_bands_bits: [AtomicU32; 48],
}

impl RtAudioControl {
    pub fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            unplug_halted: AtomicBool::new(false),
            volume_locked_zero_db: AtomicBool::new(true),
            volume_normalized_bits: AtomicU32::new(1.0_f32.to_bits()),
            is_muted: AtomicBool::new(false),
            active_sample_rate: AtomicU32::new(48_000),
            frames_written: AtomicU64::new(0),
            xrun_count: AtomicU32::new(0),
            seek_requested: AtomicBool::new(false),
            seek_target_ms: AtomicU64::new(0),
            cue_start_ms: AtomicU64::new(0),
            cue_end_ms: AtomicU64::new(0),
            stream_eof: AtomicBool::new(false),
            rms_l_bits: AtomicU32::new((-60.0_f32).to_bits()),
            rms_r_bits: AtomicU32::new((-60.0_f32).to_bits()),
            peak_l_bits: AtomicU32::new((-60.0_f32).to_bits()),
            peak_r_bits: AtomicU32::new((-60.0_f32).to_bits()),
            fft_bands_bits: std::array::from_fn(|_| AtomicU32::new(0.02_f32.to_bits())),
        }
    }
}

impl Default for RtAudioControl {
    fn default() -> Self {
        Self::new()
    }
}

struct ActiveStream {
    alsa_id: String,
    format: StreamFormat,
    active_track_path: Option<String>,
    cue_start_ms: Option<u64>,
    cue_end_ms: Option<u64>,
    rt_worker: JoinHandle<()>,
    feeder_worker: JoinHandle<()>,
}

/// Real-time hardware exclusive output handle managed by `AppState`
/// (WASAPI Exclusive/Shared on Windows, ALSA Exclusive on Linux).
pub struct AlsaOutputEngine {
    pub control: Arc<RtAudioControl>,
    pub dsp_pipeline: Arc<Mutex<SpatialDspPipeline>>,
    active_stream: Mutex<Option<ActiveStream>>,
}

impl AlsaOutputEngine {
    pub fn new() -> Self {
        Self {
            control: Arc::new(RtAudioControl::new()),
            dsp_pipeline: Arc::new(Mutex::new(SpatialDspPipeline::new(48_000))),
            active_stream: Mutex::new(None),
        }
    }

    pub fn set_software_volume(&self, volume_normalized: f32, is_muted: bool) {
        self.control.volume_normalized_bits.store(
            volume_normalized.clamp(0.0, 1.0).to_bits(),
            Ordering::Release,
        );
        self.control.is_muted.store(is_muted, Ordering::Release);
    }

    pub fn sync_dsp_mode(&self, mode: AudioMode, sample_rate_hz: u32) {
        if let Ok(mut dsp) = self.dsp_pipeline.lock() {
            dsp.set_sample_rate(sample_rate_hz);
            let _ = dsp.switcher.request_mode_switch(mode, sample_rate_hz);
        }
    }

    pub fn sync_dsp_config(
        &self,
        cfg: &SpatialConfig,
        sample_rate_hz: u32,
        replay_gain_db: f64,
        true_peak_dbtp: f64,
    ) {
        if let Ok(mut dsp) = self.dsp_pipeline.lock() {
            dsp.set_sample_rate(sample_rate_hz);
            let _ = dsp.apply_config(cfg, replay_gain_db, true_peak_dbtp);
        }
    }

    pub fn clear_dsp_on_seek(&self) {
        if let Ok(mut dsp) = self.dsp_pipeline.lock() {
            dsp.clear_on_seek();
        }
    }

    /// Immediately signals the real-time audio thread to pause and zero output buffers
    /// when a USB DAC is disconnected. Never falls back to internal laptop speakers.
    pub fn signal_unplug_halt(&self) {
        self.control.unplug_halted.store(true, Ordering::Release);
        self.control.playing.store(false, Ordering::Release);
        self.stop_stream();
    }

    pub fn clear_unplug_halt(&self) {
        self.control.unplug_halted.store(false, Ordering::Release);
        self.control.stop_requested.store(false, Ordering::Release);
    }

    pub fn set_playing(&self, playing: bool) {
        if self.control.unplug_halted.load(Ordering::Acquire) {
            self.control.playing.store(false, Ordering::Release);
            return;
        }
        self.control.playing.store(playing, Ordering::Release);
    }

    pub fn set_volume_locked(&self, locked: bool) {
        self.control
            .volume_locked_zero_db
            .store(locked, Ordering::Release);
    }

    /// Checks if a stream is already active for the specified device, format, and track.
    pub fn is_stream_open_for(
        &self,
        alsa_id: &str,
        format: StreamFormat,
        track_path: Option<&str>,
        cue_start_ms: Option<u64>,
        cue_end_ms: Option<u64>,
    ) -> bool {
        if let Ok(guard) = self.active_stream.lock() {
            if let Some(ref s) = *guard {
                return s.alsa_id == alsa_id
                    && s.format == format
                    && s.active_track_path.as_deref() == track_path
                    && s.cue_start_ms == cue_start_ms
                    && s.cue_end_ms == cue_end_ms
                    && !self.control.stop_requested.load(Ordering::Acquire)
                    && !self.control.unplug_halted.load(Ordering::Acquire)
                    && !self.control.stream_eof.load(Ordering::Acquire);
            }
        }
        false
    }

    /// Requests a non-blocking seek to `absolute_ms` in the active audio feeder.
    pub fn seek(&self, absolute_ms: u64) {
        self.control
            .seek_target_ms
            .store(absolute_ms, Ordering::Release);
        self.control.seek_requested.store(true, Ordering::Release);
        self.control.stream_eof.store(false, Ordering::Release);
    }

    /// Reads the latest lock-free telemetry snapshot from `RtAudioControl`.
    pub fn read_live_telemetry(
        &self,
        sample_rate_hz: u32,
        bit_depth: u16,
        fallback_pos_ms: u64,
        playing: bool,
    ) -> TelemetryFrame {
        let active_sr = self.control.active_sample_rate.load(Ordering::Acquire);
        let frames = self.control.frames_written.load(Ordering::Acquire);
        let pos_ms = if frames > 0 && active_sr > 0 {
            (frames.saturating_mul(1000)) / (active_sr as u64)
        } else {
            fallback_pos_ms
        };

        let fft_bands: Vec<f32> = if playing {
            self.control
                .fft_bands_bits
                .iter()
                .map(|b| f32::from_bits(b.load(Ordering::Relaxed)).clamp(0.02, 1.0))
                .collect()
        } else {
            vec![0.02; 48]
        };

        let rms_l_db = if playing {
            f32::from_bits(self.control.rms_l_bits.load(Ordering::Relaxed))
        } else {
            -60.0
        };
        let rms_r_db = if playing {
            f32::from_bits(self.control.rms_r_bits.load(Ordering::Relaxed))
        } else {
            -60.0
        };
        let peak_l_db = if playing {
            f32::from_bits(self.control.peak_l_bits.load(Ordering::Relaxed))
        } else {
            -60.0
        };
        let peak_r_db = if playing {
            f32::from_bits(self.control.peak_r_bits.load(Ordering::Relaxed))
        } else {
            -60.0
        };

        let true_peak_dbtp = peak_l_db.max(peak_r_db);
        let momentary_lufs = if playing {
            ((rms_l_db + rms_r_db) * 0.5).clamp(-60.0, 0.0)
        } else {
            -60.0
        };

        TelemetryFrame {
            timestamp_ms: crate::state::now_ms(),
            fft_bands,
            left_rms_db: rms_l_db,
            right_rms_db: rms_r_db,
            left_peak_db: peak_l_db,
            right_peak_db: peak_r_db,
            true_peak_dbtp,
            integrated_lufs: momentary_lufs,
            momentary_lufs,
            position_ms: pos_ms,
            sample_rate_hz: if active_sr > 0 && playing {
                active_sr
            } else {
                sample_rate_hz
            },
            bit_depth,
            buffer_fill_pct: if playing { 96.0 } else { 0.0 },
            xruns: self.control.xrun_count.load(Ordering::Relaxed),
        }
    }

    /// Opens an exclusive/shared hardware device and starts the zero-allocation RT write thread
    /// along with the audio feeder.
    pub fn open_stream(
        &self,
        alsa_id: &str,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
        ring_capacity_samples: usize,
        track_path: Option<String>,
    ) -> Result<(), String> {
        self.open_stream_with_segment(
            alsa_id,
            format,
            bit_perfect_exclusive,
            ring_capacity_samples,
            track_path,
            None,
            None,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_stream_with_segment(
        &self,
        alsa_id: &str,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
        ring_capacity_samples: usize,
        track_path: Option<String>,
        cue_start_ms: Option<u64>,
        cue_end_ms: Option<u64>,
        start_position_ms: u64,
    ) -> Result<(), String> {
        validate_exclusive_alsa_id(alsa_id, bit_perfect_exclusive)?;

        if self.is_stream_open_for(
            alsa_id,
            format,
            track_path.as_deref(),
            cue_start_ms,
            cue_end_ms,
        ) {
            return Ok(());
        }

        // Validate that the audio file exists and can be decoded before opening hardware
        if let Some(ref path_str) = track_path {
            let p = Path::new(path_str);
            if !p.exists() {
                return Err(format!("Audio file not found: '{path_str}'"));
            }
            let file = std::fs::File::open(p)
                .map_err(|e| format!("Failed to open audio file '{path_str}': {e}"))?;
            let mss = MediaSourceStream::new(Box::new(file), Default::default());
            let mut hint = Hint::new();
            if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                hint.with_extension(ext);
            }
            let probe = symphonia::default::get_probe()
                .probe(
                    &hint,
                    mss,
                    FormatOptions::default(),
                    MetadataOptions::default(),
                )
                .map_err(|e| format!("Unsupported or corrupt audio container '{path_str}': {e}"))?;
            let track = probe
                .default_track(TrackType::Audio)
                .ok_or_else(|| format!("No audio stream found in '{path_str}'"))?;
            let codec_params = track
                .codec_params
                .as_ref()
                .and_then(|cp| cp.audio())
                .ok_or_else(|| format!("Missing audio codec parameters in '{path_str}'"))?;
            symphonia::default::get_codecs()
                .make_audio_decoder(codec_params, &AudioDecoderOptions::default())
                .map_err(|e| format!("Unsupported audio codec in '{path_str}': {e}"))?;
        }

        self.stop_stream();

        let rate = format.sample_rate_hz();
        let channels = format.channels();

        let (producer, consumer) = RingBuffer::<i32>::new(ring_capacity_samples.max(4096));
        let cue_start = cue_start_ms.unwrap_or(0);
        let cue_end = cue_end_ms.unwrap_or(0);
        let initial_abs_ms = cue_start.saturating_add(start_position_ms);

        self.control.stop_requested.store(false, Ordering::Release);
        self.control.unplug_halted.store(false, Ordering::Release);
        self.control.stream_eof.store(false, Ordering::Release);
        self.control
            .cue_start_ms
            .store(cue_start, Ordering::Release);
        self.control.cue_end_ms.store(cue_end, Ordering::Release);
        self.control
            .seek_target_ms
            .store(initial_abs_ms, Ordering::Release);
        self.control
            .seek_requested
            .store(initial_abs_ms > 0, Ordering::Release);
        self.control.frames_written.store(
            (start_position_ms.saturating_mul(rate as u64)) / 1000,
            Ordering::Release,
        );
        self.control
            .active_sample_rate
            .store(rate, Ordering::Release);

        let rt_handle =
            self.spawn_rt_output_thread(alsa_id, format, bit_perfect_exclusive, consumer)?;

        let control_feeder = self.control.clone();
        let dsp_feeder = self.dsp_pipeline.clone();
        let track_path_for_stream = track_path.clone();
        let feeder_handle = thread::Builder::new()
            .name("aurahifi-feeder".into())
            .spawn(move || {
                run_feeder_loop(
                    producer,
                    control_feeder,
                    dsp_feeder,
                    rate,
                    channels as usize,
                    track_path,
                );
            })
            .map_err(|e| format!("Failed to spawn audio feeder thread: {e}"))?;

        if let Ok(mut guard) = self.active_stream.lock() {
            *guard = Some(ActiveStream {
                alsa_id: alsa_id.to_string(),
                format,
                active_track_path: track_path_for_stream,
                cue_start_ms,
                cue_end_ms,
                rt_worker: rt_handle,
                feeder_worker: feeder_handle,
            });
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn spawn_rt_output_thread(
        &self,
        alsa_id: &str,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
        consumer: Consumer<i32>,
    ) -> Result<JoinHandle<()>, String> {
        let rate = format.sample_rate_hz();
        let channels = format.channels();
        let alsa_fmt = format.alsa_format();
        let pcm = PCM::new(alsa_id, Direction::Playback, false)
            .map_err(|e| format!("Failed to open ALSA device '{alsa_id}': {e}"))?;

        {
            let hwp = HwParams::any(&pcm)
                .map_err(|e| format!("ALSA HwParams::any failed on '{alsa_id}': {e}"))?;
            hwp.set_access(Access::RWInterleaved)
                .map_err(|e| format!("ALSA set_access failed: {e}"))?;
            hwp.set_format(alsa_fmt)
                .map_err(|e| format!("ALSA format {alsa_fmt:?} unsupported on '{alsa_id}': {e}"))?;
            hwp.set_channels(channels as u32)
                .map_err(|e| format!("ALSA channels={channels} unsupported: {e}"))?;
            hwp.set_rate(rate, ValueOr::Nearest)
                .map_err(|e| format!("ALSA rate={rate} Hz unsupported on '{alsa_id}': {e}"))?;
            let actual_rate = hwp
                .get_rate()
                .map_err(|e| format!("ALSA get_rate failed: {e}"))?;
            if bit_perfect_exclusive && actual_rate != rate {
                return Err(format!(
                    "Bit-Perfect rate mismatch on '{alsa_id}': requested {rate} Hz, hardware returned {actual_rate} Hz."
                ));
            }
            pcm.hw_params(&hwp)
                .map_err(|e| format!("ALSA hw_params commit failed: {e}"))?;
        }

        pcm.prepare()
            .map_err(|e| format!("ALSA pcm.prepare() failed: {e}"))?;

        let control_rt = self.control.clone();
        thread::Builder::new()
            .name("aurahifi-alsa-rt".into())
            .spawn(move || {
                run_rt_alsa_loop(pcm, consumer, control_rt, rate, channels as usize, alsa_fmt);
            })
            .map_err(|e| format!("Failed to spawn RT ALSA thread: {e}"))
    }

    #[cfg(target_os = "windows")]
    fn spawn_rt_output_thread(
        &self,
        device_id: &str,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
        consumer: Consumer<i32>,
    ) -> Result<JoinHandle<()>, String> {
        let control_rt = self.control.clone();
        let dev_id = device_id.to_string();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("aurahifi-wasapi-rt".into())
            .spawn(move || {
                wasapi_backend::run_rt_wasapi_loop(
                    &dev_id,
                    format,
                    bit_perfect_exclusive,
                    consumer,
                    control_rt,
                    tx,
                );
            })
            .map_err(|e| format!("Failed to spawn RT WASAPI thread: {e}"))?;

        match rx.recv() {
            Ok(Ok(())) => Ok(handle),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("WASAPI real-time audio thread terminated during initialization.".into())
            }
        }
    }

    pub fn stop_stream(&self) {
        self.control.stop_requested.store(true, Ordering::Release);
        self.control.playing.store(false, Ordering::Release);
        let maybe_stream = if let Ok(mut guard) = self.active_stream.lock() {
            guard.take()
        } else {
            None
        };
        if let Some(stream) = maybe_stream {
            let _ = stream.rt_worker.join();
            let _ = stream.feeder_worker.join();
        }
    }
}

impl Drop for AlsaOutputEngine {
    fn drop(&mut self) {
        self.stop_stream();
    }
}

/// Computes RMS/Peak dBFS and 48-band energy spectrum from interleaved i32 PCM samples
/// and updates `RtAudioControl` atomically with zero heap allocations.
fn update_live_telemetry_from_i32(
    control: &RtAudioControl,
    samples: &[i32],
    channels: usize,
    sample_rate_hz: u32,
) {
    if samples.is_empty() || channels == 0 {
        return;
    }

    let scale = 1.0_f32 / 2_147_483_648.0_f32;
    let frames = samples.len() / channels;
    if frames == 0 {
        return;
    }

    let mut sum_sq_l = 0.0_f64;
    let mut sum_sq_r = 0.0_f64;
    let mut peak_l = 0.0_f32;
    let mut peak_r = 0.0_f32;

    for f in 0..frames {
        let l = (samples[f * channels] as f32) * scale;
        let r = if channels >= 2 {
            (samples[f * channels + 1] as f32) * scale
        } else {
            l
        };
        sum_sq_l += (l as f64) * (l as f64);
        sum_sq_r += (r as f64) * (r as f64);
        peak_l = peak_l.max(l.abs());
        peak_r = peak_r.max(r.abs());
    }

    let rms_l = ((sum_sq_l / frames as f64).sqrt() as f32).max(1e-6);
    let rms_r = ((sum_sq_r / frames as f64).sqrt() as f32).max(1e-6);
    let rms_l_db = (20.0 * rms_l.log10()).clamp(-60.0, 0.0);
    let rms_r_db = (20.0 * rms_r.log10()).clamp(-60.0, 0.0);
    let peak_l_db = (20.0 * peak_l.max(1e-6).log10()).clamp(-60.0, 0.0);
    let peak_r_db = (20.0 * peak_r.max(1e-6).log10()).clamp(-60.0, 0.0);

    control
        .rms_l_bits
        .store(rms_l_db.to_bits(), Ordering::Relaxed);
    control
        .rms_r_bits
        .store(rms_r_db.to_bits(), Ordering::Relaxed);
    control
        .peak_l_bits
        .store(peak_l_db.to_bits(), Ordering::Relaxed);
    control
        .peak_r_bits
        .store(peak_r_db.to_bits(), Ordering::Relaxed);

    // Lightweight 48-band log-spaced Goertzel spectrum over up to 128 frames
    let n = frames.min(128);
    let sr = sample_rate_hz.max(8_000) as f32;
    for (band_idx, slot) in control.fft_bands_bits.iter().enumerate() {
        let t = band_idx as f32 / 47.0;
        let freq = 30.0 * (20_000.0_f32 / 30.0).powf(t);
        let omega = 2.0 * std::f32::consts::PI * (freq / sr).min(0.49);
        let coeff = 2.0 * omega.cos();
        let mut s_prev = 0.0_f32;
        let mut s_prev2 = 0.0_f32;
        for f in 0..n {
            let x = (samples[f * channels] as f32) * scale;
            let s = x + coeff * s_prev - s_prev2;
            s_prev2 = s_prev;
            s_prev = s;
        }
        let power = (s_prev * s_prev + s_prev2 * s_prev2 - coeff * s_prev * s_prev2).max(0.0);
        let mag = (power.sqrt() / (n as f32 * 0.5)).clamp(0.02, 0.98);
        slot.store(mag.to_bits(), Ordering::Relaxed);
    }
}

/// Dedicated audio feeder thread that decodes audio files via Symphonia,
/// optionally runs `SpatialDspPipeline` + software volume when not Bit-Perfect,
/// and pushes interleaved `i32` samples into the lock-free ring buffer.
fn run_feeder_loop(
    mut producer: Producer<i32>,
    control: Arc<RtAudioControl>,
    dsp_pipeline: Arc<Mutex<SpatialDspPipeline>>,
    sample_rate_hz: u32,
    channels: usize,
    track_path: Option<String>,
) {
    let mut file_decoded = false;
    let cue_start_ms = control.cue_start_ms.load(Ordering::Acquire);
    let cue_end_ms = control.cue_end_ms.load(Ordering::Acquire);
    let mut f32_scratch: Vec<f32> = Vec::new();

    if let Some(ref path_str) = track_path {
        let path = Path::new(path_str);
        if path.exists() {
            if let Ok(file) = std::fs::File::open(path) {
                let mss = MediaSourceStream::new(Box::new(file), Default::default());
                let mut hint = Hint::new();
                if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                    hint.with_extension(ext);
                }
                if let Ok(mut format) = symphonia::default::get_probe().probe(
                    &hint,
                    mss,
                    FormatOptions::default(),
                    MetadataOptions::default(),
                ) {
                    if let Some(track) = format.default_track(TrackType::Audio) {
                        let symphonia_track_id = track.id;
                        if let Some(codec_params) =
                            track.codec_params.as_ref().and_then(|p| p.audio())
                        {
                            let file_sr = codec_params.sample_rate.unwrap_or(sample_rate_hz).max(1);
                            let file_ch = codec_params
                                .channels
                                .as_ref()
                                .map(|c| c.count())
                                .unwrap_or(channels)
                                .max(1);

                            if let Ok(mut decoder) = symphonia::default::get_codecs()
                                .make_audio_decoder(codec_params, &AudioDecoderOptions::default())
                            {
                                file_decoded = true;
                                let mut pcm_samples = Vec::new();
                                let mut current_file_frame: u64 = 0;
                                let mut consecutive_decode_errors: u32 = 0;
                                const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 16;
                                let cue_end_frame: u64 = if cue_end_ms > 0 {
                                    (cue_end_ms.saturating_mul(file_sr as u64)) / 1000
                                } else {
                                    u64::MAX
                                };

                                while !control.stop_requested.load(Ordering::Acquire)
                                    && !control.unplug_halted.load(Ordering::Acquire)
                                {
                                    if control.seek_requested.swap(false, Ordering::AcqRel) {
                                        let target_ms =
                                            control.seek_target_ms.load(Ordering::Acquire);
                                        let seek_time = Time::try_new(
                                            (target_ms / 1000) as i64,
                                            ((target_ms % 1000) as u32) * 1_000_000,
                                        )
                                        .unwrap_or_default();
                                        if format
                                            .seek(
                                                SeekMode::Accurate,
                                                SeekTo::Time {
                                                    time: seek_time,
                                                    track_id: Some(symphonia_track_id),
                                                },
                                            )
                                            .is_ok()
                                        {
                                            decoder.reset();
                                            current_file_frame =
                                                (target_ms.saturating_mul(file_sr as u64)) / 1000;
                                            let rel_ms = target_ms.saturating_sub(cue_start_ms);
                                            control.frames_written.store(
                                                (rel_ms.saturating_mul(sample_rate_hz as u64))
                                                    / 1000,
                                                Ordering::Release,
                                            );
                                        }
                                    }

                                    if current_file_frame >= cue_end_frame {
                                        control.stream_eof.store(true, Ordering::Release);
                                        control.playing.store(false, Ordering::Release);
                                        break;
                                    }

                                    if !control.playing.load(Ordering::Acquire) {
                                        thread::sleep(Duration::from_millis(10));
                                        continue;
                                    }

                                    match format.next_packet() {
                                        Ok(Some(packet)) => {
                                            if packet.track_id != symphonia_track_id {
                                                continue;
                                            }
                                            match decoder.decode(&packet) {
                                                Ok(decoded) => {
                                                    consecutive_decode_errors = 0;
                                                    pcm_samples.clear();
                                                    decoded.copy_to_vec_interleaved::<i32>(
                                                        &mut pcm_samples,
                                                    );
                                                    let pkt_frames =
                                                        (pcm_samples.len() / file_ch) as u64;
                                                    current_file_frame = current_file_frame
                                                        .saturating_add(pkt_frames);

                                                    // Apply Spatial DSP & software volume unless Bit-Perfect 0.0 dB locked
                                                    let vol_locked = control
                                                        .volume_locked_zero_db
                                                        .load(Ordering::Acquire);
                                                    let is_spatial_or_transitioning = dsp_pipeline
                                                        .lock()
                                                        .map(|dsp| {
                                                            dsp.switcher.target_mode()
                                                                == AudioMode::Spatial
                                                                || dsp.switcher.is_transitioning()
                                                        })
                                                        .unwrap_or(false);

                                                    if !vol_locked || is_spatial_or_transitioning {
                                                        let inv = 1.0_f32 / 2_147_483_648.0_f32;
                                                        f32_scratch.clear();
                                                        f32_scratch.extend(
                                                            pcm_samples
                                                                .iter()
                                                                .map(|&s| (s as f32) * inv),
                                                        );
                                                        if file_ch == 2 {
                                                            if let Ok(mut dsp) = dsp_pipeline.lock()
                                                            {
                                                                dsp.process_stereo_interleaved_f32(
                                                                    &mut f32_scratch,
                                                                );
                                                            }
                                                        }
                                                        let gain = if control
                                                            .is_muted
                                                            .load(Ordering::Acquire)
                                                        {
                                                            0.0_f32
                                                        } else if vol_locked {
                                                            1.0_f32
                                                        } else {
                                                            f32::from_bits(
                                                                control
                                                                    .volume_normalized_bits
                                                                    .load(Ordering::Acquire),
                                                            )
                                                        };
                                                        for (dst, &src) in pcm_samples
                                                            .iter_mut()
                                                            .zip(f32_scratch.iter())
                                                        {
                                                            let scaled =
                                                                (src * gain).clamp(-1.0, 1.0);
                                                            *dst =
                                                                (scaled * 2_147_483_647.0) as i32;
                                                        }
                                                    }

                                                    update_live_telemetry_from_i32(
                                                        &control,
                                                        &pcm_samples,
                                                        file_ch,
                                                        file_sr,
                                                    );

                                                    for &sample in &pcm_samples {
                                                        while producer.push(sample).is_err() {
                                                            if control
                                                                .stop_requested
                                                                .load(Ordering::Acquire)
                                                                || control
                                                                    .unplug_halted
                                                                    .load(Ordering::Acquire)
                                                                || control
                                                                    .seek_requested
                                                                    .load(Ordering::Acquire)
                                                            {
                                                                break;
                                                            }
                                                            thread::sleep(Duration::from_millis(4));
                                                        }
                                                        if control
                                                            .stop_requested
                                                            .load(Ordering::Acquire)
                                                            || control
                                                                .unplug_halted
                                                                .load(Ordering::Acquire)
                                                        {
                                                            return;
                                                        }
                                                        if control
                                                            .seek_requested
                                                            .load(Ordering::Acquire)
                                                        {
                                                            break;
                                                        }
                                                    }
                                                }
                                                Err(
                                                    symphonia::core::errors::Error::DecodeError(
                                                        err,
                                                    ),
                                                ) => {
                                                    consecutive_decode_errors += 1;
                                                    control
                                                        .xrun_count
                                                        .fetch_add(1, Ordering::Relaxed);
                                                    eprintln!(
                                                        "[AuraHiFi][WARN] Non-fatal decode error ({consecutive_decode_errors}/{MAX_CONSECUTIVE_DECODE_ERRORS}): {err}"
                                                    );
                                                    if consecutive_decode_errors
                                                        >= MAX_CONSECUTIVE_DECODE_ERRORS
                                                    {
                                                        control
                                                            .stream_eof
                                                            .store(true, Ordering::Release);
                                                        control
                                                            .playing
                                                            .store(false, Ordering::Release);
                                                        break;
                                                    }
                                                    continue;
                                                }
                                                Err(
                                                    symphonia::core::errors::Error::ResetRequired,
                                                ) => {
                                                    decoder.reset();
                                                    continue;
                                                }
                                                Err(err) => {
                                                    eprintln!(
                                                        "[AuraHiFi][WARN] Fatal decode error: {err}"
                                                    );
                                                    control
                                                        .stream_eof
                                                        .store(true, Ordering::Release);
                                                    control.playing.store(false, Ordering::Release);
                                                    break;
                                                }
                                            }
                                        }
                                        Ok(None) => {
                                            control.stream_eof.store(true, Ordering::Release);
                                            control.playing.store(false, Ordering::Release);
                                            break;
                                        }
                                        Err(symphonia::core::errors::Error::DecodeError(err)) => {
                                            consecutive_decode_errors += 1;
                                            control.xrun_count.fetch_add(1, Ordering::Relaxed);
                                            eprintln!(
                                                "[AuraHiFi][WARN] Non-fatal packet error ({consecutive_decode_errors}/{MAX_CONSECUTIVE_DECODE_ERRORS}): {err}"
                                            );
                                            if consecutive_decode_errors
                                                >= MAX_CONSECUTIVE_DECODE_ERRORS
                                            {
                                                control.stream_eof.store(true, Ordering::Release);
                                                control.playing.store(false, Ordering::Release);
                                                break;
                                            }
                                            continue;
                                        }
                                        Err(symphonia::core::errors::Error::ResetRequired) => {
                                            decoder.reset();
                                            continue;
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[AuraHiFi][WARN] Fatal demuxer error: {err}"
                                            );
                                            control.stream_eof.store(true, Ordering::Release);
                                            control.playing.store(false, Ordering::Release);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !file_decoded {
        control.stream_eof.store(true, Ordering::Release);
        control.playing.store(false, Ordering::Release);
    }
}

impl Default for AlsaOutputEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Windows WASAPI Exclusive & Shared Real-Time Backend
// ============================================================================

#[cfg(target_os = "windows")]
mod wasapi_backend {
    use super::*;
    use std::sync::mpsc::SyncSender;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_SERVICE_NOT_RUNNING,
        AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows_core::{HSTRING, PCWSTR};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WireSampleFormat {
        I16,
        I24Packed,
        I32,
        F32,
    }

    pub fn build_waveformat_extensible(
        sample_rate_hz: u32,
        channels: u16,
        container_bits: u16,
        valid_bits: u16,
        is_float: bool,
    ) -> WAVEFORMATEXTENSIBLE {
        let block_align = channels * (container_bits / 8);
        let avg_bytes_per_sec = sample_rate_hz * (block_align as u32);
        let channel_mask: u32 = match channels {
            1 => 0x4,   // SPEAKER_FRONT_CENTER
            2 => 0x3,   // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
            6 => 0x3F,  // 5.1
            8 => 0x63F, // 7.1
            _ => (1_u32 << channels.min(18)) - 1,
        };

        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: sample_rate_hz,
                nAvgBytesPerSec: avg_bytes_per_sec,
                nBlockAlign: block_align,
                wBitsPerSample: container_bits,
                cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                    - std::mem::size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: channel_mask,
            SubFormat: if is_float {
                KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            } else {
                KSDATAFORMAT_SUBTYPE_PCM
            },
        }
    }

    fn resolve_mmdevice(device_id: &str) -> Result<IMMDevice, String> {
        let raw_id = strip_wasapi_prefix(device_id);
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("Failed to create IMMDeviceEnumerator: {e}"))?;
            let hstr = HSTRING::from(raw_id);
            enumerator
                .GetDevice(PCWSTR(hstr.as_ptr()))
                .map_err(|e| format!("Failed to open WASAPI endpoint '{device_id}': {e}"))
        }
    }

    fn choose_exclusive_format(
        audio_client: &IAudioClient,
        format: StreamFormat,
    ) -> Result<(WAVEFORMATEXTENSIBLE, WireSampleFormat), String> {
        let rate = format.sample_rate_hz();
        let ch = format.channels().max(1);
        let requested_bits = format.bit_depth();

        // Try preferred integer wire formats in descending bit-exact fidelity order.
        let candidates: Vec<(u16, u16, WireSampleFormat)> = match requested_bits {
            16 => vec![
                (16, 16, WireSampleFormat::I16),
                (32, 16, WireSampleFormat::I32),
                (32, 24, WireSampleFormat::I32),
                (24, 24, WireSampleFormat::I24Packed),
            ],
            24 => vec![
                (32, 24, WireSampleFormat::I32),
                (24, 24, WireSampleFormat::I24Packed),
                (32, 32, WireSampleFormat::I32),
                (16, 16, WireSampleFormat::I16),
            ],
            _ => vec![
                (32, 32, WireSampleFormat::I32),
                (32, 24, WireSampleFormat::I32),
                (24, 24, WireSampleFormat::I24Packed),
                (16, 16, WireSampleFormat::I16),
            ],
        };

        for (container_bits, valid_bits, wire_fmt) in candidates {
            let wfx = build_waveformat_extensible(rate, ch, container_bits, valid_bits, false);
            let hr = unsafe {
                audio_client.IsFormatSupported(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    &wfx.Format as *const WAVEFORMATEX,
                    None,
                )
            };
            if hr.is_ok() {
                return Ok((wfx, wire_fmt));
            }
        }

        Err(format!(
            "WASAPI Exclusive format unsupported: {rate} Hz / {requested_bits}-bit / {ch}ch"
        ))
    }

    fn init_audio_client(
        device: &IMMDevice,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
    ) -> Result<(IAudioClient, WireSampleFormat, bool), String> {
        let rate = format.sample_rate_hz();
        let ch = format.channels().max(1);

        let mut audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("Failed to activate IAudioClient: {e}"))?;

        let mut default_period: i64 = 0;
        let mut min_period: i64 = 0;
        unsafe {
            audio_client
                .GetDevicePeriod(Some(&mut default_period), Some(&mut min_period))
                .map_err(|e| format!("WASAPI GetDevicePeriod failed: {e}"))?;
        }

        if bit_perfect_exclusive {
            let (wfx, wire_fmt) = choose_exclusive_format(&audio_client, format)?;
            let period = min_period.max(100_000); // >= 10 ms for stability

            let init_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    period,
                    &wfx.Format as *const WAVEFORMATEX,
                    None,
                )
            };

            match init_res {
                Ok(()) => return Ok((audio_client, wire_fmt, true)),
                Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                    // Standard Microsoft WASAPI Exclusive buffer alignment retry
                    let aligned_frames = unsafe { audio_client.GetBufferSize() }
                        .map_err(|err| format!("WASAPI GetBufferSize failed: {err}"))?;
                    let aligned_duration =
                        ((10_000_000.0 * aligned_frames as f64) / (rate as f64) + 0.5) as i64;
                    audio_client = unsafe { device.Activate(CLSCTX_ALL, None) }
                        .map_err(|err| format!("WASAPI re-activate failed: {err}"))?;
                    unsafe {
                        audio_client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            aligned_duration,
                            aligned_duration,
                            &wfx.Format as *const WAVEFORMATEX,
                            None,
                        )
                    }
                    .map_err(|err| {
                        if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                            "WASAPI exclusive device busy (AUDCLNT_E_DEVICE_IN_USE)".into()
                        } else {
                            format!("WASAPI exclusive aligned Initialize failed: {err}")
                        }
                    })?;
                    return Ok((audio_client, wire_fmt, true));
                }
                Err(e) if e.code() == AUDCLNT_E_DEVICE_IN_USE => {
                    return Err("WASAPI exclusive device busy (AUDCLNT_E_DEVICE_IN_USE)".into());
                }
                Err(e) => {
                    return Err(format!("WASAPI exclusive Initialize failed: {e}"));
                }
            }
        }

        // Shared mode: float32 with automatic OS mixer rate conversion when needed
        let wfx = build_waveformat_extensible(rate, ch, 32, 32, true);
        let shared_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let buffer_duration = default_period.max(200_000);

        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                shared_flags,
                buffer_duration,
                0,
                &wfx.Format as *const WAVEFORMATEX,
                None,
            )
        }
        .map_err(|e| format!("WASAPI shared Initialize failed: {e}"))?;

        Ok((audio_client, WireSampleFormat::F32, false))
    }

    pub fn run_rt_wasapi_loop(
        device_id: &str,
        format: StreamFormat,
        bit_perfect_exclusive: bool,
        mut consumer: Consumer<i32>,
        control: Arc<RtAudioControl>,
        init_tx: SyncSender<Result<(), String>>,
    ) {
        let rate = format.sample_rate_hz();
        let channels = format.channels().max(1) as usize;

        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_hr.is_ok();

        let device = match resolve_mmdevice(device_id) {
            Ok(d) => d,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };

        let (audio_client, wire_fmt, is_exclusive) =
            match init_audio_client(&device, format, bit_perfect_exclusive) {
                Ok(res) => res,
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    return;
                }
            };

        let event: HANDLE = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(e) => {
                let _ = init_tx.send(Err(format!("WASAPI CreateEventW failed: {e}")));
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };

        if let Err(e) = unsafe { audio_client.SetEventHandle(event) } {
            let _ = init_tx.send(Err(format!("WASAPI SetEventHandle failed: {e}")));
            unsafe {
                let _ = CloseHandle(event);
                if com_initialized {
                    CoUninitialize();
                }
            }
            return;
        }

        let buffer_frame_count = match unsafe { audio_client.GetBufferSize() } {
            Ok(n) if n > 0 => n,
            Ok(_) => {
                let _ = init_tx.send(Err("WASAPI GetBufferSize returned 0 frames".into()));
                unsafe {
                    let _ = CloseHandle(event);
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return;
            }
            Err(e) => {
                let _ = init_tx.send(Err(format!("WASAPI GetBufferSize failed: {e}")));
                unsafe {
                    let _ = CloseHandle(event);
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return;
            }
        };

        let render_client: IAudioRenderClient = match unsafe { audio_client.GetService() } {
            Ok(rc) => rc,
            Err(e) => {
                let _ = init_tx.send(Err(format!(
                    "WASAPI GetService(IAudioRenderClient) failed: {e}"
                )));
                unsafe {
                    let _ = CloseHandle(event);
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return;
            }
        };

        // Prime initial silent buffer before Start()
        if let Ok(ptr) = unsafe { render_client.GetBuffer(buffer_frame_count) } {
            let _ = ptr;
            let _ = unsafe {
                render_client.ReleaseBuffer(buffer_frame_count, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
        }

        if let Err(e) = unsafe { audio_client.Start() } {
            let _ = init_tx.send(Err(format!("WASAPI audio_client.Start() failed: {e}")));
            unsafe {
                let _ = CloseHandle(event);
                if com_initialized {
                    CoUninitialize();
                }
            }
            return;
        }

        // Notify caller that hardware WASAPI stream is live!
        let _ = init_tx.send(Ok(()));

        // Promote audio thread to Windows MMCSS "Pro Audio" priority
        if let Err(err) = promote_current_thread_to_real_time(buffer_frame_count, rate) {
            eprintln!(
                "[AuraHiFi][WARN] MMCSS Pro Audio thread promotion unavailable (non-fatal): {err:?}"
            );
        }

        // Prevent system sleep while actively streaming
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }

        // Zero-allocation real-time event-driven playback loop
        while !control.stop_requested.load(Ordering::Acquire) {
            if control.unplug_halted.load(Ordering::Acquire) {
                unsafe {
                    let _ = audio_client.Stop();
                    let _ = audio_client.Reset();
                }
                break;
            }

            let wait_res = unsafe { WaitForSingleObject(event, 100) };
            if wait_res != WAIT_OBJECT_0 {
                continue;
            }

            let frames_to_write = if is_exclusive {
                buffer_frame_count
            } else {
                match unsafe { audio_client.GetCurrentPadding() } {
                    Ok(padding) => buffer_frame_count.saturating_sub(padding),
                    Err(e) => {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                        {
                            control.unplug_halted.store(true, Ordering::Release);
                            control.playing.store(false, Ordering::Release);
                            break;
                        }
                        control.xrun_count.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
            };

            if frames_to_write == 0 {
                continue;
            }

            let raw_ptr = match unsafe { render_client.GetBuffer(frames_to_write) } {
                Ok(p) => p,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                        || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                    {
                        control.unplug_halted.store(true, Ordering::Release);
                        control.playing.store(false, Ordering::Release);
                        break;
                    }
                    control.xrun_count.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };

            if !control.playing.load(Ordering::Acquire) {
                let _ = unsafe {
                    render_client
                        .ReleaseBuffer(frames_to_write, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                };
                continue;
            }

            let total_samples = (frames_to_write as usize) * channels;
            let mut had_audio = false;

            match wire_fmt {
                WireSampleFormat::I16 => {
                    let out = unsafe {
                        std::slice::from_raw_parts_mut(raw_ptr as *mut i16, total_samples)
                    };
                    for slot in out.iter_mut() {
                        match consumer.pop() {
                            Ok(sample) => {
                                *slot = (sample >> 16) as i16;
                                had_audio = true;
                            }
                            Err(_) => {
                                *slot = 0;
                            }
                        }
                    }
                }
                WireSampleFormat::I24Packed => {
                    let out = unsafe { std::slice::from_raw_parts_mut(raw_ptr, total_samples * 3) };
                    for i in 0..total_samples {
                        let sample = match consumer.pop() {
                            Ok(s) => {
                                had_audio = true;
                                s
                            }
                            Err(_) => 0,
                        };
                        let bytes = sample.to_le_bytes();
                        // MSB 24 bits of 32-bit signed sample
                        out[i * 3] = bytes[1];
                        out[i * 3 + 1] = bytes[2];
                        out[i * 3 + 2] = bytes[3];
                    }
                }
                WireSampleFormat::I32 => {
                    let out = unsafe {
                        std::slice::from_raw_parts_mut(raw_ptr as *mut i32, total_samples)
                    };
                    for slot in out.iter_mut() {
                        match consumer.pop() {
                            Ok(sample) => {
                                *slot = sample;
                                had_audio = true;
                            }
                            Err(_) => {
                                *slot = 0;
                            }
                        }
                    }
                }
                WireSampleFormat::F32 => {
                    let scale = 1.0_f32 / 2_147_483_648.0_f32;
                    let out = unsafe {
                        std::slice::from_raw_parts_mut(raw_ptr as *mut f32, total_samples)
                    };
                    for slot in out.iter_mut() {
                        match consumer.pop() {
                            Ok(sample) => {
                                *slot = (sample as f32) * scale;
                                had_audio = true;
                            }
                            Err(_) => {
                                *slot = 0.0;
                            }
                        }
                    }
                }
            }

            let flags = if had_audio {
                0
            } else {
                AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
            };

            if let Err(e) = unsafe { render_client.ReleaseBuffer(frames_to_write, flags) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                    || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                {
                    control.unplug_halted.store(true, Ordering::Release);
                    control.playing.store(false, Ordering::Release);
                    break;
                }
                control.xrun_count.fetch_add(1, Ordering::Relaxed);
            } else if had_audio {
                control
                    .frames_written
                    .fetch_add(frames_to_write as u64, Ordering::Relaxed);
            }
        }

        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
            let _ = audio_client.Stop();
            let _ = CloseHandle(event);
            if com_initialized {
                CoUninitialize();
            }
        }
    }
}

// ============================================================================
// Linux ALSA Real-Time Backend
// ============================================================================

#[cfg(target_os = "linux")]
fn handle_alsa_write_err(pcm: &PCM, control: &RtAudioControl, err: alsa::Error) -> bool {
    // ENODEV (-19) indicates USB DAC physical disconnect: safe-pause immediately.
    if err.errno() == 19 {
        control.unplug_halted.store(true, Ordering::Release);
        control.playing.store(false, Ordering::Release);
        let _ = pcm.drop();
        return true;
    }
    // Attempt xrun recovery without allocating.
    control.xrun_count.fetch_add(1, Ordering::Relaxed);
    if pcm.try_recover(err, true).is_err() {
        control.unplug_halted.store(true, Ordering::Release);
        control.playing.store(false, Ordering::Release);
        return true;
    }
    false
}

/// Real-time ALSA audio output loop.
/// Pre-allocates the period buffer once before entering the loop; performs ZERO heap
/// allocations, ZERO mutex locks, and ZERO disk/D-Bus I/O inside the loop.
#[cfg(target_os = "linux")]
fn run_rt_alsa_loop(
    pcm: PCM,
    mut consumer: Consumer<i32>,
    control: Arc<RtAudioControl>,
    sample_rate_hz: u32,
    channels: usize,
    alsa_fmt: Format,
) {
    let period_frames: usize = 512;
    if let Err(err) = promote_current_thread_to_real_time(period_frames as u32, sample_rate_hz) {
        eprintln!("[AuraHiFi][WARN] RTKit real-time promotion unavailable (non-fatal): {err:?}");
    }

    let period_samples = period_frames * channels.max(1);

    if alsa_fmt == Format::s16() {
        let mut period_buf_i16 = vec![0_i16; period_samples];
        let Ok(io) = pcm.io_i16() else {
            control.unplug_halted.store(true, Ordering::Release);
            control.playing.store(false, Ordering::Release);
            return;
        };

        while !control.stop_requested.load(Ordering::Acquire) {
            if control.unplug_halted.load(Ordering::Acquire) {
                period_buf_i16.fill(0);
                let _ = pcm.drop();
                break;
            }
            if !control.playing.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
                continue;
            }

            let mut filled = 0;
            while filled < period_samples {
                match consumer.pop() {
                    Ok(sample) => {
                        period_buf_i16[filled] = (sample >> 16) as i16;
                        filled += 1;
                    }
                    Err(_) => break,
                }
            }
            if filled < period_samples {
                period_buf_i16[filled..].fill(0);
            }

            match io.writei(&period_buf_i16) {
                Ok(frames) => {
                    control
                        .frames_written
                        .fetch_add(frames as u64, Ordering::Relaxed);
                }
                Err(err) => {
                    if handle_alsa_write_err(&pcm, &control, err) {
                        period_buf_i16.fill(0);
                        break;
                    }
                }
            }
        }
        return;
    }

    // S32_LE / DSDU32BE / DoP path
    let mut period_buf = vec![0_i32; period_samples];
    let Ok(io) = pcm.io_i32() else {
        control.unplug_halted.store(true, Ordering::Release);
        control.playing.store(false, Ordering::Release);
        return;
    };

    while !control.stop_requested.load(Ordering::Acquire) {
        if control.unplug_halted.load(Ordering::Acquire) {
            period_buf.fill(0);
            let _ = pcm.drop();
            break;
        }

        if !control.playing.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        let mut filled = 0;
        while filled < period_samples {
            match consumer.pop() {
                Ok(sample) => {
                    period_buf[filled] = sample;
                    filled += 1;
                }
                Err(_) => break,
            }
        }
        if filled < period_samples {
            period_buf[filled..].fill(0);
        }

        match io.writei(&period_buf) {
            Ok(frames) => {
                control
                    .frames_written
                    .fetch_add(frames as u64, Ordering::Relaxed);
            }
            Err(err) => {
                if handle_alsa_write_err(&pcm, &control, err) {
                    period_buf.fill(0);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_default_and_plughw_in_bitperfect_mode() {
        assert!(validate_exclusive_alsa_id("default", true).is_err());
        assert!(validate_exclusive_alsa_id("wasapi:default", true).is_err());
        assert!(validate_exclusive_alsa_id("plughw:CARD=Bifrost2,DEV=0", true).is_err());
        assert!(validate_exclusive_alsa_id("hw:1,0", true).is_err());
        assert!(validate_exclusive_alsa_id("hw:CARD=Bifrost2,DEV=0", true).is_ok());
        assert!(validate_exclusive_alsa_id("hdmi:CARD=NVidia,DEV=0", true).is_ok());
        assert!(validate_exclusive_alsa_id(
            "wasapi:{0.0.0.00000000}.{12345678-1234-1234-1234-1234567890ab}",
            true
        )
        .is_ok());
        assert!(validate_exclusive_alsa_id(
            "{0.0.0.00000000}.{12345678-1234-1234-1234-1234567890ab}",
            true
        )
        .is_ok());
    }

    #[test]
    fn strips_wasapi_endpoint_prefixes() {
        assert_eq!(
            strip_wasapi_prefix("wasapi:{0.0.0.00000000}.{abc}"),
            "{0.0.0.00000000}.{abc}"
        );
        assert_eq!(
            strip_wasapi_prefix("wasapi:HDMI:{0.0.0.00000000}.{def}"),
            "{0.0.0.00000000}.{def}"
        );
        assert_eq!(
            strip_wasapi_prefix("wasapi:USB:{0.0.0.00000000}.{ghi}"),
            "{0.0.0.00000000}.{ghi}"
        );
    }

    #[test]
    fn packs_dop_markers_alternating_0x05_and_0xfa() {
        let s0 = pack_dop_sample(0xAA, 0x55, false) as u32;
        let s1 = pack_dop_sample(0x12, 0x34, true) as u32;
        assert_eq!(s0, 0x05AA_5500);
        assert_eq!(s1, 0xFA12_3400);
    }

    #[test]
    fn negotiates_native_dsd_dop_and_pcm_fallback_honestly() {
        let rates_192 = [44100, 48000, 88200, 96000, 176400, 192000];
        let (fmt_native, fell_back) =
            negotiate_dsd_transport(256, 2, DsdCapability::Native, &rates_192);
        assert!(!fell_back);
        assert!(matches!(
            fmt_native,
            StreamFormat::NativeDsdU32Be {
                dsd_multiplier: 256,
                ..
            }
        ));

        // DSD64 DoP requires 176.4 kHz PCM container
        let (fmt_dop, fell_back_dop) =
            negotiate_dsd_transport(64, 2, DsdCapability::Dop, &rates_192);
        assert!(!fell_back_dop);
        assert!(matches!(
            fmt_dop,
            StreamFormat::DsdOverPcm {
                pcm_container_rate_hz: 176_400,
                ..
            }
        ));

        // PCM-only DAC must surface honest PCM fallback
        let (fmt_fb, fell_back_pcm) =
            negotiate_dsd_transport(256, 2, DsdCapability::PcmFallback, &rates_192);
        assert!(fell_back_pcm);
        assert!(matches!(
            fmt_fb,
            StreamFormat::Pcm {
                sample_rate_hz: 176_400,
                bit_depth: 24,
                ..
            }
        ));
    }

    #[test]
    fn gapless_transition_allowed_only_on_matching_stream_format() {
        let a = StreamFormat::Pcm {
            sample_rate_hz: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        let b = StreamFormat::Pcm {
            sample_rate_hz: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        let c = StreamFormat::Pcm {
            sample_rate_hz: 192_000,
            bit_depth: 24,
            channels: 2,
        };
        assert!(can_transition_gapless(a, b));
        assert!(!can_transition_gapless(a, c));
    }

    #[test]
    fn lock_free_ring_buffer_transfers_samples_without_loss() {
        let (mut prod, mut cons) = RingBuffer::<i32>::new(1024);
        for v in 0..256_i32 {
            prod.push(v).expect("push sample");
        }
        for v in 0..256_i32 {
            assert_eq!(cons.pop().expect("pop sample"), v);
        }
    }
}
