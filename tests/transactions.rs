mod support;

use rexipe::commands::{
    apply_version, cmd_add_declared, cmd_init, cmd_remove, cmd_remove_many, cmd_rollback, cmd_sync,
    cmd_update, load_user_config, preview_version, RuntimePaths,
};
use rexipe::error::{RexipeError, RollbackStatus};
use rexipe::git::GitRunner;
use rexipe::model::source::PluginId;
use rexipe::progress::NoopSink;
use std::{fs, path::Path, process::Command};
use support::init_local_git_repo;
use tempfile::TempDir;

fn paths(root: &Path) -> RuntimePaths {
    RuntimePaths {
        config_path: root.join("plugins.toml"),
        lockfile_path: root.join("plugins.lock"),
        data_dir: root.join("data"),
    }
}

#[test]
fn second_fragment_edit_failure_restores_first() {
    let tmp = TempDir::new().unwrap();
    let paths = paths(tmp.path());
    let first = tmp.path().join("a.toml");
    let second = tmp.path().join("b.toml");
    let before = "[plugins.first]\nsource='path:./first'\nadapter='lua-file'\nentry='init.lua'\n";
    fs::write(&first, before).unwrap();
    fs::write(&second, "plugins={second={source='path:./second',adapter='lua-file',entry='init.lua'}}\n").unwrap();
    fs::write(
        &paths.config_path,
        "schema=1\ninclude=['a.toml','b.toml']\n",
    )
    .unwrap();
    let err = cmd_remove_many(&paths, &["first", "second"], true).unwrap_err();
    let rollback = err.rollback_outcome().unwrap();
    assert_eq!(rollback.status, RollbackStatus::Restored);
    assert_eq!(
        rollback.files_restored.as_slice(),
        std::slice::from_ref(&first)
    );
    assert_eq!(fs::read_to_string(first).unwrap(), before);
}

#[test]
fn init_restores_user_lua_when_sync_fails() {
    let tmp = TempDir::new().unwrap();
    let paths = paths(tmp.path());
    let init = tmp.path().join("init.lua");
    fs::write(&init, "return {}\n").unwrap();
    fs::write(&paths.config_path, "schema = 'invalid'\n").unwrap();
    let err = cmd_init(&paths, false).unwrap_err();
    assert_eq!(
        err.rollback_outcome().unwrap().status,
        RollbackStatus::Restored
    );
    assert_eq!(fs::read_to_string(init).unwrap(), "return {}\n");
}

