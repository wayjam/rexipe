use rexipe::commands::{
    cmd_add_declared, cmd_build, cmd_build_plan, cmd_build_with_sink, cmd_sync, cmd_update, BuildOptions,
    RuntimePaths,
};
use rexipe::error::RexipeError;
use rexipe::progress::{ProgressEvent, ProgressSink};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

#[derive(Default)]
struct RecordingSink {
    events: Vec<ProgressEvent>,
}

impl ProgressSink for RecordingSink {
    fn emit(&mut self, event: ProgressEvent) {
        self.events.push(event);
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
fn build_plan_computes_deterministic_hash_and_gates_execution() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/plugin_a")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"plugin_a\"\n[lua]\nentry = \"src/plugin_a/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo 'built_a' > built.txt\"\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/plugin_a/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init a"]);

    let work = TempDir::new().unwrap();
    let cfg_path = work.path().join("plugins.toml");
    let lock_path = work.path().join("plugins.lock");
    let data_dir = work.path().join("data");

    fs::write(
        &cfg_path,
        format!(
            "schema = 1\n[plugins.plugin_a]\nsource = \"git:{}\"\nadapter = \"native\"\n",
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

    let plan = cmd_build_plan(&paths, None, false).unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].id, "plugin_a");
    assert_eq!(plan.entries[0].cmd, "echo 'built_a' > built.txt");
    assert!(plan.entries[0].requires_approval);
    assert!(plan.plan_hash.starts_with("sha256:"));

    let built_txt = paths.store_dir().join("plugin_a/built.txt");
    assert!(!built_txt.exists());

    let mut sink = RecordingSink::default();
    let no_yes_opts = BuildOptions {
        target_id: None,
        approve: false,
        force: false,
        no_reload: true,
        stream_output: false,
        expect_plan: Some(&plan.plan_hash),
    };
    let err = cmd_build_with_sink(&paths, &no_yes_opts, &mut sink).unwrap_err();
    assert!(matches!(err, RexipeError::Config(_)));
    assert_eq!(err.exit_code(), 3);

    let stale_opts = BuildOptions {
        target_id: None,
        approve: true,
        force: false,
        no_reload: true,
        stream_output: false,
        expect_plan: Some(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ),
    };
    let err = cmd_build_with_sink(&paths, &stale_opts, &mut sink).unwrap_err();
    assert!(matches!(err, RexipeError::PlanChanged { .. }));
    assert_eq!(err.exit_code(), 3);
    assert!(!built_txt.exists());

    let valid_opts = BuildOptions {
        target_id: None,
        approve: true,
        force: false,
        no_reload: true,
        stream_output: false,
        expect_plan: Some(&plan.plan_hash),
    };
    let report = cmd_build_with_sink(&paths, &valid_opts, &mut sink).unwrap();
    assert_eq!(report.built.len(), 1);
    assert_eq!(report.built[0].id, "plugin_a");
    assert!(built_txt.is_file());

    let events = sink.events;
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::StageStart { id, stage } if id == "plugin_a" && stage == "build")));
    assert!(events.iter().any(|e| matches!(e, ProgressEvent::StageDone { id, stage, .. } if id == "plugin_a" && stage == "build")));

    let plan2 = cmd_build_plan(&paths, None, false).unwrap();
    assert!(plan2.entries.is_empty());
    assert_eq!(plan2.skipped, vec!["plugin_a"]);
}

#[test]
fn build_requires_approval_for_new_git_rev() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/plugin_b")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"plugin_b\"\n[lua]\nentry = \"src/plugin_b/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo built > \\\"$REXIPE_DATA_DIR/built.marker\\\"\"\n",
    )
    .unwrap();
    fs::write(upstream.path().join("src/plugin_b/init.lua"), "return {}\n").unwrap();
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
            "schema = 1\n[plugins.plugin_b]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    let rep = cmd_build(&paths, Some("plugin_b"), true, false, true).unwrap();
    assert_eq!(rep.built.len(), 1);

    fs::write(upstream.path().join("extra.txt"), "new commit").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "v2"]);

    cmd_update(&paths, Some("plugin_b"), true).unwrap();

    let plan = cmd_build_plan(&paths, Some("plugin_b"), false).unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].id, "plugin_b");
    assert!(plan.entries[0].requires_approval);

    let err = cmd_build(&paths, Some("plugin_b"), false, false, true).unwrap_err();
    assert!(matches!(err, RexipeError::Drift(_)));
    assert_eq!(err.exit_code(), 3);

    let rep2 = cmd_build(&paths, Some("plugin_b"), true, false, true).unwrap();
    assert_eq!(rep2.built.len(), 1);
}

