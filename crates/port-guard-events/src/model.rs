use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Placeholder used when a bucket exceeds its cardinality budget. It is not a
/// valid IP address, so it can never be confused with a real remote host.
pub const OTHER_SOURCE: &str = "_other";

pub const MAX_RULE_ID_LEN: usize = 64;
pub const MAX_LABEL_LEN: usize = 128;
pub const MAX_IFACE_LEN: usize = 15;
pub const MAX_EVENT_ID_LEN: usize = 128;
pub const MAX_POLICY_VERSION_LEN: usize = 64;

macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(value: &str) -> Result<Self> {
                match value {
                    $($text => Ok($name::$variant),)+
                    other => bail!("未知的 {}: {other}", stringify!($name)),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

// Origin records which collector produced the event, so a fallback source
// (Windows firewall log) is never presented to the user as a WFP verdict.
text_enum!(Protocol {
    Tcp => "tcp",
    Udp => "udp",
});

text_enum!(Action {
    Allow => "allow",
    Block => "block",
});

text_enum!(Direction {
    In => "in",
    Out => "out",
});

text_enum!(Origin {
    Pf => "pf",
    Wfp => "wfp",
    Fwlog => "fwlog",
});

impl Action {
    pub fn is_block(self) -> bool {
        matches!(self, Self::Block)
    }
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| c.is_control())
}

fn bounded_text(value: &str, field: &str, max: usize) -> Result<()> {
    ensure!(!has_control(value), "{field} 含控制字符");
    ensure!(value.chars().count() <= max, "{field} 超过 {max} 个字符");
    Ok(())
}

fn endpoint(value: &str, field: &str) -> Result<()> {
    ensure!(!value.is_empty(), "{field} 为空");
    ensure!(!has_control(value), "{field} 含控制字符");
    ensure!(
        value.parse::<IpAddr>().is_ok(),
        "{field} 不是合法的 IP 地址: {value}"
    );
    Ok(())
}

/// Rule ids come from the application's rule model and are also embedded in PF
/// anchor names, so they are restricted to a conservative character set.
pub fn valid_rule_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_RULE_ID_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// A single decision reported by a collector, before aggregation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessEvent {
    /// Platform event fingerprint, used for de-duplication by the collector.
    pub event_id: String,
    /// Event time. Collectors must convert to UTC milliseconds at ingest.
    pub ts_ms: u64,
    pub source_ip: String,
    pub source_port: u16,
    pub local_ip: String,
    pub local_port: u16,
    pub protocol: Protocol,
    pub action: Action,
    pub direction: Direction,
    pub rule_id: String,
    pub rule_label: String,
    pub policy_version: String,
    pub origin: Origin,
    pub iface: String,
}

impl AccessEvent {
    pub fn validate(&self) -> Result<()> {
        bounded_text(&self.event_id, "事件 id", MAX_EVENT_ID_LEN)?;
        ensure!(!self.event_id.is_empty(), "事件 id 为空");
        ensure!(self.ts_ms > 0, "事件时间戳必须大于 0");
        endpoint(&self.source_ip, "来源地址")?;
        endpoint(&self.local_ip, "本机地址")?;
        ensure!(self.local_port > 0, "本机端口不能为 0");
        ensure!(valid_rule_id(&self.rule_id), "规则 id 不合法");
        bounded_text(&self.rule_label, "规则标签", MAX_LABEL_LEN)?;
        bounded_text(&self.policy_version, "策略版本", MAX_POLICY_VERSION_LEN)?;
        ensure!(!self.policy_version.is_empty(), "策略版本为空");
        bounded_text(&self.iface, "接口", MAX_IFACE_LEN)?;
        ensure!(!self.iface.is_empty(), "接口为空");
        Ok(())
    }

    /// The aggregation key without the source port. Public so tests and the
    /// service can reason about what merges with what.
    pub fn aggregation_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.source_ip,
            self.local_ip,
            self.local_port,
            self.protocol.as_str(),
            self.action.as_str(),
            self.direction.as_str(),
            self.rule_id
        )
    }
}

/// An aggregated row: what actually gets written to the event database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub bucket_ms: u64,
    pub source_ip: String,
    pub local_ip: String,
    pub local_port: u16,
    pub protocol: Protocol,
    pub action: Action,
    pub direction: Direction,
    pub rule_id: String,
    pub rule_label: String,
    pub policy_version: String,
    pub origin: Origin,
    pub first_ms: u64,
    pub last_ms: u64,
    pub count: u64,
    pub sample_source_port: u16,
    pub iface: String,
    pub truncated: bool,
}

