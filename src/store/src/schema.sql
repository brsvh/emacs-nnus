-- Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
-- Complete 20-table SQLite STRICT schema for nnus (schema_version = 1).

CREATE TABLE IF NOT EXISTS meta(
  key   TEXT PRIMARY KEY,
  value ANY
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS account(
  id      INTEGER PRIMARY KEY,
  kind    TEXT NOT NULL CHECK (kind IN ('nntp','imap','rss','smtp','local')),
  name    TEXT NOT NULL UNIQUE,
  config  TEXT NOT NULL,
  caps    TEXT,
  state   INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE IF NOT EXISTS folder(
  id             INTEGER PRIMARY KEY,
  account        INTEGER NOT NULL REFERENCES account(id),
  name           TEXT NOT NULL,
  kind           INTEGER NOT NULL,
  epoch          INTEGER NOT NULL DEFAULT 0,
  srv_low        INTEGER,
  srv_high       INTEGER,
  srv_count      INTEGER,
  ov_low         INTEGER,
  ov_high        INTEGER NOT NULL DEFAULT 0,
  highest_modseq INTEGER,
  next_num       INTEGER NOT NULL DEFAULT 1,
  policy         TEXT,
  level          INTEGER NOT NULL DEFAULT 3,
  subscribed     INTEGER NOT NULL DEFAULT 1,
  unread         INTEGER NOT NULL DEFAULT 0,
  UNIQUE (account, name)
) STRICT;

CREATE TABLE IF NOT EXISTS message(
  id           INTEGER PRIMARY KEY,
  mid_h        INTEGER NOT NULL,
  state        INTEGER NOT NULL,
  xflags       INTEGER NOT NULL DEFAULT 0,
  thread_flags INTEGER NOT NULL DEFAULT 0,
  date         INTEGER,
  arrived      INTEGER,
  parent       INTEGER,
  root         INTEGER,
  bytes        INTEGER,
  lines        INTEGER,
  mime_class   INTEGER,
  loc          INTEGER,
  body_h       BLOB,
  subj_h       INTEGER,
  mid          TEXT NOT NULL,
  subject      TEXT,
  author       TEXT,
  refs         BLOB
) STRICT;

CREATE INDEX IF NOT EXISTS message_mid_h
  ON message(mid_h);
CREATE INDEX IF NOT EXISTS message_parent
  ON message(parent) WHERE parent IS NOT NULL;
CREATE INDEX IF NOT EXISTS message_root_date
  ON message(root, date);
CREATE INDEX IF NOT EXISTS message_subjfb
  ON message(subj_h, date) WHERE refs IS NULL AND subj_h IS NOT NULL;

CREATE TABLE IF NOT EXISTS membership(
  folder  INTEGER NOT NULL,
  epoch   INTEGER NOT NULL DEFAULT 0,
  num     INTEGER NOT NULL,
  aid     INTEGER NOT NULL,
  sflags  INTEGER NOT NULL DEFAULT 0,
  modseq  INTEGER,
  PRIMARY KEY (folder, epoch, num)
) WITHOUT ROWID, STRICT;

CREATE INDEX IF NOT EXISTS membership_aid
  ON membership(aid);

CREATE TABLE IF NOT EXISTS keyword(
  id      INTEGER PRIMARY KEY,
  account INTEGER NOT NULL,
  name    TEXT NOT NULL,
  UNIQUE (account, name)
) STRICT;

CREATE TABLE IF NOT EXISTS membership_kw(
  folder INTEGER NOT NULL,
  epoch  INTEGER NOT NULL DEFAULT 0,
  num    INTEGER NOT NULL,
  kw     INTEGER NOT NULL,
  PRIMARY KEY (folder, epoch, num, kw)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS marks(
  folder  INTEGER NOT NULL,
  kind    INTEGER NOT NULL,
  epoch   INTEGER NOT NULL,
  bitmap  BLOB NOT NULL,
  version INTEGER NOT NULL,
  PRIMARY KEY (folder, kind)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS global_marks(
  kind      INTEGER PRIMARY KEY,
  bitmap    BLOB NOT NULL,
  built_seq INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS global_marks_journal(
  seq   INTEGER PRIMARY KEY,
  kind  INTEGER NOT NULL,
  op    INTEGER NOT NULL,
  aids  BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS zdict(
  id      INTEGER PRIMARY KEY,
  scope   TEXT NOT NULL,
  sha256  BLOB NOT NULL UNIQUE,
  path    TEXT NOT NULL,
  samples INTEGER NOT NULL,
  created INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS pack(
  id          INTEGER PRIMARY KEY,
  pool        INTEGER NOT NULL,
  generation  INTEGER NOT NULL,
  path        TEXT NOT NULL UNIQUE,
  dict        INTEGER NOT NULL REFERENCES zdict(id),
  level       INTEGER NOT NULL,
  state       INTEGER NOT NULL,
  frames      INTEGER NOT NULL DEFAULT 0,
  bytes       INTEGER NOT NULL DEFAULT 0,
  live_frames INTEGER NOT NULL DEFAULT 0,
  live_bytes  INTEGER NOT NULL DEFAULT 0,
  created     INTEGER NOT NULL,
  sealed      INTEGER
) STRICT;

CREATE INDEX IF NOT EXISTS pack_pool_state
  ON pack(pool, state, generation);

CREATE TABLE IF NOT EXISTS article_rev(
  aid    INTEGER NOT NULL,
  rev    INTEGER NOT NULL,
  loc    INTEGER NOT NULL,
  body_h BLOB NOT NULL,
  seen   INTEGER NOT NULL,
  PRIMARY KEY (aid, rev)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS feed_item(
  folder    INTEGER NOT NULL,
  guid_h    INTEGER NOT NULL,
  guid      TEXT NOT NULL,
  aid       INTEGER NOT NULL,
  content_h BLOB,
  updated   INTEGER,
  PRIMARY KEY (folder, guid_h, guid)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS feed_state(
  folder        INTEGER PRIMARY KEY,
  etag          TEXT,
  last_modified TEXT,
  last_fetch    INTEGER,
  next_fetch    INTEGER,
  http_status   INTEGER,
  error         TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS sync_oplog(
  seq         INTEGER PRIMARY KEY,
  folder      INTEGER NOT NULL,
  epoch       INTEGER NOT NULL,
  num         INTEGER NOT NULL,
  op          INTEGER NOT NULL,
  arg         TEXT,
  base_modseq INTEGER,
  state       INTEGER NOT NULL DEFAULT 0,
  tries       INTEGER NOT NULL DEFAULT 0,
  created     INTEGER NOT NULL,
  error       TEXT
) STRICT;

CREATE INDEX IF NOT EXISTS sync_oplog_pending
  ON sync_oplog(folder, state) WHERE state IN (0, 1);

CREATE TABLE IF NOT EXISTS draft(
  id          INTEGER PRIMARY KEY,
  reply_to    INTEGER,
  headers     TEXT NOT NULL,
  body_loc    INTEGER,
  attachments TEXT,
  updated     INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS outbox_job(
  id         INTEGER PRIMARY KEY,
  kind       INTEGER NOT NULL,
  account    INTEGER NOT NULL REFERENCES account(id),
  mid        TEXT NOT NULL UNIQUE,
  loc        INTEGER NOT NULL,
  envelope   TEXT NOT NULL,
  state      INTEGER NOT NULL,
  attempts   INTEGER NOT NULL DEFAULT 0,
  next_try   INTEGER,
  last_error TEXT,
  reply      TEXT,
  fcc        TEXT,
  created    INTEGER NOT NULL,
  updated    INTEGER NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS outbox_due
  ON outbox_job(state, next_try);

CREATE TABLE IF NOT EXISTS crypto_status(
  aid       INTEGER NOT NULL,
  part      INTEGER NOT NULL,
  kind      INTEGER NOT NULL,
  status    INTEGER NOT NULL,
  signer    TEXT,
  fpr       TEXT,
  checked   INTEGER NOT NULL,
  trust_gen INTEGER,
  PRIMARY KEY (aid, part)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS index_queue(
  seq INTEGER PRIMARY KEY,
  aid INTEGER NOT NULL,
  op  INTEGER NOT NULL
) STRICT;
