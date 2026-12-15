//! The service context: everything a request handler needs, and the one place
//! that owns mutable service state.
//!
//! The context is constructed before the socket is bound, so a request can never
//! observe a half-initialized service. Fields are individually lockable rather
//! than the whole context being behind one mutex: a slow query must not block a
//! status poll or an audit write.

use crate::collector::{Collector, CollectorCounters, CollectorHealth, EventSink};
use crate::pipeline::{PipelineMetrics, SharedState, now_ms};
use anyhow::{Result, ensure};
use port_guard_events::{Protocol, RetentionPolicy, ScanConfig};
use port_guard_ipc::{
    ApplyPlan, ApplyResult, PeerIdentity, PortStateOutcome, ServiceCapabilities, ServiceStatus,
    Settings, TrustedUsers,
};
use port_guard_store::{AuditEntry, EventStore};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// The caller as the transport authenticated it.
#[derive(Clone, Debug)]
pub struct Peer {
    pub identity: PeerIdentity,
}

/// The platform behaviour the handler drives. Implemented per OS, and by a
/// `NoopPlatform` for tests and `--dev` mode.
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> ServiceCapabilities;

    /// Compiles and validates; never touches the system. Returns the plan the
    /// user confirms.
    fn plan(&self, policy: &PolicyRequest) -> Result<ApplyPlan>;

    /// Mounts the policy. Implementations must be idempotent and must roll back
    /// on failure, or report that they could not.
    fn apply(&self, policy: &PolicyRequest, confirm_token: &str) -> Result<ApplyResult>;

    /// Removes this software's rules. Never touches unrelated configuration.
    fn clear(&self, policy_version: Option<&str>) -> Result<u64>;

    /// Removes existing connection state for the managed ports.
    fn clear_state(&self, ports: &[u16]) -> Result<Vec<PortStateOutcome>>;

    /// Removes existing state for sources that were just revoked by a policy
    /// change. Platforms that cannot do exact per-source state removal keep the
    /// default (nothing removed) and leave the honest `unsupported` report in
    /// [`Self::clear_state`].
    fn clear_states(
        &self,
        _policy: &PolicyRequest,
        _targets: &[StateTarget],
    ) -> Result<Vec<PortStateOutcome>> {
        Ok(Vec::new())
    }

    /// Starts the collector for this policy. The sink is where events go; the
    /// collector must never block on it.
    fn start_collector(
        &self,
        ports: &[u16],
        protocols: &[Protocol],
        sink: Arc<dyn crate::collector::EventSink>,
    ) -> Result<Box<dyn crate::collector::Collector>>;
}

/// The validated policy the app asks the service to apply.
///
/// Deliberately a plain data structure: the handler never accepts a command
/// string, a path, or a raw rule body from the app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyRequest {
    pub interface: String,
    pub log_interface: String,
    pub services: Vec<PolicyService>,
    /// Normalized JSON used to derive and verify the version hash.
    pub canonical: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyService {
    pub id: String,
    pub port: u16,
    pub protocols: Vec<Protocol>,
    pub allow: Vec<String>,
    pub enabled: bool,
}

/// One concrete source/port/protocol tuple whose permission was removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateTarget {
    pub source: IpAddr,
    pub port: u16,
    pub protocol: Protocol,
}

/// Computes which exact source endpoints lost their permission between two
/// policies. Only single-IP allow entries can be targeted safely: CIDR entries
/// may cover too many addresses to enumerate, so they are reported as a
/// limitation rather than expanded.
pub fn revoked_targets(previous: &PolicyRequest, next: &PolicyRequest) -> Vec<StateTarget> {
    let mut targets = Vec::new();
    for service in previous.services.iter().filter(|service| service.enabled) {
        for protocol in &service.protocols {
            for address in &service.allow {
                let Ok(source) = address.parse::<IpAddr>() else {
                    continue;
                };
                if !is_allowed(next, service.port, *protocol, source) {
                    let target = StateTarget {
                        source,
                        port: service.port,
                        protocol: *protocol,
                    };
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                }
            }
        }
    }
    targets
}

