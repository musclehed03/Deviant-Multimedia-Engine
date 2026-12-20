//! Streaming sample-rate conversion over rubato's async sinc resampler.
//!
//! This is the streaming path: interleaved PCM blocks in, interleaved
//! blocks out, arbitrary host block sizes. The filter runs in f64,
//! matching [`crate::dsp`] precision. For complete offline clips the
//! old linear [`crate::decode::resample`] helper still exists, but new
//! streaming code must use this module: the offline helper has no
//! antialias filter.
//!
//! Quality parameters (Build 4): 256-tap windowed sinc,
//! [`WindowFunction::BlackmanHarris2`] window, automatic cutoff derived
//! from the tap count and window (about 0.947 of Nyquist when
//! upsampling, scaled below the output Nyquist when downsampling),
//! oversampling factor 256, cubic interpolation between sinc points.
//! CPU is secondary to quality for this engine, but the combination
//! stays realtime on a Surface Pro 7: at two channels the combined-sinc
//! optimisation keeps the per-sample cost near one 256-tap dot product
//! per channel, with SIMD (SSE/AVX on x86_64, NEON on aarch64) where
//! the platform offers it.
//!
//! Honesty rules, same as the DSP layer:
//!
//! - Identity (`input_rate == output_rate`) is bit-transparent
//!   passthrough with no arithmetic: output bytes equal input bytes.
//! - Non-finite input samples are silenced to zero before they can
//!   reach filter state, so one bad sample cannot poison the stream.
//! - [`StreamingResampler::latency_frames`] reports the algorithmic
//!   delay in output frames; hosts need it for sync and controls.
//!
//! The delivered stream is sample-aligned from frame zero: the
//! filter's startup transient (exactly [`StreamingResampler::latency_frames`]
//! frames) is dropped up front, so total output after
//! [`StreamingResampler::flush`] lands on the exact converted length
//! with the tail intact.
//!
//! Lifecycle: feed arbitrary blocks with [`StreamingResampler::process_block`],
//! call [`StreamingResampler::flush`] at end of stream to emit the
//! filter tail, and [`StreamingResampler::reset`] for a clean state
//! before the next track (reset restores the constructed rates).
//! [`StreamingResampler::set_rates`] changes the conversion ratio on
//! the fly with a ramped transition for small (tempo-like) changes;
//! large changes rebuild the filter. Callers should flush before a
//! large change; small tempo changes keep any sub-chunk remainder,
//! which is reinterpreted at the new ratio.

use std::collections::VecDeque;

