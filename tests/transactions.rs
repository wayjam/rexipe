use rexipe::commands::{
    apply_version, cmd_init, cmd_remove_many, cmd_rollback, cmd_sync, cmd_update, preview_version,
    RuntimePaths,
};
use rexipe::error::{RexipeError, RollbackStatus};
use rexipe::git::GitRunner;
use rexipe::progress::NoopSink;
use std::{fs, path::Path, process::Command};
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
    let before = "[plugins.first]\nsource='path:./first'\n";
    fs::write(&first, before).unwrap();
    fs::write(&second, "plugins={second={source='path:./second'}}\n").unwrap();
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
        "schema=1\n[plugins.demo]\nsource='path:./demo'\n",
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

fn init_version_fixture() -> (TempDir, TempDir, RuntimePaths, std::path::PathBuf, String, String) {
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
            "# header comment\n[plugins.sample]\nsource = \"git:{}\"\nversion = \"^1.0\" # target comment\n\n[plugins.sample.opts]\nkeep = true\n",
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
    assert_eq!(
        fs::read_to_string(&fragment).unwrap(),
        restored_fragment
    );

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

    for malformed in ["", "schema = 1\n", "schema = 1\ntarget_edits = []\n", "schema = 99\n"] {
        fs::write(paths.previous_rollback_path(), malformed).unwrap();
        let err = cmd_rollback(&paths, true).unwrap_err();
        assert!(matches!(err, RexipeError::Drift(_)), "got {err:?}");
        assert_eq!(fs::read_to_string(&fragment).unwrap(), after_rollback);
    }
}
