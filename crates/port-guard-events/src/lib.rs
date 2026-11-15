//! Firewall access events shared by both platform collectors.
//!
//! This crate is deliberately dependency-light and platform-free: it holds the
//! event model, the write-side aggregation, the scan detector, the retention
//! policy and the SQL that the privileged service executes. Keeping it free of
//! platform APIs and of a database driver is what makes the interesting logic
//! testable on any host, including the Windows CI runner.
//!
//! It does not talk to PF, WFP, pflog or SQLite. Callers pass `now_ms`
//! explicitly so that time-dependent behaviour is deterministic in tests.
//!
//! Design constraints carried over from `docs/访问日志与扫描告警-实现方案.md`:
//!
//! - Aggregation keys never include the remote source port, so a port scan
//!   cannot create one row per ephemeral port.
//! - Cardinality per bucket is bounded; overflow is folded into `_other` and
//!   marked `truncated` instead of being dropped silently.
//! - Events that arrive after their bucket was already written are counted in
//!   [`AggregatorMetrics::late_events`] so the service can turn that into a
//!   visible capture gap rather than pretending nothing was missed.

pub mod aggregate;
pub mod model;
pub mod query;
pub mod retention;
pub mod scan;
pub mod schema;

pub use aggregate::{Aggregator, AggregatorMetrics, DEFAULT_BUCKET_MS};
pub use model::{
    AccessEvent, Action, Direction, EventRow, OTHER_SOURCE, Origin, Protocol, valid_rule_id,
};
pub use query::{
    AlertQuery, AlertRow, Cursor, EventQuery, EventSummary, SqlParam, SqlQuery,
    alert_upsert_params, event_upsert_params,
};
pub use retention::{RetentionPolicy, SUPPORTED_RETENTION_DAYS};
pub use scan::{Alert, AlertEvidence, AlertKind, Detector, DetectorMetrics, ScanConfig, Severity};
