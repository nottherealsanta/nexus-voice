use nexus_voice::session::{VoiceConfig, VoiceEvent, VoiceSession};
use std::{error::Error, time::Duration};
pub fn run(path: &str, url: &str) -> Result<(), Box<dyn Error>> {
    let authority = url
        .strip_prefix("ws://")
        .and_then(|s| s.split('/').next())
        .ok_or("expected ws:// URL")?;
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.channels != 1 || spec.sample_rate != 16_000 || spec.bits_per_sample != 16 {
        return Err("expected 16 kHz mono PCM16 WAV".into());
    }
    let samples = reader
        .samples::<i16>()
        .map(|x| x.map(|s| s as f32 / 32768.0))
        .collect::<Result<Vec<_>, _>>()?;
    let name = std::path::Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let config = VoiceConfig {
        url: url.into(),
        turn_check_url: format!("http://{authority}/turn-check"),
        headers: vec![("Origin".into(), format!("http://{authority}"))],
        session_dir: std::env::temp_dir().join(format!("nexus-voice-{name}")),
        wav_samples: Some(samples),
        sounds: true,
        volume: 1.0,
    };
    let (mut handle, events) = VoiceSession::start(config);
    loop {
        let event = events.recv_timeout(Duration::from_secs(120))?;
        println!("{event:?}");
        match event {
            VoiceEvent::Heard { .. } => break,
            VoiceEvent::Closed => return Err("session closed before playback completed".into()),
            _ => (),
        }
    }
    handle.stop();
    Ok(())
}
