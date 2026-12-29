use rexipe::commands::{
    cmd_sync, diff_update, diff_update_with_limits, preview_update, PluginListItem, RuntimePaths,
    UpdateDiff,
};
use rexipe::error::RexipeError;
use rexipe::git::GitRunner;
use rexipe::manager::state::{
    Effect, JobEvent, JobFailure, JobOutcome, JobRequest, ManagerState, ViewMode,
};
use rexipe::manager::view::{Node, Tone};
use rexipe::model::source::PluginId;
use rexipe::progress::NoopSink;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?} failed: {out:?}", args);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-b", "main"]);
}

fn sample_plugin(id: &str) -> PluginListItem {
    PluginListItem {
        id: id.into(),
        source: format!("github:example/{id}"),
        enabled: true,
        pin: false,
        dev: false,
        transitive: false,
        editable: true,
        version: None,
        branch: Some("main".into()),
        locked_version: Some("main".into()),
        locked_rev: Some("a".repeat(40)),
        adapter: Some("lua-file".into()),
        installed: true,
        needs_build: false,
        build_status: rexipe::build_state::BuildStatus::NotRequired,
        missing_build_outputs: Vec::new(),
        build_cmd: None,
        build_steps: Vec::new(),
        blocks: Vec::new(),
        has_service: false,
        daemon: None,
        plugin_dir: PathBuf::from(format!("/tmp/plugins/{id}")),
        deps: Vec::new(),
    }
}

fn run_events(dir: &Path, args: &[&str], extra_env: &[(&str, &str)], status: i32) -> Vec<Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rexipe"));
    cmd.current_dir(dir)
        .args([
            "--config",
            "plugins.toml",
            "--data-dir",
            "data",
            "--json-events",
        ])
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(status), "{out:?}");
    let records: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(records.iter().all(|e| e["v"] == 1));
    assert_eq!(records.last().unwrap()["ok"], status == 0);
    records
}

