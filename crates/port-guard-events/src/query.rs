//! Query types, keyset cursors and the SQL the service runs.
//!
//! Filters are always applied in SQLite, never by pulling a page of rows into
//! the UI and filtering there: a 30-day history is far larger than anything a
//! WebView should receive. Pagination is keyset-based (a tuple comparison over
//! the sort key) because `OFFSET` drifts while new rows are being written.

use crate::model::{Action, Direction, EventRow, Protocol};
use crate::scan::{Alert, AlertEvidence, AlertKind, Severity};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PAGE_SIZE: u32 = 100;
pub const MAX_PAGE_SIZE: u32 = 500;
pub const MAX_ALERT_PAGE_SIZE: u32 = 200;
const MAX_CURSOR_CHARS: usize = 4_096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlParam {
    Int(i64),
    Text(String),
    Null,
}

impl SqlParam {
    pub fn int(value: u64) -> Self {
        // Milliseconds since the epoch cannot overflow i64 in any realistic
        // deployment; saturate rather than wrap if one somehow does.
        Self::Int(i64::try_from(value).unwrap_or(i64::MAX))
    }

    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }
}

/// Header-card totals. Computed in SQLite so the UI never receives a full
/// history just to show four numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSummary {
    pub total: u64,
    pub blocked: u64,
    pub sources: u64,
    pub ports: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlQuery {
    pub sql: String,
    pub params: Vec<SqlParam>,
}

/// Where the previous page ended. Opaque to the UI: encoded as hex-encoded JSON
/// so no extra dependency is needed and no SQL or delimiter character can leak
/// into a URL or a log line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cursor {
    pub last_ms: u64,
    pub source_ip: String,
    pub local_ip: String,
    pub local_port: u16,
    pub protocol: Protocol,
    pub action: Action,
    pub direction: Direction,
    pub rule_id: String,
}

impl Cursor {
    pub fn from_row(row: &EventRow) -> Self {
        Self {
            last_ms: row.last_ms,
            source_ip: row.source_ip.clone(),
            local_ip: row.local_ip.clone(),
            local_port: row.local_port,
            protocol: row.protocol,
            action: row.action,
            direction: row.direction,
            rule_id: row.rule_id.clone(),
        }
    }

