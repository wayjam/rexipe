use rexipe::commands::{
    cmd_clean, cmd_doctor, cmd_list, cmd_outdated_with_sink, cmd_sync, RuntimePaths,
};
use rexipe::error::RexipeError;
use rexipe::git::{
    cleanup_stale_clone_staging_dirs, is_rexipe_clone_staging_dir, CheckoutStatus, GitError,
    GitRunner, GIT_NETWORK_TIMEOUT_MS_ENV,
};
use rexipe::manager::state::{JobEvent, ManagerState, Viewport};
use rexipe::manager::view::{Node, Tone};
use rexipe::progress::{ProgressEvent, ProgressSink};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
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

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_plugin_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    fs::write(dir.join("init.lua"), "return { ok = true }\n").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "initial"]);
    run_git(dir, &["rev-parse", "HEAD"])
}

fn make_paths(root: &Path) -> RuntimePaths {
    RuntimePaths {
        config_path: root.join("plugins.toml"),
        lockfile_path: root.join("plugins.lock"),
        data_dir: root.join("data"),
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(path, perms).unwrap();
}

/// Write a local `GIT_SSH_COMMAND` helper that executes local `git-upload-pack` over `ssh://localhost/...`
/// and optionally blocks or spawns a SIGTERM-ignoring stubborn descendant before exiting/blocking.
#[cfg(unix)]
fn make_ssh_passthrough(path: &Path) {
    write_executable(path, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n");
}

#[cfg(unix)]
fn make_blocking_transport(path: &Path, pid_file: &Path, stubborn_pid_file: Option<&Path>) {
    let body = match stubborn_pid_file {
        Some(stubborn) => format!(
            "#!/bin/sh\n(trap '' TERM; sleep 30) &\nSTUB=$!\necho \"$STUB\" > \"{}\"\necho $$ > \"{}\"\nexec sleep 30\n",
            stubborn.display(),
            pid_file.display(),
        ),
        None => format!(
            "#!/bin/sh\necho $$ > \"{}\"\nexec sleep 30\n",
            pid_file.display(),
        ),
    };
    write_executable(path, &body);
}

#[cfg(unix)]
fn wait_for_pid_file(pid_file: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for pid file {}", pid_file.display());
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn wait_until_pid_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    !pid_is_alive(pid)
}

#[cfg(unix)]
#[test]
fn interrupted_clone_leaves_no_partial_checkout_and_retry_succeeds() {
    let upstream = TempDir::new().unwrap();
    let expected_head = init_plugin_repo(upstream.path());

    let work = TempDir::new().unwrap();
    let paths = make_paths(work.path());
    let ssh_url = format!("ssh://localhost{}", upstream.path().display());
    fs::write(
        &paths.config_path,
        format!("schema = 1\n[plugins.demo]\nsource = \"git:{ssh_url}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n"),
    )
    .unwrap();

    let pid_file = work.path().join("clone-ssh.pid");
    let blocking_ssh = work.path().join("blocking-ssh.sh");
    make_blocking_transport(&blocking_ssh, &pid_file, None);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "--json-events",
            "sync",
            "--no-reload",
        ])
        .env("GIT_SSH_COMMAND", &blocking_ssh)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let transport_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5));
    // Simulate an abrupt interrupt mid-clone (SIGTERM forwarded to active Git process group).
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
    assert!(
        wait_until_pid_dead(transport_pid, Duration::from_secs(2)),
        "transport {transport_pid} survived SIGTERM"
    );

    let final_dest = paths.store_dir().join("demo");
    assert!(
        !final_dest.exists(),
        "interrupted clone left partial final checkout"
    );
    assert_eq!(GitRunner::checkout_status(&final_dest), CheckoutStatus::Missing);

    let items = cmd_list(&paths).unwrap();
    assert!(!items.iter().find(|i| i.id == "demo").unwrap().installed);

    let doc = cmd_doctor(&paths).unwrap();
    assert!(doc
        .issues
        .iter()
        .any(|i| i.contains("demo") && i.contains("not installed")));

    // Retry Sync with working local ssh transport -> cleans stale staging and publishes checkout.
    let pass_ssh = work.path().join("pass-ssh.sh");
    make_ssh_passthrough(&pass_ssh);
    let retry_out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "sync",
            "--no-reload",
        ])
        .env("GIT_SSH_COMMAND", &pass_ssh)
        .output()
        .unwrap();
    assert!(retry_out.status.success(), "{retry_out:?}");
    assert_eq!(GitRunner::checkout_status(&final_dest), CheckoutStatus::Valid);
    assert_eq!(
        GitRunner::rev_parse_head(&final_dest).unwrap(),
        expected_head
    );

    let leftovers: Vec<PathBuf> = fs::read_dir(paths.store_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_rexipe_clone_staging_dir(p))
        .collect();
    assert!(leftovers.is_empty(), "stale staging dirs left: {leftovers:?}");
    assert!(cmd_list(&paths)
        .unwrap()
        .iter()
        .find(|i| i.id == "demo")
        .unwrap()
        .installed);

    // Live-PID staging dir is preserved by stale cleanup and ignored by clean --dry-run;
    // dead-PID staging dir with valid marker is cleaned up.
    let live_stage = paths
        .store_dir()
        .join(format!(".demo.rexipe-clone-{}-999.tmp", std::process::id()));
    fs::create_dir_all(&live_stage).unwrap();
    fs::write(
        live_stage.join(".rexipe-clone-staging"),
        format!("rexipe-clone-staging-v1\npid={}\ntarget=demo\n", std::process::id()),
    )
    .unwrap();
    let dead_stage = paths
        .store_dir()
        .join(".demo.rexipe-clone-99999999-1.tmp");
    fs::create_dir_all(&dead_stage).unwrap();
    fs::write(
        dead_stage.join(".rexipe-clone-staging"),
        "rexipe-clone-staging-v1\npid=99999999\ntarget=demo\n",
    )
    .unwrap();
    let clean_preview = cmd_clean(&paths, false, true, &[]).unwrap();
    assert!(clean_preview
        .removed_dirs
        .iter()
        .all(|d| !is_rexipe_clone_staging_dir(d)));
    assert_eq!(cleanup_stale_clone_staging_dirs(&paths.store_dir(), None), 1);
    assert!(!dead_stage.exists());
    assert!(live_stage.exists());
    let _ = fs::remove_dir_all(&live_stage);
}

