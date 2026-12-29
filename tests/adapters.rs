mod support;

use rexipe::adapter::{AdapterError, AdapterRegistry};
use rexipe::commands::{cmd_build, cmd_list, cmd_sync, load_lockfile, RuntimePaths};
use rexipe::manifest_gen::render_manifest_lua;
use rexipe::model::config::UserPluginSpec;
use rexipe::model::ir::{AdapterKind, InitProtocol};
use rexipe::model::plugin_manifest::ServiceKind;
use rexipe::model::source::PluginId;
use rexipe::rex_api::{check_rex_api_constraint, parse_rex_api_revision};
use rexipe::service::{parse_launchctl_print_active, render_launchd_plist, render_systemd_unit};
use std::fs;
use std::path::{Path, PathBuf};
use support::{init_local_git_repo, run_git};
use tempfile::TempDir;

fn dummy_spec(source: &str, adapter: AdapterKind) -> UserPluginSpec {
    UserPluginSpec {
        source: source.parse().unwrap(),
        version: None,
        branch: None,
        adapter: Some(adapter),
        recipe: None,
        enabled: true,
        pin: false,
        dev: None,
        os: None,
        main: None,
        entry: None,
        init: None,
        config: None,
        build: None,
        build_outputs: None,
        deps: Vec::new(),
        opts: toml::Value::Table(toml::map::Map::new()),
    }
}

