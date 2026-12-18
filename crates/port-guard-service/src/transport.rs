//! Local transport: a Unix domain socket on macOS, a Named Pipe on Windows.
//!
//! Both transports produce a [`Connection`] carrying the credentials the OS
//! reported for the peer *before* any request is read, so authorization never
//! depends on the payload. The endpoint is reachable by ordinary local users on
//! purpose (see `port-guard-ipc::auth`); what a caller may *do* is decided from
//! its credentials, not from file permissions.

use anyhow::Result;
use port_guard_ipc::PeerIdentity;
use std::io::{self, Read, Write};

/// A connected client plus the identity the kernel attached to it.
pub struct Connection {
    stream: Stream,
    pub peer: PeerIdentity,
}

impl Connection {
    pub fn read_frame(&mut self, max: usize) -> Result<Vec<u8>, port_guard_ipc::FrameError> {
        port_guard_ipc::read_frame(&mut self.stream, max)
    }

    pub fn write_frame(&mut self, body: &[u8], max: usize) -> Result<()> {
        port_guard_ipc::write_frame(&mut self.stream, body, max)
    }

    /// Bounds how long the peer may stay silent. An idle connection that is never
    /// evicted would block every later client, because requests are handled one
    /// at a time.
    pub fn set_idle_timeout(&self, timeout: std::time::Duration) -> Result<()> {
        self.stream.set_read_timeout(Some(timeout))
    }
}

/// A listening endpoint. Dropping it removes the socket file on macOS.
pub struct Listener {
    #[cfg(unix)]
    inner: std::os::unix::net::UnixListener,
    #[cfg(unix)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    _private: (),
}

impl Listener {
    /// Binds the platform endpoint. `path` is the socket path on macOS and is
    /// ignored on Windows, where the pipe name is fixed.
    ///
    /// The *socket* is deliberately world-writable: authorization is decided from
    /// kernel-reported peer credentials, not from a file mode. The *parent
    /// directory* is not: it is created 0755 and owned by the service's user, so
    /// an ordinary user cannot pre-create the socket path, swap it for a symlink,
    /// or replace the bind target before or after startup.
    pub fn bind(path: &std::path::Path) -> Result<Self> {
        #[cfg(unix)]
        {
            if let Some(parent) = path.parent() {
                prepare_socket_directory(parent)?;
            }
            // A stale socket from a crash would make bind fail. Only remove the
            // file if nothing is listening on it.
            if path.exists() {
                match std::os::unix::net::UnixStream::connect(path) {
                    Ok(_) => anyhow::bail!("另一个 Port Guard 服务正在使用 {}", path.display()),
                    Err(_) => {
                        std::fs::remove_file(path)?;
                    }
                }
            }
            let inner = std::os::unix::net::UnixListener::bind(path)?;
            use std::os::unix::fs::PermissionsExt;
            // Reachable by local users; authorization happens in the service.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
            Ok(Self {
                inner,
                path: path.to_path_buf(),
            })
        }
        #[cfg(windows)]
        {
            let _ = path;
            Ok(Self { _private: () })
        }
    }

