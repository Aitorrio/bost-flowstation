//! Modulation accuracy of the generated downlink signal, measured the way ETSI TS 100 392-2
//! V3.10.1 clause 6.6.1.2 defines it for phase modulation:
//!
//! - the signal is observed through the ideal receive filter (root raised cosine, roll-off 0,35,
//!   symbol duration 500/9 µs, clauses 5.5 / 5.6), so transmit and receive filter together are
//!   a raised cosine Nyquist filter without inter-symbol interference at the symbol times;
//! - at the symbol times `Z(k) = C0 + C1·W(k)·(S(k) + E(k))` with `W(k) = exp(jkΘ)`; the test
//!   receiver estimates the symbol timing, `C0` (residual carrier), `C1` (amplitude and phase)
//!   and `Θ` (frequency offset), normalises `Z'(k)` and takes the vector error `Z'(k) − S(k)`;
//! - RMS vector error over a burst < 0,1, peak vector error < 0,3, |C0| < 5 % of |S(k)|.
//!
//! `S(k)` are the eight π/4-DQPSK points on the unit circle (clause 5.4), decided from the
//! measured symbols. In the model above `C0` is relative to `C1`, so `|C0/C1|` is compared with
//! the 5 %.

use crate::phy::components::dsp_types::*;

/// TETRA modulation rate (clause 5.2): 18 ksymbols/s.
pub const SYMBOL_RATE: RealSample = 18_000.0;
/// Roll-off of the TETRA modulation filter (clause 5.6).
pub const ROLL_OFF: RealSample = 0.35;
/// Half length of the receive filter in symbols.
pub const FILTER_SPAN_SYMBOLS: usize = 6;
/// Symbols in one burst (clause 9: a full slot is 255 symbols).
pub const BURST_SYMBOLS: usize = 255;

/// Result of one measurement.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorError {
    /// RMS vector error (fraction, ETSI limit 0,1).
    pub rms: RealSample,
    /// Largest vector error of one symbol (fraction, ETSI limit 0,3).
    pub peak: RealSample,
    /// |C0 / C1|: residual carrier relative to the symbol amplitude (ETSI limit 0,05).
    pub residual_carrier: RealSample,
    /// Frequency offset Θ in radians per symbol.
    pub theta: RealSample,
    /// Number of symbols measured.
    pub symbols: usize,
    /// Normalised symbols `Z'(k)` (unit circle = ideal), for the constellation display.
    pub points: Vec<ComplexSample>,
}

/// Root raised cosine pulse (roll-off 0,35) at `t` symbol durations, not normalised.
pub(crate) fn rrc(t: f64) -> f64 {
    let a = ROLL_OFF as f64;
    let pi = std::f64::consts::PI;
    if t.abs() < 1e-9 {
        1.0 - a + 4.0 * a / pi
    } else if (t.abs() - 1.0 / (4.0 * a)).abs() < 1e-9 {
        a / 2f64.sqrt() * ((1.0 + 2.0 / pi) * (pi / (4.0 * a)).sin() + (1.0 - 2.0 / pi) * (pi / (4.0 * a)).cos())
    } else {
        ((pi * t * (1.0 - a)).sin() + 4.0 * a * t * (pi * t * (1.0 + a)).cos()) / (pi * t * (1.0 - (4.0 * a * t).powi(2)))
    }
}

/// Root raised cosine impulse response sampled at `sample_rate`, ±`span` symbols, unit energy.
pub fn rrc_taps(sample_rate: RealSample, span: usize) -> Vec<RealSample> {
    let sps = (sample_rate / SYMBOL_RATE) as f64;
    let half = (span as f64 * sps).round() as isize;
    let mut taps: Vec<f64> = (-half..=half).map(|n| rrc(n as f64 / sps)).collect();
    let energy: f64 = taps.iter().map(|v| v * v).sum::<f64>().sqrt();
    for v in taps.iter_mut() {
        *v /= energy;
    }
    taps.into_iter().map(|v| v as RealSample).collect()
}

