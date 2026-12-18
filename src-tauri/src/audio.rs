//! Push-to-talk voice loop (Sprint 3): microphone → PCM16 24 kHz mono →
//! binary frames of kind=2 → brain STT.
//!
//! Protocol (docs/WINDOWS_GUI_SPEC.md 3.6/3.11, `x-media` in
//! `upstream-freefall/protocol/freefall-protocol.v1.json`):
//!
//! - Binary audio frame: a 13-byte big-endian header `>BdI`
//!   (`kind: u8 = 2`, `ts: f64`, `seq: u32`) followed by little-endian
//!   PCM16 samples, 24 000 Hz mono. Audio carries its own `seq` namespace,
//!   separate from the screen frames.
//! - Holding the talk key records; releasing sends `input.audio.end` (`{}`)
//!   and the brain transcribes (STT) the recording into a task.
//! - The brain caps one utterance at 120 s (MAX_TALK_S); anything past the
//!   cap is dropped and answered with an `audio` error.
//!
//! References:
//! - macOS: `app/Sources/FreefallClient/Audio.swift` (PCMConverter,
//!   PCMChunker at 40 ms, AudioLevel RMS driving the listening rings).
//! - brain: `src/freefall/audio/sources.py` (linear resampling "good enough
//!   for speech", stereo → mono by averaging the channels).
//! - Windows capture: cpal over WASAPI (default input device at its own mix
//!   format — any rate and channel count; the converter below normalizes
//!   whatever arrives to the wire format).

use crate::protocol::{MEDIA_AUDIO_IN, MEDIA_HEADER_LEN};

// ── wire format ─────────────────────────────────────────────────────────────

/// The wire sample rate of audio frames (protocol x-media, kind=2).
pub const TARGET_SAMPLE_RATE: u32 = 24_000;

/// One frame's chunk length: 30 ms at 24 kHz (spec 3.11 allows 20–40 ms;
/// the macOS client defaults to 40).
pub const AUDIO_CHUNK_MS: usize = 30;

/// Samples per chunk: 24 000 * 30 / 1000 = 720.
pub const SAMPLES_PER_CHUNK: usize = TARGET_SAMPLE_RATE as usize * AUDIO_CHUNK_MS / 1000;

/// Encode PCM16 samples as little-endian bytes (the protocol's payload
/// byte order; only the header is big endian).
pub fn pcm16_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// One binary kind=2 frame: the 13-byte big-endian header (`kind = 2`, `ts`,
/// `seq`) followed by the little-endian PCM16 samples.
pub fn pack_audio_frame(seq: u32, ts: f64, pcm16_le: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(MEDIA_HEADER_LEN + pcm16_le.len());
    frame.push(MEDIA_AUDIO_IN);
    frame.extend_from_slice(&ts.to_be_bytes());
    frame.extend_from_slice(&seq.to_be_bytes());
    frame.extend_from_slice(pcm16_le);
    frame
}

// ── format conversion (mic → wire format) ───────────────────────────────────

/// Converts one microphone stream — f32 or i16, any sample rate and channel
/// count (whatever WASAPI/cpal hands out) — to the wire format: PCM16,
/// 24 000 Hz, mono.
///
/// Stereo (or more) is downmixed by averaging the channels of each frame;
/// the rate is converted by linear interpolation (upstream
/// `audio/sources.py::resample`: "good enough for speech"). The resampler
/// keeps its phase between buffers, so splitting the stream never changes
/// the output. f32 samples are clamped to [-1, 1] before scaling (overflow
/// protection); NaN becomes silence.
pub struct AudioConverter {
    src_rate: u32,
    channels: usize,
    /// Index of the next output sample (at 24 kHz), counted from the start
    /// of the stream. Output k sits at source frame (k * src_rate) / 24000.
    next_out: u64,
    /// Source frames consumed by previous buffers (the resampler's phase
    /// carries across them, so splitting a stream never changes the output).
    consumed: usize,
}

