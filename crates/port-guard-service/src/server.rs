//! Listener loop and connection handling.
//!
//! One connection is handled at a time. That is a deliberate choice, not a
//! limitation: the only client is the local app, requests are short, and
//! serializing them removes every ordering question between a policy change and
//! a query that follows it. A second app instance queues rather than corrupting
//! state.

use crate::service::ServiceContext;
use anyhow::{Context, Result};
use port_guard_ipc::{DEFAULT_MAX_FRAME_BYTES, ErrorCode, FrameError, Request, Response, RpcError};
use std::io::ErrorKind;
use std::time::Duration;

/// How long a connected client may stay silent before its connection is closed.
///
/// Without this, a crashed app that left its socket open would block every later
/// request for the lifetime of the service, because requests are handled one at a
/// time. Timing out is what turns that into a recoverable state.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub fn serve(context: &ServiceContext, listener: crate::transport::Listener) -> Result<()> {
    serve_with_idle_timeout(context, listener, DEFAULT_IDLE_TIMEOUT)
}

pub fn serve_with_idle_timeout(
    context: &ServiceContext,
    listener: crate::transport::Listener,
    idle_timeout: Duration,
) -> Result<()> {
    loop {
        let mut connection = match listener.accept() {
            Ok(Some(connection)) => connection,
            Ok(None) => return Ok(()),
            Err(error) => {
                // A failed accept (e.g. EINTR or a peer that vanished during the
                // handshake) must not kill the service.
                eprintln!("accept: {error:#}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        // On Darwin, setting SO_RCVTIMEO on a socket whose peer has already
        // disconnected fails with EINVAL. That is harmless: the next read returns
        // EOF immediately, so there is nothing to time out. Any other failure is
        // real (the connection cannot be evicted for idleness) and is logged.
        if let Err(error) = connection.set_idle_timeout(idle_timeout) {
            let benign = error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::InvalidInput);
            if !benign {
                eprintln!("无法设置连接空闲超时({idle_timeout:?}): {error:#}");
            }
        }
        loop {
            let body = match connection.read_frame(DEFAULT_MAX_FRAME_BYTES) {
                Ok(body) => body,
                Err(FrameError::Closed) => break,
                // Idle for longer than the timeout: drop this connection so the
                // next client is not blocked behind a dead one.
                Err(FrameError::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break;
                }
                Err(error) => {
                    // Framing errors are reported to the peer when possible, then
                    // the connection is dropped: after a bad length the stream is
                    // no longer trustworthy.
                    let response = Response::failed(
                        0,
                        RpcError::new(ErrorCode::InvalidRequest, error.to_string()),
                    );
                    let _ = connection
                        .write_frame(&serde_json::to_vec(&response)?, DEFAULT_MAX_FRAME_BYTES);
                    break;
                }
            };

            let response = match serde_json::from_slice::<Request>(&body) {
                Ok(request) => crate::handler::handle(context, &connection.peer, &request),
                Err(error) => Response::failed(
                    0,
                    RpcError::new(
                        ErrorCode::InvalidRequest,
                        format!("请求不是合法 JSON: {error}"),
                    ),
                ),
            };
            let encoded = serde_json::to_vec(&response).context("无法编码响应")?;
            connection
                .write_frame(&encoded, DEFAULT_MAX_FRAME_BYTES)
                .context("无法写回响应")?;
        }
    }
}

/// A single request/response exchange, used by the app's client and by tests.
pub fn exchange(
    context: &ServiceContext,
    peer: &port_guard_ipc::PeerIdentity,
    request: &Request,
) -> Result<Response> {
    let body = serde_json::to_vec(request)?;
    let mut buffer = Vec::new();
    port_guard_ipc::write_frame(&mut buffer, &body, DEFAULT_MAX_FRAME_BYTES)?;
    let mut reader = std::io::Cursor::new(buffer);
    let decoded: Request = port_guard_ipc::read_json_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(crate::handler::handle(context, peer, &decoded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_support;
    use port_guard_ipc::Method;

    #[test]
    fn a_round_trip_through_the_frame_boundary_works() {
        let context = test_support::context();
        let response = exchange(
            &context,
            &test_support::admin_peer().identity,
            &Request::status(7),
        )
        .unwrap();
        assert_eq!(response.id, 7);
        assert!(response.is_ok());
    }

    #[test]
    fn a_request_id_is_echoed_even_for_an_error() {
        let context = test_support::context();
        let request = Request::new(
            4242,
            Method::QueryEvents,
            serde_json::json!({"limit": 99999}),
        );
        let response = exchange(&context, &test_support::admin_peer().identity, &request).unwrap();
        assert_eq!(response.id, 4242);
        assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn the_frame_boundary_rejects_a_body_that_is_not_a_request() {
        let mut buffer = Vec::new();
        port_guard_ipc::write_frame(&mut buffer, b"[]", DEFAULT_MAX_FRAME_BYTES).unwrap();
        let mut cursor = std::io::Cursor::new(buffer);
        let decoded: Result<Request, _> =
            port_guard_ipc::read_json_frame(&mut cursor, DEFAULT_MAX_FRAME_BYTES);
        assert!(decoded.is_err());
    }
}
