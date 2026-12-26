use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProgressEvent {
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
}

pub trait ProgressSink {
    fn emit(&mut self, event: ProgressEvent);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSink;

impl ProgressSink for NoopSink {
    fn emit(&mut self, _event: ProgressEvent) {}
}
