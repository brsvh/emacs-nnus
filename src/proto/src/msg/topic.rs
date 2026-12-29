// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Topic hierarchy list and mutation payloads.

use serde::{Deserialize, Serialize};

use super::common::{default_true, deserialize_explicit_option};

/// Positional column labels returned by `topic.list`.
pub const TOPIC_COLS: [&str; 5] =
    ["tid", "parent", "name", "pos", "hidden"];

/// Positional wire tuple for one `topic.list` row matching
/// [`TOPIC_COLS`].
pub type TopicRowWire = (i64, Option<i64>, String, i64, bool);

/// Result returned by the `topic.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicListResult {
    /// Column labels matching [`TOPIC_COLS`].
    pub cols: Vec<String>,
    /// Positional topic rows.
    pub rows: Vec<TopicRowWire>,
    /// Ordered topic membership triples `[tid, gid, pos]`.
    pub members: Vec<(i64, i64, i64)>,
    /// Whether empty topics are displayed in the current session.
    #[serde(default = "default_true")]
    pub show_empty: bool,
}

/// Parameters for the `topic.create` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct TopicCreateParams {
    /// Unique topic name.
    pub name: String,
    /// Optional parent topic ID (`None` for top-level topic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<i64>,
    /// Optional explicit sibling position (`<= 0` appends).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<i64>,
}

/// Result returned by the `topic.create` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicCreateResult {
    /// Identifier of the newly created topic.
    pub topic_id: i64,
}

/// Parameters for the `topic.rename` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicRenameParams {
    /// Target topic identifier.
    pub topic_id: i64,
    /// New unique topic name.
    pub name: String,
}

/// Parameters for the `topic.delete` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicDeleteParams {
    /// Target topic identifier.
    pub topic_id: i64,
}

/// Parameters for the `topic.move` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct TopicMoveParams {
    /// Explicit group IDs to move, copy, or remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<i64>>,
    /// Case-insensitive wildcard or substring pattern selecting
    /// groups when `targets` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Optional source topic ID when removing from a single topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<i64>,
    /// Destination topic ID (`None` removes memberships).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<i64>,
    /// Keep existing topic memberships when `true` (`T c`/`T C`).
    #[serde(default)]
    pub copy: bool,
}

/// Result returned by the `topic.move` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicMoveResult {
    /// Group IDs affected by the operation.
    pub moved: Vec<i64>,
}

/// Parameters for the `topic.indent` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct TopicIndentParams {
    /// Target topic identifier.
    pub topic_id: i64,
    /// Relative indent direction (`1` indent under previous sibling,
    /// `-1` unindent to grandparent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<i64>,
    /// Optional explicit parent topic ID (`Some(None)` moves to top
    /// level when explicitly serialized as `null`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_explicit_option"
    )]
    pub parent: Option<Option<i64>>,
}

/// Result returned by the `topic.indent` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicIndentResult {
    /// Target topic identifier.
    pub topic_id: i64,
    /// Resulting parent topic identifier (`None` for top-level).
    pub parent: Option<i64>,
}

/// Boolean or `"toggle"` action accepted by `topic.hide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TopicHideMode {
    /// Explicit boolean value.
    Bool(bool),
    /// Action string (`"toggle"`).
    Action(String),
}

/// Parameters for the `topic.hide` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct TopicHideParams {
    /// Optional target topic identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<i64>,
    /// Explicit boolean or `"toggle"` for the target topic's fold
    /// state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<TopicHideMode>,
    /// Explicit boolean or `"toggle"` for displaying empty topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_empty: Option<TopicHideMode>,
}

/// Result returned by the `topic.hide` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicHideResult {
    /// Updated topic identifier, when `topic_id` was provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<i64>,
    /// Resulting `hidden` state of `topic_id`, when updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Resulting session setting for displaying empty topics.
    pub show_empty: bool,
}
