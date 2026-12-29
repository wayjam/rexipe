mod support;

use rexipe::commands::{
    cmd_build, cmd_clean, cmd_doctor, cmd_init, cmd_list, cmd_outdated, cmd_remove,
    cmd_set_plugin_flag, cmd_sync, cmd_sync_with_options, cmd_update, load_lockfile,
    load_user_config, InitLuaStatus, PluginBoolField, RuntimePaths,
};
use rexipe::deps::{sort_resolved_plugins, DepsError};
use rexipe::error::RexipeError;
use rexipe::git::compute_build_cmd_hash;
use rexipe::manifest_gen::render_manifest_lua;
use rexipe::model::ir::{AdapterKind, ResolvedPlugin};
use rexipe::model::lockfile::{LockedPlugin, Lockfile};
use rexipe::model::source::PluginId;
use rexipe::release::{current_platform_key, sha256_file};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use support::{init_local_git_repo, run_git};
use tempfile::TempDir;

fn dummy_resolved(id: &str, deps: &[&str]) -> ResolvedPlugin {
    ResolvedPlugin {
        id: PluginId::new(id).unwrap(),
        name: id.to_string(),
        adapter: AdapterKind::LuaFile,
        init: None,
        recipe_hash: None,
        lua_paths: vec![PathBuf::from(format!("/tmp/{id}"))],
        entry: Some(id.to_string()),
        module_prefixes: vec![id.to_string()],
        opts: toml::Value::Table(toml::map::Map::new()),
        config_file: None,
        checkout_dir: PathBuf::from(format!("/tmp/{id}")),
        plugin_dir: PathBuf::from(format!("/tmp/{id}")),
        data_dir: PathBuf::from(format!("/tmp/data/{id}")),
        commit: None,
        event_script: None,
        rex_api: None,
        blocks: Vec::new(),
        service: None,
        release_asset: None,
        release_asset_hashes: std::collections::BTreeMap::new(),
        optional: Vec::new(),
        version: None,
        transitive_deps: std::collections::BTreeMap::new(),
        build_steps: Vec::new(),
        build_outputs: Vec::new(),
        required_bins: Vec::new(),
        deps: deps.iter().map(|d| PluginId::new(*d).unwrap()).collect(),
        ready: true,
    }
}

#[test]
fn e2e_build_safety_gate_and_manifest_readiness() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/builder")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"builder\"\n[lua]\nentry = \"src/builder/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"touch \\\"$REXIPE_DATA_DIR/built.marker\\\"\"\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/builder/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init builder"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.builder]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path,
        lockfile_path: lock_path,
        data_dir,
    };

    cmd_sync(&paths, false, true).unwrap();
    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(!manifest_before.contains("id = \"builder\""));
    assert!(manifest_before.contains("[\"builder\"] = \"pending_build\""));

    // Build without --yes is blocked with exit code 3
    let err = cmd_build(&paths, None, false, false, true).unwrap_err();
    assert!(matches!(err, RexipeError::Drift(_)));
    assert_eq!(err.exit_code(), 3);

    // Build with --yes runs and marks plugin ready in manifest.lua
    let report = cmd_build(&paths, None, true, false, true).unwrap();
    assert_eq!(report.built.len(), 1);
    let marker = paths
        .plugin_data_dir(&PluginId::new("builder").unwrap())
        .join("built.marker");
    assert!(marker.is_file());
    let manifest_after = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest_after.contains("id = \"builder\""));

    // Second build is idempotent and skips already-built commit
    let report2 = cmd_build(&paths, None, true, false, true).unwrap();
    assert!(report2.built.is_empty());
    assert_eq!(report2.skipped, vec!["builder"]);
}

#[test]
fn deps_topological_sort_orders_diamond_graph_deterministically() {
    let plugins = vec![
        dummy_resolved("app", &["ui", "net"]),
        dummy_resolved("ui", &["core"]),
        dummy_resolved("net", &["core"]),
        dummy_resolved("core", &[]),
    ];

    let sorted = sort_resolved_plugins(plugins, &BTreeSet::new()).unwrap();
    let order: Vec<&str> = sorted.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(order, vec!["core", "net", "ui", "app"]);

    let lua = render_manifest_lua(&sorted);
    let pos_core = lua.find("id = \"core\"").unwrap();
    let pos_net = lua.find("id = \"net\"").unwrap();
    let pos_ui = lua.find("id = \"ui\"").unwrap();
    let pos_app = lua.find("id = \"app\"").unwrap();
    assert!(pos_core < pos_net);
    assert!(pos_net < pos_ui);
    assert!(pos_ui < pos_app);
}

