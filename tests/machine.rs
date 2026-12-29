use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn events(dir: &Path, args: &[&str], status: i32) -> Vec<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .current_dir(dir)
        .args([
            "--config",
            "plugins.toml",
            "--data-dir",
            "data",
            "--json-events",
        ])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(status), "{out:?}");
    let records: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(records.iter().all(|e| e["v"] == 1));
    assert_eq!(records[0]["event"], "started");
    assert_eq!(records[0]["operation"], args[0]);
    assert_eq!(
        records.iter().filter(|e| e["event"] == "finished").count(),
        1
    );
    let done = records.last().unwrap();
    assert_eq!(done["event"], "finished");
    assert_eq!(done["ok"], status == 0, "{done}");
    if status != 0 {
        assert_eq!(done["error"]["exit_code"], status);
    }
    records
}

#[test]
fn reviewed_update_validates_the_whole_selection_before_checkout() {
    use rexipe::git::GitRunner;
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let repo = root.join("upstream");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let commit = |message: &str| {
        fs::write(repo.join("init.lua"), format!("return {{name='{message}'}}\n")).unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", message]);
        GitRunner::rev_parse_head(&repo).unwrap()
    };
    git(&["init", "-b", "main"]);
    let base = commit("initial");
    git(&["branch", "other"]);
    git(&["tag", "other"]);
    git(&["branch", "v1.0.0"]);
    git(&["tag", "v1.0.0"]);
    let config = root.join("plugins.toml");
    let lock = root.join("plugins.lock");
    let source = format!("source='git:{}'", repo.display());
    let cfg = format!("schema=1\n[plugins.a]\n{source}\nadapter='lua-file'\nentry='init.lua'\nbranch='main'\n[plugins.b]\n{source}\nadapter='lua-file'\nentry='init.lua'\nbranch='other'\n[plugins.c]\n{source}\nadapter='lua-file'\nentry='init.lua'\npin=true\n[plugins.d]\n{source}\nadapter='lua-file'\nentry='init.lua'\nversion='^1.0'\n");
    fs::write(&config, &cfg).unwrap();
    events(root, &["sync", "--no-reload"], 0);
    let head = |id: &str| GitRunner::rev_parse_head(&root.join("data/store").join(id)).unwrap();
    let snapshot = || (
        fs::read(&config).unwrap(), fs::read(&lock).unwrap(),
        fs::read(root.join("data/manifest.lua")).unwrap(), head("a"), head("b"), head("c"), head("d"),
    );
    let before = snapshot();
    let _ = commit("change a");
    git(&["switch", "v1.0.0"]);
    let _branch_v1 = commit("branch same name as tag");
    git(&["switch", "main"]);
    let tag_v1_1 = commit("release 1.1");
    git(&["tag", "v1.1.0"]);
    git(&["branch", "v1.1.0", &base]);
    let a = commit("change a after tag");
    git(&["switch", "other"]);
    let b = commit("change b");
    events(root, &["outdated"], 0);
    let preview = |ids: &[&str]| {
        let mut args = vec!["update-preview"];
        args.extend_from_slice(ids);
        events(root, &args, 0).pop().unwrap()["result"].take()
    };
    let apply = |plan: &Value, status| {
        let mut args = vec!["update-apply", "--no-reload", "--expect-plan", plan["plan_hash"].as_str().unwrap()];
        args.extend(plan["ids"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()));
        events(root, &args, status)
    };
    let stale = preview(&["a", "b"]);
    assert_eq!(stale["entries"][1]["new_head"], b);
    assert_eq!(stale["entries"][1]["target"], "branch:other");
    assert!(stale["entries"][0]["commits"][0].as_str().unwrap().contains("change a"));
    assert!(!stale["entries"][0]["stat"].as_str().unwrap().is_empty());
    assert_eq!(snapshot(), before);
    let latest_b = commit("moved b");
    let rejected = apply(&stale, 3);
    assert_eq!(rejected.last().unwrap()["error"]["code"], "drift");
    assert!(rejected.iter().all(|e| e["stage"] != "checkout"));
    assert_eq!(snapshot(), before);
    let all = preview(&[]);
    assert_eq!(all["skipped"]["c"], "pinned");
    fs::write(&config, cfg.replace("pin=true", "pin=false")).unwrap();
    assert!(apply(&all, 3).iter().all(|e| e["stage"] != "checkout"));
    fs::write(&config, &cfg).unwrap();
    let fresh = preview(&["a", "b", "d"]);
    assert_eq!(fresh["entries"][2]["new_head"], tag_v1_1);
    assert_eq!(fresh["entries"][2]["resolved_version"], "1.1.0");
    let applied = apply(&fresh, 0);
    for id in ["a", "b", "d"] {
        assert_eq!(applied.iter().filter(|e| e["event"] == "stage_start" && e["stage"] == "fetch" && e["id"] == id).count(), 1);
    }
    assert_eq!(head("a"), a);
    assert_eq!(head("b"), latest_b);
    assert_eq!(head("c"), base);
    assert_eq!(head("d"), tag_v1_1);
    assert_eq!(fs::read_to_string(&config).unwrap(), cfg);
    let locked = rexipe::commands::load_lockfile(&lock).unwrap().unwrap();
    assert_eq!(locked.plugin[0].rev, a);
    assert_eq!(locked.plugin[1].rev, latest_b);
    assert_eq!(locked.plugin[1].resolved_version, "other");
    assert_eq!(locked.plugin[3].rev, tag_v1_1);
    assert_eq!(locked.plugin[3].resolved_version, "1.1.0");
    let empty = preview(&[]);
    assert!(empty["entries"].as_array().unwrap().is_empty());
    apply(&empty, 3);
    git(&["branch", "-f", "main", &base]);
    let rewind = preview(&["a"]);
    assert_eq!(rewind["entries"][0]["non_fast_forward"], true);
    let sibling = root.join("data/store/b");
    GitRunner::checkout(&sibling, &base).unwrap();
    let drifted = snapshot();
    assert!(apply(&rewind, 3).iter().all(|e| e["stage"] != "checkout"));
    assert_eq!(snapshot(), drifted);
    GitRunner::checkout(&sibling, &latest_b).unwrap();
    apply(&rewind, 0);
    assert_eq!(head("a"), base);
    assert_eq!(head("b"), latest_b);

    git(&["switch", "other"]);
    fs::write(repo.join("rexipe.toml"), "schema=1\nname='b'\n[lua]\nentry='init.lua'\npaths=['.']\n").unwrap();
    git(&["add", "rexipe.toml"]);
    git(&["commit", "-m", "add manifest"]);
    let manifest_plan = preview(&["b"]);
    apply(&manifest_plan, 0);
    fs::write(
        &config,
        cfg.replace(
            &format!("[plugins.b]\n{source}\nadapter='lua-file'\nentry='init.lua'"),
            &format!("[plugins.b]\n{source}\nadapter='native'"),
        ),
    )
    .unwrap();
    events(root, &["sync", "--no-reload"], 0);
    fs::write(repo.join("rexipe.toml"), format!("schema=1\nname='b'\n[lua]\nentry='init.lua'\npaths=['.']\n[dependencies.new]\n{source}\nadapter='lua-file'\nentry='init.lua'\n")).unwrap();
    commit("introduce dependency");
    let dependency = preview(&["b"]);
    let before = snapshot();
    let rejected = apply(&dependency, 3);
    assert!(rejected.last().unwrap()["error"]["message"].as_str().unwrap().contains("dependency 'new'"));
    assert_eq!(snapshot(), before);
    assert!(!root.join("data/store/new").exists());
    assert!(!rejected.iter().any(|e| e["stage"] == "clone"));
    let mut permissions = fs::metadata(&lock).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&lock, permissions).unwrap();
    let readonly = events(root, &["update-preview", "b"], 3);
    assert_eq!(readonly.last().unwrap()["error"]["code"], "config");
    assert!(!readonly.iter().any(|e| e["stage"] == "fetch"));
}

