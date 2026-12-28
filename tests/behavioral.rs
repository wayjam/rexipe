use rexipe::adapter::{AdapterError, AdapterRegistry};
use rexipe::commands::{
    cmd_add, cmd_build, cmd_clean, cmd_doctor, cmd_init, cmd_list, cmd_outdated, cmd_remove,
    cmd_remove_many, cmd_rollback, cmd_set_plugin_flag, cmd_sync, cmd_sync_with_options,
    cmd_update, load_lockfile, load_user_config, InitLuaStatus, PluginBoolField, RuntimePaths,
};
use rexipe::config_edit::{add_plugin_to_toml, remove_plugin_from_toml};
use rexipe::deps::{sort_resolved_plugins, DepsError};
use rexipe::error::RexipeError;
use rexipe::fs_util::ProcessLock;
use rexipe::git::{compute_build_cmd_hash, compute_tree_hash};
use rexipe::manifest_gen::render_manifest_lua;
use rexipe::model::config::{AdapterPreference, UserConfig, UserPluginSpec};
use rexipe::model::ir::{AdapterKind, ResolvedPlugin};
use rexipe::model::lockfile::{LockedPlugin, Lockfile};
use rexipe::model::plugin_manifest::ServiceKind;
use rexipe::model::source::{PluginId, PluginSource, SourceError, VersionSpec};
use rexipe::release::{current_platform_key, sha256_file};
use rexipe::rex_api::{check_rex_api_constraint, parse_rex_api_revision};
use rexipe::service::{parse_launchctl_print_active, render_launchd_plist, render_systemd_unit};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn dummy_spec(source: &str, adapter: AdapterPreference) -> UserPluginSpec {
    UserPluginSpec {
        source: source.parse().unwrap(),
        version: None,
        branch: None,
        adapter,
        enabled: true,
        pin: false,
        dev: None,
        os: None,
        main: None,
        config: None,
        build: None,
        build_outputs: None,
        deps: Vec::new(),
        opts: toml::Value::Table(toml::map::Map::new()),
    }
}

fn dummy_resolved(id: &str, deps: &[&str]) -> ResolvedPlugin {
    ResolvedPlugin {
        id: PluginId::new(id).unwrap(),
        name: id.to_string(),
        adapter: AdapterKind::Raw,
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

fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .status()
        .expect("git must be installed");
    assert!(status.success(), "git {:?} failed", args);
}

fn init_local_git_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
}

#[test]
fn plugin_id_and_source_boundary_validation() {
    assert!(PluginId::new("smart-splits_2.0").is_ok());
    assert!(matches!(
        PluginId::new(""),
        Err(SourceError::InvalidPluginId(_))
    ));
    assert!(matches!(
        PluginId::new("BadUpper"),
        Err(SourceError::InvalidPluginId(_))
    ));
    assert!(matches!(
        PluginId::new("-leading-dash"),
        Err(SourceError::InvalidPluginId(_))
    ));

    let gh: PluginSource = "github:alice/rex-pack@panes/picker".parse().unwrap();
    assert_eq!(
        gh,
        PluginSource::GitHub {
            owner: "alice".to_string(),
            repo: "rex-pack".to_string(),
            subdir: Some("panes/picker".to_string()),
        }
    );

    assert!(matches!(
        "github:alice/rex-pack@../escape".parse::<PluginSource>(),
        Err(SourceError::InvalidSubdir(_))
    ));
    assert!(matches!(
        "ftp:example.com/repo".parse::<PluginSource>(),
        Err(SourceError::InvalidSourceFormat(_))
    ));
    assert!(matches!(
        "github:only-owner".parse::<PluginSource>(),
        Err(SourceError::InvalidSourceFormat(_))
    ));
}

#[test]
fn lockfile_round_trip_and_build_gating() {
    let build_hash = compute_build_cmd_hash(Some("make release"));

    let locked = LockedPlugin {
        id: PluginId::new("fast-tool").unwrap(),
        source: "github:alice/fast-tool".parse().unwrap(),
        subdir: String::new(),
        adapter: AdapterKind::Native,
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
    assert_eq!(readiness.status, rexipe::build_state::BuildStatus::PendingBuild);
}

#[test]
fn adapter_registry_resolves_all_four_tiers_and_respects_overrides() {
    let registry = AdapterRegistry::default();
    let data = TempDir::new().unwrap();
    let cfg_dir = TempDir::new().unwrap();

    let native_dir = TempDir::new().unwrap();
    fs::create_dir_all(native_dir.path().join("src")).unwrap();
    fs::write(native_dir.path().join("src/init.lua"), "return {}").unwrap();
    fs::write(
        native_dir.path().join("rex-plugin.toml"),
        "schema = 1\nname = \"demo\"\n[lua]\nentry = \"src/init.lua\"\npaths = [\"src\"]\n[requires]\nbins = [\"fzf\"]\n",
    )
    .unwrap();

    let res = registry
        .resolve(
            &PluginId::new("demo").unwrap(),
            &dummy_spec("path:./demo", AdapterPreference::Auto),
            native_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Native);
    assert_eq!(res.entry.as_deref(), Some("init"));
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

    let amber_res = registry
        .resolve(
            &PluginId::new("my-mod").unwrap(),
            &dummy_spec("github:alice/my-mod", AdapterPreference::Auto),
            amber_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(amber_res.adapter, AdapterKind::Amber);
    assert_eq!(amber_res.lua_paths, vec![amber_dir.path().join("rex/lua")]);
    assert_eq!(amber_res.entry.as_deref(), Some("my-mod"));

    let raw_dir = TempDir::new().unwrap();
    fs::write(raw_dir.path().join("init.lua"), "return function() end").unwrap();
    let raw_res = registry
        .resolve(
            &PluginId::new("raw-one").unwrap(),
            &dummy_spec("github:alice/raw-one", AdapterPreference::Auto),
            raw_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(raw_res.adapter, AdapterKind::Raw);
    assert_eq!(raw_res.entry.as_deref(), Some("init"));

    let script_dir = TempDir::new().unwrap();
    fs::create_dir_all(script_dir.path().join("bin")).unwrap();
    let script_res = registry
        .resolve(
            &PluginId::new("tool-only").unwrap(),
            &dummy_spec("github:alice/tool-only", AdapterPreference::Auto),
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
            &dummy_spec("github:alice/raw-one", AdapterPreference::Native),
            raw_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap_err();
    assert!(matches!(err, AdapterError::Io { .. }));
}

#[test]
fn manifest_lua_rendering_is_deterministic_and_escapes_correctly() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("init.lua"), "return {}").unwrap();

    let mut spec = dummy_spec("path:./p", AdapterPreference::Auto);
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
}

#[test]
fn tree_hash_is_deterministic_and_excludes_git_dir() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.path().join("a.lua"), "return 1\n").unwrap();

    let h1 = compute_tree_hash(dir.path()).unwrap();
    fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
    let h2 = compute_tree_hash(dir.path()).unwrap();
    assert_eq!(h1, h2);

    fs::write(dir.path().join("a.lua"), "return 2\n").unwrap();
    let h3 = compute_tree_hash(dir.path()).unwrap();
    assert_ne!(h1, h3);
}

