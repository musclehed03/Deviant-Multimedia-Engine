//! PCM-level crossfade executor (Build 5). No FFI knowledge.
//!
//! [`Crossfader`] mixes an overlap region frame by frame: the outgoing
//! (already queued) tail against the incoming track head. Gain laws at
//! progress `t` in `[0, 1]`:
//!
//! - Linear / EqualGain: `g_out = 1 - t`, `g_in = t` (linear amplitude ramp).
//! - EqualPower: `g_out = cos(t * pi/2)`, `g_in = sin(t * pi/2)`
//!   (constant-power; `g_out^2 + g_in^2 == 1`).
//!
//! Gains are a function of the ABSOLUTE frame index, so feeding the
//! overlap in any block split yields sample-identical output. Frame
//! `k` (0-based, counting from the start of the overlap) mixes at
//! `t = (k + 1) / total`: the last mixed frame lands exactly on
//! `t = 1` (pure incoming), and after `total` frames the fade reports
//! done. The caller then passes any remaining incoming through
//! unmixed; the crossfader is no longer invoked.
//!
//! Honesty rules, same as the DSP layer:
//!
//! - Non-finite samples on either side are silenced to zero before
//!   mixing, so one bad sample cannot poison later frames; output is
//!   finite on return.
//! - Gains are identical per channel; L-only/R-only signals stay in
//!   lane (no remixing, no crosstalk).

use serde::{Deserialize, Serialize};
use std::f64::consts::FRAC_PI_2;

/// Crossfade gain law. EqualGain and Linear are both linear amplitude
/// ramps in this engine's seam; EqualPower is the constant-power
/// cos/sin law.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MixCurve {
    EqualPower,
    EqualGain,
    Linear,
}

/// Gain pair `(g_out, g_in)` at progress `t`. `t` is clamped to
/// `[0, 1]`: `t = 0` is pure outgoing, `t = 1` pure incoming.
pub fn gains(curve: MixCurve, t: f64) -> (f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let (g_out, g_in) = match curve {
        MixCurve::Linear | MixCurve::EqualGain => (1.0 - t, t),
        MixCurve::EqualPower => {
            let a = t * FRAC_PI_2;
            (a.cos(), a.sin())
        }
    };
    (g_out as f32, g_in as f32)
}

