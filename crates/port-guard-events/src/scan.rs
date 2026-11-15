//! Heuristic scan detection.
//!
//! Everything here is a heuristic, not an attribution: a crawler, a monitoring
//! probe and a hostile port scan can look identical from the filter layer. The
//! alert therefore carries the numbers that produced it (window, distinct
//! ports, event counts) so the UI can show *why* it fired instead of asserting
//! "attack".
//!
//! Only inbound decisions are counted. Outbound rules do not produce log
//! events for this collector, and counting them would let a busy server flag
//! itself.

use crate::model::{AccessEvent, Action, Direction, Protocol};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;

const MIN_WINDOW_MS: u64 = 1_000;
const MAX_PORTS: u32 = 65_535;
/// Alert state is swept for expiry roughly once a minute at a one-second tick.
const ALERT_SWEEP_TICKS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    PortScan,
    SequentialScan,
    BlockFlood,
    Probe,
}

impl AlertKind {
    pub const ALL: &'static [AlertKind] = &[
        Self::PortScan,
        Self::SequentialScan,
        Self::BlockFlood,
        Self::Probe,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PortScan => "port_scan",
            Self::SequentialScan => "sequential_scan",
            Self::BlockFlood => "block_flood",
            Self::Probe => "probe",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "port_scan" => Ok(Self::PortScan),
            "sequential_scan" => Ok(Self::SequentialScan),
            "block_flood" => Ok(Self::BlockFlood),
            "probe" => Ok(Self::Probe),
            other => anyhow::bail!("未知的告警类型: {other}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "info" => Ok(Self::Info),
            "warn" => Ok(Self::Warn),
            "critical" => Ok(Self::Critical),
            other => anyhow::bail!("未知的严重度: {other}"),
        }
    }
}

/// Thresholds. All of them are configuration, none are compiled into the
/// detection code, because the right numbers depend on the user's network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanConfig {
    pub port_scan_ports: u32,
    pub port_scan_window_ms: u64,
    pub port_scan_critical_ports: u32,
    pub sequential_ports: u32,
    pub sequential_window_ms: u64,
    pub block_flood_count: u64,
    pub block_flood_window_ms: u64,
    pub block_flood_critical_count: u64,
    pub probe_ports: u32,
    pub probe_window_ms: u64,
    pub suppression_ms: u64,
    pub max_sources: usize,
    pub max_events_per_source: usize,
    pub alert_retention_ms: u64,
    pub max_alert_states: usize,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            port_scan_ports: 15,
            port_scan_window_ms: 60_000,
            port_scan_critical_ports: 50,
            sequential_ports: 20,
            sequential_window_ms: 120_000,
            block_flood_count: 300,
            block_flood_window_ms: 10_000,
            block_flood_critical_count: 2_000,
            probe_ports: 10,
            probe_window_ms: 300_000,
            suppression_ms: 300_000,
            max_sources: 20_000,
            max_events_per_source: 4_096,
            alert_retention_ms: 24 * 3_600_000,
            max_alert_states: 10_000,
        }
    }
}

impl ScanConfig {
    pub fn validate(&self) -> Result<()> {
        for (name, ports) in [
            ("port_scan_ports", self.port_scan_ports),
            ("port_scan_critical_ports", self.port_scan_critical_ports),
            ("sequential_ports", self.sequential_ports),
            ("probe_ports", self.probe_ports),
        ] {
            ensure!(
                (1..=MAX_PORTS).contains(&ports),
                "{name} 必须在 1..={MAX_PORTS} 之间"
            );
        }
        ensure!(
            self.port_scan_critical_ports >= self.port_scan_ports,
            "port_scan_critical_ports 不能小于 port_scan_ports"
        );
        for (name, window) in [
            ("port_scan_window_ms", self.port_scan_window_ms),
            ("sequential_window_ms", self.sequential_window_ms),
            ("block_flood_window_ms", self.block_flood_window_ms),
            ("probe_window_ms", self.probe_window_ms),
        ] {
            ensure!(
                window >= MIN_WINDOW_MS,
                "{name} 不能小于 {MIN_WINDOW_MS} 毫秒"
            );
        }
        ensure!(self.block_flood_count > 0, "block_flood_count 必须大于 0");
        ensure!(
            self.block_flood_critical_count >= self.block_flood_count,
            "block_flood_critical_count 不能小于 block_flood_count"
        );
        ensure!(
            self.max_sources > 0 && self.max_sources <= 1_000_000,
            "max_sources 必须在 1..=1000000 之间"
        );
        ensure!(
            self.max_events_per_source >= 16 && self.max_events_per_source <= 65_536,
            "max_events_per_source 必须在 16..=65536 之间"
        );
        ensure!(self.max_alert_states > 0, "max_alert_states 必须大于 0");
        Ok(())
    }

