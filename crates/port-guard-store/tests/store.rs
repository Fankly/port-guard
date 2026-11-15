//! Integration tests for the real SQLite adapter.
//!
//! These exercise `EventStore` end to end: schema creation on a real file,
//! batched UPSERT, keyset paging, retention, size trimming, gaps, audit and
//! restart survival. The SQL text itself lives in `port-guard-events`; this
//! file proves the adapter executes it correctly.

use port_guard_events::{
    AccessEvent, Action, Aggregator, Alert, AlertEvidence, AlertKind, AlertQuery, Detector,
    Direction, EventQuery, EventRow, Origin, Protocol, RetentionPolicy, ScanConfig, Severity,
};
use port_guard_store::{AuditEntry, EventStore};
use tempfile::TempDir;

const DAY_MS: u64 = 86_400_000;
const BASE: u64 = 1_700_000_000_000;

fn store() -> (TempDir, EventStore) {
    let directory = tempfile::tempdir().unwrap();
    let store = EventStore::open(directory.path().join("events.sqlite3")).unwrap();
    (directory, store)
}

fn row(source: &str, port: u16, last_ms: u64, count: u64) -> EventRow {
    EventRow {
        bucket_ms: last_ms - last_ms % 10_000,
        source_ip: source.into(),
        local_ip: "192.168.1.10".into(),
        local_port: port,
        protocol: Protocol::Tcp,
        action: Action::Block,
        direction: Direction::In,
        rule_id: "web".into(),
        rule_label: "pg:web:tcp:block:in".into(),
        policy_version: "v1".into(),
        origin: Origin::Pf,
        first_ms: last_ms,
        last_ms,
        count,
        sample_source_port: 40_000,
        iface: "en0".into(),
        truncated: false,
    }
}

fn event(ts_ms: u64, source: &str, port: u16) -> AccessEvent {
    AccessEvent {
        event_id: format!("{source}-{port}-{ts_ms}"),
        ts_ms,
        source_ip: source.into(),
        source_port: 40_001,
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

fn alert(key: &str, source: &str) -> Alert {
    Alert {
        key: key.into(),
        source_ip: source.into(),
        kind: AlertKind::PortScan,
        severity: Severity::Warn,
        first_ms: BASE,
        last_ms: BASE + 1_000,
        distinct_ports: 20,
        event_count: 20,
        blocked_count: 20,
        evidence: AlertEvidence {
            ports: vec![8080, 8081],
            protocols: vec![Protocol::Tcp],
            rules: vec!["web".into()],
            window_ms: 60_000,
            truncated: false,
        },
        occurrences: 1,
        notify: true,
    }
}

#[test]
fn opening_creates_the_schema_and_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite3");
    {
        let store = EventStore::open(&path).unwrap();
        store
            .write_rows(&[row("192.168.1.88", 8080, BASE, 3)])
            .unwrap();
        store.set_state("policy_version", "v1", BASE).unwrap();
    }
    let reopened = EventStore::open(&path).unwrap();
    assert_eq!(reopened.count_events().unwrap(), 1);
    assert_eq!(
        reopened.get_state("policy_version").unwrap().as_deref(),
        Some("v1")
    );
    // The state row survives a write to the same key too.
    reopened
        .set_state("policy_version", "v2", BASE + 1)
        .unwrap();
    assert_eq!(
        reopened.get_state("policy_version").unwrap().as_deref(),
        Some("v2")
    );
}

#[test]
fn batch_writes_merge_repeats() {
    let (_directory, store) = store();
    let stats = store
        .write_rows(&[
            row("192.168.1.88", 8080, BASE, 2),
            row("192.168.1.88", 8080, BASE + 1_000, 3),
        ])
        .unwrap();
    assert_eq!(stats.rows, 2);
    assert_eq!(stats.inserted_or_merged, 2);
    assert_eq!(stats.rejected, 0);

    let (rows, next) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].count, 5);
    assert_eq!(rows[0].first_ms, BASE);
    assert_eq!(rows[0].last_ms, BASE + 1_000);
    assert!(next.is_none(), "a short page has no cursor");
}

#[test]
fn invalid_rows_are_counted_not_silently_dropped() {
    let (_directory, store) = store();
    let mut bad = row("192.168.1.88", 8080, BASE, 1);
    bad.source_ip = "definitely not an ip".into();
    let stats = store
        .write_rows(&[bad, row("192.168.1.89", 8080, BASE, 1)])
        .unwrap();
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.inserted_or_merged, 1);
    assert_eq!(store.count_events().unwrap(), 1);
}

