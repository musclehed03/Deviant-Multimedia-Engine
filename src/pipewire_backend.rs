//! PipeWire playback backend (Linux only, behind `pipewire-backend`).
//!
//! Shape mirrors `windows.rs`: a dedicated worker thread owns every
//! PipeWire object (mainloop + context + core + stream), the FFI layer
//! talks to it over a channel, and audio is pulled from the shared
//! [`crate::output::Queue`] via [`crate::output::Queue::render`] —
//! which packs the negotiated PCM format.
//!
//! PipeWire has no WASAPI-style exclusive mode. Streams opened here
//! always report `exclusive: false` with the negotiated format.
//! Rate and channel count are never changed silently: the single
//! offered stream format is exactly what [`crate::output::negotiate`]
//! returns, and a server refusal fails the open instead of falling
//! back to shared mode.

use crate::output::*;
use pipewire as pw;
use pw::properties::properties;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Live backend workers. Incremented on worker entry, decremented on
/// worker exit, so tests can assert open → close → shutdown leaks no
/// worker thread (the same join pattern `windows.rs` uses).
static LIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn live_workers() -> usize {
    LIVE_WORKERS.load(Ordering::SeqCst)
}

struct WorkerGuard;
impl WorkerGuard {
    fn enter() -> Self {
        LIVE_WORKERS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn pw_init_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // `pw_init` without a matching `pw_deinit` is deliberate: engines
    // are created and destroyed across threads, and a deinit while a
    // sibling engine still streams would tear the library out from
    // under it. The init itself is idempotent for the process.
    ONCE.call_once(pw::init);
}

/// One enumerated sink node: the numeric object id plus the stable
/// node name. The node name doubles as the public device id — it is
/// stable across server restarts and accepted by `TARGET_OBJECT` —
/// while the numeric id is matched for callers that pass one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sink {
    node_id: u32,
    name: String,
    description: String,
}

impl Sink {
    fn device_info(&self) -> DeviceInfo {
        DeviceInfo {
            id: self.name.clone(),
            name: self.description.clone(),
        }
    }
}

/// Match a requested sink against an enumeration: exact stable-name
/// match first, then a numeric object-id match. Anything else is an
/// unknown sink — the open fails instead of picking a substitute.
fn resolve_target(sinks: &[Sink], requested: &str) -> Result<Option<String>, String> {
    if requested.is_empty() {
        return Ok(None);
    }
    if let Some(s) = sinks.iter().find(|s| s.name == requested) {
        return Ok(Some(s.name.clone()));
    }
    if let Ok(id) = requested.parse::<u32>() {
        if let Some(s) = sinks.iter().find(|s| s.node_id == id) {
            return Ok(Some(s.name.clone()));
        }
    }
    Err(format!("unknown PipeWire sink: {requested}"))
}

/// Engine [`Format`] to its SPA wire representation. Every
/// [`Format::validate`] combination has a mapping — packed 24-bit,
/// 24-in-32, full 32-bit integer and float32 — so a validated format
/// never fails to map.
pub fn spa_format(f: Format) -> Option<pw::spa::param::audio::AudioFormat> {
    use pw::spa::param::audio::AudioFormat as A;
    match (f.container_bits, f.valid_bits, f.float) {
        (16, 16, false) => Some(A::S16LE),
        (24, 24, false) => Some(A::S24LE),
        (32, 24, false) => Some(A::S24_32LE),
        (32, 32, false) => Some(A::S32LE),
        (32, 32, true) => Some(A::F32LE),
        _ => None,
    }
}

/// Inverse of [`spa_format`] for the formats this backend offers.
/// Test-only: the backend negotiates forward (engine → SPA).
#[cfg(test)]
pub fn format_from_spa(
    spa: pw::spa::param::audio::AudioFormat,
    sample_rate: u32,
    channels: u16,
) -> Option<Format> {
    use pw::spa::param::audio::AudioFormat as A;
    let (container_bits, valid_bits, float) = if spa == A::S16LE {
        (16, 16, false)
    } else if spa == A::S24LE {
        (24, 24, false)
    } else if spa == A::S24_32LE {
        (32, 24, false)
    } else if spa == A::S32LE {
        (32, 32, false)
    } else if spa == A::F32LE {
        (32, 32, true)
    } else {
        return None;
    };
    Some(Format {
        sample_rate,
        channels,
        container_bits,
        valid_bits,
        float,
    })
}

