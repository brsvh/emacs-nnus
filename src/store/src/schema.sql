-- Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
-- Complete 25-table SQLite STRICT schema for nnus (schema_version = 1).

CREATE TABLE IF NOT EXISTS meta(
  key   TEXT PRIMARY KEY,
  value ANY
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS server(
  id             INTEGER PRIMARY KEY,
  kind           TEXT NOT NULL CHECK (
    kind IN ('nntp','imap','feed','smtp','local','maildir')
  ),
  name           TEXT NOT NULL UNIQUE,
  config         TEXT NOT NULL,
  caps           TEXT,
  state          INTEGER NOT NULL DEFAULT 0,
  active_fetched INTEGER,
  ephemeral      INTEGER NOT NULL DEFAULT 0 CHECK (ephemeral IN (0, 1))
) STRICT;

CREATE TABLE IF NOT EXISTS group_info(
  id             INTEGER PRIMARY KEY,
  server         INTEGER NOT NULL REFERENCES server(id),
  name           TEXT NOT NULL,
  kind           INTEGER NOT NULL,
  epoch          INTEGER NOT NULL DEFAULT 0,
  active_low     INTEGER,
  active_high    INTEGER,
  active_count   INTEGER,
  active_status  TEXT,
  first_seen     INTEGER,
  active_seen    INTEGER,
  ov_low         INTEGER,
  ov_high        INTEGER NOT NULL DEFAULT 0,
  highest_modseq INTEGER,
  next_num       INTEGER NOT NULL DEFAULT 1,
  params         TEXT,
  level          INTEGER NOT NULL DEFAULT 3 CHECK (level BETWEEN 1 AND 9),
  unread         INTEGER NOT NULL DEFAULT 0,
  pos            INTEGER NOT NULL DEFAULT 0,
  description    TEXT,
  desc_fetched   INTEGER,
  UNIQUE (server, name)
) STRICT;

CREATE INDEX IF NOT EXISTS group_info_level_pos
  ON group_info(level, pos, id);

CREATE TABLE IF NOT EXISTS article(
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
  refs         BLOB,
  extra        TEXT
) STRICT;

CREATE INDEX IF NOT EXISTS article_mid_h
  ON article(mid_h);
CREATE INDEX IF NOT EXISTS article_parent
  ON article(parent) WHERE parent IS NOT NULL;
CREATE INDEX IF NOT EXISTS article_root_date
  ON article(root, date);
CREATE INDEX IF NOT EXISTS article_subjfb
  ON article(subj_h, date) WHERE refs IS NULL AND subj_h IS NOT NULL;

CREATE TABLE IF NOT EXISTS group_article(
  grp     INTEGER NOT NULL,
  epoch   INTEGER NOT NULL DEFAULT 0,
  artnum  INTEGER NOT NULL,
  aid     INTEGER NOT NULL,
  sflags  INTEGER NOT NULL DEFAULT 0,
  modseq  INTEGER,
  PRIMARY KEY (grp, epoch, artnum)
) WITHOUT ROWID, STRICT;

CREATE INDEX IF NOT EXISTS group_article_aid
  ON group_article(aid);

CREATE TABLE IF NOT EXISTS keyword(
  id     INTEGER PRIMARY KEY,
  server INTEGER NOT NULL,
  name   TEXT NOT NULL,
  UNIQUE (server, name)
) STRICT;

CREATE TABLE IF NOT EXISTS group_article_kw(
  grp    INTEGER NOT NULL,
  epoch  INTEGER NOT NULL DEFAULT 0,
  artnum INTEGER NOT NULL,
  kw     INTEGER NOT NULL,
  PRIMARY KEY (grp, epoch, artnum, kw)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS mark(
  grp     INTEGER NOT NULL,
  kind    INTEGER NOT NULL,
  epoch   INTEGER NOT NULL,
  bitmap  BLOB NOT NULL,
  version INTEGER NOT NULL,
  PRIMARY KEY (grp, kind)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS sync_range(
  grp     INTEGER NOT NULL,
  kind    INTEGER NOT NULL,
  epoch   INTEGER NOT NULL,
  bitmap  BLOB NOT NULL,
  version INTEGER NOT NULL,
  PRIMARY KEY (grp, kind)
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
  grp       INTEGER NOT NULL,
  guid_h    INTEGER NOT NULL,
  guid      TEXT NOT NULL,
  aid       INTEGER NOT NULL,
  content_h BLOB,
  updated   INTEGER,
  PRIMARY KEY (grp, guid_h, guid)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS feed_state(
  grp           INTEGER PRIMARY KEY,
  etag          TEXT,
  last_modified TEXT,
  last_fetch    INTEGER,
  next_fetch    INTEGER,
  http_status   INTEGER,
  error         TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS sync_oplog(
  seq         INTEGER PRIMARY KEY,
  grp         INTEGER NOT NULL,
  epoch       INTEGER NOT NULL,
  artnum      INTEGER NOT NULL,
  op          INTEGER NOT NULL,
  arg         TEXT,
  base_modseq INTEGER,
  state       INTEGER NOT NULL DEFAULT 0,
  tries       INTEGER NOT NULL DEFAULT 0,
  created     INTEGER NOT NULL,
  error       TEXT
) STRICT;

CREATE INDEX IF NOT EXISTS sync_oplog_pending
  ON sync_oplog(grp, state) WHERE state IN (0, 1);

CREATE TABLE IF NOT EXISTS draft(
  id          INTEGER PRIMARY KEY,
  reply_to    INTEGER,
  headers     TEXT NOT NULL,
  body_loc    INTEGER,
  attachments TEXT,
  updated     INTEGER NOT NULL,
  flags       INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE IF NOT EXISTS send_queue(
  id         INTEGER PRIMARY KEY,
  kind       INTEGER NOT NULL,
  server     INTEGER NOT NULL REFERENCES server(id),
  mid        TEXT NOT NULL UNIQUE,
  loc        INTEGER NOT NULL,
  envelope   TEXT NOT NULL,
  state      INTEGER NOT NULL,
  attempts   INTEGER NOT NULL DEFAULT 0,
  next_try   INTEGER,
  last_error TEXT,
  reply      TEXT,
  gcc        TEXT,
  created    INTEGER NOT NULL,
  updated    INTEGER NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS send_queue_due
  ON send_queue(state, next_try);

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

CREATE TABLE IF NOT EXISTS topic(
  id     INTEGER PRIMARY KEY,
  name   TEXT NOT NULL UNIQUE,
  parent INTEGER REFERENCES topic(id),
  pos    INTEGER NOT NULL DEFAULT 0,
  hidden INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE IF NOT EXISTS group_topic(
  grp   INTEGER NOT NULL REFERENCES group_info(id) ON DELETE CASCADE,
  topic INTEGER NOT NULL REFERENCES topic(id) ON DELETE CASCADE,
  pos   INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (grp, topic)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS maildir_entry(
  grp         INTEGER NOT NULL,
  epoch       INTEGER NOT NULL DEFAULT 0,
  artnum      INTEGER NOT NULL,
  aid         INTEGER NOT NULL,
  subdir      TEXT NOT NULL CHECK (subdir IN ('cur', 'new')),
  filename    TEXT NOT NULL,
  base_prefix TEXT NOT NULL,
  uid         INTEGER,
  disk_flags  TEXT NOT NULL DEFAULT '',
  size        INTEGER NOT NULL,
  mtime_ns    INTEGER NOT NULL,
  PRIMARY KEY (grp, epoch, artnum)
) WITHOUT ROWID, STRICT;

CREATE INDEX IF NOT EXISTS maildir_entry_aid
  ON maildir_entry(aid);

CREATE TABLE IF NOT EXISTS maildir_folder_state(
  grp          INTEGER PRIMARY KEY REFERENCES group_info(id) ON DELETE CASCADE,
  rel_path     TEXT NOT NULL,
  cur_mtime_ns INTEGER NOT NULL DEFAULT 0,
  new_mtime_ns INTEGER NOT NULL DEFAULT 0,
  last_scan    INTEGER NOT NULL DEFAULT 0
) STRICT;
