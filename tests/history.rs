use rexipe::commands::{
    apply_restore, apply_restore_by_id, apply_version, cmd_history, cmd_list, cmd_rollback,
    cmd_sync, cmd_update, load_lockfile, preview_restore, preview_version, RuntimePaths,
};
use rexipe::error::RexipeError;
use rexipe::git::GitRunner;
use rexipe::model::history::{HistoryFile, HistoryOperation, HistoryOutcome};
use rexipe::model::source::{PluginId, VersionTarget};
use rexipe::progress::NoopSink;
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
    assert!(status.success(), "git {args:?} failed");
}

fn init_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
}

fn commit_file(dir: &Path, rel: &str, contents: &str, msg: &str) -> String {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", msg]);
    GitRunner::rev_parse_head(dir).unwrap()
}

fn runtime_paths(root: &Path) -> RuntimePaths {
    RuntimePaths {
        config_path: root.join("plugins.toml"),
        lockfile_path: root.join("plugins.lock"),
        data_dir: root.join("data"),
    }
}

#[test]
fn update_a_and_b_then_restore_a_leaves_b_untouched_and_survives_sync() {
    let repo_a = TempDir::new().unwrap();
    let repo_b = TempDir::new().unwrap();
    init_repo(repo_a.path());
    init_repo(repo_b.path());

    let a_v1 = commit_file(repo_a.path(), "init.lua", "return { v = 1 }\n", "a v1");
    let b_v1 = commit_file(repo_b.path(), "init.lua", "return { v = 1 }\n", "b v1");

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.beta]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo_a.path().display(),
            repo_b.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    // Advance both A and B upstream, then update all.
    let a_v2 = commit_file(repo_a.path(), "init.lua", "return { v = 2 }\n", "a v2");
    let b_v2 = commit_file(repo_b.path(), "init.lua", "return { v = 2 }\n", "b v2");
    cmd_update(&paths, None, true).unwrap();

    let lock_after_update = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    assert_eq!(
        lock_after_update
            .find(&PluginId::new("alpha").unwrap())
            .unwrap()
            .rev,
        a_v2
    );
    assert_eq!(
        lock_after_update
            .find(&PluginId::new("beta").unwrap())
            .unwrap()
            .rev,
        b_v2
    );

    // Inspect persisted history (newest first).
    let report = cmd_history(&paths, None, None).unwrap();
    assert!(report.warning.is_none());
    let update_entry = report
        .entries
        .iter()
        .find(|e| e.operation == HistoryOperation::Update)
        .expect("update history entry");
    assert_eq!(update_entry.outcome, HistoryOutcome::Committed);
    assert_eq!(update_entry.changes.len(), 2);

    // Preview restoring alpha from that update entry.
    let plan = preview_restore(&paths, update_entry.id, "alpha").unwrap();
    assert_eq!(plan.current_rev, a_v2);
    assert_eq!(plan.target_rev, a_v1);
    assert_eq!(plan.affected_plugins, vec!["alpha".to_string()]);
    assert!(plan.declaration_edit.is_none());
    assert!(!plan.needs_build);

    // Apply restore for alpha; beta must stay at b_v2.
    let mut sink = NoopSink;
    let restored = apply_restore(&paths, &plan, true, &mut sink).unwrap();
    assert_eq!(restored.old_rev, a_v2);
    assert_eq!(restored.new_rev, a_v1);
    assert!(restored.declaration_edited.is_none());

    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("alpha")).unwrap(),
        a_v1
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("beta")).unwrap(),
        b_v2
    );
    let lock_after_restore = load_lockfile(&paths.lockfile_path).unwrap().unwrap();
    assert_eq!(
        lock_after_restore
            .find(&PluginId::new("alpha").unwrap())
            .unwrap()
            .rev,
        a_v1
    );
    assert_eq!(
        lock_after_restore
            .find(&PluginId::new("beta").unwrap())
            .unwrap()
            .rev,
        b_v2
    );

    // Result must survive both normal sync and locked sync.
    cmd_sync(&paths, false, true).unwrap();
    cmd_sync(&paths, true, true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("alpha")).unwrap(),
        a_v1
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("beta")).unwrap(),
        b_v2
    );

    // History persists across fresh reads and records the restore entry.
    let after_report = cmd_history(&paths, Some("alpha"), None).unwrap();
    assert_eq!(after_report.entries[0].operation, HistoryOperation::Restore);
    assert_eq!(
        after_report.entries[0].changes[0].old_rev(),
        Some(a_v2.as_str())
    );
    assert_eq!(
        after_report.entries[0].changes[0].new_rev(),
        Some(a_v1.as_str())
    );
    let _ = b_v1;
}

