#[cfg(target_os = "macos")]
mod aec_check;
#[cfg(target_os = "macos")]
mod wav_session;

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use nexus_voice::{
        earcons::{synthesize, Earcon},
        engine::Engine,
    };
    use std::{thread, time::Duration};
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--aec-check") => {
            return aec_check::run(
                &args
                    .next()
                    .unwrap_or_else(|| "ws://127.0.0.1:7861/voice".into()),
            )
        }
        Some("--wav") => {
            let path = args.next().ok_or("--wav requires a file")?;
            let url = args
                .next()
                .unwrap_or_else(|| "ws://127.0.0.1:7861/voice".into());
            return wav_session::run(&path, &url);
        }
        Some("--engine-check") => {
            let engine = Engine::start(true, 24_000)?;
            println!(
                "vpio_active={} input_format={} Hz/{} channels",
                engine.voice_processing_enabled(),
                engine.input_rate(),
                engine.input_channels()
            );
            return Ok(());
        }
        Some("--earcon-demo") => (),
        _ => return Err("usage: lfm_voice --earcon-demo | --aec-check [ws-url]".into()),
    }
    let engine = Engine::start_output_only(24_000)?;
    let rate = engine.input_rate();
    for (name, kind) in [
        ("ready", Earcon::Ready),
        ("pop", Earcon::Pop),
        ("tick", Earcon::Tick),
        ("tool", Earcon::Tool),
        ("interrupted", Earcon::Interrupted),
        ("error", Earcon::Error),
        ("goodbye", Earcon::Goodbye),
    ] {
        let samples = synthesize(kind, rate, 1.0);
        let peak = samples.iter().fold(0.0_f32, |a, b| a.max(b.abs()));
        println!(
            "{name:<12} peak {:6.2} dBFS   duration {:6.1} ms",
            20.0 * peak.log10(),
            samples.len() as f64 * 1000.0 / rate as f64
        );
        engine.play_earcon(&samples)?;
        thread::sleep(Duration::from_secs_f64(
            samples.len() as f64 / rate as f64 + 0.05 + 0.8,
        ));
    }
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Unsupported: AVAudioEngine requires macOS");
}
