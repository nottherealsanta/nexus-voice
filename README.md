# nexus-voice

Work in progress: shared audio, turn detection and protocol primitives for the planned Nexus voice client. Network client and sessions are not yet implemented.

## Reference deviation

Capture uses a streaming windowed-sinc FIR resampler with filter history across callbacks, rather than scipy's per-call `resample_poly`. It has a small fixed latency and may differ at callback boundaries. Capture queues are bounded; frames or input chunks can be dropped if the consumer falls behind.

## AEC check

On macOS, `cargo run --example lfm_voice -- --aec-check ws://127.0.0.1:39781/voice` requires a running demo-mode LFM server with Trelis enabled and microphone permission. It currently uses `lfm3-playback.wav` and `test-question.wav` from `/Users/santosh.rajan/repos/duplex-eval`: the question arms the server's detector and the first five seconds of the reference playback fixture are played for both measurements. During playback the microphone is streamed as barge packets; a server barge ends that pass's detector stream, but measurement continues. Unlike the reference, capture is resampled to 16 kHz before RMS measurements, the analysis uses wall-clock playback bounds, and Trelis runs remotely. Server replies are used only to arm the detector, not as the playback signal. Results can vary with ambient speech and device volume.