#[test]
fn non_git_user_directory_is_preserved_and_never_overwritten_or_marked_installed() {
    let upstream = TempDir::new().unwrap();
    init_plugin_repo(upstream.path());

    let work = TempDir::new().unwrap();
    let paths = make_paths(work.path());
    fs::write(
        &paths.config_path,
        format!(
            "schema = 1\n[plugins.demo]\nsource = \"git:{}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n",
            upstream.path().display()
        ),
    )
    .unwrap();

    let user_dir = paths.store_dir().join("demo");
    fs::create_dir_all(&user_dir).unwrap();
    let user_file = user_dir.join("notes.txt");
    fs::write(&user_file, "important user notes").unwrap();

    // Empty existing directory must also never be atomically overwritten on publish.
    let empty_dir = paths.store_dir().join("empty_existing");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_err = GitRunner::clone_with_timeout(
        upstream.path().to_str().unwrap(),
        &empty_dir,
        Duration::from_secs(10),
    )
    .unwrap_err();
    assert!(matches!(empty_err, GitError::DestinationExists { .. }));
    assert!(empty_dir.is_dir());
    assert!(!empty_dir.join(".git").exists());

    // Lookalike dot-directory without rexipe's staging marker must never be deleted.
    let lookalike = paths.store_dir().join(".demo.rexipe-clone-999999-0.tmp");
    fs::create_dir_all(&lookalike).unwrap();
    let lookalike_file = lookalike.join("keep.txt");
    fs::write(&lookalike_file, "user lookalike").unwrap();
    assert_eq!(cleanup_stale_clone_staging_dirs(&paths.store_dir(), None), 0);
    assert_eq!(fs::read_to_string(&lookalike_file).unwrap(), "user lookalike");

    assert!(!cmd_list(&paths)
        .unwrap()
        .iter()
        .find(|i| i.id == "demo")
        .unwrap()
        .installed);

    let doc = cmd_doctor(&paths).unwrap();
    assert!(doc
        .issues
        .iter()
        .any(|i| i.contains("demo") && i.contains("not a valid git checkout")));

    let mut out_sink = RecordingSink::default();
    let outdated = cmd_outdated_with_sink(&paths, &mut out_sink).unwrap_err();
    assert!(matches!(outdated, RexipeError::Git(GitError::InvalidCheckout { .. })));
    assert!(out_sink.events.iter().any(|e| matches!(
        e,
        ProgressEvent::StageDone { id, stage, detail }
            if id == "demo" && stage == "check" && detail.starts_with("failed:")
    )));

    let err = cmd_sync(&paths, false, true).unwrap_err();
    assert!(matches!(err, RexipeError::Git(GitError::InvalidCheckout { .. })));
    assert_eq!(fs::read_to_string(&user_file).unwrap(), "important user notes");
    assert_eq!(fs::read_to_string(&lookalike_file).unwrap(), "user lookalike");

    // A subdirectory inside an unrelated parent Git repo must NOT pass checkout validation
    // because its `--show-toplevel` does not match `<store>/<id>`.
    let nested_parent = TempDir::new().unwrap();
    init_plugin_repo(nested_parent.path());
    let nested_child = nested_parent.path().join("subdir");
    fs::create_dir_all(&nested_child).unwrap();
    assert!(matches!(
        GitRunner::validate_checkout(&nested_child),
        Err(GitError::InvalidCheckout { .. })
    ));
}

