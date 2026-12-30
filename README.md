<h1 align="center">rexipe</h1>

<h3 align="center">Explicit plugin manager for Rex.</h3>

<p align="center">
  Declare a plugin once. <code>rexipe</code> pins the commit, records the lockfile, and generates the Lua that Rex loads. Rex starts without cloning or building plugins.
</p>

<p align="center">
  <a href="https://github.com/wayjam/rexipe/actions/workflows/ci.yml">
    <img src="https://github.com/wayjam/rexipe/actions/workflows/ci.yml/badge.svg" alt="CI">
  </a>
  <a href="https://github.com/wayjam/rexipe/releases/latest">
    <img src="https://img.shields.io/github/v/release/wayjam/rexipe?label=release" alt="Release">
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License">
  </a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/macOS-000000?logo=apple&logoColor=white" alt="macOS">
  <img src="https://img.shields.io/badge/Linux-FCC624?logo=linux&logoColor=black" alt="Linux">
  <img src="https://img.shields.io/badge/Nix-5277C3?logo=nixos&logoColor=white" alt="Nix">
</p>

<p align="center">
  <strong><a href="#install">Install</a></strong> ·
  <strong><a href="docs/QUICKSTART.md">Quickstart</a></strong> ·
  <strong><a href="#start">Start</a></strong> ·
  <strong><a href="#features">Features</a></strong> ·
  <strong><a href="docs/SPEC.md">Spec</a></strong> ·
  <strong><a href="examples/README.md">Examples</a></strong>
</p>

## Features

- **Explicit loading.** Every plugin names exactly one `adapter` or `recipe`. `sync` never guesses from the checkout.
- **Reproducible installs.** `plugins.lock` records commits, tree hashes, build hashes, and recipe hashes. `--locked` fails on drift.
- **Native Rex blocks.** `rexipe.toml` and recipes can declare binary blocks and Lua blocks, with their own scripts and flavors.
- **Safe builds.** `sync` never runs build commands. Review `rexipe build --plan` and approve that exact plan.
- **Recipes.** Add plugins without editing upstream. Use a built-in recipe or a local recipe file.
- **Recovery.** `rollback` restores the previous lockfile, manifest, and checkouts. `doctor` checks the full install.
- **Manager.** Use the terminal manager or the Rex Plugins Manager block to inspect, add, and update plugins.

You declare each plugin in `plugins.toml`. `rexipe sync` fetches the code, records the commit, and writes the Lua that Rex loads.

Rex has no built-in plugin manager. Community plugins arrive as a root `init.lua`, a Lua module tree, a single file, a `rexipe.toml`, or a recipe. `rexipe` loads each of those forms after you name the form in the declaration.

## Install

### macOS

```sh
brew install wayjam/tap/rexipe
```

Upgrade with `brew upgrade rexipe`. Remove with `brew uninstall rexipe`. The [Homebrew formula](https://github.com/wayjam/homebrew-tap/blob/main/Formula/rexipe.rb) installs the release binary for Apple Silicon or Intel and depends on Git and curl.

Without Homebrew, use the same installer as Linux:

```sh
curl -fsSL https://github.com/wayjam/rexipe/releases/latest/download/install.sh | sh
```

### Linux

Install the [latest release](https://github.com/wayjam/rexipe/releases/latest) without cloning the repository:

```sh
curl -fsSL https://github.com/wayjam/rexipe/releases/latest/download/install.sh | sh
```

The script installs `rexipe` into `~/.local/bin`, verifies the binary against `SHA256SUMS`, checks the reported version, and prints a `PATH` hint when needed. To review the script first, download it and run it:

```sh
curl -fsSL https://github.com/wayjam/rexipe/releases/latest/download/install.sh -o install.sh
sh install.sh
```

Set `REXIPE_INSTALL_DIR` to install somewhere else. Set `REXIPE_VERSION=v0.1.0` to pin a release. For an offline install, put the binary and `SHA256SUMS` in one directory and run `REXIPE_DIST_DIR="$PWD" sh install.sh`. Online installs need `curl`; verification needs either `sha256sum` or `shasum`.

The installer warns when another `rexipe` is on `PATH` and refuses to shadow an installation managed by Nix or Homebrew. Upgrade managed installations with their package manager instead.

### Nix

Nix has its own install path. See [docs/nix.md](docs/nix.md).

```sh
nix profile add github:wayjam/rexipe
```

### From source

```sh
cargo install --locked --path .
```

Shell and Homebrew installs need Git for remote plugins and `curl` for plugins that download release assets. The Nix package includes these tools.

## Start

For the full walkthrough from installation to the Manager, read the [Quickstart](docs/QUICKSTART.md).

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

`--locked` exits with code 3 when a lock entry is missing, a version target changed, or a checkout no longer matches the lockfile. Home Manager can link these files and run the locked sync. See [docs/nix.md](docs/nix.md).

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