use rubato::{
    audioadapter_buffers::direct::InterleavedSlice, Async, FixedAsync, Indexing, Resampler,
    SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

/// Sinc filter length in taps. 256 with a BlackmanHarris2 window puts
/// the stopband floor well below the -80 dBFS the Build 4 tests
/// require, at a realtime cost on a Surface Pro 7.
pub const SINC_LEN: usize = 256;
/// Intermediate sinc points per input sample. Higher values lower the
/// interpolation artefact floor at the cost of table memory, not CPU.
pub const OVERSAMPLING_FACTOR: usize = 256;
/// Window applied to the sinc. The squared Blackman-Harris window has
/// the deepest sidelobe suppression of the available choices, which is
/// what sets the achievable alias/image attenuation.
pub const WINDOW: WindowFunction = WindowFunction::BlackmanHarris2;
/// Fixed input-chunk size in frames presented to the inner resampler.
/// Host blocks of any size are buffered to/from this chunking, so
/// block-size choices never change output samples.
const CHUNK_FRAMES: usize = 1024;
/// Ratio adjustment headroom around the constructed ratio. Covers the
/// 0.5..2.0 tempo range with margin; larger jumps rebuild the filter.
const MAX_RELATIVE_RATIO: f64 = 4.0;
/// Sample-rate bounds, matching the engine output [`crate::output::Format`].
const MIN_RATE: u32 = 8_000;
const MAX_RATE: u32 = 384_000;
/// Largest block accepted per call in samples, matching the feed path cap.
const MAX_SAMPLES: usize = 16_777_216;

fn sinc_params() -> SincInterpolationParameters {
    SincInterpolationParameters::new(SINC_LEN, WINDOW)
        .oversampling_factor(OVERSAMPLING_FACTOR)
        .interpolation(SincInterpolationType::Cubic)
}

fn check_rates(input_rate: u32, output_rate: u32) -> Result<(), String> {
    if !(MIN_RATE..=MAX_RATE).contains(&input_rate) || !(MIN_RATE..=MAX_RATE).contains(&output_rate)
    {
        return Err(format!(
            "resample rates must be {MIN_RATE}..{MAX_RATE} Hz, got {input_rate} -> {output_rate}"
        ));
    }
    Ok(())
}

fn build_inner(input_rate: u32, output_rate: u32, channels: usize) -> Result<Async<f64>, String> {
    let ratio = output_rate as f64 / input_rate as f64;
    Async::<f64>::new_sinc(
        ratio,
        MAX_RELATIVE_RATIO,
        &sinc_params(),
        CHUNK_FRAMES,
        channels,
        FixedAsync::Input,
    )
    .map_err(|e| format!("resampler construction failed: {e}"))
}

#[inline]
fn sanitize(x: f64) -> f64 {
    if x.is_finite() && !x.is_subnormal() {
        x
    } else {
        0.0
    }
}

/// Streaming async-sinc resampler for interleaved f32 PCM.
///
/// See the module docs for quality parameters and honesty rules.
pub struct StreamingResampler {
    input_rate: u32,
    output_rate: u32,
    orig_input_rate: u32,
    orig_output_rate: u32,
    channels: usize,
    inner: Option<Async<f64>>,
    /// Buffered input (interleaved f64, sanitised) below one chunk.
    pending: VecDeque<f64>,
    total_in_frames: u64,
    /// Delivered (post-trim) output frames so far.
    total_out_frames: u64,
    /// Startup-transient frames still to drop so the delivered stream
    /// is sample-aligned from frame zero. Initialised to the filter
    /// delay on construction/reset; the compensated delay stays
    /// queryable via [`StreamingResampler::latency_frames`].
    trim_remaining: usize,
}

impl StreamingResampler {
    /// Construct for (`input_rate`, `output_rate`, `channels`).
    /// Rates must be 8-384 kHz, channels 1-2. Equal rates build the
    /// bit-transparent identity path (no filter allocated).
    pub fn new(input_rate: u32, output_rate: u32, channels: usize) -> Result<Self, String> {
        check_rates(input_rate, output_rate)?;
        if !(1..=2).contains(&channels) {
            return Err(format!("resample channels must be 1 or 2, got {channels}"));
        }
        let inner = if input_rate == output_rate {
            None
        } else {
            Some(build_inner(input_rate, output_rate, channels)?)
        };
        let trim_remaining = inner.as_ref().map_or(0, |r| r.output_delay());
        Ok(Self {
            input_rate,
            output_rate,
            orig_input_rate: input_rate,
            orig_output_rate: output_rate,
            channels,
            inner,
            pending: VecDeque::new(),
            total_in_frames: 0,
            total_out_frames: 0,
            trim_remaining,
        })
    }

    /// True only for a real (non-identity) conversion.
    pub fn is_active(&self) -> bool {
        self.inner.is_some() && self.input_rate != self.output_rate
    }

    /// Current input rate in Hz.
    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    /// Current output rate in Hz.
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Channel count this instance was built for.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Algorithmic latency in output frames: how far an input event is
    /// delayed before it appears in the output. Zero for identity.
    /// Hosts need this for sync and controls.
    pub fn latency_frames(&self) -> usize {
        self.inner.as_ref().map_or(0, |r| r.output_delay())
    }

    /// Current conversion ratio (output / input). 1.0 for identity.
    pub fn ratio(&self) -> f64 {
        if self.input_rate == self.output_rate {
            1.0
        } else {
            self.output_rate as f64 / self.input_rate as f64
        }
    }

    /// Change the conversion rates on the fly (tempo execution hook).
    /// Small changes ramp the ratio inside the next chunk so there is
    /// no click; changes outside the adjustment headroom rebuild the
    /// filter from a clean state. Output stays bounded and finite in
    /// both cases. Flush before large changes for exact continuity;
    /// any sub-chunk remainder is reinterpreted at the new ratio.
    /// Switching to equal rates parks the filter and passes audio
    /// through; switching back rebuilds it.
    pub fn set_rates(&mut self, input_rate: u32, output_rate: u32) -> Result<(), String> {
        check_rates(input_rate, output_rate)?;
        if input_rate == self.input_rate && output_rate == self.output_rate {
            return Ok(());
        }
        self.input_rate = input_rate;
        self.output_rate = output_rate;
        if input_rate == output_rate {
            self.inner = None;
            self.trim_remaining = 0;
            return Ok(());
        }
        let ratio = output_rate as f64 / input_rate as f64;
        match self.inner.as_mut() {
            Some(inner) => {
                if inner
                    .as_adjustable()
                    .expect("async resampler is adjustable")
                    .set_resample_ratio(ratio, true)
                    .is_err()
                {
                    // Outside the ramp headroom: a clean filter at the
                    // new ratio is the honest fallback (no NaN, no
                    // unbounded state).
                    self.inner = Some(build_inner(input_rate, output_rate, self.channels)?);
                }
            }
            None => {
                self.inner = Some(build_inner(input_rate, output_rate, self.channels)?);
            }
        }
        // Retargeted before any audio flowed: align to the new filter
        // like a fresh stream. Mid-stream changes keep continuity
        // instead (flush first for exact alignment on large jumps).
        if self.total_in_frames == 0 && self.total_out_frames == 0 {
            self.trim_remaining = self.inner.as_ref().map_or(0, |r| r.output_delay());
        }
        Ok(())
    }

    /// Push one host block through the converter and return the output
    /// frames available so far (possibly empty for small blocks: input
    /// below one chunk stays buffered). Identity returns a
    /// bit-identical copy. Output is always finite.
    pub fn process_block(&mut self, input: &[f32]) -> Result<Vec<f32>, String> {
        if self.channels == 0 || !input.len().is_multiple_of(self.channels) {
            return Err("resample input length must be a whole number of frames".into());
        }
        if input.len() > MAX_SAMPLES {
            return Err("resample input exceeds 16M samples".into());
        }
        let Some(inner) = self.inner.as_mut() else {
            // Identity: no arithmetic, exact copy.
            return Ok(input.to_vec());
        };
        for &s in input {
            self.pending.push_back(sanitize(f64::from(s)));
        }
        self.total_in_frames += (input.len() / self.channels) as u64;
        let mut out_f64 = Vec::new();
        while self.pending.len() / self.channels >= inner.input_frames_next() {
            let frames = inner.input_frames_next();
            let out_frames = inner.output_frames_next();
            let chunk: Vec<f64> = self.pending.drain(..frames * self.channels).collect();
            let mut produced = vec![0.0f64; out_frames * self.channels];
            let adapter_in =
                InterleavedSlice::new(&chunk, self.channels, frames).map_err(|e| e.to_string())?;
            let mut adapter_out =
                InterleavedSlice::new_mut(&mut produced, self.channels, out_frames)
                    .map_err(|e| e.to_string())?;
            inner
                .process_into_buffer(&adapter_in, &mut adapter_out, None)
                .map_err(|e| e.to_string())?;
            out_f64.extend_from_slice(&produced);
        }
        // Drop the startup transient so the delivered stream is
        // sample-aligned from frame zero; the compensated delay stays
        // queryable via latency_frames().
        let trim = self.trim_remaining.min(out_f64.len() / self.channels);
        if trim > 0 {
            out_f64.drain(..trim * self.channels);
            self.trim_remaining -= trim;
        }
        self.total_out_frames += (out_f64.len() / self.channels) as u64;
        Ok(out_f64.into_iter().map(|x| sanitize(x) as f32).collect())
    }

    /// End-of-stream drain: emit the buffered remainder plus the
    /// filter tail, so endings are not truncated. Total output after
    /// flush lands within a frame or two of the exact ratio length.
    /// Identity returns empty (nothing is ever buffered). After a
    /// flush, further input continues after the pumped zeros; call
    /// [`StreamingResampler::reset`] before reusing the instance for a
    /// new track.
    pub fn flush(&mut self) -> Result<Vec<f32>, String> {
        if self.inner.is_none() {
            return Ok(Vec::new());
        }
        let ratio = self.ratio();
        let total_in = self.total_in_frames;
        let channels = self.channels;
        let inner = self.inner.as_mut().expect("checked above");
        let mut raw = Vec::new();
        // Remainder below one chunk, zero-padded inside the resampler.
        if !self.pending.is_empty() {
            let need = inner.input_frames_next();
            let have_frames = self.pending.len() / channels;
            let out_frames = inner.output_frames_next();
            let mut chunk = vec![0.0f64; need * channels];
            let pending: Vec<f64> = self.pending.drain(..).collect();
            chunk[..pending.len()].copy_from_slice(&pending);
            let mut produced = vec![0.0f64; out_frames * channels];
            let adapter_in =
                InterleavedSlice::new(&chunk, channels, need).map_err(|e| e.to_string())?;
            let mut adapter_out = InterleavedSlice::new_mut(&mut produced, channels, out_frames)
                .map_err(|e| e.to_string())?;
            let indexing = Indexing::new().partial_len(have_frames);
            inner
                .process_into_buffer(&adapter_in, &mut adapter_out, Some(&indexing))
                .map_err(|e| e.to_string())?;
            raw.extend_from_slice(&produced);
        }
        // Pump silence until the raw output covers the exact converted
        // length plus any startup trim still pending; the tail this
        // releases is the filter state for the real signal, so endings
        // are never truncated.
        let expected = (total_in as f64 * ratio).round() as u64;
        let mut guard = 0usize;
        loop {
            let have_raw = (raw.len() / channels) as u64;
            if self.total_out_frames + have_raw >= expected + self.trim_remaining as u64
                || guard >= 4096
            {
                break;
            }
            guard += 1;
            let need = inner.input_frames_next();
            let out_frames = inner.output_frames_next();
            let chunk = vec![0.0f64; need * channels];
            let mut produced = vec![0.0f64; out_frames * channels];
            let adapter_in =
                InterleavedSlice::new(&chunk, channels, need).map_err(|e| e.to_string())?;
            let mut adapter_out = InterleavedSlice::new_mut(&mut produced, channels, out_frames)
                .map_err(|e| e.to_string())?;
            let indexing = Indexing::new().partial_len(0);
            inner
                .process_into_buffer(&adapter_in, &mut adapter_out, Some(&indexing))
                .map_err(|e| e.to_string())?;
            raw.extend_from_slice(&produced);
        }
        // Drop any startup transient still owed, then keep exactly the
        // converted length (the last pump usually overshoots by part
        // of a chunk).
        let trim = self.trim_remaining.min(raw.len() / channels);
        if trim > 0 {
            raw.drain(..trim * channels);
            self.trim_remaining -= trim;
        }
        let keep =
            (raw.len() / channels).min(expected.saturating_sub(self.total_out_frames) as usize);
        raw.truncate(keep * channels);
        self.total_out_frames += keep as u64;
        Ok(raw.into_iter().map(|x| sanitize(x) as f32).collect())
    }

    /// Clean state for the next track: drop buffered input, clear
    /// filter state and totals, restore the constructed rates. Output
    /// after reset matches a fresh instance sample-for-sample.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.total_in_frames = 0;
        self.total_out_frames = 0;
        self.input_rate = self.orig_input_rate;
        self.output_rate = self.orig_output_rate;
        // The rates were validated at construction, so rebuilding
        // cannot fail; a defensive fallback keeps the old filter
        // rather than silently switching conversion behaviour.
        if self.orig_input_rate == self.orig_output_rate {
            self.inner = None;
        } else {
            match build_inner(self.orig_input_rate, self.orig_output_rate, self.channels) {
                Ok(fresh) => self.inner = Some(fresh),
                Err(_) => {
                    if let Some(inner) = self.inner.as_mut() {
                        inner.reset();
                    }
                }
            }
        }
        self.trim_remaining = self.inner.as_ref().map_or(0, |r| r.output_delay());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn sine(freq: f64, rate: u32, frames: usize, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|n| (amp as f64 * (2.0 * PI * freq * n as f64 / rate as f64).sin()) as f32)
            .collect()
    }

    /// Feed `input` (mono) in `block_frames` chunks, then flush.
    /// Returns process output and flush output separately.
    fn run_chunked(
        rs: &mut StreamingResampler,
        input: &[f32],
        block_frames: &[usize],
    ) -> (Vec<f32>, Vec<f32>) {
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut bi = 0usize;
        while pos < input.len() {
            let take = block_frames[bi % block_frames.len()].min(input.len() - pos);
            out.extend_from_slice(&rs.process_block(&input[pos..pos + take]).unwrap());
            pos += take;
            bi += 1;
        }
        let tail = rs.flush().unwrap();
        (out, tail)
    }

    fn full_output(rs: &mut StreamingResampler, input: &[f32], block_frames: &[usize]) -> Vec<f32> {
        let (mut body, tail) = run_chunked(rs, input, block_frames);
        body.extend_from_slice(&tail);
        body
    }

    /// Peak amplitude of `freq` in `samples` by direct DFT. Exact for
    /// integer-cycle segments (all our measurement segments are whole
    /// seconds of whole-Hz tones, rectangular window, no leakage).
    fn dft_peak(samples: &[f32], rate: u32, freq: f64) -> f64 {
        let w = 2.0 * PI * freq / f64::from(rate);
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (n, &x) in samples.iter().enumerate() {
            let (s, c) = (w * n as f64).sin_cos();
            re += f64::from(x) * c;
            im -= f64::from(x) * s;
        }
        2.0 * (re * re + im * im).sqrt() / samples.len() as f64
    }

    fn dbfs_peak(amp: f64) -> f64 {
        20.0 * amp.max(1e-12).log10()
    }

    fn zero_cross_freq(samples: &[f32], rate: u32) -> f64 {
        let mut crossings = 0usize;
        for w in samples.windows(2) {
            if (w[0] <= 0.0 && w[1] > 0.0) || (w[0] >= 0.0 && w[1] < 0.0) {
                crossings += 1;
            }
        }
        crossings as f64 * f64::from(rate) / (2.0 * samples.len() as f64)
    }

    fn rms(samples: &[f32]) -> f64 {
        (samples
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt()
    }

    #[test]
    fn rejects_bad_construction() {
        assert!(StreamingResampler::new(0, 48000, 1).is_err());
        assert!(StreamingResampler::new(44100, 7000, 1).is_err());
        assert!(StreamingResampler::new(44100, 48000, 0).is_err());
        assert!(StreamingResampler::new(44100, 48000, 3).is_err());
        assert!(StreamingResampler::new(44100, 48000, 2).is_ok());
        assert!(StreamingResampler::new(48000, 48000, 2).is_ok());
    }

    #[test]
    fn identity_is_bit_transparent_block_size_independent() {
        let frames = 5000usize;
        let mut input = sine(1000.0, 48000, frames, 0.5);
        // Distinct second channel plus edge values.
        let mut stereo = Vec::with_capacity(frames * 2);
        for (n, &s) in input.iter().enumerate() {
            stereo.push(s);
            stereo.push(if n % 2 == 0 { 0.25 } else { -0.0 });
        }
        input = stereo;
        // Block sizes are in samples; stereo needs even counts so
        // every block holds whole frames.
        for blocks in [vec![input.len()], vec![2], vec![14, 1026, 2000, 126, 4096]] {
            let mut rs = StreamingResampler::new(48000, 48000, 2).unwrap();
            assert!(!rs.is_active());
            assert_eq!(rs.latency_frames(), 0);
            let mut out = Vec::new();
            let mut pos = 0usize;
            let mut bi = 0usize;
            while pos < input.len() {
                let take = blocks[bi % blocks.len()].min(input.len() - pos);
                out.extend_from_slice(&rs.process_block(&input[pos..pos + take]).unwrap());
                pos += take;
                bi += 1;
            }
            assert_eq!(out, input);
            assert!(rs.flush().unwrap().is_empty());
        }
    }

    #[test]
    fn latency_is_reported_and_zero_for_identity() {
        let up = StreamingResampler::new(44100, 48000, 1).unwrap();
        let down = StreamingResampler::new(48000, 44100, 1).unwrap();
        let id = StreamingResampler::new(48000, 48000, 1).unwrap();
        eprintln!("latency 44.1->48k: {}", up.latency_frames());
        eprintln!("latency 48->44.1k: {}", down.latency_frames());
        assert!(up.latency_frames() >= 100 && up.latency_frames() <= 300);
        assert!(down.latency_frames() >= 100 && down.latency_frames() <= 300);
        assert_eq!(id.latency_frames(), 0);
    }

    fn rate_accuracy_case(in_rate: u32, out_rate: u32) {
        let secs = 3usize;
        let input = sine(1000.0, in_rate, in_rate as usize * secs, 0.5);
        let mut rs = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
        assert!(rs.is_active());
        let out = full_output(&mut rs, &input, &[4096]);
        let exact = input.len() as f64 * f64::from(out_rate) / f64::from(in_rate);
        assert!(
            (out.len() as f64 - exact).abs() <= 2.0,
            "len {} vs exact {exact}",
            out.len()
        );
        // Frequency via zero crossings on the steady-state middle,
        // well past latency and warmup.
        let skip = rs.latency_frames() + out_rate as usize / 2;
        let seg = &out[skip..skip + out_rate as usize];
        let measured = zero_cross_freq(seg, out_rate);
        assert!(
            (measured - 1000.0).abs() / 1000.0 < 0.001,
            "freq {measured}"
        );
    }

    #[test]
    fn rate_accuracy_441_to_48() {
        rate_accuracy_case(44100, 48000);
    }

    #[test]
    fn rate_accuracy_48_to_441() {
        rate_accuracy_case(48000, 44100);
    }

    #[test]
    fn antialias_downsample_48_to_16() {
        // 12 kHz is above the 8 kHz output Nyquist; it must alias to
        // 4 kHz at <= -80 dBFS, not fold back loudly.
        let in_rate = 48000u32;
        let out_rate = 16000u32;
        let input = sine(12000.0, in_rate, in_rate as usize * 3, 0.9);
        let mut rs = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
        let out = full_output(&mut rs, &input, &[1024]);
        let skip = rs.latency_frames() + out_rate as usize;
        let seg = &out[skip..skip + out_rate as usize];
        let alias = dbfs_peak(dft_peak(seg, out_rate, 4000.0));
        eprintln!("48->16k alias at 4kHz: {alias:.1} dBFS");
        assert!(alias <= -80.0, "alias {alias:.1} dBFS");
    }

    #[test]
    fn image_upscale_441_to_48() {
        // 20 kHz tone; input-rate images fold into the 48 kHz band at
        // 23.9, 20.2, 16.1 and 12.2 kHz. All must stay <= -80 dBFS.
        let in_rate = 44100u32;
        let out_rate = 48000u32;
        let input = sine(20000.0, in_rate, in_rate as usize * 3, 0.8);
        let mut rs = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
        let out = full_output(&mut rs, &input, &[1024]);
        let skip = rs.latency_frames() + out_rate as usize;
        let seg = &out[skip..skip + out_rate as usize];
        let fund = dbfs_peak(dft_peak(seg, out_rate, 20000.0));
        eprintln!("44.1->48k fundamental at 20kHz: {fund:.2} dBFS");
        assert!((fund - dbfs_peak(0.8)).abs() < 1.0, "fund {fund:.2} dBFS");
        for image in [23900.0, 20200.0, 16100.0, 12200.0] {
            let level = dbfs_peak(dft_peak(seg, out_rate, image));
            eprintln!("image at {image} Hz: {level:.1} dBFS");
            assert!(level <= -80.0, "image {image} Hz at {level:.1} dBFS");
        }
    }

    #[test]
    fn passband_flat_within_01_db() {
        let in_rate = 44100u32;
        let out_rate = 48000u32;
        for freq in [100.0, 1000.0, 10000.0, 18000.0] {
            let input = sine(freq, in_rate, in_rate as usize * 2, 0.5);
            let mut rs = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
            let out = full_output(&mut rs, &input, &[1024]);
            let skip = rs.latency_frames() + out_rate as usize / 2;
            let seg = &out[skip..skip + out_rate as usize];
            let nominal = 0.5f64 / std::f64::consts::SQRT_2;
            let diff_db = 20.0 * (rms(seg) / nominal).log10();
            eprintln!("passband {freq} Hz: {diff_db:+.3} dB");
            assert!(diff_db.abs() <= 0.1, "passband {freq} Hz: {diff_db:+.3} dB");
        }
    }

    #[test]
    fn streaming_continuity_across_blockings() {
        let in_rate = 48000u32;
        let out_rate = 44100u32;
        let frames = in_rate as usize * 2;
        let mut input = Vec::with_capacity(frames);
        for n in 0..frames {
            let t = n as f64 / f64::from(in_rate);
            input.push(
                (0.4 * (2.0 * PI * 1000.0 * t).sin() + 0.2 * (2.0 * PI * 5000.0 * t).sin()) as f32,
            );
        }
        let mut a = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
        let whole = full_output(&mut a, &input, &[input.len()]);
        let mut b = StreamingResampler::new(in_rate, out_rate, 1).unwrap();
        let chunked = full_output(&mut b, &input, &[1, 7, 100, 3000, 509, 2, 4096]);
        assert_eq!(whole.len(), chunked.len());
        assert_eq!(whole, chunked);
    }

    #[test]
    fn flush_emits_tail_and_reset_matches_fresh() {
        // Sine cut to end exactly at a peak (11025 Hz has a 4-frame
        // period, so odd-quarter frames are exact peaks): without the
        // flush tail the ending would stop a chunk early. The flushed
        // stream must reach the exact converted length with the peak
        // intact.
        let peak_end = 44102usize; // last frame n=44101 = 1 mod 4: exact +peak
        let input = sine(11025.0, 44100, peak_end, 0.5);
        assert!((input[peak_end - 1] - 0.5).abs() < 1e-9);
        let mut rs = StreamingResampler::new(44100, 48000, 1).unwrap();
        let (body, tail) = run_chunked(&mut rs, &input, &[4096]);
        assert!(!tail.is_empty(), "flush must emit the tail");
        let full = [body, tail].concat();
        let exact = peak_end as f64 * 48000.0 / 44100.0;
        assert!(
            (full.len() as f64 - exact).abs() <= 2.0,
            "len {}",
            full.len()
        );
        // The end peak (input frame 44101 lands near delivered frame
        // 48001) must survive: without the flush tail the stream would
        // stop a full chunk earlier and the ending would be mid-sine.
        let end_max = full[full.len() - 16..]
            .iter()
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        assert!(
            (end_max - 0.5).abs() < 0.05,
            "ending intact, end_max={end_max}"
        );
        // Sine-then-silence: the tail carries the decaying ring-out
        // and must settle (no truncated or stuck ending).
        let mut gated = sine(1000.0, 44100, 22050, 0.5);
        gated.extend(std::iter::repeat_n(0.0f32, 22050));
        let mut rs2 = StreamingResampler::new(44100, 48000, 1).unwrap();
        let full2 = full_output(&mut rs2, &gated, &[4096]);
        let exact2 = gated.len() as f64 * 48000.0 / 44100.0;
        assert!(
            (full2.len() as f64 - exact2).abs() <= 2.0,
            "len {}",
            full2.len()
        );
        assert!(
            full2.iter().rev().take(32).all(|x| x.abs() < 1e-6),
            "tail must decay"
        );
        // Reset then reuse matches a fresh instance sample-for-sample.
        let signal = sine(1000.0, 44100, 44100, 0.5);
        let mut a = StreamingResampler::new(44100, 48000, 1).unwrap();
        let _ = full_output(&mut a, &signal, &[777]);
        a.reset();
        let again = full_output(&mut a, &signal, &[777]);
        let mut fresh = StreamingResampler::new(44100, 48000, 1).unwrap();
        let expected = full_output(&mut fresh, &signal, &[777]);
        assert_eq!(again, expected);
    }

    #[test]
    fn ratio_change_stays_bounded_finite_and_click_free() {
        // Tempo-like +3.3% output-rate nudge mid-stream.
        let input = sine(1000.0, 44100, 44100 * 2, 0.5);
        let mut rs = StreamingResampler::new(44100, 48000, 1).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&rs.process_block(&input[..44100]).unwrap());
        rs.set_rates(44100, 49600).unwrap();
        assert!((rs.ratio() - 49600.0 / 44100.0).abs() < 1e-12);
        out.extend_from_slice(&rs.process_block(&input[44100..]).unwrap());
        out.extend_from_slice(&rs.flush().unwrap());
        assert!(out.iter().all(|x| x.is_finite()));
        assert!(out.iter().all(|x| x.abs() < 1.0), "bounded");
        // Input's own max step, times two, bounds any transition.
        let mut in_step = 0.0f32;
        for w in input.windows(2) {
            in_step = in_step.max((w[1] - w[0]).abs());
        }
        let mut out_step = 0.0f32;
        for w in out.windows(2) {
            out_step = out_step.max((w[1] - w[0]).abs());
        }
        eprintln!("in step {in_step:.4}, out step {out_step:.4}");
        assert!(out_step <= in_step * 2.0, "click: {out_step} vs {in_step}");
        // A headroom-busting jump rebuilds instead of going NaN.
        rs.reset();
        rs.set_rates(8000, 384000).unwrap();
        let probe = rs.process_block(&sine(440.0, 8000, 8000, 0.3)).unwrap();
        let tail = rs.flush().unwrap();
        assert!(probe.iter().chain(tail.iter()).all(|x| x.is_finite()));
    }

    #[test]
    fn stereo_channels_stay_independent() {
        let frames = 44100usize * 2;
        let left = sine(1000.0, 44100, frames, 0.5);
        let mut input = Vec::with_capacity(frames * 2);
        for &s in &left {
            input.push(s);
            input.push(0.0);
        }
        let mut rs = StreamingResampler::new(44100, 48000, 2).unwrap();
        let out = full_output(&mut rs, &input, &[1024]);
        assert_eq!(out.len() % 2, 0);
        let right_max = out
            .iter()
            .skip(1)
            .step_by(2)
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        eprintln!("right-channel max: {right_max:e}");
        assert!(right_max <= 1e-6, "crosstalk {right_max:e}");
        // Left survives at full level.
        let left_rms = rms(&out.iter().step_by(2).copied().collect::<Vec<_>>()[48000..96000]);
        assert!((20.0 * (left_rms / (0.5 / std::f64::consts::SQRT_2)).log10()).abs() < 0.5);
    }

    #[test]
    fn non_finite_input_does_not_poison_state() {
        let frames = 44100usize * 2;
        let mut dirty = sine(1000.0, 44100, frames, 0.5);
        for (n, s) in dirty.iter_mut().enumerate().take(22250).skip(22050) {
            *s = if n % 2 == 0 { f32::NAN } else { f32::INFINITY };
        }
        let clean = sine(1000.0, 44100, frames, 0.5);
        let mut a = StreamingResampler::new(44100, 48000, 1).unwrap();
        let out_dirty = full_output(&mut a, &dirty, &[1024]);
        assert!(out_dirty.iter().all(|x| x.is_finite()));
        let mut b = StreamingResampler::new(44100, 48000, 1).unwrap();
        let out_clean = full_output(&mut b, &clean, &[1024]);
        assert_eq!(out_dirty.len(), out_clean.len());
        // Past the filter memory the poisoned run reconverges to the
        // clean run: garbage was silenced, never latched into state.
        let skip = 22050 * 48000 / 44100 + 8192;
        let max_diff = out_dirty[skip..]
            .iter()
            .zip(&out_clean[skip..])
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max);
        eprintln!("post-garbage max diff: {max_diff:e}");
        assert!(max_diff < 1e-6, "diff {max_diff:e}");
        // Output from chunks fully before the garbage is untouched by
        // it (garbage at input 22050 lands in chunk 21, so chunks
        // 0..20 — safely the first 10000 output frames — are clean).
        assert_eq!(out_dirty[..10000], out_clean[..10000]);
    }
}
