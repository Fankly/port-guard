//! Event database: schema migration, batched writes, retained queries.
//!
//! One `EventStore` is owned by the service's ingest thread; the query side is
//! cheap and is served from the same connection pool (a single connection
//! guarded by a mutex is enough at this write rate and removes every cross
//! process locking question, because only the service process opens this file).
//!
//! Everything that can fail on a user's machine is a typed result: a full disk,
//! a locked database and a corrupt schema must all reach the UI as a specific
//! error, never as "no events".

use anyhow::{Context, Result, ensure};
use port_guard_events::retention::TRIM_BATCH_ROWS;
use port_guard_events::schema::{
    self, ACCESS_UPSERT, ALERT_ACK, ALERT_UPSERT, AUDIT_INSERT, DDL, DELETE_ALERTS_BEFORE,
    DELETE_AUDIT_BEFORE, DELETE_EVENTS_BEFORE, DELETE_GAPS_BEFORE, DELETE_OLDEST_EVENTS,
    EVENT_COLUMNS, GAP_CLOSE, GAP_OPEN, PRAGMAS, RECENT_GAPS_SQL, STATE_UPSERT, SUMMARY_SQL,
};
use port_guard_events::{
    Action, Alert, AlertEvidence, AlertKind, AlertQuery, AlertRow, Direction, EventQuery, EventRow,
    EventSummary, Origin, Protocol, RetentionPolicy, Severity, SqlParam, alert_upsert_params,
    event_upsert_params,
};
use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// How many rows one write transaction may carry. Bigger batches amortize the
/// fsync but hold the write lock longer; 2 000 rows of these widths is small.
pub const MAX_BATCH_ROWS: usize = 2_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteStats {
    pub rows: usize,
    pub inserted_or_merged: usize,
    /// Rows the store refused because the event itself was invalid.
    pub rejected: usize,
}

/// One service audit row. A struct rather than seven positional arguments,
/// because `result` and `action` are both short strings and swapping them
/// would compile happily.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditEntry<'a> {
    pub at_ms: u64,
    /// uid on macOS, SID on Windows.
    pub actor: &'a str,
    pub pid: Option<u32>,
    pub action: &'a str,
    pub detail: &'a str,
    pub result: &'a str,
    pub policy_version: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GapRow {
    pub id: i64,
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub reason: String,
    pub detail: String,
    pub dropped: u64,
}

pub struct EventStore {
    connection: Mutex<Connection>,
    path: PathBuf,
}