#[cfg(unix)]
#[test]
fn update_diff_shows_added_removed_lines_ignores_external_diff_color_replace_and_escapes_controls() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let upstream = root.join("upstream");
    init_repo(&upstream);

    fs::write(upstream.join(".gitattributes"), "*.lua diff=evil\n").unwrap();
    fs::write(
        upstream.join("init.lua"),
        "local old_line = 'before'\nreturn old_line\n",
    )
    .unwrap();
    git_in(&upstream, &["add", "."]);
    git_in(&upstream, &["commit", "-m", "v1"]);
    let sha1 = GitRunner::rev_parse_head(&upstream).unwrap();

    let paths = RuntimePaths {
        config_path: root.join("plugins.toml"),
        lockfile_path: root.join("plugins.lock"),
        data_dir: root.join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbranch = \"main\"\n",
            upstream.display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // Commit v2 with added/removed lines, ANSI/OSC/bidi control chars, and a binary file.
    fs::write(
        upstream.join("init.lua"),
        "local new_line = '\x1b[31mred\x1b]0;title\x07\u{202e}after'\nreturn new_line\n",
    )
    .unwrap();
    fs::write(upstream.join("asset.bin"), [0u8, 1, 2, 0, 255, 128, 0, 9]).unwrap();
    git_in(&upstream, &["add", "."]);
    git_in(&upstream, &["commit", "-m", "v2"]);
    let sha2 = GitRunner::rev_parse_head(&upstream).unwrap();

    // Create a third commit and install a `git replace` ref on the managed checkout
    // to prove diff refuses replacement and reads the real immutable sha2 commit.
    let mut sink = NoopSink;
    let plan = preview_update(&paths, vec!["alpha".into()], &mut sink).unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].old_head, sha1);
    assert_eq!(plan.entries[0].new_head, sha2);

    let managed = paths.store_dir().join("alpha");
    fs::write(upstream.join("init.lua"), "return 'spoofed_replace'\n").unwrap();
    git_in(&upstream, &["add", "."]);
    git_in(&upstream, &["commit", "-m", "spoof"]);
    let spoof_sha = GitRunner::rev_parse_head(&upstream).unwrap();
    git_in(&managed, &["fetch", "--quiet", "origin"]);
    git_in(&managed, &["replace", &sha2, &spoof_sha]);

    // Configure hostile global Git config + env trying to run external diff/textconv/color.
    let marker = root.join("external_diff_ran");
    let helper = root.join("evil_diff.sh");
    fs::write(
        &helper,
        format!("#!/bin/sh\ntouch '{}'\necho EVIL_HELPER\n", marker.display()),
    )
    .unwrap();
    let mut perms = fs::metadata(&helper).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper, perms).unwrap();

    let global_cfg = root.join("gitconfig");
    fs::write(
        &global_cfg,
        format!(
            "[color]\n\tui = always\n\tdiff = always\n[diff]\n\texternal = {h}\n\tnoprefix = true\n\tmnemonicPrefix = true\n[diff \"evil\"]\n\tcommand = {h}\n\ttextconv = {h}\n[core]\n\tpager = {h}\n",
            h = helper.display()
        ),
    )
    .unwrap();

    let records = run_events(
        root,
        &["update-diff", "--from", &sha1, "--to", &sha2, "alpha"],
        &[
            ("GIT_CONFIG_GLOBAL", global_cfg.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_EXTERNAL_DIFF", helper.to_str().unwrap()),
            ("GIT_PAGER", helper.to_str().unwrap()),
        ],
        0,
    );
    assert!(!marker.exists(), "external diff/textconv helper must never execute");

    let diff: UpdateDiff =
        serde_json::from_value(records.last().unwrap()["result"].clone()).unwrap();
    assert_eq!(diff.id.as_str(), "alpha");
    assert_eq!(diff.from, sha1);
    assert_eq!(diff.to, sha2);
    assert!(!diff.truncated);
    assert_eq!(diff.binary_files, vec!["asset.bin"]);

    let joined = diff.lines.join("\n");
    assert!(joined.contains("-local old_line = 'before'"), "{joined}");
    assert!(joined.contains("+local new_line = '"), "{joined}");
    assert!(!joined.contains("spoofed_replace"), "git replace must not spoof diff: {joined}");
    assert!(
        !joined.contains('\x1b') && !joined.contains('\x07') && !joined.contains('\u{202e}'),
        "control and bidi characters must be rendered inert: {joined:?}"
    );
    assert!(joined.contains("Binary files "), "{joined}");

    // Reject non-commit OIDs (blob/tree) and non-full SHAs.
    let tree_sha = git_in(&managed, &["rev-parse", &format!("{sha2}^{{tree}}")]);
    let err = diff_update(&paths, "alpha", &sha1, &tree_sha).unwrap_err();
    assert!(matches!(err, RexipeError::Git(_)));

    let err = diff_update(&paths, "alpha", &sha1[..8], &sha2).unwrap_err();
    assert!(matches!(err, RexipeError::Config(_)));
    assert_eq!(err.exit_code(), 3);

    let err = diff_update(&paths, "../upstream", &sha1, &sha2).unwrap_err();
    assert!(matches!(err, RexipeError::Source(_)));

    // Reject a symlinked checkout escaping the managed store.
    let outside = root.join("outside_repo");
    init_repo(&outside);
    std::os::unix::fs::symlink(&outside, paths.store_dir().join("escaped")).unwrap();
    let err = diff_update(&paths, "escaped", &sha1, &sha2).unwrap_err();
    assert!(matches!(err, RexipeError::Config(_)));
}

