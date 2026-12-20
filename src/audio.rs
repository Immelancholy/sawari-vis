//! Audio capture backends: PulseAudio/PipeWire monitor sources, FIFO and stdin.
//!
//! Captured audio is converted to mono `f32` samples in the range roughly [-1, 1] and
//! written into a lock-free single-producer/single-consumer ring buffer that the UI/DSP
//! thread drains every frame.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::{Context as PulseContext, FlagSet as ContextFlagSet, State as ContextState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlagSet, PeekResult, State as StreamState, Stream};

use crate::config::{AudioBackend, AudioConfig, SampleFormat};

/// Lock-free SPSC ring buffer of mono `f32` samples (stored as atomic bit patterns).
pub struct RingBuffer {
    data: Box<[AtomicU32]>,
    capacity: usize,
    write: AtomicUsize,
    read: AtomicUsize,
}

impl RingBuffer {
    pub fn new(capacity_pow2: usize) -> Arc<Self> {
        let capacity = capacity_pow2.max(1024).next_power_of_two();
        let data = (0..capacity).map(|_| AtomicU32::new(0)).collect();
        Arc::new(Self {
            data,
            capacity,
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
        })
    }

    #[inline]
    fn mask(&self, idx: usize) -> usize {
        idx & (self.capacity - 1)
    }

    /// Number of buffered samples (used by tests).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Producer side: append samples. If the buffer is full, excess samples are dropped.
    pub fn push_slice(&self, samples: &[f32]) {
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let free = self.capacity.saturating_sub(w.wrapping_sub(r));
        let n = samples.len().min(free);
        for (i, &sample) in samples[..n].iter().enumerate() {
            let idx = self.mask(w.wrapping_add(i));
            // Sanitize NaN/inf so downstream DSP never sees garbage.
            let clean = if sample.is_finite() { sample } else { 0.0 };
            self.data[idx].store(clean.to_bits(), Ordering::Relaxed);
        }
        self.write.store(w.wrapping_add(n), Ordering::Release);
    }

    /// Consumer side: pop up to `max` samples into `out` (appended).
    pub fn pop_into(&self, out: &mut Vec<f32>, max: usize) -> usize {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let n = avail.min(max);
        if n == 0 {
            return 0;
        }
        out.reserve(n);
        for i in 0..n {
            let idx = self.mask(r.wrapping_add(i));
            let bits = self.data[idx].load(Ordering::Relaxed);
            out.push(f32::from_bits(bits));
        }
        self.read.store(r.wrapping_add(n), Ordering::Release);
        n
    }
}

