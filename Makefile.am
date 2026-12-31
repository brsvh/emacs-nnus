# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Top-level GNU Automake file for nnus.

CARGO_COMMON_FLAGS = \
	--manifest-path "$(abs_top_srcdir)/Cargo.toml" \
	--target-dir "$(abs_top_builddir)/target" \
	--locked

CARGO_BIN_DIR = $(abs_top_builddir)/target/$(CARGO_TARGET_SUBDIR)
RUST_BINS = nnusd nnusctl

# GNU Emacs Lisp frontend
dist_lisp_LISP = \
	lisp/nnus-agent.el \
	lisp/nnus-article-format.el \
	lisp/nnus-article-html.el \
	lisp/nnus-article-view.el \
	lisp/nnus-article-wash.el \
	lisp/nnus-article-widgets.el \
	lisp/nnus-article.el \
	lisp/nnus-browse.el \
	lisp/nnus-category.el \
	lisp/nnus-faces.el \
	lisp/nnus-group-core.el \
	lisp/nnus-group-format.el \
	lisp/nnus-group-ops.el \
	lisp/nnus-group.el \
	lisp/nnus-ipc.el \
	lisp/nnus-mime.el \
	lisp/nnus-render-glyphs.el \
	lisp/nnus-render.el \
	lisp/nnus-search.el \
	lisp/nnus-server.el \
	lisp/nnus-summary-article.el \
	lisp/nnus-summary-core.el \
	lisp/nnus-summary-format.el \
	lisp/nnus-summary-marks.el \
	lisp/nnus-summary-ops.el \
	lisp/nnus-summary-refer.el \
	lisp/nnus-summary-viewport.el \
	lisp/nnus-summary.el \
	lisp/nnus-topic.el \
	lisp/nnus-util.el \
	lisp/nnus-window.el \
	lisp/nnus.el
AM_ELCFLAGS = -L "$(srcdir)/lisp" $(EMACS_TEXTUI_FLAG)
ELISP_CHECK_FILES = \
	$(dist_lisp_LISP) \
	build-aux/check-doc-sync.el \
	build-aux/check-elisp.el \
	build-aux/check-elisp-docs.el \
	build-aux/check-elisp-privacy.el \
	build-aux/check-frame-latency.el \
	test/nnus/run-tests.el \
	test/nnus/nnus-test-helpers.el \
	test/nnus/nnus-tests.el \
	test/nnus/nnus-agent-tests.el \
	test/nnus/nnus-article-tests.el \
	test/nnus/nnus-env-tests.el \
	test/nnus/nnus-group-tests.el \
	test/nnus/nnus-ipc-tests.el \
	test/nnus/nnus-mime-tests.el \
	test/nnus/nnus-render-tests.el \
	test/nnus/nnus-search-tests.el \
	test/nnus/nnus-server-tests.el \
	test/nnus/nnus-summary-tests.el \
	test/nnus/nnus-topic-tests.el \
	test/nnus/nnus-util-tests.el \
	test/nnus/nnus-window-tests.el \
	test/bench/nnus-bench.el

# GNU Texinfo & man documentation
info_TEXINFOS = doc/nnus.texi
doc_nnus_TEXINFOS = \
	doc/agent-search.texi \
	doc/commands-ref.texi \
	doc/config-ref.texi \
	doc/daemon-ctl.texi \
	doc/fdl.texi \
	doc/formats-ref.texi \
	doc/group-topic.texi \
	doc/ipc-ref.texi \
	doc/keymaps-ref.texi \
	doc/options-faces-ref.texi \
	doc/overview.texi \
	doc/protocols-behavior.texi \
	doc/quickstart.texi \
	doc/summary-article.texi
dist_man1_MANS = doc/nnusd.1 doc/nnusctl.1
dist_man5_MANS = doc/nnus-config.5