    pub fn max_window_ms(&self) -> u64 {
        self.port_scan_window_ms
            .max(self.sequential_window_ms)
            .max(self.block_flood_window_ms)
            .max(self.probe_window_ms)
    }
}

#[derive(Clone, Debug)]
struct Sample {
    ts_ms: u64,
    port: u16,
    protocol: Protocol,
    action: Action,
    rule_id: Arc<str>,
}

#[derive(Default)]
struct Window {
    samples: VecDeque<Sample>,
    last_ms: u64,
    dropped: u64,
}

impl Window {
    /// Drops samples outside the widest detection window and returns the rest.
    /// `retain` rather than `pop_front` because collectors may deliver slightly
    /// out-of-order timestamps.
    fn snapshot(&mut self, now_ms: u64, horizon_ms: u64) -> Vec<Sample> {
        let cutoff = now_ms.saturating_sub(horizon_ms);
        self.samples.retain(|sample| sample.ts_ms >= cutoff);
        self.samples.iter().cloned().collect()
    }

    fn push(&mut self, sample: Sample, cap: usize) {
        if self.samples.len() >= cap {
            self.samples.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.last_ms = self.last_ms.max(sample.ts_ms);
        self.samples.push_back(sample);
    }
}

#[derive(Default)]
struct Stats {
    total: u64,
    blocked: u64,
    ports: BTreeSet<u16>,
    block_ports: BTreeSet<u16>,
    allow_ports: BTreeSet<u16>,
    protocols: BTreeSet<Protocol>,
    rules: BTreeSet<String>,
    first_ms: u64,
    last_ms: u64,
}

impl Stats {
    fn collect(samples: &[Sample], from_ms: u64) -> Self {
        let mut stats = Self {
            first_ms: u64::MAX,
            ..Default::default()
        };
        for sample in samples.iter().filter(|sample| sample.ts_ms >= from_ms) {
            stats.total = stats.total.saturating_add(1);
            stats.ports.insert(sample.port);
            stats.protocols.insert(sample.protocol);
            stats.rules.insert(sample.rule_id.to_string());
            stats.first_ms = stats.first_ms.min(sample.ts_ms);
            stats.last_ms = stats.last_ms.max(sample.ts_ms);
            match sample.action {
                Action::Block => {
                    stats.blocked = stats.blocked.saturating_add(1);
                    stats.block_ports.insert(sample.port);
                }
                Action::Allow => {
                    stats.allow_ports.insert(sample.port);
                }
            }
        }
        if stats.total == 0 {
            stats.first_ms = 0;
        }
        stats
    }