#[test]
fn failed_service_cleanup_leaves_committed_config_and_retryable_unit() {
    let tmp = TempDir::new().unwrap();
    let paths = paths(tmp.path());
    let unit = tmp.path().join(if cfg!(target_os = "macos") {
        "Library/LaunchAgents/dev.rexipe.service.demo.plist"
    } else {
        "systemd/user/rexipe-demo.service"
    });
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "unit").unwrap();
    fs::write(
        &paths.config_path,
        "schema=1\n[plugins.demo]\nsource='path:./demo'\nadapter='lua-file'\nentry='init.lua'\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("PATH", tmp.path())
        .arg("--config")
        .arg(&paths.config_path)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .args(["--json-events", "remove", "demo", "--no-reload"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let record: serde_json::Value = serde_json::from_slice(
        out.stdout
            .split(|b| *b == b'\n')
            .rfind(|l| !l.is_empty())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(record["error"]["code"], "post_commit");
    assert_eq!(record["post_commit"]["failures"][0]["id"], "demo");
    assert!(record["rollback"].is_null());
    assert!(unit.is_file());
    assert!(!fs::read_to_string(&paths.config_path)
        .unwrap()
        .contains("demo"));
    assert!(paths.manifest_path().is_file());
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn init_version_fixture() -> (
    TempDir,
    TempDir,
    RuntimePaths,
    std::path::PathBuf,
    String,
    String,
) {
    let upstream = TempDir::new().unwrap();
    run_git(upstream.path(), &["init", "-b", "main"]);
    run_git(upstream.path(), &["config", "user.name", "rexipe-test"]);
    run_git(
        upstream.path(),
        &["config", "user.email", "test@rexipe.local"],
    );
    let entry = upstream.path().join("init.lua");
    fs::write(&entry, "return { v = 1 }\n").unwrap();
    run_git(upstream.path(), &["add", "init.lua"]);
    run_git(upstream.path(), &["commit", "-m", "v1.0.0"]);
    run_git(upstream.path(), &["tag", "v1.0.0"]);
    let rev_v1 = run_git(upstream.path(), &["rev-parse", "HEAD"]);

    run_git(upstream.path(), &["switch", "-c", "next"]);
    fs::write(&entry, "return { v = 2 }\n").unwrap();
    run_git(upstream.path(), &["commit", "-am", "next branch"]);
    let rev_next = run_git(upstream.path(), &["rev-parse", "HEAD"]);
    run_git(upstream.path(), &["switch", "main"]);

    let work = TempDir::new().unwrap();
    let paths = paths(work.path());
    let fragment = work.path().join("plugins.d/sample.toml");
    fs::create_dir_all(fragment.parent().unwrap()).unwrap();
    fs::write(
        &paths.config_path,
        "schema = 1\ninclude = [\"plugins.d/*.toml\"]\n",
    )
    .unwrap();
    fs::write(
        &fragment,
        format!(
            "# header comment\n[plugins.sample]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nversion = \"^1.0\" # target comment\n\n[plugins.sample.opts]\nkeep = true\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );
    (upstream, work, paths, fragment, rev_v1, rev_next)
}

#[test]
fn version_rollback_restores_included_target_and_survives_sync_and_locked_sync() {
    let (_upstream, _work, paths, fragment, rev_v1, rev_next) = init_version_fixture();
    let lock_v1 = fs::read_to_string(&paths.lockfile_path).unwrap();
    let manifest_v1 = fs::read_to_string(paths.manifest_path()).unwrap();

    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_next
    );
    assert!(paths.previous_rollback_path().is_file());

    let edited_fragment = format!(
        "{}\n# trailing user note\nextra_opt = 42\n",
        fs::read_to_string(&fragment).unwrap().trim_end()
    );
    fs::write(&fragment, &edited_fragment).unwrap();

    let report = cmd_rollback(&paths, true).unwrap();
    assert!(report.manifest_restored);
    assert!(report.lockfile_restored);
    assert_eq!(report.declarations_restored, vec![fragment.clone()]);
    assert_eq!(report.checkouts_restored, vec!["sample"]);
    assert!(!paths.previous_rollback_path().exists());

    let restored_fragment = fs::read_to_string(&fragment).unwrap();
    assert!(restored_fragment.contains("# header comment"));
    assert!(restored_fragment.contains("version = \"^1.0\" # target comment"));
    assert!(!restored_fragment.contains("branch ="));
    assert!(restored_fragment.contains("# trailing user note"));
    assert!(restored_fragment.contains("extra_opt = 42"));
    assert_eq!(fs::read_to_string(&paths.lockfile_path).unwrap(), lock_v1);
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_v1
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );

    let second = cmd_rollback(&paths, true).unwrap();
    assert!(second.declarations_restored.is_empty());
    assert!(!second.lockfile_restored);
    assert!(second.checkouts_restored.is_empty());
    assert_eq!(fs::read_to_string(&fragment).unwrap(), restored_fragment);

    cmd_sync(&paths, false, true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );
    assert_eq!(fs::read_to_string(&paths.lockfile_path).unwrap(), lock_v1);
    cmd_sync(&paths, true, true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );
    assert_eq!(fs::read_to_string(&paths.lockfile_path).unwrap(), lock_v1);
}

#[test]
fn subsequent_commit_clears_stale_rollback_target_metadata() {
    let (_upstream, _work, paths, fragment, _rev_v1, rev_next) = init_version_fixture();
    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();
    assert!(paths.previous_rollback_path().is_file());

    cmd_update(&paths, None, true).unwrap();
    assert!(!paths.previous_rollback_path().exists());

    let report = cmd_rollback(&paths, true).unwrap();
    assert!(report.declarations_restored.is_empty());
    let decl = fs::read_to_string(&fragment).unwrap();
    assert!(decl.contains("branch = \"next\""));
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_next
    );
}

#[test]
fn rollback_aborts_cleanly_on_conflicting_target_edit_or_moved_include() {
    let (_upstream, _work, paths, fragment, _rev_v1, rev_next) = init_version_fixture();
    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();

    let manual = fs::read_to_string(&fragment)
        .unwrap()
        .replace("branch = \"next\"", "version = \"v1.0.0\"");
    fs::write(&fragment, &manual).unwrap();
    let lock_before = fs::read_to_string(&paths.lockfile_path).unwrap();
    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    let meta_before = fs::read_to_string(paths.previous_rollback_path()).unwrap();

    let err = cmd_rollback(&paths, true).unwrap_err();
    assert!(matches!(err, RexipeError::Drift(_)), "got {err:?}");
    assert_eq!(fs::read_to_string(&fragment).unwrap(), manual);
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        lock_before
    );
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read_to_string(paths.previous_rollback_path()).unwrap(),
        meta_before
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_next
    );

    let (_upstream2, work2, paths2, fragment2, _rev_v1_2, rev_next_2) = init_version_fixture();
    let plan2 = preview_version(&paths2, "sample", None, Some("next")).unwrap();
    apply_version(&paths2, &plan2, true, &mut sink).unwrap();
    let moved = work2.path().join("plugins.d/moved.toml");
    fs::rename(&fragment2, &moved).unwrap();
    let lock_before2 = fs::read_to_string(&paths2.lockfile_path).unwrap();
    let manifest_before2 = fs::read_to_string(paths2.manifest_path()).unwrap();

    let err2 = cmd_rollback(&paths2, true).unwrap_err();
    assert!(matches!(err2, RexipeError::Drift(_)), "got {err2:?}");
    assert!(moved.is_file());
    assert!(!fragment2.exists());
    assert_eq!(
        fs::read_to_string(&paths2.lockfile_path).unwrap(),
        lock_before2
    );
    assert_eq!(
        fs::read_to_string(paths2.manifest_path()).unwrap(),
        manifest_before2
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths2.store_dir().join("sample")).unwrap(),
        rev_next_2
    );
}

