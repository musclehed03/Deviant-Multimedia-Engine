[![Title card](title-card.png)](https://github.com/musclehed03)

[github.com/musclehed03](https://github.com/musclehed03) · [dollhousedeviants.com](https://dollhousedeviants.com)

# Deviant Multimedia Engine™

Standalone GPL-3.0-only Rust `cdylib`/`rlib` engine for native decoding and
audio output, with a C ABI and native local-file decode. No UI, installer,
network calls, telemetry, accounts, or Flow-Tube code. A future Tauri host can
load this library; no host integration is included here. Linux (PipeWire) and
Android are the target platforms going forward; WASAPI exclusive output is the
existing legacy Windows backend. Linux hardware output exists behind the
non-default `pipewire-backend` Cargo feature; without that feature Linux
builds still report hardware output unavailable.

## Build and test

Install stable Rust (minimum 1.87). On Windows install Visual Studio Build Tools
with **Desktop development with C++**, then use an x64 developer terminal:

```sh
cargo build --locked --release
cargo test --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
python examples/ffi_smoke.py
```

Outputs: `target/release/deviant_audio_engine.dll` and its import library on
Windows, `libdeviant_audio_engine.so` on Linux. The public header is
[include/deviant_audio_engine.h](include/deviant_audio_engine.h). Use matching
host/DLL architectures. Linux builds support decoding and mock tests; hardware
output reports unavailable unless the `pipewire-backend` feature is enabled.
Cargo downloads dependencies at build time; the engine itself performs no
network activity. After fetching dependencies, use
`cargo build --locked --offline --release` for an offline build.

### PipeWire backend (Linux)

The `pipewire-backend` feature compiles the Linux output backend
([src/pipewire_backend.rs](src/pipewire_backend.rs)): real PipeWire sink
enumeration, shared (never exclusive) playback streams, and
`"output_backend": "pipewire"` in the capabilities JSON with
`hardware_output_available` true. It needs the system PipeWire
development files and a C toolchain for the sys-crate bindgen step:

```sh
apt install libpipewire-0.3-dev libspa-0.2-dev clang
```

then:

```sh
cargo build --locked --release --features pipewire-backend
cargo test --locked --all-targets --features pipewire-backend
cargo clippy --locked --all-targets --features pipewire-backend -- -D warnings
cargo build --locked --release --features pipewire-backend --example pipewire_playback
```

`examples/pipewire_playback.rs` lists sinks, selects with
`--device <number|exact id|exact name|substring>`, plays the generated tone
plus the committed FLAC fixture through the public FFI, and prints stream
status JSON at open and after drain. With no `--device` it plays to the
server default sink, so it runs headless against a virtual/null sink.

CI in [.github/workflows/ci.yml](.github/workflows/ci.yml) runs format, lint,
unit/mock tests, release builds and an exported C ABI smoke test on both Windows
and Linux. Tests never need a real audio endpoint. `examples/ffi_smoke.py` uses
only Python's standard library and does not open a hardware stream.

For the interactive Windows USB DAC playback check, see [TESTING.md](TESTING.md).
It lists devices, opens exclusive output and plays a generated tone plus the
committed FLAC fixture through the existing engine APIs.

## Proof loop (GATE 2)

This is the Designer Core-Engine™ joining contract gate: Lumi-Core Engine
v1.0.0 (frozen rev `18d30d02eb6bf93d243086ce396b1029d1cb6763`) measurably
verifies that DME's DSP applied a claimed EQ curve — and rejects the same
claim when the processing was not applied.

What it proves: an 8 s broadband white-noise signal (48 kHz stereo, real
energy in all 31 ISO bands) is analyzed dry, run through DME's
`DspProcessor` with LOW_SHELF 200 Hz +4 dB / PEAK 1000 Hz +6 dB /
HIGH_SHELF 8000 Hz -5 dB (preamp 0, master gain 0), and analyzed again.
The claim is the analytic magnitude response of DME's own designed biquads
at each ISO band center, summed across bands — derived from the filter
math, never hand-tuned. `verify_eq_upgrade` must return verified for the
wet run and unverified for a flat (no-curve) negative control.

Run it with:

```sh
cargo run --locked --example proof_loop
```

Exit code is 0 only when the wet run verifies AND the flat control is
rejected. `tests/proof_loop.rs` mirrors the same logic as a CI
integration test.

Note: `lumi-core` is a dev-dependency for verification only. The shipped
library never links it; that link belongs to the Designer Core-Engine
assembly, not to DME alone.

## Output behavior

* Active render endpoints are enumerated by stable endpoint ID and friendly
  name. A null/empty ID selects the current default render endpoint.
* A dedicated MTA worker owns all COM objects. WASAPI is initialized with
  `EventsExclusive`, with driver-period alignment and an aligned-buffer retry.
  Each event fills the full exclusive buffer. Startup primes silence; an empty
  queue also emits silence and increments the underrun counter.
* Negotiation tries the requested PCM representation, then float32, 24-in-32,
  packed 24, PCM16 and PCM32 as needed. Only successful exclusive initialization
  marks the stream exclusive. Rate and channel count never silently change.
* Exclusive denied, busy, unsupported format, unplug, driver failure and event
  timeout return an error or mark the stream inactive with an error. The WASAPI
  backend never opens shared mode. The caller may choose a different device/rate or a
  different output engine after seeing the failure.
* On Linux with `pipewire-backend`, output is shared only: the stream reports
  `exclusive: false` always, and a failed open returns the error through the
  status/`dae_last_error` pattern and opens nothing. Rate and channel count
  are never changed silently; representations may fall back per the same
  negotiation order.
* Supported engine layouts are mono/stereo, 8–384 kHz, PCM16/24/32 and float32.
  These bounds are not a claim about any particular device. Capabilities expose
  only the actual negotiated stream format, not an exhaustive device format
  matrix. The OS driver is authoritative at open time.

PCM enters a bounded two-second interleaved float32 queue. Integer output is
rounded, clipped and packed with valid bits aligned to the most significant
container bits. Stored EQ/gain plans process in the feed path, mismatched
feed rates (or a stored tempo) convert through the streaming resampler, and a
started mix plan crossfades the incoming feed against the queued tail; there
is no volume control, dither, automatic remixing beyond the started crossfade,
or silent conversion. Float conversion and integer quantization can
change samples; end-to-end delivery is reported as **unverified**.

## Decode and sample rates

[Symphonia](https://github.com/pdeljanov/Symphonia) handles AAC-LC (MP4/M4A and
ADTS), FLAC and PCM. `opus-decoder` plus `ogg` handles Ogg Opus version 1,
mapping family 0 mono/stereo. Opus output is 48 kHz, honors pre-skip, header gain
and final granule trim, and rejects chained/multiplexed streams. Its float API
internally uses 16-bit PCM, which is explicitly reported. Decoder support is
not a promise to support every profile/container. Failed packets are errors.

Prefer opening output at the track rate. Feeding a rate different from the
negotiated output rate (same channel count) converts it in the feed path with
the streaming sinc resampler (`src/resample.rs`: 256-tap BlackmanHarris2,
antialiased, f64; queryable via the capabilities `resample` object with
`active`, `input_rate`, `output_rate` and `latency_frames`). Channel mismatches
are still rejected, never silently converted. `dae_resample` provides optional
**offline linear interpolation** for complete clips, limited to 16M
input/output samples. It has no antialias filter; downsampling can alias. Do
not run it independently on streaming chunks — use the feed-path streaming
resampler instead. AAC priming/padding may remain; seamless AAC transitions
are not promised.

**Licensing question:** Symphonia is MPL-2.0, not permissive. It is retained as
the requested decoder choice, with its GPL combination and redistribution
obligations flagged in [THIRD_PARTY.md](THIRD_PARTY.md), along with AAC patent
questions and the Opus implementation's maturity/precision limits. Review that
file before binary distribution. The engine's license is [GPLv3](LICENSE).

## Mix execution and turntable tempo

Mix plans no longer sit idle. Store one with `dae_set_mix_plan_json`
(`duration_ms`, `curve`, optional `tempo_ratio`), then start it with
`dae_begin_crossfade`: the overlap is `duration_ms` at the current stream
rate, and every later `dae_feed_frames` call is the incoming track. The
engine mixes the incoming head against the queued tail in place — sample for
sample under the stored curve — and appends the rest normally. Gain laws are
plain amplitude math: Linear and EqualGain ramp `1-t`/`t`, EqualPower follows
`cos`/`sin` for constant power.

Tempo is resampler-ratio tempo, turntable-style: while a plan with
`tempo_ratio != 1.0` is stored, every feed converts at
`(source_rate * tempo_ratio) -> stream_rate`, so matched rates still pass
through the streaming sinc resampler and output shrinks or grows by the
ratio. Speed and pitch move together; nothing here is pitch-preserving
time-stretch, and no doc, comment, or JSON claims otherwise. The
capabilities `resample` object reports the applied `tempo_ratio` (1.0 when
none), and the `seam` object carries live `mix` state: whether a crossfade
is active, its curve and duration, the frames actually mixed so far, and
`0.0..=1.0` progress.

End-of-stream needs one extra call: `dae_resample_flush` drains the
resampler's buffered tail into the queue and returns the frames flushed (0
when there is nothing to drain). Replacing the mix plan mid-crossfade
cancels the fade and reports inactive; closing the stream clears it. A short
queue completes the fade early and reports the frames actually mixed.

## C ABI v1 usage

1. Call `dae_init()`; retain the nonzero integer handle. Query
   `dae_devices_json` with null/0, allocate the returned byte count, then call
   again to copy UTF-8 JSON. All text sizes include the terminating NUL.
2. `dae_decode_open(handle, local_path)` opens a local UTF-8 path and decodes the
   first packet to establish actual source format. Query
   `dae_capabilities_json` for track rate/channels before opening output.
3. `dae_open_exclusive` requests a device, rate, channel count, container bits,
   valid bits and float flag. Query capabilities again: output representation
   may differ from the request. A failure opens no shared stream.
4. Repeatedly call `dae_decode_read` into a caller-owned float buffer, then
   `dae_feed_frames`. Read capacity and feed counts are **samples**;
   `written_frames` is **frames per channel**. A successful read of zero frames
   means EOF. Keep the block and retry if feed reports queue-full; never decode
   the next block until the current one is accepted.
5. To finish playback, poll capabilities until both `queued_frames` and
   `pending_device_frames` are zero while `active` is true. The latter counts
   queued-audio frames in the last submitted device buffer and is cleared at the
   next buffer event. Check `stream.error` throughout playback.
6. `dae_close_stream` stops immediately and discards queued audio;
   `dae_decode_close` closes only the decoder. `dae_shutdown` closes both and
   invalidates the handle. Reopening a stream first closes the old stream.

Status functions return 0 on success and -1 on failure. Call `dae_last_error`
on the **same thread** after failure. Errors remain until the next failure;
success need not clear them. JSON functions return 0 on error, otherwise the
required buffer size. Undersized buffers are untouched; retry if required size
grows. The header specifies pointer validity and ownership rules. Invalid IDs,
nulls and bounded lengths are checked; a C caller must still supply valid,
properly aligned memory. Rust panics are caught at exported boundaries; process
allocation failure and invalid foreign pointers cannot be recovered this way.

Calls serialize access and may block (file I/O, stream startup/shutdown). Use a
host control/decode thread, never a real-time audio callback. Output owns its
own event thread; feed backpressure prevents unlimited buffering.

## Honest capabilities

The JSON contains ABI version, compiled decoder availability, platform output
availability, live stream status, actual output format (rate, channels,
container bits, valid bits, float/integer), underruns and queue state. Track
metadata is separate: source codec/rate/channels, source bit depth when known,
source bitrate when known, and decoder precision where constrained.
`hardware_output_available` means the backend is compiled for this platform,
not that a working endpoint exists or exclusive permission is granted.

Unknown source fields are JSON `null`. Lossy codecs have no asserted source PCM
bit depth. `source_bitrate_bps` stays null when not reliably supplied;
`measured_payload_bitrate_bps` is a running compressed-packet-byte average over
decoded packet duration, excluding container overhead. It is not the encoder's
nominal bitrate. No field asserts verified end-to-end sample identity.

## Validation limits

Co-located unit tests cover format negotiation, busy/unsupported mock devices,
PCM packing, finite/frame validation, rate rejection, backpressure, event fill,
underrun accounting, shutdown, stale handles, buffer sizing, panic containment,
resampling and real AAC/FLAC/Opus fixture decoding. Synthetic fixtures and codec
limits are described in THIRD_PARTY.md.

Before release, manually test on Windows: default and explicit endpoints,
multiple supported source rates, exclusive disabled in Sound settings, a busy
endpoint, unsupported rates, unplug during playback, long playback with queue
backpressure, drain, reopen and shutdown. CI and cross-compilation cannot prove
hardware behavior, driver correctness or physical output identity.
