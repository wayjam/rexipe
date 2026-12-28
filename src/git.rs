use crate::model::source::{validate_branch_name, VersionSpec, VersionTarget};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

pub const DEFAULT_GIT_NETWORK_TIMEOUT_SECS: u64 = 120;
pub const GIT_NETWORK_TIMEOUT_ENV: &str = "REXIPE_GIT_TIMEOUT_SECS";
pub const GIT_NETWORK_TIMEOUT_MS_ENV: &str = "REXIPE_GIT_TIMEOUT_MS";

const CLONE_STAGE_INFIX: &str = ".rexipe-clone-";
const CLONE_STAGE_SUFFIX: &str = ".tmp";
const CLONE_MARKER_FILE: &str = ".rexipe-clone-staging";
const CLONE_MARKER_MAGIC: &str = "rexipe-clone-staging-v1";
const STAGE_CHECKOUT_DIR: &str = "checkout";
const MAX_CAPTURE_BYTES: usize = 64 * 1024;
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(15);
const SIGTERM_GRACE: Duration = Duration::from_millis(300);

static CLONE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);
static ACTIVE_GIT_PGIDS: LazyLock<Mutex<BTreeSet<u32>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));
static SIGNAL_FORWARDER_INSTALLED: OnceLock<()> = OnceLock::new();
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Error)]
pub enum GitError {
    #[error("failed to invoke git: {0}")]
    Spawn(#[from] std::io::Error),

    #[error("git command failed ({args}): {stderr}")]
    CommandFailed { args: String, stderr: String },

    #[error("git {operation} timed out after {}ms ({args})", timeout.as_millis())]
    TimedOut {
        operation: String,
        args: String,
        timeout: Duration,
    },

    #[error("git {operation} cancelled ({args})")]
    Cancelled { operation: String, args: String },

    #[error("checkout at {} has uncommitted or untracked changes", path.display())]
    DirtyWorkingTree { path: PathBuf },

    #[error("existing path at {} is not a valid git checkout: {reason}", path.display())]
    InvalidCheckout { path: PathBuf, reason: String },

    #[error("refusing to overwrite existing path at {} while publishing cloned checkout", path.display())]
    DestinationExists { path: PathBuf },

    #[error("no tag matching semver requirement '{req}' in {}", path.display())]
    NoMatchingTag { path: PathBuf, req: String },

    #[error("branch 'origin/{branch}' not found in {}", path.display())]
    MissingBranch { path: PathBuf, branch: String },

    #[error("invalid branch name '{branch}': {reason}")]
    InvalidBranch { branch: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutStatus {
    Missing,
    Valid,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStatSummary {
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    pub files: Vec<String>,
}

pub fn git_network_timeout() -> Duration {
    if let Ok(raw) = std::env::var(GIT_NETWORK_TIMEOUT_MS_ENV) {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    if let Ok(raw) = std::env::var(GIT_NETWORK_TIMEOUT_ENV) {
        if let Ok(secs) = raw.trim().parse::<u64>() {
            if secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    Duration::from_secs(DEFAULT_GIT_NETWORK_TIMEOUT_SECS)
}

pub fn is_rexipe_clone_staging_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(CLONE_STAGE_INFIX) && name.ends_with(CLONE_STAGE_SUFFIX)
}

pub fn is_rexipe_clone_staging_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_rexipe_clone_staging_name(name) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    read_staging_marker(path).is_some()
}

fn read_staging_marker(stage_dir: &Path) -> Option<StagingMarker> {
    let marker_path = stage_dir.join(CLONE_MARKER_FILE);
    let meta = fs::symlink_metadata(&marker_path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(&marker_path).ok()?;
    let mut lines = raw.lines();
    if lines.next()?.trim() != CLONE_MARKER_MAGIC {
        return None;
    }
    let mut pid = None;
    let mut target = None;
    for line in lines {
        if let Some(val) = line.strip_prefix("pid=") {
            pid = val.trim().parse::<u32>().ok();
        } else if let Some(val) = line.strip_prefix("target=") {
            target = Some(val.trim().to_string());
        }
    }
    Some(StagingMarker {
        pid: pid?,
        target: target?,
    })
}

struct StagingMarker {
    pid: u32,
    target: String,
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    ret == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

/// Remove rexipe-owned clone staging directories whose marker proves ownership and whose
/// owning process is no longer alive. Never touches non-staging entries or user files.
pub fn cleanup_stale_clone_staging_dirs(store_dir: &Path, target_name: Option<&str>) -> usize {
    let Ok(entries) = fs::read_dir(store_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_rexipe_clone_staging_dir(&path) {
            continue;
        }
        let Some(marker) = read_staging_marker(&path) else {
            continue;
        };
        if target_name.is_some_and(|target| marker.target != target) {
            continue;
        }
        if !process_alive(marker.pid) && fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn create_clone_staging_dir(dest: &Path) -> Result<PathBuf, GitError> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let target_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("plugin");
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = CLONE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_name =
            format!(".{target_name}{CLONE_STAGE_INFIX}{pid}-{seq}{CLONE_STAGE_SUFFIX}");
        let stage_dir = parent.join(stage_name);
        match fs::create_dir(&stage_dir) {
            Ok(()) => {
                let marker = format!("{CLONE_MARKER_MAGIC}\npid={pid}\ntarget={target_name}\n");
                if let Err(err) = fs::write(stage_dir.join(CLONE_MARKER_FILE), marker) {
                    let _ = fs::remove_dir_all(&stage_dir);
                    return Err(GitError::Spawn(err));
                }
                return Ok(stage_dir);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(GitError::Spawn(e)),
        }
    }
    Err(GitError::Spawn(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique clone staging directory",
    )))
}

struct StagingGuard {
    dir: PathBuf,
    active: bool,
}

impl StagingGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir, active: true }
    }

    fn cleanup(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.dir);
            self.active = false;
        }
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cstring_path(path: &Path) -> Result<std::ffi::CString, GitError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        GitError::Spawn(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ))
    })
}