    fn mixed_ports(&self) -> usize {
        self.block_ports.intersection(&self.allow_ports).count()
    }
}

/// Longest ascending run where each step grows by one or two ports. A scan
/// that walks `8020, 8021, 8022...` and one that skips every other port both
/// match; a random set of 20 ports does not.
fn longest_sequential_run(ports: &BTreeSet<u16>) -> u32 {
    let mut best = 0;
    let mut run = 0;
    let mut previous: Option<u16> = None;
    for &port in ports {
        match previous {
            Some(prev) if port > prev && port - prev <= 2 => run += 1,
            _ => run = 1,
        }
        best = best.max(run);
        previous = Some(port);
    }
    best
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertEvidence {
    /// Distinct ports, capped so a 50 000-port scan cannot make the row huge.
    pub ports: Vec<u16>,
    pub protocols: Vec<Protocol>,
    pub rules: Vec<String>,
    pub window_ms: u64,
    /// True when the per-source sample buffer dropped events.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    /// Dedupe key: source address plus kind. Stable across evaluations.
    pub key: String,
    pub source_ip: String,
    pub kind: AlertKind,
    pub severity: Severity,
    pub first_ms: u64,
    pub last_ms: u64,
    pub distinct_ports: u32,
    pub event_count: u64,
    pub blocked_count: u64,
    pub evidence: AlertEvidence,
    pub occurrences: u32,
    /// False for periodic refreshes that only update the stored row. The UI
    /// must notify on `true` only, or a long scan becomes a notification storm.
    pub notify: bool,
}

struct AlertState {
    severity: Severity,
    last_emit_ms: u64,
    last_seen_ms: u64,
    occurrences: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetectorMetrics {
    pub tracked_sources: usize,
    pub pending_evaluations: usize,
    pub tracked_alerts: usize,
    pub evicted_sources: u64,
    pub truncated_sources: u64,
}

pub struct Detector {
    config: ScanConfig,
    sources: HashMap<IpAddr, Window>,
    order: BTreeMap<(u64, IpAddr), ()>,
    dirty: BTreeSet<IpAddr>,
    alerts: HashMap<String, AlertState>,
    eval_ticks: u64,
    evicted_sources: u64,
    truncated_sources: u64,
}

impl Detector {
    pub fn new(config: ScanConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            sources: HashMap::new(),
            order: BTreeMap::new(),
            dirty: BTreeSet::new(),
            alerts: HashMap::new(),
            eval_ticks: 0,
            evicted_sources: 0,
            truncated_sources: 0,
        })
    }

    pub fn config(&self) -> &ScanConfig {
        &self.config
    }

    /// Records one decision. Cheap: no detection runs here, so a 100 000
    /// event/s flood costs a deque push per event rather than a full analysis.
    pub fn observe(&mut self, event: &AccessEvent, _now_ms: u64) -> Result<()> {
        if event.direction != Direction::In {
            return Ok(());
        }
        let ip: IpAddr = match event.source_ip.parse() {
            Ok(ip) => ip,
            Err(_) => return Ok(()),
        };
        let cap = self.config.max_events_per_source;
        let sample = Sample {
            ts_ms: event.ts_ms,
            port: event.local_port,
            protocol: event.protocol,
            action: event.action,
            rule_id: Arc::from(event.rule_id.as_str()),
        };

        let previous_last = self.sources.get(&ip).map(|window| window.last_ms);
        if previous_last.is_none() && self.sources.len() >= self.config.max_sources {
            self.evict_oldest_source();
        }
        if let Some(previous) = previous_last {
            // Keep the LRU index pointing at the newest timestamp per source.
            self.order.remove(&(previous, ip));
        }
        let window = self.sources.entry(ip).or_default();
        let was_full = window.samples.len() >= cap;
        window.push(sample, cap);
        let last = window.last_ms;
        self.order.insert((last, ip), ());
        if was_full {
            self.truncated_sources = self.truncated_sources.saturating_add(1);
        }
        self.dirty.insert(ip);
        Ok(())
    }

    /// Runs detection for every source that received events since the last
    /// call, plus housekeeping. Returns only alerts that should be written;
    /// suppressed repeats are folded into the stored occurrences.
    pub fn evaluate(&mut self, now_ms: u64) -> Vec<Alert> {
        let dirty: Vec<IpAddr> = std::mem::take(&mut self.dirty).into_iter().collect();
        let mut out = Vec::new();
        for ip in dirty {
            let Some(window) = self.sources.get_mut(&ip) else {
                continue;
            };
            let samples = window.snapshot(now_ms, self.config.max_window_ms());
            let truncated = window.dropped > 0;
            if samples.is_empty() {
                continue;
            }
            let candidates = self.classify(ip, &samples, now_ms, truncated);
            for alert in candidates {
                self.consider(alert, now_ms, &mut out);
            }
        }
        self.prune(now_ms);
        out.sort_by(|a, b| {
            (a.source_ip.as_str(), a.kind, a.key.as_str()).cmp(&(
                b.source_ip.as_str(),
                b.kind,
                b.key.as_str(),
            ))
        });
        out
    }

    fn classify(&self, ip: IpAddr, samples: &[Sample], now_ms: u64, truncated: bool) -> Vec<Alert> {
        let config = &self.config;
        let mut out = Vec::new();
        let source_ip = ip.to_string();

        let scan = Stats::collect(samples, now_ms.saturating_sub(config.port_scan_window_ms));
        if scan.block_ports.len() as u32 >= config.port_scan_ports
            && scan.blocked >= u64::from(config.port_scan_ports)
        {
            let severity = if scan.block_ports.len() as u32 >= config.port_scan_critical_ports {
                Severity::Critical
            } else {
                Severity::Warn
            };
            out.push(self.build(
                &source_ip,
                AlertKind::PortScan,
                severity,
                config.port_scan_window_ms,
                &scan,
                truncated,
            ));
        }

        let sequential =
            Stats::collect(samples, now_ms.saturating_sub(config.sequential_window_ms));
        if longest_sequential_run(&sequential.ports) >= config.sequential_ports {
            out.push(self.build(
                &source_ip,
                AlertKind::SequentialScan,
                Severity::Critical,
                config.sequential_window_ms,
                &sequential,
                truncated,
            ));
        }

        let flood = Stats::collect(samples, now_ms.saturating_sub(config.block_flood_window_ms));
        if flood.blocked >= config.block_flood_count {
            let severity = if flood.blocked >= config.block_flood_critical_count {
                Severity::Critical
            } else {
                Severity::Warn
            };
            out.push(self.build(
                &source_ip,
                AlertKind::BlockFlood,
                severity,
                config.block_flood_window_ms,
                &flood,
                truncated,
            ));
        }

        let probe = Stats::collect(samples, now_ms.saturating_sub(config.probe_window_ms));
        if probe.mixed_ports() >= config.probe_ports as usize {
            out.push(self.build(
                &source_ip,
                AlertKind::Probe,
                Severity::Info,
                config.probe_window_ms,
                &probe,
                truncated,
            ));
        }

        out
    }

    fn build(
        &self,
        source_ip: &str,
        kind: AlertKind,
        severity: Severity,
        window_ms: u64,
        stats: &Stats,
        truncated: bool,
    ) -> Alert {
        Alert {
            key: format!("{source_ip}:{}", kind.as_str()),
            source_ip: source_ip.to_owned(),
            kind,
            severity,
            first_ms: stats.first_ms,
            last_ms: stats.last_ms,
            distinct_ports: u32::try_from(stats.ports.len()).unwrap_or(u32::MAX),
            event_count: stats.total,
            blocked_count: stats.blocked,
            evidence: AlertEvidence {
                ports: stats.ports.iter().copied().take(64).collect(),
                protocols: stats.protocols.iter().copied().collect(),
                rules: stats.rules.iter().take(8).cloned().collect(),
                window_ms,
                truncated,
            },
            occurrences: 1,
            notify: false,
        }
    }

    fn consider(&mut self, alert: Alert, now_ms: u64, out: &mut Vec<Alert>) {
        if !self.alerts.contains_key(&alert.key) {
            let mut fresh = alert;
            fresh.notify = true;
            fresh.occurrences = 1;
            self.alerts.insert(
                fresh.key.clone(),
                AlertState {
                    severity: fresh.severity,
                    last_emit_ms: now_ms,
                    last_seen_ms: now_ms,
                    occurrences: 1,
                },
            );
            out.push(fresh);
            return;
        }
        let suppression = self.config.suppression_ms;
        let state = self.alerts.get_mut(&alert.key).expect("告警状态刚检查过");
        state.last_seen_ms = now_ms;
        let escalated = alert.severity > state.severity;
        let refresh_due = now_ms.saturating_sub(state.last_emit_ms) >= suppression;
        if !escalated && !refresh_due {
            return;
        }
        state.severity = state.severity.max(alert.severity);
        state.last_emit_ms = now_ms;
        state.occurrences = state.occurrences.saturating_add(1);
        let mut next = alert;
        next.severity = state.severity;
        next.notify = escalated;
        next.occurrences = state.occurrences;
        out.push(next);
    }

    fn prune(&mut self, now_ms: u64) {
        // Forget sources that have been quiet for longer than any window.
        let horizon = now_ms.saturating_sub(self.config.max_window_ms());
        let stale: Vec<(u64, IpAddr)> = self
            .order
            .range(..(horizon, IpAddr::from([0u8; 4])))
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            self.order.remove(&key);
            self.sources.remove(&key.1);
            self.dirty.remove(&key.1);
        }

        // Expiring alert state is a full sweep, so it runs about once a minute
        // instead of on every evaluation tick.
        self.eval_ticks = self.eval_ticks.wrapping_add(1);
        if self.eval_ticks.is_multiple_of(ALERT_SWEEP_TICKS)
            || self.alerts.len() > self.config.max_alert_states
        {
            let cutoff = now_ms.saturating_sub(self.config.alert_retention_ms);
            let expired: Vec<String> = self
                .alerts
                .iter()
                .filter(|(_, state)| state.last_seen_ms < cutoff)
                .map(|(key, _)| key.clone())
                .collect();
            for key in expired {
                self.alerts.remove(&key);
            }
        }
        if self.alerts.len() > self.config.max_alert_states {
            // Still too many: drop the least recently seen entries.
            let mut entries: Vec<(u64, String)> = self
                .alerts
                .iter()
                .map(|(key, state)| (state.last_seen_ms, key.clone()))
                .collect();
            entries.sort();
            let excess = self.alerts.len() - self.config.max_alert_states;
            for (_, key) in entries.into_iter().take(excess) {
                self.alerts.remove(&key);
            }
        }
    }

