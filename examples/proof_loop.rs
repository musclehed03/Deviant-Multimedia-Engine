//! GATE 2 proof-loop harness: Lumi-Core verifies DME's DSP applied a claimed EQ.
//!
//! Drives DME's [`DspProcessor`] directly (`src/dsp.rs`, not the FFI seam):
//! a broadband white-noise signal (real energy in all 31 ISO bands and past
//! 21 kHz, so both quality reports reach Lossless-grade confidence) is fed
//! dry and through the DME curve; [`verify_eq_upgrade`] must confirm the
//! claimed curve, and must reject the same claim for a flat run.
//!
//! DME curve under test: LOW_SHELF 200 Hz +4 dB (Q 0.7071),
//! PEAK 1000 Hz +6 dB (Q 1.0), HIGH_SHELF 8000 Hz -5 dB (Q 0.7071),
//! preamp 0, master gain 0. Q values follow the cookbook-form conventions
//! already pinned in `src/dsp.rs` tests; the claim below is derived from
//! these exact numbers via the designed biquad magnitudes, never hand-tuned.
//!
//! Exit code: 0 only when the positive run verifies AND the flat negative
//! control is rejected.

use deviant_audio_engine::dsp::{design, BandSpec, BandType, Coefs, DspProcessor};
use lumi_core::input::PcmBlock;
use lumi_core::spectrum::{
    band_definitions, verify_eq_upgrade, EqCurve, QualityReport, SpectrumAnalyzer,
};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const SECONDS: f64 = 8.0;
const BLOCK_FRAMES: usize = 4096;
const MIN_CONFIDENCE: f32 = 0.45;
/// Audibility gate mirroring the verifier (`MIN_DBFS + 10.0`): a band is
/// CHECKED only when the dry report sits above this floor.
const AUDIBLE_FLOOR_DB: f32 = -110.0;

/// DME curve under test, built through the same `BandSpec`/`set_curve` path
/// the seam uses (`Engine::rebuild_dsp`).
fn dme_bands() -> Vec<BandSpec> {
    vec![
        BandSpec {
            band_type: BandType::LowShelf,
            frequency: 200.0,
            gain_db: 4.0,
            q: std::f64::consts::FRAC_1_SQRT_2,
            enabled: true,
        },
        BandSpec {
            band_type: BandType::Peak,
            frequency: 1000.0,
            gain_db: 6.0,
            q: 1.0,
            enabled: true,
        },
        BandSpec {
            band_type: BandType::HighShelf,
            frequency: 8000.0,
            gain_db: -5.0,
            q: std::f64::consts::FRAC_1_SQRT_2,
            enabled: true,
        },
    ]
}

/// Deterministic xorshift64* stream; the signal is exactly reproducible.
struct Rng(u64);

impl Rng {
    fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let bits = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33;
        (bits as f64 / ((1u64 << 31) as f64)) as f32 * 2.0 - 1.0
    }
}

/// Broadband signal: independent white noise per channel, peak 0.4
/// (~-11 dBFS RMS). White noise is flat per Hz, so every third-octave band
/// carries real energy, and content reaches Nyquist (24 kHz), which is what
/// lets the verifier reports reach Lossless-grade confidence.
fn build_signal(frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut out = vec![0.0f32; frames * CHANNELS];
    for slot in out.iter_mut() {
        *slot = rng.next_f32() * 0.4;
    }
    out
}

/// Magnitude response of one designed biquad at `freq_hz`, in dB.
fn biquad_mag_db(c: &Coefs, freq_hz: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq_hz / f64::from(SAMPLE_RATE);
    let (sw, cw) = w.sin_cos();
    let (s2w, c2w) = (2.0 * w).sin_cos();
    let num_re = c.b0 + c.b1 * cw + c.b2 * c2w;
    let num_im = -(c.b1 * sw + c.b2 * s2w);
    let den_re = 1.0 + c.a1 * cw + c.a2 * c2w;
    let den_im = -(c.a1 * sw + c.a2 * s2w);
    let num = num_re * num_re + num_im * num_im;
    let den = den_re * den_re + den_im * den_im;
    10.0 * (num / den).log10()
}

/// CLAIM: analytic expected gain of the DME curve at each ISO band center,
/// summed across the three bands from the designed biquad coefficients.
fn analytic_claim() -> EqCurve {
    let bands = dme_bands();
    let defs = band_definitions();
    let mut gains_db = [0.0f32; 31];
    for (slot, def) in gains_db.iter_mut().zip(defs.iter()) {
        let mut total = 0.0;
        for b in &bands {
            if let Some(c) = design(b.band_type, b.frequency, b.gain_db, b.q, SAMPLE_RATE) {
                total += biquad_mag_db(&c, f64::from(def.center_hz));
            }
        }
        *slot = total as f32;
    }
    EqCurve { gains_db }
}