#[cfg(unix)]
#[test]
fn git_network_timeout_kills_stubborn_descendant_and_retries_cleanly() {
    let upstream = TempDir::new().unwrap();
    let expected_head = init_plugin_repo(upstream.path());

    let work = TempDir::new().unwrap();
    let paths = make_paths(work.path());
    let ssh_url = format!("ssh://localhost{}", upstream.path().display());
    fs::write(
        &paths.config_path,
        format!("schema = 1\n[plugins.slow]\nsource = \"git:{ssh_url}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n"),
    )
    .unwrap();

    let pid_file = work.path().join("timeout-ssh.pid");
    let stubborn_file = work.path().join("timeout-stubborn.pid");
    let blocking_ssh = work.path().join("timeout-ssh.sh");
    make_blocking_transport(&blocking_ssh, &pid_file, Some(&stubborn_file));

    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "--json-events",
            "sync",
            "--no-reload",
        ])
        .env(GIT_NETWORK_TIMEOUT_MS_ENV, "1500")
        .env("GIT_SSH_COMMAND", &blocking_ssh)
        .output()
        .unwrap();
    let elapsed = start.elapsed();

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(elapsed < Duration::from_secs(5), "timeout took {elapsed:?}");
    assert!(pid_file.exists(), "Git timed out before transport startup: {out:?}");

    let leader_pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
    let stubborn_pid = wait_for_pid_file(&stubborn_file, Duration::from_secs(1));
    assert!(
        wait_until_pid_dead(leader_pid, Duration::from_secs(2)),
        "transport leader {leader_pid} survived timeout"
    );
    assert!(
        wait_until_pid_dead(stubborn_pid, Duration::from_secs(2)),
        "SIGTERM-ignoring descendant {stubborn_pid} survived timeout"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(records.iter().any(|r| {
        r["event"] == "stage_done"
            && r["id"] == "slow"
            && r["stage"] == "clone"
            && r["detail"].as_str().is_some_and(|d| d.contains("timed out"))
    }));
    let finished = records.last().unwrap();
    assert_eq!(finished["ok"], false);
    assert_eq!(finished["error"]["code"], "git");
    assert!(!paths.store_dir().join("slow").exists());

    // Subsequent Sync succeeds with working transport.
    let pass_ssh = work.path().join("pass-ssh.sh");
    make_ssh_passthrough(&pass_ssh);
    let ok = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "sync",
            "--no-reload",
        ])
        .env("GIT_SSH_COMMAND", &pass_ssh)
        .output()
        .unwrap();
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(
        GitRunner::rev_parse_head(&paths.store_dir().join("slow")).unwrap(),
        expected_head
    );

    // Fetch timeout also kills stubborn descendant and reports explicit timeout.
    let fetch_pid_file = work.path().join("fetch-timeout.pid");
    let fetch_stubborn_file = work.path().join("fetch-stubborn.pid");
    let fetch_blocking = work.path().join("fetch-timeout-ssh.sh");
    make_blocking_transport(&fetch_blocking, &fetch_pid_file, Some(&fetch_stubborn_file));

    let fetch_out = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "--json-events",
            "outdated",
        ])
        .env(GIT_NETWORK_TIMEOUT_MS_ENV, "1500")
        .env("GIT_SSH_COMMAND", &fetch_blocking)
        .output()
        .unwrap();
    assert_eq!(fetch_out.status.code(), Some(1), "{fetch_out:?}");
    let fetch_stubborn = wait_for_pid_file(&fetch_stubborn_file, Duration::from_secs(1));
    assert!(
        wait_until_pid_dead(fetch_stubborn, Duration::from_secs(2)),
        "stubborn fetch descendant {fetch_stubborn} survived timeout"
    );
    assert!(String::from_utf8_lossy(&fetch_out.stdout).contains("timed out"));
}

