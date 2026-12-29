use crate::commands::{
    BuildPlan, BuildReport, CleanReport, DoctorReport, HistoryReport, OutdatedEntry,
    PluginListItem, RestorePlan, RestoreReport, RollbackReport, RuntimePaths, ServiceStatusItem,
    ServiceToggleReport, SyncReport, UpdateDiff, UpdatePlan, UpdateReport, VersionPlan,
};
use crate::manager::runtime;
use crate::manager::state::{
    AddChoice, AddPlan, JobEvent, JobFailure, JobId, JobOutcome, JobRequest, VersionTarget,
};
use crate::progress::ProgressEvent;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;

const EVENT_STREAM_VERSION: u8 = 1;
const MAX_STDERR_TAIL: usize = 512;

struct TrackedQuery {
    pid: u32,
    cancel_signalled: Arc<AtomicBool>,
    runtime_probe: bool,
}

impl TrackedQuery {
    fn cancel(&self) {
        #[cfg(unix)]
        if self.runtime_probe {
            // The read-only probe may outlive the Manager unless it is stopped before exit.
            unsafe { libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL) };
            return;
        }
        if terminate_process_group(self.pid) {
            self.cancel_signalled.store(true, Ordering::SeqCst);
        }
    }
}

pub struct JobDispatcher {
    paths: RuntimePaths,
    tx: SyncSender<JobEvent>,
    queries: Arc<Mutex<HashMap<JobId, TrackedQuery>>>,
}

impl JobDispatcher {
    pub fn new(paths: RuntimePaths, tx: SyncSender<JobEvent>) -> Self {
        Self {
            paths,
            tx,
            queries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn start_query(&self, job_id: JobId, req: JobRequest) {
        self.start_subprocess(job_id, req, true);
    }

    pub fn read_runtime(&self, job_id: JobId) {
        let Some(probe) = runtime::start() else {
            send_nonblocking(
                &self.tx,
                JobEvent::Runtime(job_id, runtime::Snapshot::Unknown),
            );
            return;
        };
        let mut child = probe.child;
        let requested_endpoint = probe.requested_endpoint;
        let pid = child.id();
        let tracked = TrackedQuery {
            pid,
            cancel_signalled: Arc::new(AtomicBool::new(false)),
            runtime_probe: true,
        };
        self.queries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id, tracked);
        let queries = Arc::clone(&self.queries);
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        let (done, deadline) = std::sync::mpsc::channel();
        #[cfg(unix)]
        {
            let queries = Arc::clone(&queries);
            thread::spawn(move || {
                if deadline
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_err()
                {
                    let guard = queries.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(query) = guard.get(&job_id) {
                        // SAFETY: the child owns its group and is still unreaped under this lock.
                        unsafe { libc::kill(-(query.pid as libc::pid_t), libc::SIGKILL) };
                    }
                }
            });
        }
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = child
                .stdout
                .take()
                .unwrap()
                .take(1024 * 1024)
                .read_to_end(&mut bytes);
            if bytes.len() == 1024 * 1024 {
                terminate_process_group(pid);
            }
            #[cfg(unix)]
            let _ = wait_until_exited_without_reap(pid);
            queries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&job_id);
            let status = child.wait();
            let _ = done.send(());
            let snapshot = if read.is_ok() && status.is_ok_and(|s| s.success()) {
                runtime::decode(&paths, requested_endpoint.as_deref(), &bytes)
                    .unwrap_or(runtime::Snapshot::Unknown)
            } else {
                runtime::Snapshot::Unknown
            };
            let _ = tx.send(JobEvent::Runtime(job_id, snapshot));
        });
    }

    pub fn start_write(&self, job_id: JobId, req: JobRequest) {
        self.start_subprocess(job_id, req, false);
    }

    pub fn cancel_query(&self, job_id: JobId) {
        let guard = self.queries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tracked) = guard.get(&job_id) {
            tracked.cancel();
        }
    }

    pub fn cancel_all_queries(&self) {
        let guard = self.queries.lock().unwrap_or_else(|e| e.into_inner());
        for tracked in guard.values() {
            tracked.cancel();
        }
    }

    fn start_subprocess(&self, job_id: JobId, req: JobRequest, cancellable: bool) {
        let args = build_subcommand_args(&self.paths, &req);
        let child = match spawn_isolated_cli(&args) {
            Ok(child) => child,
            Err(message) => {
                send_nonblocking(
                    &self.tx,
                    JobEvent::Finished {
                        job_id,
                        result: Err(JobFailure::Command {
                            message,
                            rollback: None,
                            post_commit: false,
                        }),
                    },
                );
                return;
            }
        };

        let cancel_signalled = Arc::new(AtomicBool::new(false));
        if cancellable {
            let pid = child.id();
            self.queries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    job_id,
                    TrackedQuery {
                        pid,
                        cancel_signalled: Arc::clone(&cancel_signalled),
                        runtime_probe: false,
                    },
                );
        }

        let tx = self.tx.clone();
        let queries = cancellable.then(|| Arc::clone(&self.queries));
        thread::spawn(move || {
            let result = monitor_subprocess(
                child,
                job_id,
                &req,
                &tx,
                &cancel_signalled,
                queries.as_ref(),
            );
            let _ = tx.send(JobEvent::Finished { job_id, result });
        });
    }
}