#[test]
fn toml_edit_preserves_comments_on_add_and_remove() {
    let initial = "# Top comment\nschema = 1\n\n# Plugins section\n[plugins]\n";
    let id = PluginId::new("demo").unwrap();
    let src: PluginSource = "github:alice/demo".parse().unwrap();
    let ver = VersionSpec::parse("^1.0").unwrap();

    let added = add_plugin_to_toml(initial, &id, &src, Some(&ver), Some("npm ci")).unwrap();
    assert!(added.contains("# Top comment"));
    assert!(added.contains("# Plugins section"));
    let parsed = UserConfig::parse_toml(&added).unwrap();
    let demo = parsed.plugins.get(&id).unwrap();
    assert_eq!(demo.build.as_ref().unwrap().normalized_steps(), ["npm ci"]);

    let removed = remove_plugin_from_toml(&added, &id).unwrap();
    assert!(removed.contains("# Top comment"));
    assert!(!UserConfig::parse_toml(&removed)
        .unwrap()
        .plugins
        .contains_key(&id));
}

#[test]
fn sync_locked_never_writes_config_or_lockfile_on_missing_lock() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("plugins.toml");
    let lock_path = tmp.path().join("plugins.lock");
    let data_dir = tmp.path().join("data");

    fs::write(
        &cfg_path,
        "schema = 1\n[plugins.remote]\nsource = \"github:alice/remote\"\n",
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path,
        lockfile_path: lock_path.clone(),
        data_dir,
    };

    let err = cmd_sync(&paths, true, true).unwrap_err();
    assert!(matches!(err, RexipeError::Drift(_)));
    assert_eq!(err.exit_code(), 3);
    assert!(!lock_path.exists());
}

#[test]
fn e2e_local_git_sync_locked_and_semver_update() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/hello")).unwrap();
    fs::write(
        upstream.path().join("rex-plugin.toml"),
        "schema = 1\nname = \"hello\"\n[lua]\nentry = \"src/hello/init.lua\"\npaths = [\"src\"]\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/hello/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v0.1.0"]);
    run_git(upstream.path(), &["tag", "v0.1.0"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");

    let repo_url = format!("git:{}", upstream.path().display());
    fs::write(
        &cfg_path,
        format!("schema = 1\n[plugins.hello]\nsource = \"{repo_url}\"\nversion = \"^0.1.0\"\n"),
    )
    .unwrap();

    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: data_dir.clone(),
    };

    let sync1 = cmd_sync(&paths, false, true).unwrap();
    assert_eq!(sync1.synced, vec!["hello"]);
    assert!(lock_path.is_file());
    assert!(paths.manifest_path().is_file());
    assert!(paths.loader_path().is_file());

    let lock1 = load_lockfile(&lock_path).unwrap().unwrap();
    let entry1 = lock1.find(&PluginId::new("hello").unwrap()).unwrap();
    assert_eq!(entry1.resolved_version, "0.1.0");

    // --locked passes when clean and unchanged
    cmd_sync(&paths, true, true).unwrap();

    // Publish v0.1.5 and v0.2.0 upstream; ^0.1.0 should land on v0.1.5
    fs::write(
        upstream.path().join("src/hello/init.lua"),
        "return { setup = function() return '0.1.5' end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "release 0.1.5"]);
    run_git(upstream.path(), &["tag", "v0.1.5"]);

    fs::write(
        upstream.path().join("src/hello/init.lua"),
        "return { setup = function() return '0.2.0' end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "breaking 0.2.0"]);
    run_git(upstream.path(), &["tag", "v0.2.0"]);

    let upd = cmd_update(&paths, None, true).unwrap();
    assert_eq!(upd.updated.len(), 1);
    assert!(upd.updated[0].changed);
    assert_eq!(upd.updated[0].resolved_version, "0.1.5");

    // Pinning skips subsequent updates
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.hello]\nsource = \"{repo_url}\"\nversion = \"^0.2.0\"\npin = true\n"
        ),
    )
    .unwrap();
    let upd_pinned = cmd_update(&paths, None, true).unwrap();
    assert!(upd_pinned.updated.is_empty());
    assert_eq!(upd_pinned.skipped_pinned, vec!["hello"]);
}

