//! Write-side aggregation.
//!
//! A port scan produces one event per attempted port, often with a different
//! ephemeral source port each time. Writing those one-by-one would make the
//! database grow with the attack rate instead of with the number of distinct
//! questions the user can ask. Events are therefore merged into fixed-width
//! buckets keyed by `(bucket, source, local, port, protocol, action,
//! direction, rule)` and written with `ON CONFLICT ... DO UPDATE`.
//!
//! The remote source port is deliberately absent from the key; it is kept only
//! as a sample. Cardinality inside a bucket is capped so that spoofed-source
//! floods cannot blow up memory or the write batch.

use crate::model::{AccessEvent, Action, Direction, EventRow, OTHER_SOURCE, Origin, Protocol};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};

pub const DEFAULT_BUCKET_MS: u64 = 10_000;
pub const DEFAULT_MAX_KEYS_PER_BUCKET: usize = 2048;
const MAX_BUCKET_MS: u64 = 60_000;
const MAX_KEYS_CEILING: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct RowKey {
    source_ip: String,
    local_ip: String,
    local_port: u16,
    protocol: Protocol,
    action: Action,
    direction: Direction,
    rule_id: String,
}

#[derive(Clone, Debug)]
struct RowState {
    first_ms: u64,
    last_ms: u64,
    count: u64,
    sample_source_port: u16,
    rule_label: String,
    policy_version: String,
    origin: Origin,
    iface: String,
}

impl RowState {
    fn new(event: &AccessEvent) -> Self {
        Self {
            first_ms: event.ts_ms,
            last_ms: event.ts_ms,
            count: 1,
            sample_source_port: event.source_port,
            rule_label: event.rule_label.clone(),
            policy_version: event.policy_version.clone(),
            origin: event.origin,
            iface: event.iface.clone(),
        }
    }

    fn merge(&mut self, event: &AccessEvent) {
        self.first_ms = self.first_ms.min(event.ts_ms);
        self.last_ms = self.last_ms.max(event.ts_ms);
        self.count = self.count.saturating_add(1);
    }

    fn into_row(self, bucket_ms: u64, key: RowKey, truncated: bool) -> EventRow {
        EventRow {
            bucket_ms,
            source_ip: key.source_ip,
            local_ip: key.local_ip,
            local_port: key.local_port,
            protocol: key.protocol,
            action: key.action,
            direction: key.direction,
            rule_id: key.rule_id,
            rule_label: self.rule_label,
            policy_version: self.policy_version,
            origin: self.origin,
            first_ms: self.first_ms,
            last_ms: self.last_ms,
            count: self.count,
            sample_source_port: self.sample_source_port,
            iface: self.iface,
            truncated,
        }
    }
}

#[derive(Debug, Default)]
struct Bucket {
    rows: HashMap<RowKey, RowState>,
    overflow: HashMap<RowKey, RowState>,
}