fn send_nonblocking(tx: &SyncSender<JobEvent>, event: JobEvent) {
    if let Err(TrySendError::Full(event)) = tx.try_send(event) {
        let tx = tx.clone();
        thread::spawn(move || {
            let _ = tx.send(event);
        });
    }
}

impl Drop for JobDispatcher {
    fn drop(&mut self) {
        // Cancel read-only queries on close; confirmed writes keep running in their own process group.
        self.cancel_all_queries();
    }
}

fn spawn_isolated_cli(args: &[OsString]) -> Result<Child, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("failed to locate rexipe binary: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .map_err(|e| format!("failed to start rexipe: {e}"))
}

fn build_subcommand_args(paths: &RuntimePaths, req: &JobRequest) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--config".into(),
        paths.config_path.as_os_str().to_os_string(),
        "--lockfile".into(),
        paths.lockfile_path.as_os_str().to_os_string(),
        "--data-dir".into(),
        paths.data_dir.as_os_str().to_os_string(),
        "--json-events".into(),
    ];
    match req {
        JobRequest::List => args.push("list".into()),
        JobRequest::Outdated => args.push("outdated".into()),
        JobRequest::Doctor => args.push("doctor".into()),
        JobRequest::Services => {
            args.push("service".into());
            args.push("status".into());
        }
        JobRequest::BuildPlan { target_id, force } => {
            args.push("build".into());
            args.push("--plan".into());
            if *force {
                args.push("--force".into());
            }
            if let Some(id) = target_id {
                push_plugin_id(&mut args, id);
            }
        }
        JobRequest::CleanDryRun => {
            args.push("clean".into());
            args.push("--dry-run".into());
        }
        JobRequest::History => {
            args.push("history".into());
        }
        JobRequest::PreviewRestore {
            history_id,
            plugin_id,
        } => {
            args.push("restore-preview".into());
            args.push("--entry".into());
            args.push(history_id.to_string().into());
            push_plugin_id(&mut args, plugin_id);
        }
        JobRequest::ApplyRestore { plan } => {
            args.push("restore-apply".into());
            args.push("--plan".into());
            args.push(
                serde_json::to_string(plan)
                    .expect("restore plan serializes")
                    .into(),
            );
        }
        JobRequest::Sync { locked } => {
            args.push("sync".into());
            if *locked {
                args.push("--locked".into());
            }
        }
        JobRequest::PreviewUpdate { ids } => {
            args.push("update-preview".into());
            if ids.iter().any(|id| id.starts_with('-')) {
                args.push("--".into());
            }
            args.extend(ids.iter().map(OsString::from));
        }
        JobRequest::UpdateDiff { id, from, to } => {
            args.push("update-diff".into());
            args.push("--from".into());
            args.push(from.into());
            args.push("--to".into());
            args.push(to.into());
            push_plugin_id(&mut args, id);
        }
        JobRequest::ApplyUpdate { ids, plan_hash } => {
            args.push("update-apply".into());
            args.push("--expect-plan".into());
            args.push(plan_hash.into());
            if ids.iter().any(|id| id.starts_with('-')) {
                args.push("--".into());
            }
            args.extend(ids.iter().map(OsString::from));
        }
        JobRequest::PreviewVersion { id, target } => {
            args.push("version-preview".into());
            let (flag, value) = match target {
                VersionTarget::Version(version) => ("--version", version),
                VersionTarget::Branch(branch) => ("--branch", branch),
            };
            if id.starts_with('-') {
                args.push(flag.into());
                args.push(value.into());
                args.push("--".into());
                args.push(id.into());
            } else {
                args.push(id.into());
                args.push(flag.into());
                args.push(value.into());
            }
        }
        JobRequest::ApplyVersion { plan } => {
            args.push("version-apply".into());
            args.push("--plan".into());
            args.push(
                serde_json::to_string(plan)
                    .expect("version plan serializes")
                    .into(),
            );
        }
        JobRequest::Build {
            target_id,
            force,
            plan_hash,
        } => {
            args.push("build".into());
            args.push("--yes".into());
            args.push("--expect-plan".into());
            args.push(plan_hash.into());
            if *force {
                args.push("--force".into());
            }
            if let Some(id) = target_id {
                push_plugin_id(&mut args, id);
            }
        }
        JobRequest::SetEnabled { id, enabled } => {
            args.push(if *enabled { "enable" } else { "disable" }.into());
            push_plugin_id(&mut args, id);
        }
        JobRequest::SetPin { id, pin } => {
            args.push(if *pin { "pin" } else { "unpin" }.into());
            push_plugin_id(&mut args, id);
        }
        JobRequest::SetService { id, enabled } => {
            args.push("service".into());
            args.push(if *enabled { "enable" } else { "disable" }.into());
            push_plugin_id(&mut args, id);
        }
        JobRequest::Remove { ids } => {
            args.push("remove".into());
            if ids.iter().any(|id| id.starts_with('-')) {
                args.push("--".into());
            }
            args.extend(ids.iter().map(OsString::from));
        }
        JobRequest::PreviewAdd {
            source,
            version,
            choice,
        } => {
            args.push("add".into());
            args.push("--plan".into());
            push_add_options(&mut args, version.as_deref(), choice);
            args.push("--".into());
            args.push(source.into());
        }
        JobRequest::Add {
            source,
            version,
            choice,
            plan_hash,
        } => {
            args.push("add".into());
            args.push("--yes".into());
            args.push("--expect-plan".into());
            args.push(plan_hash.into());
            push_add_options(&mut args, version.as_deref(), choice);
            args.push("--".into());
            args.push(source.into());
        }
        JobRequest::Clean { expected_dirs } => {
            args.push("clean".into());
            for dir in expected_dirs {
                args.push("--expect-dir".into());
                args.push(dir.as_os_str().to_os_string());
            }
        }
        JobRequest::Rollback => args.push("rollback".into()),
    }
    args
}

