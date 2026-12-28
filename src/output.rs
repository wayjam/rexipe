use rexipe::commands::DoctorReport;
use rexipe::error::RexipeError;
use rexipe::progress::{ProgressEvent, ProgressSink};
use serde::Serialize;
use serde_json::json;
use std::io::{self, Write};

pub enum Output {
    Human,
    Json,
    Events,
}

#[derive(Serialize)]
struct Record<T> {
    v: u8,
    #[serde(flatten)]
    body: T,
}

fn record(body: impl Serialize) {
    let mut out = io::stdout().lock();
    // A disconnected reader must not unwind a running transaction.
    let result = serde_json::to_writer(&mut out, &Record { v: 1, body })
        .map_err(io::Error::from)
        .and_then(|_| out.write_all(b"\n"))
        .and_then(|_| out.flush());
    if let Err(err) = result {
        if err.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("writing event: {err}");
        }
    }
}

impl Output {
    pub fn new(json: bool, events: bool, operation: &str) -> Self {
        if events {
            record(json!({"event":"started", "operation":operation}));
            Self::Events
        } else if json {
            Self::Json
        } else {
            Self::Human
        }
    }

    pub fn human(&self, result: &impl Serialize) -> bool {
        match self {
            Self::Human => return true,
            Self::Json => println!("{}", serde_json::to_string_pretty(result).unwrap()),
            Self::Events => record(json!({"event":"finished", "ok":true, "result":result})),
        }
        false
    }

    pub fn doctor_failed(&self, result: &DoctorReport) {
        record(json!({"event":"finished", "ok":false, "result":result,
            "error":{"code":"doctor_failed", "message":"doctor found issues", "exit_code":3}}));
    }

    pub fn failure(&self, err: &RexipeError) {
        if !matches!(self, Self::Events) {
            eprintln!("error: {err}");
            return;
        }
        record(json!({"event":"finished", "ok":false,
            "error":{"code":error_code(err), "message":err.to_string(), "exit_code":err.exit_code()},
            "rollback":err.rollback_outcome(), "post_commit":err.post_commit_failure()}));
    }
}

fn error_code(err: &RexipeError) -> &'static str {
    match err {
        RexipeError::Config(_) => "config",
        RexipeError::Drift(_) => "drift",
        RexipeError::Source(_) => "source",
        RexipeError::Deps(_) => "dependencies",
        RexipeError::Adapter(_) => "adapter",
        RexipeError::Git(rexipe::git::GitError::Cancelled { .. }) => "git_cancelled",
        RexipeError::Git(_) => "git",
        RexipeError::Io { .. } => "io",
        RexipeError::Runtime(_) => "runtime",
        RexipeError::PlanChanged { .. } => "plan_changed",
        RexipeError::RolledBack(e) => error_code(&e.cause),
        RexipeError::PostCommit(_) => "post_commit",
    }
}

impl ProgressSink for Output {
    fn emit(&mut self, event: ProgressEvent) {
        if matches!(self, Self::Events) {
            record(event);
        }
    }
}