#[cfg(target_os = "macos")]
fn publish_dir_without_overwrite(staged_checkout: &Path, dest: &Path) -> Result<(), GitError> {
    let src = cstring_path(staged_checkout)?;
    let dst = cstring_path(dest)?;
    // SAFETY: valid NUL-terminated paths; RENAME_EXCL atomically fails with EEXIST if `dest`
    // already exists (including an empty directory).
    let ret = unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) };
    if ret == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST | libc::ENOTEMPTY) => Err(GitError::DestinationExists {
            path: dest.to_path_buf(),
        }),
        _ => Err(GitError::Spawn(err)),
    }
}

#[cfg(target_os = "linux")]
fn publish_dir_without_overwrite(staged_checkout: &Path, dest: &Path) -> Result<(), GitError> {
    let src = cstring_path(staged_checkout)?;
    let dst = cstring_path(dest)?;
    // SAFETY: valid NUL-terminated paths; RENAME_NOREPLACE atomically fails with EEXIST if
    // `dest` already exists (including an empty directory).
    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST | libc::ENOTEMPTY) => Err(GitError::DestinationExists {
            path: dest.to_path_buf(),
        }),
        _ => Err(GitError::Spawn(err)),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn publish_dir_without_overwrite(_staged_checkout: &Path, dest: &Path) -> Result<(), GitError> {
    Err(GitError::Spawn(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "atomic no-overwrite publish unsupported on this platform for {}",
            dest.display()
        ),
    )))
}

struct ActivePgidGuard {
    pid: u32,
}

impl ActivePgidGuard {
    fn register(pid: u32) -> Self {
        if let Ok(mut guard) = ACTIVE_GIT_PGIDS.lock() {
            guard.insert(pid);
        }
        Self { pid }
    }
}

impl Drop for ActivePgidGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_GIT_PGIDS.lock() {
            guard.remove(&self.pid);
        }
    }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, sig: i32) {
    // SAFETY: subprocess was spawned in its own process group via process_group(0).
    unsafe {
        libc::kill(-(pid as libc::pid_t), sig);
    }
}

