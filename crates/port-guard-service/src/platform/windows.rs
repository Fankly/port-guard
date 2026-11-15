//! Windows execution layer: WFP engine calls + Windows Firewall mutation.
//!
//! The rule *compilation* lives in [`super::windows_spec`] and is tested on every
//! platform. This module is only the part that talks to the engine, and it is
//! gated on Windows so a macOS build cannot accidentally try.
//!
//! Status: the compiled rule set is complete and reviewed, but the engine calls
//! are not implemented yet. [`Self::apply`] therefore refuses with the exact count
//! of what it *would* have written. That is deliberate: a half-implemented mount
//! that reports success is worse than an honest refusal.

use crate::collector::{Collector, CollectorCounters, CollectorHealth, ObservationScope};
use crate::platform::IdleCollector;
use crate::platform::windows_spec::{self, CompiledPolicy};
use crate::service::{Platform, PolicyRequest};
use anyhow::{Result, bail, ensure};
use port_guard_events::Protocol;
use port_guard_ipc::{ApplyPlan, ApplyResult, PortStateOutcome, ServiceCapabilities};
use std::sync::Arc;

pub use windows_spec::{PROVIDER, RULE_GROUP, SUBLAYER, SUBLAYER_WEIGHT};

pub struct WindowsPlatform {
    data_dir: std::path::PathBuf,
}

impl WindowsPlatform {
    pub fn new() -> Self {
        Self {
            data_dir: std::path::PathBuf::from(r"C:\ProgramData\Port Guard"),
        }
    }