#[test]
fn adapter_registry_resolves_explicit_adapters_and_rejects_missing_selection() {
    let registry = AdapterRegistry::default();
    let data = TempDir::new().unwrap();
    let cfg_dir = TempDir::new().unwrap();

    let native_dir = TempDir::new().unwrap();
    fs::create_dir_all(native_dir.path().join("src")).unwrap();
    fs::write(native_dir.path().join("src/init.lua"), "return {}").unwrap();
    fs::write(
        native_dir.path().join("rexipe.toml"),
        "schema = 1\nname = \"demo\"\n[lua]\nentry = \"src/init.lua\"\npaths = [\"src\"]\n[requires]\nbins = [\"fzf\"]\n",
    )
    .unwrap();

    let res = registry
        .resolve(
            &PluginId::new("demo").unwrap(),
            &dummy_spec("path:./demo", AdapterKind::Native),
            native_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Native);
    assert_eq!(res.entry.as_deref(), Some("init"));
    assert_eq!(res.init, None);
    assert_eq!(res.required_bins, vec!["fzf"]);

    let amber_dir = TempDir::new().unwrap();
    fs::create_dir_all(amber_dir.path().join("rex/lua/my-mod")).unwrap();
    fs::create_dir_all(amber_dir.path().join("lua/fallback-mod")).unwrap();
    fs::write(
        amber_dir.path().join("rex/lua/my-mod/init.lua"),
        "return {}",
    )
    .unwrap();
    fs::write(
        amber_dir.path().join("lua/fallback-mod/init.lua"),
        "return {}",
    )
    .unwrap();

    let mut module_spec = dummy_spec("github:alice/my-mod", AdapterKind::LuaModule);
    module_spec.main = Some("my-mod".to_string());
    let amber_res = registry
        .resolve(
            &PluginId::new("my-mod").unwrap(),
            &module_spec,
            amber_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(amber_res.adapter, AdapterKind::LuaModule);
    assert_eq!(amber_res.lua_paths, vec![amber_dir.path().join("rex/lua")]);
    assert_eq!(amber_res.entry.as_deref(), Some("my-mod"));
    assert_eq!(amber_res.init, Some(InitProtocol::SetupOptionsContext));

    let raw_dir = TempDir::new().unwrap();
    fs::write(raw_dir.path().join("init.lua"), "return function() end").unwrap();
    let mut file_spec = dummy_spec("github:alice/raw-one", AdapterKind::LuaFile);
    file_spec.entry = Some("init.lua".to_string());
    let raw_res = registry
        .resolve(
            &PluginId::new("raw-one").unwrap(),
            &file_spec,
            raw_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(raw_res.adapter, AdapterKind::LuaFile);
    assert_eq!(raw_res.entry.as_deref(), Some("init.lua"));
    assert_eq!(raw_res.init, None);

    let script_dir = TempDir::new().unwrap();
    fs::create_dir_all(script_dir.path().join("bin")).unwrap();
    let script_res = registry
        .resolve(
            &PluginId::new("tool-only").unwrap(),
            &dummy_spec("github:alice/tool-only", AdapterKind::Script),
            script_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(script_res.adapter, AdapterKind::Script);
    assert!(script_res.entry.is_none());

    let err = registry
        .resolve(
            &PluginId::new("raw-one").unwrap(),
            &dummy_spec("github:alice/raw-one", AdapterKind::Native),
            raw_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap_err();
    assert!(matches!(err, AdapterError::Io { .. }));

    let mut missing = dummy_spec("github:alice/raw-one", AdapterKind::LuaFile);
    missing.adapter = None;
    missing.entry = Some("init.lua".to_string());
    let err = registry
        .resolve(
            &PluginId::new("raw-one").unwrap(),
            &missing,
            raw_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap_err();
    assert!(matches!(err, AdapterError::MissingAdapter { .. }));
}

#[test]
fn rex_api_revision_parsing_and_constraint_checks() {
    let output = "rex 1.1.0-preview.1\ncommit: abc\napi: revision 57 (supports 0 to 57)\n";
    assert_eq!(parse_rex_api_revision(output), Some(57));
    assert_eq!(parse_rex_api_revision("rex 1.0.0\n"), None);

    assert_eq!(check_rex_api_constraint(">=24", 57), Ok(true));
    assert_eq!(check_rex_api_constraint(">=58", 57), Ok(false));
    assert_eq!(check_rex_api_constraint(">=24, <60", 57), Ok(true));
    assert_eq!(check_rex_api_constraint(">=24, <57", 57), Ok(false));
    assert_eq!(check_rex_api_constraint("=57", 57), Ok(true));
    assert_eq!(check_rex_api_constraint("57", 57), Ok(true));
    assert!(check_rex_api_constraint(">=abc", 57).is_err());
    assert!(check_rex_api_constraint("", 57).is_err());
}

#[test]
fn native_blocks_resolve_binary_and_lua_and_gate_on_build() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "notes"
version = "0.1.0"

[build]
cmd = "mkdir -p bin && printf '#!/bin/sh\n' > bin/notes-block && chmod +x bin/notes-block"

[[blocks]]
name = "notes"
command = ["bin/notes-block", "--stdio"]
enabled = false

[blocks.env]
NOTES_MODE = "test"
"#,
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init"]);

    let lua_block_dir = TempDir::new().unwrap();
    fs::create_dir_all(lua_block_dir.path().join("blocks")).unwrap();
    fs::write(
        lua_block_dir.path().join("blocks/panel.lua"),
        "return function(ctx, opts) return {} end\n",
    )
    .unwrap();
    fs::write(
        lua_block_dir.path().join("rexipe.toml"),
        r#"
schema = 1
name = "panel"
version = "0.1.0"

[[blocks]]
name = "panel"
flavor = "com.demo.panel"
script = "blocks/panel.lua"
"#,
    )
    .unwrap();

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.notes]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.panel]\nsource = \"path:{}\"\nadapter = \"native\"\n",
            upstream.path().display(),
            lua_block_dir.path().display()
        ),
    )
    .unwrap();

    // Unbuilt binary block plugin must not be emitted in manifest.lua yet; Lua block is ready.
    cmd_sync(&paths, false, true).unwrap();
    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(!manifest_before.contains("kind = \"binary\""));
    assert!(manifest_before.contains("blocks = {"));
    assert!(manifest_before.contains("kind = \"lua\""));
    assert!(manifest_before.contains("flavor = \"com.demo.panel\""));
    assert!(manifest_before.contains("blocks/panel.lua"));

    cmd_build(&paths, Some("notes"), true, false, true).unwrap();
    let manifest_after = fs::read_to_string(paths.manifest_path()).unwrap();
    let expected_bin = paths.store_dir().join("notes/bin/notes-block");
    assert!(manifest_after.contains("kind = \"binary\""));
    assert!(manifest_after.contains(&expected_bin.to_string_lossy().into_owned()));
    assert!(manifest_after.contains("\"--stdio\""));
    assert!(manifest_after.contains("[\"NOTES_MODE\"] = \"test\""));
    assert!(manifest_after.contains("enabled = false,"));

    let listed = cmd_list(&paths).unwrap();
    let notes_item = listed.iter().find(|i| i.id == "notes").unwrap();
    assert_eq!(notes_item.blocks, vec!["notes"]);
    let panel_item = listed.iter().find(|i| i.id == "panel").unwrap();
    assert_eq!(panel_item.blocks, vec!["com.demo.panel"]);

    // Reject path traversal in binary block command[0].
    let bad = TempDir::new().unwrap();
    fs::write(
        bad.path().join("rexipe.toml"),
        "schema = 1\nname = \"bad\"\n[[blocks]]\nname = \"bad\"\ncommand = [\"../escape\"]\n",
    )
    .unwrap();
    let registry = AdapterRegistry::default();
    let err = registry.resolve(
        &PluginId::new("bad").unwrap(),
        &dummy_spec("path:/tmp/bad", AdapterKind::Native),
        bad.path(),
        work.path(),
        work.path(),
    );
    assert!(matches!(err, Err(AdapterError::ResolutionFailed { .. })));
}

