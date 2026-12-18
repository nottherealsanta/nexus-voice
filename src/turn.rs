//! Automatic-mode turn detection, driven by 20 ms 16 kHz frames.
use std::collections::VecDeque;

pub const FRAME_SAMPLES: usize = 320;
const CHECK_AFTER: usize = 19;
const LATE_CHECK_AFTER: usize = 60;
const FRAME_MS: u64 = 20;
const FALLBACK: usize = 125;
const MAX_CAPTURE: usize = 45 * 50;
const MAX_CAPTURE_LOOKBACK: usize = 100;
const MAX_PAUSE: usize = 60;
const DEFAULT_BARGE_RMS: f64 = 0.06;
const ECHO_FLOOR_ALPHA: f64 = 0.02;
const ECHO_GATE_FRAMES: usize = 2;

pub type Frame = [f32; FRAME_SAMPLES];

fn frame_rms(frame: &Frame) -> f64 {
    (frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / FRAME_SAMPLES as f64).sqrt()
}

fn trailing_silence_cut(capture: &[Frame], threshold: f64) -> Option<usize> {
    let start = capture.len().saturating_sub(MAX_CAPTURE_LOOKBACK);
    let mut cut = None;
    for (i, frame) in capture.iter().enumerate().skip(start) {
        if frame_rms(frame) <= threshold {
            cut = Some(i + 1);
        }
    }
    cut
}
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
    barge_floor: f64,
    barge_bypass: bool,
    echo_floor: f64,
    barge_pending: Vec<Frame>,
    barge_confirmed: bool,
}