#[test]
fn build_streams_output_lines_concurrently_bounded() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/plugin_c")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"plugin_c\"\n[lua]\nentry = \"src/plugin_c/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"echo 'out1'; echo 'err1' >&2; echo 'out2'\"\n",
    )
    .unwrap();
    fs::write(upstream.path().join("src/plugin_c/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init c"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.plugin_c]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    let mut sink = RecordingSink::default();
    let opts = BuildOptions {
        target_id: Some("plugin_c"),
        approve: true,
        force: false,
        no_reload: true,
        stream_output: false,
        expect_plan: None,
    };

    let report = cmd_build_with_sink(&paths, &opts, &mut sink).unwrap();
    assert_eq!(report.built.len(), 1);

    let events = sink.events;
    let stdout_lines: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            ProgressEvent::OutputLine { stream, line, .. } if stream == "stdout" => {
                Some(line.clone())
            }
            _ => None,
        })
        .collect();

    let stderr_lines: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            ProgressEvent::OutputLine { stream, line, .. } if stream == "stderr" => {
                Some(line.clone())
            }
            _ => None,
        })
        .collect();

    assert!(stdout_lines.contains(&"out1".to_string()));
    assert!(stdout_lines.contains(&"out2".to_string()));
    assert!(stderr_lines.contains(&"err1".to_string()));
}

#[test]
fn build_drains_stdout_and_stderr_without_deadlock() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/plugin_d")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        "schema = 1\nname = \"plugin_d\"\n[lua]\nentry = \"src/plugin_d/init.lua\"\npaths = [\"src\"]\n[build]\ncmd = \"i=0; while [ $i -lt 20000 ]; do echo stdout-$i; echo stderr-$i >&2; i=$((i+1)); done\"\n",
    )
    .unwrap();
    fs::write(upstream.path().join("src/plugin_d/init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init d"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.plugin_d]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let mut sink = RecordingSink::default();
    let opts = BuildOptions {
        target_id: Some("plugin_d"),
        approve: true,
        force: false,
        no_reload: true,
        stream_output: false,
        expect_plan: None,
    };
    let report = cmd_build_with_sink(&paths, &opts, &mut sink).unwrap();
    assert_eq!(report.built.len(), 1);

    let events = sink.events;
    let stdout = events
        .iter()
        .filter(|e| matches!(e, ProgressEvent::OutputLine { stream, .. } if stream == "stdout"))
        .count();
    let stderr = events
        .iter()
        .filter(|e| matches!(e, ProgressEvent::OutputLine { stream, .. } if stream == "stderr"))
        .count();
    assert_eq!(stdout, 20000);
    assert_eq!(stderr, 20000);
}

