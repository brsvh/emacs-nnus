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
    pkg-config
    runCommand
    rustPlatform
    rustc
    shellcheck
    stdenv
    texinfo
    ;

  autotoolsSrc = fileset.toSource {
    root = projectRoot;

    fileset = fileset.unions [
      (projectRoot + /COPYING)
      (projectRoot + /Cargo.lock)
      (projectRoot + /Cargo.toml)
      (projectRoot + /Makefile.am)
      (projectRoot + /NEWS)
      (projectRoot + /README)
      (projectRoot + /autogen.sh)
      (projectRoot + /build-aux/check-elisp.el)
      (projectRoot + /build-aux/check-no-gnus.sh)
      (projectRoot + /configure.ac)
      (projectRoot + /doc/fdl.texi)
      (projectRoot + /doc/nnus.texi)
      (projectRoot + /doc/nnusctl.1)
      (projectRoot + /doc/nnusd.1)
      (projectRoot + /lisp)
      (projectRoot + /src)
      (projectRoot + /test)
    ];
  };

  lintSrc = fileset.toSource {
    root = projectRoot;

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
      (projectRoot + /build-aux/check-elisp.el)
      (projectRoot + /build-aux/check-no-gnus.sh)
      (projectRoot + /configure.ac)
      (projectRoot + /doc/fdl.texi)
      (projectRoot + /doc/nnus.texi)
      (projectRoot + /doc/nnusctl.1)
      (projectRoot + /doc/nnusd.1)
      (projectRoot + /flake.lock)
      (projectRoot + /flake.nix)
      (projectRoot + /lisp)
      (projectRoot + /src)
      (projectRoot + /test)
      (projectRoot + /tool)
    ];
  };
in
{
  autotools = stdenv.mkDerivation {
    cargoDeps = rustPlatform.importCargoLock {
      lockFile = projectRoot + /Cargo.lock;
    };

    doCheck = true;
    name = "nnus-autotools-check";
    src = autotoolsSrc;

    installPhase = ''
      mkdir -p "$out"
    '';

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
      ${getExe shellcheck} autogen.sh build-aux/check-no-gnus.sh
    )

    mkdir -p "$out"
  '';
}
