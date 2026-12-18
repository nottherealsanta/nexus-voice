# nexus-voice

Shared macOS voice session, automatic turn detection, audio engine and transport for Nexus clients. `--wav <16 kHz mono PCM16 file> [ws-url]` feeds a file through the session in place of the microphone; the example writes turn WAVs and `metrics.json` under the system temporary directory. It does not change the system volume or output device.

## Public API

On macOS, construct `session::VoiceConfig` with the WebSocket `url`, HTTP `turn_check_url`, extra `(name, value)` `headers`, `session_dir`, optional `server_pid`, optional 16 kHz mono `wav_samples`, `sounds`, and earcon `volume`. `VoiceSession::start(config)` returns `(VoiceHandle, Receiver<VoiceEvent>)`. The handle offers `mute`, `unmute`, `set_volume`, and blocking `stop`; dropping it also stops the session. Events include listening, turn sent, thinking, speaking, assistant text, tool, done, heard, barge, cancelled, errors, closure, turn checks, fallback and the final resource `Metrics` summary. `VoiceEvent::MicLevel { rms, capturing }` reports the microphone frame RMS (~25 Hz, 0 when muted, a final 0 on stop) directly on the events channel without entering the metrics log; `VoiceEvent::SpeechLevel { rms }` reports the RMS of the reply audio actually being played (after make-up gain/limiting, ~25 Hz, 0 when playback stops/barges/flushes, a final 0 on stop), also not in the metrics log. `VoiceEvent::Barge { reason }` is emitted when a server or local energy barge is accepted (`reason` is the server's, or `energy` locally). Any server `error` message is emitted as `VoiceEvent::Error { text }`. On any transport/receive error or abrupt close the session still writes `metrics.json` and always ends with `Closed` (after `Error` when there was a failure). `metrics.json` contains the duration, event log and resource summary/samples. GPU statistics describe the **whole device**, not only the server.

For Core, pass the exact proxy URLs supplied by the caller and include `Authorization: Bearer <token>` in the headers for HTTP. Core's WebSocket endpoint authenticates with its `token` query parameter, and both endpoints require the active Manager holder's `stream_id`. The WAV example can construct these with `--wav file.wav --core http://127.0.0.1:port --stream-id ID --token TOKEN`; an existing Core event stream and Manager voice lease are required. Treat URLs containing tokens as secrets.

The lower-level `client::Client` exposes blocking WebSocket turn, barge and control messages; `client::turn_check` performs the HTTP check. `turn::TurnDetector` and `engine::Resampler` are independently usable. `engine::Engine` provides macOS AVAudioEngine capture and playback. The session and engine are macOS-specific.

## Reference deviation

Capture uses a streaming windowed-sinc FIR resampler with filter history across callbacks, rather than scipy's per-call `resample_poly`. It has a small fixed latency and may differ at callback boundaries. Capture queues are bounded; frames or input chunks can be dropped if the consumer falls behind.

With user approval, barge detection is gated for the first 600 ms of a reply's audible playback (`VoiceConfig::barge_grace_ms`, default 600; 0 disables the grace). This applies to both Trelis frames and local energy-VAD interruptions and does not change the earcon guard. Live tests observed Trelis false-triggering on the model's first word in 2 of 4 silent replies, at roughly 0.9–1.3 seconds into the reply; AEC held after onset.

## Playback gain and echo gate

Replies are played through the VoiceProcessingIO output (the AEC reference), whose own output gain is reduced; replies therefore receive +9 dB make-up gain (`NEXUS_VOICE_REPLY_GAIN_DB` overrides the dB value) with a peak limiter at 0.98 and a 100 ms release. Earcons are not boosted. VPIO other-audio ducking is configured with advanced ducking off and level Min.

While playback is audible (and its 120 ms tail), Trelis barge frames are dropped unless the mic frame RMS exceeds an adaptive threshold of `max(0.06, 3 x echo_floor)`, where `echo_floor` is a slow EMA of mic RMS during audible playback in the call. Two consecutive 20 ms frames above the threshold are required, then the buffered onset frames are forwarded. `NEXUS_VOICE_BARGE_RMS` overrides the 0.06 floor; `NEXUS_LIVE_HEADPHONES=1` bypasses the gate. Outside playback turn detection is unchanged.

## Capture limit

A turn is capped at 45 s (`turn::MAX_CAPTURE`). If it still reaches the cap, the capture is cut at the last trailing-silence frame in the final 2 s when one exists, rather than mid-word; with no silence in that window the full capture is sent.

## AEC check

On macOS, `cargo run --example lfm_voice -- --aec-check ws://127.0.0.1:39781/voice` requires a running demo-mode LFM server with Trelis enabled and microphone permission. It currently uses `lfm3-playback.wav` and `test-question.wav` from `/Users/santosh.rajan/repos/duplex-eval`: the question arms the server's detector and the first five seconds of the reference playback fixture are played for both measurements. During playback the microphone is streamed as barge packets; a server barge ends that pass's detector stream, but measurement continues. RMS analysis uses capture-rate 20 ms frames, the reference's pre-playback and playback windows, and a 1.5 s settling period. Trelis runs remotely on streamed, resampled frames rather than locally on the recorded capture. Server replies are used only to arm the detector, not as the playback signal. The check refuses to run when system output is muted or zero, without changing settings. The two previous runs reported during development were made at system volume 0 and are invalid acoustic evidence. Acoustic verification is deferred until it can be run audibly.
