//! Minifleet drives message-delivery scenarios against a small Burrow fleet
//! reached through Reef.

#![forbid(unsafe_code)]

mod check;
mod client;
mod config;
mod proxy;
mod report;
mod rows;
mod scenarios;
mod trace;

pub use check::{once, turns_allowed};
pub use client::Fleet;
pub use config::Config;
pub use proxy::{Proxy, ProxyOpts};
pub use report::Report;
pub use scenarios::run;
pub use trace::Sink;
