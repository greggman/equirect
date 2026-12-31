use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
    mpsc::Receiver,
};
use std::time::Instant;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crate::vprintln;

use crate::ui::control_bar::SPEEDS;

// ── A/V sync ─────────────────────────────────────────────────────────────────

/// The video position at a moment in time, and how fast it advances.
#[derive(Clone, Copy)]
struct VideoClock {
    pts_us: i64,
    start:  Instant,
    speed:  f32,
}

impl VideoClock {
    fn now_us(&self) -> i64 {
        self.pts_us + (self.start.elapsed().as_micros() as f64 * self.speed as f64) as i64
    }
}

#[derive(Default)]
struct SeekState {
    /// Goes up with every seek.  Audio from before the latest seek is discarded.
    generation: u64,
    /// Where the audio decoder must seek to, until it picks that up.
    target_us:  Option<u64>,
}

/// How the video thread, which is in charge of timing, controls the audio.
#[derive(Default)]
pub struct AudioSync {
    seek:  Mutex<SeekState>,
    clock: Mutex<Option<VideoClock>>,
}

impl AudioSync {
    /// Play audio from `target_us` on, once the clock is running.
    pub fn seek(&self, target_us: u64) {
        let mut seek = self.seek.lock().unwrap();
        seek.generation += 1;
        seek.target_us = Some(target_us);
    }

    /// The video is at `pts_us` now and advancing: play the audio that belongs to it.
    pub fn start_clock(&self, pts_us: i64, speed: f32) {
        *self.clock.lock().unwrap() = Some(VideoClock { pts_us, start: Instant::now(), speed });
    }

    /// The video isn't advancing: be silent.
    pub fn stop_clock(&self) {
        *self.clock.lock().unwrap() = None;
    }

    /// For the audio decoder: the seek to do, if any, as (generation, target).
    pub fn take_seek(&self) -> Option<(u64, u64)> {
        let mut seek = self.seek.lock().unwrap();
        seek.target_us.take().map(|target| (seek.generation, target))
    }
}

/// Decoded audio on its way to the output.
pub struct AudioChunk {
    pub generation: u64,
    pub pts_us:     i64,
    /// Interleaved, in the file's channel count.
    pub samples:    Vec<f32>,
}

/// Reads samples from the audio decoder, keeping track of their timestamps.
struct AudioSource {
    rx:         Receiver<AudioChunk>,
    rate:       u32,
    ch:         usize,
    generation: u64,
    chunk:      Option<AudioChunk>,
    offset:     usize, // samples already taken from `chunk`
}

impl AudioSource {
    fn new(rx: Receiver<AudioChunk>, rate: u32, ch: usize) -> Self {
        Self { rx, rate, ch, generation: 0, chunk: None, offset: 0 }
    }

    /// The chunk to read from next, skipping any from before the latest seek.
    fn current(&mut self) -> Option<&AudioChunk> {
        while !self.chunk.as_ref()
            .is_some_and(|c| c.generation >= self.generation && self.offset < c.samples.len())
        {
            self.offset = 0;
            self.chunk = self.rx.try_recv().ok();
            self.chunk.as_ref()?;
        }
        self.chunk.as_ref()
    }

    fn next(&mut self) -> Option<f32> {
        self.current()?;
        let sample = self.chunk.as_ref()?.samples[self.offset];
        self.offset += 1;
        Some(sample)
    }

    /// Timestamp of the next sample, or `None` if none has been decoded yet.
    fn position_us(&mut self) -> Option<i64> {
        let pts_us = self.current()?.pts_us;
        Some(pts_us + (self.offset / self.ch) as i64 * 1_000_000 / self.rate as i64)
    }

