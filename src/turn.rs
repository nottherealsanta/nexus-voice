//! Automatic-mode turn detection, driven by 20 ms 16 kHz frames.
use std::collections::VecDeque;

pub const FRAME_SAMPLES: usize = 320;
const CHECK_AFTER: usize = 19;
const LATE_CHECK_AFTER: usize = 60;
const FRAME_MS: u64 = 20;
const FALLBACK: usize = 125;
const MAX_CAPTURE: usize = 750;
const MAX_PAUSE: usize = 60;

pub type Frame = [f32; FRAME_SAMPLES];
#[derive(Debug, PartialEq)]
pub enum Action {
    Calibrated,
    CaptureStarted { interrupted: bool },
    Interrupt,
    BargeFrame(Box<Frame>),
    PlaybackStopped,
    Fallback,
    Check { id: u64, samples: Vec<f32>, trailing_ms: u32 },
    Send(Vec<f32>),
}

#[derive(Default)]
pub struct TurnDetector {
    noise: VecDeque<f64>,
    floor: Option<f64>,
    noise_tick: usize,
    calibrated: bool,
    recent: VecDeque<Frame>,
    capture: Option<Vec<Frame>>,
    voiced: usize,
    trailing: usize,
    buffered: usize,
    loud_run: usize,
    pause: u64,
    capture_id: u64,
    barge_armed: bool,
}

