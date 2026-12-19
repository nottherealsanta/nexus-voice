//! Manager-style I/O check: 24 kHz / 480-sample capture plus raw 24 kHz playback.
//! Compares captured microphone RMS while known audio plays with voice processing on and off.
#[cfg(target_os = "macos")]
use nexus_voice::engine::Engine;
#[cfg(target_os = "macos")]
use std::{
    error::Error,
    sync::mpsc::Receiver,
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
const RATE: u32 = 24_000;
#[cfg(target_os = "macos")]
const FRAME: usize = 480;

#[cfg(target_os = "macos")]
fn collect(frames: &Receiver<Vec<f32>>, duration: Duration) -> Result<f64, Box<dyn Error>> {
    let start = Instant::now();
    let mut power = 0.0;
    let mut len = 0usize;
    while start.elapsed() < duration {
        match frames.recv_timeout(Duration::from_millis(200)) {
            Ok(frame) => {
                assert_eq!(frame.len(), FRAME);
                power += frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                len += frame.len();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("capture closed".into())
            }
        }
    }
    if len == 0 {
        return Err("no captured frames".into());
    }
    Ok((power / len as f64).sqrt())
}

#[cfg(target_os = "macos")]
fn playback_signal() -> Vec<f32> {
    let mut state = 0x1234_5678_u32;
    (0..RATE as usize * 2)
        .map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (((state >> 8) as f32) / 16_777_216.0 * 2.0 - 1.0) * 0.12;
            let t = i as f32 / RATE as f32;
            let tone = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.22
                + (2.0 * std::f32::consts::PI * 880.0 * t).sin() * 0.12;
            (tone + noise).clamp(-0.9, 0.9)
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn check(vp: bool) -> Result<(f64, f64), Box<dyn Error>> {
    let mut engine = Engine::start_with_capture(vp, RATE, RATE, FRAME)?;
    if engine.voice_processing_enabled() != vp {
        return Err("voice processing state does not match request".into());
    }
    println!(
        "vpio_requested={vp} vpio_active={} input_format={} Hz/{} channels",
        engine.voice_processing_enabled(),
        engine.input_rate(),
        engine.input_channels()
    );
    let frames = engine.take_capture_frames().ok_or("no capture frames")?;
    thread::sleep(Duration::from_millis(800));
    while frames.try_recv().is_ok() {}
    let ambient = collect(&frames, Duration::from_millis(500))?;
    for chunk in playback_signal().chunks(FRAME) {
        engine.play_raw_f32(chunk)?;
    }
    thread::sleep(Duration::from_millis(300));
    let echo = collect(&frames, Duration::from_millis(1200))?;
    engine.clear_playback();
    thread::sleep(Duration::from_millis(100));
    Ok((ambient, echo))
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn Error>> {
    let output = std::process::Command::new("osascript")
        .args([
            "-e",
            "set v to get volume settings",
            "-e",
            "return (output volume of v as text) & \",\" & (output muted of v as text)",
        ])
        .output()?;
    if !output.status.success() {
        return Err("cannot determine output volume; refusing acoustic check".into());
    }
    let settings = String::from_utf8(output.stdout)?;
    let (volume, muted) = settings
        .trim()
        .split_once(',')
        .ok_or("cannot parse output volume")?;
    let volume: u8 = volume.trim().parse()?;
    if volume == 0 || muted.trim() != "false" {
        return Err(
            "output volume is zero or muted; refusing to play audio; no settings were changed"
                .into(),
        );
    }
    println!("manager I/O: 24 kHz capture 480-sample frames, raw 24 kHz playback");
    let (ambient_on, on) = check(true)?;
    let (ambient_off, off) = check(false)?;
    println!(
        "VPIO on:  ambient_rms={ambient_on:.5} playback_mic_rms={on:.5}"
    );
    println!(
        "VPIO off: ambient_rms={ambient_off:.5} playback_mic_rms={off:.5}"
    );
    println!(
        "playback mic RMS VPIO on {on:.5} vs off {off:.5} (off/on = {:.1}x)",
        off / on.max(1e-9)
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Unsupported: AVAudioEngine requires macOS");
}