    /// Discard decoded audio from before `target_us`.
    fn skip_to(&mut self, target_us: i64) {
        while let Some(position) = self.position_us() {
            let frames = (target_us - position) * self.rate as i64 / 1_000_000;
            if frames <= 0 { break; }
            let left = self.chunk.as_ref().map_or(0, |c| c.samples.len() - self.offset);
            self.offset += left.min((frames as usize).saturating_mul(self.ch));
        }
    }
}

// ── OLA time-stretcher ────────────────────────────────────────────────────────

/// Overlap-Add time-scale modifier.
///
/// Slows audio without pitch-shifting by using a shorter analysis hop (H_a)
/// than the synthesis hop (H_s):
///
///   H_a = H_s × speed   (< H_s for slowdown)
///
/// A Hann window applied at 50 % overlap gives clean crossfades.
/// Only handles slowdown (speed ≤ 1); 1× speed bypasses this entirely.
struct Ola {
    ch:       usize,       // interleaved channel count
    frame_sz: usize,       // analysis window in per-channel samples  (2048)
    hop_out:  usize,       // synthesis hop  = frame_sz / 2           (1024)
    window:   Vec<f32>,    // Hann window [frame_sz]

    in_buf:  VecDeque<f32>, // raw interleaved input (fed from rx)
    in_pos:  f64,           // fractional per-channel read position within in_buf

    overlap:    Vec<f32>, // windowed second half of previous frame [hop_out × ch]
    out_buf:    Vec<f32>, // current output chunk ready to consume  [hop_out × ch]
    out_cursor: usize,    // samples already consumed from out_buf
}

impl Ola {
    fn new(ch: usize) -> Self {
        const FRAME: usize = 2048;
        let hop = FRAME / 2;
        let window: Vec<f32> = (0..FRAME)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FRAME - 1) as f32).cos()))
            .collect();
        Self {
            ch,
            frame_sz: FRAME,
            hop_out:  hop,
            window,
            in_buf:    VecDeque::new(),
            in_pos:    0.0,
            overlap:   vec![0.0; hop * ch],
            out_buf:   vec![0.0; hop * ch],
            out_cursor: hop, // start exhausted so first fill() triggers a frame
        }
    }

    /// Discard all state — called on seek or when returning to 1× speed.
    fn reset(&mut self) {
        self.in_buf.clear();
        self.in_pos = 0.0;
        self.overlap.fill(0.0);
        self.out_buf.fill(0.0);
        self.out_cursor = self.hop_out;
    }

    /// Compute one output chunk (hop_out × ch samples).
    fn process_frame(&mut self, speed: f32) {
        let ch       = self.ch;
        let frame_sz = self.frame_sz;
        let hop_out  = self.hop_out;
        let base     = self.in_pos as usize;

        if self.in_buf.len() < (base + frame_sz) * ch {
            // Underrun: output silence, don't advance.
            self.out_buf.fill(0.0);
            self.out_cursor = 0;
            return;
        }

        // Window the input frame and overlap-add in one pass.
        // First half  → out_buf (OLA with previous overlap tail).
        // Second half → new overlap tail for next frame.
        for i in 0..frame_sz {
            let w = self.window[i];
            for c in 0..ch {
                let s = self.in_buf[(base + i) * ch + c] * w;
                if i < hop_out {
                    self.out_buf[i * ch + c] = s + self.overlap[i * ch + c];
                } else {
                    self.overlap[(i - hop_out) * ch + c] = s;
                }
            }
        }
        self.out_cursor = 0;

        // Advance fractional input position by H_a = hop_out × speed.
        self.in_pos += hop_out as f64 * speed as f64;

        // Drop fully-consumed samples from the front of in_buf.
        let drop_frames  = self.in_pos as usize;
        let drop_samples = drop_frames * ch;
        if drop_samples <= self.in_buf.len() {
            self.in_buf.drain(..drop_samples);
            self.in_pos -= drop_frames as f64;
        }
    }

    /// Input frames taken from the source but not played yet.
    fn buffered(&self) -> f64 {
        self.in_buf.len() as f64 / self.ch as f64 - self.in_pos
    }

    /// Fill `output` (interleaved) with time-stretched audio from `source`.
    fn fill(&mut self, output: &mut [f32], source: &mut AudioSource, speed: f32) {
        // Pull from source up to a bounded lookahead (~4 frames) so in_buf
        // doesn't grow unboundedly as the decoder feeds at 1× rate.
        let target = 4 * self.frame_sz * self.ch;
        while self.in_buf.len() < target {
            match source.next() {
                Some(s) => self.in_buf.push_back(s),
                None    => break,
            }
        }

        let mut pos = 0;
        while pos < output.len() {
            if self.out_cursor >= self.hop_out * self.ch {
                self.process_frame(speed);
            }
            let avail = (self.hop_out * self.ch) - self.out_cursor;
            let n     = avail.min(output.len() - pos);
            output[pos..pos + n]
                .copy_from_slice(&self.out_buf[self.out_cursor..self.out_cursor + n]);
            pos            += n;
            self.out_cursor += n;
        }
    }
}