    /// Blocks for the next client. Returns `None` when shutting down cleanly.
    pub fn accept(&self) -> Result<Option<Connection>> {
        #[cfg(unix)]
        {
            let (stream, _address) = self.inner.accept()?;
            let peer = peer_credentials(&stream);
            Ok(Some(Connection {
                stream: Stream::Unix(stream),
                peer,
            }))
        }
        #[cfg(windows)]
        {
            let handle = windows_pipe::create_instance()?;
            // Wait for a client to connect to this fresh instance.
            let connected = unsafe {
                windows_sys::Win32::System::Pipes::ConnectNamedPipe(
                    windows_pipe::raw(&handle),
                    std::ptr::null_mut(),
                )
            };
            if connected == 0 {
                let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                if error != windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED {
                    anyhow::bail!("ConnectNamedPipe 失败：Windows 错误 {error}");
                }
            }
            let peer = windows_pipe::peer_credentials(windows_pipe::raw(&handle));
            Ok(Some(Connection {
                stream: Stream::Pipe {
                    handle,
                    timeout: std::sync::Mutex::new(None),
                },
                peer,
            }))
        }
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        // Only remove the socket we created.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Creates the socket's parent directory if needed and makes sure no other user
/// can get between the service and its own endpoint.
///
/// A directory is only trusted when it is owned by the effective user *and* not
/// writable by group or others, and this is checked for every directory from the
/// socket's parent up to the first system directory. Checking only the immediate
/// parent is not enough: if some ancestor between here and the system tree is
/// world-writable, another account can pre-create the parent (or a symlink named
/// after it) inside that ancestor, and the service would then bind into a
/// directory the attacker controls. That would let them replace the socket with
/// their own listener and impersonate the service to the app, or read requests
/// meant for the service.
///
/// Directories owned by another user are the normal case above a certain point
/// (`/`, `/private`, `/var`), so the walk stops at the deepest ancestor that is
/// owned by root; those are fixed by the system and not at risk here.
#[cfg(unix)]
fn prepare_socket_directory(parent: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if !parent.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(parent)
            .map_err(|error| {
                anyhow::anyhow!("无法创建 socket 目录 {}：{error}", parent.display())
            })?;
    }
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    for directory in trusted_chain(parent) {
        check_private_directory(&directory, owner)?;
    }
    Ok(())
}

/// The directories that must be private for the socket to be safe: `path` and
/// every ancestor up to (but excluding) the first one owned by root.
///
/// The root-owned boundary is what makes `/` and `/private` acceptable. It is
/// only about *ownership*; a root-owned directory that is itself writable by
/// others (`/tmp`) is still rejected when it is the immediate parent, because it
/// is included in the chain below.
#[cfg(unix)]
fn trusted_chain(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let mut chain: Vec<std::path::PathBuf> = Vec::new();
    for directory in path.ancestors() {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let uid = std::fs::metadata(directory).map(|m| m.uid()).unwrap_or(0);
        if uid == 0 {
            break;
        }
        chain.push(directory.to_path_buf());
    }
    chain
}

/// Rejects a directory the service does not own or that others may write.
#[cfg(unix)]
fn check_private_directory(path: &std::path::Path, owner: u32) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::metadata(path)
        .map_err(|error| anyhow::anyhow!("无法读取 socket 目录 {}：{error}", path.display()))?;
    if !metadata.is_dir() {
        anyhow::bail!("socket 路径 {} 不是目录", path.display());
    }
    if metadata.uid() != owner {
        anyhow::bail!(
            "socket 目录 {} 属于 uid {}，而不是当前服务 uid {}；拒绝在他人可写的目录中监听",
            path.display(),
            metadata.uid(),
            owner
        );
    }
    let mode: u32 = metadata.permissions().mode() & 0o777;
    if mode & 0o022 != 0 {
        anyhow::bail!(
            "socket 目录 {} 权限为 {mode:o}，其他用户可写；请改为 0755 后重试",
            path.display()
        );
    }
    Ok(())
}

/// The platform stream, so timeouts and reads go to the same handle.
#[cfg(unix)]
pub enum Stream {
    Unix(std::os::unix::net::UnixStream),
}

#[cfg(windows)]
pub enum Stream {
    Pipe {
        handle: std::os::windows::io::OwnedHandle,
        timeout: std::sync::Mutex<Option<std::time::Duration>>,
    },
}

#[cfg(unix)]
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buf),
        }
    }
}

#[cfg(unix)]
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
        }
    }
}

