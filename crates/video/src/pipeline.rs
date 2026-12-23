//! Threaded capture pipeline: a worker thread pulls frames from a
//! [`VideoSource`] and publishes only the newest frame to a
//! [`SharedFrameSlot`], while reporting status and diagnostics.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::format::{Frame, VideoError, VideoFormat};
use crate::slot::{LatestFrameSlot, SlotStats};
use crate::source::VideoSource;

/// Thread-safe handle to a [`LatestFrameSlot`] shared between the capture
/// worker and the UI thread.
#[derive(Debug, Clone, Default)]
pub struct SharedFrameSlot {
    inner: Arc<Mutex<LatestFrameSlot>>,
    changed: Arc<Condvar>,
}

impl SharedFrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a frame, overwriting any frame the consumer has not taken yet.
    pub fn publish(&self, frame: impl Into<Arc<Frame>>) {
        let mut guard = lock_slot(&self.inner);
        guard.publish(frame);
        drop(guard);
        self.changed.notify_all();
    }

    /// Clone the newest available frame without consuming it.
    ///
    /// The clone copies the pixel buffer; callers that render each frame
    /// should prefer [`latest_arc`](Self::latest_arc),
    /// [`wait_newer`](Self::wait_newer) or [`take`](Self::take).
    pub fn latest(&self) -> Option<Frame> {
        lock_slot(&self.inner).latest().cloned()
    }

    /// Share the newest published frame as an `Arc` without consuming it.
    ///
    /// Unlike [`take`](Self::take), the retained frame stays available, so a
    /// renderer and a screenshot reader can hold the same frame concurrently.
    pub fn latest_arc(&self) -> Option<Arc<Frame>> {
        lock_slot(&self.inner).latest_arc()
    }

    /// Share the newest published frame together with its age.
    pub fn latest_arc_with_age(&self) -> Option<(Arc<Frame>, Duration)> {
        lock_slot(&self.inner).latest_arc_with_age()
    }

    /// Sequence number of the newest published frame.
    pub fn sequence(&self) -> Option<u64> {
        lock_slot(&self.inner).sequence()
    }

    /// Share the newest frame only when it is newer than `after_sequence`.
    pub fn newer_arc(&self, after_sequence: Option<u64>) -> Option<(Arc<Frame>, Duration)> {
        lock_slot(&self.inner).newer_arc(after_sequence)
    }

    /// Wait up to `timeout` for a frame newer than `after_sequence`.
    ///
    /// `None` accepts any published frame. Returns the shared frame without
    /// consuming it; `None` means no such frame arrived before the timeout.
    pub fn wait_newer(&self, after_sequence: Option<u64>, timeout: Duration) -> Option<Arc<Frame>> {
        let deadline = Instant::now() + timeout;
        let mut guard = lock_slot(&self.inner);
        loop {
            if let Some((frame, _)) = guard.newer_arc(after_sequence) {
                return Some(frame);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .changed
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
    }

    /// Take the newest pending frame as a shared `Arc`, leaving the pending
    /// slot empty. The retained frame stays available to other readers.
    pub fn take(&self) -> Option<Arc<Frame>> {
        lock_slot(&self.inner).take()
    }

    /// Wait up to `timeout` for a frame to be published, then take it.
    pub fn take_timeout(&self, timeout: Duration) -> Option<Arc<Frame>> {
        let deadline = Instant::now() + timeout;
        let mut guard = lock_slot(&self.inner);
        loop {
            if let Some(frame) = guard.take() {
                return Some(frame);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .changed
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
    }

    pub fn stats(&self) -> SlotStats {
        lock_slot(&self.inner).stats()
    }

    pub fn is_empty(&self) -> bool {
        lock_slot(&self.inner).is_empty()
    }

    pub fn clear(&self) {
        let mut guard = lock_slot(&self.inner);
        guard.clear();
        drop(guard);
        self.changed.notify_all();
    }
}

fn lock_slot(slot: &Mutex<LatestFrameSlot>) -> MutexGuard<'_, LatestFrameSlot> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tuning knobs for [`CapturePipeline`].
#[derive(Debug, Clone)]
pub struct PipelineOptions {
    /// How long each `next_frame` call may block before a timeout is reported.
    pub frame_timeout: Duration,
    /// Delay before attempting to restart the source after a disconnect.
    pub reconnect_delay: Duration,
    /// Consecutive timeouts before the status becomes
    /// [`PipelineStatus::NoSignal`].
    pub no_signal_after_timeouts: u32,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        Self {
            frame_timeout: Duration::from_millis(100),
            reconnect_delay: Duration::from_millis(100),
            no_signal_after_timeouts: 10,
        }
    }
}

/// Lifecycle state of the capture worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineStatus {
    Starting,
    Streaming,
    /// Source reported a disconnect; the worker is restarting it.
    Disconnected,
    /// No frames arrived for a while (for example HDMI input unplugged).
    NoSignal,
    /// Unrecoverable error; the worker has exited.
    Failed(String),
    /// Stopped on request.
    Stopped,
}

impl PipelineStatus {
    pub fn label(&self) -> &'static str {
        match self {
            PipelineStatus::Starting => "starting",
            PipelineStatus::Streaming => "streaming",
            PipelineStatus::Disconnected => "disconnected",
            PipelineStatus::NoSignal => "no-signal",
            PipelineStatus::Failed(_) => "failed",
            PipelineStatus::Stopped => "stopped",
        }
    }

    pub fn is_failed(&self) -> bool {
        matches!(self, PipelineStatus::Failed(_))
    }
}