fn is_allowed(policy: &PolicyRequest, port: u16, protocol: Protocol, source: IpAddr) -> bool {
    policy
        .services
        .iter()
        .filter(|service| {
            service.enabled && service.port == port && service.protocols.contains(&protocol)
        })
        .any(|service| {
            service.allow.iter().any(|entry| {
                if let Ok(exact) = entry.parse::<IpAddr>() {
                    exact == source
                } else if let Ok(network) = entry.parse::<ipnet::IpNet>() {
                    network.contains(&source)
                } else {
                    false
                }
            })
        })
}

impl PolicyRequest {
    /// Content hash. Two applies of the same rules produce the same version, so
    /// a re-apply is a no-op instead of a state-clearing event.
    pub fn version(&self) -> String {
        let mut hash = 0xcbf2_9ce4_8422_2325u64; // FNV-1a, 64-bit
        for byte in self.canonical.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
        format!("{hash:016x}")
    }
}

pub struct ServiceContext {
    store: Arc<EventStore>,
    pub peer: Peer,
    trusted: Mutex<TrustedUsers>,
    settings: Mutex<Settings>,
    /// Shared with the ingest thread. Every field is an atomic or a mutex, so
    /// the context only needs to hold the handle.
    state: Arc<SharedState>,
    platform: Arc<dyn Platform>,
    pipeline_metrics: Mutex<PipelineMetrics>,
    policy: Mutex<Option<AppliedPolicy>>,
    /// The last policy whose rules were actually mounted, used to compute what
    /// a new apply revoked.
    applied_request: Mutex<Option<PolicyRequest>>,
    /// Guards the one mutating operation at a time.
    applying: Mutex<()>,
    data_dir: PathBuf,
    /// Where a collector pushes events. Supplied by the pipeline at start-up.
    sink: Arc<dyn EventSink>,
    /// The live collector, if collection has been started. Owned here rather
    /// than by the pipeline so `apply` and `clear` can start and stop it under
    /// the same lock that serializes policy changes.
    collector: Mutex<Option<Box<dyn Collector>>>,
}

#[derive(Clone, Debug)]
pub struct AppliedPolicy {
    pub version: String,
    pub mounted: bool,
    pub applied_ms: u64,
    pub port_count: usize,
}

