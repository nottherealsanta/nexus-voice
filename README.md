# nexus-voice

Work in progress: shared audio, turn detection and protocol primitives for the planned Nexus voice client. Network client and sessions are not yet implemented.

## Reference deviation

Capture uses a streaming windowed-sinc FIR resampler with filter history across callbacks, rather than scipy's per-call `resample_poly`. It has a small fixed latency and may differ at callback boundaries. Capture queues are bounded; frames or input chunks can be dropped if the consumer falls behind.