fn env_barge_floor() -> f64 {
    std::env::var("NEXUS_VOICE_BARGE_RMS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_BARGE_RMS)
}

fn env_headphones() -> bool {
    std::env::var("NEXUS_LIVE_HEADPHONES").map(|value| value == "1").unwrap_or(false)
}

impl Default for TurnDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnDetector {
    pub fn new() -> Self {
        Self::with_echo_gate(env_barge_floor(), env_headphones())
    }
    pub fn with_echo_gate(barge_floor: f64, barge_bypass: bool) -> Self {
        Self {
            noise: VecDeque::new(),
            floor: None,
            noise_tick: 0,
            calibrated: false,
            recent: VecDeque::new(),
            capture: None,
            voiced: 0,
            trailing: 0,
            buffered: 0,
            loud_run: 0,
            pause: 0,
            capture_id: 0,
            barge_armed: false,
            barge_floor,
            barge_bypass,
            echo_floor: 0.0,
            barge_pending: Vec::new(),
            barge_confirmed: false,
        }
    }
    fn gate_barge_frame(&mut self, frame: Frame, rms: f64, out: &mut Vec<Action>) {
        if self.barge_bypass {
            out.push(Action::BargeFrame(Box::new(frame)));
            return;
        }
        self.echo_floor += (rms - self.echo_floor) * ECHO_FLOOR_ALPHA;
        let threshold = self.barge_floor.max(3.0 * self.echo_floor);
        if rms > threshold {
            if self.barge_confirmed {
                out.push(Action::BargeFrame(Box::new(frame)));
            } else {
                self.barge_pending.push(frame);
                if self.barge_pending.len() >= ECHO_GATE_FRAMES {
                    self.barge_confirmed = true;
                    for pending in self.barge_pending.drain(..) {
                        out.push(Action::BargeFrame(Box::new(pending)));
                    }
                }
            }
        } else {
            self.barge_confirmed = false;
            self.barge_pending.clear();
        }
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
        self.barge_pending.clear();
        self.barge_confirmed = false;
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
        let rms = frame_rms(&frame);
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
                    self.gate_barge_frame(frame, rms, &mut out);
                } else {
                    self.barge_pending.clear();
                    self.barge_confirmed = false;
                    if self.barge_armed {
                        self.barge_armed = false;
                        out.push(Action::PlaybackStopped);
                    }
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
                let threshold = (if playing { 0.020_f64 } else { 0.012_f64 })
                    .max(floor * 1.7)
                    .max(floor + 0.004);
                if let Some(cut) = trailing_silence_cut(self.capture.as_ref().unwrap(), threshold) {
                    self.capture.as_mut().unwrap().truncate(cut);
                    self.buffered = 0;
                }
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
    fn has_barge(actions: &[Action]) -> bool {
        actions.iter().any(|a| matches!(a, Action::BargeFrame(_)))
    }
    #[test]
    fn residual_echo_never_barges_during_playback() {
        let mut d = TurnDetector::with_echo_gate(0.06, false);
        for i in 0..300 {
            let rms = [0.01, 0.02, 0.03, 0.04, 0.05][i % 5];
            let actions = d.frame([rms as f32; 320], true, true, true, true, false);
            assert!(!has_barge(&actions), "residual rms {rms} barged at frame {i}");
        }
    }
    #[test]
    fn user_speech_forwards_onset_after_two_frames() {
        let mut d = TurnDetector::with_echo_gate(0.06, false);
        for _ in 0..20 {
            assert!(!has_barge(&d.frame([0.02; 320], true, true, true, true, false)));
        }
        let first = d.frame([0.12; 320], true, true, true, true, false);
        assert!(!has_barge(&first));
        let second = d.frame([0.12; 320], true, true, true, true, false);
        let frames: Vec<_> = second
            .iter()
            .filter_map(|a| match a {
                Action::BargeFrame(frame) => Some(frame.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|frame| frame.iter().all(|x| *x == 0.12)));
        let third = d.frame([0.12; 320], true, true, true, true, false);
        assert_eq!(third.iter().filter(|a| matches!(a, Action::BargeFrame(_))).count(), 1);
    }
    #[test]
    fn echo_gate_does_not_change_non_playback() {
        let mut gated = TurnDetector::with_echo_gate(0.06, false);
        let mut bypass = TurnDetector::with_echo_gate(0.06, true);
        for _ in 0..20 {
            let a = gated.frame([0.0; 320], false, false, false, true, false);
            let b = bypass.frame([0.0; 320], false, false, false, true, false);
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        let mut saw_capture = false;
        for _ in 0..3 {
            let a = gated.frame([0.1; 320], false, false, false, true, false);
            let b = bypass.frame([0.1; 320], false, false, false, true, false);
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
            assert!(!has_barge(&a));
            saw_capture |= a.iter().any(|x| matches!(x, Action::CaptureStarted { .. }));
        }
        assert!(saw_capture);
    }
    #[test]
    fn headphones_bypass_echo_gate() {
        let mut d = TurnDetector::with_echo_gate(0.06, true);
        let actions = d.frame([0.01; 320], true, true, true, true, false);
        assert!(has_barge(&actions));
    }
    #[test]
    fn capture_limit_is_45_seconds_and_cuts_at_trailing_silence() {
        assert_eq!(MAX_CAPTURE, 45 * 50);
        let loud = [0.1_f32; 320];
        let quiet = [0.0_f32; 320];
        let mut frames = vec![loud; 150];
        for frame in &mut frames[120..130] {
            *frame = quiet;
        }
        assert_eq!(trailing_silence_cut(&frames, 0.012), Some(130));
        let mut trailing = vec![loud; 150];
        trailing[140..150].fill(quiet);
        assert_eq!(trailing_silence_cut(&trailing, 0.012), Some(150));
        assert_eq!(trailing_silence_cut(&vec![loud; 150], 0.012), None);
    }
    #[test]
    fn capture_cap_ends_at_last_silence_in_the_final_two_seconds() {
        let loud = [0.1_f32; 320];
        let quiet = [0.0_f32; 320];
        let mut frames = vec![loud; MAX_CAPTURE];
        for frame in &mut frames[MAX_CAPTURE - 80..MAX_CAPTURE - 60] {
            *frame = quiet;
        }
        let mut d = TurnDetector::with_echo_gate(0.06, false);
        d.noise = VecDeque::from(vec![0.0; 60]);
        d.floor = Some(0.0);
        d.calibrated = true;
        d.capture = Some(frames);
        d.voiced = 10;
        let actions = d.frame(quiet, false, false, false, false, false);
        let sent = actions
            .iter()
            .find_map(|a| match a {
                Action::Send(samples) => Some(samples),
                _ => None,
            })
            .expect("capture cap sends the turn");
        assert_eq!(sent.len(), (MAX_CAPTURE - 60) * 320);
    }
    #[test]
    fn capture_cap_without_silence_keeps_the_full_capture() {
        let mut d = TurnDetector::with_echo_gate(0.06, false);
        d.noise = VecDeque::from(vec![0.0; 60]);
        d.floor = Some(0.0);
        d.calibrated = true;
        d.capture = Some(vec![[0.1_f32; 320]; MAX_CAPTURE]);
        d.voiced = 10;
        let actions = d.frame([0.1; 320], false, false, false, false, false);
        let sent = actions
            .iter()
            .find_map(|a| match a {
                Action::Send(samples) => Some(samples),
                _ => None,
            })
            .expect("capture cap sends the turn");
        assert_eq!(sent.len(), MAX_CAPTURE * 320);
    }
}
