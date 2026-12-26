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
        fs::write(root.join("plugins.toml"), format!("schema=1\n[plugins.a]\nsource='git:{repo}'\nbuild='touch first'\n[plugins.b]\nsource='git:{repo}'\nbuild='{cmd}'\n", repo=repo.display())).unwrap()
    };
    config("echo initial");
    let sync = events(root, &["sync", "--no-reload"], 0);
    assert!(sync
        .iter()
        .any(|e| e["event"] == "stage_done" && e["stage"] == "clone"));
    for args in [&["outdated"][..], &["update", "--no-reload"]] {
        assert!(events(root, args, 0).iter().any(|e| e["stage"] == "fetch"));
    }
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
    config("echo changed; echo warning >&2");
    let stale = approve(&old, 3);
    assert_eq!(stale.last().unwrap()["error"]["code"], "plan_changed");
    assert!(!root.join("data/store/a/first").exists());
    let built = approve(&plan(), 0);
    assert!(root.join("data/store/a/first").is_file());
    assert!(built
        .iter()
        .any(|e| e["stream"] == "stdout" && e["line"] == "changed"));
    assert!(built
        .iter()
        .any(|e| e["stream"] == "stderr" && e["line"] == "warning"));
}

#[test]
fn failing_doctor_retains_diagnostics_in_one_terminal_event() {
    let tmp = TempDir::new().unwrap();
    let records = events(tmp.path(), &["doctor"], 3);
    let last = records.last().unwrap();
    assert_eq!(last["error"]["code"], "doctor_failed");
    assert_eq!(last["result"]["config_exists"], false);
}
