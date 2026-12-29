# Rex plugin examples

Start with [hello-rex](hello-rex/). Its `rexipe.toml` declares a Lua entry, and [hello-rex.toml](hello-rex.toml) selects `adapter = "native"` and passes a custom greeting. The plugin registers the **Hello Rex** action.

The [runtime configuration](runtime.toml) loads [rex-utils](rex-utils/) and [rex-dashboard](rex-dashboard/). The dashboard calls the library, imports its `rex_utils.format` submodule, and loads with `rex-notify` absent. The **Dashboard: Status** action returns `[dashboard:plain] [runtime] Hello, Rex!` and the library version `0.1.0`.

## Try an example

Run these commands from the repository root with `rexipe` and `rex` on `PATH`. Set `example=runtime` to try the library and dashboard.

```sh
(
	set -eu
	example=hello-rex
	demo=$(mktemp -d)
	trap 'rm -rf "$demo"' EXIT

	rexipe --config "examples/$example.toml" --lockfile "$demo/plugins.lock" \
		--data-dir "$demo/data" sync --no-reload
	printf 'dofile([[%s/data/loader.lua]]).load()\n' "$demo" > "$demo/init.lua"
	rex --autostart=false config check "$demo/init.lua"
)
```

The configuration check reports the actions registered during loading. The example files use paths relative to the repository root. To use a plugin in your own configuration, copy its declaration and point `source` at the plugin directory with an absolute `path:`.
