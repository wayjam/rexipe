# rexipe

`rexipe` is a Rust CLI plugin manager for Superlogical Rex. It separates offline package operations from Rex's Lua 5.1 configuration load so `rex config check` and `rex config reload` never touch the network or spawn subprocesses.

## Installation

On macOS or Linux, download `install.sh` from the GitHub release you want. Inspect it and run `sh install.sh`. The release installer selects the arm64 or x86_64 binary for your system, checks it against `SHA256SUMS`, and verifies its version before replacing `~/.local/bin/rexipe`. Add `~/.local/bin` to your `PATH`. Set `REXIPE_INSTALL_DIR` to choose another directory.

The installer needs `curl` and either `sha256sum` or `shasum`. For offline installation, put the binary and `SHA256SUMS` in the same directory and run `REXIPE_DIST_DIR="$PWD" sh install.sh`. The checksums detect corruption. They come from the same release as the binaries, so use a trusted release source.

From a source checkout, use one of these commands:

```sh
nix profile install .#rexipe
cargo install --locked --path .
```

To try the Nix package without installing it, run `nix run .#rexipe -- --version`. Install Git for remote plugins and `curl` for release assets. The installer leaves your Rex configuration unchanged.

## How it works

For non-Nix setups, bootstrap `~/.config/rex/plugins.toml`, `~/.config/rex/init.lua`, and the runtime loader in one command:

```sh
rexipe init
```

`rexipe init` creates a starter `plugins.toml` if missing, adds a marked `dofile` block to `init.lua` (preserving existing content and skipping symlinks or read-only files), and runs an initial sync.

Or configure manually:

1. Declare plugins in `~/.config/rex/plugins.toml`.
2. Run `rexipe sync` to fetch Git repositories, resolve adapters, verify `plugins.lock`, and generate `manifest.lua`, `loader.lua`, and `ui.lua` under `$XDG_DATA_HOME/rex/rexipe`.
3. Load the generated loader from `~/.config/rex/init.lua`:

```lua
local pm = dofile(os.getenv("HOME") .. "/.local/share/rex/rexipe/loader.lua")
pm.load()
```

Set `strict = true` under `[settings]` in `plugins.toml` (or call `pm.load(nil, { strict = true })`) to make `rex config check` and `rex config reload` fail loudly when any plugin, `config_file`, or `ui.lua` fails to load.

## Quick start

Build from source:

```sh
cargo build --release
```

On macOS with Nix clang or a global `RUSTFLAGS` that sets `-fuse-ld=lld`, override the linker when building:

```sh
RUSTFLAGS="" CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=/usr/bin/cc cargo test
```

Create `~/.config/rex/plugins.toml`:

```toml
schema = 1

[plugins.smart-splits]
source = "github:rawnly/smart-splits-backend-rex"
version = "^0.2"
opts = { resize_amount = 3 }

[plugins.hello-rex]
source = "path:~/Code/rexipe/examples/hello-rex"
opts = { greeting = "Welcome to Rex!" }
```

Sync plugins and reload Rex:

```sh
rexipe sync
```

## Nix Home Manager and read-only dotfiles

`rexipe` ships a `flake.nix` with `packages.<system>.rexipe` and `homeManagerModules.default` (`programs.rexipe`), and separates read-only configuration (`plugins.toml` and `plugins.lock`) from writable runtime state (`$XDG_DATA_HOME/rex/rexipe`).

Update the lockfile inside your dotfiles or flake repository:

```sh
rexipe lock --config ./rex/plugins.toml --lockfile ./rex/plugins.lock
```

Link both files into `~/.config/rex/` with Home Manager, then run `sync --locked` in your activation script or shell:

```sh
rexipe sync --locked
```

Under `--locked`, `rexipe` never writes to `plugins.toml` or `plugins.lock`. Missing lock entries or `tree_hash` drift exit with code 3.

## Commands