impl ServiceContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<EventStore>,
        peer: Peer,
        trusted: TrustedUsers,
        settings: Settings,
        state: Arc<SharedState>,
        platform: Arc<dyn Platform>,
        data_dir: PathBuf,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        Self {
            store,
            peer,
            trusted: Mutex::new(trusted),
            settings: Mutex::new(settings),
            state,
            platform,
            pipeline_metrics: Mutex::new(PipelineMetrics::default()),
            policy: Mutex::new(None),
            applied_request: Mutex::new(None),
            applying: Mutex::new(()),
            data_dir,
            sink,
            collector: Mutex::new(None),
        }
    }

    pub fn store(&self) -> &EventStore {
        &self.store
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn trusted_users(&self) -> TrustedUsers {
        self.lock(&self.trusted).clone()
    }

    pub fn settings(&self) -> Settings {
        self.lock(&self.settings).clone()
    }

    pub fn metrics(&self) -> PipelineMetrics {
        *self.lock(&self.pipeline_metrics)
    }

    pub fn update_metrics(&self, metrics: PipelineMetrics) {
        *self.lock(&self.pipeline_metrics) = metrics;
    }

    /// Shared, live counters. Handlers read these through `&self`.
    pub fn shared_state(&self) -> &SharedState {
        &self.state
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn capabilities(&self) -> ServiceCapabilities {
        self.platform.capabilities()
    }

    pub fn status(&self) -> ServiceStatus {
        self.refresh_health();
        let health = self
            .shared_state()
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let applied = self.lock(&self.policy).clone();
        let settings = self.settings();
        let metrics = self.metrics();
        let now = now_ms();
        let day_start = now - now % 86_400_000;
        let (events_today, database_bytes, open_gaps) = {
            let store = &self.store;
            (
                store.count_events_since(day_start).unwrap_or(0),
                store.size_bytes(),
                store.open_gap_count().unwrap_or(0),
            )
        };
        let undecodable = self
            .shared_state()
            .undecodable
            .load(std::sync::atomic::Ordering::Relaxed);
        ServiceStatus {
            capabilities: self.capabilities(),
            collector_state: health.state().to_string(),
            collector_message: health.message(),
            policy_version: applied.as_ref().map(|policy| policy.version.clone()),
            policy_mounted: applied.as_ref().is_some_and(|policy| policy.mounted),
            last_event_ms: {
                let value = self
                    .shared_state()
                    .last_event_ms
                    .load(std::sync::atomic::Ordering::Relaxed);
                (value > 0).then_some(value)
            },
            last_heartbeat_ms: self
                .shared_state()
                .last_heartbeat_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            started_ms: self.shared_state().started_ms,
            events_today,
            dropped_events: metrics.dropped_full_queue,
            undecodable_events: undecodable,
            late_events: metrics.late_events,
            open_gaps,
            database_bytes,
            retention: settings.retention,
            scan: settings.scan,
            trusted_users: self.trusted_users().users,
        }
    }

    pub fn diagnostics(&self) -> Vec<port_guard_ipc::Diagnostic> {
        self.refresh_health();
        crate::handler::build_diagnostics(self, self.metrics())
    }

    pub fn set_settings(&self, settings: Settings) -> Result<()> {
        self.store.set_state(
            "retention_days",
            &settings.retention.days().to_string(),
            now_ms(),
        )?;
        self.store.set_state(
            "max_db_bytes",
            &settings.retention.max_db_bytes().to_string(),
            now_ms(),
        )?;
        self.store.set_state(
            "scan_config",
            &serde_json::to_string(&settings.scan)?,
            now_ms(),
        )?;
        *self.lock(&self.settings) = settings;
        Ok(())
    }

    pub fn grant_user(&self, user: &str) -> Result<()> {
        let mut trusted = self.lock(&self.trusted);
        *trusted = trusted.clone().with(user);
        self.store
            .set_state("trusted_users", &trusted.users.join(","), now_ms())
    }

    pub fn audit(
        &self,
        actor: &str,
        action: &str,
        detail: &str,
        result: &str,
        policy_version: Option<&str>,
    ) -> Result<()> {
        self.store.audit(&AuditEntry {
            at_ms: now_ms(),
            actor,
            pid: None,
            action,
            detail,
            result,
            policy_version,
        })
    }

    pub fn policy_from_params(&self, params: &serde_json::Value) -> Result<PolicyRequest> {
        let policy: PolicyRequestWire = serde_json::from_value(
            params
                .get("policy")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("缺少 policy"))?,
        )?;
        policy.into_request()
    }

    pub fn plan(&self, policy: &PolicyRequest) -> Result<ApplyPlan> {
        ensure!(!policy.services.is_empty(), "策略中没有任何规则");
        let _guard = self.lock(&self.applying);
        self.platform.plan(policy)
    }

    /// Mounts the policy, then starts (or restarts) collection for its ports.
    ///
    /// Collection is started *after* the rules are in place: a collector for a
    /// policy that failed to mount would report traffic the firewall is not
    /// actually deciding on. A collector failure is not an apply failure — the
    /// rules are live — so it is returned as a warning and recorded as a gap.
    pub fn apply(&self, policy: &PolicyRequest, confirm_token: &str) -> Result<ApplyResult> {
        ensure!(!policy.services.is_empty(), "策略中没有任何规则");
        let _guard = self.lock(&self.applying);
        let previous = self.lock(&self.applied_request).clone();
        let mut result = self.platform.apply(policy, confirm_token)?;
        *self.lock(&self.policy) = Some(AppliedPolicy {
            version: result.policy_version.clone(),
            mounted: result.mounted,
            applied_ms: result.applied_ms,
            port_count: policy.services.len(),
        });
        if result.mounted {
            // Revoke existing connections for sources that were removed. This
            // runs after the new blocking rules are mounted and before the new
            // policy is recorded as applied, so a failure is reported without
            // pretending the old permission still exists.
            if let Some(previous) = &previous {
                let targets = revoked_targets(previous, policy);
                if !targets.is_empty() {
                    match self.platform.clear_states(policy, &targets) {
                        Ok(outcomes) => result.state_clear.extend(outcomes),
                        Err(error) => result
                            .warnings
                            .push(format!("撤销已有连接状态失败：{error:#}")),
                    }
                }
            }
            *self.lock(&self.applied_request) = Some(policy.clone());
            let ports: Vec<u16> = policy
                .services
                .iter()
                .filter(|service| service.enabled)
                .map(|service| service.port)
                .collect();
            let protocols: Vec<Protocol> = {
                let mut all: Vec<Protocol> = policy
                    .services
                    .iter()
                    .filter(|service| service.enabled)
                    .flat_map(|service| service.protocols.iter().copied())
                    .collect();
                all.sort();
                all.dedup();
                all
            };
            if let Err(error) = self.start_collection(&ports, &protocols) {
                let message = format!("规则已生效，但采集未能启动：{error:#}");
                let _ = self.store.open_gap(
                    now_ms(),
                    "collector_start_failed",
                    &message,
                    0,
                );
                result.warnings.push(message);
            }
        }
        Ok(result)
    }

    pub fn clear(&self, policy_version: Option<&str>) -> Result<u64> {
        let _guard = self.lock(&self.applying);
        // Stop collecting first: events for rules that no longer exist would be
        // attributed to a policy version that is already gone.
        self.stop_collection("规则已撤销，采集停止");
        let cleared = self.platform.clear(policy_version)?;
        *self.lock(&self.policy) = None;
        *self.lock(&self.applied_request) = None;
        Ok(cleared)
    }

    /// Starts (or replaces) the collector for the given ports.
    ///
    /// Only one collector runs at a time: the previous one is stopped and joined
    /// before the next starts, so two collectors can never interleave the same
    /// event stream.
    pub fn start_collection(&self, ports: &[u16], protocols: &[Protocol]) -> Result<()> {
        self.stop_collection("采集已按新策略重启");
        let collector = self
            .platform
            .start_collector(ports, protocols, self.sink.clone())?;
        {
            let mut state_health = self
                .shared_state()
                .health
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *state_health = collector.health();
        }
        {
            let mut scope = self
                .shared_state()
                .scope
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *scope = collector.scope();
        }
        *self.lock(&self.collector) = Some(collector);
        Ok(())
    }

    /// Stops the collector and records why, so the status page explains it.
    pub fn stop_collection(&self, reason: &str) {
        let mut slot = self.lock(&self.collector);
        if let Some(mut collector) = slot.take() {
            collector.stop();
        }
        if !reason.is_empty() {
            *self
                .shared_state()
                .health
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                CollectorHealth::Stopped(reason.to_owned());
        }
    }

    /// Copies the live collector's health and counters into the shared state.
    ///
    /// Cheap enough to call on every status/diagnose request, which is what keeps
    /// the UI from showing a stale "running" after the collector died.
    pub fn refresh_health(&self) {
        let counters = {
            let slot = self.lock(&self.collector);
            let Some(collector) = slot.as_ref() else {
                return;
            };
            let health = collector.health();
            *self
                .shared_state()
                .health
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = health;
            collector.counters()
        };
        self.publish_counters(counters);
    }

    fn publish_counters(&self, counters: CollectorCounters) {
        let state = self.shared_state();
        state
            .undecodable
            .store(counters.undecodable, std::sync::atomic::Ordering::Relaxed);
        state
            .kernel_dropped
            .store(counters.kernel_dropped, std::sync::atomic::Ordering::Relaxed);
    }

    /// Stops collection and joins the ingest thread. Called once on shutdown.
    pub fn shutdown(&self) {
        self.stop_collection("服务正在停止");
    }

    /// Loads persisted settings over the defaults, ignoring corrupt rows but
    /// recording them rather than crashing the service on start.
    pub fn restore_settings(&self) -> Result<Vec<String>> {
        let mut warnings = Vec::new();
        let mut settings = self.settings();
        if let Some(value) = self.store.get_state("retention_days")? {
            match value.parse::<u64>() {
                Ok(days) => match RetentionPolicy::new(days, settings.retention.max_db_bytes()) {
                    Ok(policy) => settings.retention = policy,
                    Err(error) => warnings.push(format!("保留天数无效: {error}")),
                },
                Err(error) => warnings.push(format!("保留天数无法解析: {error}")),
            }
        }
        if let Some(value) = self.store.get_state("max_db_bytes")? {
            match value.parse::<u64>() {
                Ok(bytes) => match RetentionPolicy::new(settings.retention.days(), bytes) {
                    Ok(policy) => settings.retention = policy,
                    Err(error) => warnings.push(format!("数据库上限无效: {error}")),
                },
                Err(error) => warnings.push(format!("数据库上限无法解析: {error}")),
            }
        }
        if let Some(value) = self.store.get_state("scan_config")? {
            match serde_json::from_str::<ScanConfig>(&value) {
                Ok(scan) if scan.validate().is_ok() => settings.scan = scan,
                Ok(_) => warnings.push("扫描阈值无效，已使用默认值".into()),
                Err(error) => warnings.push(format!("扫描阈值无法解析: {error}")),
            }
        }
        if let Some(value) = self.store.get_state("trusted_users")? {
            let mut trusted = TrustedUsers::default();
            for user in value.split(',').filter(|user| !user.is_empty()) {
                trusted = trusted.with(user);
            }
            *self.lock(&self.trusted) = trusted;
        }
        *self.lock(&self.settings) = settings;
        Ok(warnings)
    }
}