// ── Linear resampler ─────────────────────────────────────────────────────────

/// Simple linear-interpolation resampler for 1× playback when the file sample
/// rate differs from the device rate.  Sounds transparent for small ratios.
struct LinearResampler {
    ratio: f64,          // file_sr / device_sr  (step in input per output sample)
    pos:   f64,          // fractional read position within buf (in frames)
    buf:   VecDeque<f32>, // interleaved input frames
    ch:    usize,
}

impl LinearResampler {
    fn new(file_sr: u32, device_sr: u32, ch: usize) -> Self {
        Self { ratio: file_sr as f64 / device_sr as f64, pos: 0.0, buf: VecDeque::new(), ch }
    }

    fn reset(&mut self) { self.buf.clear(); self.pos = 0.0; }

    /// Input frames taken from the source but not played yet.
    fn buffered(&self) -> f64 { self.buf.len() as f64 / self.ch as f64 - self.pos }

    fn fill(&mut self, output: &mut [f32], source: &mut AudioSource) {
        let ch = self.ch;
        let frames_out = output.len() / ch;
        for i in 0..frames_out {
            let i0   = self.pos as usize;
            let i1   = i0 + 1;
            let frac = (self.pos - i0 as f64) as f32;
            while self.buf.len() < (i1 + 1) * ch {
                for _ in 0..ch { self.buf.push_back(source.next().unwrap_or(0.0)); }
            }
            for c in 0..ch {
                let s0 = self.buf[i0 * ch + c];
                let s1 = self.buf[i1 * ch + c];
                output[i * ch + c] = s0 + (s1 - s0) * frac;
            }
            self.pos += self.ratio;
        }
        let drain = self.pos as usize;
        if drain > 0 && drain * ch <= self.buf.len() {
            self.buf.drain(..drain * ch);
            self.pos -= drain as f64;
        }
    }
}

// ── Channel mixer ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Speaker { Left, Right, Center, Lfe, BackLeft, BackRight, BackCenter, SideLeft, SideRight }

/// Speakers in Windows' standard order for a channel count.
fn speakers(channels: usize) -> &'static [Speaker] {
    use Speaker::*;
    match channels {
        1 => &[Center],
        2 => &[Left, Right],
        3 => &[Left, Right, Center],
        4 => &[Left, Right, BackLeft, BackRight],
        5 => &[Left, Right, Center, BackLeft, BackRight],
        6 => &[Left, Right, Center, Lfe, BackLeft, BackRight],
        7 => &[Left, Right, Center, Lfe, BackCenter, SideLeft, SideRight],
        _ => &[Left, Right, Center, Lfe, BackLeft, BackRight, SideLeft, SideRight],
    }
}

/// Converts interleaved audio from the file's channel count to the device's.
/// Devices usually accept only their own channel count.
struct ChannelMixer {
    ch_in:  usize,
    ch_out: usize,
    /// `gains[out * ch_in + in]`
    gains:  Vec<f32>,
}