fn push_add_options(args: &mut Vec<OsString>, version: Option<&str>, choice: &AddChoice) {
    if let Some(version) = version.filter(|value| !value.is_empty()) {
        args.push("--version".into());
        args.push(version.into());
    }
    for (flag, value) in [
        ("--adapter", choice.adapter.as_deref()),
        ("--recipe", choice.recipe.as_deref()),
        ("--main", choice.main.as_deref()),
        ("--entry", choice.entry.as_deref()),
        ("--init", choice.init.as_deref()),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            args.push(flag.into());
            args.push(value.into());
        }
    }
}

fn push_plugin_id(args: &mut Vec<OsString>, id: &str) {
    if id.starts_with('-') {
        args.push("--".into());
    }
    args.push(id.into());
}

#[derive(Debug, Deserialize)]
struct EventEnvelope {
    v: u8,
    #[serde(flatten)]
    body: EventBody,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum EventBody {
    Started {
        #[allow(dead_code)]
        operation: String,
    },
    StageStart {
        id: String,
        stage: String,
    },
    StageDone {
        id: String,
        stage: String,
        detail: String,
    },
    OutputLine {
        id: String,
        stream: String,
        line: String,
    },
    Finished(FinishedBody),
}

#[derive(Debug, Deserialize)]
struct FinishedBody {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<ErrorBody>,
    #[serde(default)]
    rollback: Option<RollbackBody>,
    #[serde(default)]
    post_commit: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: String,
    message: String,
    exit_code: i32,
}

#[derive(Debug, Deserialize)]
struct RollbackBody {
    status: String,
}

struct StreamState {
    finished: Option<FinishedBody>,
    protocol_error: Option<String>,
}

impl StreamState {
    fn new() -> Self {
        Self {
            finished: None,
            protocol_error: None,
        }
    }

    fn ingest_line(&mut self, line: &str, emit: &mut impl FnMut(ProgressEvent)) {
        if self.protocol_error.is_some() {
            return;
        }
        if self.finished.is_some() {
            self.protocol_error = Some("unexpected event after finished record".into());
            return;
        }
        let envelope: EventEnvelope = match serde_json::from_str(line) {
            Ok(env) => env,
            Err(err) => {
                self.protocol_error = Some(format!("malformed event record: {err}"));
                return;
            }
        };
        if envelope.v != EVENT_STREAM_VERSION {
            self.protocol_error = Some(format!(
                "unsupported event stream version {} (expected {EVENT_STREAM_VERSION})",
                envelope.v
            ));
            return;
        }
        match envelope.body {
            EventBody::Started { .. } => {}
            EventBody::StageStart { id, stage } => emit(ProgressEvent::StageStart { id, stage }),
            EventBody::StageDone { id, stage, detail } => {
                emit(ProgressEvent::StageDone { id, stage, detail })
            }
            EventBody::OutputLine { id, stream, line } => {
                emit(ProgressEvent::OutputLine { id, stream, line })
            }
            EventBody::Finished(body) => {
                self.finished = Some(body);
            }
        }
    }