EXTRA_DIST = \
	COPYING \
	NEWS \
	README \
	Cargo.toml \
	Cargo.lock \
	autogen.sh \
	.dir-locals.el \
	etc/config.toml.example \
	flake.nix \
	flake.lock \
	tool/checks.nix \
	tool/flake.nix \
	tool/flake.lock \
	tool/flake-module.nix \
	tool/formatter.nix \
	tool/devshells/default.nix \
	build-aux/check-crate-dag.sh \
	build-aux/check-doc-sync.el \
	build-aux/check-doc-sync.sh \
	build-aux/check-elisp.el \
	build-aux/check-elisp-docs.el \
	build-aux/check-elisp-privacy.el \
	build-aux/check-extra-dist.sh \
	build-aux/check-frame-latency.el \
	build-aux/check-no-gnus.sh \
	build-aux/check-rustdoc.sh \
	build-aux/run-e2e.sh \
	src/core/Cargo.toml \
	src/core/src/auth.rs \
	src/core/src/config.rs \
	src/core/src/config/agent.rs \
	src/core/src/config/auth.rs \
	src/core/src/config/feed.rs \
	src/core/src/config/general.rs \
	src/core/src/config/redacted.rs \
	src/core/src/config/server.rs \
	src/core/src/config/tests.rs \
	src/core/src/error.rs \
	src/core/src/ids.rs \
	src/core/src/lib.rs \
	src/core/src/pack.rs \
	src/core/src/secret.rs \
	src/core/src/time.rs \
	src/core/src/xdg.rs \
	src/ctl/Cargo.toml \
	src/ctl/src/args.rs \
	src/ctl/src/bench.rs \
	src/ctl/src/db.rs \
	src/ctl/src/doctor.rs \
	src/ctl/src/feed.rs \
	src/ctl/src/fetch.rs \
	src/ctl/src/group.rs \
	src/ctl/src/lifecycle.rs \
	src/ctl/src/lock.rs \
	src/ctl/src/maildir.rs \
	src/ctl/src/main.rs \
	src/ctl/src/oplog.rs \
	src/ctl/src/pack.rs \
	src/ctl/src/pack/inspect.rs \
	src/ctl/src/ping.rs \
	src/ctl/src/refer.rs \
	src/ctl/src/search.rs \
	src/ctl/src/server.rs \
	src/ctl/src/server/config_auth.rs \
	src/ctl/src/show.rs \
	src/ctl/src/show/bench_mime.rs \
	src/ctl/src/sync.rs \
	src/ctl/src/thread.rs \
	src/ctl/src/topic.rs \
	src/daemon/Cargo.toml \
	src/daemon/src/article.rs \
	src/daemon/src/article/fetch.rs \
	src/daemon/src/article/get.rs \
	src/daemon/src/article/part.rs \
	src/daemon/src/article/raw.rs \
	src/daemon/src/article/transfer.rs \
	src/daemon/src/errors.rs \
	src/daemon/src/events.rs \
	src/daemon/src/feeds.rs \
	src/daemon/src/groups.rs \
	src/daemon/src/groups/lifecycle.rs \
	src/daemon/src/groups/manage.rs \
	src/daemon/src/groups/sync.rs \
	src/daemon/src/imap_idle.rs \
	src/daemon/src/jobs.rs \
	src/daemon/src/lifecycle.rs \
	src/daemon/src/lifecycle/agent.rs \
	src/daemon/src/lifecycle/expire.rs \
	src/daemon/src/lifecycle/persist.rs \
	src/daemon/src/lifecycle/policy.rs \
	src/daemon/src/main.rs \
	src/daemon/src/oplog.rs \
	src/daemon/src/refer.rs \
	src/daemon/src/refer/plan.rs \
	src/daemon/src/refer/remote.rs \
	src/daemon/src/rpc.rs \
	src/daemon/src/runtime.rs \
	src/daemon/src/search.rs \
	src/daemon/src/server.rs \
	src/daemon/src/servers.rs \
	src/daemon/src/servers/bogus.rs \
	src/daemon/src/servers/browse.rs \
	src/daemon/src/servers/manage.rs \
	src/daemon/src/stage.rs \
	src/daemon/src/state.rs \
	src/daemon/src/topics.rs \
	src/daemon/src/views.rs \
	src/daemon/src/views/events.rs \
	src/daemon/src/views/limit.rs \
	src/daemon/src/views/limit_insert.rs \
	src/daemon/src/views/marks.rs \
	src/daemon/src/views/open.rs \
	src/daemon/src/views/process.rs \
	src/daemon/src/views/sort.rs \
	src/daemon/src/views/tests.rs \
	src/daemon/src/views/thread.rs \
	src/daemon/src/views/thread_edit.rs \
	src/daemon/src/views/window.rs \
	src/feed/Cargo.toml \
	src/feed/src/discover.rs \
	src/feed/src/error.rs \
	src/feed/src/http.rs \
	src/feed/src/lib.rs \
	src/feed/src/opml.rs \
	src/feed/src/parse.rs \
	src/feed/src/ssrf.rs \
	src/feed/src/synth.rs \
	src/imap/Cargo.toml \
	src/imap/src/codec.rs \
	src/imap/src/codec/base64.rs \
	src/imap/src/codec/parse.rs \
	src/imap/src/codec/sexp.rs \
	src/imap/src/codec/utf7.rs \
	src/imap/src/lib.rs \
	src/imap/src/pool.rs \
	src/imap/src/tls.rs \
	src/imap/src/transport.rs \
	src/imap/src/transport/commands.rs \
	src/imap/src/transport/handshake.rs \
	src/imap/src/transport/idle.rs \
	src/imap/src/transport/stream.rs \
	src/imap/src/transport/wire.rs \
	src/imap/src/transport/write.rs \
	src/imap/src/types.rs \
	src/index/Cargo.toml \
	src/index/src/error.rs \
	src/index/src/lib.rs \
	src/index/src/query.rs \
	src/index/src/query/collectors.rs \
	src/index/src/query/eval.rs \
	src/index/src/query/parser.rs \
	src/index/src/query/tests.rs \
	src/index/src/schema.rs \
	src/index/src/tokenizer.rs \
	src/index/src/worker.rs \
	src/maildir/Cargo.toml \
	src/maildir/src/discovery.rs \
	src/maildir/src/error.rs \
	src/maildir/src/filename.rs \
	src/maildir/src/io.rs \
	src/maildir/src/lib.rs \
	src/maildir/src/scan.rs \
	src/maildir/src/write.rs \
	src/mime/Cargo.toml \
	src/mime/src/charset.rs \
	src/mime/src/classify.rs \
	src/mime/src/decode.rs \
	src/mime/src/decode/extract.rs \
	src/mime/src/decode/headers.rs \
	src/mime/src/decode/mbox.rs \
	src/mime/src/decode/tree.rs \
	src/mime/src/error.rs \
	src/mime/src/flowed.rs \
	src/mime/src/html.rs \
	src/mime/src/html/embed.rs \
	src/mime/src/lib.rs \
	src/mime/src/parts.rs \
	src/mime/src/wash.rs \
	src/mime/src/wash/dates.rs \
	src/mime/src/wash/decode.rs \
	src/mime/src/wash/headers.rs \
	src/mime/src/wash/outlook.rs \
	src/mime/src/wash/tests.rs \
	src/mime/src/wash/text.rs \
	src/nntp/Cargo.toml \
	src/nntp/src/lib.rs \
	src/nntp/src/overview.rs \
	src/nntp/src/platform.rs \
	src/nntp/src/pool.rs \
	src/nntp/src/tls.rs \
	src/nntp/src/transport.rs \
	src/nntp/src/transport/commands.rs \
	src/nntp/src/transport/handshake.rs \
	src/nntp/src/transport/stream.rs \
	src/nntp/src/transport/tests.rs \
	src/nntp/src/transport/wire.rs \
	src/pack/Cargo.toml \
	src/pack/src/compact.rs \
	src/pack/src/dict.rs \
	src/pack/src/error.rs \
	src/pack/src/format.rs \
	src/pack/src/fsck.rs \
	src/pack/src/lib.rs \
	src/pack/src/platform.rs \
	src/pack/src/reader.rs \
	src/pack/src/writer.rs \
	src/proto/Cargo.toml \
	src/proto/src/error.rs \
	src/proto/src/frame.rs \
	src/proto/src/lib.rs \
	src/proto/src/msg.rs \
	src/proto/src/msg/article.rs \
	src/proto/src/msg/common.rs \
	src/proto/src/msg/events.rs \
	src/proto/src/msg/group.rs \
	src/proto/src/msg/lifecycle.rs \
	src/proto/src/msg/search.rs \
	src/proto/src/msg/server.rs \
	src/proto/src/msg/session.rs \
	src/proto/src/msg/tests.rs \
	src/proto/src/msg/topic.rs \
	src/proto/src/msg/view.rs \
	src/store/Cargo.toml \
	src/store/src/error.rs \
	src/store/src/hash.rs \
	src/store/src/lib.rs \
	src/store/src/marks.rs \
	src/store/src/oplog.rs \
	src/store/src/reader.rs \
	src/store/src/reader/article.rs \
	src/store/src/reader/feed.rs \
	src/store/src/reader/group.rs \
	src/store/src/reader/imap.rs \
	src/store/src/reader/index.rs \
	src/store/src/reader/maildir.rs \
	src/store/src/reader/marks.rs \
	src/store/src/reader/oplog.rs \
	src/store/src/reader/pack.rs \
	src/store/src/reader/server.rs \
	src/store/src/reader/topic.rs \
	src/store/src/reader/types.rs \
	src/store/src/reader/verify.rs \
	src/store/src/recovery.rs \
	src/store/src/schema.rs \
	src/store/src/schema.sql \
	src/store/src/state.rs \
	src/store/src/thread_ops.rs \
	src/store/src/thread_ops/write.rs \
	src/store/src/writer.rs \
	src/store/src/writer/cmd.rs \
	src/store/src/writer/engine.rs \
	src/store/src/writer/feed.rs \
	src/store/src/writer/group.rs \
	src/store/src/writer/group_data.rs \
	src/store/src/writer/group_order.rs \
	src/store/src/writer/imap.rs \
	src/store/src/writer/imap/apply.rs \
	src/store/src/writer/imap/marks.rs \
	src/store/src/writer/lifecycle.rs \
	src/store/src/writer/maildir.rs \
	src/store/src/writer/marks.rs \
	src/store/src/writer/marks/batch.rs \
	src/store/src/writer/marks/select.rs \
	src/store/src/writer/marks_bulk.rs \
	src/store/src/writer/marks_global.rs \
	src/store/src/writer/oplog.rs \
	src/store/src/writer/overview.rs \
	src/store/src/writer/pack.rs \
	src/store/src/writer/server.rs \
	src/store/src/writer/tests.rs \
	src/store/src/writer/topic.rs \
	src/store/src/writer/transfer.rs \
	src/store/src/writer/types.rs \
	src/sync/Cargo.toml \
	src/sync/src/auth.rs \
	src/sync/src/auth/authinfo.rs \
	src/sync/src/auth/providers.rs \
	src/sync/src/auth/tests.rs \
	src/sync/src/backend.rs \
	src/sync/src/body.rs \
	src/sync/src/error.rs \
	src/sync/src/feed.rs \
	src/sync/src/feed/poll.rs \
	src/sync/src/imap.rs \
	src/sync/src/imap/bodies.rs \
	src/sync/src/imap/sync.rs \
	src/sync/src/lib.rs \
	src/sync/src/lifecycle.rs \
	src/sync/src/lifecycle/compact.rs \
	src/sync/src/lifecycle/expire.rs \
	src/sync/src/lifecycle/mail_expiry.rs \
	src/sync/src/lifecycle/persist.rs \
	src/sync/src/lifecycle/target.rs \
	src/sync/src/lifecycle/tests.rs \
	src/sync/src/maildir.rs \
	src/sync/src/maildir/managed.rs \
	src/sync/src/maildir/transfer.rs \
	src/sync/src/nntp.rs \
	src/sync/src/nntp/active.rs \
	src/sync/src/nntp/backfill.rs \
	src/sync/src/nntp/body.rs \
	src/sync/src/nntp/describe.rs \
	src/sync/src/nntp/headers.rs \
	src/sync/src/nntp/overview.rs \
	src/sync/src/nntp/overview/pipeline.rs \
	src/sync/src/nntp/overview/ranges.rs \
	src/sync/src/nntp/refer.rs \
	src/sync/src/nntp/roller.rs \
	src/sync/src/nntp/runtime.rs \
	src/sync/src/oplog.rs \
	src/sync/src/oplog/imap.rs \
	src/sync/src/oplog/maildir.rs \
	src/sync/src/transfer.rs \
	src/sync/src/transfer/delivery.rs \
	src/sync/src/transfer/groups.rs \
	src/sync/src/transfer/helpers.rs \
	src/sync/src/transfer/import.rs \
	src/sync/src/transfer/tests.rs \
	src/thread/Cargo.toml \
	src/thread/src/error.rs \
	src/thread/src/flags.rs \
	src/thread/src/lib.rs \
	src/thread/src/rethread.rs \
	src/thread/src/snapshot.rs \
	src/thread/src/snapshot/assemble.rs \
	src/thread/src/snapshot/build.rs \
	src/thread/src/snapshot/query.rs \
	src/thread/src/snapshot/ring.rs \
	src/thread/src/snapshot/slab.rs \
	src/thread/src/snapshot/tests.rs \
	src/thread/src/sort.rs \
	src/thread/src/stitch.rs \
	src/thread/src/view.rs \
	src/thread/src/view/limit.rs \
	src/thread/src/view/limit_eval.rs \
	src/thread/src/view/nav.rs \
	src/thread/src/view/targets.rs \
	src/thread/src/view/tests.rs \
	test/bench/Cargo.toml \
	test/bench/benches/pack.rs \
	test/bench/benches/smoke.rs \
	test/bench/benches/store.rs \
	test/bench/benches/thread.rs \
	test/bench/nnus-bench.el \
	test/bench/src/lib.rs \
	test/engine/Cargo.toml \
	test/engine/src/lib.rs \
	test/engine/tests/config_combinatorial.rs \
	test/engine/tests/feed_sync.rs \
	test/engine/tests/imap_dovecot_live.rs \
	test/engine/tests/imap_sync.rs \
	test/engine/tests/mime_decode.rs \
	test/engine/tests/nntp_bodies.rs \
	test/engine/tests/nntp_external_live.rs \
	test/engine/tests/nntp_overview.rs \
	test/engine/tests/nntp_transport.rs \
	test/engine/tests/pack_storage.rs \
	test/engine/tests/smoke.rs \
	test/engine/tests/store_sqlite.rs \
	test/engine/tests/thread_engine.rs \
	test/engine/tests/writeback_oplog.rs \
	test/nnus/nnus-agent-tests.el \
	test/nnus/nnus-article-tests.el \
	test/nnus/nnus-env-tests.el \
	test/nnus/nnus-group-tests.el \
	test/nnus/nnus-ipc-tests.el \
	test/nnus/nnus-mime-tests.el \
	test/nnus/nnus-render-tests.el \
	test/nnus/nnus-search-tests.el \
	test/nnus/nnus-server-tests.el \
	test/nnus/nnus-summary-tests.el \
	test/nnus/nnus-test-helpers.el \
	test/nnus/nnus-tests.el \
	test/nnus/nnus-topic-tests.el \
	test/nnus/nnus-util-tests.el \
	test/nnus/nnus-window-tests.el \
	test/nnus/run-tests.el \
	test/nnusctl/Cargo.toml \
	test/nnusctl/src/lib.rs \
	test/nnusctl/tests/cli_config_matrix.rs \
	test/nnusctl/tests/cli_env.rs \
	test/nnusctl/tests/cli_feed.rs \
	test/nnusctl/tests/cli_imap.rs \
	test/nnusctl/tests/cli_maildir.rs \
	test/nnusctl/tests/cli_rpc.rs \
	test/nnusctl/tests/cli_writeback.rs \
	test/nnusd/Cargo.toml \
	test/nnusd/src/lib.rs \
	test/nnusd/tests/article_fetch_stage.rs \
	test/nnusd/tests/article_refer.rs \
	test/nnusd/tests/article_wash_mime.rs \
	test/nnusd/tests/config_runtime_matrix.rs \
	test/nnusd/tests/feed_e2e.rs \
	test/nnusd/tests/groups_topics_servers.rs \
	test/nnusd/tests/imap_e2e.rs \
	test/nnusd/tests/ipc_runtime.rs \
	test/nnusd/tests/maildir_e2e.rs \
	test/nnusd/tests/persist_agent_expire.rs \
	test/nnusd/tests/search_tantivy.rs \
	test/nnusd/tests/view_limit.rs \
	test/nnusd/tests/view_thread_sort.rs \
	test/nnusd/tests/writeback_e2e.rs \
	test/support/Cargo.toml \
	test/support/src/bin/mock-nntp-fixture.rs \
	test/support/src/daemon_guard.rs \
	test/support/src/harness.rs \
	test/support/src/lib.rs \
	test/support/src/mock_imap.rs \
	test/support/src/mock_nntp.rs \
	test/support/src/mock_tls_nntp.rs

