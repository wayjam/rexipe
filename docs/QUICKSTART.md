# Quickstart

This walkthrough installs `rexipe`, adds your first plugin, binds its action, and opens the Manager.

## 1. Install rexipe

On macOS and Linux, install the [latest release](https://github.com/wayjam/rexipe/releases/latest):

```sh
curl -fsSL https://github.com/wayjam/rexipe/releases/latest/download/install.sh | sh
```

To review the installer first, download it from the [GitHub release](https://github.com/wayjam/rexipe/releases) and run `sh install.sh`. The installer writes `rexipe` to `~/.local/bin`, verifies `SHA256SUMS`, and prints a `PATH` hint when needed. Add that directory to `PATH` if it is not there already:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

Check the installation:

```sh
rexipe --version
```

On macOS you can also use Homebrew:

```sh
brew install wayjam/tap/rexipe
```

Nix installs are documented in [nix.md](nix.md):

```sh
nix profile add github:wayjam/rexipe
```

To install from a checkout instead:

```sh
cargo install --locked --path .
```

Shell and Homebrew installs need Git for remote plugins and `curl` for plugins that download release assets. The Nix package includes these tools.

## 2. Initialize Rex

Run:

```sh
rexipe init
```

`rexipe init` creates `~/.config/rex/plugins.toml` if it does not exist. It adds a marked loader block to `~/.config/rex/init.lua` and leaves the rest of that file in place. It then runs the first sync and writes the generated loader under `$XDG_DATA_HOME/rex/rexipe`.

If `~/.config/rex/init.lua` is a symlink or is read-only, `rexipe init` leaves it untouched. You can add the loader block yourself when you manage that file with another tool.

## 3. Add your first plugin

Use `rexipe add` to probe a repository and write its declaration:

```sh
rexipe add git:git@github.com:wayjam/rex-block-swither.git
```

`rex-block-swither` ships a `rexipe.toml`, so it is detected as a native plugin and added after the probe. For other layouts, `rexipe add` prints the proposed loading method and waits for `y`. The probe reads files only. It does not run plugin Lua or build commands.

The declaration is stored in `~/.config/rex/plugins.toml`:

```toml
schema = 1

[plugins.rex-block-swither]
source = "git:git@github.com:wayjam/rex-block-swither.git"
adapter = "native"
```

`rexipe add` syncs the plugin. If you edit the declaration later, apply the change with:

```sh
rexipe sync
```

`sync` updates `plugins.lock`, regenerates the Lua loader, and reloads Rex. If `rex config check` fails, `sync` restores the previous generation.

## 4. Bind the plugin action

`rex-block-swither` registers the `rex_block_switcher_open` action. Add a shortcut to `~/.config/rex/init.lua`:

```lua
rex.bind("ctrl+a>s", "rex_block_switcher_open")
```

Reload Rex so the new shortcut takes effect:

```sh
rexipe sync
```

Open the shortcut from Rex and use the block switcher.

## 5. Open the Manager

From a terminal:

```sh
rexipe
```

In Rex, open the command palette and run **Plugins: Open Manager**. You can also bind it:

```lua
rex.bind("ctrl+a>g", "rexipe_open")
```

Inside the Manager:

- Press `?` to show available actions.
- Press `/` to search.
- Press `q` to close.
- Use update and build reviews to inspect the changes. Approval requires scrolling to the bottom and pressing `y`.
- A read-only `plugins.toml` hides install and update actions.

## 6. Check the installation

Run the diagnostic command:

```sh
rexipe doctor
```

`doctor` checks the config, lockfile, checkouts, builds, and Rex integration. To see pending updates without changing files:

```sh
rexipe outdated
```

For a reproducible setup, keep `plugins.toml` and `plugins.lock` in a dotfiles repository and apply them with:

```sh
rexipe sync --locked
```

## Next steps

- Read the [specification](SPEC.md) for every declaration field and the loader contract.
- Read [Choose a loading method](../README.md#choose-a-loading-method) for `adapter` and `recipe` options.
- Try the [example plugins](../examples/README.md) with a temporary Rex configuration.