/// `negotiate()` probe for a PipeWire stream. PipeWire resamples and
/// converts server-side, so any validated rate/channel layout is
/// acceptable — but only exact representations are offered, in the
/// shared [`negotiate`] fallback order. `open` records the format;
/// the real refusal point is the server, which fails the stream
/// instead of silently changing anything.
struct Probe {
    format: Option<Format>,
}

impl ExclusiveDevice for Probe {
    fn supports(&mut self, f: Format) -> Result<bool, String> {
        Ok(spa_format(f).is_some())
    }
    fn open(&mut self, f: Format) -> Result<(), String> {
        if spa_format(f).is_none() {
            return Err("PipeWire backend cannot represent format".into());
        }
        self.format = Some(f);
        Ok(())
    }
}

fn audio_info(f: Format) -> pw::spa::param::audio::AudioInfoRaw {
    let mut info = pw::spa::param::audio::AudioInfoRaw::new();
    // negotiate() guarantees `spa_format` maps; a panic here would be
    // a backend bug, and the FFI boundary contains it.
    info.set_format(spa_format(f).expect("negotiated format must map to SPA"));
    info.set_rate(f.sample_rate);
    info.set_channels(f.channels as u32);
    let mut position = [0u32; pw::spa::param::audio::MAX_CHANNELS];
    if f.channels == 1 {
        position[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_MONO;
    } else {
        position[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    }
    info.set_position(position);
    info
}

/// Build the single EnumFormat pod for the negotiated format, plus
/// its backing bytes. `Pod::from_bytes` borrows the bytes, so the
/// caller must keep both alive for the whole stream lifetime.
fn enum_format_param(f: Format) -> Result<Vec<u8>, String> {
    use pw::spa::pod::{Object, Value};
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: pw::spa::sys::SPA_TYPE_OBJECT_Format,
            id: pw::spa::sys::SPA_PARAM_EnumFormat,
            properties: audio_info(f).into(),
        }),
    )
    .map_err(|e| format!("could not build PipeWire format param: {e}"))
    .map(|v| v.0.into_inner())
}

struct Session {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    core: pw::core::CoreRc,
}

fn connect() -> Result<Session, String> {
    pw_init_once();
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| format!("PipeWire mainloop failed: {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("PipeWire context failed: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("cannot connect to PipeWire server: {e}"))?;
    Ok(Session {
        mainloop,
        _context: context,
        core,
    })
}

/// Collect `Audio/Sink` nodes via a registry round trip, bounded so
/// a wedged server fails the call instead of hanging it.
fn collect_sinks(session: &Session) -> Result<Vec<Sink>, String> {
    let registry = session
        .core
        .get_registry()
        .map_err(|e| format!("PipeWire registry failed: {e}"))?;
    let found: Rc<RefCell<Vec<Sink>>> = Rc::new(RefCell::new(Vec::new()));
    let done = Rc::new(RefCell::new(false));
    let pending = session
        .core
        .sync(0)
        .map_err(|e| format!("PipeWire sync failed: {e}"))?;
    let found_cb = found.clone();
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let props = match global.props.as_ref() {
                Some(p) => p,
                None => return,
            };
            if props.get("media.class") != Some("Audio/Sink") {
                return;
            }
            let name = props
                .get("node.name")
                .map(str::to_owned)
                .unwrap_or_else(|| global.id.to_string());
            let description = props
                .get("node.description")
                .map(str::to_owned)
                .unwrap_or_else(|| name.clone());
            found_cb.borrow_mut().push(Sink {
                node_id: global.id,
                name,
                description,
            });
        })
        .register();
    let done_cb = done.clone();
    let loop_weak = session.mainloop.downgrade();
    let _core_listener = session
        .core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                *done_cb.borrow_mut() = true;
                if let Some(l) = loop_weak.upgrade() {
                    l.quit();
                }
            }
        })
        .register();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !*done.borrow() {
        if Instant::now() > deadline {
            return Err("timed out listing PipeWire sinks".into());
        }
        session
            .mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }
    let sinks = found.borrow().clone();
    Ok(sinks)
}

