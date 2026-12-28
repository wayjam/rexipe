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

#[cfg(unix)]
#[test]
fn rexume_checkout_and_daemon_have_independent_states() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("plugins.toml"), "schema=1\n[plugins.companion]\nsource='git:https://github.com/Entwining/rexume.git'\n[plugins.rexume]\nsource='path:other'\n").unwrap();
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
    fs::create_dir_all(root.join("data/store/companion")).unwrap();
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
        fs::write(root.join("plugins.toml"), format!("schema=1\n[plugins.a]\nsource='git:{repo}'\nbuild='touch first'\n[plugins.b]\nsource='git:{repo}'\nbuild='{cmd}'\n[plugins.c]\nsource='git:{repo}'\nbuild='touch unrelated'\n", repo=repo.display())).unwrap()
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
        "schema=1\ninclude=['extra.toml']\n[plugins.alpha]\nsource='path:alpha'\n",
    )
    .unwrap();
    fs::write(
        root.join("managed.toml"),
        "[plugins.beta]\nsource='path:beta'\n",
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