/// Convolve `samples` with the symmetric `taps` ("same" length, centred).
fn filter(samples: &[ComplexSample], taps: &[RealSample]) -> Vec<ComplexSample> {
    let half = taps.len() / 2;
    let n = samples.len();
    let mut out = vec![ComplexSample::ZERO; n];
    for (i, o) in out.iter_mut().enumerate() {
        let lo = i.saturating_sub(half);
        let hi = (i + half).min(n - 1);
        let mut acc = ComplexSample::ZERO;
        for j in lo..=hi {
            acc += samples[j] * taps[j + half - i];
        }
        *o = acc;
    }
    out
}

/// Linear interpolation of `y` at fractional index `t`.
fn at(y: &[ComplexSample], t: f64) -> Option<ComplexSample> {
    if t < 0.0 {
        return None;
    }
    let i = t.floor() as usize;
    if i + 1 >= y.len() {
        return None;
    }
    let f = (t - i as f64) as RealSample;
    Some(y[i] * (1.0 - f) + y[i + 1] * f)
}

/// Symbol values at `start + k·sps` for `count` symbols.
fn symbols_at(y: &[ComplexSample], start: f64, sps: f64, count: usize) -> Option<Vec<ComplexSample>> {
    (0..count).map(|k| at(y, start + k as f64 * sps)).collect()
}

/// How far the symbol magnitudes are from constant (π/4-DQPSK after the Nyquist filter sits
/// on a circle at the symbol times): normalised variance of |z|².
fn timing_cost(z: &[ComplexSample]) -> f64 {
    let p: Vec<f64> = z.iter().map(|v| v.norm_sqr() as f64).collect();
    let m = p.iter().sum::<f64>() / p.len() as f64;
    if m <= 0.0 {
        return f64::INFINITY;
    }
    p.iter().map(|v| (v - m).powi(2)).sum::<f64>() / p.len() as f64 / (m * m)
}

/// The nearest of the eight π/4-DQPSK points (multiples of π/4 on the unit circle).
fn decide(v: ComplexSample) -> ComplexSample {
    let step = std::f32::consts::FRAC_PI_4;
    let a = (v.im.atan2(v.re) / step).round() * step;
    ComplexSample { re: a.cos(), im: a.sin() }
}

fn cis(phase: f64) -> ComplexSample {
    ComplexSample { re: phase.cos() as RealSample, im: phase.sin() as RealSample }
}

/// Least squares fit of `z(k) = c0 + c1·x(k)`.
fn fit(z: &[ComplexSample], x: &[ComplexSample]) -> Option<(ComplexSample, ComplexSample)> {
    let n = z.len() as RealSample;
    let mut b = ComplexSample::ZERO;
    let mut d = 0.0;
    let mut r0 = ComplexSample::ZERO;
    let mut r1 = ComplexSample::ZERO;
    for (zk, xk) in z.iter().zip(x) {
        b += *xk;
        d += xk.norm_sqr();
        r0 += *zk;
        r1 += xk.conj() * *zk;
    }
    let det = n * d - b.norm_sqr();
    if det.abs() < 1e-12 {
        return None;
    }
    let c1 = (r1 * n - b.conj() * r0) / det;
    let c0 = (r0 - c1 * b) / n;
    (c1.norm() > 0.0).then_some((c0, c1))
}