| Command | Purpose |
| :--- | :--- |
| `rexipe init [--no-sync]` | Create starter `plugins.toml`, add the marked loader block to `init.lua` (unless read-only), and run initial sync |
| `rexipe sync [--locked] [--dry-run] [--no-reload]` | Clone missing plugins, verify lockfile and release asset hashes, write `manifest.lua`, `loader.lua`, and `ui.lua`, reload Rex (auto-rolls back on failed `rex config check`) |
| `rexipe lock` | Resolve missing lock entries into `plugins.lock` without reloading Rex |
| `rexipe outdated` | Fetch remote repositories in parallel and report available updates without modifying disk |
| `rexipe update [id] [--no-reload]` | Fetch upstream changes, resolve semver tags or branches, download updated release assets, skip `pin = true` plugins, preserve transitive dependencies |
| `rexipe rollback [--no-reload]` | Restore the previous `manifest.lua`, `plugins.lock`, and locked Git checkouts |
| `rexipe build [id] [--yes] [--force]` | Stream gated plugin build commands (direct or transitive) and record `built_rev` plus `build_cmd_hash` |
| `rexipe add <source> [--id <id>] [--version <ver>] [--build <cmd>]` | Transactionally add a plugin to `plugins.toml` (preserving comments) and sync; rolls back `plugins.toml` if sync/check fails |
| `rexipe remove <id>` | Transactionally remove a plugin from `plugins.toml` or its included fragment file and `plugins.lock`, sync, and disable its installed service unit if present |
| `rexipe enable\|disable\|pin\|unpin <id>` | Transactionally toggle `enabled` or `pin` in `plugins.toml` (or its fragment) and sync |
| `rexipe list` | Show declared and transitive plugins with version and status tags (`dev`, `transitive`, `pinned`, `needs-build`, `service`, `disabled`); `--json` also includes `build_cmd` and `has_service` |
| `rexipe doctor` | Check config, Git, Rex binary and API revision, checkout presence, pending builds, release asset lock drift, `package.json` deps, and `requires.bins` |
| `rexipe service <enable\|disable\|status\|run> [id]` | Opt-in OS-native service management (`systemd --user` / `launchd`) or foreground runner for `[service]` / `[events]` plugins |
| `rexipe client setup [--host <label>...] [--include-local] [--write-init]` | Install `ui.lua` on a local Rex client (e.g. Mac), discover server host UUIDs from `rex hosts`, and generate or write the multi-host palette snippet |
| `rexipe clean [--lock] [--dry-run]` | Remove unused plugin directories and optionally prune stale lock entries. If an active plugin is missing or fails to resolve, cleanup stops before deletion. |

Every command accepts `--config`, `--lockfile`, `--data-dir`, and `--json`.

## Adapters

`rexipe` normalizes external plugin ecosystems into one internal representation via an ordered adapter chain:

1. `native` reads `rex-plugin.toml` and calls `M.setup(ctx, opts)` plus optional `M.teardown(ctx)`. It also supports `[block_plugin]` (Rex `rex.plugin`), opt-in `[service]` / `[events]`, `[release.assets."<os>-<arch>"]` (SHA-256 verified prebuilt binaries under `$BIN_DIR/`), and transitive `[dependencies.<id>]`.
2. `amber` detects `rex/lua/<mod>/init.lua` or `lua/<mod>/init.lua` and calls `M.setup(opts, ctx)`.
3. `raw` loads root `init.lua` or a configured `main` module.
4. `script` manages buildable or `bin/` repositories with no Lua module entry.

Config files support splitting via `include = ["plugins.d/*.toml"]`, and `config` hooks receive `(ctx, opts, mod)` with `ctx.bin_dir` and `ctx.rexipe` available.

## Plugin runtime API v1

Plugins can call other plugins through standard Lua `require("<module>")` (including submodules such as `require("rex_utils.format")`) or through the manager API exposed at both `require("rexipe")` and `ctx.rexipe`. Both entry points return the same table (`require("rexipe") == ctx.rexipe`, with `api_version = 1`).

```lua
local rexipe = require("rexipe")
local format = require("rex_utils.format")

local M = {}

function M.setup(ctx, opts)
	local utils = rexipe.require("rex-utils")
	local notify = rexipe.get("rex-notify")
	M.last_message = format.banner(notify and "notify" or "plain", utils.greet("Rex"))
end

return M
```