#[test]
fn deps_detects_cycles_and_self_dependency() {
    let cyclic = vec![
        dummy_resolved("a", &["b"]),
        dummy_resolved("b", &["c"]),
        dummy_resolved("c", &["a"]),
    ];

    let err = sort_resolved_plugins(cyclic, &BTreeSet::new()).unwrap_err();
    match &err {
        DepsError::CycleDetected { cycle } => {
            assert_eq!(cycle.first(), cycle.last());
            assert_eq!(cycle.len(), 4);
        }
        other => panic!("expected CycleDetected, got {other:?}"),
    }
    assert_eq!(RexipeError::from(err).exit_code(), 3);

    let self_dep = vec![dummy_resolved("solo", &["solo"])];
    let self_err = sort_resolved_plugins(self_dep, &BTreeSet::new()).unwrap_err();
    assert_eq!(
        self_err,
        DepsError::CycleDetected {
            cycle: vec![
                PluginId::new("solo").unwrap(),
                PluginId::new("solo").unwrap(),
            ],
        }
    );
    assert_eq!(RexipeError::from(self_err).exit_code(), 3);
}

#[test]
fn optional_edges_only_order_present_plugins_and_report_cycles() {
    let mut app = dummy_resolved("app", &[]);
    let helper = PluginId::new("helper").unwrap();
    app.optional.push(helper.clone());
    let disabled = BTreeSet::from([helper]);
    let sorted = sort_resolved_plugins(vec![app.clone()], &disabled).unwrap();
    assert_eq!(sorted[0].id, app.id);
    let cycle = sort_resolved_plugins(
        vec![app, dummy_resolved("helper", &["app"])],
        &BTreeSet::new(),
    );
    assert!(matches!(cycle, Err(DepsError::CycleDetected { .. })));
}

#[test]
fn deps_distinguishes_missing_and_disabled_dependencies() {
    let missing_err =
        sort_resolved_plugins(vec![dummy_resolved("app", &["ghost"])], &BTreeSet::new())
            .unwrap_err();
    assert_eq!(
        missing_err,
        DepsError::MissingDependency {
            plugin: PluginId::new("app").unwrap(),
            dependency: PluginId::new("ghost").unwrap(),
        }
    );
    assert_eq!(RexipeError::from(missing_err).exit_code(), 3);

    let mut disabled = BTreeSet::new();
    disabled.insert(PluginId::new("off").unwrap());
    let disabled_err =
        sort_resolved_plugins(vec![dummy_resolved("app", &["off"])], &disabled).unwrap_err();
    assert_eq!(
        disabled_err,
        DepsError::DisabledDependency {
            plugin: PluginId::new("app").unwrap(),
            dependency: PluginId::new("off").unwrap(),
        }
    );
    assert_eq!(RexipeError::from(disabled_err).exit_code(), 3);
}

#[test]
fn e2e_sync_merges_manifest_and_user_deps_into_manifest_load_order() {
    let work = TempDir::new().unwrap();

    let base_dir = work.path().join("z-base");
    fs::create_dir_all(&base_dir).unwrap();
    fs::write(base_dir.join("init.lua"), "return {}\n").unwrap();

    let middle_dir = work.path().join("m-middle");
    fs::create_dir_all(&middle_dir).unwrap();
    fs::write(middle_dir.join("init.lua"), "return {}\n").unwrap();

    let consumer_dir = work.path().join("a-consumer");
    fs::create_dir_all(consumer_dir.join("src")).unwrap();
    fs::write(consumer_dir.join("src/init.lua"), "return {}\n").unwrap();
    fs::write(
        consumer_dir.join("rexipe.toml"),
        "schema = 1\nname = \"a-consumer\"\n[lua]\nentry = \"src/init.lua\"\npaths = [\"src\"]\n[requires]\nplugins = [\"z-base\"]\n",
    )
    .unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n\
             [plugins.a-consumer]\n\
             source = \"path:{}\"\n\
             adapter = \"native\"\n\
             deps = [\"m-middle\"]\n\
             [plugins.m-middle]\n\
             source = \"path:{}\"\n\
             adapter = \"lua-file\"\n\
             entry = \"init.lua\"\n\
             deps = [\"z-base\"]\n\
             [plugins.z-base]\n\
             source = \"path:{}\"\n\
             adapter = \"lua-file\"\n\
             entry = \"init.lua\"\n",
            consumer_dir.display(),
            middle_dir.display(),
            base_dir.display(),
        ),
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path,
        lockfile_path: lock_path,
        data_dir,
    };

    cmd_sync(&paths, false, true).unwrap();
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();

    let pos_base = manifest.find("id = \"z-base\"").unwrap();
    let pos_middle = manifest.find("id = \"m-middle\"").unwrap();
    let pos_consumer = manifest.find("id = \"a-consumer\"").unwrap();
    assert!(pos_base < pos_middle);
    assert!(pos_middle < pos_consumer);
}