/// Wire form of a policy. Kept separate from [`PolicyRequest`] so the canonical
/// string used for hashing can never be influenced by extra fields.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyRequestWire {
    interface: String,
    log_interface: String,
    services: Vec<PolicyServiceWire>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyServiceWire {
    id: String,
    port: u16,
    protocols: Vec<String>,
    allow: Vec<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

impl PolicyRequestWire {
    fn into_request(self) -> Result<PolicyRequest> {
        ensure!(
            port_guard_events::model::valid_rule_id(&self.interface) || !self.interface.is_empty(),
            "接口为空"
        );
        let mut services = Vec::with_capacity(self.services.len());
        for service in self.services {
            ensure!(service.port > 0, "端口不能为 0");
            ensure!(
                port_guard_events::valid_rule_id(&service.id),
                "规则 id 不合法: {}",
                service.id
            );
            let mut protocols = Vec::with_capacity(service.protocols.len());
            for protocol in &service.protocols {
                protocols.push(Protocol::parse(protocol)?);
            }
            protocols.sort();
            protocols.dedup();
            ensure!(!protocols.is_empty(), "规则 {} 没有协议", service.id);
            ensure!(service.allow.len() <= 256, "规则 {} 来源过多", service.id);
            for address in &service.allow {
                ensure!(
                    address.parse::<std::net::IpAddr>().is_ok() || address.parse::<Cidr>().is_ok(),
                    "来源地址不合法: {address}"
                );
            }
            services.push(PolicyService {
                id: service.id,
                port: service.port,
                protocols,
                allow: service.allow,
                enabled: service.enabled,
            });
        }
        services.sort_by(|a, b| (a.port, &a.id).cmp(&(b.port, &b.id)));
        let canonical = serde_json::json!({
            "interface": self.interface,
            "logInterface": self.log_interface,
            "services": services.iter().map(|service| serde_json::json!({
                "id": service.id,
                "port": service.port,
                "protocols": service.protocols.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                "allow": service.allow,
                "enabled": service.enabled,
            })).collect::<Vec<_>>(),
        })
        .to_string();
        Ok(PolicyRequest {
            interface: self.interface,
            log_interface: self.log_interface,
            services,
            canonical,
        })
    }
}

/// Minimal CIDR acceptance check without pulling `ipnet` into the service.
struct Cidr;

impl std::str::FromStr for Cidr {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = value.split_once('/').ok_or(())?;
        address.parse::<std::net::IpAddr>().map_err(|_| ())?;
        let prefix: u8 = prefix.parse().map_err(|_| ())?;
        if prefix > 128 {
            return Err(());
        }
        Ok(Self)
    }
}

