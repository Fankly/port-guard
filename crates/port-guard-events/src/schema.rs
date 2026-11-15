//! The event database schema and every statement the service executes.
//!
//! Keeping the SQL here (rather than in the service crate) means the schema and
//! the statement builders live next to the types they encode, and the tests can
//! run the real SQL against real SQLite without a privileged collector.
//!
//! The layout mirrors `docs/访问日志与扫描告警-实现方案.md` §4.2.

pub const SCHEMA_VERSION: i64 = 1;

/// Applied on every open. WAL keeps reads from blocking the writer; the
/// service is the only writer, but the app queries through IPC while it writes.
pub const PRAGMAS: &[&str] = &[
    "PRAGMA journal_mode = WAL",
    "PRAGMA synchronous = NORMAL",
    "PRAGMA busy_timeout = 5000",
    "PRAGMA temp_store = MEMORY",
];

pub const DDL: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS access_events (
    bucket_ms          INTEGER NOT NULL,
    source_ip          TEXT    NOT NULL,
    local_ip           TEXT    NOT NULL,
    local_port         INTEGER NOT NULL,
    protocol           TEXT    NOT NULL CHECK (protocol IN ('tcp','udp')),
    action             TEXT    NOT NULL CHECK (action IN ('allow','block')),
    direction          TEXT    NOT NULL CHECK (direction IN ('in','out')),
    rule_id            TEXT    NOT NULL,
    rule_label         TEXT    NOT NULL,
    policy_version     TEXT    NOT NULL,
    origin             TEXT    NOT NULL CHECK (origin IN ('pf','wfp','fwlog')),
    first_ms           INTEGER NOT NULL,
    last_ms            INTEGER NOT NULL,
    count              INTEGER NOT NULL,
    sample_source_port INTEGER NOT NULL,
    iface              TEXT    NOT NULL,
    truncated          INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (bucket_ms, source_ip, local_ip, local_port,
                 protocol, action, direction, rule_id)
) WITHOUT ROWID"#,
    "CREATE INDEX IF NOT EXISTS access_events_last ON access_events(last_ms DESC)",
    "CREATE INDEX IF NOT EXISTS access_events_source ON access_events(source_ip, last_ms DESC)",
    r#"CREATE INDEX IF NOT EXISTS access_events_page ON access_events(
    last_ms DESC, source_ip DESC, local_ip DESC, local_port DESC,
    protocol DESC, action DESC, direction DESC, rule_id DESC)"#,
    r#"CREATE TABLE IF NOT EXISTS scan_alerts (
    id             TEXT PRIMARY KEY,
    source_ip      TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('port_scan','sequential_scan','block_flood','probe')),
    severity       TEXT NOT NULL CHECK (severity IN ('info','warn','critical')),
    first_ms       INTEGER NOT NULL,
    last_ms        INTEGER NOT NULL,
    window_ms      INTEGER NOT NULL,
    distinct_ports INTEGER NOT NULL,
    event_count    INTEGER NOT NULL,
    blocked_count  INTEGER NOT NULL,
    evidence       TEXT NOT NULL,
    occurrences    INTEGER NOT NULL DEFAULT 1,
    acked_ms       INTEGER
)"#,
    "CREATE INDEX IF NOT EXISTS scan_alerts_last ON scan_alerts(last_ms DESC)",
    r#"CREATE TABLE IF NOT EXISTS capture_gaps (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    start_ms  INTEGER NOT NULL,
    end_ms    INTEGER,
    reason    TEXT NOT NULL,
    detail    TEXT,
    dropped   INTEGER NOT NULL DEFAULT 0
)"#,
    "CREATE INDEX IF NOT EXISTS capture_gaps_start ON capture_gaps(start_ms DESC)",
    r#"CREATE TABLE IF NOT EXISTS service_state (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
)"#,
    r#"CREATE TABLE IF NOT EXISTS service_audit (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms      INTEGER NOT NULL,
    actor_uid  TEXT NOT NULL,
    actor_pid  INTEGER,
    action     TEXT NOT NULL,
    detail     TEXT NOT NULL,
    result     TEXT NOT NULL,
    policy_ver TEXT
)"#,
    "CREATE INDEX IF NOT EXISTS service_audit_at ON service_audit(at_ms DESC)",
];

pub const EVENT_COLUMNS: &str = "bucket_ms, source_ip, local_ip, local_port, protocol, action, \
     direction, rule_id, rule_label, policy_version, origin, first_ms, last_ms, count, \
     sample_source_port, iface, truncated";

pub const ALERT_COLUMNS: &str = "id, source_ip, kind, severity, first_ms, last_ms, window_ms, \
     distinct_ports, event_count, blocked_count, evidence, occurrences, acked_ms";

