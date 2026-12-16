# nexus-voice

Work in progress: shared audio, turn detection, protocol and a macOS voice session controller. `--wav <16 kHz mono PCM16 file> [ws-url]` feeds the WAV through the real session in place of the microphone. Session WAVs and an event/duration `metrics.json` are written under the system temporary directory by the example. CPU, memory and GPU resource sampling are not yet implemented.

## Reference deviation

Capture uses a streaming windowed-sinc FIR resampler with filter history across callbacks, rather than scipy's per-call `resample_poly`. It has a small fixed latency and may differ at callback boundaries. Capture queues are bounded; frames or input chunks can be dropped if the consumer falls behind.

## AEC check

On macOS, `cargo run --example lfm_voice -- --aec-check ws://127.0.0.1:39781/voice` requires a running demo-mode LFM server with Trelis enabled and microphone permission. It currently uses `lfm3-playback.wav` and `test-question.wav` from `/Users/santosh.rajan/repos/duplex-eval`: the question arms the server's detector and the first five seconds of the reference playback fixture are played for both measurements. During playback the microphone is streamed as barge packets; a server barge ends that pass's detector stream, but measurement continues. RMS analysis uses capture-rate 20 ms frames, the reference's pre-playback and playback windows, and a 1.5 s settling period. Trelis runs remotely on streamed, resampled frames rather than locally on the recorded capture. Server replies are used only to arm the detector, not as the playback signal. The check refuses to run when system output is muted or zero, without changing settings. The two previous runs reported during development were made at system volume 0 and are invalid acoustic evidence. Acoustic verification is deferred until it can be run audibly.
