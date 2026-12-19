use super::Resampler;
use block2::RcBlock;
use objc2::{rc::Retained, AllocAnyThread};
use objc2_avf_audio::{
    AVAudioEngine, AVAudioFormat, AVAudioInputNode, AVAudioPCMBuffer, AVAudioPlayerNode,
    AVAudioPlayerNodeCompletionCallbackType, AVAudioTime,
    AVAudioVoiceProcessingOtherAudioDuckingConfiguration,
    AVAudioVoiceProcessingOtherAudioDuckingLevel,
};
use std::{
    ptr::NonNull,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
};

extern "C" {
    fn mach_absolute_time() -> u64;
}

const DEFAULT_REPLY_GAIN_DB: f32 = 9.0;
const LIMITER_CEILING: f32 = 0.98;
const LIMITER_RELEASE_MS: f32 = 100.0;

#[derive(Clone, Copy)]
struct CaptureConfig {
    rate: u32,
    frame_len: usize,
    legacy: bool,
}

fn parse_reply_gain_db(raw: Option<&str>) -> f32 {
    raw.and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(DEFAULT_REPLY_GAIN_DB)
}

fn reply_gain_db() -> f32 {
    let raw = std::env::var("NEXUS_VOICE_REPLY_GAIN_DB").ok();
    parse_reply_gain_db(raw.as_deref())
}

fn limit_reply(samples: &mut [f32], gain_db: f32, rate: u32, gain_state: &mut f32) {
    let gain = 10.0_f32.powf(gain_db / 20.0);
    let release = (-1.0_f32 / (LIMITER_RELEASE_MS / 1000.0 * rate.max(1) as f32)).exp();
    for sample in samples {
        let scaled = *sample * gain;
        let magnitude = scaled.abs();
        let needed = if magnitude > LIMITER_CEILING {
            LIMITER_CEILING / magnitude
        } else {
            1.0
        };
        let released = 1.0 + (*gain_state - 1.0) * release;
        *gain_state = released.min(needed);
        *sample = (scaled * *gain_state).clamp(-LIMITER_CEILING, LIMITER_CEILING);
    }
}

pub struct Engine {
    engine: Retained<AVAudioEngine>,
    input: Retained<AVAudioInputNode>,
    reply: Retained<AVAudioPlayerNode>,
    earcon: Retained<AVAudioPlayerNode>,
    reply_format: Retained<AVAudioFormat>,
    earcon_format: Retained<AVAudioFormat>,
    input_rate: u32,
    capture: bool,
    pending: Arc<AtomicUsize>,
    frames: Option<Receiver<[f32; 320]>>,
    captured_frames: Option<Receiver<Vec<f32>>>,
    channel_chunks: Option<Receiver<Vec<Vec<f32>>>>,
    raw: Option<Receiver<Vec<f32>>>,
    captured: Arc<AtomicUsize>,
    raw_dropped: Arc<AtomicUsize>,
    input_channels: u32,
    rate_out: u32,
    total_played: usize,
    run_sample: usize,
    run_completed: Arc<AtomicUsize>,
    reply_gain_db: f32,
    limiter_gain: f32,
    speech_frames: Vec<f32>,
    speech_frame_len: usize,
    speech_partial_sum: f64,
    speech_partial_len: usize,
}

fn push_envelope(
    samples: &[f32],
    frame_len: usize,
    partial_sum: &mut f64,
    partial_len: &mut usize,
    out: &mut Vec<f32>,
) {
    let frame_len = frame_len.max(1);
    for sample in samples {
        *partial_sum += (*sample as f64) * (*sample as f64);
        *partial_len += 1;
        if *partial_len >= frame_len {
            out.push((*partial_sum / *partial_len as f64).sqrt() as f32);
            *partial_sum = 0.0;
            *partial_len = 0;
        }
    }
}

