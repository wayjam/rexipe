{ pkgs, lib, module, package }:
let
  fakeLib = lib // {
    hm = {
      dag.entryAfter = after: data: {
        _type = "dagEntryAfter";
        inherit after data;
      };
    };
  };

  unwrap = value:
    if builtins.isAttrs value && (value._type or null) == "if"
    then
      if value.condition
      then unwrap value.content
      else null
    else value;

  eval = overrides:
    let
      cfg = {
        enable = true;
        package = package;
        configFile = pkgs.writeText "rexipe-check-plugins.toml" "schema = 1\n";
        lockFile = pkgs.writeText "rexipe-check-plugins.lock" "schema = 1\n";
        autoSync = false;
        initLua = false;
      } // overrides;
      result = module {
        config = { programs.rexipe = cfg; };
        lib = fakeLib;
        pkgs = pkgs;
      };
    in {
      inherit cfg;
      config = unwrap result.config;
    };

  base = eval { };
  sync = eval { autoSync = true; initLua = true; };
  missingSyncInputs = eval { autoSync = true; configFile = null; lockFile = null; };
  missingInitInput = eval { initLua = true; configFile = null; };
  disabled = eval { };

  has = needle: text: lib.hasInfix needle text;

  pluginsToml = unwrap base.config.xdg.configFile."rex/plugins.toml";
  pluginsLock = unwrap base.config.xdg.configFile."rex/plugins.lock";

  initEntry = unwrap sync.config.home.activation.rexipeInitLua;
  syncEntry = unwrap sync.config.home.activation.rexipeSync;

  disabledInit = unwrap disabled.config.home.activation.rexipeInitLua;
  disabledSync = unwrap disabled.config.home.activation.rexipeSync;
in
assert builtins.all (entry: entry.assertion) base.config.assertions;
assert builtins.elem package base.config.home.packages;
assert pluginsToml.source == base.cfg.configFile;
assert pluginsLock.source == base.cfg.lockFile;
assert initEntry != null;
assert initEntry.after == [ "writeBoundary" ];
assert has "run " initEntry.data;
assert has "init --no-sync" initEntry.data;
assert !(has "|| true" initEntry.data);
assert syncEntry != null;
assert builtins.elem "writeBoundary" syncEntry.after;
assert builtins.elem "rexipeInitLua" syncEntry.after;
assert has "run " syncEntry.data;
assert has "sync --locked --no-reload" syncEntry.data;
assert !(has "|| true" syncEntry.data);
assert disabledInit == null;
assert disabledSync == null;
assert builtins.any (entry: !entry.assertion && has "autoSync" entry.message) missingSyncInputs.config.assertions;
assert builtins.any (entry: !entry.assertion && has "initLua" entry.message) missingInitInput.config.assertions;
pkgs.runCommand "rexipe-home-manager-module-check" { } ''
  touch $out
''
