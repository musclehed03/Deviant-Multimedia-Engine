//! Biquad EQ + gain DSP behind the bolt-on seam.
//!
//! Coefficient design is a direct f64 port of Flow's `filterMath.ts`
//! (`design()`): Robert Bristow-Johnson Audio EQ Cookbook biquads in the
//! Q form for every type, shelves included (`k = 2 * sqrt(A) * alpha`
//! with `alpha = sin(w) / (2 * Q)`), NOT the cookbook S = 1 shelf form.
//! Nyquist policy also matches Flow: a band at or above
//! `sample_rate * 0.49` is skipped, never clamped.
//!
//! Band activity matches Flow exactly (`hasGain` in Flow's
//! `models.ts`, `isBypassed` in `filterMath.ts`): gain types (PEAK,
//! LOW_SHELF, HIGH_SHELF) are active iff enabled AND gain != 0; non-gain
//! types (LOW_PASS, HIGH_PASS, NOTCH) are active iff enabled, and their
//! stored gain value is accepted and ignored, exactly like Flow (whose
//! `sanitizeBand` forces it to 0). Flat/identity is preamp 0 with no
//! active bands under this definition, so an enabled LOW_PASS at gain 0
//! is NOT flat. Identity configurations bypass with no arithmetic on
//! samples at all.
//!
//! No limiter, no clipping protection, no loudness claims. Preamp and
//! gain are plain linear scalars; the engine reports what it applied.

/// Flow's reference rate, used when no stream rate is known.
pub const REFERENCE_SAMPLE_RATE: u32 = 48_000;

/// Flow's `NYQUIST_MARGIN`: bands at/above `rate * 0.49` cannot be
/// realised and are skipped, never clamped.
pub const NYQUIST_MARGIN: f64 = 0.49;

/// Biquad stages cap: mirrors the seam's 31-band validation limit.
pub const MAX_BANDS: usize = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandType {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    Notch,
}

impl BandType {
    /// Flow's `hasGain`: true only for PEAK, LOW_SHELF, HIGH_SHELF.
    pub fn has_gain(self) -> bool {
        matches!(
            self,
            BandType::Peak | BandType::LowShelf | BandType::HighShelf
        )
    }
}

/// Flow's `isBypassed` inverted (minus the Nyquist term, which is a
/// realisation concern, not a stored-activity concern): gain types are
/// active iff enabled AND gain != 0; LOW_PASS/HIGH_PASS/NOTCH are
/// active iff enabled, gain accepted and ignored.
pub fn is_band_active(band: &BandSpec) -> bool {
    band.enabled && (!band.band_type.has_gain() || band.gain_db != 0.0)
}

/// One stored band in the order it must be applied.
#[derive(Clone, Copy, Debug)]
pub struct BandSpec {
    pub band_type: BandType,
    pub frequency: f64,
    pub gain_db: f64,
    pub q: f64,
    pub enabled: bool,
}

/// Normalised (a0 = 1) biquad coefficients, f64 throughout.
#[derive(Clone, Copy, Debug)]
pub struct Coefs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