impl AudioConverter {
    pub fn new(src_rate: u32, channels: usize) -> Self {
        assert!(src_rate > 0, "audio: sample rate must be positive");
        assert!(channels > 0, "audio: at least one channel");
        Self {
            src_rate,
            channels,
            next_out: 0,
            consumed: 0,
        }
    }

    /// One interleaved f32 buffer (normalized [-1, 1] samples) → the next
    /// mono i16 samples at 24 kHz.
    pub fn push_f32(&mut self, interleaved: &[f32]) -> Vec<i16> {
        let mono: Vec<f32> = interleaved
            .chunks_exact(self.channels)
            .map(|frame| frame.iter().sum::<f32>() / self.channels as f32)
            .collect();
        self.resample_mono(&mono)
    }

    /// One interleaved i16 buffer (full-scale [-32768, 32767]) → the next
    /// mono i16 samples at 24 kHz. Full scale normalizes to [-1, 1], so the
    /// same resampler and clamping run as for f32 input.
    pub fn push_i16(&mut self, interleaved: &[i16]) -> Vec<i16> {
        let mono: Vec<f32> = interleaved
            .chunks_exact(self.channels)
            .map(|frame| {
                frame
                    .iter()
                    .map(|&s| s as f32 / 32768.0)
                    .sum::<f32>()
                    / self.channels as f32
            })
            .collect();
        self.resample_mono(&mono)
    }

    /// Linear interpolation of the mono stream to 24 kHz.
    ///
    /// The position of output sample k is the exact rational
    /// `(k * src_rate) / TARGET_SAMPLE_RATE` — integer arithmetic, so there
    /// is no float drift at buffer boundaries (44 100 frames at 44.1 kHz
    /// are exactly 24 000 samples at 24 kHz, split however they arrive).
    fn resample_mono(&mut self, mono: &[f32]) -> Vec<i16> {
        if self.src_rate == TARGET_SAMPLE_RATE {
            return mono.iter().map(|&s| f32_to_i16(s)).collect();
        }
        let n = mono.len();
        if n == 0 {
            return Vec::new();
        }
        let src = self.src_rate as u64;
        let dst = TARGET_SAMPLE_RATE as u64;
        let base = self.consumed as u64;
        let end = base + n as u64;
        let mut out = Vec::with_capacity((n as u64 * dst / src) as usize + 2);
        while (self.next_out * src) / dst < end {
            let num = self.next_out * src;
            let j = num / dst; // absolute source frame index
            let frac = (num % dst) as f32 / dst as f32;
            let local = (j - base) as usize;
            let a = mono[local];
            // The last frame of a buffer has no successor inside it: hold it
            // (upstream sources.py::resample does the same at the stream end).
            let b = if local + 1 < n { mono[local + 1] } else { a };
            out.push(f32_to_i16(a + (b - a) * frac));
            self.next_out += 1;
        }
        self.consumed = end as usize;
        out
    }
}

/// Clamp to [-1, 1] and scale to i16 (overflow protection): ±1.0 maps to
/// the ends of the i16 range without wrapping; NaN becomes silence.
fn f32_to_i16(s: f32) -> i16 {
    if s.is_nan() {
        return 0;
    }
    let v = (s as f64).clamp(-1.0, 1.0) * 32768.0;
    v.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

// ── chunking and framing ────────────────────────────────────────────────────

/// Collects samples and emits fixed-size chunks (30 ms at 24 kHz = 720
/// samples), like the macOS `PCMChunker`. A short tail is held until
/// [`PcmChunker::flush`] (the last words of an utterance must not be lost).
pub struct PcmChunker {
    samples_per_chunk: usize,
    pending: Vec<i16>,
}

impl PcmChunker {
    pub fn new() -> Self {
        Self::with_chunk_ms(AUDIO_CHUNK_MS)
    }

    /// `chunk_ms` must stay inside the protocol window (20–40 ms, upstream
    /// `PCMChunker.init` precondition).
    pub fn with_chunk_ms(chunk_ms: usize) -> Self {
        assert!(
            (20..=40).contains(&chunk_ms),
            "audio: chunks are 20-40 ms, got {chunk_ms}"
        );
        Self {
            samples_per_chunk: TARGET_SAMPLE_RATE as usize * chunk_ms / 1000,
            pending: Vec::new(),
        }
    }

    /// Add samples; return every chunk that just became complete.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Vec<i16>> {
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.pending.len() >= self.samples_per_chunk {
            out.push(self.pending.drain(..self.samples_per_chunk).collect());
        }
        out
    }

    /// The held tail (shorter than a full chunk), if any.
    pub fn flush(&mut self) -> Option<Vec<i16>> {
        if self.pending.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.pending))
    }
}

