// SPDX-License-Identifier: GPL-3.0-only
//! Terminal PipeWire test using only the engine's existing public APIs.
use deviant_audio_engine::{decode, ffi};
use serde::Deserialize;
use std::{
    ffi::{c_char, CString},
    io::{self, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Deserialize)]
struct Device {
    id: String,
    name: String,
}
#[derive(Clone, Debug, Deserialize)]
struct Format {
    sample_rate: u32,
    channels: u16,
    container_bits: u16,
    valid_bits: u16,
    float: bool,
}
#[derive(Debug, Deserialize)]
struct Stream {
    active: bool,
    exclusive: bool,
    format: Option<Format>,
    error: Option<String>,
    underrun_frames: u64,
    queued_frames: usize,
    pending_device_frames: usize,
}
#[derive(Deserialize)]
struct Capabilities {
    stream: Stream,
    hardware_output_available: bool,
    output_backend: String,
}
fn capabilities(id: u64) -> Result<Capabilities, String> {
    let text = abi_string(|p, n| unsafe { ffi::dae_capabilities_json(id, p, n) })
        .map_err(|e| format!("{e}: {}", last_error()))?;
    serde_json::from_str::<Capabilities>(&text).map_err(|e| e.to_string())
}
#[derive(Debug, Default, PartialEq)]
struct Options {
    list: bool,
    help: bool,
    device: Option<String>,
    rate: Option<u32>,
}
fn options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut args = args.into_iter();
    let mut opts = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list" => opts.list = true,
            "--help" | "-h" => opts.help = true,
            "--device" => {
                if opts.device.is_some() {
                    return Err("--device was supplied twice".into());
                }
                opts.device = Some(args.next().ok_or("--device needs a value")?);
            }
            "--rate" => {
                if opts.rate.is_some() {
                    return Err("--rate was supplied twice".into());
                }
                let rate = args
                    .next()
                    .ok_or("--rate needs a sample rate")?
                    .parse::<u32>()
                    .map_err(|_| "--rate must be an integer")?;
                if !(8000..=384000).contains(&rate) {
                    return Err("--rate must be 8000..384000 Hz".into());
                }
                opts.rate = Some(rate);
            }
            _ => return Err(format!("unknown argument: {arg}; use --help")),
        }
    }
    Ok(opts)
}
/// Select by 1-based number, exact id, exact name, or id/name
/// substring. Numbers and exact ids win; an ambiguous substring is an
/// error so the test never opens the wrong sink.
fn select<'a>(devices: &'a [Device], selection: &str) -> Result<&'a Device, String> {
    if let Ok(number) = selection.parse::<usize>() {
        return number
            .checked_sub(1)
            .and_then(|i| devices.get(i))
            .ok_or_else(|| "device number is outside the displayed list".into());
    }
    if let Some(d) = devices.iter().find(|d| d.id == selection) {
        return Ok(d);
    }
    if let Some(d) = devices.iter().find(|d| d.name == selection) {
        return Ok(d);
    }
    let mut matches = devices
        .iter()
        .filter(|d| d.id.contains(selection) || d.name.contains(selection));
    let first = matches
        .next()
        .ok_or("no device id or name contains that text")?;
    if matches.next().is_some() {
        return Err("multiple devices match; use --list and pick a number or exact id".into());
    }
    Ok(first)
}
// Each ABI function below receives a valid caller-owned buffer. Handle and
// buffers never escape the call, and engine shutdown is guaranteed by Drop.
fn abi_string(mut call: impl FnMut(*mut c_char, usize) -> usize) -> Result<String, String> {
    for _ in 0..8 {
        let size = call(std::ptr::null_mut(), 0);
        if size == 0 {
            return Err("engine could not return text".into());
        }
        if size > 16 * 1024 * 1024 {
            return Err("engine text response exceeds test limit".into());
        }
        let mut buf = vec![0u8; size];
        let required = call(buf.as_mut_ptr().cast(), buf.len());
        if required == 0 {
            return Err("engine text query failed".into());
        }
        if required <= buf.len() {
            if buf[required - 1] != 0 {
                return Err("engine text was not NUL terminated".into());
            }
            return String::from_utf8(buf[..required - 1].to_vec()).map_err(|e| e.to_string());
        }
    }
    Err("engine text size kept changing; retry the test".into())
}
fn last_error() -> String {
    abi_string(|p, n| unsafe { ffi::dae_last_error(p, n) })
        .unwrap_or_else(|_| "engine error unavailable".into())
}
fn check(code: i32) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}
struct Engine(u64);
impl Engine {
    fn new() -> Result<Self, String> {
        let id = ffi::dae_init();
        if id == 0 {
            Err(last_error())
        } else {
            Ok(Self(id))
        }
    }
    fn stream(&self) -> Result<Stream, String> {
        let text = abi_string(|p, n| unsafe { ffi::dae_capabilities_json(self.0, p, n) })
            .map_err(|e| format!("{e}: {}", last_error()))?;
        serde_json::from_str::<Capabilities>(&text)
            .map(|c| c.stream)
            .map_err(|e| e.to_string())
    }
    fn status_json(&self) -> Result<String, String> {
        abi_string(|p, n| unsafe { ffi::dae_capabilities_json(self.0, p, n) })
            .map_err(|e| format!("{e}: {}", last_error()))
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let code = ffi::dae_shutdown(self.0);
        if code != 0 {
            eprintln!("Shutdown failed: {}", last_error());
        }
    }
}
/// PipeWire is always shared: an active stream must report
/// exclusive == false, with no error.
fn live(stream: &Stream) -> Result<(), String> {
    if let Some(e) = &stream.error {
        return Err(format!("output stream error: {e}"));
    }
    if !stream.active {
        return Err("output stream became inactive; playback did not complete".into());
    }
    if stream.exclusive {
        return Err("PipeWire stream claims exclusive mode; the backend must never do that".into());
    }
    Ok(())
}
fn fade(pcm: &mut [f32], rate: u32, channels: usize) {
    let frames = pcm.len() / channels;
    let ramp = (rate as usize / 100).min(frames / 2).max(1);
    for (n, frame) in pcm.chunks_exact_mut(channels).enumerate() {
        let gain = (n.min(frames - 1 - n) as f32 / ramp as f32).min(1.0);
        for sample in frame {
            *sample *= gain;
        }
    }
}
// Embed the existing fixture so the executable can be moved away from the
// checkout. The decoder accepts local files, so materialize a private temporary
// copy, then remove it when decoding ends. create_new avoids following symlinks.
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            let path = std::env::temp_dir().join(format!(
                "deviant-pw-{}-{}.flac",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create temporary fixture: {e}")),
            };
            let fixture = Self(path);
            let written = file.write_all(include_bytes!("../tests/fixtures/tone.flac"));
            drop(file);
            written.map_err(|e| format!("cannot write temporary fixture: {e}"))?;
            return Ok(fixture);
        }
        Err("could not create a unique temporary fixture".into())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            eprintln!(
                "Could not remove temporary fixture {}: {e}",
                self.0.display()
            );
        }
    }
}
fn clip(rate: u32) -> Result<Vec<f32>, String> {
    // This is the committed, synthetic 50 ms FLAC fixture; no downloads or
    // external programs are involved. Decode entirely before opening output.
    let fixture = Fixture::new()?;
    let mut decoder = decode::NativeDecoder::open(&fixture.0)
        .map_err(|e| format!("could not decode embedded FLAC fixture: {e}"))?;
    if decoder.info.channels != 2 || decoder.info.sample_rate != 48000 {
        return Err("fixture unexpectedly changed format; expected 48 kHz stereo".into());
    }
    let mut sample = Vec::new();
    loop {
        let block = decoder.read(4096)?;
        if block.is_empty() {
            break;
        }
        sample.extend(block);
        if sample.len() > 48000 * 2 {
            return Err("fixture exceeds one second; refusing unbounded preload".into());
        }
    }
    if sample.is_empty() {
        return Err("fixture decoded to no frames".into());
    }
    if rate != 48000 {
        sample = decode::resample(&sample, 48000, rate, 2)?;
        println!(
            "Fixture explicitly resampled: 48000 -> {rate} Hz (offline linear interpolation)."
        );
    }
    for s in &mut sample {
        *s *= 0.5;
    }
    fade(&mut sample, rate, 2);
    println!(
        "Decoded sample: FLAC, source 48000 Hz / 16-bit / 2 channels; {} output frames.",
        sample.len() / 2
    );
    let mut tone = Vec::with_capacity(rate as usize * 2);
    for n in 0..rate {
        let value = 0.05 * (std::f32::consts::TAU * 440.0 * n as f32 / rate as f32).sin();
        tone.extend([value, value]);
    }
    fade(&mut tone, rate, 2);
    tone.resize(tone.len() + rate as usize / 5 * 2, 0.0); // 200 ms gap.
    tone.extend(sample);
    tone.resize(tone.len() + rate as usize / 10 * 2, 0.0); // 100 ms tail.
    if tone.len() > rate as usize * 2 * 2 {
        return Err("test clip exceeds engine's two-second queue".into());
    }
    Ok(tone)
}
fn run(opts: Options) -> Result<(), String> {
    if opts.help {
        println!(
            "PipeWire playback test (Linux shared output only)\n\
Usage: cargo run --locked --release --features pipewire-backend --example pipewire_playback -- [OPTIONS]\n\
  --list                 List PipeWire sinks without playing\n\
  --device ID|NAME|NUM   Select a 1-based number, exact id, exact name or substring\n\
  --rate HZ              Requested output rate; default 48000\n\
  --help                 Show this help\n\
With no --device, plays to the server default sink. Plays a quiet 1 s\n\
440 Hz tone, a gap, and the committed 50 ms decoded FLAC sample."
        );
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        return Err("this PipeWire test requires Linux".into());
    }
    let text = abi_string(|p, n| unsafe { ffi::dae_devices_json(p, n) })
        .map_err(|e| format!("device enumeration failed: {e}: {}", last_error()))?;
    let devices: Vec<Device> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    println!("Available PipeWire sinks:");
    for (i, d) in devices.iter().enumerate() {
        println!("  {}. {}\n     ID: {}", i + 1, d.name, d.id);
    }
    if devices.is_empty() {
        return Err("no PipeWire sinks found; is the server running?".into());
    }
    if opts.list {
        return Ok(());
    }
    // Empty id selects the server default sink.
    let chosen_id = match &opts.device {
        None => String::new(),
        Some(s) => select(&devices, s)?.id.clone(),
    };
    if opts.device.is_some() {
        let chosen = select(&devices, opts.device.as_deref().unwrap())?;
        println!("Chosen sink: {}\nSink ID: {}", chosen.name, chosen.id);
    } else {
        println!("Using server default sink (no --device given).");
    }
    let rate = opts.rate.unwrap_or(48000);
    let pcm = clip(rate)?;
    let engine = Engine::new()?;
    let caps = capabilities(engine.0)?;
    if !caps.hardware_output_available || caps.output_backend != "pipewire" {
        return Err(format!(
            "backend not reported as pipewire (available={} backend={})",
            caps.hardware_output_available, caps.output_backend
        ));
    }
    // Parity with the WASAPI harness: request 24 valid bits in a
    // 32-bit integer container; the engine may negotiate a different
    // representation at the same rate and channel count.
    println!("Request: {rate} Hz / 24 valid bits in 32-bit integer containers / 2 channels.");
    let device_id = CString::new(chosen_id).map_err(|e| e.to_string())?;
    let opened =
        unsafe { ffi::dae_open_exclusive(engine.0, device_id.as_ptr(), rate, 2, 32, 24, 0) };
    if let Err(e) = check(opened) {
        return Err(format!("OPEN FAILED: {e}\nNo fallback stream was opened."));
    }
    let before = engine.stream()?;
    live(&before)?;
    println!(
        "Stream status JSON at open:\n{}",
        engine
            .status_json()
            .unwrap_or_else(|e| format!("(unavailable: {e})"))
    );
    let f = before
        .format
        .as_ref()
        .ok_or("engine omitted negotiated format")?;
    println!(
        "Actual negotiated format: {} Hz / {} valid bits in {}-bit {} containers / {} channels.",
        f.sample_rate,
        f.valid_bits,
        f.container_bits,
        if f.float { "float" } else { "integer PCM" },
        f.channels
    );
    println!("Exclusive mode: NO (PipeWire is always shared; exclusive must stay false).");
    if f.sample_rate != rate || f.channels != 2 {
        return Err("negotiated rate/channels differ from the prepared clip".into());
    }
    // One atomic, all-or-nothing enqueue: every frame is available before the
    // worker can start consuming this clip. There is no streaming producer to
    // starve mid-clip. Startup and post-clip idle frames remain counted by engine.
    check(unsafe { ffi::dae_feed_frames(engine.0, pcm.as_ptr(), pcm.len(), rate, 2) })?;
    println!("Playing: quiet 440 Hz tone, 200 ms gap, short 1 kHz decoded FLAC sample.");
    let deadline = Instant::now() + Duration::from_secs(10);
    let end = loop {
        let stream = engine.stream()?;
        live(&stream)?;
        if stream.queued_frames == 0 && stream.pending_device_frames == 0 {
            break stream;
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for playback to drain; not reporting completion".into());
        }
        thread::sleep(Duration::from_millis(5));
    };
    println!(
        "Playback completed: YES (all queued frames drained; stream remained active and shared)."
    );
    println!(
        "Raw empty-queue silence frames: {} total; {} since the pre-feed snapshot (includes startup/end padding).",
        end.underrun_frames,
        end.underrun_frames.saturating_sub(before.underrun_frames)
    );
    println!(
        "Stream status JSON after drain:\n{}",
        engine
            .status_json()
            .unwrap_or_else(|e| format!("(unavailable: {e})"))
    );
    println!(
        "Hardware/driver underrun-free delivery: UNKNOWN; the engine has no driver glitch counter."
    );
    check(ffi::dae_close_stream(engine.0))?;
    Ok(())
}
fn main() -> std::process::ExitCode {
    match options(std::env::args().skip(1)).and_then(run) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "TEST FAILED: {e}\nPlayback success / underrun-free delivery: NOT CONFIRMED."
            );
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn devices() -> Vec<Device> {
        vec![
            Device {
                id: "alsa_output.pci.stereo".into(),
                name: "Built-in Audio Analog Stereo".into(),
            },
            Device {
                id: "easyeffects_sink".into(),
                name: "Easy Effects Sink".into(),
            },
        ]
    }
    #[test]
    fn selection_prefers_number_exact_id_and_name() {
        let devices = devices();
        assert_eq!(select(&devices, "2").unwrap().id, "easyeffects_sink");
        assert_eq!(
            select(&devices, "alsa_output.pci.stereo").unwrap().name,
            "Built-in Audio Analog Stereo"
        );
        assert_eq!(
            select(&devices, "Easy Effects Sink").unwrap().id,
            "easyeffects_sink"
        );
        // Unique substrings also select.
        assert_eq!(
            select(&devices, "easyeffects").unwrap().id,
            "easyeffects_sink"
        );
        assert_eq!(
            select(&devices, "Analog").unwrap().id,
            "alsa_output.pci.stereo"
        );
    }
    #[test]
    fn selection_rejects_invalid_and_ambiguous() {
        let devices = devices();
        for invalid in ["0", "3", "nope", ""] {
            assert!(select(&devices, invalid).is_err(), "{invalid}");
        }
        // "e" matches both ids/names.
        assert!(select(&devices, "e").is_err());
        // Ambiguity is by substring, not exactness: exact names still win.
        let dupes = vec![
            Device {
                id: "a_sink".into(),
                name: "Sink".into(),
            },
            Device {
                id: "b_sink".into(),
                name: "Sink".into(),
            },
        ];
        assert!(select(&dupes, "sink").is_err());
        assert!(select(&dupes, "a_sink").unwrap().id == "a_sink");
    }
    #[test]
    fn cli_rejects_malformed_options() {
        assert!(options(["--rate", "bad"].map(str::to_owned)).is_err());
        assert!(options(["--device"].map(str::to_owned)).is_err());
        assert!(options(["--rate", "1"].map(str::to_owned)).is_err());
        assert!(options(["--wat"].map(str::to_owned)).is_err());
        let opts =
            options(["--device", "easyeffects", "--rate", "44100"].map(str::to_owned)).unwrap();
        assert_eq!(opts.device.as_deref(), Some("easyeffects"));
        assert_eq!(opts.rate, Some(44100));
    }
    #[test]
    fn status_accepts_only_active_shared_without_error() {
        let mut s = Stream {
            active: true,
            exclusive: false,
            format: None,
            error: None,
            underrun_frames: 0,
            queued_frames: 0,
            pending_device_frames: 0,
        };
        assert!(live(&s).is_ok());
        // PipeWire must never claim exclusive.
        s.exclusive = true;
        assert!(live(&s).is_err());
        s.exclusive = false;
        s.active = false;
        assert!(live(&s).is_err());
        s.active = true;
        s.error = Some("device removed".into());
        assert!(live(&s).is_err());
    }
}
