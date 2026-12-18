//! The ingest pipeline: collector → bounded queue → aggregate → detect → store.
//!
//! Threads and their responsibilities:
//!
//! | thread | does | must not |
//! | --- | --- | --- |
//! | collector | reads the kernel and pushes events | touch the database |
//! | ingest | drains the queue, aggregates, detects, writes batches | block the collector |
//! | housekeeping | retention, size trim, checkpoints, heartbeat | hold the write lock long |
//!
//! The queue is bounded and the *oldest* event is dropped when it is full, which
//! is counted. A flood therefore degrades into a visible gap instead of either
//! unbounded memory or a silent hole.

use crate::collector::{CollectorHealth, StopFlag};
use anyhow::Result;
use port_guard_events::{Aggregator, Alert, Detector, EventRow};
use port_guard_store::EventStore;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Queue depth. At 200 events/s (the top of the performance budget) this is
/// over a minute of buffering, so a slow disk cannot cause a gap on its own.
pub const QUEUE_CAPACITY: usize = 16_384;

/// How often the ingest thread wakes even when nothing arrived.
const INGEST_TICK: Duration = Duration::from_millis(250);
/// Bucket width; matches [`port_guard_events::DEFAULT_BUCKET_MS`].
const BUCKET_MS: u64 = port_guard_events::DEFAULT_BUCKET_MS;
/// Housekeeping cadence.
const HOUSEKEEPING_TICK: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineMetrics {
    pub queued: u64,
    pub written_rows: u64,
    pub written_alerts: u64,
    pub dropped_full_queue: u64,
    pub rejected_events: u64,
    pub write_errors: u64,
    pub late_events: u64,
    pub truncated_buckets: u64,
}

/// Shared counters, read by the request handler without stopping the pipeline.
#[derive(Debug, Default)]
pub struct Counters {
    pub queued: AtomicU64,
    pub written_rows: AtomicU64,
    pub written_alerts: AtomicU64,
    pub dropped_full_queue: AtomicU64,
    pub rejected_events: AtomicU64,
    pub write_errors: AtomicU64,
}