#[test]
fn sync_applies_changed_target_and_update_tracks_explicit_branch() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    let entry = upstream.path().join("init.lua");
    let commit = |label: &str| {
        fs::write(&entry, format!("return {label:?}\n")).unwrap();
        run_git(upstream.path(), &["add", "init.lua"]);
        run_git(upstream.path(), &["commit", "-m", label]);
        rexipe::git::GitRunner::rev_parse_head(upstream.path()).unwrap()
    };
    let first = commit("1.2.0");
    run_git(upstream.path(), &["tag", "v1.2.0"]);
    let second = commit("2.0.0");
    run_git(upstream.path(), &["tag", "v2.0.0"]);
    run_git(upstream.path(), &["tag", "feature/rex"]);
    run_git(upstream.path(), &["switch", "-c", "feature/rex"]);
    let branch_first = commit("branch one");
    run_git(upstream.path(), &["switch", "main"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    let config = |target: &str| {
        fs::write(
            &paths.config_path,
            format!(
                "schema = 1\n[plugins.sample]\nsource = \"git:{}\"\n{target}\n",
                upstream.path().display()
            ),
        )
        .unwrap();
    };
    let checkout = paths.store_dir().join("sample");
    let assert_revision = |rev: &str| {
        let id = PluginId::new("sample").unwrap();
        let lock = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
        assert_eq!(lock.find(&id).unwrap().rev, rev);
        assert_eq!(
            rexipe::git::GitRunner::rev_parse_head(&checkout).unwrap(),
            rev
        );
    };

    config("version = \"^1.2\"");
    cmd_sync(&paths, false, true).unwrap();
    assert_revision(&first);
    let mut legacy_lock = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    legacy_lock.plugin[0].target = None;
    let legacy_text = legacy_lock.to_toml_string().unwrap();
    fs::write(&paths.lockfile_path, &legacy_text).unwrap();
    cmd_sync(&paths, true, true).unwrap();
    assert_eq!(fs::read_to_string(&paths.lockfile_path).unwrap(), legacy_text);
    config("version = \"v2.0.0\"");
    assert!(matches!(
        cmd_sync(&paths, true, true),
        Err(RexipeError::Drift(_))
    ));
    assert_revision(&first);
    cmd_sync(&paths, false, true).unwrap();
    assert_revision(&second);

    config("branch = \"feature/rex\"");
    cmd_sync(&paths, false, true).unwrap();
    assert_revision(&branch_first);
    assert_eq!(
        cmd_list(&paths).unwrap()[0].branch.as_deref(),
        Some("feature/rex")
    );
    run_git(upstream.path(), &["switch", "feature/rex"]);
    let branch_second = commit("branch two");
    run_git(upstream.path(), &["switch", "main"]);
    cmd_sync(&paths, false, true).unwrap();
    assert_revision(&branch_first);
    cmd_update(&paths, Some("sample"), true).unwrap();
    assert_revision(&branch_second);

    run_git(upstream.path(), &["branch", "-D", "feature/rex"]);
    assert!(cmd_update(&paths, Some("sample"), true).is_err());
    assert_revision(&branch_second);
    config("version = \"v2.0.0\"\nbranch = \"feature/rex\"");
    assert!(matches!(
        cmd_sync(&paths, false, true),
        Err(RexipeError::Config(_))
    ));
    assert_revision(&branch_second);
    config("");
    cmd_sync(&paths, false, true).unwrap();
    assert_revision(&second);
}

#[cfg(unix)]
#[test]
fn version_apply_revalidates_and_restores_included_declaration() {
    use std::os::unix::fs::PermissionsExt;

    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    let entry = upstream.path().join("init.lua");
    fs::write(&entry, "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "init.lua"]);
    run_git(upstream.path(), &["commit", "-m", "initial"]);
    run_git(upstream.path(), &["tag", "v1.2.0"]);
    run_git(upstream.path(), &["switch", "-c", "upgrade"]);
    fs::write(&entry, "return { updated = true }\n").unwrap();
    run_git(upstream.path(), &["commit", "-am", "upgrade"]);
    run_git(upstream.path(), &["switch", "main"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    let fragment = work.path().join("sample.toml");
    fs::write(&paths.config_path, "schema = 1\ninclude = [\"sample.toml\"]\n").unwrap();
    fs::write(
        &fragment,
        format!(
            "[plugins.sample]\nsource = \"git:{}\"\nversion = \"^1.2\" # keep this comment\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let head = || {
        rexipe::git::GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap()
    };
    let snapshot = || {
        (
            fs::read(&fragment).unwrap(),
            fs::read(&paths.lockfile_path).unwrap(),
            fs::read(paths.manifest_path()).unwrap(),
            head(),
        )
    };
    let before = snapshot();
    let rex = work.path().join("rex");
    let write_rex = |exit: u8| {
        fs::write(
            &rex,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  version) echo 'api: revision 69';;\n  'config check') exit {exit};;\nesac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_rex(0);
    let cli = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .arg("--config")
            .arg(&paths.config_path)
            .arg("--data-dir")
            .arg(&paths.data_dir)
            .arg("--json-events")
            .args(args)
            .env("REXIPE_REX_BIN", &rex)
            .env_remove("REX_SERVER")
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let event: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(event["event"], "finished");
        assert_eq!(event["ok"], output.status.success(), "{text}");
        event
    };
    let preview = || {
        let event = cli(&["version-preview", "sample", "--branch", "upgrade"]);
        assert_eq!(event["ok"], true, "{event}");
        let declaration = Path::new(event["result"]["declaration"].as_str().unwrap());
        assert_eq!(
            declaration.canonicalize().unwrap(),
            fragment.canonicalize().unwrap()
        );
        event["result"].to_string()
    };
    let plan = preview();
    assert_eq!(snapshot(), before);
    run_git(upstream.path(), &["switch", "upgrade"]);
    fs::write(&entry, "return { updated = 'again' }\n").unwrap();
    run_git(upstream.path(), &["commit", "-am", "move upgrade"]);
    let wanted = rexipe::git::GitRunner::rev_parse_head(upstream.path()).unwrap();
    run_git(upstream.path(), &["switch", "main"]);
    let stale = cli(&["version-apply", "--plan", &plan]);
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(snapshot(), before);

    let plan = preview();
    write_rex(1);
    let failed = cli(&["version-apply", "--plan", &plan]);
    assert_eq!(failed["rollback"]["status"], "restored", "{failed}");
    assert_eq!(snapshot(), before);
    write_rex(0);
    let applied = cli(&["version-apply", "--plan", &plan]);
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(head(), wanted);
    let declaration = fs::read_to_string(&fragment).unwrap();
    assert!(declaration.contains("branch = \"upgrade\" # keep this comment"));
    assert!(!declaration.contains("version ="));
}

#[test]
fn e2e_build_safety_gate_and_manifest_readiness() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/builder")).unwrap();
    fs::write(
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.builder]\nsource = \"git:{}\"\n",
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
        consumer_dir.join("rex-plugin.toml"),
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
             deps = [\"m-middle\"]\n\
             [plugins.m-middle]\n\
             source = \"path:{}\"\n\
             deps = [\"z-base\"]\n\
             [plugins.z-base]\n\
             source = \"path:{}\"\n",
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
            "schema = 1\n[settings]\nui_actions = false\n[plugins.demo]\nsource = \"path:{}\"\n",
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
                "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\n",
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
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.base]\nsource = \"path:{}\"\n[plugins.app]\nsource = \"git:{}\"\nversion = \"^1.0.0\"\n",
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
            "schema = 1\n[settings]\nstrict = true\n[plugins.demo]\nsource = \"path:{}\"\n",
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
            "schema = 1\n[plugins.node-plugin]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.node-plugin]\nsource = \"git:{}\"\nbuild = \"mkdir -p node_modules && touch node_modules/.ok\"\n",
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
        upstream.path().join("rex-plugin.toml"),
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
        lua_block_dir.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.notes]\nsource = \"git:{}\"\n[plugins.panel]\nsource = \"path:{}\"\n",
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
        bad.path().join("rex-plugin.toml"),
        "schema = 1\nname = \"bad\"\n[[blocks]]\nname = \"bad\"\ncommand = [\"../escape\"]\n",
    )
    .unwrap();
    let registry = AdapterRegistry::default();
    let err = registry.resolve(
        &PluginId::new("bad").unwrap(),
        &dummy_spec("path:/tmp/bad", AdapterPreference::Native),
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
        dir.path().join("rex-plugin.toml"),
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
            &dummy_spec("path:/tmp/watcher", AdapterPreference::Native),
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
        proc_dir.path().join("rex-plugin.toml"),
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
            &dummy_spec("path:/tmp/daemon", AdapterPreference::Native),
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
fn dev_override_bypasses_lockfile_and_points_manifest_to_local_checkout() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/tool")).unwrap();
    fs::write(
        upstream.path().join("rex-plugin.toml"),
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
        dev_plugin.join("rex-plugin.toml"),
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
            "schema = 1\n[settings]\ndev_dir = \"{}\"\n[plugins.tool]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[settings]\ndev_dir = \"{}\"\n[plugins.tool]\nsource = \"git:{}\"\ndev = true\n",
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
fn include_fragments_merge_deterministically_and_reject_duplicates() {
    let work = TempDir::new().unwrap();
    let dir = work.path().join("plugins.d");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("10-alpha.toml"),
        "[plugins.alpha]\nsource = \"github:alice/alpha\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("20-beta.toml"),
        "[plugins.beta]\nsource = \"github:alice/beta\"\n",
    )
    .unwrap();

    let cfg_path = work.path().join("plugins.toml");
    fs::write(&cfg_path, "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n").unwrap();
    let cfg = load_user_config(&cfg_path).unwrap();
    let keys: Vec<&str> = cfg.plugins.keys().map(PluginId::as_str).collect();
    assert_eq!(keys, vec!["alpha", "beta"]);

    // Duplicate ID across fragment and main config must fail.
    fs::write(
        &cfg_path,
        "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n[plugins.alpha]\nsource = \"github:bob/alpha\"\n",
    )
    .unwrap();
    assert!(matches!(
        load_user_config(&cfg_path),
        Err(RexipeError::Config(msg)) if msg.contains("duplicate plugin 'alpha'")
    ));
}

#[test]
fn transitive_dependencies_sync_lock_order_and_detect_conflicts() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rex-plugin.toml"),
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
        app_repo.path().join("rex-plugin.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[dependencies.core-lib]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n[plugins.core-lib]\nsource = \"github:other/core-lib\"\n",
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
        plugin_dir.join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.rel-plugin]\nsource = \"path:{}\"\n",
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
        bad_plugin.join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.bad-rel]\nsource = \"path:{}\"\n",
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
fn concurrent_sync_and_update_across_multiple_git_plugins() {
    let mut cfg = String::from("schema = 1\n");
    let mut repos = Vec::new();
    for name in ["p-one", "p-two", "p-three"] {
        let repo = TempDir::new().unwrap();
        init_local_git_repo(repo.path());
        fs::write(repo.path().join("init.lua"), "return {}\n").unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-m", "init"]);
        cfg.push_str(&format!(
            "[plugins.{name}]\nsource = \"git:{}\"\n",
            repo.path().display()
        ));
        repos.push(repo);
    }

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(&cfg_path, &cfg).unwrap();

    let sync_report = cmd_sync(&paths, false, true).unwrap();
    assert_eq!(sync_report.synced.len(), 3);
    let update_report = cmd_update(&paths, None, true).unwrap();
    assert_eq!(update_report.updated.len(), 3);
}

#[test]
fn transactional_sync_auto_rolls_back_on_failed_rex_config_check() {
    let work = TempDir::new().unwrap();
    let plugin_dir = work.path().join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("init.lua"), "return {}\n").unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: data_dir.clone(),
    };

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\nopts = {{ v = 1 }}\n",
            plugin_dir.display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let good_manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(good_manifest.contains("v = 1,"));

    let bin_dir = work.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_rex = bin_dir.join("rex");
    fs::write(
        &fake_rex,
        "#!/bin/sh\nif [ \"$1\" = \"config\" ] && [ \"$2\" = \"check\" ]; then\n  echo \"boom\" >&2\n  exit 1\nfi\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_rex).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_rex, perms).unwrap();
    }

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\nopts = {{ v = 2 }}\n",
            plugin_dir.display()
        ),
    )
    .unwrap();
    let new_path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .env("PATH", new_path)
        .args([
            "--config",
            &cfg_path.to_string_lossy(),
            "--lockfile",
            &lock_path.to_string_lossy(),
            "--data-dir",
            &data_dir.to_string_lossy(),
            "sync",
        ])
        .output()
        .expect("rexipe binary must run");
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("rolled back"), "stderr was: {stderr}");

    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        good_manifest
    );
}

