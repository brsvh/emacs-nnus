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

//! Environment diagnostics for `nnusctl doctor`.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use nnus_core::{
    PACKAGE_NAME, PACKAGE_VERSION, STAGE_BYPASS_THRESHOLD,
    WIRE_MAX_BLOB_BYTES, XdgPaths,
};
use nnus_pack::{
    NocompProbe, is_owner_only_dir, probe_fs, probe_nocomp,
};
use serde::Serialize;

/// Status of an external command-line tool probed by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolProbe {
    /// Executable name searched on `PATH`.
    pub(crate) program: String,
    /// Whether the command executed successfully.
    pub(crate) available: bool,
    /// First line of `--version` output when available.
    pub(crate) version: Option<String>,
}

/// Diagnostic summary for `$XDG_RUNTIME_DIR` and `stage/` bypass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RuntimeReport {
    /// Whether `$XDG_RUNTIME_DIR` was set to an absolute path.
    pub(crate) configured: bool,
    /// Resolved runtime root (`$XDG_RUNTIME_DIR/nnus`), if set.
    pub(crate) runtime_root: Option<PathBuf>,
    /// Resolved staging directory, if configured and enabled.
    pub(crate) stage_dir: Option<PathBuf>,
    /// Whether the underlying filesystem is verified `tmpfs`.
    pub(crate) is_tmpfs: bool,
    /// Detected filesystem type label.
    pub(crate) fs_type: String,
    /// Whether the runtime base directory is owner-only (`0700`).
    pub(crate) owner_only: Option<bool>,
    /// Total runtime filesystem bytes, when available.
    pub(crate) total_bytes: Option<u64>,
    /// Available runtime filesystem bytes, when available.
    pub(crate) avail_bytes: Option<u64>,
    /// Effective stage quota in bytes, when enabled.
    pub(crate) stage_quota_bytes: Option<u64>,
    /// Whether `stage/` file bypass (> 32 KiB) is enabled.
    pub(crate) stage_enabled: bool,
    /// Active payload transport mode (`"stage_tmpfs"` or
    /// `"inband_blob"`).
    pub(crate) payload_mode: String,
    /// Human-readable diagnostic explanation.
    pub(crate) reason: String,
}

/// Pack directory `FS_NOCOMP_FL` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PackProbes {
    /// Permanent persistent pack pool
    /// (`$XDG_DATA_HOME/nnus/persistent`).
    pub(crate) persistent: NocompProbe,
    /// Ephemeral cache pack pool (`$XDG_CACHE_HOME/nnus/cache`).
    pub(crate) cache: NocompProbe,
}

/// Minimum SQLite version number required for `STRICT` tables
/// (3.37.0).
const MIN_SQLITE_VERSION_NUMBER: i32 = 3_037_000;

/// Linked SQLite C library diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SqliteReport {
    /// Linked `libsqlite3` version string (for example `"3.54.0"`).
    pub(crate) version: String,
    /// Numeric SQLite version (`MAJOR*1_000_000 + MINOR*1_000 + P`).
    pub(crate) version_number: i32,
    /// Whether the linked library supports `STRICT` tables (>= 3.37).
    pub(crate) strict_supported: bool,
}

/// External helper tool diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolsReport {
    /// GnuPG binary (`gpg`).
    pub(crate) gpg: ToolProbe,
    /// GnuPG agent (`gpg-agent`).
    pub(crate) gpg_agent: ToolProbe,
}

/// Complete `nnusctl doctor` diagnostic payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DoctorReport {
    /// Package name (`"nnus"`).
    pub(crate) package: String,
    /// Package version.
    pub(crate) version: String,
    /// Resolved XDG paths.
    pub(crate) paths: XdgPaths,
    /// Ephemeral runtime / `stage/` bypass diagnostics.
    pub(crate) runtime: RuntimeReport,
    /// Pack pool `FS_NOCOMP_FL` diagnostics.
    pub(crate) packs: PackProbes,
    /// Linked SQLite library diagnostics.
    pub(crate) sqlite: SqliteReport,
    /// External tools diagnostics.
    pub(crate) tools: ToolsReport,
    /// Soft byte threshold for `stage/` bypass (32 KiB).
    pub(crate) stage_bypass_threshold_bytes: usize,
    /// Hard IPC binary payload limit (64 MiB).
    pub(crate) wire_max_blob_bytes: usize,
    /// Non-blocking configuration advisories (for example NNTP with
    /// Maildir body storage).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
}

/// Collect a full [`DoctorReport`] from the resolved [`XdgPaths`].
#[must_use]
pub(crate) fn collect(paths: XdgPaths) -> DoctorReport {
    let runtime = probe_runtime(&paths);
    let packs = PackProbes {
        persistent: probe_nocomp(&paths.persistent_dir),
        cache: probe_nocomp(&paths.cache_pack_dir),
    };
    let (version_number, version_str) = nnus_store::sqlite_version();
    let sqlite = SqliteReport {
        version: version_str.to_owned(),
        version_number,
        strict_supported: version_number >= MIN_SQLITE_VERSION_NUMBER,
    };
    let tools = ToolsReport {
        gpg: probe_tool("gpg", &["--version"]),
        gpg_agent: probe_tool("gpg-agent", &["--version"]),
    };
    let mut warnings =
        nnus_sync::load_config_file(&paths.config_file)
            .map_or_else(|_| Vec::new(), |c| c.warnings());
    if nnus_store::probe_legacy_rss_server_kind(&paths.meta_db)
        .unwrap_or(false)
    {
        warnings.push(
            concat!(
                "meta.sqlite uses legacy server kind 'rss'; start ",
                "nnusd or run any database write command (such as ",
                "nnusctl sync or nnusctl feed add) to upgrade the ",
                "server table constraint to 'feed' in place"
            )
            .to_owned(),
        );
    }

    DoctorReport {
        package: PACKAGE_NAME.to_owned(),
        version: PACKAGE_VERSION.to_owned(),
        paths,
        runtime,
        packs,
        sqlite,
        tools,
        stage_bypass_threshold_bytes: STAGE_BYPASS_THRESHOLD,
        wire_max_blob_bytes: WIRE_MAX_BLOB_BYTES,
        warnings,
    }
}

