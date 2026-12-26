use rexipe::commands::{cmd_init, cmd_remove_many, RuntimePaths};
use rexipe::error::RollbackStatus;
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
    assert_eq!(rollback.files_restored, [first.clone()]);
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
            .filter(|l| !l.is_empty())
            .next_back()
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
