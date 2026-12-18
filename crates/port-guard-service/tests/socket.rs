//! End-to-end tests over a real Unix socket.
//!
//! The unit tests call the handler directly; this file proves the parts in
//! between work: framing, peer credentials from the kernel, the serve loop, and
//! the response travelling back. It needs no privileges, so it runs on every CI
//! runner.

#![cfg(unix)]

use port_guard_events::{RetentionPolicy, ScanConfig, Severity};
use port_guard_ipc::{
    DEFAULT_MAX_FRAME_BYTES, ErrorCode, PeerIdentity, QueryEventsParams, Request, Response,
    Settings, TrustedUsers,
};
use port_guard_service::collector::ObservationScope;
use port_guard_service::pipeline::SharedState;
use port_guard_service::service::{Peer, ServiceContext};
use port_guard_service::{server, transport};
use port_guard_store::EventStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Discards events: these tests exercise transport and authorization, not
/// collection.
struct NullSink;

impl port_guard_service::collector::EventSink for NullSink {
    fn push(&self, _event: port_guard_events::AccessEvent) -> bool {
        true
    }
}

fn settings() -> Settings {
    Settings {
        retention: RetentionPolicy::default(),
        scan: ScanConfig::default(),
        notify_blocked: false,
        notify_min_severity: Severity::Warn,
        observe_all_inbound: false,
    }
}

fn context_for(peer: Peer, trusted: TrustedUsers) -> ServiceContext {
    ServiceContext::new(
        Arc::new(EventStore::in_memory().unwrap()),
        peer,
        trusted,
        settings(),
        Arc::new(SharedState::new(ObservationScope::default())),
        Arc::from(port_guard_service::platform::current()),
        PathBuf::from("/tmp"),
        Arc::new(NullSink),
    )
}

fn exchange_over_socket(socket: &std::path::Path, requests: &[Request]) -> Vec<Response> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    for request in requests {
        let body = serde_json::to_vec(request).unwrap();
        let frame = port_guard_ipc::encode_frame(&body, DEFAULT_MAX_FRAME_BYTES).unwrap();
        stream.write_all(&frame).unwrap();
    }
    stream.flush().unwrap();

    let mut responses = Vec::new();
    for _ in requests {
        let body = port_guard_ipc::read_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES)
            .expect("read response frame");
        responses.push(serde_json::from_slice(&body).expect("response json"));
    }
    responses
}

fn spawn_server(context: ServiceContext, socket: PathBuf) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&socket).unwrap();
        // Serve until the test process ends; the socket is removed on drop.
        let _ = server::serve(&context, listener);
    })
}

#[test]
fn a_real_client_gets_real_peer_credentials_and_a_status() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");

    // The server authorizes from the kernel's credentials, so a trusted list
    // containing the current uid must yield admin. The test binary does not
    // elevate, so the uid is the invoking user's.
    let uid = unsafe { libc_geteuid() };
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let trusted = TrustedUsers::default().with(uid.to_string());
    let context = context_for(peer, trusted);

    let path = socket.clone();
    spawn_server(context, socket.clone());

    // Wait for the socket to appear before connecting.
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let responses = exchange_over_socket(
        &path,
        &[Request::status(1), Request::hello(2), Request::diagnose(3)],
    );
    assert_eq!(responses.len(), 3);
    for (index, response) in responses.iter().enumerate() {
        assert_eq!(response.id, index as u64 + 1, "ids must be echoed in order");
        assert!(response.is_ok(), "{:?}", response.error);
    }
    let status = responses[0].data.clone().unwrap();
    assert!(status["startedMs"].as_u64().unwrap() > 0);
    assert!(status["capabilities"]["protocol"].as_u64().is_some());
}

#[test]
fn the_socket_authorizes_the_real_caller_not_the_socket_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let uid = unsafe { libc_geteuid() };

    // The transport replaced the context's placeholder identity with the real
    // caller's credentials, so what this test observes is the *actual*
    // authorization for whoever runs it:
    //
    // * every local account may read, whatever the file mode says;
    // * only an administrator may mutate, and the socket being 0666 grants
    //   nothing. A machine where the invoking user is not in `admin` proves the
    //   refusal; one where it is cannot, so the assertion below adapts instead of
    //   asserting a role the account does not have.
    //
    // The trusted list deliberately names a *different* account: trusting the
    // caller is not what this test is about.
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let context = context_for(peer, TrustedUsers::default().with("some-other-user"));
    let caller_is_admin = port_guard_service::groups::is_admin_member(uid);

    let path = socket.clone();
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&path).unwrap();
        let _ = server::serve(&context, listener);
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o666, "the endpoint is reachable by local users");

    let responses = exchange_over_socket(
        &socket,
        &[
            Request::status(1),
            Request::new(
                2,
                port_guard_ipc::Method::SetSettings,
                serde_json::to_value(settings()).unwrap(),
            ),
        ],
    );
    assert!(responses[0].is_ok(), "reading must be allowed");
    if caller_is_admin {
        // An administrator may mutate; the point here is that the *socket mode*
        // did not decide it, the peer's group membership did.
        assert!(
            responses[1].is_ok(),
            "an administrator should be allowed to mutate: {:?}",
            responses[1].error
        );
    } else {
        assert_eq!(
            responses[1].error.as_ref().unwrap().code,
            ErrorCode::NotAuthorized,
            "a non-administrator must be refused even though the socket is 0666"
        );
    }
}