/// List real PipeWire sinks: `id` is the stable node name (also what
/// `TARGET_OBJECT` opens), `name` is the human description.
pub fn devices() -> Result<Vec<DeviceInfo>, String> {
    let session = connect()?;
    Ok(collect_sinks(&session)?
        .iter()
        .map(Sink::device_info)
        .collect())
}

// Keep published state honest if the worker unwinds.
struct Published(Option<SharedQueue>);
impl Drop for Published {
    fn drop(&mut self) {
        if let Some(q) = &self.0 {
            let mut q = q.lock().unwrap_or_else(|e| e.into_inner());
            q.status.active = false;
            q.status.exclusive = false;
            q.status.pending_device_frames = 0;
            if std::thread::panicking() {
                q.status.error = Some("output worker panicked".into());
            }
        }
    }
}

pub fn start(id: String, requested: Format) -> Result<(SharedQueue, JoinHandle<()>), String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let _guard = WorkerGuard::enter();
        let mut published = Published(None);
        let result = (|| -> Result<(), String> {
            let session = connect()?;
            // Resolve the sink on a live enumeration so stable names
            // and numeric ids both work, then target it by name.
            let target = resolve_target(&collect_sinks(&session)?, &id)?;
            let mut probe = Probe { format: None };
            let f = negotiate(&mut probe, requested)?;
            let mut props = properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::MEDIA_ROLE => "Music",
            };
            if let Some(t) = &target {
                props.insert(*pw::keys::TARGET_OBJECT, t.clone());
            }
            let stream = pw::stream::StreamBox::new(&session.core, "deviant-audio-engine", props)
                .map_err(|e| format!("PipeWire stream failed: {e}"))?;
            // `pod` borrows `param_bytes`; both outlive the stream in
            // this scope.
            let param_bytes = enum_format_param(f)?;
            let pod = pw::spa::pod::Pod::from_bytes(&param_bytes)
                .ok_or("PipeWire format pod failed: empty param")?;
            let mut params = [pod];
            let queue_holder: Rc<RefCell<Option<SharedQueue>>> = Rc::new(RefCell::new(None));
            let queue_cb = queue_holder.clone();
            let stride = f.bytes_per_frame();
            let _listener = stream
                .add_local_listener_with_user_data(queue_cb)
                .process(move |stream, queue_cb| {
                    let q = match queue_cb.borrow().clone() {
                        Some(q) => q,
                        None => return,
                    };
                    if let Some(mut buffer) = stream.dequeue_buffer() {
                        let datas = buffer.datas_mut();
                        if let Some(data) = datas.first_mut() {
                            let filled = if let Some(slice) = data.data() {
                                if let Ok(mut q) = q.lock() {
                                    q.render(slice);
                                }
                                slice.len()
                            } else {
                                0
                            };
                            let chunk = data.chunk_mut();
                            *chunk.offset_mut() = 0;
                            *chunk.stride_mut() = stride as _;
                            *chunk.size_mut() = filled as _;
                        }
                    }
                })
                .register()
                .map_err(|e| format!("PipeWire stream listener failed: {e}"))?;
            stream
                .connect(
                    pw::spa::utils::Direction::Output,
                    None,
                    pw::stream::StreamFlags::AUTOCONNECT
                        | pw::stream::StreamFlags::MAP_BUFFERS
                        | pw::stream::StreamFlags::RT_PROCESS,
                    &mut params,
                )
                .map_err(|e| format!("PipeWire stream connect failed: {e}"))?;
            // Connect is asynchronous: pump until the stream runs, so
            // an unknown sink or a refused format fails the open here
            // instead of reporting a phantom stream.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match stream.state() {
                    pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused => break,
                    pw::stream::StreamState::Error(msg) => {
                        return Err(format!("PipeWire stream error: {msg}"));
                    }
                    _ => {
                        if Instant::now() > deadline {
                            return Err("timed out waiting for PipeWire stream".into());
                        }
                        session
                            .mainloop
                            .loop_()
                            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
                    }
                }
            }
            let q = Queue::new(f);
            {
                let mut q = q.lock().unwrap();
                q.status.active = true;
                // PipeWire is always shared: never claim exclusive.
                q.status.exclusive = false;
            }
            *queue_holder.borrow_mut() = Some(q.clone());
            published.0 = Some(q.clone());
            if tx.send(Ok(q.clone())).is_err() {
                let _ = stream.disconnect();
                return Ok(());
            }
            // Pump the loop until the engine asks us to stop (the
            // queue `stop` flag Engine::close sets, as in windows.rs);
            // the process callback above pulls queued audio meanwhile.
            // A server-side stream error ends the stream honestly.
            let run = (|| -> Result<(), String> {
                loop {
                    if q.lock().unwrap_or_else(|e| e.into_inner()).stop {
                        break;
                    }
                    if let pw::stream::StreamState::Error(msg) = stream.state() {
                        return Err(format!("PipeWire stream error: {msg}"));
                    }
                    session
                        .mainloop
                        .loop_()
                        .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
                }
                Ok(())
            })();
            let _ = stream.disconnect();
            run
        })();
        if let Some(q) = &published.0 {
            let mut q = q.lock().unwrap();
            q.status.active = false;
            q.status.exclusive = false;
            if let Err(e) = result {
                q.status.error = Some(e);
            }
        } else if let Err(e) = result {
            let _ = tx.send(Err(e));
        }
    });
    match rx.recv() {
        Ok(Ok(q)) => Ok((q, worker)),
        other => {
            // The worker failed before publishing: it has already
            // exited, so joining only reaps it — same as windows.rs.
            let _ = worker.join();
            Err(match other {
                Ok(Err(e)) => e,
                _ => "output worker failed to initialize".into(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sinks() -> Vec<Sink> {
        vec![
            Sink {
                node_id: 47,
                name: "alsa_output.pci.stereo".into(),
                description: "Built-in Audio Analog Stereo".into(),
            },
            Sink {
                node_id: 53,
                name: "easyeffects_sink".into(),
                description: "Easy Effects Sink".into(),
            },
        ]
    }

    #[test]
    fn spa_format_covers_every_supported_representation() {
        // Every (container, valid, float) triple Format::validate
        // accepts must map, and map back to itself.
        for (container, valid, float) in [
            (16, 16, false),
            (24, 24, false),
            (32, 24, false),
            (32, 32, false),
            (32, 32, true),
        ] {
            let f = Format {
                sample_rate: 48000,
                channels: 2,
                container_bits: container,
                valid_bits: valid,
                float,
            };
            f.validate().unwrap();
            let spa = spa_format(f).expect("validated format must map to SPA");
            assert_eq!(format_from_spa(spa, 48000, 2), Some(f));
        }
    }

    #[test]
    fn spa_format_rejects_what_validate_rejects() {
        for (container, valid, float) in [
            (8, 8, false),
            (16, 8, false),
            (24, 32, false),
            (32, 16, true),
            (64, 64, true),
        ] {
            let f = Format {
                sample_rate: 48000,
                channels: 2,
                container_bits: container,
                valid_bits: valid,
                float,
            };
            assert!(f.validate().is_err());
            assert_eq!(spa_format(f), None);
        }
        // Unknown SPA formats map back to nothing.
        assert_eq!(
            format_from_spa(pw::spa::param::audio::AudioFormat::U8, 48000, 2),
            None
        );
        assert_eq!(
            format_from_spa(pw::spa::param::audio::AudioFormat::S24P, 48000, 2),
            None
        );
    }

    #[test]
    fn sink_selection_matches_name_then_numeric_id() {
        let sinks = sinks();
        assert_eq!(resolve_target(&sinks, ""), Ok(None));
        assert_eq!(
            resolve_target(&sinks, "easyeffects_sink"),
            Ok(Some("easyeffects_sink".into()))
        );
        // Numeric object ids open the same sink by stable name.
        assert_eq!(
            resolve_target(&sinks, "47"),
            Ok(Some("alsa_output.pci.stereo".into()))
        );
        // Names win over numbers; unknown strings and ids fail.
        assert!(resolve_target(&sinks, "Easy Effects Sink").is_err());
        assert!(resolve_target(&sinks, "99").is_err());
        assert!(resolve_target(&sinks, "no-such-sink").is_err());
        assert!(resolve_target(&[], "easyeffects_sink").is_err());
        assert_eq!(resolve_target(&[], ""), Ok(None));
    }

    #[test]
    fn devices_expose_stable_ids_and_human_names() {
        let infos: Vec<DeviceInfo> = sinks().iter().map(Sink::device_info).collect();
        assert_eq!(infos[0].id, "alsa_output.pci.stereo");
        assert_eq!(infos[0].name, "Built-in Audio Analog Stereo");
        assert_eq!(infos[1].id, "easyeffects_sink");
    }

    #[test]
    fn negotiate_falls_back_representations_without_touching_rate_or_channels() {
        // A server that refuses float (simulated): negotiate walks the
        // shared fallback order and keeps rate/channels identical.
        struct NoFloat(Vec<Format>);
        impl ExclusiveDevice for NoFloat {
            fn supports(&mut self, f: Format) -> Result<bool, String> {
                self.0.push(f);
                Ok(spa_format(f).is_some() && !f.float)
            }
            fn open(&mut self, f: Format) -> Result<(), String> {
                if f.float {
                    return Err("float refused".into());
                }
                Ok(())
            }
        }
        let requested = Format {
            sample_rate: 44100,
            channels: 1,
            container_bits: 32,
            valid_bits: 32,
            float: true,
        };
        let mut d = NoFloat(vec![]);
        let settled = negotiate(&mut d, requested).unwrap();
        assert_eq!(
            settled,
            Format {
                container_bits: 32,
                valid_bits: 24,
                float: false,
                ..requested
            }
        );
        assert!(d
            .0
            .iter()
            .all(|f| f.sample_rate == 44100 && f.channels == 1));
        // The real probe accepts everything validated, first try.
        let mut probe = Probe { format: None };
        assert_eq!(negotiate(&mut probe, requested).unwrap(), requested);
        assert_eq!(probe.format, Some(requested));
    }

    // The worker counter is process-global, and lib tests run in
    // parallel: counter-sensitive tests hold this serial lock.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn failed_open_leaks_no_worker() {
        // No server here (or an unknown sink with one): the open must
        // fail as data and leave no worker thread behind. Needs no
        // running PipeWire server either way.
        let _serial = SERIAL.lock().unwrap();
        let base = live_workers();
        {
            let _g = WorkerGuard::enter();
            assert_eq!(live_workers(), base + 1);
        }
        assert_eq!(live_workers(), base);
        let f = Format {
            sample_rate: 48000,
            channels: 2,
            container_bits: 16,
            valid_bits: 16,
            float: false,
        };
        assert!(start("no-such-sink".into(), f).is_err());
        assert_eq!(live_workers(), base);
    }

    /// Needs a running server; CI has none, so this stays ignored and
    /// documents the live-server check Baxter runs by hand.
    #[test]
    #[ignore]
    fn live_open_reports_shared_stream_and_leaks_no_worker() {
        let _serial = SERIAL.lock().unwrap();
        let base = live_workers();
        let session = connect().expect("needs a running PipeWire server");
        let sinks = collect_sinks(&session).expect("sink enumeration failed");
        assert!(!sinks.is_empty(), "needs at least one sink");
        let f = Format {
            sample_rate: 48000,
            channels: 2,
            container_bits: 32,
            valid_bits: 32,
            float: true,
        };
        let (queue, worker) = start(String::new(), f).expect("default sink open failed");
        {
            let q = queue.lock().unwrap();
            assert!(q.status.active);
            // PipeWire is never exclusive.
            assert!(!q.status.exclusive);
            assert_eq!(q.status.format, Some(f));
        }
        // Data must actually flow: feed one second and watch the
        // server consume part of it.
        queue
            .lock()
            .unwrap()
            .feed(&vec![0.0; 48000 * 2], 48000, 2)
            .expect("feed failed");
        std::thread::sleep(std::time::Duration::from_millis(500));
        {
            let q = queue.lock().unwrap();
            assert!(q.status.active);
            assert!(q.status.error.is_none());
            assert!(
                q.snapshot().queued_frames < 48000,
                "server consumed nothing in 500 ms"
            );
        }
        queue.lock().unwrap().stop = true;
        worker.join().expect("worker panicked");
        {
            let q = queue.lock().unwrap();
            assert!(!q.status.active);
            assert!(!q.status.exclusive);
        }
        assert_eq!(live_workers(), base);
    }
}