#[test]
fn manual_rollback_restores_manifest_lockfile_and_git_checkout() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join("init.lua"), "return { v = 1 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);
    let rev_v1 = String::from_utf8(
        Command::new("git")
            .current_dir(upstream.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let manifest_v1 = fs::read_to_string(paths.manifest_path()).unwrap();
    let lock_v1 = fs::read_to_string(&lock_path).unwrap();

    fs::write(upstream.path().join("init.lua"), "return { v = 2 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v2"]);
    cmd_update(&paths, None, true).unwrap();
    let lock_v2 = fs::read_to_string(&lock_path).unwrap();
    assert_ne!(lock_v1, lock_v2);

    let report = cmd_rollback(&paths, true).unwrap();
    assert!(report.manifest_restored);
    assert!(report.lockfile_restored);
    assert_eq!(report.checkouts_restored, vec!["app"]);
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_v1
    );
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_v1);

    let head = String::from_utf8(
        Command::new("git")
            .current_dir(paths.store_dir().join("app"))
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(head, rev_v1);

    cmd_update(&paths, None, true).unwrap();
    cmd_sync(&paths, true, true).unwrap();
    cmd_rollback(&paths, true).unwrap();
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_v2);
    assert_eq!(
        fs::read_to_string(paths.store_dir().join("app/init.lua")).unwrap(),
        "return { v = 2 }\n"
    );
}

