//! Opt-in, off-by-default performance trace.
//!
//! `TREERING_PERF_TRACE=/path/to/trace.jsonl` makes the app append one JSON object
//! per line. Nothing is installed or written when the variable is unset.
//!
//! Frame events are GPUI `Window::on_next_frame` boundaries (the start of the
//! next frame), not GPU presents. A present-side measurement needs GPUI's
//! `profiling::finish_frame!` hook; this module deliberately avoids adding
//! dependencies just for measurement.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static ENABLED: OnceLock<bool> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();
static CONTENT_READY: AtomicBool = AtomicBool::new(false);
static FIRST_CONTENT_FRAME: AtomicBool = AtomicBool::new(false);
static FIRST_CONTENT_PRESENT: AtomicBool = AtomicBool::new(false);
static ROWS_DRAWN: AtomicUsize = AtomicUsize::new(0);
static SCROLL_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn install() {
    let Some(path) = std::env::var_os("TREERING_PERF_TRACE") else {
        let _ = ENABLED.set(false);
        return;
    };
    let _ = START.set(Instant::now());
    let file = match OpenOptions::new().create(true).write(true).truncate(true).open(&path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("TREERING_PERF_TRACE: cannot open {}: {error}", path.to_string_lossy());
            let _ = ENABLED.set(false);
            return;
        }
    };
    let slot = FILE.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(file);
    let _ = ENABLED.set(true);
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    write_raw(&format!(
        "{{\"event\":\"start\",\"epoch_us\":{},\"pid\":{}}}\n",
        epoch,
        std::process::id()
    ));
    install_present_subscriber();
}

#[cfg(feature = "perf-trace")]
fn install_present_subscriber() {
    use tracing::subscriber::set_global_default;
    let _ = set_global_default(PresentSubscriber);
}

#[cfg(not(feature = "perf-trace"))]
fn install_present_subscriber() {}

/// GPUI calls `profiling::finish_frame!()` inside `Window::present()` after the
/// platform draw. With the `perf-trace` feature this subscriber turns that
/// published hook into a real present-submission timestamp.
pub fn present_event() {
    if !enabled() {
        return;
    }
    let mono = mono_us();
    write_raw(&format!("{{\"event\":\"present\",\"mono_us\":{mono}}}\n"));
    if CONTENT_READY.load(Ordering::SeqCst)
        && !FIRST_CONTENT_PRESENT.swap(true, Ordering::SeqCst)
    {
        write_raw(&format!(
            "{{\"event\":\"first_content_present\",\"mono_us\":{mono},\"commits\":{}}}\n",
            CONTENT_COMMITS.load(Ordering::Relaxed)
        ));
    }
}

#[cfg(feature = "perf-trace")]
struct PresentSubscriber;

#[cfg(feature = "perf-trace")]
mod present_visit {
    use std::fmt;

    use tracing::field::{Field, Visit};

    pub(super) struct FrameMark(pub bool);

    impl Visit for FrameMark {
        fn record_bool(&mut self, field: &Field, value: bool) {
            if value && field.name() == "tracy.frame_mark" {
                self.0 = true;
            }
        }

        fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}
    }
}

#[cfg(feature = "perf-trace")]
impl tracing::Subscriber for PresentSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut mark = present_visit::FrameMark(false);
        event.record(&mut mark);
        if mark.0 {
            present_event();
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

pub fn enabled() -> bool {
    ENABLED.get().copied().unwrap_or(false)
}

/// Called on the worker-to-UI transition once commit rows and layout are ready.
pub fn content_ready(commits: usize) {
    CONTENT_COMMITS.store(commits, Ordering::Relaxed);
    if !enabled() || CONTENT_READY.swap(true, Ordering::SeqCst) {
        return;
    }
    write_raw(&format!(
        "{{\"event\":\"content_ready\",\"mono_us\":{},\"commits\":{}}}\n",
        mono_us(),
        commits
    ));
}

pub fn scroll_request(offset: f32) {
    if !enabled() {
        return;
    }
    let seq = SCROLL_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    write_raw(&format!(
        "{{\"event\":\"scroll\",\"seq\":{},\"mono_us\":{},\"offset\":{:.2}}}\n",
        seq,
        mono_us(),
        offset
    ));
}

pub fn set_rows_drawn(rows: usize) {
    if enabled() {
        ROWS_DRAWN.store(rows, Ordering::Relaxed);
    }
}

/// Record one frame boundary. `focused` is the selected row for post-hoc joins.
pub fn frame_boundary(selected: usize) {
    if !enabled() {
        return;
    }
    let rows = ROWS_DRAWN.load(Ordering::Relaxed);
    let mono = mono_us();
    write_raw(&format!(
        "{{\"event\":\"frame\",\"mono_us\":{},\"rows_drawn\":{},\"selected\":{}}}\n",
        mono, rows, selected
    ));
    if CONTENT_READY.load(Ordering::SeqCst)
        && !FIRST_CONTENT_FRAME.swap(true, Ordering::SeqCst)
    {
        write_raw(&format!(
            "{{\"event\":\"first_content_frame\",\"mono_us\":{},\"rows_drawn\":{},\"commits\":{}}}\n",
            mono,
            rows,
            CONTENT_COMMITS.load(Ordering::Relaxed),
        ));
    }
}

static CONTENT_COMMITS: AtomicUsize = AtomicUsize::new(0);

fn mono_us() -> u128 {
    START.get().map(|s| s.elapsed().as_micros()).unwrap_or(0)
}

fn write_raw(line: &str) {
    let Some(slot) = FILE.get() else { return };
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(file) = guard.as_mut() {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}