impl Default for PcmChunker {
    fn default() -> Self {
        Self::new()
    }
}

/// Packs complete chunks into kind=2 frames with the audio's own `seq`
/// counter (monotonic, independent of the screen frames' seq).
pub struct AudioFramer {
    seq: u32,
}

impl AudioFramer {
    pub fn new() -> Self {
        Self { seq: 0 }
    }

    /// The next frame: header `seq` from this counter, then it advances.
    /// The counter is the audio's own (spec 3.11: audio seq is separate
    /// from the screen frames').
    pub fn next(&mut self, ts: f64, pcm16_le: &[u8]) -> Vec<u8> {
        let frame = pack_audio_frame(self.seq, ts, pcm16_le);
        self.seq = self.seq.wrapping_add(1);
        frame
    }
}

impl Default for AudioFramer {
    fn default() -> Self {
        Self::new()
    }
}

// ── level for the mic indicator ─────────────────────────────────────────────

/// RMS level in 0..1 (dBFS −50..0 mapped linearly, macOS `AudioLevel.level`):
/// drives the pulsing mic indicator while the key is held.
pub fn audio_level(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for &v in samples {
        let f = v as f64 / 32768.0;
        sum += f * f;
    }
    let rms = (sum / samples.len() as f64).sqrt();
    if rms <= 0.0 {
        return 0.0; // log10(0) is -inf; silence sits at the bottom of the scale
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// One packed kind=2 frame plus its level for the UI indicator.
#[derive(Debug)]
pub struct AudioChunk {
    /// The complete binary frame (13-byte header + LE PCM16 payload).
    pub frame: Vec<u8>,
    /// 0..1 RMS of this chunk's samples.
    pub level: f64,
}

/// The push-to-talk DSP pipeline: raw mic buffers (f32, any rate and channel
/// count) → converted to PCM16 24 kHz mono, chunked at 30 ms, levelled, and
/// packed as kind=2 frames with the audio's own `seq`. Pure logic — the mic
/// thread is only the I/O glue around it.
pub struct AudioPipeline {
    converter: AudioConverter,
    chunker: PcmChunker,
    framer: AudioFramer,
}

impl AudioPipeline {
    pub fn new(src_rate: u32, channels: usize) -> Self {
        Self {
            converter: AudioConverter::new(src_rate, channels),
            chunker: PcmChunker::new(),
            framer: AudioFramer::new(),
        }
    }

    /// One raw interleaved f32 buffer → every kind=2 frame it completed,
    /// each stamped with `ts` and carrying its chunk's RMS level.
    pub fn push(&mut self, buffer: &[f32], ts: f64) -> Vec<AudioChunk> {
        let samples = self.converter.push_f32(buffer);
        let level = audio_level(&samples);
        self.chunker
            .push(&samples)
            .into_iter()
            .map(|chunk| AudioChunk {
                frame: self.framer.next(ts, &pcm16_le_bytes(&chunk)),
                level,
            })
            .collect()
    }

    /// The held tail (the last words of an utterance), if any — the seq
    /// continues where the full chunks left off.
    pub fn finish(&mut self, ts: f64) -> Vec<AudioChunk> {
        match self.chunker.flush() {
            Some(chunk) => {
                let level = audio_level(&chunk);
                vec![AudioChunk {
                    frame: self.framer.next(ts, &pcm16_le_bytes(&chunk)),
                    level,
                }]
            }
            None => Vec::new(),
        }
    }
}

// ── doctor: microphone availability ─────────────────────────────────────────

/// The default input device's name (the doctor's microphone check, sprint
/// 4). Err when there is no default input device — text input still works,
/// the check downgrades to a warning.
#[cfg(target_os = "windows")]
pub fn default_input_device_name() -> Result<String, String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| "no default input device".to_string())?;
    device
        .name()
        .map_err(|e| format!("device name: {e}"))
}