#[cfg(unix)]
fn forward_signal_to_active_git_groups(sig: i32) {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    let pgids: Vec<u32> = ACTIVE_GIT_PGIDS
        .lock()
        .map(|g| g.iter().copied().collect())
        .unwrap_or_default();
    for &pgid in &pgids {
        signal_process_group(pgid, sig);
    }
    if pgids.is_empty() {
        return;
    }
    let deadline = Instant::now() + SIGTERM_GRACE;
    while Instant::now() < deadline && pgids.iter().any(|&pgid| group_has_live_members(pgid)) {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    for &pgid in &pgids {
        signal_process_group(pgid, libc::SIGKILL);
    }
}

/// Install a process-wide Unix signal handler that forwards SIGTERM/SIGINT/SIGHUP to
/// every active timeout-bounded Git process group before re-raising the original signal
/// with its default disposition so callers (including Manager query cancellation) still
/// observe the original signal exit status.
#[cfg(unix)]
pub fn install_git_signal_forwarder() {
    SIGNAL_FORWARDER_INSTALLED.get_or_init(|| {
        let Ok(mut signals) = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGHUP,
        ]) else {
            return;
        };
        thread::spawn(move || {
            if let Some(sig) = signals.forever().next() {
                forward_signal_to_active_git_groups(sig);
                let _ = signal_hook::low_level::emulate_default_handler(sig);
            }
        });
    });
}

#[cfg(not(unix))]
pub fn install_git_signal_forwarder() {}

#[cfg(unix)]
fn child_exited_without_reap(pid: u32) -> io::Result<bool> {
    // SAFETY: zeroed siginfo_t is valid for waitid; WEXITED|WNOWAIT|WNOHANG probes exit
    // without reaping so the kernel cannot reuse `pid` as a PGID until we kill and reap.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let ret = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if ret != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    // SAFETY: si_pid is non-zero iff the child transitioned to exited state.
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(unix)]
fn group_has_live_members(pid: u32) -> bool {
    // SAFETY: probing process group `-pid` while leader is un-reaped guarantees PGID stability.
    unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 }
}

#[cfg(unix)]
fn terminate_child_process_group(child: &mut Child) {
    let pid = child.id();
    // Leader stays un-reaped throughout so PGID `pid` cannot be recycled before descendants die.
    signal_process_group(pid, libc::SIGTERM);
    let deadline = Instant::now() + SIGTERM_GRACE;
    while Instant::now() < deadline {
        if !group_has_live_members(pid) {
            break;
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    // Always SIGKILL the process group while the leader is still un-reaped so any stubborn
    // descendant (including one that ignores SIGTERM after the leader exited) is terminated.
    signal_process_group(pid, libc::SIGKILL);
    let _ = child.wait();
}

#[cfg(not(unix))]
fn terminate_child_process_group(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn terminated_by_signal(status: &ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal().is_some()
}

#[cfg(not(unix))]
fn terminated_by_signal(_status: &ExitStatus) -> bool {
    false
}

struct TempCaptureFile {
    path: PathBuf,
}

impl TempCaptureFile {
    fn create(label: &str) -> io::Result<(Self, File)> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("rexipe-git-{label}-{pid}-{seq}.log"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok((Self { path }, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create temporary git capture file",
        ))
    }

    fn read_bounded(&self) -> String {
        let Ok(file) = File::open(&self.path) else {
            return String::new();
        };
        let mut buf = Vec::new();
        let _ = file.take(MAX_CAPTURE_BYTES as u64).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).trim().to_string()
    }
}

impl Drop for TempCaptureFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn compute_build_cmd_hash(cmd: Option<&str>) -> String {
    match cmd {
        Some(c) if !c.trim().is_empty() => {
            let mut hasher = Sha256::new();
            hasher.update(c.trim().as_bytes());
            format!("sha256:{}", hex::encode(hasher.finalize()))
        }
        _ => String::new(),
    }
}

pub fn compute_tree_hash(dir: &Path) -> Result<String, std::io::Error> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();

    let mut hasher = Sha256::new();
    for rel in files {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        let bytes = fs::read(dir.join(&rel))?;
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Hash only Git-tracked files under `repo` (or `repo/subdir`), so untracked or
/// gitignored build outputs such as `node_modules/` do not trigger lockfile drift.
pub fn compute_git_tree_hash(repo: &Path, subdir: Option<&str>) -> Result<String, GitError> {
    let mut args = vec!["ls-files", "-z"];
    let clean_subdir = subdir
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty());
    if let Some(sub) = clean_subdir {
        args.push("--");
        args.push(sub);
    }

    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(repo)
        .args(&args)
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let prefix = clean_subdir.map(|s| format!("{s}/"));
    let root = match clean_subdir {
        Some(sub) => repo.join(sub),
        None => repo.to_path_buf(),
    };

    let mut files = Vec::new();
    for chunk in output.stdout.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let raw = String::from_utf8_lossy(chunk).into_owned();
        let rel = match &prefix {
            Some(p) => raw.strip_prefix(p).unwrap_or(&raw).to_string(),
            None => raw,
        };
        files.push(rel);
    }
    files.sort();

    let mut hasher = Sha256::new();
    for rel in files {
        let full_path = root.join(&rel);
        let bytes = fs::read(&full_path).map_err(|e| GitError::CommandFailed {
            args: format!("read {}", full_path.display()),
            stderr: e.to_string(),
        })?;
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let normalized = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push(normalized);
            }
        }
    }
    Ok(())
}

