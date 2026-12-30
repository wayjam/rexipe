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

    homeManagerModule = {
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
          description = "Run `rexipe sync --locked --no-reload` during Home Manager activation. Requires configFile and lockFile.";
        };

        initLua = lib.mkOption {
          type = lib.types.bool;
          default = false;
          description = "Add the rexipe loader block to ~/.config/rex/init.lua during activation. Existing content is preserved; symlinked or read-only files are skipped.";
        };
      };

      config = lib.mkIf cfg.enable {
        assertions = [
          {
            assertion = !cfg.autoSync || (cfg.configFile != null && cfg.lockFile != null);
            message = "programs.rexipe.autoSync requires both configFile and lockFile.";
          }
          {
            assertion = !cfg.initLua || cfg.configFile != null;
            message = "programs.rexipe.initLua requires configFile so activation does not create an unmanaged plugins.toml.";
          }
        ];

        home.packages = [cfg.package];

        xdg.configFile."rex/plugins.toml" = lib.mkIf (cfg.configFile != null) {
          source = cfg.configFile;
        };

        xdg.configFile."rex/plugins.lock" = lib.mkIf (cfg.lockFile != null) {
          source = cfg.lockFile;
        };

        home.activation.rexipeInitLua = lib.mkIf cfg.initLua (
          lib.hm.dag.entryAfter ["writeBoundary"] ''
            run ${lib.getExe cfg.package} init --no-sync
          ''
        );

        home.activation.rexipeSync = lib.mkIf cfg.autoSync (
          lib.hm.dag.entryAfter (["writeBoundary"] ++ lib.optional cfg.initLua "rexipeInitLua") ''
            run ${lib.getExe cfg.package} sync --locked --no-reload
          ''
        );
      };
    };
  in {
    packages = forAllSystems (system: let
      pkgs = nixpkgs.legacyPackages.${system};
      runtimeDeps = with pkgs; [ gitMinimal curl openssh ];
      rexipe = pkgs.rustPlatform.buildRustPackage {
        pname = "rexipe";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./lua ./recipes ./tests ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = with pkgs; [ makeWrapper ];
        nativeCheckInputs = with pkgs; [ gitMinimal curl lua5_1 ];
        postInstall = ''
          PATH=${pkgs.lib.makeBinPath [ pkgs.gitMinimal pkgs.curl pkgs.lua5_1 ]}:$PATH \
            sh tests/lua/runtime.sh "$out/bin/rexipe" lua
          wrapProgram "$out/bin/rexipe" \
            --prefix PATH : ${pkgs.lib.makeBinPath runtimeDeps} \
            --set-default SSL_CERT_FILE ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt \
            --set-default CURL_CA_BUNDLE ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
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

    checks = forAllSystems (system: let
      pkgs = nixpkgs.legacyPackages.${system};
      rexipe = self.packages.${system}.rexipe;
    in {
      inherit rexipe;

      runtime-closure = pkgs.runCommand "rexipe-runtime-closure-check" {} ''
        ${rexipe}/bin/rexipe --version
        grep -F '${pkgs.gitMinimal}' '${rexipe}/bin/rexipe' >/dev/null
        grep -F '${pkgs.curl}' '${rexipe}/bin/rexipe' >/dev/null
        grep -F '${pkgs.openssh}' '${rexipe}/bin/rexipe' >/dev/null
        touch $out
      '';

      home-manager-module = import ./nix/home-manager-check.nix {
        inherit pkgs;
        lib = nixpkgs.lib;
        module = homeManagerModule;
        package = rexipe;
      };
    });

    homeManagerModules.default = homeManagerModule;
    homeModules.default = homeManagerModule;
  };
}