#[cfg(unix)]
fn send_stdio_msg(stdin: &mut impl Write, msg: &serde_json::Value) {
    writeln!(stdin, "{msg}").unwrap();
    stdin.flush().unwrap();
}

#[cfg(unix)]
fn read_until_render(
    reader: &mut BufReader<std::process::ChildStdout>,
    mut predicate: impl FnMut(&serde_json::Value) -> bool,
    timeout: Duration,
) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    let mut line = String::new();
    while Instant::now() < deadline {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "manager --stdio closed before expected render");
        let val: serde_json::Value = serde_json::from_str(&line).unwrap();
        if val["op"] == "render" && predicate(&val) {
            return val;
        }
    }
    panic!("timed out waiting for manager render");
}

#[cfg(unix)]
#[test]
fn manager_cancel_query_and_close_kill_blocked_git_descendants_while_confirmed_write_survives() {
    let upstream = TempDir::new().unwrap();
    let expected_head = init_plugin_repo(upstream.path());

    let work = TempDir::new().unwrap();
    let paths = make_paths(work.path());
    let file_url = format!("file://{}", upstream.path().display());
    fs::write(
        &paths.config_path,
        format!("schema = 1\n[plugins.alpha]\nsource = \"git:{file_url}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n"),
    )
    .unwrap();
    cmd_sync(&paths, false, true).unwrap();

    // Configure blocked upload-pack with a stubborn SIGTERM-ignoring descendant on alpha.
    let cancel_pid_file = work.path().join("cancel-upload.pid");
    let cancel_stubborn_file = work.path().join("cancel-stubborn.pid");
    let cancel_upload = work.path().join("cancel-upload.sh");
    make_blocking_transport(&cancel_upload, &cancel_pid_file, Some(&cancel_stubborn_file));
    run_git(
        &paths.store_dir().join("alpha"),
        &[
            "config",
            "remote.origin.uploadpack",
            cancel_upload.to_str().unwrap(),
        ],
    );

    let mut manager = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            paths.config_path.to_str().unwrap(),
            "--lockfile",
            paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "manager",
            "--stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = manager.stdin.take().unwrap();
    let mut stdout = BufReader::new(manager.stdout.take().unwrap());

    send_stdio_msg(
        &mut stdin,
        &serde_json::json!({"op": "init", "version": 1, "width": 120, "height": 24}),
    );
    let _ = read_until_render(
        &mut stdout,
        |v| v["view"]["status"].as_str().is_some_and(|s| s.contains("installed")),
        Duration::from_secs(5),
    );

    // Start outdated (`o`), wait for blocked upload-pack + stubborn descendant, cancel (`c`).
    send_stdio_msg(&mut stdin, &serde_json::json!({"op": "key", "key": "o"}));
    let upload_pid = wait_for_pid_file(&cancel_pid_file, Duration::from_secs(5));
    let stubborn_pid = wait_for_pid_file(&cancel_stubborn_file, Duration::from_secs(5));
    let cancel_start = Instant::now();
    send_stdio_msg(&mut stdin, &serde_json::json!({"op": "key", "key": "c"}));
    let _ = read_until_render(
        &mut stdout,
        |v| v["view"]["status"].as_str() == Some("Cancelled"),
        Duration::from_secs(3),
    );
    assert!(
        wait_until_pid_dead(upload_pid, Duration::from_secs(2)),
        "blocked upload-pack {upload_pid} survived Manager `c` cancel"
    );
    assert!(
        wait_until_pid_dead(stubborn_pid, Duration::from_secs(2)),
        "stubborn descendant {stubborn_pid} survived Manager `c` cancel"
    );
    assert!(cancel_start.elapsed() < Duration::from_secs(2));

    // Start outdated again, then send `close` -> both transport and stubborn descendant die.
    let _ = fs::remove_file(&cancel_pid_file);
    let _ = fs::remove_file(&cancel_stubborn_file);
    send_stdio_msg(&mut stdin, &serde_json::json!({"op": "key", "key": "o"}));
    let close_upload_pid = wait_for_pid_file(&cancel_pid_file, Duration::from_secs(5));
    let close_stubborn_pid = wait_for_pid_file(&cancel_stubborn_file, Duration::from_secs(5));
    send_stdio_msg(&mut stdin, &serde_json::json!({"op": "close"}));
    drop(stdin);
    let _ = manager.wait();
    assert!(
        wait_until_pid_dead(close_upload_pid, Duration::from_secs(2)),
        "blocked upload-pack {close_upload_pid} survived Manager close"
    );
    assert!(
        wait_until_pid_dead(close_stubborn_pid, Duration::from_secs(2)),
        "stubborn descendant {close_stubborn_pid} survived Manager close"
    );

    // Confirmed write survives Manager close and publishes valid checkout + manifest.
    let write_work = TempDir::new().unwrap();
    let write_paths = make_paths(write_work.path());
    let ssh_url = format!("ssh://localhost{}", upstream.path().display());
    fs::write(
        &write_paths.config_path,
        format!(
            "schema = 1\n[settings]\nauto_reload = false\n[plugins.beta]\nsource = \"git:{ssh_url}\"\nadapter = \"lua-file\"\nentry = \"init.lua\"\n"
        ),
    )
    .unwrap();
    let write_started = write_work.path().join("write-ssh.started");
    let slow_ssh = write_work.path().join("slow-finish-ssh.sh");
    write_executable(
        &slow_ssh,
        &format!(
            "#!/bin/sh\necho started > \"{}\"\nsleep 0.5\nshift\nexec sh -c \"$*\"\n",
            write_started.display()
        ),
    );

    let mut write_mgr = Command::new(env!("CARGO_BIN_EXE_rexipe"))
        .args([
            "--config",
            write_paths.config_path.to_str().unwrap(),
            "--lockfile",
            write_paths.lockfile_path.to_str().unwrap(),
            "--data-dir",
            write_paths.data_dir.to_str().unwrap(),
            "manager",
            "--stdio",
        ])
        .env("GIT_SSH_COMMAND", &slow_ssh)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut w_stdin = write_mgr.stdin.take().unwrap();
    let mut w_stdout = BufReader::new(write_mgr.stdout.take().unwrap());

    send_stdio_msg(
        &mut w_stdin,
        &serde_json::json!({"op": "init", "version": 1, "width": 120, "height": 24}),
    );
    let _ = read_until_render(
        &mut w_stdout,
        |v| v["view"]["status"].as_str().is_some_and(|s| s.contains("installed")),
        Duration::from_secs(5),
    );
    send_stdio_msg(&mut w_stdin, &serde_json::json!({"op": "key", "key": "s"}));
    let confirm_render = read_until_render(
        &mut w_stdout,
        |v| v["view"]["body"]["kind"] == "confirm",
        Duration::from_secs(3),
    );
    let rev = confirm_render["revision"].as_u64().unwrap();
    send_stdio_msg(
        &mut w_stdin,
        &serde_json::json!({"op": "key", "key": "y", "revision": rev}),
    );

    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !write_started.exists() {
        assert!(Instant::now() < start_deadline, "confirmed write did not start");
        thread::sleep(Duration::from_millis(15));
    }
    send_stdio_msg(&mut w_stdin, &serde_json::json!({"op": "close"}));
    drop(w_stdin);
    let _ = write_mgr.wait();

    let write_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < write_deadline {
        if write_paths.manifest_path().is_file()
            && GitRunner::checkout_status(&write_paths.store_dir().join("beta"))
                == CheckoutStatus::Valid
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        GitRunner::rev_parse_head(&write_paths.store_dir().join("beta")).unwrap(),
        expected_head
    );
}