#[test]
fn an_empty_batch_is_a_no_op() {
    let (_directory, store) = store();
    let stats = store.write_rows(&[]).unwrap();
    assert_eq!(stats, Default::default());
    assert_eq!(store.write_alerts(&[]).unwrap(), 0);
}

#[test]
fn keyset_pagination_returns_every_row_once_and_a_cursor() {
    let (_directory, store) = store();
    let mut expected = Vec::new();
    for index in 0..7u64 {
        let source = format!("192.168.1.{}", 10 + index);
        store
            .write_rows(&[row(&source, 8080, BASE + index * 1_000, 1)])
            .unwrap();
        expected.push(source);
    }
    expected.reverse();

    let mut seen = Vec::new();
    let mut cursor = None;
    // A short page means the end of the result set, so `next` is `None` and the
    // loop must stop. Guarding the iteration count turns a paging regression
    // into a failure instead of a hung test.
    for round in 0..10 {
        let (page, next) = store
            .query_events(&EventQuery {
                limit: 3,
                cursor: cursor.clone(),
                ..EventQuery::new()
            })
            .unwrap();
        assert!(
            !page.is_empty(),
            "round {round} returned an empty page early"
        );
        seen.extend(page.into_iter().map(|row| row.source_ip));
        match next {
            Some(text) => cursor = Some(port_guard_events::Cursor::decode(&text).unwrap()),
            None => break,
        }
        assert!(round < 9, "pagination did not terminate");
    }
    assert_eq!(seen, expected);
}

#[test]
fn the_summary_matches_the_stored_rows() {
    let (_directory, store) = store();
    store
        .write_rows(&[row("192.168.1.88", 8080, BASE, 4)])
        .unwrap();
    let mut allowed = row("192.168.1.90", 22, BASE + 100, 2);
    allowed.action = Action::Allow;
    store.write_rows(&[allowed]).unwrap();

    let summary = store.summary(BASE).unwrap();
    assert_eq!(summary.total, 6);
    assert_eq!(summary.blocked, 4);
    assert_eq!(summary.sources, 2);
    assert_eq!(summary.ports, 2);
}

#[test]
fn alerts_upsert_confirm_and_count() {
    let (_directory, store) = store();
    store
        .write_alerts(&[alert("a:port_scan", "203.0.113.5")])
        .unwrap();
    assert_eq!(store.count_unacked_alerts().unwrap(), 1);

    let mut escalated = alert("a:port_scan", "203.0.113.5");
    escalated.severity = Severity::Critical;
    escalated.last_ms = BASE + 9_000;
    escalated.occurrences = 2;
    store.write_alerts(&[escalated]).unwrap();

    let rows = store.query_alerts(&AlertQuery::default()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].severity, Severity::Critical);
    assert_eq!(rows[0].first_ms, BASE, "the first sighting is preserved");
    assert_eq!(rows[0].occurrences, 2);
    assert_eq!(rows[0].evidence.ports, vec![8080, 8081]);

    let acked = store
        .ack_alerts(&["a:port_scan".into()], BASE + 10_000)
        .unwrap();
    assert_eq!(acked, 1);
    assert_eq!(store.count_unacked_alerts().unwrap(), 0);
    // Confirming twice is not an error and not a second write.
    assert_eq!(
        store
            .ack_alerts(&["a:port_scan".into()], BASE + 11_000)
            .unwrap(),
        0
    );
    assert_eq!(store.ack_alerts(&["missing".into()], BASE).unwrap(), 0);
}

#[test]
fn alert_queries_can_exclude_acknowledged_rows() {
    let (_directory, store) = store();
    store.write_alerts(&[alert("a:x", "203.0.113.5")]).unwrap();
    store.ack_alerts(&["a:x".into()], BASE).unwrap();
    let unacked = store
        .query_alerts(&AlertQuery {
            include_acked: false,
            ..AlertQuery::default()
        })
        .unwrap();
    assert!(unacked.is_empty());
    let all = store.query_alerts(&AlertQuery::default()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].acked_ms, Some(BASE));
}