#[test]
fn restore_reverts_declaration_target_preserving_comments_and_can_be_rolled_back() {
    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    let v1 = commit_file(repo.path(), "init.lua", "return { v = 1 }\n", "v1");
    run_git(repo.path(), &["tag", "v1.0.0"]);
    run_git(repo.path(), &["switch", "-c", "next"]);
    let next_rev = commit_file(repo.path(), "init.lua", "return { v = 2 }\n", "next");
    run_git(repo.path(), &["switch", "main"]);

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    let fragment = work.path().join("frag.toml");
    fs::write(&paths.config_path, "schema = 1\ninclude = [\"frag.toml\"]\n").unwrap();
    fs::write(
        &fragment,
        format!(
            "# keep header comment\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nversion = \"^1.0\" # keep inline\n",
            repo.path().display()
        ),
    )
    .unwrap();

    cmd_sync(&paths, false, true).unwrap();

    let vplan = preview_version(&paths, "demo", None, Some("next")).unwrap();
    let mut sink = NoopSink;
    apply_version(&paths, &vplan, true, &mut sink).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("demo")).unwrap(),
        next_rev
    );
    assert!(fs::read_to_string(&fragment)
        .unwrap()
        .contains("branch = \"next\" # keep inline"));

    let history = cmd_history(&paths, Some("demo"), None).unwrap();
    let target_entry = history
        .entries
        .iter()
        .find(|e| e.operation == HistoryOperation::VersionTarget)
        .expect("version target entry");

    let rplan = preview_restore(&paths, target_entry.id, "demo").unwrap();
    let decl_edit = rplan
        .declaration_edit
        .as_ref()
        .expect("declaration edit preview");
    assert_eq!(decl_edit.declaration, fragment);
    assert_eq!(decl_edit.from, VersionTarget::Branch("next".into()));
    assert_eq!(
        decl_edit.to,
        "version:^1.0".parse::<VersionTarget>().unwrap()
    );

    let restored = apply_restore(&paths, &rplan, true, &mut sink).unwrap();
    assert_eq!(restored.declaration_edited.as_deref(), Some(fragment.as_path()));
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("demo")).unwrap(),
        v1
    );
    let after_frag = fs::read_to_string(&fragment).unwrap();
    assert!(after_frag.contains("# keep header comment"));
    assert!(after_frag.contains("version = \"^1.0\" # keep inline"));
    assert!(!after_frag.contains("branch ="));

    // Survives sync + locked sync.
    cmd_sync(&paths, false, true).unwrap();
    cmd_sync(&paths, true, true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("demo")).unwrap(),
        v1
    );

    // Restoring directly after another target edit records TargetDeclarationUndo so R rollback undoes the restore.
    let vplan2 = preview_version(&paths, "demo", None, Some("next")).unwrap();
    apply_version(&paths, &vplan2, true, &mut sink).unwrap();
    let history2 = cmd_history(&paths, Some("demo"), None).unwrap();
    let latest_vt = history2
        .entries
        .iter()
        .find(|e| e.operation == HistoryOperation::VersionTarget)
        .unwrap();
    apply_restore_by_id(&paths, latest_vt.id, "demo", true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("demo")).unwrap(),
        v1
    );
    // Rollback (R) should undo the restore and return to `next` branch + commit.
    let rb = cmd_rollback(&paths, true).unwrap();
    assert_eq!(rb.declarations_restored, vec![fragment.clone()]);
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("demo")).unwrap(),
        next_rev
    );
    assert!(fs::read_to_string(&fragment)
        .unwrap()
        .contains("branch = \"next\""));
}