#[test]
fn pr6_git_helpers_report_fast_forward_and_diff_stat() {
    let repo_dir = TempDir::new().unwrap();
    let rev1 = init_plugin_repo(repo_dir.path());

    fs::write(
        repo_dir.path().join("init.lua"),
        "return { ok = true, v = 2 }\n",
    )
    .unwrap();
    fs::write(repo_dir.path().join("extra.lua"), "return 42\n").unwrap();
    run_git(repo_dir.path(), &["add", "."]);
    run_git(repo_dir.path(), &["commit", "-m", "v2"]);
    let rev2 = run_git(repo_dir.path(), &["rev-parse", "HEAD"]);

    run_git(repo_dir.path(), &["checkout", "-b", "diverged", &rev1]);
    fs::write(repo_dir.path().join("init.lua"), "return { diverged = true }\n").unwrap();
    run_git(repo_dir.path(), &["add", "."]);
    run_git(repo_dir.path(), &["commit", "-m", "diverged"]);
    let rev_div = run_git(repo_dir.path(), &["rev-parse", "HEAD"]);

    assert!(GitRunner::is_fast_forward(repo_dir.path(), &rev1, &rev2).unwrap());
    assert!(!GitRunner::is_fast_forward(repo_dir.path(), &rev2, &rev_div).unwrap());

    let stat = GitRunner::diff_stat_summary(repo_dir.path(), &rev1, &rev2).unwrap();
    assert_eq!(stat.files_changed, 2);
    assert!(stat.insertions >= 2);
    assert!(stat.files.contains(&"init.lua".to_string()));
    assert!(stat.files.contains(&"extra.lua".to_string()));
}