#[cfg(not(target_os = "windows"))]
pub fn default_input_device_name() -> Result<String, String> {
    Err("microphone check is Windows-only for now".to_string())
}

// ── Windows microphone capture (WASAPI via cpal) ────────────────────────────

/// Run the push-to-talk capture loop on a dedicated std thread: open the
/// default input device (WASAPI mix format — any rate and channel count),
/// convert every buffer to PCM16 24 kHz mono, chunk it at 30 ms, pack each
/// chunk as a kind=2 frame with the audio's own `seq`, and queue it onto the
/// session socket; the chunk's RMS level rides along for the mic indicator.
///
/// The cpal callback runs on the audio thread and only copies into a channel
/// (a real-time thread must not block); everything else happens here. Safe
/// stop: the `shutdown` flag ends the loop, the stream is closed, and the
/// held tail is flushed and sent before the thread exits — so the caller can
/// send `input.audio.end` after every kind=2 frame. A dead session ends the
/// thread and resets the UI indicator.
///
/// `start_tx` resolves once the stream is up (or plainly fails to open);
/// `done_tx` resolves after the last frame has been queued.
#[cfg(target_os = "windows")]
pub fn run_mic_thread(
    handle: crate::session::SessionHandle,
    app: tauri::AppHandle,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    start_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
    done_tx: tokio::sync::oneshot::Sender<()>,
) -> Result<(), String> {
    let result = run_mic(handle, app, shutdown, start_tx);
    let _ = done_tx.send(());
    result
}