/// Handle to a running audio capture backend.
pub struct AudioCapture {
    pub ring: Arc<RingBuffer>,
    /// "pulse", "fifo" or "stdin".
    pub backend: &'static str,
    /// Human-readable capture source (device name or path).
    pub description: String,
    /// Optional notice, e.g. when auto mode fell back from PulseAudio to FIFO.
    pub notice: Option<String>,
    stop: Arc<AtomicBool>,
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Start audio capture according to configuration.
pub fn start(cfg: &AudioConfig) -> Result<AudioCapture> {
    match cfg.backend {
        AudioBackend::Pulse => start_pulse(cfg, None),
        AudioBackend::Fifo => start_fifo(cfg, None),
        AudioBackend::Stdin => start_stdin(cfg, None),
        AudioBackend::Auto => match start_pulse(cfg, None) {
            Ok(capture) => Ok(capture),
            Err(err) => {
                let notice = format!("PulseAudio/PipeWire unavailable ({err}); using FIFO fallback");
                // If the FIFO itself cannot be created, surface that error instead.
                match start_fifo(cfg, Some(notice)) {
                    Ok(capture) => Ok(capture),
                    Err(fifo_err) => Err(anyhow!(
                        "{err}; FIFO fallback also failed: {fifo_err}"
                    )),
                }
            }
        },
    }
}

// ---------------------------------------------------------------------------
// PulseAudio / PipeWire
// ---------------------------------------------------------------------------

/// Description of one PulseAudio/PipeWire sink.
#[derive(Debug, Clone)]
pub struct PulseSink {
    pub name: String,
    pub description: String,
    pub monitor: Option<String>,
}

/// Description of one PulseAudio/PipeWire source.
#[derive(Debug, Clone)]
pub struct PulseSource {
    pub name: String,
    pub description: String,
    pub is_monitor: bool,
}

/// Audio server inventory used by `--list-devices`.
#[derive(Debug, Clone)]
pub struct PulseDevices {
    pub server: String,
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
    pub sinks: Vec<PulseSink>,
    pub sources: Vec<PulseSource>,
}

#[derive(Debug, Clone)]
struct ServerSummary {
    server_name: String,
    server_version: String,
    default_sink: Option<String>,
    default_source: Option<String>,
}

fn connect_context() -> Result<(Mainloop, PulseContext)> {
    let mut mainloop = Mainloop::new().ok_or_else(|| anyhow!("failed to create PulseAudio mainloop"))?;
    let mut context = PulseContext::new(&mainloop, "sawari")
        .ok_or_else(|| anyhow!("failed to create PulseAudio context"))?;
    context
        .connect(None, ContextFlagSet::NOAUTOSPAWN, None)
        .map_err(|e| anyhow!("PulseAudio connect failed: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match context.get_state() {
            ContextState::Ready => return Ok((mainloop, context)),
            ContextState::Failed | ContextState::Terminated => {
                bail!("could not connect to PulseAudio/PipeWire sound server")
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            bail!("timed out connecting to PulseAudio/PipeWire sound server");
        }
        match mainloop.iterate(false) {
            IterateResult::Success(_) => {}
            IterateResult::Err(e) => bail!("PulseAudio mainloop error: {e}"),
            IterateResult::Quit(_) => bail!("PulseAudio mainloop quit unexpectedly"),
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Drive the mainloop (non-blocking) until `done` is set or the timeout expires.
fn wait_done(mainloop: &mut Mainloop, done: &AtomicBool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !done.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return false;
        }
        match mainloop.iterate(false) {
            IterateResult::Success(_) => {}
            _ => return false,
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

fn query_server_info(mainloop: &mut Mainloop, context: &PulseContext) -> Result<ServerSummary> {
    let shared: Arc<Mutex<Option<ServerSummary>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let shared_cb = Arc::clone(&shared);
    let done_cb = Arc::clone(&done);
    let _op = context.introspect().get_server_info(move |info| {
        let summary = ServerSummary {
            server_name: info
                .server_name
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "PulseAudio".to_string()),
            server_version: info
                .server_version
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_default(),
            default_sink: info.default_sink_name.as_ref().map(|s| s.to_string()),
            default_source: info.default_source_name.as_ref().map(|s| s.to_string()),
        };
        if let Ok(mut guard) = shared_cb.lock() {
            *guard = Some(summary);
        }
        done_cb.store(true, Ordering::Release);
    });
    if !wait_done(mainloop, &done, Duration::from_millis(2000)) {
        bail!("timed out querying PulseAudio server info");
    }
    let summary = shared
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .ok_or_else(|| anyhow!("no server info returned"))?;
    Ok(summary)
}

fn query_sink_monitor(mainloop: &mut Mainloop, context: &PulseContext, sink_name: &str) -> Option<String> {
    let shared: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let shared_cb = Arc::clone(&shared);
    let done_cb = Arc::clone(&done);
    let _op = context
        .introspect()
        .get_sink_info_by_name(sink_name, move |res| match res {
            ListResult::Item(sink) => {
                if let Ok(mut guard) = shared_cb.lock() {
                    *guard = sink.monitor_source_name.as_ref().map(|s| s.to_string());
                }
            }
            ListResult::End | ListResult::Error => done_cb.store(true, Ordering::Release),
        });
    if !wait_done(mainloop, &done, Duration::from_millis(1500)) {
        return None;
    }
    shared.lock().ok().and_then(|mut g| g.take())
}

fn query_source_description(
    mainloop: &mut Mainloop,
    context: &PulseContext,
    source_name: &str,
) -> Option<String> {
    let shared: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let shared_cb = Arc::clone(&shared);
    let done_cb = Arc::clone(&done);
    let _op = context
        .introspect()
        .get_source_info_by_name(source_name, move |res| match res {
            ListResult::Item(source) => {
                if let Ok(mut guard) = shared_cb.lock() {
                    *guard = source.description.as_ref().map(|s| s.to_string());
                }
            }
            ListResult::End | ListResult::Error => done_cb.store(true, Ordering::Release),
        });
    if !wait_done(mainloop, &done, Duration::from_millis(1200)) {
        return None;
    }
    shared.lock().ok().and_then(|mut g| g.take())
}

/// Resolve the configured source name to a concrete PulseAudio/PipeWire source.
fn resolve_source(mut mainloop: &mut Mainloop, context: &PulseContext, preferred: &str) -> Result<String> {
    if !preferred.eq_ignore_ascii_case("auto") {
        return Ok(preferred.to_string());
    }
    let info = query_server_info(&mut mainloop, context)?;
    if let Some(sink) = info.default_sink.as_deref() {
        if let Some(monitor) = query_sink_monitor(&mut mainloop, context, sink) {
            return Ok(monitor);
        }
        // Sink existed but monitor lookup failed: try conventional monitor naming.
        let conventional = format!("{sink}.monitor");
        return Ok(conventional);
    }
    // Last resort: PulseAudio/PipeWire virtual default monitor alias.
    Ok("@DEFAULT_MONITOR@".to_string())
}

fn setup_pulse_stream(cfg: &AudioConfig) -> Result<(Mainloop, PulseContext, Stream, String)> {
    let (mut mainloop, mut context) = connect_context()?;
    let source = resolve_source(&mut mainloop, &context, &cfg.source)?;

    // Request mono float32 capture. The sound server downmixes the monitor source
    // (usually stereo) to mono for us, so any channel count works transparently.
    let spec = Spec {
        format: Format::F32le,
        rate: cfg.sample_rate,
        channels: 1,
    };
    if !spec.is_valid() {
        bail!("invalid PulseAudio sample spec");
    }

    let mut stream = Stream::new(&mut context, "Sawari capture", &spec, None)
        .ok_or_else(|| anyhow!("failed to create PulseAudio record stream"))?;

    // Request a small fragment for responsive visuals; the server may adjust it.
    let frag_ms = (cfg.buffer_ms / 4).clamp(10, 40);
    let fragsize = ((cfg.sample_rate as u64 * 4 * frag_ms as u64) / 1000).max(960) as u32;
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize,
    };

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut actual_source = source.clone();
    if let Err(err) = stream.connect_record(
        Some(&source),
        Some(&attr),
        StreamFlagSet::ADJUST_LATENCY,
    ) {
        // If auto picked a bad source, try the server default monitor alias as a courtesy.
        if cfg.source.eq_ignore_ascii_case("auto")
            && source != "@DEFAULT_MONITOR@"
            && stream
                .connect_record(
                    Some("@DEFAULT_MONITOR@"),
                    Some(&attr),
                    StreamFlagSet::ADJUST_LATENCY,
                )
                .is_ok()
        {
            actual_source = "@DEFAULT_MONITOR@".to_string();
        } else {
            return Err(anyhow!("cannot record from source '{source}': {err}"));
        }
    }

    loop {
        match stream.get_state() {
            StreamState::Ready => break,
            StreamState::Failed | StreamState::Terminated => {
                bail!("PulseAudio record stream failed to start for source '{actual_source}'")
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            bail!("timed out starting PulseAudio record stream for source '{actual_source}'");
        }
        match mainloop.iterate(false) {
            IterateResult::Success(_) => {}
            IterateResult::Err(e) => bail!("PulseAudio mainloop error: {e}"),
            IterateResult::Quit(_) => bail!("PulseAudio mainloop quit unexpectedly"),
        }
        thread::sleep(Duration::from_millis(2));
    }

    let description = query_source_description(&mut mainloop, &context, &actual_source)
        .filter(|d| !d.trim().is_empty())
        .map(|d| format!("{d} [{actual_source}]"))
        .unwrap_or_else(|| actual_source.clone());

    Ok((mainloop, context, stream, description))
}

fn start_pulse(cfg: &AudioConfig, notice: Option<String>) -> Result<AudioCapture> {
    let ring = RingBuffer::new(1 << 18);
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<Result<String>>(1);

    let ring_cb = Arc::clone(&ring);
    let stop_cb = Arc::clone(&stop);
    let cfg_cb = cfg.clone();

    thread::Builder::new()
        .name("sawari-pulse".to_string())
        .spawn(move || {
            // The standard PulseAudio mainloop is thread-local (not Send), so the
            // context, stream and mainloop are all created and owned inside this thread.
            let setup = setup_pulse_stream(&cfg_cb);
            let (mut mainloop, mut context, mut stream, description) = match setup {
                Ok(parts) => parts,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    return;
                }
            };
            if tx.send(Ok(description)).is_err() {
                return;
            }

            let mut f32_buf: Vec<f32> = Vec::with_capacity(8192);

            'outer: while !stop_cb.load(Ordering::Relaxed) {
                match mainloop.iterate(true) {
                    IterateResult::Success(_) => {}
                    IterateResult::Err(_) | IterateResult::Quit(_) => break 'outer,
                }
                if matches!(
                    stream.get_state(),
                    StreamState::Failed | StreamState::Terminated
                ) {
                    break 'outer;
                }
                loop {
                    match stream.peek() {
                        Ok(PeekResult::Data(bytes)) => {
                            f32_buf.clear();
                            for chunk in bytes.chunks_exact(4) {
                                f32_buf.push(f32::from_le_bytes([
                                    chunk[0], chunk[1], chunk[2], chunk[3],
                                ]));
                            }
                            ring_cb.push_slice(&f32_buf);
                            if stream.discard().is_err() {
                                break 'outer;
                            }
                        }
                        Ok(PeekResult::Hole(_)) => {
                            if stream.discard().is_err() {
                                break 'outer;
                            }
                        }
                        Ok(PeekResult::Empty) => break,
                        Err(_) => break 'outer,
                    }
                }
            }

            // Explicit teardown order: stream must go before context, context before mainloop.
            let _ = stream.disconnect();
            drop(stream);
            let _ = context.disconnect();
            drop(context);
            drop(mainloop);
        })
        .context("spawning PulseAudio capture thread")?;

    match rx.recv_timeout(Duration::from_secs(4)) {
        Ok(Ok(description)) => Ok(AudioCapture {
            ring,
            backend: "pulse",
            description,
            notice,
            stop,
        }),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(anyhow!("timed out starting PulseAudio capture")),
    }
}

/// Enumerate PulseAudio/PipeWire sinks and sources for `--list-devices`.
pub fn list_pulse_devices() -> Result<PulseDevices> {
    let (mut mainloop, context) = connect_context()?;
    let info = query_server_info(&mut mainloop, &context)?;

    let sink_shared: Arc<Mutex<Vec<PulseSink>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_done = Arc::new(AtomicBool::new(false));
    {
        let shared = Arc::clone(&sink_shared);
        let done = Arc::clone(&sink_done);
        let _op = context.introspect().get_sink_info_list(move |res| match res {
            ListResult::Item(sink) => {
                if let Ok(mut guard) = shared.lock() {
                    guard.push(PulseSink {
                        name: sink.name.as_ref().map(|s| s.to_string()).unwrap_or_default(),
                        description: sink
                            .description
                            .as_ref()
                            .map(|s| s.to_string())
                            .unwrap_or_default(),
                        monitor: sink.monitor_source_name.as_ref().map(|s| s.to_string()),
                    });
                }
            }
            ListResult::End | ListResult::Error => done.store(true, Ordering::Release),
        });
        let _ = wait_done(&mut mainloop, &sink_done, Duration::from_millis(2000));
    }

    let source_shared: Arc<Mutex<Vec<PulseSource>>> = Arc::new(Mutex::new(Vec::new()));
    let source_done = Arc::new(AtomicBool::new(false));
    {
        let shared = Arc::clone(&source_shared);
        let done = Arc::clone(&source_done);
        let _op = context.introspect().get_source_info_list(move |res| match res {
            ListResult::Item(source) => {
                if let Ok(mut guard) = shared.lock() {
                    guard.push(PulseSource {
                        name: source.name.as_ref().map(|s| s.to_string()).unwrap_or_default(),
                        description: source
                            .description
                            .as_ref()
                            .map(|s| s.to_string())
                            .unwrap_or_default(),
                        is_monitor: source.monitor_of_sink_name.is_some(),
                    });
                }
            }
            ListResult::End | ListResult::Error => done.store(true, Ordering::Release),
        });
        let _ = wait_done(&mut mainloop, &source_done, Duration::from_millis(2000));
    }

    let sinks = sink_shared.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
    let sources = source_shared.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
    let server = if info.server_version.is_empty() {
        info.server_name
    } else {
        format!("{} {}", info.server_name, info.server_version)
    };

    Ok(PulseDevices {
        server,
        default_sink: info.default_sink,
        default_source: info.default_source,
        sinks,
        sources,
    })
}

// ---------------------------------------------------------------------------
// FIFO / stdin raw PCM
// ---------------------------------------------------------------------------

/// Create a named pipe (FIFO) at `path` if it does not exist.
fn ensure_fifo(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating FIFO directory {}", parent.display()))?;
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_fifo() {
                bail!(
                    "{} exists but is not a FIFO (named pipe); remove it or set a different fifo_path",
                    path.display()
                );
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(|_| anyhow!("FIFO path contains a NUL byte"))?;
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            if rc != 0 {
                let io_err = std::io::Error::last_os_error();
                // A concurrent creator is fine.
                if io_err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(anyhow!("mkfifo {} failed: {io_err}", path.display()));
                }
            }
            Ok(())
        }
        Err(err) => Err(anyhow!("cannot inspect FIFO {}: {err}", path.display())),
    }
}

fn start_fifo(cfg: &AudioConfig, notice: Option<String>) -> Result<AudioCapture> {
    let path = cfg.fifo_path.clone();
    ensure_fifo(&path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("opening FIFO {}", path.display()))?;

    let ring = RingBuffer::new(1 << 18);
    let ring_cb = Arc::clone(&ring);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_cb = Arc::clone(&stop);
    let format = cfg.sample_format;
    let channels = cfg.channels.max(1) as usize;

    thread::Builder::new()
        .name("sawari-fifo".to_string())
        .spawn(move || {
            let mut file = file;
            let mut reader = PcmReader::new(format, channels);
            let mut buf = [0u8; 16384];
            let mut out: Vec<f32> = Vec::with_capacity(8192);
            while !stop_cb.load(Ordering::Relaxed) {
                match file.read(&mut buf) {
                    Ok(0) => {
                        // No writer connected (non-blocking FIFO) or EOF: idle briefly.
                        thread::sleep(Duration::from_millis(4));
                    }
                    Ok(n) => {
                        out.clear();
                        reader.push_bytes(&buf[..n], &mut out);
                        if !out.is_empty() {
                            ring_cb.push_slice(&out);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        })
        .with_context(|| format!("spawning FIFO reader thread for {}", path.display()))?;

    Ok(AudioCapture {
        ring,
        backend: "fifo",
        description: path.display().to_string(),
        notice,
        stop,
    })
}

fn start_stdin(cfg: &AudioConfig, notice: Option<String>) -> Result<AudioCapture> {
    let ring = RingBuffer::new(1 << 18);
    let ring_cb = Arc::clone(&ring);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_cb = Arc::clone(&stop);
    let format = cfg.sample_format;
    let channels = cfg.channels.max(1) as usize;

    thread::Builder::new()
        .name("sawari-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut handle = stdin.lock();
            let mut reader = PcmReader::new(format, channels);
            let mut buf = [0u8; 16384];
            let mut out: Vec<f32> = Vec::with_capacity(8192);
            while !stop_cb.load(Ordering::Relaxed) {
                match handle.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        out.clear();
                        reader.push_bytes(&buf[..n], &mut out);
                        if !out.is_empty() {
                            ring_cb.push_slice(&out);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
        .context("spawning stdin audio reader thread")?;

    Ok(AudioCapture {
        ring,
        backend: "stdin",
        description: "stdin raw PCM".to_string(),
        notice,
        stop,
    })
}

/// Incremental raw PCM -> mono f32 decoder with carry-over across read boundaries.
struct PcmReader {
    format: SampleFormat,
    channels: usize,
    pending: Vec<u8>,
}

impl PcmReader {
    fn new(format: SampleFormat, channels: usize) -> Self {
        Self {
            format,
            channels: channels.max(1),
            pending: Vec::with_capacity(64),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8], out: &mut Vec<f32>) {
        self.pending.extend_from_slice(bytes);
        let bps = self.format.bytes_per_sample();
        let frame_bytes = bps * self.channels;
        let complete = (self.pending.len() / frame_bytes) * frame_bytes;
        if complete == 0 {
            return;
        }
        for frame in self.pending[..complete].chunks_exact(frame_bytes) {
            let mut sum = 0.0f32;
            for sample in frame.chunks_exact(bps) {
                let value = match self.format {
                    SampleFormat::S16le => {
                        i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0
                    }
                    SampleFormat::S32le => {
                        i32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]) as f32
                            / 2_147_483_648.0
                    }
                    SampleFormat::F32le => {
                        f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]])
                    }
                };
                sum += if value.is_finite() { value } else { 0.0 };
            }
            out.push(sum / self.channels as f32);
        }
        self.pending.drain(..complete);
    }
}