impl EventRow {
    pub fn validate(&self) -> Result<()> {
        if self.source_ip != OTHER_SOURCE {
            endpoint(&self.source_ip, "来源地址")?;
        }
        endpoint(&self.local_ip, "本机地址")?;
        ensure!(self.local_port > 0, "本机端口不能为 0");
        ensure!(self.bucket_ms > 0, "分桶时间必须大于 0");
        ensure!(self.count > 0, "事件计数必须大于 0");
        ensure!(self.first_ms <= self.last_ms, "首末时间顺序不合法");
        ensure!(self.bucket_ms <= self.first_ms, "事件时间早于所属分桶");
        ensure!(valid_rule_id(&self.rule_id), "规则 id 不合法");
        bounded_text(&self.rule_label, "规则标签", MAX_LABEL_LEN)?;
        bounded_text(&self.policy_version, "策略版本", MAX_POLICY_VERSION_LEN)?;
        bounded_text(&self.iface, "接口", MAX_IFACE_LEN)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_event() -> AccessEvent {
        AccessEvent {
            event_id: "e1".into(),
            ts_ms: 1_700_000_000_000,
            source_ip: "192.168.1.88".into(),
            source_port: 51234,
            local_ip: "192.168.1.10".into(),
            local_port: 8080,
            protocol: Protocol::Tcp,
            action: Action::Block,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg:web:tcp:block:in".into(),
            policy_version: "v1-abc".into(),
            origin: Origin::Pf,
            iface: "en0".into(),
        }
    }

    #[test]
    fn round_trip_text_values() {
        for value in Protocol::ALL {
            assert_eq!(Protocol::parse(value.as_str()).unwrap(), *value);
        }
        for value in Action::ALL {
            assert_eq!(Action::parse(value.as_str()).unwrap(), *value);
        }
        for value in Direction::ALL {
            assert_eq!(Direction::parse(value.as_str()).unwrap(), *value);
        }
        for value in Origin::ALL {
            assert_eq!(Origin::parse(value.as_str()).unwrap(), *value);
        }
    }

    #[test]
    fn serde_uses_lowercase_database_values() {
        assert_eq!(serde_json::to_string(&Action::Block).unwrap(), "\"block\"");
        assert_eq!(serde_json::to_string(&Origin::Wfp).unwrap(), "\"wfp\"");
    }

    #[test]
    fn accepts_a_well_formed_event() {
        valid_event().validate().unwrap();
        assert_eq!(
            valid_event().aggregation_key(),
            "192.168.1.88|192.168.1.10|8080|tcp|block|in|web"
        );
    }

    #[test]
    fn rejects_bad_addresses_ports_and_rule_ids() {
        let mut event = valid_event();
        event.source_ip = "any".into();
        assert!(event.validate().is_err());

        let mut event = valid_event();
        event.source_ip = "192.168.1.1\npass all".into();
        assert!(event.validate().is_err());

        let mut event = valid_event();
        event.local_port = 0;
        assert!(event.validate().is_err());

        for bad in ["", "web rule", "../x", "a\u{7}b"] {
            let mut event = valid_event();
            event.rule_id = bad.into();
            assert!(event.validate().is_err(), "rule id {bad:?} should fail");
        }
    }

    #[test]
    fn rejects_labels_with_control_characters() {
        let mut event = valid_event();
        event.rule_label = "line\r\nbreak".into();
        assert!(event.validate().is_err());
    }

    #[test]
    fn rows_allow_the_overflow_placeholder_but_not_fake_addresses() {
        let row = EventRow {
            bucket_ms: 1_700_000_000_000,
            source_ip: OTHER_SOURCE.into(),
            local_ip: "192.168.1.10".into(),
            local_port: 8080,
            protocol: Protocol::Tcp,
            action: Action::Block,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg".into(),
            policy_version: "v1".into(),
            origin: Origin::Pf,
            first_ms: 1_700_000_001_000,
            last_ms: 1_700_000_002_000,
            count: 3,
            sample_source_port: 40000,
            iface: "en0".into(),
            truncated: true,
        };
        row.validate().unwrap();

        let mut broken = row.clone();
        broken.source_ip = "999.1.1.1".into();
        assert!(broken.validate().is_err());

        let mut broken = row;
        broken.count = 0;
        assert!(broken.validate().is_err());
    }

    #[test]
    fn rows_must_not_predate_their_bucket() {
        let mut row = EventRow {
            bucket_ms: 20_000,
            source_ip: "192.168.1.88".into(),
            local_ip: "192.168.1.10".into(),
            local_port: 8080,
            protocol: Protocol::Tcp,
            action: Action::Allow,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg".into(),
            policy_version: "v1".into(),
            origin: Origin::Pf,
            first_ms: 10_000,
            last_ms: 21_000,
            count: 1,
            sample_source_port: 1,
            iface: "en0".into(),
            truncated: false,
        };
        assert!(row.validate().is_err());
        row.first_ms = 20_000;
        row.validate().unwrap();
    }
}
