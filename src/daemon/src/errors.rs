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

//! Shared JSON-RPC frame builders, domain error mappers, and wildcard
//! pattern matching for `nnusd`.

use nnus_proto::{
    ErrorBody, ErrorEnvelope, FrameKind, RawFrame, ResponseEnvelope,
    RpcErrorCode,
};
use nnus_store::StoreError;
use nnus_sync::SyncError;

/// Map a [`StoreError`] to an IPC [`RpcErrorCode`] and message.
pub(crate) fn map_store_err(
    err: StoreError,
) -> (RpcErrorCode, String) {
    match err {
        StoreError::NotFound(msg) => (RpcErrorCode::NotFound, msg),
        StoreError::InvalidInput(msg) => {
            (RpcErrorCode::InvalidParams, msg)
        }
        other => (RpcErrorCode::StoreError, other.to_string()),
    }
}

/// Map a [`SyncError`] to an IPC [`RpcErrorCode`].
pub(crate) fn map_sync_err_code(err: &SyncError) -> RpcErrorCode {
    if err.is_auth_error() {
        RpcErrorCode::AuthFailed
    } else if err.is_timeout() {
        RpcErrorCode::Timeout
    } else {
        match err {
            SyncError::Store(_) => RpcErrorCode::StoreError,
            SyncError::Pack(_) => RpcErrorCode::PackError,
            SyncError::InvalidArg(_)
            | SyncError::GroupNotEmpty(_) => {
                RpcErrorCode::InvalidParams
            }
            SyncError::ReadOnlyServer(_) => {
                RpcErrorCode::ReadOnlyServer
            }
            _ => RpcErrorCode::SyncError,
        }
    }
}

/// Encode a JSON-RPC success [`RawFrame`] with optional binary blob.
pub(crate) fn response_frame<T: serde::Serialize>(
    id: u64,
    result: &T,
    blob: Vec<u8>,
) -> RawFrame {
    let r = match serde_json::to_value(result) {
        Ok(v) => v,
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("serialization failed: {err}"),
            );
        }
    };
    let env = ResponseEnvelope { i: id, r };
    match RawFrame::from_json(FrameKind::Response, &env, blob) {
        Ok(frame) => frame,
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("frame encoding failed: {err}"),
        ),
    }
}

/// Encode a JSON-RPC error [`RawFrame`] without structured `data`.
pub(crate) fn error_frame(
    id: Option<u64>,
    code: RpcErrorCode,
    msg: String,
) -> RawFrame {
    error_frame_with_data(id, code, msg, None)
}

/// Encode a JSON-RPC error [`RawFrame`] with optional structured
/// `data`.
pub(crate) fn error_frame_with_data(
    id: Option<u64>,
    code: RpcErrorCode,
    msg: String,
    data: Option<serde_json::Value>,
) -> RawFrame {
    let env = ErrorEnvelope {
        i: id,
        e: ErrorBody {
            code: code.as_str().to_owned(),
            msg,
            data,
        },
    };
    let json = serde_json::to_vec(&env).unwrap_or_else(|_| {
        br#"{"e":{"code":"internal_error","msg":"encode failed"}}"#
            .to_vec()
    });
    RawFrame {
        kind: FrameKind::Error,
        json,
        blob: Vec::new(),
    }
}

/// Case-insensitive wildcard (`*`, `?`) or substring matcher.
pub(crate) fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pat = pattern.to_ascii_lowercase();
    let txt = text.to_ascii_lowercase();
    if !pat.contains('*') && !pat.contains('?') {
        return txt.contains(&pat);
    }
    wildcard_match(pat.as_bytes(), txt.as_bytes())
}

fn wildcard_match(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::pattern_matches;

    #[test]
    fn wildcard_and_substring_matching_is_case_insensitive() {
        assert!(pattern_matches("emacs", "gmane.Emacs.Devel"));
        assert!(pattern_matches(
            "gmane.*.devel",
            "gmane.emacs.devel"
        ));
        assert!(pattern_matches("comp.?.c", "comp.x.c"));
        assert!(!pattern_matches("comp.?.c", "comp.lang.c"));
        assert!(!pattern_matches("rust", "gmane.emacs.devel"));
    }
}