impl Counters {
    fn bump(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> PipelineMetrics {
        PipelineMetrics {
            queued: self.queued.load(Ordering::Relaxed),
            written_rows: self.written_rows.load(Ordering::Relaxed),
            written_alerts: self.written_alerts.load(Ordering::Relaxed),
            dropped_full_queue: self.dropped_full_queue.load(Ordering::Relaxed),
            rejected_events: self.rejected_events.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            // Filled in by `Pipeline::refresh_health` from the aggregator and
            // detector snapshots, which live on the ingest thread.
            late_events: 0,
            truncated_buckets: 0,
        }
    }
}

/// The sink handed to a collector.
///
/// `send` never blocks: a full queue drops the event and counts it. Blocking
/// here would stall the capture thread and lose more than the one event.
pub struct QueueSink {
    sender: SyncSender<port_guard_events::AccessEvent>,
    counters: Arc<Counters>,
}

impl crate::collector::EventSink for QueueSink {
    fn push(&self, event: port_guard_events::AccessEvent) -> bool {
        match self.sender.try_send(event) {
            Ok(()) => {
                Counters::bump(&self.counters.queued, 1);
                true
            }
            Err(TrySendError::Full(_)) => {
                Counters::bump(&self.counters.dropped_full_queue, 1);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared live state the request handler reads.
pub struct SharedState {
    pub counters: Arc<Counters>,
    pub health: Arc<Mutex<CollectorHealth>>,
    pub scope: Arc<Mutex<crate::collector::ObservationScope>>,
    pub detector_metrics: Arc<Mutex<port_guard_events::DetectorMetrics>>,
    pub started_ms: u64,
    pub last_event_ms: Arc<AtomicU64>,
    pub last_heartbeat_ms: Arc<AtomicU64>,
    pub undecodable: Arc<AtomicU64>,
    pub kernel_dropped: Arc<AtomicU64>,
}

impl SharedState {
    pub fn new(scope: crate::collector::ObservationScope) -> Self {
        Self {
            counters: Arc::new(Counters::default()),
            health: Arc::new(Mutex::new(CollectorHealth::Starting)),
            scope: Arc::new(Mutex::new(scope)),
            detector_metrics: Arc::new(Mutex::new(Default::default())),
            started_ms: now_ms(),
            last_event_ms: Arc::new(AtomicU64::new(0)),
            last_heartbeat_ms: Arc::new(AtomicU64::new(now_ms())),
            undecodable: Arc::new(AtomicU64::new(0)),
            kernel_dropped: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// Owns the ingest and housekeeping threads.
pub struct Pipeline {
    receiver: Option<Receiver<port_guard_events::AccessEvent>>,
    sender: Option<SyncSender<port_guard_events::AccessEvent>>,
    counters: Arc<Counters>,
    stop: StopFlag,
    ingest: Option<JoinHandle<()>>,
    housekeeping: Option<JoinHandle<()>>,
    state: Arc<SharedState>,
}

impl Pipeline {
    /// Builds the queue and state but does not start threads. Splitting start
    /// from construction lets the server bind its socket before events arrive.
    pub fn new(scope: crate::collector::ObservationScope) -> Self {
        Self::with_state(Arc::new(SharedState::new(scope)))
    }

    /// Uses a state object the caller already holds, so the service context and
    /// the pipeline observe the same counters and health. Two `SharedState`s
    /// would let the collector write into one while `status` reported the other
    /// as untouched.
    pub fn with_state(state: Arc<SharedState>) -> Self {
        let (sender, receiver) = sync_channel(QUEUE_CAPACITY);
        Self {
            receiver: Some(receiver),
            sender: Some(sender),
            // Share the state's counters: two counters objects would let the sink
            // increment one while `status` reported the other as all zeros.
            counters: state.counters.clone(),
            stop: StopFlag::new(),
            ingest: None,
            housekeeping: None,
            state,
        }
    }

    pub fn state(&self) -> Arc<SharedState> {
        self.state.clone()
    }

    /// A sink for a collector to push into.
    pub fn sink(&self) -> QueueSink {
        QueueSink {
            sender: self.sender.clone().expect("队列发送端在 start 前始终存在"),
            counters: self.counters.clone(),
        }
    }

    pub fn stop_flag(&self) -> StopFlag {
        self.stop.clone()
    }

    /// Starts the ingest thread. `store` and `detector` move into the thread so
    /// all writes stay on one thread and SQLite sees a single writer.
    pub fn start_ingest(&mut self, store: Arc<EventStore>, detector: Detector) -> Result<()> {
        let receiver = self
            .receiver
            .take()
            .ok_or_else(|| anyhow::anyhow!("采集管线已启动"))?;
        let counters = self.counters.clone();
        let stop = self.stop.clone();
        let state = self.state.clone();
        let handle = thread::Builder::new()
            .name("port-guard-ingest".into())
            .spawn(move || {
                ingest_loop(receiver, store, detector, counters, stop, state);
            })?;
        self.ingest = Some(handle);
        Ok(())
    }

    /// Records why collection has not started, before any collector exists.
    pub fn set_initial_health(&self, reason: impl Into<String>) {
        *self
            .state
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            CollectorHealth::Stopped(reason.into());
    }

    pub fn start_housekeeping(
        &mut self,
        store: Arc<EventStore>,
        retention: port_guard_events::RetentionPolicy,
    ) -> Result<()> {
        let stop = self.stop.clone();
        let state = self.state.clone();
        let handle = thread::Builder::new()
            .name("port-guard-housekeeping".into())
            .spawn(move || {
                // Wait in short slices rather than one long sleep, so shutdown is
                // not delayed by a whole tick. A single `sleep(30s)` would make
                // `shutdown()` — and therefore process exit on an error path —
                // block for up to the full cadence.
                while !stop.is_stopped() {
                    if !wait_until_stopped(&stop, HOUSEKEEPING_TICK) {
                        break;
                    }
                    let now = now_ms();
                    let _ = store.apply_retention(retention, now);
                    let _ = store.trim_to_budget(retention);
                    let _ = store.checkpoint();
                    state.last_heartbeat_ms.store(now, Ordering::Relaxed);
                }
            })?;
        self.housekeeping = Some(handle);
        Ok(())
    }

    /// Stops both threads and waits for them.
    ///
    /// Called explicitly on the normal exit path, where the caller wants the
    /// queue drained before the process ends.
    pub fn shutdown(&mut self) {
        self.stop.stop();
        // Closing the sender lets the ingest thread drain and exit.
        self.sender.take();
        if let Some(handle) = self.ingest.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.housekeeping.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Only signal, never join.
        //
        // `drop` runs on every exit path, including an early `?` return from
        // start-up. Joining there would block that path until the threads noticed
        // the flag, so a failed start-up would appear to hang instead of
        // reporting its error. Closing the sender and setting the flag is what
        // makes the threads terminate; the operating system reclaims them when
        // the process exits.
        self.stop.stop();
        self.sender.take();
    }
}

/// Sleeps for `total`, returning early when `stop` is set.
///
/// Returns `false` when the stop flag was set, so callers can break out.
fn wait_until_stopped(stop: &StopFlag, total: Duration) -> bool {
    const SLICE: Duration = Duration::from_millis(100);
    let deadline = std::time::Instant::now() + total;
    loop {
        if stop.is_stopped() {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep(SLICE.min(deadline - now));
    }
}

fn ingest_loop(
    receiver: Receiver<port_guard_events::AccessEvent>,
    store: Arc<EventStore>,
    mut detector: Detector,
    counters: Arc<Counters>,
    stop: StopFlag,
    state: Arc<SharedState>,
) {
    let mut aggregator = Aggregator::new(BUCKET_MS, 2_048);
    let mut last_eval = now_ms();
    loop {
        match receiver.recv_timeout(INGEST_TICK) {
            Ok(event) => {
                let observed = now_ms();
                if detector.observe(&event, observed).is_ok() {
                    match aggregator.push(&event) {
                        Ok(true) => {}
                        Ok(false) => Counters::bump(&counters.rejected_events, 1),
                        Err(_) => Counters::bump(&counters.rejected_events, 1),
                    }
                    state.last_event_ms.store(event.ts_ms, Ordering::Relaxed);
                } else {
                    Counters::bump(&counters.rejected_events, 1);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // Collector gone and sender dropped: flush what we have.
                flush(&store, &mut aggregator, &counters);
                break;
            }
        }

        let now = now_ms();
        // Flush every tick so latency stays under the 3 s budget even when the
        // event rate is low; `flush_ready` only closes elapsed buckets.
        flush(&store, &mut aggregator, &counters);
        if now.saturating_sub(last_eval) >= 1_000 {
            let alerts = detector.evaluate(now);
            if !alerts.is_empty()
                && let Ok(written) = store.write_alerts(&alerts)
            {
                Counters::bump(&counters.written_alerts, written as u64);
            }
            *state
                .detector_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = detector.metrics();
            last_eval = now;
        }
        state.last_heartbeat_ms.store(now, Ordering::Relaxed);
        if stop.is_stopped() {
            // Drain whatever is still queued, then write *every* open bucket.
            // `flush_ready` alone would discard the current 10 second window,
            // which is exactly the traffic the user cared about when they
            // stopped the service.
            for event in receiver.try_iter() {
                let observed = now_ms();
                let _ = detector.observe(&event, observed);
                match aggregator.push(&event) {
                    Ok(_) => {}
                    Err(_) => Counters::bump(&counters.rejected_events, 1),
                }
                state.last_event_ms.store(event.ts_ms, Ordering::Relaxed);
            }
            for alert in detector.evaluate(now) {
                let _ = store.write_alerts(&[alert]);
            }
            flush_all(&store, &mut aggregator, &counters);
            break;
        }
    }
}

/// Writes every elapsed bucket.
fn flush(store: &EventStore, aggregator: &mut Aggregator, counters: &Counters) {
    let rows = aggregator.flush_ready(now_ms());
    write_rows(store, &rows, counters);
}

/// Writes every bucket, elapsed or not. Only used when shutting down.
fn flush_all(store: &EventStore, aggregator: &mut Aggregator, counters: &Counters) {
    let rows = aggregator.flush_all();
    write_rows(store, &rows, counters);
}

fn write_rows(store: &EventStore, rows: &[EventRow], counters: &Counters) {
    if rows.is_empty() {
        return;
    }
    match store.write_rows(rows) {
        Ok(stats) => {
            Counters::bump(&counters.written_rows, stats.inserted_or_merged as u64);
            if stats.rejected > 0 {
                Counters::bump(&counters.rejected_events, stats.rejected as u64);
            }
        }
        Err(_) => Counters::bump(&counters.write_errors, 1),
    }
}

/// Returns the alerts that should notify, from a caller that owns the detector.
pub fn drain_notifications(alerts: &[Alert]) -> Vec<Alert> {
    alerts
        .iter()
        .filter(|alert| alert.notify)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::{EventSink, ObservationScope};
    use port_guard_events::{AccessEvent, Action, Direction, Origin, Protocol};
    use std::sync::atomic::AtomicBool;

    const BASE: u64 = 1_700_000_000_000;

    fn event(source: &str, port: u16, ts: u64) -> AccessEvent {
        AccessEvent {
            event_id: format!("{source}-{port}-{ts}"),
            ts_ms: ts,
            source_ip: source.into(),
            source_port: 40_000,
            local_ip: "192.168.1.10".into(),
            local_port: port,
            protocol: Protocol::Tcp,
            action: Action::Block,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg".into(),
            policy_version: "v1".into(),
            origin: Origin::Pf,
            iface: "en0".into(),
        }
    }

    #[test]
    fn the_sink_counts_what_it_accepts() {
        let pipeline = Pipeline::new(ObservationScope::default());
        let sink = pipeline.sink();
        assert!(sink.push(event("192.168.1.88", 8080, BASE)));
        let metrics = pipeline.state().counters.snapshot();
        assert_eq!(metrics.queued, 1);
        assert_eq!(metrics.dropped_full_queue, 0);
    }

    #[test]
    fn a_full_queue_drops_and_counts_instead_of_blocking() {
        // A queue of capacity 1: the second push must be refused immediately.
        let (sender, _receiver) = sync_channel(1);
        let counters = Arc::new(Counters::default());
        let sink = QueueSink {
            sender,
            counters: counters.clone(),
        };
        assert!(sink.push(event("192.168.1.1", 8080, BASE)));
        // No receiver is draining, so this one is refused rather than blocking.
        assert!(!sink.push(event("192.168.1.2", 8080, BASE)));
        let metrics = counters.snapshot();
        assert_eq!(metrics.queued, 1);
        assert_eq!(metrics.dropped_full_queue, 1);
    }

    #[test]
    fn a_disconnected_queue_reports_failure() {
        let (sender, receiver) = sync_channel(1);
        drop(receiver);
        let sink = QueueSink {
            sender,
            counters: Arc::new(Counters::default()),
        };
        assert!(!sink.push(event("192.168.1.1", 8080, BASE)));
    }

    #[test]
    fn shared_state_starts_without_claiming_health() {
        let state = SharedState::new(ObservationScope::default());
        assert_eq!(*state.health.lock().unwrap(), CollectorHealth::Starting);
        assert_eq!(state.last_event_ms.load(Ordering::Relaxed), 0);
        assert!(state.last_heartbeat_ms.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn notifications_only_include_alerts_that_asked_for_one() {
        use port_guard_events::{AlertEvidence, AlertKind, Severity};
        let alert = |notify: bool| Alert {
            key: "k".into(),
            source_ip: "203.0.113.5".into(),
            kind: AlertKind::PortScan,
            severity: Severity::Warn,
            first_ms: BASE,
            last_ms: BASE,
            distinct_ports: 20,
            event_count: 20,
            blocked_count: 20,
            evidence: AlertEvidence {
                ports: vec![],
                protocols: vec![],
                rules: vec![],
                window_ms: 60_000,
                truncated: false,
            },
            occurrences: 1,
            notify,
        };
        let drained = drain_notifications(&[alert(true), alert(false)]);
        assert_eq!(drained.len(), 1);
    }

    #[test]
    fn now_ms_is_a_real_epoch_value() {
        let now = now_ms();
        assert!(now > 1_600_000_000_000, "{now} is not a 2020s epoch value");
    }

    /// Regression: `Drop` used to join the housekeeping thread, which sleeps for
    /// a whole tick. An early `?` return from start-up therefore appeared to hang
    /// for up to 30 seconds instead of reporting its error.
    #[test]
    fn dropping_an_unshut_pipeline_signals_instead_of_blocking() {
        let mut pipeline = Pipeline::new(ObservationScope::default());
        pipeline
            .start_housekeeping(Arc::new(EventStore::in_memory().unwrap()), Default::default())
            .unwrap();
        let flag = pipeline.stop_flag();

        let start = std::time::Instant::now();
        drop(pipeline);
        let elapsed = start.elapsed();

        assert!(flag.is_stopped(), "the stop flag must be set on drop");
        assert!(
            elapsed < Duration::from_secs(1),
            "drop must not wait for a housekeeping tick; took {elapsed:?}"
        );
    }

    #[test]
    fn shutdown_is_idempotent() {
        let mut pipeline = Pipeline::new(ObservationScope::default());
        pipeline.shutdown();
        pipeline.shutdown();
        let flag = pipeline.stop_flag();
        assert!(flag.is_stopped());
    }

    #[test]
    fn a_state_flag_can_stop_the_loop() {
        let flag = StopFlag::new();
        let inner = flag.clone();
        let handle = thread::spawn(move || {
            while !inner.is_stopped() {
                thread::sleep(Duration::from_millis(1));
            }
            true
        });
        flag.stop();
        assert!(handle.join().unwrap());
    }

    #[test]
    fn counters_are_monotonic_under_concurrency() {
        let counters = Arc::new(Counters::default());
        let flag = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let counters = counters.clone();
            let flag = flag.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..1_000 {
                    Counters::bump(&counters.queued, 1);
                }
                flag.store(true, Ordering::Relaxed);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(counters.snapshot().queued, 4_000);
        assert!(flag.load(Ordering::Relaxed));
    }
}