#[cfg(unix)]
#[test]
fn failed_update_restores_checkout_and_reports_incomplete_recovery() {
    use std::os::unix::fs::PermissionsExt;
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    let publish = |lua: &str| {
        fs::write(upstream.path().join("init.lua"), lua).unwrap();
        run_git(upstream.path(), &["add", "."]);
        run_git(upstream.path(), &["commit", "-m", "change"]);
    };
    publish("return {}");
    cmd_sync(&paths, false, true).unwrap();
    let lock = fs::read(&paths.lockfile_path).unwrap();
    let manifest = fs::read(paths.manifest_path()).unwrap();
    publish("error('bad plugin')");
    let rex = work.path().join("rex");
    fs::write(
        &rex,
        r#"#!/bin/sh
if [ "$1 $2" = 'config check' ]; then
    if [ "$BLOCK" = yes ]; then mv data/manifest.lua new.lua && mkdir data/manifest.lua; fi
    echo rejected >&2
    exit 1
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();
    for block in ["no", "yes"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .current_dir(work.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    work.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("BLOCK", block)
            .arg("--config")
            .arg(&paths.config_path)
            .arg("--lockfile")
            .arg(&paths.lockfile_path)
            .arg("--data-dir")
            .arg(&paths.data_dir)
            .arg("update")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && err.contains("rejected"),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(paths.store_dir().join("app/init.lua")).unwrap(),
            "return {}"
        );
        assert_eq!(fs::read(&paths.lockfile_path).unwrap(), lock);
        if block == "yes" {
            assert!(
                err.contains("manifest") && !err.contains("rolled back"),
                "{err}"
            );
        } else {
            assert_eq!(fs::read(paths.manifest_path()).unwrap(), manifest);
        }
    }
    fs::remove_dir(paths.manifest_path()).unwrap();
    fs::write(paths.manifest_path(), manifest).unwrap();
    fs::write(upstream.path().join("rex-plugin.toml"), "[broken").unwrap();
    publish("return {broken=true}");
    assert!(cmd_update(&paths, None, true).is_err());
    assert_eq!(
        fs::read_to_string(paths.store_dir().join("app/init.lua")).unwrap(),
        "return {}"
    );
}

#[test]
fn transitive_deps_survive_clean_and_pass_doctor_list_and_update() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rex-plugin.toml"),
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
        app_repo.path().join("rex-plugin.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[dependencies.core-lib]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n",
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
            fs::write(app.join("rex-plugin.toml"), "[broken").unwrap();
        }
        assert!(cmd_clean(&paths, true, false, &[]).is_err());
        assert!(paths.store_dir().join("core-lib/rex-plugin.toml").is_file());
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
fn remove_edits_included_fragment_file_and_rejects_readonly() {
    let work = TempDir::new().unwrap();
    let plugins_d = work.path().join("plugins.d");
    fs::create_dir_all(&plugins_d).unwrap();
    let frag_path = plugins_d.join("20-beta.toml");
    let beta_dir = work.path().join("beta");
    fs::create_dir_all(&beta_dir).unwrap();
    fs::write(beta_dir.join("init.lua"), "return {}\n").unwrap();

    fs::write(
        &frag_path,
        format!(
            "# keep comment\nschema = 1\n\n[plugins.beta]\nsource = \"path:{}\"\n",
            beta_dir.display()
        ),
    )
    .unwrap();
    let cfg_path = work.path().join("plugins.toml");
    fs::write(&cfg_path, "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n").unwrap();
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };

    cmd_sync(&paths, false, true).unwrap();
    cmd_remove(&paths, "beta", true).unwrap();
    let updated_frag = fs::read_to_string(&frag_path).unwrap();
    assert!(updated_frag.contains("# keep comment"));
    assert!(!updated_frag.contains("[plugins.beta]"));

    #[cfg(unix)]
    {
        let store_frag = work.path().join("store-frag.toml");
        fs::write(
            &store_frag,
            format!(
                "[plugins.gamma]\nsource = \"path:{}\"\n",
                beta_dir.display()
            ),
        )
        .unwrap();
        let link_frag = plugins_d.join("30-gamma.toml");
        std::os::unix::fs::symlink(&store_frag, &link_frag).unwrap();
        assert!(matches!(
            cmd_remove(&paths, "gamma", true),
            Err(RexipeError::Config(msg)) if msg.contains("read-only or a symlink")
        ));
    }
}

