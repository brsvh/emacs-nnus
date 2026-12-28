{
  elfmt,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    baseNameOf
    concatStringsSep
    getExe
    map
    removeAttrs
    ;

  inherit (lib.generators)
    toINIWithGlobalSection
    ;

  inherit (pkgs)
    emacsPackagesFor
    writeText
    ;

  inherit (pkgs.formats)
    toml
    ;

  inherit (pkgs.writers)
    writePython3Bin
    ;

  autoconfFmt = writePython3Bin "autoconf-fmt" { } ''
    import pathlib
    import sys


    def format_autoconf(src: str) -> str:
        lines = src.replace("\r\n", "\n").replace("\r", "\n").split("\n")
        out: list[str] = []
        paren_depth = 0
        bracket_depth = 0
        blank_run = 0

        for raw in lines:
            stripped = raw.strip()
            if not stripped:
                if out and blank_run == 0:
                    out.append("")
                blank_run += 1
                continue
            blank_run = 0

            # Leading closing delimiters dedent this line first.
            lead_close_b = 0
            lead_close_p = 0
            idx = 0
            while idx < len(stripped):
                ch = stripped[idx]
                if ch == "]":
                    lead_close_b += 1
                elif ch == ")" and (bracket_depth - lead_close_b) <= 0:
                    lead_close_p += 1
                else:
                    break
                idx += 1

            eff_b = max(0, bracket_depth - lead_close_b)
            eff_p = max(0, paren_depth - lead_close_p)
            indent = "  " * (eff_p + eff_b)
            out.append(indent + stripped)

            # Ignore standalone shell/m4 comment lines when updating depth.
            if bracket_depth == 0 and (
                stripped.startswith("#")
                or stripped == "dnl"
                or stripped.startswith("dnl ")
                or stripped.startswith("dnl\t")
            ):
                continue

            for ch in stripped:
                if ch == "[":
                    bracket_depth += 1
                elif ch == "]":
                    bracket_depth = max(0, bracket_depth - 1)
                elif bracket_depth == 0:
                    if ch == "(":
                        paren_depth += 1
                    elif ch == ")":
                        paren_depth = max(0, paren_depth - 1)

        if bracket_depth != 0 or paren_depth != 0:
            raise ValueError(
                f"unbalanced delimiters: bracket={bracket_depth}, "
                f"paren={paren_depth}"
            )

        while out and out[-1] == "":
            out.pop()
        return "\n".join(out) + ("\n" if out else "")


    def main(argv: list[str]) -> int:
        if not argv or argv == ["-"]:
            sys.stdout.write(format_autoconf(sys.stdin.read()))
            return 0
        for arg in argv:
            path = pathlib.Path(arg)
            original = path.read_text(encoding="utf-8")
            formatted = format_autoconf(original)
            if formatted != original:
                path.write_text(formatted, encoding="utf-8")
        return 0


    if __name__ == "__main__":
        raise SystemExit(main(sys.argv[1:]))
  '';

  emacsPackages = emacsPackagesFor pkgs.emacs;

  emacs' = emacsPackages.emacsWithPackages (epkgs: [
    epkgs.textui
  ]);

  formatters = with pkgs; [
    autoconfFmt
    elfmt
    mbake
    nixfmt
    rustfmt
    shfmt
    taplo
    textFmt
  ];

  mbakeConfig = (toml { }).generate "mbake.toml" {
    formatter = {
      ensure_final_newline = true;
    };
  };

  textFmt = writePython3Bin "text-fmt" { } ''
    import pathlib
    import sys


    def format_text(src: str) -> str:
        lines = [
            line.rstrip(" \t")
            for line in src.replace("\r\n", "\n")
            .replace("\r", "\n")
            .split("\n")
        ]
        while lines and lines[-1] == "":
            lines.pop()
        return "\n".join(lines) + ("\n" if lines else "")


    def main(argv: list[str]) -> int:
        if not argv or argv == ["-"]:
            sys.stdout.write(format_text(sys.stdin.read()))
            return 0
        for arg in argv:
            path = pathlib.Path(arg)
            original = path.read_text(encoding="utf-8")
            formatted = format_text(original)
            if formatted != original:
                path.write_text(formatted, encoding="utf-8")
        return 0


    if __name__ == "__main__":
        raise SystemExit(main(sys.argv[1:]))
  '';
