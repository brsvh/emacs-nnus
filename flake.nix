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
          rustPlatform,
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
            root = projectRoot;

            fileset = fileset.unions [
              (projectRoot + /Cargo.lock)
              (projectRoot + /Cargo.toml)
              (projectRoot + /doc/nnusctl.1)
              (projectRoot + /doc/nnusd.1)
              (projectRoot + /src)
              (projectRoot + /test/bench)
              (projectRoot + /test/rust)
            ];
          };
        in
        rustPlatform.buildRustPackage {
          inherit
            src
            ;

          pname = "nnus";
          version = cargoManifest.workspace.package.version;

          cargoLock = {
            lockFile = projectRoot + /Cargo.lock;
          };

          cargoTestFlags = [
            "--workspace"
            "--exclude"
            "nnus-bench"
          ];

          meta = {
            description = "Background daemon and CLI for Emacs nnus";
            homepage = "https://github.com/brsvh/emacs-nnus";
            license = licenses.gpl3Plus;
            mainProgram = "nnusctl";
            maintainers = with maintainers; [ brsvh ];
          };

          postInstall = ''
            install -Dm644 doc/nnusd.1 "$out/share/man/man1/nnusd.1"
            install -Dm644 doc/nnusctl.1 "$out/share/man/man1/nnusctl.1"
          '';
        };

      emacsNnusPackage =
        {
          lib,
          melpaBuild,
          texinfo,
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
            root = projectRoot;

            fileset = fileset.unions [
              (projectRoot + /NEWS)
              (projectRoot + /doc/fdl.texi)
              (projectRoot + /doc/nnus.texi)
              (projectRoot + /lisp)
            ];
          };
        in
        melpaBuild {
          inherit
            src
            version
            ;

          files = ''("lisp/*.el" "NEWS" "nnus.info")'';
          pname = "nnus";

          meta = {
            description = "Daemon-backed mail and news reader for GNU Emacs";
            homepage = "https://github.com/brsvh/emacs-nnus";
            license = licenses.gpl3Plus;
            maintainers = with maintainers; [ brsvh ];
          };

          nativeBuildInputs = [
            texinfo
          ];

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
                  description = "Command-line control utility for nnus";
                };

                program = getExe' pkgs.nnus "nnusctl";
                type = "app";
              };

              nnusctl = {
                meta = {
                  description = "Command-line control utility for nnus";
                };

                program = getExe' pkgs.nnus "nnusctl";
                type = "app";
              };

              nnusd = {
                meta = {
                  description = "Background mail and news daemon for nnus";
                };

                program = getExe' pkgs.nnus "nnusd";
                type = "app";
              };
            };

            packages = {
              inherit (pkgs)
                nnus
                ;

              default = pkgs.nnus;
              emacs-nnus = emacsPackages.nnus;
            };
          };

        systems = [
          "x86_64-linux"
        ];
      };
}