#[test]
fn process_lock_prevents_concurrent_access() {
    let dir = TempDir::new().unwrap();
    let guard = ProcessLock::acquire(dir.path()).unwrap();
    assert!(matches!(
        ProcessLock::try_acquire(dir.path()),
        Err(RexipeError::Runtime(msg)) if msg.contains("already in progress")
    ));
    drop(guard);
    assert!(ProcessLock::try_acquire(dir.path()).is_ok());
}

#[test]
fn build_preserves_and_builds_transitive_dependencies() {
    let dep_repo = TempDir::new().unwrap();
    init_local_git_repo(dep_repo.path());
    fs::create_dir_all(dep_repo.path().join("src/core-lib")).unwrap();
    fs::write(
        dep_repo.path().join("rex-plugin.toml"),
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
        app_repo.path().join("rex-plugin.toml"),
        format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"src/app/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo app > app.txt\"\n[dependencies.core-lib]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\n",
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
fn update_downloads_new_release_asset_and_clones_uncloned_sibling() {
    let work = TempDir::new().unwrap();
    let asset_v1 = work.path().join("tool-v1");
    let asset_v2 = work.path().join("tool-v2");
    fs::write(&asset_v1, "#!/bin/sh\necho v1\n").unwrap();
    fs::write(&asset_v2, "#!/bin/sh\necho v2\n").unwrap();
    let sha_v1 = sha256_file(&asset_v1).unwrap();
    let sha_v2 = sha256_file(&asset_v2).unwrap();
    let platform = current_platform_key();

    let tool_repo = TempDir::new().unwrap();
    init_local_git_repo(tool_repo.path());
    fs::write(
        tool_repo.path().join("rex-plugin.toml"),
        format!(
            "schema = 1\nname = \"tool\"\n[[blocks]]\nname = \"tool\"\ncommand = [\"$BIN_DIR/tool\"]\nenabled = false\n[release.assets.\"{platform}\"]\nurl = \"file://{}\"\nsha256 = \"sha256:{sha_v1}\"\ndest = \"bin/tool\"\n",
            asset_v1.display()
        ),
    )
    .unwrap();
    run_git(tool_repo.path(), &["add", "."]);
    run_git(tool_repo.path(), &["commit", "-m", "v1"]);

    let sibling_repo = TempDir::new().unwrap();
    init_local_git_repo(sibling_repo.path());
    fs::write(sibling_repo.path().join("init.lua"), "return {}\n").unwrap();
    run_git(sibling_repo.path(), &["add", "."]);
    run_git(sibling_repo.path(), &["commit", "-m", "sibling"]);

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
            "schema = 1\n[plugins.tool]\nsource = \"git:{}\"\n",
            tool_repo.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let dest = paths
        .plugin_data_dir(&PluginId::new("tool").unwrap())
        .join("bin/tool");
    assert_eq!(sha256_file(&dest).unwrap(), sha_v1);
    let lock1 = load_lockfile(&lock_path).unwrap().unwrap();
    let locked_tool = lock1.find(&PluginId::new("tool").unwrap()).unwrap();
    assert_eq!(
        locked_tool
            .release_assets
            .get(&platform)
            .map(String::as_str),
        Some(format!("sha256:{sha_v1}").as_str())
    );

    // Tampering with release_assets in lockfile must fail --locked sync and doctor.
    let mut tampered = lock1.clone();
    tampered.plugin[0]
        .release_assets
        .insert(platform.clone(), format!("sha256:{}", "0".repeat(64)));
    fs::write(&lock_path, tampered.to_toml_string().unwrap()).unwrap();
    assert!(matches!(
        cmd_sync(&paths, true, true),
        Err(RexipeError::Drift(msg)) if msg.contains("release asset sha256 drift")
    ));
    let doc_drift = cmd_doctor(&paths).unwrap();
    assert!(doc_drift
        .issues
        .iter()
        .any(|i| i.contains("release_assets lockfile drift")));
    fs::write(&lock_path, lock1.to_toml_string().unwrap()).unwrap();

    // Publish v2 asset and add an uncloned sibling, then run targeted update on tool.
    fs::write(
        tool_repo.path().join("rex-plugin.toml"),
        format!(
            "schema = 1\nname = \"tool\"\n[[blocks]]\nname = \"tool\"\ncommand = [\"$BIN_DIR/tool\"]\nenabled = false\n[release.assets.\"{platform}\"]\nurl = \"file://{}\"\nsha256 = \"sha256:{sha_v2}\"\ndest = \"bin/tool\"\n",
            asset_v2.display()
        ),
    )
    .unwrap();
    run_git(tool_repo.path(), &["add", "."]);
    run_git(tool_repo.path(), &["commit", "-m", "v2"]);

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.tool]\nsource = \"git:{}\"\n[plugins.sibling]\nsource = \"git:{}\"\n",
            tool_repo.path().display(),
            sibling_repo.path().display()
        ),
    )
    .unwrap();

    cmd_update(&paths, Some("tool"), true).unwrap();
    assert_eq!(sha256_file(&dest).unwrap(), sha_v2);
    assert!(paths.store_dir().join("sibling/init.lua").is_file());
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains("id = \"sibling\""));
    assert!(manifest.contains("id = \"tool\""));
}