pub struct GitRunner;

impl GitRunner {
    fn run(cwd: Option<&Path>, args: &[&str]) -> Result<String, GitError> {
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.args(args);
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(GitError::CommandFailed {
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn run_with_timeout(
        cwd: Option<&Path>,
        args: &[&str],
        operation: &str,
        timeout: Duration,
        capture_stdout: bool,
    ) -> Result<String, GitError> {
        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
            return Err(GitError::Cancelled {
                operation: operation.to_string(),
                args: args.join(" "),
            });
        }
        let (stderr_capture, stderr_file) = TempCaptureFile::create("stderr")?;
        let (stdout_capture, stdout) = if capture_stdout {
            let (capture, file) = TempCaptureFile::create("stdout")?;
            (Some(capture), Stdio::from(file))
        } else {
            (None, Stdio::null())
        };

        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::from(stderr_file));
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = cmd.spawn()?;
        let _pgid_guard = ActivePgidGuard::register(child.id());
        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
            terminate_child_process_group(&mut child);
            return Err(GitError::Cancelled {
                operation: operation.to_string(),
                args: args.join(" "),
            });
        }

        let deadline = Instant::now() + timeout;
        let status = loop {
            if CANCEL_REQUESTED.load(Ordering::SeqCst) {
                terminate_child_process_group(&mut child);
                return Err(GitError::Cancelled {
                    operation: operation.to_string(),
                    args: args.join(" "),
                });
            }
            #[cfg(unix)]
            let exited = child_exited_without_reap(child.id())?;
            #[cfg(not(unix))]
            let exited = child.try_wait()?.is_some();

            if exited {
                #[cfg(unix)]
                if group_has_live_members(child.id()) {
                    // Sweep any lingering group descendants before reaping the leader PID.
                    signal_process_group(child.id(), libc::SIGTERM);
                    let grace = Instant::now() + Duration::from_millis(50);
                    while Instant::now() < grace && group_has_live_members(child.id()) {
                        thread::sleep(PROCESS_POLL_INTERVAL);
                    }
                    signal_process_group(child.id(), libc::SIGKILL);
                }
                break child.wait()?;
            }
            if Instant::now() >= deadline {
                terminate_child_process_group(&mut child);
                return Err(GitError::TimedOut {
                    operation: operation.to_string(),
                    args: args.join(" "),
                    timeout,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(PROCESS_POLL_INTERVAL));
        };

        if !status.success() {
            if terminated_by_signal(&status) || CANCEL_REQUESTED.load(Ordering::SeqCst) {
                return Err(GitError::Cancelled {
                    operation: operation.to_string(),
                    args: args.join(" "),
                });
            }
            return Err(GitError::CommandFailed {
                args: args.join(" "),
                stderr: stderr_capture.read_bounded(),
            });
        }
        Ok(stdout_capture.map_or_else(String::new, |capture| capture.read_bounded()))
    }

    pub fn validate_checkout(repo: &Path) -> Result<String, GitError> {
        let invalid = |reason: String| GitError::InvalidCheckout {
            path: repo.to_path_buf(),
            reason,
        };
        let meta = match fs::symlink_metadata(repo) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(invalid("directory does not exist".into()));
            }
            Err(err) => return Err(GitError::Spawn(err)),
        };
        if !meta.file_type().is_dir() {
            return Err(invalid("path is not a directory".into()));
        }
        if !repo.join(".git").exists() {
            return Err(invalid(
                "missing .git directory (non-Git directory or incomplete clone)".into(),
            ));
        }
        let out = Self::run(
            Some(repo),
            &["rev-parse", "--show-toplevel", "--verify", "HEAD^{commit}"],
        )
        .map_err(|err| invalid(format!("invalid git checkout or HEAD: {err}")))?;
        let mut lines = out.lines();
        let Some(top) = lines.next() else {
            return Err(invalid("failed to resolve git toplevel".into()));
        };
        let Some(head) = lines.next() else {
            return Err(invalid("HEAD does not resolve to a commit".into()));
        };
        let expected = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
        let actual = fs::canonicalize(Path::new(top)).unwrap_or_else(|_| PathBuf::from(top));
        if expected != actual {
            return Err(invalid(format!(
                "git toplevel {} does not match checkout directory {}",
                actual.display(),
                expected.display()
            )));
        }
        Ok(head.to_string())
    }

