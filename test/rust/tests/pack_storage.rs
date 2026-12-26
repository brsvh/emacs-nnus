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

//! Integration and fault-injection tests for `nnus-pack` and
//! `nnusctl pack`.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use nnus_core::{Aid, PackId};
use nnus_pack::{
    FsckOptions, PackDict, PackError, PackReader, PackWriter, Pool,
    RecordKind, fsck_pack,
};
use sha2::{Digest, Sha256};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn find_nnusctl() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NNUSCTL_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let root = workspace_root();
    for profile in ["debug", "release"] {
        let p = root.join("target").join(profile).join("nnusctl");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "nnus-pack-{label}-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn synthetic_rfc5322(idx: usize) -> Vec<u8> {
    let mut msg = Vec::new();
    let hdr = format!(
        concat!(
            "Path: news.gmane.io!not-for-mail\r\n",
            "From: Alice Developer <alice{}@example.org>\r\n",
            "Newsgroups: gmane.emacs.devel\r\n",
            "Subject: Re: [PATCH {}/64] Packfile raw fidelity\r\n",
            "Date: Fri, 25 Dec 2026 12:{:02}:{:02} +0000\r\n",
            "Message-ID: <pack-test-{}@nnus.example.org>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/plain; charset=iso-8859-1\r\n",
            "\r\n"
        ),
        idx,
        idx % 64,
        idx % 60,
        (idx * 7) % 60,
        idx
    );
    msg.extend_from_slice(hdr.as_bytes());
    // Include raw non-UTF-8 bytes, NUL, and CRLF verbatim.
    msg.extend_from_slice(&[
        b'B', b'o', b'd', b'y', b' ', 0xe9, 0xe8, 0xff, 0x00, 0x80,
        0xc3, 0x28, b'\r', b'\n',
    ]);
    for line in 0..16 {
        let s = format!(
            "Line {line} of art {idx}: diff --git a/pack.rs\r\n"
        );
        msg.extend_from_slice(s.as_bytes());
    }
    msg
}

#[test]
fn pack_id_boundaries_and_dict_mismatch_are_rejected()
-> Result<(), String> {
    assert!(PackId::new(0).is_err());
    assert!(PackId::new(1u32 << 31).is_err());
    assert!(PackId::new((1u32 << 31) - 1).is_ok());

    let dir = temp_dir("dict-mismatch")?;
    let samples: Vec<Vec<u8>> =
        (0..64).map(synthetic_rfc5322).collect();
    let dict_a = PackDict::train(1, "gmane", &samples, 8 * 1024)
        .map_err(|e| e.to_string())?;
    let mut wrong_bytes = dict_a.bytes().to_vec();
    if let Some(first) = wrong_bytes.first_mut() {
        *first ^= 0xff;
    }
    let dict_wrong = PackDict::from_bytes(1, "gmane", wrong_bytes);

    let pack_path = dir.join("pk-000001.nnpk");
    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let mut writer = PackWriter::create(
        &pack_path,
        Pool::Persistent,
        pid,
        Some(&dict_a),
    )
    .map_err(|e| e.to_string())?;

    let mut offsets = Vec::new();
    for (i, msg) in samples.iter().take(8).enumerate() {
        let rec = writer
            .append(
                Aid::new((i as i64) + 1),
                RecordKind::ArticleRaw,
                msg,
            )
            .map_err(|e| e.to_string())?;
        offsets.push((rec.loc, rec.offset, sha256_bytes(msg)));
    }

    // Seal must append only the NNUSIDX1 footer and keep all offsets.
    let seal = writer.seal().map_err(|e| e.to_string())?;
    assert_eq!(seal.entries, 8);

    // Opening with mismatched dictionary must return DictMismatch.
    let err = PackReader::open(&pack_path, Some(&dict_wrong));
    assert!(matches!(err, Err(PackError::DictMismatch { .. })));

    // Opening with no dictionary must return MissingDict.
    let missing = PackReader::open(&pack_path, None);
    assert!(matches!(
        missing,
        Err(PackError::MissingDict { dict_id: 1 })
    ));

    // Opening with the right dictionary reads every record byte-exact
    // and footer offsets match pre-seal offsets.
    let reader = PackReader::open(&pack_path, Some(&dict_a))
        .map_err(|e| e.to_string())?;
    let footer = reader
        .read_footer()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "expected sealed footer".to_owned())?;
    assert_eq!(footer.len(), offsets.len());
    for (entry, (loc, off, want_sha)) in
        footer.iter().zip(offsets.iter())
    {
        assert_eq!(entry.offset, *off);
        let got = reader
            .read_loc(*loc, Some(u64::from(entry.raw_len)))
            .map_err(|e| e.to_string())?;
        assert_eq!(sha256_bytes(&got.raw), *want_sha);
    }

    let rep = fsck_pack(
        &pack_path,
        Some(&dict_a),
        FsckOptions { repair_open: false },
    )
    .map_err(|e| e.to_string())?;
    assert!(rep.ok);
    assert!(rep.sealed);
    assert_eq!(rep.valid_records, 8);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn open_pack_repair_recovers_from_garbage_and_17b_truncation()