#[test]
fn update_diff_bounds_large_patches_and_reports_truncation() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let upstream = root.join("upstream");
    init_repo(&upstream);

    fs::write(upstream.join("init.lua"), "return {}\n").unwrap();
    fs::write(upstream.join("big.lua"), "return 0\n").unwrap();
    fs::write(upstream.join("z-last.bin"), b"\0old").unwrap();
    git_in(&upstream, &["add", "."]);
    git_in(&upstream, &["commit", "-m", "v1"]);
    let sha1 = GitRunner::rev_parse_head(&upstream).unwrap();

    let paths = RuntimePaths {
        config_path: root.join("plugins.toml"),
        lockfile_path: root.join("plugins.lock"),
        data_dir: root.join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.big]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\nbranch = \"main\"\n",
            upstream.display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    let mut content = String::new();
    for i in 0..500 {
        content.push_str(&format!("local line_{i} = 'payload_payload_payload_{i}'\n"));
    }
    fs::write(upstream.join("big.lua"), content).unwrap();
    fs::write(upstream.join("z-last.bin"), b"\0new").unwrap();
    git_in(&upstream, &["add", "."]);
    git_in(&upstream, &["commit", "-m", "v2"]);
    let sha2 = GitRunner::rev_parse_head(&upstream).unwrap();

    let mut sink = NoopSink;
    preview_update(&paths, vec!["big".into()], &mut sink).unwrap();

    let by_bytes = diff_update_with_limits(&paths, "big", &sha1, &sha2, 512, 2000).unwrap();
    assert!(by_bytes.truncated);
    assert!(by_bytes.captured_bytes <= 512);
    assert_eq!(by_bytes.byte_limit, 512);
    assert_eq!(by_bytes.binary_files, ["z-last.bin"]);

    let by_lines = diff_update_with_limits(&paths, "big", &sha1, &sha2, 128 * 1024, 15).unwrap();
    assert!(by_lines.truncated);
    assert!(by_lines.lines.len() <= 15);
    assert_eq!(by_lines.line_limit, 15);
    assert_eq!(by_lines.binary_files, ["z-last.bin"]);
}