/// Helpers used by the handler tests and the `--dev` service. Kept behind a
/// module so production code cannot accidentally construct a fake peer.
#[cfg(test)]
pub mod test_support {
    use super::*;
    use crate::collector::{Collector, CollectorCounters, CollectorHealth, ObservationScope};
    use crate::pipeline::SharedState;
    use anyhow::bail;
    use port_guard_events::{
        Action, Alert, AlertKind, AlertQuery, Direction, EventQuery, EventRow, EventSummary,
        Severity,
    };

    pub struct NoopPlatform {
        pub apply_error: Option<String>,
    }

    impl Platform for NoopPlatform {
        fn name(&self) -> &'static str {
            "noop"
        }

        fn capabilities(&self) -> ServiceCapabilities {
            ServiceCapabilities {
                protocol: port_guard_ipc::PROTOCOL_VERSION,
                platform: std::env::consts::OS.into(),
                service_version: env!("CARGO_PKG_VERSION").into(),
                collector: "none".into(),
                observes_all_inbound: false,
                can_remove_existing_state: false,
                allow_events_reliable: false,
            }
        }

        fn plan(&self, policy: &PolicyRequest) -> Result<ApplyPlan> {
            Ok(ApplyPlan {
                token: format!("token-{}", policy.version()),
                policy_version: policy.version(),
                warnings: Vec::new(),
                diff: vec![format!("{} 条规则", policy.services.len())],
                state_clear_ports: policy
                    .services
                    .iter()
                    .filter(|service| service.enabled)
                    .map(|service| service.port)
                    .collect(),
            })
        }