#[test]
fn add_and_remove_roll_back_config_edits_on_sync_failure() {
    let work = TempDir::new().unwrap();
    let good_dir = work.path().join("good");
    fs::create_dir_all(&good_dir).unwrap();
    fs::write(good_dir.join("init.lua"), "return {}\n").unwrap();

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data"),
    };
    let initial_cfg = format!(
        "schema = 1\n[plugins.good]\nsource = \"path:{}\"\n",
        good_dir.display()
    );
    fs::write(&cfg_path, &initial_cfg).unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // Failing add (missing path directory) must restore plugins.toml unchanged.
    let missing_dir = work.path().join("does-not-exist");
    let add_err = cmd_add(
        &paths,
        &format!("path:{}", missing_dir.display()),
        Some("bad"),
        None,
        None,
        true,
    )
    .unwrap_err();
    assert!(add_err.to_string().contains("rolled back"), "{add_err}");
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), initial_cfg);

    // Failing remove (remaining plugin depends on removed plugin) must restore plugins.toml.
    let dependent_dir = work.path().join("dep-app");
    fs::create_dir_all(&dependent_dir).unwrap();
    fs::write(dependent_dir.join("init.lua"), "return {}\n").unwrap();
    let paired_cfg = format!(
        "schema = 1\n[plugins.good]\nsource = \"path:{}\"\n[plugins.dep-app]\nsource = \"path:{}\"\ndeps = [\"good\"]\n",
        good_dir.display(),
        dependent_dir.display()
    );
    fs::write(&cfg_path, &paired_cfg).unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let rem_err = cmd_remove(&paths, "good", true).unwrap_err();
    assert!(rem_err.to_string().contains("rolled back"), "{rem_err}");
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), paired_cfg);
}

