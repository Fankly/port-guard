//! Throughput checks for the ingest path.
//!
//! These are assertions, not benchmarks: they fail the build if the hot path
//! regresses by an order of magnitude, which is what matters for a collector
//! that must keep up with a flood without dropping events. They run in debug
//! mode on CI, so the budgets are deliberately loose.
//!
//! The performance targets from the plan (§12.4) are: <5% CPU at 10k
//! events/minute, <3 s event-to-queryable latency. 10k events/minute is under
//! 200 events/second, so the real requirement is "orders of magnitude of
//! headroom", which is what these bounds encode.

use port_guard_events::{
    AccessEvent, Action, Aggregator, Detector, Direction, Origin, Protocol, ScanConfig,
};
use std::time::Instant;

const BASE: u64 = 1_700_000_000_000;

fn event(ts_ms: u64, source: &str, port: u16) -> AccessEvent {
    AccessEvent {
        event_id: format!("{source}-{port}-{ts_ms}"),
        ts_ms,
        source_ip: source.into(),
        source_port: 40_000,
        local_ip: "192.168.1.10".into(),
        local_port: port,
        protocol: Protocol::Tcp,
        action: Action::Block,
        direction: Direction::In,
        rule_id: "web".into(),
        rule_label: "pg:web:tcp:block:in".into(),
        policy_version: "v1".into(),
        origin: Origin::Pf,
        iface: "en0".into(),
    }
}

#[test]
fn aggregation_keeps_up_with_a_sustained_flood() {
    // 200k events, all in one bucket, from 200 distinct sources across 200
    // ports: the worst shape for the key map.
    let events: Vec<AccessEvent> = (0..200_000u32)
        .map(|index| {
            let source = format!("198.51.{}.{}", index % 200 / 256, index % 200 % 256);
            event(
                BASE + u64::from(index % 9_000),
                &source,
                8000 + (index % 200) as u16,
            )
        })
        .collect();

    let start = Instant::now();
    let mut aggregator = Aggregator::new(10_000, 4096);
    for event in &events {
        aggregator.push(event).unwrap();
    }
    let rows = aggregator.flush_all();
    let elapsed = start.elapsed();

    assert!(!rows.is_empty());
    assert_eq!(aggregator.metrics().total_events, 200_000);
    // ~200k events/s would be 1 s; an order of magnitude of headroom is the
    // point of the bound. Debug builds are slow, hence the generous ceiling.
    assert!(
        elapsed.as_secs_f64() < 10.0,
        "aggregation took {elapsed:?} for 200k events"
    );
    assert!(rows.len() <= 200 * 200, "rows must collapse, not explode");
}

#[test]
fn detection_does_not_rescan_the_whole_history() {
    let mut detector = Detector::new(ScanConfig::default()).unwrap();
    // 5k distinct sources, each with a few events, then evaluate repeatedly.
    for index in 0..5_000u32 {
        let source = format!(
            "203.{}.{}.{}",
            index / 65_536 % 256,
            index / 256 % 256,
            index % 256
        );
        detector
            .observe(&event(BASE + u64::from(index), &source, 8080), BASE + 5_000)
            .unwrap();
    }
    let start = Instant::now();
    for tick in 0..10u64 {
        detector.evaluate(BASE + 5_000 + tick);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "ten evaluations over 5k sources took {elapsed:?}"
    );
}

#[test]
fn a_scan_by_one_source_stays_one_row_per_port() {
    // A single source hitting 2 000 ports with 5 attempts each must produce
    // 2 000 rows, not 10 000.
    let mut aggregator = Aggregator::new(10_000, 4096);
    for port_index in 0..2_000u16 {
        for attempt in 0..5u64 {
            aggregator
                .push(&event(
                    BASE + attempt * 100,
                    "203.0.113.99",
                    1024 + port_index,
                ))
                .unwrap();
        }
    }
    let rows = aggregator.flush_all();
    assert_eq!(rows.len(), 2_000);
    assert!(rows.iter().all(|row| row.count == 5));
    assert!(rows.iter().all(|row| !row.truncated));
}
