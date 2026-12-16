//! Procedural earcons matching the reference terminal client.
use std::f64::consts::PI;

pub const PEAK: f64 = 0.12589254117941673;
pub const GUARD_AFTER: f64 = 0.15;
pub const START_LATENCY: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Earcon {
    Ready,
    Pop,
    Tick,
    Tool,
    Interrupted,
    Error,
    Goodbye,
}

fn envelope(n: usize, sr: f64, attack: f64, tau: Option<f64>, release: f64) -> Vec<f64> {
    let a = ((attack * sr) as usize).max(1);
    let r = ((release * sr) as usize).max(1).min(n);
    (0..n)
        .map(|i| {
            let mut e = if i < a {
                0.5 - 0.5 * (PI * i as f64 / a as f64).cos()
            } else {
                1.0
            };
            if let Some(tau) = tau {
                e *= (-(i as f64) / sr / tau).exp();
            }
            if i >= n - r {
                e *= 0.5 + 0.5 * (PI * (i - (n - r)) as f64 / (r - 1).max(1) as f64).cos();
            }
            e
        })
        .collect()
}
fn tone(
    freq: f64,
    dur: f64,
    sr: f64,
    partials: &[f64],
    attack: f64,
    tau: Option<f64>,
    release: f64,
) -> Vec<f64> {
    let n = (dur * sr) as usize;
    envelope(n, sr, attack, tau, release)
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            e * partials
                .iter()
                .enumerate()
                .map(|(k, a)| a * (2.0 * PI * freq * (k + 1) as f64 * i as f64 / sr).sin())
                .sum::<f64>()
        })
        .collect()
}
fn mix(total: f64, sr: f64, parts: &[(f64, Vec<f64>)]) -> Vec<f64> {
    let mut out = vec![0.0; (total * sr) as usize];
    for (offset, samples) in parts {
        let start = (offset * sr) as usize;
        for (dst, src) in out.iter_mut().skip(start).zip(samples) {
            *dst += src;
        }
    }
    out
}
/// Synthesize a mono earcon at `sample_rate`; volume is clamped to 0..=1.
pub fn synthesize(kind: Earcon, sample_rate: u32, volume: f32) -> Vec<f32> {
    let sr = sample_rate as f64;
    if sample_rate < 1000 {
        return Vec::new();
    }
    let bell = &[1.0, 0.25];
    let (raw, gain) = match kind {
        Earcon::Ready => (
            mix(
                0.18,
                sr,
                &[
                    (0.0, tone(660.0, 0.09, sr, bell, 0.005, Some(0.05), 0.02)),
                    (0.08, tone(880.0, 0.10, sr, bell, 0.005, Some(0.05), 0.03)),
                ],
            ),
            1.0,
        ),
        Earcon::Pop => {
            let n = (0.06 * sr) as usize;
            let env = envelope(n, sr, 0.004, Some(0.02), 0.015);
            let mut phase = 0.0;
            (
                env.into_iter()
                    .enumerate()
                    .map(|(i, e)| {
                        phase += 560.0 - 40.0 * i as f64 / (n - 1) as f64;
                        (2.0 * PI * phase / sr).sin() * e
                    })
                    .collect(),
                1.0,
            )
        }
        Earcon::Tick => {
            let n = (0.04 * sr) as usize;
            (
                (0..n)
                    .map(|i| {
                        (2.0 * PI * 1000.0 * i as f64 / sr).sin()
                            * (0.5 - 0.5 * (2.0 * PI * i as f64 / (n - 1) as f64).cos()).powi(2)
                    })
                    .collect(),
                0.5,
            )
        }
        Earcon::Tool => (
            mix(
                0.12,
                sr,
                &[
                    (
                        0.0,
                        tone(1200.0, 0.05, sr, &[1.0, 0.15], 0.003, Some(0.02), 0.015),
                    ),
                    (
                        0.07,
                        tone(900.0, 0.05, sr, &[1.0, 0.15], 0.003, Some(0.02), 0.015),
                    ),
                ],
            ),
            1.0,
        ),
        Earcon::Interrupted => (
            mix(
                0.15,
                sr,
                &[
                    (
                        0.0,
                        tone(880.0, 0.07, sr, &[1.0, 0.4, 0.15], 0.005, Some(0.04), 0.02),
                    ),
                    (
                        0.06,
                        tone(587.0, 0.09, sr, &[1.0, 0.4, 0.15], 0.005, Some(0.05), 0.03),
                    ),
                ],
            ),
            1.0,
        ),
        Earcon::Error => {
            let buzz: Vec<_> = tone(220.0, 0.12, sr, &[1.0, 0.35, 0.2, 0.1], 0.012, None, 0.03)
                .into_iter()
                .enumerate()
                .map(|(i, x)| {
                    x * (1.0 - 0.25 * (0.5 + 0.5 * (2.0 * PI * 30.0 * i as f64 / sr).sin()))
                })
                .collect();
            (mix(0.28, sr, &[(0.0, buzz.clone()), (0.16, buzz)]), 0.8)
        }
        Earcon::Goodbye => (
            mix(
                0.35,
                sr,
                &[
                    (0.0, tone(880.0, 0.13, sr, bell, 0.005, Some(0.07), 0.03)),
                    (0.11, tone(660.0, 0.13, sr, bell, 0.005, Some(0.07), 0.03)),
                    (0.22, tone(440.0, 0.13, sr, bell, 0.005, Some(0.08), 0.05)),
                ],
            ),
            1.0,
        ),
    };
    let max = raw.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    raw.into_iter()
        .map(|x| (x / max * PEAK * gain * volume.clamp(0.0, 1.0) as f64) as f32)
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn levels_and_lengths() {
        for (kind, duration, gain) in [
            (Earcon::Ready, 0.18, 1.0),
            (Earcon::Pop, 0.06, 1.0),
            (Earcon::Tick, 0.04, 0.5),
            (Earcon::Tool, 0.12, 1.0),
            (Earcon::Interrupted, 0.15, 1.0),
            (Earcon::Error, 0.28, 0.8),
            (Earcon::Goodbye, 0.35, 1.0),
        ] {
            let x = synthesize(kind, 48000, 1.0);
            assert_eq!(x.len(), (48000.0 * duration) as usize);
            let peak = x.iter().fold(0.0_f32, |a, b| a.max(b.abs()));
            assert!((peak as f64 - PEAK * gain).abs() < 1e-7);
            assert!(synthesize(kind, 48000, 0.0).iter().all(|x| *x == 0.0));
        }
    }
}