#[test]
fn manager_update_confirmation_browses_patches_without_approving_and_keeps_resize_gate() {
    let mut state = ManagerState::new(false, false);
    state.resize(60, 10);
    state.plugins = vec![sample_plugin("alpha"), sample_plugin("beta")];

    let effects = state.handle_key("U", None);
    let [Effect::StartQuery(preview_job, JobRequest::PreviewUpdate { ids })] = effects.as_slice()
    else {
        panic!("expected update preview query, got {effects:?}");
    };
    assert!(ids.is_empty());

    let from_a = "1".repeat(40);
    let to_a = "2".repeat(40);
    let from_b = "3".repeat(40);
    let to_b = "4".repeat(40);
    let plan = serde_json::from_value(serde_json::json!({
        "ids": [],
        "plan_hash": "sha256:plan-multi",
        "skipped": {},
        "entries": [
            {
                "id": "alpha",
                "source": "github:example/alpha",
                "target": "branch:main",
                "old_head": from_a,
                "new_head": to_a,
                "resolved_version": "main",
                "old_lock": {
                    "id": "alpha",
                    "source": "github:example/alpha",
                    "adapter": "lua-file",
                    "rev": from_a,
                    "tree_hash": "t1"
                },
                "non_fast_forward": false,
                "commits": ["2222222 feat alpha"],
                "stat": "1 file changed, 1 insertion(+), 1 deletion(-)"
            },
            {
                "id": "beta",
                "source": "github:example/beta",
                "target": "branch:main",
                "old_head": from_b,
                "new_head": to_b,
                "resolved_version": "main",
                "old_lock": {
                    "id": "beta",
                    "source": "github:example/beta",
                    "adapter": "lua-file",
                    "rev": from_b,
                    "tree_hash": "t2"
                },
                "non_fast_forward": true,
                "commits": ["4444444 rewind beta"],
                "stat": "2 files changed"
            }
        ]
    }))
    .unwrap();
    state.on_job_event(JobEvent::Finished {
        job_id: *preview_job,
        result: Ok(JobOutcome::UpdatePreview(plan)),
    });

    // Confirmation offers discoverable `d Diff` hint and still blocks `y` before full scroll.
    let Node::Page { hints, .. } = state.render_view() else {
        panic!("expected page");
    };
    assert!(hints.iter().any(|h| h.key == "d" && h.label == "Diff"));
    assert!(!hints.iter().any(|h| h.key == "y"));
    assert!(state.handle_key("y", None).is_empty());

    // Press `d` to load patch on demand for first candidate (alpha).
    let diff_effects = state.handle_key("d", None);
    let [Effect::StartQuery(diff_job_a, JobRequest::UpdateDiff { id, from, to })] =
        diff_effects.as_slice()
    else {
        panic!("expected UpdateDiff query, got {diff_effects:?}");
    };
    assert_eq!(id, "alpha");
    assert_eq!(from, &from_a);
    assert_eq!(to, &to_a);

    // Pressing `y` inside patch view must never approve or trigger a write.
    assert!(state.handle_key("y", None).is_empty());

    state.on_job_event(JobEvent::Finished {
        job_id: *diff_job_a,
        result: Ok(JobOutcome::UpdateDiff(UpdateDiff {
            id: PluginId::new("alpha").unwrap(),
            from: from_a.clone(),
            to: to_a.clone(),
            lines: vec![
                "diff --git a/init.lua b/init.lua".into(),
                "@@ -1 +1 @@".into(),
                "-return 'old_alpha'".into(),
                "+return 'new_alpha'".into(),
                "+-- extra line 1".into(),
                "+-- extra line 2".into(),
                "+-- extra line 3".into(),
                "+-- extra line 4".into(),
                "+-- extra line 5".into(),
                "+-- extra line 6".into(),
            ],
            binary_files: Vec::new(),
            truncated: false,
            captured_bytes: 200,
            byte_limit: 131072,
            line_limit: 2000,
        })),
    });

    let Node::Page { body, hints, .. } = state.render_view() else {
        panic!("expected patch page");
    };
    assert!(hints.iter().any(|h| h.key == "n/p"));
    assert!(hints.iter().any(|h| h.key == "Esc"));
    assert!(!hints.iter().any(|h| h.key == "y"));
    let Node::KvList { title, lines, .. } = *body else {
        panic!("expected KvList patch view");
    };
    assert!(title.contains("alpha") && title.contains("(1/2)"), "{title}");
    assert!(lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.text.contains("-return 'old_alpha'") && s.tone == Tone::Danger)));
    assert!(lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.text.contains("+return 'new_alpha'") && s.tone == Tone::Ok)));

    // Scroll patch to the bottom and verify `y` is still inert.
    state.handle_key("G", None);
    assert!(state.handle_key("y", None).is_empty());

    // Switch to second candidate (`n`) and verify on-demand diff load + truncation/binary markers.
    let next_effects = state.handle_key("n", None);
    let [Effect::StartQuery(diff_job_b, JobRequest::UpdateDiff { id, from, to })] =
        next_effects.as_slice()
    else {
        panic!("expected UpdateDiff for beta, got {next_effects:?}");
    };
    assert_eq!(id, "beta");
    assert_eq!(from, &from_b);
    assert_eq!(to, &to_b);

    state.on_job_event(JobEvent::Finished {
        job_id: *diff_job_b,
        result: Ok(JobOutcome::UpdateDiff(UpdateDiff {
            id: PluginId::new("beta").unwrap(),
            from: from_b.clone(),
            to: to_b.clone(),
            lines: vec![
                "Binary files a/icon.png and b/icon.png differ".into(),
                "+line".into(),
            ],
            binary_files: vec!["icon.png".into()],
            truncated: true,
            captured_bytes: 512,
            byte_limit: 512,
            line_limit: 2000,
        })),
    });

    let Node::Page { body, footer, .. } = state.render_view() else {
        panic!("expected beta patch page");
    };
    assert!(footer.contains("Partial diff") && footer.contains("2/2"), "{footer}");
    let Node::KvList { title, lines, .. } = *body else {
        panic!("expected KvList");
    };
    assert!(title.contains("beta") && title.contains("(2/2)"), "{title}");
    let beta_text: String = lines
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(beta_text.contains("Non-fast-forward"), "{beta_text}");
    assert!(beta_text.contains("Binary files changed (1): icon.png"), "{beta_text}");

    // Switching back to alpha (`p`) hits the bounded cache without spawning a new query.
    assert!(state.handle_key("p", None).is_empty());

    // Resize while inside patch view, then press `Esc` -> returns to unchanged Confirm
    // with confirmation reset by resize so `y` still cannot approve until reviewed.
    state.resize(50, 9);
    let esc_effects = state.handle_key("esc", None);
    assert!(esc_effects.is_empty());
    assert!(matches!(state.mode, ViewMode::Confirm(_)));
    assert!(state.dirty);
    assert!(state.handle_key("y", None).is_empty());

    // Scroll confirmation to bottom -> now `y` submits exact ApplyUpdate plan_hash.
    for _ in 0..20 {
        let Node::Page { hints, .. } = state.render_view() else {
            panic!("expected confirm page");
        };
        if hints.iter().any(|h| h.key == "y") {
            break;
        }
        state.handle_key("pgdn", None);
    }
    let apply = state.handle_key("y", None);
    assert!(matches!(
        apply.as_slice(),
        [Effect::StartWrite(_, JobRequest::ApplyUpdate { ids, plan_hash })]
            if ids.is_empty() && plan_hash == "sha256:plan-multi"
    ));
}