#[test]
fn native_service_and_legacy_events_render_systemd_and_launchd_units() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("rexipe.toml"),
        r#"
schema = 1
name = "watcher"

[events]
entry = "events/main.lua"
"#,
    )
    .unwrap();

    let id = PluginId::new("watcher").unwrap();
    let registry = AdapterRegistry::default();
    let resolved = registry
        .resolve(
            &id,
            &dummy_spec("path:/tmp/watcher", AdapterKind::Native),
            dir.path(),
            Path::new("/tmp/data/watcher"),
            dir.path(),
        )
        .unwrap();
    let svc = resolved
        .service
        .as_ref()
        .expect("events should normalize to service");
    assert_eq!(svc.kind, ServiceKind::RexScript);
    assert_eq!(svc.command[0], "rex");
    assert_eq!(svc.command[1], "do");
    assert!(svc.command[2].ends_with("events/main.lua"));
    assert_eq!(svc.command[3], "--all");

    let unit = render_systemd_unit(
        &id,
        svc,
        Path::new("/tmp/data/watcher"),
        Some(Path::new("/run/current-system/sw/bin/rex")),
    );
    assert!(unit.contains("ExecStart=/run/current-system/sw/bin/rex do"));
    assert!(unit.contains("Environment=REXIPE_PLUGIN_ID=watcher"));
    assert!(unit.contains("Restart=on-failure"));

    let plist = render_launchd_plist(
        &id,
        svc,
        Path::new("/tmp/data/watcher"),
        Some(Path::new("/opt/rex/bin/rex")),
    );
    assert!(plist.contains("<string>dev.rexipe.service.watcher</string>"));
    assert!(plist.contains("<string>/opt/rex/bin/rex</string>"));
    assert!(plist.contains("<string>--all</string>"));

    // Explicit [service] kind = "process" resolves relative binary paths.
    let proc_dir = TempDir::new().unwrap();
    fs::write(
        proc_dir.path().join("rexipe.toml"),
        r#"
schema = 1
name = "daemon"

[service]
kind = "process"
command = ["bin/my-daemon", "--port", "8080"]
description = "My plugin daemon"
"#,
    )
    .unwrap();
    let daemon_id = PluginId::new("daemon").unwrap();
    let daemon = registry
        .resolve(
            &daemon_id,
            &dummy_spec("path:/tmp/daemon", AdapterKind::Native),
            proc_dir.path(),
            Path::new("/tmp/data/daemon"),
            proc_dir.path(),
        )
        .unwrap();
    let daemon_svc = daemon.service.unwrap();
    assert_eq!(daemon_svc.kind, ServiceKind::Process);
    assert_eq!(
        daemon_svc.command[0],
        proc_dir.path().join("bin/my-daemon").to_string_lossy()
    );
    assert_eq!(daemon_svc.description, "My plugin daemon");
}