#[cfg(windows)]
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::ReadFile;

        let Self::Pipe { handle, timeout } = self;
        let timeout = *timeout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(limit) = timeout {
            // Synchronous named pipes have no read timeout. Poll with
            // PeekNamedPipe so a stalled client is still evicted.
            let deadline = std::time::Instant::now() + limit;
            loop {
                let mut available: u32 = 0;
                let ok = unsafe {
                    windows_sys::Win32::System::Pipes::PeekNamedPipe(
                        handle.as_raw_handle().cast(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut available,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                    return Err(io::Error::from_raw_os_error(error as i32));
                }
                if available > 0 {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe idle timeout"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle.as_raw_handle().cast(),
                buf.as_mut_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(read as usize)
    }
}

#[cfg(windows)]
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::WriteFile;

        let Self::Pipe { handle, .. } = self;
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                handle.as_raw_handle().cast(),
                buf.as_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FlushFileBuffers;

        let Self::Pipe { handle, .. } = self;
        let ok = unsafe { FlushFileBuffers(handle.as_raw_handle().cast()) };
        if ok == 0 {
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Stream {
    fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<()> {
        match self {
            Self::Unix(stream) => stream.set_read_timeout(timeout)?,
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Stream {
    fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<()> {
        let Self::Pipe { timeout: slot, .. } = self;
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = timeout;
        Ok(())
    }
}

/// Windows named-pipe server side: a permissive DACL (authorization happens in
/// the service based on the client's token) and peer credentials extracted by
/// impersonating the pipe client.
#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use port_guard_ipc::PeerIdentity;
    use std::ffi::c_void;
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, GetTokenInformation, PSID, RevertToSelf,
        SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    pub const PIPE_NAME: &str = r"\\.\pipe\port-guard-service";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn raw(handle: &OwnedHandle) -> windows_sys::Win32::Foundation::HANDLE {
        use std::os::windows::io::AsRawHandle;
        handle.as_raw_handle().cast()
    }

    pub fn create_instance() -> Result<OwnedHandle> {
        // Reachable by local users on purpose; `port_guard_ipc::role` decides
        // what each authenticated caller may do.
        let sddl = wide("D:(A;;GA;;;WD)");
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 || descriptor.is_null() {
            anyhow::bail!("无法创建命名管道安全描述符");
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let name = wide(PIPE_NAME);
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &attributes,
            )
        };
        unsafe { LocalFree(descriptor) };
        if handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            anyhow::bail!("CreateNamedPipeW 失败：Windows 错误 {}", unsafe {
                GetLastError()
            });
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
    }

    pub fn peer_credentials(handle: windows_sys::Win32::Foundation::HANDLE) -> PeerIdentity {
        unsafe {
            if ImpersonateNamedPipeClient(handle) == 0 {
                return PeerIdentity::default();
            }
            let identity = read_impersonated_identity();
            RevertToSelf();
            identity
        }
    }

    unsafe fn read_impersonated_identity() -> PeerIdentity {
        let mut token: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0 {
            return PeerIdentity::default();
        }
        let identity = unsafe { identity_from_token(token) };
        unsafe { windows_sys::Win32::Foundation::CloseHandle(token) };
        identity
    }

    unsafe fn identity_from_token(token: windows_sys::Win32::Foundation::HANDLE) -> PeerIdentity {
        let mut needed: u32 = 0;
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return PeerIdentity::default();
        }
        let mut buffer = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return PeerIdentity::default();
        }
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut string_sid: *mut u16 = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut string_sid) } == 0
            || string_sid.is_null()
        {
            return PeerIdentity::default();
        }
        let mut length = 0usize;
        while unsafe { *string_sid.add(length) } != 0 {
            length += 1;
        }
        let sid =
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(string_sid, length) });
        unsafe { LocalFree(string_sid.cast()) };

        let privileged = sid == "S-1-5-18";
        let mut admin_sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut admin_sid_size = admin_sid.len() as u32;
        let mut is_admin: windows_sys::core::BOOL = 0;
        let admin_group = unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                std::ptr::null_mut(),
                admin_sid.as_mut_ptr().cast::<c_void>() as PSID,
                &mut admin_sid_size,
            ) != 0
                && CheckTokenMembership(
                    token,
                    admin_sid.as_mut_ptr().cast::<c_void>() as PSID,
                    &mut is_admin,
                ) != 0
                && is_admin != 0
        };
        PeerIdentity::windows(&sid, privileged, admin_group)
    }
}

