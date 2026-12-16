//! Hardware echo check. `lfm_voice --aec-check [ws-url]` invokes this module.
use nexus_voice::{
    engine::Engine,
    protocol::{encode_barge, encode_turn, ServerMessage},
};
use std::{
    error::Error,
    io::ErrorKind,
    net::TcpStream,
    time::{Duration, Instant},
};
use tungstenite::{client::IntoClientRequest, connect, stream::MaybeTlsStream, Message, WebSocket};

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;
const REFERENCE: &str =
    "/Users/santosh.rajan/repos/duplex-eval/lfm-turn-benchmark/fixtures/lfm3-playback.wav";
const TURN: &str = "/Users/santosh.rajan/repos/duplex-eval/lfm3-voice/test-question.wav";
fn wav(path: &str) -> Result<(u32, Vec<i16>), Box<dyn Error>> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err(format!("expected mono PCM16: {path}").into());
    }
    Ok((
        spec.sample_rate,
        reader.samples::<i16>().collect::<Result<Vec<_>, _>>()?,
    ))
}
fn socket(url: &str) -> Result<(Socket, u32), Box<dyn Error>> {
    let mut request = url.into_client_request()?;
    let authority = request
        .uri()
        .authority()
        .ok_or("missing authority")?
        .to_string();
    request
        .headers_mut()
        .insert("Origin", format!("http://{authority}").parse()?);
    let (mut ws, _) = connect(request)?;
    let ready: ServerMessage = serde_json::from_str(ws.read()?.to_text()?)?;
    let rate = match ready {
        ServerMessage::Ready { rate, trelis: true } => rate,
        ServerMessage::Ready { trelis: false, .. } => {
            return Err("server Trelis unavailable".into())
        }
        _ => return Err("expected ready".into()),
    };
    let (turn_rate, turn) = wav(TURN)?;
    if turn_rate != 16_000 {
        return Err("test turn must be 16 kHz".into());
    }
    let samples: Vec<_> = turn.into_iter().map(|x| x as f32 / 32768.0).collect();
    ws.send(Message::Binary(encode_turn(1, &samples)?.into()))?;
    loop {
        let msg = ws.read()?;
        if msg.is_binary() {
            break;
        }
        if msg.is_text()
            && matches!(
                serde_json::from_str::<ServerMessage>(msg.to_text()?),
                Ok(ServerMessage::Error { .. })
            )
        {
            return Err(format!("server error: {msg}").into());
        }
    }
    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    }
    Ok((ws, rate))
}
fn rms(frame: &[f32]) -> f64 {
    (frame.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / frame.len() as f64).sqrt()
}
fn check(url: &str, vp: bool, rate: u32, playback: &[i16]) -> Result<f64, Box<dyn Error>> {
    let (mut ws, server_rate) = socket(url)?;
    if server_rate != rate {
        return Err(format!("fixture rate {rate} differs from server {server_rate}").into());
    }
    let mut engine = Engine::start(vp, rate)?;
    println!(
        "vpio_requested={vp} vpio_active={} input_format={} Hz/{} channels",
        engine.voice_processing_enabled(),
        engine.input_rate(),
        engine.input_channels()
    );
    if engine.voice_processing_enabled() != vp {
        return Err("Voice processing state does not match request".into());
    }
    let frames = engine.take_frames().ok_or("no input frames")?;
    let raw = engine.take_raw_chunks().ok_or("no raw input")?;
    std::thread::sleep(Duration::from_millis(1500));
    let t_play = engine.captured_samples();
    while frames.try_recv().is_ok() {}
    engine.play_reply_immediate(playback)?;
    let start = Instant::now();
    let duration = Duration::from_secs_f64(playback.len() as f64 / rate as f64);
    let mut trigger = None;
    while start.elapsed() < duration + Duration::from_millis(600) {
        let frame = frames.recv_timeout(Duration::from_secs(2))?;
        let elapsed = start.elapsed();
        if elapsed >= Duration::from_millis(100) && elapsed < duration {
            let pcm = frame.map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16);
            if trigger.is_none() {
                ws.send(Message::Binary(encode_barge(1, &pcm)?.into()))?;
            }
        }
        loop {
            match ws.read() {
                Ok(msg) if msg.is_text() => {
                    if let Ok(ServerMessage::Barge { reason, .. }) =
                        serde_json::from_str(msg.to_text()?)
                    {
                        trigger = Some((elapsed.as_secs_f64(), reason));
                    }
                }
                Ok(_) => (),
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if engine.raw_dropped() != 0 {
        return Err("raw capture overflow; invalid measurement".into());
    }
    let captured: Vec<f32> = raw.try_iter().flatten().collect();
    let size = (engine.input_rate() as f64 * 0.02).round() as usize;
    let levels: Vec<f64> = captured.chunks_exact(size).map(rms).collect();
    let pre = (t_play / size).saturating_sub(1);
    let ambient = levels
        .get(if pre > 12 { 10 } else { 0 }..pre)
        .ok_or("missing ambient frames")?;
    if ambient.is_empty() {
        return Err("no ambient frames".into());
    }
    let mut sorted = ambient.to_vec();
    sorted.sort_by(f64::total_cmp);
    let floor = sorted[sorted.len() / 5];
    let threshold = 0.020_f64.max(floor * 1.7).max(floor + 0.004);
    let start_index = pre + 5;
    let end_index = start_index + (playback.len() as f64 / rate as f64 / 0.02) as usize - 5;
    let play = levels
        .get(start_index..end_index)
        .ok_or("insufficient recorded playback frames")?;
    let echo = (play.iter().map(|x| x * x).sum::<f64>() / play.len() as f64).sqrt();
    let mut run = 0;
    let energy = play
        .iter()
        .position(|x| {
            run = if *x > threshold { run + 1 } else { 0 };
            run >= 5
        })
        .map(|i| i as f64 * 0.02);
    println!("vpio_{} ambient_floor={floor:.5} echo_rms={echo:.5} threshold={threshold:.5} energy_trigger={energy:?} trelis_trigger={trigger:?} frames={}", if vp { "on" } else { "off" }, play.len());
    let _ = ws.close(None);
    Ok(echo)
}
pub fn run(url: &str) -> Result<(), Box<dyn Error>> {
    let output = std::process::Command::new("osascript")
        .args([
            "-e",
            "set v to get volume settings",
            "-e",
            "return (output volume of v as text) & \",\" & (output muted of v as text)",
        ])
        .output()?;
    if !output.status.success() {
        return Err("Cannot determine output volume; refusing acoustic AEC check".into());
    }
    let settings = String::from_utf8(output.stdout)?;
    let (volume, muted) = settings
        .trim()
        .split_once(',')
        .ok_or("Cannot parse output volume; refusing acoustic AEC check")?;
    let volume: u8 = volume
        .trim()
        .parse()
        .map_err(|_| "Cannot parse output volume; refusing acoustic AEC check")?;
    if volume == 0 || muted.trim() != "false" {
        return Err("AEC check requires audible output; output volume is zero or muted. Refusing to play audio; no settings were changed.".into());
    }
    let (rate, mut playback) = wav(REFERENCE)?;
    playback.truncate(rate as usize * 5);
    println!(
        "AEC check: fixture={REFERENCE}, first {:.2}s, server={url}",
        playback.len() as f64 / rate as f64
    );
    let on = check(url, true, rate, &playback)?;
    let off = check(url, false, rate, &playback)?;
    println!(
        "echo RMS  VPIO on: {on:.5}   VPIO off: {off:.5}   (ratio off/on = {:.1}x)",
        off / on.max(1e-9)
    );
    Ok(())
}