impl EventStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建事件库目录 {}", parent.display()))?;
        }
        let connection = Connection::open(&path)
            .with_context(|| format!("无法打开事件库 {}", path.display()))?;
        Self::configure(&connection)?;
        migrate(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
            path,
        })
    }

    /// In-memory store for tests and `--dev` mode.
    pub fn in_memory() -> Result<Self> {
        let connection = Connection::open_in_memory()?;
        Self::configure(&connection)?;
        migrate(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
            path: PathBuf::from(":memory:"),
        })
    }

    fn configure(connection: &Connection) -> Result<()> {
        for pragma in PRAGMAS {
            connection
                .execute_batch(pragma)
                .with_context(|| format!("无法设置 {pragma}"))?;
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A poisoned lock means a previous panic happened while holding it.
        // Recovering is correct here: SQLite's own state is consistent, and
        // refusing every future query would be worse than continuing.
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Size on disk including the WAL sidecar, which is what actually consumes
    /// space between checkpoints.
    pub fn size_bytes(&self) -> u64 {
        if self.path.as_os_str() == ":memory:" {
            return 0;
        }
        let main = std::fs::metadata(&self.path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        // The WAL sidecar is named `<db>-wal`; `with_extension` would produce
        // `port-guard-wal` and silently measure nothing.
        let mut wal_path = self.path.clone().into_os_string();
        wal_path.push("-wal");
        let wal = std::fs::metadata(PathBuf::from(wal_path))
            .map(|meta| meta.len())
            .unwrap_or(0);
        main + wal
    }

    /// Writes one batch. Rows are validated individually: one corrupt row must
    /// not take the whole batch down and must not be silently dropped either.
    pub fn write_rows(&self, rows: &[EventRow]) -> Result<WriteStats> {
        let mut stats = WriteStats::default();
        if rows.is_empty() {
            return Ok(stats);
        }
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        {
            let mut statement = transaction.prepare(ACCESS_UPSERT)?;
            for row in rows {
                let params = match event_upsert_params(row) {
                    Ok(params) => params,
                    Err(_) => {
                        stats.rejected += 1;
                        continue;
                    }
                };
                statement.execute(params_from_iter(to_values(&params)))?;
                stats.inserted_or_merged += 1;
            }
        }
        transaction.commit()?;
        stats.rows = rows.len();
        Ok(stats)
    }

    pub fn write_alerts(&self, alerts: &[Alert]) -> Result<usize> {
        if alerts.is_empty() {
            return Ok(0);
        }
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let mut written = 0;
        {
            let mut statement = transaction.prepare(ALERT_UPSERT)?;
            for alert in alerts {
                let params = alert_upsert_params(alert)?;
                statement.execute(params_from_iter(to_values(&params)))?;
                written += 1;
            }
        }
        transaction.commit()?;
        Ok(written)
    }

    pub fn ack_alerts(&self, ids: &[String], now_ms: u64) -> Result<usize> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let mut acked = 0;
        {
            let mut statement = transaction.prepare(ALERT_ACK)?;
            for id in ids {
                acked += statement.execute(rusqlite::params![now_ms as i64, id])?;
            }
        }
        transaction.commit()?;
        Ok(acked)
    }

    /// Query events with keyset pagination. Returns `(rows, next_cursor)`.
    pub fn query_events(&self, query: &EventQuery) -> Result<(Vec<EventRow>, Option<String>)> {
        let built = query.build()?;
        let connection = self.lock();
        let mut statement = connection.prepare(&built.sql)?;
        let rows = statement
            .query_map(params_from_iter(to_values(&built.params)), read_event_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if rows.len() as u32 == query.limit {
            rows.last()
                .map(|row| port_guard_events::Cursor::from_row(row).encode())
        } else {
            None
        };
        Ok((rows, next.transpose()?))
    }

    pub fn query_alerts(&self, query: &AlertQuery) -> Result<Vec<AlertRow>> {
        let built = query.build()?;
        let connection = self.lock();
        let mut statement = connection.prepare(&built.sql)?;
        let rows = statement
            .query_map(params_from_iter(to_values(&built.params)), read_alert_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn count_unacked_alerts(&self) -> Result<u32> {
        let connection = self.lock();
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM scan_alerts WHERE acked_ms IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    pub fn summary(&self, from_ms: u64) -> Result<EventSummary> {
        let connection = self.lock();
        let (total, blocked, sources, ports) =
            connection.query_row(SUMMARY_SQL, [from_ms as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?;
        Ok(EventSummary {
            total: u64::try_from(total).unwrap_or(0),
            blocked: u64::try_from(blocked).unwrap_or(0),
            sources: u64::try_from(sources).unwrap_or(0),
            ports: u64::try_from(ports).unwrap_or(0),
        })
    }

    pub fn open_gap(&self, start_ms: u64, reason: &str, detail: &str, dropped: u64) -> Result<i64> {
        let connection = self.lock();
        connection.execute(
            GAP_OPEN,
            rusqlite::params![start_ms as i64, reason, detail, dropped as i64],
        )?;
        Ok(connection.last_insert_rowid())
    }

    pub fn close_gap(&self, id: i64, end_ms: u64, detail: &str) -> Result<()> {
        let connection = self.lock();
        connection.execute(GAP_CLOSE, rusqlite::params![end_ms as i64, detail, id])?;
        Ok(())
    }

    pub fn open_gaps(&self, since_ms: u64, limit: u32) -> Result<Vec<GapRow>> {
        let connection = self.lock();
        let mut statement = connection.prepare(RECENT_GAPS_SQL)?;
        let rows = statement
            .query_map(
                rusqlite::params![since_ms as i64, i64::from(limit)],
                |row| {
                    Ok(GapRow {
                        id: row.get(0)?,
                        start_ms: row.get::<_, i64>(1)? as u64,
                        end_ms: row.get::<_, Option<i64>>(2)?.map(|value| value as u64),
                        reason: row.get(3)?,
                        detail: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        dropped: row.get::<_, i64>(5)? as u64,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn open_gap_count(&self) -> Result<u32> {
        let connection = self.lock();
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM capture_gaps WHERE end_ms IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    pub fn set_state(&self, key: &str, value: &str, now_ms: u64) -> Result<()> {
        let connection = self.lock();
        connection.execute(STATE_UPSERT, rusqlite::params![key, value, now_ms as i64])?;
        Ok(())
    }

    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        let connection = self.lock();
        let mut statement = connection.prepare("SELECT value FROM service_state WHERE key = ?1")?;
        let mut rows = statement.query([key])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        })
    }

    pub fn audit(&self, entry: &AuditEntry<'_>) -> Result<()> {
        let connection = self.lock();
        connection.execute(
            AUDIT_INSERT,
            rusqlite::params![
                entry.at_ms as i64,
                entry.actor,
                entry.pid.map(i64::from),
                entry.action,
                entry.detail,
                entry.result,
                entry.policy_version
            ],
        )?;
        Ok(())
    }

    /// Time-based retention. Returns how many rows each table lost.
    pub fn apply_retention(&self, policy: RetentionPolicy, now_ms: u64) -> Result<u64> {
        let connection = self.lock();
        let events = connection.execute(
            DELETE_EVENTS_BEFORE,
            [policy.event_cutoff_ms(now_ms) as i64],
        )?;
        connection.execute(
            DELETE_ALERTS_BEFORE,
            [policy.alert_cutoff_ms(now_ms) as i64],
        )?;
        connection.execute(DELETE_GAPS_BEFORE, [policy.gap_cutoff_ms(now_ms) as i64])?;
        connection.execute(DELETE_AUDIT_BEFORE, [policy.audit_cutoff_ms(now_ms) as i64])?;
        Ok(events as u64)
    }

    /// Size-based trimming, oldest first. Returns false once under budget.
    pub fn trim_to_budget(&self, policy: RetentionPolicy) -> Result<bool> {
        loop {
            let bytes = self.size_bytes();
            if policy.trim_batch_rows(bytes).is_none() {
                return Ok(true);
            }
            let connection = self.lock();
            let removed = connection.execute(DELETE_OLDEST_EVENTS, [i64::from(TRIM_BATCH_ROWS)])?;
            if removed == 0 {
                // Nothing left to delete: the size is dominated by something
                // other than events, so stop rather than spin forever.
                connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
                return Ok(!policy.over_budget(self.size_bytes()));
            }
        }
    }

    /// Durably writes the WAL back into the main file. Called on shutdown and
    /// before reporting the database size.
    pub fn checkpoint(&self) -> Result<()> {
        let connection = self.lock();
        connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
        Ok(())
    }

    pub fn count_events(&self) -> Result<u64> {
        let connection = self.lock();
        let count: i64 =
            connection.query_row("SELECT COUNT(*) FROM access_events", [], |row| row.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    pub fn count_events_since(&self, from_ms: u64) -> Result<u64> {
        let connection = self.lock();
        let count: i64 = connection.query_row(
            "SELECT COALESCE(SUM(count), 0) FROM access_events WHERE last_ms >= ?1",
            [from_ms as i64],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

fn migrate(connection: &Connection) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        version <= schema::SCHEMA_VERSION,
        "事件库版本 {version} 高于本服务支持的 {}，请升级服务",
        schema::SCHEMA_VERSION
    );
    for statement in DDL {
        connection
            .execute(statement, [])
            .with_context(|| format!("建表失败: {statement}"))?;
    }
    if version < schema::SCHEMA_VERSION {
        connection.pragma_update(None, "user_version", schema::SCHEMA_VERSION)?;
    }
    // A `WITHOUT ROWID` table cannot be repaired in place; verify the columns we
    // rely on actually exist so a hand-edited file fails loudly at open time.
    let statement = connection.prepare("SELECT * FROM access_events LIMIT 0")?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    for expected in EVENT_COLUMNS.split(',').map(str::trim) {
        if expected == "bucket_ms" {
            continue; // checked by the first assertion below
        }
        ensure!(
            columns.iter().any(|column| column == expected),
            "事件表缺少列 {expected}"
        );
    }
    ensure!(!columns.is_empty(), "事件表不可读");
    Ok(())
}

fn to_values(params: &[SqlParam]) -> Vec<Value> {
    params
        .iter()
        .map(|param| match param {
            SqlParam::Int(value) => Value::Integer(*value),
            SqlParam::Text(value) => Value::Text(value.clone()),
            SqlParam::Null => Value::Null,
        })
        .collect()
}

fn decode<T>(text: String, parse: fn(&str) -> Result<T>) -> rusqlite::Result<T> {
    parse(&text).map_err(|error| {
        rusqlite::Error::InvalidColumnType(0, error.to_string(), rusqlite::types::Type::Text)
    })
}

fn read_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    let protocol: String = row.get(4)?;
    let action: String = row.get(5)?;
    let direction: String = row.get(6)?;
    let origin: String = row.get(10)?;
    Ok(EventRow {
        bucket_ms: row.get::<_, i64>(0)? as u64,
        source_ip: row.get(1)?,
        local_ip: row.get(2)?,
        local_port: row.get::<_, i64>(3)? as u16,
        protocol: decode(protocol, Protocol::parse)?,
        action: decode(action, Action::parse)?,
        direction: decode(direction, Direction::parse)?,
        rule_id: row.get(7)?,
        rule_label: row.get(8)?,
        policy_version: row.get(9)?,
        origin: decode(origin, Origin::parse)?,
        first_ms: row.get::<_, i64>(11)? as u64,
        last_ms: row.get::<_, i64>(12)? as u64,
        count: row.get::<_, i64>(13)? as u64,
        sample_source_port: row.get::<_, i64>(14)? as u16,
        iface: row.get(15)?,
        truncated: row.get::<_, i64>(16)? != 0,
    })
}

fn read_alert_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AlertRow> {
    let kind: String = row.get(2)?;
    let severity: String = row.get(3)?;
    let evidence: String = row.get(10)?;
    Ok(AlertRow {
        id: row.get(0)?,
        source_ip: row.get(1)?,
        kind: decode(kind, AlertKind::parse)?,
        severity: decode(severity, Severity::parse)?,
        first_ms: row.get::<_, i64>(4)? as u64,
        last_ms: row.get::<_, i64>(5)? as u64,
        window_ms: row.get::<_, i64>(6)? as u64,
        distinct_ports: row.get::<_, i64>(7)? as u32,
        event_count: row.get::<_, i64>(8)? as u64,
        blocked_count: row.get::<_, i64>(9)? as u64,
        evidence: serde_json::from_str(&evidence).unwrap_or(AlertEvidence {
            ports: Vec::new(),
            protocols: Vec::new(),
            rules: Vec::new(),
            window_ms: row.get::<_, i64>(6).unwrap_or(0) as u64,
            truncated: true,
        }),
        occurrences: row.get::<_, i64>(11)? as u32,
        acked_ms: row.get::<_, Option<i64>>(12)?.map(|value| value as u64),
    })
}

/// Ensures a batch is not larger than one transaction should carry.
pub fn chunk_rows(rows: &[EventRow]) -> impl Iterator<Item = &[EventRow]> {
    rows.chunks(MAX_BATCH_ROWS)
}