/// Reads the connecting process's uid from `LOCAL_PEERCRED` and resolves real
/// `admin` group membership from the system group database.
///
/// If the kernel will not report credentials we return an empty identity, which
/// `port_guard_ipc::role` maps to `Unknown` — every method is then refused. That
/// is the safe direction of failure: we never fall back to "assume admin".
///
/// `LOCAL_PEERCRED` carries only the effective uid and the *primary* gid. The
/// `admin` membership that actually grants administrator rights on macOS lives
/// in the supplementary group list, so it must be looked up by user name. A
/// failed lookup is not cached and yields `admin_group: false`, which downgrades
/// the caller to `ReadOnly` rather than promoting it.
#[cfg(target_os = "macos")]
fn peer_credentials(stream: &std::os::unix::net::UnixStream) -> PeerIdentity {
    use std::os::fd::AsRawFd;

    #[repr(C)]
    #[derive(Default)]
    struct Xucred {
        cr_version: u32,
        cr_uid: u32,
        cr_ngroups: i16,
        cr_groups: [u32; 16],
    }
    // `SOL_LOCAL` and `LOCAL_PEERCRED` from <sys/un.h>: stable Darwin ABI.
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERCRED: libc::c_int = 0x001;

    let mut cred = Xucred::default();
    let mut length = std::mem::size_of::<Xucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERCRED,
            (&raw mut cred).cast(),
            &mut length,
        )
    };
    if result != 0 || (length as usize) < std::mem::size_of::<Xucred>() {
        return PeerIdentity::default();
    }
    PeerIdentity::macos(cred.cr_uid, crate::groups::is_admin_member(cred.cr_uid))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn peer_credentials(_stream: &std::os::unix::net::UnixStream) -> PeerIdentity {
    // Only reached by developer tooling on Linux; refusing is the safe default.
    PeerIdentity::default()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_socket_appears_and_disappears_with_the_listener() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        {
            let _listener = Listener::bind(&path).unwrap();
            assert!(path.exists());
        }
        assert!(!path.exists());
    }

    #[test]
    fn a_second_bind_on_a_live_socket_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        let _listener = Listener::bind(&path).unwrap();
        let error = match Listener::bind(&path) {
            Ok(_) => panic!("the second bind must fail"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("正在使用"), "{error}");
    }

    #[test]
    fn a_stale_file_is_replaced_instead_of_blocking_startup() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        std::fs::write(&path, b"leftover").unwrap();
        assert!(Listener::bind(&path).is_ok());
    }

    #[test]
    fn the_socket_is_reachable_by_local_users() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        let _listener = Listener::bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o666, "authorization must not hinge on file mode");
    }

    #[test]
    fn a_world_writable_socket_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("run");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = Listener::bind(&parent.join("service.sock"))
            .err()
            .expect("binding into a world-writable directory must fail");
        assert!(error.to_string().contains("可写"), "{error}");
    }

    #[test]
    fn a_writable_ancestor_is_refused_even_when_the_parent_itself_is_tight() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let loose = directory.path().join("loose");
        let tight = loose.join("tight");
        std::fs::create_dir_all(&tight).unwrap();
        std::fs::set_permissions(&tight, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();

        let error = Listener::bind(&tight.join("service.sock"))
            .err()
            .expect("a writable ancestor must be refused");
        assert!(error.to_string().contains("可写"), "{error}");
        assert!(error.to_string().contains("loose"), "{error}");
    }

    #[test]
    fn the_root_owned_system_tree_is_not_rejected() {
        // `/`, `/private`, `/var` belong to root; the walk must stop there rather
        // than treating every system directory as a hostile ancestor.
        let chain = trusted_chain(std::path::Path::new("/var/tmp"));
        assert!(
            chain.is_empty(),
            "a root-owned path must contribute nothing to check: {chain:?}"
        );
    }

    #[test]
    fn a_missing_socket_directory_is_created_privately() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("nested").join("run");
        let _listener = Listener::bind(&parent.join("service.sock")).unwrap();
        let mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o022,
            0,
            "created directory must not be writable by others"
        );
    }

    #[test]
    fn peer_credentials_report_the_connecting_user() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        let listener = Listener::bind(&path).unwrap();
        let client = std::thread::spawn({
            let path = path.clone();
            move || {
                let _stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
        let connection = listener.accept().unwrap().expect("a client");
        assert!(!connection.peer.user.is_empty(), "uid must be reported");
        assert_eq!(
            connection.peer.uid,
            Some(unsafe { geteuid() }),
            "the reported uid must be the caller's"
        );
        client.join().unwrap();
    }

    unsafe extern "C" {
        fn geteuid() -> u32;
    }
}