Author contract:
- Declare required plugin IDs under `[requires] plugins = [...]` or auto-installed Git dependencies under `[dependencies.<id>]` in `rex-plugin.toml`. If a required dependency fails, dependent plugins enter `"blocked"` instead of loading.
- Declare optional plugin IDs under `[optional] plugins = [...]`. Present optional plugins load before their consumers, and cycles through present optional plugins fail sync. Missing or disabled optional plugins do not block loading.
- Query runtime state with `has(id)`, `is_loaded(id)`, `get(id)`, `require(id)`, `status(id)` (returns `state, err`, or `nil` for an unknown ID), `info(id)` (returns a snapshot with `id`, `state`, `error`, `version` from native `rex-plugin.toml`, `entry`, `adapter`, `dependencies`, `optional`, `plugin_dir`, and `data_dir`), and `list()`.
- Registry states are `"registered"`, `"loading"`, `"loaded"`, `"failed"`, `"blocked"`, `"disabled"`, and `"pending_build"`. `pm.teardown()` unloads plugins in reverse load order and clears the registry.
- Keep each plugin's first dot-separated Lua module component unique (excluding `raw` root `init.lua`). `loader.lua` rejects namespace collisions before running any plugin `setup`.

Run the isolated library and consumer demo against a compiled `rexipe` binary and `rex config check` without touching your user Rex config:

```sh
sh examples/runtime/demo.sh ./target/release/rexipe
```

Declare your own shortcuts before loading rexipe. During setup, rexipe skips plugin bindings that would replace an existing config binding in the same mode, logs a warning and records the conflict in `require("rexipe").info(id).binding_conflicts`. Rex exposes only bindings already declared in the configuration. Client defaults and later declarations are outside this check.

See [the runtime example](examples/runtime/) for a library plugin (`rex-utils`), its `rex_utils.format` submodule, and a consumer (`rex-dashboard`). The [Runtime API v1 specification](docs/SPEC.md) describes the full contract.

## Rex Command Palette UI

When `pm.load()` runs inside Rex, `loader.lua` automatically loads `ui.lua` and registers native `rex.action` commands under the `Plugins` category in the Command Palette:

- `rexipe_manage` (`Plugins: Manage...`) opens an interactive `rex.ui.pick` overview of all declared and transitive plugins (showing `dev`, `transitive`, `needs build`, and `pinned` states), quick actions (`Sync`, `Preview Sync (Dry Run)`, `Check Outdated Plugins`, `Rollback`, `Doctor`), and per-plugin menus with `Enable`/`Disable`, `Pin`/`Unpin`, exact-command `Build` confirmation, and optional `Service: Status`/`Enable`/`Disable` entries.
- `rexipe_sync` (`Plugins: Sync`), `rexipe_doctor` (`Plugins: Doctor`, with click-to-fix jumps for pending builds and sync issues), and `rexipe_build` (`Plugins: Build...`, filtered to plugins declaring a build command and displaying the exact shell command before confirmation) run directly from the palette.
- `rexipe_add` (`Plugins: Install...`), `rexipe_update` (`Plugins: Update...`), and `rexipe_remove` (`Plugins: Remove...`) are registered when `plugins.toml` is writable, and automatically hidden when `plugins.toml` is a symlink or read-only file (such as Nix Home Manager).

Long-running operations (`sync`, `update`, `build`, `add`, `remove`) open in a Rex floating terminal layer (`rex.session.new_layer`) so they never hit Rex's 30-second action timeout or `rex config reload` conflicts. Set `ui_actions = false` under `[settings]` in `plugins.toml` to disable UI action registration.

### Manage a remote host from Rex for Mac

[Rex for Mac loads palette actions from the Mac's configuration](https://www.superlogical.com/rex/docs/reference/lua#where-lua-runs), even in a remote session. On the Mac, run `rexipe client setup` (or `rexipe client setup --write-init`) to install `ui.lua` into `~/.local/share/rex/rexipe-client/ui.lua` and generate the `hosts` map automatically from `rex hosts`:

```sh
rexipe client setup --host studio --write-init
```

Or configure `~/.config/rex/init.lua` manually:

```lua
dofile(os.getenv("HOME") .. "/.local/share/rex/rexipe-client/ui.lua").register{
  hosts = {
    ["REPLACE_WITH_SERVER_HOST_ID"] = {
      host_label = "studio",
      rexipe_bin = "/home/user/.local/bin/rexipe",
    },
  },
}
```

Add one entry under `hosts` per server you manage, using the `host_id` UUID from `rex -S <host> whoami --json`. Set `host_label` to your host name, `rexipe_bin` to the absolute path on that host, `config_readonly = true` for read-only plugin configs, or `local_exec = true` for the Mac itself. A single-host table with top-level `host_id` is also supported. Run `rex config check` and `rex config reload` on the Mac, select a session on a configured host, and search for `Plugins` in the palette. Remote entries run commands through `rex.exec.session`.
See `docs/SPEC.md` for full schemas and exit codes.
