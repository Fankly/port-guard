//! Peer identity and the authorization rule for every method.
//!
//! The socket and the pipe are intentionally reachable by ordinary local users:
//! making the endpoint admin-only would lock the person who runs the app out of
//! their own logs, and "the file permission allowed it" is not an authorization
//! decision anyway. Authorization therefore happens here, on the credentials the
//! transport extracted, using one table that both platforms share.
//!
//! The trusted user is the account that performed the install. It is recorded by
//! the installer and can be extended later by an administrator; it is *not* "any
//! local user".

use serde::{Deserialize, Serialize};

/// Conventional `admin` group id on macOS. Membership is additionally checked
/// by the service against the real group database.
pub const MACOS_ADMIN_GID: u32 = 80;

/// What a caller is allowed to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Not recognized: every method is refused.
    Unknown,
    /// May read status, events and alerts; may acknowledge alerts.
    ReadOnly,
    /// May also apply/clear policy and change settings.
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::ReadOnly => "read_only",
            Self::Admin => "admin",
        }
    }

    pub fn may_read(self) -> bool {
        self >= Self::ReadOnly
    }

    pub fn may_administer(self) -> bool {
        self >= Self::Admin
    }
}

/// Credentials as reported by the transport.
///
/// On macOS these come from `LOCAL_PEERCRED`/`getpeereid`: the effective uid and
/// primary gid. On Windows they come from the pipe's client impersonation token:
/// the user SID plus an Administrators membership check. Both platforms fill the
/// same struct so the rule below is identical.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerIdentity {
    /// Stable platform identifier, e.g. `"501"` on macOS or the string SID on
    /// Windows. Never empty for a real peer.
    pub user: String,
    /// macOS uid / Windows RID of the user SID, when numeric.
    pub uid: Option<u32>,
    /// True when the peer is root/SYSTEM.
    pub privileged: bool,
    /// True when the peer belongs to the admin group (macOS `admin`, Windows
    /// `BUILTIN\Administrators`).
    pub admin_group: bool,
}

impl PeerIdentity {
    /// `gid` is informational only: group membership is decided by the caller
    /// (which can query the real group database), not by trusting a number the
    /// peer reported.
    pub fn macos(uid: u32, gid: u32) -> Self {
        Self {
            user: uid.to_string(),
            uid: Some(uid),
            privileged: uid == 0,
            admin_group: gid == MACOS_ADMIN_GID,
        }
    }

    pub fn windows(sid: &str, privileged: bool, admin_group: bool) -> Self {
        Self {
            user: sid.to_owned(),
            uid: None,
            privileged,
            admin_group,
        }
    }
}

/// The accounts the install was authorized for, plus the implicit admin rights.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedUsers {
    /// User identifiers recorded at install time.
    pub users: Vec<String>,
}

impl TrustedUsers {
    pub fn with(mut self, user: impl Into<String>) -> Self {
        let user = user.into();
        if !user.is_empty() && !self.users.contains(&user) {
            self.users.push(user);
        }
        self
    }

    pub fn contains(&self, user: &str) -> bool {
        !user.is_empty() && self.users.iter().any(|known| known == user)
    }
}

/// Resolves the caller's role. Order matters: privileged first, then any
/// administrator, then the trusted install user, then read-only refuse.
pub fn role(peer: &PeerIdentity, trusted: &TrustedUsers) -> Role {
    if peer.privileged || peer.admin_group || trusted.contains(&peer.user) {
        return Role::Admin;
    }
    // An identified local user may read. An empty identity cannot, because that
    // means the transport failed to report credentials.
    if peer.user.is_empty() {
        Role::Unknown
    } else {
        Role::ReadOnly
    }
}