#[test]
fn restore_refuses_edited_target_dirty_checkout_missing_commit_and_incompatible_deps() {
    let lib_repo = TempDir::new().unwrap();
    let app_repo = TempDir::new().unwrap();
    init_repo(lib_repo.path());
    init_repo(app_repo.path());

    commit_file(
        lib_repo.path(),
        "rexipe.toml",
        "schema = 1\nname = \"lib\"\n[lua]\nentry = \"init.lua\"\n",
        "lib manifest",
    );
    commit_file(lib_repo.path(), "init.lua", "return { v = 1 }\n", "lib v1");
    run_git(lib_repo.path(), &["tag", "v1.0.0"]);
    commit_file(lib_repo.path(), "init.lua", "return { v = 2 }\n", "lib v2");
    run_git(lib_repo.path(), &["tag", "v2.0.0"]);

    // App v1 depends on lib ^1.0
    commit_file(
        app_repo.path(),
        "rexipe.toml",
        &format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"init.lua\"\n[dependencies.lib]\nsource = \"git:{}\"\nversion = \"^1.0\"\nadapter = \"native\"\n",
            lib_repo.path().display()
        ),
        "app v1 manifest",
    );
    let app_v1 = commit_file(app_repo.path(), "init.lua", "return { v = 1 }\n", "app v1");
    run_git(app_repo.path(), &["tag", "v1.0.0"]);

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^1.0\"\n[plugins.lib]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^1.0\"\n",
            app_repo.path().display(),
            lib_repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // App v2 depends on lib ^2.0
    commit_file(
        app_repo.path(),
        "rexipe.toml",
        &format!(
            "schema = 1\nname = \"app\"\n[lua]\nentry = \"init.lua\"\n[dependencies.lib]\nsource = \"git:{}\"\nversion = \"^2.0\"\nadapter = \"native\"\n",
            lib_repo.path().display()
        ),
        "app v2 manifest",
    );
    let app_v2 = commit_file(app_repo.path(), "init.lua", "return { v = 2 }\n", "app v2");
    run_git(app_repo.path(), &["tag", "v2.0.0"]);

    // Move both to ^2.0 in config and sync.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^2.0\"\n[plugins.lib]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^2.0\"\n",
            app_repo.path().display(),
            lib_repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let history = cmd_history(&paths, Some("app"), None).unwrap();
    let sync_v2 = history
        .entries
        .iter()
        .find(|e| e.changes.iter().any(|c| c.id.as_str() == "app" && c.old_rev() == Some(app_v1.as_str())))
        .expect("app v1->v2 entry");

    // 1. Declaration target was edited to ^2.0 while entry had no declaration_change -> refused.
    let err = preview_restore(&paths, sync_v2.id, "app").unwrap_err();
    assert!(
        matches!(&err, RexipeError::Drift(msg) if msg.contains("declaration target")),
        "expected target drift error, got {err}"
    );

    // 2. Even if declaration allows both (default), lib is locked at 2.0.0 while app v1 needs ^1.0 -> refused without moving lib.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.app]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.lib]\nsource = \"git:{}\"\nadapter = \"native\"\nversion = \"^2.0\"\n",
            app_repo.path().display(),
            lib_repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    // Create a clean history entry where app moves from v1 to v2 with default target by editing history lock entry?
    // Better: switch app to v1.0.0? No, lib is 2.0.0 so we test via a recorded VersionTarget edit.
    // Let's test dependency conflict cleanly: switch app from default (currently at app_v2) with a recorded change whose old_lock is app_v1.
    let hist_raw = fs::read_to_string(paths.history_path()).unwrap();
    let mut hist_file = HistoryFile::parse_json(&hist_raw).unwrap();
    let mut synthetic_change = sync_v2
        .changes
        .iter()
        .find(|c| c.id.as_str() == "app")
        .unwrap()
        .clone();
    synthetic_change.old_lock.as_mut().unwrap().target = Some(VersionTarget::Default);
    let synth_id = hist_file.append(
        rexipe::model::history::HistoryEntry {
            id: 0,
            timestamp_unix: 1,
            operation: HistoryOperation::Update,
            outcome: HistoryOutcome::Committed,
            detail: None,
            reloaded: false,
            changes: vec![synthetic_change],
        },
        200,
    );
    fs::write(paths.history_path(), hist_file.to_json_string().unwrap()).unwrap();

    let dep_err = preview_restore(&paths, synth_id, "app").unwrap_err();
    assert!(
        matches!(&dep_err, RexipeError::Config(msg) if msg.contains("does not satisfy") && msg.contains("refusing to move 'lib'")),
        "expected dependency conflict refusal, got {dep_err}"
    );
    // Ensure app and lib checkouts were untouched.
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("app")).unwrap(),
        app_v2
    );

    // 3. Dirty checkout refusal.
    fs::write(paths.store_dir().join("app/untracked.txt"), "dirty").unwrap();
    let dirty_err = preview_restore(&paths, synth_id, "app").unwrap_err();
    assert!(
        matches!(&dirty_err, RexipeError::Drift(msg) if msg.contains("uncommitted or untracked")),
        "expected dirty refusal, got {dirty_err}"
    );
    fs::remove_file(paths.store_dir().join("app/untracked.txt")).unwrap();

    // 4. Missing commit refusal.
    let mut missing_file = HistoryFile::parse_json(&fs::read_to_string(paths.history_path()).unwrap()).unwrap();
    let mut missing_change = sync_v2
        .changes
        .iter()
        .find(|c| c.id.as_str() == "app")
        .unwrap()
        .clone();
    missing_change.old_lock.as_mut().unwrap().rev = "0".repeat(40);
    missing_change.old_lock.as_mut().unwrap().target = Some(VersionTarget::Default);
    let missing_id = missing_file.append(
        rexipe::model::history::HistoryEntry {
            id: 0,
            timestamp_unix: 2,
            operation: HistoryOperation::Update,
            outcome: HistoryOutcome::Committed,
            detail: None,
            reloaded: false,
            changes: vec![missing_change],
        },
        200,
    );
    fs::write(paths.history_path(), missing_file.to_json_string().unwrap()).unwrap();
    let missing_err = preview_restore(&paths, missing_id, "app").unwrap_err();
    assert!(
        matches!(&missing_err, RexipeError::Drift(msg) if msg.contains("not available")),
        "expected missing commit refusal, got {missing_err}"
    );
}