/// Measure the vector error of `samples` (complex baseband of one carrier, centred on it) at
/// `sample_rate`. `taps` from [`rrc_taps`] for the same rate. `None` when the signal is too
/// short or carries no modulation.
pub fn measure(samples: &[ComplexSample], sample_rate: RealSample, taps: &[RealSample]) -> Option<VectorError> {
    let sps = (sample_rate / SYMBOL_RATE) as f64;
    if sps.is_nan() || sps < 2.0 {
        return None;
    }
    let y = filter(samples, taps);
    // Leave out the filter's run-in and run-out at both ends.
    let edge = (FILTER_SPAN_SYMBOLS as f64 + 1.0) * sps;
    let usable = y.len() as f64 - 2.0 * edge - sps;
    if usable < 64.0 * sps {
        return None;
    }
    let count = ((usable / sps).floor() as usize).min(BURST_SYMBOLS);

    // A residual carrier would disturb the timing search and the first decisions: take the
    // mean out for those (the fit below estimates C0 itself, on the unaltered symbols).
    let (lo, hi) = (edge as usize, (y.len() as f64 - edge) as usize);
    let mean = y[lo..hi].iter().fold(ComplexSample::ZERO, |a, b| a + *b) / (hi - lo) as RealSample;
    let yc: Vec<ComplexSample> = y.iter().map(|v| *v - mean).collect();

    // Symbol timing: coarse search over one symbol, then a finer one around the best.
    let mut best = (f64::INFINITY, 0.0);
    const COARSE: usize = 32;
    for p in 0..COARSE {
        let off = p as f64 * sps / COARSE as f64;
        let z = symbols_at(&yc, edge + off, sps, count)?;
        let c = timing_cost(&z);
        if c < best.0 {
            best = (c, off);
        }
    }
    let step = sps / COARSE as f64;
    for p in -8..=8 {
        let off = best.1 + p as f64 * step / 8.0;
        if let Some(z) = symbols_at(&yc, edge + off, sps, count) {
            let c = timing_cost(&z);
            if c < best.0 {
                best = (c, off);
            }
        }
    }
    let z = symbols_at(&y, edge + best.1, sps, count)?;

    // First decisions: the eighth power removes the modulation and leaves 8× the phase. A
    // frequency offset (a carrier off the SDR centre by its ppm correction) turns the phase
    // from symbol to symbol, so the rotation per symbol is taken out first: the phase step of
    // the eighth powers is 8·Θ, unambiguous up to ±π/8 per symbol (±1125 Hz).
    let zc = symbols_at(&yc, edge + best.1, sps, count)?;
    let p8: Vec<ComplexSample> = zc
        .iter()
        .map(|v| {
            let n = v.norm();
            let u = if n > 0.0 { *v / n } else { ComplexSample::ZERO };
            let u2 = u * u;
            let u4 = u2 * u2;
            u4 * u4
        })
        .collect();
    let step8: ComplexSample = p8.windows(2).map(|w| w[1] * w[0].conj()).fold(ComplexSample::ZERO, |a, b| a + b);
    let theta0 = step8.im.atan2(step8.re) as f64 / 8.0;
    let sum8: ComplexSample = p8.iter().enumerate().map(|(k, v)| *v * cis(-8.0 * theta0 * k as f64)).fold(ComplexSample::ZERO, |a, b| a + b);
    if sum8.norm() <= 0.0 {
        return None;
    }
    let phase0 = sum8.im.atan2(sum8.re) as f64 / 8.0;
    let mut s: Vec<ComplexSample> = zc.iter().enumerate().map(|(k, v)| decide(*v * cis(-(phase0 + theta0 * k as f64)))).collect();

    // Θ from the symbol-to-symbol rotation of Z(k)·S*(k), then C0, C1 by least squares;
    // a second pass decides again with the fitted model.
    let mut result = None;
    // Start C0 from the mean of the symbols (the modulation averages out to about zero).
    let mut c0_est = z.iter().fold(ComplexSample::ZERO, |a, b| a + *b) / z.len() as RealSample;
    for _ in 0..3 {
        let v: Vec<ComplexSample> = z.iter().zip(&s).map(|(zk, sk)| (*zk - c0_est) * sk.conj()).collect();
        let d: ComplexSample = v.windows(2).map(|w| w[1] * w[0].conj()).fold(ComplexSample::ZERO, |a, b| a + b);
        let theta = d.im.atan2(d.re) as f64;
        let x: Vec<ComplexSample> = s.iter().enumerate().map(|(k, sk)| *sk * cis(k as f64 * theta)).collect();
        let (c0, c1) = fit(&z, &x)?;
        let settled = (c0 - c0_est).norm() < 1e-4 * c1.norm();
        c0_est = c0;
        let zn: Vec<ComplexSample> = z
            .iter()
            .enumerate()
            .map(|(k, zk)| (*zk - c0) / (c1 * cis(k as f64 * theta)))
            .collect();
        let s_new: Vec<ComplexSample> = zn.iter().map(|v| decide(*v)).collect();
        let changed = s_new != s;
        s = s_new;
        let mut sum = 0.0f64;
        let mut peak = 0.0f32;
        for (a, b) in zn.iter().zip(&s) {
            let e = (*a - *b).norm();
            sum += (e as f64).powi(2);
            peak = peak.max(e);
        }
        result = Some(VectorError {
            rms: (sum / zn.len() as f64).sqrt() as RealSample,
            peak,
            residual_carrier: (c0 / c1).norm(),
            theta: theta as RealSample,
            symbols: zn.len(),
            points: zn,
        });
        if !changed && settled {
            break;
        }
    }
    result
}

