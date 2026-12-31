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

//! Wire envelope and domain RPC/event payload schemas.

mod article;
mod common;
mod events;
mod group;
mod lifecycle;
mod search;
mod server;
mod session;
mod topic;
mod view;

#[cfg(test)]
mod tests;

pub use article::{
    ArticleCopyParams, ArticleCopyResult, ArticleDeleteParams,
    ArticleDeleteResult, ArticleGetParams, ArticleGetResult,
    ArticleHeadersWire, ArticleHtmlMetaWire, ArticleMoveParams,
    ArticleMoveResult, ArticlePartOpWire, ArticlePartParams,
    ArticlePartResult, ArticlePartWire, ArticleRawParams,
    ArticleRawResult, ArticleReferModeWire, ArticleReferParams,
    ArticleReferResult, ArticleSaveFormatWire, ArticleThreadWire,
    ArticleWashWire, WashDateModeWire, WashHeaderFoldWire,
    WashQuoteHideWire,
};
pub use common::{
    ErrorBody, ErrorEnvelope, EventEnvelope, RequestEnvelope,
    ResponseEnvelope, RpcErrorCode,
};
pub use events::{
    ArticleReferredEvent, GroupCountsEvent, GroupDescriptionsEvent,
    JobStateEvent, ServerStateEvent, SyncProgressEvent,
    ViewGrewEvent,
};
pub use group::{
    FeedAddParams, FeedAddResult, GROUP_COLS, GroupBackfillParams,
    GroupBackfillResult, GroupBogusParams, GroupBogusResult,
    GroupCatchupParams, GroupCatchupResult, GroupCreateParams,
    GroupCreateResult, GroupDeleteParams, GroupDeleteResult,
    GroupDescribeParams, GroupDescribeResult, GroupExpungeParams,
    GroupExpungeResult, GroupKillParams, GroupKillResult,
    GroupLevelParams, GroupLevelResult, GroupListParams,
    GroupListResult, GroupMoveParams, GroupMoveResult,
    GroupRenameParams, GroupRenameResult, GroupRowDetail,
    GroupRowHealth, GroupRowWire, GroupSelector, GroupSortKeyWire,
    GroupSortParams, GroupSortResult, GroupSubscribeParams,
    GroupSubscribeResult, GroupYankParams, GroupYankResult,
    SyncNowParams, SyncNowResult,
};
pub use lifecycle::{
    AgentCategoryWire, AgentFetchParams, AgentFetchResult,
    AgentPolicyOpWire, AgentPolicyParams, AgentPolicyResult,
    ArticlePersistParams, ArticlePersistResult, ExpireRunParams,
    ExpireRunResult,
};
pub use search::{
    SearchQueryParams, SearchQueryResult, SearchSaveParams,
    SearchSaveResult, SearchScopeWire,
};
pub use server::{
    BROWSE_COLS, BrowseRowWire, SERVER_COLS, ServerBrowseParams,
    ServerBrowseResult, ServerCloseParams, ServerCloseResult,
    ServerCompactParams, ServerCompactResult, ServerCopyParams,
    ServerListResult, ServerOpenParams, ServerOpenResult,
    ServerReloadResult, ServerRemoveParams, ServerRemoveResult,
    ServerRowWire, ServerStatusParams, ServerStatusResult,
    ServerUpsertParams, ServerUpsertResult, ServerYankParams,
};
pub use session::{
    HelloParams, HelloResult, PingMode, PingParams, PingResult,
    StageStatsResult, is_valid_session_id,
};
pub use topic::{
    TOPIC_COLS, TopicCreateParams, TopicCreateResult,
    TopicDeleteParams, TopicHideMode, TopicHideParams,
    TopicHideResult, TopicIndentParams, TopicIndentResult,
    TopicListResult, TopicMoveParams, TopicMoveResult,
    TopicRenameParams, TopicRowWire,
};
pub use view::{
    MarkOpWire, MarkScopeWire, MarksApplyParams, MarksApplyResult,
    TargetsWire, ViewAnchorAtWire, ViewCloseParams, ViewCloseResult,
    ViewLimitOpWire, ViewLimitPopParams, ViewLimitPushParams,
    ViewLimitResult, ViewModeWire, ViewNextParams, ViewNextPredWire,
    ViewNextResult, ViewOpenParams, ViewOpenResult,
    ViewProcessFieldWire, ViewProcessOpWire, ViewProcessParams,
    ViewProcessResult, ViewSortByWire, ViewSortParams,
    ViewSortResult, ViewSortWire, ViewThreadKillMarkWire,
    ViewThreadOpWire, ViewThreadParams, ViewThreadResult,
    ViewWindowParams,
};