#[cfg(unix)]
#[test]
fn rollback_aborts_on_readonly_declaration_without_touching_state() {
    use std::os::unix::fs::PermissionsExt;

    let (_upstream, _work, paths, fragment, _rev_v1, rev_next) = init_version_fixture();
    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();

    let decl_before = fs::read_to_string(&fragment).unwrap();
    let lock_before = fs::read_to_string(&paths.lockfile_path).unwrap();
    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    let meta_before = fs::read_to_string(paths.previous_rollback_path()).unwrap();

    fs::set_permissions(&fragment, fs::Permissions::from_mode(0o444)).unwrap();
    let err = cmd_rollback(&paths, true).unwrap_err();
    fs::set_permissions(&fragment, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(matches!(err, RexipeError::Config(_)), "got {err:?}");
    assert_eq!(fs::read_to_string(&fragment).unwrap(), decl_before);
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        lock_before
    );
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read_to_string(paths.previous_rollback_path()).unwrap(),
        meta_before
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_next
    );
}

#[test]
fn legacy_previous_generation_without_rollback_metadata_restores_generation() {
    let (_upstream, _work, paths, fragment, rev_v1, _rev_next) = init_version_fixture();
    let lock_v1 = fs::read_to_string(&paths.lockfile_path).unwrap();
    let manifest_v1 = fs::read_to_string(paths.manifest_path()).unwrap();

    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();
    let decl_after_apply = fs::read_to_string(&fragment).unwrap();

    fs::remove_file(paths.previous_rollback_path()).unwrap();

    let report = cmd_rollback(&paths, true).unwrap();
    assert!(report.manifest_restored);
    assert!(report.lockfile_restored);
    assert!(report.declarations_restored.is_empty());
    assert_eq!(report.checkouts_restored, vec!["sample"]);
    assert_eq!(fs::read_to_string(&fragment).unwrap(), decl_after_apply);
    assert_eq!(fs::read_to_string(&paths.lockfile_path).unwrap(), lock_v1);
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_v1
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );
}

#[cfg(unix)]
#[test]
fn failed_rex_check_during_rollback_restores_declaration_lock_manifest_checkout_and_metadata() {
    use std::os::unix::fs::PermissionsExt;

    let (_upstream, work, paths, fragment, _rev_v1, rev_next) = init_version_fixture();
    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();

    let decl_before = fs::read_to_string(&fragment).unwrap();
    let lock_before = fs::read_to_string(&paths.lockfile_path).unwrap();
    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    let meta_before = fs::read_to_string(paths.previous_rollback_path()).unwrap();

    let rex = work.path().join("rex");
    fs::write(
        &rex,
        "#!/bin/sh\nif [ \"$1 $2\" = \"config check\" ]; then echo 'bad config' >&2; exit 1; fi\n",
    )
    .unwrap();
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .arg("--config")
        .arg(&paths.config_path)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .arg("--json-events")
        .arg("rollback")
        .env("REXIPE_REX_BIN", &rex)
        .env_remove("REX_SERVER")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last["ok"], false, "{last}");
    assert_eq!(last["rollback"]["status"], "restored", "{last}");

    assert_eq!(fs::read_to_string(&fragment).unwrap(), decl_before);
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        lock_before
    );
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read_to_string(paths.previous_rollback_path()).unwrap(),
        meta_before
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_next
    );
}

#[cfg(unix)]
#[test]
fn failed_rex_check_during_subsequent_sync_restores_previous_rollback_metadata() {
    use std::os::unix::fs::PermissionsExt;

    let (_upstream, work, paths, fragment, _rev_v1, _rev_next) = init_version_fixture();
    let plan = preview_version(&paths, "sample", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &plan, true, &mut sink).unwrap();
    let meta_before = fs::read_to_string(paths.previous_rollback_path()).unwrap();

    let rex = work.path().join("rex");
    fs::write(
        &rex,
        "#!/bin/sh\nif [ \"$1 $2\" = \"config check\" ]; then echo 'sync rejected' >&2; exit 1; fi\n",
    )
    .unwrap();
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .arg("--config")
        .arg(&paths.config_path)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .arg("--json-events")
        .arg("sync")
        .env("REXIPE_REX_BIN", &rex)
        .env_remove("REX_SERVER")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(
        fs::read_to_string(paths.previous_rollback_path()).unwrap(),
        meta_before
    );

    let report = cmd_rollback(&paths, true).unwrap();
    assert_eq!(report.declarations_restored, vec![fragment.clone()]);
    assert!(fs::read_to_string(&fragment)
        .unwrap()
        .contains("version = \"^1.0\""));
}