#[cfg(unix)]
#[test]
fn rexume_checkout_and_daemon_have_independent_states() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("plugins.toml"), "schema=1\n[plugins.companion]\nsource='git:https://github.com/Entwining/rexume.git'\nadapter='lua-file'\nentry='init.lua'\n[plugins.rexume]\nsource='path:other'\nadapter='lua-file'\nentry='init.lua'\n").unwrap();
    fs::create_dir(root.join("other")).unwrap();
    let snapshot = |installed, state: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
            .current_dir(root)
            .env("HOME", root)
            .args([
                "--config",
                "plugins.toml",
                "--data-dir",
                "data",
                "list",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let items: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let companion = items.iter().find(|item| item["id"] == "companion").unwrap();
        assert_eq!(companion["installed"], installed);
        assert_eq!(
            companion["daemon"],
            serde_json::json!({"owner":"external", "state":state})
        );
        let unrelated = items.iter().find(|item| item["id"] == "rexume").unwrap();
        assert!(unrelated["daemon"].is_null());
    };
    snapshot(false, "not_configured");
    let checkout = root.join("data/store/companion");
    fs::create_dir_all(&checkout).unwrap();
    snapshot(false, "not_configured");
    fs::write(checkout.join("init.lua"), "return {}").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-m",
            "initial",
        ],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/Entwining/rexume.git",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(&checkout)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    snapshot(true, "not_configured");
    let state_dir = root.join(".local/state/rexume");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("daemon.lock")).unwrap();
    lock.lock().unwrap();
    snapshot(true, "running");
    drop(lock);
    snapshot(true, "stopped");
}

