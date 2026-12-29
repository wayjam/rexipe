use rexipe::build_state::{build_receipt_path, BuildStatus, LocalBuildReceipt};
use rexipe::commands::{
    cmd_build, cmd_build_plan, cmd_build_with_sink, cmd_doctor, cmd_list, cmd_rollback,
    cmd_service_enable, cmd_sync, cmd_sync_with_options, cmd_update, load_lockfile, BuildOptions,
    RuntimePaths,
};
use rexipe::error::RexipeError;
use rexipe::model::config::UserConfig;
use rexipe::model::plugin_manifest::NativePluginManifest;
use rexipe::model::source::PluginId;
use rexipe::progress::NoopSink;
use rexipe::release::{current_platform_key, sha256_file};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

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

fn git_head(dir: &Path) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[cfg(unix)]
fn set_readonly(path: &Path, readonly: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(if readonly { 0o444 } else { 0o644 });
    fs::set_permissions(path, perms).unwrap();
}

#[test]
fn two_data_dirs_shared_readonly_lock_and_legacy_built_rev() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/widget")).unwrap();
    fs::write(upstream.path().join(".gitignore"), "dist/\nnode_modules/\n").unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "widget"

[lua]
entry = "src/widget/init.lua"
paths = ["src"]

[service]
kind = "process"
command = ["$BIN_DIR/widget-helper"]