#[test]
fn rollback_restores_default_target_and_rejects_corrupt_metadata() {
    let (_upstream, _work, paths, fragment, rev_v1, _rev_next) = init_version_fixture();
    let mut sink = NoopSink;

    let to_default = preview_version(&paths, "sample", None, None).unwrap();
    apply_version(&paths, &to_default, true, &mut sink).unwrap();
    let default_decl = fs::read_to_string(&fragment).unwrap();
    assert!(!default_decl.contains("version ="));
    assert!(!default_decl.contains("branch ="));

    let to_next = preview_version(&paths, "sample", None, Some("next")).unwrap();
    apply_version(&paths, &to_next, true, &mut sink).unwrap();
    assert!(fs::read_to_string(&fragment)
        .unwrap()
        .contains("branch = \"next\""));

    let report = cmd_rollback(&paths, true).unwrap();
    assert_eq!(report.declarations_restored, vec![fragment.clone()]);
    let after_rollback = fs::read_to_string(&fragment).unwrap();
    assert!(!after_rollback.contains("version ="));
    assert!(!after_rollback.contains("branch ="));
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap(),
        rev_v1
    );
    cmd_sync(&paths, false, true).unwrap();
    cmd_sync(&paths, true, true).unwrap();

    for malformed in [
        "",
        "schema = 1\n",
        "schema = 1\ntarget_edits = []\n",
        "schema = 99\n",
    ] {
        fs::write(paths.previous_rollback_path(), malformed).unwrap();
        let err = cmd_rollback(&paths, true).unwrap_err();
        assert!(matches!(err, RexipeError::Drift(_)), "got {err:?}");
        assert_eq!(fs::read_to_string(&fragment).unwrap(), after_rollback);
    }
}

#[test]
fn sync_locked_never_writes_config_or_lockfile_on_missing_lock() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("plugins.toml");
    let lock_path = tmp.path().join("plugins.lock");
    let data_dir = tmp.path().join("data");

    fs::write(
        &cfg_path,
        "schema = 1\n[plugins.remote]\nsource = \"github:alice/remote\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
    fs::write(
        &paths.config_path,
        "schema = 1\ninclude = [\"sample.toml\"]\n",
    )
    .unwrap();
    fs::write(
        &fragment,
        format!(
            "[plugins.sample]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nversion = \"^1.2\" # keep this comment\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let head =
        || rexipe::git::GitRunner::rev_parse_head(&paths.store_dir().join("sample")).unwrap();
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
            "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nopts = {{ v = 1 }}\n",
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
            "schema = 1\n[plugins.demo]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nopts = {{ v = 2 }}\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"app\"\n[lua]\nentry = \"init.lua\"\npaths = [\".\"]\n",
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
    fs::write(upstream.path().join("rexipe.toml"), "[broken").unwrap();
    publish("return {broken=true}");
    assert!(cmd_update(&paths, None, true).is_err());
    assert_eq!(
        fs::read_to_string(paths.store_dir().join("app/init.lua")).unwrap(),
        "return {}"
    );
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
        "schema = 1\n[plugins.good]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
        good_dir.display()
    );
    fs::write(&cfg_path, &initial_cfg).unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // Probe succeeds, then sync fails because the native manifest names a missing dependency.
    let bad_dir = work.path().join("bad");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join("init.lua"), "return {}\n").unwrap();
    fs::write(
        bad_dir.join("rexipe.toml"),
        "schema = 1\nname = \"bad\"\n[lua]\nentry = \"init.lua\"\npaths = [\".\"]\n[dependencies.missing]\nsource = \"path:/does/not/exist\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
    )
    .unwrap();
    let add_err = cmd_add_declared(
        &paths,
        &format!("path:{}", bad_dir.display()),
        Some("bad"),
        None,
        None,
        None,
        &rexipe::config_edit::PluginDeclaration {
            adapter: Some(rexipe::model::ir::AdapterKind::Native),
            recipe: None,
            main: None,
            entry: None,
            init: None,
        },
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
        "schema = 1\n[plugins.good]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.dep-app]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\ndeps = [\"good\"]\n",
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
            "schema = 1\n[plugins.alpha]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.beta]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.gamma]\nsource = \"path:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
