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

//! Article persistence, declarative Agent policies, batch fetching,
//! and local expiry RPC handlers for `nnusd`.

mod agent;
mod expire;
mod persist;
mod policy;

use tracing::warn;

pub(crate) use self::agent::handle_agent_fetch;
pub(crate) use self::expire::handle_expire_run;
pub(crate) use self::persist::handle_article_persist;
pub(crate) use self::policy::handle_agent_policy;

/// Log a warning and return `true` if a lifecycle job unexpectedly
/// received job ID `0`.
pub(super) fn warn_if_needed(jid: u64) -> bool {
    if jid == 0 {
        warn!("unexpected zero expire job id");
        return true;
    }
    false
}