#[test]
fn malformed_history_does_not_block_list_or_sync_and_preserves_corrupt_evidence() {
    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    commit_file(repo.path(), "init.lua", "return { v = 1 }\n", "v1");

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // Corrupt history.json with malformed bytes.
    let corrupt_payload = b"{not-valid-json\xff\xfe";
    fs::write(paths.history_path(), corrupt_payload).unwrap();

    // Routine list must succeed without failing on corrupt history (and never reads history).
    let listed = cmd_list(&paths).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "alpha");

    // History view surfaces warning instead of crashing.
    let hist_report = cmd_history(&paths, None, None).unwrap();
    assert!(hist_report.entries.is_empty());
    assert!(hist_report.warning.is_some());

    // Routine sync with no changes must still succeed.
    cmd_sync(&paths, false, true).unwrap();

    // Next committed update preserves corrupt evidence and writes a valid new history file.
    commit_file(repo.path(), "init.lua", "return { v = 2 }\n", "v2");
    cmd_update(&paths, Some("alpha"), true).unwrap();

    let preserved: Vec<_> = fs::read_dir(&paths.data_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("history.json.corrupt-")
        })
        .collect();
    assert_eq!(preserved.len(), 1, "corrupt evidence must be preserved");
    assert_eq!(fs::read(preserved[0].path()).unwrap(), corrupt_payload);

    let recovered = cmd_history(&paths, None, None).unwrap();
    assert!(recovered.warning.is_none());
    assert_eq!(recovered.entries.len(), 1);
    assert_eq!(recovered.entries[0].operation, HistoryOperation::Update);
}

