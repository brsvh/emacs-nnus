{
  editorconfigFile,
  formatter,
  lib,
  pkgs,
  projectRoot,
}:
let
  inherit (lib)
    fileset
    getExe
    ;

  inherit (pkgs)
    autoreconfHook
    cargo
    clippy
    editorconfig-checker
    emacs
    emacsPackagesFor
    pkg-config
    runCommand
    rustPlatform
    rustc
    shellcheck
    sqlite
    stdenv
    texinfo
    zstd
    ;

  autotoolsSrc = fileset.toSource {
    fileset = fileset.unions [
      (projectRoot + /COPYING)
      (projectRoot + /Cargo.lock)
      (projectRoot + /Cargo.toml)
      (projectRoot + /Makefile.am)
      (projectRoot + /NEWS)
      (projectRoot + /README)
      (projectRoot + /autogen.sh)
      (projectRoot + /build-aux/check-crate-dag.sh)
      (projectRoot + /build-aux/check-doc-sync.el)
      (projectRoot + /build-aux/check-doc-sync.sh)
      (projectRoot + /build-aux/check-elisp-docs.el)
      (projectRoot + /build-aux/check-elisp-privacy.el)
      (projectRoot + /build-aux/check-elisp.el)
      (projectRoot + /build-aux/check-extra-dist.sh)
      (projectRoot + /build-aux/check-frame-latency.el)
      (projectRoot + /build-aux/check-no-gnus.sh)
      (projectRoot + /build-aux/check-rustdoc.sh)
      (projectRoot + /build-aux/run-e2e.sh)
      (projectRoot + /configure.ac)
      (projectRoot + /doc/agent-search.texi)
      (projectRoot + /doc/commands-ref.texi)
      (projectRoot + /doc/config-ref.texi)
      (projectRoot + /doc/daemon-ctl.texi)
      (projectRoot + /doc/fdl.texi)
      (projectRoot + /doc/formats-ref.texi)
      (projectRoot + /doc/group-topic.texi)
      (projectRoot + /doc/ipc-ref.texi)
      (projectRoot + /doc/keymaps-ref.texi)
      (projectRoot + /doc/nnus-config.5)
      (projectRoot + /doc/nnus.texi)
      (projectRoot + /doc/nnusctl.1)
      (projectRoot + /doc/nnusd.1)
      (projectRoot + /doc/options-faces-ref.texi)
      (projectRoot + /doc/overview.texi)
      (projectRoot + /doc/protocols-behavior.texi)
      (projectRoot + /doc/quickstart.texi)
      (projectRoot + /doc/summary-article.texi)
      (projectRoot + /etc)
      (projectRoot + /lisp)
      (projectRoot + /src)
      (projectRoot + /test)
    ];

    root = projectRoot;
  };

  emacsPackages = emacsPackagesFor emacs;

  lintSrc = fileset.toSource {
    fileset = fileset.unions [
      (projectRoot + /.dir-locals.el)
      (projectRoot + /.github)
      (projectRoot + /.gitignore)
      (projectRoot + /COPYING)
      (projectRoot + /Cargo.lock)
      (projectRoot + /Cargo.toml)
      (projectRoot + /Makefile.am)
      (projectRoot + /NEWS)
      (projectRoot + /README)
      (projectRoot + /autogen.sh)
      (projectRoot + /build-aux/check-crate-dag.sh)
      (projectRoot + /build-aux/check-doc-sync.el)
      (projectRoot + /build-aux/check-doc-sync.sh)
      (projectRoot + /build-aux/check-elisp-docs.el)
      (projectRoot + /build-aux/check-elisp-privacy.el)
      (projectRoot + /build-aux/check-elisp.el)
      (projectRoot + /build-aux/check-extra-dist.sh)
      (projectRoot + /build-aux/check-frame-latency.el)
      (projectRoot + /build-aux/check-no-gnus.sh)
      (projectRoot + /build-aux/check-rustdoc.sh)
      (projectRoot + /build-aux/run-e2e.sh)
      (projectRoot + /configure.ac)
      (projectRoot + /doc/agent-search.texi)
      (projectRoot + /doc/commands-ref.texi)
      (projectRoot + /doc/config-ref.texi)
      (projectRoot + /doc/daemon-ctl.texi)
      (projectRoot + /doc/fdl.texi)
      (projectRoot + /doc/formats-ref.texi)
      (projectRoot + /doc/group-topic.texi)
      (projectRoot + /doc/ipc-ref.texi)
      (projectRoot + /doc/keymaps-ref.texi)
      (projectRoot + /doc/nnus-config.5)
      (projectRoot + /doc/nnus.texi)
      (projectRoot + /doc/nnusctl.1)
      (projectRoot + /doc/nnusd.1)
      (projectRoot + /doc/options-faces-ref.texi)
      (projectRoot + /doc/overview.texi)
      (projectRoot + /doc/protocols-behavior.texi)
      (projectRoot + /doc/quickstart.texi)
      (projectRoot + /doc/summary-article.texi)
      (projectRoot + /etc)
      (projectRoot + /flake.lock)
      (projectRoot + /flake.nix)
      (projectRoot + /lisp)
      (projectRoot + /src)
      (projectRoot + /test)
      (projectRoot + /tool)
    ];

    root = projectRoot;
  };
in
{
  autotools = stdenv.mkDerivation {
    buildInputs = [
      sqlite
      zstd
    ];

    cargoDeps = rustPlatform.importCargoLock {
      lockFile = projectRoot + /Cargo.lock;
    };

    doCheck = true;

    installPhase = ''
      mkdir -p "$out"
    '';

    name = "nnus-autotools-check";

    nativeBuildInputs = [
      autoreconfHook
      cargo
      emacs
      pkg-config
      rustPlatform.cargoSetupHook
      rustc
      texinfo
    ];

    nativeCheckInputs = [
      clippy
    ];

    preConfigure = ''
      textuiDir="$(
        dirname "$(
          find "${emacsPackages.textui}/share/emacs" -name 'textui.el' \
            | head -n 1
        )"
      )"
      configureFlagsArray+=( "--with-textui=$textuiDir" )
    '';

    src = autotoolsSrc;
  };

  lint = runCommand "nnus-lint" { } ''
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    cp -a "${lintSrc}/." "$work/"
    chmod -R u+w "$work"
    ln -sf "${editorconfigFile}" "$work/.editorconfig"

    (
      cd "$work"
      ${getExe formatter} --fail-on-change
      ${getExe editorconfig-checker} -exclude '^\.editorconfig$'
      ${getExe shellcheck} \
        autogen.sh \
        build-aux/check-crate-dag.sh \
        build-aux/check-doc-sync.sh \
        build-aux/check-extra-dist.sh \
        build-aux/check-no-gnus.sh \
        build-aux/check-rustdoc.sh \
        build-aux/run-e2e.sh
    )

    mkdir -p "$out"
  '';
}
