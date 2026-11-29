//! Cross-hall work (standalone P4): the hall head, the persistent inbound
//! queue, direction grants, hop and rate limits, the audit trail, and the
//! sender-side outbox. Rules follow TaroBird's, written fresh for OneHall:
//!
//! * authorization is per direction and set at the receiver, revocable;
//! * every dispatch carries origin hall, origin member, request id and hop
//!   count; more than [`MAX_HOPS`] is refused;
//! * each source may send [`RATE_LIMIT_PER_MINUTE`] accepted requests a minute;
//! * every decision is written to the audit trail;
//! * `send` is idempotent by request id, `wait` can be repeated with the same
//!   id; a running turn is never interrupted ("queue" and "steer" differ);
//! * after a forced stop or restart, work that was running is marked
//!   `interrupted` and is never run again by itself;
//! * the sender can stop work it sent: the receiver ends the whole process
//!   group and the result is `stopped_by_sender`.
//!
//! The wire is [`wire::Frame`] over whatever [`engine::Net`] provides; the
//! server's WebSocket link is one implementation, a loopback is another.
pub mod api;
pub mod engine;
pub mod files;
pub mod join;
pub mod model;
pub mod runner;
pub mod store;
pub mod uploads;
pub mod wire;
pub mod xfer;
pub mod xfer_store;

#[cfg(test)]
mod tests;

/// A dispatch may be forwarded across halls at most this many times.
pub const MAX_HOPS: i64 = 3;
/// Accepted requests per source (origin hall + origin member) per minute.
pub const RATE_LIMIT_PER_MINUTE: i64 = 10;
