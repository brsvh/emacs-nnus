{
  description = "Modern daemon-backed mail and news reader for GNU Emacs";

  inputs = {
    flake-parts = {
      inputs = {
        nixpkgs-lib = {
          follows = "nixpkgs";
        };
      };

      url = "git+https://github.com/hercules-ci/flake-parts.git?ref=main";
    };

    nixpkgs = {
      url = "git+https://github.com/NixOS/nixpkgs.git?ref=nixos-unstable";
    };
  };

  outputs =
    inputs@{
      flake-parts,
      nixpkgs,
      self,
      ...
    }:
    let
      inherit (flake-parts.lib)
        mkFlake
        ;

      projectRoot = ./.;

      nnusPackage =
        {
          lib,
          pkg-config,
          rustPlatform,
          sqlite,
          zstd,
          ...
        }:
        let
          inherit (lib)
            fileset
            importTOML
            licenses
            maintainers
            ;

          cargoManifest = importTOML (projectRoot + /Cargo.toml);

          src = fileset.toSource {
            fileset = fileset.unions [
              (projectRoot + /Cargo.lock)
              (projectRoot + /Cargo.toml)
              (projectRoot + /build-aux/check-no-gnus.sh)
              (projectRoot + /doc/nnus-config.5)
              (projectRoot + /doc/nnusctl.1)
              (projectRoot + /doc/nnusd.1)
              (projectRoot + /src)
              (projectRoot + /test/bench)
              (projectRoot + /test/engine)
              (projectRoot + /test/nnusd)
              (projectRoot + /test/nnusctl)
              (projectRoot + /test/support)
            ];

            root = projectRoot;
          };
        in
        rustPlatform.buildRustPackage {
          inherit
            src
            ;

          buildInputs = [
            sqlite
            zstd
          ];

          cargoLock = {
            lockFile = projectRoot + /Cargo.lock;
          };

          cargoTestFlags = [
            "--workspace"
            "--exclude"
            "nnus-bench"
          ];

          meta = {
            description = "Native daemon and CLI suite (nnusd, nnusctl)";
            homepage = "https://github.com/brsvh/emacs-nnus";
            license = licenses.gpl3Plus;
            mainProgram = "nnusctl";
            maintainers = with maintainers; [ brsvh ];
          };

          nativeBuildInputs = [
            pkg-config
          ];

          pname = "nnus";

          postInstall = ''
            install -Dm644 doc/nnusd.1 "$out/share/man/man1/nnusd.1"
            install -Dm644 doc/nnusctl.1 "$out/share/man/man1/nnusctl.1"
            install -Dm644 doc/nnus-config.5 \
              "$out/share/man/man5/nnus-config.5"
          '';

          preCheck = ''
            NNUSCTL_BIN="$(
              find target -maxdepth 3 -path '*/release/nnusctl' \
                -type f | head -n 1
            )"
            NNUSD_BIN="$(
              find target -maxdepth 3 -path '*/release/nnusd' \
                -type f | head -n 1
            )"
            export NNUSCTL_BIN NNUSD_BIN
          '';

          version = cargoManifest.workspace.package.version;
        };

      emacs-textui =
        {
          fetchFromGitHub,
          lib,
          melpaBuild,
          ...
        }:
        let
          inherit (lib)
            licenses
            ;

          version = "0.9.0";
        in
        melpaBuild {
          inherit
            version
            ;

          files = ''("textui*.el")'';

          meta = {
            description = "Declarative text interfaces for GNU Emacs";
            homepage = "https://github.com/yibie/textui";
            license = licenses.gpl3Plus;
          };

          pname = "textui";

          src = fetchFromGitHub {
            hash = "sha256-wykekboJStk5Nv8tpYpgzgQTT+4W9hQlOndZbI6SLR0=";
            owner = "yibie";
            repo = "textui";
            rev = "f3bf19109a1e5304ffcadd61809e975b47350e7c";
          };
        };

      emacsNnusPackage =
        {
          lib,
          melpaBuild,
          texinfo,
          textui,
          ...
        }:
        let
          inherit (lib)
            fileset
            importTOML
            licenses
            maintainers
            ;

          cargoManifest = importTOML (projectRoot + /Cargo.toml);
          version = cargoManifest.workspace.package.version;

          src = fileset.toSource {
            fileset = fileset.unions [
              (projectRoot + /NEWS)
              (projectRoot + /doc/agent-search.texi)
              (projectRoot + /doc/commands-ref.texi)
              (projectRoot + /doc/config-ref.texi)
              (projectRoot + /doc/daemon-ctl.texi)
              (projectRoot + /doc/fdl.texi)
              (projectRoot + /doc/formats-ref.texi)
              (projectRoot + /doc/group-topic.texi)
              (projectRoot + /doc/ipc-ref.texi)
              (projectRoot + /doc/keymaps-ref.texi)
              (projectRoot + /doc/nnus.texi)
              (projectRoot + /doc/options-faces-ref.texi)
              (projectRoot + /doc/overview.texi)
              (projectRoot + /doc/protocols-behavior.texi)
              (projectRoot + /doc/quickstart.texi)
              (projectRoot + /doc/summary-article.texi)
              (projectRoot + /lisp)
            ];

            root = projectRoot;
          };
        in
        melpaBuild {
          inherit
            src
            version
            ;

          files = ''("lisp/*.el" "NEWS" "nnus.info")'';

          meta = {
            description = "GNU Emacs Lisp mail and news reader frontend (nnus)";
            homepage = "https://github.com/brsvh/emacs-nnus";
            license = licenses.gpl3Plus;
            maintainers = with maintainers; [ brsvh ];
          };

          nativeBuildInputs = [
            texinfo
          ];

          packageRequires = [
            textui
          ];

          pname = "nnus";

          preBuild = ''
            cat > version.texi <<EOF
            @set EDITION ${version}
            @set VERSION ${version}
            EOF
            makeinfo -I . -I doc --no-split -o nnus.info doc/nnus.texi
          '';
        };
    in
    mkFlake
      {
        inherit
          inputs
          ;

        specialArgs = {
          inherit
            projectRoot
            ;
        };
      }
      {
        imports = [
          flake-parts.flakeModules.partitions
        ];

        flake = {
          overlays = {
            default =
              final: prev:
              let
                inherit (prev)
                  emacsPackagesFor
                  ;

                scope = finalAttrs: _: {
                  nnus = finalAttrs.callPackage emacsNnusPackage { };
                  textui = finalAttrs.callPackage emacs-textui { };
                };
              in
              {
                emacsPackagesFor = p: (emacsPackagesFor p).overrideScope scope;
                nnus = final.callPackage nnusPackage { };
              };
          };
        };

        partitionedAttrs = {
          checks = "tool";
          devShells = "tool";
          formatter = "tool";
        };

        partitions = {
          tool = {
            extraInputsFlake = projectRoot + /tool;

            module =
              {
                ...
              }:
              {
                imports = [
                  (projectRoot + /tool/flake-module.nix)
                ];
              };
          };
        };

        perSystem =
          {
            lib,
            pkgs,
            system,
            ...
          }:
          let
            inherit (lib)
              getExe'
              ;

            emacsPackages = pkgs.emacsPackagesFor pkgs.emacs;
          in
          {
            _module = {
              args = {
                pkgs = import nixpkgs {
                  inherit
                    system
                    ;

                  overlays = [
                    self.overlays.default
                  ];
                };
              };
            };

            apps = {
              default = {
                meta = {
                  description = "Command-line control utility for nnusd";
                };

                program = getExe' pkgs.nnus "nnusctl";
                type = "app";
              };

              nnusctl = {
                meta = {
                  description = "Command-line control utility for nnusd";
                };

                program = getExe' pkgs.nnus "nnusctl";
                type = "app";
              };

              nnusd = {
                meta = {
                  description = "Background mail and news daemon (nnusd)";
                };

                program = getExe' pkgs.nnus "nnusd";
                type = "app";
              };
            };

            packages = {
              inherit (pkgs)
                nnus
                ;

              # Native binary suite (nnusd, nnusctl, and man pages).
              default = pkgs.nnus;

              # GNU Emacs Lisp frontend (Emacs package name: nnus).
              emacs-nnus = emacsPackages.nnus;
              emacs-textui = emacsPackages.textui;
            };
          };

        systems = [
          "x86_64-linux"
        ];
      };
}