[build]
cmd = "mkdir -p \"$REXIPE_BIN_DIR\" dist node_modules && printf 'helper\n' > \"$REXIPE_BIN_DIR/widget-helper\" && printf 'module.exports = 1;\n' > dist/index.js && echo build >> \"$REXIPE_DATA_DIR/build-runs.log\""
outputs = [
  "$BIN_DIR/widget-helper",
  "dist/index.js",
  "node_modules/",
]
"#,
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/widget/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);
    let rev_v1 = git_head(upstream.path());

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_a = work.path().join("data-a");
    let data_b = work.path().join("data-b");
    let data_c = work.path().join("data-c");

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.widget]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    let paths_a = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: data_a.clone(),
    };

    // Data A: sync, approve build, verify receipt + verified status without mutating lockfile.
    cmd_sync(&paths_a, false, true).unwrap();
    let lock_after_sync = fs::read_to_string(&lock_path).unwrap();
    let list_a_before = cmd_list(&paths_a).unwrap();
    assert_eq!(list_a_before[0].build_status, BuildStatus::PendingBuild);
    assert!(list_a_before[0].needs_build);
    assert_eq!(
        list_a_before[0].missing_build_outputs,
        vec![
            "$BIN_DIR/widget-helper",
            "dist/index.js",
            "node_modules/"
        ]
    );

    let plan_a = cmd_build_plan(&paths_a, Some("widget"), false).unwrap();
    assert_eq!(plan_a.entries.len(), 1);
    assert_eq!(
        plan_a.entries[0].outputs,
        vec![
            "$BIN_DIR/widget-helper",
            "dist/index.js",
            "node_modules/"
        ]
    );
    let mut sink = NoopSink;
    let built_a = cmd_build_with_sink(
        &paths_a,
        &BuildOptions {
            target_id: Some("widget"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&plan_a.plan_hash),
        },
        &mut sink,
    )
    .unwrap();
    assert_eq!(built_a.built.len(), 1);
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_after_sync);

    let list_a_after = cmd_list(&paths_a).unwrap();
    assert!(!list_a_after[0].needs_build);
    assert_eq!(list_a_after[0].build_status, BuildStatus::ArtifactsVerified);
    assert!(list_a_after[0].missing_build_outputs.is_empty());

    // Write legacy advisory `built_rev = rev_v1` into the shared lockfile to simulate
    // an older lockfile or another machine's lockfile.
    let mut legacy_lock = load_lockfile(&lock_path).unwrap().unwrap();
    legacy_lock.plugin[0].built_rev = rev_v1.clone();
    let legacy_lock_text = legacy_lock.to_toml_string().unwrap();
    fs::write(&lock_path, &legacy_lock_text).unwrap();

    // Make the shared lockfile read-only.
    #[cfg(unix)]
    set_readonly(&lock_path, true);

    let paths_b = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: data_b.clone(),
    };

    // Data B: sync --locked against the read-only lockfile containing legacy built_rev.
    cmd_sync(&paths_b, true, true).unwrap();

    // Legacy built_rev MUST NOT grant readiness in fresh Data B.
    let list_b = cmd_list(&paths_b).unwrap();
    assert!(list_b[0].installed);
    assert!(list_b[0].needs_build);
    assert_eq!(list_b[0].build_status, BuildStatus::PendingBuild);
    assert_eq!(
        list_b[0].missing_build_outputs,
        vec![
            "$BIN_DIR/widget-helper",
            "dist/index.js",
            "node_modules/"
        ]
    );

    let manifest_b_before = fs::read_to_string(paths_b.manifest_path()).unwrap();
    assert!(!manifest_b_before.contains("id = \"widget\""));
    assert!(manifest_b_before.contains("[\"widget\"] = \"pending_build\""));

    let dry_b = cmd_sync_with_options(&paths_b, true, true, true).unwrap();
    assert_eq!(dry_b.planned[0].action, "needs_build");
    assert!(dry_b.planned[0].detail.contains("missing outputs"));

    let doc_b = cmd_doctor(&paths_b).unwrap();
    assert!(doc_b
        .issues
        .iter()
        .any(|i| i.contains("widget") && i.contains("missing outputs")));

    // Service enable must also block on local build readiness in Data B.
    let svc_err = cmd_service_enable(&paths_b, "widget").unwrap_err();
    assert!(matches!(&svc_err, RexipeError::Drift(msg) if msg.contains("requires build")));

    // Unapproved build fails without creating artifacts.
    let unapproved = cmd_build(&paths_b, Some("widget"), false, false, true).unwrap_err();
    assert!(matches!(unapproved, RexipeError::Drift(_)));
    assert!(!paths_b
        .plugin_data_dir(&PluginId::new("widget").unwrap())
        .join("bin/widget-helper")
        .exists());

    // Approved build succeeds EVEN WITH read-only lockfile and never alters lockfile.
    let plan_b = cmd_build_plan(&paths_b, Some("widget"), false).unwrap();
    assert_eq!(plan_b.entries.len(), 1);
    let built_b = cmd_build_with_sink(
        &paths_b,
        &BuildOptions {
            target_id: Some("widget"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&plan_b.plan_hash),
        },
        &mut sink,
    )
    .unwrap();
    assert_eq!(built_b.built.len(), 1);
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), legacy_lock_text);

    // Local receipt persisted with expected metadata.
    let widget_data_b = paths_b.plugin_data_dir(&PluginId::new("widget").unwrap());
    let receipt_raw = fs::read_to_string(build_receipt_path(&widget_data_b)).unwrap();
    let receipt = LocalBuildReceipt::parse_toml(&receipt_raw).unwrap();
    assert_eq!(receipt.rev, rev_v1);
    assert_eq!(receipt.platform, current_platform_key());
    assert_eq!(
        receipt.verified_outputs,
        vec![
            "$BIN_DIR/widget-helper",
            "dist/index.js",
            "node_modules/"
        ]
    );

    // Notice dist/index.js is non-executable (0644) and still verified (no executable probe).
    let list_b_after = cmd_list(&paths_b).unwrap();
    assert!(!list_b_after[0].needs_build);
    assert_eq!(list_b_after[0].build_status, BuildStatus::ArtifactsVerified);
    assert!(list_b_after[0].missing_build_outputs.is_empty());
    let manifest_b_after = fs::read_to_string(paths_b.manifest_path()).unwrap();
    assert!(manifest_b_after.contains("id = \"widget\""));

    // Repeated sync --locked runs zero build processes and keeps widget ready.
    cmd_sync(&paths_b, true, true).unwrap();
    cmd_sync(&paths_b, true, true).unwrap();
    let build_runs = fs::read_to_string(widget_data_b.join("build-runs.log")).unwrap();
    assert_eq!(build_runs.lines().count(), 1);

    // Also verify symlinked lockfile works for approved local build in Data C.
    #[cfg(unix)]
    {
        let linked_lock = work.path().join("linked.lock");
        std::os::unix::fs::symlink(&lock_path, &linked_lock).unwrap();
        let paths_c = RuntimePaths {
            config_path: cfg_path.clone(),
            lockfile_path: linked_lock,
            data_dir: data_c,
        };
        cmd_sync(&paths_c, true, true).unwrap();
        assert!(cmd_list(&paths_c).unwrap()[0].needs_build);
        let rep_c = cmd_build(&paths_c, Some("widget"), true, false, true).unwrap();
        assert_eq!(rep_c.built.len(), 1);
        assert_eq!(
            cmd_list(&paths_c).unwrap()[0].build_status,
            BuildStatus::ArtifactsVerified
        );
        set_readonly(&lock_path, false);
    }
}