#[test]
fn add_sync_update_and_failed_build_report_pending_builds_and_command() {
    let upstream_a = TempDir::new().unwrap();
    init_local_git_repo(upstream_a.path());
    fs::write(upstream_a.path().join("init.lua"), "return {}\n").unwrap();
    run_git(upstream_a.path(), &["add", "."]);
    run_git(upstream_a.path(), &["commit", "-m", "v1"]);

    let upstream_b = TempDir::new().unwrap();
    init_local_git_repo(upstream_b.path());
    fs::write(upstream_b.path().join("init.lua"), "return {}\n").unwrap();
    run_git(upstream_b.path(), &["add", "."]);
    run_git(upstream_b.path(), &["commit", "-m", "v1"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = \"echo built-a\"\n",
            upstream_a.path().display()
        ),
    )
    .unwrap();

    let synced = cmd_sync(&paths, false, true).unwrap();
    assert_eq!(synced.pending_builds, vec!["alpha"]);

    let added = cmd_add_declared(
        &paths,
        &format!("git:{}", upstream_b.path().display()),
        Some("beta"),
        None,
        None,
        Some("echo failing-step >&2; exit 7"),
        &rexipe::config_edit::PluginDeclaration {
            adapter: Some(rexipe::model::ir::AdapterKind::LuaFile),
            recipe: None,
            main: None,
            entry: Some("init.lua".into()),
            init: None,
        },
        true,
    )
    .unwrap();
    assert_eq!(added.pending_builds, vec!["alpha", "beta"]);

    fs::write(upstream_b.path().join("extra.txt"), "v2").unwrap();
    run_git(upstream_b.path(), &["add", "."]);
    run_git(upstream_b.path(), &["commit", "-m", "v2"]);
    let updated = cmd_update(&paths, Some("beta"), true).unwrap();
    assert_eq!(updated.pending_builds, vec!["alpha", "beta"]);

    let err = cmd_build(&paths, Some("beta"), true, false, true).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("beta"), "{message}");
    assert!(message.contains("echo failing-step >&2; exit 7"), "{message}");
    assert!(message.contains("failing-step"), "{message}");
}