impl TurnDetector {
    pub fn new() -> Self {
        Self::default()
    }
    fn reset_capture(&mut self) {
        self.capture = None;
        self.recent.clear();
        self.voiced = 0;
        self.capture_id += 1;
    }
    fn begin(&mut self) {
        self.capture = Some(self.recent.iter().copied().collect());
        self.trailing = 0;
        self.buffered = 0;
        self.pause = 0;
        self.loud_run = 0;
        self.capture_id += 1;
    }
    /// Retain the recent microphone onset when the server detects a barge.
    pub fn server_barge(&mut self) {
        self.voiced = 8;
        self.barge_armed = false;
        self.begin();
    }
    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }
    fn audio(&self) -> Vec<f32> {
        let capture = self.capture.as_ref().unwrap();
        let end = capture
            .len()
            .saturating_sub(self.buffered.saturating_sub(8));
        capture[..end].iter().flatten().copied().collect()
    }
    fn finish(&mut self, actions: &mut Vec<Action>) {
        if self.capture.is_some() && self.voiced >= 7 {
            actions.push(Action::Send(self.audio()));
            self.reset_capture();
        }
    }
    /// Complete a previous check. `id` identifies the capture and pause in which it was issued.
    pub fn check_result(&mut self, id: u64, finished: bool) -> Vec<Action> {
        let mut actions = Vec::new();
        let base = self.capture_id.wrapping_mul(1024).wrapping_add(self.pause);
        if (id >> 1) == base && finished && self.loud_run == 0 {
            self.finish(&mut actions);
        }
        actions
    }
    fn check_id(&self, late: bool) -> u64 {
        self.capture_id
            .wrapping_mul(1024)
            .wrapping_add(self.pause)
            .wrapping_mul(2)
            .wrapping_add(u64::from(late))
    }
    /// `playing` includes the reference's 120 ms tail; `audible` excludes it.
    /// `guarded` covers earcon playback and its 150 ms tail.
    pub fn frame(
        &mut self,
        frame: Frame,
        playing: bool,
        audible: bool,
        active_turn: bool,
        trelis: bool,
        guarded: bool,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        if guarded && self.capture.is_none() {
            self.voiced = 0;
            return out;
        }
        let rms =
            (frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / FRAME_SAMPLES as f64).sqrt();
        if !playing {
            self.noise.push_back(rms);
            if self.noise.len() > 60 {
                self.noise.pop_front();
            }
            if self.noise.len() < 15 {
                return out;
            }
            self.noise_tick += 1;
            if self.floor.is_none() || self.noise_tick >= 5 {
                let mut sorted: Vec<_> = self.noise.iter().copied().collect();
                sorted.sort_by(f64::total_cmp);
                let estimate = sorted[sorted.len() / 5];
                self.floor = Some(if self.capture.is_some() {
                    self.floor.unwrap_or(estimate).min(estimate)
                } else {
                    estimate
                });
                self.noise_tick = 0;
            }
            if !self.calibrated {
                self.calibrated = true;
                out.push(Action::Calibrated);
            }
        }
        let floor = self.floor.unwrap_or(0.0);
        let loud = rms
            > (if playing { 0.020_f64 } else { 0.012_f64 })
                .max(floor * 1.7)
                .max(floor + 0.004);
        if self.capture.is_none() {
            self.recent.push_back(frame);
            if self.recent.len() > if trelis && playing { 30 } else { 10 } {
                self.recent.pop_front();
            }
            if trelis {
                if audible {
                    self.barge_armed = true;
                    out.push(Action::BargeFrame(Box::new(frame)));
                } else if self.barge_armed {
                    self.barge_armed = false;
                    out.push(Action::PlaybackStopped);
                }
                if playing {
                    return out;
                }
            }
            self.voiced = if loud { self.voiced + 1 } else { 0 };
            if self.voiced >= if playing { 5 } else { 3 } {
                if active_turn {
                    out.push(Action::Interrupt);
                }
                self.begin();
                out.push(Action::CaptureStarted {
                    interrupted: active_turn,
                });
            }
            return out;
        }
        if self.capture.as_ref().unwrap().len() >= MAX_CAPTURE {
            if self.voiced >= 7 {
                self.finish(&mut out);
            } else {
                self.reset_capture();
            }
            return out;
        }
        self.loud_run = if loud { self.loud_run + 1 } else { 0 };
        let speaking = loud && (self.trailing == 0 || self.loud_run >= 3);
        if speaking {
            self.capture.as_mut().unwrap().push(frame);
            self.voiced += if self.trailing > 0 { self.loud_run } else { 1 };
            self.buffered = 0;
            if self.trailing > 0 {
                self.pause += 1;
            }
        } else if loud || self.buffered < MAX_PAUSE {
            self.capture.as_mut().unwrap().push(frame);
            self.buffered += 1;
        }
        self.trailing = if speaking { 0 } else { self.trailing + 1 };
        if self.trailing >= FALLBACK && self.loud_run == 0 {
            if self.voiced >= 7 {
                out.push(Action::Fallback);
                self.finish(&mut out);
            } else {
                self.reset_capture();
            }
        } else if self.trailing == CHECK_AFTER || self.trailing == LATE_CHECK_AFTER {
            if self.voiced >= 7 {
                let samples = self.audio();
                out.push(Action::Check {
                    id: self.check_id(self.trailing == LATE_CHECK_AFTER),
                    samples: samples[samples.len().saturating_sub(128_000)..].to_vec(),
                    trailing_ms: (self.trailing as u64 * FRAME_MS) as u32,
                });
            } else {
                self.reset_capture();
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unfinished_waits_for_fallback() {
        let mut d = TurnDetector::new();
        for _ in 0..20 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        for _ in 0..10 {
            d.frame([0.1; 320], false, false, false, false, false);
        }
        let mut id = 0;
        for _ in 0..19 {
            for a in d.frame([0.0; 320], false, false, false, false, false) {
                if let Action::Check { id: n, .. } = a {
                    id = n;
                } else {
                    assert!(!matches!(a, Action::Send(_)));
                }
            }
        }
        assert_ne!(id, 0);
        assert!(d.check_result(id, false).is_empty());
        for _ in 19..124 {
            assert!(!d
                .frame([0.0; 320], false, false, false, false, false)
                .iter()
                .any(|a| matches!(a, Action::Send(_))));
        }
        assert!(d
            .frame([0.0; 320], false, false, false, false, false)
            .iter()
            .any(|a| matches!(a, Action::Send(_))));
    }
    #[test]
    fn long_pause_checks_again_at_1200_ms() {
        let mut d = TurnDetector::new();
        for _ in 0..20 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        for _ in 0..10 {
            d.frame([0.1; 320], false, false, false, false, false);
        }
        let mut checks = Vec::new();
        for _ in 0..65 {
            for a in d.frame([0.0; 320], false, false, false, false, false) {
                if let Action::Check { id, trailing_ms, .. } = a {
                    checks.push((id, trailing_ms));
                }
            }
        }
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].1, 380);
        assert_eq!(checks[1].1, 1200);
        assert_ne!(checks[0].0, checks[1].0);
    }
    #[test]
    fn finished_first_check_skips_late_check() {
        let mut d = TurnDetector::new();
        for _ in 0..20 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        for _ in 0..10 {
            d.frame([0.1; 320], false, false, false, false, false);
        }
        let mut first_id = 0;
        for _ in 0..19 {
            for a in d.frame([0.0; 320], false, false, false, false, false) {
                if let Action::Check { id, .. } = a {
                    first_id = id;
                }
            }
        }
        assert_ne!(first_id, 0);
        let sent = d.check_result(first_id, true);
        assert!(sent.iter().any(|a| matches!(a, Action::Send(_))));
        for _ in 0..46 {
            assert!(!d
                .frame([0.0; 320], false, false, false, false, false)
                .iter()
                .any(|a| matches!(a, Action::Check { .. })));
        }
    }
    #[test]
    fn stale_late_result_ignored_after_finish() {
        let mut d = TurnDetector::new();
        for _ in 0..20 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        for _ in 0..10 {
            d.frame([0.1; 320], false, false, false, false, false);
        }
        let mut first_id = 0;
        for _ in 0..19 {
            for a in d.frame([0.0; 320], false, false, false, false, false) {
                if let Action::Check { id, .. } = a {
                    first_id = id;
                }
            }
        }
        assert!(d.check_result(first_id, true).iter().any(|a| matches!(a, Action::Send(_))));
        for _ in 0..46 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        assert!(d.check_result(first_id, true).is_empty());
    }
    #[test]
    fn guard_prevents_onset() {
        let mut d = TurnDetector::new();
        for _ in 0..20 {
            d.frame([0.0; 320], false, false, false, false, false);
        }
        for _ in 0..10 {
            assert!(d
                .frame([0.1; 320], false, false, false, false, true)
                .is_empty());
        }
    }
}