        fn apply(&self, policy: &PolicyRequest, token: &str) -> Result<ApplyResult> {
            if let Some(error) = &self.apply_error {
                bail!("{error}");
            }
            ensure!(
                token == format!("token-{}", policy.version()),
                "确认令牌与策略不匹配"
            );
            Ok(ApplyResult {
                policy_version: policy.version(),
                applied_ms: now_ms(),
                mounted: true,
                warnings: Vec::new(),
                state_clear: Vec::new(),
            })
        }

        fn clear(&self, _policy_version: Option<&str>) -> Result<u64> {
            Ok(0)
        }

        fn clear_state(&self, _ports: &[u16]) -> Result<Vec<PortStateOutcome>> {
            Ok(Vec::new())
        }

        fn clear_states(
            &self,
            _policy: &PolicyRequest,
            targets: &[StateTarget],
        ) -> Result<Vec<PortStateOutcome>> {
            let mut counts: std::collections::BTreeMap<u16, u32> = std::collections::BTreeMap::new();
            for target in targets {
                *counts.entry(target.port).or_default() += 1;
            }
            Ok(counts
                .into_iter()
                .map(|(port, removed)| PortStateOutcome {
                    port,
                    removed,
                    status: "ok".into(),
                    detail: format!("测试平台清理 {removed} 个精确来源"),
                })
                .collect())
        }