#[test]
fn sync_emits_ui_lua_and_runtime_meta_with_readonly_detection() {
    let work = TempDir::new().unwrap();
    let plugin_dir = work.path().join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("init.lua"), "return {}\n").unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[settings]\nui_actions = false\n[plugins.demo]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            plugin_dir.display()
        ),
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: data_dir.clone(),
    };

    cmd_sync(&paths, false, true).unwrap();
    assert!(paths.ui_path().is_file());
    let ui_src = fs::read_to_string(paths.ui_path()).unwrap();
    assert!(ui_src.contains("name = \"rexipe_open\""));
    assert!(ui_src.contains("com.rexipe.manager"));

    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains("runtime = {"));
    assert!(manifest.contains("rexipe_bin ="));
    assert!(manifest.contains("ui_actions = false,"));
    assert!(manifest.contains("strict = false,"));
    assert!(manifest.contains("config_readonly = false,"));

    #[cfg(unix)]
    {
        let target_cfg = work.path().join("nix-store-plugins.toml");
        fs::write(
            &target_cfg,
            format!(
                "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
                plugin_dir.display()
            ),
        )
        .unwrap();
        let link_cfg = work.path().join("linked-plugins.toml");
        std::os::unix::fs::symlink(&target_cfg, &link_cfg).unwrap();

        let linked_paths = RuntimePaths {
            config_path: link_cfg,
            lockfile_path: lock_path,
            data_dir,
        };
        cmd_sync(&linked_paths, false, true).unwrap();
        let linked_manifest = fs::read_to_string(linked_paths.manifest_path()).unwrap();
        assert!(linked_manifest.contains("ui_actions = true,"));
        assert!(linked_manifest.contains("config_readonly = true,"));
    }
}

#[test]
fn cmd_list_returns_enriched_ui_metadata_for_picker() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/app")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[requires]\nplugins = [\"base\"]\n[build]\ncmd = \"echo build\"\n[service]\ncommand = [\"echo\", \"serve\"]\n",
    )
    .unwrap();
    fs::write(upstream.path().join("src/app/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1.0.0"]);
    run_git(upstream.path(), &["tag", "v1.0.0"]);

    let work = TempDir::new().unwrap();
    let base_dir = work.path().join("base");
    fs::create_dir_all(&base_dir).unwrap();
    fs::write(base_dir.join("init.lua"), "return {}\n").unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.base]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^1.0.0\"\n",
            base_dir.display(),
            upstream.path().display()
        ),
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path,
        lockfile_path: lock_path,
        data_dir,
    };

    cmd_sync(&paths, false, true).unwrap();
    let items = cmd_list(&paths).unwrap();
    let app = items.iter().find(|i| i.id == "app").unwrap();
    assert!(app.installed);
    assert!(app.needs_build);
    assert_eq!(app.build_cmd.as_deref(), Some("echo build"));
    assert!(app.has_service);
    assert_eq!(app.adapter.as_deref(), Some("native"));
    let base = items.iter().find(|i| i.id == "base").unwrap();
    assert!(!base.has_service);
    assert_eq!(base.build_cmd, None);
    assert_eq!(app.locked_version.as_deref(), Some("1.0.0"));
    assert!(app.locked_rev.is_some());
    assert_eq!(app.deps, vec!["base"]);
    assert!(app.plugin_dir.is_dir());
}

#[test]
fn strict_setting_emits_true_in_manifest_runtime() {
    let work = TempDir::new().unwrap();
    let plugin_dir = work.path().join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("init.lua"), "return {}\n").unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[settings]\nstrict = true\n[plugins.demo]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            plugin_dir.display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains("strict = true,"));
}