#[test]
fn build_command_validation_rejects_empty_and_blank_step_lists() {
    use rexipe::model::config::{PluginFragment, UserConfig};
    use rexipe::model::plugin_manifest::NativePluginManifest;

    for bad_toml in [
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = []\n",
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = [\"\"]\n",
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = [\"echo ok\", \"   \"]\n",
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = [\"echo ok\", \"bad\\u0000cmd\"]\n",
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = \"bad\\u0000cmd\"\n",
    ] {
        assert!(UserConfig::parse_toml(bad_toml).is_err(), "{bad_toml}");
        assert!(PluginFragment::parse_toml(bad_toml).is_err(), "{bad_toml}");
    }

    for bad_manifest in [
        "schema = 1\nname = \"a\"\n[build]\ncmd = []\n",
        "schema = 1\nname = \"a\"\n[build]\ncmd = [\"\"]\n",
        "schema = 1\nname = \"a\"\n[build]\ncmd = [\"echo ok\", \" \"]\n",
        "schema = 1\nname = \"a\"\n[build]\ncmd = [\"bad\\u0000cmd\"]\n",
    ] {
        assert!(
            NativePluginManifest::parse_toml(bad_manifest).is_err(),
            "{bad_manifest}"
        );
    }

    assert!(UserConfig::parse_toml(
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = \"\"\n",
    )
    .is_ok());
    assert!(UserConfig::parse_toml(
        "schema = 1\n[plugins.a]\nsource = \"git:/tmp/r\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbuild = [\"cargo build\", \"npm ci\"]\n",
    )
    .is_ok());
    assert!(NativePluginManifest::parse_toml(
        "schema = 1\nname = \"a\"\n[build]\ncmd = [\"cargo build\", \"npm ci\"]\n",
    )
    .is_ok());
}

#[test]
fn ordered_build_steps_reject_stale_reorder_and_stop_at_middle_failure() {
    use rexipe::build_state::{build_receipt_path, BuildStatus};
    use rexipe::commands::{cmd_list, load_lockfile};
    use rexipe::git::compute_build_cmd_hash;
    use rexipe::model::source::PluginId;
    use serde_json::Value;

    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/multi")).unwrap();
    fs::write(
        upstream.path().join(".gitignore"),
        "step1.txt\nstep2.txt\nfinal.txt\n",
    )
    .unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
        r#"
schema = 1
name = "multi"

[lua]
entry = "src/multi/init.lua"
paths = ["src"]

[build]
cmd = [
  "export REXIPE_TEST_LEAK=1; echo step1 > step1.txt",
  "if [ -n \"${REXIPE_TEST_LEAK:-}\" ]; then echo shell-leaked >&2; exit 9; fi; if [ -f \"$REXIPE_DATA_DIR/fail-middle\" ]; then echo middle-boom >&2; exit 7; fi; cat step1.txt > step2.txt",
  "cat step2.txt > final.txt",
]
outputs = ["final.txt"]
"#,
    )
    .unwrap();
    fs::write(
        upstream.path().join("src/multi/init.lua"),
        "return { setup = function() end }\n",
    )
    .unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init multi"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    let write_cfg = |extra: &str| {
        fs::write(
            &paths.config_path,
            format!(
                "schema = 1\n[plugins.multi]\nsource = \"git:{}\"\nadapter = \"native\"\n{extra}",
                upstream.path().display()
            ),
        )
        .unwrap();
    };
    write_cfg("");

    let synced = cmd_sync(&paths, false, true).unwrap();
    assert_eq!(synced.pending_builds, vec!["multi"]);

    let plan = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].steps.len(), 3);
    assert!(plan.entries[0].cmd.contains("[1/3]"));
    assert!(plan.entries[0].cmd.contains("[3/3]"));
    assert!(plan.entries[0].requires_approval);

    // Multi-step --force without --yes is still blocked before running any command.
    let unapproved = cmd_build(&paths, Some("multi"), false, true, true).unwrap_err();
    assert!(matches!(unapproved, RexipeError::Drift(_)));
    let checkout = paths.store_dir().join("multi");
    assert!(!checkout.join("step1.txt").exists());

    // Reordering steps changes plan_hash and rejects stale approval before step 1 runs.
    write_cfg("build = [\"echo two\", \"echo one\"]\n");
    let order_ab = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    write_cfg("build = [\"echo one\", \"echo two\"]\n");
    let order_ba = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    assert_ne!(order_ab.plan_hash, order_ba.plan_hash);

    let mut sink = RecordingSink::default();
    let stale_err = cmd_build_with_sink(
        &paths,
        &BuildOptions {
            target_id: Some("multi"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&order_ab.plan_hash),
        },
        &mut sink,
    )
    .unwrap_err();
    assert!(matches!(stale_err, RexipeError::PlanChanged { .. }));
    assert!(!checkout.join("step1.txt").exists());

    // Arrays with identical newline-joined text must still produce distinct plans and hashes.
    write_cfg("build = [\"echo a\\necho b\", \"echo c\"]\n");
    cmd_sync(&paths, false, true).unwrap();
    let split_left_plan = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    let split_left_hash = load_lockfile(&paths.lockfile_path)
        .unwrap()
        .unwrap()
        .plugin[0]
        .build_cmd_hash
        .clone();

    write_cfg("build = [\"echo a\", \"echo b\\necho c\"]\n");
    cmd_sync(&paths, false, true).unwrap();
    let split_right_plan = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    let split_right_hash = load_lockfile(&paths.lockfile_path)
        .unwrap()
        .unwrap()
        .plugin[0]
        .build_cmd_hash
        .clone();
    assert_ne!(split_left_plan.plan_hash, split_right_plan.plan_hash);
    assert_ne!(split_left_hash, split_right_hash);

    // Restore native manifest multi-step sequence and fail on step 2/3.
    write_cfg("");
    cmd_sync(&paths, false, true).unwrap();
    let lock_before_build = fs::read_to_string(&paths.lockfile_path).unwrap();
    let multi_data = paths.plugin_data_dir(&PluginId::new("multi").unwrap());
    fs::write(multi_data.join("fail-middle"), "1").unwrap();

    let native_plan = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    sink.events.clear();
    let fail_err = cmd_build_with_sink(
        &paths,
        &BuildOptions {
            target_id: Some("multi"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&native_plan.plan_hash),
        },
        &mut sink,
    )
    .unwrap_err();
    let fail_msg = fail_err.to_string();
    assert!(fail_msg.contains("2/3"), "{fail_msg}");
    assert!(fail_msg.contains("multi"), "{fail_msg}");
    assert!(fail_msg.contains("middle-boom"), "{fail_msg}");
    assert!(fail_msg.contains("fail-middle"), "{fail_msg}");
    assert!(checkout.join("step1.txt").is_file());
    assert!(!checkout.join("step2.txt").exists());
    assert!(!checkout.join("final.txt").exists());
    assert!(!build_receipt_path(&multi_data).exists());

    assert!(sink.events.iter().any(|e| matches!(
        e,
        ProgressEvent::StageDone { id, stage, detail }
            if id == "multi" && stage == "build 1/3" && detail == "ok"
    )));
    assert!(sink.events.iter().any(|e| matches!(
        e,
        ProgressEvent::StageDone { id, stage, detail }
            if id == "multi" && stage == "build 2/3" && detail.starts_with("failed:")
    )));
    assert!(!sink.events.iter().any(|e| matches!(
        e,
        ProgressEvent::StageStart { stage, .. } if stage == "build 3/3"
    )));

    let listed_failed = cmd_list(&paths).unwrap();
    assert!(listed_failed[0].needs_build);
    assert_eq!(listed_failed[0].build_status, BuildStatus::PendingBuild);
    assert_eq!(listed_failed[0].build_steps.len(), 3);

    // Fix middle step and execute full approved sequence to completion.
    fs::remove_file(multi_data.join("fail-middle")).unwrap();
    let ok_plan = cmd_build_plan(&paths, Some("multi"), false).unwrap();
    let built = cmd_build_with_sink(
        &paths,
        &BuildOptions {
            target_id: Some("multi"),
            approve: true,
            force: false,
            no_reload: true,
            stream_output: false,
            expect_plan: Some(&ok_plan.plan_hash),
        },
        &mut sink,
    )
    .unwrap();
    assert_eq!(built.built.len(), 1);
    assert_eq!(built.built[0].steps.len(), 3);
    assert!(checkout.join("final.txt").is_file());
    assert!(build_receipt_path(&multi_data).is_file());
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        lock_before_build
    );
    let listed_ok = cmd_list(&paths).unwrap();
    assert!(!listed_ok[0].needs_build);
    assert_eq!(listed_ok[0].build_status, BuildStatus::ArtifactsVerified);
    assert!(fs::read_to_string(paths.manifest_path())
        .unwrap()
        .contains("id = \"multi\""));

    // Explicit build = "" disables multi-step manifest build.
    write_cfg("build = \"\"\n");
    let listed_disabled = cmd_list(&paths).unwrap();
    assert!(!listed_disabled[0].needs_build);
    assert_eq!(listed_disabled[0].build_status, BuildStatus::NotRequired);
    assert!(listed_disabled[0].build_cmd.is_none());
    assert!(listed_disabled[0].build_steps.is_empty());

    // Single-step array preserves singleton hash and omits `steps` / `build_steps` in JSON.
    write_cfg("build = [\"  echo   single  \"]\n");
    cmd_sync(&paths, false, true).unwrap();
    let single_hash = load_lockfile(&paths.lockfile_path)
        .unwrap()
        .unwrap()
        .plugin[0]
        .build_cmd_hash
        .clone();
    assert_eq!(
        single_hash,
        compute_build_cmd_hash(Some("  echo   single  "))
    );

    let run_json = |args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .args([
                "--config",
                &paths.config_path.to_string_lossy(),
                "--lockfile",
                &paths.lockfile_path.to_string_lossy(),
                "--data-dir",
                &paths.data_dir.to_string_lossy(),
                "--json",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let single_list = run_json(&["list"]);
    assert_eq!(single_list[0]["build_cmd"], "echo   single");
    assert!(single_list[0].get("build_steps").is_none());

    let single_plan = run_json(&["build", "multi", "--plan"]);
    assert_eq!(single_plan["entries"][0]["cmd"], "echo   single");
    assert!(single_plan["entries"][0].get("steps").is_none());
    let single_report = run_json(&[
        "build",
        "multi",
        "--yes",
        "--expect-plan",
        single_plan["plan_hash"].as_str().unwrap(),
        "--no-reload",
    ]);
    assert_eq!(single_report["built"][0]["cmd"], "echo   single");
    assert!(single_report["built"][0].get("steps").is_none());

    // Single-step --force without --yes keeps legacy CLI behavior.
    let force_single = cmd_build(&paths, Some("multi"), false, true, true).unwrap();
    assert_eq!(force_single.built.len(), 1);
}