#[test]
fn deleting_artifact_changing_commit_or_command_and_overrides_invalidate_readiness() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/tool")).unwrap();
    fs::write(upstream.path().join(".gitignore"), "out/\n").unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "tool"

[lua]
entry = "src/tool/init.lua"
paths = ["src"]

[build]
cmd = "mkdir -p out \"$REXIPE_DATA_DIR/cache\" && echo v1 > out/bundle.js && echo ok > \"$REXIPE_DATA_DIR/cache/state.txt\""
outputs = [
  "out/bundle.js",
  { path = "$DATA_DIR/cache", kind = "dir" },
]
"#,
    )
    .unwrap();
    fs::write(upstream.path().join("src/tool/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let paths = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    let write_cfg = |extra: &str| {
        fs::write(
            &cfg_path,
            format!(
                "schema = 1\n[plugins.tool]\nsource = \"git:{}\"\nadapter = \"native\"\n{extra}",
                upstream.path().display()
            ),
        )
        .unwrap();
    };

    write_cfg("");
    cmd_sync(&paths, false, true).unwrap();
    cmd_build(&paths, Some("tool"), true, false, true).unwrap();
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::ArtifactsVerified
    );

    // 1. Delete declared artifact -> immediately PendingBuild across list, doctor, build --plan, sync --locked.
    let bundle = paths.store_dir().join("tool/out/bundle.js");
    fs::remove_file(&bundle).unwrap();

    let listed = cmd_list(&paths).unwrap();
    assert!(listed[0].needs_build);
    assert_eq!(listed[0].build_status, BuildStatus::PendingBuild);
    assert_eq!(listed[0].missing_build_outputs, vec!["out/bundle.js"]);

    let doc = cmd_doctor(&paths).unwrap();
    assert!(doc
        .issues
        .iter()
        .any(|i| i.contains("out/bundle.js") && i.contains("requires build")));

    cmd_sync(&paths, true, true).unwrap();
    let manifest = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest.contains("[\"tool\"] = \"pending_build\""));

    let plan_after_delete = cmd_build_plan(&paths, Some("tool"), false).unwrap();
    assert_eq!(plan_after_delete.entries.len(), 1);
    assert!(plan_after_delete.entries[0].requires_approval);

    // 2. Replace deleted artifact with a symlink escaping the checkout -> still rejected!
    #[cfg(unix)]
    {
        let outside = work.path().join("outside.js");
        fs::write(&outside, "escaped").unwrap();
        std::os::unix::fs::symlink(&outside, &bundle).unwrap();
        let escaped_list = cmd_list(&paths).unwrap();
        assert!(escaped_list[0].needs_build);
        assert_eq!(escaped_list[0].missing_build_outputs, vec!["out/bundle.js"]);
        fs::remove_file(&bundle).unwrap();
    }

    // Rebuild restores ArtifactsVerified.
    cmd_build(&paths, Some("tool"), true, false, true).unwrap();
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::ArtifactsVerified
    );

    // 3. Changing build command override invalidates readiness and changes plan_hash.
    let old_plan = cmd_build_plan(&paths, Some("tool"), true).unwrap();
    write_cfg("build = \"mkdir -p out \\\"$REXIPE_DATA_DIR/cache\\\" && echo custom > out/bundle.js\"\n");
    let new_plan = cmd_build_plan(&paths, Some("tool"), false).unwrap();
    assert_eq!(new_plan.entries.len(), 1);
    assert!(new_plan.entries[0].requires_approval);
    // Inherited manifest outputs when user only overrode build command.
    assert_eq!(
        new_plan.entries[0].outputs,
        vec!["out/bundle.js", "$DATA_DIR/cache/"]
    );
    assert_ne!(old_plan.plan_hash, new_plan.plan_hash);

    // 4. Changing build_outputs override changes plan_hash so stale --expect-plan fails!
    write_cfg(
        "build = \"mkdir -p out \\\"$REXIPE_DATA_DIR/cache\\\" && echo custom > out/bundle.js && echo extra > out/extra.txt\"\n\
         build_outputs = [\"out/bundle.js\", \"out/extra.txt\"]\n",
    );
    let mut sink = NoopSink;
    let err = cmd_build_with_sink(
        &paths,
        &BuildOptions {
            target_id: Some("tool"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&new_plan.plan_hash),
        },
        &mut sink,
    )
    .unwrap_err();
    assert!(matches!(err, RexipeError::PlanChanged { .. }));

    let override_plan = cmd_build_plan(&paths, Some("tool"), false).unwrap();
    assert_eq!(
        override_plan.entries[0].outputs,
        vec!["out/bundle.js", "out/extra.txt"]
    );
    cmd_build_with_sink(
        &paths,
        &BuildOptions {
            target_id: Some("tool"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&override_plan.plan_hash),
        },
        &mut sink,
    )
    .unwrap();
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::ArtifactsVerified
    );

    // 5. build_outputs = [] clears outputs and transitions to BuiltUnverified after rebuild.
    write_cfg("build_outputs = []\n");
    assert!(cmd_list(&paths).unwrap()[0].needs_build);
    cmd_build(&paths, Some("tool"), true, false, true).unwrap();
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::BuiltUnverified
    );

    // 6. Advancing Git commit via cmd_update invalidates readiness.
    write_cfg("");
    cmd_build(&paths, Some("tool"), true, false, true).unwrap();
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::ArtifactsVerified
    );
    fs::write(upstream.path().join("src/tool/init.lua"), "return { v = 2 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v2"]);

    let upd = cmd_update(&paths, Some("tool"), true).unwrap();
    assert_eq!(upd.updated.len(), 1);
    assert!(upd.updated[0].changed);
    assert!(upd.updated[0].needs_build);
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::PendingBuild
    );

    // 7. build = "" explicitly disables manifest build command.
    write_cfg("build = \"\"\n");
    let disabled_build = cmd_list(&paths).unwrap();
    assert!(!disabled_build[0].needs_build);
    assert_eq!(disabled_build[0].build_status, BuildStatus::NotRequired);
    assert_eq!(disabled_build[0].build_cmd, None);
}