#[cfg(target_os = "windows")]
fn run_mic(
    handle: crate::session::SessionHandle,
    app: tauri::AppHandle,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    start_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Instant;
    use tauri::Emitter;
    use tokio_tungstenite::tungstenite::Message;

    let (stream, raw_rx, rate, channels) = match open_mic_stream(&shutdown) {
        Ok(opened) => {
            // The stream is up: the indicator may light.
            let _ = start_tx.send(Ok(()));
            opened
        }
        Err(e) => {
            let _ = start_tx.send(Err(e.clone()));
            return Err(e);
        }
    };

    let mut pipeline = AudioPipeline::new(rate, channels);
    let clock = Instant::now();
    let mut send_failed = false;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        // recv_timeout so the shutdown flag is checked even in silence.
        match raw_rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(buffer) => {
                let ts = clock.elapsed().as_secs_f64();
                for chunk in pipeline.push(&buffer, ts) {
                    if handle.send_message(Message::Binary(chunk.frame.into())).is_err() {
                        send_failed = true;
                        break;
                    }
                    let _ = app.emit(
                        "agent:ptt",
                        serde_json::json!({ "active": true, "level": chunk.level }),
                    );
                }
                if send_failed {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Stop the mic, then flush the held tail: the last words of an utterance
    // must not be lost when the key is released (macOS MicStreamer.stop does
    // the same). Dropping the stream joins the audio thread first.
    drop(stream);
    let ts = clock.elapsed().as_secs_f64();
    for chunk in pipeline.finish(ts) {
        if handle.send_message(Message::Binary(chunk.frame.into())).is_ok() {
            let _ = app.emit(
                "agent:ptt",
                serde_json::json!({ "active": true, "level": chunk.level }),
            );
        }
    }
    if send_failed {
        // The session is gone: reset the UI indicator so it does not stay lit.
        let _ = app.emit("agent:ptt", serde_json::json!({ "active": false }));
        return Err("session closed".to_string());
    }
    Ok(())
}

/// An opened capture stream: the cpal stream (kept alive by the caller —
/// dropping it stops the mic), the channel of raw f32 buffers, and the
/// device format (rate, channels) those buffers carry.
#[cfg(target_os = "windows")]
type OpenedMic = (cpal::Stream, std::sync::mpsc::Receiver<Vec<f32>>, u32, usize);

/// Open the default input device (WASAPI mix format — any rate and channel
/// count) and start the capture stream. The cpal callback runs on the audio
/// thread and only copies each buffer into the channel (a real-time thread
/// must not block); the returned rate and channels describe those buffers.
#[cfg(target_os = "windows")]
fn open_mic_stream(
    shutdown: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<OpenedMic, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::Ordering;

    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "audio: no default input device".to_string())?;
    let config = device
        .default_input_config()
        .map_err(|e| format!("audio: default input config: {e}"))?;
    let rate = config.sample_rate().0;
    let channels = config.channels() as usize;
    log::info!(
        "mic: {rate} Hz / {channels} ch -> PCM16 {} Hz mono",
        TARGET_SAMPLE_RATE
    );

    let (raw_tx, raw_rx) = std::sync::mpsc::channel::<Vec<f32>>();
    let stream_shutdown = shutdown.clone();
    let stream = device
        .build_input_stream(
            &config.config(),
            move |data: &[f32], _| {
                if stream_shutdown.load(Ordering::Relaxed) {
                    return;
                }
                let _ = raw_tx.send(data.to_vec());
            },
            |err| log::warn!("mic stream error: {err}"),
            None,
        )
        .map_err(|e| format!("audio: build input stream: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("audio: play stream: {e}"))?;
    Ok((stream, raw_rx, rate, channels))
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MediaHeader;

    // ── 13-byte header packing (>BdI, kind=2) ──────────────────────────────

    #[test]
    fn packs_audio_frame_with_13_byte_big_endian_header_kind2() {
        let pcm = vec![0x01, 0x00, 0x02, 0x00]; // i16 LE: 1, 2
        let frame = pack_audio_frame(17, 12.483, &pcm);
        assert_eq!(frame.len(), MEDIA_HEADER_LEN + pcm.len());
        assert_eq!(frame[0], MEDIA_AUDIO_IN);
        // ts: float64 big-endian at bytes 1..9.
        let ts = f64::from_be_bytes(frame[1..9].try_into().unwrap());
        assert!((ts - 12.483).abs() < 1e-9, "{ts}");
        // seq: u32 big-endian at bytes 9..13.
        let seq = u32::from_be_bytes(frame[9..13].try_into().unwrap());
        assert_eq!(seq, 17);
        assert_eq!(&frame[MEDIA_HEADER_LEN..], &pcm, "payload stays little endian");
        // Round-trip through the protocol parser.
        let header = MediaHeader::parse(&frame).unwrap();
        assert_eq!(header.kind, MEDIA_AUDIO_IN);
        assert_eq!(header.seq, 17);
        assert!((header.ts - 12.483).abs() < 1e-9);
    }

    #[test]
    fn packs_empty_audio_frame_is_exactly_13_bytes() {
        let frame = pack_audio_frame(0, 0.0, &[]);
        assert_eq!(frame.len(), MEDIA_HEADER_LEN);
        assert_eq!(frame[0], MEDIA_AUDIO_IN);
    }

    #[test]
    fn pcm16_le_bytes_encodes_samples_little_endian() {
        let samples = [i16::MIN, -1, 0, 1, i16::MAX];
        let bytes = pcm16_le_bytes(&samples);
        assert_eq!(bytes.len(), 10);
        assert_eq!(&bytes[0..2], &(-32768i16).to_le_bytes());
        assert_eq!(&bytes[2..4], &(-1i16).to_le_bytes());
        assert_eq!(&bytes[4..6], &0i16.to_le_bytes());
        assert_eq!(&bytes[6..8], &1i16.to_le_bytes());
        assert_eq!(&bytes[8..10], &32767i16.to_le_bytes());
    }

    // ── conversion: f32/i16, any rate and channels → i16 mono 24 kHz ───────

    #[test]
    fn converts_f32_stereo_48k_to_i16_mono_24k() {
        // 4 stereo frames at 48 kHz (83.3 ms) → 2 samples at 24 kHz.
        // Identical L/R channels: the downmix is the channel itself, and the
        // resampler takes every other frame (step 48000/24000 = 2.0).
        let input = [0.25f32, 0.25, 0.5, 0.5, 0.75, 0.75, 1.0, 1.0];
        let mut converter = AudioConverter::new(48_000, 2);
        let out = converter.push_f32(&input);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 8192); // round(0.25 * 32768)
        assert_eq!(out[1], 24576); // round(0.75 * 32768)
    }

    #[test]
    fn downmixes_stereo_to_mono_by_averaging_channels() {
        let mut converter = AudioConverter::new(24_000, 2);
        let out = converter.push_f32(&[0.4, 0.2]);
        assert_eq!(out, vec![9830]); // round(0.3 * 32768)
    }

    #[test]
    fn clamps_overflowing_f32_samples_and_maps_nan_to_silence() {
        let mut converter = AudioConverter::new(24_000, 1);
        let out = converter.push_f32(&[
            2.0,
            -3.5,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1.0,
            -1.0,
            0.0,
        ]);
        assert_eq!(
            out,
            vec![32767, -32768, 0, 32767, -32768, 32767, -32768, 0],
            "overflow clamps to the i16 range, NaN is silence"
        );
    }

    #[test]
    fn converts_i16_stereo_48k_to_i16_mono_24k() {
        // 2 frames, identical channels: 16384 → +0.5, −16384 → −0.5;
        // step 2.0 keeps only the first frame.
        let input = [16384i16, 16384, -16384, -16384];
        let mut converter = AudioConverter::new(48_000, 2);
        let out = converter.push_i16(&input);
        assert_eq!(out, vec![16384]); // round(0.5 * 32768)
    }

    #[test]
    fn i16_full_scale_round_trips_through_the_converter() {
        // i16::MIN normalizes to −1.0 and back to i16::MIN; i16::MAX to
        // itself (no off-by-one at the ends of the range).
        let mut converter = AudioConverter::new(24_000, 1);
        let out = converter.push_i16(&[i16::MIN, i16::MAX, 0]);
        assert_eq!(out, vec![-32768, 32767, 0]);
    }

    #[test]
    fn resamples_44100_to_24000_and_keeps_phase_across_buffers() {
        let ramp: Vec<f32> = (0..44_100).map(|i| i as f32 / 44_100.0).collect();

        let mut one_shot = AudioConverter::new(44_100, 1);
        let out = one_shot.push_f32(&ramp);
        assert_eq!(out.len(), 24_000, "44 100 frames at 44.1 kHz are 24 000 at 24 kHz");

        // The same audio split into two buffers: identical output, because
        // the resampler carries its phase between calls.
        let mut split = AudioConverter::new(44_100, 1);
        let a = split.push_f32(&ramp[..22_050]);
        let b = split.push_f32(&ramp[22_050..]);
        let mut joined = a;
        joined.extend_from_slice(&b);
        assert_eq!(joined, out);

        // Linear interpolation between frames: output sample 1000 sits at
        // source position 1000 * 44100/24000 = 1837.5, halfway between
        // ramp frames 1837 and 1838.
        let expected = 1837.5f64 / 44_100.0;
        let actual = out[1000] as f64 / 32768.0;
        assert!((actual - expected).abs() < 0.001, "{actual} vs {expected}");
    }

    // ── the full pipeline: raw buffers → kind=2 frames ─────────────────────

    #[test]
    fn pipeline_turns_mic_buffers_into_kind2_frames_with_levels() {
        // One second of a full-scale 440 Hz tone, mono at 48 kHz.
        let rate = 48_000u32;
        let buffer: Vec<f32> = (0..rate)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin())
            .collect();
        let mut pipeline = AudioPipeline::new(rate, 1);
        let chunks = pipeline.push(&buffer, 1.5);

        // 48 000 frames → 24 000 samples at 24 kHz → 33 full 30 ms chunks
        // (23 760 samples), 240 held for the tail.
        assert_eq!(chunks.len(), 24_000 / 720);
        let mut seqs = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            assert_eq!(
                chunk.frame.len(),
                MEDIA_HEADER_LEN + SAMPLES_PER_CHUNK * 2,
                "13-byte header + 720 LE PCM16 samples"
            );
            let header = MediaHeader::parse(&chunk.frame).unwrap();
            assert_eq!(header.kind, MEDIA_AUDIO_IN);
            assert!((header.ts - 1.5).abs() < 1e-9);
            seqs.push(header.seq);
            // A full-scale tone sits near the top of the indicator scale.
            assert!(chunk.level > 0.5, "{}", chunk.level);
        }
        assert_eq!(seqs, (0..33).collect::<Vec<u32>>(), "monotonic seq");

        // The held tail leaves on finish, continuing the seq.
        let tail = pipeline.finish(2.0);
        assert_eq!(tail.len(), 1);
        let header = MediaHeader::parse(&tail[0].frame).unwrap();
        assert_eq!(header.seq, 33);
        assert!((header.ts - 2.0).abs() < 1e-9);
        assert_eq!(tail[0].frame.len(), MEDIA_HEADER_LEN + 240 * 2);
        assert!(pipeline.finish(3.0).is_empty(), "finish drains the tail");
    }

    // ── chunking and monotonic seq ─────────────────────────────────────────

    #[test]
    fn chunks_into_30ms_frames_with_monotonic_seq() {
        assert_eq!(SAMPLES_PER_CHUNK, 720, "30 ms at 24 kHz");
        let mut chunker = PcmChunker::new();
        let mut framer = AudioFramer::new();

        // 1000 samples: one full chunk (720) plus 280 held.
        let first: Vec<i16> = (0..1000).map(|i| i as i16).collect();
        let chunks = chunker.push(&first);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], (0..720).collect::<Vec<i16>>());

        // 500 more: the held 280 plus the first 440 complete another chunk.
        let more: Vec<i16> = (1000..1500).map(|i| i as i16).collect();
        let chunks = chunker.push(&more);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 720);
        assert_eq!(chunks[0][0], 720);
        assert_eq!(chunks[0][719], 1439);

        // The short tail only leaves on flush (the last words of an
        // utterance must not be lost when the key is released).
        let tail = chunker.flush().expect("60 samples held");
        assert_eq!(tail.len(), 60);
        assert_eq!(tail[0], 1440);
        assert!(chunker.flush().is_none(), "flush empties the chunker");

        // Frames carry the audio's own monotonic seq.
        let f0 = framer.next(1.0, &pcm16_le_bytes(&tail));
        let f1 = framer.next(1.03, &pcm16_le_bytes(&tail));
        let h0 = MediaHeader::parse(&f0).unwrap();
        let h1 = MediaHeader::parse(&f1).unwrap();
        assert_eq!((h0.kind, h1.kind), (MEDIA_AUDIO_IN, MEDIA_AUDIO_IN));
        assert_eq!(h0.seq, 0);
        assert_eq!(h1.seq, 1);
        assert!((h0.ts - 1.0).abs() < 1e-9);
        assert!((h1.ts - 1.03).abs() < 1e-9);
    }

    #[test]
    #[should_panic]
    fn chunker_rejects_sizes_outside_the_protocol_window() {
        let _ = PcmChunker::with_chunk_ms(10); // spec 3.11: chunks are 20–40 ms
    }

    // ── level for the indicator ────────────────────────────────────────────

    #[test]
    fn level_maps_silence_to_zero_and_full_scale_to_one() {
        assert_eq!(audio_level(&[]), 0.0);
        assert_eq!(audio_level(&[0; 720]), 0.0);

        // Full-scale square wave: RMS ≈ 1 → 0 dBFS → level ≈ 1.
        let loud: Vec<i16> = (0..720)
            .map(|i| if i % 2 == 0 { 32767 } else { -32768 })
            .collect();
        let level = audio_level(&loud);
        assert!((level - 1.0).abs() < 0.01, "{level}");

        // ≈ −20 dBFS: amplitude 0.1 → level (−20 + 50) / 50 = 0.6.
        let quiet: Vec<i16> = (0..720).map(|i| if i % 2 == 0 { 3277 } else { -3277 }).collect();
        let level = audio_level(&quiet);
        assert!((level - 0.6).abs() < 0.01, "{level}");
    }
}