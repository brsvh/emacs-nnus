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

  buildAuxFiles = fileset.fileFilter (
    file: file.hasExt "sh" || file.hasExt "el" || file.hasExt "txt"
  ) (projectRoot + /build-aux);

  docSourceFiles = fileset.fileFilter (
    file: file.hasExt "texi" || file.hasExt "1" || file.hasExt "5"
  ) (projectRoot + /doc);

  autotoolsSrc = fileset.toSource {
    fileset = fileset.unions [
      (projectRoot + /COPYING)
      (projectRoot + /Cargo.lock)
      (projectRoot + /Cargo.toml)
      (projectRoot + /Makefile.am)
      (projectRoot + /NEWS)
      (projectRoot + /README)
      (projectRoot + /autogen.sh)
      buildAuxFiles
      (projectRoot + /configure.ac)
      docSourceFiles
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
      buildAuxFiles
      (projectRoot + /configure.ac)
      docSourceFiles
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
      stage="$TMPDIR/nnus-destdir-smoke"
      rm -rf "$stage"
      make install DESTDIR="$stage"
      "$stage$prefix/bin/nnusd" --version
      "$stage$prefix/bin/nnusctl" --version
      "$stage$prefix/bin/nnusctl" config check \
        --config etc/config.toml.example --json >/dev/null
      "${emacs}/bin/emacs" --batch -Q \
        --eval "(progn
          (require 'info)
          (info \"$stage$prefix/share/info/nnus.info\")
          (Info-goto-node \"Top\"))"
      make uninstall DESTDIR="$stage"
      remaining="$(find "$stage" -type f ! -name dir)"
      if [ -n "$remaining" ]; then
        echo "uninstall left orphaned files:" >&2
        printf '%s\n' "$remaining" >&2
        exit 1
      fi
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

  emacs-nnus-smoke =
    runCommand "nnus-emacs-package-smoke"
      {
        nativeBuildInputs = [
          (emacsPackages.emacsWithPackages (epkgs: [
            epkgs.nnus
          ]))
        ];
      }
      ''
        HOME="$TMPDIR" emacs --batch -q \
          --eval "(progn
            (package-initialize)
            (unless (memq 'nnus package-activated-list)
              (error \"nnus package was not activated\"))
            (require 'nnus)
            (require 'info)
            (info \"nnus\")
            (Info-goto-node \"Top\"))"
        mkdir -p "$out"
      '';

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
      find build-aux -maxdepth 1 -name '*.sh' -print0 \
        | xargs -0 ${getExe shellcheck} autogen.sh
    )

    mkdir -p "$out"
  '';
}