/// Design a biquad for `band` at `sample_rate`.
///
/// Returns `None` when the band sits at/above `sample_rate *
/// NYQUIST_MARGIN` (skip, do not clamp). Coefficients are always
/// finite for validated curve ranges; a non-finite result is also
/// reported as `None` so it can never poison delay state.
pub fn design(
    band_type: BandType,
    frequency: f64,
    gain_db: f64,
    q: f64,
    sample_rate: u32,
) -> Option<Coefs> {
    if !frequency.is_finite() || !gain_db.is_finite() || !q.is_finite() || q <= 0.0 {
        return None;
    }
    if sample_rate == 0 || frequency >= f64::from(sample_rate) * NYQUIST_MARGIN {
        return None;
    }
    let w = 2.0 * std::f64::consts::PI * frequency / f64::from(sample_rate);
    let cos_w = w.cos();
    let alpha = w.sin() / (2.0 * q);
    let a = 10f64.powf(gain_db / 40.0);
    let (b0, b1, b2, a0, a1, a2) = match band_type {
        BandType::Peak => {
            let b0 = 1.0 + alpha * a;
            let b1 = -2.0 * cos_w;
            let b2 = 1.0 - alpha * a;
            let a0 = 1.0 + alpha / a;
            let a1 = -2.0 * cos_w;
            let a2 = 1.0 - alpha / a;
            (b0, b1, b2, a0, a1, a2)
        }
        BandType::LowShelf => {
            let k = 2.0 * a.sqrt() * alpha;
            let b0 = a * (a + 1.0 - (a - 1.0) * cos_w + k);
            let b1 = 2.0 * a * (a - 1.0 - (a + 1.0) * cos_w);
            let b2 = a * (a + 1.0 - (a - 1.0) * cos_w - k);
            let a0 = a + 1.0 + (a - 1.0) * cos_w + k;
            let a1 = -2.0 * (a - 1.0 + (a + 1.0) * cos_w);
            let a2 = a + 1.0 + (a - 1.0) * cos_w - k;
            (b0, b1, b2, a0, a1, a2)
        }
        BandType::HighShelf => {
            let k = 2.0 * a.sqrt() * alpha;
            let b0 = a * (a + 1.0 + (a - 1.0) * cos_w + k);
            let b1 = -2.0 * a * (a - 1.0 + (a + 1.0) * cos_w);
            let b2 = a * (a + 1.0 + (a - 1.0) * cos_w - k);
            let a0 = a + 1.0 - (a - 1.0) * cos_w + k;
            let a1 = 2.0 * (a - 1.0 - (a + 1.0) * cos_w);
            let a2 = a + 1.0 - (a - 1.0) * cos_w - k;
            (b0, b1, b2, a0, a1, a2)
        }
        BandType::LowPass => {
            let b0 = (1.0 - cos_w) / 2.0;
            let b1 = 1.0 - cos_w;
            let b2 = (1.0 - cos_w) / 2.0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BandType::HighPass => {
            let b0 = (1.0 + cos_w) / 2.0;
            let b1 = -(1.0 + cos_w);
            let b2 = (1.0 + cos_w) / 2.0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BandType::Notch => {
            // Gain plays no part: the cut-only extreme of a narrow bell.
            let b0 = 1.0;
            let b1 = -2.0 * cos_w;
            let b2 = 1.0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
    };
    if a0 == 0.0 {
        return None;
    }
    let c = Coefs {
        b0: b0 / a0,
        b1: b1 / a0,
        b2: b2 / a0,
        a1: a1 / a0,
        a2: a2 / a0,
    };
    if [c.b0, c.b1, c.b2, c.a1, c.a2].iter().all(|v| v.is_finite()) {
        Some(c)
    } else {
        None
    }
}

/// Direct Form I delay state for one channel.
#[derive(Clone, Copy, Debug, Default)]
struct ChannelState {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

#[inline]
fn flush(x: f64) -> f64 {
    if x.is_subnormal() {
        0.0
    } else {
        x
    }
}

/// One realised band: design spec plus per-channel delay state.
struct Stage {
    spec: BandSpec,
    coefs: Option<Coefs>,
    state: Vec<ChannelState>,
}

/// EQ + gain processor over interleaved f32 PCM.
///
/// Chain: preamp scalar -> enabled bands in stored order -> gain
/// scalar. Delay state is per channel; channels never share state.
pub struct DspProcessor {
    preamp_db: f64,
    gain_db: f64,
    preamp_lin: f64,
    gain_lin: f64,
    stages: Vec<Stage>,
    sample_rate: u32,
    channels: usize,
}

impl Default for DspProcessor {
    fn default() -> Self {
        Self {
            preamp_db: 0.0,
            gain_db: 0.0,
            preamp_lin: 1.0,
            gain_lin: 1.0,
            stages: Vec::new(),
            sample_rate: REFERENCE_SAMPLE_RATE,
            channels: 0,
        }
    }
}

impl DspProcessor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store a new curve + gain. Coefficients are recomputed; delay
    /// state is kept wherever the stage layout still matches (same
    /// index, same channel) so swaps do not click. New stages and new
    /// channels start at zero.
    pub fn set_curve(
        &mut self,
        preamp_db: f64,
        bands: &[BandSpec],
        gain_db: Option<f64>,
        sample_rate: u32,
        channels: usize,
    ) {
        let rate = if sample_rate == 0 {
            REFERENCE_SAMPLE_RATE
        } else {
            sample_rate
        };
        let gain_db = gain_db.unwrap_or(0.0);
        self.preamp_db = preamp_db;
        self.gain_db = gain_db;
        self.preamp_lin = 10f64.powf(preamp_db / 20.0);
        self.gain_lin = 10f64.powf(gain_db / 20.0);
        self.sample_rate = rate;
        self.channels = channels;
        let mut next: Vec<Stage> = Vec::new();
        for b in bands.iter().filter(|b| is_band_active(b)) {
            next.push(Stage {
                spec: *b,
                coefs: design(b.band_type, b.frequency, b.gain_db, b.q, rate),
                state: vec![ChannelState::default(); channels],
            });
        }
        // Keep delay state for stages that survive the swap at the
        // same index; this is exact for the common same-layout change
        // (gain tweaks, retunes) and grave-free otherwise.
        let keep = next.len().min(self.stages.len());
        for (n, o) in next.iter_mut().zip(self.stages.iter()).take(keep) {
            let ch = n.state.len().min(o.state.len());
            n.state[..ch].copy_from_slice(&o.state[..ch]);
        }
        self.stages = next;
    }

    /// True when a non-identity curve/gain is stored: preamp or gain
    /// non-zero, or any active band under Flow's `hasGain` rule (gain
    /// types need non-zero gain; LOW_PASS/HIGH_PASS/NOTCH need only be
    /// enabled). This is the stored half of the `dsp_active` rule; the
    /// other half (the processor sitting in the block path) is a static
    /// wiring fact.
    pub fn is_active(&self) -> bool {
        self.preamp_db != 0.0
            || self.gain_db != 0.0
            || self.stages.iter().any(|s| is_band_active(&s.spec))
    }

    /// Bands actually realised at `sample_rate`: stored active bands
    /// under Flow's `hasGain` rule minus Nyquist-skipped ones. Hosts
    /// build controls against this count.
    pub fn realised_bands(&self, sample_rate: u32) -> usize {
        let rate = if sample_rate == 0 {
            REFERENCE_SAMPLE_RATE
        } else {
            sample_rate
        };
        self.stages
            .iter()
            .filter(|s| {
                is_band_active(&s.spec) && s.spec.frequency < f64::from(rate) * NYQUIST_MARGIN
            })
            .count()
    }

    fn retune(&mut self, sample_rate: u32, channels: usize) {
        if sample_rate != 0 && sample_rate != self.sample_rate {
            self.sample_rate = sample_rate;
            for s in &mut self.stages {
                s.coefs = design(
                    s.spec.band_type,
                    s.spec.frequency,
                    s.spec.gain_db,
                    s.spec.q,
                    sample_rate,
                );
            }
        }
        if channels != self.channels {
            self.channels = channels;
            for s in &mut self.stages {
                s.state.resize(channels, ChannelState::default());
            }
        }
    }

    /// Process an interleaved block in place: preamp -> enabled bands
    /// in stored order -> gain.
    ///
    /// Identity configurations return without touching a sample. Any
    /// block that reaches the filter path with unity scalars and no
    /// realisable stage also passes through untouched. Non-finite
    /// input samples are replaced with silence before they can reach
    /// delay state, and subnormal intermediates are flushed, so one
    /// bad sample cannot poison the stream; output is finite on
    /// return.
    pub fn process(&mut self, samples: &mut [f32], sample_rate: u32, channels: usize) {
        if channels == 0 || samples.is_empty() {
            return;
        }
        if !self.is_active() {
            return;
        }
        self.retune(sample_rate, channels);
        let rate = self.sample_rate;
        let mut any_stage = false;
        for s in &self.stages {
            if s.coefs.is_some() && s.spec.frequency < f64::from(rate) * NYQUIST_MARGIN {
                any_stage = true;
                break;
            }
        }
        if !any_stage && self.preamp_lin == 1.0 && self.gain_lin == 1.0 {
            return;
        }
        let frames = samples.len() / channels;
        let pre = self.preamp_lin;
        let post = self.gain_lin;
        for f in 0..frames {
            for ch in 0..channels {
                let idx = f * channels + ch;
                let mut x = f64::from(samples[idx]);
                if !x.is_finite() {
                    x = 0.0;
                }
                x = flush(x * pre);
                for stage in &mut self.stages {
                    let Some(c) = stage.coefs else { continue };
                    if stage.spec.frequency >= f64::from(rate) * NYQUIST_MARGIN {
                        continue;
                    }
                    let st = &mut stage.state[ch];
                    let y =
                        flush(c.b0 * x + c.b1 * st.x1 + c.b2 * st.x2 - c.a1 * st.y1 - c.a2 * st.y2);
                    st.x2 = flush(st.x1);
                    st.x1 = flush(x);
                    st.y2 = flush(st.y1);
                    st.y1 = y;
                    x = y;
                }
                x = flush(x * post);
                samples[idx] = if x.is_finite() { x as f32 } else { 0.0 };
            }
        }
    }
}

#[cfg(test)]
// Tests pin the brief's literal Q = 0.7071 rather than FRAC_1_SQRT_2.
#[allow(clippy::approx_constant)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    fn band(band_type: BandType, frequency: f64, gain_db: f64, q: f64) -> BandSpec {
        BandSpec {
            band_type,
            frequency,
            gain_db,
            q,
            enabled: true,
        }
    }

    fn proc(preamp: f64, bands: &[BandSpec], gain: Option<f64>, channels: usize) -> DspProcessor {
        let mut p = DspProcessor::new();
        p.set_curve(preamp, bands, gain, SR, channels);
        p
    }

    fn sine(freq: f64, frames: usize, channels: usize, amp: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; frames * channels];
        for f in 0..frames {
            let s = (amp as f64 * (2.0 * std::f64::consts::PI * freq * f as f64 / SR as f64).sin())
                as f32;
            for ch in 0..channels {
                v[f * channels + ch] = s;
            }
        }
        v
    }

    fn rms_db(samples: &[f32]) -> f64 {
        let sum: f64 = samples.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        10.0 * (sum / samples.len() as f64).log10()
    }

    /// Steady-state response of `bands` at `freq`: warm up, then
    /// measure the tail against the dry tail, in dB.
    fn steady_db(bands: &[BandSpec], freq: f64, frames: usize) -> f64 {
        let mut p = proc(0.0, bands, None, 1);
        let mut wet = sine(freq, frames, 1, 0.5);
        p.process(&mut wet, SR, 1);
        let tail = &wet[frames * 3 / 4..];
        let dry = sine(freq, frames, 1, 0.5);
        rms_db(tail) - rms_db(&dry[frames * 3 / 4..])
    }

    #[test]
    fn design_matches_flow_reference_peak() {
        // Independent anchor: cookbook Q-form PEAK 1 kHz +6 dB Q=1 @48k.
        let c = design(BandType::Peak, 1000.0, 6.0, 1.0, SR).unwrap();
        for (got, want) in [
            (c.b0, 1.043953086990335),
            (c.b1, -1.8953207239365961),
            (c.b2, 0.8677222847598566),
            (c.a1, -1.8953207239365961),
            (c.a2, 0.9116753717501915),
        ] {
            assert!((got - want).abs() < 1e-12, "{got} vs {want}");
        }
    }

    #[test]
    fn identity_is_bit_transparent() {
        // No curve at all.
        let mut p = proc(0.0, &[], None, 2);
        assert!(!p.is_active());
        let mut v = sine(1000.0, 1024, 2, 0.5);
        let dry = v.clone();
        p.process(&mut v, SR, 2);
        assert_eq!(v, dry);
        // Flat curve: preamp 0, gain-type bands at gain 0, and NO
        // non-gain bands (Flow's `hasGain` rule: an enabled LOW_PASS
        // at gain 0 is active, so it can never be part of flat).
        let flat = [
            band(BandType::Peak, 1000.0, 0.0, 1.0),
            band(BandType::LowShelf, 100.0, 0.0, 0.7071),
            band(BandType::HighShelf, 8000.0, 0.0, 0.7071),
        ];
        let mut p = proc(0.0, &flat, Some(0.0), 2);
        assert!(!p.is_active());
        assert_eq!(p.realised_bands(SR), 0);
        let mut v = sine(440.0, 1024, 2, 0.5);
        let dry = v.clone();
        p.process(&mut v, SR, 2);
        assert_eq!(v, dry);
    }

    #[test]
    fn enabled_low_pass_at_zero_gain_is_not_transparent() {
        // Seam-shaped data: Flow's `sanitizeBand` forces gain to 0 for
        // LOW_PASS, so this is exactly what arrives through the seam.
        let bands = [band(BandType::LowPass, 1000.0, 0.0, 0.7071)];
        let mut p = proc(0.0, &bands, None, 1);
        assert!(p.is_active());
        assert_eq!(p.realised_bands(SR), 1);
        let mut v = sine(8000.0, SR as usize, 1, 0.5);
        let dry = v.clone();
        p.process(&mut v, SR, 1);
        assert!(v.iter().all(|x| x.is_finite()));
        assert_ne!(v, dry);
    }

    #[test]
    fn peak_plus_6db_at_f0() {
        let bands = [band(BandType::Peak, 1000.0, 6.0, 1.0)];
        let at = steady_db(&bands, 1000.0, SR as usize * 3);
        assert!((at - 6.0).abs() < 0.1, "{at}");
        let lo = steady_db(&bands, 1000.0 / 16.0, SR as usize * 3);
        assert!(lo.abs() < 0.5, "{lo}");
        let hi = steady_db(&bands, 8000.0, SR as usize * 3);
        assert!(hi.abs() < 0.5, "{hi}");
    }

    #[test]
    fn shelves_reach_asymptotes() {
        let lo = [band(BandType::LowShelf, 200.0, 6.0, 1.0)];
        let dc = steady_db(&lo, 20.0, SR as usize * 4);
        assert!((dc - 6.0).abs() < 0.5, "{dc}");
        let top = steady_db(&lo, 15000.0, SR as usize * 2);
        assert!(top.abs() < 0.5, "{top}");
        let hi = [band(BandType::HighShelf, 8000.0, -6.0, 1.0)];
        let nyq = steady_db(&hi, 15000.0, SR as usize * 2);
        assert!((nyq + 6.0).abs() < 0.5, "{nyq}");
        let bottom = steady_db(&hi, 100.0, SR as usize * 2);
        assert!(bottom.abs() < 0.5, "{bottom}");
    }

    #[test]
    fn notch_nulls_f0_and_passes_elsewhere() {
        // Seam-shaped: Flow stores NOTCH with gain 0; filtering comes
        // from frequency + Q, not gain.
        let bands = [band(BandType::Notch, 1000.0, 0.0, 2.0)];
        let at = steady_db(&bands, 1000.0, SR as usize * 3);
        assert!(at <= -60.0, "{at}");
        let off = steady_db(&bands, 2000.0, SR as usize * 3);
        assert!(off.abs() < 0.5, "{off}");
    }

    #[test]
    fn lp_hp_minus_3db_at_cutoff() {
        // Seam-shaped: Flow stores LP/HP with gain 0; filtering comes
        // from frequency + Q, not gain.
        let lp = [band(BandType::LowPass, 1000.0, 0.0, 0.7071)];
        let at = steady_db(&lp, 1000.0, SR as usize * 2);
        assert!((at + 3.0).abs() < 0.3, "{at}");
        let hp = [band(BandType::HighPass, 1000.0, 0.0, 0.7071)];
        let at = steady_db(&hp, 1000.0, SR as usize * 2);
        assert!((at + 3.0).abs() < 0.3, "{at}");
    }

    #[test]
    fn disabled_band_is_transparent_and_gains_are_exact() {
        let mut off = band(BandType::Peak, 1000.0, 12.0, 1.0);
        off.enabled = false;
        let mut p = proc(0.0, &[off], None, 1);
        assert!(!p.is_active());
        let mut v = sine(1000.0, 4096, 1, 0.5);
        let dry = v.clone();
        p.process(&mut v, SR, 1);
        assert_eq!(v, dry);

        let mut p = proc(-3.0, &[], None, 1);
        let mut v = sine(1000.0, SR as usize, 1, 0.5);
        p.process(&mut v, SR, 1);
        let dry = sine(1000.0, SR as usize, 1, 0.5);
        let shift = rms_db(&v) - rms_db(&dry);
        assert!((shift + 3.0).abs() < 0.05, "{shift}");

        let mut p = proc(0.0, &[], Some(4.0), 1);
        let mut v = sine(2000.0, SR as usize, 1, 0.25);
        p.process(&mut v, SR, 1);
        let dry = sine(2000.0, SR as usize, 1, 0.25);
        let shift = rms_db(&v) - rms_db(&dry);
        assert!((shift - 4.0).abs() < 0.05, "{shift}");
    }

    #[test]
    fn stereo_channels_stay_independent() {
        let bands = [band(BandType::Peak, 1000.0, 9.0, 1.0)];
        let mut p = proc(-2.0, &bands, Some(2.0), 2);
        let mut v = vec![0.0f32; 4096 * 2];
        v[0] = 1.0;
        p.process(&mut v, SR, 2);
        for f in 0..4096 {
            assert_eq!(v[f * 2 + 1], 0.0);
        }
        assert!(v.iter().any(|&x| x != 0.0));
    }

    #[test]
    fn block_split_matches_whole() {
        let bands = [
            band(BandType::Peak, 1000.0, 6.0, 1.0),
            band(BandType::HighShelf, 8000.0, -3.0, 0.7071),
        ];
        let mut whole = proc(-1.0, &bands, Some(2.0), 2);
        let mut halves = proc(-1.0, &bands, Some(2.0), 2);
        let src = sine(440.0, 4096, 2, 0.4);
        let mut w = src.clone();
        whole.process(&mut w, SR, 2);
        let mut h = src.clone();
        let n = h.len() / 2;
        halves.process(&mut h[..n], SR, 2);
        halves.process(&mut h[n..], SR, 2);
        assert_eq!(w, h);
    }

    #[test]
    fn curve_swap_stays_finite_and_bounded() {
        let a = [band(BandType::Peak, 1000.0, 12.0, 1.0)];
        let b = [
            band(BandType::LowShelf, 100.0, -12.0, 0.7),
            band(BandType::HighPass, 5000.0, 0.0, 0.7071),
        ];
        let mut p = proc(0.0, &a, Some(6.0), 1);
        let mut v = sine(750.0, 2048, 1, 0.5);
        p.process(&mut v, SR, 1);
        p.set_curve(6.0, &b, Some(-6.0), SR, 1);
        p.process(&mut v, SR, 1);
        assert!(v.iter().all(|x| x.is_finite()));
        assert!(v.iter().all(|&x| x.abs() < 10.0));
        // Poison in, finite out, state stays clean afterwards.
        let mut bad = vec![0.0f32; 256];
        bad[0] = f32::NAN;
        bad[1] = f32::INFINITY;
        bad[2] = f32::NEG_INFINITY;
        p.process(&mut bad, SR, 1);
        assert!(bad.iter().all(|x| x.is_finite()));
        let mut clean = sine(440.0, 256, 1, 0.3);
        p.process(&mut clean, SR, 1);
        assert!(clean.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn nyquist_bands_skip_and_count() {
        let bands = [
            band(BandType::Peak, 1000.0, 6.0, 1.0),
            band(BandType::Peak, 19000.0, 6.0, 1.0),
        ];
        let mut p = proc(0.0, &bands, None, 1);
        assert_eq!(p.realised_bands(32_000), 1);
        assert_eq!(p.realised_bands(SR), 2);
        assert!(p.is_active());
        // At 32 kHz only the 1 kHz band filters.
        let mut v = sine(1000.0, SR as usize, 1, 0.4);
        let rate32 = 32_000u32;
        p.set_curve(0.0, &bands, None, rate32, 1);
        p.process(&mut v, rate32, 1);
        assert!(v.iter().all(|x| x.is_finite()));
        // Fully Nyquist-skipped curve with unity scalars passes through.
        let only = [band(BandType::Peak, 19000.0, 6.0, 1.0)];
        let mut p = proc(0.0, &only, None, 1);
        assert_eq!(p.realised_bands(32_000), 0);
        let mut v = sine(1000.0, 1024, 1, 0.4);
        let dry = v.clone();
        p.process(&mut v, rate32, 1);
        assert_eq!(v, dry);
    }

    #[test]
    fn design_rejects_nyquist_and_degenerate() {
        assert!(design(BandType::Peak, 19_000.0, 6.0, 1.0, 32_000).is_none());
        assert!(design(BandType::Peak, 16_000.0, 6.0, 1.0, 32_000).is_none());
        assert!(design(BandType::Peak, 1000.0, 6.0, 1.0, 32_000).is_some());
        assert!(design(BandType::Peak, 1000.0, 6.0, 0.0, SR).is_none());
        assert!(design(BandType::Peak, f64::NAN, 6.0, 1.0, SR).is_none());
    }
}