#[test]
fn build_override_gitignored_artifacts_do_not_drift_locked_sync() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join(".gitignore"), "node_modules/\n").unwrap();
    fs::create_dir_all(upstream.path().join("lua/node-plugin")).unwrap();
    fs::write(
        upstream.path().join("lua/node-plugin/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("package.json"),
        "{\"name\":\"node-plugin\",\"dependencies\":{\"sharp\":\"^0.34.5\"}}\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };

    // First without build override: doctor flags missing node_modules.
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.node-plugin]\nsource = \"git:{}\"\nadapter = \"lua-module\"\nmain = \"node-plugin\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let doc_before = cmd_doctor(&paths).unwrap();
    assert!(doc_before
        .issues
        .iter()
        .any(|i| i.contains("package.json dependencies without node_modules")));

    // Add build override creating gitignored node_modules/.
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.node-plugin]\nsource = \"git:{}\"\nadapter = \"lua-module\"\nmain = \"node-plugin\"\nbuild = \"mkdir -p node_modules && touch node_modules/.ok\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let doc_pending = cmd_doctor(&paths).unwrap();
    assert!(doc_pending
        .issues
        .iter()
        .any(|i| i.contains("requires build: run 'rexipe build node-plugin --yes'")));

    let build_report = cmd_build(&paths, Some("node-plugin"), true, false, true).unwrap();
    assert_eq!(build_report.built.len(), 1);

    // Untracked/gitignored build output must NOT cause locked sync drift.
    cmd_sync(&paths, true, true).unwrap();
    let doc_after = cmd_doctor(&paths).unwrap();
    assert!(!doc_after.issues.iter().any(|i| i.contains("node-plugin")));

    // Modifying a tracked file MUST still fail locked sync.
    let checkout_init = paths
        .store_dir()
        .join("node-plugin/lua/node-plugin/init.lua");
    fs::write(&checkout_init, "return { tampered = true }\n").unwrap();
    assert!(matches!(
        cmd_sync(&paths, true, true),
        Err(RexipeError::Drift(msg)) if msg.contains("tree_hash mismatch")
    ));
}

#[test]
fn init_is_idempotent_and_respects_readonly_init_lua() {
    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };

    let first = cmd_init(&paths, false).unwrap();
    assert!(first.config_created);
    assert_eq!(first.init_lua_status, InitLuaStatus::Created);
    assert!(first.synced);
    assert!(paths.config_path.is_file());
    assert!(first.init_lua_path.is_file());
    assert!(paths.loader_path().is_file());
    let init_content = fs::read_to_string(&first.init_lua_path).unwrap();
    assert!(init_content.contains("-- >>> rexipe >>>"));
    assert!(init_content.contains("pm.load()"));

    let second = cmd_init(&paths, false).unwrap();
    assert!(!second.config_created);
    assert_eq!(second.init_lua_status, InitLuaStatus::AlreadyConfigured);
    assert_eq!(
        fs::read_to_string(&first.init_lua_path).unwrap(),
        init_content
    );

    // Appending to existing init.lua without rexipe snippet preserves existing code.
    let work2 = TempDir::new().unwrap();
    let paths2 = RuntimePaths {
        config_path: work2.path().join("plugins.toml"),
        lockfile_path: work2.path().join("plugins.lock"),
        data_dir: work2.path().join("data"),
    };
    let existing_init = work2.path().join("init.lua");
    fs::write(&existing_init, "rex.bind(\"cmd+t\", \"tab.new\")\n").unwrap();
    let updated = cmd_init(&paths2, true).unwrap();
    assert_eq!(updated.init_lua_status, InitLuaStatus::Updated);
    let merged = fs::read_to_string(&existing_init).unwrap();
    assert!(merged.contains("rex.bind(\"cmd+t\", \"tab.new\")"));
    assert!(merged.contains("-- >>> rexipe >>>"));

    #[cfg(unix)]
    {
        let work3 = TempDir::new().unwrap();
        let target_init = work3.path().join("store-init.lua");
        fs::write(&target_init, "-- managed by nix\n").unwrap();
        let linked_init = work3.path().join("init.lua");
        std::os::unix::fs::symlink(&target_init, &linked_init).unwrap();
        let paths3 = RuntimePaths {
            config_path: work3.path().join("plugins.toml"),
            lockfile_path: work3.path().join("plugins.lock"),
            data_dir: work3.path().join("data"),
        };
        let ro = cmd_init(&paths3, true).unwrap();
        assert_eq!(ro.init_lua_status, InitLuaStatus::ReadonlySkipped);
        assert_eq!(
            fs::read_to_string(&target_init).unwrap(),
            "-- managed by nix\n"
        );
    }
}

#[test]
fn doctor_reports_missing_rex_executable_when_absent_from_path() {
    doctor_with_restricted_path(None);
}

#[cfg(unix)]
#[test]
fn doctor_uses_recorded_rex_executable_outside_path() {
    use std::os::unix::fs::PermissionsExt;

    let install = TempDir::new().unwrap();
    let rex = install.path().join("Rex Server CLI");
    fs::write(&rex, "#!/bin/sh\nprintf 'api: revision 69\\n'\n").unwrap();
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();
    doctor_with_restricted_path(Some(&rex));
}