    pub fn encode(&self) -> Result<String> {
        let json = serde_json::to_vec(self)?;
        Ok(json.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    pub fn decode(text: &str) -> Result<Self> {
        ensure!(
            !text.is_empty() && text.len() <= MAX_CURSOR_CHARS,
            "游标长度不合法"
        );
        ensure!(text.len().is_multiple_of(2), "游标编码不合法");
        let mut bytes = Vec::with_capacity(text.len() / 2);
        let (pairs, _) = text.as_bytes().as_chunks::<2>();
        for [high, low] in pairs {
            bytes.push(hex_digit(*high)? * 16 + hex_digit(*low)?);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn hex_digit(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => bail!("游标包含非十六进制字符"),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventQuery {
    pub from_ms: Option<u64>,
    /// Exclusive upper bound.
    pub to_ms: Option<u64>,
    pub source_ip: Option<String>,
    pub local_port: Option<u16>,
    pub protocol: Option<Protocol>,
    pub action: Option<Action>,
    pub direction: Option<Direction>,
    pub limit: u32,
    pub cursor: Option<Cursor>,
}

impl EventQuery {
    pub fn new() -> Self {
        Self {
            limit: DEFAULT_PAGE_SIZE,
            ..Default::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_PAGE_SIZE).contains(&self.limit),
            "每页条数必须在 1..={MAX_PAGE_SIZE} 之间"
        );
        if let (Some(from), Some(to)) = (self.from_ms, self.to_ms) {
            ensure!(from < to, "查询起始时间必须早于结束时间");
        }
        if let Some(source) = &self.source_ip {
            ensure!(
                source.parse::<std::net::IpAddr>().is_ok(),
                "来源筛选必须是合法 IP 地址"
            );
        }
        if let Some(port) = self.local_port {
            ensure!(port > 0, "端口筛选必须大于 0");
        }
        Ok(())
    }

    /// Builds the page query. Parameter order matches the textual `?` order.
    pub fn build(&self) -> Result<SqlQuery> {
        self.validate()?;
        let mut sql = format!(
            "SELECT {} FROM access_events WHERE 1=1",
            crate::schema::EVENT_COLUMNS
        );
        let mut params = Vec::new();
        if let Some(from) = self.from_ms {
            sql.push_str(" AND last_ms >= ?");
            params.push(SqlParam::int(from));
        }
        if let Some(to) = self.to_ms {
            sql.push_str(" AND last_ms < ?");
            params.push(SqlParam::int(to));
        }
        if let Some(source) = &self.source_ip {
            sql.push_str(" AND source_ip = ?");
            params.push(SqlParam::text(source.clone()));
        }
        if let Some(port) = self.local_port {
            sql.push_str(" AND local_port = ?");
            params.push(SqlParam::Int(i64::from(port)));
        }
        if let Some(protocol) = self.protocol {
            sql.push_str(" AND protocol = ?");
            params.push(SqlParam::text(protocol.as_str()));
        }
        if let Some(action) = self.action {
            sql.push_str(" AND action = ?");
            params.push(SqlParam::text(action.as_str()));
        }
        if let Some(direction) = self.direction {
            sql.push_str(" AND direction = ?");
            params.push(SqlParam::text(direction.as_str()));
        }
        if let Some(cursor) = &self.cursor {
            sql.push_str(
                " AND (last_ms, source_ip, local_ip, local_port, protocol, action, \
                 direction, rule_id) < (?,?,?,?,?,?,?,?)",
            );
            params.push(SqlParam::int(cursor.last_ms));
            params.push(SqlParam::text(cursor.source_ip.clone()));
            params.push(SqlParam::text(cursor.local_ip.clone()));
            params.push(SqlParam::Int(i64::from(cursor.local_port)));
            params.push(SqlParam::text(cursor.protocol.as_str()));
            params.push(SqlParam::text(cursor.action.as_str()));
            params.push(SqlParam::text(cursor.direction.as_str()));
            params.push(SqlParam::text(cursor.rule_id.clone()));
        }
        sql.push_str(
            " ORDER BY last_ms DESC, source_ip DESC, local_ip DESC, local_port DESC, \
             protocol DESC, action DESC, direction DESC, rule_id DESC LIMIT ?",
        );
        params.push(SqlParam::Int(i64::from(self.limit)));
        Ok(SqlQuery { sql, params })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertQuery {
    pub since_ms: Option<u64>,
    pub include_acked: bool,
    pub severity: Option<Severity>,
    pub limit: u32,
}

impl Default for AlertQuery {
    fn default() -> Self {
        Self {
            since_ms: None,
            include_acked: true,
            severity: None,
            limit: 50,
        }
    }
}

impl AlertQuery {
    pub fn build(&self) -> Result<SqlQuery> {
        ensure!(
            (1..=MAX_ALERT_PAGE_SIZE).contains(&self.limit),
            "每页告警数必须在 1..={MAX_ALERT_PAGE_SIZE} 之间"
        );
        let mut sql = format!(
            "SELECT {} FROM scan_alerts WHERE 1=1",
            crate::schema::ALERT_COLUMNS
        );
        let mut params = Vec::new();
        if let Some(since) = self.since_ms {
            sql.push_str(" AND last_ms >= ?");
            params.push(SqlParam::int(since));
        }
        if !self.include_acked {
            sql.push_str(" AND acked_ms IS NULL");
        }
        if let Some(severity) = self.severity {
            sql.push_str(" AND severity = ?");
            params.push(SqlParam::text(severity.as_str()));
        }
        sql.push_str(" ORDER BY last_ms DESC, id DESC LIMIT ?");
        params.push(SqlParam::Int(i64::from(self.limit)));
        Ok(SqlQuery { sql, params })
    }
}

/// Parameters for [`crate::schema::ACCESS_UPSERT`], in column order.
pub fn event_upsert_params(row: &EventRow) -> Result<Vec<SqlParam>> {
    row.validate()?;
    Ok(vec![
        SqlParam::int(row.bucket_ms),
        SqlParam::text(row.source_ip.clone()),
        SqlParam::text(row.local_ip.clone()),
        SqlParam::Int(i64::from(row.local_port)),
        SqlParam::text(row.protocol.as_str()),
        SqlParam::text(row.action.as_str()),
        SqlParam::text(row.direction.as_str()),
        SqlParam::text(row.rule_id.clone()),
        SqlParam::text(row.rule_label.clone()),
        SqlParam::text(row.policy_version.clone()),
        SqlParam::text(row.origin.as_str()),
        SqlParam::int(row.first_ms),
        SqlParam::int(row.last_ms),
        SqlParam::Int(i64::try_from(row.count).unwrap_or(i64::MAX)),
        SqlParam::Int(i64::from(row.sample_source_port)),
        SqlParam::text(row.iface.clone()),
        SqlParam::Int(i64::from(row.truncated)),
    ])
}

/// Parameters for [`crate::schema::ALERT_UPSERT`], in column order.
pub fn alert_upsert_params(alert: &Alert) -> Result<Vec<SqlParam>> {
    Ok(vec![
        SqlParam::text(alert.key.clone()),
        SqlParam::text(alert.source_ip.clone()),
        SqlParam::text(alert.kind.as_str()),
        SqlParam::text(alert.severity.as_str()),
        SqlParam::int(alert.first_ms),
        SqlParam::int(alert.last_ms),
        SqlParam::Int(i64::try_from(alert.evidence.window_ms).unwrap_or(i64::MAX)),
        SqlParam::Int(i64::from(alert.distinct_ports)),
        SqlParam::Int(i64::try_from(alert.event_count).unwrap_or(i64::MAX)),
        SqlParam::Int(i64::try_from(alert.blocked_count).unwrap_or(i64::MAX)),
        SqlParam::text(serde_json::to_string(&alert.evidence)?),
        SqlParam::Int(i64::from(alert.occurrences)),
    ])
    // `ALERT_UPSERT` writes a literal NULL for `acked_ms`, so it binds 12 values.
}

/// One alert row as stored, with evidence parsed back out of JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertRow {
    pub id: String,
    pub source_ip: String,
    pub kind: AlertKind,
    pub severity: Severity,
    pub first_ms: u64,
    pub last_ms: u64,
    pub window_ms: u64,
    pub distinct_ports: u32,
    pub event_count: u64,
    pub blocked_count: u64,
    pub evidence: AlertEvidence,
    pub occurrences: u32,
    pub acked_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, Direction, EventRow, Origin, Protocol};

    const BASE: u64 = 1_700_000_000_000;

    fn row(source: &str, port: u16, last_ms: u64) -> EventRow {
        let last_ms = BASE + last_ms;
        EventRow {
            bucket_ms: last_ms - last_ms % 10_000,
            source_ip: source.into(),
            local_ip: "192.168.1.10".into(),
            local_port: port,
            protocol: Protocol::Tcp,
            action: Action::Block,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg".into(),
            policy_version: "v1".into(),
            origin: Origin::Pf,
            first_ms: last_ms,
            last_ms,
            count: 1,
            sample_source_port: 40000,
            iface: "en0".into(),
            truncated: false,
        }
    }

    #[test]
    fn placeholders_and_parameters_stay_in_step() {
        let query = EventQuery {
            from_ms: Some(1),
            to_ms: Some(2),
            source_ip: Some("192.168.1.88".into()),
            local_port: Some(8080),
            protocol: Some(Protocol::Tcp),
            action: Some(Action::Block),
            direction: Some(Direction::In),
            limit: 10,
            cursor: Some(Cursor::from_row(&row("192.168.1.88", 8080, 5_000))),
        };
        let built = query.build().unwrap();
        assert_eq!(built.sql.matches('?').count(), built.params.len());
        assert_eq!(built.params.len(), 1 + 1 + 1 + 1 + 1 + 1 + 1 + 8 + 1);
    }

    #[test]
    fn empty_query_only_limits() {
        let built = EventQuery::new().build().unwrap();
        assert_eq!(built.sql.matches('?').count(), 1);
        assert_eq!(built.params, vec![SqlParam::Int(100)]);
        assert!(built.sql.contains("ORDER BY last_ms DESC"));
    }

    #[test]
    fn rejects_bad_limits_and_ranges() {
        let mut query = EventQuery::new();
        query.limit = 0;
        assert!(query.build().is_err());
        query.limit = MAX_PAGE_SIZE + 1;
        assert!(query.build().is_err());
        query.limit = 10;
        query.from_ms = Some(10);
        query.to_ms = Some(10);
        assert!(query.build().is_err());
        query.to_ms = Some(11);
        query.source_ip = Some("not-an-ip".into());
        assert!(query.build().is_err());
    }

    #[test]
    fn cursor_round_trips_and_rejects_garbage() {
        let cursor = Cursor::from_row(&row("2001:db8::1", 8080, 1_700_000_000_000));
        let encoded = cursor.encode().unwrap();
        assert!(encoded.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(Cursor::decode(&encoded).unwrap(), cursor);
        assert!(Cursor::decode("").is_err());
        assert!(Cursor::decode("abc").is_err());
        assert!(Cursor::decode("zz").is_err());
        assert!(
            Cursor::decode("7b7d").is_err(),
            "empty object is not a cursor"
        );
    }

    #[test]
    fn alert_query_filters_unacked_and_severity() {
        let query = AlertQuery {
            since_ms: Some(5),
            include_acked: false,
            severity: Some(Severity::Critical),
            limit: 20,
        };
        let built = query.build().unwrap();
        assert_eq!(built.sql.matches('?').count(), built.params.len());
        assert!(built.sql.contains("acked_ms IS NULL"));
        assert!(built.sql.contains("severity = ?"));
    }

    #[test]
    fn upsert_params_match_column_order() {
        let params = event_upsert_params(&row("192.168.1.88", 8080, 5_000)).unwrap();
        assert_eq!(params.len(), 17);
        assert_eq!(params[0], SqlParam::Int(1_700_000_000_000));
        assert_eq!(params[4], SqlParam::text("tcp"));
        assert_eq!(params[5], SqlParam::text("block"));
    }
}
