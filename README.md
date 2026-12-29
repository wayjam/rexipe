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
2. Run `rexipe sync` to fetch Git repositories, apply the declared adapter or recipe, verify `plugins.lock`, and generate `manifest.lua`, `loader.lua`, and `ui.lua` under `$XDG_DATA_HOME/rex/rexipe`.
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
adapter = "lua-module"
main = "smart-splits-rex"
version = "^0.2"
opts = { resize_amount = 3 }

[plugins.hello-rex]
source = "path:~/Code/rexipe/examples/hello-rex"
adapter = "native"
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

Under `--locked`, `rexipe` never writes to `plugins.toml` or `plugins.lock`. Missing lock entries, version target changes, and `tree_hash` drift exit with code 3.

## Commands

| Command | Purpose |
| :--- | :--- |
| `rexipe` or `rexipe manager` | Open the interactive Manager in your terminal |
| `rexipe init [--no-sync]` | Create starter `plugins.toml`, add the marked loader block to `init.lua` (unless read-only), and run initial sync |
| `rexipe sync [--locked] [--dry-run] [--no-reload]` | Apply plugin configuration, resolve changed version targets, verify locked revisions and release assets, and reload Rex. A failed `rex config check` rolls back the sync. |
| `rexipe lock` | Resolve missing or changed version targets into `plugins.lock` without reloading Rex |
| `rexipe outdated` | Fetch remote repositories in parallel and report available updates without modifying disk |
| `rexipe update [id] [--no-reload]` | Fetch upstream changes, resolve semver tags or branches, download updated release assets, skip `pin = true` plugins, preserve transitive dependencies |
| `rexipe rollback [--no-reload]` | Restore the previous `manifest.lua`, `plugins.lock`, and locked Git checkouts |
| `rexipe build [id,...] [--force] [--plan] [--yes --expect-plan HASH]` | Preview commands with `--plan` or execute the approved plan. Interactive use also accepts `--yes` alone. |
| `rexipe add <source> [--id <id>] [--version <ver> \| --branch <name>] [--build <cmd>] [--adapter <name>] [--main <module>] [--entry <file>] [--init <protocol>] [--recipe <ref>] [--plan] [--yes --expect-plan HASH]` | Probe the checkout and add an explicit declaration. A native plugin can be added without confirmation. Any other adapter or a recipe requires `y`, or `--yes --expect-plan HASH` from `add --plan`. A failed sync restores the original declaration file. |
| `rexipe remove <id>...` | Transactionally remove one or more plugins from `plugins.toml` or their included fragment files and `plugins.lock`, sync, and disable installed service units if present |
| `rexipe enable\|disable\|pin\|unpin <id>` | Transactionally toggle `enabled` or `pin` in `plugins.toml` (or its fragment) and sync |
| `rexipe list` | Show declared and transitive plugins with version and status tags (`dev`, `transitive`, `pinned`, `needs-build`, `block`, `service`, `disabled`); `--json` also includes `blocks`, `build_cmd`, and `has_service` |
| `rexipe doctor` | Check config, Git, Rex binary and API revision, checkout presence, pending builds, release asset lock drift, `package.json` deps, and `requires.bins` |
| `rexipe service <enable\|disable\|status\|run> [id]` | Opt-in OS-native service management (`systemd --user` / `launchd`) or foreground runner for `[service]` / `[events]` plugins |
| `rexipe clean [--lock] [--dry-run]` | Remove unused plugin directories and optionally prune stale lock entries. If an active plugin is missing or fails to resolve, cleanup stops before deletion. |

Every command accepts `--config`, `--lockfile`, `--data-dir`, and `--json`.