fn doctor_with_restricted_path(rex: Option<&std::path::Path>) {
    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");
    fs::write(&cfg_path, "schema = 1\n").unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_rexipe"));
    command
        .env("PATH", work.path())
        .env_remove("REXIPE_REX_BIN");
    if let Some(rex) = rex {
        command.env("REXIPE_REX_BIN", rex);
    }
    let output = command
        .args([
            "--config",
            &cfg_path.to_string_lossy(),
            "--lockfile",
            &lock_path.to_string_lossy(),
            "--data-dir",
            &data_dir.to_string_lossy(),
            "--json",
            "doctor",
        ])
        .output()
        .expect("rexipe binary must run");
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rex_available"], rex.is_some());
    let revision = rex.map(|_| 69);
    assert_eq!(report["rex_api_revision"], serde_json::json!(revision));
    let missing = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|issue| issue == "rex executable not found in PATH");
    assert_eq!(missing, rex.is_none());
}

#[test]
fn dev_override_bypasses_lockfile_and_points_manifest_to_local_checkout() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/tool")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"tool\"\n[lua]\nentry = \"src/tool/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/tool/init.lua"),
        "return { v = 1 }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let dev_root = TempDir::new().unwrap();
    let dev_plugin = dev_root.path().join("tool");
    fs::create_dir_all(dev_plugin.join("src/tool")).unwrap();
    fs::write(
        dev_plugin.join("rexipe.toml"),
        "schema = 1\nname = \"tool\"\n[lua]\nentry = \"src/tool/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    fs::write(dev_plugin.join("src/tool/init.lua"), "return { v = 2 }\n").unwrap();

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };

    // Initial remote sync writes lockfile.
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[settings]\ndev_dir = \"{}\"\n[plugins.tool]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            dev_root.path().display(),
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let lock_before = fs::read_to_string(&lock_path).unwrap();

    // Enable dev = true and verify locked sync uses local dev checkout without altering lockfile.
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[settings]\ndev_dir = \"{}\"\n[plugins.tool]\nsource = \"git:{}\"\nadapter = \"native\"\ndev = true\n",
            dev_root.path().display(),
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, true, true).unwrap();
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_before);
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains(&dev_plugin.to_string_lossy().into_owned()));

    let listed = cmd_list(&paths).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].dev);
    assert_eq!(listed[0].plugin_dir, dev_plugin);
}

#[test]
fn transitive_dependencies_sync_lock_order_and_detect_conflicts() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rexipe.toml"),
        "schema = 1\nname = \"core-lib\"\n[lua]\nentry = \"src/core-lib/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    fs::write(dep_repo.path().join("src/core-lib/init.lua"), "return {}\n").unwrap();
    run_git(dep_repo.path(), &["add", "."]);
    run_git(dep_repo.path(), &["commit", "-m", "init core"]);

    let app_repo = TempDir::new().unwrap();
    init_local_git_repo(app_repo.path());
    fs::create_dir_all(app_repo.path().join("src/app")).unwrap();
    fs::write(
        app_repo.path().join("rexipe.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[dependencies.core-lib]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            dep_repo.path().display()
        ),
    )
    .unwrap();
    fs::write(app_repo.path().join("src/app/init.lua"), "return {}\n").unwrap();
    run_git(app_repo.path(), &["add", "."]);
    run_git(app_repo.path(), &["commit", "-m", "init app"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            app_repo.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let lock = load_lockfile(&lock_path).unwrap().unwrap();
    assert!(lock.find(&PluginId::new("core-lib").unwrap()).is_some());
    assert!(lock.find(&PluginId::new("app").unwrap()).is_some());

    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    let core_pos = manifest.find("id = \"core-lib\"").unwrap();
    let app_pos = manifest.find("id = \"app\"").unwrap();
    assert!(core_pos < app_pos, "core-lib must load before app");

    // Conflicting transitive source (against a fresh lockfile) must fail cleanly.
    let _ = fs::remove_file(&lock_path);
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.core-lib]\nsource = \"github:other/core-lib\"\nadapter = \"native\"\n",
            app_repo.path().display()
        ),
    )
    .unwrap();
    assert!(matches!(
        cmd_sync(&paths, false, true),
        Err(RexipeError::Config(msg)) if msg.contains("dependency conflict for 'core-lib'")
    ));
}