#[test]
fn transitive_dependency_semver_conflicts_and_intersections() {
    let lib_repo = TempDir::new().unwrap();
    init_local_git_repo(lib_repo.path());
    fs::create_dir_all(lib_repo.path().join("src/lib")).unwrap();
    fs::write(
        lib_repo.path().join("rex-plugin.toml"),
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
            repo.path().join("rex-plugin.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\n[lua]\nentry = \"src/{name}/init.lua\"\npaths = [\"src\"]\n[dependencies.lib]\nsource = \"git:{}\"\nversion = \"{ver}\"\n",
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
            "schema = 1\n[plugins.app-a]\nsource = \"git:{}\"\n[plugins.app-b]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.app-a]\nsource = \"git:{}\"\n[plugins.app-c]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.demo]\nsource = \"git:{}\"\nversion = \"^1.0\"\n",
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
fn remove_many_removes_multiple_plugins_in_one_transaction() {
    let work = TempDir::new().unwrap();
    let a_dir = work.path().join("alpha");
    let b_dir = work.path().join("beta");
    let c_dir = work.path().join("gamma");
    for d in [&a_dir, &b_dir, &c_dir] {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("init.lua"), "return {}\n").unwrap();
    }

    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"path:{}\"\n[plugins.beta]\nsource = \"path:{}\"\n[plugins.gamma]\nsource = \"path:{}\"\n",
            a_dir.display(),
            b_dir.display(),
            c_dir.display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let report =
        cmd_remove_many(&paths, &["alpha".to_string(), "gamma".to_string()], true).unwrap();
    assert_eq!(report.synced, vec!["beta"]);
    let cfg = load_user_config(&cfg_path).unwrap();
    let remaining: Vec<&str> = cfg.plugins.keys().map(PluginId::as_str).collect();
    assert_eq!(remaining, vec!["beta"]);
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
    let mut explicit_amber = dummy_spec("github:alice/only-in-lua", AdapterPreference::Amber);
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
            adapter: AdapterKind::Amber,
            ..
        })
    ));

    // When rex/lua has a module, auto-detection picks rex/lua.
    fs::write(rex_lua_dir.path().join("rex/lua/only-in-lua.lua"), "return {}").unwrap();
    let res = registry
        .resolve(
            &PluginId::new("only-in-lua").unwrap(),
            &dummy_spec("github:alice/only-in-lua", AdapterPreference::Auto),
            rex_lua_dir.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Amber);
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
            &dummy_spec("github:arrokh/rex-annotation", AdapterPreference::Auto),
            lua_and_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Amber);
    assert_eq!(res.lua_paths, vec![lua_and_rex.path().join("lua")]);
    assert_eq!(res.entry.as_deref(), Some("rex-annotation"));
    assert_eq!(res.name, "arrokh/rex-annotation");

    // 3. Single-file rex/<main>.lua fallback when neither rex/lua nor lua exists.
    let single_rex = TempDir::new().unwrap();
    fs::create_dir_all(single_rex.path().join("rex")).unwrap();
    fs::write(single_rex.path().join("rex/my_single.lua"), "return {}").unwrap();
    let mut spec = dummy_spec("github:alice/my_single.rex", AdapterPreference::Auto);
    let res = registry
        .resolve(
            &PluginId::new("custom-id").unwrap(),
            &spec,
            single_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Amber);
    assert_eq!(res.lua_paths, vec![single_rex.path().join("rex")]);
    assert_eq!(res.entry.as_deref(), Some("my_single"));
    assert_eq!(res.name, "alice/my_single.rex");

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
    assert_eq!(res.adapter, AdapterKind::Amber);
    assert_eq!(res.entry.as_deref(), Some("pkg.tool"));
    assert_eq!(res.module_prefixes, vec!["pkg"]);

    // 4. Calibration: a repo with root init.lua and non-Lua files under rex/ must resolve as Raw, not Amber.
    let raw_with_rex_assets = TempDir::new().unwrap();
    fs::write(raw_with_rex_assets.path().join("init.lua"), "return {}").unwrap();
    fs::create_dir_all(raw_with_rex_assets.path().join("rex")).unwrap();
    fs::write(raw_with_rex_assets.path().join("rex/README.md"), "docs").unwrap();
    let res = registry
        .resolve(
            &PluginId::new("raw-assets").unwrap(),
            &dummy_spec("github:alice/raw-assets", AdapterPreference::Auto),
            raw_with_rex_assets.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Raw);
    assert_eq!(res.entry.as_deref(), Some("init"));

    // 5. Calibration: a repo with rex-plugin.toml and rex/foo.lua still resolves as Native first.
    let native_with_rex = TempDir::new().unwrap();
    fs::create_dir_all(native_with_rex.path().join("rex")).unwrap();
    fs::write(native_with_rex.path().join("rex/foo.lua"), "return {}").unwrap();
    fs::write(
        native_with_rex.path().join("rex-plugin.toml"),
        "schema = 1\nname = \"native-first\"\n[lua]\nentry = \"rex/foo.lua\"\npaths = [\"rex\"]\n",
    )
    .unwrap();
    let res = registry
        .resolve(
            &PluginId::new("native-first").unwrap(),
            &dummy_spec("github:alice/native-first", AdapterPreference::Auto),
            native_with_rex.path(),
            data.path(),
            cfg_dir.path(),
        )
        .unwrap();
    assert_eq!(res.adapter, AdapterKind::Native);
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
            "schema = 1\n[settings]\nauto_reload = false\nui_actions = false\n[plugins.roadmap]\nsource = \"git:{}@panes/roadmap\"\nversion = \"{tag_commit}\"\nmain = \"agent_roadmap\"\nopts = {{ title = \"Roadmap\" }}\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let lock = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    let entry = lock.find(&PluginId::new("roadmap").unwrap()).unwrap();
    assert_eq!(entry.rev, tag_commit);
    assert_eq!(entry.subdir, "panes/roadmap");
    assert_eq!(entry.adapter, AdapterKind::Amber);

    let checkout_dir = paths.store_dir().join("roadmap");
    let module_dir = checkout_dir.join("panes/roadmap");
    assert_eq!(
        rexipe::git::GitRunner::rev_parse_head(&checkout_dir).unwrap(),
        tag_commit
    );

    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains(&format!("commit = \"{tag_commit}\"")));
    assert!(manifest.contains(&format!(
        "checkout_dir = \"{}\"",
        checkout_dir.display()
    )));
    assert!(manifest.contains(&format!(
        "module_dir = \"{}\"",
        module_dir.display()
    )));
    assert!(manifest.contains("entry = \"agent_roadmap\""));
    assert!(manifest.contains(&format!("lua_paths = {{ \"{}\" }}", module_dir.join("rex").display())));

    // Locked sync stays reproducible at that exact commit.
    cmd_sync(&paths, true, true).unwrap();

    // 2. Contrast: switching to version = "release" in rexipe resolves origin/release (branch_commit),
    // confirming why migration instructions require exact commit pinning first.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[settings]\nauto_reload = false\nui_actions = false\n[plugins.roadmap]\nsource = \"git:{}@panes/roadmap\"\nversion = \"release\"\nmain = \"agent_roadmap\"\nopts = {{ title = \"Roadmap\" }}\n",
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
fn outdated_fetches_each_checkout_at_most_once_and_preserves_head() {
    use rexipe::commands::cmd_outdated_with_sink;
    use rexipe::progress::{ProgressEvent, ProgressSink};

    struct CollectSink(Vec<ProgressEvent>);
    impl ProgressSink for CollectSink {
        fn emit(&mut self, event: ProgressEvent) {
            self.0.push(event);
        }
    }

    let work = TempDir::new().unwrap();
    let up_a = work.path().join("up-a");
    let up_b = work.path().join("up-b");
    for repo in [&up_a, &up_b] {
        fs::create_dir_all(repo).unwrap();
        init_local_git_repo(repo);
        fs::write(repo.join("init.lua"), "return { v = 1 }\n").unwrap();
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-m", "v1"]);
    }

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
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\n[plugins.beta]\nsource = \"git:{}\"\n",
            up_a.display(),
            up_b.display(),
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let head_a = Command::new("git")
        .current_dir(paths.store_dir().join("alpha"))
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout;
    let head_b = Command::new("git")
        .current_dir(paths.store_dir().join("beta"))
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout;

    fs::write(up_a.join("init.lua"), "return { v = 2 }\n").unwrap();
    run_git(&up_a, &["add", "."]);
    run_git(&up_a, &["commit", "-m", "v2"]);

    let mut sink = CollectSink(Vec::new());
    let entries = cmd_outdated_with_sink(&paths, &mut sink).unwrap();
    assert_eq!(entries.len(), 2);
    let alpha_entry = entries.iter().find(|e| e.id == "alpha").unwrap();
    let beta_entry = entries.iter().find(|e| e.id == "beta").unwrap();
    assert!(alpha_entry.outdated);
    assert!(!beta_entry.outdated);

    for id in ["alpha", "beta"] {
        let fetch_count = sink
            .0
            .iter()
            .filter(|ev| matches!(ev, ProgressEvent::StageStart { id: ev_id, stage } if ev_id == id && stage == "fetch"))
            .count();
        assert_eq!(fetch_count, 1, "expected exactly 1 fetch for {id}");
    }

    assert_eq!(
        Command::new("git")
            .current_dir(paths.store_dir().join("alpha"))
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
        head_a,
        "outdated must not move alpha HEAD"
    );
    assert_eq!(
        Command::new("git")
            .current_dir(paths.store_dir().join("beta"))
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
        head_b,
        "outdated must not move beta HEAD"
    );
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
        doc2.issues.iter().any(|i| i.contains("manager worker binary missing at /no-such-path/rexipe")),
        "{:?}",
        doc2.issues
    );
}