Use `--json` for a snapshot or `--json-events` for [NDJSON v1](docs/SPEC.md#7-machine-interface-v1). Run `rexipe build --plan --json`, review every command, and pass the returned `plan_hash` to `rexipe build --yes --expect-plan HASH`. Repeat the target and `--force` selection from the preview. If the plan changes, review a fresh preview.

To review a subset, run `rexipe build alpha,beta --plan --json`. After you check every command, run `rexipe build alpha,beta --yes --expect-plan HASH` with the returned hash. The order of IDs and duplicate IDs do not change the plan.

Use a string for one build command or a list for ordered steps in `plugins.toml`.

```toml
[plugins.example]
source = "github:owner/example"
build = ["cargo build --release", "npm ci", "npm run build"]
```

A native `rexipe.toml` accepts the same list in `[build].cmd`. Each step starts a fresh shell in the plugin checkout. Files created by one step are available to the next. If a step fails, later steps do not run. Changing the commands or their order requires a new approval.

## Adapters

Every plugin declaration names exactly one of `adapter` or `recipe`. `sync`, `update`, `lock`, and the loader do not guess a loading method from the checkout.

1. `native` reads `rexipe.toml`. If the manifest names a Lua entry, the default call is `M.setup(ctx, opts)` unless `[lua].init` says otherwise. It also supports `[[blocks]]` (Rex 1.1+ `rex.block_type` Lua blocks and `rex.plugin` binary blocks), opt-in `[service]` / `[events]`, `[release.assets."<os>-<arch>"]` (SHA-256 verified prebuilt binaries under `$BIN_DIR/`), and transitive `[dependencies.<id>]`. Each dependency must also name `adapter` or `recipe`.
2. `lua-module` requires `main` and resolves that module in Amber order: `rex/lua/`, then `lua/`, then `rex/` for single-file `rex/<main>.lua` plugins. It calls `M.setup(opts, ctx)`.
3. `root-init` loads root `init.lua` as `plugins.<id>` and calls `M.setup(opts)`.
4. `lua-file` requires `entry` and loads that Lua file with `loadfile`.
5. `script` manages a build-only checkout and loads no Lua.

A recipe uses the same schema as `rexipe.toml` and lives outside the plugin checkout. `recipe = "builtin:germsvel/rex-reviewer"` selects the built-in recipe. `recipe = "path:recipes/name.toml"` selects a file under the config directory. The lockfile records the recipe content hash.

`rexipe add` probes the checkout and writes the chosen declaration. Probe does not execute plugin Lua or build commands.

Config files support splitting via `include = ["plugins.d/*.toml"]`, and `config` hooks receive `(ctx, opts, mod)` with `ctx.bin_dir` and `ctx.rexipe` available.

### Migrating from Amber

Translate each `amber.setup({ plugins = { ... } })` entry into a `[plugins.<id>]` table in `~/.config/rex/plugins.toml`.

| Amber field | rexipe field | Notes |
| :--- | :--- | :--- |
| `"owner/repo"` | `source = "github:owner/repo"` and `adapter = "lua-module"` | Choose a lowercase `[a-z0-9._-]` plugin `<id>` and set `main` |
| `subdir = "panes/picker"` | `source = "github:owner/repo@panes/picker"` | Set `main` when the module name differs from the directory name; `ctx.dir` points to the checkout root and `ctx.module_dir` points to the subdirectory |
| `path = "/abs/path"` | `source = "path:/abs/path"` | Local plugins are never locked or built |
| `main = "foo"` | `main = "foo"` | Supports dotted modules and single-file `rex/<main>.lua` plugins |
| `opts = { ... }` | `opts = { ... }` | Passed as the first argument to `M.setup(opts, ctx)` |
| `enabled = false` | `enabled = false` | Same behavior |
| `build = "cmd"` | `build = "cmd"` | Runs only after approval via `rexipe build --yes` |
| `version = "^1.2.0"` | `version = "^1.2.0"` | SemVer range matches tags |

Example declaration migration:

```lua
-- Before (Amber in init.lua)
amber.setup({
  plugins = {
    { "arrokh/rex-annotation", opts = { key = "ctrl+h>r" } },
    { "me/mono-rex", subdir = "panes/roadmap", main = "agent-roadmap", version = "^1.2.0" },
  },
})
```

```toml
# After (rexipe in plugins.toml)
schema = 1

[plugins.rex-annotation]
source = "github:arrokh/rex-annotation"
adapter = "lua-module"
main = "rex-annotation"
version = "<40-char commit from amber-lock.json>"
opts = { key = "ctrl+h>r" }

[plugins.agent-roadmap]
source = "github:me/mono-rex@panes/roadmap"
adapter = "lua-module"
main = "agent-roadmap"
version = "^1.2.0"
```

When migrating an existing `amber-lock.json`, check repositories that share a tag name and a branch name:
- In Amber, `version = "release"` resolves the tag before a remote branch.
- In rexipe, `version = "release"` resolves `origin/release` before a tag. Use `branch = "release"` to track only `origin/release`.
- To keep the exact commit from `amber-lock.json`, set `version = "<40-char commit>"` and run `rexipe sync`. Verify the checkout commit with `git -C <data_dir>/store/<id> rev-parse HEAD`. Then switch to `version = "^x.y.z"`, `version = "vX.Y.Z"`, or `branch = "<name>"` if you want updates.
- Replace the `amber.setup(...)` call in `~/.config/rex/init.lua` with rexipe's `loader.lua` block and run `rex config check && rex config reload`.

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
- Declare required plugin IDs under `[requires] plugins = [...]` or auto-installed Git dependencies under `[dependencies.<id>]` in `rexipe.toml` or a recipe. Each dependency names `adapter` or `recipe`. If a required dependency fails, dependent plugins enter `"blocked"` instead of loading.
- Declare optional plugin IDs under `[optional] plugins = [...]`. Present optional plugins load before their consumers, and cycles through present optional plugins fail sync. Missing or disabled optional plugins do not block loading.
- Query runtime state with `has(id)`, `is_loaded(id)`, `get(id)`, `require(id)`, `status(id)` (returns `state, err`, or `nil` for an unknown ID), `info(id)` (returns a snapshot with `id`, `state`, `error`, `version` from native `rexipe.toml` or a recipe, `entry`, `adapter`, `dependencies`, `optional`, `plugin_dir`, and `data_dir`), and `list()`.
- Registry states are `"registered"`, `"loading"`, `"loaded"`, `"failed"`, `"blocked"`, `"disabled"`, and `"pending_build"`. `pm.teardown()` unloads plugins in reverse load order and clears the registry.
- Keep each plugin's first dot-separated Lua module component unique. `root-init` plugins load as `plugins.<id>` and `lua-file` plugins load with `loadfile`. `loader.lua` rejects namespace collisions before running any plugin `setup`.

Try [the example plugins](examples/README.md) with a temporary Rex configuration.

Declare your own shortcuts before loading rexipe. During setup, rexipe skips plugin bindings that would replace an existing config binding in the same mode, logs a warning and records the conflict in `require("rexipe").info(id).binding_conflicts`. Rex exposes only bindings already declared in the configuration. Client defaults and later declarations are outside this check.

The [Runtime API v1 specification](docs/SPEC.md) describes the full contract.

## Rex Command Palette Triggers

When `pm.load()` runs inside Rex, `loader.lua` automatically loads `ui.lua` and registers lightweight `rex.action` triggers under the `Plugins` category in the Command Palette:

- Choose **Plugins: Open Manager** in the Rex Command Palette to open the native Block. `rexipe_open` uses a floating terminal with the same Manager when the Block creator is unavailable. Run `rexipe sync` after upgrading Rex or rexipe to regenerate the module declaration.
- `rexipe_sync` (`Plugins: Sync`) and `rexipe_doctor` (`Plugins: Doctor`) run directly in a floating terminal layer (`rex.session.new_layer`).
- `rexipe_add` (`Plugins: Install...`) and `rexipe_update` (`Plugins: Update All`) are registered when `plugins.toml` is writable, and automatically hidden when `plugins.toml` is a symlink or read-only file (such as Nix Home Manager).

### Open and close the Manager

Run `rexipe` in any interactive terminal. In Rex, use the Command Palette or bind its `rexipe_open` action in your `init.lua`. Choose any unused key sequence, then run `rex config reload`.

```lua
rex.bind("ctrl+a>g", "rexipe_open")
```

Press `q` to close the Manager. `Esc` backs out of the current page, then clears marks or filters. Press `Esc` on the unfiltered list to close. While typing a source or search, `q` enters text and `Esc` cancels editing. Confirmed writes can continue after the Manager closes.

### Manager keys

Plugin details show checkout installation and daemon status separately. The `DAEMON` column appears when a listed plugin has a known daemon and there is room. Rexume is detected by its upstream repository and checked in its default state directory. Press `r` to refresh. Use Rexume's own tools to manage its daemon.

The list shows shortcuts for **Sync config**, **Check updates**, and **Update all**. Sync applies changed version targets and keeps the locked revision for each unchanged target. Press `o` to check for updates, then `u` to review the marked plugins or the selected plugin when none are marked. `U` reviews all plugins. Review shows exact commits, recent commit messages, a file summary, non-fast-forward warnings, and skipped plugins. Scroll through every page before pressing `y`. Press `n` to cancel.

During update review, press `d` to see added and removed lines between the two reviewed commits. Scroll with `j` and `k`. When the plan includes several plugins, use `n` and `p` to switch between them. Press `Esc` to return to confirmation. The viewer marks binary changes and truncation in large patches.

Review fetches Git refs without changing HEAD, declarations, or the lockfile. Confirmation checks the entire selection again and refuses a changed plan. If the update needs a new dependency or a sibling checkout needs repair, the Manager stops the transaction. Inspect the dependency changes before running `rexipe update` directly. The ordinary CLI command still applies updates without a review prompt.

Select an installed Git plugin and choose **Change version target** in **Actions**, or press `t`. Enter a version expression such as `^2.0`, a tag such as `v2.0.0`, or `branch:feature/rex` for a remote branch. Review the target commit and confirm. If the target moves before confirmation, review the new preview before applying it.

To edit a declaration by hand, set either `version` or `branch` in its TOML file, then run `rexipe sync`. For example, `branch = "feature/rex"` follows the remote branch even when a tag has the same name. Omit both fields to follow the default branch. At install time, use `rexipe add <source> --branch feature/rex` to select a branch.

Press `?` in the list or details to open **Actions**, move with `j`/`k` or the arrow keys, and press `Enter` to run the highlighted action. The menu explains why an action is unavailable. Use `h` on the list for navigation shortcuts. Uppercase shortcuts use Shift.

The terminal Manager uses Ratatui. The native Rex Block renders the same Rust-generated views. If its worker stops unexpectedly, press `r` to retry or `q` to close.

At 100 columns or wider, the right pane shows details for the selected plugin. Press `Tab` to scroll that pane with `j` and `k`. Press `Tab` again to move through plugins. `Enter` opens full details at any width. Resizing keeps the selected plugin.

| Keys | Action |
|---|---|
| `j` / `k` or arrows, `Enter` | Move and inspect the selected plugin, including revisions, dependencies and blocks |
| `/`, `f` | Search IDs and sources, cycle status filters |
| `r`, `o`, `d` | Refresh, check for updates, run diagnostics. After `o`, open details to see commits. |
| `a`, `e`, `p` | Add a source, toggle enabled, toggle pin |
| `Space`, `x` | Mark plugins, then review removal of all marked plugins, including hidden matches. With no marks, remove the selected plugin. |
| `s`, `u`, `U` | Sync, review marked or selected updates, review all updates |
| `t` | Preview and change the selected plugin's version target |
| `w` | Review pending builds from the latest Add, Sync, Update, or version target change |
| `b`, `B` | Review the selected build (force a rebuild if current) or all pending builds |
| `v`, `E`, `D` | Inspect services, enable or disable the selected plugin's service |
| `C`, `R` | Review unused checkout deletion, restore the previous generation |
| `l`, `c` | View recent activity, cancel a query |

When **Review pending builds** appears, press `w` to inspect the new builds. A plugin already awaiting approval appears again if its source, revision, or command changed since the previous list. Press `n` to leave the builds pending. Press `w` again to return to the review or `B` to see all pending builds. No build runs until you confirm.

If a command fails, check the plugin, command, and output in **Build log**. Press `w` there to review a fresh plan for the same selection. A retry can repeat earlier steps. Build scripts can leave changes on disk even when a build fails.

After you approve a build, **Build log** opens and follows new output. Each line identifies the plugin and output stream. Use `j` or `k` to pause and scroll, `Space` to toggle following, `g` to go to the oldest retained entry and `G` to follow the latest output. `Esc` returns to the list without stopping the build. Press `l` to reopen the log.

The Manager keeps the last 500 activity entries in memory and marks entries truncated at 2,048 bytes. Starting a new build clears the log. Refresh preserves the log. Reopening the Manager starts a fresh log.

Read each page of the review, then press `y` when the confirmation hint appears. Resizing restarts the review at the first page. Press `n` or `Esc` to cancel. Review code from trusted sources only. Installing a plugin can load its Lua code. On Unix, a confirmed write runs in a separate process group and may continue after you close the Block. Reopen the manager and refresh before retrying an interrupted operation.

Set `ui_actions = false` under `[settings]` in `plugins.toml` to disable Command Palette trigger registration.
See `docs/SPEC.md` for full schemas and exit codes.
