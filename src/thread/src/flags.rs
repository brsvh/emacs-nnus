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

//! Threading flag bit definitions, folder policy parsing, and
//! reference BLOB decoding (§3.3 / §4.2).

use serde_json::Value;

/// `message.thread_flags` bit 0: parent linked via 30-day bounded
/// subject fallback.
pub const THREAD_FLAG_SUBJECT_FALLBACK: i64 = 1 << 0;

/// `message.thread_flags` bit 1: one or more cyclic `References`
/// candidates were dropped to preserve invariant I3.
pub const THREAD_FLAG_CYCLE_BROKEN: i64 = 1 << 1;

/// `message.thread_flags` bit 2: message's `References` prefix
/// disagreed with its parent's own `References`.
pub const THREAD_FLAG_REFS_INCONSISTENT: i64 = 1 << 2;

/// `message.thread_flags` bit 3: raw `References` header contained
/// at least one malformed token.
pub const THREAD_FLAG_REFS_MALFORMED: i64 = 1 << 3;

/// `message.thread_flags` bit 4: provisional parent inferred on a
/// `state = 0` phantom during chain completion; overridable when the
/// authoritative header arrives (§4.2 v1.2).
pub const THREAD_FLAG_PROVISIONAL_PARENT: i64 = 1 << 4;

/// Maximum age difference (seconds) for bounded subject-fallback
/// threading (30 days, §4.2 step 4).
pub const SUBJECT_FALLBACK_WINDOW_SECS: i64 = 30 * 86_400;

/// Parse `folder.policy` JSON to determine whether bounded subject
/// fallback is enabled (defaults to `true` per §4.2 step 4).
#[must_use]
pub fn folder_allows_subject_fallback(
    policy_json: Option<&str>,
) -> bool {
    let Some(raw) = policy_json else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
    else {
        return true;
    };
    map.get("subject_fallback")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Decode a packed little-endian `u64` `mid_h` BLOB (`message.refs`)
/// into signed `i64` hashes matching SQLite `INTEGER` storage.
#[must_use]
pub fn decode_refs_hashes(blob: Option<&[u8]>) -> Vec<i64> {
    let Some(bytes) = blob else {
        return Vec::new();
    };
    let (chunks, _) = bytes.as_chunks::<8>();
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        out.push(u64::from_le_bytes(*chunk) as i64);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_defaults_true_and_honors_explicit_false() {
        assert!(folder_allows_subject_fallback(None));
        assert!(folder_allows_subject_fallback(Some("{}")));
        assert!(folder_allows_subject_fallback(Some(
            r#"{"subject_fallback":true}"#
        )));
        assert!(!folder_allows_subject_fallback(Some(
            r#"{"subject_fallback":false}"#
        )));
    }
}
