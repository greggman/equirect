use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    mpsc::Receiver,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crate::vprintln;

use crate::ui::control_bar::SPEEDS;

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

    /// Fill `output` (interleaved) with time-stretched audio from `rx`.
    fn fill(&mut self, output: &mut [f32], rx: &Receiver<f32>, speed: f32) {
        // Pull from rx up to a bounded lookahead (~4 frames) so in_buf
        // doesn't grow unboundedly as the decoder feeds at 1× rate.
        let target = 4 * self.frame_sz * self.ch;
        while self.in_buf.len() < target {
            match rx.try_recv() {
                Ok(s)  => self.in_buf.push_back(s),
                Err(_) => break,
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

    fn fill(&mut self, output: &mut [f32], rx: &Receiver<f32>) {
        let ch = self.ch;
        let frames_out = output.len() / ch;
        for i in 0..frames_out {
            let i0   = self.pos as usize;
            let i1   = i0 + 1;
            let frac = (self.pos - i0 as f64) as f32;
            while self.buf.len() < (i1 + 1) * ch {
                for _ in 0..ch { self.buf.push_back(rx.try_recv().unwrap_or(0.0)); }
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
    /// Start audio playback.  `rx` receives float32 interleaved PCM samples.
    /// `flush_gen` is incremented on every seek so stale buffered audio is
    /// discarded immediately.
    pub fn start(
        rx: Receiver<f32>,
        sample_rate: u32,
        channels: u16,
        paused: Arc<AtomicBool>,
        speed_index: Arc<AtomicU32>,
        flush_gen: Arc<AtomicU64>,
        audio_started: Arc<AtomicBool>,
        current_pts_us: Arc<AtomicU64>,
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

        let mut last_flush = flush_gen.load(Ordering::Relaxed);
        let mut last_idx   = 0_usize;
        let mut ola        = Ola::new(channels as usize);
        let mut linear     = LinearResampler::new(file_sr, device_sr, channels as usize);

        // A/V sync tracking (frames = per-channel sample count).
        let ch            = channels as usize;
        let out_ch        = device_ch as usize;
        let mixer         = ChannelMixer::new(ch, out_ch);
        let mut file_buf: Vec<f32> = Vec::new(); // file's channels, before mixing
        let log_interval  = device_sr as u64 * 5; // log every 5 s of playback
        let mut frames_played: u64  = 0;
        let mut next_log_at: u64    = log_interval;
        let mut underruns: u32      = 0;
        let mut first_callback      = true;
        // Absolute video PTS at the time of the last flush, used to compute
        // the true audio clock: audio_pts = audio_clock_origin + frames_played/sr.
        let mut audio_clock_origin: u64 = 0;

        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    // ── seek / unpause flush ─────────────────────────────────
                    let cur = flush_gen.load(Ordering::Relaxed);
                    if cur != last_flush {
                        let mut drained = 0u32;
                        while rx.try_recv().is_ok() { drained += 1; }
                        audio_clock_origin = current_pts_us.load(Ordering::Relaxed);
                        vprintln!("Audio: flush gen={cur} drained={drained} samples ({:.1} ms)  origin={:.3}s",
                            drained as f64 / (ch as f64 * device_sr as f64) * 1000.0,
                            audio_clock_origin as f64 / 1_000_000.0);
                        last_flush = cur;
                        ola.reset();
                        linear.reset();
                        frames_played = 0;
                        next_log_at   = log_interval;
                        underruns     = 0;
                        for s in data.iter_mut() { *s = 0.0; }
                        return;
                    }

                    // ── wait for video first frame ───────────────────────────
                    if !audio_started.load(Ordering::Acquire) {
                        for s in data.iter_mut() { *s = 0.0; }
                        return;
                    }

                    // ── first-callback diagnostics ───────────────────────────
                    if first_callback {
                        first_callback = false;
                        vprintln!(
                            "Audio: cpal buffer = {} samples ({} frames at {device_sr} Hz  {out_ch} ch)",
                            data.len(), data.len() / out_ch,
                        );
                    }

                    // ── pause ────────────────────────────────────────────────
                    // Do NOT drain the channel here; the audio decode thread is
                    // already paused, so the buffer holds the audio we'll need
                    // on unpause.  (Draining caused the thread to race ahead.)
                    if paused.load(Ordering::Relaxed) {
                        for s in data.iter_mut() { *s = 0.0; }
                        return;
                    }

                    let frames = data.len() / out_ch;
                    file_buf.resize(frames * ch, 0.0);

                    let idx = speed_index.load(Ordering::Relaxed) as usize;

                    // Reset OLA when transitioning back to 1×.
                    if idx == 0 && last_idx != 0 { ola.reset(); }
                    // Reset linear resampler when transitioning to slow-motion.
                    if idx != 0 && last_idx == 0 { linear.reset(); }
                    last_idx = idx;

                    if idx == 0 {
                        if device_sr == file_sr {
                            // ── 1× pass-through, rates match ─────────────────
                            let mut underran = false;
                            for s in file_buf.iter_mut() {
                                match rx.try_recv() {
                                    Ok(v)  => *s = v,
                                    Err(_) => { *s = 0.0; underran = true; }
                                }
                            }
                            if underran { underruns += 1; }
                        } else {
                            // ── 1× with sample-rate conversion ───────────────
                            linear.fill(&mut file_buf, &rx);
                        }
                    } else {
                        // ── slow-motion OLA (fold resample ratio into speed) ──
                        let speed = SPEEDS[idx.min(SPEEDS.len() - 1)]
                            * (file_sr as f32 / device_sr as f32);
                        ola.fill(&mut file_buf, &rx, speed);
                    }
                    mixer.mix(&file_buf, data);

                    // ── A/V sync logging (verbose, every 5 s) ────────────────
                    frames_played += frames as u64;
                    if frames_played >= next_log_at {
                        next_log_at += log_interval;
                        let elapsed_us = frames_played * 1_000_000 / device_sr as u64;
                        let audio_pts_us = audio_clock_origin + elapsed_us;
                        let video_pts_us = current_pts_us.load(Ordering::Relaxed);
                        let drift_ms =
                            (video_pts_us as i64 - audio_pts_us as i64) / 1_000;
                        vprintln!(
                            "A/V sync: audio={:.3}s  video={:.3}s  drift={:+}ms  underruns={underruns}",
                            audio_pts_us as f64 / 1_000_000.0,
                            video_pts_us as f64 / 1_000_000.0,
                            drift_ms,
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
}
