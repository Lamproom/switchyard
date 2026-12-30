//! Shared pieces of Switchyard: config, manifests, the snapshot model, the
//! socket protocol, schedules, error matchers, search ranking and Hyprland queries.

pub mod agent_storage;
pub mod config;
pub mod errors;
pub mod grid;
pub mod history;
pub mod hypr;
pub mod inspect;
pub mod keys;
pub mod line;
pub mod logtail;
pub mod manifest;
pub mod model;
pub mod overview;
pub mod paths;
pub mod press;
pub mod probe;
pub mod protocol;
pub mod schedule;
pub mod search;
pub mod serve;
pub mod size;
pub mod status;
pub mod summary;
pub mod transport;
pub mod wire;

use serde::{Deserialize, Serialize};

/// Something wrong with a config or manifest file, shown on the board.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Problem {
    pub file: String,
    pub message: String,
}