#[test]
fn launchctl_active_parser_and_plist_path_inheritance() {
    assert!(parse_launchctl_print_active(
        "gui/501/dev.rexipe.service.x = {\n\tstate = running\n\tpid = 4210\n}\n"
    ));
    assert!(!parse_launchctl_print_active(
        "gui/501/dev.rexipe.service.x = {\n\tstate = not running\n\tlast exit code = 1\n}\n"
    ));
    assert!(!parse_launchctl_print_active(
        "gui/501/dev.rexipe.service.x = {\n\tstate = waiting\n}\n"
    ));

    let svc = rexipe::model::ir::ResolvedService {
        kind: ServiceKind::Process,
        command: vec!["node".to_string(), "daemon.js".to_string()],
        working_dir: PathBuf::from("/tmp/plugin"),
        env: std::collections::BTreeMap::new(),
        description: "node daemon".to_string(),
    };
    let plist = render_launchd_plist(
        &PluginId::new("node-svc").unwrap(),
        &svc,
        Path::new("/tmp/data/node-svc"),
        None,
    );
    assert!(plist.contains("<key>PATH</key>"));
}

#[test]
fn amber_module_tree_fallback_and_calibration() {
    let registry = AdapterRegistry::default();
    let data = TempDir::new().unwrap();
    let cfg_dir = TempDir::new().unwrap();

    // 1. rex/lua wins over lua and never falls back to lua/ when rex/lua exists.
    let rex_lua_dir = TempDir::new().unwrap();
    fs::create_dir_all(rex_lua_dir.path().join("rex/lua")).unwrap();
    fs::create_dir_all(rex_lua_dir.path().join("lua/only-in-lua")).unwrap();
    fs::write(
        rex_lua_dir.path().join("lua/only-in-lua/init.lua"),
        "return {}",
    )
    .unwrap();
    // rex/lua exists but is empty: Amber must NOT fall back to lua/.
    let mut explicit_amber = dummy_spec("github:alice/only-in-lua", AdapterKind::LuaModule);
    explicit_amber.main = Some("only-in-lua".to_string());
    assert!(matches!(
        registry.resolve(
            &PluginId::new("only-in-lua").unwrap(),
            &explicit_amber,
            rex_lua_dir.path(),
            data.path(),
            cfg_dir.path(),
        ),
        Err(AdapterError::ResolutionFailed {
            adapter: AdapterKind::LuaModule,
            ..
        })
    ));

    // When rex/lua has a module, auto-detection picks rex/lua.
    fs::write(
        rex_lua_dir.path().join("rex/lua/only-in-lua.lua"),
        "return {}",
    )
    .unwrap();
    let res = registry
        .resolve(
            &PluginId::new("only-in-lua").unwrap(),
            &{
                let mut spec = dummy_spec("github:alice/only-in-lua", AdapterKind::LuaModule);
                spec.main = Some("only-in-lua".to_string());
                spec
            },
            rex_lua_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::LuaModule);
    assert_eq!(res.lua_paths, vec![rex_lua_dir.path().join("rex/lua")]);
    assert_eq!(res.entry.as_deref(), Some("only-in-lua"));
    assert_eq!(res.name, "alice/only-in-lua");

    // 2. lua/ takes precedence over rex/ (like arrokh/rex-annotation).
    let lua_and_rex = TempDir::new().unwrap();
    fs::create_dir_all(lua_and_rex.path().join("lua/rex-annotation")).unwrap();
    fs::create_dir_all(lua_and_rex.path().join("rex")).unwrap();
    fs::write(
        lua_and_rex.path().join("lua/rex-annotation/init.lua"),
        "return {}",
    )
    .unwrap();
    fs::write(lua_and_rex.path().join("rex/annotate.lua"), "return {}").unwrap();
    let res = registry
        .resolve(
            &PluginId::new("rex-annotation").unwrap(),
            &{
                let mut spec = dummy_spec("github:arrokh/rex-annotation", AdapterKind::LuaModule);
                spec.main = Some("rex-annotation".to_string());
                spec
            },
            lua_and_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::LuaModule);
    assert_eq!(res.lua_paths, vec![lua_and_rex.path().join("lua")]);
    assert_eq!(res.entry.as_deref(), Some("rex-annotation"));
    assert_eq!(res.name, "arrokh/rex-annotation");

    // 3. Single-file rex/<main>.lua fallback when neither rex/lua nor lua exists.
    let single_rex = TempDir::new().unwrap();
    fs::create_dir_all(single_rex.path().join("rex")).unwrap();
    fs::write(single_rex.path().join("rex/my_single.lua"), "return {}").unwrap();
    let mut spec = dummy_spec("github:alice/my_single.rex", AdapterKind::LuaModule);
    spec.main = Some("my_single".to_string());
    let res = registry
        .resolve(
            &PluginId::new("custom-id").unwrap(),
            &spec,
            single_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::LuaModule);
    assert_eq!(res.lua_paths, vec![single_rex.path().join("rex")]);
    assert_eq!(res.entry.as_deref(), Some("my_single"));
    assert_eq!(res.name, "alice/my_single.rex");

    // A lua tree whose module name differs from the repository must not load an arbitrary file.
    let mismatched = TempDir::new().unwrap();
    fs::create_dir_all(mismatched.path().join("lua")).unwrap();
    fs::write(mismatched.path().join("lua/bridge.lua"), "return {}\n").unwrap();
    fs::write(mismatched.path().join("lua/init.lua"), "return { setup = function() end }\n").unwrap();
    let mismatch = registry.resolve(
        &PluginId::new("rex-ssh").unwrap(),
        &{
            let mut spec = dummy_spec("github:hellolib/rex-ssh", AdapterKind::LuaModule);
            spec.main = Some("rex-ssh".to_string());
            spec
        },
        mismatched.path(),
        data.path(),
        cfg_dir.path(),
    );
    assert!(matches!(
        mismatch,
        Err(AdapterError::ResolutionFailed {
            adapter: AdapterKind::LuaModule,
            ..
        })
    ));
    let mut explicit = dummy_spec("github:hellolib/rex-ssh", AdapterKind::LuaModule);
    explicit.main = Some("init".to_string());
    let explicit_res = registry
        .resolve(
            &PluginId::new("rex-ssh").unwrap(),
            &explicit,
            mismatched.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(explicit_res.entry.as_deref(), Some("init"));

    // Hyphenated repo/id resolves underscore-normalized Lua module (e.g. rex-status -> rex_status).
    let underscored = TempDir::new().unwrap();
    fs::create_dir_all(underscored.path().join("lua/rex_status")).unwrap();
    fs::write(
        underscored.path().join("lua/rex_status/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    let underscored_res = registry
        .resolve(
            &PluginId::new("rex-status").unwrap(),
            &{
                let mut spec = dummy_spec("github:andrew-bierman/rex-status", AdapterKind::LuaModule);
                spec.main = Some("rex_status".to_string());
                spec
            },
            underscored.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(underscored_res.adapter, AdapterKind::LuaModule);
    assert_eq!(underscored_res.entry.as_deref(), Some("rex_status"));

    // Dotted main module under rex/ also detects and resolves.
    let dotted_rex = TempDir::new().unwrap();
    fs::create_dir_all(dotted_rex.path().join("rex/pkg")).unwrap();
    fs::write(dotted_rex.path().join("rex/pkg/tool.lua"), "return {}").unwrap();
    spec.main = Some("pkg.tool".to_string());
    let res = registry
        .resolve(
            &PluginId::new("tool").unwrap(),
            &spec,
            dotted_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::LuaModule);
    assert_eq!(res.entry.as_deref(), Some("pkg.tool"));
    assert_eq!(res.module_prefixes, vec!["pkg"]);

    // File adapter loads the declared entry even when a rex/ tree is present.
    let raw_with_rex_assets = TempDir::new().unwrap();
    fs::write(raw_with_rex_assets.path().join("init.lua"), "return {}").unwrap();
    fs::create_dir_all(raw_with_rex_assets.path().join("rex")).unwrap();
    fs::write(raw_with_rex_assets.path().join("rex/README.md"), "docs").unwrap();
    let mut file_spec = dummy_spec("github:alice/raw-assets", AdapterKind::LuaFile);
    file_spec.entry = Some("init.lua".to_string());
    let res = registry
        .resolve(
            &PluginId::new("raw-assets").unwrap(),
            &file_spec,
            raw_with_rex_assets.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::LuaFile);
    assert_eq!(res.entry.as_deref(), Some("init.lua"));

    // Native adapter reads rexipe.toml even when rex/ also contains Lua.
    let native_with_rex = TempDir::new().unwrap();
    fs::create_dir_all(native_with_rex.path().join("rex")).unwrap();
    fs::write(native_with_rex.path().join("rex/foo.lua"), "return {}").unwrap();
    fs::write(
        native_with_rex.path().join("rexipe.toml"),
        "schema = 1\nname = \"native-first\"\n[lua]\nentry = \"rex/foo.lua\"\npaths = [\"rex\"]\n",
    )
    .unwrap();
    let res = registry
        .resolve(
            &PluginId::new("native-first").unwrap(),
            &dummy_spec("github:alice/native-first", AdapterKind::Native),
            native_with_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Native);
    assert_eq!(res.entry.as_deref(), Some("foo"));
}

#[test]
fn amber_subdir_context_and_same_name_tag_branch_migration_via_exact_commit() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());

    // Monorepo layout: subdir plugin using single-file rex/<main>.lua
    fs::create_dir_all(upstream.path().join("panes/roadmap/rex")).unwrap();
    fs::write(
        upstream.path().join("panes/roadmap/rex/agent_roadmap.lua"),
        "local M = {}\nfunction M.setup(opts, ctx)\n  M.tag = 'v1'\n  M.opts = opts\n  M.ctx = ctx\nend\nreturn M\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "initial tag commit"]);
    let tag_commit = rexipe::git::GitRunner::rev_parse_head(upstream.path()).unwrap();
    run_git(upstream.path(), &["tag", "release"]);

    // Create a branch with the SAME name ("release") pointing to a newer commit.
    run_git(upstream.path(), &["switch", "-c", "release"]);
    fs::write(
        upstream.path().join("panes/roadmap/rex/agent_roadmap.lua"),
        "local M = {}\nfunction M.setup(opts, ctx)\n  M.tag = 'branch'\n  M.opts = opts\n  M.ctx = ctx\nend\nreturn M\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "branch release commit"]);
    let branch_commit = rexipe::git::GitRunner::rev_parse_head(upstream.path()).unwrap();
    assert_ne!(tag_commit, branch_commit);
    run_git(upstream.path(), &["switch", "main"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };

    // 1. Migrating from Amber when tag and branch share the name "release":
    // pinning the exact locked commit from amber-lock.json checks out the exact tag commit.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[settings]\nauto_reload = false\nui_actions = false\n[plugins.roadmap]\nsource = \"git:{}@panes/roadmap\"\nadapter = \"lua-module\"\nversion = \"{tag_commit}\"\nmain = \"agent_roadmap\"\nopts = {{ title = \"Roadmap\" }}\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let lock = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    let entry = lock.find(&PluginId::new("roadmap").unwrap()).unwrap();
    assert_eq!(entry.rev, tag_commit);
    assert_eq!(entry.subdir, "panes/roadmap");
    assert_eq!(entry.adapter, AdapterKind::LuaModule);

    let checkout_dir = paths.store_dir().join("roadmap");
    let module_dir = checkout_dir.join("panes/roadmap");
    assert_eq!(
        rexipe::git::GitRunner::rev_parse_head(&checkout_dir).unwrap(),
        tag_commit
    );

    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains(&format!("commit = \"{tag_commit}\"")));
    assert!(manifest.contains(&format!("checkout_dir = \"{}\"", checkout_dir.display())));
    assert!(manifest.contains(&format!("module_dir = \"{}\"", module_dir.display())));
    assert!(manifest.contains("entry = \"agent_roadmap\""));
    assert!(manifest.contains(&format!(
        "lua_paths = {{ \"{}\" }}",
        module_dir.join("rex").display()
    )));

    // Locked sync stays reproducible at that exact commit.
    cmd_sync(&paths, true, true).unwrap();

    // 2. Contrast: switching to version = "release" in rexipe resolves origin/release (branch_commit),
    // confirming why migration instructions require exact commit pinning first.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[settings]\nauto_reload = false\nui_actions = false\n[plugins.roadmap]\nsource = \"git:{}@panes/roadmap\"\nadapter = \"lua-module\"\nversion = \"release\"\nmain = \"agent_roadmap\"\nopts = {{ title = \"Roadmap\" }}\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    assert_eq!(
        rexipe::git::GitRunner::rev_parse_head(&checkout_dir).unwrap(),
        branch_commit
    );
    let manifest_branch = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest_branch.contains(&format!("commit = \"{branch_commit}\"")));
}

#[test]
fn manifest_lua_rendering_is_deterministic_and_escapes_correctly() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("init.lua"), "return {}").unwrap();

    let mut spec = dummy_spec("path:./p", AdapterKind::LuaFile);
    spec.entry = Some("init.lua".to_string());
    let mut table = toml::map::Map::new();
    table.insert("end".to_string(), toml::Value::Boolean(true));
    table.insert(
        "quote".to_string(),
        toml::Value::String("a\"b\\c\nd".to_string()),
    );
    table.insert("ratio".to_string(), toml::Value::Integer(70));
    spec.opts = toml::Value::Table(table);

    let registry = AdapterRegistry::default();
    let resolved = registry
        .resolve(
            &PluginId::new("p").unwrap(),
            &spec,
            dir.path(),
            dir.path(),
            dir.path(),
        )
        .unwrap();

    let lua1 = render_manifest_lua(std::slice::from_ref(&resolved));
    let lua2 = render_manifest_lua(&[resolved]);
    assert_eq!(lua1, lua2);
    assert!(lua1.contains("[\"end\"] = true,"));
    assert!(lua1.contains("quote = \"a\\\"b\\\\c\\nd\","));
    assert!(lua1.contains("ratio = 70,"));
    assert!(lua1.contains("adapter = \"lua-file\""));
    assert!(lua1.contains("entry = \"init.lua\""));
}