    fn resolve(
        self,
        req: &JobRequest,
        exit_code: Option<i32>,
        stderr_tail: &str,
    ) -> Result<JobOutcome, JobFailure> {
        if let Some(err) = self.protocol_error {
            return Err(JobFailure::Unknown(with_stderr(err, stderr_tail)));
        }
        let Some(finished) = self.finished else {
            let reason = match exit_code {
                Some(code) => format!("event stream ended before finished record (exit {code})"),
                None => "event stream ended before finished record (terminated by signal)".into(),
            };
            return Err(JobFailure::Unknown(with_stderr(reason, stderr_tail)));
        };

        let status_ok = exit_code == Some(0);
        if finished.ok != status_ok {
            let actual = exit_code
                .map(|c| format!("exit {c}"))
                .unwrap_or_else(|| "signal".into());
            return Err(JobFailure::Unknown(with_stderr(
                format!(
                    "finished ok={} disagreed with process {actual}",
                    finished.ok
                ),
                stderr_tail,
            )));
        }

        if finished.ok {
            let result_val = finished.result.ok_or_else(|| {
                JobFailure::Unknown("finished ok=true record missing result payload".into())
            })?;
            return decode_outcome(req, result_val).map_err(JobFailure::Unknown);
        }

        let Some(err) = finished.error else {
            return Err(JobFailure::Unknown(with_stderr(
                "finished ok=false record missing error payload".into(),
                stderr_tail,
            )));
        };
        if let Some(code) = exit_code {
            if err.exit_code != code {
                return Err(JobFailure::Unknown(with_stderr(
                    format!(
                        "finished error exit_code={} disagreed with process exit {code}",
                        err.exit_code
                    ),
                    stderr_tail,
                )));
            }
        }

        if !req.is_write() && err.code == "git_cancelled" {
            return Err(JobFailure::Cancelled);
        }

        if matches!(req, JobRequest::Doctor) && err.code == "doctor_failed" {
            if let Some(result_val) = finished.result {
                return decode_outcome(req, result_val).map_err(JobFailure::Unknown);
            }
        }

        let rollback = finished.rollback.and_then(|r| match r.status.as_str() {
            "restored" | "incomplete" => Some(r.status),
            _ => None,
        });
        let post_commit = finished.post_commit.as_ref().is_some_and(|v| !v.is_null());
        let message = if err.code.is_empty() {
            err.message
        } else {
            format!("{}  {}", err.code, err.message)
        };
        Err(JobFailure::Command {
            message,
            rollback,
            post_commit,
        })
    }
}

fn with_stderr(reason: String, stderr_tail: &str) -> String {
    let trimmed = stderr_tail.trim();
    if trimmed.is_empty() {
        reason
    } else {
        format!("{reason}: {trimmed}")
    }
}

fn read_stderr_tail(mut stderr: impl Read) -> String {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 512];
    while let Ok(n) = stderr.read(&mut chunk) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..n]);
        if tail.len() > MAX_STDERR_TAIL {
            let excess = tail.len() - MAX_STDERR_TAIL;
            tail.drain(..excess);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

fn read_ndjson_stream(stdout: impl Read, job_id: JobId, tx: &SyncSender<JobEvent>) -> StreamState {
    let mut state = StreamState::new();
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut receiver_open = true;

    loop {
        buf.clear();
        let read = match reader.read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(err) => {
                if state.protocol_error.is_none() {
                    state.protocol_error = Some(format!("failed reading event stream: {err}"));
                }
                break;
            }
        };
        if read == 0 {
            break;
        }
        // Only drain if the UI disconnected; otherwise validate every line.
        if !receiver_open {
            continue;
        }
        if !buf.ends_with(b"\n") {
            state.protocol_error = Some("truncated trailing event line without newline".into());
            continue;
        }
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(err) => {
                state.protocol_error = Some(format!("non-UTF-8 event line: {err}"));
                continue;
            }
        };
        state.ingest_line(line, &mut |event| {
            if receiver_open && tx.send(JobEvent::Progress { job_id, event }).is_err() {
                receiver_open = false;
            }
        });
    }
    state
}

fn monitor_subprocess(
    mut child: Child,
    job_id: JobId,
    req: &JobRequest,
    tx: &SyncSender<JobEvent>,
    cancel_signalled: &AtomicBool,
    queries: Option<&Arc<Mutex<HashMap<JobId, TrackedQuery>>>>,
) -> Result<JobOutcome, JobFailure> {
    let stderr_handle = child
        .stderr
        .take()
        .map(|err| thread::spawn(move || read_stderr_tail(err)));
    let stream_state = match child.stdout.take() {
        Some(stdout) => read_ndjson_stream(stdout, job_id, tx),
        None => StreamState {
            finished: None,
            protocol_error: Some("subprocess stdout pipe unavailable".into()),
        },
    };

    // Wait for exit without reaping so the PID stays reserved until unregistered
    // under the same mutex that guards kill(-pgid, SIGTERM).
    #[cfg(unix)]
    let _ = wait_until_exited_without_reap(child.id());

    if let Some(map) = queries {
        map.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
    }

    let status: ExitStatus = match child.wait() {
        Ok(status) => status,
        Err(err) => {
            return Err(JobFailure::Unknown(format!(
                "failed waiting for subprocess: {err}"
            )));
        }
    };
    let stderr_tail = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    finalize_outcome(
        stream_state,
        req,
        status.code(),
        exit_signal(&status),
        cancel_signalled.load(Ordering::SeqCst),
        &stderr_tail,
    )
}