#[test]
fn build_output_boundary_validation_rejects_unsafe_paths() {
    for bad in [
        "../escape.bin",
        "$DATA_DIR/../escape.bin",
        "$BIN_DIR/../../escape",
        "/etc/passwd",
        "$HOME/secret",
        "sub\\win.bin",
        "",
        ".",
    ] {
        let manifest = format!(
            "schema = 1\nname = \"bad\"\n[build]\ncmd = \"true\"\noutputs = [\"{}\"]\n",
            bad.replace('\\', "\\\\")
        );
        assert!(
            NativePluginManifest::parse_toml(&manifest).is_err(),
            "manifest should reject bad output '{bad}'"
        );
        let cfg = format!(
            "schema = 1\n[plugins.bad]\nsource = \"git:/tmp/repo\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild_outputs = [\"{}\"]\n",
            bad.replace('\\', "\\\\")
        );
        assert!(
            UserConfig::parse_toml(&cfg).is_err(),
            "config should reject bad build_outputs '{bad}'"
        );
    }

    // Trailing slash with explicit kind = "file" must be rejected.
    let bad_kind = r#"
schema = 1
name = "bad"
[build]
cmd = "true"
outputs = [{ path = "dist/", kind = "file" }]
"#;
    assert!(NativePluginManifest::parse_toml(bad_kind).is_err());

    // Duplicate path with conflicting kind must be rejected.
    let conflict = r#"
schema = 1
name = "bad"
[build]
cmd = "true"
outputs = ["dist", "dist/"]
"#;
    assert!(NativePluginManifest::parse_toml(conflict).is_err());
}