impl ChannelMixer {
    fn new(ch_in: usize, ch_out: usize) -> Self {
        let mut gains = vec![0.0; ch_in * ch_out];
        if ch_in == ch_out {
            for c in 0..ch_in { gains[c * ch_in + c] = 1.0; }
            return Self { ch_in, ch_out, gains };
        }

        let outs = speakers(ch_out);
        let find = |s| outs.iter().take(ch_out).position(|&o| o == s);
        for (i, &speaker) in speakers(ch_in).iter().take(ch_in).enumerate() {
            use Speaker::*;
            if let Some(o) = find(speaker) {
                gains[o * ch_in + i] = 1.0;
                continue;
            }
            // The device lacks this speaker: play it from the front ones.
            let (left, right) = match speaker {
                Left  | BackLeft  | SideLeft  => (1.0, 0.0),
                Right | BackRight | SideRight => (0.0, 1.0),
                Center | BackCenter           => (1.0, 1.0),
                Lfe                           => continue, // normal to drop when downmixing
            };
            // -3 dB for what moves, except mono, which would just get quieter.
            let gain = if ch_in == 1 { 1.0 } else { std::f32::consts::FRAC_1_SQRT_2 };
            match (find(Left), find(Right)) {
                (Some(l), Some(r)) => {
                    gains[l * ch_in + i] += left  * gain;
                    gains[r * ch_in + i] += right * gain;
                }
                _ => gains[i] += (left + right) * 0.5 * gain, // mono device
            }
        }

        // Scale everything down equally so no output can clip.
        let peak = gains.chunks(ch_in).map(|row| row.iter().sum::<f32>()).fold(1.0, f32::max);
        for g in &mut gains { *g /= peak; }
        Self { ch_in, ch_out, gains }
    }

    fn mix(&self, input: &[f32], output: &mut [f32]) {
        for (i, o) in input.chunks_exact(self.ch_in).zip(output.chunks_exact_mut(self.ch_out)) {
            for (row, s) in self.gains.chunks_exact(self.ch_in).zip(o) {
                *s = row.iter().zip(i).map(|(g, v)| g * v).sum();
            }
        }
    }
}

// ── AudioPlayer ───────────────────────────────────────────────────────────────

pub struct AudioPlayer {
    _stream: cpal::Stream,
}