.PHONY: \
	all-local \
	bench \
	bench-elisp \
	bench-rust \
	check-e2e \
	check-e2e-full \
	check-engine \
	check-live \
	check-live-external \
	check-local \
	check-nnus \
	check-nnusctl \
	check-nnusd \
	clean-local \
	dag-check \
	dist-check \
	doc-check \
	elisp-check \
	gnus-check \
	install-exec-local \
	rust-build \
	rust-check \
	uninstall-local

rust-build:
	$(CARGO) build $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG)

all-local: rust-build

install-exec-local: rust-build
	$(MKDIR_P) "$(DESTDIR)$(bindir)"
	@for bin in $(RUST_BINS); do \
		echo " $(INSTALL_PROGRAM) '$(CARGO_BIN_DIR)/$$bin'" \
		"'$(DESTDIR)$(bindir)/$$bin'"; \
		$(INSTALL_PROGRAM) "$(CARGO_BIN_DIR)/$$bin" \
		"$(DESTDIR)$(bindir)/$$bin" || exit $$?; \
	done

uninstall-local:
	@for bin in $(RUST_BINS); do \
		rm -f "$(DESTDIR)$(bindir)/$$bin"; \
	done

rust-check: rust-build
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) --workspace --exclude nnus-bench
	$(CARGO) clippy $(CARGO_COMMON_FLAGS) \
		--workspace --all-targets -- -D warnings
	CARGO="$(CARGO)" $(SHELL) "$(srcdir)/build-aux/check-rustdoc.sh" \
		"$(srcdir)" "$(abs_top_builddir)/target"