#[test]
fn explicit_loading_rejects_ambiguous_or_incomplete_declarations() {
    let missing = rexipe::model::config::UserConfig::parse_toml(
        "schema = 1\n[plugins.demo]\nsource = \"github:alice/demo\"\n",
    )
    .unwrap_err();
    assert!(missing.contains("exactly one of adapter or recipe"));

    let both = rexipe::model::config::UserConfig::parse_toml(
        "schema = 1\n[plugins.demo]\nsource = \"github:alice/demo\"\nadapter = \"native\"\nrecipe = \"builtin:germsvel/rex-reviewer\"\n",
    )
    .unwrap_err();
    assert!(both.contains("mutually exclusive"));

    let module = rexipe::model::config::UserConfig::parse_toml(
        "schema = 1\n[plugins.demo]\nsource = \"github:alice/demo\"\nadapter = \"lua-module\"\n",
    )
    .unwrap_err();
    assert!(module.contains("requires main"));

    let file = rexipe::model::config::UserConfig::parse_toml(
        "schema = 1\n[plugins.demo]\nsource = \"github:alice/demo\"\nadapter = \"lua-file\"\nentry = \"../init.lua\"\n",
    )
    .unwrap_err();
    assert!(file.contains("relative .lua path"));

    let dep = rexipe::model::plugin_manifest::NativePluginManifest::parse_toml(
        "schema = 1\nname = \"demo\"\n[dependencies.child]\nsource = \"github:alice/child\"\n",
    )
    .unwrap_err();
    assert!(dep.to_string().contains("exactly one of adapter or recipe"));
}

