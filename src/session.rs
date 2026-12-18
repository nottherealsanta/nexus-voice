//! Threaded voice session controller.
use crate::{
    client::{self, Client, Incoming},
    earcons::{self, Earcon},
    engine::Engine,
    metrics::{MetricsSummary, Sampler},
    protocol::{Control, ServerMessage},
    turn::{Action, Frame, TurnDetector},
};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct VoiceConfig {
    pub url: String,
    pub turn_check_url: String,
    pub headers: Vec<(String, String)>,
    pub session_dir: PathBuf,
    pub server_pid: Option<u32>,
    /// Optional 16 kHz mono samples fed in real time instead of microphone samples.
    pub wav_samples: Option<Vec<f32>>,
    pub sounds: bool,
    pub volume: f32,
    /// Delay barge detection from the first audible reply sample.
    pub barge_grace_ms: u64,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            turn_check_url: String::new(),
            headers: Vec::new(),
            session_dir: PathBuf::new(),
            server_pid: None,
            wav_samples: None,
            sounds: true,
            volume: 1.0,
            barge_grace_ms: 600,
        }
    }
}

fn in_barge_grace(
    now: Instant,
    play_from: Instant,
    playing: bool,
    had_audio: bool,
    grace_ms: u64,
) -> bool {
    playing
        && had_audio
        && now.saturating_duration_since(play_from) < Duration::from_millis(grace_ms)
}
#[derive(Debug, Clone)]
pub enum VoiceEvent {
    Listening,
    TurnSent { turn: u32 },
    Thinking,
    Speaking,
    Tool { name: String, text: String },
    AssistantText { text: String },
    Done,
    Heard { turn: u32 },
    Barge { reason: String },
    MicLevel { rms: f32, capturing: bool },
    SpeechLevel { rms: f32 },
    Cancelled,
    Error(String),
    Closed,
    TurnCheck { finished: bool },
    Fallback,
    Metrics(MetricsSummary),
}
const MIC_LEVEL_INTERVAL: Duration = Duration::from_millis(40);

pub struct MicLevelMeter {
    last: Option<Instant>,
}

impl Default for MicLevelMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl MicLevelMeter {
    pub fn new() -> Self {
        Self { last: None }
    }
    pub fn tick(
        &mut self,
        now: Instant,
        frame: &Frame,
        muted: bool,
        capturing: bool,
    ) -> Option<VoiceEvent> {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < MIC_LEVEL_INTERVAL)
        {
            return None;
        }
        self.last = Some(now);
        let rms = if muted {
            0.0
        } else {
            (frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / frame.len() as f64).sqrt()
                as f32
        };
        Some(VoiceEvent::MicLevel {
            rms,
            capturing: !muted && capturing,
        })
    }
    pub fn stop(&self) -> VoiceEvent {
        VoiceEvent::MicLevel {
            rms: 0.0,
            capturing: false,
        }
    }
}

pub struct SpeechLevelMeter {
    last: Option<Instant>,
}

impl Default for SpeechLevelMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeechLevelMeter {
    pub fn new() -> Self {
        Self { last: None }
    }
    pub fn tick(&mut self, now: Instant, rms: f32) -> Option<VoiceEvent> {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < MIC_LEVEL_INTERVAL)
        {
            return None;
        }
        self.last = Some(now);
        Some(VoiceEvent::SpeechLevel { rms })
    }
    pub fn reset(&mut self) {
        self.last = None;
    }
    pub fn stop(&self) -> VoiceEvent {
        VoiceEvent::SpeechLevel { rms: 0.0 }
    }
}

fn barge_event(reason: &str) -> VoiceEvent {
    VoiceEvent::Barge {
        reason: reason.to_owned(),
    }
}

enum Command {
    Stop,
    Mute(bool),
    Volume(f32),
}
pub struct VoiceHandle {
    tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}
