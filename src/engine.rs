//! Audio-engine support.
//!
//! `Resampler` is a streaming, windowed-sinc low-pass resampler. Its symmetric
//! 64-tap FIR rejects frequencies above the lower Nyquist frequency before
//! decimation. Unlike scipy's `resample_poly`, it keeps filter history between
//! callbacks and consequently has a small fixed input-to-output latency.

use std::collections::VecDeque;

#[cfg(target_os = "macos")]
#[path = "engine_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::Engine;

#[cfg(not(target_os = "macos"))]
pub struct Engine;
#[cfg(not(target_os = "macos"))]
impl Engine {
    pub fn start(_voice_processing: bool, _rate_out: u32) -> Result<Self, &'static str> {
        Err("Unsupported: AVAudioEngine requires macOS")
    }
}

/// Converts arbitrary mono input chunks into fixed-size frames at a chosen output rate.
pub struct Resampler {
    rate: u32,
    out_rate: u32,
    frame_len: usize,
    input: VecDeque<f32>,
    base: i64,
    next_num: u64,
    output: Vec<f32>,
}

impl Resampler {
    pub fn new(input_rate: u32) -> Result<Self, &'static str> {
        Self::with_output(input_rate, 16_000, 320)
    }

    pub fn with_output(
        input_rate: u32,
        out_rate: u32,
        frame_len: usize,
    ) -> Result<Self, &'static str> {
        if input_rate == 0 || out_rate == 0 || frame_len == 0 {
            return Err("rates and frame length must be nonzero");
        }
        Ok(Self {
            rate: input_rate,
            out_rate,
            frame_len,
            input: VecDeque::new(),
            base: 0,
            next_num: 0,
            output: Vec::with_capacity(frame_len),
        })
    }

    /// Feed samples and receive any newly completed output frames.
    pub fn push_frames(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.input.extend(samples.iter().copied());
        let mut frames = Vec::new();
        const HALF: i64 = 32;
        let cutoff = (self.out_rate as f64 / self.rate as f64).min(1.0);
        loop {
            let center = (self.next_num / self.out_rate as u64) as i64;
            if center + HALF >= self.base + self.input.len() as i64 {
                break;
            }
            let pos = self.next_num as f64 / self.out_rate as f64;
            let mut sum = 0.0;
            let mut weight = 0.0;
            for i in (center - HALF + 1)..=(center + HALF) {
                let x = pos - i as f64;
                let window = 0.5 + 0.5 * (std::f64::consts::PI * x / HALF as f64).cos();
                let z = std::f64::consts::PI * x * cutoff;
                let kernel = cutoff * if z.abs() < 1e-12 { 1.0 } else { z.sin() / z } * window;
                let sample = if i < 0 {
                    0.0
                } else {
                    self.input[(i - self.base) as usize] as f64
                };
                sum += sample * kernel;
                weight += kernel;
            }
            self.output.push((sum / weight) as f32);
            if self.output.len() == self.frame_len {
                frames.push(self.output.clone());
                self.output.clear();
            }
            self.next_num += self.rate as u64;
            let keep = (self.next_num / self.out_rate as u64) as i64 - HALF;
            while self.base < keep && !self.input.is_empty() {
                self.input.pop_front();
                self.base += 1;
            }
        }
        frames
    }

    /// Feed samples and receive any newly completed 320-sample 16 kHz frames.
    pub fn push(&mut self, samples: &[f32]) -> Vec<[f32; 320]> {
        self.push_frames(samples)
            .into_iter()
            .map(|frame| frame.try_into().expect("320-sample frame"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_tone_and_chunk_boundaries() {
        let input: Vec<_> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut a = Resampler::new(48_000).unwrap();
        let expected = a.push(&input);
        let mut b = Resampler::new(48_000).unwrap();
        let actual: Vec<_> = input.chunks(173).flat_map(|x| b.push(x)).collect();
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 49);
        let power = actual.iter().skip(1).flatten().map(|x| x * x).sum::<f32>() / (48 * 320) as f32;
        assert!((power - 0.5).abs() < 0.01);
    }
    #[test]
    fn rejects_aliasing() {
        let input: Vec<_> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 12_000.0 * i as f32 / 48_000.0).sin())
            .collect();
        let output = Resampler::new(48_000).unwrap().push(&input);
        let peak = output
            .iter()
            .skip(1)
            .flatten()
            .fold(0.0_f32, |m, x| m.max(x.abs()));
        assert!(peak < 0.01, "{peak}");
    }
    #[test]
    fn configurable_output_rate_and_frame_size() {
        let input: Vec<_> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut resampler = Resampler::with_output(48_000, 24_000, 480).unwrap();
        let frames = resampler.push_frames(&input);
        assert_eq!(frames.len(), 49);
        assert!(frames.iter().all(|frame| frame.len() == 480));
        let power =
            frames.iter().flatten().map(|x| x * x).sum::<f32>() / (49 * 480) as f32;
        assert!((power - 0.5).abs() < 0.01);
    }
}