    fn evict_oldest_source(&mut self) {
        let Some((key, _)) = self.order.first_key_value().map(|(k, v)| (*k, *v)) else {
            return;
        };
        self.order.remove(&key);
        self.sources.remove(&key.1);
        self.dirty.remove(&key.1);
        self.evicted_sources = self.evicted_sources.saturating_add(1);
    }

    pub fn metrics(&self) -> DetectorMetrics {
        DetectorMetrics {
            tracked_sources: self.sources.len(),
            pending_evaluations: self.dirty.len(),
            tracked_alerts: self.alerts.len(),
            evicted_sources: self.evicted_sources,
            truncated_sources: self.truncated_sources,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Origin;

    const T0: u64 = 1_700_000_000_000;

    fn event(ts_ms: u64, source_ip: &str, port: u16, action: Action) -> AccessEvent {
        AccessEvent {
            event_id: format!("{source_ip}-{port}-{ts_ms}"),
            ts_ms,
            source_ip: source_ip.into(),
            source_port: 40000,
            local_ip: "192.168.1.10".into(),
            local_port: port,
            protocol: Protocol::Tcp,
            action,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg:web:tcp:block:in".into(),
            policy_version: "v1".into(),
            origin: Origin::Pf,
            iface: "en0".into(),
        }
    }

    fn detector() -> Detector {
        Detector::new(ScanConfig::default()).unwrap()
    }

    fn kinds(alerts: &[Alert]) -> Vec<(&'static str, Severity)> {
        alerts
            .iter()
            .map(|alert| (alert.kind.as_str(), alert.severity))
            .collect()
    }

    #[test]
    fn benign_traffic_does_not_alert() {
        let mut detector = detector();
        for index in 0..20 {
            detector
                .observe(
                    &event(T0 + index * 1_000, "192.168.1.10", 8080, Action::Allow),
                    T0 + 19_000,
                )
                .unwrap();
        }
        assert!(detector.evaluate(T0 + 20_000).is_empty());
    }

    #[test]
    fn fifteen_blocked_ports_is_a_warning_scan() {
        let mut detector = detector();
        for index in 0..15 {
            detector
                .observe(
                    &event(
                        T0 + index * 100,
                        "203.0.113.5",
                        8000 + index as u16,
                        Action::Block,
                    ),
                    T0 + 1_400,
                )
                .unwrap();
        }
        let alerts = detector.evaluate(T0 + 1_500);
        assert_eq!(kinds(&alerts), vec![("port_scan", Severity::Warn)]);
        assert_eq!(alerts[0].distinct_ports, 15);
        assert_eq!(alerts[0].blocked_count, 15);
        assert!(alerts[0].notify);
        assert_eq!(alerts[0].evidence.window_ms, 60_000);
    }

    #[test]
    fn fifty_blocked_ports_escalates_to_critical() {
        let mut detector = detector();
        // Deliberately scattered: this test is about severity, not ordering.
        for index in 0..50 {
            detector
                .observe(
                    &event(
                        T0 + index * 10,
                        "203.0.113.5",
                        1000 + index as u16 * 3,
                        Action::Block,
                    ),
                    T0 + 500,
                )
                .unwrap();
        }
        let alerts = detector.evaluate(T0 + 600);
        assert_eq!(kinds(&alerts), vec![("port_scan", Severity::Critical)]);
    }

    #[test]
    fn sequential_port_walk_is_detected() {
        let mut detector = detector();
        for index in 0..20 {
            detector
                .observe(
                    &event(
                        T0 + index * 200,
                        "203.0.113.9",
                        8020 + index as u16,
                        Action::Block,
                    ),
                    T0 + 4_000,
                )
                .unwrap();
        }
        let alerts = detector.evaluate(T0 + 5_000);
        assert!(alerts.iter().any(|a| a.kind == AlertKind::SequentialScan));
    }

    #[test]
    fn scattered_ports_do_not_look_sequential() {
        let ports = [
            80u16, 443, 8080, 22, 3306, 5432, 9000, 8888, 21, 25, 110, 143,
        ];
        let set: BTreeSet<u16> = ports.iter().copied().collect();
        assert!(longest_sequential_run(&set) < 20);
        assert_eq!(longest_sequential_run(&BTreeSet::from([1, 2, 4, 6, 8])), 5);
        assert_eq!(longest_sequential_run(&BTreeSet::from([1, 100, 200])), 1);
    }

    #[test]
    fn high_block_rate_is_a_flood() {
        let mut detector = detector();
        for index in 0..300 {
            detector
                .observe(
                    &event(T0 + index * 10, "198.51.100.7", 8080, Action::Block),
                    T0 + 3_000,
                )
                .unwrap();
        }
        let alerts = detector.evaluate(T0 + 4_000);
        assert_eq!(kinds(&alerts), vec![("block_flood", Severity::Warn)]);
        assert_eq!(alerts[0].event_count, 300);
    }

    #[test]
    fn mixed_allow_and_block_across_ports_is_a_probe() {
        let mut detector = detector();
        for index in 0..10u16 {
            let base = T0 + u64::from(index) * 10;
            detector
                .observe(
                    &event(base, "203.0.113.20", 9000 + index, Action::Allow),
                    T0 + 200,
                )
                .unwrap();
            detector
                .observe(
                    &event(base + 1, "203.0.113.20", 9000 + index, Action::Block),
                    T0 + 200,
                )
                .unwrap();
        }
        let alerts = detector.evaluate(T0 + 300);
        assert!(alerts.iter().any(|a| a.kind == AlertKind::Probe));
    }

    #[test]
    fn repeated_scans_are_suppressed_then_refreshed_without_notifying() {
        let mut detector = detector();
        let scan = |detector: &mut Detector, base: u64| {
            for index in 0..20 {
                detector
                    .observe(
                        &event(
                            base + index * 10,
                            "203.0.113.30",
                            7000 + index as u16 * 3,
                            Action::Block,
                        ),
                        base + 500,
                    )
                    .unwrap();
            }
            detector.evaluate(base + 600)
        };
        let first = scan(&mut detector, T0);
        assert_eq!(first.len(), 1);
        assert!(first[0].notify);

        let second = scan(&mut detector, T0 + 5_000);
        assert!(second.is_empty(), "suppressed repeats must not re-notify");

        let refreshed = scan(&mut detector, T0 + 400_000);
        assert_eq!(refreshed.len(), 1);
        assert!(
            !refreshed[0].notify,
            "refresh updates the row, no notification"
        );
        assert_eq!(refreshed[0].occurrences, 2);
    }

    #[test]
    fn escalation_notifies_even_inside_the_suppression_window() {
        let mut detector = detector();
        for index in 0..20 {
            detector
                .observe(
                    &event(
                        T0 + index * 10,
                        "203.0.113.31",
                        7000 + index as u16 * 3,
                        Action::Block,
                    ),
                    T0 + 500,
                )
                .unwrap();
        }
        let first = detector.evaluate(T0 + 600);
        assert_eq!(first[0].severity, Severity::Warn);

        for index in 20..60u16 {
            detector
                .observe(
                    &event(
                        T0 + 1_000 + u64::from(index) * 10,
                        "203.0.113.31",
                        7000 + index * 3,
                        Action::Block,
                    ),
                    T0 + 2_000,
                )
                .unwrap();
        }
        let second = detector.evaluate(T0 + 2_500);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].severity, Severity::Critical);
        assert!(second[0].notify);
    }