#[cfg(unix)]
#[test]
fn failed_reload_rolls_back_history_and_retention_limit_bounds_entries() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    let v1 = commit_file(repo.path(), "init.lua", "return { v = 1 }\n", "v1");

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[settings]\nhistory_limit = 2\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let before_history = fs::read_to_string(paths.history_path()).unwrap();

    // Fake rex binary that fails `rex config check`.
    let fake_rex = work.path().join("rex");
    fs::write(
        &fake_rex,
        "#!/bin/sh\ncase \"$*\" in\n  version) echo 'api: revision 69';;\n  'config check') echo 'boom' >&2; exit 1;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_rex, fs::Permissions::from_mode(0o755)).unwrap();

    let v2 = commit_file(repo.path(), "init.lua", "return { v = 2 }\n", "v2");
    let failed_out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .arg("--config")
        .arg(&paths.config_path)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .args(["--json-events", "update", "alpha"])
        .env("REXIPE_REX_BIN", &fake_rex)
        .env_remove("REX_SERVER")
        .output()
        .unwrap();
    assert!(!failed_out.status.success());
    // History must not have recorded the failed update; checkout rolled back to v1.
    assert_eq!(fs::read_to_string(paths.history_path()).unwrap(), before_history);
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("alpha")).unwrap(),
        v1
    );

    // Perform 3 successful updates with history_limit = 2 -> only 2 entries kept.
    cmd_update(&paths, Some("alpha"), true).unwrap();
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("alpha")).unwrap(),
        v2
    );
    commit_file(repo.path(), "init.lua", "return { v = 3 }\n", "v3");
    cmd_update(&paths, Some("alpha"), true).unwrap();
    let v4 = commit_file(repo.path(), "init.lua", "return { v = 4 }\n", "v4");
    cmd_update(&paths, Some("alpha"), true).unwrap();

    let bounded = cmd_history(&paths, None, None).unwrap();
    assert_eq!(bounded.limit, 2);
    assert_eq!(bounded.entries.len(), 2);
    assert_eq!(
        bounded.entries[0].changes[0].new_rev(),
        Some(v4.as_str())
    );
}

#[test]
fn restore_surfaces_needs_build_and_history_reads_bounded_fixture_quickly() {
    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    commit_file(
        repo.path(),
        "rexipe.toml",
        "schema = 1\nname = \"builder\"\n[lua]\nentry = \"init.lua\"\n[build]\ncmd = \"echo built > built.out\"\n",
        "manifest",
    );
    let v1 = commit_file(repo.path(), "init.lua", "return { v = 1 }\n", "v1");

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.builder]\nsource = \"git:{}\"\nadapter = \"native\"\n",
            repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    commit_file(repo.path(), "init.lua", "return { v = 2 }\n", "v2");
    cmd_update(&paths, Some("builder"), true).unwrap();

    let hist = cmd_history(&paths, Some("builder"), None).unwrap();
    let upd = hist
        .entries
        .iter()
        .find(|e| e.operation == HistoryOperation::Update)
        .unwrap();
    let plan = preview_restore(&paths, upd.id, "builder").unwrap();
    assert!(plan.needs_build);
    let mut sink = NoopSink;
    let restored = apply_restore(&paths, &plan, true, &mut sink).unwrap();
    assert!(restored.needs_build);
    assert_eq!(restored.new_rev, v1);

    // Populate history to the default 200-entry retention cap and verify open time is fast.
    let mut full = HistoryFile::parse_json(&fs::read_to_string(paths.history_path()).unwrap()).unwrap();
    let template = full.entries[0].clone();
    while full.entries.len() < 200 {
        full.append(template.clone(), 200);
    }
    fs::write(paths.history_path(), full.to_json_string().unwrap()).unwrap();

    let start = std::time::Instant::now();
    let loaded = cmd_history(&paths, None, None).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(loaded.entries.len(), 200);
    assert!(
        elapsed.as_millis() < 150,
        "opening 200-entry history took {elapsed:?}"
    );
}