#[inline]
fn clean(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

/// Frame-by-frame overlap mixer over a fixed total frame count.
pub struct Crossfader {
    total_frames: u64,
    done_frames: u64,
    channels: usize,
    curve: MixCurve,
}

impl Crossfader {
    /// Construct for `total_frames` overlap frames, `channels`
    /// interleaved channels. `total_frames` must be `> 0`, channels
    /// 1 or 2 (matching the engine's output layouts).
    pub fn new(total_frames: u64, curve: MixCurve, channels: usize) -> Result<Self, String> {
        if total_frames == 0 {
            return Err("crossfade total_frames must be > 0".into());
        }
        if !(1..=2).contains(&channels) {
            return Err(format!("crossfade channels must be 1 or 2, got {channels}"));
        }
        Ok(Self {
            total_frames,
            done_frames: 0,
            channels,
            curve,
        })
    }

    /// Total overlap frames requested.
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Frames mixed so far.
    pub fn done_frames(&self) -> u64 {
        self.done_frames
    }

    /// Frames still unmixed.
    pub fn remaining(&self) -> u64 {
        self.total_frames.saturating_sub(self.done_frames)
    }

    /// True once `total_frames` have been mixed; further incoming
    /// passes through unmixed by the caller.
    pub fn is_done(&self) -> bool {
        self.done_frames >= self.total_frames
    }

    /// Progress `done / total` in `0.0..=1.0`.
    pub fn progress(&self) -> f64 {
        (self.done_frames as f64 / self.total_frames as f64).clamp(0.0, 1.0)
    }

    /// Gain law of this instance.
    pub fn curve(&self) -> MixCurve {
        self.curve
    }

    /// Channel count of this instance.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Mix up to `remaining()` frames of `outgoing` (already queued
    /// tail) against the head of `incoming`, appending the mixed
    /// frames to `out`. Both sides must hold whole frames for this
    /// instance's channel count. Returns the frames mixed (the
    /// minimum of outgoing frames, incoming frames, and remaining).
    /// A done fader mixes nothing and leaves `out` untouched.
    pub fn process(
        &mut self,
        outgoing: &[f32],
        incoming: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<usize, String> {
        if !outgoing.len().is_multiple_of(self.channels)
            || !incoming.len().is_multiple_of(self.channels)
        {
            return Err("crossfade input length must be a whole number of frames".into());
        }
        let take = (outgoing.len() / self.channels)
            .min(incoming.len() / self.channels)
            .min(self.remaining() as usize);
        out.reserve(take * self.channels);
        for i in 0..take {
            // Absolute index: block splits cannot change the gains.
            let t = (self.done_frames + i as u64 + 1) as f64 / self.total_frames as f64;
            let (g_out, g_in) = gains(self.curve, t);
            for ch in 0..self.channels {
                let o = clean(outgoing[i * self.channels + ch]);
                let n = clean(incoming[i * self.channels + ch]);
                let mixed = f64::from(g_out) * f64::from(o) + f64::from(g_in) * f64::from(n);
                out.push(if mixed.is_finite() { mixed as f32 } else { 0.0 });
            }
        }
        self.done_frames += take as u64;
        Ok(take)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::SQRT_2;

    const EPS: f64 = 1e-6;

    #[test]
    fn rejects_bad_construction() {
        assert!(Crossfader::new(0, MixCurve::Linear, 2).is_err());
        assert!(Crossfader::new(10, MixCurve::Linear, 0).is_err());
        assert!(Crossfader::new(10, MixCurve::Linear, 3).is_err());
        assert!(Crossfader::new(1, MixCurve::EqualPower, 1).is_ok());
    }

    #[test]
    fn gain_laws_at_endpoints_midpoint_and_power_sum() {
        for curve in [MixCurve::Linear, MixCurve::EqualGain, MixCurve::EqualPower] {
            let (g_out, g_in) = gains(curve, 0.0);
            assert!((f64::from(g_out) - 1.0).abs() < EPS, "{curve:?} t=0 out");
            assert!(f64::from(g_in).abs() < EPS, "{curve:?} t=0 in");
            let (g_out, g_in) = gains(curve, 1.0);
            assert!(f64::from(g_out).abs() < EPS, "{curve:?} t=1 out");
            assert!((f64::from(g_in) - 1.0).abs() < EPS, "{curve:?} t=1 in");
        }
        // Linear midpoint is exactly half; EqualPower midpoint is sqrt(2)/2.
        let (g_out, g_in) = gains(MixCurve::Linear, 0.5);
        assert!((f64::from(g_out) - 0.5).abs() < EPS);
        assert!((f64::from(g_in) - 0.5).abs() < EPS);
        let (g_out, g_in) = gains(MixCurve::EqualGain, 0.5);
        assert!((f64::from(g_out) - 0.5).abs() < EPS);
        assert!((f64::from(g_in) - 0.5).abs() < EPS);
        let (g_out, g_in) = gains(MixCurve::EqualPower, 0.5);
        assert!((f64::from(g_out) - SQRT_2 / 2.0).abs() < EPS, "{g_out}");
        assert!((f64::from(g_in) - SQRT_2 / 2.0).abs() < EPS, "{g_in}");
        // EqualPower keeps constant power across the sweep.
        for i in 0..=20 {
            let (g_out, g_in) = gains(MixCurve::EqualPower, i as f64 / 20.0);
            let sum = f64::from(g_out) * f64::from(g_out) + f64::from(g_in) * f64::from(g_in);
            assert!((sum - 1.0).abs() < EPS, "t={} sum={sum}", i as f64 / 20.0);
        }
        // Out-of-range progress clamps instead of extrapolating.
        assert_eq!(gains(MixCurve::Linear, -0.5), gains(MixCurve::Linear, 0.0));
        assert_eq!(gains(MixCurve::Linear, 1.5), gains(MixCurve::Linear, 1.0));
    }

    #[test]
    fn constant_signal_midpoint_matches_curve_math() {
        // Outgoing = 1.0, incoming = 0.0: output is the outgoing gain.
        for (curve, expected) in [
            (MixCurve::Linear, 0.5),
            (MixCurve::EqualGain, 0.5),
            (MixCurve::EqualPower, SQRT_2 / 2.0),
        ] {
            let total = 100u64;
            let outgoing = vec![1.0f32; total as usize];
            let incoming = vec![0.0f32; total as usize];
            let mut fader = Crossfader::new(total, curve, 1).unwrap();
            let mut out = Vec::new();
            assert_eq!(fader.process(&outgoing, &incoming, &mut out).unwrap(), 100);
            // Frame 49 (0-based) mixes at t = 50/100 = 0.5 exactly.
            assert!(
                (f64::from(out[49]) - expected).abs() < EPS,
                "{curve:?} mid={}",
                out[49]
            );
            assert!(fader.is_done());
            assert_eq!(fader.progress(), 1.0);
        }
    }

    fn run_split(
        total: u64,
        curve: MixCurve,
        channels: usize,
        outgoing: &[f32],
        incoming: &[f32],
        splits: &[usize],
    ) -> Vec<f32> {
        let mut fader = Crossfader::new(total, curve, channels).unwrap();
        let mut out = Vec::new();
        let mut o = 0usize;
        let mut n = 0usize;
        for &frames in splits {
            let o_take = frames.min(outgoing.len() / channels - o) * channels;
            let n_take = frames.min(incoming.len() / channels - n) * channels;
            let take = o_take.min(n_take);
            fader
                .process(&outgoing[o..o + take], &incoming[n..n + take], &mut out)
                .unwrap();
            o += take;
            n += take;
        }
        // Drain whatever the splits did not cover.
        fader
            .process(&outgoing[o..], &incoming[n..], &mut out)
            .unwrap();
        out
    }

    #[test]
    fn block_split_invariance() {
        let total = 1000u64;
        let channels = 2usize;
        let mut outgoing = Vec::with_capacity(total as usize * channels);
        let mut incoming = Vec::with_capacity(total as usize * channels);
        for f in 0..total as usize {
            outgoing.push((f as f32 / total as f32) * 0.8);
            outgoing.push(-(f as f32 / total as f32) * 0.4);
            incoming.push(0.6 - (f as f32 / total as f32) * 0.6);
            incoming.push(((f * 7) as f32 / total as f32).sin() * 0.5);
        }
        for curve in [MixCurve::Linear, MixCurve::EqualGain, MixCurve::EqualPower] {
            let whole = run_split(total, curve, channels, &outgoing, &incoming, &[1000]);
            let split = run_split(
                total,
                curve,
                channels,
                &outgoing,
                &incoming,
                &[1, 7, 13, 99, 250, 3, 627],
            );
            assert_eq!(whole.len(), total as usize * channels);
            assert_eq!(whole, split, "{curve:?} split mismatch");
        }
    }

    #[test]
    fn completion_stops_consuming_incoming() {
        let mut fader = Crossfader::new(4, MixCurve::Linear, 1).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            fader
                .process(&[1.0, 1.0, 1.0, 1.0], &[0.0, 0.0, 0.0, 0.0], &mut out)
                .unwrap(),
            4
        );
        assert!(fader.is_done());
        assert_eq!(fader.remaining(), 0);
        assert_eq!(fader.done_frames(), 4);
        // Extra incoming is not consumed: out untouched, nothing mixed.
        let len = out.len();
        assert_eq!(
            fader.process(&[1.0, 1.0], &[9.0, 9.0], &mut out).unwrap(),
            0
        );
        assert_eq!(out.len(), len);
        assert!(!out.contains(&9.0));
    }

    #[test]
    fn stereo_gains_identical_and_lanes_stay_separate() {
        // L-only outgoing against R-only incoming: energy must stay
        // in lane, with identical per-channel gains.
        let total = 8u64;
        let mut left_out = Vec::new();
        let mut right_out = Vec::new();
        for curve in [MixCurve::Linear, MixCurve::EqualPower] {
            let outgoing: Vec<f32> = (0..total).flat_map(|_| [0.8f32, 0.0f32]).collect();
            let incoming: Vec<f32> = (0..total).flat_map(|_| [0.0f32, 0.6f32]).collect();
            let mut fader = Crossfader::new(total, curve, 2).unwrap();
            let mut out = Vec::new();
            fader.process(&outgoing, &incoming, &mut out).unwrap();
            for f in 0..total as usize {
                let t = (f as u64 + 1) as f64 / total as f64;
                let (g_out, g_in) = gains(curve, t);
                // Left lane carries only scaled outgoing, right only scaled incoming.
                assert!((f64::from(out[f * 2]) - f64::from(g_out) * 0.8).abs() < 1e-6);
                assert!((f64::from(out[f * 2 + 1]) - f64::from(g_in) * 0.6).abs() < 1e-6);
            }
            left_out.push(out.iter().step_by(2).copied().collect::<Vec<_>>());
            right_out.push(out.iter().skip(1).step_by(2).copied().collect::<Vec<_>>());
        }
        assert_ne!(left_out[0], left_out[1]);
    }

    #[test]
    fn non_finite_silenced_without_poisoning() {
        let mut fader = Crossfader::new(6, MixCurve::EqualPower, 1).unwrap();
        let outgoing = [1.0, f32::NAN, 1.0, f32::INFINITY, 1.0, f32::NEG_INFINITY];
        let incoming = [f32::INFINITY, 0.5, f32::NAN, 0.5, 0.5, 0.5];
        let mut out = Vec::new();
        assert_eq!(fader.process(&outgoing, &incoming, &mut out).unwrap(), 6);
        assert!(out.iter().all(|x| x.is_finite()), "{out:?}");
        // Frame 1 (0-based): outgoing NaN silenced to 0, incoming 0.5 survives.
        let t = 2.0 / 6.0;
        let (_, g_in) = gains(MixCurve::EqualPower, t);
        assert!((f64::from(out[1]) - f64::from(g_in) * 0.5).abs() < 1e-6);
        // A fresh fader over clean signals matches a post-garbage fader:
        // garbage was silenced, never latched.
        let mut a = Crossfader::new(4, MixCurve::Linear, 1).unwrap();
        let mut dirty_out = Vec::new();
        a.process(&[f32::NAN, 1.0], &[1.0, 1.0], &mut dirty_out)
            .unwrap();
        let mut b = Crossfader::new(4, MixCurve::Linear, 1).unwrap();
        let mut fresh_out = Vec::new();
        b.process(&[0.0, 1.0], &[1.0, 1.0], &mut fresh_out).unwrap();
        assert_eq!(dirty_out, fresh_out);
    }

    #[test]
    fn rejects_partial_frames() {
        let mut fader = Crossfader::new(4, MixCurve::Linear, 2).unwrap();
        let mut out = Vec::new();
        assert!(fader.process(&[1.0], &[0.0, 0.0], &mut out).is_err());
        assert!(fader.process(&[1.0, 1.0], &[0.0], &mut out).is_err());
        assert_eq!(fader.done_frames(), 0);
    }
}
