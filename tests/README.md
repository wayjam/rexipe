# Test entry points

Run these commands from the repo root. Build `target/debug/rexipe` with `cargo build --locked` before running the scripts.

| Test | Command | Dependency |
| --- | --- | --- |
| Rust integration and unit tests | `cargo test --locked` | Rust, Git, and curl |
| Lua loader | `sh tests/lua/runtime.sh target/debug/rexipe lua` | Lua 5.1 |
| Smoke test | `sh tests/release/smoke.sh target/debug/rexipe [TARGET]` | Rust, Git, and standard shell tools |
| Rex compatibility | `sh tests/rex/check.sh target/debug/rexipe` | Rex `1.1.0-preview.4` (API 69), Python 3, and Git |
| Installer | `sh tests/release/installer.sh target/debug/rexipe VERSION TARGET` | Standard shell tools |

Pass the executable's version as `VERSION` and its release archive target as `TARGET`. For example, use `aarch64-apple-darwin` for an Apple Silicon build. Release CI checks the executable built for each target. Nix packaging runs the Lua loader check against its installed executable.

## Check Rex compatibility

The CI job uses the official pinned Rex archives for Apple Silicon and Linux x86_64. To run locally, put that version of `rex` on `PATH` and run `tests/rex/check.sh`. The runner prints the Rex version and stops on the first failing check. You can run one check directly when debugging:

```sh
sh tests/rex/examples.sh target/debug/rexipe
sh tests/lua/runtime.sh target/debug/rexipe rex
python3 tests/rex/manager_block.py target/debug/rexipe
python3 tests/rex/runtime_status.py target/debug/rexipe
```

The first two commands use `rex config check` with temporary configurations. The Python tests start and stop their own servers with explicit sockets and state directories. They cover Manager Block interactions and live loader status. macOS App command palette routing requires a separate App check.

## Place a new test

Use Rust tests for configuration, Git, CLI, transaction, and Manager behavior that Rust can observe. Use `tests/lua/runtime.sh` to check the generated loader and its fixtures. Use `tests/rex/` for checks that require a real Rex binary. `tests/rex/examples.sh` checks the recipes in [examples/](../examples/).
