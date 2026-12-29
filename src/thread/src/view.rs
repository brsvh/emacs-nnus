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

//! Pure Summary view algorithms: relative and structural thread
//! navigation, Gnus `Process/Prefix` target resolution, and
//! composable Summary limit predicates (`/` and `/ w`).
//!
//! Submodules divide view algorithms by domain:
//!
//! - [`nav`]: relative predicate stepping and structural thread
//!   navigation (`T n`, `T p`, `T u`, `T d`, `T o`).
//! - [`targets`]: session-local [`ProcessMarkState`] and
//!   `Process/Prefix` target resolution.
//! - [`limit`]: composable [`LimitStack`] and header/regex limit
//!   evaluation.
//! - [`limit_eval`]: mark, unread, age, singleton, dormant, thread,
//!   and display-predicate limit evaluators.

mod limit;
mod limit_eval;
mod nav;
mod targets;
#[cfg(test)]
mod tests;

pub use limit::{
    HeaderLimitField, LimitEvalOutcome, LimitPred, LimitRowMeta,
    LimitStack, eval_header_regex_limit, simplify_subject,
};
pub use limit_eval::{
    eval_age_limit, eval_display_predicate,
    eval_exclude_childless_dormant, eval_include_dormant,
    eval_include_thread, eval_marks_limit, eval_singletons_limit,
    eval_unread_limit, primary_mark_char,
};
pub use nav::{
    NavDir, NavPred, SnapshotNavPred, ThreadNavStep,
    thread_step_down, thread_step_sibling, thread_step_up,
    thread_top_index, view_next, view_step, view_step_snapshot,
};
pub use targets::{
    ProcessMarkState, TargetIntent, normalize_series_key,
    resolve_targets,
};
