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
    inner: (),
}

impl Listener {
    /// Binds the platform endpoint. `path` is the socket path on macOS and is
    /// unused on Windows, where the pipe name is fixed.
    pub fn bind(path: &std::path::Path) -> Result<Self> {
        #[cfg(unix)]
        {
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
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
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
            anyhow::bail!("Windows 命名管道传输尚未在此构建中启用（见实现方案 §8.1）")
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
            let _ = &self.inner;
            anyhow::bail!("Windows 命名管道传输尚未在此构建中启用")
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

/// The platform stream, so timeouts and reads go to the same handle.
#[cfg(unix)]
pub enum Stream {
    Unix(std::os::unix::net::UnixStream),
}

#[cfg(windows)]
pub enum Stream {}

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
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("Windows 管道尚未启用"))
    }
}

#[cfg(windows)]
impl Write for Stream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("Windows 管道尚未启用"))
    }

    fn flush(&mut self) -> io::Result<()> {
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
    fn set_read_timeout(&self, _timeout: Option<std::time::Duration>) -> Result<()> {
        Ok(())
    }
}

/// Reads the connecting process's uid/gid from `LOCAL_PEERCRED`.
///
/// If the kernel will not report credentials we return an empty identity, which
/// `port_guard_ipc::role` maps to `Unknown` — every method is then refused. That
/// is the safe direction of failure: we never fall back to "assume admin".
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
    // The peer's primary gid is the first supplementary group in the structure.
    PeerIdentity::macos(cred.cr_uid, cred.cr_groups[0])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn peer_credentials(_stream: &std::os::unix::net::UnixStream) -> PeerIdentity {
    // Only reached by developer tooling on Linux; refusing is the safe default.
    PeerIdentity::default()
}

#[cfg(test)]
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