#[test]
fn recipe_loads_builtin_manifest_and_records_hash() {
    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("rexipe.toml"),
        "schema = 1\nname = \"ignored\"\n[lua]\nentry = \"ignored.lua\"\n",
    )
    .unwrap();
    let mut spec = dummy_spec("github:germsvel/rex-reviewer", AdapterKind::Native);
    spec.adapter = None;
    spec.recipe = Some("builtin:germsvel/rex-reviewer".to_string());

    let resolved = AdapterRegistry::default()
        .resolve(
            &PluginId::new("rex-reviewer").unwrap(),
            &spec,
            root.path(),
            root.path(),
            root.path(),
        )
        .unwrap();
    assert_eq!(resolved.adapter, AdapterKind::Native);
    assert_eq!(resolved.entry.as_deref(), Some("rex_reviewer"));
    assert_eq!(resolved.init, Some(InitProtocol::SetupOptions));
    let hash = resolved.recipe_hash.as_ref().expect("recipe hash");
    assert!(hash.starts_with("sha256:"));
    assert_eq!(hash.len(), "sha256:".len() + 64);

    let lua = render_manifest_lua(&[resolved]);
    assert!(lua.contains("init = \"setup-options\""));
    assert!(!lua.contains("recipe_hash"));
}

#[test]
fn native_reads_rexipe_toml_and_ignores_rex_plugin_toml() {
    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("rex-plugin.toml"),
        "schema = 1\nname = \"legacy\"\n",
    )
    .unwrap();
    let err = AdapterRegistry::default()
        .resolve(
            &PluginId::new("legacy").unwrap(),
            &dummy_spec("path:./legacy", AdapterKind::Native),
            root.path(),
            root.path(),
            root.path(),
        )
        .unwrap_err();
    assert!(matches!(err, AdapterError::Io { .. }));
}

#[test]
fn package_adapter_requires_plugins_id_and_file_adapter_keeps_relative_entry() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("init.lua"), "return { setup = function() end }").unwrap();
    let package = AdapterRegistry::default()
        .resolve(
            &PluginId::new("pack").unwrap(),
            &dummy_spec("path:./pack", AdapterKind::RootInit),
            root.path(),
            root.path(),
            root.path(),
        )
        .unwrap();
    assert_eq!(package.entry.as_deref(), Some("plugins.pack"));
    assert_eq!(package.init, Some(InitProtocol::SetupOptions));
    assert!(package.lua_paths.is_empty());

    let mut file = dummy_spec("path:./pack", AdapterKind::LuaFile);
    file.entry = Some("init.lua".to_string());
    file.init = Some(InitProtocol::Factory);
    let resolved = AdapterRegistry::default()
        .resolve(
            &PluginId::new("pack").unwrap(),
            &file,
            root.path(),
            root.path(),
            root.path(),
        )
        .unwrap();
    assert_eq!(resolved.entry.as_deref(), Some("init.lua"));
    assert_eq!(resolved.init, Some(InitProtocol::Factory));
    let lua = render_manifest_lua(&[resolved]);
    assert!(lua.contains("init = \"factory\""));
}
