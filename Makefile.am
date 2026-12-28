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
	lisp/nnus-article.el \
	lisp/nnus-faces.el \
	lisp/nnus-group.el \
	lisp/nnus-ipc.el \
	lisp/nnus-mime.el \
	lisp/nnus-search.el \
	lisp/nnus-server.el \
	lisp/nnus-summary.el \
	lisp/nnus-topic.el \
	lisp/nnus-util.el \
	lisp/nnus-window.el \
	lisp/nnus.el
AM_ELCFLAGS = -L "$(srcdir)/lisp" $(EMACS_TEXTUI_FLAG)
ELISP_CHECK_FILES = \
	$(dist_lisp_LISP) \
	build-aux/check-elisp.el \
	build-aux/check-elisp-privacy.el \
	test/lisp/run-tests.el \
	test/lisp/nnus-test-helpers.el \
	test/lisp/nnus-tests.el \
	test/lisp/nnus-article-tests.el \
	test/lisp/nnus-category-tests.el \
	test/lisp/nnus-env-tests.el \
	test/lisp/nnus-ipc-tests.el \
	test/lisp/nnus-window-tests.el \
	test/lisp/nnus-group-tests.el \
	test/lisp/nnus-search-tests.el \
	test/lisp/nnus-server-tests.el \
	test/lisp/nnus-summary-tests.el \
	test/lisp/nnus-topic-tests.el \
	test/bench/nnus-bench.el

# GNU Texinfo & man documentation
info_TEXINFOS = doc/nnus.texi
doc_nnus_TEXINFOS = doc/fdl.texi
dist_man1_MANS = doc/nnusd.1 doc/nnusctl.1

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
	build-aux/check-elisp.el \
	build-aux/check-elisp-privacy.el \
	build-aux/check-extra-dist.sh \
	build-aux/check-no-gnus.sh \
	src/core/Cargo.toml \
	src/core/src/auth.rs \
	src/core/src/config.rs \
	src/core/src/config/agent.rs \
	src/core/src/config/auth.rs \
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
	src/ctl/src/fetch.rs \
	src/ctl/src/group.rs \
	src/ctl/src/lifecycle.rs \
	src/ctl/src/lock.rs \
	src/ctl/src/main.rs \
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
	src/daemon/src/errors.rs \
	src/daemon/src/events.rs \
	src/daemon/src/groups.rs \
	src/daemon/src/groups/manage.rs \
	src/daemon/src/groups/sync.rs \
	src/daemon/src/jobs.rs \
	src/daemon/src/lifecycle.rs \
	src/daemon/src/lifecycle/agent.rs \
	src/daemon/src/lifecycle/expire.rs \
	src/daemon/src/lifecycle/persist.rs \
	src/daemon/src/lifecycle/policy.rs \
	src/daemon/src/main.rs \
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
	src/mime/Cargo.toml \
	src/mime/src/charset.rs \
	src/mime/src/classify.rs \
	src/mime/src/decode.rs \
	src/mime/src/error.rs \
	src/mime/src/flowed.rs \
	src/mime/src/html.rs \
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
	src/store/src/reader.rs \
	src/store/src/reader/article.rs \
	src/store/src/reader/group.rs \
	src/store/src/reader/index.rs \
	src/store/src/reader/marks.rs \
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
	src/store/src/writer/group.rs \
	src/store/src/writer/group_data.rs \
	src/store/src/writer/group_order.rs \
	src/store/src/writer/lifecycle.rs \
	src/store/src/writer/marks.rs \
	src/store/src/writer/marks_bulk.rs \
	src/store/src/writer/marks_global.rs \
	src/store/src/writer/overview.rs \
	src/store/src/writer/pack.rs \
	src/store/src/writer/server.rs \
	src/store/src/writer/tests.rs \
	src/store/src/writer/topic.rs \
	src/store/src/writer/types.rs \
	src/sync/Cargo.toml \
	src/sync/src/auth.rs \
	src/sync/src/auth/authinfo.rs \
	src/sync/src/auth/providers.rs \
	src/sync/src/auth/tests.rs \
	src/sync/src/backend.rs \
	src/sync/src/error.rs \
	src/sync/src/lib.rs \
	src/sync/src/lifecycle.rs \
	src/sync/src/lifecycle/compact.rs \
	src/sync/src/lifecycle/expire.rs \
	src/sync/src/lifecycle/persist.rs \
	src/sync/src/lifecycle/target.rs \
	src/sync/src/lifecycle/tests.rs \
	src/sync/src/nntp.rs \
	src/sync/src/nntp/active.rs \
	src/sync/src/nntp/backfill.rs \
	src/sync/src/nntp/body.rs \
	src/sync/src/nntp/describe.rs \
	src/sync/src/nntp/headers.rs \
	src/sync/src/nntp/overview.rs \
	src/sync/src/nntp/refer.rs \
	src/sync/src/nntp/roller.rs \
	src/sync/src/nntp/runtime.rs \
	src/thread/Cargo.toml \
	src/thread/src/error.rs \
	src/thread/src/flags.rs \
	src/thread/src/lib.rs \
	src/thread/src/rethread.rs \
	src/thread/src/snapshot.rs \
	src/thread/src/sort.rs \
	src/thread/src/stitch.rs \
	src/thread/src/view.rs \
	test/bench/Cargo.toml \
	test/bench/benches/pack.rs \
	test/bench/benches/smoke.rs \
	test/bench/benches/store.rs \
	test/bench/benches/thread.rs \
	test/bench/nnus-bench.el \
	test/bench/src/lib.rs \
	test/lisp/nnus-article-tests.el \
	test/lisp/nnus-category-tests.el \
	test/lisp/nnus-env-tests.el \
	test/lisp/nnus-group-tests.el \
	test/lisp/nnus-ipc-tests.el \
	test/lisp/nnus-search-tests.el \
	test/lisp/nnus-server-tests.el \
	test/lisp/nnus-summary-tests.el \
	test/lisp/nnus-test-helpers.el \
	test/lisp/nnus-tests.el \
	test/lisp/nnus-topic-tests.el \
	test/lisp/nnus-window-tests.el \
	test/lisp/run-tests.el \
	test/rust/Cargo.toml \
	test/rust/src/bin/mock-nntp-fixture.rs \
	test/rust/src/harness.rs \
	test/rust/src/lib.rs \
	test/rust/src/mock_nntp.rs \
	test/rust/src/mock_tls_nntp.rs \
	test/rust/tests/article_refer.rs \
	test/rust/tests/cli_env.rs \
	test/rust/tests/daemon_ipc.rs \
	test/rust/tests/mime_article.rs \
	test/rust/tests/nntp_bodies.rs \
	test/rust/tests/nntp_external_live.rs \
	test/rust/tests/nntp_overview.rs \
	test/rust/tests/nntp_transport.rs \
	test/rust/tests/pack_storage.rs \
	test/rust/tests/persist_agent_expire.rs \
	test/rust/tests/search_tantivy.rs \
	test/rust/tests/smoke.rs \
	test/rust/tests/store_sqlite.rs \
	test/rust/tests/thread_engine.rs \
	test/rust/tests/view_limit.rs \
	test/rust/tests/view_thread_sort.rs