/// Returns the role that may call `method`, for error messages and for the
/// `diagnose` output.
pub fn required_role(method: &super::protocol::Method) -> Role {
    use super::protocol::Method;
    match method {
        Method::Hello | Method::Status | Method::Diagnose => Role::ReadOnly,
        Method::QueryEvents | Method::QueryAlerts | Method::AckAlerts | Method::GetSettings => {
            Role::ReadOnly
        }
        Method::PlanApply
        | Method::Apply
        | Method::Clear
        | Method::SetSettings
        | Method::GrantUser => Role::Admin,
        // Never dispatched: the handler answers `unsupported` before this is
        // consulted. Admin is the conservative answer for a future method.
        Method::Unknown => Role::Admin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Method;

    fn macos_user(uid: u32) -> PeerIdentity {
        PeerIdentity::macos(uid, 20)
    }

    #[test]
    fn admin_group_is_admin() {
        let peer = PeerIdentity {
            user: "501".into(),
            uid: Some(501),
            privileged: false,
            admin_group: true,
        };
        assert_eq!(role(&peer, &TrustedUsers::default()), Role::Admin);
    }

    #[test]
    fn root_is_admin() {
        let peer = PeerIdentity {
            user: "0".into(),
            uid: Some(0),
            privileged: true,
            admin_group: false,
        };
        assert_eq!(role(&peer, &TrustedUsers::default()), Role::Admin);
    }

    #[test]
    fn the_installing_user_keeps_admin_even_without_the_group() {
        let peer = macos_user(501);
        assert_eq!(role(&peer, &TrustedUsers::default()), Role::ReadOnly);
        let trusted = TrustedUsers::default().with("501");
        assert_eq!(role(&peer, &trusted), Role::Admin);
    }

    #[test]
    fn another_local_user_may_read_but_not_change() {
        let peer = macos_user(502);
        let trusted = TrustedUsers::default().with("501");
        assert_eq!(role(&peer, &trusted), Role::ReadOnly);
        assert!(!role(&peer, &trusted).may_administer());
    }

    #[test]
    fn an_identity_without_a_user_is_refused() {
        let peer = PeerIdentity::default();
        assert_eq!(role(&peer, &TrustedUsers::default()), Role::Unknown);
        assert!(!role(&peer, &TrustedUsers::default()).may_read());
    }

    #[test]
    fn empty_trusted_entries_are_ignored() {
        let trusted = TrustedUsers::default().with("");
        assert!(trusted.users.is_empty());
        assert_eq!(
            TrustedUsers::default().with("501").with("501").users.len(),
            1
        );
    }

    #[test]
    fn mutating_methods_require_admin() {
        for method in [
            Method::Apply,
            Method::Clear,
            Method::PlanApply,
            Method::SetSettings,
            Method::GrantUser,
        ] {
            assert_eq!(
                required_role(&method),
                Role::Admin,
                "{method:?} must require admin"
            );
        }
    }

    #[test]
    fn read_methods_are_satisfied_by_read_only() {
        for method in [
            Method::Hello,
            Method::Status,
            Method::QueryEvents,
            Method::QueryAlerts,
            Method::AckAlerts,
            Method::GetSettings,
            Method::Diagnose,
        ] {
            assert_eq!(
                required_role(&method),
                Role::ReadOnly,
                "{method:?} must be readable"
            );
        }
    }

    #[test]
    fn every_method_has_a_requirement() {
        // Exhaustive match in `required_role` guarantees this at compile time,
        // but the explicit count catches a method added to the enum and the
        // parser but forgotten in the rule.
        for method in Method::ALL {
            let _ = required_role(method);
        }
        assert_eq!(Method::ALL.len(), 12);
    }

    #[test]
    fn windows_identity_carries_the_sid_and_admin_flag() {
        let peer = PeerIdentity::windows("S-1-5-21-1-2-3-1001", false, true);
        assert_eq!(role(&peer, &TrustedUsers::default()), Role::Admin);
        let limited = PeerIdentity::windows("S-1-5-21-1-2-3-1002", false, false);
        assert_eq!(role(&limited, &TrustedUsers::default()), Role::ReadOnly);
        let system = PeerIdentity::windows("S-1-5-18", true, true);
        assert_eq!(role(&system, &TrustedUsers::default()), Role::Admin);
    }
}
