# rexipe v1 specification

This document defines the standard configuration, recipe usage, data contracts, Runtime API v1, and CLI guarantees implemented in `rexipe`.

## Standard usage

A user declaration lives in `$XDG_CONFIG_HOME/rex/plugins.toml`, or in `~/.config/rex/plugins.toml` when `XDG_CONFIG_HOME` is unset. Each `[plugins.<id>]` table names a `source` and exactly one of `adapter` or `recipe`.

`rexipe add <source>` probes the checkout and writes that declaration. The probe reads files. It does not execute plugin Lua or build commands. A repository with `rexipe.toml` is written as `adapter = "native"`. Any other result requires confirmation. `rexipe add --plan --json` returns the proposed declaration and a `plan_hash`. Apply that plan with `rexipe add --yes --expect-plan HASH`.

`rexipe sync` resolves the declaration, updates `plugins.lock`, and writes the loader. It does not infer `adapter`, `main`, `entry`, or `recipe` from the checkout. A missing or contradictory declaration is a config error.

The adapters are:

| Adapter | Required fields | Load |
| --- | --- | --- |
| `native` | none | Read `rexipe.toml`. Call the declared `init`, or `M.setup(ctx, opts)` when `init` is omitted and `setup` exists. |
| `lua-module` | `main` | Resolve `main` in Amber order and call `M.setup(opts, ctx)`. |
| `root-init` | none | Load root `init.lua` as `plugins.<id>` and call `M.setup(opts)`. |
| `lua-file` | `entry` | Load the named file with `loadfile`. |
| `script` | none | Build the checkout. Load no Lua. |

Amber order means `rex/lua/` when that directory exists, otherwise `lua/` when that directory exists, otherwise `rex/<main>.lua`. `rex/lua/` does not fall back to `lua/`.

For example, add `rex-block-swither` from its Git URL:

```sh
rexipe add git:git@github.com:wayjam/rex-block-swither.git
```

The resulting declaration is:

```toml
[plugins.rex-block-swither]
source = "git:git@github.com:wayjam/rex-block-swither.git"
adapter = "native"
```

`opts` is passed to the plugin. `config` names a Lua hook that receives `(ctx, opts, mod)`. `version` and `branch` select the Git target. `pin = true` keeps the locked commit during `update`. `enabled = false` leaves the plugin unloaded.

A native dependency in `rexipe.toml` names its own `adapter` or `recipe`. The dependency rules are the same as a top-level declaration.

## Recipe usage

A recipe describes a repository that does not ship `rexipe.toml`. The recipe uses the same schema as `rexipe.toml` and lives outside the plugin checkout.

```toml
[plugins.my-plugin]
source = "github:owner/repo"
recipe = "builtin:owner/repo"
```

`builtin:owner/repo` selects a recipe compiled into `rexipe`. The current built-in recipe is `builtin:germsvel/rex-reviewer`. `rexipe add github:germsvel/rex-reviewer` proposes that recipe and waits for confirmation.

`path:recipes/name.toml` selects a file relative to the config directory. The path must be relative, must stay inside that directory, and must name a file.

```toml
schema = 1
name = "rex-reviewer"

[lua]
entry = "rex_reviewer/init.lua"
paths = ["."]
init = "setup-options"
```

The lockfile records `recipe_hash`, the SHA-256 of the recipe text. A normal `sync` updates the hash. `--locked` sync, `doctor`, `build`, and service start reject a changed hash. Changing a recipe therefore requires a normal sync before a locked sync.

A recipe can declare `[lua]`, `[build]`, `[requires]`, `[optional]`, `[dependencies]`, `[[blocks]]`, `[service]`, and `[release.assets]` with the same meaning as `rexipe.toml`. The resolved plugin is loaded as `native`.

## 1. User configuration (`plugins.toml`)

Default path is `$XDG_CONFIG_HOME/rex/plugins.toml` (fallback `~/.config/rex/plugins.toml`).

