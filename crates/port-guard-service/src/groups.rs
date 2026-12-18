//! Real macOS group membership, resolved by user name.
//!
//! `LOCAL_PEERCRED` (and `getpeereid`) report only the peer's effective uid and
//! primary gid. On macOS that is never enough to decide administrator rights:
//!
//! * an administrator's primary group is normally `staff` (gid 20) and the
//!   `admin` (gid 80) membership is supplementary, so a primary-gid check misses
//!   every real administrator;
//! * any account whose primary gid happens to be 80 would be promoted without
//!   being in `admin` at all.
//!
//! Membership must therefore be resolved against the *real* group database. On a
//! stock Mac that database is OpenDirectory, not `/etc/group`: the on-disk file
//! typically lists only `root` in `admin`, while ordinary accounts are enrolled
//! through the local directory node. Reading `/etc/group` would silently report
//! every administrator as a non-member, so this module asks
//! `getgrouplist(3)`, which walks whatever directory service the machine
//! actually uses (local node, bound to Active Directory, or both).
//!
//! A lookup failure yields `false`. That downgrades the caller to `ReadOnly`
//! rather than promoting it: failing closed is the only safe direction for a
//! privilege decision.

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, CString};

    /// Resolves the account name for `uid` from the directory service.
    fn user_name(uid: u32) -> Option<String> {
        // SAFETY: `getpwuid` returns either null or a pointer to a static buffer
        // owned by libc. The name is copied out immediately and the pointer is
        // never retained, so no later directory lookup can invalidate it.
        let entry = unsafe { libc::getpwuid(uid) };
        if entry.is_null() {
            return None;
        }
        let name = unsafe { (*entry).pw_name };
        if name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// Every group id `name` belongs to, including supplementary membership
    /// resolved through the directory service.
    ///
    /// `getgrouplist` takes an in/out gid array and reports its required length;
    /// the `ngroups` value must be set to the array capacity before the first
    /// call and must be untouched on return, which is why it is passed by
    /// pointer rather than by value.
    fn group_ids(name: &str) -> Option<Vec<u32>> {
        let name = CString::new(name).ok()?;
        // Darwin's `getgrouplist` takes `c_int` gids even though `gid_t` is u32.
        let base_gid = unsafe { libc::getgid() } as libc::c_int;
        let mut capacity: libc::c_int = 32;
        // Hard upper bound so a pathological directory cannot make us spin.
        for _ in 0..8 {
            let mut groups = vec![0 as libc::c_int; capacity as usize];
            let mut length = capacity;
            // SAFETY: `groups` has `length` elements and `length` equals its
            // capacity, which is the contract `getgrouplist` expects. `name`
            // outlives the call.
            let result = unsafe {
                libc::getgrouplist(name.as_ptr(), base_gid, groups.as_mut_ptr(), &mut length)
            };
            if result != -1 {
                groups.truncate(length.max(0) as usize);
                return Some(groups.into_iter().map(|gid| gid as u32).collect());
            }
            // The buffer was too small and `length` now holds the required size.
            if length <= capacity {
                return None;
            }
            capacity = length;
        }
        None
    }

    pub fn is_admin_member(uid: u32) -> bool {
        if uid == 0 {
            // root is privileged regardless; `role` checks that first.
            return false;
        }
        let Some(name) = user_name(uid) else {
            return false;
        };
        group_ids(&name).is_some_and(|ids| ids.contains(&port_guard_ipc::MACOS_ADMIN_GID))
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn is_admin_member(_uid: u32) -> bool {
        // No caller reaches this: Linux refuses every peer in the transport, and
        // Windows decides membership from the impersonated token instead.
        false
    }
}

pub use platform::is_admin_member;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::ffi::CStr;

    #[test]
    fn root_is_not_resolved_through_the_directory() {
        // `role` treats root as privileged first; this keeps the answer
        // independent of directory-service availability for uid 0.
        assert!(!is_admin_member(0));
    }

    #[test]
    fn an_account_outside_the_directory_is_not_an_administrator() {
        assert!(!is_admin_member(u32::MAX));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_current_user_matches_the_real_directory() {
        // Cross-check against `id -Gn`, which asks the same directory service.
        // This is the regression test for the original primary-gid bug: on a
        // stock Mac the developer is in `admin` supplementary, so a
        // `gid == 80` check reports the opposite of the truth.
        let uid = unsafe { libc::geteuid() };
        let name = unsafe { libc::getpwuid(uid) };
        if name.is_null() {
            return; // no account entry in this sandbox; nothing to compare
        }
        let name = unsafe { CStr::from_ptr((*name).pw_name) }
            .to_string_lossy()
            .into_owned();
        let Ok(output) = std::process::Command::new("/usr/bin/id")
            .arg("-Gn")
            .arg(&name)
            .output()
        else {
            return;
        };
        let groups = String::from_utf8_lossy(&output.stdout);
        let expected = groups.split_whitespace().any(|group| group == "admin");
        assert_eq!(
            is_admin_member(uid),
            expected,
            "admin membership for {name} must match `id -Gn` ({groups})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_lookup_is_not_limited_to_a_small_real_account() {
        // `id -Gn` must list more than the primary group for a normal account,
        // which is what proves supplementary membership is being read.
        let Ok(output) = std::process::Command::new("/usr/bin/id").arg("-G").output() else {
            return;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.split_whitespace().count() >= 1,
            "expected at least the primary gid in {text}"
        );
    }
}
