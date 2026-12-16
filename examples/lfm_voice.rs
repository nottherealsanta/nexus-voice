#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use nexus_voice::{
        earcons::{synthesize, Earcon},
        engine::Engine,
    };
    use std::{thread, time::Duration};
    if std::env::args().nth(1).as_deref() != Some("--earcon-demo") {
        return Err("usage: lfm_voice --earcon-demo".into());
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
