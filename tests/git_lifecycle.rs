mod support;

use rexipe::commands::{cmd_doctor, cmd_list, cmd_sync, cmd_update, load_lockfile, RuntimePaths};
use rexipe::error::RexipeError;
use rexipe::git::{compute_git_tree_hash, compute_tree_hash};
use rexipe::model::source::PluginId;
use rexipe::release::{current_platform_key, sha256_file};
use std::fs;
use std::process::Command;
use support::{init_local_git_repo, run_git};
use tempfile::TempDir;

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

#[cfg(unix)]
#[test]
fn git_tree_hash_reads_symlink_target_instead_of_following_it() {
    let dir = TempDir::new().unwrap();
    init_local_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("skills/demo")).unwrap();
    fs::write(dir.path().join("skills/demo/SKILL.md"), "demo\n").unwrap();
    fs::create_dir_all(dir.path().join(".claude")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../skills", dir.path().join(".claude/skills")).unwrap();
    fs::write(dir.path().join("init.lua"), "return {}\n").unwrap();
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "symlink"]);

    let first = compute_git_tree_hash(dir.path(), None).unwrap();
    let second = compute_git_tree_hash(dir.path(), None).unwrap();
    assert_eq!(first, second);

    #[cfg(unix)]
    {
        fs::remove_file(dir.path().join(".claude/skills")).unwrap();
        std::os::unix::fs::symlink("../skills/demo", dir.path().join(".claude/skills")).unwrap();
        let changed = compute_git_tree_hash(dir.path(), None).unwrap();
        assert_ne!(first, changed);
    }
}

#[test]
fn doctor_reports_git_plugin_without_lock_entry() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::write(upstream.path().join("init.lua"), "return {}\n").unwrap();
    run_git(upstream.path(), &["add", "."]);
    run_git(upstream.path(), &["commit", "-m", "init"]);

    let work = TempDir::new().unwrap();
    let paths = RuntimePaths {
        config_path: work.path().join("plugins.toml"),
        lockfile_path: work.path().join("plugins.lock"),
        data_dir: work.path().join("data"),
    };
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.raw-one]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();
    fs::remove_file(&paths.lockfile_path).unwrap();

    let report = cmd_doctor(&paths).unwrap();
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("raw-one") && issue.contains("no lock entry")),
        "{:?}",
        report.issues
    );
}

#[test]
fn e2e_local_git_sync_locked_and_semver_update() {
    let upstream = TempDir::new().unwrap();
    init_local_git_repo(upstream.path());
    fs::create_dir_all(upstream.path().join("src/hello")).unwrap();
    fs::write(
        upstream.path().join("rexipe.toml"),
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
        format!("schema = 1\n[plugins.hello]\nsource = \"{repo_url}\"\nadapter = \"native\"\nversion = \"^0.1.0\"\n"),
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
            "schema = 1\n[plugins.hello]\nsource = \"{repo_url}\"\nadapter = \"native\"\nversion = \"^0.2.0\"\npin = true\n"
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
                "schema = 1\n[plugins.sample]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n{target}\n",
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
    assert_eq!(
        fs::read_to_string(&paths.lockfile_path).unwrap(),
        legacy_text
    );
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
            "[plugins.{name}]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
        tool_repo.path().join("rexipe.toml"),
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
            "schema = 1\n[plugins.tool]\nsource = \"git:{}\"\nadapter = \"native\"\n",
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
        tool_repo.path().join("rexipe.toml"),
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
            "schema = 1\n[plugins.tool]\nsource = \"git:{}\"\nadapter = \"native\"\n[plugins.sibling]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
            "schema = 1\n[plugins.alpha]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n[plugins.beta]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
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