dag-check:
	$(SHELL) "$(srcdir)/build-aux/check-crate-dag.sh" "$(srcdir)"

dist-check:
	$(SHELL) "$(srcdir)/build-aux/check-extra-dist.sh" "$(srcdir)"

doc-check:
	EMACS="$(EMACS)" TEXTUI_DIR="$(TEXTUI_DIR)" \
		$(SHELL) "$(srcdir)/build-aux/check-doc-sync.sh" "$(srcdir)"

gnus-check:
	$(SHELL) "$(srcdir)/build-aux/check-no-gnus.sh" \
		"$(srcdir)/lisp" "$(srcdir)/test/nnus" "$(srcdir)/test/bench"

elisp-check: rust-build
	@for f in $(ELISP_CHECK_FILES); do \
		$(EMACS) --batch -Q -L "$(srcdir)/lisp" -L "$(srcdir)/test/nnus" \
		$(EMACS_TEXTUI_FLAG) \
		-l "$(srcdir)/build-aux/check-elisp.el" "$(srcdir)/$$f" \
		|| exit $$?; \
	done
	$(EMACS) --batch -Q \
		-l "$(srcdir)/build-aux/check-elisp-docs.el" "$(srcdir)/lisp"
	$(EMACS) --batch -Q \
		-l "$(srcdir)/build-aux/check-elisp-privacy.el" \
		-- --max-cross-pairs 0 --max-cycles 0 "$(srcdir)/lisp"
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(EMACS) --batch -Q -L "$(srcdir)/lisp" $(EMACS_TEXTUI_FLAG) \
	-l "$(srcdir)/test/nnus/run-tests.el"

