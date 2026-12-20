//! C ABI v1. Handles are validated integer IDs, never Rust pointers.
//! Calls are serialized. Caller buffers must remain valid for each call and may
//! not alias other pointer arguments. No Rust allocation crosses the ABI.
use crate::{
    decode::{self, NativeDecoder},
    dsp::{BandSpec, BandType, DspProcessor, REFERENCE_SAMPLE_RATE},
    output::{Format, SharedQueue, StreamStatus},
    resample::StreamingResampler,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{c_char, CStr},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{Mutex, OnceLock},
    thread::JoinHandle,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum EqBandType {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    Notch,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EqBand {
    frequency: f64,
    gain: f64,
    q: f64,
    #[serde(rename = "type")]
    band_type: EqBandType,
    #[serde(default = "eq_enabled_default")]
    enabled: bool,
}
fn eq_enabled_default() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EqCurve {
    preamp: f64,
    bands: Vec<EqBand>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum MixCurve {
    EqualPower,
    EqualGain,
    Linear,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MixPlan {
    duration_ms: u64,
    curve: MixCurve,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tempo_ratio: Option<f64>,
}

fn parse_eq_curve(s: &str) -> Result<EqCurve, String> {
    let curve: EqCurve =
        serde_json::from_str(s).map_err(|e| format!("malformed EQ curve JSON: {e}"))?;
    if !curve.preamp.is_finite() || !(-24.0..=24.0).contains(&curve.preamp) {
        return Err("preamp out of range -24..24".into());
    }
    if curve.bands.len() > 31 {
        return Err("too many EQ bands: at most 31".into());
    }
    for (i, b) in curve.bands.iter().enumerate() {
        if !b.frequency.is_finite() || !(20.0..=20000.0).contains(&b.frequency) {
            return Err(format!("EQ band {i} frequency out of range 20..20000"));
        }
        // Gain limits apply to every band type; non-gain types (low/high
        // pass, notch) accept and store the given gain as-is.
        if !b.gain.is_finite() || !(-24.0..=24.0).contains(&b.gain) {
            return Err(format!("EQ band {i} gain out of range -24..24"));
        }
        if !b.q.is_finite() || !(0.1..=20.0).contains(&b.q) {
            return Err(format!("EQ band {i} q out of range 0.1..20"));
        }
    }
    Ok(curve)
}

fn parse_gain(s: &str) -> Result<f64, String> {
    #[derive(Deserialize)]
    struct GainInput {
        gain_db: f64,
    }
    let g: GainInput = serde_json::from_str(s).map_err(|e| format!("malformed gain JSON: {e}"))?;
    if !g.gain_db.is_finite() || !(-24.0..=24.0).contains(&g.gain_db) {
        return Err("gain_db out of range -24..24".into());
    }
    Ok(g.gain_db)
}

fn parse_mix_plan(s: &str) -> Result<MixPlan, String> {
    let plan: MixPlan =
        serde_json::from_str(s).map_err(|e| format!("malformed mix plan JSON: {e}"))?;
    if plan.duration_ms == 0 {
        return Err("duration_ms must be > 0".into());
    }
    if let Some(t) = plan.tempo_ratio {
        if !t.is_finite() || !(0.5..=2.0).contains(&t) {
            return Err("tempo_ratio out of range 0.5..2.0".into());
        }
    }
    Ok(plan)
}

impl EqBandType {
    /// Flow's `hasGain`: true only for PEAK, LOW_SHELF, HIGH_SHELF.
    fn has_gain(self) -> bool {
        matches!(
            self,
            EqBandType::Peak | EqBandType::LowShelf | EqBandType::HighShelf
        )
    }
    fn dsp_type(self) -> BandType {
        match self {
            EqBandType::Peak => BandType::Peak,
            EqBandType::LowShelf => BandType::LowShelf,
            EqBandType::HighShelf => BandType::HighShelf,
            EqBandType::LowPass => BandType::LowPass,
            EqBandType::HighPass => BandType::HighPass,
            EqBandType::Notch => BandType::Notch,
        }
    }
}

struct Engine {
    queue: Option<SharedQueue>,
    worker: Option<JoinHandle<()>>,
    decoder: Option<NativeDecoder>,
    last_stream: StreamStatus,
    eq: Option<EqCurve>,
    gain_db: Option<f64>,
    mix_plan: Option<MixPlan>,
    dsp: DspProcessor,
    /// Streaming sinc resampler. Present only while a non-identity
    /// rate conversion is really in the feed path (source rate !=
    /// negotiated output rate, channels equal). Matched rates take
    /// exactly the pre-Build-4 path with no resampler involved.
    resampler: Option<StreamingResampler>,
}
impl Default for Engine {
    fn default() -> Self {
        Self {
            queue: None,
            worker: None,
            decoder: None,
            last_stream: StreamStatus::default(),
            eq: None,
            gain_db: None,
            mix_plan: None,
            dsp: DspProcessor::new(),
            resampler: None,
        }
    }
}
impl Engine {
    /// Sample rate DSP coefficients are designed against: the live
    /// stream rate when a stream exists, else the last known rate,
    /// else Flow's 48 kHz reference.
    fn dsp_rate(&self) -> u32 {
        self.queue
            .as_ref()
            .and_then(|q| {
                q.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .status
                    .format
                    .map(|f| f.sample_rate)
            })
            .or_else(|| self.last_stream.format.map(|f| f.sample_rate))
            .unwrap_or(REFERENCE_SAMPLE_RATE)
    }
    /// Recompute DSP coefficients from the stored curve + gain,
    /// keeping delay state so plan changes do not click.
    fn rebuild_dsp(&mut self) {
        let bands: Vec<BandSpec> = self
            .eq
            .as_ref()
            .map(|c| {
                c.bands
                    .iter()
                    .map(|b| BandSpec {
                        band_type: b.band_type.dsp_type(),
                        frequency: b.frequency,
                        gain_db: b.gain,
                        q: b.q,
                        enabled: b.enabled,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let preamp = self.eq.as_ref().map_or(0.0, |c| c.preamp);
        let channels = self
            .queue
            .as_ref()
            .and_then(|q| {
                q.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .status
                    .format
                    .map(|f| f.channels as usize)
            })
            .unwrap_or(2);
        self.dsp
            .set_curve(preamp, &bands, self.gain_db, self.dsp_rate(), channels);
    }
}
impl Engine {
    fn close(&mut self) {
        // Closing discards queued audio and any sub-chunk remainder
        // buffered in the resampler: the stream stops immediately.
        self.resampler = None;
        if let Some(q) = &self.queue {
            q.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        if let Some(q) = self.queue.take() {
            let mut q = q.lock().unwrap_or_else(|e| e.into_inner());
            q.status.active = false;
            q.status.exclusive = false;
            q.status.pending_device_frames = 0;
            q.samples.clear();
            self.last_stream = q.snapshot();
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}
#[derive(Default)]
struct Registry {
    next: u64,
    engines: HashMap<u64, Engine>,
}
static ENGINES: OnceLock<Mutex<Registry>> = OnceLock::new();
thread_local! { static ERROR: RefCell<String> = const { RefCell::new(String::new()) }; }
fn set_error(e: &str) {
    ERROR.with(|s| *s.borrow_mut() = e.replace('\0', "?"));
}
fn guard<T: Default>(f: impl FnOnce() -> Result<T, String>) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            set_error(&e);
            T::default()
        }
        Err(_) => {
            set_error("internal panic caught at C ABI boundary");
            T::default()
        }
    }
}
fn status(f: impl FnOnce() -> Result<(), String>) -> i32 {
    if guard(|| {
        f()?;
        Ok(true)
    }) {
        0
    } else {
        -1
    }
}
fn with_engine<T>(id: u64, f: impl FnOnce(&mut Engine) -> Result<T, String>) -> Result<T, String> {
    let mut r = ENGINES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    f(r.engines.get_mut(&id).ok_or("invalid engine handle")?)
}
unsafe fn text<'a>(p: *const c_char) -> Result<&'a str, String> {
    if p.is_null() {
        return Err("null string".into());
    }
    CStr::from_ptr(p)
        .to_str()
        .map_err(|_| "string must be UTF-8".into())
}
unsafe fn copy_text(s: &str, out: *mut c_char, capacity: usize) -> usize {
    let needed = s.len() + 1;
    if !out.is_null() && capacity >= needed {
        std::ptr::copy_nonoverlapping(s.as_ptr(), out.cast(), s.len());
        *out.add(s.len()) = 0;
    }
    needed
}

#[no_mangle]
pub extern "C" fn dae_init() -> u64 {
    guard(|| {
        let mut r = ENGINES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        r.next = r.next.checked_add(1).ok_or("handle IDs exhausted")?;
        let id = r.next;
        r.engines.insert(id, Engine::default());
        Ok(id)
    })
}
#[no_mangle]
pub extern "C" fn dae_shutdown(id: u64) -> i32 {
    status(|| {
        let engine = ENGINES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .engines
            .remove(&id)
            .ok_or("invalid engine handle")?;
        drop(engine);
        Ok(())
    })
}
/// # Safety
/// `out` must be null or writable for `capacity` bytes.
#[no_mangle]
pub unsafe extern "C" fn dae_last_error(out: *mut c_char, capacity: usize) -> usize {
    guard(|| Ok(ERROR.with(|s| copy_text(&s.borrow(), out, capacity))))
}
/// # Safety
/// `out` must be null or writable for `capacity` bytes.
#[no_mangle]
pub unsafe extern "C" fn dae_devices_json(out: *mut c_char, capacity: usize) -> usize {
    guard(|| {
        #[cfg(windows)]
        let devices = crate::windows::devices()?;
        #[cfg(all(target_os = "linux", feature = "pipewire-backend"))]
        let devices = crate::pipewire_backend::devices()?;
        #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire-backend"))))]
        let devices: Vec<crate::output::DeviceInfo> = Vec::new();
        let s = serde_json::to_string(&devices).map_err(|e| e.to_string())?;
        Ok(copy_text(&s, out, capacity))
    })
}
/// # Safety
/// `device_id` must be null (default endpoint) or a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn dae_open_exclusive(
    id: u64,
    device_id: *const c_char,
    sample_rate: u32,
    channels: u16,
    container_bits: u16,
    valid_bits: u16,
    float_pcm: u8,
) -> i32 {
    status(|| {
        if float_pcm > 1 {
            return Err("float_pcm must be 0 or 1".into());
        }
        let requested = Format {
            sample_rate,
            channels,
            container_bits,
            valid_bits,
            float: float_pcm == 1,
        }
        .validate()?;
        let device_id = if device_id.is_null() {
            String::new()
        } else {
            text(device_id)?.to_owned()
        };
        with_engine(id, |engine| {
            engine.close();
            engine.last_stream = StreamStatus::default();
            #[cfg(windows)]
            let opened = crate::windows::start(device_id, requested);
            #[cfg(all(target_os = "linux", feature = "pipewire-backend"))]
            let opened = crate::pipewire_backend::start(device_id, requested);
            #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire-backend"))))]
            let opened: Result<(SharedQueue, JoinHandle<()>), String> = {
                let _ = (device_id, requested);
                Err(
                    "WASAPI exclusive output is only available on Windows; no shared stream opened"
                        .into(),
                )
            };
            match opened {
                Ok((q, w)) => {
                    engine.queue = Some(q);
                    engine.worker = Some(w);
                    Ok(())
                }
                Err(e) => {
                    engine.last_stream.error = Some(e.clone());
                    Err(e)
                }
            }
        })
    })
}
#[no_mangle]
pub extern "C" fn dae_close_stream(id: u64) -> i32 {
    status(|| {
        with_engine(id, |e| {
            e.close();
            Ok(())
        })
    })
}
/// # Safety
/// `samples` must address `sample_count` readable f32 values, including for zero
/// length. The memory must not be mutated concurrently.
#[no_mangle]
pub unsafe extern "C" fn dae_feed_frames(
    id: u64,
    samples: *const f32,
    sample_count: usize,
    rate: u32,
    channels: u16,
) -> i32 {
    status(|| {
        if samples.is_null() || sample_count > 16_777_216 {
            return Err("null/oversize PCM buffer".into());
        }
        let pcm = std::slice::from_raw_parts(samples, sample_count);
        with_engine(id, |e| {
            // The DSP block path: every frame batch is processed
            // (preamp -> EQ bands -> gain) before it reaches the
            // queue, so the mock queue and the legacy WASAPI worker
            // (which pulls via Queue::render) both observe processed
            // audio. Identity plans skip the copy entirely:
            // bit-transparent, no arithmetic on samples at all.
            // Non-finite inputs are replaced with silence by the
            // processor, so they can neither poison delay state nor
            // trip the queue's finite-PCM check.
            //
            // Rate conversion (Build 4) sits in this path ONLY when
            // the fed rate differs from the negotiated output rate
            // with equal channel counts: DSP runs first at the source
            // rate, then the streaming sinc resampler converts to the
            // output rate. Matched rates take exactly the path above
            // with no resampler involved, and channel mismatches keep
            // the historical queue error (never silently converted).
            let queue = e.queue.clone().ok_or("no output stream")?;
            let (out_rate, out_channels) = {
                let q = queue
                    .lock()
                    .map_err(|_| "output queue poisoned".to_string())?;
                let f = q.status.format.ok_or("no stream")?;
                (f.sample_rate, f.channels)
            };
            if rate == out_rate && channels == out_channels {
                e.resampler = None;
                if e.dsp.is_active() {
                    let mut block = pcm.to_vec();
                    e.dsp.process(&mut block, rate, channels as usize);
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(&block, rate, channels)
                } else {
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(pcm, rate, channels)
                }
            } else if channels != out_channels {
                // Not a rate conversion: today's exact behaviour and
                // error, resampler untouched.
                if e.dsp.is_active() {
                    let mut block = pcm.to_vec();
                    e.dsp.process(&mut block, rate, channels as usize);
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(&block, rate, channels)
                } else {
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(pcm, rate, channels)
                }
            } else {
                let key_ok = matches!(&e.resampler, Some(r)
                    if r.input_rate() == rate
                        && r.output_rate() == out_rate
                        && r.channels() == channels as usize
                        && r.is_active());
                if !key_ok {
                    e.resampler = Some(StreamingResampler::new(rate, out_rate, channels as usize)?);
                }
                let resampler = e.resampler.as_mut().expect("resampler just installed");
                // An empty conversion result (sub-chunk buffering) feeds
                // nothing; Queue::feed accepts the empty slice.
                if e.dsp.is_active() {
                    let mut block = pcm.to_vec();
                    e.dsp.process(&mut block, rate, channels as usize);
                    let converted = resampler.process_block(&block)?;
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(&converted, out_rate, out_channels)
                } else {
                    let converted = resampler.process_block(pcm)?;
                    queue
                        .lock()
                        .map_err(|_| "output queue poisoned".to_string())?
                        .feed(&converted, out_rate, out_channels)
                }
            }
        })
    })
}
/// # Safety
/// `path` must address a NUL-terminated UTF-8 local filesystem path.
#[no_mangle]
pub unsafe extern "C" fn dae_decode_open(id: u64, path: *const c_char) -> i32 {
    status(|| {
        let path = text(path)?;
        with_engine(id, |e| {
            let d = NativeDecoder::open(Path::new(path))?;
            e.decoder = Some(d);
            Ok(())
        })
    })
}
/// # Safety
/// `out` must hold `capacity_samples` writable f32 values; `written_frames` must
/// be writable. Buffers must not overlap. Reads at most 65536 frames.
#[no_mangle]
pub unsafe extern "C" fn dae_decode_read(
    id: u64,
    out: *mut f32,
    capacity_samples: usize,
    written_frames: *mut usize,
) -> i32 {
    status(|| {
        if out.is_null() || written_frames.is_null() {
            return Err("null decode buffer".into());
        }
        *written_frames = 0;
        with_engine(id, |e| {
            let d = e.decoder.as_mut().ok_or("no decoder")?;
            let channels = d.info.channels as usize;
            let frames = (capacity_samples / channels).min(65536);
            let samples = d.read(frames)?;
            std::ptr::copy_nonoverlapping(samples.as_ptr(), out, samples.len());
            *written_frames = samples.len() / channels;
            Ok(())
        })
    })
}
#[no_mangle]
pub extern "C" fn dae_decode_close(id: u64) -> i32 {
    status(|| {
        with_engine(id, |e| {
            e.decoder = None;
            Ok(())
        })
    })
}
/// Offline linear interpolation for complete clips. For streaming, prefer the
/// feed path: `dae_feed_frames` accepts a source rate different from the
/// negotiated output rate and converts it with the streaming sinc resampler
/// (`crate::resample`, antialiased, queryable via the capabilities
/// `resample` object). This offline helper stays linear without an
/// antialias filter; do not run it independently on streaming chunks.
/// # Safety
/// Input and output buffers must address their declared numbers of f32 values
/// and must not overlap; `written_samples` must be writable and separate.
#[no_mangle]
pub unsafe extern "C" fn dae_resample(
    input: *const f32,
    sample_count: usize,
    source_rate: u32,
    target_rate: u32,
    channels: u16,
    out: *mut f32,
    capacity_samples: usize,
    written_samples: *mut usize,
) -> i32 {
    status(|| {
        if input.is_null()
            || out.is_null()
            || written_samples.is_null()
            || sample_count > 16_777_216
        {
            return Err("invalid resample buffers".into());
        }
        *written_samples = 0;
        let samples = decode::resample(
            std::slice::from_raw_parts(input, sample_count),
            source_rate,
            target_rate,
            channels,
        )?;
        if samples.len() > capacity_samples {
            return Err("resample destination too small".into());
        }
        std::ptr::copy_nonoverlapping(samples.as_ptr(), out, samples.len());
        *written_samples = samples.len();
        Ok(())
    })
}
/// # Safety
/// `json_utf8_ptr` must address a NUL-terminated UTF-8 JSON EQ curve document.
/// Stores the validated plan on the handle and recomputes DSP
/// coefficients, keeping delay state so the change does not click.
#[no_mangle]
pub unsafe extern "C" fn dae_apply_eq_json(id: u64, json_utf8_ptr: *const c_char) -> i32 {
    status(|| {
        let s = text(json_utf8_ptr)?.to_owned();
        let curve = parse_eq_curve(&s)?;
        with_engine(id, |e| {
            e.eq = Some(curve);
            e.rebuild_dsp();
            Ok(())
        })
    })
}
/// # Safety
/// `json_utf8_ptr` must address a NUL-terminated UTF-8 JSON gain document.
/// Stores the validated plan on the handle and recomputes DSP
/// coefficients, keeping delay state so the change does not click.
#[no_mangle]
pub unsafe extern "C" fn dae_set_gain_json(id: u64, json_utf8_ptr: *const c_char) -> i32 {
    status(|| {
        let s = text(json_utf8_ptr)?.to_owned();
        let gain = parse_gain(&s)?;
        with_engine(id, |e| {
            e.gain_db = Some(gain);
            e.rebuild_dsp();
            Ok(())
        })
    })
}
/// # Safety
/// `json_utf8_ptr` must address a NUL-terminated UTF-8 JSON mix plan document.
/// Stores the validated plan record on the handle; nothing is executed.
#[no_mangle]
pub unsafe extern "C" fn dae_set_mix_plan_json(id: u64, json_utf8_ptr: *const c_char) -> i32 {
    status(|| {
        let s = text(json_utf8_ptr)?.to_owned();
        let plan = parse_mix_plan(&s)?;
        with_engine(id, |e| {
            e.mix_plan = Some(plan);
            Ok(())
        })
    })
}
/// # Safety
/// `out` must be null or writable for `capacity` bytes.
#[no_mangle]
pub unsafe extern "C" fn dae_capabilities_json(
    id: u64,
    out: *mut c_char,
    capacity: usize,
) -> usize {
    guard(|| {
        with_engine(id, |e| {
            let stream = e
                .queue
                .as_ref()
                .map(|q| q.lock().unwrap_or_else(|p| p.into_inner()).snapshot())
                .unwrap_or_else(|| e.last_stream.clone());
            let eq_band_count = e.eq.as_ref().map_or(0, |c| c.bands.len());
            // Flat/identity under Flow's `hasGain` rule: preamp 0 and
            // no active bands. Gain types (PEAK, LOW_SHELF, HIGH_SHELF)
            // are active iff enabled AND gain != 0; LOW_PASS, HIGH_PASS,
            // NOTCH are active iff enabled, gain accepted and ignored.
            let eq_flat = e.eq.as_ref().is_none_or(|c| {
                c.preamp == 0.0
                    && !c
                        .bands
                        .iter()
                        .any(|b| b.enabled && (!b.band_type.has_gain() || b.gain != 0.0))
            });
            // HONESTY (Build 2): dsp_active is true only when a
            // non-identity curve/gain is stored AND the processor is
            // installed in the block path. The processor sits in
            // dae_feed_frames unconditionally, so this is the stored
            // non-identity state; flat/absent plans report false.
            // eq_bands_applied counts active bands actually realised
            // at the current sample rate (stored active minus
            // Nyquist-skipped; zero gain skips only gain types). The
            // mix plan stays a stored record only; it never affects
            // dsp_active.
            let dsp_active = e.dsp.is_active();
            let eq_bands_applied = e.dsp.realised_bands(e.dsp_rate());
            // Build 4: queryable resampler state for host controls.
            // `active` is true ONLY while a non-identity conversion is
            // really in the feed path. When inactive the rates report
            // the stream's real rate and latency is 0.
            let (resample_active, resample_in, resample_out, resample_latency) = match &e.resampler
            {
                Some(r) if r.is_active() => {
                    (true, r.input_rate(), r.output_rate(), r.latency_frames())
                }
                _ => {
                    let sr = e
                        .queue
                        .as_ref()
                        .and_then(|q| {
                            q.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .status
                                .format
                                .map(|f| f.sample_rate)
                        })
                        .or_else(|| e.last_stream.format.map(|f| f.sample_rate))
                        .unwrap_or(0);
                    (false, sr, sr, 0)
                }
            };
            let value = json!({
                "abi_version":1,
                "hardware_output_available":cfg!(windows) || cfg!(all(target_os = "linux", feature = "pipewire-backend")),
                "output_backend":if cfg!(windows) {"wasapi"} else if cfg!(all(target_os = "linux", feature = "pipewire-backend")) {"pipewire"} else {"none"},
                "supported_decoders":["aac-lc","flac","ogg-opus-family-0","pcm"],
                "channel_limit":2,"stream":stream,"track":e.decoder.as_ref().map(|d|&d.info),
                "output_capability_scope":"only the initialized stream format is confirmed; no exhaustive device format list",
                "sample_conversion":"interleaved f32 to negotiated PCM; integer output is rounded and clipped",
                "rate_policy":"source rate required; caller can explicitly resample offline",
                "delivery_verification":"unverified",
                "resampler":"offline linear interpolation; no antialias filter",
                "seam":{
                    "eq_band_count":eq_band_count,
                    "eq_flat":eq_flat,
                    "gain_db":e.gain_db,
                    "mix_plan":e.mix_plan,
                    "dsp_active":dsp_active,
                    "eq_bands_applied":eq_bands_applied
                },
                "resample":{
                    "active":resample_active,
                    "input_rate":resample_in,
                    "output_rate":resample_out,
                    "latency_frames":resample_latency
                }
            });
            Ok(copy_text(&value.to_string(), out, capacity))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    #[test]
    fn handles_buffers_decode_and_capabilities() {
        unsafe {
            let id = dae_init();
            assert_ne!(id, 0);
            let size = dae_capabilities_json(id, std::ptr::null_mut(), 0);
            assert!(size > 1);
            let mut tiny = [55i8; 1];
            assert_eq!(dae_capabilities_json(id, tiny.as_mut_ptr(), 1), size);
            assert_eq!(tiny, [55]);
            let mut bytes = vec![0u8; size];
            assert_eq!(
                dae_capabilities_json(id, bytes.as_mut_ptr().cast(), size),
                size
            );
            let v: serde_json::Value = serde_json::from_slice(&bytes[..size - 1]).unwrap();
            assert_eq!(v["stream"]["exclusive"], false);
            assert!(v["track"].is_null());
            let path = CString::new(format!(
                "{}/tests/fixtures/tone.flac",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            assert_eq!(dae_decode_open(id, path.as_ptr()), 0);
            let mut pcm = [0f32; 512];
            let mut frames = 0;
            assert_eq!(
                dae_decode_read(id, pcm.as_mut_ptr(), pcm.len(), &mut frames),
                0
            );
            assert_eq!(frames, 256);
            assert_eq!(dae_feed_frames(id, pcm.as_ptr(), 512, 48000, 2), -1);
            assert_eq!(
                dae_decode_read(id, std::ptr::null_mut(), 512, &mut frames),
                -1
            );
            assert_eq!(dae_shutdown(id), 0);
            assert_eq!(dae_shutdown(id), -1);
            assert_eq!(dae_capabilities_json(id, std::ptr::null_mut(), 0), 0);
            assert!(dae_last_error(std::ptr::null_mut(), 0) > 1);
        }
    }
    #[cfg(all(not(windows), not(feature = "pipewire-backend")))]
    #[test]
    fn unsupported_platform_is_honest() {
        let id = dae_init();
        unsafe {
            assert_eq!(
                dae_open_exclusive(id, std::ptr::null(), 48000, 2, 16, 16, 0),
                -1
            );
        }
        with_engine(id, |e| {
            assert!(!e.last_stream.active);
            assert!(!e.last_stream.exclusive);
            assert!(e.last_stream.error.is_some());
            Ok(())
        })
        .unwrap();
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn panic_is_contained() {
        assert_eq!(guard::<usize>(|| panic!("test boundary")), 0);
    }
    #[test]
    fn mock_stream_feed_failure_and_shutdown() {
        let id = dae_init();
        let format = Format {
            sample_rate: 48000,
            channels: 2,
            container_bits: 16,
            valid_bits: 16,
            float: false,
        };
        let queue = crate::output::Queue::new(format);
        {
            let mut q = queue.lock().unwrap();
            q.status.active = true;
            q.status.exclusive = true;
        }
        with_engine(id, |e| {
            e.queue = Some(queue.clone());
            Ok(())
        })
        .unwrap();
        let samples = [0.5, -0.5];
        unsafe {
            assert_eq!(dae_feed_frames(id, samples.as_ptr(), 2, 48000, 2), 0);
        }
        let mut bytes = [0u8; 4];
        queue.lock().unwrap().render(&mut bytes);
        assert_eq!(bytes, [0, 64, 0, 192]);
        assert_eq!(dae_close_stream(id), 0);
        {
            let q = queue.lock().unwrap();
            assert!(q.stop);
            assert!(!q.status.active);
            assert!(!q.status.exclusive);
        }
        assert_eq!(dae_shutdown(id), 0);
    }
    fn caps(id: u64) -> serde_json::Value {
        unsafe {
            let size = dae_capabilities_json(id, std::ptr::null_mut(), 0);
            assert!(size > 1);
            let mut bytes = vec![0u8; size];
            assert_eq!(
                dae_capabilities_json(id, bytes.as_mut_ptr().cast(), size),
                size
            );
            serde_json::from_slice(&bytes[..size - 1]).unwrap()
        }
    }
    fn apply(id: u64, json: &str) -> i32 {
        let c = CString::new(json).unwrap();
        unsafe { dae_apply_eq_json(id, c.as_ptr()) }
    }
    fn set_gain(id: u64, json: &str) -> i32 {
        let c = CString::new(json).unwrap();
        unsafe { dae_set_gain_json(id, c.as_ptr()) }
    }
    fn set_mix(id: u64, json: &str) -> i32 {
        let c = CString::new(json).unwrap();
        unsafe { dae_set_mix_plan_json(id, c.as_ptr()) }
    }
    const VALID_EQ: &str = r#"{"preamp": -3.5, "bands": [
        {"frequency": 1000.0, "gain": 3.0, "q": 1.0, "type": "PEAK", "enabled": true},
        {"frequency": 100.0, "gain": -2.0, "q": 0.7, "type": "LOW_SHELF"}]}"#;
    #[test]
    fn seam_eq_valid_accepted_and_reflected() {
        let id = dae_init();
        assert_eq!(apply(id, VALID_EQ), 0);
        let v = caps(id);
        assert_eq!(v["seam"]["eq_band_count"], 2);
        assert_eq!(v["seam"]["eq_flat"], false);
        // Build 2: a non-flat stored plan means the feed-path
        // processor is engaged.
        assert_eq!(v["seam"]["dsp_active"], true);
        assert_eq!(v["seam"]["eq_bands_applied"], 2);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_enabled_defaults_true() {
        let id = dae_init();
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [{"frequency": 1000.0, "gain": 3.0, "q": 1.0, "type": "PEAK"}]}"#
            ),
            0
        );
        let v = caps(id);
        assert_eq!(v["seam"]["eq_band_count"], 1);
        assert_eq!(v["seam"]["eq_flat"], false);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_malformed_rejected_and_prior_preserved() {
        let id = dae_init();
        assert_eq!(apply(id, VALID_EQ), 0);
        assert_eq!(apply(id, "{not json"), -1);
        assert_eq!(apply(id, r#"{"preamp": 0.0}"#), -1);
        let v = caps(id);
        assert_eq!(v["seam"]["eq_band_count"], 2);
        assert_eq!(v["seam"]["eq_flat"], false);
        unsafe {
            assert!(dae_last_error(std::ptr::null_mut(), 0) > 1);
        }
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_band_limit_rejected() {
        let id = dae_init();
        let mut bands = String::from("[");
        for i in 0..32 {
            if i > 0 {
                bands.push(',');
            }
            bands.push_str(
                r#"{"frequency": 1000.0, "gain": 0.0, "q": 1.0, "type": "PEAK", "enabled": true}"#,
            );
        }
        bands.push(']');
        let json = format!(r#"{{"preamp": 0.0, "bands": {bands}}}"#);
        assert_eq!(apply(id, &json), -1);
        assert_eq!(caps(id)["seam"]["eq_band_count"], 0);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_ranges_rejected() {
        let id = dae_init();
        for bad in [
            r#"{"preamp": 30.0, "bands": []}"#,
            r#"{"preamp": -25.0, "bands": []}"#,
            r#"{"preamp": 0.0, "bands": [{"frequency": 10.0, "gain": 0.0, "q": 1.0, "type": "PEAK"}]}"#,
            r#"{"preamp": 0.0, "bands": [{"frequency": 30000.0, "gain": 0.0, "q": 1.0, "type": "PEAK"}]}"#,
            r#"{"preamp": 0.0, "bands": [{"frequency": 1000.0, "gain": 30.0, "q": 1.0, "type": "PEAK"}]}"#,
            r#"{"preamp": 0.0, "bands": [{"frequency": 1000.0, "gain": 0.0, "q": 0.01, "type": "PEAK"}]}"#,
            r#"{"preamp": 0.0, "bands": [{"frequency": 1000.0, "gain": 0.0, "q": 100.0, "type": "PEAK"}]}"#,
        ] {
            assert_eq!(apply(id, bad), -1, "{bad}");
        }
        assert_eq!(caps(id)["seam"]["eq_band_count"], 0);
        assert_eq!(caps(id)["seam"]["eq_flat"], true);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_unknown_type_rejected() {
        let id = dae_init();
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [{"frequency": 1000.0, "gain": 0.0, "q": 1.0, "type": "BAND_PASS"}]}"#
            ),
            -1
        );
        assert_eq!(caps(id)["seam"]["eq_band_count"], 0);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_flat_detection() {
        let id = dae_init();
        let v = caps(id);
        assert_eq!(v["seam"]["eq_band_count"], 0);
        assert_eq!(v["seam"]["eq_flat"], true);
        assert!(v["seam"]["gain_db"].is_null());
        assert!(v["seam"]["mix_plan"].is_null());
        // Flat: gain-type bands at gain 0 plus a disabled band.
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 1000.0, "gain": 0.0, "q": 1.0, "type": "PEAK"},
                {"frequency": 5000.0, "gain": 6.0, "q": 1.0, "type": "PEAK", "enabled": false}]}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["eq_flat"], true);
        assert_eq!(caps(id)["seam"]["dsp_active"], false);
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 0);
        // Non-gain types ignore gain: an enabled LOW_PASS at gain 0
        // (exactly what Flow stores) is active, never flat.
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 100.0, "gain": 0.0, "q": 1.0, "type": "LOW_PASS"}]}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["eq_flat"], false);
        assert_eq!(caps(id)["seam"]["dsp_active"], true);
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 1);
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 100.0, "gain": 0.5, "q": 1.0, "type": "LOW_PASS"}]}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["eq_flat"], false);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_eq_low_pass_only_at_zero_gain_is_active() {
        // Real Flow seam shape: LP bands always arrive with gain 0.
        let id = dae_init();
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 1000.0, "gain": 0.0, "q": 0.7071, "type": "LOW_PASS"}]}"#
            ),
            0
        );
        let v = caps(id);
        assert_eq!(v["seam"]["eq_flat"], false);
        assert_eq!(v["seam"]["dsp_active"], true);
        assert_eq!(v["seam"]["eq_bands_applied"], 1);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_gain_set_and_range() {
        let id = dae_init();
        assert_eq!(set_gain(id, r#"{"gain_db": 6.0}"#), 0);
        assert_eq!(caps(id)["seam"]["gain_db"], 6.0);
        assert_eq!(set_gain(id, r#"{"gain_db": 30.0}"#), -1);
        assert_eq!(set_gain(id, r#"{"gain_db": -30.0}"#), -1);
        assert_eq!(set_gain(id, "oops"), -1);
        assert_eq!(caps(id)["seam"]["gain_db"], 6.0);
        assert_eq!(set_gain(id, r#"{"gain_db": -24.0}"#), 0);
        assert_eq!(caps(id)["seam"]["gain_db"], -24.0);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_mix_plan_set_and_ranges() {
        let id = dae_init();
        assert_eq!(
            set_mix(id, r#"{"duration_ms": 1000, "curve": "EQUAL_POWER"}"#),
            0
        );
        let v = caps(id);
        assert_eq!(v["seam"]["mix_plan"]["duration_ms"], 1000);
        assert_eq!(v["seam"]["mix_plan"]["curve"], "EQUAL_POWER");
        assert_eq!(v["seam"]["dsp_active"], false);
        assert_eq!(
            set_mix(
                id,
                r#"{"duration_ms": 500, "curve": "LINEAR", "tempo_ratio": 1.5}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["mix_plan"]["tempo_ratio"], 1.5);
        for bad in [
            r#"{"duration_ms": 0, "curve": "EQUAL_POWER"}"#,
            r#"{"duration_ms": 100, "curve": "LOG"}"#,
            r#"{"duration_ms": 100, "curve": "EQUAL_GAIN", "tempo_ratio": 0.1}"#,
            r#"{"duration_ms": 100, "curve": "EQUAL_GAIN", "tempo_ratio": 3.0}"#,
            "broken",
        ] {
            assert_eq!(set_mix(id, bad), -1, "{bad}");
        }
        assert_eq!(caps(id)["seam"]["mix_plan"]["duration_ms"], 500);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_dsp_active_reflects_stored_non_identity() {
        let id = dae_init();
        // Nothing stored: no processing to claim.
        assert_eq!(caps(id)["seam"]["dsp_active"], false);
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 0);
        // Non-flat curve: processor engaged.
        assert_eq!(apply(id, VALID_EQ), 0);
        assert_eq!(caps(id)["seam"]["dsp_active"], true);
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 2);
        // Gain alone (no curve) is also real processing.
        let id2 = dae_init();
        assert_eq!(set_gain(id2, r#"{"gain_db": 3.0}"#), 0);
        assert_eq!(caps(id2)["seam"]["dsp_active"], true);
        assert_eq!(caps(id2)["seam"]["eq_bands_applied"], 0);
        // Flat curve + zero gain: identity, nothing claimed.
        let id3 = dae_init();
        assert_eq!(
            apply(
                id3,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 1000.0, "gain": 0.0, "q": 1.0, "type": "PEAK"}]}"#
            ),
            0
        );
        assert_eq!(set_gain(id3, r#"{"gain_db": 0.0}"#), 0);
        assert_eq!(caps(id3)["seam"]["dsp_active"], false);
        assert_eq!(caps(id3)["seam"]["eq_bands_applied"], 0);
        // The mix plan stays a stored record only: it never
        // engages DSP on its own.
        assert_eq!(
            set_mix(id3, r#"{"duration_ms": 250, "curve": "EQUAL_GAIN"}"#),
            0
        );
        assert_eq!(caps(id3)["seam"]["dsp_active"], false);
        assert_eq!(dae_shutdown(id), 0);
        assert_eq!(dae_shutdown(id2), 0);
        assert_eq!(dae_shutdown(id3), 0);
    }
    fn mock_queue(sample_rate: u32, channels: u16) -> crate::output::SharedQueue {
        let queue = crate::output::Queue::new(Format {
            sample_rate,
            channels,
            container_bits: 16,
            valid_bits: 16,
            float: false,
        });
        queue.lock().unwrap().status.active = true;
        queue
    }
    fn queued_samples(id: u64) -> Vec<f32> {
        with_engine(id, |e| {
            Ok(e.queue
                .as_ref()
                .expect("queue injected")
                .lock()
                .unwrap()
                .samples
                .iter()
                .copied()
                .collect())
        })
        .unwrap()
    }
    #[test]
    fn seam_feed_path_applies_eq_and_stays_transparent_when_flat() {
        let id = dae_init();
        with_engine(id, |e| {
            e.queue = Some(mock_queue(48000, 2));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 1000.0, "gain": 6.0, "q": 1.0, "type": "PEAK"}]}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 1);
        let frames = 48000usize;
        let mut input = vec![0.0f32; frames * 2];
        for f in 0..frames {
            let s = (0.4 * (2.0 * std::f64::consts::PI * 1000.0 * f as f64 / 48000.0).sin()) as f32;
            input[f * 2] = s;
            input[f * 2 + 1] = s;
        }
        unsafe {
            assert_eq!(
                dae_feed_frames(id, input.as_ptr(), input.len(), 48000, 2),
                0
            );
        }
        let queued = queued_samples(id);
        assert_eq!(queued.len(), input.len());
        let tail = &queued[queued.len() / 2..];
        let dry = &input[input.len() / 2..];
        let rms = |v: &[f32]| {
            10.0 * (v.iter().map(|&x| f64::from(x) * f64::from(x)).sum::<f64>() / v.len() as f64)
                .log10()
        };
        let boost = rms(tail) - rms(dry);
        assert!((boost - 6.0).abs() < 0.5, "{boost}");
        assert_eq!(dae_close_stream(id), 0);
        // Flat plan on a fresh engine: queued frames are bit-identical.
        let id2 = dae_init();
        with_engine(id2, |e| {
            e.queue = Some(mock_queue(48000, 2));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            apply(
                id2,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 1000.0, "gain": 0.0, "q": 1.0, "type": "PEAK"}]}"#
            ),
            0
        );
        unsafe {
            assert_eq!(
                dae_feed_frames(id2, input.as_ptr(), input.len(), 48000, 2),
                0
            );
        }
        assert_eq!(queued_samples(id2), input);
        assert_eq!(dae_shutdown(id), 0);
        assert_eq!(dae_shutdown(id2), 0);
    }
    #[test]
    fn seam_nyquist_skip_reported_and_unprocessed() {
        let id = dae_init();
        with_engine(id, |e| {
            e.queue = Some(mock_queue(32000, 2));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 19000.0, "gain": 6.0, "q": 1.0, "type": "PEAK"}]}"#
            ),
            0
        );
        // Stored non-identity, so dsp_active holds, but nothing is
        // realised at 32 kHz.
        assert_eq!(caps(id)["seam"]["dsp_active"], true);
        assert_eq!(caps(id)["seam"]["eq_bands_applied"], 0);
        let frames = 3200usize;
        let mut input = vec![0.0f32; frames * 2];
        for f in 0..frames {
            let s = (0.4 * (2.0 * std::f64::consts::PI * 1000.0 * f as f64 / 32000.0).sin()) as f32;
            input[f * 2] = s;
            input[f * 2 + 1] = s;
        }
        unsafe {
            assert_eq!(
                dae_feed_frames(id, input.as_ptr(), input.len(), 32000, 2),
                0
            );
        }
        assert_eq!(queued_samples(id), input);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn resample_caps_inactive_at_matched_rates() {
        let id = dae_init();
        with_engine(id, |e| {
            e.queue = Some(mock_queue(48000, 2));
            Ok(())
        })
        .unwrap();
        let v = caps(id);
        assert_eq!(v["resample"]["active"], false);
        assert_eq!(v["resample"]["input_rate"], 48000);
        assert_eq!(v["resample"]["output_rate"], 48000);
        assert_eq!(v["resample"]["latency_frames"], 0);
        // Existing capabilities fields are unchanged by the addition.
        assert_eq!(v["abi_version"], 1);
        assert_eq!(v["seam"]["dsp_active"], false);
        assert_eq!(v["stream"]["format"]["sample_rate"], 48000);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn resample_feed_path_converts_and_reports() {
        let id = dae_init();
        with_engine(id, |e| {
            e.queue = Some(mock_queue(48000, 2));
            Ok(())
        })
        .unwrap();
        // One second of 1 kHz sine at the track rate into a 48 kHz stream.
        let frames = 44100usize;
        let mut input = vec![0.0f32; frames * 2];
        for f in 0..frames {
            let s = (0.4 * (2.0 * std::f64::consts::PI * 1000.0 * f as f64 / 44100.0).sin()) as f32;
            input[f * 2] = s;
            input[f * 2 + 1] = s;
        }
        unsafe {
            assert_eq!(
                dae_feed_frames(id, input.as_ptr(), input.len(), 44100, 2),
                0
            );
        }
        let v = caps(id);
        assert_eq!(v["resample"]["active"], true);
        assert_eq!(v["resample"]["input_rate"], 44100);
        assert_eq!(v["resample"]["output_rate"], 48000);
        assert!(v["resample"]["latency_frames"].as_u64().unwrap() > 0);
        let queued = queued_samples(id);
        let queued_frames = queued.len() / 2;
        // Full conversion lands near 48000 frames; the sub-chunk
        // remainder stays buffered in the resampler (no FFI flush in
        // this build), so accept anything past 46000.
        assert!(
            (46000..=48000).contains(&queued_frames),
            "queued {queued_frames}"
        );
        assert!(queued.iter().any(|x| x.abs() > 0.1));
        // Channel mismatch is never silently converted: same error as before.
        unsafe {
            assert_eq!(
                dae_feed_frames(id, input.as_ptr(), input.len(), 44100, 1),
                -1
            );
        }
        // Matched rates park the resampler and report inactive again.
        let mut native = vec![0.0f32; 4800 * 2];
        for f in 0..4800 {
            let s = (0.4 * (2.0 * std::f64::consts::PI * 440.0 * f as f64 / 48000.0).sin()) as f32;
            native[f * 2] = s;
            native[f * 2 + 1] = s;
        }
        unsafe {
            assert_eq!(
                dae_feed_frames(id, native.as_ptr(), native.len(), 48000, 2),
                0
            );
        }
        let v = caps(id);
        assert_eq!(v["resample"]["active"], false);
        assert_eq!(v["resample"]["input_rate"], 48000);
        assert_eq!(v["resample"]["output_rate"], 48000);
        assert_eq!(v["resample"]["latency_frames"], 0);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn resample_small_block_buffers_without_error() {
        // A sub-chunk feed converts nothing yet but installs the path.
        let id = dae_init();
        with_engine(id, |e| {
            e.queue = Some(mock_queue(48000, 1));
            Ok(())
        })
        .unwrap();
        let input = vec![0.1f32; 100];
        unsafe {
            assert_eq!(
                dae_feed_frames(id, input.as_ptr(), input.len(), 44100, 1),
                0
            );
        }
        let v = caps(id);
        assert_eq!(v["resample"]["active"], true);
        assert_eq!(v["resample"]["input_rate"], 44100);
        assert_eq!(v["resample"]["output_rate"], 48000);
        assert_eq!(queued_samples(id).len(), 0);
        assert_eq!(dae_shutdown(id), 0);
    }
    #[test]
    fn seam_invalid_handle_rejected() {
        let id = dae_init();
        assert_eq!(dae_shutdown(id), 0);
        assert_eq!(apply(id, VALID_EQ), -1);
        assert_eq!(set_gain(id, r#"{"gain_db": 1.0}"#), -1);
        assert_eq!(
            set_mix(id, r#"{"duration_ms": 100, "curve": "LINEAR"}"#),
            -1
        );
        unsafe {
            assert_eq!(dae_apply_eq_json(id, std::ptr::null()), -1);
            assert_eq!(dae_set_gain_json(id, std::ptr::null()), -1);
            assert_eq!(dae_set_mix_plan_json(id, std::ptr::null()), -1);
        }
    }
}