.PHONY: \
	all-local \
	bench \
	bench-elisp \
	bench-rust \
	check-live \
	check-live-external \
	check-local \
	clean-local \
	dag-check \
	dist-check \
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

dag-check:
	$(SHELL) "$(srcdir)/build-aux/check-crate-dag.sh" "$(srcdir)"

dist-check:
	$(SHELL) "$(srcdir)/build-aux/check-extra-dist.sh" "$(srcdir)"

gnus-check:
	$(SHELL) "$(srcdir)/build-aux/check-no-gnus.sh" \
		"$(srcdir)/lisp" "$(srcdir)/test/lisp" "$(srcdir)/test/bench"

elisp-check: rust-build
	@for f in $(ELISP_CHECK_FILES); do \
		$(EMACS) --batch -Q -L "$(srcdir)/lisp" -L "$(srcdir)/test/lisp" \
		$(EMACS_TEXTUI_FLAG) \
		-l "$(srcdir)/build-aux/check-elisp.el" "$(srcdir)/$$f" \
		|| exit $$?; \
	done
	$(EMACS) --batch -Q \
		-l "$(srcdir)/build-aux/check-elisp-privacy.el" \
		-- --max-cross-pairs 62 --max-cycles 1 "$(srcdir)/lisp"
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	NNUSD_BIN="$(CARGO_BIN_DIR)/nnusd" \
	$(EMACS) --batch -Q -L "$(srcdir)/lisp" $(EMACS_TEXTUI_FLAG) \
	-l "$(srcdir)/test/lisp/run-tests.el"

check-local: dag-check dist-check rust-check gnus-check elisp-check

check-live:
	$(CARGO) test $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG) \
		-p nnus-testkit --test nntp_overview --test nntp_bodies \
		-- --ignored

check-live-external: rust-build
	NNUS_LIVE_EXTERNAL=1 \
	NNUSCTL_BIN="$(CARGO_BIN_DIR)/nnusctl" \
	$(CARGO) test $(CARGO_COMMON_FLAGS) $(CARGO_PROFILE_FLAG) \
	-p nnus-testkit --test nntp_external_live \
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