#[test]
fn prebuilt_release_asset_verifies_sha256_and_expands_bin_dir() {
    let work = TempDir::new().unwrap();
    let payload_path = work.path().join("my-block-bin");
    fs::write(&payload_path, "#!/bin/sh\nexit 0\n").unwrap();
    let valid_sha = sha256_file(&payload_path).unwrap();
    let platform = current_platform_key();

    let plugin_dir = work.path().join("rel-plugin");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("rexipe.toml"),
        format!(
            r#"
schema = 1
name = "rel-plugin"

[[blocks]]
name = "rel-plugin"
command = ["$BIN_DIR/my-block"]
enabled = false

[release.assets."{platform}"]
url = "file://{}"
sha256 = "sha256:{valid_sha}"
dest = "bin/my-block"
"#,
            payload_path.display()
        ),
    )
    .unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.rel-plugin]\nsource = \"path:{}\"\nadapter = \"native\"\n",
            plugin_dir.display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let expected_dest = paths
        .plugin_data_dir(&PluginId::new("rel-plugin").unwrap())
        .join("bin/my-block");
    assert!(expected_dest.is_file());
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains(&expected_dest.to_string_lossy().into_owned()));
    assert!(manifest.contains("bin_dir = "));

    // Corrupt sha256 must fail and leave no bad binary behind.
    let bad_plugin = work.path().join("bad-rel");
    fs::create_dir_all(&bad_plugin).unwrap();
    fs::write(
        bad_plugin.join("rexipe.toml"),
        format!(
            r#"
schema = 1
name = "bad-rel"

[release.assets."{platform}"]
url = "file://{}"
sha256 = "{}"
dest = "bin/bad-bin"
"#,
            payload_path.display(),
            "0".repeat(64)
        ),
    )
    .unwrap();
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.bad-rel]\nsource = \"path:{}\"\nadapter = \"native\"\n",
            bad_plugin.display()
        ),
    )
    .unwrap();
    assert!(matches!(
        cmd_sync(&paths, false, true),
        Err(RexipeError::Drift(msg)) if msg.contains("sha256 mismatch")
    ));
    assert!(!paths
        .plugin_data_dir(&PluginId::new("bad-rel").unwrap())
        .join("bin/bad-bin")
        .exists());
}

#[test]
fn transitive_deps_survive_clean_and_pass_doctor_list_and_update() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rexipe.toml"),
        "schema = 1\nname = \"core-lib\"\n[lua]\nentry = \"src/core-lib/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    fs::write(dep_repo.path().join("src/core-lib/init.lua"), "return {}\n").unwrap();
    run_git(dep_repo.path(), &["add", "."]);
    run_git(dep_repo.path(), &["commit", "-m", "init core"]);

    let app_repo = TempDir::new().unwrap();
    init_local_git_repo(app_repo.path());
    fs::create_dir_all(app_repo.path().join("src/app")).unwrap();
    fs::write(
        app_repo.path().join("rexipe.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[dependencies.core-lib]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            dep_repo.path().display()
        ),
    )
    .unwrap();
    fs::write(app_repo.path().join("src/app/init.lua"), "return {}\n").unwrap();
    run_git(app_repo.path(), &["add", "."]);
    run_git(app_repo.path(), &["commit", "-m", "init app"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            app_repo.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    let list = cmd_list(&paths).unwrap();
    let core_item = list.iter().find(|i| i.id == "core-lib").unwrap();
    assert!(core_item.transitive);
    let app_item = list.iter().find(|i| i.id == "app").unwrap();
    assert!(!app_item.transitive);

    let doc = cmd_doctor(&paths).unwrap();
    assert!(!doc.issues.iter().any(|i| i.contains("core-lib")));

    let clean1 = cmd_clean(&paths, true, false, &[]).unwrap();
    assert!(clean1.removed_dirs.is_empty());
    assert!(clean1.pruned_lock_entries.is_empty());

    cmd_update(&paths, None, true).unwrap();
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains("id = \"core-lib\""));

    let targeted = cmd_update(&paths, Some("core-lib"), true).unwrap();
    assert_eq!(targeted.updated[0].id, "core-lib");
    let lock = fs::read(&lock_path).unwrap();
    let app = paths.store_dir().join("app");
    let parked = work.path().join("parked");
    fs::rename(&app, &parked).unwrap();
    for damaged in [false, true] {
        if damaged {
            fs::rename(&parked, &app).unwrap();
            fs::write(app.join("rexipe.toml"), "[broken").unwrap();
        }
        assert!(cmd_clean(&paths, true, false, &[]).is_err());
        assert!(paths.store_dir().join("core-lib/rexipe.toml").is_file());
        assert_eq!(fs::read(&lock_path).unwrap(), lock);
        assert!(cmd_list(&paths)
            .unwrap()
            .iter()
            .any(|item| item.id == "app"));
    }

    cmd_remove(&paths, "app", true).unwrap();
    let clean2 = cmd_clean(&paths, true, false, &[]).unwrap();
    assert_eq!(clean2.pruned_lock_entries, vec!["core-lib"]);
    assert!(clean2.removed_dirs.iter().any(|p| p.ends_with("core-lib")));
}

