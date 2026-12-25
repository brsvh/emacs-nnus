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

//! `nnusctl` -- command-line control utility for `nnus`.

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            let _ = writeln!(
                out,
                "nnusctl ({}) {}",
                nnus_core::PACKAGE_NAME,
                nnus_core::PACKAGE_VERSION
            );
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            let _ = writeln!(out, "Usage: nnusctl [OPTION]");
            let _ = writeln!(
                out,
                "Command-line utility for {}.",
                nnus_core::PACKAGE_NAME
            );
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "  -h, --help     display this help and exit"
            );
            let _ = writeln!(
                out,
                "  -V, --version  output version information and exit"
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl: unrecognized option '{other}'"
            );
            let _ = writeln!(
                err,
                "Try 'nnusctl --help' for more information."
            );
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run(&args, &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_prints_to_stdout_only() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--version".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert!(
            String::from_utf8_lossy(&out)
                .contains(nnus_core::PACKAGE_VERSION)
        );
    }

    #[test]
    fn unknown_option_exits_2_on_stderr() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--bogus".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::from(2));
        assert!(out.is_empty());
        assert!(
            String::from_utf8_lossy(&err)
                .contains("unrecognized option")
        );
    }
}
