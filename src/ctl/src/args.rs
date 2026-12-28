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

//! Lightweight zero-dependency CLI argument cursor for `nnusctl`.

use std::fmt::Display;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

/// Sequential cursor over a subcommand's argument slice supporting
/// both `--flag VALUE` and `--flag=VALUE` forms.
#[derive(Debug)]
pub(crate) struct ArgCursor<'a> {
    ctx: &'a str,
    args: &'a [String],
    pos: usize,
    pending: Option<(&'a str, &'a str)>,
}

impl<'a> ArgCursor<'a> {
    /// Construct a cursor scoped to command label `ctx`.
    #[must_use]
    pub(crate) const fn new(
        ctx: &'a str,
        args: &'a [String],
    ) -> Self {
        Self {
            ctx,
            args,
            pos: 0,
            pending: None,
        }
    }

    /// Advance to the next argument, splitting `--flag=value` into
    /// `Ok(Some("--flag"))` with `value` queued for the next reader.
    pub(crate) fn next_opt(
        &mut self,
    ) -> Result<Option<&'a str>, String> {
        if let Some((flag, _)) = self.pending.take() {
            return Err(format!(
                "{}: '{flag}' does not accept a value",
                self.ctx
            ));
        }
        let Some(arg) = self.args.get(self.pos) else {
            return Ok(None);
        };
        self.pos += 1;
        let raw = arg.as_str();
        if raw.starts_with("--")
            && raw != "--"
            && let Some((flag, val)) = raw.split_once('=')
        {
            self.pending = Some((flag, val));
            return Ok(Some(flag));
        }
        Ok(Some(raw))
    }

    /// Ensure no inline `--flag=value` was left unconsumed on a
    /// boolean flag.
    pub(crate) fn finish(&mut self) -> Result<(), String> {
        if let Some((flag, _)) = self.pending.take() {
            return Err(format!(
                "{}: '{flag}' does not accept a value",
                self.ctx
            ));
        }
        Ok(())
    }

    /// Peek the next raw value if an inline value is pending or the
    /// next argument does not start with `'-'`.
    #[must_use]
    pub(crate) fn peek_non_flag(&self) -> Option<&'a str> {
        if let Some((_, val)) = self.pending {
            return Some(val);
        }
        self.args
            .get(self.pos)
            .map(String::as_str)
            .filter(|s| !s.starts_with('-'))
    }

    /// Consume the next raw value for `flag` (may be empty if the
    /// caller accepts empty strings).
    pub(crate) fn value(
        &mut self,
        flag: &str,
    ) -> Result<&'a str, String> {
        if let Some((_, val)) = self.pending.take() {
            return Ok(val);
        }
        let Some(arg) = self.args.get(self.pos) else {
            return Err(format!(
                "{}: {flag} requires a value",
                self.ctx
            ));
        };
        self.pos += 1;
        Ok(arg.as_str())
    }

    /// Consume a non-empty string value for `flag`.
    pub(crate) fn non_empty(
        &mut self,
        flag: &str,
    ) -> Result<&'a str, String> {
        let val = self.value(flag)?;
        if val.is_empty() {
            return Err(format!(
                "{}: {flag} requires a non-empty value",
                self.ctx
            ));
        }
        Ok(val)
    }

    /// Consume a non-empty filesystem path value for `flag`.
    pub(crate) fn path(
        &mut self,
        flag: &str,
    ) -> Result<PathBuf, String> {
        let val = self.value(flag)?;
        if val.is_empty() {
            return Err(format!(
                "{}: {flag} requires a path",
                self.ctx
            ));
        }
        Ok(PathBuf::from(val))
    }

    /// Consume and parse a typed value for `flag`.
    pub(crate) fn parse<T>(&mut self, flag: &str) -> Result<T, String>
    where
        T: FromStr,
        T::Err: Display,
    {
        let raw = self.value(flag)?;
        raw.parse::<T>().map_err(|_| {
            format!("{}: invalid value '{raw}' for {flag}", self.ctx)
        })
    }

    /// Consume and parse a strictly positive `usize` for `flag`.
    pub(crate) fn parse_positive_usize(
        &mut self,
        flag: &str,
    ) -> Result<usize, String> {
        let n: usize = self.parse(flag)?;
        if n == 0 {
            return Err(format!(
                "{}: {flag} must be positive",
                self.ctx
            ));
        }
        Ok(n)
    }

    /// Format a standard unrecognized-option error string.
    #[must_use]
    pub(crate) fn unknown(&self, arg: &str) -> String {
        format!("{}: unrecognized option '{arg}'", self.ctx)
    }
}

/// Write a usage error message to `err` and return exit code `2`.
pub(crate) fn usage_error(
    err: &mut impl Write,
    msg: impl Display,
) -> ExitCode {
    let _ = writeln!(err, "{msg}");
    ExitCode::from(2)
}

macro_rules! next_opt {
    ($cur:expr, $err:expr) => {
        match $cur.next_opt() {
            Ok(Some(arg)) => arg,
            Ok(None) => break,
            Err(msg) => return crate::args::usage_error($err, msg),
        }
    };
}

macro_rules! take_opt {
    ($expr:expr, $err:expr) => {
        match $expr {
            Ok(v) => v,
            Err(msg) => return crate::args::usage_error($err, msg),
        }
    };
}

pub(crate) use {next_opt, take_opt};

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_split_and_inline_values_and_rejects_empty_paths() {
        let args = vec_s(&[
            "--socket=/tmp/s.sock",
            "--bytes",
            "42",
            "--json",
            "pos",
        ]);
        let mut cur = ArgCursor::new("nnusctl ping", &args);
        assert_eq!(cur.next_opt().ok().flatten(), Some("--socket"));
        assert_eq!(
            cur.path("--socket").ok(),
            Some(PathBuf::from("/tmp/s.sock"))
        );
        assert_eq!(cur.next_opt().ok().flatten(), Some("--bytes"));
        assert_eq!(cur.parse::<usize>("--bytes").ok(), Some(42));
        assert_eq!(cur.next_opt().ok().flatten(), Some("--json"));
        assert_eq!(cur.next_opt().ok().flatten(), Some("pos"));
        assert_eq!(cur.next_opt().ok().flatten(), None);
        assert!(cur.finish().is_ok());

        let bad_path = vec_s(&["--db="]);
        let mut cur2 = ArgCursor::new("nnusctl db", &bad_path);
        assert_eq!(cur2.next_opt().ok().flatten(), Some("--db"));
        assert!(cur2.path("--db").is_err());

        let bad_flag = vec_s(&["--json=true"]);
        let mut cur3 = ArgCursor::new("nnusctl ping", &bad_flag);
        assert_eq!(cur3.next_opt().ok().flatten(), Some("--json"));
        assert!(cur3.finish().is_err());
    }
}