/// Counters exposed to the UI/diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PipelineStats {
    pub frames_delivered: u64,
    pub timeouts: u64,
    pub disconnects: u64,
    pub reconnects: u64,
    pub errors: u64,
    /// Time spent waiting for + receiving the most recent frame.
    pub last_frame_wait: Duration,
    /// Sum of wait times across all delivered frames.
    pub total_frame_wait: Duration,
}

#[derive(Debug)]
struct PipelineState {
    status: PipelineStatus,
    stats: PipelineStats,
    last_error: Option<String>,
    first_frame_at: Option<Instant>,
    last_frame_at: Option<Instant>,
}

impl PipelineState {
    fn new() -> Self {
        Self {
            status: PipelineStatus::Starting,
            stats: PipelineStats::default(),
            last_error: None,
            first_frame_at: None,
            last_frame_at: None,
        }
    }
}

fn lock_state(state: &Mutex<PipelineState>) -> MutexGuard<'_, PipelineState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Owns the capture worker thread and its shared frame slot.
///
/// Dropping the pipeline stops and joins the worker.
pub struct CapturePipeline {
    slot: SharedFrameSlot,
    state: Arc<Mutex<PipelineState>>,
    stop: Arc<AtomicBool>,
    format: VideoFormat,
    worker: Option<JoinHandle<()>>,
}