/// Mix `samples` down by `offset_hz` (the carrier's offset from the SDR centre).
pub fn downconvert(samples: &[ComplexSample], offset_hz: f64, sample_rate: RealSample) -> Vec<ComplexSample> {
    let step = -std::f64::consts::TAU * offset_hz / sample_rate as f64;
    samples.iter().enumerate().map(|(n, s)| *s * cis(step * n as f64)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: RealSample = 600_000.0;

    /// A π/4-DQPSK signal through the transmit RRC filter at `FS`, evaluated exactly at every
    /// sample (no rounding of the symbol times), deterministic pseudo-random symbols.
    pub(crate) fn tetra_signal(symbols: usize) -> Vec<ComplexSample> {
        let sps = (FS / SYMBOL_RATE) as f64;
        let mut phase = 0i32;
        let mut lfsr: u32 = 0xACE1;
        let syms: Vec<ComplexSample> = (0..symbols)
            .map(|_| {
                lfsr = lfsr.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let step = [1, 3, -1, -3][((lfsr >> 16) & 3) as usize];
                phase = (phase + step).rem_euclid(8);
                cis(phase as f64 * std::f64::consts::FRAC_PI_4)
            })
            .collect();
        let n = (symbols as f64 * sps).ceil() as usize;
        let span = FILTER_SPAN_SYMBOLS as f64;
        (0..n)
            .map(|i| {
                let t = i as f64 / sps; // in symbols
                let lo = ((t - span).ceil().max(0.0)) as usize;
                let hi = ((t + span).floor() as usize).min(symbols - 1);
                let mut acc = ComplexSample::ZERO;
                for (k, sk) in syms.iter().enumerate().take(hi + 1).skip(lo) {
                    acc += *sk * rrc(t - k as f64) as RealSample;
                }
                acc
            })
            .collect()
    }

    #[test]
    fn rrc_has_unit_energy_and_is_symmetric() {
        let t = rrc_taps(FS, FILTER_SPAN_SYMBOLS);
        let e: f32 = t.iter().map(|v| v * v).sum();
        assert!((e - 1.0).abs() < 1e-4, "{e}");
        let n = t.len();
        for i in 0..n / 2 {
            assert!((t[i] - t[n - 1 - i]).abs() < 1e-6);
        }
    }

    #[test]
    fn an_ideal_signal_measures_close_to_zero() {
        let sig = tetra_signal(400);
        let ve = measure(&sig, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).expect("measured");
        assert_eq!(ve.symbols, BURST_SYMBOLS);
        assert!(ve.rms < 0.03, "rms {}", ve.rms);
        assert!(ve.peak < 0.1, "peak {}", ve.peak);
        assert!(ve.residual_carrier < 0.005, "c0 {}", ve.residual_carrier);
    }

    /// A constant added to the signal (the SDR's carrier leakage, or a TX DC offset) shows as
    /// C0 and is not counted as vector error, as clause 6.6.1.2 separates them.
    #[test]
    fn a_dc_offset_is_the_residual_carrier_not_vector_error() {
        let mut sig = tetra_signal(400);
        // Symbol amplitude after the receive filter is about the RMS of the filtered impulses;
        // measure it first and add 10 % of it as a constant.
        let base = measure(&sig, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
        let rms: f32 = (sig.iter().map(|v| v.norm_sqr()).sum::<f32>() / sig.len() as f32).sqrt();
        let dc = ComplexSample { re: 0.06 * rms, im: -0.08 * rms };
        for v in sig.iter_mut() {
            *v += dc;
        }
        let ve = measure(&sig, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
        // 0.06 and -0.08 of the RMS: about 0.1 of the symbol amplitude.
        assert!((ve.residual_carrier - 0.1).abs() < 0.02, "c0 {}", ve.residual_carrier);
        assert!((ve.rms - base.rms).abs() < 0.01, "rms {} vs {}", ve.rms, base.rms);
    }

    /// Seen on a station on 2026-12-15: a carrier 20 Hz or more off the SDR centre (its ppm
    /// correction) read 24 % RMS and a ring as constellation, on a clean signal.
    #[test]
    fn a_carrier_off_the_centre_measures_like_a_centred_one() {
        let clean = tetra_signal(400);
        let base = measure(&clean, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
        for hz in [5.0, 20.0, 50.0, 200.0, -500.0] {
            let shifted = downconvert(&clean, -hz, FS);
            let ve = measure(&shifted, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
            assert!((ve.rms - base.rms).abs() < 0.005, "{hz} Hz: rms {} vs {}", ve.rms, base.rms);
            assert!(ve.peak < 0.05, "{hz} Hz: peak {}", ve.peak);
            let want = std::f64::consts::TAU * hz / SYMBOL_RATE as f64;
            assert!((ve.theta as f64 - want).abs() < 1e-3, "{hz} Hz: theta {} vs {want}", ve.theta);
        }
    }

    #[test]
    fn rotation_gain_and_frequency_offset_are_taken_out() {
        let sig = tetra_signal(400);
        let theta = 0.002f64; // rad per symbol ≈ 5.7 Hz
        let sps = (FS / SYMBOL_RATE) as f64;
        let moved: Vec<ComplexSample> = sig
            .iter()
            .enumerate()
            .map(|(n, v)| *v * cis(0.7 + theta * n as f64 / sps) * 0.3)
            .collect();
        let ve = measure(&moved, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
        assert!(ve.rms < 0.03, "rms {}", ve.rms);
        assert!((ve.theta as f64 - theta).abs() < 2e-4, "theta {}", ve.theta);
    }

    /// Additive noise at -20 dB relative to the signal reads as about 10 % vector error.
    #[test]
    fn noise_reads_as_vector_error() {
        let sig = tetra_signal(400);
        let rms: f32 = (sig.iter().map(|v| v.norm_sqr()).sum::<f32>() / sig.len() as f32).sqrt();
        let mut lfsr: u32 = 7;
        let mut rnd = || {
            // sum of uniforms ≈ gaussian
            let mut acc = 0.0f32;
            for _ in 0..12 {
                lfsr = lfsr.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                acc += (lfsr >> 8) as f32 / (1u32 << 24) as f32;
            }
            acc - 6.0
        };
        // Noise power in the receive filter bandwidth: the filter passes about 18 kHz of the
        // 600 kHz, so scale white noise to give -20 dB after it.
        let k = rms * 0.1 * (FS / SYMBOL_RATE).sqrt() / 2f32.sqrt();
        let noisy: Vec<ComplexSample> = sig.iter().map(|v| *v + ComplexSample { re: rnd() * k, im: rnd() * k }).collect();
        let ve = measure(&noisy, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).unwrap();
        assert!(ve.rms > 0.05 && ve.rms < 0.2, "rms {}", ve.rms);
    }

    #[test]
    fn too_short_is_not_measured() {
        let sig = tetra_signal(40);
        assert!(measure(&sig, FS, &rrc_taps(FS, FILTER_SPAN_SYMBOLS)).is_none());
    }
}