#[test]
fn build_preserves_and_builds_transitive_dependencies() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rexipe.toml"),
        "schema = 1\nname = \"core-lib\"\n[lua]\nentry = \"src/core-lib/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo built > built.txt\"\n",
    )
    .unwrap();
    fs::write(dep_repo.path().join("src/core-lib/init.lua"), "return {}\n").unwrap();
    run_git(dep_repo.path(), &["add", "."]);
    run_git(dep_repo.path(), &["commit", "-m", "init core"]);

    let app_repo = TempDir::new().unwrap();
    init_local_git_repo(app_repo.path());
    fs::create_dir_all(app_repo.path().join("src/app")).unwrap();
    fs::write(
        app_repo.path().join("rexipe.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo app > app.txt\"\n[dependencies.core-lib]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            dep_repo.path().display()
        ),
    )
    .unwrap();
    fs::write(app_repo.path().join("src/app/init.lua"), "return {}\n").unwrap();
    run_git(app_repo.path(), &["add", "."]);
    run_git(app_repo.path(), &["commit", "-m", "init app"]);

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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            app_repo.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    let dep_build = cmd_build(&paths, Some("core-lib"), true, false, true).unwrap();
    assert_eq!(dep_build.built.len(), 1);
    assert_eq!(dep_build.built[0].id, "core-lib");
    assert!(paths.store_dir().join("core-lib/built.txt").is_file());

    let app_build = cmd_build(&paths, Some("app"), true, false, true).unwrap();
    assert_eq!(app_build.built.len(), 1);
    assert_eq!(app_build.built[0].id, "app");

    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    let core_pos = manifest
        .find("id = \"core-lib\"")
        .expect("transitive dep kept in manifest");
    let app_pos = manifest
        .find("id = \"app\"")
        .expect("app present in manifest");
    assert!(core_pos < app_pos);
}

#[test]
fn transitive_dependency_semver_conflicts_and_intersections() {
    let lib_repo = TempDir::new().unwrap();
    init_local_git_repo(lib_repo.path());
    fs::create_dir_all(lib_repo.path().join("src/lib")).unwrap();
    fs::write(
        lib_repo.path().join("rexipe.toml"),
        "schema = 1\nname = \"lib\"\n[lua]\nentry = \"src/lib/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    for tag in ["v1.1.0", "v1.3.0", "v1.6.0", "v2.0.0"] {
        fs::write(
            lib_repo.path().join("src/lib/init.lua"),
            format!("return {{ version = \"{tag}\" }}\n"),
        )
        .unwrap();
        run_git(lib_repo.path(), &["add", "."]);
        run_git(lib_repo.path(), &["commit", "-m", tag]);
        run_git(lib_repo.path(), &["tag", tag]);
    }

    let make_app = |name: &str, ver: &str| {
        let repo = TempDir::new().unwrap();
        init_local_git_repo(repo.path());
        fs::create_dir_all(repo.path().join(format!("src/{name}"))).unwrap();
        fs::write(
            repo.path().join("rexipe.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\n[lua]\nentry = \"src/{name}/init.lua\"\npaths = [\"src\"]\n[dependencies.lib]\nsource = \"git:{}\"\nversion = \"{ver}\"\nadapter = \"native\"\n",
                lib_repo.path().display()
            ),
        )
        .unwrap();
        fs::write(
            repo.path().join(format!("src/{name}/init.lua")),
            "return {}\n",
        )
        .unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-m", "init"]);
        repo
    };

    let app_a = make_app("app-a", ">=1.0.0, <2.0.0");
    let app_b = make_app("app-b", ">=1.2.0, <1.5.0");
    let app_c = make_app("app-c", "^2.0.0");

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };

    // Compatible intersection: >=1.0,<2.0 + >=1.2,<1.5 -> resolves v1.3.0
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.app-a]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.app-b]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            app_a.path().display(),
            app_b.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let lock = load_lockfile(&lock_path).unwrap().unwrap();
    assert_eq!(
        lock.find(&PluginId::new("lib").unwrap())
            .unwrap()
            .resolved_version,
        "1.3.0"
    );

    // Incompatible version constraint against already-locked or peer plugin must fail.
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.app-a]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.app-c]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            app_a.path().display(),
            app_c.path().display()
        ),
    )
    .unwrap();
    assert!(matches!(
        cmd_sync(&paths, false, true),
        Err(RexipeError::Config(msg)) if msg.contains("dependency version conflict for 'lib'")
    ));
}