fn probe_runtime(paths: &XdgPaths) -> RuntimeReport {
    let Some(rt) = &paths.runtime else {
        return RuntimeReport {
            configured: false,
            runtime_root: None,
            stage_dir: None,
            is_tmpfs: false,
            fs_type: "none".to_owned(),
            owner_only: None,
            total_bytes: None,
            avail_bytes: None,
            stage_quota_bytes: None,
            stage_enabled: false,
            payload_mode: "inband_blob".to_owned(),
            reason: concat!(
                "XDG_RUNTIME_DIR unset or relative; stage/ ",
                "disabled (never falls back to /tmp)"
            )
            .to_owned(),
        };
    };

    let base = rt.root.parent().unwrap_or(&rt.root);
    let fs = probe_fs(base);
    let owner_only = is_owner_only_dir(base);
    let base_exists = base.is_dir();
    let stage_enabled = base_exists && fs.is_tmpfs;

    let (payload_mode, reason) = if !base_exists {
        (
            "inband_blob".to_owned(),
            concat!(
                "XDG_RUNTIME_DIR directory does not exist; ",
                "stage/ disabled"
            )
            .to_owned(),
        )
    } else if !fs.is_tmpfs {
        (
            "inband_blob".to_owned(),
            format!(
                concat!(
                    "XDG_RUNTIME_DIR is on {} (not tmpfs); stage/ ",
                    "disabled to prevent plaintext persistence"
                ),
                fs.fs_type
            ),
        )
    } else {
        (
            "stage_tmpfs".to_owned(),
            "XDG_RUNTIME_DIR is tmpfs; stage/ bypass enabled"
                .to_owned(),
        )
    };

    RuntimeReport {
        configured: true,
        runtime_root: Some(rt.root.clone()),
        stage_dir: stage_enabled.then(|| rt.stage_dir.clone()),
        is_tmpfs: fs.is_tmpfs,
        fs_type: fs.fs_type,
        owner_only,
        total_bytes: fs.total_bytes,
        avail_bytes: fs.avail_bytes,
        stage_quota_bytes: stage_enabled
            .then_some(fs.stage_quota_bytes)
            .flatten(),
        stage_enabled,
        payload_mode,
        reason,
    }
}

fn probe_tool(program: &str, args: &[&str]) -> ToolProbe {
    match Command::new(program).args(args).output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let first_line =
                text.lines().next().map(|s| s.trim().to_owned());
            ToolProbe {
                program: program.to_owned(),
                available: true,
                version: first_line,
            }
        }
        _ => ToolProbe {
            program: program.to_owned(),
            available: false,
            version: None,
        },
    }
}

/// Write a human-readable diagnostic summary to `out`.
pub(crate) fn write_human(
    report: &DoctorReport,
    out: &mut impl Write,
) {
    let _ = writeln!(out, "{} {}", report.package, report.version);
    let _ = writeln!(
        out,
        "config:       {}",
        report.paths.config_file.display()
    );
    let _ = writeln!(
        out,
        "meta.sqlite:  {}",
        report.paths.meta_db.display()
    );
    let _ = writeln!(
        out,
        "persistent:   {} (fs={}, nocomp={})",
        report.paths.persistent_dir.display(),
        report.packs.persistent.fs_type,
        report.packs.persistent.supported
    );
    let _ = writeln!(
        out,
        "cache:        {} (fs={}, nocomp={})",
        report.paths.cache_pack_dir.display(),
        report.packs.cache.fs_type,
        report.packs.cache.supported
    );
    let _ = writeln!(
        out,
        "index:        {}",
        report.paths.index_dir.display()
    );
    let _ = writeln!(
        out,
        "maildir:      {}",
        report.paths.maildir_dir.display()
    );
    let _ = writeln!(
        out,
        "log:          {}",
        report.paths.log_dir.display()
    );
    let _ = writeln!(
        out,
        "runtime:      mode={} tmpfs={} ({})",
        report.runtime.payload_mode,
        report.runtime.is_tmpfs,
        report.runtime.reason
    );
    let _ = writeln!(
        out,
        "sqlite:       {} (STRICT={})",
        report.sqlite.version, report.sqlite.strict_supported
    );
    let _ = writeln!(
        out,
        "gpg:          {}",
        report.tools.gpg.version.as_deref().unwrap_or("not found")
    );
    let _ = writeln!(
        out,
        "gpg-agent:    {}",
        report
            .tools
            .gpg_agent
            .version
            .as_deref()
            .unwrap_or("not found")
    );
    for w in &report.warnings {
        let _ = writeln!(out, "warning:      {w}");
    }
}