impl CapturePipeline {
    /// Start a worker that opens `source` with `format` and continuously
    /// publishes the newest decoded frame into the shared slot.
    pub fn start(
        source: Box<dyn VideoSource>,
        format: VideoFormat,
        options: PipelineOptions,
    ) -> Result<Self, VideoError> {
        let slot = SharedFrameSlot::new();
        let state = Arc::new(Mutex::new(PipelineState::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_slot = slot.clone();
        let worker_state = Arc::clone(&state);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("openterface-kvm-essential-video-capture".to_string())
            .spawn(move || {
                run_worker(
                    source,
                    format,
                    worker_slot,
                    worker_state,
                    worker_stop,
                    options,
                );
            })
            .map_err(|error| {
                VideoError::Backend(format!("failed to spawn capture thread: {error}"))
            })?;
        Ok(Self {
            slot,
            state,
            stop,
            format,
            worker: Some(worker),
        })
    }

    /// Shared slot the UI reads the newest frame from.
    pub fn slot(&self) -> &SharedFrameSlot {
        &self.slot
    }

    pub fn format(&self) -> VideoFormat {
        self.format
    }

    pub fn status(&self) -> PipelineStatus {
        lock_state(&self.state).status.clone()
    }

    pub fn stats(&self) -> PipelineStats {
        lock_state(&self.state).stats
    }

    /// Slot counters (published / overwritten before consumption / taken).
    pub fn slot_stats(&self) -> SlotStats {
        self.slot.stats()
    }

    pub fn last_error(&self) -> Option<String> {
        lock_state(&self.state).last_error.clone()
    }

    /// Average time spent waiting for + receiving a frame.
    pub fn average_frame_wait(&self) -> Option<Duration> {
        let state = lock_state(&self.state);
        if state.stats.frames_delivered == 0 {
            return None;
        }
        Some(state.stats.total_frame_wait / state.stats.frames_delivered as u32)
    }

    /// Average frame rate measured between delivered frames.
    pub fn average_fps(&self) -> Option<f32> {
        let state = lock_state(&self.state);
        let first = state.first_frame_at?;
        let last = state.last_frame_at?;
        let count = state.stats.frames_delivered;
        if count < 2 {
            return None;
        }
        let elapsed = last.duration_since(first).as_secs_f32();
        if elapsed <= 0.0 {
            None
        } else {
            Some((count - 1) as f32 / elapsed)
        }
    }

    /// Ask the worker to stop and wait for it to finish. Idempotent.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CapturePipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_worker(
    mut source: Box<dyn VideoSource>,
    format: VideoFormat,
    slot: SharedFrameSlot,
    state: Arc<Mutex<PipelineState>>,
    stop: Arc<AtomicBool>,
    options: PipelineOptions,
) {
    if let Err(error) = source.start(format) {
        mark_failed(&state, &error);
        source.stop();
        return;
    }

    let mut consecutive_timeouts: u32 = 0;
    while !stop.load(Ordering::SeqCst) {
        let wait_start = Instant::now();
        let result = source.next_frame(options.frame_timeout);
        let wait = wait_start.elapsed();
        match result {
            Ok(frame) => {
                consecutive_timeouts = 0;
                slot.publish(frame);
                let now = Instant::now();
                let mut guard = lock_state(&state);
                guard.stats.frames_delivered += 1;
                guard.stats.last_frame_wait = wait;
                guard.stats.total_frame_wait += wait;
                guard.first_frame_at.get_or_insert(now);
                guard.last_frame_at = Some(now);
                if matches!(
                    guard.status,
                    PipelineStatus::Starting
                        | PipelineStatus::Disconnected
                        | PipelineStatus::NoSignal
                ) {
                    guard.status = PipelineStatus::Streaming;
                    guard.last_error = None;
                }
            }
            Err(VideoError::Timeout) => {
                consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                let mut guard = lock_state(&state);
                guard.stats.timeouts += 1;
                if consecutive_timeouts >= options.no_signal_after_timeouts.max(1)
                    && matches!(
                        guard.status,
                        PipelineStatus::Starting
                            | PipelineStatus::Streaming
                            | PipelineStatus::Disconnected
                    )
                {
                    guard.status = PipelineStatus::NoSignal;
                }
            }
            Err(VideoError::Disconnected) => {
                consecutive_timeouts = 0;
                {
                    let mut guard = lock_state(&state);
                    guard.stats.disconnects += 1;
                    guard.last_error = Some(VideoError::Disconnected.to_string());
                    guard.status = PipelineStatus::Disconnected;
                }
                source.stop();
                if !sleep_unless_stopped(&stop, options.reconnect_delay) {
                    break;
                }
                match reconnect(
                    source.as_mut(),
                    format,
                    &stop,
                    &state,
                    options.reconnect_delay,
                ) {
                    ReconnectOutcome::Reconnected => {}
                    ReconnectOutcome::Stopped => break,
                    ReconnectOutcome::Failed => {
                        source.stop();
                        return;
                    }
                }
            }
            Err(VideoError::NotStarted) => {
                if let Err(error) = source.start(format) {
                    mark_failed(&state, &error);
                    source.stop();
                    return;
                }
            }
            Err(error) => {
                let fatal = is_fatal(&error);
                {
                    let mut guard = lock_state(&state);
                    guard.stats.errors += 1;
                    guard.last_error = Some(error.to_string());
                    if fatal {
                        guard.status = PipelineStatus::Failed(error.to_string());
                    }
                }
                if fatal {
                    source.stop();
                    return;
                }
                // Transient decode/backend errors: keep pulling frames.
            }
        }
    }
    source.stop();
    let mut guard = lock_state(&state);
    if !matches!(guard.status, PipelineStatus::Failed(_)) {
        guard.status = PipelineStatus::Stopped;
    }
}

enum ReconnectOutcome {
    Reconnected,
    Stopped,
    Failed,
}

fn reconnect(
    source: &mut dyn VideoSource,
    format: VideoFormat,
    stop: &AtomicBool,
    state: &Mutex<PipelineState>,
    delay: Duration,
) -> ReconnectOutcome {
    loop {
        if stop.load(Ordering::SeqCst) {
            return ReconnectOutcome::Stopped;
        }
        match source.start(format) {
            Ok(()) => {
                lock_state(state).stats.reconnects += 1;
                return ReconnectOutcome::Reconnected;
            }
            Err(error) => {
                let fatal = is_fatal(&error);
                {
                    let mut guard = lock_state(state);
                    guard.stats.errors += 1;
                    guard.last_error = Some(error.to_string());
                    if fatal {
                        guard.status = PipelineStatus::Failed(error.to_string());
                    }
                }
                if fatal {
                    return ReconnectOutcome::Failed;
                }
                if !sleep_unless_stopped(stop, delay) {
                    return ReconnectOutcome::Stopped;
                }
            }
        }
    }
}

fn is_fatal(error: &VideoError) -> bool {
    matches!(
        error,
        VideoError::PermissionDenied | VideoError::Busy | VideoError::UnsupportedFormat
    )
}

fn mark_failed(state: &Mutex<PipelineState>, error: &VideoError) {
    let mut guard = lock_state(state);
    guard.stats.errors += 1;
    guard.last_error = Some(error.to_string());
    guard.status = PipelineStatus::Failed(error.to_string());
}

fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(5)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{FrameFormat, PixelFormat};
    use crate::source::FakeVideoSource;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    fn small_formats() -> Vec<VideoFormat> {
        vec![
            VideoFormat::new(64, 48, 30_000, PixelFormat::Mjpeg),
            VideoFormat::new(32, 24, 30_000, PixelFormat::Nv12),
        ]
    }

    fn fast_options() -> PipelineOptions {
        PipelineOptions {
            frame_timeout: Duration::from_millis(5),
            reconnect_delay: Duration::from_millis(5),
            no_signal_after_timeouts: 3,
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn shared_slot_is_thread_safe_and_take_timeout_waits_for_producer() {
        let slot = SharedFrameSlot::new();
        assert!(slot.take_timeout(Duration::from_millis(10)).is_none());

        let producer = {
            let slot = slot.clone();
            thread::spawn(move || {
                for sequence in 0..5u64 {
                    slot.publish(Frame::new(
                        sequence,
                        1,
                        1,
                        FrameFormat::Rgba8,
                        vec![sequence as u8; 4],
                    ));
                }
            })
        };
        let frame = slot.take_timeout(Duration::from_secs(2)).expect("frame");
        assert!(frame.sequence < 5);
        let peeked = slot.latest();
        if let Some(peeked) = peeked {
            assert!(peeked.sequence < 5);
            assert_eq!(slot.latest().as_ref(), Some(&peeked));
        }
        producer.join().unwrap();
        assert_eq!(slot.stats().published, 5);
    }

    #[test]
    fn publishes_only_latest_frame_and_counts_overwritten_frames() {
        let source = FakeVideoSource::new(small_formats()).with_size_limit(64);
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], fast_options()).unwrap();
        assert!(wait_until(
            || pipeline.stats().frames_delivered >= 30,
            Duration::from_secs(5)
        ));

        pipeline.stop();
        assert_eq!(pipeline.status(), PipelineStatus::Stopped);

        let stats = pipeline.stats();
        assert!(stats.frames_delivered >= 30);
        let slot_stats = pipeline.slot_stats();
        assert_eq!(slot_stats.published, stats.frames_delivered);
        assert_eq!(slot_stats.taken, 0);
        assert_eq!(slot_stats.dropped, slot_stats.published - 1);

        // The worker is joined, so the slot holds exactly the newest frame and
        // no backlog was queued.
        let latest = pipeline.slot().take().expect("newest frame");
        assert_eq!(latest.sequence, stats.frames_delivered - 1);
        assert_eq!((latest.width, latest.height), (64, 48));
        assert!(pipeline.slot().take().is_none());
        assert!(pipeline.average_fps().is_some_and(|fps| fps > 0.0));
        assert!(pipeline.average_frame_wait().is_some());
        assert!(pipeline.stats().total_frame_wait >= pipeline.stats().last_frame_wait);
    }

    #[test]
    fn slow_consumer_sees_only_newer_frames_and_frames_are_dropped() {
        let source = FakeVideoSource::new(small_formats());
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], fast_options()).unwrap();