/// Run interleaved PCM through a fresh `DspProcessor` in streaming blocks.
/// `bands = None` is the flat negative control (no curve, bit-transparent).
/// A 1 s warm-up on separate noise is processed first and discarded so the
/// measured tail is steady-state, matching `src/dsp.rs` methodology.
fn process_with(bands: Option<&[BandSpec]>, samples: &[f32]) -> Vec<f32> {
    let mut dsp = DspProcessor::new();
    if let Some(b) = bands {
        dsp.set_curve(0.0, b, Some(0.0), SAMPLE_RATE, CHANNELS);
    }
    let warmup = build_signal(SAMPLE_RATE as usize, 0x9e37_79b9_7f4a_7c15);
    for chunk in warmup.chunks(BLOCK_FRAMES * CHANNELS) {
        let mut w = chunk.to_vec();
        dsp.process(&mut w, SAMPLE_RATE, CHANNELS);
    }
    let mut out = samples.to_vec();
    for chunk in out.chunks_mut(BLOCK_FRAMES * CHANNELS) {
        dsp.process(chunk, SAMPLE_RATE, CHANNELS);
    }
    out
}

/// Feed interleaved PCM through a fresh analyzer in blocks and return the
/// track-level quality report.
fn analyze(samples: &[f32]) -> QualityReport {
    let mut an = SpectrumAnalyzer::new();
    let frames = samples.len() / CHANNELS;
    let mut start = 0;
    while start < frames {
        let n = (frames - start).min(BLOCK_FRAMES);
        an.push_pcm(&PcmBlock {
            start: start as f64 / f64::from(SAMPLE_RATE),
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS as u16,
            samples: samples[start * CHANNELS..(start + n) * CHANNELS].to_vec(),
        });
        start += n;
    }
    an.quality_report()
}

/// Recompute the verifier's checked/matched counts with its exact rules:
/// CHECKED when |claimed| >= 2.0 dB and the dry band sits above the
/// audibility floor; MATCHED when the measured delta has the claimed sign
/// and |delta| >= 40% of |claimed|.
fn matched_checked(
    before: &QualityReport,
    after: &QualityReport,
    claim: &EqCurve,
) -> (usize, usize) {
    let mut checked = 0usize;
    let mut matched = 0usize;
    for i in 0..31 {
        let claimed = claim.gains_db[i];
        if claimed.abs() >= 2.0 && before.bands_db[i] > AUDIBLE_FLOOR_DB {
            checked += 1;
            let delta = after.bands_db[i] - before.bands_db[i];
            if delta.signum() == claimed.signum() && delta.abs() >= claimed.abs() * 0.40 {
                matched += 1;
            }
        }
    }
    (matched, checked)
}

fn main() {
    let bands = dme_bands();
    println!(
        "proof_loop: {SAMPLE_RATE} Hz stereo x {SECONDS:.0}s white noise, DME curve: \
         LOW_SHELF 200Hz +4dB Q0.7071, PEAK 1000Hz +6dB Q1.0, HIGH_SHELF 8000Hz -5dB Q0.7071"
    );

    let frames = (SECONDS * f64::from(SAMPLE_RATE)) as usize;
    let dry = build_signal(frames, 0x1234_5678_9abc_def1);
    let claim = analytic_claim();

    let before = analyze(&dry);
    let wet = process_with(Some(&bands), &dry);
    let after = analyze(&wet);
    let positive = verify_eq_upgrade(&before, &after, &claim);

    let flat = process_with(None, &dry);
    let after_flat = analyze(&flat);
    let negative = verify_eq_upgrade(&before, &after_flat, &claim);

    println!("before confidence: {:.3}", before.confidence.score());
    println!("after  confidence: {:.3}", after.confidence.score());
    println!("flat   confidence: {:.3}", after_flat.confidence.score());

    println!("claim/active per checked band (idx center claimed delta match):");
    for (i, def) in band_definitions().iter().enumerate() {
        let claimed = claim.gains_db[i];
        if claimed.abs() >= 2.0 && before.bands_db[i] > AUDIBLE_FLOOR_DB {
            let delta = after.bands_db[i] - before.bands_db[i];
            let hit = delta.signum() == claimed.signum() && delta.abs() >= claimed.abs() * 0.40;
            println!(
                "  band {i:2} {:8.1}Hz claimed {claimed:+6.2}dB delta {delta:+6.2}dB {}",
                def.center_hz,
                if hit { "MATCH" } else { "MISS" }
            );
        }
    }

    let (matched, checked) = matched_checked(&before, &after, &claim);
    println!("positive: matched {matched}/{checked}");
    println!("positive: verified={}", positive.upgrade_verified);
    println!("positive: ceiling_delta_hz={}", positive.ceiling_delta_hz);
    println!(
        "positive: high_band_delta_db={:.2}",
        positive.high_band_delta_db
    );
    println!(
        "positive: mean_band_delta_db={:.2}",
        positive.mean_band_delta_db
    );
    for r in &positive.reasons {
        println!("positive reason: {r}");
    }

    let (n_matched, n_checked) = matched_checked(&before, &after_flat, &claim);
    println!("negative (flat): matched {n_matched}/{n_checked}");
    println!("negative: verified={}", negative.upgrade_verified);
    for r in &negative.reasons {
        println!("negative reason: {r}");
    }

    let pass = positive.upgrade_verified
        && !negative.upgrade_verified
        && before.confidence.score() >= MIN_CONFIDENCE
        && after.confidence.score() >= MIN_CONFIDENCE
        && after_flat.confidence.score() >= MIN_CONFIDENCE;
    if pass {
        println!("PROOF_LOOP PASS: EQ verified on wet signal, rejected on flat control");
    } else {
        println!("PROOF_LOOP FAIL");
        std::process::exit(1);
    }
}
