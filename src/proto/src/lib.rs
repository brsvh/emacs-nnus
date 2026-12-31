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

//! Zero-I/O 18-byte IPC wire framing and RPC payload schema (L0).
//!
//! `nnus-proto` defines the full-duplex Unix domain socket protocol
//! shared by `nnusd`, `nnusctl`, and the GNU Emacs `nnus` frontend.
//! Every wire frame begins with a fixed 18-byte [`FrameHeader`]:
//!
//! - bytes `0..8`: ASCII lowercase hexadecimal JSON payload length
//!   (capped at [`MAX_JSON_BYTES`] = 4 MiB);
//! - bytes `8..16`: ASCII lowercase hexadecimal binary blob length
//!   (capped at [`MAX_BLOB_BYTES`] = 64 MiB);
//! - byte `16`: [`FrameKind`] tag (`0x01` request, `0x02` response,
//!   `0x03` unsolicited server event);
//! - byte `17`: trailing newline (`b'\n'`).
//!
//! Payloads above [`STAGE_THRESHOLD_BYTES`] (32 KiB) bypass in-band
//! blobs via per-session `tmpfs` staging files when available.
//!
//! # Examples
//!
//! ```
//! use nnus_proto::{FrameHeader, FrameKind};
//!
//! let hdr = FrameHeader::new(FrameKind::Request, 42, 0)?;
//! let wire = hdr.encode()?;
//! assert_eq!(FrameHeader::decode(&wire)?, hdr);
//! # Ok::<(), nnus_proto::ProtoError>(())
//! ```

mod error;
mod frame;
mod msg;

pub use error::ProtoError;
pub use frame::{
    FrameHeader, FrameKind, HEADER_LEN, MAX_BLOB_BYTES,
    MAX_JSON_BYTES, PROTOCOL_VERSION, RawFrame,
    STAGE_THRESHOLD_BYTES,
};
pub use msg::{
    AgentCategoryWire, AgentFetchParams, AgentFetchResult,
    AgentPolicyOpWire, AgentPolicyParams, AgentPolicyResult,
    ArticleCopyParams, ArticleCopyResult, ArticleDeleteParams,
    ArticleDeleteResult, ArticleGetParams, ArticleGetResult,
    ArticleHeadersWire, ArticleHtmlMetaWire, ArticleMoveParams,
    ArticleMoveResult, ArticlePartOpWire, ArticlePartParams,
    ArticlePartResult, ArticlePartWire, ArticlePersistParams,
    ArticlePersistResult, ArticleRawParams, ArticleRawResult,
    ArticleReferModeWire, ArticleReferParams, ArticleReferResult,
    ArticleReferredEvent, ArticleSaveFormatWire, ArticleThreadWire,
    ArticleWashWire, BROWSE_COLS, BrowseRowWire, ErrorBody,
    ErrorEnvelope, EventEnvelope, ExpireRunParams, ExpireRunResult,
    FeedAddParams, FeedAddResult, GROUP_COLS, GroupBackfillParams,
    GroupBackfillResult, GroupBogusParams, GroupBogusResult,
    GroupCatchupParams, GroupCatchupResult, GroupCountsEvent,
    GroupCreateParams, GroupCreateResult, GroupDeleteParams,
    GroupDeleteResult, GroupDescribeParams, GroupDescribeResult,
    GroupDescriptionsEvent, GroupExpungeParams, GroupExpungeResult,
    GroupKillParams, GroupKillResult, GroupLevelParams,
    GroupLevelResult, GroupListParams, GroupListResult,
    GroupMoveParams, GroupMoveResult, GroupRenameParams,
    GroupRenameResult, GroupRowDetail, GroupRowHealth, GroupRowWire,
    GroupSelector, GroupSortKeyWire, GroupSortParams,
    GroupSortResult, GroupSubscribeParams, GroupSubscribeResult,
    GroupYankParams, GroupYankResult, HelloParams, HelloResult,
    JobStateEvent, MarkOpWire, MarkScopeWire, MarksApplyParams,
    MarksApplyResult, PingMode, PingParams, PingResult,
    RequestEnvelope, ResponseEnvelope, RpcErrorCode, SERVER_COLS,
    SearchQueryParams, SearchQueryResult, SearchSaveParams,
    SearchSaveResult, SearchScopeWire, ServerBrowseParams,
    ServerBrowseResult, ServerCloseParams, ServerCloseResult,
    ServerCompactParams, ServerCompactResult, ServerCopyParams,
    ServerListResult, ServerOpenParams, ServerOpenResult,
    ServerReloadResult, ServerRemoveParams, ServerRemoveResult,
    ServerRowWire, ServerStateEvent, ServerStatusParams,
    ServerStatusResult, ServerUpsertParams, ServerUpsertResult,
    ServerYankParams, StageStatsResult, SyncNowParams, SyncNowResult,
    SyncProgressEvent, TOPIC_COLS, TargetsWire, TopicCreateParams,
    TopicCreateResult, TopicDeleteParams, TopicHideMode,
    TopicHideParams, TopicHideResult, TopicIndentParams,
    TopicIndentResult, TopicListResult, TopicMoveParams,
    TopicMoveResult, TopicRenameParams, TopicRowWire,
    ViewAnchorAtWire, ViewCloseParams, ViewCloseResult,
    ViewGrewEvent, ViewLimitOpWire, ViewLimitPopParams,
    ViewLimitPushParams, ViewLimitResult, ViewModeWire,
    ViewNextParams, ViewNextPredWire, ViewNextResult, ViewOpenParams,
    ViewOpenResult, ViewProcessFieldWire, ViewProcessOpWire,
    ViewProcessParams, ViewProcessResult, ViewSortByWire,
    ViewSortParams, ViewSortResult, ViewSortWire,
    ViewThreadKillMarkWire, ViewThreadOpWire, ViewThreadParams,
    ViewThreadResult, ViewWindowParams, WashDateModeWire,
    WashHeaderFoldWire, WashQuoteHideWire, is_valid_session_id,
};
