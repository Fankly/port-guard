//! The SQLite adapter for the event database.
//!
//! `port-guard-events` owns the types, the SQL text and the rules; this crate
//! owns the driver, the transactions and the row mapping. Splitting them keeps
//! the core testable without a database while still having exactly one place
//! that knows how a row becomes a struct.

pub mod store;

pub use store::{AuditEntry, EventStore, GapRow, WriteStats, chunk_rows};
