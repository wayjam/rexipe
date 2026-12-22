# rexipe v1 specification

This document defines the four data contracts and CLI guarantees implemented in `rexipe`.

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

[plugins.<id>]
source = "github:<owner>/<repo>[@<subdir>]"
version = "^1.0.0"
adapter = "auto"
enabled = true
pin = false
dev = false # or true (uses dev_dir/<id>) or "/abs/or/tilde/path"
os = ["macos", "linux"]
main = "optional_module"
config = "hooks/optional.lua"
build = "optional shell override"
deps = ["base-plugin"]
opts = {}
```

Validation rules:
- `<id>` must start with ASCII lowercase alphanumeric and contain only `[a-z0-9._-]`.
- `source` accepts `github:<owner>/<repo>[@<subdir>]`, `git:<url>[@<subdir>]`, or `path:<dir>`.
- `@<subdir>` rejects `..`, absolute paths, and empty segments.
- `path:` sources never enter `plugins.lock` and never execute `build`.

## 2. Lockfile (`plugins.lock`)

```toml
schema = 1

[[plugin]]
id = "smart-splits"
source = "github:rawnly/smart-splits-backend-rex"
subdir = ""
adapter = "amber"
resolved_version = "0.2.4"
rev = "a1b2c3d4e5f6789012345678901234567890abcd"
tree_hash = "sha256:..."
build_cmd_hash = ""
built_rev = ""

[plugin.release_assets]
"linux-x86_64" = "sha256:..."
```

Invariants:
- `tree_hash` hashes sorted Git-tracked relative paths and file contents (via `git ls-files -z`), so untracked or gitignored build artifacts such as `node_modules/` created by `build = "npm ci"` do not trigger drift under `--locked`.
- `build_cmd_hash` hashes the trimmed build command string with SHA-256.
- `release_assets` records normalized `sha256:<hex>` digests declared in `rex-plugin.toml`; `--locked` sync and `doctor` flag drift if manifest asset hashes diverge from the lockfile.
- A plugin with a build command is ready only when `built_rev == rev` and `build_cmd_hash` matches the current command hash.
- Unbuilt plugins are omitted from `manifest.lua` until `rexipe build --yes` succeeds.

## 3. Native plugin manifest (`rex-plugin.toml`)

```toml
schema = 1
name = "hello-rex"
version = "0.1.0"
rex_api = ">=24"

[lua]
entry = "src/hello_rex/init.lua"
paths = ["src"]

[events]
entry = "events/main.lua"

[requires]
bins = ["fzf", "jq"]
plugins = ["base-plugin"]

[build]
cmd = "make release"

[block_plugin]
name = "my-block"
command = ["bin/my-block", "--stdio"]
enabled = true

[block_plugin.env]
EXAMPLE = "1"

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

Native Lua modules return a table `M` with `M.setup(ctx, opts)` and optional `M.teardown(ctx)`. The `ctx` table provides `id`, `adapter`, `dir`, `plugin_dir`, `data_dir`, `bin_dir`, and `rex`. User `config` hooks are invoked via `loadfile` with `(ctx, opts, mod)` (if the file returns a function, that function is also called with `(ctx, opts, mod)`).

- `rex_api` constraints (for example `>=24` or `>=24, <60`) are checked against `api: revision N` from `rex version` during `sync`, `update`, and `doctor`.
- `[block_plugin]` resolves relative or `$BIN_DIR/` / `$DATA_DIR/` paths against the plugin root or data dir and registers `rex.plugin{ name, command, env, enabled }` inside `loader.lua` once built.
- `[release.assets."<os>-<arch>"]` downloads `https://` or `file://` binaries, verifies SHA-256 before moving into place, and marks them executable.
- `[dependencies.<id>]` resolves transitive Git dependencies across sync/update/build waves, rejects conflicting source URLs or incompatible version constraints, locks them, and orders them before dependents in `manifest.lua`.
- `[service]` (and legacy `[events]`) are opt-in and never start automatically; use `rexipe service enable/disable/status/run <id>`.

## 4. Runtime loader (`manifest.lua`, `loader.lua`, and `ui.lua`)

`rexipe` acquires an exclusive process lock (`<data_dir>/.lock`) for mutating operations and writes files atomically using unique `fsync`'d temporary files. After a successful `sync`, `update`, or `build` that writes the manifest, `<data_dir>/previous/` holds the previous generation for `rexipe rollback`. If `rex config check` or an earlier step fails, rexipe restores any config files edited by `add`/`remove`/`enable`/`disable`/`pin`/`unpin`, the previous manifest, any lockfile it changed, and Git revisions it switched during the operation. If recovery fails, rexipe reports both errors. Rollback does not undo external build script side effects.

`manifest.lua` includes a `runtime` table with `rexipe_bin`, `config_path`, `lockfile_path`, `data_dir`, `config_readonly`, `ui_actions`, and `strict`.

`loader.lua` and `ui.lua` guarantee:
- Pure Lua 5.1 compatibility.
- `script_dir()` handles both `@<path>` and Rex Lua VM paths without a leading `@`.
- Loaded plugin state persists in `_G.__rexipe_loaded_plugins` across `dofile` reloads so `M.teardown()` runs on `rex config reload`.
- `package.loaded` entries matching `module_prefixes` are cleared before `require`, `package.path` entries added by `loader.lua` are removed on `teardown()` before reloading, and `raw` plugins with root `init.lua` are loaded via `loadfile` to avoid global `"init"` module collisions.
- Each plugin `ctx` provides both `dir` (for Amber compatibility) and `plugin_dir`.
- Each plugin load and `config_file` hook runs inside `pcall`; when `runtime.strict` is `false` (default), failures log via `rex.log("error", ...)` without breaking the rest of `init.lua`. When `runtime.strict` is `true` or `pm.load(path, { strict = true })` is called, failures raise errors so `rex config check` and `rex config reload` report them.
- When `runtime.ui_actions` is enabled and `rex.action` is available, `ui.lua` registers Command Palette actions (`rexipe_manage`, `rexipe_sync`, `rexipe_doctor`, `rexipe_build`, plus `rexipe_add`, `rexipe_update`, `rexipe_remove` when `config_readonly` is false), invoking `rex.ui.pick` / `rex.ui.input` directly outside `pcall` and launching long-running commands in `rex.session.new_layer`.

## 5. Exit codes

- `0`: success.
- `1`: runtime, Git, adapter, or I/O error.
- `2`: CLI argument parsing error (handled by `clap`).
- `3`: config validation error, lockfile drift, missing lock entry under `--locked`, unapproved build command, or failing `doctor` check.
