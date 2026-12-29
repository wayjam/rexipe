{
  description = "Plugin manager for Superlogical Rex";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = {
    self,
    nixpkgs,
  }: let
    supportedSystems = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
      "x86_64-darwin"
    ];
    forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
  in {
    packages = forAllSystems (system: let
      pkgs = nixpkgs.legacyPackages.${system};
      rexipe = pkgs.rustPlatform.buildRustPackage {
        pname = "rexipe";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./lua ./recipes ./tests ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        nativeCheckInputs = [ pkgs.gitMinimal pkgs.curl pkgs.lua5_1 ];
        postInstall = ''
          sh tests/lua/runtime.sh "$out/bin/rexipe" lua
        '';
        meta = with pkgs.lib; {
          description = "Plugin manager for Superlogical Rex";
          mainProgram = "rexipe";
        };
      };
    in {
      inherit rexipe;
      default = rexipe;
    });

    checks = forAllSystems (system: { inherit (self.packages.${system}) rexipe; });

    homeManagerModules.default = {
      config,
      lib,
      pkgs,
      ...
    }: let
      cfg = config.programs.rexipe;
    in {
      options.programs.rexipe = {
        enable = lib.mkEnableOption "rexipe plugin manager for Superlogical Rex";

        package = lib.mkOption {
          type = lib.types.package;
          default = self.packages.${pkgs.stdenv.hostPlatform.system}.rexipe;
          description = "The rexipe package to install.";
        };

        configFile = lib.mkOption {
          type = lib.types.nullOr lib.types.path;
          default = null;
          description = "Path to plugins.toml linked to ~/.config/rex/plugins.toml.";
        };

        lockFile = lib.mkOption {
          type = lib.types.nullOr lib.types.path;
          default = null;
          description = "Path to plugins.lock linked to ~/.config/rex/plugins.lock.";
        };

        autoSync = lib.mkOption {
          type = lib.types.bool;
          default = false;
          description = "Run `rexipe sync --locked --no-reload` during Home Manager activation.";
        };
      };

      config = lib.mkIf cfg.enable {
        home.packages = [cfg.package];

        xdg.configFile."rex/plugins.toml" = lib.mkIf (cfg.configFile != null) {
          source = cfg.configFile;
        };

        xdg.configFile."rex/plugins.lock" = lib.mkIf (cfg.lockFile != null) {
          source = cfg.lockFile;
        };

        home.activation.rexipeSync = lib.mkIf (cfg.autoSync && cfg.configFile != null && cfg.lockFile != null) (
          lib.hm.dag.entryAfter ["writeBoundary"] ''
            ${lib.getExe cfg.package} sync --locked --no-reload || true
          ''
        );
      };
    };

    homeModules.default = self.homeManagerModules.default;
  };
}