    pub fn with_data_dir(data_dir: std::path::PathBuf) -> Self {
        Self { data_dir }
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// The exact filters and firewall rules this policy compiles to.
    pub fn compile(&self, policy: &PolicyRequest) -> Result<CompiledPolicy> {
        windows_spec::compile(policy)
    }

    /// Health reported while the collector is not implemented, so the UI shows a
    /// specific reason instead of an empty log list.
    pub fn collector_health(&self) -> CollectorHealth {
        CollectorHealth::Stopped("Windows 事件采集尚未接入（等待 WFP 实机验证）".into())
    }

    /// Placeholder counters so the status struct is fully populated.
    pub fn collector_counters(&self) -> CollectorCounters {
        CollectorCounters::default()
    }

    /// Coverage this build can promise.
    pub fn scope(&self) -> ObservationScope {
        ObservationScope::default()
    }
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for WindowsPlatform {
    fn name(&self) -> &'static str {
        "windows-wfp"
    }

    fn capabilities(&self) -> ServiceCapabilities {
        ServiceCapabilities {
            protocol: port_guard_ipc::PROTOCOL_VERSION,
            platform: "windows".into(),
            service_version: env!("CARGO_PKG_VERSION").into(),
            collector: "wfp".into(),
            // WFP net events are engine-wide, but the collector still records
            // only managed ports by default.
            observes_all_inbound: false,
            // Exact per-flow removal is ALE re-authorization, not a state kill;
            // it is proven by the WFP acceptance test, not by this build.
            can_remove_existing_state: false,
            // Flipped on only after the WFP spike proves CLASSIFY_ALLOW arrives.
            allow_events_reliable: false,
        }
    }

    fn plan(&self, policy: &PolicyRequest) -> Result<ApplyPlan> {
        let compiled = self.compile(policy)?;
        ensure!(!compiled.filters.is_empty(), "策略中没有任何启用的规则");
        let mut diff: Vec<String> = compiled
            .filters
            .iter()
            .map(|filter| {
                format!(
                    "+ block {} {} {} (规则 {})",
                    filter.family.as_str().to_uppercase(),
                    filter.port,
                    filter.protocol.as_str().to_uppercase(),
                    filter.rule_id
                )
            })
            .collect();
        diff.extend(compiled.firewall_rules.iter().map(|rule| {
            format!(
                "+ 放行 {} {} {} · {} 个来源",
                rule.family.as_str().to_uppercase(),
                rule.port,
                rule.protocol.as_str().to_uppercase(),
                rule.remote_addresses.len()
            )
        }));
        Ok(ApplyPlan {
            token: format!("portguard-{}", policy.version()),
            policy_version: policy.version(),
            warnings: vec![
                "Windows 放行记录依赖 WFP 事件订阅；若订阅不可用将回退到防火墙日志".into(),
            ],
            diff,
            state_clear_ports: compiled.filters.iter().map(|filter| filter.port).collect(),
        })
    }

    fn apply(&self, policy: &PolicyRequest, confirm_token: &str) -> Result<ApplyResult> {
        ensure!(
            confirm_token == format!("portguard-{}", policy.version()),
            "确认令牌与当前策略不匹配，请重新确认"
        );
        let compiled = self.compile(policy)?;
        ensure!(!compiled.filters.is_empty(), "策略中没有任何启用的规则");
        bail!(
            "Windows 执行层尚未通过实机验收：已生成 {} 条 WFP 过滤器和 {} 条防火墙规则，但未写入系统。请先完成 WFP spike（见实现方案 §7.3）。",
            compiled.filters.len(),
            compiled.firewall_rules.len()
        )
    }

    fn clear(&self, _policy_version: Option<&str>) -> Result<u64> {
        // Nothing was ever written by this build, so nothing is removed. Once the
        // spike passes this enumerates by PROVIDER/SUBLAYER and by RULE_GROUP.
        Ok(0)
    }

    fn clear_state(&self, _ports: &[u16]) -> Result<Vec<PortStateOutcome>> {
        bail!("Windows 撤销已有连接依赖 ALE 重新授权，尚未通过实机验收")
    }

    fn start_collector(
        &self,
        _ports: &[u16],
        _protocols: &[Protocol],
        _sink: Arc<dyn crate::collector::EventSink>,
    ) -> Result<Box<dyn Collector>> {
        Ok(Box::new(IdleCollector {
            reason:
                "Windows 事件采集尚未接入：需要先完成 WFP Net Events 实机验证（见实现方案 §7.3）"
                    .into(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::PolicyService;

    fn policy() -> PolicyRequest {
        PolicyRequest {
            interface: "Ethernet".into(),
            log_interface: "WFP Net Events".into(),
            services: vec![PolicyService {
                id: "web".into(),
                port: 8080,
                protocols: vec![Protocol::Tcp],
                allow: vec!["192.168.1.0/24".into()],
                enabled: true,
            }],
            canonical: "{}".into(),
        }
    }

    fn platform() -> WindowsPlatform {
        WindowsPlatform::with_data_dir(std::path::PathBuf::from(r"C:\Temp\pg"))
    }

    #[test]
    fn applying_is_refused_until_hardware_verification_passes() {
        let policy = policy();
        let token = format!("portguard-{}", policy.version());
        let error = platform().apply(&policy, &token).unwrap_err().to_string();
        assert!(error.contains("尚未通过实机验收"), "{error}");
        // The message says what was compiled, so the operator can inspect it.
        assert!(error.contains("2 条 WFP 过滤器"), "{error}");
        assert!(error.contains("1 条防火墙规则"), "{error}");
    }

    #[test]
    fn apply_still_checks_the_token_before_refusing() {
        let error = platform()
            .apply(&policy(), "wrong-token")
            .unwrap_err()
            .to_string();
        assert!(error.contains("确认令牌"), "{error}");
    }

    #[test]
    fn capabilities_do_not_promise_allow_events_yet() {
        let capabilities = platform().capabilities();
        assert_eq!(capabilities.collector, "wfp");
        assert!(!capabilities.allow_events_reliable);
        assert!(!capabilities.observes_all_inbound);
    }

    #[test]
    fn the_collector_reports_a_specific_reason_not_an_empty_log() {
        let health = platform().collector_health();
        assert!(!health.is_collecting());
        assert!(health.message().contains("WFP"), "{}", health.message());
    }

    #[test]
    fn clearing_an_untouched_system_is_a_no_op() {
        assert_eq!(platform().clear(None).unwrap(), 0);
    }

    #[test]
    fn the_plan_lists_every_filter_and_permit() {
        let plan = platform().plan(&policy()).unwrap();
        assert_eq!(plan.diff.len(), 3, "{:?}", plan.diff);
        assert!(plan.diff.iter().any(|line| line.contains("block V6")));
        assert!(plan.diff.iter().any(|line| line.contains("放行")));
        assert_eq!(plan.state_clear_ports, vec![8080, 8080]);
    }
}