```toml
schema = 1
include = ["plugins.d/*.toml"]

[settings]
data_dir = "~/.local/share/rex/rexipe"
lockfile = "~/.config/rex/plugins.lock"
dev_dir = "~/Code/rex-plugins"
auto_reload = true
ui_actions = true
strict = false
history_limit = 200

[plugins.<id>]
source = "github:<owner>/<repo>[@<subdir>]"
version = "^1.0.0"
adapter = "native" # or lua-module, root-init, lua-file, script. Mutually exclusive with recipe.
recipe = "builtin:owner/repo" # or path:relative-file. Mutually exclusive with adapter.
enabled = true
pin = false
dev = false # or true (uses dev_dir/<id>) or "/abs/or/tilde/path"
os = ["macos", "linux"]
main = "optional_module"
entry = "optional.lua"
init = "setup-options" # setup-options, setup-options-context, setup-context-options, factory, execute-only
config = "hooks/optional.lua"
build = "optional shell override"
build_outputs = ["$BIN_DIR/tool", "dist/index.js", "node_modules/"] # optional artifact override
deps = ["base-plugin"]
opts = {}
```

Validation rules:
- `<id>` must start with ASCII lowercase alphanumeric and contain only `[a-z0-9._-]`.
- `source` accepts `github:<owner>/<repo>[@<subdir>]`, `git:<url>[@<subdir>]`, or `path:<dir>`.
- `@<subdir>` rejects `..`, absolute paths, and empty segments.
- A Git source can declare `version` for a Git ref or SemVer expression, or `branch` for an exact remote branch name. The fields are mutually exclusive. `branch` resolves only `refs/remotes/origin/<name>`. Omit both fields to follow the default branch.
- `build` accepts a shell command or a nonempty array of shell commands. An array cannot contain blank commands. The declaration overrides the plugin's build commands. Use `build = ""` to disable them.
- `path:` sources never enter `plugins.lock` and never execute `build`.
- Each plugin names exactly one of `adapter` or `recipe`. `lua-module` requires `main`. `lua-file` requires `entry`. `sync` does not infer these fields from the checkout.
- `recipe` is `builtin:owner/repo` or `path:` plus a file relative to the config directory. The path must stay inside that directory.

## 2. Lockfile (`plugins.lock`)

```toml
schema = 1

[[plugin]]
id = "rex-block-swither"
source = "git:git@github.com:wayjam/rex-block-swither.git"
subdir = ""
adapter = "native"
target = "default"
resolved_version = "main"
rev = "e9efee5d3aa7a591c0d7976268fee499dcd7146c271e37c78f95fdf7fdb6c6e6"
tree_hash = "sha256:..."
build_cmd_hash = ""
built_rev = ""

[plugin.release_assets]
"linux-x86_64" = "sha256:..."
```

Invariants:
- `target` records the configured target as `default`, `version:<expression>`, or `branch:<name>`. Normal sync reuses the locked commit while the target is unchanged. When the declaration changes, normal sync resolves the new target and updates the lock. Locked sync rejects known target drift. Older entries can omit `target`.
- `tree_hash` hashes sorted Git-tracked relative paths and file contents (via `git ls-files -z`), so untracked or gitignored build artifacts such as `node_modules/` created by `build = "npm ci"` do not trigger drift under `--locked`.
- `build_cmd_hash` hashes the ordered, trimmed commands with SHA-256 and a NUL separator between steps. A single command keeps its previous hash.
- `built_rev` is retained as a legacy advisory field for older lockfile readers and never grants local build readiness in a fresh data directory.
- `release_assets` records normalized `sha256:<hex>` digests declared in `rexipe.toml` or a recipe. `--locked` sync and `doctor` flag drift if manifest asset hashes diverge from the lockfile, and `doctor` verifies existing asset files against their declared SHA-256 digest.
- `recipe_hash` records the SHA-256 of the recipe text used to resolve the plugin. `--locked` sync, `doctor`, `build`, and service start reject a changed recipe hash. A normal sync updates the hash.
- Local build readiness is stored per data directory in `<data_dir>/data/<id>/build-receipt.toml` (`schema = 1`, `id`, `rev`, `build_cmd_hash`, `platform`, `outputs_hash`, `verified_outputs`). A plugin with an effective build command is ready only when its local receipt matches the current commit, trimmed command hash, `<os>-<arch>` platform, and declared build outputs hash, and every declared build output exists with matching type inside its owning root.
- `rexipe build --yes` writes local receipts and `manifest.lua` transactionally without mutating `plugins.lock`, so approved local builds succeed even when `plugins.lock` is read-only or symlinked. Starting a build invalidates any pre-existing local receipt for that plugin so a failed rebuild at the same commit cannot keep stale readiness.
- Unbuilt plugins stay out of `manifest.plugins` until `rexipe build --yes` succeeds, and appear in `manifest.inactive` with state `"pending_build"`. `rexipe service enable` / `run` also require local build readiness. `rexipe rollback` refuses to restore a previous manifest that marks a built plugin ready when the local receipt does not match the restored commit or declared outputs.

