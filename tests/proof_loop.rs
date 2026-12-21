//! GATE 2 proof-loop integration test (runs in CI under default features).
//!
//! Mirrors `examples/proof_loop.rs`: white-noise broadband signal through
//! DME's [`DspProcessor`], analytic claim from the designed biquad
//! magnitudes, positive run must verify, flat run must be rejected.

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

fn build_signal(frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut out = vec![0.0f32; frames * CHANNELS];
    for slot in out.iter_mut() {
        *slot = rng.next_f32() * 0.4;
    }
    out
}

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

#[test]
fn proof_loop_eq_verified_on_wet_rejected_on_flat() {
    let bands = dme_bands();
    let frames = (SECONDS * f64::from(SAMPLE_RATE)) as usize;
    let dry = build_signal(frames, 0x1234_5678_9abc_def1);
    let claim = analytic_claim();

    let before = analyze(&dry);
    let after = analyze(&process_with(Some(&bands), &dry));
    let after_flat = analyze(&process_with(None, &dry));

    assert!(
        before.confidence.score() >= MIN_CONFIDENCE,
        "before confidence {}",
        before.confidence.score()
    );
    assert!(
        after.confidence.score() >= MIN_CONFIDENCE,
        "after confidence {}",
        after.confidence.score()
    );
    assert!(
        after_flat.confidence.score() >= MIN_CONFIDENCE,
        "flat confidence {}",
        after_flat.confidence.score()
    );

    let positive = verify_eq_upgrade(&before, &after, &claim);
    assert!(
        positive.upgrade_verified,
        "wet run must verify: {:?}",
        positive.reasons
    );

    let negative = verify_eq_upgrade(&before, &after_flat, &claim);
    assert!(
        !negative.upgrade_verified,
        "flat run must be rejected: {:?}",
        negative.reasons
    );
}
