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

//! Zero-I/O 18-byte wire framing and IPC message types for `nnus`.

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
    ArticleGetParams, ArticleGetResult, ArticleHeadersWire,
    ArticlePartOpWire, ArticlePartParams, ArticlePartResult,
    ArticlePartWire, ArticlePersistParams, ArticlePersistResult,
    ArticleRawParams, ArticleRawResult, ArticleReferModeWire,
    ArticleReferParams, ArticleReferResult, ArticleReferredEvent,
    ArticleSaveFormatWire, ArticleThreadWire, ArticleWashWire,
    BROWSE_COLS, BrowseRowWire, ErrorBody, ErrorEnvelope,
    EventEnvelope, ExpireRunParams, ExpireRunResult, GROUP_COLS,
    GroupBackfillParams, GroupBackfillResult, GroupBogusParams,
    GroupBogusResult, GroupCatchupParams, GroupCatchupResult,
    GroupCountsEvent, GroupDescribeParams, GroupDescribeResult,
    GroupDescriptionsEvent, GroupKillParams, GroupKillResult,
    GroupLevelParams, GroupLevelResult, GroupListParams,
    GroupListResult, GroupMoveParams, GroupMoveResult, GroupRowWire,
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