impl AudioPlayer {
    /// Start audio playback, following the clock in `sync`.
    pub fn start(
        rx: Receiver<AudioChunk>,
        sample_rate: u32,
        channels: u16,
        paused: Arc<AtomicBool>,
        speed_index: Arc<AtomicU32>,
        sync: Arc<AudioSync>,
    ) -> Option<Self> {
        let host   = cpal::default_host();
        let device = host.default_output_device()?;
        let device_name = device.name().unwrap_or_else(|_| "unknown".into());

        // Use the device's preferred sample rate.  If the file rate differs,
        // fold the ratio into the OLA speed so pitch and timing stay correct.
        let (device_sr, device_ch) = device.default_output_config()
            .map(|c| (c.sample_rate().0, c.channels()))
            .unwrap_or((sample_rate, channels));
        let file_sr = sample_rate;

        vprintln!(
            "Audio: device=\"{device_name}\"  file={file_sr} Hz  device={device_sr} Hz  channels={channels}→{device_ch}"
        );
        if device_sr != file_sr {
            vprintln!(
                "Audio: sample-rate mismatch — resampling ratio {:.6}",
                file_sr as f64 / device_sr as f64
            );
        }

        let config = cpal::StreamConfig {
            channels: device_ch,
            sample_rate: cpal::SampleRate(device_sr),
            buffer_size: cpal::BufferSize::Default,
        };

        let mut last_idx   = 0_usize;
        let mut ola        = Ola::new(channels as usize);
        let mut linear     = LinearResampler::new(file_sr, device_sr, channels as usize);

        let ch            = channels as usize;
        let out_ch        = device_ch as usize;
        let mixer         = ChannelMixer::new(ch, out_ch);
        let mut file_buf: Vec<f32> = Vec::new(); // file's channels, before mixing
        let mut source    = AudioSource::new(rx, file_sr, ch);
        let mut synced_to: Option<Instant> = None; // start of the clock last lined up with
        let mut aligning  = false;
        let log_interval  = device_sr as u64 * 5; // log every 5 s of playback
        let mut frames_played: u64  = 0;
        let mut next_log_at: u64    = log_interval;
        let mut underruns: u32      = 0;
        let mut first_callback      = true;

        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    // Silent while paused, seeking, or waiting for the first frame.
                    // Buffered audio is kept, as it's needed again after a pause.
                    let clock = *sync.clock.lock().unwrap();
                    let Some(clock) = clock.filter(|_| !paused.load(Ordering::Relaxed)) else {
                        data.fill(0.0);
                        return;
                    };

                    // ── first-callback diagnostics ───────────────────────────
                    if first_callback {
                        first_callback = false;
                        vprintln!(
                            "Audio: cpal buffer = {} samples ({} frames at {device_sr} Hz  {out_ch} ch)",
                            data.len(), data.len() / out_ch,
                        );
                    }

                    let frames = data.len() / out_ch;
                    file_buf.resize(frames * ch, 0.0);

                    let idx = speed_index.load(Ordering::Relaxed) as usize;

                    // Reset OLA when transitioning back to 1×.
                    if idx == 0 && last_idx != 0 { ola.reset(); }
                    // Reset linear resampler when transitioning to slow-motion.
                    if idx != 0 && last_idx == 0 { linear.reset(); }
                    last_idx = idx;

                    // ── line the audio up with the video ─────────────────────
                    let generation = sync.seek.lock().unwrap().generation;
                    if generation != source.generation {
                        source.generation = generation;
                        ola.reset();
                        linear.reset();
                    }
                    let video_us = clock.now_us();
                    let buffered = if idx == 0 { linear.buffered() } else { ola.buffered() };
                    let ahead_us = source.position_us().map(|position| {
                        position - (buffered * 1e6 / file_sr as f64) as i64 - video_us
                    });
                    // Be strict when the video (re)starts.  Later, only fix clear errors
                    // such as after running out of data, since fixing them is audible.
                    let new_clock = synced_to != Some(clock.start);
                    let limit_us  = if new_clock { 15_000 } else { 100_000 };
                    if ahead_us.map_or(new_clock, |ahead| ahead.abs() > limit_us) {
                        aligning = true;
                    }
                    synced_to = Some(clock.start);
                    if aligning {
                        ola.reset();
                        linear.reset();
                        source.skip_to(video_us);
                        // If the audio is still ahead, or not there yet, wait for it.
                        let half_buffer_us = frames as i64 * 500_000 / device_sr as i64;
                        let ready = source.position_us()
                            .is_some_and(|position| position - video_us <= half_buffer_us);
                        if !ready {
                            data.fill(0.0);
                            return;
                        }
                        aligning = false;
                        vprintln!("Audio: lined up with video at {:.3}s (was {} ms ahead)",
                            video_us as f64 / 1e6,
                            ahead_us.map_or("?".into(), |a| (a / 1000).to_string()));
                    }

                    if idx == 0 {
                        if device_sr == file_sr {
                            // ── 1× pass-through, rates match ─────────────────
                            let mut underran = false;
                            for s in file_buf.iter_mut() {
                                match source.next() {
                                    Some(v) => *s = v,
                                    None    => { *s = 0.0; underran = true; }
                                }
                            }
                            if underran { underruns += 1; }
                        } else {
                            // ── 1× with sample-rate conversion ───────────────
                            linear.fill(&mut file_buf, &mut source);
                        }
                    } else {
                        // ── slow-motion OLA (fold resample ratio into speed) ──
                        let speed = SPEEDS[idx.min(SPEEDS.len() - 1)]
                            * (file_sr as f32 / device_sr as f32);
                        ola.fill(&mut file_buf, &mut source, speed);
                    }
                    mixer.mix(&file_buf, data);

                    // ── A/V sync logging (verbose, every 5 s) ────────────────
                    frames_played += frames as u64;
                    if frames_played >= next_log_at {
                        next_log_at += log_interval;
                        vprintln!(
                            "A/V sync: video={:.3}s  audio ahead={}  underruns={underruns}",
                            video_us as f64 / 1e6,
                            ahead_us.map_or("no audio".into(), |a| format!("{:+}ms", a / 1000)),
                        );
                        underruns = 0;
                    }
                },
                |err| eprintln!("Audio stream error: {err}"),
                None,
            );

        let stream = match stream {
            Ok(s)  => s,
            Err(e) => { eprintln!("Audio: build_output_stream failed: {e}"); return None; }
        };

        if let Err(e) = stream.play() {
            eprintln!("Audio: play() failed: {e}");
            return None;
        }
        Some(Self { _stream: stream })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(ch_out: usize, input: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0; ch_out];
        ChannelMixer::new(input.len(), ch_out).mix(input, &mut out);
        out
    }

    #[test]
    fn mono_plays_from_both_sides_at_full_volume() {
        assert_eq!(mix(2, &[0.5]), [0.5, 0.5]);
    }

    #[test]
    fn matching_layouts_are_untouched() {
        assert_eq!(mix(2, &[0.1, 0.2]), [0.1, 0.2]);
        assert_eq!(mix(6, &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]), [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
    }

    #[test]
    fn stereo_uses_the_front_speakers_of_surround_devices() {
        assert_eq!(mix(8, &[0.1, 0.2]), [0.1, 0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn surround_downmix_keeps_sides_apart_and_never_clips() {
        let left = mix(2, &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        assert!(left[0] > 0.5 && left[1] == 0.0);
        let center = mix(2, &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        assert!(center[0] > 0.2 && center[0] == center[1]);
        for ch_in in 1..=8 {
            for ch_out in 1..=8 {
                let out = mix(ch_out, &vec![1.0; ch_in]);
                assert!(out.iter().all(|&s| s <= 1.0001), "{ch_in}→{ch_out}: {out:?}");
            }
        }
    }

    fn source(chunks: &[(u64, i64, &[f32])]) -> AudioSource {
        let (tx, rx) = std::sync::mpsc::channel();
        for &(generation, pts_us, samples) in chunks {
            tx.send(AudioChunk { generation, pts_us, samples: samples.to_vec() }).unwrap();
        }
        AudioSource::new(rx, 1000, 2) // 1 frame = 1 ms = 2 samples
    }

    #[test]
    fn audio_from_before_a_seek_is_discarded() {
        let mut s = source(&[(0, 0, &[1.0; 4]), (0, 2_000, &[1.0; 4]), (1, 50_000, &[2.0; 4])]);
        assert_eq!(s.next(), Some(1.0));
        s.generation = 1;
        assert_eq!(s.position_us(), Some(50_000));
        assert_eq!(s.next(), Some(2.0));
    }

    #[test]
    fn skipping_crosses_chunks_and_stops_on_time() {
        let mut s = source(&[(0, 0, &[1.0; 4]), (0, 2_000, &[2.0, 3.0, 4.0, 5.0])]);
        s.skip_to(3_000);
        assert_eq!(s.position_us(), Some(3_000));
        assert_eq!((s.next(), s.next(), s.next()), (Some(4.0), Some(5.0), None));
        s.skip_to(9_000); // nothing left: must not hang
        assert_eq!(s.position_us(), None);
    }
}