#[test]
fn failed_build_missing_outputs_force_invalidation_and_transactional_receipt_rollback() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/flaky")).unwrap();
    fs::write(upstream.path().join(".gitignore"), "artifact.txt\n").unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "flaky"

[lua]
entry = "src/flaky/init.lua"
paths = ["src"]

[build]
cmd = "if [ -f \"$REXIPE_DATA_DIR/fail\" ]; then exit 1; fi; if [ ! -f \"$REXIPE_DATA_DIR/omit\" ]; then echo ok > artifact.txt; fi"
outputs = ["artifact.txt"]
"#,
    )
    .unwrap();
    fs::write(upstream.path().join("src/flaky/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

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
            "schema = 1\n[plugins.flaky]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();
    let flaky_data = paths.plugin_data_dir(&PluginId::new("flaky").unwrap());

    // 1. Build exits 0 without producing declared artifact -> fails and writes no receipt.
    fs::write(flaky_data.join("omit"), "1").unwrap();
    let missing_err = cmd_build(&paths, Some("flaky"), true, false, true).unwrap_err();
    assert!(
        matches!(&missing_err, RexipeError::Runtime(m) if m.contains("declared output(s) missing")),
        "unexpected error: {missing_err:?}"
    );
    assert!(!build_receipt_path(&flaky_data).exists());
    assert!(cmd_list(&paths).unwrap()[0].needs_build);

    // 2. Build succeeds -> receipt exists and plugin is ArtifactsVerified.
    fs::remove_file(flaky_data.join("omit")).unwrap();
    cmd_build(&paths, Some("flaky"), true, false, true).unwrap();
    assert!(build_receipt_path(&flaky_data).is_file());
    assert_eq!(
        cmd_list(&paths).unwrap()[0].build_status,
        BuildStatus::ArtifactsVerified
    );

    // 3. --force rebuild at same commit fails -> existing receipt is invalidated!
    fs::write(flaky_data.join("fail"), "1").unwrap();
    assert!(cmd_build(&paths, Some("flaky"), true, true, true).is_err());
    assert!(!build_receipt_path(&flaky_data).exists());
    assert!(cmd_list(&paths).unwrap()[0].needs_build);
    fs::remove_file(flaky_data.join("fail")).unwrap();

    // 4. Transactional receipt + manifest rollback when rex config check fails.
    let bin_dir = work.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_rex = bin_dir.join("rex");
    fs::write(
        &fake_rex,
        "#!/bin/sh\nif [ \"$1\" = \"config\" ] && [ \"$2\" = \"check\" ]; then\n  echo \"check failed\" >&2\n  exit 1\nfi\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_rex).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_rex, perms).unwrap();
    }

    let manifest_before = fs::read_to_string(paths.manifest_path()).unwrap();
    let new_path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .env("PATH", new_path)
        .args([
            "--config",
            &cfg_path.to_string_lossy(),
            "--lockfile",
            &paths.lockfile_path.to_string_lossy(),
            "--data-dir",
            &paths.data_dir.to_string_lossy(),
            "build",
            "flaky",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    // Both manifest and newly written receipt must be rolled back!
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_before
    );
    assert!(!build_receipt_path(&flaky_data).exists());
    assert!(cmd_list(&paths).unwrap()[0].needs_build);
}

#[test]
fn rollback_refuses_stale_ready_manifest_after_newer_build() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/app")).unwrap();
    fs::write(upstream.path().join(".gitignore"), "built.out\n").unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "app"
[lua]
entry = "src/app/init.lua"
paths = ["src"]
[build]
cmd = "echo built > built.out"
outputs = ["built.out"]
"#,
    )
    .unwrap();
    fs::write(upstream.path().join("src/app/init.lua"), "return { v = 1 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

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
            upstream.path().display()
        ),
    )
    .unwrap();

    // Sync + build v1 -> manifest has app ready at v1.
    cmd_sync(&paths, false, true).unwrap();
    cmd_build(&paths, Some("app"), true, false, true).unwrap();
    let manifest_v1_ready = fs::read_to_string(paths.manifest_path()).unwrap();
    assert!(manifest_v1_ready.contains("id = \"app\""));

    // Advance upstream to v2, update (saves previous = v1 ready), then build v2 (overwrites receipt to v2).
    fs::write(upstream.path().join("src/app/init.lua"), "return { v = 2 }\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v2"]);
    let rev_v2 = git_head(upstream.path());

    cmd_update(&paths, Some("app"), true).unwrap();
    // Simulate a previous generation where v1 was ready (the state right before v2 build).
    // Note: cmd_build overwrites previous/ with v2-pending, so first verify rolling back from
    // v2-ready to v2-pending succeeds, then test rolling back to a ready v1 manifest with v2 receipt.
    cmd_build(&paths, Some("app"), true, false, true).unwrap();
    let manifest_v2_ready = fs::read_to_string(paths.manifest_path()).unwrap();
    let lock_v2 = fs::read_to_string(&paths.lockfile_path).unwrap();

    // Place the v1 ready manifest + v1 lockfile in previous/ to simulate rolling back across
    // a commit whose local receipt was overwritten by the newer v2 build.
    fs::write(paths.previous_manifest_path(), &manifest_v1_ready).unwrap();
    let mut lock_v1 = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    let rev_v1 = {
        let out = Command::new("git")
            .current_dir(upstream.path())
            .args(["rev-parse", "HEAD~1"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    lock_v1.plugin[0].rev = rev_v1;
    fs::write(
        paths.previous_lockfile_path(),
        lock_v1.to_toml_string().unwrap(),
    )
    .unwrap();

    let err = cmd_rollback(&paths, true).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("cannot roll back plugin 'app' into ready state"),
        "unexpected rollback error: {msg}"
    );
    // Checkout, lockfile, and manifest must all remain at v2 after failed rollback!
    assert_eq!(git_head(&paths.store_dir().join("app")), rev_v2);
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        lock_v2
    );
    assert_eq!(
        fs::read_to_string(paths.manifest_path()).unwrap(),
        manifest_v2_ready
    );
}