check-engine: rust-build
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) -p nnus-engine-tests

check-nnusd: rust-build
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) -p nnus-daemon-tests

check-nnusctl: rust-build
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) -p nnus-ctl-tests

check-nnus: elisp-check

check-local: dag-check dist-check doc-check rust-check gnus-check elisp-check

check-e2e: rust-build
	CARGO="$(CARGO)" EMACS="$(EMACS)" TEXTUI_DIR="$(TEXTUI_DIR)" \
		$(SHELL) "$(srcdir)/build-aux/run-e2e.sh" --tier1 \
		--srcdir "$(srcdir)" --builddir "$(abs_top_builddir)"

check-e2e-full: rust-build
	CARGO="$(CARGO)" EMACS="$(EMACS)" TEXTUI_DIR="$(TEXTUI_DIR)" \
		$(SHELL) "$(srcdir)/build-aux/run-e2e.sh" --tier2 \
		--srcdir "$(srcdir)" --builddir "$(abs_top_builddir)"

check-live:
	$(CARGO) test $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG) \
		-p nnus-engine-tests --test nntp_overview --test nntp_bodies \
		-- --ignored
	@dovecot_imap="$${NNUS_DOVECOT_IMAP:-}"; \
	if [ -z "$$dovecot_imap" ] && command -v doveadm >/dev/null 2>&1; then \
		da="$$(command -v doveadm)"; \
		cand="$$(dirname "$$(dirname "$$da")")/libexec/dovecot/imap"; \
		[ -x "$$cand" ] && dovecot_imap="$$cand"; \
	fi; \
	if [ -z "$$dovecot_imap" ]; then \
		for cand in /nix/store/*-dovecot-*/libexec/dovecot/imap; do \
			[ -x "$$cand" ] && dovecot_imap="$$cand" && break; \
		done; \
	fi; \
	if [ -n "$$dovecot_imap" ]; then \
		NNUS_DOVECOT_IMAP="$$dovecot_imap" \
		$(CARGO) test $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG) \
		-p nnus-engine-tests --test imap_dovecot_live \
		-- --ignored --nocapture; \
	else \
		echo "check-live: Dovecot imap not found (set NNUS_DOVECOT_IMAP)" >&2; \
		exit 1; \
	fi

check-live-external: rust-build
	NNUS_LIVE_EXTERNAL=1 \
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG) \
	-p nnus-engine-tests --test nntp_external_live \
	-- --ignored --nocapture

bench-rust:
	$(MKDIR_P) "$(abs_top_builddir)/bench-results"
	NNUS_BENCH_OUT="$(abs_top_builddir)/bench-results/rust.json" \
		$(CARGO) bench $(CARGO_COMMON_FLAGS) -p nnus-bench

bench-elisp:
	$(MKDIR_P) "$(abs_top_builddir)/bench-results"
	NNUS_BENCH_OUT="$(abs_top_builddir)/bench-results/elisp.json" \
		$(EMACS) --batch -Q -L "$(srcdir)/lisp" $(EMACS_TEXTUI_FLAG) \
		-l "$(srcdir)/test/bench/nnus-bench.el"

bench: bench-rust bench-elisp

clean-local:
	rm -rf "$(abs_top_builddir)/target" "$(abs_top_builddir)/bench-results"
