//! C ABI v1. Handles are validated integer IDs, never Rust pointers.
//! Calls are serialized. Caller buffers must remain valid for each call and may
//! not alias other pointer arguments. No Rust allocation crosses the ABI.
use crate::{
    decode::{self, NativeDecoder},
    output::{Format, SharedQueue, StreamStatus},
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

#[derive(Default)]
struct Engine {
    queue: Option<SharedQueue>,
    worker: Option<JoinHandle<()>>,
    decoder: Option<NativeDecoder>,
    last_stream: StreamStatus,
    eq: Option<EqCurve>,
    gain_db: Option<f64>,
    mix_plan: Option<MixPlan>,
}
impl Engine {
    fn close(&mut self) {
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
        #[cfg(not(windows))]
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
            #[cfg(not(windows))]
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
            e.queue
                .as_ref()
                .ok_or("no output stream")?
                .lock()
                .map_err(|_| "output queue poisoned".to_string())?
                .feed(pcm, rate, channels)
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
/// Stores the validated plan on the handle; no DSP is applied to audio.
#[no_mangle]
pub unsafe extern "C" fn dae_apply_eq_json(id: u64, json_utf8_ptr: *const c_char) -> i32 {
    status(|| {
        let s = text(json_utf8_ptr)?.to_owned();
        let curve = parse_eq_curve(&s)?;
        with_engine(id, |e| {
            e.eq = Some(curve);
            Ok(())
        })
    })
}
/// # Safety
/// `json_utf8_ptr` must address a NUL-terminated UTF-8 JSON gain document.
/// Stores the validated plan on the handle; no DSP is applied to audio.
#[no_mangle]
pub unsafe extern "C" fn dae_set_gain_json(id: u64, json_utf8_ptr: *const c_char) -> i32 {
    status(|| {
        let s = text(json_utf8_ptr)?.to_owned();
        let gain = parse_gain(&s)?;
        with_engine(id, |e| {
            e.gain_db = Some(gain);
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
            let eq_flat = e.eq.as_ref().is_none_or(|c| {
                c.preamp == 0.0 && c.bands.iter().filter(|b| b.enabled).all(|b| b.gain == 0.0)
            });
            let value = json!({
                "abi_version":1,"hardware_output_available":cfg!(windows),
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
                    // HONESTY: this build only stores and validates EQ/gain/mix
                    // plans; no DSP is applied to audio, so dsp_active is
                    // ALWAYS false.
                    "dsp_active":false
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
    #[cfg(not(windows))]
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
        assert_eq!(v["seam"]["dsp_active"], false);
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
        assert_eq!(
            apply(
                id,
                r#"{"preamp": 0.0, "bands": [
                {"frequency": 100.0, "gain": 0.0, "q": 1.0, "type": "LOW_PASS"},
                {"frequency": 5000.0, "gain": 6.0, "q": 1.0, "type": "PEAK", "enabled": false}]}"#
            ),
            0
        );
        assert_eq!(caps(id)["seam"]["eq_flat"], true);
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
    fn seam_dsp_active_always_false() {
        let id = dae_init();
        assert_eq!(caps(id)["seam"]["dsp_active"], false);
        assert_eq!(apply(id, VALID_EQ), 0);
        assert_eq!(set_gain(id, r#"{"gain_db": 3.0}"#), 0);
        assert_eq!(
            set_mix(id, r#"{"duration_ms": 250, "curve": "EQUAL_GAIN"}"#),
            0
        );
        assert_eq!(caps(id)["seam"]["dsp_active"], false);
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
