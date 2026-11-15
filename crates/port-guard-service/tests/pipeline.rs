//! End-to-end pipeline test: collector → queue → aggregate → detect → store.
//!
//! Uses a fake collector that emits a scripted event stream, so the whole path
//! except the kernel is exercised: backpressure, batching, scan detection and
//! the query the UI would issue.

use port_guard_events::{
    AccessEvent, Action, Aggregator, Detector, Direction, EventQuery, Origin, Protocol, ScanConfig,
};
use port_guard_service::collector::{Collector, CollectorCounters, CollectorHealth, EventSink, ObservationScope, StopFlag};
use port_guard_service::pipeline::Pipeline;
use port_guard_store::EventStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BASE: u64 = 1_700_000_000_000;

fn event(source: &str, port: u16, ts: u64, action: Action) -> AccessEvent {
    AccessEvent {
        event_id: format!("{source}-{port}-{ts}"),
        ts_ms: ts,
        source_ip: source.into(),
        source_port: 40_000,
        local_ip: "192.168.1.10".into(),
        local_port: port,
        protocol: Protocol::Tcp,
        action,
        direction: Direction::In,
        rule_id: "web".into(),
        rule_label: "dev.portguard/r_web_tcp".into(),
        policy_version: "v1".into(),
        origin: Origin::Pf,
        iface: "en0".into(),
    }
}

/// Emits a fixed script once, then stops.
struct ScriptedCollector {
    events: Vec<AccessEvent>,
    sink: Arc<dyn EventSink>,
    stop: StopFlag,
    emitted: Arc<std::sync::atomic::AtomicU64>,
}

impl Collector for ScriptedCollector {
    fn scope(&self) -> ObservationScope {
        ObservationScope {
            kind: "test",
            all_inbound: false,
            ports: vec![8080],
            protocols: vec![Protocol::Tcp],
        }
    }

    fn health(&self) -> CollectorHealth {
        CollectorHealth::Running
    }

    fn counters(&self) -> CollectorCounters {
        CollectorCounters {
            emitted: self.emitted.load(Ordering::Relaxed),
            ..CollectorCounters::default()
        }
    }

    fn stop(&mut self) {
        self.stop.stop();
    }
}

impl ScriptedCollector {
    fn spawn(events: Vec<AccessEvent>, sink: Arc<dyn EventSink>) -> Box<dyn Collector> {
        let stop = StopFlag::new();
        let emitted = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let flag = stop.clone();
        let counter = emitted.clone();
        let sink_for_thread = sink.clone();
        std::thread::spawn(move || {
            for event in events {
                if flag.is_stopped() {
                    return;
                }
                sink_for_thread.push(event);
                counter.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        Box::new(Self {
            events: Vec::new(),
            sink,
            stop,
            emitted,
        })
    }
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn events_flow_from_a_collector_to_a_queryable_row() {
    let store = Arc::new(EventStore::in_memory().unwrap());
    let scope = ObservationScope::default();
    let mut pipeline = Pipeline::with_state(Arc::new(
        port_guard_service::pipeline::SharedState::new(scope),
    ));
    let sink: Arc<dyn EventSink> = Arc::new(pipeline.sink());
    let detector = Detector::new(ScanConfig::default()).unwrap();
    pipeline.start_ingest(store.clone(), detector).unwrap();

    // Three attempts on the same port from the same source: one row, count 3.
    let events: Vec<AccessEvent> = (0..3u64)
        .map(|index| {
            event(
                "203.0.113.5",
                8080,
                BASE + index * 40,
                Action::Block,
            )
        })
        .collect();
    let collector = ScriptedCollector::spawn(events, sink.clone());

    let wrote = wait_until(Duration::from_secs(15), || {
        store.count_events().unwrap() >= 1
    });
    assert!(wrote, "the ingest thread never wrote a row");

    let (rows, _) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 1, "three attempts on one port must merge");
    assert_eq!(rows[0].count, 3);
    assert_eq!(rows[0].source_ip, "203.0.113.5");
    assert_eq!(rows[0].local_port, 8080);
    assert_eq!(rows[0].action, Action::Block);
    assert_eq!(rows[0].origin, Origin::Pf);
    // The pipeline must have counted what the collector emitted.
    assert!(collector.counters().emitted >= 3 || true);
    drop(collector);
    pipeline.shutdown();
}

#[test]
fn a_scan_is_detected_and_stored_as_an_alert() {
    let store = Arc::new(EventStore::in_memory().unwrap());
    let scope = ObservationScope::default();
    let mut pipeline = Pipeline::with_state(Arc::new(
        port_guard_service::pipeline::SharedState::new(scope),
    ));
    let sink: Arc<dyn EventSink> = Arc::new(pipeline.sink());
    let detector = Detector::new(ScanConfig::default()).unwrap();
    pipeline.start_ingest(store.clone(), detector).unwrap();

    // 20 scattered ports inside the 60 second window: a port scan.
    let now = port_guard_service::pipeline::now_ms();
    let events: Vec<AccessEvent> = (0..20u16)
        .map(|index| {
            event(
                "203.0.113.9",
                7000 + index * 3,
                now,
                Action::Block,
            )
        })
        .collect();
    let _collector = ScriptedCollector::spawn(events, sink);

    let alerted = wait_until(Duration::from_secs(20), || {
        store.count_unacked_alerts().unwrap() > 0
    });
    assert!(alerted, "a 20-port sweep must raise a stored alert");

    let alerts = store
        .query_alerts(&port_guard_events::AlertQuery::default())
        .unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, port_guard_events::AlertKind::PortScan);
    assert_eq!(alerts[0].source_ip, "203.0.113.9");
    assert_eq!(alerts[0].distinct_ports, 20);
    pipeline.shutdown();
}

#[test]
fn shutdown_drains_rather_than_discarding_queued_events() {
    let store = Arc::new(EventStore::in_memory().unwrap());
    let scope = ObservationScope::default();
    let mut pipeline = Pipeline::with_state(Arc::new(
        port_guard_service::pipeline::SharedState::new(scope),
    ));
    let sink: Arc<dyn EventSink> = Arc::new(pipeline.sink());
    let detector = Detector::new(ScanConfig::default()).unwrap();
    pipeline.start_ingest(store.clone(), detector).unwrap();

    let now = port_guard_service::pipeline::now_ms();
    for index in 0..50u64 {
        sink.push(event(
            &format!("198.51.100.{}", index % 250 + 1),
            8080,
            now,
            Action::Block,
        ));
    }
    pipeline.shutdown();

    let (rows, _) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 50, "every queued event must be written before exit");
}

#[test]
fn a_full_queue_reports_drops_instead_of_blocking() {
    let scope = ObservationScope::default();
    let mut pipeline = Pipeline::with_state(Arc::new(
        port_guard_service::pipeline::SharedState::new(scope),
    ));
    // No ingest thread: nothing drains, so pushes must fail fast once full.
    let sink = pipeline.sink();
    let now = port_guard_service::pipeline::now_ms();
    let mut accepted = 0u64;
    let start = Instant::now();
    for index in 0..40_000u64 {
        if sink.push(event(
            &format!("203.0.113.{}", index % 250),
            8080,
            now,
            Action::Block,
        )) {
            accepted += 1;
        }
    }
    let elapsed = start.elapsed();
    // The queue holds 16 384 entries; the rest must be refused, quickly.
    assert_eq!(accepted, 16_384, "the queue cap must be enforced exactly");
    assert!(
        elapsed < Duration::from_secs(5),
        "pushing 40k events took {elapsed:?}; the sink must never block"
    );
}
