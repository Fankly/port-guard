//! Windows filter and firewall-rule compilation.
//!
//! This is pure logic: it turns a validated policy into the exact set of WFP
//! filters and Windows Firewall permit rules, and it runs on every platform so
//! the rules can be reviewed and tested without Windows. Only the engine calls
//! live behind `cfg(windows)` in [`super::windows`]`.
//!
//! Two layers are needed and neither is optional:
//!
//! - WFP block filters in this software's provider/sublayer express "this managed
//!   port is closed by default".
//! - Windows Firewall inbound allow rules express "these remote addresses are the
//!   exception".
//!
//! WFP's permit cannot override an MPSSVC block, and firewall rules alone cannot
//! express "closed by default for everyone else", so using only one of them
//! silently gives the wrong answer.

use crate::service::PolicyRequest;
use anyhow::{Result, ensure};
use port_guard_events::Protocol;

/// Provider/sublayer GUIDs. Fixed values so uninstall can find exactly our
/// objects and nothing else.
pub const PROVIDER: &str = "9f2c7d1e-3a4b-4c5d-8e6f-0a1b2c3d4e5f";
pub const SUBLAYER: &str = "9f2c7d1e-3a4b-4c5d-8e6f-0a1b2c3d4e60";
/// Above the default sublayer, below anything a security product installs.
pub const SUBLAYER_WEIGHT: u16 = 0x1000;
/// Every firewall rule this software creates carries this grouping string.
pub const RULE_GROUP: &str = "Port Guard";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V4 => "v4",
            Self::V6 => "v6",
        }
    }

    /// Whether an address literal (or CIDR) belongs to this family. Used to keep
    /// an IPv4-only whitelist from also permitting IPv6.
    pub fn matches(self, address: &str) -> bool {
        let host = address.split('/').next().unwrap_or(address);
        match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => matches!(self, Self::V4),
            Ok(std::net::IpAddr::V6(_)) => matches!(self, Self::V6),
            Err(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterAction {
    Block,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterSpec {
    pub port: u16,
    pub protocol: Protocol,
    pub family: Family,
    pub rule_id: String,
    pub action: FilterAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallRuleSpec {
    pub name: String,
    pub port: u16,
    pub protocol: Protocol,
    pub family: Family,
    pub remote_addresses: Vec<String>,
    pub rule_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledPolicy {
    pub filters: Vec<FilterSpec>,
    pub firewall_rules: Vec<FirewallRuleSpec>,
}

/// Converts the policy into the exact filter and firewall-rule set.
///
/// Returned as data so the plan can diff it and the apply step can execute it
/// without recomputing, and so the diff shown to the user is provably the thing
/// that will be applied.
pub fn compile(policy: &PolicyRequest) -> Result<CompiledPolicy> {
    let mut filters = Vec::new();
    let mut firewall_rules = Vec::new();
    for service in policy.services.iter().filter(|service| service.enabled) {
        ensure!(service.port > 0, "端口不能为 0");
        for protocol in &service.protocols {
            for family in [Family::V4, Family::V6] {
                filters.push(FilterSpec {
                    port: service.port,
                    protocol: *protocol,
                    family,
                    rule_id: service.id.clone(),
                    action: FilterAction::Block,
                });
            }
            for family in [Family::V4, Family::V6] {
                let allow: Vec<String> = service
                    .allow
                    .iter()
                    .filter(|address| family.matches(address))
                    .cloned()
                    .collect();
                if !allow.is_empty() {
                    firewall_rules.push(FirewallRuleSpec {
                        name: format!(
                            "PortGuard-{}-{}-{}",
                            service.id,
                            protocol.as_str(),
                            family.as_str()
                        ),
                        port: service.port,
                        protocol: *protocol,
                        family,
                        remote_addresses: allow,
                        rule_id: service.id.clone(),
                    });
                }
            }
        }
    }
    // Deterministic order keeps the diff stable between two identical plans.
    filters.sort_by_key(|filter| (filter.port, filter.protocol, filter.family));
    firewall_rules.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(CompiledPolicy {
        filters,
        firewall_rules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::PolicyService;

    fn policy() -> PolicyRequest {
        PolicyRequest {
            interface: "Ethernet".into(),
            log_interface: "WFP Net Events".into(),
            services: vec![
                PolicyService {
                    id: "web".into(),
                    port: 8080,
                    protocols: vec![Protocol::Tcp],
                    allow: vec!["192.168.1.0/24".into()],
                    enabled: true,
                },
                PolicyService {
                    id: "dns".into(),
                    port: 53,
                    protocols: vec![Protocol::Tcp, Protocol::Udp],
                    allow: vec!["192.168.1.10".into(), "2001:db8::10".into()],
                    enabled: true,
                },
            ],
            canonical: "{}".into(),
        }
    }

    #[test]
    fn every_enabled_port_gets_a_block_filter_in_both_families() {
        let compiled = compile(&policy()).unwrap();
        // web/tcp + dns/tcp + dns/udp = 3 protocol-port pairs × 2 families.
        assert_eq!(compiled.filters.len(), 6);
        assert!(
            compiled
                .filters
                .iter()
                .all(|filter| filter.action == FilterAction::Block)
        );
        assert!(compiled.filters.iter().any(|filter| filter.port == 8080
            && filter.protocol == Protocol::Tcp
            && filter.family == Family::V4));
        assert!(compiled.filters.iter().any(|filter| filter.port == 8080
            && filter.protocol == Protocol::Tcp
            && filter.family == Family::V6));
    }

    #[test]
    fn an_ipv4_only_whitelist_does_not_create_an_ipv6_allow_rule() {
        let compiled = compile(&policy()).unwrap();
        let web_v6 = compiled
            .firewall_rules
            .iter()
            .filter(|rule| rule.port == 8080 && rule.family == Family::V6)
            .count();
        assert_eq!(web_v6, 0, "no IPv6 permit may be implied by an IPv4 rule");
        // The IPv6 block filter is still present, so IPv6 is not a bypass.
        assert!(compiled.filters.iter().any(|filter| filter.port == 8080
            && filter.family == Family::V6
            && filter.action == FilterAction::Block));
    }

    #[test]
    fn mixed_families_split_into_separate_permit_rules() {
        let compiled = compile(&policy()).unwrap();
        let dns_v4 = compiled
            .firewall_rules
            .iter()
            .find(|rule| {
                rule.port == 53 && rule.protocol == Protocol::Tcp && rule.family == Family::V4
            })
            .expect("v4 permit");
        let dns_v6 = compiled
            .firewall_rules
            .iter()
            .find(|rule| {
                rule.port == 53 && rule.protocol == Protocol::Tcp && rule.family == Family::V6
            })
            .expect("v6 permit");
        assert_eq!(dns_v4.remote_addresses, vec!["192.168.1.10".to_string()]);
        assert_eq!(dns_v6.remote_addresses, vec!["2001:db8::10".to_string()]);
    }

    #[test]
    fn rule_names_are_stable_and_prefixed_for_cleanup() {
        let compiled = compile(&policy()).unwrap();
        for rule in &compiled.firewall_rules {
            assert!(rule.name.starts_with("PortGuard-"), "{}", rule.name);
            assert!(rule.name.len() < 100, "{}", rule.name);
        }
    }

    #[test]
    fn compilation_is_deterministic() {
        let first = compile(&policy()).unwrap();
        let second = compile(&policy()).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn a_disabled_rule_produces_nothing() {
        let mut policy = policy();
        policy.services[0].enabled = false;
        let compiled = compile(&policy).unwrap();
        assert!(compiled.filters.iter().all(|filter| filter.port != 8080));
        assert!(compiled.firewall_rules.iter().all(|rule| rule.port != 8080));
    }

    #[test]
    fn a_port_that_is_zero_is_rejected() {
        let mut policy = policy();
        policy.services[0].port = 0;
        assert!(compile(&policy).is_err());
    }

    #[test]
    fn compile_is_cheap_to_call_twice_and_returns_the_same_plan() {
        // `plan` and `apply` both compile; a non-deterministic order would make
        // the confirmed diff differ from the applied one.
        let policy = policy();
        assert_eq!(compile(&policy).unwrap(), compile(&policy).unwrap());
    }

    #[test]
    fn family_matching_is_strict() {
        assert!(Family::V4.matches("192.168.1.1"));
        assert!(Family::V4.matches("192.168.1.0/24"));
        assert!(!Family::V4.matches("2001:db8::1"));
        assert!(Family::V6.matches("2001:db8::1"));
        assert!(Family::V6.matches("2001:db8::/32"));
        assert!(!Family::V6.matches("192.168.1.1"));
        assert!(!Family::V4.matches("not-an-address"));
    }
}