in
{
  env = [
    {
      name = "ACLOCAL_PATH";
      prefix = "${pkgs.pkg-config-unwrapped}/share/aclocal";
    }
    {
      name = "LD_LIBRARY_PATH";
      prefix = "${pkgs.sqlite.out}/lib";
    }
    {
      name = "LD_LIBRARY_PATH";
      prefix = "${pkgs.zstd.out}/lib";
    }
    {
      name = "LIBRARY_PATH";
      prefix = "${pkgs.sqlite.out}/lib";
    }
    {
      name = "LIBRARY_PATH";
      prefix = "${pkgs.zstd.out}/lib";
    }
    {
      name = "PKG_CONFIG_PATH";
      prefix = "${pkgs.sqlite.dev}/lib/pkgconfig";
    }
    {
      name = "PKG_CONFIG_PATH";
      prefix = "${pkgs.zstd.dev}/lib/pkgconfig";
    }
  ];

  files = rec {
    editorconfig = rec {
      data = {
        root = true;

        "*" = {
          charset = "utf-8";
          end_of_line = "lf";
          indent_size = 8;
          indent_style = "tab";
          insert_final_newline = true;
          max_line_length = 79;
          tab_width = 8;
          trim_trailing_whitespace = true;
        };

        "*.el" = {
          indent_size = "unset";
          indent_style = "space";
          max_line_length = "unset";
          tab_width = 2;
        };

        "*.nix" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
          tab_width = 2;
        };

        "*.rs" = {
          indent_size = 4;
          indent_style = "space";
          max_line_length = 70;
        };

        "*.sh" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "*.texi" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 72;
        };

        "{*.yml,*.yaml}" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "{*.toml,*.toml.example}" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "*.json" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "*.py" = {
          indent_size = 4;
          indent_style = "space";
          max_line_length = 79;
        };

        "*.sql" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "*.service" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 79;
        };

        "{*.1,*.5}" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 79;
        };

        "{configure.ac,*.m4}" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 80;
        };

        "{Makefile,Makefile.am,*/Makefile.am,*.mk}" = {
          indent_size = 4;
          indent_style = "tab";
          max_line_length = 80;
        };

        "{README,NEWS,.gitignore,*.org,*.md}" = {
          indent_size = 2;
          indent_style = "space";
          max_line_length = 79;
        };

        "{COPYING,doc/fdl.texi}" = {
          indent_size = "unset";
          indent_style = "unset";
          max_line_length = "unset";
        };

        "*.lock" = {
          indent_size = "unset";
          indent_style = "unset";
          max_line_length = "unset";
        };
      };

      generator =
        data:
        let
          name = baseNameOf path;

          value = {
            globalSection = {
              root = data.root or true;
            };

            sections = removeAttrs data [
              "root"
            ];
          };
        in
        writeText name (toINIWithGlobalSection { } value);

      packages = with pkgs; [
        editorconfig-checker
      ];

      path = ".editorconfig";
    };

    prek =
      let
        formatter = import ../formatter.nix {
          inherit
            lib
            pkgs
            ;

          treefmtConfig = {
            inherit (treefmt)
              packages
              ;

            file = treefmt.generator treefmt.data;
          };
        };
      in
      rec {
        data = {
          default_install_hook_types = [
            "pre-commit"
          ];

          repos = [
            {
              hooks = [
                {
                  entry = "${getExe formatter} --fail-on-change";
                  id = "treefmt";
                  language = "system";
                  name = "treefmt";
                  require_serial = true;

                  stages = [
                    "pre-commit"
                  ];
                }
                {
                  entry = "${getExe pkgs.editorconfig-checker}";
                  id = "editorconfig-checker";
                  language = "system";
                  name = "editorconfig-checker";
                  require_serial = true;

                  stages = [
                    "pre-commit"
                  ];
                }
              ];

              repo = "local";
            }
          ];
        };

        deps = [
          "editorconfig"
          "treefmt"
        ];

        generator = data: (toml { }).generate (baseNameOf path) data;

        hook =
          let
            inherit (pkgs)
              git
              prek
              runtimeShell
              writeScript
              ;

            mkInstall = stage: ''
              if hooksDir="$(
                ${getExe git} -C "$PRJ_ROOT" \
                  rev-parse --path-format=absolute --git-path hooks \
                  2>/dev/null
              )"; then
                mkdir -p "$hooksDir"
                ln -sf "${mkScript stage}" "$hooksDir/${stage}"
              fi
            '';

            mkScript =
              stage:
              writeScript "prek-${stage}" ''
                #!${runtimeShell}
                set -eu
                if [ "''${PREK:-}" = "0" ] || [ "''${LEFTHOOK:-}" = "0" ]; then
                  exit 0
                fi

                workTree="$(${getExe git} rev-parse --show-toplevel)"
                gitDir="$(${getExe git} rev-parse --absolute-git-dir)"

                if [ -n "$gitDir" ]; then
                  if [ -e "$gitDir/MERGE_HEAD" ] \
                    || [ -d "$gitDir/rebase-apply" ] \
                    || [ -d "$gitDir/rebase-merge" ]; then
                    exit 0
                  fi

                  ref="$(
                    ${getExe git} -C "$workTree" \
                      symbolic-ref --quiet --short HEAD \
                      2>/dev/null || true
                  )"

                  if [ "$ref" = "update_flake_lock_action" ]; then
                    exit 0
                  fi
                fi

                exec ${getExe prek} -C "$workTree" run \
                  --config "${generator data}" --stage "${stage}" "$@"
              '';
          in
          concatStringsSep "\n" (map mkInstall data.default_install_hook_types);

        packages = [
          pkgs.editorconfig-checker
          pkgs.git
          pkgs.prek
        ];

        path = "prek.toml";
      };

    rustfmt = rec {
      data = {
        edition = "2024";
        max_width = 70;
        tab_spaces = 4;
        use_field_init_shorthand = true;
        use_try_shorthand = true;
      };

      generator = data: (toml { }).generate (baseNameOf path) data;

      packages = [
        pkgs.rustfmt
      ];

      path = ".rustfmt.toml";
    };

    treefmt = rec {
      data = {
        formatter = {
          autoconf = {
            command = "autoconf-fmt";

            includes = [
              "*.m4"
              "configure.ac"
            ];
          };

          emacs-lisp = {
            command = "elfmt";

            includes = [
              "*.el"
            ];
          };

          makefile = {
            command = "mbake";

            includes = [
              "*.Makefile"
              "*.makefile"
              "*.mk"
              "*/Makefile"
              "*/Makefile.am"
              "*/makefile"
              "Makefile"
              "Makefile.*"
              "Makefile.am"
              "makefile"
              "makefile.*"
            ];

            options = [
              "format"
              "--config"
              "${mbakeConfig}"
            ];
          };

          nix = {
            command = "nixfmt";

            includes = [
              "*.nix"
            ];

            options = [
              "--width=80"
            ];
          };

          rust = {
            command = "rustfmt";

            includes = [
              "*.rs"
            ];

            options = [
              "--config"
              (concatStringsSep "," [
                "edition=${rustfmt.data.edition}"
                "max_width=${toString rustfmt.data.max_width}"
              ])
            ];
          };

          shell = {
            command = "shfmt";

            includes = [
              "*.sh"
            ];

            options = [
              "-i"
              "2"
              "-ci"
              "-w"
            ];
          };

          text = {
            command = "text-fmt";

            includes = [
              "*.1"
              "*.5"
              "*.md"
              "*.org"
              "*.service"
              "*.sql"
              "*.texi"
              "*.yaml"
              "*.yml"
              ".gitignore"
              "NEWS"
              "README"
            ];
          };

          toml = {
            command = "taplo";

            includes = [
              "*.toml"
              "*.toml.example"
            ];

            options = [
              "fmt"
              "--option"
              "indent_string=  "
              "--option"
              "column_width=80"
            ];
          };
        };

        global = {
          excludes = [
            "*.lock"
            ".dir-locals-2.el"
            ".editorconfig"
            ".rustfmt.toml"
            "COPYING"
            "INSTALL"
            "Makefile"
            "Makefile.in"
            "aclocal.m4"
            "autom4te.cache/**"
            "bench-results/**"
            "build-aux/elisp-comp"
            "build-aux/install-sh"
            "build-aux/mdate-sh"
            "build-aux/missing"
            "build-aux/texinfo.tex"
            "configure"
            "configure~"
            "doc/fdl.texi"
            "doc/nnus.info"
            "doc/nnus.info-*"
            "doc/stamp-vti"
            "doc/version.texi"
            "prek.toml"
            "target/**"
            "treefmt.toml"
          ];
        };
      };

      generator = data: (toml { }).generate (baseNameOf path) data;

      packages = formatters ++ [
        pkgs.treefmt
      ];

      path = "treefmt.toml";
    };
  };

  packages = with pkgs; [
    autoconf
    automake
    cargo
    clippy
    editorconfig-checker
    emacs'
    gnum4
    gnumake
    gnutar
    pkg-config
    rust-analyzer
    rustc
    shellcheck
    sqlite
    texinfo
    zstd
  ];
}