#[test]
fn cli_history_and_restore_preview_apply_roundtrip_over_json_events() {
    let repo_a = TempDir::new().unwrap();
    let repo_b = TempDir::new().unwrap();
    init_repo(repo_a.path());
    init_repo(repo_b.path());
    let a1 = commit_file(repo_a.path(), "init.lua", "return { v = 1 }\n", "a1");
    commit_file(repo_b.path(), "init.lua", "return { v = 1 }\n", "b1");

    let work = TempDir::new().unwrap();
    let paths = runtime_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.beta]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo_a.path().display(),
            repo_b.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    commit_file(repo_a.path(), "init.lua", "return { v = 2 }\n", "a2");
    let b2 = commit_file(repo_b.path(), "init.lua", "return { v = 2 }\n", "b2");
    cmd_update(&paths, None, true).unwrap();

    let run_events = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .arg("--config")
            .arg(&paths.config_path)
            .arg("--data-dir")
            .arg(&paths.data_dir)
            .arg("--json-events")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    };

    let hist_ev = run_events(&["history"]);
    assert_eq!(hist_ev["ok"], true);
    let update_entry = hist_ev["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["operation"] == "update")
        .unwrap();
    let entry_id = update_entry["id"].as_u64().unwrap().to_string();

    let prev_ev = run_events(&["restore-preview", "--entry", &entry_id, "alpha"]);
    assert_eq!(prev_ev["ok"], true);
    let plan_json = prev_ev["result"].to_string();

    let apply_ev = run_events(&["restore-apply", "--plan", &plan_json, "--no-reload"]);
    assert_eq!(apply_ev["ok"], true);
    assert_eq!(apply_ev["result"]["new_rev"], a1);
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("alpha")).unwrap(),
        a1
    );
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("beta")).unwrap(),
        b2
    );
}

#[test]
fn post_commit_cleanup_failure_marks_history_entry_and_pinned_restore_is_refused() {
    let tmp = TempDir::new().unwrap();
    let paths = runtime_paths(tmp.path());
    let repo = TempDir::new().unwrap();
    init_repo(repo.path());
    let _v1 = commit_file(repo.path(), "init.lua", "return { v = 1 }\n", "v1");
    let _v2 = commit_file(repo.path(), "init.lua", "return { v = 2 }\n", "v2");

    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    let _v3 = commit_file(repo.path(), "init.lua", "return { v = 3 }\n", "v3");
    cmd_update(&paths, None, true).unwrap();

    // Pinned plugin restore must be refused.
    let hist = cmd_history(&paths, Some("demo"), None).unwrap();
    let upd_id = hist.entries[0].id;
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\npin = true\n",
            repo.path().display()
        ),
    )
    .unwrap();
    let pin_err = preview_restore(&paths, upd_id, "demo").unwrap_err();
    assert!(
        pin_err.to_string().contains("pinned"),
        "expected pinned refusal, got: {pin_err}"
    );

    // Unpin, plant a service unit, and run remove with an empty PATH so service cleanup fails.
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            repo.path().display()
        ),
    )
    .unwrap();
    let unit = tmp.path().join(if cfg!(target_os = "macos") {
        "Library/LaunchAgents/dev.rexipe.service.demo.plist"
    } else {
        "systemd/user/rexipe-demo.service"
    });
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "unit").unwrap();

    let empty_bin = tmp.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("PATH", &empty_bin)
        .arg("--config")
        .arg(&paths.config_path)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .args(["--json-events", "remove", "demo", "--no-reload"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");

    let report = cmd_history(&paths, None, None).unwrap();
    assert_eq!(report.entries[0].operation, HistoryOperation::Remove);
    assert_eq!(
        report.entries[0].outcome,
        HistoryOutcome::CommittedCleanupFailed
    );
}
