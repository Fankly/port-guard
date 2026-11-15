//! Retention and size limits.
//!
//! Configuration requires reliable commits; event logs do not. Logs are
//! therefore bounded by time *and* by size, and the newest rows are always the
//! ones kept when the budget is exceeded.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// The application exposes exactly these choices; keeping the list here means
/// the service rejects anything else even if the UI is bypassed.
pub const SUPPORTED_RETENTION_DAYS: [u64; 3] = [7, 14, 30];
pub const DEFAULT_RETENTION_DAYS: u64 = 7;
pub const DEFAULT_MAX_DB_BYTES: u64 = 512 * 1024 * 1024;
pub const ALERT_RETENTION_DAYS: u64 = 30;
pub const GAP_RETENTION_DAYS: u64 = 30;
pub const AUDIT_RETENTION_DAYS: u64 = 90;
/// Rows deleted per size-trim step. The caller loops until the file is small
/// enough, so a single statement never holds a long write transaction.
pub const TRIM_BATCH_ROWS: u32 = 2_000;

const DAY_MS: u64 = 86_400_000;
const MIN_MAX_DB_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MAX_DB_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RetentionPolicyRaw")]
pub struct RetentionPolicy {
    days: u64,
    max_db_bytes: u64,
}

/// Deserialization goes through validation, so a hand-edited config file or a
/// stale row cannot introduce an unsupported retention window.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetentionPolicyRaw {
    days: u64,
    max_db_bytes: u64,
}

impl TryFrom<RetentionPolicyRaw> for RetentionPolicy {
    type Error = anyhow::Error;

    fn try_from(raw: RetentionPolicyRaw) -> Result<Self> {
        Self::new(raw.days, raw.max_db_bytes)
    }
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            days: DEFAULT_RETENTION_DAYS,
            max_db_bytes: DEFAULT_MAX_DB_BYTES,
        }
    }
}

impl RetentionPolicy {
    pub fn new(retention_days: u64, max_db_bytes: u64) -> Result<Self> {
        ensure!(
            SUPPORTED_RETENTION_DAYS.contains(&retention_days),
            "日志保留天数只能是 {SUPPORTED_RETENTION_DAYS:?} 之一"
        );
        ensure!(
            (MIN_MAX_DB_BYTES..=MAX_MAX_DB_BYTES).contains(&max_db_bytes),
            "数据库大小上限必须在 {MIN_MAX_DB_BYTES}..={MAX_MAX_DB_BYTES} 字节之间"
        );
        Ok(Self {
            days: retention_days,
            max_db_bytes,
        })
    }

    pub fn days(self) -> u64 {
        self.days
    }

    pub fn max_db_bytes(self) -> u64 {
        self.max_db_bytes
    }

    pub fn event_cutoff_ms(self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.days.saturating_mul(DAY_MS))
    }

    pub fn alert_cutoff_ms(self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(ALERT_RETENTION_DAYS.saturating_mul(DAY_MS))
    }

    pub fn gap_cutoff_ms(self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(GAP_RETENTION_DAYS.saturating_mul(DAY_MS))
    }

    pub fn audit_cutoff_ms(self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(AUDIT_RETENTION_DAYS.saturating_mul(DAY_MS))
    }

    /// True when the file (including its WAL sidecar) has outgrown the budget.
    pub fn over_budget(self, db_bytes: u64) -> bool {
        db_bytes > self.max_db_bytes
    }

    /// Size trimming always removes the oldest rows first, so the most recent
    /// incident is never the thing that gets deleted.
    pub fn trim_batch_rows(self, db_bytes: u64) -> Option<u32> {
        self.over_budget(db_bytes).then_some(TRIM_BATCH_ROWS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_supported_day_counts_are_accepted() {
        for days in SUPPORTED_RETENTION_DAYS {
            RetentionPolicy::new(days, DEFAULT_MAX_DB_BYTES).unwrap();
        }
        for days in [0, 1, 6, 8, 31, 365] {
            assert!(
                RetentionPolicy::new(days, DEFAULT_MAX_DB_BYTES).is_err(),
                "{days} should be rejected"
            );
        }
    }

    #[test]
    fn size_limit_is_sane() {
        assert!(RetentionPolicy::new(7, 0).is_err());
        assert!(RetentionPolicy::new(7, 1024).is_err());
        assert!(RetentionPolicy::new(7, MAX_MAX_DB_BYTES + 1).is_err());
        RetentionPolicy::new(7, MIN_MAX_DB_BYTES).unwrap();
    }

    #[test]
    fn cutoffs_are_ordered_and_do_not_underflow() {
        let policy = RetentionPolicy::default();
        let now = 1_700_000_000_000;
        assert!(policy.event_cutoff_ms(now) > policy.alert_cutoff_ms(now));
        assert!(policy.alert_cutoff_ms(now) == policy.gap_cutoff_ms(now));
        assert!(policy.gap_cutoff_ms(now) > policy.audit_cutoff_ms(now));
        assert_eq!(policy.event_cutoff_ms(10), 0);
        assert_eq!(policy.event_cutoff_ms(now), now - 7 * DAY_MS);
    }

    #[test]
    fn trimming_starts_only_over_budget() {
        let policy = RetentionPolicy::new(7, 64 * 1024 * 1024).unwrap();
        assert!(policy.trim_batch_rows(64 * 1024 * 1024).is_none());
        assert_eq!(
            policy.trim_batch_rows(64 * 1024 * 1024 + 1),
            Some(TRIM_BATCH_ROWS)
        );
    }

    #[test]
    fn serde_round_trips_through_camel_case() {
        let policy = RetentionPolicy::new(14, 128 * 1024 * 1024).unwrap();
        let text = serde_json::to_string(&policy).unwrap();
        assert!(text.contains("\"maxDbBytes\""), "{text}");
        assert_eq!(
            serde_json::from_str::<RetentionPolicy>(&text).unwrap(),
            policy
        );
    }

    #[test]
    fn deserializing_an_unsupported_window_fails() {
        let text = r#"{"days":3,"maxDbBytes":67108864}"#;
        assert!(serde_json::from_str::<RetentionPolicy>(text).is_err());
    }
}
