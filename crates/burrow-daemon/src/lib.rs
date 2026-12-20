//! Burrow: a daemon that speaks the Paseo WebSocket protocol (v1).
//!
//! Phase 0 serves the handshake, owned subscriptions, the socket lease and
//! the directory and timeline reads a client makes on connect, from an
//! in-memory store. See `docs/design.md` for the architecture and roadmap.

#![forbid(unsafe_code)]

pub mod agent_requests;
pub mod agents;
pub mod archive_lists;
pub mod attachments;
pub mod auth;
pub mod checkout_diff;
pub mod client;
pub mod clock;
pub mod coalesce;
pub mod commands;
pub mod connection;
pub mod daemon;
pub mod daemon_requests;
pub mod discovery;
pub mod find;
pub mod git;
pub mod handlers;
pub mod handoff;
pub mod home;
pub mod home_lock;
pub mod ids;
pub mod import_sessions;
pub mod labels;
pub mod mcp;
pub mod paseo_import;
pub mod paseo_lock;
pub mod persist;
pub mod project_key;
pub mod projection;
pub mod push;
mod reply_images;
pub mod router;
pub mod schedules;
pub mod seed;
pub mod server;
pub mod setup;
pub mod status;
pub mod store;
pub mod subscriptions;
pub mod suggest;
pub mod suggestions;
pub mod synced;
pub mod terminals;
pub mod text_match;
pub mod timeline;
pub mod workspace_requests;
pub mod worktrees;

pub use daemon::{Config, DEFAULT_LISTEN, Daemon};
pub use server::{Running, start};