#[test]
fn release_asset_sha256_verification_with_readonly_lock_and_doctor_tamper_detection() {
    let work = TempDir::new().unwrap();
    let payload = work.path().join("demo-bin");
    fs::write(&payload, "#!/bin/sh\necho ok\n").unwrap();
    let sha = sha256_file(&payload).unwrap();
    let platform = current_platform_key();

    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(
        upstream.path().join("rexipe.toml"),
        format!(
            r#"
schema = 1
name = "reltool"

[[blocks]]
name = "reltool"
command = ["$BIN_DIR/reltool"]
enabled = false

[release.assets."{platform}"]
url = "file://{}"
sha256 = "sha256:{sha}"
dest = "bin/reltool"
"#,
            payload.display()
        ),
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.reltool]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    let paths_a = RuntimePaths {
        config_path: cfg_path.clone(),
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data-a"),
    };
    cmd_sync(&paths_a, false, true).unwrap();

    #[cfg(unix)]
    set_readonly(&lock_path, true);

    let paths_b = RuntimePaths {
        config_path: cfg_path,
        lockfile_path: lock_path.clone(),
        data_dir: work.path().join("data-b"),
    };
    cmd_sync(&paths_b, true, true).unwrap();
    let dest = paths_b
        .plugin_data_dir(&PluginId::new("reltool").unwrap())
        .join("bin/reltool");
    assert!(dest.is_file());
    assert_eq!(sha256_file(&dest).unwrap(), sha);

    // Tamper downloaded binary -> doctor catches sha256 mismatch, sync --locked repairs it.
    fs::write(&dest, "corrupted").unwrap();
    let doc = cmd_doctor(&paths_b).unwrap();
    assert!(doc
        .issues
        .iter()
        .any(|i| i.contains("reltool") && i.contains("sha256 mismatch")));

    cmd_sync(&paths_b, true, true).unwrap();
    assert_eq!(sha256_file(&dest).unwrap(), sha);

    #[cfg(unix)]
    set_readonly(&lock_path, false);
}