## 3. Native plugin manifest (`rexipe.toml`)

```toml
schema = 1
name = "hello-rex"
version = "0.1.0"
rex_api = ">=24"

[lua]
entry = "src/hello_rex/init.lua"
paths = ["src"]
init = "setup-context-options"

[events]
entry = "events/main.lua"

[requires]
bins = ["fzf", "jq"]
plugins = ["base-plugin"]

[optional]
plugins = ["rex-notify"]

[build]
cmd = ["make release", "make install"]
# Optional explicit artifact declarations (strings or `{ path = "...", kind = "file" | "dir" }`):
# trailing "/" implies kind = "dir". Paths resolve relative to the plugin checkout root
# (or `$PLUGIN_DIR/`), `$DATA_DIR/`, or `$BIN_DIR/` (`$DATA_DIR/bin`).
outputs = ["$BIN_DIR/my-tool", "dist/bundle.js", "node_modules/"]

[[blocks]]
name = "my-block"
kind = "binary" # inferred from `command`; omit or set "lua" with `script`
command = ["bin/my-block", "--stdio"]
enabled = true

[blocks.env]
EXAMPLE = "1"

[[blocks]]
name = "my-panel"
flavor = "com.example.my-panel"
script = "blocks/panel.lua"

[service]
kind = "rex-script" # or "process"
entry = "events/main.lua"
# command = ["bin/my-daemon", "--flag"]
description = "Optional background service"

[release.assets."linux-x86_64"]
url = "https://example.com/releases/my-block"
sha256 = "sha256:..."
dest = "bin/my-block"

[dependencies.base-plugin]
source = "github:owner/base-plugin"
version = "^1.0"
```

If `[lua].init` is omitted, the loader calls `M.setup(ctx, opts)` when `setup` exists and otherwise leaves the module as returned. An explicit `init` requires the named protocol. The `ctx` table provides `id`, `name`, `adapter`, `dir`, `module_dir`, `plugin_dir`, `commit`, `data_dir`, `bin_dir`, `rex`, and `rexipe`. User `config` hooks run via `loadfile` with `(ctx, opts, mod)`. If the file returns a function, the loader calls that function with `(ctx, opts, mod)`.