impl Bucket {
    fn into_rows(self, bucket_ms: u64) -> Vec<EventRow> {
        let mut rows = Vec::with_capacity(self.rows.len() + self.overflow.len());
        rows.extend(
            self.rows
                .into_iter()
                .map(|(key, state)| state.into_row(bucket_ms, key, false)),
        );
        rows.extend(
            self.overflow
                .into_iter()
                .map(|(key, state)| state.into_row(bucket_ms, key, true)),
        );
        rows.sort_by(|a, b| {
            (
                a.action,
                a.direction,
                a.source_ip.as_str(),
                a.local_port,
                a.protocol,
                a.rule_id.as_str(),
            )
                .cmp(&(
                    b.action,
                    b.direction,
                    b.source_ip.as_str(),
                    b.local_port,
                    b.protocol,
                    b.rule_id.as_str(),
                ))
        });
        rows
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AggregatorMetrics {
    /// Buckets that are still accumulating.
    pub open_buckets: usize,
    /// Distinct aggregation keys currently held in memory.
    pub open_keys: usize,
    /// Keys that were folded into `_other` because the bucket was full.
    pub overflow_keys: usize,
    /// Events dropped because even the overflow map was full.
    pub dropped_events: u64,
    /// Events that arrived for a bucket that had already been emitted.
    pub late_events: u64,
    /// Events accepted for aggregation.
    pub total_events: u64,
    pub truncated_buckets: u64,
}

/// Aggregates events into buckets and hands back rows ready for a batched
/// UPSERT. Callers own the timer: nothing here reads the clock.
pub struct Aggregator {
    width_ms: u64,
    max_keys: usize,
    open: BTreeMap<u64, Bucket>,
    truncated_buckets: std::collections::HashSet<u64>,
    truncated_buckets_total: u64,
    last_closed_ms: Option<u64>,
    late_events: u64,
    dropped_events: u64,
    total_events: u64,
}

impl Default for Aggregator {
    fn default() -> Self {
        Self::new(DEFAULT_BUCKET_MS, DEFAULT_MAX_KEYS_PER_BUCKET)
    }
}

impl Aggregator {
    pub fn new(width_ms: u64, max_keys_per_bucket: usize) -> Self {
        Self {
            width_ms: width_ms.clamp(1_000, MAX_BUCKET_MS),
            max_keys: max_keys_per_bucket.clamp(1, MAX_KEYS_CEILING),
            open: BTreeMap::new(),
            truncated_buckets: std::collections::HashSet::new(),
            truncated_buckets_total: 0,
            last_closed_ms: None,
            late_events: 0,
            dropped_events: 0,
            total_events: 0,
        }
    }

    pub fn width_ms(&self) -> u64 {
        self.width_ms
    }

    /// Merges one event; `Ok(false)` means only that the bucket was already
    /// at its cardinality limit and the event went into the `_other` row.
    ///
    /// A *late* event — one whose bucket was already written — re-opens that
    /// bucket and is counted in [`AggregatorMetrics::late_events`]. Dropping it
    /// would mean an event the firewall decided on is missing from the log with
    /// nothing but a counter to show for it.
    pub fn push(&mut self, event: &AccessEvent) -> Result<bool> {
        event.validate()?;
        let bucket_ms = event.ts_ms - event.ts_ms % self.width_ms;
        let late = self
            .last_closed_ms
            .is_some_and(|last| bucket_ms <= last);
        if late {
            self.late_events = self.late_events.saturating_add(1);
            // Re-open the closed bucket. The row key is stable, so the upsert
            // adds to what is already stored instead of overwriting it.
            if let Some(last) = self.last_closed_ms {
                self.last_closed_ms = Some(last.min(bucket_ms));
            }
        }
        self.total_events = self.total_events.saturating_add(1);
        let max_keys = self.max_keys;
        let bucket = self.open.entry(bucket_ms).or_default();
        let key = RowKey {
            source_ip: event.source_ip.clone(),
            local_ip: event.local_ip.clone(),
            local_port: event.local_port,
            protocol: event.protocol,
            action: event.action,
            direction: event.direction,
            rule_id: event.rule_id.clone(),
        };
        if let Some(state) = bucket.rows.get_mut(&key) {
            state.merge(event);
            return Ok(true);
        }
        if bucket.rows.len() < max_keys {
            bucket.rows.insert(key, RowState::new(event));
            return Ok(true);
        }
        // The bucket is full: fold the event into the shared "other source"
        // row so the count is still visible, and mark the bucket truncated.
        if self.truncated_buckets.insert(bucket_ms) {
            self.truncated_buckets_total = self.truncated_buckets_total.saturating_add(1);
        }
        let overflow_key = RowKey {
            source_ip: OTHER_SOURCE.into(),
            ..key
        };
        if let Some(state) = bucket.overflow.get_mut(&overflow_key) {
            state.merge(event);
            return Ok(true);
        }
        if bucket.overflow.len() < max_keys {
            bucket.overflow.insert(overflow_key, RowState::new(event));
            return Ok(true);
        }
        self.dropped_events = self.dropped_events.saturating_add(1);
        Ok(true)
    }

    /// Emits every bucket whose time range has fully elapsed. Buckets are
    /// removed, so a crash between flush and write loses at most one bucket.
    pub fn flush_ready(&mut self, now_ms: u64) -> Vec<EventRow> {
        let limit = now_ms.saturating_sub(self.width_ms);
        let ready: Vec<u64> = self.open.range(..=limit).map(|(start, _)| *start).collect();
        self.close(&ready)
    }

    /// Emits everything, for shutdown or a policy-version boundary.
    pub fn flush_all(&mut self) -> Vec<EventRow> {
        let ready: Vec<u64> = self.open.keys().copied().collect();
        self.close(&ready)
    }

    fn close(&mut self, starts: &[u64]) -> Vec<EventRow> {
        let mut rows = Vec::new();
        for start in starts {
            if let Some(bucket) = self.open.remove(start) {
                rows.extend(bucket.into_rows(*start));
            }
            self.truncated_buckets.remove(start);
            self.last_closed_ms = Some(match self.last_closed_ms {
                Some(previous) => previous.max(*start),
                None => *start,
            });
        }
        rows
    }

    pub fn metrics(&self) -> AggregatorMetrics {
        AggregatorMetrics {
            open_buckets: self.open.len(),
            open_keys: self.open.values().map(|bucket| bucket.rows.len()).sum(),
            overflow_keys: self.open.values().map(|bucket| bucket.overflow.len()).sum(),
            dropped_events: self.dropped_events,
            late_events: self.late_events,
            total_events: self.total_events,
            truncated_buckets: self.truncated_buckets_total,
        }
    }

    /// True when memory is holding more than the caller's budget allows, so
    /// the service can flush early instead of letting a burst accumulate.
    pub fn should_flush_early(&self, key_budget: usize) -> bool {
        let held: usize = self.open.values().map(|bucket| bucket.rows.len()).sum();
        held >= key_budget
    }
}

#[cfg(test)]
fn event(ts_ms: u64, source_ip: &str, source_port: u16, local_port: u16) -> AccessEvent {
    AccessEvent {
        event_id: format!("e{ts_ms}-{source_ip}-{local_port}"),
        ts_ms,
        source_ip: source_ip.into(),
        source_port,
        local_ip: "192.168.1.10".into(),
        local_port,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_same_key_regardless_of_source_port() {
        let mut aggregator = Aggregator::new(DEFAULT_BUCKET_MS, 16);
        for (index, port) in [1000u16, 2000, 3000].into_iter().enumerate() {
            let ts = 1_700_000_000_000 + index as u64 * 100;
            aggregator
                .push(&event(ts, "192.168.1.88", port, 8080))
                .unwrap();
        }
        let rows = aggregator.flush_all();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 3);
        assert_eq!(rows[0].first_ms, 1_700_000_000_000);
        assert_eq!(rows[0].last_ms, 1_700_000_000_200);
        assert!(!rows[0].truncated);
        assert_eq!(aggregator.metrics().total_events, 3);
    }

    #[test]
    fn keeps_different_ports_and_sources_apart() {
        let mut aggregator = Aggregator::new(DEFAULT_BUCKET_MS, 16);
        aggregator
            .push(&event(1_700_000_000_000, "192.168.1.88", 1, 8080))
            .unwrap();
        aggregator
            .push(&event(1_700_000_000_001, "192.168.1.88", 1, 8081))
            .unwrap();
        aggregator
            .push(&event(1_700_000_000_002, "192.168.1.89", 1, 8080))
            .unwrap();
        assert_eq!(aggregator.flush_all().len(), 3);
    }

    #[test]
    fn splits_across_buckets() {
        let mut aggregator = Aggregator::new(10_000, 16);
        aggregator
            .push(&event(1_700_000_005_000, "192.168.1.88", 1, 8080))
            .unwrap();
        aggregator
            .push(&event(1_700_000_015_000, "192.168.1.88", 2, 8080))
            .unwrap();
        let rows = aggregator.flush_all();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].bucket_ms, 1_700_000_000_000);
        assert_eq!(rows[1].bucket_ms, 1_700_000_010_000);
    }

