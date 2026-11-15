//! Platform behaviour: rule mounting, state removal, event collection.
//!
//! Each OS module implements [`crate::service::Platform`]. On a platform this
//! build cannot drive, [`UnsupportedPlatform`] is returned instead: it refuses
//! to apply anything and says why, rather than silently doing nothing.

#[cfg(target_os = "macos")]
pub mod macos;

/// Windows rule compilation. Pure logic, so it is built and tested on every
/// platform; the engine calls live in `windows`.
pub mod windows_spec;

#[cfg(windows)]
pub mod windows;

use crate::collector::{Collector, CollectorCounters, CollectorHealth, ObservationScope};
use crate::service::{Platform, PolicyRequest};
use anyhow::{Result, bail};
use port_guard_events::Protocol;
use port_guard_ipc::{ApplyPlan, ApplyResult, PortStateOutcome, ServiceCapabilities};

/// Returned when the build has no implementation for this OS.
pub struct UnsupportedPlatform {
    pub reason: String,
}

impl Platform for UnsupportedPlatform {
    fn name(&self) -> &'static str {
        "unsupported"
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

    fn plan(&self, _policy: &PolicyRequest) -> Result<ApplyPlan> {
        bail!("{}", self.reason)
    }

    fn apply(&self, _policy: &PolicyRequest, _confirm_token: &str) -> Result<ApplyResult> {
        bail!("{}", self.reason)
    }

    fn clear(&self, _policy_version: Option<&str>) -> Result<u64> {
        bail!("{}", self.reason)
    }

    fn clear_state(&self, _ports: &[u16]) -> Result<Vec<PortStateOutcome>> {
        bail!("{}", self.reason)
    }

    fn start_collector(
        &self,
        _ports: &[u16],
        _protocols: &[Protocol],
        _sink: std::sync::Arc<dyn crate::collector::EventSink>,
    ) -> Result<Box<dyn Collector>> {
        Ok(Box::new(IdleCollector {
            reason: self.reason.clone(),
        }))
    }
}

/// A collector that never produces events and says so.
pub struct IdleCollector {
    pub reason: String,
}

impl Collector for IdleCollector {
    fn scope(&self) -> ObservationScope {
        ObservationScope::default()
    }

    fn health(&self) -> CollectorHealth {
        CollectorHealth::Stopped(self.reason.clone())
    }

    fn counters(&self) -> CollectorCounters {
        CollectorCounters::default()
    }

    fn stop(&mut self) {}
}

/// The platform for this build, or a refusing stub.
pub fn current() -> Box<dyn Platform> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsPlatform::new())
    }
    #[cfg(windows)]
    {
        Box::new(windows::WindowsPlatform::new())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(UnsupportedPlatform {
            reason: format!(
                "当前平台（{}）没有防火墙执行层；Port Guard 只支持 macOS 与 Windows",
                std::env::consts::OS
            ),
        })
    }
}
