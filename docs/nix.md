# Nix

Nix installs `rexipe` from the flake. It does not use `install.sh`, Homebrew, or a GitHub release binary.

The package builds from source with `Cargo.lock`, then wraps the binary so Git, curl, and OpenSSH are on its `PATH`. HTTPS downloads use the Nix CA bundle unless `SSL_CERT_FILE` or `CURL_CA_BUNDLE` is already set.

Supported systems: `x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, `x86_64-darwin`.

## Run without installing

```sh
nix run github:wayjam/rexipe -- --version
```

## Install

```sh
nix profile add github:wayjam/rexipe
rexipe --version
```

From a checkout:

```sh
nix profile add .#rexipe
```

## Upgrade, remove, and roll back

```sh
nix profile upgrade rexipe
nix profile remove rexipe
nix profile rollback
```

`nix profile rollback` restores the previous profile generation. It does not roll back plugin checkouts, `plugins.lock`, or generated loader files. Those stay under Rexipe's data directory.

Pin a revision when the profile should not follow the default branch:

```sh
nix profile add github:wayjam/rexipe/<commit>
```

## Home Manager

Add the flake and import the module:

```nix
{
  inputs.rexipe = {
    url = "github:wayjam/rexipe";
    inputs.nixpkgs.follows = "nixpkgs";
  };
}
```

```nix
{
  imports = [ inputs.rexipe.homeManagerModules.default ];

  programs.rexipe = {
    enable = true;
    configFile = ./rex/plugins.toml;
    lockFile = ./rex/plugins.lock;
    autoSync = true;
    initLua = true;
  };
}
```

| Option | Default | Meaning |
| --- | --- | --- |
| `enable` | `false` | Install the package. |
| `package` | flake package | Override the `rexipe` derivation. |
| `configFile` | `null` | Link `plugins.toml` to `~/.config/rex/plugins.toml`. |
| `lockFile` | `null` | Link `plugins.lock` to `~/.config/rex/plugins.lock`. |
| `autoSync` | `false` | Run `rexipe sync --locked --no-reload` during activation. |
| `initLua` | `false` | Run `rexipe init --no-sync` during activation. |

`autoSync` requires both `configFile` and `lockFile`. `initLua` requires `configFile`, so activation does not create an unmanaged `plugins.toml`.

Activation order:

1. Home Manager links the config and lock files.
2. `initLua` adds the loader block to `~/.config/rex/init.lua` and leaves the rest of that file in place.
3. `autoSync` runs the locked sync.

A failed sync fails activation. The module does not ignore the exit status.

If `init.lua` is a symlink or read-only, `rexipe init` leaves it untouched. Add the loader block yourself, or run `rexipe init --no-sync` to print the snippet.

Generate the lockfile in the dotfiles repository before enabling `autoSync`:

```sh
rexipe lock --config ./rex/plugins.toml --lockfile ./rex/plugins.lock
```

`--locked` exits with code 3 when a lock entry is missing, a version target changed, or a checkout no longer matches the lockfile.

Update the flake input, then switch:

```sh
nix flake update rexipe
home-manager switch --flake .
```

## What Nix manages

| Data | Owner |
| --- | --- |
| `rexipe` binary and its Git, curl, and OpenSSH tools | Nix |
| `plugins.toml` and `plugins.lock` | Home Manager, when those options are set |
| Plugin checkouts, generated loader, cache | Rexipe |

The first sync still needs the network unless the plugin sources are already present. Nix pins the CLI and its runtime tools. It does not vendor plugin repositories.

## Checks

```sh
nix flake check
```

The flake checks the package build, the wrapped runtime tools, and the Home Manager module options.