#[test]
fn outdated_dry_run_and_flag_toggles_work_without_side_effects() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join("init.lua"), "return { v = 1 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);
    run_git(upstream.path(), &["tag", "v1.0.0"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nversion = \"^1.0\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    // Dry run before initial sync does not create lockfile or manifest.
    let dry = cmd_sync_with_options(&paths, false, true, true).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.planned[0].action, "clone");
    assert!(!lock_path.exists());
    assert!(!paths.manifest_path().exists());

    cmd_sync(&paths, false, true).unwrap();

    // Publish v1.1.0 upstream; cmd_outdated detects it without mutating lockfile.
    fs::write(upstream.path().join("init.lua"), "return { v = 2 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1.1.0"]);
    run_git(upstream.path(), &["tag", "v1.1.0"]);

    let lock_before = fs::read_to_string(&lock_path).unwrap();
    let outdated = cmd_outdated(&paths).unwrap();
    assert_eq!(outdated.len(), 1);
    assert!(outdated[0].outdated);
    assert_eq!(outdated[0].current_version.as_deref(), Some("1.0.0"));
    assert_eq!(outdated[0].latest_version.as_deref(), Some("1.1.0"));
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_before);

    // Pin and disable toggle flags in plugins.toml transactionally.
    cmd_set_plugin_flag(&paths, "demo", PluginBoolField::Pin, true, true).unwrap();
    assert!(load_user_config(&cfg_path).unwrap().plugins[&PluginId::new("demo").unwrap()].pin);

    cmd_set_plugin_flag(&paths, "demo", PluginBoolField::Enabled, false, true).unwrap();
    let manifest_disabled = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(!manifest_disabled.contains("id = \"demo\""));
    assert!(manifest_disabled.contains("[\"demo\"] = \"disabled\""));

    cmd_set_plugin_flag(&paths, "demo", PluginBoolField::Enabled, true, true).unwrap();
    let manifest_enabled = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest_enabled.contains("id = \"demo\""));
}

#[test]
fn install_source_detection_and_doctor_worker_binary_diagnostic() {
    use rexipe::commands::detect_install_source;

    assert_eq!(
        detect_install_source(Path::new("/nix/store/abc-rexipe-0.1.0/bin/rexipe")),
        "nix"
    );
    assert_eq!(
        detect_install_source(Path::new("/home/user/.cargo/bin/rexipe")),
        "cargo"
    );
    assert_eq!(
        detect_install_source(Path::new("/home/user/.local/bin/rexipe")),
        "user_local_bin"
    );
    assert_eq!(
        detect_install_source(Path::new("/opt/homebrew/Cellar/rexipe/0.1.0/bin/rexipe")),
        "homebrew"
    );
    assert_eq!(
        detect_install_source(Path::new("/code/target/debug/rexipe")),
        "source_checkout"
    );
    assert_eq!(
        detect_install_source(Path::new("/usr/bin/rexipe")),
        "custom"
    );

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::write(&paths.config_path, "schema = 1\n").unwrap();

    // With no manifest yet, doctor passes without worker binary issue
    let doc1 = cmd_doctor(&paths).unwrap();
    assert!(!doc1.issues.iter().any(|i| i.contains("manager worker")));

    // When manifest points to a missing worker binary, doctor flags it specifically
    fs::write(
        paths.manifest_path(),
        "return {\n  runtime = {\n    rexipe_bin = \"/no-such-path/rexipe\",\n  },\n  plugins = {},\n}\n",
    )
    .unwrap();
    let doc2 = cmd_doctor(&paths).unwrap();
    assert!(
        doc2.issues
            .iter()
            .any(|i| i.contains("manager worker binary missing at /no-such-path/rexipe")),
        "{:?}",
        doc2.issues
    );
}

#[test]
fn lockfile_round_trip_and_build_gating() {
    let build_hash = compute_build_cmd_hash(Some("make release"));

    let locked = LockedPlugin {
        id: PluginId::new("fast-tool").unwrap(),
        source: "github:alice/fast-tool".parse().unwrap(),
        subdir: String::new(),
        adapter: AdapterKind::Native,
        recipe_hash: None,
        resolved_version: "1.0.0".to_string(),
        rev: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        tree_hash: "sha256:1234".to_string(),
        build_cmd_hash: build_hash.clone(),
        built_rev: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        release_assets: std::collections::BTreeMap::new(),
        target: None,
    };

    let mut lockfile = Lockfile::default();
    lockfile.upsert(locked.clone());
    let serialized = lockfile.to_toml_string().unwrap();
    let parsed = Lockfile::parse_toml(&serialized).unwrap();
    assert_eq!(parsed.find(&locked.id), Some(&locked));

    // Portable legacy `built_rev` never grants readiness in a fresh local data directory.
    let tmp = TempDir::new().unwrap();
    let mut resolved = dummy_resolved("fast-tool", &[]);
    resolved.plugin_dir = tmp.path().join("checkout");
    resolved.data_dir = tmp.path().join("data/fast-tool");
    resolved.build_steps = vec!["make release".to_string()];
    let readiness = rexipe::build_state::evaluate_build_readiness(
        &resolved,
        Some(&locked),
        Some(&locked.rev),
        false,
    )
    .unwrap();
    assert!(readiness.needs_build());
    assert_eq!(
        readiness.status,
        rexipe::build_state::BuildStatus::PendingBuild
    );
}