-> Result<(), String> {
    let dir = temp_dir("repair-open")?;
    let samples: Vec<Vec<u8>> =
        (0..12).map(synthetic_rfc5322).collect();

    // Case A: trailing half-frame garbage appended to open pack.
    let pack_a = dir.join("pk-000001.nnpk");
    let pid_a = PackId::new(1).map_err(|e| e.to_string())?;
    let mut writer_a =
        PackWriter::create(&pack_a, Pool::Cache, pid_a, None)
            .map_err(|e| e.to_string())?;
    let mut locs_a = Vec::new();
    for (i, msg) in samples.iter().enumerate() {
        let r = writer_a
            .append(
                Aid::new((i as i64) + 1),
                RecordKind::ArticleRaw,
                msg,
            )
            .map_err(|e| e.to_string())?;
        locs_a.push((r.loc, sha256_bytes(msg)));
    }
    writer_a.sync().map_err(|e| e.to_string())?;
    drop(writer_a);

    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&pack_a)
            .map_err(|e| e.to_string())?;
        f.write_all(b"NNUF\x01\x01\x00\x00partial-corrupt-garbage")
            .map_err(|e| e.to_string())?;
    }

    let bad =
        fsck_pack(&pack_a, None, FsckOptions { repair_open: false })
            .map_err(|e| e.to_string())?;
    assert!(!bad.ok);
    assert_eq!(bad.valid_records, 12);

    let fixed =
        fsck_pack(&pack_a, None, FsckOptions { repair_open: true })
            .map_err(|e| e.to_string())?;
    assert!(fixed.ok);
    assert!(fixed.repaired);
    assert_eq!(fixed.valid_records, 12);
    assert!(fixed.truncated_bytes > 0);

    let reader_a =
        PackReader::open(&pack_a, None).map_err(|e| e.to_string())?;
    for (loc, want_sha) in &locs_a {
        let rec = reader_a
            .read_loc(*loc, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(sha256_bytes(&rec.raw), *want_sha);
    }

    // Case B: truncate final 17 bytes of open pack.
    let pack_b = dir.join("pk-000002.nnpk");
    let pid_b = PackId::new(2).map_err(|e| e.to_string())?;
    let mut writer_b =
        PackWriter::create(&pack_b, Pool::Cache, pid_b, None)
            .map_err(|e| e.to_string())?;
    let mut locs_b = Vec::new();
    for (i, msg) in samples.iter().enumerate() {
        let r = writer_b
            .append(
                Aid::new((i as i64) + 1),
                RecordKind::ArticleRaw,
                msg,
            )
            .map_err(|e| e.to_string())?;
        locs_b.push((r.loc, sha256_bytes(msg)));
    }
    writer_b.sync().map_err(|e| e.to_string())?;
    drop(writer_b);

    let len_b =
        fs::metadata(&pack_b).map_err(|e| e.to_string())?.len();
    {
        let f = OpenOptions::new()
            .write(true)
            .open(&pack_b)
            .map_err(|e| e.to_string())?;
        f.set_len(len_b - 17).map_err(|e| e.to_string())?;
    }

    let fixed_b =
        fsck_pack(&pack_b, None, FsckOptions { repair_open: true })
            .map_err(|e| e.to_string())?;
    assert!(fixed_b.ok);
    assert!(fixed_b.repaired);
    assert_eq!(fixed_b.valid_records, 11);

    let reader_b =
        PackReader::open(&pack_b, None).map_err(|e| e.to_string())?;
    for (loc, want_sha) in &locs_b[..11] {
        let rec = reader_b
            .read_loc(*loc, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(sha256_bytes(&rec.raw), *want_sha);
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn cli_pack_dict_train_import_cat_and_fsck_roundtrip()
-> Result<(), String> {
    let Some(nnusctl) = find_nnusctl() else {
        return Ok(());
    };

    let dir = temp_dir("cli")?;
    let corpus_dir = dir.join("corpus");
    let pool_dir = dir.join("persistent");
    let dict_file = dir.join("global-1.zdict");
    fs::create_dir_all(&corpus_dir).map_err(|e| e.to_string())?;

    let mut expected_shas = Vec::new();
    for i in 0..48 {
        let msg = synthetic_rfc5322(i);
        expected_shas.push(sha256_bytes(&msg));
        fs::write(corpus_dir.join(format!("{i:04}.eml")), &msg)
            .map_err(|e| e.to_string())?;
    }

    // 1. dict-train
    let train = Command::new(&nnusctl)
        .args(["pack", "dict-train", "--scope", "global", "--input"])
        .arg(&corpus_dir)
        .args(["--size", "16384", "--out"])
        .arg(&dict_file)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        train.status.success(),
        "dict-train failed: {}",
        String::from_utf8_lossy(&train.stderr)
    );
    assert!(dict_file.is_file());

    // 2. import --pool persistent --dict ... --seal --json
    let imp = Command::new(&nnusctl)
        .args(["pack", "import", "--pool", "persistent", "--input"])
        .arg(&corpus_dir)
        .arg("--dir")
        .arg(&pool_dir)
        .arg("--dict")
        .arg(&dict_file)
        .args(["--seal", "--json"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        imp.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_val: serde_json::Value =
        serde_json::from_slice(&imp.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(imp_val["records"], 48);
    assert_eq!(imp_val["sealed"], true);
    let items = imp_val["items"]
        .as_array()
        .ok_or_else(|| "missing items array".to_owned())?;

    // 3. pack cat <loc> matches SHA-256 verbatim for sample records.
    for idx in [0usize, 17, 47] {
        let loc = items[idx]["loc"]
            .as_u64()
            .ok_or_else(|| "missing loc".to_owned())?;
        let cat = Command::new(&nnusctl)
            .args(["pack", "cat", &loc.to_string(), "--dir"])
            .arg(&pool_dir)
            .arg("--dict")
            .arg(&dict_file)
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            cat.status.success(),
            "cat failed: {}",
            String::from_utf8_lossy(&cat.stderr)
        );
        assert_eq!(sha256_bytes(&cat.stdout), expected_shas[idx]);
    }

    // 4. pack import rejects pack_id=0 and pack_id=2^31.
    for bad_id in ["0", "2147483648"] {
        let bad = Command::new(&nnusctl)
            .args(["pack", "import", "--pool", "cache", "--input"])
            .arg(&corpus_dir)
            .arg("--dir")
            .arg(&pool_dir)
            .args(["--pack-id", bad_id])
            .output()
            .map_err(|e| e.to_string())?;
        assert!(!bad.status.success());
    }

    // 5. pack fsck --json passes on sealed pack.
    let fsck = Command::new(&nnusctl)
        .args(["pack", "fsck", "--dir"])
        .arg(&pool_dir)
        .arg("--dict")
        .arg(&dict_file)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        fsck.status.success(),
        "fsck failed: {}",
        String::from_utf8_lossy(&fsck.stderr)
    );
    let fsck_val: serde_json::Value =
        serde_json::from_slice(&fsck.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(fsck_val["ok"], true);
    assert_eq!(fsck_val["checked"], 1);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
