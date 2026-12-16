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
    let frames = engine.take_frames().ok_or("no input frames")?;
    let ambient_end = Instant::now() + Duration::from_millis(1500);
    let mut ambient = Vec::new();
    while Instant::now() < ambient_end {
        ambient.push(rms(&frames.recv_timeout(Duration::from_secs(2))?));
    }
    let mut sorted = ambient.iter().skip(10).copied().collect::<Vec<_>>();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return Err("no ambient frames".into());
    }
    let floor = sorted[sorted.len() / 5];
    let threshold = 0.020_f64.max(floor * 1.7).max(floor + 0.004);
    engine.play_reply(playback)?;
    let start = Instant::now();
    let duration = Duration::from_secs_f64(playback.len() as f64 / rate as f64);
    let mut levels = Vec::new();
    let mut trigger = None;
    let mut loud_run = 0;
    let mut energy = None;
    while start.elapsed() < duration + Duration::from_millis(600) {
        let frame = frames.recv_timeout(Duration::from_secs(2))?;
        let elapsed = start.elapsed();
        if elapsed >= Duration::from_millis(55) && elapsed < duration + Duration::from_millis(55) {
            let level = rms(&frame);
            levels.push(level);
            loud_run = if level > threshold { loud_run + 1 } else { 0 };
            if loud_run >= 5 && energy.is_none() {
                energy = Some(elapsed.as_secs_f64());
            }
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
    if levels.len() < 10 {
        return Err("insufficient recorded playback frames".into());
    }
    let play = &levels[5..];
    let echo = (play.iter().map(|x| x * x).sum::<f64>() / play.len() as f64).sqrt();
    println!("vpio_{} ambient_floor={floor:.5} echo_rms={echo:.5} threshold={threshold:.5} energy_trigger={energy:?} trelis_trigger={trigger:?} frames={}", if vp { "on" } else { "off" }, levels.len());
    let _ = ws.close(None);
    Ok(echo)
}
pub fn run(url: &str) -> Result<(), Box<dyn Error>> {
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