- `rex_api` constraints (for example `>=24` or `>=24, <60`) are checked against `api: revision N` from `rex version` during `sync`, `update`, and `doctor`.
- `[[blocks]]` with `command` declares a binary plugin via `rex.plugin{ name, command, env, enabled }`. Paths may be relative or use `$BIN_DIR/` or `$DATA_DIR/`.
- `[[blocks]]` with `script` declares a Lua module via `rex.plugin{ name, module }`. Use a `.lua` filename without extra dots. Hyphens are valid. Avoid `;` and `?` in the path because Lua interprets them in `package.path`. The module runs in a separate Rex plugin process and calls `rex.block_type{ name = "com.example.my-panel", title = "Panel", draw = function(self, frame) frame:print(1, 1, "Panel") end }`. Keep the declared `flavor` in sync with that name. The loader skips Lua blocks with a warning if the Rex CLI detected during generation reports an API below 69 or is absent. Block plugin names and declared flavors must be unique across the generation. Rexipe reserves plugin name `com.rexipe` and flavor `com.rexipe.manager`.
- `[release.assets."<os>-<arch>"]` downloads `https://` or `file://` binaries, verifies SHA-256 before moving into place, and marks them executable.
- `[dependencies.<id>]` resolves transitive Git dependencies across sync, update, and build waves, rejects conflicting source URLs, loading declarations, or incompatible version constraints, locks them, and orders them before dependents in `manifest.lua`. Each dependency names exactly one of `adapter` or `recipe`.
- `[optional]` lists optional plugin IDs in `plugins = [...]`. When an optional plugin is enabled and present in the resolved graph, `rexipe` orders it before its consumer and rejects cycles formed through present optional dependencies. Missing, disabled, or OS-skipped optional plugins do not fail sync or block consumer loading.
- `[build].cmd` accepts a string or a sequence. Each command runs in its own `sh -c` process in the plugin checkout. Every process gets `REXIPE_PLUGIN_ID`, `REXIPE_PLUGIN_DIR`, `REXIPE_DATA_DIR`, and `REXIPE_BIN_DIR`. A failed step stops the sequence and prevents a success receipt. Optional `outputs` entries reject absolute paths, `..` segments, `\`, and unknown `$VAR` prefixes. Readiness checks type and canonical root containment. Setting `build_outputs` in `plugins.toml` replaces manifest `outputs`. Use `build_outputs = []` to clear them.
- `[service]` (and legacy `[events]`) are opt-in and never start automatically; use `rexipe service enable/disable/status/run <id>`.

## 4. Runtime loader (`manifest.lua`, `loader.lua`, `ui.lua`, and `rexipe_manager.lua`)

`rexipe` acquires an exclusive process lock (`<data_dir>/.lock`) for mutating operations and writes files atomically using unique `fsync`'d temporary files. After a successful `sync`, `update`, `version-apply`, or `build` that writes the manifest, `<data_dir>/previous/` holds the previous generation for `rexipe rollback`. When `version-apply` changes a plugin target, `<data_dir>/previous/rollback.toml` records the declaration path, plugin ID, source, previous target, and expected target. A later generation commit replaces or clears that file. Before `rexipe rollback` changes any state, it checks that each recorded declaration still owns the plugin at the same path with the same source and expected target, and is writable. It rewrites only the affected `version` and `branch` keys so unrelated edits and comments survive. Conflicting target edits, moved declarations, or read-only files abort rollback without changing the declaration, lockfile, manifest, or checkouts. Legacy previous generations without `rollback.toml` restore only the manifest, lockfile, and checkouts. If `rex config check` or an earlier step fails, rexipe restores any config files edited by `add`/`remove`/`enable`/`disable`/`pin`/`unpin`/`version-apply`, the previous manifest, any lockfile or rollback metadata it changed, and Git revisions it switched during the operation. If recovery fails, rexipe reports both errors. Rollback does not undo external build script side effects.

`manifest.lua` includes:
- `runtime`: `rexipe_bin`, `config_path`, `lockfile_path`, `data_dir`, `config_readonly`, `ui_actions`, and `strict`.
- `inactive`: map from plugin ID to `"disabled"` (for `enabled = false` or OS-skipped plugins) or `"pending_build"` (for plugins awaiting `rexipe build`).
- `plugins`: topologically sorted array of ready plugin records. Each record carries `id`, `name`, optional `version` (from native `rexipe.toml` or recipe `version` only), optional `commit` (locked Git commit SHA, `nil` for local and `dev` plugins), `dependencies`, `optional`, `adapter`, `lua_paths`, `entry`, `module_prefixes`, `opts`, `config_file`, `blocks`, `checkout_dir`, `plugin_dir`, `module_dir`, `data_dir`, and `bin_dir`.

`loader.lua` and `ui.lua` guarantee:
- Pure Lua 5.1 compatibility.
- When Rex provides `rex.bindings`, the first binding for a key in each mode wins during plugin initialization, including module code and config hooks. The loader checks `rex.bindings` for equivalent key spellings, skips each conflicting `rex.bind`, and logs a warning. Conflicts alone do not fail strict loads. Define personal shortcuts before `pm.load()` to protect them.
- During initialization and teardown, `rex.unbind` can remove only bindings the plugin registered. After teardown or failed initialization, the loader removes the plugin's remaining bindings when `rex.unbind` is available. The loader restores the native functions after each call, including on error. Later callbacks run outside this protection.
- `script_dir()` handles both `@<path>` and Rex Lua VM paths without a leading `@`.
- Runtime registry state persists in `_G.__rexipe_runtime` across `dofile` reloads so `pm.teardown()` runs on `rex config reload`.
- Before any plugin loads, registration rejects duplicate plugin IDs and top-level Lua module namespace collisions. Registration compares the first dot-separated component of each plugin entry (stored in `module_prefixes`) against `"rexipe"`, other plugins' prefixes, `package.loaded`, and `package.preload`. `lua-file` plugins load via `loadfile` and do not claim a `package.loaded` namespace. `root-init` plugins load as `plugins.<id>`.
- `pm.teardown()` unloads loaded plugins in reverse load order, invokes `M.teardown(ctx)` inside `pcall`, clears each plugin's `module_prefixes` from `package.loaded`, removes only the `package.path` entries that `loader.lua` added, clears the runtime registry, and removes `package.loaded.rexipe` when it still points to the loader API table.
- Each plugin `ctx` provides `id`, `name` (`owner/repo` or `owner/repo@subdir` for GitHub sources, otherwise `id`), `adapter`, `dir` (repository checkout root), `module_dir` (plugin root, which equals `<checkout_dir>/<subdir>` for `@subdir` sources), `plugin_dir` (alias of `module_dir`), `commit` (locked Git commit SHA, or `nil` for local and `dev` plugins), `data_dir`, `bin_dir`, `rex`, and `rexipe`.
- `lua-module` adapter resolution matches Amber's order inside `module_dir`: `rex/lua/` if that directory exists (never falling back to `lua/`), otherwise `lua/` if that directory exists, otherwise `rex/` for single-file `rex/<main>.lua` plugins.
- Each plugin load (including `require` or `loadfile`, adapter setup, `blocks`, and `config_file`) runs inside `pcall`. If a required dependency in `dependencies` is not `"loaded"`, the dependent plugin transitions to `"blocked"` without running. If a plugin fails during loading, the loader sets its state to `"failed"`, records its error message, and cleans up its loaded modules and added paths.
- When `runtime.strict` is `false` (default), load failures log via `rex.log("error", ...)` and `pm.load()` returns `false` without aborting `init.lua`. When `runtime.strict` is `true` or `pm.load(path, { strict = true })` is called, failures raise an error so `rex config check` and `rex config reload` report them.
- When `runtime.ui_actions` is enabled and `rex.action` is available, `ui.lua` registers Command Palette actions (`rexipe_open`, `rexipe_sync`, `rexipe_doctor`, plus `rexipe_add` and `rexipe_update` when `config_readonly` is false). `rexipe_open` opens `com.rexipe.manager` when the creator is available, otherwise it runs `rexipe manager` in a floating terminal. The native Block and terminal Manager share a Rust state machine. The Block exchanges view snapshots with `rexipe manager --stdio` over a separate versioned NDJSON protocol. Both managers run confirmed writes in separate Unix process groups.
- **Change version target** previews the declaration, target, and Git commit. The apply operation revalidates that preview under the process lock and uses the reviewed commit. Failure before commit restores the declaration, lock, and checkout. After commit, `rexipe rollback` restores the previous target in that declaration along with the lockfile, manifest, and checkout unless the declaration moved, became read-only, or changed target. The operation requires a writable declaration and lockfile, and an enabled, installed, unpinned Git plugin.
- **Persistent update history and targeted restore**: committed lockfile and declaration target deltas are stored in `<data_dir>/history.json` (schema version 1, bounded by `settings.history_limit`, default `200`, max `5000`, written inside `GenerationBackup` before final Rex reload so failed reloads roll history back). Malformed history files never block `list` or `sync`; on the next committed write the malformed raw bytes are preserved beside the file (`history.json.corrupt-<timestamp>`) and a fresh bounded log starts. `rexipe history` and the Manager History view (`H`) inspect committed entries without loading history during normal `list`. Targeted per-plugin restore (`restore-preview` / `restore-apply` or `R` in History) previews commit, target, build impact, and declaration edits, edits declarations via `config_edit` only when the recorded path, source, and expected target still match and are writable, refuses dirty checkouts, missing commits, incompatible dependencies, or changes that would move/install other plugins unseen, and uses exact-commit transactional apply so subsequent `sync` and `sync --locked` preserve the restored state.

## 5. Runtime API v1 (`require("rexipe")` and `ctx.rexipe`)

During `pm.load()`, `loader.lua` registers the Runtime API v1 table as `package.loaded["rexipe"]` and passes the same table as `ctx.rexipe`. Within a load generation, `require("rexipe") == ctx.rexipe`.

Plugins can consume other plugins in two ways:
- Standard Lua `require("<module>")` and `require("<module>.<submodule>")` for plugins that expose Lua modules under `lua_paths`.
- Runtime API lookup by plugin ID via `require("rexipe")` or `ctx.rexipe`, which works across all adapters including `lua-file` plugins and plugins whose ID differs from their Lua module name.

Plugin states reported by the registry:
- `"registered"`: declared in `manifest.plugins` and queued to load.
- `"loading"`: currently running module load, `setup`, `blocks`, or `config_file`.
- `"loaded"`: initialized without error and available from `get(id)` and `require(id)`.
- `"failed"`: module load, `setup`, `blocks`, or `config_file` raised an error.
- `"blocked"`: skipped because a required dependency is not `"loaded"`.
- `"disabled"`: listed in `manifest.inactive` because `enabled = false` or `os` did not match the current platform.
- `"pending_build"`: listed in `manifest.inactive` because its build command has not been built for the locked revision.

During `pm.teardown()`, loaded plugins briefly transition through internal unloading cleanup before the registry is cleared. After `pm.teardown()` completes, the registry is empty and `package.loaded["rexipe"]` is cleared.

Public fields and functions on `rexipe`:

| Member | Returns | Behavior |
| :--- | :--- | :--- |
| `rexipe.api_version` | `1` | Integer Runtime API version. |
| `rexipe.has(id)` | `boolean` | Returns `true` if `id` is in the current generation registry, including `"disabled"` and `"pending_build"` plugins. |
| `rexipe.is_loaded(id)` | `boolean` | Returns `true` only when `status(id) == "loaded"`. |
| `rexipe.get(id)` | `any \| nil` | Returns the loaded plugin's exported Lua module, or `nil` if the plugin is not `"loaded"` or exported no module. |
| `rexipe.require(id)` | `any` | Returns `get(id)` when non-`nil`. Otherwise raises an error naming `id` and the failure reason, state, `"no Lua export"`, or `"unknown"`. |
| `rexipe.status(id)` | `string \| nil, string \| nil` | Returns `state, err` for a registered plugin, or `nil` for an unknown `id`. |
| `rexipe.info(id)` | `table \| nil` | Returns a fresh snapshot table for `id`, or `nil` if unknown. The snapshot contains `id`, `state`, `error`, `version`, `entry`, `adapter`, `dependencies`, `optional`, `plugin_dir`, `data_dir`, and `binding_conflicts`. `dependencies`, `optional`, and `binding_conflicts` are copied arrays. `version` comes only from native `rexipe.toml` or recipe `version`, and is `nil` otherwise. Inactive records have `nil` for manifest metadata fields and empty arrays. |
| `rexipe.list()` | `table` | Returns an array of `info(id)` snapshots sorted by `id`. |

`binding_conflicts` lists skipped calls in order. Each entry contains the requested `key` including any mode prefix, the normalized `existing_key` without a prefix, and the `mode` or `nil` for a global binding. `action` and `source` describe the existing binding as reported by Rex. Function bindings have no `action`. `owner` is the earlier plugin ID when known, otherwise `nil`.

## 6. Exit codes

- `0`: success.
- `1`: runtime, Git, adapter, or I/O error.
- `2`: CLI argument parsing error (handled by `clap`).
- `3`: config validation error, lockfile drift, missing lock entry under `--locked`, unapproved build command, or failing `doctor` check.

## 7. Machine interface v1

`list` includes `editable`, `needs_build`, `build_status` (`"not_required"`, `"pending_build"`, `"built_unverified"`, or `"artifacts_verified"`), and optional `missing_build_outputs` for each plugin. `editable` is false for transitive dependencies and for declarations in read-only or symlinked files. Lockfile access is checked separately; approved local builds do not modify `plugins.lock`. `clean --dry-run` returns sorted `removed_dirs`. To approve that exact set, pass one `--expect-dir PATH` per directory to `clean`. A mismatch exits with drift before deletion.

`list.installed` describes the plugin checkout. `list.daemon` is `null` when no daemon is known. Otherwise it contains `owner` (`rexipe` or `external`) and `state` (`running`, `stopped`, `not_configured` or `unknown`). For Rexume, this reflects the daemon lock in its default `$HOME/.local/state/rexume` directory. The lock indicates that the daemon process is alive. Rex server connectivity and alternate state directories are outside this probe.

Use `--json` for one command report. `--json-events` selects UTF-8 NDJSON on stdout and conflicts with `--json`. Argument parsing, help, and version output precede the protocol. `service run` owns the terminal and rejects event mode.

The Manager uses `update-preview [id ...]` and `update-apply --expect-plan HASH [id ...]` with `--json-events`. No IDs selects all plugins. Preview fetches refs and returns `ids`, `entries`, `skipped`, and an opaque `plan_hash`. Entries include `source`, `target`, `old_head`, the complete `old_lock` entry, `new_head`, `resolved_version`, `commits`, `stat`, and `non_fast_forward`. Apply takes the same selection and rechecks all candidates under the process lock before checkout. A changed plan returns `drift`. Apply uses the reviewed commit IDs and returns the ordinary update report. New dependencies requiring installation cause rollback. Use `update` for scripted updates without this approval step.

Each invocation has one stream. Every line is a JSON object with integer `v` equal to `1` and string `event`. Ignore unknown fields and intermediate event kinds within v1. Reject unknown versions. Buffer incomplete lines across reads.

| Event | Fields | Meaning |
|---|---|---|
| `started` | `operation` | First record. The operation is the top-level CLI subcommand. |
| `stage_start` | `id`, `stage` | A plugin starts work. Stages can overlap across plugins. |
| `stage_done` | `id`, `stage`, `detail` | A stage ended. `detail` is display text and can describe failure. |
| `output_line` | `id`, `stream`, `line` | Build stdout or stderr. Long lines split at 64 KiB. Invalid UTF-8 uses replacement characters. |
| `finished` | `ok`, `result` or `error` | Last record. Successful `result` has the corresponding `--json` report shape. A failed `doctor` also includes its report. |

`sync`, `update`, `outdated`, and `build` can emit progress. A successful process exits 0. Errors carry `error.code`, `error.exit_code`, and display-only `error.message`. Codes are `config`, `drift`, `source`, `dependencies`, `adapter`, `git`, `io`, `runtime`, `plan_changed`, `doctor_failed`, and `post_commit`. A missing terminal record or exit status inconsistent with `ok` means the result is unknown. Refresh the snapshot before choosing another operation.

`add`, `sync`, `update`, and `version-apply` report `pending_builds`, the IDs of all active plugins awaiting builds after the operation. A dry run returns an empty array. The Manager compares the report with the previous list to offer new or changed builds.

The Manager requests a patch with `update-diff ID --from SHA --to SHA`. Both arguments must be full commit SHAs in the managed checkout. The result includes `id`, `from`, `to`, escaped text in `lines`, and binary change labels in `binary_files`. Binary labels come from the file statistics before the patch body. The response reports `truncated`, `captured_bytes`, `byte_limit`, and `line_limit`. The byte budget covers both the statistics and patch. Viewing a patch leaves the checked-out commits and lockfile unchanged.

`build [id,...] --plan` returns `target`, `force`, `entries`, `skipped`, and opaque `plan_hash`. `target` is `null` for all plugins or a sorted, comma-separated list of distinct IDs. Empty, invalid, or undeclared IDs reject the selection. Entries include `id`, `source`, `rev`, `cwd`, `data_dir`, `cmd`, `outputs`, and `requires_approval`.

Multi-step plans and build results also include `steps`, an array of complete shell commands in execution order. In those entries, `cmd` is a numbered display string. Read `steps` when present and each `cmd` otherwise. In `list`, the corresponding fields are `build_steps` and `build_cmd`.

Display every command in order before approving. Use the same target and force flag with `--yes --expect-plan HASH`. Event mode requires the hash with `--yes`. The CLI recomputes the plan under the process lock and rejects any mismatch before it starts a command. A new revision, changed command order, changed command, or changed declared outputs requires approval. Build scripts run with the user's privileges and can modify files outside the checkout.

A failed generation operation can include `rollback` with `status` equal to `restored` or `incomplete`, `files_restored`, `checkouts_restored`, and `errors`. The lock covers cooperating processes using the same data directory. Recovery applies to handled errors. Process termination, downloaded assets, build effects, and OS services are outside this guarantee. `remove` disables services after commit. `clean --lock` writes the pruned lock before deleting checkouts. A `post_commit` error includes `post_commit.failures` with `id`, `operation`, and `message`. Retry the failed cleanup separately. Never assume a failed exit implies unchanged configuration.