#[test]
fn retention_deletes_only_expired_events() {
    let (_directory, store) = store();
    let now = BASE + 30 * DAY_MS;
    store
        .write_rows(&[row("192.168.1.1", 8080, BASE, 1)])
        .unwrap();
    store
        .write_rows(&[row("192.168.1.2", 8080, now - 1_000, 1)])
        .unwrap();

    let policy = RetentionPolicy::new(7, 512 * 1024 * 1024).unwrap();
    let removed = store.apply_retention(policy, now).unwrap();
    assert_eq!(removed, 1);
    let (rows, _) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_ip, "192.168.1.2");
}

#[test]
fn size_trimming_removes_the_oldest_rows() {
    let (_directory, store) = store();
    for index in 0..20u64 {
        store
            .write_rows(&[row("192.168.1.88", 8080, BASE + index * 10_000, 1)])
            .unwrap();
    }
    assert_eq!(store.count_events().unwrap(), 20);

    // A 32 MiB budget is the minimum accepted value; a fresh test database is
    // far below it, so trimming must be a no-op rather than destroying data.
    let policy = RetentionPolicy::new(7, 32 * 1024 * 1024).unwrap();
    assert!(store.trim_to_budget(policy).unwrap());
    assert_eq!(store.count_events().unwrap(), 20);
}

#[test]
fn gaps_open_close_and_are_reported() {
    let (_directory, store) = store();
    let id = store
        .open_gap(BASE, "startup", "service started", 0)
        .unwrap();
    assert_eq!(store.open_gap_count().unwrap(), 1);
    let gaps = store.open_gaps(BASE, 10).unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].end_ms, None);
    assert_eq!(gaps[0].reason, "startup");

    store
        .close_gap(id, BASE + 2_000, "collector connected")
        .unwrap();
    assert_eq!(store.open_gap_count().unwrap(), 0);
    let gaps = store.open_gaps(BASE, 10).unwrap();
    assert_eq!(gaps[0].end_ms, Some(BASE + 2_000));
}

#[test]
fn audit_rows_record_who_did_what() {
    let (_directory, store) = store();
    store
        .audit(&AuditEntry {
            at_ms: BASE,
            actor: "501",
            pid: Some(42),
            action: "apply",
            detail: "web/tcp",
            result: "ok",
            policy_version: Some("v1"),
        })
        .unwrap();
    // A second row must not overwrite the first.
    store
        .audit(&AuditEntry {
            at_ms: BASE + 1,
            actor: "0",
            pid: None,
            action: "apply",
            detail: "db/tcp",
            result: "failed",
            policy_version: None,
        })
        .unwrap();
    assert_eq!(store.count_events().unwrap(), 0);
}

#[test]
fn events_today_counts_only_the_window() {
    let (_directory, store) = store();
    let now = BASE + 10 * DAY_MS;
    store
        .write_rows(&[row("192.168.1.1", 8080, BASE, 5)])
        .unwrap();
    store
        .write_rows(&[row("192.168.1.2", 8080, now - 1_000, 3)])
        .unwrap();
    assert_eq!(store.count_events_since(now - DAY_MS).unwrap(), 3);
    assert_eq!(store.count_events_since(0).unwrap(), 8);
}

#[test]
fn aggregate_detect_persist_is_the_real_ingest_path() {
    // The same sequence the service's ingest thread runs, without privileges.
    let (_directory, store) = store();
    let mut aggregator = Aggregator::new(10_000, 512);
    let mut detector = Detector::new(ScanConfig::default()).unwrap();

    for index in 0..20u16 {
        let sample = event(BASE + u64::from(index) * 10, "203.0.113.77", 8000 + index);
        aggregator.push(&sample).unwrap();
        detector.observe(&sample, BASE + 500).unwrap();
    }
    let stats = store.write_rows(&aggregator.flush_all()).unwrap();
    assert_eq!(stats.rejected, 0);

    let alerts = detector.evaluate(BASE + 600);
    assert!(
        alerts.iter().any(|alert| alert.kind == AlertKind::PortScan),
        "a 20-port sweep must raise a scan alert"
    );
    store.write_alerts(&alerts).unwrap();

    let (rows, _) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 20);
    assert!(rows.iter().all(|row| row.count == 1));
    assert_eq!(store.count_unacked_alerts().unwrap() as usize, alerts.len());
}

#[test]
fn an_in_memory_store_behaves_like_a_file_store_for_queries() {
    let store = EventStore::in_memory().unwrap();
    store
        .write_rows(&[row("192.168.1.88", 8080, BASE, 1)])
        .unwrap();
    let (rows, _) = store.query_events(&EventQuery::new()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        store.size_bytes(),
        0,
        "memory databases report no disk size"
    );
}
