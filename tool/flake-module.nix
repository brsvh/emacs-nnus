{
  inputs,
  projectRoot,
  ...
}:
let
  inherit (inputs)
    infix
    ;
in
{
  imports = [
    infix.flakeModules.devshell
  ];

  perSystem =
    {
      config,
      inputs',
      lib,
      pkgs,
      ...
    }:
    let
      inherit (config.devshells.default.files)
        editorconfig
        treefmt
        ;

      formatter = import ./formatter.nix {
        inherit
          lib
          pkgs
          ;

        treefmtConfig = treefmt;
      };
    in
    {
      inherit
        formatter
        ;

      checks = import ./checks.nix {
        inherit
          formatter
          lib
          pkgs
          projectRoot
          ;

        editorconfigFile = editorconfig.file;
      };

      devshells = {
        default = import ./devshells/default.nix {
          inherit
            lib
            pkgs
            ;

          elfmt = inputs'.elfmt.packages.elfmt;
        };
      };
    };
}