#[test]
fn patch_diff_cancel_and_esc_preserve_single_candidate_footer_and_error_retry() {
    let mut state = ManagerState::new(false, false);
    state.resize(80, 14);
    state.plugins = vec![sample_plugin("alpha")];

    let preview = state.handle_key("u", None);
    let [Effect::StartQuery(preview_job, JobRequest::PreviewUpdate { .. })] = preview.as_slice()
    else {
        panic!("expected single preview");
    };
    let from = "a".repeat(40);
    let to = "b".repeat(40);
    let plan = serde_json::from_value(serde_json::json!({
        "ids": ["alpha"],
        "plan_hash": "sha256:single",
        "skipped": {},
        "entries": [{
            "id": "alpha",
            "source": "github:example/alpha",
            "target": "branch:main",
            "old_head": from,
            "new_head": to,
            "resolved_version": "main",
            "old_lock": {
                "id": "alpha",
                "source": "github:example/alpha",
                "adapter": "lua-file",
                "rev": from,
                "tree_hash": "t1"
            },
            "non_fast_forward": false,
            "commits": ["bbbbbbb fix"],
            "stat": "1 file changed"
        }]
    }))
    .unwrap();
    state.on_job_event(JobEvent::Finished {
        job_id: *preview_job,
        result: Ok(JobOutcome::UpdatePreview(plan)),
    });

    // Single candidate: `n/p` hint is omitted.
    let diff = state.handle_key("d", None);
    let [Effect::StartQuery(diff_job, JobRequest::UpdateDiff { .. })] = diff.as_slice() else {
        panic!("expected diff query");
    };
    let Node::Page { hints, .. } = state.render_view() else {
        panic!("expected page");
    };
    assert!(!hints.iter().any(|h| h.key == "n/p"));
    assert!(hints.iter().any(|h| h.key == "c"));

    // Simulate diff failure -> retry (`r`) re-issues UpdateDiff, Esc cancels in-flight query.
    state.on_job_event(JobEvent::Finished {
        job_id: *diff_job,
        result: Err(JobFailure::Command {
            message: "diff failed".into(),
            rollback: None,
            post_commit: false,
        }),
    });
    let Node::Page { hints, .. } = state.render_view() else {
        panic!("expected page");
    };
    assert!(hints.iter().any(|h| h.key == "r" && h.label == "Retry"));

    let retry = state.handle_key("r", None);
    let [Effect::StartQuery(retry_job, JobRequest::UpdateDiff { .. })] = retry.as_slice() else {
        panic!("expected retry diff query");
    };
    let cancel = state.handle_key("esc", None);
    assert_eq!(cancel, vec![Effect::CancelQuery(*retry_job)]);
    assert!(matches!(state.mode, ViewMode::Confirm(_)));
}