#[test]
fn manager_surfaces_per_plugin_phase_and_failure_from_existing_progress_events() {
    use rexipe::commands::PluginListItem;
    let mut state = ManagerState::new(false, false);
    state.init(
        Viewport {
            width: 120,
            height: 24,
        },
        None,
    );
    let make_item = |id: &str| PluginListItem {
        id: id.into(),
        source: format!("github:example/{id}"),
        enabled: true,
        pin: false,
        dev: false,
        transitive: false,
        editable: true,
        version: None,
        branch: None,
        locked_version: None,
        locked_rev: None,
        adapter: Some("native".into()),
        installed: true,
        needs_build: false,
        build_status: rexipe::build_state::BuildStatus::NotRequired,
        missing_build_outputs: Vec::new(),
        build_cmd: None,
        build_steps: Vec::new(),
        blocks: Vec::new(),
        has_service: false,
        daemon: None,
        plugin_dir: PathBuf::from(format!("/tmp/{id}")),
        deps: Vec::new(),
    };
    state.plugins = vec![make_item("alpha"), make_item("beta")];
    state.selected_id = Some("beta".into());

    let eff = state.handle_key("o", None);
    let job_id = eff
        .iter()
        .find_map(|e| match e {
            rexipe::manager::state::Effect::StartQuery(id, _) => Some(*id),
            _ => None,
        })
        .unwrap();

    state.on_job_event(JobEvent::Progress {
        job_id,
        event: ProgressEvent::StageStart {
            id: "alpha".into(),
            stage: "fetch".into(),
        },
    });
    state.on_job_event(JobEvent::Progress {
        job_id,
        event: ProgressEvent::StageStart {
            id: "beta".into(),
            stage: "fetch".into(),
        },
    });
    state.on_job_event(JobEvent::Progress {
        job_id,
        event: ProgressEvent::StageDone {
            id: "alpha".into(),
            stage: "fetch".into(),
            detail: "fetched".into(),
        },
    });
    state.on_job_event(JobEvent::Progress {
        job_id,
        event: ProgressEvent::StageDone {
            id: "beta".into(),
            stage: "fetch".into(),
            detail: "failed: git fetch timed out after 300ms".into(),
        },
    });

    let Node::Page { body, .. } = state.render_view() else {
        panic!("expected Page");
    };
    let Node::Split { left, right, .. } = *body else {
        panic!("expected Split");
    };
    let Node::Table { rows, .. } = *left else {
        panic!("expected Table");
    };
    let beta_row = rows.iter().find(|r| r.id == "beta").unwrap();
    assert_eq!(beta_row.cells[1].text.trim(), "fetch failed");
    assert_eq!(beta_row.cells[1].tone, Tone::Danger);

    let Node::KvList { lines, .. } = *right else {
        panic!("expected KvList details");
    };
    let joined: String = lines
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(joined.contains("Phase"));
    assert!(joined.contains("timed out"));
}