/// Merges repeated hits inside a bucket. Counts add; time bounds widen.
pub const ACCESS_UPSERT: &str = r#"INSERT INTO access_events (
    bucket_ms, source_ip, local_ip, local_port, protocol, action, direction, rule_id,
    rule_label, policy_version, origin, first_ms, last_ms, count, sample_source_port,
    iface, truncated
) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
ON CONFLICT(bucket_ms, source_ip, local_ip, local_port, protocol, action, direction, rule_id)
DO UPDATE SET
    count      = access_events.count + excluded.count,
    first_ms   = MIN(access_events.first_ms, excluded.first_ms),
    last_ms    = MAX(access_events.last_ms, excluded.last_ms),
    truncated  = MAX(access_events.truncated, excluded.truncated)"#;

/// The first sighting keeps its `first_ms`; later evaluations only extend the
/// record and bump the occurrence counter.
pub const ALERT_UPSERT: &str = r#"INSERT INTO scan_alerts (
    id, source_ip, kind, severity, first_ms, last_ms, window_ms, distinct_ports,
    event_count, blocked_count, evidence, occurrences, acked_ms
) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,NULL)
ON CONFLICT(id) DO UPDATE SET
    severity       = excluded.severity,
    last_ms        = MAX(scan_alerts.last_ms, excluded.last_ms),
    window_ms      = excluded.window_ms,
    distinct_ports = MAX(scan_alerts.distinct_ports, excluded.distinct_ports),
    event_count    = MAX(scan_alerts.event_count, excluded.event_count),
    blocked_count  = MAX(scan_alerts.blocked_count, excluded.blocked_count),
    evidence       = excluded.evidence,
    occurrences    = MAX(scan_alerts.occurrences, excluded.occurrences)"#;

pub const ALERT_ACK: &str =
    "UPDATE scan_alerts SET acked_ms = ?1 WHERE id = ?2 AND acked_ms IS NULL";

pub const GAP_OPEN: &str = "INSERT INTO capture_gaps (start_ms, end_ms, reason, detail, dropped) VALUES (?1, NULL, ?2, ?3, ?4)";
pub const GAP_CLOSE: &str = "UPDATE capture_gaps SET end_ms = ?1, detail = ?2 WHERE id = ?3";

pub const STATE_UPSERT: &str =
    "INSERT INTO service_state (key, value, updated_ms) VALUES (?1, ?2, ?3)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms";

pub const AUDIT_INSERT: &str = "INSERT INTO service_audit (at_ms, actor_uid, actor_pid, action, detail, result, policy_ver) VALUES (?,?,?,?,?,?,?)";

pub const DELETE_EVENTS_BEFORE: &str = "DELETE FROM access_events WHERE last_ms < ?1";
pub const DELETE_ALERTS_BEFORE: &str = "DELETE FROM scan_alerts WHERE last_ms < ?1";
pub const DELETE_GAPS_BEFORE: &str =
    "DELETE FROM capture_gaps WHERE end_ms IS NOT NULL AND end_ms < ?1";
pub const DELETE_AUDIT_BEFORE: &str = "DELETE FROM service_audit WHERE at_ms < ?1";

/// Deletes the oldest rows first when the file outgrows its budget. `WITHOUT
/// ROWID` means the primary key is the handle.
pub const DELETE_OLDEST_EVENTS: &str = r#"DELETE FROM access_events WHERE (
    bucket_ms, source_ip, local_ip, local_port, protocol, action, direction, rule_id
) IN (
    SELECT bucket_ms, source_ip, local_ip, local_port, protocol, action, direction, rule_id
    FROM access_events ORDER BY bucket_ms ASC LIMIT ?1
)"#;

/// Totals for the header cards. Computed in SQLite so a 30-day history never
/// has to travel to the UI just to be summed.
pub const SUMMARY_SQL: &str = r#"SELECT
    COALESCE(SUM(count), 0)                                        AS total,
    COALESCE(SUM(CASE WHEN action = 'block' THEN count ELSE 0 END), 0) AS blocked,
    COUNT(DISTINCT source_ip)                                      AS sources,
    COUNT(DISTINCT local_port)                                     AS ports
FROM access_events WHERE last_ms >= ?1"#;

pub const RECENT_GAPS_SQL: &str = "SELECT id, start_ms, end_ms, reason, detail, dropped \
     FROM capture_gaps WHERE start_ms >= ?1 ORDER BY start_ms DESC LIMIT ?2";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_match_the_upsert_column_count() {
        assert_eq!(ACCESS_UPSERT.matches('?').count(), 17);
        assert_eq!(ALERT_UPSERT.matches('?').count(), 12);
        assert_eq!(AUDIT_INSERT.matches('?').count(), 7);
    }

    #[test]
    fn the_page_index_covers_the_sort_key() {
        // Keyset pagination orders by exactly these columns, descending.
        let index = DDL
            .iter()
            .find(|sql| sql.contains("access_events_page"))
            .expect("page index");
        for column in [
            "last_ms",
            "source_ip",
            "local_ip",
            "local_port",
            "protocol",
            "action",
            "direction",
            "rule_id",
        ] {
            assert!(
                index.contains(&format!("{column} DESC")),
                "{column} missing"
            );
        }
    }
}