impl Engine {
    pub fn start(voice_processing: bool, rate_out: u32) -> Result<Self, String> {
        Self::create(
            voice_processing,
            rate_out,
            Some(CaptureConfig { rate: 16_000, frame_len: 320, legacy: true }),
        )
    }
    /// Start with capture resampled to the caller's rate and frame size.
    pub fn start_with_capture(
        voice_processing: bool,
        rate_out: u32,
        capture_rate: u32,
        capture_frame: usize,
    ) -> Result<Self, String> {
        if capture_rate == 0 || capture_frame == 0 {
            return Err("invalid capture rate or frame length".into());
        }
        Self::create(
            voice_processing,
            rate_out,
            Some(CaptureConfig { rate: capture_rate, frame_len: capture_frame, legacy: false }),
        )
    }
    /// Start playback without installing a microphone tap (for the earcon demo).
    pub fn start_output_only(rate_out: u32) -> Result<Self, String> {
        Self::create(false, rate_out, None)
    }
    fn create(
        voice_processing: bool,
        rate_out: u32,
        capture: Option<CaptureConfig>,
    ) -> Result<Self, String> {
        if rate_out == 0 {
            return Err("invalid output rate".into());
        }
        let capturing = capture.is_some();
        unsafe {
            let engine = AVAudioEngine::new();
            let input = engine.inputNode();
            let output = engine.outputNode();
            if voice_processing {
                input
                    .setVoiceProcessingEnabled_error(true)
                    .map_err(|e| format!("voice processing: {e:?}"))?;
                input.setVoiceProcessingOtherAudioDuckingConfiguration(
                    AVAudioVoiceProcessingOtherAudioDuckingConfiguration {
                        enableAdvancedDucking: false.into(),
                        duckingLevel: AVAudioVoiceProcessingOtherAudioDuckingLevel::Min,
                    },
                );
            }
            let input_format = input.outputFormatForBus(0);
            let input_rate = input_format.sampleRate().round() as u32;
            let input_channels = input_format.channelCount();
            if input_rate == 0 {
                return Err("no input sample rate".into());
            }
            let earcon_format = format(input_rate)?;
            let reply_format = format(rate_out)?;
            let mixer = engine.mainMixerNode();
            if voice_processing {
                // Voice processing requires matching input-node output and output-node input formats.
                engine.connect_to_format(&mixer, &output, Some(&input_format));
            }
            let reply = AVAudioPlayerNode::new();
            let earcon = AVAudioPlayerNode::new();
            engine.attachNode(&reply);
            engine.attachNode(&earcon);
            engine.connect_to_format(&reply, &mixer, Some(&reply_format));
            engine.connect_to_format(&earcon, &mixer, Some(&earcon_format));
            let captured = Arc::new(AtomicUsize::new(0));
            let raw_dropped = Arc::new(AtomicUsize::new(0));
            let (raw_tx, raw_rx) = mpsc::sync_channel::<Vec<f32>>(512);
            let (channel_tx, channel_rx) = mpsc::sync_channel::<Vec<Vec<f32>>>(512);
            let tap_captured = Arc::clone(&captured);
            let tap_dropped = Arc::clone(&raw_dropped);
            let (frames, captured_frames) = if let Some(cfg) = capture {
                let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<f32>>(32);
                let (legacy_tx, legacy_rx) = if cfg.legacy {
                    let (tx, rx) = mpsc::sync_channel::<[f32; 320]>(100);
                    (Some(tx), Some(rx))
                } else {
                    (None, None)
                };
                let (frames_tx, frames_rx) = if cfg.legacy {
                    (None, None)
                } else {
                    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(100);
                    (Some(tx), Some(rx))
                };
                thread::spawn(move || {
                    let mut resampler =
                        Resampler::with_output(input_rate, cfg.rate, cfg.frame_len)
                            .expect("valid capture config");
                    while let Ok(chunk) = chunks_rx.recv() {
                        for frame in resampler.push_frames(&chunk) {
                            let sent = if let Some(tx) = &legacy_tx {
                                let fixed: [f32; 320] =
                                    frame.try_into().expect("legacy frame length");
                                tx.try_send(fixed).is_ok()
                            } else if let Some(tx) = &frames_tx {
                                tx.try_send(frame).is_ok()
                            } else {
                                true
                            };
                            if !sent {
                                break;
                            }
                        }
                    }
                });
                let tap = RcBlock::new(
                    move |buffer: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| {
                        let buffer = buffer.as_ref();
                        let n = buffer.frameLength() as usize;
                        let channels = buffer.floatChannelData();
                        if !channels.is_null() && n > 0 {
                            let data = std::slice::from_raw_parts((*channels).as_ptr(), n);
                            let all: Vec<Vec<f32>> = (0..input_channels as usize)
                                .map(|ch| {
                                    let ptr = *channels.add(ch);
                                    std::slice::from_raw_parts(ptr.as_ptr(), n).to_vec()
                                })
                                .collect();
                            let _ = channel_tx.try_send(all);
                            tap_captured.fetch_add(n, Ordering::SeqCst);
                            if raw_tx.try_send(data.to_vec()).is_err() {
                                tap_dropped.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = chunks_tx.try_send(data.to_vec());
                        }
                    },
                );
                input.installTapOnBus_bufferSize_format_block(
                    0,
                    1920,
                    Some(&input_format),
                    RcBlock::as_ptr(&tap),
                );
                (legacy_rx, frames_rx)
            } else {
                (None, None)
            };
            engine.prepare();
            if let Err(e) = engine.startAndReturnError() {
                if capturing {
                    input.removeTapOnBus(0);
                }
                return Err(format!("AVAudioEngine start: {e:?}"));
            }
            Ok(Self {
                engine,
                input,
                reply,
                earcon,
                reply_format,
                earcon_format,
                input_rate,
                capture: capturing,
                pending: Arc::new(AtomicUsize::new(0)),
                frames,
                captured_frames,
                channel_chunks: if capturing { Some(channel_rx) } else { None },
                raw: if capturing { Some(raw_rx) } else { None },
                captured,
                raw_dropped,
                input_channels,
                rate_out,
                total_played: 0,
                run_sample: 0,
                run_completed: Arc::new(AtomicUsize::new(0)),
                reply_gain_db: reply_gain_db(),
                limiter_gain: 1.0,
                speech_frames: Vec::new(),
                speech_frame_len: (rate_out / 50).max(1) as usize,
                speech_partial_sum: 0.0,
                speech_partial_len: 0,
            })
        }
    }
    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }
    pub fn input_channels(&self) -> u32 {
        self.input_channels
    }
    pub fn voice_processing_enabled(&self) -> bool {
        unsafe { self.input.isVoiceProcessingEnabled() }
    }
    pub fn set_voice_processing_agc(&mut self, enabled: bool) {
        unsafe {
            self.input.setVoiceProcessingAGCEnabled(enabled);
        }
    }
    pub fn captured_samples(&self) -> usize {
        self.captured.load(Ordering::SeqCst)
    }
    pub fn raw_dropped(&self) -> usize {
        self.raw_dropped.load(Ordering::SeqCst)
    }
    pub fn take_raw_chunks(&mut self) -> Option<Receiver<Vec<f32>>> {
        self.raw.take()
    }
    pub fn take_frames(&mut self) -> Option<Receiver<[f32; 320]>> {
        self.frames.take()
    }
    pub fn take_capture_frames(&mut self) -> Option<Receiver<Vec<f32>>> {
        self.captured_frames.take()
    }
    pub fn take_channel_chunks(&mut self) -> Option<Receiver<Vec<Vec<f32>>>> {
        self.channel_chunks.take()
    }
    /// Schedule raw mono f32 samples at `rate_out`, without reply gain or limiting.
    pub fn play_raw_f32(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        unsafe {
            let buffer = pcm_buffer(&self.reply_format, samples)?;
            let pending = Arc::clone(&self.pending);
            pending.fetch_add(1, Ordering::SeqCst);
            let done = RcBlock::new(move |_kind: AVAudioPlayerNodeCompletionCallbackType| {
                let _ =
                    pending.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            });
            self.reply
                .scheduleBuffer_completionCallbackType_completionHandler(
                    &buffer,
                    AVAudioPlayerNodeCompletionCallbackType::DataPlayedBack,
                    RcBlock::as_ptr(&done),
                );
            if !self.reply.isPlaying() {
                self.reply.play();
            }
        }
        Ok(())
    }
    /// Stop playback and drop all scheduled buffers.
    pub fn clear_playback(&mut self) {
        self.limiter_gain = 1.0;
        self.clear_speech_level();
        self.pending = Arc::new(AtomicUsize::new(0));
        unsafe {
            self.reply.stop();
        }
    }
    pub fn play_reply(&mut self, pcm16: &[i16]) -> Result<(), String> {
        self.play_reply_with_delay(pcm16, 0.055)
    }
    /// Immediate playback, for matching the reference AEC measurement.
    pub fn play_reply_immediate(&mut self, pcm16: &[i16]) -> Result<(), String> {
        self.play_reply_with_delay(pcm16, 0.0)
    }
    fn play_reply_with_delay(&mut self, pcm16: &[i16], delay: f64) -> Result<(), String> {
        if pcm16.is_empty() {
            return Ok(());
        }
        let mut samples: Vec<f32> = pcm16.iter().map(|x| *x as f32 / 32768.0).collect();
        let mut gain_state = self.limiter_gain;
        limit_reply(
            &mut samples,
            self.reply_gain_db,
            self.rate_out,
            &mut gain_state,
        );
        self.limiter_gain = gain_state;
        push_envelope(
            &samples,
            self.speech_frame_len,
            &mut self.speech_partial_sum,
            &mut self.speech_partial_len,
            &mut self.speech_frames,
        );
        unsafe {
            let buffer = pcm_buffer(&self.reply_format, &samples)?;
            let start = self.pending.load(Ordering::SeqCst) == 0;
            if start {
                self.total_played += self.current_run_played();
                self.run_sample = 0;
                self.run_completed = Arc::new(AtomicUsize::new(0));
                self.reply.stop();
            }
            let pending = Arc::clone(&self.pending);
            pending.fetch_add(1, Ordering::SeqCst);
            let completed = Arc::clone(&self.run_completed);
            let frames = samples.len();
            let done = RcBlock::new(move |kind: AVAudioPlayerNodeCompletionCallbackType| {
                let _ =
                    pending.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                if kind == AVAudioPlayerNodeCompletionCallbackType::DataPlayedBack {
                    completed.fetch_add(frames, Ordering::SeqCst);
                }
            });
            self.reply
                .scheduleBuffer_completionCallbackType_completionHandler(
                    &buffer,
                    AVAudioPlayerNodeCompletionCallbackType::DataPlayedBack,
                    RcBlock::as_ptr(&done),
                );
            if start {
                if delay == 0.0 {
                    self.reply.play();
                } else {
                    let now = mach_absolute_time();
                    let at =
                        AVAudioTime::timeWithHostTime(now + AVAudioTime::hostTimeForSeconds(delay));
                    self.reply.playAtTime(Some(&at));
                }
            }
        }
        Ok(())
    }
    fn current_run_played(&self) -> usize {
        let rendered = unsafe {
            self.reply
                .lastRenderTime()
                .and_then(|node| self.reply.playerTimeForNodeTime(&node))
                .map(|time| time.sampleTime().max(0) as usize)
                .unwrap_or(0)
        };
        rendered
            .max(self.run_sample)
            .max(self.run_completed.load(Ordering::SeqCst))
    }
    /// Samples of the current turn's reply that have actually been played.
    pub fn played_samples(&mut self) -> u64 {
        let current = self.current_run_played();
        self.run_sample = current;
        (self.total_played + current) as u64
    }
    pub fn played_ms(&mut self) -> u64 {
        self.played_samples() * 1000 / self.rate_out.max(1) as u64
    }
    /// RMS of the reply audio at the current playback position, after gain/limiting.
    pub fn speech_level(&mut self) -> f32 {
        let played = self.played_samples() as usize;
        if played == 0 || self.speech_frames.is_empty() {
            return 0.0;
        }
        let frame = (played - 1) / self.speech_frame_len.max(1);
        self.speech_frames.get(frame).copied().unwrap_or(0.0)
    }
    fn clear_speech_level(&mut self) {
        self.speech_frames.clear();
        self.speech_partial_sum = 0.0;
        self.speech_partial_len = 0;
    }
    /// Start accounting for a new turn's reply playback.
    pub fn begin_reply(&mut self) {
        self.total_played = 0;
        self.run_sample = 0;
        self.run_completed = Arc::new(AtomicUsize::new(0));
        self.clear_speech_level();
    }
    pub fn stop_reply(&mut self) {
        self.total_played += self.current_run_played();
        self.run_sample = 0;
        self.run_completed = Arc::new(AtomicUsize::new(0));
        self.clear_playback();
    }
    pub fn reply_playing(&self) -> bool {
        self.pending.load(Ordering::SeqCst) != 0
    }
    pub fn play_earcon(&self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        unsafe {
            let buffer = pcm_buffer(&self.earcon_format, samples)?;
            self.earcon
                .scheduleBuffer_completionHandler(&buffer, std::ptr::null_mut());
            if !self.earcon.isPlaying() {
                self.earcon.play();
            }
        }
        Ok(())
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        unsafe {
            self.reply.stop();
            self.earcon.stop();
            if self.capture {
                self.input.removeTapOnBus(0);
            }
            self.engine.stop();
        }
    }
}
unsafe fn format(rate: u32) -> Result<Retained<AVAudioFormat>, String> {
    AVAudioFormat::initStandardFormatWithSampleRate_channels(AVAudioFormat::alloc(), rate as f64, 1)
        .ok_or_else(|| "invalid audio format".into())
}
unsafe fn pcm_buffer(
    format: &AVAudioFormat,
    samples: &[f32],
) -> Result<Retained<AVAudioPCMBuffer>, String> {
    let len = u32::try_from(samples.len()).map_err(|_| "audio buffer too large")?;
    let buffer =
        AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), format, len)
            .ok_or("audio buffer allocation failed")?;
    buffer.setFrameLength(len);
    let channels = buffer.floatChannelData();
    if channels.is_null() {
        return Err("no float audio channel".into());
    }
    std::ptr::copy_nonoverlapping(samples.as_ptr(), (*channels).as_ptr(), samples.len());
    Ok(buffer)
}