    pub(crate) fn checkout_missing(repo: &Path) -> bool {
        repo.symlink_metadata()
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    }

    pub(crate) fn has_checkout_layout(repo: &Path) -> bool {
        if !repo.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
        let git_dir = repo.join(".git");
        if git_dir.is_file() {
            return Self::validate_checkout(repo).is_ok();
        }
        git_dir.join("objects").is_dir() && git_dir.join("HEAD").is_file()
    }

    pub fn origin_url(repo: &Path) -> Result<String, GitError> {
        Self::run(Some(repo), &["remote", "get-url", "origin"])
    }

    pub fn checkout_status(repo: &Path) -> CheckoutStatus {
        match fs::symlink_metadata(repo) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => CheckoutStatus::Missing,
            Err(_) => CheckoutStatus::Invalid,
            Ok(_) => {
                if Self::validate_checkout(repo).is_ok() {
                    CheckoutStatus::Valid
                } else {
                    CheckoutStatus::Invalid
                }
            }
        }
    }

    pub fn clone(url: &str, dest: &Path) -> Result<(), GitError> {
        Self::clone_with_timeout(url, dest, git_network_timeout())
    }

    pub fn clone_with_timeout(url: &str, dest: &Path, timeout: Duration) -> Result<(), GitError> {
        if dest.symlink_metadata().is_ok() {
            return Err(GitError::DestinationExists {
                path: dest.to_path_buf(),
            });
        }
        if let (Some(parent), Some(target_name)) =
            (dest.parent(), dest.file_name().and_then(|n| n.to_str()))
        {
            cleanup_stale_clone_staging_dirs(parent, Some(target_name));
        }

        let stage_dir = create_clone_staging_dir(dest)?;
        let mut guard = StagingGuard::new(stage_dir.clone());
        let staged_checkout = stage_dir.join(STAGE_CHECKOUT_DIR);
        let staged_str = staged_checkout.to_string_lossy().into_owned();

        Self::run_with_timeout(
            None,
            &["clone", "--filter=blob:none", "--quiet", url, &staged_str],
            "clone",
            timeout,
            false,
        )?;
        Self::validate_checkout(&staged_checkout)?;
        publish_dir_without_overwrite(&staged_checkout, dest)?;
        guard.cleanup();
        Ok(())
    }

    pub fn fetch(repo: &Path) -> Result<(), GitError> {
        Self::fetch_with_timeout(repo, git_network_timeout())
    }

    pub fn fetch_with_timeout(repo: &Path, timeout: Duration) -> Result<(), GitError> {
        Self::validate_checkout(repo)?;
        // Prune deleted remote branches so a stale tracking ref never satisfies a
        // branch target after the branch has been removed upstream.
        Self::run_with_timeout(
            Some(repo),
            &["fetch", "--prune", "--tags", "--quiet", "origin"],
            "fetch",
            timeout,
            false,
        )?;
        Ok(())
    }

    pub fn checkout(repo: &Path, target: &str) -> Result<(), GitError> {
        if Self::is_dirty(repo)? {
            return Err(GitError::DirtyWorkingTree {
                path: repo.to_path_buf(),
            });
        }
        let resolved;
        let commit = if matches!(target.len(), 40 | 64)
            && target.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            target
        } else {
            resolved = Self::rev_parse(repo, target)?;
            &resolved
        };
        Self::run_with_timeout(
            Some(repo),
            &["checkout", "--quiet", "--detach", commit],
            "checkout",
            git_network_timeout(),
            false,
        )?;
        Ok(())
    }

    pub fn rev_parse_head(repo: &Path) -> Result<String, GitError> {
        Self::run(Some(repo), &["rev-parse", "HEAD"])
    }

    pub fn rev_parse(repo: &Path, target: &str) -> Result<String, GitError> {
        Self::run(
            Some(repo),
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{target}^{{commit}}"),
            ],
        )
    }

    pub fn show_file_optional(
        repo: &Path,
        rev: &str,
        rel_path: &str,
    ) -> Result<Option<String>, GitError> {
        let spec = format!("{rev}:{rel_path}");
        let output = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(repo)
            .args(["show", &spec])
            .output()?;
        if output.status.success() {
            return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.contains("exists on disk, but not in")
            || stderr.contains("does not exist in")
            || stderr.contains("path ") && stderr.contains("does not exist")
        {
            return Ok(None);
        }
        Err(GitError::CommandFailed {
            args: format!("show {spec}"),
            stderr,
        })
    }

    pub fn is_dirty(repo: &Path) -> Result<bool, GitError> {
        let out = Self::run(Some(repo), &["status", "--porcelain"])?;
        Ok(!out.is_empty())
    }

    pub fn list_tags(repo: &Path) -> Result<Vec<String>, GitError> {
        let out = Self::run(Some(repo), &["tag", "-l"])?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn resolve_semver_tag(
        repo: &Path,
        req: &semver::VersionReq,
    ) -> Result<Option<(String, semver::Version)>, GitError> {
        let tags = Self::list_tags(repo)?;
        let mut best: Option<(String, semver::Version)> = None;
        for tag in tags {
            let candidate = tag.strip_prefix('v').unwrap_or(&tag);
            if let Ok(ver) = semver::Version::parse(candidate) {
                if req.matches(&ver) {
                    let replace = match &best {
                        Some((_, cur)) => ver > *cur,
                        None => true,
                    };
                    if replace {
                        best = Some((tag, ver));
                    }
                }
            }
        }
        Ok(best)
    }

    fn ref_exists(repo: &Path, full_ref: &str) -> bool {
        Self::run(Some(repo), &["rev-parse", "--verify", "--quiet", full_ref]).is_ok()
    }

    pub fn default_remote_ref(repo: &Path) -> String {
        if let Ok(sym) = Self::run(
            Some(repo),
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        ) {
            if !sym.is_empty() {
                return sym;
            }
        }
        for candidate in ["refs/remotes/origin/main", "refs/remotes/origin/master"] {
            if Self::ref_exists(repo, candidate) {
                return candidate
                    .strip_prefix("refs/remotes/")
                    .unwrap_or(candidate)
                    .to_string();
            }
        }
        "HEAD".to_string()
    }

    pub fn default_target_label(repo: &Path) -> String {
        let default_ref = Self::default_remote_ref(repo);
        default_ref
            .strip_prefix("origin/")
            .unwrap_or(&default_ref)
            .to_string()
    }

    pub fn resolve_target(
        repo: &Path,
        target: &VersionTarget,
    ) -> Result<(String, String), GitError> {
        match target {
            VersionTarget::Version(VersionSpec::Semver(req)) => {
                let Some((tag, ver)) = Self::resolve_semver_tag(repo, req)? else {
                    return Err(GitError::NoMatchingTag {
                        path: repo.to_path_buf(),
                        req: req.to_string(),
                    });
                };
                Ok((format!("refs/tags/{tag}"), ver.to_string()))
            }
            VersionTarget::Version(VersionSpec::Ref(r)) => {
                // Preserve the old `version = "stable"` convention: prefer the
                // remote branch, otherwise fall back to a tag/ref of the same name.
                let remote_ref = format!("refs/remotes/origin/{r}");
                if Self::ref_exists(repo, &remote_ref) {
                    Ok((remote_ref, r.clone()))
                } else {
                    Ok((r.clone(), r.clone()))
                }
            }
            VersionTarget::Branch(branch) => {
                validate_branch_name(branch).map_err(|err| GitError::InvalidBranch {
                    branch: branch.clone(),
                    reason: err.to_string(),
                })?;
                // Authoritative Git ref-format check; no repo state is needed.
                Self::run(None, &["check-ref-format", &format!("refs/heads/{branch}")]).map_err(
                    |err| GitError::InvalidBranch {
                        branch: branch.clone(),
                        reason: err.to_string(),
                    },
                )?;
                let remote_ref = format!("refs/remotes/origin/{branch}");
                if !Self::ref_exists(repo, &remote_ref) {
                    return Err(GitError::MissingBranch {
                        path: repo.to_path_buf(),
                        branch: branch.clone(),
                    });
                }
                Ok((remote_ref, branch.clone()))
            }
            VersionTarget::Default => {
                let default_ref = Self::default_remote_ref(repo);
                let label = default_ref
                    .strip_prefix("origin/")
                    .unwrap_or(&default_ref)
                    .to_string();
                Ok((default_ref, label))
            }
        }
    }

    pub(crate) fn origin(repo: &Path) -> Result<String, GitError> {
        Self::run(Some(repo), &["config", "--get", "remote.origin.url"])
    }

    pub(crate) fn change_summary(
        repo: &Path,
        from: &str,
        to: &str,
    ) -> Result<(bool, String), GitError> {
        let removed = Self::run(Some(repo), &["rev-list", "-1", from, "--not", to])?;
        let stat = Self::run_with_timeout(
            Some(repo),
            &["diff", "--shortstat", from, to, "--"],
            "diff",
            git_network_timeout(),
            true,
        )?;
        Ok((!removed.is_empty(), stat))
    }
    pub fn commit_summary(repo: &Path, from: &str, to: &str) -> Vec<String> {
        if from.is_empty() || from == to {
            return Vec::new();
        }
        let range = format!("{from}..{to}");
        Self::run(Some(repo), &["log", "--oneline", "--max-count=10", &range])
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn is_fast_forward(repo: &Path, from: &str, to: &str) -> Result<bool, GitError> {
        if from.is_empty() || from == to {
            return Ok(true);
        }
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0").current_dir(repo).args([
            "merge-base",
            "--is-ancestor",
            from,
            to,
        ]);
        let output = cmd.output()?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::CommandFailed {
                args: format!("merge-base --is-ancestor {from} {to}"),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            }),
        }
    }

    pub fn diff_stat_summary(
        repo: &Path,
        from: &str,
        to: &str,
    ) -> Result<DiffStatSummary, GitError> {
        if from.is_empty() || from == to {
            return Ok(DiffStatSummary {
                files_changed: 0,
                insertions: 0,
                deletions: 0,
                files: Vec::new(),
            });
        }
        let out = Self::run(Some(repo), &["diff", "--numstat", from, to])?;
        let mut files = Vec::new();
        let mut insertions = 0usize;
        let mut deletions = 0usize;
        for line in out.lines() {
            let mut parts = line.splitn(3, '\t');
            let Some(ins) = parts.next() else { continue };
            let Some(del) = parts.next() else { continue };
            let Some(path) = parts.next() else { continue };
            if let Ok(n) = ins.trim().parse::<usize>() {
                insertions += n;
            }
            if let Ok(n) = del.trim().parse::<usize>() {
                deletions += n;
            }
            if !path.is_empty() {
                files.push(path.to_string());
            }
        }
        Ok(DiffStatSummary {
            files_changed: files.len(),
            insertions,
            deletions,
            files,
        })
    }
}
