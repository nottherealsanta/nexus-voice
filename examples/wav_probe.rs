//! Silent, one-turn transport probe; does not exercise the session controller.
use nexus_voice::{
    client::{Client, Incoming},
    protocol::ServerMessage,
};
use std::{error::Error, time::Duration};
pub fn run(path: &str, url: &str) -> Result<(), Box<dyn Error>> {
    let authority = url
        .strip_prefix("ws://")
        .and_then(|s| s.split('/').next())
        .ok_or("probe expects ws:// URL")?;
    let headers = vec![("Origin".to_string(), format!("http://{authority}"))];
    let mut reader = hound::WavReader::open(path)?;
    let format = reader.spec();
    if format.channels != 1 || format.sample_rate != 16_000 || format.bits_per_sample != 16 {
        return Err("expected 16 kHz mono PCM16 WAV".into());
    }
    let samples = reader
        .samples::<i16>()
        .map(|x| x.map(|s| s as f32 / 32768.0))
        .collect::<Result<Vec<_>, _>>()?;
    let mut client = Client::connect(url, &headers)?;
    println!("ready rate={} trelis={}", client.rate, client.trelis);
    client.set_read_timeout(Some(Duration::from_secs(60)))?;
    client.send_turn(1, &samples)?;
    println!("turn_sent samples={}", samples.len());
    let mut audio_samples = 0usize;
    loop {
        match client.receive()? {
            Some(Incoming::Audio { turn: 1, samples }) => audio_samples += samples.len(),
            Some(Incoming::Json(ServerMessage::Done { text, .. })) => {
                println!("done text={text:?} audio_samples={audio_samples}");
                break;
            }
            Some(Incoming::Json(event)) => println!("event {event:?}"),
            Some(Incoming::Closed) => return Err("connection closed".into()),
            _ => (),
        }
    }
    Ok(())
}