impl VoiceHandle {
    pub fn stop(&mut self) {
        let _ = self.tx.send(Command::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
    pub fn mute(&self) {
        let _ = self.tx.send(Command::Mute(true));
    }
    pub fn unmute(&self) {
        let _ = self.tx.send(Command::Mute(false));
    }
    pub fn set_volume(&self, volume: f32) {
        let _ = self.tx.send(Command::Volume(volume.clamp(0.0, 1.0)));
    }
}
fn can_accept_late(previously_sent: bool, idle: bool) -> bool {
    previously_sent && idle
}
impl Drop for VoiceHandle {
    fn drop(&mut self) {
        self.stop();
    }
}
pub struct VoiceSession;
impl VoiceSession {
    pub fn start(config: VoiceConfig) -> (VoiceHandle, Receiver<VoiceEvent>) {
        let (tx, commands) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            if let Err(e) = run(config, commands, &events) {
                let _ = events.send(VoiceEvent::Error(e));
            }
            let _ = events.send(VoiceEvent::Closed);
        });
        (
            VoiceHandle {
                tx,
                thread: Some(thread),
            },
            rx,
        )
    }
}
struct Sound {
    until: Instant,
    enabled: bool,
    volume: f32,
}
impl Sound {
    fn play(&mut self, engine: &Engine, sound: Earcon) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let samples = earcons::synthesize(sound, engine.input_rate(), self.volume);
        engine.play_earcon(&samples)?;
        self.until = self.until.max(Instant::now())
            + Duration::from_secs_f64(samples.len() as f64 / engine.input_rate() as f64 + 0.05);
        Ok(())
    }
    fn guarded(&self) -> bool {
        self.enabled && Instant::now() < self.until + Duration::from_millis(150)
    }
}

fn save_wav(dir: &std::path::Path, turn: u32, samples: &[f32]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(dir.join(format!("turn{turn:02}.wav")), spec)
        .map_err(|e| e.to_string())?;
    for x in samples {
        w.write_sample((x.clamp(-1.0, 1.0) * 32767.0) as i16)
            .map_err(|e| e.to_string())?;
    }
    w.finalize().map_err(|e| e.to_string())
}
fn run(
    config: VoiceConfig,
    commands: Receiver<Command>,
    events: &Sender<VoiceEvent>,
) -> Result<(), String> {
    let started = Instant::now();
    let mut log = Vec::new();
    let sampler = Sampler::start(config.server_pid);
    let result = run_session(&config, commands, events, &mut log, started);
    let summary = sampler.finish();
    let _ = events.send(VoiceEvent::Metrics(summary.clone()));
    let _ = std::fs::create_dir_all(&config.session_dir);
    let _ = std::fs::write(
        config.session_dir.join("metrics.json"),
        serde_json::to_vec_pretty(
            &serde_json::json!({"duration_s":started.elapsed().as_secs_f64(),"events":log,"resources":summary}),
        )
        .unwrap_or_default(),
    );
    result
}

