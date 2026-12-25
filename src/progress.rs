use serde::Serialize;

/// Structured progress events emitted by long-running operations so both CLI
/// output and future Rex Block UIs can consume live status updates uniformly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProgressEvent {
    StageStart {
        id: String,
        stage: String,
    },
    StageDone {
        id: String,
        detail: String,
    },
    OutputLine {
        id: String,
        stream: String,
        line: String,
    },
    Summary {
        ok: bool,
        message: String,
    },
}

pub trait ProgressSink {
    fn emit(&mut self, event: ProgressEvent);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSink;

impl ProgressSink for NoopSink {
    fn emit(&mut self, _event: ProgressEvent) {}
}
