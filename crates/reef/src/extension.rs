//! What another binary can add to Reef: the `reef` binary runs with none,
//! and one that links this crate passes its own to [`crate::cli::run`].

use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

use fleet::filter::Filter;
use serde_json::Value;

/// Reef calls it on the task that owns its state, so it must not block.
pub trait Extension: Debug + Send + Sync {
    /// It is reached at `/api/extensions/<name>`.
    fn name(&self) -> &str;
    /// The answer to a signed-in device's `GET`, or to its `POST` of `edit`.
    fn answer(&self, edit: Option<&Value>) -> Result<Value, String>;
    /// What phones and Find leave out, asked at start and after each edit.
    /// Recording and messages between agents go on as they were, and a
    /// desktop, which has the same [`Filter`] to set, is sent everything.
    fn filter(&self) -> Option<Arc<dyn Filter>>;
}

/// Makes an extension, given Reef's data dir to keep its file in.
pub type Make = fn(&Path) -> Arc<dyn Extension>;