        fn start_collector(
            &self,
            _ports: &[u16],
            _protocols: &[Protocol],
            _sink: Arc<dyn crate::collector::EventSink>,
        ) -> Result<Box<dyn Collector>> {
            Ok(Box::new(SilentCollector))
        }
    }

    struct SilentCollector;

    impl Collector for SilentCollector {
        fn scope(&self) -> ObservationScope {
            ObservationScope::default()
        }

        fn health(&self) -> CollectorHealth {
            CollectorHealth::Running
        }

        fn counters(&self) -> CollectorCounters {
            CollectorCounters::default()
        }

        fn stop(&mut self) {}
    }

    pub fn settings() -> Settings {
        Settings {
            retention: RetentionPolicy::default(),
            scan: ScanConfig::default(),
            notify_blocked: false,
            notify_min_severity: Severity::Warn,
            observe_all_inbound: false,
        }
    }

    pub fn admin_peer() -> Peer {
        Peer {
            identity: PeerIdentity {
                user: "501".into(),
                uid: Some(501),
                privileged: false,
                admin_group: true,
            },
        }
    }

    pub fn context() -> ServiceContext {
        build(admin_peer(), true)
    }

    pub fn context_with_peer(admin: Option<bool>) -> ServiceContext {
        match admin {
            Some(true) => build(admin_peer(), true),
            Some(false) => build(
                Peer {
                    identity: PeerIdentity {
                        user: "502".into(),
                        uid: Some(502),
                        privileged: false,
                        admin_group: false,
                    },
                },
                false,
            ),
            None => build(
                Peer {
                    identity: PeerIdentity::default(),
                },
                false,
            ),
        }
    }

    /// A peer whose credentials the transport could not determine.
    pub fn anonymous_peer() -> PeerIdentity {
        PeerIdentity::default()
    }

    pub fn read_only_peer() -> Peer {
        Peer {
            identity: PeerIdentity {
                user: "502".into(),
                uid: Some(502),
                privileged: false,
                admin_group: false,
            },
        }
    }

    pub fn read_only_context() -> ServiceContext {
        build(
            Peer {
                identity: PeerIdentity {
                    user: "502".into(),
                    uid: Some(502),
                    privileged: false,
                    admin_group: false,
                },
            },
            false,
        )
    }

    /// Accepts events and remembers how many, so tests can assert on delivery
    /// without an ingest thread.
    #[derive(Default)]
    pub struct CollectingSink {
        pub pushed: std::sync::atomic::AtomicU64,
    }

    impl crate::collector::EventSink for CollectingSink {
        fn push(&self, _event: port_guard_events::AccessEvent) -> bool {
            self.pushed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        }
    }

    fn build(peer: Peer, _admin: bool) -> ServiceContext {
        let store = Arc::new(EventStore::in_memory().unwrap());
        ServiceContext::new(
            store,
            peer,
            TrustedUsers::default(),
            settings(),
            Arc::new(SharedState::new(
                crate::collector::ObservationScope::default(),
            )),
            Arc::new(NoopPlatform { apply_error: None }),
            PathBuf::from("/tmp"),
            Arc::new(CollectingSink::default()),
        )
    }

    /// A context whose platform refuses to mount, for the failure paths.
    pub fn context_with_apply_error(message: &str) -> ServiceContext {
        let store = Arc::new(EventStore::in_memory().unwrap());
        ServiceContext::new(
            store,
            admin_peer(),
            TrustedUsers::default(),
            settings(),
            Arc::new(SharedState::new(crate::collector::ObservationScope::default())),
            Arc::new(NoopPlatform {
                apply_error: Some(message.to_owned()),
            }),
            PathBuf::from("/tmp"),
            Arc::new(CollectingSink::default()),
        )
    }

    pub fn context_with_rows() -> ServiceContext {
        let context = context();
        context
            .store()
            .write_rows(&[row("192.168.1.88", 8080, 5)])
            .unwrap();
        context
    }

    pub fn context_with_alerts() -> ServiceContext {
        let context = context();
        context
            .store()
            .write_alerts(&[Alert {
                key: "203.0.113.5:port_scan".into(),
                source_ip: "203.0.113.5".into(),
                kind: AlertKind::PortScan,
                severity: Severity::Warn,
                first_ms: now_ms(),
                last_ms: now_ms(),
                distinct_ports: 20,
                event_count: 20,
                blocked_count: 20,
                evidence: port_guard_events::AlertEvidence {
                    ports: vec![8080],
                    protocols: vec![Protocol::Tcp],
                    rules: vec!["web".into()],
                    window_ms: 60_000,
                    truncated: false,
                },
                occurrences: 1,
                notify: true,
            }])
            .unwrap();
        context
    }

    fn row(source: &str, port: u16, count: u64) -> EventRow {
        let ts = now_ms();
        EventRow {
            bucket_ms: ts - ts % 10_000,
            source_ip: source.into(),
            local_ip: "192.168.1.10".into(),
            local_port: port,
            protocol: Protocol::Tcp,
            action: Action::Block,
            direction: Direction::In,
            rule_id: "web".into(),
            rule_label: "pg".into(),
            policy_version: "v1".into(),
            origin: port_guard_events::Origin::Pf,
            first_ms: ts,
            last_ms: ts,
            count,
            sample_source_port: 40_000,
            iface: "en0".into(),
            truncated: false,
        }
    }

    /// Unused-import guard for types the tests refer to through `super::*`.
    #[allow(dead_code)]
    fn _types(_: AlertQuery, _: EventQuery, _: EventSummary) {}

    fn policy_with(allow: &[&str], enabled: bool) -> PolicyRequest {
        PolicyRequest {
            interface: "en0".into(),
            log_interface: "pflog0".into(),
            services: vec![PolicyService {
                id: "web".into(),
                port: 8080,
                protocols: vec![Protocol::Tcp],
                allow: allow.iter().map(|value| (*value).to_string()).collect(),
                enabled,
            }],
            canonical: "test".into(),
        }
    }

    #[test]
    fn revocation_targets_only_uncovered_single_ips() {
        let previous = policy_with(&["192.168.1.10", "10.0.0.5", "10.0.0.0/24"], true);
        let next = policy_with(&["192.168.1.0/24"], true);
        assert_eq!(
            revoked_targets(&previous, &next),
            vec![StateTarget {
                source: "10.0.0.5".parse().unwrap(),
                port: 8080,
                protocol: Protocol::Tcp,
            }],
            "10.0.0.5 is no longer covered; 192.168.1.10 is covered by the new CIDR and CIDR entries are not expanded"
        );

        // Disabling the rule revokes every concrete source.
        let disabled = policy_with(&["192.168.1.10"], false);
        assert_eq!(revoked_targets(&next, &disabled).len(), 0);
        assert_eq!(
            revoked_targets(&previous, &disabled)
                .into_iter()
                .map(|target| target.source.to_string())
                .collect::<Vec<_>>(),
            vec!["192.168.1.10", "10.0.0.5"]
        );
    }

    #[test]
    fn applying_a_smaller_whitelist_clears_revoked_states() {
        let context = context();
        let first = policy_with(&["192.168.1.10", "10.0.0.5"], true);
        let token = format!("token-{}", first.version());
        context.apply(&first, &token).unwrap();

        let second = policy_with(&["192.168.1.0/24"], true);
        let token = format!("token-{}", second.version());
        let result = context.apply(&second, &token).unwrap();
        assert_eq!(result.state_clear.len(), 1);
        assert_eq!(result.state_clear[0].port, 8080);
        assert_eq!(result.state_clear[0].removed, 1);
        assert_eq!(result.state_clear[0].status, "ok");

        // Clearing the policy forgets the previous request, so a later apply
        // does not report revocations for a policy that is no longer mounted.
        context.clear(None).unwrap();
        let result = context.apply(&first, &format!("token-{}", first.version())).unwrap();
        assert!(result.state_clear.is_empty());
    }
}
