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
const WINDOW: Duration = Duration::from_millis(500);

#[cfg(target_os = "macos")]
struct Window {
    at: f64,
    channels: Vec<f64>,
    mono: f64,
    frames: usize,
}

#[cfg(target_os = "macos")]
fn playback_signal() -> Vec<f32> {
    let mut state = 0x1234_5678_u32;
    (0..RATE as usize * 5)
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
fn drain(
    frames: &Receiver<Vec<f32>>,
    channels: &Receiver<Vec<Vec<f32>>>,
) {
    while frames.try_recv().is_ok() {}
    while channels.try_recv().is_ok() {}
}

#[cfg(target_os = "macos")]
fn check(vp: bool) -> Result<(Vec<f64>, Vec<Window>), Box<dyn Error>> {
    let mut engine = Engine::start_with_capture(vp, RATE, RATE, FRAME)?;
    if vp {
        engine.set_voice_processing_agc(false);
    }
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
    let channel_rx = engine.take_channel_chunks().ok_or("no channel chunks")?;
    let channel_count = engine.input_channels() as usize;
    if let Ok(chunk) = channel_rx.recv_timeout(Duration::from_secs(1)) {
        let diff = |a: usize, b: usize| {
            chunk[a]
                .iter()
                .zip(&chunk[b])
                .map(|(x, y)| (x - y).abs())
                .fold(0.0_f32, f32::max)
        };
        if channel_count >= 3 {
            println!(
                "  first chunk max diff ch0-ch1={:.6} ch0-ch2={:.6}",
                diff(0, 1),
                diff(0, 2)
            );
        }
    }
    thread::sleep(Duration::from_millis(800));
    drain(&frames, &channel_rx);
    let ambient = {
        let mut sums = vec![0.0_f64; channel_count];
        let mut count = 0usize;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            match channel_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => {
                    for (ch, samples) in chunk.iter().enumerate() {
                        sums[ch] += samples.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                    }
                    count += chunk.first().map_or(0, Vec::len);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => return Err(e.into()),
            }
        }
        sums.into_iter().map(|s| (s / count as f64).sqrt()).collect()
    };
    for chunk in playback_signal().chunks(FRAME) {
        engine.play_raw_f32(chunk)?;
    }
    let play_start = Instant::now();
    let mut windows = Vec::new();
    while play_start.elapsed() < Duration::from_millis(1500) {
        drain(&frames, &channel_rx);
        thread::sleep(Duration::from_millis(10));
    }
    drain(&frames, &channel_rx);
    for _ in 0..6 {
        let at = play_start.elapsed().as_secs_f64();
        let mut sums = vec![0.0_f64; channel_count];
        let mut channel_len = 0usize;
        let mut mono_sum = 0.0_f64;
        let mut mono_len = 0usize;
        let mut frames_seen = 0usize;
        let deadline = Instant::now() + WINDOW;
        while Instant::now() < deadline {
            match channel_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(chunk) => {
                    for (ch, samples) in chunk.iter().enumerate() {
                        sums[ch] += samples.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                    }
                    channel_len += chunk.first().map_or(0, Vec::len);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => return Err(e.into()),
            }
            while let Ok(frame) = frames.try_recv() {
                mono_sum += frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                mono_len += frame.len();
                frames_seen += 1;
            }
        }
        windows.push(Window {
            at,
            channels: sums
                .into_iter()
                .map(|s| (s / channel_len.max(1) as f64).sqrt())
                .collect(),
            mono: (mono_sum / mono_len.max(1) as f64).sqrt(),
            frames: frames_seen,
        });
    }
    engine.clear_playback();
    thread::sleep(Duration::from_millis(100));
    Ok((ambient, windows))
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
    let mut averages = Vec::new();
    for vp in [true, false] {
        let (ambient, windows) = check(vp)?;
        let label = if vp { "VPIO on" } else { "VPIO off" };
        println!(
            "{label}: ambient per-channel={:?}",
            ambient.iter().map(|x| format!("{x:.5}")).collect::<Vec<_>>()
        );
        let mut channel_totals = vec![0.0; ambient.len()];
        let mut mono_total = 0.0;
        for w in &windows {
            println!(
                "  t={:.2}s channels={:?} mono(ch0)={:.5} frames={}",
                w.at,
                w.channels.iter().map(|x| format!("{x:.5}")).collect::<Vec<_>>(),
                w.mono,
                w.frames
            );
            for (i, value) in w.channels.iter().enumerate() {
                channel_totals[i] += value * value;
            }
            mono_total += w.mono * w.mono;
        }
        let n = windows.len().max(1) as f64;
        let channel_rms: Vec<f64> = channel_totals
            .iter()
            .map(|s| (s / n).sqrt())
            .collect();
        let mono_rms = (mono_total / n).sqrt();
        println!(
            "  steady RMS channels={:?} mono(ch0)={mono_rms:.5}",
            channel_rms.iter().map(|x| format!("{x:.5}")).collect::<Vec<_>>()
        );
        averages.push((channel_rms, mono_rms));
    }
    let (on, off) = (&averages[0], &averages[1]);
    for (i, (on_ch, off_ch)) in on.0.iter().zip(&off.0).enumerate() {
        println!(
            "channel {i}: off/on = {:.1}x ({off_ch:.5} / {on_ch:.5})",
            off_ch / on_ch.max(1e-9)
        );
    }
    println!(
        "mono(ch0) steady: on {:.5} vs off {:.5} (off/on = {:.1}x)",
        on.1,
        off.1,
        off.1 / on.1.max(1e-9)
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Unsupported: AVAudioEngine requires macOS");
}
