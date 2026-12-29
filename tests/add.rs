use rexipe::commands::{
    cmd_add_apply, cmd_add_declared, cmd_add_plan, load_user_config, AddOptions,
    RuntimePaths,
};
use rexipe::config_edit::{add_plugin_declaration, PluginDeclaration};
use rexipe::discovery::AddSelection;
use rexipe::error::RexipeError;
use rexipe::model::config::UserConfig;
use rexipe::model::ir::{AdapterKind, InitProtocol};
use rexipe::model::source::{PluginId, PluginSource, VersionTarget};
use std::fs;
use tempfile::TempDir;

#[path = "support/mod.rs"]
mod support;
use support::{init_local_git_repo, run_git};

fn setup_work() -> (TempDir, RuntimePaths) {
    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(&paths.config_path, "schema = 1\n").unwrap();
    (work, paths)
}

#[test]
fn add_plan_detects_native_plugin_and_binds_to_revision() {
    let (_work, paths) = setup_work();
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"native-demo\"\n[lua]\ninit = \"setup-options\"\n",
    )
    .unwrap();
    fs::create_dir_all(upstream.path().join("src")).unwrap();
    fs::write(upstream.path().join("src/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let source = format!("git:{}", upstream.path().display());
    let options = AddOptions {
        id_override: Some("demo"),
        ..Default::default()
    };
    let plan = cmd_add_plan(&paths, &source, &options).unwrap();
    assert_eq!(plan.id, "demo");
    assert_eq!(plan.adapter, Some(AdapterKind::Native));
    assert_eq!(plan.recipe, None);
    assert_eq!(plan.init, Some(InitProtocol::SetupOptions));
    assert_eq!(plan.selection, AddSelection::Discovered);
    assert!(!plan.requires_confirmation);
    assert!(plan.plan_hash.starts_with("sha256:"));
    assert!(plan.revision.is_some());

    // Applying with the plan hash succeeds without interactive confirmation.
    let apply_options = AddOptions {
        id_override: Some("demo"),
        expect_plan: Some(&plan.plan_hash),
        approve: false,
        ..Default::default()
    };
    let report = cmd_add_apply(&paths, &source, &apply_options).unwrap();
    assert_eq!(report.synced.len(), 1);

    let parsed = load_user_config(&paths.config_path).unwrap();
    let demo = parsed.plugins.get(&PluginId::new("demo").unwrap()).unwrap();
    assert_eq!(demo.adapter, Some(AdapterKind::Native));
    assert_eq!(demo.recipe, None);
}

#[test]
#[ignore = "clones github:germsvel/rex-reviewer; Nix builds have no network"]
fn add_plan_detects_builtin_recipe_and_requires_confirmation() {
    let (_work, paths) = setup_work();
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join("README.md"), "demo\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let source = "github:germsvel/rex-reviewer";
    let options = AddOptions::default();
    let plan = cmd_add_plan(&paths, source, &options).unwrap();
    assert_eq!(plan.selection, AddSelection::Builtin);
    assert_eq!(plan.recipe, Some("builtin:germsvel/rex-reviewer".to_string()));
    assert_eq!(plan.adapter, None);
    assert!(plan.requires_confirmation);
    assert_eq!(plan.init, Some(InitProtocol::SetupOptions));
}

#[test]
fn add_non_native_requires_confirmation_or_yes_with_expect_plan() {
    let (_work, paths) = setup_work();
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    let lua_dir = upstream.path().join("lua").join("status_mod");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(lua_dir.join("init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let source = format!("git:{}", upstream.path().display());
    let options = AddOptions {
        id_override: Some("status-mod"),
        ..Default::default()
    };
    let plan = cmd_add_plan(&paths, &source, &options).unwrap();
    assert_eq!(plan.adapter, Some(AdapterKind::LuaModule));
    assert_eq!(plan.main, Some("status_mod".to_string()));
    assert!(plan.requires_confirmation);

    // Apply without approval fails when non-interactive.
    let unapproved = AddOptions {
        id_override: Some("status-mod"),
        approve: false,
        expect_plan: None,
        ..Default::default()
    };
    let err = cmd_add_apply(&paths, &source, &unapproved).unwrap_err();
    assert!(err.to_string().contains("uses non-native adapter"));

    // Apply with approval and expected plan succeeds.
    let approved = AddOptions {
        id_override: Some("status-mod"),
        approve: true,
        expect_plan: Some(&plan.plan_hash),
        ..Default::default()
    };
    let report = cmd_add_apply(&paths, &source, &approved).unwrap();
    assert_eq!(report.synced.len(), 1);

    let parsed = load_user_config(&paths.config_path).unwrap();
    let item = parsed.plugins.get(&PluginId::new("status-mod").unwrap()).unwrap();
    assert_eq!(item.adapter, Some(AdapterKind::LuaModule));
    assert_eq!(item.main.as_deref(), Some("status_mod"));
}

#[test]
fn add_plan_rejects_plan_changed_when_upstream_revision_advances() {
    let (_work, paths) = setup_work();
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"drift\"\n",
    )
    .unwrap();
    fs::create_dir_all(upstream.path().join("src")).unwrap();
    fs::write(upstream.path().join("src/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let source = format!("git:{}", upstream.path().display());
    let options = AddOptions {
        id_override: Some("drift"),
        ..Default::default()
    };
    let plan = cmd_add_plan(&paths, &source, &options).unwrap();

    // Advance upstream commit.
    fs::write(upstream.path().join("extra.txt"), "v2\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v2"]);

    let apply_options = AddOptions {
        id_override: Some("drift"),
        expect_plan: Some(&plan.plan_hash),
        approve: true,
        ..Default::default()
    };
    let err = cmd_add_apply(&paths, &source, &apply_options).unwrap_err();
    assert!(matches!(err, RexipeError::PlanChanged { .. }));
}

#[test]
fn add_declared_writes_explicit_fields_and_syncs() {
    let (_work, paths) = setup_work();
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join("raw_entry.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let decl = PluginDeclaration {
        adapter: Some(AdapterKind::LuaFile),
        recipe: None,
        main: None,
        entry: Some("raw_entry.lua".into()),
        init: Some(InitProtocol::ExecuteOnly),
    };
    let report = cmd_add_declared(
        &paths,
        &format!("git:{}", upstream.path().display()),
        Some("raw-plugin"),
        None,
        None,
        None,
        &decl,
        true,
    )
    .unwrap();
    assert_eq!(report.synced.len(), 1);

    let parsed = load_user_config(&paths.config_path).unwrap();
    let raw = parsed.plugins.get(&PluginId::new("raw-plugin").unwrap()).unwrap();
    assert_eq!(raw.adapter, Some(AdapterKind::LuaFile));
    assert_eq!(raw.entry.as_deref(), Some("raw_entry.lua"));
    assert_eq!(raw.init, Some(InitProtocol::ExecuteOnly));
}

#[test]
fn config_edit_add_plugin_declaration_preserves_surrounding_toml_and_validates() {
    let initial = "# Header\nschema = 1\n\n[plugins]\n";
    let id = PluginId::new("my-plugin").unwrap();
    let source: PluginSource = "github:owner/my-plugin".parse().unwrap();
    let target = VersionTarget::Default;
    let decl = PluginDeclaration {
        adapter: Some(AdapterKind::LuaModule),
        recipe: None,
        main: Some("my_plugin".into()),
        entry: None,
        init: Some(InitProtocol::SetupOptionsContext),
    };
    let toml = add_plugin_declaration(initial, &id, &source, &target, None, &decl).unwrap();
    assert!(toml.contains("# Header"));
    assert!(toml.contains("adapter = \"lua-module\""));
    assert!(toml.contains("main = \"my_plugin\""));
    assert!(toml.contains("init = \"setup-options-context\""));

    let parsed = UserConfig::parse_toml(&toml).unwrap();
    assert!(parsed.plugins.contains_key(&id));
}