#[test]
fn a_page_of_events_survives_the_socket_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let uid = unsafe { libc_geteuid() };
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let context = context_for(peer, TrustedUsers::default().with(uid.to_string()));

    // Seed a row directly; the collector is not involved in this test.
    let ts = port_guard_service::pipeline::now_ms();
    context
        .store()
        .write_rows(&[port_guard_events::EventRow {
            bucket_ms: ts - ts % 10_000,
            source_ip: "203.0.113.5".into(),
            local_ip: "192.168.1.10".into(),
            local_port: 8080,
            protocol: port_guard_events::Protocol::Tcp,
            action: port_guard_events::Action::Block,
            direction: port_guard_events::Direction::In,
            rule_id: "web".into(),
            rule_label: "dev.portguard/r_web_tcp".into(),
            policy_version: "v1".into(),
            origin: port_guard_events::Origin::Pf,
            first_ms: ts,
            last_ms: ts,
            count: 3,
            sample_source_port: 51_234,
            iface: "en0".into(),
            truncated: false,
        }])
        .unwrap();

    let path = socket.clone();
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&path).unwrap();
        let _ = server::serve(&context, listener);
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let params = QueryEventsParams {
        limit: 10,
        ..Default::default()
    };
    let responses = exchange_over_socket(&socket, &[Request::query_events(1, &params).unwrap()]);
    let data = responses[0].data.clone().unwrap();
    let rows = data["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sourceIp"], "203.0.113.5");
    assert_eq!(rows[0]["count"], 3);
    assert_eq!(rows[0]["action"], "block");
    assert_eq!(data["summary"]["total"], 3);
}

#[test]
fn an_oversized_frame_is_refused_and_the_service_survives() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let uid = unsafe { libc_geteuid() };
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let context = context_for(peer, TrustedUsers::default().with(uid.to_string()));
    let path = socket.clone();
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&path).unwrap();
        let _ = server::serve(&context, listener);
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // Announce 8 MiB without sending it: the reader must reject on the prefix.
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(&(8u32 * 1024 * 1024).to_le_bytes())
        .unwrap();
    stream.flush().unwrap();
    let mut body = Vec::new();
    let _ = stream.read_to_end(&mut body);

    // The service must still answer a fresh, valid connection.
    let responses = exchange_over_socket(&socket, &[Request::status(9)]);
    assert_eq!(responses[0].id, 9);
    assert!(responses[0].is_ok());
}

#[test]
fn a_client_that_stalls_is_evicted_and_the_next_one_is_served() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let uid = unsafe { libc_geteuid() };
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let context = context_for(peer, TrustedUsers::default().with(uid.to_string()));
    let path = socket.clone();
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&path).unwrap();
        // A short idle timeout so the test does not wait 30 seconds.
        let _ = server::serve_with_idle_timeout(&context, listener, Duration::from_millis(300));
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // Hold a connection open without sending anything. Requests are handled one
    // at a time, so this would block the service forever without the timeout.
    let stalled = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    std::thread::sleep(Duration::from_millis(500));

    let responses = exchange_over_socket(&socket, &[Request::status(1)]);
    assert!(
        responses[0].is_ok(),
        "the stalled client must have been evicted: {:?}",
        responses[0].error
    );
    drop(stalled);
}

#[test]
fn a_closed_connection_does_not_block_the_next() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let uid = unsafe { libc_geteuid() };
    let peer = Peer {
        identity: PeerIdentity::macos(uid, false),
    };
    let context = context_for(peer, TrustedUsers::default().with(uid.to_string()));
    let path = socket.clone();
    std::thread::spawn(move || {
        let listener = transport::Listener::bind(&path).unwrap();
        let _ = server::serve(&context, listener);
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    for id in 1..4 {
        let responses = exchange_over_socket(&socket, &[Request::status(id)]);
        assert_eq!(responses[0].id, id);
        assert!(responses[0].is_ok());
    }
}

#[test]
fn binding_over_a_live_socket_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    let _listener = transport::Listener::bind(&socket).unwrap();
    let error = match transport::Listener::bind(&socket) {
        Ok(_) => panic!("a second bind must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("正在使用"), "{error}");
}

#[test]
fn a_stale_socket_file_is_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    // A leftover socket with nothing listening must not block startup.
    std::fs::write(&socket, b"stale").unwrap();
    assert!(transport::Listener::bind(&socket).is_ok());
}

#[test]
fn dropping_the_listener_removes_the_socket() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("service.sock");
    {
        let _listener = transport::Listener::bind(&socket).unwrap();
        assert!(socket.exists());
    }
    assert!(!socket.exists(), "the socket file must be cleaned up");
}

/// `geteuid` without pulling `libc` into the test's dependency list.
unsafe fn libc_geteuid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}