    #[test]
    fn only_closes_elapsed_buckets() {
        let mut aggregator = Aggregator::new(10_000, 16);
        aggregator
            .push(&event(1_700_000_005_000, "192.168.1.88", 1, 8080))
            .unwrap();
        assert!(
            aggregator.flush_ready(1_700_000_009_999).is_empty(),
            "bucket has not elapsed yet"
        );
        assert_eq!(aggregator.flush_ready(1_700_000_010_000).len(), 1);
        assert_eq!(aggregator.metrics().open_buckets, 0);
    }

    #[test]
    fn late_events_are_merged_not_dropped() {
        let mut aggregator = Aggregator::new(10_000, 16);
        aggregator
            .push(&event(1_700_000_005_000, "192.168.1.88", 1, 8080))
            .unwrap();
        assert_eq!(aggregator.flush_ready(1_700_000_020_000).len(), 1);

        // An event for the already-written bucket: it must be counted and kept.
        assert!(
            aggregator
                .push(&event(1_700_000_001_000, "192.168.1.88", 2, 8080))
                .unwrap()
        );
        let metrics = aggregator.metrics();
        assert_eq!(metrics.late_events, 1);
        assert_eq!(metrics.total_events, 2);

        // The re-opened bucket is emitted again so the upsert can add to the row.
        let rows = aggregator.flush_all();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 1);
        assert_eq!(rows[0].bucket_ms, 1_700_000_000_000);
        assert_eq!(rows[0].first_ms, 1_700_000_001_000);
    }

    #[test]
    fn folds_cardinality_overflow_into_a_marked_row() {
        let mut aggregator = Aggregator::new(DEFAULT_BUCKET_MS, 2);
        for index in 0..5 {
            aggregator
                .push(&event(
                    1_700_000_000_000,
                    &format!("192.168.1.{index}"),
                    1,
                    8080,
                ))
                .unwrap();
        }
        let rows = aggregator.flush_all();
        let normal: Vec<_> = rows.iter().filter(|row| !row.truncated).collect();
        let overflow: Vec<_> = rows.iter().filter(|row| row.truncated).collect();
        assert_eq!(normal.len(), 2);
        assert_eq!(overflow.len(), 1);
        assert_eq!(overflow[0].source_ip, OTHER_SOURCE);
        assert_eq!(overflow[0].count, 3);
        assert_eq!(aggregator.metrics().truncated_buckets, 1);
    }

    #[test]
    fn reports_keys_held_so_the_service_can_flush_early() {
        let mut aggregator = Aggregator::new(DEFAULT_BUCKET_MS, 64);
        for index in 0..10 {
            aggregator
                .push(&event(
                    1_700_000_000_000,
                    &format!("192.168.1.{index}"),
                    1,
                    8080,
                ))
                .unwrap();
        }
        assert!(aggregator.should_flush_early(10));
        assert!(!aggregator.should_flush_early(11));
        assert_eq!(aggregator.metrics().open_keys, 10);
    }

    #[test]
    fn rejects_invalid_events() {
        let mut bad = event(1_700_000_000_000, "192.168.1.88", 1, 8080);
        bad.source_ip = "any".into();
        assert!(Aggregator::default().push(&bad).is_err());
    }

    #[test]
    fn output_order_is_deterministic() {
        let mut first = Aggregator::new(DEFAULT_BUCKET_MS, 64);
        let mut second = Aggregator::new(DEFAULT_BUCKET_MS, 64);
        for index in 0..8 {
            let sample = event(
                1_700_000_000_000,
                &format!("192.168.1.{index}"),
                index as u16,
                8080 + index as u16,
            );
            first.push(&sample).unwrap();
            second.push(&sample).unwrap();
        }
        let a: Vec<_> = first.flush_all().into_iter().map(|r| r.source_ip).collect();
        let b: Vec<_> = second
            .flush_all()
            .into_iter()
            .map(|r| r.source_ip)
            .collect();
        assert_eq!(a, b);
        assert_eq!(a, {
            let mut sorted = a.clone();
            sorted.sort();
            sorted
        });
    }
}