fn finalize_outcome(
    stream_state: StreamState,
    req: &JobRequest,
    exit_code: Option<i32>,
    signal: Option<i32>,
    cancel_signalled: bool,
    stderr_tail: &str,
) -> Result<JobOutcome, JobFailure> {
    #[cfg(unix)]
    if cancel_signalled && signal == Some(libc::SIGTERM) {
        return Err(JobFailure::Cancelled);
    }
    #[cfg(not(unix))]
    let _ = (cancel_signalled, signal);

    stream_state.resolve(req, exit_code, stderr_tail)
}

fn decode_outcome(req: &JobRequest, val: Value) -> Result<JobOutcome, String> {
    match req {
        JobRequest::List => serde_json::from_value::<Vec<PluginListItem>>(val)
            .map(JobOutcome::List)
            .map_err(|e| format!("invalid list result: {e}")),
        JobRequest::Outdated => serde_json::from_value::<Vec<OutdatedEntry>>(val)
            .map(JobOutcome::Outdated)
            .map_err(|e| format!("invalid outdated result: {e}")),
        JobRequest::Doctor => serde_json::from_value::<DoctorReport>(val)
            .map(JobOutcome::Doctor)
            .map_err(|e| format!("invalid doctor result: {e}")),
        JobRequest::Services => serde_json::from_value::<Vec<ServiceStatusItem>>(val)
            .map(JobOutcome::Services)
            .map_err(|e| format!("invalid service status result: {e}")),
        JobRequest::BuildPlan { .. } => serde_json::from_value::<BuildPlan>(val)
            .map(JobOutcome::BuildPlan)
            .map_err(|e| format!("invalid build plan result: {e}")),
        JobRequest::CleanDryRun => serde_json::from_value::<CleanReport>(val)
            .map(JobOutcome::CleanDryRun)
            .map_err(|e| format!("invalid clean dry-run result: {e}")),
        JobRequest::Sync { .. } => serde_json::from_value::<SyncReport>(val)
            .map(JobOutcome::Sync)
            .map_err(|e| format!("invalid sync result: {e}")),
        JobRequest::PreviewUpdate { .. } => serde_json::from_value::<UpdatePlan>(val)
            .map(JobOutcome::UpdatePreview)
            .map_err(|e| format!("invalid update preview result: {e}")),
        JobRequest::UpdateDiff { .. } => serde_json::from_value::<UpdateDiff>(val)
            .map(JobOutcome::UpdateDiff)
            .map_err(|e| format!("invalid update diff result: {e}")),
        JobRequest::ApplyUpdate { .. } => serde_json::from_value::<UpdateReport>(val)
            .map(JobOutcome::Update)
            .map_err(|e| format!("invalid update result: {e}")),
        JobRequest::PreviewVersion { .. } => serde_json::from_value::<Box<VersionPlan>>(val)
            .map(JobOutcome::VersionPreview)
            .map_err(|e| format!("invalid version preview result: {e}")),
        JobRequest::ApplyVersion { .. } => serde_json::from_value::<UpdateReport>(val)
            .map(JobOutcome::Update)
            .map_err(|e| format!("invalid version apply result: {e}")),
        JobRequest::Build { .. } => serde_json::from_value::<BuildReport>(val)
            .map(JobOutcome::Build)
            .map_err(|e| format!("invalid build result: {e}")),
        JobRequest::SetEnabled { id, enabled } => serde_json::from_value::<SyncReport>(val)
            .map(|report| JobOutcome::FlagUpdated {
                id: id.clone(),
                action: if *enabled { "enable" } else { "disable" }.into(),
                report,
            })
            .map_err(|e| format!("invalid flag update result: {e}")),
        JobRequest::SetPin { id, pin } => serde_json::from_value::<SyncReport>(val)
            .map(|report| JobOutcome::FlagUpdated {
                id: id.clone(),
                action: if *pin { "pin" } else { "unpin" }.into(),
                report,
            })
            .map_err(|e| format!("invalid pin update result: {e}")),
        JobRequest::SetService { .. } => serde_json::from_value::<ServiceToggleReport>(val)
            .map(|_| JobOutcome::ServiceChanged)
            .map_err(|e| format!("invalid service toggle result: {e}")),
        JobRequest::Remove { ids } => serde_json::from_value::<SyncReport>(val)
            .map(|report| JobOutcome::Removed {
                ids: ids.clone(),
                report,
            })
            .map_err(|e| format!("invalid remove result: {e}")),
        JobRequest::PreviewAdd { .. } => serde_json::from_value::<AddPlan>(val)
            .map(|plan| JobOutcome::AddPreview(Box::new(plan)))
            .map_err(|e| format!("invalid add plan result: {e}")),
        JobRequest::Add { source, .. } => serde_json::from_value::<SyncReport>(val)
            .map(|report| JobOutcome::Added {
                source: source.clone(),
                report,
            })
            .map_err(|e| format!("invalid add result: {e}")),
        JobRequest::Clean { .. } => serde_json::from_value::<CleanReport>(val)
            .map(JobOutcome::Cleaned)
            .map_err(|e| format!("invalid clean result: {e}")),
        JobRequest::History => serde_json::from_value::<HistoryReport>(val)
            .map(JobOutcome::History)
            .map_err(|e| format!("invalid history result: {e}")),
        JobRequest::PreviewRestore { .. } => serde_json::from_value::<Box<RestorePlan>>(val)
            .map(JobOutcome::RestorePreview)
            .map_err(|e| format!("invalid restore preview result: {e}")),
        JobRequest::ApplyRestore { .. } => serde_json::from_value::<RestoreReport>(val)
            .map(JobOutcome::Restored)
            .map_err(|e| format!("invalid restore apply result: {e}")),
        JobRequest::Rollback => serde_json::from_value::<RollbackReport>(val)
            .map(JobOutcome::RolledBack)
            .map_err(|e| format!("invalid rollback result: {e}")),
    }
}

