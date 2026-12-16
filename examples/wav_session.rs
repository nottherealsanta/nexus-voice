use nexus_voice::session::{VoiceConfig, VoiceEvent, VoiceSession};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
pub fn run(path: &str, args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let mut url = "ws://127.0.0.1:7861/voice".to_string();
    let mut core = None;
    let mut stream = None;
    let mut token = None;
    let mut server_pid = None;
    let mut seconds: Option<f64> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--core" => core = Some(args.next().ok_or("--core requires URL")?),
            "--stream-id" => stream = Some(args.next().ok_or("--stream-id requires value")?),
            "--token" => token = Some(args.next().ok_or("--token requires value")?),
            "--server-pid" => {
                server_pid = Some(args.next().ok_or("--server-pid requires pid")?.parse()?)
            }
            "--seconds" => seconds = Some(args.next().ok_or("--seconds requires value")?.parse()?),
            _ if arg.starts_with("ws://") || arg.starts_with("wss://") => url = arg,
            _ => return Err(format!("unknown argument: {arg}").into()),
        }
    }
    let (url, check_url, headers) = if let Some(base) = core {
        let stream = stream.ok_or("--core requires --stream-id")?;
        let token = token.ok_or("--core requires --token")?;
        let mut base = url::Url::parse(&base)?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err("--core must be http or https".into());
        }
        base.set_path("/api/manager/lfm/turn-check");
        base.set_query(None);
        base.query_pairs_mut().append_pair("stream_id", &stream);
        let check = base.to_string();
        let scheme = if base.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        base.set_scheme(scheme)
            .map_err(|_| "invalid WebSocket scheme")?;
        base.set_path("/api/manager/lfm/voice");
        base.set_query(None);
        base.query_pairs_mut()
            .append_pair("stream_id", &stream)
            .append_pair("token", &token);
        (
            base.to_string(),
            check,
            vec![("Authorization".into(), format!("Bearer {token}"))],
        )
    } else {
        if stream.is_some() || token.is_some() {
            return Err("--stream-id and --token require --core".into());
        }
        let parsed = url::Url::parse(&url)?;
        let host = parsed.host_str().ok_or("missing host")?;
        let authority = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        let scheme = if parsed.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        let origin = format!("{scheme}://{authority}");
        (
            url,
            format!("{origin}/turn-check"),
            vec![("Origin".into(), origin)],
        )
    };
    // `-` means the live microphone (through VoiceProcessingIO) instead of a WAV file.
    let mic = path == "-";
    let samples = if mic {
        None
    } else {
        let mut reader = hound::WavReader::open(path)?;
        let spec = reader.spec();
        if spec.channels != 1 || spec.sample_rate != 16_000 || spec.bits_per_sample != 16 {
            return Err("expected 16 kHz mono PCM16 WAV".into());
        }
        Some(
            reader
                .samples::<i16>()
                .map(|x| x.map(|s| s as f32 / 32768.0))
                .collect::<Result<Vec<_>, _>>()?,
        )
    };
    let name = if mic {
        format!("mic-{}", std::process::id())
    } else {
        std::path::Path::new(path)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let started = std::time::Instant::now();
    let deadline = match seconds {
        Some(s) if s.is_finite() && s >= 0.0 => {
            Some(started + Duration::try_from_secs_f64(s).map_err(|_| "--seconds is too large")?)
        }
        Some(_) => return Err("--seconds must be a non-negative finite number".into()),
        None => None,
    };
    let config = VoiceConfig {
        url,
        turn_check_url: check_url,
        headers,
        session_dir: std::env::temp_dir().join(format!("nexus-voice-{name}")),
        server_pid,
        wav_samples: samples,
        sounds: true,
        volume: 1.0,
        barge_grace_ms: VoiceConfig::default().barge_grace_ms,
    };
    let (mut handle, events) = VoiceSession::start(config);
    let mut last_line = String::new();
    let interrupted = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&interrupted);
    ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))?;
    loop {
        if interrupted.load(Ordering::SeqCst)
            || deadline.is_some_and(|d| std::time::Instant::now() >= d)
        {
            break;
        }
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => {
                let line = format!("{event:?}");
                if !mic || line != last_line {
                    println!("[{:7.2}s] {line}", started.elapsed().as_secs_f64());
                }
                last_line = line;
                match event {
                    VoiceEvent::Heard { .. } if !mic => break,
                    VoiceEvent::Closed => {
                        return Err("session closed before playback completed".into())
                    }
                    _ => (),
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
            Err(e) => return Err(e.into()),
        }
    }
    handle.stop();
    for event in events.try_iter() {
        if let VoiceEvent::Metrics(summary) = event {
            println!("=== Resource summary (GPU device-wide) ===");
            for (name, value) in summary.metrics {
                println!(
                    "{name:<35} avg={:8.2} peak={:8.2} n={}",
                    value.avg, value.peak, value.n
                );
            }
        }
    }
    Ok(())
}
