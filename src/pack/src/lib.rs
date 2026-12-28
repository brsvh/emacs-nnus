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

//! Dual-pool `.nnpk` Zstd-compressed packfile engine for `nnus`.

mod compact;
mod dict;
mod error;
mod format;
mod fsck;
mod platform;
mod reader;
mod writer;

pub use compact::{
    CACHE_COMPACT_SURVIVAL_RATIO, CompactInputRecord,
    CompactedRecord, PERSISTENT_COMPACT_SURVIVAL_RATIO,
    PERSISTENT_COMPACT_ZSTD_LEVEL, PackCopyReport, can_raw_copy,
    copy_live_records,
};
pub use dict::{DICT_SIZE_BYTES, PackDict, sha256_prefix};
pub use error::PackError;
pub use format::{
    CACHE_TARGET_BYTES, Codec, FILE_HEADER_LEN, FLAG_SEALED,
    FOOTER_ENTRY_LEN, FOOTER_MAGIC, FOOTER_TRAILER_LEN, FileHeader,
    FooterEntry, FooterTrailer, PACK_MAGIC, PACK_VERSION,
    PERSISTENT_TARGET_BYTES, Pool, RECORD_HEADER_LEN, RECORD_MAGIC,
    RecordHeader, RecordKind, align_up_8, speculative_window,
};
pub use fsck::{
    FsckOptions, FsckReport, PackFsckRepairer, fsck_pack,
};
pub use platform::{
    FsProbe, NocompProbe, STAGE_SESSION_MAX_BYTES, init_pack_dir,
    is_owner_only_dir, nearest_existing_ancestor, probe_fs,
    probe_nocomp, probe_tmpfs_global_quota, try_enable_dir_nocomp,
};
pub use reader::{PackReader, RawFrame, ReadRecord};
pub use writer::{
    AppendReceipt, DEFAULT_ZSTD_LEVEL, PackWriter, SealReport,
};