#[cfg(unix)]
fn terminate_process_group(pid: u32) -> bool {
    // SAFETY: sends SIGTERM to the process group we created with `process_group(0)`.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) == 0 }
}

#[cfg(not(unix))]
fn terminate_process_group(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn wait_until_exited_without_reap(pid: u32) -> std::io::Result<()> {
    loop {
        // SAFETY: zeroed siginfo_t is valid for waitid output; WEXITED|WNOWAIT waits
        // without reaping so the kernel cannot reuse `pid` before we unregister it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if ret == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn exit_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::state::AddChoice;
    use std::path::PathBuf;
    use std::sync::mpsc;

    fn sample_paths() -> RuntimePaths {
        RuntimePaths {
            config_path: PathBuf::from("/tmp/plugins.toml"),
            lockfile_path: PathBuf::from("/tmp/plugins.lock"),
            data_dir: PathBuf::from("/tmp/data"),
        }
    }

    fn as_strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn build_subcommand_args_covers_build_plan_set_service_and_separators() {
        let paths = sample_paths();
        let prefix = [
            "--config",
            "/tmp/plugins.toml",
            "--lockfile",
            "/tmp/plugins.lock",
            "--data-dir",
            "/tmp/data",
            "--json-events",
        ];

        let plan = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::BuildPlan {
                target_id: Some("beta".into()),
                force: true,
            },
        ));
        assert_eq!(&plan[..7], &prefix[..]);
        assert_eq!(&plan[7..], &["build", "--plan", "--force", "beta"]);

        let pin = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::SetPin {
                id: "beta".into(),
                pin: true,
            },
        ));
        assert_eq!(&pin[7..], &["pin", "beta"]);

        let svc_en = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::SetService {
                id: "watcher".into(),
                enabled: true,
            },
        ));
        assert_eq!(&svc_en[7..], &["service", "enable", "watcher"]);

        let svc_dis = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::SetService {
                id: "watcher".into(),
                enabled: false,
            },
        ));
        assert_eq!(&svc_dis[7..], &["service", "disable", "watcher"]);

        let add = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::Add {
                source: "-leading-dash".into(),
                version: None,
                choice: AddChoice {
                    adapter: Some("lua-file".into()),
                    entry: Some("init.lua".into()),
                    ..AddChoice::default()
                },
                plan_hash: "sha256:addplan".into(),
            },
        ));
        assert_eq!(
            &add[7..],
            &[
                "add",
                "--yes",
                "--expect-plan",
                "sha256:addplan",
                "--adapter",
                "lua-file",
                "--entry",
                "init.lua",
                "--",
                "-leading-dash"
            ]
        );
        let plan = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::PreviewAdd {
                source: "github:example/added".into(),
                version: Some("^1.0".into()),
                choice: AddChoice::default(),
            },
        ));
        assert_eq!(
            &plan[7..],
            &["add", "--plan", "--version", "^1.0", "--", "github:example/added"]
        );

        let preview = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::PreviewVersion {
                id: "beta".into(),
                target: VersionTarget::Version("^2.0".into()),
            },
        ));
        assert_eq!(
            &preview[7..],
            &["version-preview", "beta", "--version", "^2.0"]
        );

        let branch = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::PreviewVersion {
                id: "beta".into(),
                target: VersionTarget::Branch("feature/x".into()),
            },
        ));
        assert_eq!(
            &branch[7..],
            &["version-preview", "beta", "--branch", "feature/x"]
        );

        let dashed = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::PreviewVersion {
                id: "-odd".into(),
                target: VersionTarget::Branch("main".into()),
            },
        ));
        assert_eq!(
            &dashed[7..],
            &["version-preview", "--branch", "main", "--", "-odd"]
        );

        let history = as_strings(build_subcommand_args(&paths, &JobRequest::History));
        assert_eq!(&history[7..], &["history"]);

        let restore_preview = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::PreviewRestore {
                history_id: 42,
                plugin_id: "alpha".into(),
            },
        ));
        assert_eq!(
            &restore_preview[7..],
            &["restore-preview", "--entry", "42", "alpha"]
        );

        let diff_args = as_strings(build_subcommand_args(
            &paths,
            &JobRequest::UpdateDiff {
                id: "alpha".into(),
                from: "a".repeat(40),
                to: "b".repeat(40),
            },
        ));
        assert_eq!(
            &diff_args[7..],
            &["update-diff", "--from", &"a".repeat(40), "--to", &"b".repeat(40), "alpha"]
        );
    }

    #[test]
    fn late_cancel_click_does_not_erase_completed_query_and_sigterm_reports_cancelled() {
        let (tx, _rx) = mpsc::sync_channel(8);

        // Completed normally (exit 0) even if cancel_signalled raced late -> keeps Ok(List)
        let ok_line = "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":[]}\n";
        let state = read_ndjson_stream(ok_line.as_bytes(), 1, &tx);
        let outcome = finalize_outcome(state, &JobRequest::List, Some(0), None, true, "");
        assert!(matches!(outcome, Ok(JobOutcome::List(items)) if items.is_empty()));

        // External SIGTERM without dispatcher cancel signal -> Unknown, not Cancelled
        #[cfg(unix)]
        {
            let state = read_ndjson_stream(
                "{\"v\":1,\"event\":\"started\",\"operation\":\"outdated\"}\n".as_bytes(),
                2,
                &tx,
            );
            let res = finalize_outcome(
                state,
                &JobRequest::Outdated,
                None,
                Some(libc::SIGTERM),
                false,
                "",
            );
            assert!(matches!(res, Err(JobFailure::Unknown(_))));

            // Successful dispatcher SIGTERM -> Cancelled
            let state = read_ndjson_stream(
                "{\"v\":1,\"event\":\"started\",\"operation\":\"outdated\"}\n".as_bytes(),
                3,
                &tx,
            );
            let res = finalize_outcome(
                state,
                &JobRequest::Outdated,
                None,
                Some(libc::SIGTERM),
                true,
                "",
            );
            assert_eq!(res.unwrap_err(), JobFailure::Cancelled);
        }
    }

    #[test]
    fn send_nonblocking_does_not_block_when_bounded_channel_is_full() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(JobEvent::Finished {
            job_id: 1,
            result: Err(JobFailure::Cancelled),
        })
        .unwrap();

        // Channel is now full; send_nonblocking must return immediately and deliver once drained.
        send_nonblocking(
            &tx,
            JobEvent::Finished {
                job_id: 2,
                result: Err(JobFailure::Command {
                    message: "spawn failed".into(),
                    rollback: None,
                    post_commit: false,
                }),
            },
        );

        let first = rx.recv().unwrap();
        let second = rx.recv().unwrap();
        assert!(matches!(first, JobEvent::Finished { job_id: 1, .. }));
        assert!(matches!(
            second,
            JobEvent::Finished {
                job_id: 2,
                result: Err(JobFailure::Command { .. })
            }
        ));
    }

    #[test]
    fn ndjson_validation_rejects_bad_version_eof_duplicate_terminal_and_exit_mismatch() {
        let (tx, _rx) = mpsc::sync_channel(8);

        // Wrong version -> Unknown
        let state = read_ndjson_stream(
            "{\"v\":2,\"event\":\"finished\",\"ok\":true,\"result\":[]}\n".as_bytes(),
            1,
            &tx,
        );
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(0), ""),
            Err(JobFailure::Unknown(_))
        ));

        // EOF without finished (even with exit 0) -> Unknown, never null-success
        let state = read_ndjson_stream(
            "{\"v\":1,\"event\":\"started\",\"operation\":\"list\"}\n".as_bytes(),
            1,
            &tx,
        );
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(0), ""),
            Err(JobFailure::Unknown(_))
        ));

        // Missing trailing newline -> Unknown
        let state = read_ndjson_stream(
            r#"{"v":1,"event":"finished","ok":true,"result":[]}"#.as_bytes(),
            1,
            &tx,
        );
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(0), ""),
            Err(JobFailure::Unknown(_))
        ));

        // Duplicate terminal event -> Unknown
        let dup = concat!(
            "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":[]}\n",
            "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":[]}\n"
        );
        let state = read_ndjson_stream(dup.as_bytes(), 1, &tx);
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(0), ""),
            Err(JobFailure::Unknown(_))
        ));

        // ok=true but nonzero exit -> Unknown
        let ok_line = "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":[]}\n";
        let state = read_ndjson_stream(ok_line.as_bytes(), 1, &tx);
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(1), ""),
            Err(JobFailure::Unknown(_))
        ));

        // ok=false error.exit_code disagrees with exit status -> Unknown
        let err_line = "{\"v\":1,\"event\":\"finished\",\"ok\":false,\"error\":{\"code\":\"config\",\"message\":\"bad\",\"exit_code\":3}}\n";
        let state = read_ndjson_stream(err_line.as_bytes(), 1, &tx);
        assert!(matches!(
            state.resolve(&JobRequest::List, Some(1), ""),
            Err(JobFailure::Unknown(_))
        ));

        // ok=true with null result -> Unknown (no null-success fallback)
        let null_line = "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":null}\n";
        let state = read_ndjson_stream(null_line.as_bytes(), 1, &tx);
        assert!(matches!(
            state.resolve(&JobRequest::Sync { locked: false }, Some(0), ""),
            Err(JobFailure::Unknown(_))
        ));
    }

    #[test]
    fn doctor_failure_retains_structured_report_and_command_errors_preserve_rollback_and_post_commit(
    ) {
        let (tx, _rx) = mpsc::sync_channel(8);

        // Doctor exit 3 with structured report returns Ok(JobOutcome::Doctor(report))
        let doctor_line = concat!(
            "{\"v\":1,\"event\":\"finished\",\"ok\":false,",
            "\"result\":{\"config_exists\":false,\"lockfile_exists\":false,",
            "\"git_available\":true,\"rex_available\":true,\"rex_api_revision\":69,",
            "\"missing_bins\":[\"node\"],\"issues\":[\"missing config\"]},",
            "\"error\":{\"code\":\"doctor_failed\",\"message\":\"doctor found issues\",\"exit_code\":3}}\n"
        );
        let state = read_ndjson_stream(doctor_line.as_bytes(), 1, &tx);
        match state.resolve(&JobRequest::Doctor, Some(3), "") {
            Ok(JobOutcome::Doctor(report)) => {
                assert!(!report.config_exists);
                assert_eq!(report.missing_bins, vec!["node"]);
                assert_eq!(report.issues, vec!["missing config"]);
            }
            other => panic!("expected Ok(JobOutcome::Doctor), got {other:?}"),
        }

        // Rollback restored
        let rb_line = concat!(
            "{\"v\":1,\"event\":\"finished\",\"ok\":false,",
            "\"error\":{\"code\":\"git\",\"message\":\"fetch failed\",\"exit_code\":1},",
            "\"rollback\":{\"status\":\"restored\",\"files_restored\":[],\"checkouts_restored\":[],\"errors\":[]},",
            "\"post_commit\":null}\n"
        );
        let state = read_ndjson_stream(rb_line.as_bytes(), 2, &tx);
        assert_eq!(
            state
                .resolve(&JobRequest::Sync { locked: false }, Some(1), "")
                .unwrap_err(),
            JobFailure::Command {
                message: "git  fetch failed".into(),
                rollback: Some("restored".into()),
                post_commit: false,
            }
        );

        // Rollback not_needed becomes None; post_commit object sets post_commit=true
        let pc_line = concat!(
            "{\"v\":1,\"event\":\"finished\",\"ok\":false,",
            "\"error\":{\"code\":\"post_commit\",\"message\":\"cleanup failed\",\"exit_code\":1},",
            "\"rollback\":{\"status\":\"not_needed\"},",
            "\"post_commit\":{\"operation\":\"service_cleanup\",\"failures\":[]}}\n"
        );
        let state = read_ndjson_stream(pc_line.as_bytes(), 3, &tx);
        assert_eq!(
            state
                .resolve(
                    &JobRequest::Remove {
                        ids: vec!["a".into()]
                    },
                    Some(1),
                    ""
                )
                .unwrap_err(),
            JobFailure::Command {
                message: "post_commit  cleanup failed".into(),
                rollback: None,
                post_commit: true,
            }
        );
    }

    #[test]
    fn progress_events_stream_and_set_service_decodes_toggle_report() {
        let (tx, rx) = mpsc::sync_channel(8);
        let stream = concat!(
            "{\"v\":1,\"event\":\"started\",\"operation\":\"service\"}\n",
            "{\"v\":1,\"event\":\"stage_start\",\"id\":\"svc\",\"stage\":\"enable\"}\n",
            "{\"v\":1,\"event\":\"output_line\",\"id\":\"svc\",\"stream\":\"stderr\",\"line\":\"warn\"}\n",
            "{\"v\":1,\"event\":\"stage_done\",\"id\":\"svc\",\"stage\":\"enable\",\"detail\":\"ok\"}\n",
            "{\"v\":1,\"event\":\"finished\",\"ok\":true,\"result\":",
            "{\"id\":\"svc\",\"unit_path\":\"/tmp/svc.plist\",\"enabled\":true,\"removed_existing\":false}}\n"
        );
        let state = read_ndjson_stream(stream.as_bytes(), 7, &tx);
        let outcome = state
            .resolve(
                &JobRequest::SetService {
                    id: "svc".into(),
                    enabled: true,
                },
                Some(0),
                "",
            )
            .unwrap();
        assert!(matches!(outcome, JobOutcome::ServiceChanged));

        let events: Vec<JobEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            JobEvent::Progress {
                job_id: 7,
                event: ProgressEvent::StageStart { id, stage }
            } if id == "svc" && stage == "enable"
        ));
        assert!(matches!(
            &events[1],
            JobEvent::Progress {
                job_id: 7,
                event: ProgressEvent::OutputLine { id, stream, line }
            } if id == "svc" && stream == "stderr" && line == "warn"
        ));
        assert!(matches!(
            &events[2],
            JobEvent::Progress {
                job_id: 7,
                event: ProgressEvent::StageDone { id, stage, detail }
            } if id == "svc" && stage == "enable" && detail == "ok"
        ));
    }
}
