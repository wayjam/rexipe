use rexipe::commands::{
    cmd_add, cmd_build, cmd_build_plan, cmd_build_with_sink, cmd_sync, cmd_update, BuildOptions,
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
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.plugin_a]\nsource = \"git:{}\"\n",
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
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.plugin_b]\nsource = \"git:{}\"\n",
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
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.plugin_c]\nsource = \"git:{}\"\n",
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
        upstream.path().join("rex-plugin.toml"),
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
            "schema = 1\n[plugins.plugin_d]\nsource = \"git:{}\"\n",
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
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nbuild = \"echo built-a\"\n",
            upstream_a.path().display()
        ),
    )
    .unwrap();

    let synced = cmd_sync(&paths, false, true).unwrap();
    assert_eq!(synced.pending_builds, vec!["alpha"]);

    let added = cmd_add(
        &paths,
        &format!("git:{}", upstream_b.path().display()),
        Some("beta"),
        None,
        Some("echo failing-step >&2; exit 7"),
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