    #[test]
    fn outbound_decisions_are_ignored() {
        let mut detector = detector();
        for index in 0..40u16 {
            let mut sample = event(
                T0 + u64::from(index),
                "203.0.113.40",
                7000 + index,
                Action::Block,
            );
            sample.direction = Direction::Out;
            detector.observe(&sample, T0 + 100).unwrap();
        }
        assert!(detector.evaluate(T0 + 200).is_empty());
        assert_eq!(detector.metrics().tracked_sources, 0);
    }

    #[test]
    fn source_tracking_is_bounded() {
        let mut detector = Detector::new(ScanConfig {
            max_sources: 100,
            ..ScanConfig::default()
        })
        .unwrap();
        for index in 0..150u32 {
            let ip = format!("198.51.{}.{}", index / 256, index % 256);
            detector
                .observe(
                    &event(T0 + u64::from(index), &ip, 8080, Action::Block),
                    T0 + 200,
                )
                .unwrap();
        }
        let metrics = detector.metrics();
        assert!(metrics.tracked_sources <= 100, "{metrics:?}");
        assert!(metrics.evicted_sources >= 50);
    }

    #[test]
    fn quiet_sources_are_forgotten() {
        let mut detector = detector();
        detector
            .observe(&event(T0, "203.0.113.50", 8080, Action::Block), T0 + 10)
            .unwrap();
        assert_eq!(detector.metrics().tracked_sources, 1);
        detector.evaluate(T0 + 10);
        detector.evaluate(T0 + ScanConfig::default().max_window_ms() + 60_000);
        assert_eq!(detector.metrics().tracked_sources, 0);
    }

    #[test]
    fn rejects_nonsense_configuration() {
        let cases = [
            ScanConfig {
                port_scan_ports: 0,
                ..ScanConfig::default()
            },
            ScanConfig {
                port_scan_critical_ports: 1,
                ..ScanConfig::default()
            },
            ScanConfig {
                block_flood_window_ms: 10,
                ..ScanConfig::default()
            },
            ScanConfig {
                max_sources: 0,
                ..ScanConfig::default()
            },
        ];
        for config in cases {
            assert!(Detector::new(config).is_err());
        }
    }

    #[test]
    fn alert_kinds_round_trip_through_text() {
        for kind in AlertKind::ALL {
            assert_eq!(AlertKind::parse(kind.as_str()).unwrap(), *kind);
        }
        for severity in [Severity::Info, Severity::Warn, Severity::Critical] {
            assert_eq!(Severity::parse(severity.as_str()).unwrap(), severity);
        }
        assert!(Severity::Warn < Severity::Critical);
    }
}