#[cfg(test)]
mod limiter_tests {
    use super::*;

    #[test]
    fn quiet_input_gains_about_nine_db() {
        let mut samples = vec![0.1_f32; 1000];
        let mut state = 1.0;
        limit_reply(&mut samples, parse_reply_gain_db(None), 24_000, &mut state);
        let expected = 0.1 * 10.0_f32.powf(DEFAULT_REPLY_GAIN_DB / 20.0);
        for sample in &samples {
            assert!((*sample - expected).abs() < 1e-5, "{sample} vs {expected}");
        }
    }

    #[test]
    fn limiter_never_exceeds_ceiling() {
        let input: Vec<f32> = (0..24_000)
            .map(|i| match i % 50 {
                0..=9 => 0.95_f32,
                10..=19 => -0.99_f32,
                _ => 0.2_f32,
            })
            .collect();
        let mut samples = input;
        let mut state = 1.0;
        limit_reply(&mut samples, 9.0, 24_000, &mut state);
        assert!(samples.iter().all(|sample| sample.abs() <= LIMITER_CEILING + 1e-6));
        assert!(samples.iter().any(|sample| sample.abs() > 0.9));
    }

    #[test]
    fn limiter_releases_after_peak() {
        let mut samples = vec![0.95_f32, 0.95_f32];
        samples.extend(std::iter::repeat_n(0.05_f32, 24_000));
        let mut state = 1.0;
        limit_reply(&mut samples, 9.0, 24_000, &mut state);
        let tail = samples.last().copied().unwrap();
        let expected = 0.05 * 10.0_f32.powf(9.0 / 20.0);
        assert!((tail - expected).abs() < 1e-3, "{tail} vs {expected}");
    }

