//! The Port Guard privileged service.
//!
//! Responsibilities, in order of importance:
//!
//! 1. Mount this software's firewall rules and nothing else.
//! 2. Collect firewall decisions continuously and never lose one silently.
//! 3. Serve the desktop app over a local, authenticated endpoint.
//!
//! The crate is split so that the parts which are hard to test on a developer
//! machine (kernel access, rule mounting) are thin, and the parts that carry the
//! logic (authorization, framing, aggregation, querying) are testable anywhere.
//!
//! | module | testable without privileges |
//! | --- | --- |
//! | [`handler`] | yes: full request/response coverage |
//! | [`pipeline`] | yes: queue, counters, threads |
//! | [`collector`] | yes: trait, health, stop flag |
//! | [`transport`] | partly: framing and peer credentials |
//! | [`platform`] | no: needs root / a real firewall |

pub mod collector;
pub mod groups;
pub mod handler;
pub mod pipeline;
pub mod platform;
pub mod server;
pub mod service;
pub mod transport;

pub use platform::UnsupportedPlatform;
pub use service::{Peer, Platform, PolicyRequest, PolicyService, ServiceContext};
