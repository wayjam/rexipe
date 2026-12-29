# rexipe

### Rex plugins, one lockfile.

Declare a plugin, sync it, and Rex loads the result. `rexipe` fetches the commit, records it, and writes the Lua. Rex does not clone or build while it starts.

[![CI](https://github.com/wayjam/rexipe/actions/workflows/ci.yml/badge.svg)](https://github.com/wayjam/rexipe/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/wayjam/rexipe?label=release)](https://github.com/wayjam/rexipe/releases/latest) [![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)<br>
![macOS](https://img.shields.io/badge/macOS-000000?logo=apple&logoColor=white) ![Linux](https://img.shields.io/badge/Linux-FCC624?logo=linux&logoColor=black) ![Nix](https://img.shields.io/badge/Nix-5277C3?logo=nixos&logoColor=white)

**[Install](#install)** · **[Start](#start)** · **[Spec](docs/SPEC.md)** · **[Examples](examples/README.md)**

You declare each plugin in `plugins.toml`. `rexipe sync` fetches the code, records the commit, and writes the Lua that Rex loads.

Rex has no built-in plugin manager. Community plugins arrive as a root `init.lua`, a Lua module tree, a single file, a `rexipe.toml`, or a recipe. `rexipe` loads each of those forms after you name the form in the declaration.

## Install

Download `install.sh` from a [GitHub release](https://github.com/wayjam/rexipe/releases). Read the script, then run it.

```sh
sh install.sh
```

The script installs `~/.local/bin/rexipe`. It checks the binary against `SHA256SUMS` and checks the reported version. Add `~/.local/bin` to `PATH`. Set `REXIPE_INSTALL_DIR` to install somewhere else.

The script needs `curl` and either `sha256sum` or `shasum`. For an offline install, put the binary and `SHA256SUMS` in one directory and run `REXIPE_DIST_DIR="$PWD" sh install.sh`.

From a checkout:

```sh
nix profile install .#rexipe
cargo install --locked --path .
```

Install Git before you add a remote plugin. Install `curl` before you use a plugin that downloads a release asset.

## Start

```sh
rexipe init
```

`rexipe init` creates `~/.config/rex/plugins.toml` when that file is missing. It adds a marked loader block to `~/.config/rex/init.lua` and leaves the rest of that file in place. It skips a symlink or a read-only `init.lua`. Then it runs the first sync.

Add a plugin:

```sh
rexipe add git:git@github.com:wayjam/rex-block-swither.git
```

A plugin with `rexipe.toml` is added after the probe. Any other layout prints the loading method and waits for `y`. The probe reads files. It does not run plugin Lua or build commands.

You can also write the declaration yourself:

```toml
schema = 1

[plugins.rex-block-swither]
source = "git:git@github.com:wayjam/rex-block-swither.git"
adapter = "native"
```

The plugin registers `rex_block_switcher_open`. Bind it in `~/.config/rex/init.lua`:

```lua
rex.bind("ctrl+a>s", "rex_block_switcher_open")
```

Then apply it:

```sh
rexipe sync
```

`sync` updates `plugins.lock`, writes the loader under `$XDG_DATA_HOME/rex/rexipe`, and reloads Rex. If `rex config check` fails, `sync` restores the previous generation.

## Choose a loading method

Each plugin names exactly one of `adapter` or `recipe`. `sync` does not guess.

| Declaration | Use it when |
| --- | --- |
| `adapter = "native"` | The repository contains `rexipe.toml`. |
| `adapter = "lua-module"` | The module lives under `rex/lua`, `lua`, or `rex`. Set `main`. |
| `adapter = "root-init"` | The repository root contains `init.lua`. |
| `adapter = "lua-file"` | You name one Lua file with `entry`. |
| `adapter = "script"` | The checkout is built and no Lua is loaded. |
| `recipe = "builtin:<owner>/<repo>"` | A built-in recipe describes the repository. |
| `recipe = "path:recipes/name.toml"` | A recipe file under the config directory describes the repository. |

The [specification](docs/SPEC.md) defines each field, the recipe format, and the loader contract.

## Daily commands

| Command | Result |
| --- | --- |
| `rexipe` | Open the manager. |
| `rexipe sync` | Apply `plugins.toml` and reload Rex. |
| `rexipe outdated` | Show updates. Do not change files. |
| `rexipe update` | Move unlocked plugins to their declared targets. |
| `rexipe build --plan` | Show build commands. Approve them with `--yes --expect-plan`. |
| `rexipe doctor` | Check the config, checkouts, builds, and Rex. |
| `rexipe rollback` | Restore the previous lockfile, manifest, and checkouts. |

`rexipe --help` lists the other commands. Every command accepts `--config`, `--lockfile`, `--data-dir`, and `--json`.

A build does not run during `sync`. Review the plan, then approve that exact plan:

```sh
rexipe build --plan --json
rexipe build --yes --expect-plan HASH
```

## Read-only configuration

Keep `plugins.toml` and `plugins.lock` in a dotfiles repository. Generate the lockfile there:

```sh
rexipe lock --config ./rex/plugins.toml --lockfile ./rex/plugins.lock
```

Link both files into `~/.config/rex/`. Then sync without writing them:

```sh
rexipe sync --locked
```

`--locked` exits with code 3 when a lock entry is missing, a version target changed, or a checkout no longer matches the lockfile. The Nix flake includes `homeManagerModules.default` for this layout.

## Manager

Run `rexipe` in a terminal. In Rex, open **Plugins: Open Manager** from the command palette, or bind it:

```lua
rex.bind("ctrl+a>g", "rexipe_open")
```

Press `?` for actions, `/` to search, and `q` to close. Update review shows the commits and waits for `y` after you scroll through the review. A read-only `plugins.toml` hides install and update actions.

## Examples

The [example plugins](examples/README.md) load from a temporary Rex configuration. Start with `hello-rex`.

## License

MIT
