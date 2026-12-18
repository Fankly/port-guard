//! Framing and protocol types for the Port Guard service socket/pipe.
//!
//! Two things are separated deliberately:
//!
//! - [`frame`] is pure byte plumbing: a 4-byte little-endian length prefix and a
//!   JSON body, with a hard cap. It never parses a request.
//! - [`protocol`] is the typed request/response surface and the authorization
//!   rule for each method.
//!
//! The transport (Unix socket, Named Pipe) lives in the service and the app, so
//! this crate stays free of platform code and can be tested anywhere.

pub mod auth;
pub mod frame;
pub mod protocol;

pub use auth::{
    MACOS_ADMIN_GID, MACOS_ADMIN_GROUP, PeerIdentity, Role, TrustedUsers, group_members,
    required_role, role,
};
pub use frame::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, LENGTH_PREFIX_BYTES, decode_frame, encode_frame,
    read_frame, read_json_frame, write_frame, write_json_frame,
};
pub use port_guard_events::EventSummary;
pub use protocol::{
    ALERT_PAGE_LIMIT, ApplyPlan, ApplyResult, Diagnostic, EVENT_PAGE_LIMIT, ErrorCode,
    MIN_SUPPORTED_PROTOCOL, Method, PROTOCOL_VERSION, PortStateOutcome, QueryAlertsParams,
    QueryAlertsResult, QueryEventsParams, QueryEventsResult, Request, Response, RpcError,
    ServiceCapabilities, ServiceStatus, Settings, ack_ids, check_protocol,
};