#[test]
fn cli_json_shapes_expose_build_status_missing_outputs_and_plan_outputs() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/legacy")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "legacy"
[lua]
entry = "src/legacy/init.lua"
paths = ["src"]
[build]
cmd = "echo built > \"$REXIPE_DATA_DIR/done\""
"#,
    )
    .unwrap();
    fs::write(upstream.path().join("src/legacy/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v1"]);

    let declared_repo = TempDir::new().unwrap();
    init_local_git_repo(declared_repo.path());
    fs::create_dir_all(declared_repo.path().join("src/declared")).unwrap();
    fs::write(declared_repo.path().join(".gitignore"), "dist/\n").unwrap();
    fs::write(
        declared_repo.path().join("rexipe.toml"),
        r#"
schema = 1
name = "declared"
[lua]
entry = "src/declared/init.lua"
paths = ["src"]
[build]
cmd = "mkdir -p dist && echo ok > dist/app.js"
outputs = ["dist/app.js"]
"#,
    )
    .unwrap();
    fs::write(declared_repo.path().join("src/declared/init.lua"), "return {}\n").unwrap();
    run_git(declared_repo.path(), &["add", "."]);
    run_git(declared_repo.path(), &["commit", "-m", "v1"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");
    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.legacy]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.declared]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display(),
            declared_repo.path().display()
        ),
    )
    .unwrap();

    let run_json = |args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .args([
                "--config",
                &cfg_path.to_string_lossy(),
                "--lockfile",
                &lock_path.to_string_lossy(),
                "--data-dir",
                &data_dir.to_string_lossy(),
                "--json",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    run_json(&["sync", "--no-reload"]);

    // Verify list --json before build.
    let list_before = run_json(&["list"]);
    let arr = list_before.as_array().unwrap();
    let legacy_before = arr.iter().find(|v| v["id"] == "legacy").unwrap();
    assert_eq!(legacy_before["needs_build"], true);
    assert_eq!(legacy_before["build_status"], "pending_build");
    assert!(legacy_before.get("missing_build_outputs").is_none());

    let declared_before = arr.iter().find(|v| v["id"] == "declared").unwrap();
    assert_eq!(declared_before["needs_build"], true);
    assert_eq!(declared_before["build_status"], "pending_build");
    assert_eq!(
        declared_before["missing_build_outputs"],
        serde_json::json!(["dist/app.js"])
    );

    // Verify build --plan --json shape.
    let plan = run_json(&["build", "--plan"]);
    let entries = plan["entries"].as_array().unwrap();
    let dec_entry = entries.iter().find(|v| v["id"] == "declared").unwrap();
    assert_eq!(dec_entry["outputs"], serde_json::json!(["dist/app.js"]));
    let leg_entry = entries.iter().find(|v| v["id"] == "legacy").unwrap();
    assert!(leg_entry.get("outputs").is_none());

    // Build both using --expect-plan from CLI JSON.
    let plan_hash = plan["plan_hash"].as_str().unwrap();
    run_json(&["build", "--yes", "--expect-plan", plan_hash, "--no-reload"]);

    // Verify list --json distinguishes built_unverified vs artifacts_verified.
    let list_after = run_json(&["list"]);
    let arr_after = list_after.as_array().unwrap();
    let legacy_after = arr_after.iter().find(|v| v["id"] == "legacy").unwrap();
    assert_eq!(legacy_after["needs_build"], false);
    assert_eq!(legacy_after["build_status"], "built_unverified");

    let declared_after = arr_after.iter().find(|v| v["id"] == "declared").unwrap();
    assert_eq!(declared_after["needs_build"], false);
    assert_eq!(declared_after["build_status"], "artifacts_verified");
    assert!(declared_after.get("missing_build_outputs").is_none());
}