        // Let the producer run ahead while the consumer is absent.
        assert!(wait_until(
            || pipeline.stats().frames_delivered >= 10,
            Duration::from_secs(5)
        ));
        let first = pipeline.slot().take().expect("first consumed frame");
        let base = pipeline.stats().frames_delivered;
        assert!(wait_until(
            || pipeline.stats().frames_delivered >= base + 10,
            Duration::from_secs(5)
        ));
        let second = pipeline.slot().take().expect("second consumed frame");
        assert!(
            second.sequence > first.sequence,
            "consumed sequence {} then {}",
            first.sequence,
            second.sequence
        );
        let slot_stats = pipeline.slot_stats();
        assert!(
            slot_stats.dropped > 0,
            "slow consumer should have missed frames: {slot_stats:?}"
        );
        pipeline.stop();
    }

    #[test]
    fn stops_cleanly_when_source_always_times_out() {
        let mut source = FakeVideoSource::new(small_formats());
        source.set_always_timeout(true);
        let options = PipelineOptions {
            no_signal_after_timeouts: 5,
            ..fast_options()
        };
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], options).unwrap();
        assert!(wait_until(
            || pipeline.status() == PipelineStatus::NoSignal,
            Duration::from_secs(2)
        ));
        assert_eq!(pipeline.stats().frames_delivered, 0);
        assert!(pipeline.stats().timeouts >= 5);
        pipeline.stop();
        assert_eq!(pipeline.status(), PipelineStatus::Stopped);
    }

    enum Step {
        Frame,
        StartFailsOnce,
        TransientBackendError,
        Fatal(VideoError),
    }

    /// Scripted source driven step-by-step by the pipeline worker.
    struct ScriptedSource {
        formats: Vec<VideoFormat>,
        active: bool,
        steps: VecDeque<Step>,
        sequence: u64,
        start_calls: Arc<AtomicUsize>,
        fail_next_start: bool,
    }

    impl VideoSource for ScriptedSource {
        fn formats(&self) -> &[VideoFormat] {
            &self.formats
        }

        fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_start {
                self.fail_next_start = false;
                return Err(VideoError::NotFound);
            }
            if !self.formats.contains(&format) {
                return Err(VideoError::UnsupportedFormat);
            }
            self.active = true;
            Ok(())
        }

        fn stop(&mut self) {
            self.active = false;
        }

        fn next_frame(&mut self, _timeout: Duration) -> Result<Frame, VideoError> {
            if !self.active {
                return Err(VideoError::NotStarted);
            }
            match self.steps.pop_front() {
                Some(Step::Frame) => {
                    let sequence = self.sequence;
                    self.sequence += 1;
                    Ok(Frame::new(
                        sequence,
                        2,
                        2,
                        FrameFormat::Rgba8,
                        vec![sequence as u8; 16],
                    ))
                }
                Some(Step::StartFailsOnce) => {
                    // Disconnect and make the next restart attempt fail once.
                    self.fail_next_start = true;
                    Err(VideoError::Disconnected)
                }
                Some(Step::TransientBackendError) => {
                    Err(VideoError::Backend("transient glitch".to_string()))
                }
                Some(Step::Fatal(error)) => Err(error),
                None => {
                    thread::sleep(Duration::from_millis(10));
                    Err(VideoError::Timeout)
                }
            }
        }

        fn is_running(&self) -> bool {
            self.active
        }
    }

    fn scripted(steps: Vec<Step>) -> (ScriptedSource, Arc<AtomicUsize>) {
        let start_calls = Arc::new(AtomicUsize::new(0));
        let source = ScriptedSource {
            formats: small_formats(),
            active: false,
            steps: steps.into(),
            sequence: 0,
            start_calls: Arc::clone(&start_calls),
            fail_next_start: false,
        };
        (source, start_calls)
    }

    #[test]
    fn recovers_after_disconnects_retrying_failed_restarts() {
        // `StartFailsOnce` returns Disconnected; the following reconnect start
        // fails with NotFound once, then the retry succeeds.
        let (source, start_calls) = scripted(vec![
            Step::Frame,
            Step::Frame,
            Step::StartFailsOnce,
            Step::Frame,
            Step::Frame,
        ]);
        let options = PipelineOptions {
            no_signal_after_timeouts: 1_000,
            ..fast_options()
        };
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], options).unwrap();

        assert!(wait_until(
            || pipeline.stats().frames_delivered >= 4
                && pipeline.status() == PipelineStatus::Streaming,
            Duration::from_secs(5)
        ));
        let stats = pipeline.stats();
        assert_eq!(stats.frames_delivered, 4);
        assert_eq!(stats.disconnects, 1);
        // One successful restart after the injected NotFound failure.
        assert_eq!(stats.reconnects, 1);
        // Initial start + failed restart + successful retry.
        assert_eq!(start_calls.load(Ordering::SeqCst), 3);
        assert_eq!(pipeline.last_error(), None);
        let latest = pipeline.slot().take().expect("frame");
        assert_eq!(latest.sequence, 3);
        pipeline.stop();
    }

    #[test]
    fn transient_backend_errors_are_counted_and_streaming_continues() {
        let (source, _) = scripted(vec![
            Step::Frame,
            Step::TransientBackendError,
            Step::Frame,
            Step::TransientBackendError,
            Step::Frame,
        ]);
        let options = PipelineOptions {
            no_signal_after_timeouts: 1_000,
            ..fast_options()
        };
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], options).unwrap();
        assert!(wait_until(
            || pipeline.stats().frames_delivered >= 3,
            Duration::from_secs(5)
        ));
        let stats = pipeline.stats();
        assert_eq!(stats.frames_delivered, 3);
        assert_eq!(stats.errors, 2);
        assert_eq!(pipeline.status(), PipelineStatus::Streaming);
        assert!(pipeline
            .last_error()
            .is_some_and(|message| message.contains("transient glitch")));
        pipeline.stop();
    }

    #[test]
    fn fatal_error_marks_pipeline_failed_and_stops_worker() {
        let (source, _) = scripted(vec![Step::Fatal(VideoError::PermissionDenied)]);
        let mut pipeline =
            CapturePipeline::start(Box::new(source), small_formats()[0], fast_options()).unwrap();
        assert!(wait_until(
            || pipeline.status().is_failed(),
            Duration::from_secs(2)
        ));
        assert_eq!(
            pipeline.status(),
            PipelineStatus::Failed("permission denied".to_string())
        );
        assert_eq!(pipeline.stats().errors, 1);
        assert_eq!(pipeline.last_error().as_deref(), Some("permission denied"));
        pipeline.stop();
        // Stopping after a fatal failure preserves the failure status.
        assert_eq!(
            pipeline.status(),
            PipelineStatus::Failed("permission denied".to_string())
        );
    }

    #[test]
    fn initial_start_failure_is_reported_as_failed() {
        let source = FakeVideoSource::new(small_formats());
        let unsupported = VideoFormat::new(16, 16, 30_000, PixelFormat::Mjpeg);
        let mut pipeline =
            CapturePipeline::start(Box::new(source), unsupported, fast_options()).unwrap();
        assert!(wait_until(
            || pipeline.status().is_failed(),
            Duration::from_secs(2)
        ));
        assert_eq!(
            pipeline.status(),
            PipelineStatus::Failed("unsupported format".to_string())
        );
        assert_eq!(pipeline.stats().errors, 1);
        assert_eq!(pipeline.stats().frames_delivered, 0);
        pipeline.stop();
    }

    #[test]
    fn switching_negotiated_format_changes_frame_dimensions() {
        let source = FakeVideoSource::new(small_formats()).with_size_limit(64);
        let mut first =
            CapturePipeline::start(Box::new(source), small_formats()[0], fast_options()).unwrap();
        let frame = first.slot().take_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((frame.width, frame.height), (64, 48));
        assert_eq!(
            frame.data.len(),
            Frame::expected_len(64, 48, FrameFormat::Rgba8)
        );
        first.stop();

        let source = FakeVideoSource::new(small_formats()).with_size_limit(64);
        let mut second =
            CapturePipeline::start(Box::new(source), small_formats()[1], fast_options()).unwrap();
        let frame = second.slot().take_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((frame.width, frame.height), (32, 24));
        second.stop();
    }

    #[test]
    fn wait_newer_wakes_for_new_frames_and_shares_them_between_readers() {
        let slot = SharedFrameSlot::new();
        assert!(slot.wait_newer(None, Duration::from_millis(10)).is_none());
        assert!(slot
            .wait_newer(Some(0), Duration::from_millis(10))
            .is_none());

        let producer_slot = slot.clone();
        let producer = thread::spawn(move || {
            for sequence in 0..3u64 {
                thread::sleep(Duration::from_millis(5));
                producer_slot.publish(Frame::new(
                    sequence,
                    1,
                    1,
                    FrameFormat::Rgba8,
                    vec![sequence as u8; 4],
                ));
            }
        });

        let first = slot
            .wait_newer(None, Duration::from_secs(2))
            .expect("first frame");
        assert_eq!(first.sequence, 0);
        // A second reader observes the same retained frame without stealing it.
        let same = slot.latest_arc().expect("retained frame");
        assert!(Arc::ptr_eq(&first, &same));

        let next = slot
            .wait_newer(Some(first.sequence), Duration::from_secs(2))
            .expect("newer frame");
        assert!(next.sequence > first.sequence);
        // Frames already newer than the requested sequence return immediately.
        let immediate = slot
            .newer_arc(Some(0))
            .map(|(frame, _)| frame)
            .expect("newer arc");
        assert!(immediate.sequence > 0);

        producer.join().unwrap();
        assert_eq!(slot.sequence(), Some(2));
        // Legacy take still drains the pending copy while retained stays shared.
        let taken = slot.take().expect("pending frame");
        assert_eq!(taken.sequence, 2);
        assert!(slot.take().is_none());
        assert_eq!(slot.sequence(), Some(2));
        assert_eq!(slot.stats().published, 3);
    }
}