fn run_session(
    config: &VoiceConfig,
    commands: Receiver<Command>,
    events: &Sender<VoiceEvent>,
    log: &mut Vec<serde_json::Value>,
    started: Instant,
) -> Result<(), String> {
    let mut ws = Client::connect(&config.url, &config.headers)?;
    ws.set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(|e| e.to_string())?;
    let mut engine = Engine::start(true, ws.rate)?;
    let mic = engine.take_frames().ok_or("missing microphone")?;
    let mut sound = Sound {
        until: Instant::now() - Duration::from_secs(1),
        enabled: config.sounds,
        volume: config.volume.clamp(0.0, 1.0),
    };
    let mut detector = TurnDetector::new();
    let (check_tx, check_rx) = mpsc::channel::<(u64, Result<bool, String>)>();
    let mut wav = config.wav_samples.as_ref().map(|s| {
        let mut x = vec![0.0; 24_000];
        x.extend_from_slice(s);
        x
    });
    let mut wav_pos = 0;
    let mut next_frame = Instant::now();
    let mut active: Option<u32> = None;
    let mut sequence = 0u32;
    let mut done = false;
    let mut had_audio = false;
    let mut sent_turns = HashSet::new();
    let mut muted = false;
    let mut playback_until = Instant::now();
    let mut playback_from = Instant::now();
    let mut reply_from = Instant::now();
    let mut thinking = false;
    let mut tick = Instant::now();
    let mut meter = MicLevelMeter::new();
    let mut speech_meter = SpeechLevelMeter::new();
    let emit = |event: VoiceEvent, log: &mut Vec<serde_json::Value>| {
        log.push(serde_json::json!({"seconds":started.elapsed().as_secs_f64(),"event":format!("{event:?}")}));
        let _ = events.send(event);
    };
    emit(VoiceEvent::Listening, log);
    let mut stop = false;
    while !stop {
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Command::Stop => stop = true,
                Command::Mute(v) => muted = v,
                Command::Volume(v) => sound.volume = v,
            }
        }
        if stop {
            break;
        }
        if thinking && Instant::now() >= tick {
            sound.play(&engine, Earcon::Tick)?;
            tick = Instant::now() + Duration::from_millis(800);
        }
        let mut actions = Vec::new();
        while let Ok((id, result)) = check_rx.try_recv() {
            if let Ok(finished) = result {
                emit(VoiceEvent::TurnCheck { finished }, log);
                actions.extend(detector.check_result(id, finished));
            }
        }
        let frame: Option<Frame> = if let Some(samples) = wav.as_mut() {
            while mic.try_recv().is_ok() {}
            if Instant::now() >= next_frame {
                next_frame += Duration::from_millis(20);
                let mut frame = [0.0; 320];
                let n = samples.len().saturating_sub(wav_pos).min(320);
                frame[..n].copy_from_slice(&samples[wav_pos..wav_pos + n]);
                wav_pos += n;
                Some(frame)
            } else {
                None
            }
        } else {
            mic.try_recv().ok()
        };
        if let Some(frame) = frame {
            if !muted {
                let now = Instant::now();
                let playing = active.is_some() && now < playback_until + Duration::from_millis(120);
                let audible = playing && now >= playback_from && now < playback_until;
                if !in_barge_grace(now, reply_from, playing, had_audio, config.barge_grace_ms) {
                    actions.extend(detector.frame(
                        frame,
                        playing,
                        audible,
                        active.is_some(),
                        ws.trelis,
                        sound.guarded(),
                    ));
                }
            }
            if let Some(level) = meter.tick(Instant::now(), &frame, muted, detector.capturing()) {
                let _ = events.send(level);
            }
        }
        let speech_rms = if engine.reply_playing() {
            engine.speech_level()
        } else {
            0.0
        };
        if let Some(level) = speech_meter.tick(Instant::now(), speech_rms) {
            let _ = events.send(level);
        }
        for action in actions {
            match action {
                Action::Calibrated => {
                    sound.play(&engine, Earcon::Ready)?;
                }
                Action::CaptureStarted { .. } => (),
                Action::Interrupt => {
                    if let Some(turn) = active.take() {
                        let played_ms = had_audio.then(|| engine.played_ms());
                        engine.stop_reply();
                        playback_until = Instant::now() - Duration::from_secs(1);
                        ws.control(Control::Cancel { turn })?;
                        if let Some(played_ms) = played_ms {
                            ws.control(Control::PlaybackStopped {
                                turn,
                                played_ms: Some(played_ms),
                            })?;
                        }
                        thinking = false;
                        had_audio = false;
                        speech_meter.reset();
                        let _ = events.send(speech_meter.stop());
                        emit(barge_event("energy"), log);
                    }
                }
                Action::BargeFrame(frame) => {
                    if let Some(turn) = active {
                        ws.send_barge(turn, &frame.map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16))?;
                    }
                }
                Action::PlaybackStopped => {
                    if let Some(turn) = active {
                        let played_ms = engine.played_ms();
                        ws.control(Control::PlaybackStopped {
                            turn,
                            played_ms: Some(played_ms),
                        })?;
                    }
                }
                Action::Fallback => emit(VoiceEvent::Fallback, log),
                Action::Check { id, samples, trailing_ms } => {
                    let url = config.turn_check_url.clone();
                    let headers = config.headers.clone();
                    let tx = check_tx.clone();
                    thread::spawn(move || {
                        let result = client::turn_check(&url, &headers, &samples, trailing_ms);
                        let _ = tx.send((id, result));
                    });
                }
                Action::Send(samples) => {
                    if let Some(turn) = active.take() {
                        if had_audio {
                            let played_ms = engine.played_ms();
                            ws.control(Control::PlaybackStopped {
                                turn,
                                played_ms: Some(played_ms),
                            })?;
                            engine.stop_reply();
                            speech_meter.reset();
                            let _ = events.send(speech_meter.stop());
                        }
                    }
                    sequence += 1;
                    active = Some(sequence);
                    sent_turns.insert(sequence);
                    done = false;
                    had_audio = false;
                    playback_until = Instant::now() - Duration::from_secs(1);
                    save_wav(&config.session_dir, sequence, &samples)?;
                    ws.send_turn(sequence, &samples)?;
                    emit(VoiceEvent::TurnSent { turn: sequence }, log);
                    emit(VoiceEvent::Thinking, log);
                    thinking = true;
                    sound.play(&engine, Earcon::Pop)?;
                    tick = Instant::now() + Duration::from_millis(800);
                }
            }
        }
        match ws.receive()? {
            Some(Incoming::Audio { turn, samples })
                if active == Some(turn) && !samples.is_empty() =>
            {
                let now = Instant::now();
                let start = if playback_until > now {
                    playback_until
                } else {
                    now + Duration::from_millis(55)
                };
                if playback_until <= now {
                    playback_from = start;
                }
                if !had_audio {
                    reply_from = start;
                    if active.is_some() && !engine.reply_playing() {
                        engine.begin_reply();
                    }
                }
                playback_until =
                    start + Duration::from_secs_f64(samples.len() as f64 / ws.rate as f64);
                engine.play_reply(&samples)?;
                if !had_audio {
                    emit(VoiceEvent::Speaking, log);
                }
                had_audio = true;
                thinking = false;
            }
            Some(Incoming::Json(msg)) => match msg {
                ServerMessage::Text { text, turn } if active == Some(turn) => {
                    emit(VoiceEvent::AssistantText { text }, log)
                }
                ServerMessage::Tool { name, text, turn } if active == Some(turn) => {
                    emit(VoiceEvent::Tool { name, text }, log);
                    sound.play(&engine, Earcon::Tool)?;
                    thinking = true;
                    tick = Instant::now() + Duration::from_millis(800);
                }
                ServerMessage::Done { turn, .. } if active == Some(turn) => {
                    done = true;
                    thinking = false;
                    emit(VoiceEvent::Done, log);
                }
                ServerMessage::Barge { turn, reason } if active == Some(turn) => {
                    if had_audio {
                        let played_ms = engine.played_ms();
                        ws.control(Control::PlaybackStopped {
                            turn,
                            played_ms: Some(played_ms),
                        })?;
                    }
                    engine.stop_reply();
                    speech_meter.reset();
                    let _ = events.send(speech_meter.stop());
                    playback_until = Instant::now() - Duration::from_secs(1);
                    active = None;
                    had_audio = false;
                    thinking = false;
                    detector.server_barge();
                    sound.play(&engine, Earcon::Interrupted)?;
                    emit(barge_event(&reason), log);
                }
                ServerMessage::Late { turn } => {
                    let idle = active.is_none() && !engine.reply_playing() && !detector.capturing();
                    if can_accept_late(sent_turns.contains(&turn), idle) {
                        active = Some(turn);
                        done = false;
                        had_audio = false;
                        thinking = false;
                        playback_until = Instant::now() - Duration::from_secs(1);
                    } else if sent_turns.contains(&turn) {
                        ws.control(Control::LateDeclined { turn })?;
                    }
                }
                ServerMessage::Cancelled { turn } if active == Some(turn) => {
                    active = None;
                    had_audio = false;
                    thinking = false;
                    emit(VoiceEvent::Cancelled, log);
                }
                ServerMessage::Error { text, turn } => {
                    if active == Some(turn) {
                        active = None;
                        had_audio = false;
                        thinking = false;
                        sound.play(&engine, Earcon::Error)?;
                    }
                    emit(VoiceEvent::Error(text), log);
                }
                _ => (),
            },
            Some(Incoming::Closed) => break,
            _ => (),
        }
        if done && !engine.reply_playing() {
            if let Some(turn) = active.take() {
                if had_audio {
                    ws.control(Control::Heard { turn })?;
                    emit(VoiceEvent::Heard { turn }, log);
                }
                sound.play(&engine, Earcon::Ready)?;
                emit(VoiceEvent::Listening, log);
            }
            done = false;
        }
    }
    let _ = events.send(meter.stop());
    let _ = events.send(speech_meter.stop());
    sound.play(&engine, Earcon::Goodbye)?;
    if sound.enabled {
        thread::sleep(sound.until.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

#[cfg(test)]
mod grace_tests {
    use super::*;

    #[test]
    fn grace_blocks_trelis_and_energy_until_first_audible_sample_plus_600ms() {
        let start = Instant::now();
        let play_from = start + Duration::from_millis(55);
        let mut trelis = TurnDetector::new();
        let mut energy = TurnDetector::new();
        let grace_ms = VoiceConfig::default().barge_grace_ms;
        assert_eq!(grace_ms, 600);
        for elapsed_ms in (0..600).step_by(20) {
            let now = play_from + Duration::from_millis(elapsed_ms);
            if !in_barge_grace(now, play_from, true, true, grace_ms) {
                assert!(trelis
                    .frame([0.2; 320], true, true, true, true, false)
                    .is_empty());
                assert!(energy
                    .frame([0.2; 320], true, true, true, false, false)
                    .is_empty());
            }
            assert!(in_barge_grace(now, play_from, true, true, grace_ms));
        }
        assert!(in_barge_grace(start, play_from, true, true, grace_ms));
        let now = play_from + Duration::from_millis(600);
        assert!(!in_barge_grace(now, play_from, true, true, grace_ms));
        assert!(!trelis
            .frame([0.2; 320], true, true, true, true, false)
            .iter()
            .any(|a| matches!(a, Action::BargeFrame(_))));
        assert!(trelis
            .frame([0.2; 320], true, true, true, true, false)
            .iter()
            .any(|a| matches!(a, Action::BargeFrame(_))));
        for _ in 0..4 {
            assert!(!energy
                .frame([0.2; 320], true, true, true, false, false)
                .iter()
                .any(|a| matches!(a, Action::Interrupt)));
        }
        assert!(energy
            .frame([0.2; 320], true, true, true, false, false)
            .iter()
            .any(|a| matches!(a, Action::Interrupt)));
        assert!(!in_barge_grace(now, play_from, true, true, 0));
    }

    #[test]
    fn late_is_only_accepted_when_idle_and_previously_sent() {
        assert!(can_accept_late(true, true));
        assert!(!can_accept_late(true, false));
        assert!(!can_accept_late(false, true));
        assert!(!can_accept_late(false, false));
    }

    #[test]
    fn mic_level_is_throttled_to_about_25_hz_and_zero_when_muted() {
        let start = Instant::now();
        let frame = [0.1_f32; 320];
        let mut meter = MicLevelMeter::new();
        let first = meter.tick(start, &frame, false, true).expect("first level");
        match first {
            VoiceEvent::MicLevel { rms, capturing } => {
                assert!((rms - 0.1).abs() < 1e-4, "{rms}");
                assert!(capturing);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(meter
            .tick(start + Duration::from_millis(39), &frame, false, true)
            .is_none());
        assert!(meter
            .tick(start + Duration::from_millis(40), &frame, false, true)
            .is_some());
        let muted = meter
            .tick(start + Duration::from_millis(80), &frame, true, true)
            .expect("muted level");
        match muted {
            VoiceEvent::MicLevel { rms, capturing } => {
                assert_eq!(rms, 0.0);
                assert!(!capturing);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match meter.stop() {
            VoiceEvent::MicLevel { rms, capturing } => {
                assert_eq!(rms, 0.0);
                assert!(!capturing);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn speech_level_is_throttled_to_about_25_hz_and_zero_on_stop() {
        let start = Instant::now();
        let mut meter = SpeechLevelMeter::new();
        match meter.tick(start, 0.2).expect("first speech level") {
            VoiceEvent::SpeechLevel { rms } => assert!((rms - 0.2).abs() < 1e-6),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(meter.tick(start + Duration::from_millis(39), 0.3).is_none());
        assert!(meter.tick(start + Duration::from_millis(40), 0.3).is_some());
        meter.reset();
        assert!(meter.tick(start + Duration::from_millis(41), 0.3).is_some());
        match meter.stop() {
            VoiceEvent::SpeechLevel { rms } => assert_eq!(rms, 0.0),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn transport_error_still_writes_metrics_and_closes() {
        let dir = std::env::temp_dir().join(format!(
            "nexus-voice-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let config = VoiceConfig {
            url: "ws://127.0.0.1:1/voice".into(),
            session_dir: dir.clone(),
            ..VoiceConfig::default()
        };
        let (_handle, rx) = VoiceSession::start(config);
        let mut saw_error = false;
        let mut saw_closed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(VoiceEvent::Error(_)) => saw_error = true,
                Ok(VoiceEvent::Closed) => {
                    saw_closed = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_error, "transport failure reports Error");
        assert!(saw_closed, "session always ends with Closed");
        let metrics = dir.join("metrics.json");
        assert!(metrics.is_file(), "metrics.json written on transport failure");
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&metrics).unwrap()).unwrap();
        assert!(parsed["events"].is_array());
        assert!(parsed["resources"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn barge_events_carry_their_reason() {
        match barge_event("energy") {
            VoiceEvent::Barge { reason } => assert_eq!(reason, "energy"),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