    #[test]
    fn speech_envelope_tracks_gained_frames() {
        let mut samples = vec![0.1_f32; 960];
        let mut state = 1.0;
        limit_reply(&mut samples, 9.0, 24_000, &mut state);
        let mut frames = Vec::new();
        let (mut sum, mut len) = (0.0, 0);
        push_envelope(&samples, 480, &mut sum, &mut len, &mut frames);
        assert_eq!(frames.len(), 2);
        let expected = 0.1 * 10.0_f32.powf(9.0 / 20.0);
        for frame in frames {
            assert!((frame - expected).abs() < 1e-4, "{frame} vs {expected}");
        }
    }

    #[test]
    fn speech_envelope_later_frame_is_louder_and_carries_partials() {
        let mut frames = Vec::new();
        let (mut sum, mut len) = (0.0, 0);
        push_envelope(&[0.05_f32; 240], 480, &mut sum, &mut len, &mut frames);
        assert!(frames.is_empty());
        push_envelope(&[0.2_f32; 720], 480, &mut sum, &mut len, &mut frames);
        assert_eq!(frames.len(), 2);
        assert!(frames[1] > frames[0]);
        assert!((frames[0] - 0.2).abs() < 0.08, "{}", frames[0]);
    }

    #[test]
    fn reply_gain_env_parsing() {
        assert_eq!(parse_reply_gain_db(None), DEFAULT_REPLY_GAIN_DB);
        assert_eq!(parse_reply_gain_db(Some(" 12 ")), 12.0);
        assert_eq!(parse_reply_gain_db(Some("0")), 0.0);
        assert_eq!(parse_reply_gain_db(Some("bad")), DEFAULT_REPLY_GAIN_DB);
        assert_eq!(parse_reply_gain_db(Some("-3")), DEFAULT_REPLY_GAIN_DB);
    }
}