#[test]
fn approval_rejects_changed_second_command_before_running_first() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let repo = root.join("upstream");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("init.lua"), "return {}").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-m",
            "initial",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let config = |cmd: &str| {
        fs::write(root.join("plugins.toml"), format!("schema=1\n[plugins.a]\nsource='git:{repo}'\nadapter='lua-file'\nentry='init.lua'\nbuild='touch first'\n[plugins.b]\nsource='git:{repo}'\nadapter='lua-file'\nentry='init.lua'\nbuild='{cmd}'\n[plugins.c]\nsource='git:{repo}'\nadapter='lua-file'\nentry='init.lua'\nbuild='touch unrelated'\n", repo=repo.display())).unwrap()
    };
    config("echo initial");
    let sync = events(root, &["sync", "--no-reload"], 0);
    assert!(sync
        .iter()
        .any(|e| e["event"] == "stage_done" && e["stage"] == "clone"));
    assert_eq!(
        sync.last().unwrap()["result"]["pending_builds"],
        serde_json::json!(["a", "b", "c"])
    );
    for args in [&["outdated"][..], &["update", "--no-reload"]] {
        assert!(events(root, args, 0).iter().any(|e| e["stage"] == "fetch"));
    }
    let subset = events(root, &["build", "--plan", "b"], 0).pop().unwrap();
    assert_eq!(subset["result"]["entries"][0]["id"], "b");
    assert_eq!(subset["result"]["skipped"], serde_json::json!([]));
    for invalid in ["a,", "a,,b", "a,undeclared"] {
        events(root, &["build", "--plan", invalid], 3);
    }
    let grouped = || events(root, &["build", "--plan", "b,a,b"], 0).pop().unwrap();
    let approve_group = |preview: &Value, status| {
        let hash = preview["result"]["plan_hash"].as_str().unwrap();
        events(
            root,
            &["build", "a,b", "--yes", "--expect-plan", hash, "--no-reload"],
            status,
        )
    };
    let plan = || {
        events(root, &["build", "--plan"], 0).pop().unwrap()["result"]["plan_hash"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let approve = |hash: &str, status| {
        events(
            root,
            &["build", "--yes", "--expect-plan", hash, "--no-reload"],
            status,
        )
    };
    let old = plan();
    let old_group = grouped();
    assert_eq!(old_group["result"]["target"], "a,b");
    config("echo changed; echo warning >&2");
    let stale_group = approve_group(&old_group, 3);
    assert_eq!(stale_group.last().unwrap()["error"]["code"], "plan_changed");
    let stale = approve(&old, 3);
    assert_eq!(stale.last().unwrap()["error"]["code"], "plan_changed");
    assert!(!root.join("data/store/a/first").exists());
    let built = approve_group(&grouped(), 0);
    let result = &built.last().unwrap()["result"];
    assert_eq!(result["built"].as_array().unwrap().len(), 2);
    assert_eq!(result["skipped"], serde_json::json!([]));
    assert!(!root.join("data/store/c/unrelated").exists());
    approve(&plan(), 0);
    assert!(root.join("data/store/c/unrelated").is_file());
    assert!(root.join("data/store/a/first").is_file());
    assert!(built
        .iter()
        .any(|e| e["stream"] == "stdout" && e["line"] == "changed"));
    assert!(built
        .iter()
        .any(|e| e["stream"] == "stderr" && e["line"] == "warning"));
}

#[cfg(unix)]
#[test]
fn list_distinguishes_editable_and_linked_declarations() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("plugins.toml"),
        "schema=1\ninclude=['extra.toml']\n[plugins.alpha]\nsource='path:alpha'\nadapter='lua-file'\nentry='init.lua'\n",
    )
    .unwrap();
    fs::write(
        root.join("managed.toml"),
        "[plugins.beta]\nsource='path:beta'\nadapter='lua-file'\nentry='init.lua'\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("managed.toml", root.join("extra.toml")).unwrap();
    let records = events(root, &["list"], 0);
    let items = records.last().unwrap()["result"].as_array().unwrap();
    for (id, editable) in [("alpha", true), ("beta", false)] {
        let item = items.iter().find(|item| item["id"] == id).unwrap();
        assert_eq!(item["editable"], editable);
    }
}

#[test]
fn cleanup_refuses_new_unreviewed_directories() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("plugins.toml"), "schema=1\n").unwrap();
    let store = root.join("data/store");
    fs::create_dir_all(store.join("first")).unwrap();
    let plan = events(root, &["clean", "--dry-run"], 0).pop().unwrap();
    let first = plan["result"]["removed_dirs"][0].as_str().unwrap();
    fs::create_dir(store.join("second")).unwrap();
    let args = ["clean", "--expect-dir", first];
    events(root, &args, 3);
    assert!(store.join("first").is_dir() && store.join("second").is_dir());
    fs::remove_dir(store.join("second")).unwrap();
    events(root, &args, 0);
    assert!(!store.join("first").exists());
}
#[test]
fn failing_doctor_retains_diagnostics_in_one_terminal_event() {
    let tmp = TempDir::new().unwrap();
    let records = events(tmp.path(), &["doctor"], 3);
    let last = records.last().unwrap();
    assert_eq!(last["error"]["code"], "doctor_failed");
    assert_eq!(last["result"]["config_exists"], false);
}
