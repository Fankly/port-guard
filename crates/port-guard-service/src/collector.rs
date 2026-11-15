//! The collector boundary.
//!
//! A collector turns firewall decisions into [`AccessEvent`]s. The macOS
//! implementation reads `pflog`; the Windows one subscribes to WFP net events
//! (with a firewall-log fallback). Both are privileged and both are allowed to
//! fail in ways the user must see, so the trait reports health rather than
//! returning a bare `Result` from a background thread.
//!
//! The pipeline and the request handler are written against this trait, which is
//! what lets the whole service be tested without root or a firewall.

use anyhow::Result;
use port_guard_events::{AccessEvent, Protocol};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the collector can see, reported to the UI so it can be honest about
/// coverage instead of implying it watches everything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationScope {
    /// `pflog` or `wfp` or `fwlog`.
    pub kind: &'static str,
    /// False on macOS: PF has no `match` action, so only managed ports are
    /// visible. Always explain this in the UI.
    pub all_inbound: bool,
    /// The managed ports this collector filters for. Empty means "all".
    pub ports: Vec<u16>,
    pub protocols: Vec<Protocol>,
}

impl Default for ObservationScope {
    fn default() -> Self {
        Self {
            kind: "none",
            all_inbound: false,
            ports: Vec::new(),
            protocols: vec![Protocol::Tcp, Protocol::Udp],
        }
    }
}

/// Runtime health of the collector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CollectorHealth {
    Starting,
    Running,
    /// Still running but something is wrong, e.g. kernel drops growing.
    Degraded(String),
    /// Not running; `reason` is shown verbatim.
    Stopped(String),
}

impl CollectorHealth {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded(_) => "degraded",
            Self::Stopped(_) => "stopped",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Starting => "正在启动采集".into(),
            Self::Running => "采集运行中".into(),
            Self::Degraded(detail) => format!("采集降级：{detail}"),
            Self::Stopped(reason) => reason.clone(),
        }
    }

    pub fn is_collecting(&self) -> bool {
        matches!(self, Self::Running | Self::Degraded(_))
    }
}

/// Counters the collector reports. These become visible gaps, never silent
/// losses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectorCounters {
    /// Events the collector produced and handed to the queue.
    pub emitted: u64,
    /// Frames the decoder rejected.
    pub undecodable: u64,
    /// Drops reported by the kernel / engine.
    pub kernel_dropped: u64,
}

/// The sink a collector pushes into. Implemented by the ingest pipeline.
///
/// Called from the collector's own thread, so it must never block on I/O: the
/// pipeline only enqueues and counts.
pub trait EventSink: Send + Sync {
    /// Returns false when the queue is full. The collector must count that as a
    /// backend drop instead of blocking the capture thread.
    fn push(&self, event: AccessEvent) -> bool;
}

/// A running collector. Dropping it stops the collector and joins its thread.
pub trait Collector: Send {
    fn scope(&self) -> ObservationScope;

    fn health(&self) -> CollectorHealth;

    fn counters(&self) -> CollectorCounters;

    /// Stops the collector; called on shutdown and on policy change.
    fn stop(&mut self);
}

/// A collector that cannot start on this host (permissions, missing device,
/// unsupported platform). It reports why, and the service turns that into a
/// `capture_gaps` row plus a status message.
pub struct UnavailableCollector {
    pub reason: String,
    pub scope: ObservationScope,
}

impl Collector for UnavailableCollector {
    fn scope(&self) -> ObservationScope {
        self.scope.clone()
    }

    fn health(&self) -> CollectorHealth {
        CollectorHealth::Stopped(self.reason.clone())
    }

    fn counters(&self) -> CollectorCounters {
        CollectorCounters::default()
    }

    fn stop(&mut self) {}
}

/// The shared stop flag used to ask a collector to wind down between reads.
#[derive(Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Spawns the platform collector. Returns an `UnavailableCollector` rather than
/// an error when the platform simply cannot collect, because "not supported
/// here" is a state the UI must render, not a crash.
pub fn spawn(scope: &ObservationScope, sink: Arc<dyn EventSink>) -> Result<Box<dyn Collector>> {
    let platform = crate::platform::current();
    let ports = scope.ports.clone();
    let protocols = scope.protocols.clone();
    platform.start_collector(&ports, &protocols, sink)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_states_are_stable_strings() {
        assert_eq!(CollectorHealth::Starting.state(), "starting");
        assert_eq!(CollectorHealth::Running.state(), "running");
        assert_eq!(
            CollectorHealth::Degraded("drops".into()).state(),
            "degraded"
        );
        assert_eq!(CollectorHealth::Stopped("x".into()).state(), "stopped");
    }

    #[test]
    fn degraded_still_counts_as_collecting_but_stopped_does_not() {
        assert!(CollectorHealth::Running.is_collecting());
        assert!(CollectorHealth::Degraded("slow".into()).is_collecting());
        assert!(!CollectorHealth::Stopped("no pflog".into()).is_collecting());
        assert!(!CollectorHealth::Starting.is_collecting());
    }

    #[test]
    fn the_stop_flag_is_shared_between_clones() {
        let flag = StopFlag::new();
        let other = flag.clone();
        assert!(!other.is_stopped());
        flag.stop();
        assert!(other.is_stopped());
        other.reset();
        assert!(!flag.is_stopped());
    }

    #[test]
    fn the_default_scope_claims_nothing() {
        let scope = ObservationScope::default();
        assert!(
            !scope.all_inbound,
            "must never claim full coverage by default"
        );
        assert!(scope.ports.is_empty());
    }

    #[test]
    fn unavailable_collector_reports_its_reason() {
        let collector = UnavailableCollector {
            reason: "未发现 pflog 接口".into(),
            scope: ObservationScope::default(),
        };
        assert_eq!(
            collector.health(),
            CollectorHealth::Stopped("未发现 pflog 接口".into())
        );
        assert!(!collector.health().is_collecting());
        assert_eq!(collector.counters(), CollectorCounters::default());
    }
}
