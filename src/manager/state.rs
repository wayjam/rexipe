use crate::commands::{
    BuildPlan, BuildReport, CleanReport, DaemonOwner, DaemonState, DoctorReport, HistoryReport,
    OutdatedEntry, PluginListItem, RestorePlan, RestoreReport, RollbackReport, ServiceStatusItem,
    SyncReport, UpdateDiff, UpdatePlan, UpdateReport, VersionPlan,
};
use crate::manager::inspection::{
    current_unix_timestamp, RuntimeObservability, UpdateCheckRecord, UpdateCheckState,
};
use crate::manager::runtime::{LoadState, RuntimeInfo, ServerMeta, Snapshot};
use crate::manager::view::{
    display_width, pad_cells, parse_ansi_spans, truncate_cells, wrap_spans, wrap_text, EmptyState,
    KeyHint, KvItem, LogLine, Node, SplitFocus, StyledSpan, TableRow, Tone,
};
use crate::model::history::{HistoryEntry, HistoryOutcome, HistoryPluginChange};
use crate::progress::ProgressEvent;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

const MAX_LOG_ENTRIES: usize = 500;
const MAX_LOG_BYTES: usize = 2048;
const MAX_PATCH_WRAPPED_ROWS: usize = 8192;
const MAX_PATCH_CACHE_ENTRIES: usize = 4;
const WIDE_THRESHOLD: u16 = 100;
const MAX_INPUT_BYTES: usize = 4096;

const ACTIONS: &[(&str, &str)] = &[
    ("s", "Sync config"),
    ("o", "Check updates"),
    ("U", "Update all"),
    ("e", "Enable / Disable"),
    ("u", "Update plugin"),
    ("t", "Change version target"),
    ("b", "Review build"),
    ("p", "Pin / Unpin"),
    ("x", "Remove"),
    ("a", "Add plugin"),
    ("w", "Review pending builds"),
    ("B", "Review all builds"),
    ("d", "Run Doctor"),
    ("v", "View services"),
    ("E", "Enable service"),
    ("D", "Disable service"),
    ("C", "Review cleanup"),
    ("H", "History"),
    ("R", "Rollback"),
    ("r", "Refresh"),
    ("l", "Activity"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u16,
    pub height: u16,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 120,
            height: 36,
        }
    }
}

impl Viewport {
    pub fn is_wide(self) -> bool {
        self.width >= WIDE_THRESHOLD
    }

    pub fn body_height(self) -> usize {
        self.height.saturating_sub(3) as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default)]
    pub filter: FilterKind,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub selected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_review: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterKind {
    #[default]
    All,
    NeedsBuild,
    Disabled,
    Pinned,
    Missing,
    Outdated,
}

impl FilterKind {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::NeedsBuild,
            Self::NeedsBuild => Self::Disabled,
            Self::Disabled => Self::Pinned,
            Self::Pinned => Self::Missing,
            Self::Missing => Self::Outdated,
            Self::Outdated => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Outdated => "Outdated",
            Self::NeedsBuild => "Needs build",
            Self::Disabled => "Disabled",
            Self::Pinned => "Pinned",
            Self::Missing => "Missing",
        }
    }
}

pub type JobId = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionTarget {
    Version(String),
    Branch(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddAlternative {
    pub adapter: String,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddPlan {
    pub id: String,
    pub source: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub init: Option<String>,
    pub selection: String,
    pub requires_confirmation: bool,
    #[serde(default)]
    pub alternatives: Vec<AddAlternative>,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub plan_hash: String,
}

impl AddPlan {
    pub fn can_apply(&self) -> bool {
        !self.plan_hash.is_empty()
            && matches!(
                self.selection.as_str(),
                "explicit" | "builtin" | "discovered"
            )
            && (self.adapter.is_some() || self.recipe.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRequest {
    List,
    Outdated,
    Doctor,
    Services,
    BuildPlan {
        target_id: Option<String>,
        force: bool,
    },
    CleanDryRun,
    History,
    PreviewRestore {
        history_id: u64,
        plugin_id: String,
    },
    ApplyRestore {
        plan: Box<RestorePlan>,
    },
    Sync {
        locked: bool,
    },
    PreviewUpdate {
        ids: Vec<String>,
    },
    UpdateDiff {
        id: String,
        from: String,
        to: String,
    },
    ApplyUpdate {
        ids: Vec<String>,
        plan_hash: String,
    },
    PreviewVersion {
        id: String,
        target: VersionTarget,
    },
    ApplyVersion {
        plan: Box<VersionPlan>,
    },
    Build {
        target_id: Option<String>,
        force: bool,
        plan_hash: String,
    },
    SetEnabled {
        id: String,
        enabled: bool,
    },
    SetPin {
        id: String,
        pin: bool,
    },
    SetService {
        id: String,
        enabled: bool,
    },
    Remove {
        ids: Vec<String>,
    },
    PreviewAdd {
        source: String,
        version: Option<String>,
        choice: AddChoice,
    },
    Add {
        source: String,
        version: Option<String>,
        choice: AddChoice,
        plan_hash: String,
    },
    Clean {
        expected_dirs: Vec<PathBuf>,
    },
    Rollback,
}

impl JobRequest {
    pub fn is_write(&self) -> bool {
        !matches!(
            self,
            Self::List
                | Self::Outdated
                | Self::Doctor
                | Self::Services
                | Self::BuildPlan { .. }
                | Self::CleanDryRun
                | Self::History
                | Self::PreviewUpdate { .. }
                | Self::UpdateDiff { .. }
                | Self::PreviewVersion { .. }
                | Self::PreviewRestore { .. }
                | Self::PreviewAdd { .. }
        )
    }

    pub fn label(&self) -> String {
        match self {
            Self::List => "refresh".into(),
            Self::Outdated => "outdated".into(),
            Self::Doctor => "doctor".into(),
            Self::Services => "services".into(),
            Self::BuildPlan { .. } => "build plan".into(),
            Self::CleanDryRun => "clean plan".into(),
            Self::History => "history".into(),
            Self::PreviewRestore {
                history_id,
                plugin_id,
            } => format!("restore preview {plugin_id} (#{history_id})"),
            Self::ApplyRestore { plan } => {
                format!("restore {} (#{})", plan.plugin_id, plan.history_id)
            }
            Self::Sync { .. } => "sync".into(),
            Self::PreviewUpdate { .. } => "update preview".into(),
            Self::UpdateDiff { id, .. } => format!("update diff {id}"),
            Self::ApplyUpdate { .. } => "update".into(),
            Self::PreviewVersion { id, target } => match target {
                VersionTarget::Version(version) => {
                    format!("version preview {id} at {version}")
                }
                VersionTarget::Branch(branch) => {
                    format!("version preview {id} at branch {branch}")
                }
            },
            Self::ApplyVersion { plan } => format!("change {} to {}", plan.id, plan.new_target),
            Self::Build {
                target_id: Some(id),
                ..
            } => format!("build {id}"),
            Self::Build {
                target_id: None, ..
            } => "build".into(),
            Self::SetEnabled { id, enabled: true } => format!("enable {id}"),
            Self::SetEnabled { id, enabled: false } => format!("disable {id}"),
            Self::SetPin { id, pin: true } => format!("pin {id}"),
            Self::SetPin { id, pin: false } => format!("unpin {id}"),
            Self::SetService { id, enabled } => format!(
                "{} service {id}",
                if *enabled { "enable" } else { "disable" }
            ),
            Self::Remove { ids } => format!("remove {}", ids.join(" ")),
            Self::PreviewAdd { source, .. } => format!("add plan {source}"),
            Self::Add { source, .. } => format!("add {source}"),
            Self::Clean { .. } => "clean".into(),
            Self::Rollback => "rollback".into(),
        }
    }

    pub fn display_command(&self) -> String {
        match self {
            Self::List => "rexipe list".into(),
            Self::Outdated => "rexipe outdated".into(),
            Self::Doctor => "rexipe doctor".into(),
            Self::Services => "rexipe service status".into(),
            Self::BuildPlan {
                target_id: Some(id),
                ..
            } => format!("rexipe build {id} --plan"),
            Self::BuildPlan {
                target_id: None, ..
            } => "rexipe build --plan".into(),
            Self::CleanDryRun => "rexipe clean --dry-run".into(),
            Self::History => "rexipe history".into(),
            Self::PreviewRestore {
                history_id,
                plugin_id,
            } => format!("rexipe restore-preview --entry {history_id} {plugin_id}"),
            Self::ApplyRestore { plan } => {
                format!(
                    "rexipe restore-apply --plan <{}#{}>",
                    plan.plugin_id, plan.history_id
                )
            }
            Self::Sync { locked: true } => "rexipe sync --locked".into(),
            Self::Sync { locked: false } => "rexipe sync".into(),
            Self::PreviewUpdate { ids } if ids.is_empty() => "rexipe update-preview".into(),
            Self::PreviewUpdate { ids } => format!("rexipe update-preview {}", ids.join(" ")),
            Self::UpdateDiff { id, from, to } => {
                format!("rexipe update-diff {id} --from {} --to {}", short_rev(from), short_rev(to))
            }
            Self::ApplyUpdate { ids, plan_hash } if ids.is_empty() => {
                format!("rexipe update-apply --expect-plan {plan_hash}")
            }
            Self::ApplyUpdate { ids, plan_hash } => {
                format!("rexipe update-apply --expect-plan {plan_hash} {}", ids.join(" "))
            }
            Self::PreviewVersion { id, target } => match target {
                VersionTarget::Version(version) => {
                    format!("rexipe version-preview {id} --version {version}")
                }
                VersionTarget::Branch(branch) => {
                    format!("rexipe version-preview {id} --branch {branch}")
                }
            },
            Self::ApplyVersion { plan } => {
                format!("rexipe version-apply --plan <{}>", plan.id)
            }
            Self::Build {
                target_id: Some(id),
                ..
            } => format!("rexipe build {id} --yes"),
            Self::Build {
                target_id: None, ..
            } => "rexipe build --yes".into(),
            Self::SetEnabled { id, enabled: true } => format!("rexipe enable {id}"),
            Self::SetEnabled { id, enabled: false } => format!("rexipe disable {id}"),
            Self::SetPin { id, pin: true } => format!("rexipe pin {id}"),
            Self::SetPin { id, pin: false } => format!("rexipe unpin {id}"),
            Self::SetService { id, enabled } => format!(
                "rexipe service {} {id}",
                if *enabled { "enable" } else { "disable" }
            ),
            Self::Remove { ids } => format!("rexipe remove {}", ids.join(" ")),
            Self::PreviewAdd { source, .. } => format!("rexipe add {source} --plan"),
            Self::Add { source, plan_hash, .. } => {
                format!("rexipe add {source} --yes --expect-plan {plan_hash}")
            }
            Self::Clean { .. } => "rexipe clean".into(),
            Self::Rollback => "rexipe rollback".into(),
        }
    }
}

#[derive(Debug)]
pub enum JobOutcome {
    List(Vec<PluginListItem>),
    Outdated(Vec<OutdatedEntry>),
    Doctor(DoctorReport),
    Services(Vec<ServiceStatusItem>),
    BuildPlan(BuildPlan),
    CleanDryRun(CleanReport),
    UpdatePreview(UpdatePlan),
    UpdateDiff(UpdateDiff),
    History(HistoryReport),
    VersionPreview(Box<VersionPlan>),
    RestorePreview(Box<RestorePlan>),
    Restored(RestoreReport),
    Sync(SyncReport),
    Update(UpdateReport),
    Build(BuildReport),
    FlagUpdated {
        id: String,
        action: String,
        report: SyncReport,
    },
    Removed {
        ids: Vec<String>,
        report: SyncReport,
    },
    AddPreview(Box<AddPlan>),
    Added {
        source: String,
        report: SyncReport,
    },
    Cleaned(CleanReport),
    RolledBack(RollbackReport),
    ServiceChanged,
}

#[derive(Debug, PartialEq, Eq)]
pub enum JobFailure {
    Cancelled,
    Command {
        message: String,
        rollback: Option<String>,
        post_commit: bool,
    },
    Unknown(String),
}

impl JobFailure {
    fn message(&self) -> String {
        match self {
            Self::Cancelled => "Cancelled".into(),
            Self::Command {
                message,
                rollback,
                post_commit,
            } => {
                if *post_commit {
                    format!("Committed, cleanup failed: {message}")
                } else if let Some(status) = rollback {
                    format!("{message} (rollback: {status})")
                } else {
                    message.clone()
                }
            }
            Self::Unknown(message) => format!("Result unknown: {message}"),
        }
    }
}

#[derive(Debug)]
pub enum JobEvent {
    Runtime(JobId, Snapshot),
    Progress {
        job_id: JobId,
        event: ProgressEvent,
    },
    Finished {
        job_id: JobId,
        result: Result<JobOutcome, JobFailure>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    ReadRuntime(JobId),
    StartQuery(JobId, JobRequest),
    StartWrite(JobId, JobRequest),
    CancelQuery(JobId),
    PersistState(PersistedState),
    PersistUpdateCheck(UpdateCheckRecord),
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPhase {
    job_id: JobId,
    pub stage: String,
    pub detail: Option<String>,
    pub failed: bool,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct RunningJob {
    pub id: JobId,
    pub request: JobRequest,
    pub stage_hint: Option<String>,
    pub cancelling: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    Search,
    AddPlugin,
    VersionTarget(String),
}

#[derive(Debug, Clone)]
pub struct PromptState {
    pub kind: PromptKind,
    pub title: String,
    pub label: String,
    pub value: String,
    pub placeholder: String,
    pub help: String,
    previous_selection: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffCandidate {
    pub id: String,
    pub from: String,
    pub to: String,
    pub resolved_version: String,
    pub non_fast_forward: bool,
}

#[derive(Debug, Clone)]
pub enum PatchLoadState {
    Loading,
    Loaded(UpdateDiff),
    Error(String),
}

type PatchCacheKey = (String, String, String);

#[derive(Debug, Clone)]
pub struct PatchDiffState {
    confirm: ConfirmState,
    previous_status: (String, Tone),
    selected: usize,
    scroll: usize,
    cache: VecDeque<(PatchCacheKey, UpdateDiff)>,
    current: PatchLoadState,
    wrapped_width: usize,
    wrapped_rows: Vec<LogLine>,
    state_label: &'static str,
    resized: bool,
}

impl PatchDiffState {
    fn candidates(&self) -> &[DiffCandidate] {
        &self.confirm.diff_candidates
    }

    fn selected_candidate(&self) -> &DiffCandidate {
        &self.confirm.diff_candidates[self.selected]
    }

    fn cached_diff(&mut self, key: &PatchCacheKey) -> Option<UpdateDiff> {
        let pos = self.cache.iter().position(|(k, _)| k == key)?;
        let entry = self.cache.remove(pos)?;
        let diff = entry.1.clone();
        self.cache.push_back(entry);
        Some(diff)
    }

    fn insert_cache(&mut self, key: PatchCacheKey, diff: UpdateDiff) {
        if let Some(pos) = self.cache.iter().position(|(k, _)| k == &key) {
            self.cache.remove(pos);
        }
        if self.cache.len() >= MAX_PATCH_CACHE_ENTRIES {
            self.cache.pop_front();
        }
        self.cache.push_back((key, diff));
    }

    fn rebuild_rows(&mut self, width: usize) {
        let cand = &self.confirm.diff_candidates[self.selected];
        let (rows, label) = build_patch_rows(cand, &self.current, width);
        self.wrapped_width = width;
        self.wrapped_rows = rows;
        self.state_label = label;
    }
}

#[derive(Debug, Clone)]
pub struct ConfirmState {
    title: String,
    content: Vec<String>,
    rows: Vec<String>,
    scroll: usize,
    reached: usize,
    request: JobRequest,
    diff_candidates: Vec<DiffCandidate>,
}

impl ConfirmState {
    fn expose(&mut self, height: usize) {
        if self.scroll <= self.reached {
            self.reached = self
                .reached
                .max((self.scroll + height).min(self.rows.len()));
        }
    }

    fn reviewed(&self, height: usize) -> bool {
        height > 0 && self.reached == self.rows.len() && self.scroll + height >= self.rows.len()
    }
}

#[derive(Debug, Clone)]
pub enum ViewMode {
    List,
    Details {
        scroll: usize,
    },
    Actions {
        selected: usize,
        details: Option<usize>,
    },
    Help {
        scroll: usize,
    },
    Log,
    Doctor {
        scroll: usize,
    },
    Services {
        scroll: usize,
    },
    History {
        selected: usize,
        details_scroll: Option<usize>,
    },
    HistoryDetails {
        selected: usize,
        scroll: usize,
    },
    Prompt(PromptState),
    AddChoice {
        plan: Box<AddPlan>,
        version: Option<String>,
        selected: usize,
    },
    Confirm(ConfirmState),
    PatchDiff(Box<PatchDiffState>),
}

#[derive(Debug, Clone)]
struct LogEntry {
    spans: Vec<StyledSpan>,
    rows: Vec<LogLine>,
}

#[derive(Debug, Clone)]
pub struct LogBuffer {
    pub title: String,
    entries: VecDeque<LogEntry>,
    width: usize,
    rows: usize,
    pub follow: bool,
    pub scroll: usize,
    pub paused_new: usize,
    pub dropped: usize,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self {
            title: "Activity".into(),
            entries: VecDeque::new(),
            width: 118,
            rows: 0,
            follow: true,
            scroll: 0,
            paused_new: 0,
            dropped: 0,
        }
    }
}

impl LogBuffer {
    pub fn push(&mut self, stream: &str, text: &str, tone: Tone) {
        self.push_line(stream, None, text, tone);
    }

    fn push_line(&mut self, stream: &str, id: Option<&str>, text: &str, tone: Tone) {
        if self.entries.len() == MAX_LOG_ENTRIES {
            let dropped = self.entries.pop_front().unwrap().rows.len();
            self.rows -= dropped;
            self.dropped += 1;
            self.scroll = self.scroll.saturating_sub(dropped);
        }
        let prefix = id.map_or_else(|| format!("{stream}  "), |id| format!("{id}  {stream}  "));
        let mut spans = vec![StyledSpan::styled(
            prefix,
            if stream == "stderr" {
                Tone::Warn
            } else {
                Tone::Muted
            },
        )];
        let end = text.floor_char_boundary(MAX_LOG_BYTES.min(text.len()));
        spans.extend(parse_ansi_spans(&text[..end], tone));
        if end < text.len() {
            spans.push(StyledSpan::styled(" [truncated]", Tone::Muted));
        }
        let rows = wrap_spans(&spans, self.width);
        self.rows += rows.len();
        self.entries.push_back(LogEntry { spans, rows });
        if !self.follow {
            self.paused_new += 1;
        }
    }

    fn reflow(&mut self, width: usize) {
        if self.width == width {
            return;
        }
        self.width = width;
        let mut before = 0;
        let mut anchor = None;
        self.rows = 0;
        for entry in &mut self.entries {
            let count = entry.rows.len();
            entry.rows = wrap_spans(&entry.spans, width);
            if anchor.is_none() && self.scroll < before + count {
                anchor = Some(self.rows + (self.scroll - before).min(entry.rows.len() - 1));
            }
            before += count;
            self.rows += entry.rows.len();
        }
        self.scroll = anchor.unwrap_or(0);
    }

    pub fn clear_for(&mut self, title: impl Into<String>) {
        self.title = title.into();
        self.entries.clear();
        self.rows = 0;
        self.follow = true;
        self.scroll = 0;
        self.paused_new = 0;
        self.dropped = 0;
    }

    pub fn max_scroll(&self, view_rows: usize) -> usize {
        self.rows.saturating_sub(view_rows.max(1))
    }

    pub fn scroll_up(&mut self, amount: usize, view_rows: usize) {
        if self.follow {
            self.scroll = self.max_scroll(view_rows);
            self.follow = false;
        }
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub fn scroll_down(&mut self, amount: usize, view_rows: usize) {
        let max = self.max_scroll(view_rows);
        if self.follow {
            return;
        }
        self.scroll = (self.scroll + amount).min(max);
        if self.scroll >= max {
            self.follow = true;
            self.paused_new = 0;
        }
    }

    pub fn resume_follow(&mut self, view_rows: usize) {
        self.follow = true;
        self.paused_new = 0;
        self.scroll = self.max_scroll(view_rows);
    }
}

pub struct ManagerState {
    pub viewport: Viewport,
    pub config_readonly: bool,
    pub lockfile_readonly: bool,
    pub plugins: Vec<PluginListItem>,
    runtime: Snapshot,
    runtime_job: Option<JobId>,
    pub outdated: BTreeMap<String, OutdatedEntry>,
    pub update_check: UpdateCheckState,
    pub observability: BTreeMap<String, RuntimeObservability>,
    pub doctor: Option<DoctorReport>,
    pub services: Vec<ServiceStatusItem>,
    pub history: Option<HistoryReport>,
    pub filter: FilterKind,
    pub query: String,
    pub selected_id: Option<String>,
    pub marks: BTreeSet<String>,
    reported_pending: Option<Vec<String>>,
    build_review: Vec<String>,
    retry_build: Option<JobRequest>,
    pub mode: ViewMode,
    details_scroll: Option<usize>,
    pub status: String,
    pub status_tone: Tone,
    pub query_job: Option<RunningJob>,
    pub write_job: Option<RunningJob>,
    pub plugin_phases: BTreeMap<String, PluginPhase>,
    pub log: LogBuffer,
    pub dirty: bool,
    next_job_id: JobId,
}

impl ManagerState {
    pub fn new(config_readonly: bool, lockfile_readonly: bool) -> Self {
        Self {
            viewport: Viewport::default(),
            config_readonly,
            lockfile_readonly,
            plugins: Vec::new(),
            runtime: Snapshot::Unknown,
            runtime_job: None,
            outdated: BTreeMap::new(),
            update_check: UpdateCheckState::Never,
            observability: BTreeMap::new(),
            doctor: None,
            services: Vec::new(),
            history: None,
            filter: FilterKind::All,
            query: String::new(),
            selected_id: None,
            marks: BTreeSet::new(),
            reported_pending: None,
            build_review: Vec::new(),
            retry_build: None,
            mode: ViewMode::List,
            details_scroll: None,
            status: "Loading...".into(),
            status_tone: Tone::Muted,
            query_job: None,
            write_job: None,
            plugin_phases: BTreeMap::new(),
            log: LogBuffer::default(),
            dirty: true,
            next_job_id: 1,
        }
    }

    pub fn init(&mut self, viewport: Viewport, persisted: Option<PersistedState>) -> Vec<Effect> {
        self.viewport = viewport;
        self.log
            .reflow(viewport.width.saturating_sub(2).max(1) as usize);
        if let Some(p) = persisted {
            self.filter = p.filter;
            self.query = p.query;
            self.selected_id = p.selected;
            if let Some(ids) = p
                .build_review
                .filter(|ids| ids.len() <= MAX_INPUT_BYTES && !ids.bytes().any(|b| b.is_ascii_control()))
            {
                self.build_review = ids
                    .split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
        }
        self.dirty = true;
        self.start_query(JobRequest::List)
    }

    pub fn set_last_update_check(&mut self, record: UpdateCheckRecord) {
        if matches!(self.update_check, UpdateCheckState::Never) {
            self.update_check = UpdateCheckState::Succeeded(record);
            self.dirty = true;
        }
    }

    pub fn set_observability(&mut self, entries: BTreeMap<String, RuntimeObservability>) {
        if self.observability != entries {
            self.observability = entries;
            self.dirty = true;
        }
    }

    pub fn persisted_state(&self) -> PersistedState {
        PersistedState {
            filter: self.filter,
            query: self.query.clone(),
            selected: self.selected_id.clone(),
            build_review: (!self.build_review.is_empty())
                .then(|| self.build_review.join(","))
                .filter(|ids| ids.len() <= MAX_INPUT_BYTES),
        }
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        let new_vp = Viewport { width, height };
        if self.viewport != new_vp {
            self.viewport = new_vp;
            self.log.reflow(width.saturating_sub(2).max(1) as usize);
            if !new_vp.is_wide() {
                self.details_scroll = None;
            }
            self.reflow_confirmation();
            self.dirty = true;
        }
    }

    pub fn visible_plugins(&self) -> Vec<&PluginListItem> {
        let q = self.search_query().trim().to_ascii_lowercase();
        self.plugins
            .iter()
            .filter(|item| {
                let filter_ok = match self.filter {
                    FilterKind::All => true,
                    FilterKind::Outdated => self
                        .outdated
                        .get(&item.id)
                        .is_some_and(|entry| entry.outdated),
                    FilterKind::NeedsBuild => item.needs_build,
                    FilterKind::Disabled => !item.enabled,
                    FilterKind::Pinned => item.pin,
                    FilterKind::Missing => !item.installed,
                };
                if !filter_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                item.id.to_ascii_lowercase().contains(&q)
                    || item.source.to_ascii_lowercase().contains(&q)
                    || item
                        .blocks
                        .iter()
                        .any(|b| b.to_ascii_lowercase().contains(&q))
            })
            .collect()
    }

    fn search_query(&self) -> &str {
        match &self.mode {
            ViewMode::Prompt(prompt) if prompt.kind == PromptKind::Search => &prompt.value,
            _ => &self.query,
        }
    }

    pub fn selected_plugin(&self) -> Option<&PluginListItem> {
        let visible = self.visible_plugins();
        if let Some(id) = &self.selected_id {
            if let Some(found) = visible.iter().find(|p| &p.id == id) {
                return Some(*found);
            }
        }
        visible.first().copied()
    }

    fn ensure_selection(&mut self) {
        if let Some(item) = self.selected_plugin() {
            if self.selected_id.as_deref() != Some(&item.id) {
                self.selected_id = Some(item.id.clone());
                self.details_scroll = None;
            }
        }
    }

    fn alloc_job_id(&mut self) -> JobId {
        let id = self.next_job_id;
        self.next_job_id += 1;
        id
    }

    fn start_query(&mut self, req: JobRequest) -> Vec<Effect> {
        let mut effects = Vec::new();
        if req == JobRequest::List {
            self.runtime = Snapshot::Unknown;
            if let Some(id) = self.runtime_job.take() {
                effects.push(Effect::CancelQuery(id));
            }
        }
        if let Some(prev) = self.query_job.take() {
            effects.push(Effect::CancelQuery(prev.id));
        }
        if !matches!(req, JobRequest::List) {
            self.plugin_phases.clear();
        }
        let job_id = self.alloc_job_id();
        self.log.push("cmd", &req.display_command(), Tone::Accent);
        self.query_job = Some(RunningJob {
            id: job_id,
            request: req.clone(),
            stage_hint: None,
            cancelling: false,
        });
        self.dirty = true;
        effects.push(Effect::StartQuery(job_id, req));
        effects
    }

    fn start_write(&mut self, req: JobRequest) -> Vec<Effect> {
        if self.write_job.is_some() {
            self.status = "A write operation is already running".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        self.plugin_phases.clear();
        let job_id = self.alloc_job_id();
        if matches!(req, JobRequest::Build { .. }) {
            self.retry_build = None;
            self.log.clear_for("Build log");
            self.mode = ViewMode::Log;
        }
        self.log.push("cmd", &req.display_command(), Tone::Accent);
        self.write_job = Some(RunningJob {
            id: job_id,
            request: req.clone(),
            stage_hint: None,
            cancelling: false,
        });
        self.dirty = true;
        vec![Effect::StartWrite(job_id, req)]
    }

    fn open_confirm(
        &mut self,
        title: impl Into<String>,
        warning: Option<String>,
        lines: Vec<String>,
        request: JobRequest,
    ) {
        self.open_confirm_with_diffs(title, warning, lines, request, Vec::new());
    }

    fn open_confirm_with_diffs(
        &mut self,
        title: impl Into<String>,
        warning: Option<String>,
        lines: Vec<String>,
        request: JobRequest,
        diff_candidates: Vec<DiffCandidate>,
    ) {
        let content = warning.into_iter().chain(lines).collect();
        self.mode = ViewMode::Confirm(ConfirmState {
            title: title.into(),
            content,
            rows: Vec::new(),
            scroll: 0,
            reached: 0,
            request,
            diff_candidates,
        });
        self.reflow_confirmation();
        self.dirty = true;
    }

    fn confirm_body_rows(&self) -> usize {
        if self.viewport.width < 20 || self.viewport.height < 6 {
            return 0;
        }
        self.viewport.body_height().saturating_sub(1)
    }

    fn reflow_confirmation(&mut self) {
        let height = self.confirm_body_rows();
        let width = self.viewport.width.saturating_sub(2).max(1) as usize;
        match &mut self.mode {
            ViewMode::Confirm(c) => {
                c.rows = c
                    .content
                    .iter()
                    .flat_map(|line| wrap_text(line, width))
                    .collect();
                c.scroll = 0;
                c.reached = 0;
                c.expose(height);
            }
            ViewMode::PatchDiff(patch) => {
                patch.resized = true;
                patch.confirm.rows = patch
                    .confirm
                    .content
                    .iter()
                    .flat_map(|line| wrap_text(line, width))
                    .collect();
                patch.confirm.scroll = 0;
                patch.confirm.reached = 0;
                patch.confirm.expose(height);
                patch.rebuild_rows(width);
                let body_rows = self.viewport.body_height().saturating_sub(1);
                patch.scroll = patch
                    .scroll
                    .min(patch.wrapped_rows.len().saturating_sub(body_rows));
            }
            _ => {}
        }
    }

    pub fn handle_call(&mut self, method: &str, args: &serde_json::Value) -> Vec<Effect> {
        match method {
            "refresh" => self.start_query(JobRequest::List),
            "outdated" => self.start_query(JobRequest::Outdated),
            "doctor" => self.start_query(JobRequest::Doctor),
            "services" => self.start_query(JobRequest::Services),
            "history" => self.start_query(JobRequest::History),
            "select" => {
                if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
                    self.selected_id = Some(id.to_string());
                    self.ensure_selection();
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                Vec::new()
            }
            "filter" => {
                if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                    self.query = q.to_string();
                    self.ensure_selection();
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                Vec::new()
            }
            "add" => {
                if let Some(reason) = self.action_unavailable("a", None) {
                    self.status = reason.into();
                    self.status_tone = Tone::Warn;
                    self.dirty = true;
                    return Vec::new();
                }
                let Some(source) = args.get("source").and_then(|v| v.as_str()) else {
                    return Vec::new();
                };
                self.start_query(JobRequest::PreviewAdd {
                    source: source.trim().to_string(),
                    version: None,
                    choice: AddChoice::default(),
                })
            }
            _ => Vec::new(),
        }
    }

    pub fn handle_scroll(&mut self, delta: i32) -> Vec<Effect> {
        if delta == 0 {
            return Vec::new();
        }
        let steps = delta.unsigned_abs() as usize;
        let history_len = self.history_row_count();
        let scroll_limit = match &self.mode {
            ViewMode::List if self.details_scroll.is_some() => {
                let width = self
                    .viewport
                    .width
                    .saturating_sub(self.viewport.width / 2 + 1);
                Some(self.render_details(0, width))
            }
            ViewMode::Details { .. } => Some(self.render_details(0, self.viewport.width)),
            ViewMode::Help { .. } => Some(self.render_help(0)),
            ViewMode::Doctor { .. } => Some(self.render_doctor(0)),
            ViewMode::Services { .. } => Some(self.render_services(0)),
            ViewMode::History {
                selected,
                details_scroll: Some(_),
            } => {
                let width = self
                    .viewport
                    .width
                    .saturating_sub(self.viewport.width / 2 + 1);
                Some(self.render_history_details(*selected, 0, width))
            }
            ViewMode::HistoryDetails { selected, .. } => {
                Some(self.render_history_details(*selected, 0, self.viewport.width))
            }
            _ => None,
        }
        .and_then(|node| match node {
            Node::KvList { total_rows, .. } => {
                Some(total_rows.saturating_sub(self.page_body_height().saturating_sub(1)))
            }
            _ => None,
        })
        .unwrap_or(0);
        match &mut self.mode {
            ViewMode::List if self.details_scroll.is_some() => {
                if let Some(scroll) = &mut self.details_scroll {
                    *scroll = scroll
                        .saturating_add_signed(delta as isize)
                        .min(scroll_limit);
                }
                self.dirty = true;
                Vec::new()
            }
            ViewMode::List => {
                self.move_selection(delta);
                vec![Effect::PersistState(self.persisted_state())]
            }
            ViewMode::Log => {
                let rows = self.log_body_rows();
                if delta < 0 {
                    self.log.scroll_up(steps, rows);
                } else {
                    self.log.scroll_down(steps, rows);
                }
                self.dirty = true;
                Vec::new()
            }
            ViewMode::Details { scroll }
            | ViewMode::Help { scroll }
            | ViewMode::Doctor { scroll }
            | ViewMode::Services { scroll }
            | ViewMode::HistoryDetails { scroll, .. } => {
                *scroll = scroll
                    .saturating_add_signed(delta as isize)
                    .min(scroll_limit);
                self.dirty = true;
                Vec::new()
            }
            ViewMode::History {
                details_scroll: Some(scroll),
                ..
            } => {
                *scroll = scroll
                    .saturating_add_signed(delta as isize)
                    .min(scroll_limit);
                self.dirty = true;
                Vec::new()
            }
            ViewMode::History { selected, .. } => {
                if history_len > 0 {
                    *selected = selected
                        .saturating_add_signed(delta as isize)
                        .min(history_len - 1);
                    self.dirty = true;
                }
                Vec::new()
            }
            ViewMode::Actions { selected, .. } => {
                *selected = selected
                    .saturating_add_signed(delta as isize)
                    .min(ACTIONS.len() - 1);
                self.dirty = true;
                Vec::new()
            }
            ViewMode::Confirm(_) => {
                self.scroll_confirmation(delta);
                Vec::new()
            }
            ViewMode::PatchDiff(patch) => {
                let width = self.viewport.width.saturating_sub(2).max(1) as usize;
                if patch.wrapped_width != width {
                    patch.rebuild_rows(width);
                }
                let max_scroll = patch
                    .wrapped_rows
                    .len()
                    .saturating_sub(self.viewport.body_height().saturating_sub(1));
                patch.scroll = patch
                    .scroll
                    .saturating_add_signed(delta as isize)
                    .min(max_scroll);
                self.dirty = true;
                Vec::new()
            }
            ViewMode::Prompt(_) | ViewMode::AddChoice { .. } => Vec::new(),
        }
    }

    pub fn handle_click_row(&mut self, id: &str) -> Vec<Effect> {
        let history_idx = self.history_row_index_by_id(id);
        match &mut self.mode {
            ViewMode::List => {
                if self.visible_plugins().iter().any(|item| item.id == id) {
                    self.selected_id = Some(id.into());
                    self.details_scroll = None;
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
            }
            ViewMode::History {
                selected,
                details_scroll,
            } => {
                if let Some(idx) = history_idx {
                    *selected = idx;
                    *details_scroll = None;
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn handle_key(&mut self, key: &str, text: Option<&str>) -> Vec<Effect> {
        let normalized = normalize_key(key, text);
        if normalized == "ctrl+c"
            || (normalized == "q" && !matches!(self.mode, ViewMode::Prompt(_)))
        {
            return vec![Effect::Close];
        }
        match &self.mode {
            ViewMode::Prompt(_) => self.handle_prompt_key(&normalized, text),
            ViewMode::AddChoice { .. } => self.handle_add_choice_key(&normalized),
            ViewMode::Confirm(_) => self.handle_confirm_key(&normalized),
            ViewMode::PatchDiff(_) => self.handle_patch_diff_key(&normalized),
            ViewMode::Log => self.handle_log_key(&normalized),
            ViewMode::Actions { selected, details } => {
                self.handle_action_menu(&normalized, *selected, *details)
            }
            ViewMode::History { .. } | ViewMode::HistoryDetails { .. } => {
                self.handle_history_key(&normalized)
            }
            ViewMode::Details { .. }
            | ViewMode::Help { .. }
            | ViewMode::Doctor { .. }
            | ViewMode::Services { .. } => self.handle_overlay_key(&normalized),
            ViewMode::List => self.handle_list_key(&normalized),
        }
    }

    fn handle_prompt_key(&mut self, key: &str, text: Option<&str>) -> Vec<Effect> {
        match key {
            "esc" | "ctrl+c" => {
                let ViewMode::Prompt(prompt) = std::mem::replace(&mut self.mode, ViewMode::List)
                else {
                    return Vec::new();
                };
                if prompt.kind == PromptKind::Search {
                    self.selected_id = prompt.previous_selection;
                    self.ensure_selection();
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                self.dirty = true;
                Vec::new()
            }
            "enter" => {
                let prompt = match std::mem::replace(&mut self.mode, ViewMode::List) {
                    ViewMode::Prompt(p) => p,
                    other => {
                        self.mode = other;
                        return Vec::new();
                    }
                };
                self.dirty = true;
                let kind = prompt.kind.clone();
                match kind {
                    PromptKind::Search => {
                        self.query = prompt.value.trim().to_string();
                        self.ensure_selection();
                        vec![Effect::PersistState(self.persisted_state())]
                    }
                    PromptKind::AddPlugin => {
                        let source = prompt.value.trim().to_string();
                        if source.is_empty() {
                            self.status = "Add cancelled: empty source".into();
                            self.status_tone = Tone::Muted;
                            return Vec::new();
                        }
                        self.start_query(JobRequest::PreviewAdd {
                            source,
                            version: None,
                            choice: AddChoice::default(),
                        })
                    }
                    PromptKind::VersionTarget(id) => match parse_version_target(&prompt.value) {
                        Ok(target) => self.start_query(JobRequest::PreviewVersion { id, target }),
                        Err(message) => {
                            self.status = message.into();
                            self.status_tone = Tone::Warn;
                            self.mode = ViewMode::Prompt(prompt);
                            Vec::new()
                        }
                    },
                }
            }
            "backspace" => {
                if let ViewMode::Prompt(p) = &mut self.mode {
                    p.value.pop();
                    self.ensure_selection();
                    self.dirty = true;
                }
                Vec::new()
            }
            _ => {
                let input = text.or_else(|| {
                    if key.chars().count() == 1 {
                        Some(key)
                    } else if key == "space" {
                        Some(" ")
                    } else {
                        None
                    }
                });
                if let Some(s) = input {
                    if !s.is_empty() && !s.chars().any(char::is_control) {
                        if let ViewMode::Prompt(p) = &mut self.mode {
                            let available = MAX_INPUT_BYTES.saturating_sub(p.value.len());
                            p.value
                                .push_str(&s[..s.floor_char_boundary(available.min(s.len()))]);
                            self.ensure_selection();
                            self.dirty = true;
                        }
                    }
                }
                Vec::new()
            }
        }
    }

    fn scroll_confirmation(&mut self, delta: i32) {
        let height = self.confirm_body_rows();
        if let ViewMode::Confirm(c) = &mut self.mode {
            c.scroll = c
                .scroll
                .saturating_add_signed(delta as isize)
                .min(c.rows.len().saturating_sub(height))
                .min(c.reached);
            c.expose(height);
            self.dirty = true;
        }
    }

    fn handle_confirm_key(&mut self, key: &str) -> Vec<Effect> {
        let height = self.confirm_body_rows();
        match key {
            "n" | "esc" => {
                self.mode = ViewMode::List;
                self.status = "Cancelled".into();
                self.status_tone = Tone::Muted;
                self.dirty = true;
            }
            "j" | "down" => self.scroll_confirmation(1),
            "k" | "up" => self.scroll_confirmation(-1),
            "pgdn" | "ctrl+d" => self.scroll_confirmation(height as i32),
            "pgup" | "ctrl+u" => self.scroll_confirmation(-(height as i32)),
            "g" | "home" => self.scroll_confirmation(i32::MIN),
            "d" => return self.open_patch_diff(),
            "y" => {
                if let ViewMode::Confirm(c) = &self.mode {
                    if c.reviewed(height) && self.write_job.is_none() {
                        let req = c.request.clone();
                        self.mode = ViewMode::List;
                        return self.start_write(req);
                    }
                }
                self.status = if self.write_job.is_some() {
                    "Wait for the current write to finish"
                } else {
                    "Scroll to the bottom before confirming"
                }
                .into();
                self.status_tone = Tone::Warn;
                self.dirty = true;
            }
            _ => {}
        }
        Vec::new()
    }

    fn open_patch_diff(&mut self) -> Vec<Effect> {
        let has_diffs = matches!(
            &self.mode,
            ViewMode::Confirm(c) if !c.diff_candidates.is_empty()
        );
        if !has_diffs {
            return Vec::new();
        }
        let ViewMode::Confirm(confirm) = std::mem::replace(&mut self.mode, ViewMode::List) else {
            return Vec::new();
        };
        let width = self.viewport.width.saturating_sub(2).max(1) as usize;
        let first = confirm.diff_candidates[0].clone();
        let mut state = PatchDiffState {
            confirm,
            previous_status: (self.status.clone(), self.status_tone),
            selected: 0,
            scroll: 0,
            cache: VecDeque::with_capacity(MAX_PATCH_CACHE_ENTRIES),
            current: PatchLoadState::Loading,
            wrapped_width: 0,
            wrapped_rows: Vec::new(),
            state_label: "Loading",
            resized: false,
        };
        state.rebuild_rows(width);
        self.mode = ViewMode::PatchDiff(Box::new(state));
        self.dirty = true;
        self.start_query(JobRequest::UpdateDiff {
            id: first.id,
            from: first.from,
            to: first.to,
        })
    }

    fn select_patch_candidate(&mut self, next: usize) -> Vec<Effect> {
        let width = self.viewport.width.saturating_sub(2).max(1) as usize;
        let req = {
            let ViewMode::PatchDiff(patch) = &mut self.mode else {
                return Vec::new();
            };
            let count = patch.candidates().len();
            if count <= 1 || next >= count || next == patch.selected {
                return Vec::new();
            }
            patch.selected = next;
            patch.scroll = 0;
            let cand = patch.selected_candidate().clone();
            let key = patch_cache_key(&cand.id, &cand.from, &cand.to);
            let req = if let Some(cached) = patch.cached_diff(&key) {
                patch.current = PatchLoadState::Loaded(cached);
                None
            } else {
                patch.current = PatchLoadState::Loading;
                Some(JobRequest::UpdateDiff {
                    id: cand.id,
                    from: cand.from,
                    to: cand.to,
                })
            };
            patch.rebuild_rows(width);
            req
        };
        self.dirty = true;
        match req {
            Some(req) => self.start_query(req),
            None => self.abort_active_patch_query(),
        }
    }

    fn abort_active_patch_query(&mut self) -> Vec<Effect> {
        if self
            .query_job
            .as_ref()
            .is_some_and(|job| matches!(job.request, JobRequest::UpdateDiff { .. }))
        {
            let prev = self.query_job.take().unwrap();
            self.dirty = true;
            return vec![Effect::CancelQuery(prev.id)];
        }
        Vec::new()
    }

    fn cancel_active_patch_query(&mut self) -> Vec<Effect> {
        if self
            .query_job
            .as_ref()
            .is_some_and(|job| matches!(job.request, JobRequest::UpdateDiff { .. }))
        {
            return self.cancel_active_query();
        }
        Vec::new()
    }

    fn handle_patch_diff_key(&mut self, key: &str) -> Vec<Effect> {
        let page = self.viewport.body_height().saturating_sub(1).max(1) as i32;
        match key {
            "esc" => {
                let effects = self.abort_active_patch_query();
                if let ViewMode::PatchDiff(patch) = std::mem::replace(&mut self.mode, ViewMode::List)
                {
                    let (prev_status, prev_tone) = patch.previous_status;
                    self.status = prev_status;
                    self.status_tone = prev_tone;
                    let mut confirm = patch.confirm;
                    if patch.resized {
                        let height = self.confirm_body_rows();
                        let width = self.viewport.width.saturating_sub(2).max(1) as usize;
                        confirm.rows = confirm
                            .content
                            .iter()
                            .flat_map(|line| wrap_text(line, width))
                            .collect();
                        confirm.scroll = 0;
                        confirm.reached = 0;
                        confirm.expose(height);
                    }
                    self.mode = ViewMode::Confirm(confirm);
                    self.dirty = true;
                }
                effects
            }
            "j" | "down" => self.handle_scroll(1),
            "k" | "up" => self.handle_scroll(-1),
            "pgdn" | "ctrl+d" => self.handle_scroll(page),
            "pgup" | "ctrl+u" => self.handle_scroll(-page),
            "g" | "home" => self.handle_scroll(i32::MIN),
            "G" | "end" => self.handle_scroll(i32::MAX),
            "n" => {
                let next = match &self.mode {
                    ViewMode::PatchDiff(patch) if patch.candidates().len() > 1 => {
                        Some((patch.selected + 1) % patch.candidates().len())
                    }
                    _ => None,
                };
                next.map_or_else(Vec::new, |idx| self.select_patch_candidate(idx))
            }
            "p" => {
                let prev = match &self.mode {
                    ViewMode::PatchDiff(patch) if patch.candidates().len() > 1 => Some(
                        if patch.selected == 0 {
                            patch.candidates().len() - 1
                        } else {
                            patch.selected - 1
                        },
                    ),
                    _ => None,
                };
                prev.map_or_else(Vec::new, |idx| self.select_patch_candidate(idx))
            }
            "r" => {
                let width = self.viewport.width.saturating_sub(2).max(1) as usize;
                let req = if let ViewMode::PatchDiff(patch) = &mut self.mode {
                    if matches!(patch.current, PatchLoadState::Error(_)) {
                        patch.current = PatchLoadState::Loading;
                        patch.scroll = 0;
                        patch.rebuild_rows(width);
                        let cand = patch.selected_candidate();
                        Some(JobRequest::UpdateDiff {
                            id: cand.id.clone(),
                            from: cand.from.clone(),
                            to: cand.to.clone(),
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                req.map_or_else(Vec::new, |req| self.start_query(req))
            }
            "c" => self.cancel_active_patch_query(),
            _ => Vec::new(),
        }
    }

    fn log_body_rows(&self) -> usize {
        self.viewport.body_height().saturating_sub(1)
    }

    fn handle_log_key(&mut self, key: &str) -> Vec<Effect> {
        let rows = self.log_body_rows();
        match key {
            "w" if self.write_job.is_none() && self.retry_build.is_some() =>
            {
                self.mode = ViewMode::List;
                self.start_query(self.retry_build.clone().unwrap())
            }
            "esc" | "l" => {
                self.mode = ViewMode::List;
                self.dirty = true;
                Vec::new()
            }
            "k" | "up" => {
                self.log.scroll_up(1, rows);
                self.dirty = true;
                Vec::new()
            }
            "j" | "down" => {
                if self.log.follow {
                    self.log.scroll_up(0, rows);
                } else {
                    self.log.scroll_down(1, rows);
                }
                self.dirty = true;
                Vec::new()
            }
            "pgup" | "ctrl+u" => {
                self.log.scroll_up(rows.max(1), rows);
                self.dirty = true;
                Vec::new()
            }
            "pgdn" | "ctrl+d" => {
                self.log.scroll_down(rows.max(1), rows);
                self.dirty = true;
                Vec::new()
            }
            "space" => {
                if self.log.follow {
                    self.log.scroll_up(0, rows);
                } else {
                    self.log.resume_follow(rows);
                }
                self.dirty = true;
                Vec::new()
            }
            "g" | "home" => {
                self.log.follow = false;
                self.log.scroll = 0;
                self.dirty = true;
                Vec::new()
            }
            "G" | "end" => {
                self.log.resume_follow(rows);
                self.dirty = true;
                Vec::new()
            }
            "c" => self.cancel_active_query(),
            _ => Vec::new(),
        }
    }

    fn history_rows(&self) -> Vec<(&HistoryEntry, &HistoryPluginChange)> {
        let Some(report) = &self.history else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in &report.entries {
            for change in &entry.changes {
                out.push((entry, change));
            }
        }
        out
    }

    fn history_row_count(&self) -> usize {
        self.history_rows().len()
    }

    fn history_row_index_by_id(&self, row_id: &str) -> Option<usize> {
        self.history_rows()
            .into_iter()
            .position(|(entry, change)| format!("{}:{}", entry.id, change.id) == row_id)
    }

    fn selected_history_change(&self, selected: usize) -> Option<(&HistoryEntry, &HistoryPluginChange)> {
        self.history_rows().into_iter().nth(selected)
    }

    fn handle_history_key(&mut self, key: &str) -> Vec<Effect> {
        match self.mode.clone() {
            ViewMode::HistoryDetails { selected, .. } => match key {
                "esc" => {
                    self.mode = ViewMode::History {
                        selected,
                        details_scroll: None,
                    };
                    self.dirty = true;
                    Vec::new()
                }
                "j" | "down" => self.handle_scroll(1),
                "k" | "up" => self.handle_scroll(-1),
                "pgdn" | "ctrl+d" => self.handle_scroll(self.viewport.body_height() as i32),
                "pgup" | "ctrl+u" => self.handle_scroll(-(self.viewport.body_height() as i32)),
                "g" | "home" => {
                    self.mode = ViewMode::HistoryDetails {
                        selected,
                        scroll: 0,
                    };
                    self.dirty = true;
                    Vec::new()
                }
                "R" => self.request_history_restore(selected),
                "r" => self.start_query(JobRequest::History),
                "c" => self.cancel_active_query(),
                _ => Vec::new(),
            },
            ViewMode::History {
                selected,
                details_scroll,
            } => match key {
                "esc" if details_scroll.is_some() => {
                    self.mode = ViewMode::History {
                        selected,
                        details_scroll: None,
                    };
                    self.dirty = true;
                    Vec::new()
                }
                "esc" => {
                    self.mode = ViewMode::List;
                    self.dirty = true;
                    Vec::new()
                }
                "tab" if self.viewport.is_wide() && self.history_row_count() > 0 => {
                    self.mode = ViewMode::History {
                        selected,
                        details_scroll: if details_scroll.is_some() {
                            None
                        } else {
                            Some(0)
                        },
                    };
                    self.dirty = true;
                    Vec::new()
                }
                "j" | "down" => self.handle_scroll(1),
                "k" | "up" => self.handle_scroll(-1),
                "pgdn" | "ctrl+d" => self.handle_scroll(self.viewport.body_height() as i32),
                "pgup" | "ctrl+u" => self.handle_scroll(-(self.viewport.body_height() as i32)),
                "g" | "home" => {
                    if details_scroll.is_some() {
                        self.handle_scroll(i32::MIN)
                    } else {
                        self.mode = ViewMode::History {
                            selected: 0,
                            details_scroll: None,
                        };
                        self.dirty = true;
                        Vec::new()
                    }
                }
                "G" | "end" => {
                    if details_scroll.is_some() {
                        self.handle_scroll(i32::MAX)
                    } else {
                        let last = self.history_row_count().saturating_sub(1);
                        self.mode = ViewMode::History {
                            selected: last,
                            details_scroll: None,
                        };
                        self.dirty = true;
                        Vec::new()
                    }
                }
                "enter" => {
                    if self.selected_history_change(selected).is_some() {
                        self.mode = ViewMode::HistoryDetails {
                            selected,
                            scroll: 0,
                        };
                        self.dirty = true;
                    }
                    Vec::new()
                }
                "R" => self.request_history_restore(selected),
                "r" => self.start_query(JobRequest::History),
                "c" => self.cancel_active_query(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn request_history_restore(&mut self, selected: usize) -> Vec<Effect> {
        if self.write_job.is_some() {
            self.status = "Write in progress".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        if self.lockfile_readonly {
            self.status = "Read-only lockfile".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        let Some((entry, change)) = self.selected_history_change(selected) else {
            self.status = "No history item selected".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        };
        if change.old_lock.is_none() {
            self.status = "No previous revision to restore for initial install".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        let history_id = entry.id;
        let plugin_id = change.id.to_string();
        self.start_query(JobRequest::PreviewRestore {
            history_id,
            plugin_id,
        })
    }

    fn handle_overlay_key(&mut self, key: &str) -> Vec<Effect> {
        match key {
            "esc" => {
                self.mode = ViewMode::List;
                self.dirty = true;
                Vec::new()
            }
            "j" | "down" => self.handle_scroll(1),
            "k" | "up" => self.handle_scroll(-1),
            "pgdn" | "ctrl+d" => self.handle_scroll(self.viewport.body_height() as i32),
            "pgup" | "ctrl+u" => self.handle_scroll(-(self.viewport.body_height() as i32)),
            "g" | "home" => {
                match &mut self.mode {
                    ViewMode::Details { scroll }
                    | ViewMode::Help { scroll }
                    | ViewMode::Doctor { scroll }
                    | ViewMode::Services { scroll } => *scroll = 0,
                    _ => {}
                }
                self.dirty = true;
                Vec::new()
            }
            "r" => {
                if matches!(self.mode, ViewMode::Doctor { .. }) {
                    self.start_query(JobRequest::Doctor)
                } else if matches!(self.mode, ViewMode::Services { .. }) {
                    self.start_query(JobRequest::Services)
                } else {
                    self.start_query(JobRequest::List)
                }
            }
            "c" => self.cancel_active_query(),
            "?" if matches!(self.mode, ViewMode::Details { .. }) => self.open_actions(),
            _ if matches!(self.mode, ViewMode::Details { .. })
                || matches!(key, "o" | "d" | "v" | "H" | "b" | "w" | "B" | "C") =>
            {
                self.run_action(key)
            }
            _ => Vec::new(),
        }
    }

    fn cancel_active_query(&mut self) -> Vec<Effect> {
        if let Some(job) = self.query_job.as_mut().filter(|job| !job.cancelling) {
            job.cancelling = true;
            self.dirty = true;
            return vec![Effect::CancelQuery(job.id)];
        }
        Vec::new()
    }

    fn move_selection(&mut self, delta: i32) {
        let visible = self.visible_plugins();
        if visible.is_empty() {
            return;
        }
        let current_idx = self
            .selected_id
            .as_ref()
            .and_then(|id| visible.iter().position(|p| &p.id == id))
            .unwrap_or(0);
        let next_idx = if delta < 0 {
            current_idx.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            (current_idx + delta as usize).min(visible.len() - 1)
        };
        self.selected_id = Some(visible[next_idx].id.clone());
        self.dirty = true;
    }

    fn handle_list_key(&mut self, key: &str) -> Vec<Effect> {
        match key {
            "esc" if self.details_scroll.take().is_some() => {
                self.dirty = true;
                Vec::new()
            }
            "esc" => {
                if !self.query.is_empty()
                    || self.filter != FilterKind::All
                    || !self.marks.is_empty()
                {
                    self.query.clear();
                    self.filter = FilterKind::All;
                    self.marks.clear();
                    self.ensure_selection();
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                vec![Effect::Close]
            }
            "j" | "down" => self.handle_scroll(1),
            "k" | "up" => self.handle_scroll(-1),
            "tab" if self.viewport.is_wide() && self.selected_plugin().is_some() => {
                self.details_scroll = if self.details_scroll.is_some() {
                    None
                } else {
                    Some(0)
                };
                self.dirty = true;
                Vec::new()
            }
            "g" | "home" if self.details_scroll.is_some() => self.handle_scroll(i32::MIN),
            "G" | "end" if self.details_scroll.is_some() => self.handle_scroll(i32::MAX),
            "g" | "home" => {
                let first = self.visible_plugins().first().map(|p| p.id.clone());
                if let Some(id) = first {
                    self.selected_id = Some(id);
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                Vec::new()
            }
            "G" | "end" => {
                let last = self.visible_plugins().last().map(|p| p.id.clone());
                if let Some(id) = last {
                    self.selected_id = Some(id);
                    self.dirty = true;
                    return vec![Effect::PersistState(self.persisted_state())];
                }
                Vec::new()
            }
            "pgdn" | "ctrl+d" => self.handle_scroll(self.viewport.body_height() as i32),
            "pgup" | "ctrl+u" => self.handle_scroll(-(self.viewport.body_height() as i32)),
            "space" if !self.lockfile_readonly => {
                if let Some(id) = self
                    .selected_plugin()
                    .filter(|p| p.editable)
                    .map(|p| p.id.clone())
                {
                    if !self.marks.remove(&id) {
                        self.marks.insert(id);
                    }
                    self.dirty = true;
                }
                Vec::new()
            }
            "/" => {
                self.mode = ViewMode::Prompt(PromptState {
                    kind: PromptKind::Search,
                    title: "Search plugins".into(),
                    label: "Query".into(),
                    value: self.query.clone(),
                    placeholder: "filter by id, source, or block...".into(),
                    help: "Enter apply · Esc cancel".into(),
                    previous_selection: self.selected_id.clone(),
                });
                self.dirty = true;
                Vec::new()
            }
            "f" => {
                self.filter = self.filter.next();
                self.ensure_selection();
                self.dirty = true;
                vec![Effect::PersistState(self.persisted_state())]
            }
            "enter" => {
                if self.selected_plugin().is_some() {
                    self.mode = ViewMode::Details { scroll: 0 };
                    self.dirty = true;
                }
                Vec::new()
            }
            "?" => self.open_actions(),
            "h" => {
                self.mode = ViewMode::Help { scroll: 0 };
                self.dirty = true;
                Vec::new()
            }
            "c" => self.cancel_active_query(),
            _ => self.run_action(key),
        }
    }

    fn open_actions(&mut self) -> Vec<Effect> {
        let details = match self.mode {
            ViewMode::Details { scroll } => Some(scroll),
            _ => None,
        };
        let selected = details.map_or(0, |_| {
            ACTIONS.iter().position(|(key, _)| *key == "e").unwrap()
        });
        self.mode = ViewMode::Actions { selected, details };
        self.dirty = true;
        Vec::new()
    }

    fn handle_action_menu(
        &mut self,
        key: &str,
        selected: usize,
        details: Option<usize>,
    ) -> Vec<Effect> {
        let step = self.viewport.body_height().saturating_sub(1) as i32;
        match key {
            "esc" | "?" => {
                self.mode = details.map_or(ViewMode::List, |scroll| ViewMode::Details { scroll });
                self.dirty = true;
                Vec::new()
            }
            "j" | "down" => self.handle_scroll(1),
            "k" | "up" => self.handle_scroll(-1),
            "pgdn" | "ctrl+d" => self.handle_scroll(step),
            "pgup" | "ctrl+u" => self.handle_scroll(-step),
            "g" | "home" => self.handle_scroll(i32::MIN),
            "G" | "end" => self.handle_scroll(i32::MAX),
            "enter" => self.run_action(ACTIONS[selected].0),
            "c" => self.cancel_active_query(),
            _ => self.run_action(key),
        }
    }

    fn action_unavailable(
        &self,
        key: &str,
        plugin: Option<&PluginListItem>,
    ) -> Option<&'static str> {
        if matches!(
            key,
            "s" | "U" | "e" | "u" | "t" | "b" | "w" | "p" | "x" | "a" | "B" | "E" | "D" | "C" | "R"
        ) && self.write_job.is_some()
        {
            return Some("Write in progress");
        }
        if matches!(
            key,
            "U" | "e" | "u" | "t" | "p" | "x" | "a" | "R"
        ) && self.lockfile_readonly
        {
            return Some("Read-only lockfile");
        }
        match key {
            "w" if self.build_review.is_empty() || self.plugins.is_empty() => {
                Some("No new pending builds")
            }
            "a" if self.config_readonly => Some("Read-only config"),
            "t" => match plugin {
                None => Some("Select a plugin"),
                Some(p) if p.transitive => Some("Dependency only"),
                Some(p) if !p.editable => Some("Read-only declaration"),
                Some(p) => version_target_unavailable(p),
            },
            "U" if !self.plugins.iter().any(|p| update_unavailable(p).is_none()) => {
                Some("No eligible plugins")
            }
            "x" if !self.marks.is_empty() => None,
            "e" | "p" | "x" => match plugin {
                None => Some("Select a plugin"),
                Some(p) if p.transitive => Some("Dependency only"),
                Some(p) if !p.editable => Some("Read-only config"),
                Some(_) => None,
            },
            "u" if !self.marks.is_empty() => self
                .plugins
                .iter()
                .any(|p| self.marks.contains(&p.id) && update_unavailable(p).is_none())
                .then_some(())
                .map_or(Some("No eligible marked plugins"), |()| None),
            "u" => plugin.map_or(Some("Select a plugin"), update_unavailable),
            "b" => match plugin {
                None => Some("Select a plugin"),
                Some(p) if !p.enabled => Some("Plugin is disabled"),
                Some(p) if !p.has_build() => Some("No build command"),
                Some(_) => None,
            },
            "E" | "D" => match plugin {
                None => Some("Select a plugin"),
                Some(p) if !p.has_service => Some("No managed service"),
                Some(p) if key == "E" && !p.enabled => Some("Plugin is disabled"),
                Some(_) => None,
            },
            _ => None,
        }
    }

    fn run_action(&mut self, key: &str) -> Vec<Effect> {
        if !ACTIONS.iter().any(|(shortcut, _)| *shortcut == key) {
            return Vec::new();
        }
        if let Some(reason) = self.action_unavailable(key, self.selected_plugin()) {
            self.status = reason.into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        self.mode = ViewMode::List;
        self.dirty = true;
        match key {
            "l" => {
                self.mode = ViewMode::Log;
                Vec::new()
            }
            "r" => self.start_query(JobRequest::List),
            "o" => self.start_query(JobRequest::Outdated),
            "d" => self.start_query(JobRequest::Doctor),
            "v" => self.start_query(JobRequest::Services),
            "H" => self.start_query(JobRequest::History),
            "e" => self.prompt_toggle_enabled(),
            "p" => self.prompt_toggle_pin(),
            "b" => self.request_build_plan(),
            "w" | "B" => self.start_query(JobRequest::BuildPlan {
                target_id: (key == "w").then(|| self.build_review.join(",")),
                force: false,
            }),
            "x" => self.prompt_remove(),
            "E" | "D" => {
                let enabled = key == "E";
                if let Some(p) = self
                    .selected_plugin()
                    .filter(|p| p.has_service && (!enabled || p.enabled))
                {
                    let req = JobRequest::SetService {
                        id: p.id.clone(),
                        enabled,
                    };
                    self.open_confirm(req.label(), None, vec![req.display_command()], req);
                }
                Vec::new()
            }
            "s" => {
                let locked = self.config_readonly || self.lockfile_readonly;
                let req = JobRequest::Sync { locked };
                self.open_confirm(
                    if locked {
                        "Sync locked"
                    } else {
                        "Sync plugins"
                    },
                    None,
                    vec![req.display_command()],
                    req,
                );
                Vec::new()
            }
            "t" => {
                if let Some(p) = self.selected_plugin() {
                    let id = p.id.clone();
                    self.mode = ViewMode::Prompt(PromptState {
                        kind: PromptKind::VersionTarget(id.clone()),
                        title: format!("Change version target for {id}"),
                        label: "Target".into(),
                        value: String::new(),
                        placeholder: "1.2.3, ^1.2, or branch:feature/name".into(),
                        help: "Enter preview · Esc cancel".into(),
                        previous_selection: None,
                    });
                    self.dirty = true;
                }
                Vec::new()
            }
            "u" | "U" => {
                let ids = if key == "U" {
                    Vec::new()
                } else if self.marks.is_empty() {
                    vec![self.selected_plugin().expect("eligible plugin").id.clone()]
                } else {
                    self.marks.iter().cloned().collect()
                };
                self.start_query(JobRequest::PreviewUpdate { ids })
            }
            "a" => {
                self.mode = ViewMode::Prompt(PromptState {
                    kind: PromptKind::AddPlugin,
                    title: "Add plugin".into(),
                    label: "Source".into(),
                    value: String::new(),
                    placeholder: "github:owner/repo or path:/local/dir".into(),
                    help: "Enter continue · Esc cancel".into(),
                    previous_selection: None,
                });
                self.dirty = true;
                Vec::new()
            }
            "C" => self.start_query(JobRequest::CleanDryRun),
            "R" => {
                self.open_confirm(
                    "Rollback generation",
                    Some("Restores the previous manifest, lockfile, and git checkouts.".into()),
                    vec!["Run `rexipe rollback` to revert to the previous generation.".into()],
                    JobRequest::Rollback,
                );
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn prompt_toggle_enabled(&mut self) -> Vec<Effect> {
        let p = self
            .selected_plugin()
            .expect("action requires a selected plugin");
        let (id, source, enabled) = (p.id.clone(), p.source.clone(), p.enabled);
        let next_enabled = !enabled;
        let title = if next_enabled {
            format!("Enable {id}")
        } else {
            format!("Disable {id}")
        };
        self.open_confirm(
            title,
            None,
            vec![
                format!("Plugin: {id}"),
                format!("Source: {source}"),
                format!(
                    "Action: set enabled = {} and sync Rex",
                    if next_enabled { "true" } else { "false" }
                ),
            ],
            JobRequest::SetEnabled {
                id,
                enabled: next_enabled,
            },
        );
        Vec::new()
    }

    fn prompt_toggle_pin(&mut self) -> Vec<Effect> {
        let p = self
            .selected_plugin()
            .expect("action requires a selected plugin");
        let (id, pin) = (p.id.clone(), p.pin);
        let next_pin = !pin;
        let title = if next_pin {
            format!("Pin {id}")
        } else {
            format!("Unpin {id}")
        };
        self.open_confirm(
            title,
            None,
            vec![
                format!("Plugin: {id}"),
                format!(
                    "Action: set pin = {} and sync Rex",
                    if next_pin { "true" } else { "false" }
                ),
            ],
            JobRequest::SetPin { id, pin: next_pin },
        );
        Vec::new()
    }

    fn request_build_plan(&mut self) -> Vec<Effect> {
        let p = self
            .selected_plugin()
            .expect("action requires a selected plugin");
        let req = JobRequest::BuildPlan {
            target_id: Some(p.id.clone()),
            force: !p.needs_build,
        };
        self.start_query(req)
    }

    fn prompt_remove(&mut self) -> Vec<Effect> {
        let ids: Vec<String> = if !self.marks.is_empty() {
            self.marks.iter().cloned().collect()
        } else if let Some(item) = self.selected_plugin().filter(|p| p.editable) {
            vec![item.id.clone()]
        } else {
            return Vec::new();
        };
        let title = if ids.len() > 1 {
            format!("Remove {} plugins", ids.len())
        } else {
            format!("Remove {}", ids[0])
        };
        let mut lines = vec![format!("Will remove from plugins.toml: {}", ids.join(", "))];
        lines.push("Services for removed plugins will also be disabled.".into());
        self.open_confirm(
            title,
            Some("This edits plugins.toml and syncs immediately.".into()),
            lines,
            JobRequest::Remove { ids },
        );
        Vec::new()
    }

    pub fn on_job_event(&mut self, event: JobEvent) -> Vec<Effect> {
        match event {
            JobEvent::Runtime(id, snapshot) => {
                if self.runtime_job == Some(id) {
                    self.runtime_job = None;
                    self.runtime = snapshot;
                    self.dirty |= matches!(self.mode, ViewMode::List | ViewMode::Details { .. })
                        || matches!(&self.mode, ViewMode::Prompt(p) if p.kind == PromptKind::Search);
                }
                Vec::new()
            }
            JobEvent::Progress { job_id, event } => {
                let is_query = self.query_job.as_ref().is_some_and(|j| j.id == job_id);
                let is_write = self.write_job.as_ref().is_some_and(|j| j.id == job_id);
                if !is_query && !is_write {
                    return Vec::new();
                }
                match event {
                    ProgressEvent::StageStart { id, stage } => {
                        if let Some(j) = self.query_job.as_mut().filter(|j| j.id == job_id) {
                            j.stage_hint = Some(format!("{stage} {id}"));
                        }
                        if let Some(j) = self.write_job.as_mut().filter(|j| j.id == job_id) {
                            j.stage_hint = Some(format!("{stage} {id}"));
                        }
                        self.plugin_phases.insert(
                            id.clone(),
                            PluginPhase {
                                job_id,
                                stage: stage.clone(),
                                detail: None,
                                failed: false,
                                active: true,
                            },
                        );
                        self.log
                            .push("stage", &format!("[{id}] {stage}..."), Tone::Muted);
                    }
                    ProgressEvent::StageDone { id, stage, detail } => {
                        let failed = detail.starts_with("failed:");
                        self.plugin_phases.insert(
                            id.clone(),
                            PluginPhase {
                                job_id,
                                stage: stage.clone(),
                                detail: Some(detail.clone()),
                                failed,
                                active: false,
                            },
                        );
                        let tone = if failed { Tone::Danger } else { Tone::Ok };
                        self.log
                            .push("stage", &format!("[{id}] {stage}: {detail}"), tone);
                    }
                    ProgressEvent::OutputLine { id, stream, line } => {
                        let base = if stream == "stderr" {
                            Tone::Warn
                        } else {
                            Tone::Default
                        };
                        self.log.push_line(&stream, Some(&id), &line, base);
                    }
                }
                self.dirty = true;
                Vec::new()
            }
            JobEvent::Finished { job_id, result } => {
                if self.query_job.as_ref().is_some_and(|j| j.id == job_id) {
                    let job = self.query_job.take().unwrap();
                    self.finish_phases(job_id, matches!(&result, Err(JobFailure::Cancelled)));
                    return self.finish_query(job.request, result);
                }
                if self.write_job.as_ref().is_some_and(|j| j.id == job_id) {
                    let job = self.write_job.take().unwrap();
                    self.finish_phases(job_id, false);
                    return self.finish_write(job.request, result);
                }
                Vec::new()
            }
        }
    }

    fn finish_phases(&mut self, job_id: JobId, cancelled: bool) {
        self.plugin_phases.retain(|_, phase| {
            if phase.job_id != job_id {
                return true;
            }
            phase.active = false;
            !cancelled
        });
    }

    fn reconcile_build_review(&mut self, items: &[PluginListItem]) {
        let pending = items
            .iter()
            .filter(|p| p.enabled && p.needs_build && p.installed)
            .map(|p| (p.id.as_str(), p))
            .collect::<BTreeMap<_, _>>();
        if let Some(mut ids) = self.reported_pending.take() {
            let previous = self
                .plugins
                .iter()
                .filter(|p| p.enabled && p.needs_build && p.installed)
                .map(|p| (p.id.as_str(), p))
                .collect::<BTreeMap<_, _>>();
            ids.retain(|id| {
                pending.get(id.as_str()).is_some_and(|new| {
                    previous.get(id.as_str()).is_none_or(|old| {
                        old.locked_rev != new.locked_rev
                            || old.effective_build_steps() != new.effective_build_steps()
                            || old.source != new.source
                    })
                })
            });
            self.build_review = ids;
        } else {
            self.build_review.retain(|id| pending.contains_key(id.as_str()));
        }
    }

    fn finish_query(
        &mut self,
        request: JobRequest,
        result: Result<JobOutcome, JobFailure>,
    ) -> Vec<Effect> {
        self.dirty = true;
        match result {
            Err(err) => {
                if let JobRequest::UpdateDiff { id, from, to } = &request {
                    let width = self.viewport.width.saturating_sub(2).max(1) as usize;
                    let matched_current = if let ViewMode::PatchDiff(patch) = &mut self.mode {
                        if patch.candidates().get(patch.selected).is_some_and(|c| {
                            c.id == *id
                                && c.from.eq_ignore_ascii_case(from)
                                && c.to.eq_ignore_ascii_case(to)
                        }) {
                            patch.current = PatchLoadState::Error(err.message());
                            patch.scroll = 0;
                            patch.rebuild_rows(width);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if matched_current {
                        self.status = if err == JobFailure::Cancelled {
                            err.message()
                        } else {
                            format!("{}: {}", request.label(), err.message())
                        };
                        self.status_tone = if err == JobFailure::Cancelled {
                            Tone::Muted
                        } else {
                            Tone::Danger
                        };
                        self.log.push("status", &self.status, self.status_tone);
                    }
                    return Vec::new();
                } else if matches!(request, JobRequest::Outdated) && err != JobFailure::Cancelled {
                    self.update_check.record_failure(err.message());
                    let (status, tone) = self.update_check.status_summary();
                    self.status = status;
                    self.status_tone = tone;
                } else {
                    self.status = if err == JobFailure::Cancelled {
                        err.message()
                    } else {
                        format!("{}: {}", request.label(), err.message())
                    };
                    self.status_tone = if err == JobFailure::Cancelled {
                        Tone::Muted
                    } else {
                        Tone::Danger
                    };
                }
                self.log.push("status", &self.status, self.status_tone);
                Vec::new()
            }
            Ok(outcome) => match outcome {
                JobOutcome::List(items) => {
                    if self.write_job.is_some() {
                        return Vec::new();
                    }
                    let reported = self.reported_pending.is_some();
                    self.reconcile_build_review(&items);
                    let had_plugins = !self.plugins.is_empty();
                    let count = items.iter().filter(|p| p.installed).count();
                    self.marks
                        .retain(|id| items.iter().any(|p| p.editable && &p.id == id));
                    let needs_build = items.iter().filter(|p| p.needs_build).count();
                    self.plugins = items;
                    self.ensure_selection();
                    if reported && !self.build_review.is_empty() {
                        let count = self.build_review.len();
                        self.status = format!(
                            "{} · {count} pending build{}",
                            self.status,
                            if count == 1 { "" } else { "s" }
                        );
                        self.status_tone = Tone::Warn;
                    } else if !had_plugins
                        || self.status == "Loading..."
                        || self.status.ends_with(" installed")
                        || self.status.ends_with(" needs build")
                    {
                        if needs_build > 0 {
                            self.status = format!("{count} installed · {needs_build} needs build");
                            self.status_tone = Tone::Warn;
                        } else {
                            self.status = format!("{count} installed");
                            self.status_tone = Tone::Ok;
                        }
                    }
                    let mut effects = vec![Effect::PersistState(self.persisted_state())];
                    if !self.plugins.is_empty() {
                        let id = self.alloc_job_id();
                        self.runtime_job = Some(id);
                        effects.push(Effect::ReadRuntime(id));
                    }
                    effects
                }
                JobOutcome::Outdated(entries) => {
                    let checked_count = entries.iter().filter(|entry| entry.latest_rev.is_some()).count();
                    let outdated_count = entries.iter().filter(|e| e.outdated).count();
                    self.outdated.clear();
                    for entry in entries {
                        self.outdated.insert(entry.id.clone(), entry);
                    }
                    let record = self.update_check.record_success(
                        current_unix_timestamp(),
                        outdated_count,
                        checked_count,
                    );
                    let (status, tone) = self.update_check.status_summary();
                    self.status = if outdated_count == 0 {
                        status
                    } else {
                        format!("{outdated_count} outdated · u Review selected · U Review all")
                    };
                    self.status_tone = tone;
                    vec![Effect::PersistUpdateCheck(record)]
                }
                JobOutcome::Doctor(report) => {
                    let issue_count = report.issues.len() + report.missing_bins.len();
                    if issue_count == 0 {
                        self.status = "Doctor: No issues found".into();
                        self.status_tone = Tone::Ok;
                    } else {
                        self.status = format!("Doctor: {issue_count} issue(s)");
                        self.status_tone = Tone::Warn;
                    }
                    self.doctor = Some(report);
                    if matches!(self.mode, ViewMode::List | ViewMode::Doctor { .. }) {
                        self.mode = ViewMode::Doctor { scroll: 0 };
                    }
                    Vec::new()
                }
                JobOutcome::Services(items) => {
                    self.status = if items.is_empty() {
                        "No services".into()
                    } else {
                        format!("{} service(s)", items.len())
                    };
                    self.status_tone = Tone::Default;
                    self.services = items;
                    if matches!(self.mode, ViewMode::List | ViewMode::Services { .. }) {
                        self.mode = ViewMode::Services { scroll: 0 };
                    }
                    Vec::new()
                }
                JobOutcome::History(report) => {
                    if let Some(warning) = &report.warning {
                        self.status = format!("History warning: {}", warning.message);
                        self.status_tone = Tone::Warn;
                    } else if report.entries.is_empty() {
                        self.status = "No committed history".into();
                        self.status_tone = Tone::Muted;
                    } else {
                        self.status = format!("History: {} entry(s)", report.entries.len());
                        self.status_tone = Tone::Default;
                    }
                    self.history = Some(report);
                    if matches!(
                        self.mode,
                        ViewMode::List | ViewMode::History { .. } | ViewMode::HistoryDetails { .. }
                    ) {
                        self.mode = ViewMode::History {
                            selected: 0,
                            details_scroll: None,
                        };
                    }
                    Vec::new()
                }
                JobOutcome::RestorePreview(plan) => {
                    if !matches!(
                        self.mode,
                        ViewMode::History { .. } | ViewMode::HistoryDetails { .. } | ViewMode::List
                    ) {
                        return Vec::new();
                    }
                    let mut lines = vec![
                        format!("History entry: #{}", plan.history_id),
                        format!("Plugin: {}", plan.plugin_id),
                        format!("Source: {}", plan.source),
                        format!(
                            "Current commit: {} ({})",
                            plan.current_rev,
                            if plan.current_version.is_empty() {
                                "-"
                            } else {
                                &plan.current_version
                            }
                        ),
                        format!(
                            "Restore commit: {} ({})",
                            plan.target_rev,
                            if plan.target_version.is_empty() {
                                "-"
                            } else {
                                &plan.target_version
                            }
                        ),
                        format!("Affected plugins: {}", plan.affected_plugins.join(", ")),
                        format!(
                            "Build required after restore: {}",
                            if plan.needs_build { "yes" } else { "no" }
                        ),
                    ];
                    if let Some(edit) = &plan.declaration_edit {
                        lines.push(format!("Declaration file: {}", edit.declaration.display()));
                        lines.push(format!("Declaration target: {} -> {}", edit.from, edit.to));
                    } else {
                        lines.push("Declaration target: unchanged".into());
                    }
                    for note in &plan.notes {
                        lines.push(format!("Note: {note}"));
                    }
                    let warning = plan.needs_build.then(|| {
                        "Restored revision requires running a build before Rex loads it.".into()
                    });
                    self.open_confirm(
                        format!("Restore {} from #{}", plan.plugin_id, plan.history_id),
                        warning,
                        lines,
                        JobRequest::ApplyRestore { plan },
                    );
                    Vec::new()
                }
                JobOutcome::BuildPlan(plan) => {
                    if !matches!(self.mode, ViewMode::List) {
                        return Vec::new();
                    }
                    if plan.entries.is_empty() {
                        self.status = "Nothing to build".into();
                        self.status_tone = Tone::Muted;
                        return Vec::new();
                    }
                    let mut lines = Vec::new();
                    for item in &plan.entries {
                        lines.push(format!("Plugin: {} ({})", item.id, item.rev));
                        lines.push(format!("Source: {}", item.source));
                        lines.push(format!("Cwd: {}", item.cwd.display()));
                        lines.push(format!("Data: {}", item.data_dir.display()));
                        for output in &item.outputs {
                            lines.push(format!("Output: {output}"));
                        }
                        let steps = item.command_steps();
                        if steps.len() > 1 {
                            let total = steps.len();
                            for (idx, step) in steps.iter().enumerate() {
                                lines.push(format!("Step {}/{total}: $ {step}", idx + 1));
                            }
                        } else if let Some(cmd) = steps.first() {
                            lines.push(format!("$ {cmd}"));
                        }
                    }
                    self.open_confirm(
                        "Build review",
                        Some("Commands run with your permissions. External effects cannot be rolled back.".into()),
                        lines,
                        JobRequest::Build {
                            target_id: plan.target,
                            force: plan.force,
                            plan_hash: plan.plan_hash,
                        },
                    );
                    Vec::new()
                }
                JobOutcome::UpdatePreview(plan) => {
                    if !matches!(self.mode, ViewMode::List) {
                        return Vec::new();
                    }
                    let mut lines = Vec::new();
                    for item in &plan.entries {
                        lines.push(format!("{} · {} · {}", item.id, item.source, item.target));
                        lines.push(format!("Old commit: {} ({})", item.old_head, item.old_lock.resolved_version));
                        lines.push(format!("New commit: {} ({})", item.new_head, item.resolved_version));
                        if item.non_fast_forward {
                            lines.push("Non-fast-forward: removes commits from the current history".into());
                        }
                        lines.push(if item.stat.is_empty() { "No file changes".into() } else { item.stat.clone() });
                        lines.extend(item.commits.iter().map(|line| format!("  {line}")));
                    }
                    for (id, reason) in plan.skipped {
                        lines.push(format!("Skip {id}: {reason}"));
                    }
                    if plan.entries.is_empty() {
                        self.status = format!("No updates · {}", lines.join(" · "));
                        self.status_tone = Tone::Muted;
                        for line in lines {
                            self.log.push("review", &line, Tone::Muted);
                        }
                        return Vec::new();
                    }
                    let title = match plan.ids.as_slice() {
                        [] => "Update all".into(),
                        [id] => format!("Update {id}"),
                        ids => format!("Update {} marked plugins", ids.len()),
                    };
                    let diff_candidates = plan
                        .entries
                        .into_iter()
                        .map(|item| DiffCandidate {
                            id: item.id.to_string(),
                            from: item.old_head,
                            to: item.new_head,
                            resolved_version: item.resolved_version,
                            non_fast_forward: item.non_fast_forward,
                        })
                        .collect();
                    self.open_confirm_with_diffs(
                        title,
                        None,
                        lines,
                        JobRequest::ApplyUpdate {
                            ids: plan.ids,
                            plan_hash: plan.plan_hash,
                        },
                        diff_candidates,
                    );
                    Vec::new()
                }
                JobOutcome::UpdateDiff(diff) => {
                    let width = self.viewport.width.saturating_sub(2).max(1) as usize;
                    if let ViewMode::PatchDiff(patch) = &mut self.mode {
                        let key = patch_cache_key(diff.id.as_str(), &diff.from, &diff.to);
                        patch.insert_cache(key, diff.clone());
                        if patch.candidates().get(patch.selected).is_some_and(|c| {
                            c.id == diff.id.as_str()
                                && c.from.eq_ignore_ascii_case(&diff.from)
                                && c.to.eq_ignore_ascii_case(&diff.to)
                        }) {
                            patch.current = PatchLoadState::Loaded(diff);
                            patch.scroll = 0;
                            patch.rebuild_rows(width);
                        }
                    }
                    Vec::new()
                }
                JobOutcome::AddPreview(plan) => {
                    if !matches!(self.mode, ViewMode::List) {
                        return Vec::new();
                    }
                    let JobRequest::PreviewAdd {
                        source,
                        version,
                        choice,
                    } = request
                    else {
                        return Vec::new();
                    };
                    self.present_add_plan(*plan, source, version, choice)
                }
                JobOutcome::VersionPreview(plan) => {
                    if !matches!(self.mode, ViewMode::List) {
                        return Vec::new();
                    }
                    self.open_confirm(
                        format!("Change version target: {}", plan.id),
                        None,
                        vec![
                            format!("Declaration: {}", plan.declaration.display()),
                            format!("Source: {}", plan.source),
                            format!("Old target: {}", plan.old_target),
                            format!("New target: {}", plan.new_target),
                            format!("Old commit: {}", plan.old_head),
                            format!("New commit: {}", plan.new_head),
                            format!("Resolved version: {}", plan.resolved_version),
                        ],
                        JobRequest::ApplyVersion { plan },
                    );
                    Vec::new()
                }
                JobOutcome::CleanDryRun(report) => {
                    if !matches!(self.mode, ViewMode::List) {
                        return Vec::new();
                    }
                    if report.removed_dirs.is_empty() {
                        self.status = "Store is clean".into();
                        self.status_tone = Tone::Ok;
                        return Vec::new();
                    }
                    let lines: Vec<String> = report
                        .removed_dirs
                        .iter()
                        .map(|p| format!("Remove: {}", p.display()))
                        .collect();
                    self.open_confirm(
                        format!("Clean {} unused dir(s)", report.removed_dirs.len()),
                        Some("Permanently deletes unused plugin checkouts.".into()),
                        lines,
                        JobRequest::Clean {
                            expected_dirs: report.removed_dirs,
                        },
                    );
                    Vec::new()
                }
                _ => Vec::new(),
            },
        }
    }

    fn present_add_plan(
        &mut self,
        plan: AddPlan,
        source: String,
        version: Option<String>,
        choice: AddChoice,
    ) -> Vec<Effect> {
        let requested = source
            .parse::<crate::model::source::PluginSource>()
            .map(|parsed| parsed.canonical_string())
            .unwrap_or_else(|_| source.clone());
        if plan.source != requested {
            self.status = "add plan: plan source does not match the requested source".into();
            self.status_tone = Tone::Danger;
            self.dirty = true;
            return Vec::new();
        }
        if plan.selection == "ambiguous" && !plan.alternatives.is_empty() {
            self.mode = ViewMode::AddChoice {
                plan: Box::new(plan),
                version,
                selected: 0,
            };
            self.status = "Choose how to load this plugin".into();
            self.status_tone = Tone::Warn;
            self.dirty = true;
            return Vec::new();
        }
        if !plan.can_apply() {
            self.status = if plan.warnings.is_empty() {
                format!("Cannot add {source}: no loadable adapter")
            } else {
                plan.warnings.join("; ")
            };
            self.status_tone = Tone::Danger;
            self.dirty = true;
            return Vec::new();
        }
        let warning = plan
            .requires_confirmation
            .then(|| "This plugin is not native. Confirm the adapter before it is added.".into());
        let mut lines = vec![
            format!("Plugin: {}", plan.id),
            format!("Source: {}", plan.source),
            format!(
                "Revision: {}",
                plan.revision.as_deref().unwrap_or("local")
            ),
            format!(
                "Adapter: {}",
                plan.adapter.as_deref().unwrap_or("-")
            ),
        ];
        if let Some(recipe) = &plan.recipe {
            lines.push(format!("Recipe: {recipe}"));
        }
        if let Some(main) = &plan.main {
            lines.push(format!("Main: {main}"));
        }
        if let Some(entry) = &plan.entry {
            lines.push(format!("Entry: {entry}"));
        }
        if let Some(init) = &plan.init {
            lines.push(format!("Init: {init}"));
        }
        lines.push(format!("Selection: {}", plan.selection));
        if let Some(version) = &version {
            lines.push(format!("Version: {version}"));
        }
        for warning_line in &plan.warnings {
            lines.push(format!("Warning: {warning_line}"));
        }
        lines.push(format!("Plan: {}", plan.plan_hash));
        lines.push("Adds this plugin to plugins.toml and syncs.".into());
        let plan_hash = plan.plan_hash.clone();
        let id = plan.id.clone();
        self.open_confirm(
            format!("Add {id}"),
            warning,
            lines,
            JobRequest::Add {
                source,
                version,
                choice,
                plan_hash,
            },
        );
        Vec::new()
    }

    fn handle_add_choice_key(&mut self, key: &str) -> Vec<Effect> {
        let ViewMode::AddChoice {
            plan,
            version,
            selected,
        } = &mut self.mode
        else {
            return Vec::new();
        };
        match key {
            "esc" | "n" => {
                self.mode = ViewMode::List;
                self.status = "Cancelled".into();
                self.status_tone = Tone::Muted;
                self.dirty = true;
                Vec::new()
            }
            "j" | "down" => {
                if *selected + 1 < plan.alternatives.len() {
                    *selected += 1;
                    self.dirty = true;
                }
                Vec::new()
            }
            "k" | "up" => {
                *selected = selected.saturating_sub(1);
                self.dirty = true;
                Vec::new()
            }
            "enter" => {
                let Some(alt) = plan.alternatives.get(*selected) else {
                    return Vec::new();
                };
                let source = plan.source.clone();
                let choice = AddChoice {
                    adapter: Some(alt.adapter.clone()),
                    recipe: None,
                    main: alt.main.clone(),
                    entry: alt.entry.clone(),
                    init: None,
                };
                let version = version.clone();
                self.mode = ViewMode::List;
                self.start_query(JobRequest::PreviewAdd {
                    source,
                    version,
                    choice,
                })
            }
            _ => Vec::new(),
        }
    }

    fn finish_write(
        &mut self,
        request: JobRequest,
        result: Result<JobOutcome, JobFailure>,
    ) -> Vec<Effect> {
        self.dirty = true;
        match result {
            Err(err) => {
                self.status = if matches!(
                    err,
                    JobFailure::Command {
                        post_commit: true,
                        ..
                    }
                ) {
                    err.message()
                } else {
                    format!("{}: {}", request.label(), err.message())
                };
                self.status_tone = Tone::Danger;
                self.log.push("stderr", &self.status, Tone::Danger);
                if let JobRequest::Build { target_id, force, .. } = request {
                    self.retry_build = Some(JobRequest::BuildPlan { target_id, force });
                }
                let mut effects = self.start_query(JobRequest::List);
                effects.push(Effect::PersistState(self.persisted_state()));
                effects
            }
            Ok(outcome) => {
                match outcome {
                    JobOutcome::Build(report) => {
                        self.build_review
                            .retain(|id| !report.built.iter().any(|p| p.id == *id));
                        self.status = format!("build complete ({} built)", report.built.len());
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Sync(report) => {
                        self.reported_pending = Some(report.pending_builds);
                        self.status = format!("sync complete ({} synced)", report.synced.len());
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Update(report) => {
                        self.reported_pending = Some(report.pending_builds);
                        self.status = match &request {
                            JobRequest::ApplyVersion { plan } => {
                                format!("{} now tracks {}", plan.id, plan.new_target)
                            }
                            JobRequest::ApplyUpdate { ids, .. } => {
                                for id in ids {
                                    self.marks.remove(id);
                                }
                                let changed = report.updated.iter().filter(|e| e.changed).count();
                                format!("update complete ({changed} updated)")
                            }
                            _ => {
                                let changed = report.updated.iter().filter(|e| e.changed).count();
                                format!("update complete ({changed} updated)")
                            }
                        };
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::FlagUpdated { id, action, .. } => {
                        self.status = match action.as_str() {
                            "disable" => format!("{id} disabled"),
                            "enable" => format!("enable complete ({id})"),
                            "pin" => format!("{id} pinned"),
                            "unpin" => format!("{id} unpinned"),
                            other => format!("{other} complete ({id})"),
                        };
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Removed { ids, .. } => {
                        for id in &ids {
                            self.marks.remove(id);
                        }
                        self.status = format!("removed {}", ids.join(", "));
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Added { source, report } => {
                        self.reported_pending = Some(report.pending_builds);
                        self.status = format!("added {source}");
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Cleaned(report) => {
                        self.status = format!("cleaned {} dir(s)", report.removed_dirs.len());
                        self.status_tone = Tone::Ok;
                    }
                    JobOutcome::Restored(report) => {
                        self.status = if report.needs_build {
                            format!(
                                "restored {} to {} (needs build)",
                                report.plugin_id,
                                short_rev(&report.new_rev)
                            )
                        } else {
                            format!(
                                "restored {} to {}",
                                report.plugin_id,
                                short_rev(&report.new_rev)
                            )
                        };
                        self.status_tone = if report.needs_build {
                            Tone::Warn
                        } else {
                            Tone::Ok
                        };
                    }
                    JobOutcome::RolledBack(_) => {
                        self.status = "rollback complete".into();
                        self.status_tone = Tone::Ok;
                    }
                    _ => {
                        self.status = format!("{} complete", request.label());
                        self.status_tone = Tone::Ok;
                    }
                }
                if self.reported_pending.is_some() {
                    self.build_review.clear();
                    self.retry_build = None;
                }
                self.log.push("status", &self.status, self.status_tone);
                self.outdated.clear();
                let mut effects = self.start_query(JobRequest::List);
                effects.push(Effect::PersistState(self.persisted_state()));
                effects
            }
        }
    }

    pub fn render_view(&self) -> Node {
        let (status, status_tone) = self.header_status();
        let readonly_badge = match (self.config_readonly, self.lockfile_readonly) {
            (true, _) => Some("read-only config".into()),
            (false, true) => Some("read-only lock".into()),
            _ => None,
        };
        let (body, footer, mut hints) = match &self.mode {
            ViewMode::List => self.render_list_or_split(),
            ViewMode::Details { scroll } => (
                self.render_details(*scroll, self.viewport.width),
                "Plugin details".into(),
                vec![
                    KeyHint::new("?", "Actions"),
                    KeyHint::new("j/k", "Scroll"),
                    KeyHint::new("Esc", "Back"),
                ],
            ),
            ViewMode::Actions { selected, .. } => self.render_actions(*selected),
            ViewMode::Help { scroll } => (
                self.render_help(*scroll),
                "Keyboard shortcuts".into(),
                vec![KeyHint::new("Esc", "Back")],
            ),
            ViewMode::Log => (
                self.render_log(),
                if self.log.follow {
                    "Follow".into()
                } else if self.log.paused_new > 0 {
                    format!("Paused · {} new", self.log.paused_new)
                } else {
                    "Paused".into()
                },
                vec![
                    KeyHint::new("j/k", "Scroll"),
                    KeyHint::new("G", "Follow"),
                    KeyHint::new("Space", "Pause/Follow"),
                    KeyHint::new("Esc", "Back"),
                    KeyHint::new("q", "Close"),
                ],
            ),
            ViewMode::Doctor { scroll } => (
                self.render_doctor(*scroll),
                "Environment diagnostics".into(),
                vec![KeyHint::new("r", "Re-run"), KeyHint::new("Esc", "Back")],
            ),
            ViewMode::Services { scroll } => (
                self.render_services(*scroll),
                "Managed services".into(),
                vec![KeyHint::new("r", "Refresh"), KeyHint::new("Esc", "Back")],
            ),
            ViewMode::History {
                selected,
                details_scroll,
            } => self.render_history(*selected, *details_scroll),
            ViewMode::HistoryDetails { selected, scroll } => {
                let mut hints = vec![KeyHint::new("j/k", "Scroll"), KeyHint::new("Esc", "Back")];
                if self.selected_history_change(*selected).is_some_and(|(_, c)| c.old_lock.is_some()) {
                    hints.insert(0, KeyHint::new("R", "Preview restore"));
                }
                (
                    self.render_history_details(*selected, *scroll, self.viewport.width),
                    "History details".into(),
                    hints,
                )
            }
            ViewMode::Prompt(p) if p.kind == PromptKind::Search => {
                let (body, _, _) = self.render_list_or_split();
                (
                    body,
                    format!(" /{}▌", p.value),
                    vec![
                        KeyHint::new("Enter", "Apply"),
                        KeyHint::new("Esc", "Cancel"),
                    ],
                )
            }
            ViewMode::AddChoice {
                plan,
                selected,
                ..
            } => {
                let rows = plan
                    .alternatives
                    .iter()
                    .enumerate()
                    .map(|(index, alt)| {
                        let detail = alt
                            .entry
                            .as_deref()
                            .or(alt.main.as_deref())
                            .unwrap_or("");
                        TableRow {
                            id: index.to_string(),
                            selected: index == *selected,
                            marked: false,
                            cells: vec![
                                StyledSpan {
                                    text: alt.adapter.clone(),
                                    tone: Tone::Strong,
                                },
                                StyledSpan {
                                    text: detail.to_string(),
                                    tone: Tone::Default,
                                },
                                StyledSpan {
                                    text: alt.reason.clone(),
                                    tone: Tone::Muted,
                                },
                            ],
                        }
                    })
                    .collect();
                (
                    Node::Table {
                        summary: format!("Choose adapter for {}", plan.id),
                        headers: "  ADAPTER  TARGET  REASON".into(),
                        rows,
                        empty: None,
                    },
                    "Ambiguous plugin layout".into(),
                    vec![
                        KeyHint::new("Enter", "Use adapter"),
                        KeyHint::new("Esc", "Cancel"),
                    ],
                )
            }
            ViewMode::Prompt(p) => (
                Node::Prompt {
                    title: p.title.clone(),
                    label: p.label.clone(),
                    value: p.value.clone(),
                    placeholder: p.placeholder.clone(),
                    help: p.help.clone(),
                },
                p.help.clone(),
                vec![
                    KeyHint::new("Enter", "Apply"),
                    KeyHint::new("Esc", "Cancel"),
                ],
            ),
            ViewMode::Confirm(c) => {
                let height = self.confirm_body_rows();
                let reviewed = c.reviewed(height) && self.write_job.is_none();
                let mut hints = vec![
                    KeyHint::new("n", "Cancel"),
                    KeyHint::new("j/k", "Scroll"),
                    KeyHint::new("q", "Close"),
                ];
                if !c.diff_candidates.is_empty() {
                    hints.insert(0, KeyHint::new("d", "Diff"));
                }
                if reviewed {
                    hints.insert(0, KeyHint::new("y", "Confirm"));
                }
                (
                    Node::Confirm {
                        title: c.title.clone(),
                        lines: c.rows.iter().skip(c.scroll).take(height).cloned().collect(),
                    },
                    format!(
                        "Review  {} / {}",
                        (c.scroll + height).min(c.rows.len()),
                        c.rows.len()
                    ),
                    hints,
                )
            }
            ViewMode::PatchDiff(patch) => self.render_patch_diff(patch),
        };

        if matches!(self.mode, ViewMode::Log)
            && self.retry_build.is_some()
            && self.write_job.is_none()
        {
            hints.insert(0, KeyHint::new("w", "Review retry"));
        }
        Node::Page {
            title: "rexipe".into(),
            status,
            status_tone,
            readonly_badge,
            action_bar: self.has_action_bar().then(|| {
                if self.viewport.width >= 48 {
                    "s Sync config   o Check updates   U Update all".into()
                } else if self.viewport.width >= 33 {
                    "s Sync   o Check   U Update all".into()
                } else {
                    "s Sync   o Check".into()
                }
            }),
            body: Box::new(body),
            footer,
            hints,
        }
    }

    fn header_status(&self) -> (String, Tone) {
        if let Some(w) = &self.write_job {
            let detail = w
                .stage_hint
                .as_deref()
                .map(|s| format!("Writing ({s})..."))
                .unwrap_or_else(|| format!("Writing: {}...", w.request.label()));
            return (detail, Tone::Warn);
        }
        if let Some(q) = &self.query_job {
            if q.cancelling {
                return ("Cancelling...".into(), Tone::Muted);
            }
            let detail = q
                .stage_hint
                .as_deref()
                .map(|s| format!("{}: {s}...", q.request.label()))
                .unwrap_or_else(|| format!("{}...", q.request.label()));
            return (detail, Tone::Accent);
        }
        (self.status.clone(), self.status_tone)
    }

    fn has_action_bar(&self) -> bool {
        matches!(self.mode, ViewMode::List) && self.viewport.height >= 7
    }

    fn page_body_height(&self) -> usize {
        self.viewport.body_height() - usize::from(self.has_action_bar())
    }

    fn render_list_or_split(&self) -> (Node, String, Vec<KeyHint>) {
        let width = self.viewport.width;
        let wide = self.viewport.is_wide() && self.selected_plugin().is_some();
        let left_width = if wide { width / 2 } else { width };
        let table = self.render_table(left_width as usize);
        let body = if wide {
            Node::Split {
                left_width,
                focus: if self.details_scroll.is_some() {
                    SplitFocus::Right
                } else {
                    SplitFocus::Left
                },
                left: Box::new(table),
                right: Box::new(
                    self.render_details(self.details_scroll.unwrap_or(0), width - left_width - 1),
                ),
            }
        } else {
            table
        };

        let mut footer_parts = vec!["r Refresh   H History   d Doctor   l Activity".to_string()];
        if !self.has_action_bar() {
            footer_parts.insert(0, "s Sync   o Check   U Update all".into());
        }
        if !self.config_readonly && !self.lockfile_readonly {
            footer_parts.insert(0, "a Add plugin".into());
        }
        if self.write_job.is_some() {
            footer_parts.insert(0, "Write continues if closed".into());
        }
        if !self.query.is_empty() {
            footer_parts.push(format!("Search: {}", self.query));
        }
        if !self.marks.is_empty() {
            footer_parts.push(format!("{} marked", self.marks.len()));
        }
        if self.action_unavailable("w", None).is_none() {
            footer_parts.insert(
                0,
                format!(
                    "w Review pending builds ({})   B Review all",
                    self.build_review.len()
                ),
            );
        }
        if let Some(check_summary) = self.update_check.footer_summary() {
            footer_parts.push(check_summary);
        }
        let footer = footer_parts.join(" · ");

        let mut hints = vec![
            KeyHint::new("q", "Close"),
            KeyHint::new("?", "Actions"),
            KeyHint::new("/", "Search"),
            KeyHint::new("f", "Filter"),
            KeyHint::new("Enter", "Details"),
            KeyHint::new(
                "j/k",
                if self.details_scroll.is_some() {
                    "Scroll details"
                } else {
                    "Move"
                },
            ),
        ];
        if wide {
            hints.push(KeyHint::new(
                "Tab",
                if self.details_scroll.is_some() {
                    "Focus list"
                } else {
                    "Focus details"
                },
            ));
        }
        if self.query_job.as_ref().is_some_and(|job| !job.cancelling) {
            hints.insert(1, KeyHint::new("c", "Cancel"));
        }
        (body, footer, hints)
    }

    fn render_table(&self, width: usize) -> Node {
        let visible = self.visible_plugins();
        let selected_id = self.selected_id.as_deref();
        let height = self.page_body_height().saturating_sub(2);
        let selected = visible
            .iter()
            .position(|p| Some(p.id.as_str()) == selected_id)
            .unwrap_or(0);
        let start = selected
            .saturating_sub(height / 2)
            .min(visible.len().saturating_sub(height));
        let show_daemon = width >= 43 && self.plugins.iter().any(|p| p.daemon.is_some());
        let show_runtime = width >= if show_daemon { 49 } else { 37 };
        let show_version = width >= if show_daemon { 68 } else { 56 };
        let status_width = if width < 36 {
            9
        } else if show_runtime && !show_version {
            13
        } else {
            17
        };
        let name_width = width.saturating_sub(
            7 + status_width
                + usize::from(show_daemon) * 12
                + usize::from(show_version) * 11
                + usize::from(show_runtime) * 15,
        );
        let mut columns = vec![("PLUGIN", name_width), ("STATUS", status_width)];
        if show_daemon {
            columns.push(("DAEMON", 11));
        }
        if show_runtime {
            columns.push(("RUNTIME", 14));
        }
        if show_version {
            columns.push(("VERSION", 10));
        }
        let headers = format!(
            "      {}",
            columns
                .iter()
                .map(|(name, width)| pad_cells(name, *width))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let rows = visible
            .iter()
            .skip(start)
            .take(height)
            .map(|p| {
                let (status, tone) = self.plugin_status_badge(p);
                let version = p
                    .locked_version
                    .as_deref()
                    .or_else(|| p.locked_rev.as_deref().map(short_rev))
                    .unwrap_or("-");
                let mut cells = vec![(p.id.as_str(), Tone::Strong), (status.as_str(), tone)];
                if show_daemon {
                    cells.push(
                        p.daemon
                            .as_ref()
                            .map_or(("-", Tone::Muted), |d| daemon_badge(d.state)),
                    );
                }
                if show_runtime {
                    let (label, tone, _) = self.runtime_status(p);
                    cells.push((label, tone));
                }
                if show_version {
                    cells.push((version, Tone::Muted));
                }
                TableRow {
                    id: p.id.clone(),
                    selected: Some(p.id.as_str()) == selected_id,
                    marked: self.marks.contains(&p.id),
                    cells: cells
                        .into_iter()
                        .zip(&columns)
                        .map(|((value, tone), (_, width))| {
                            StyledSpan::styled(pad_cells(value, *width), tone)
                        })
                        .collect(),
                }
            })
            .collect();
        let empty = if visible.is_empty() {
            let (title, detail) = if self.plugins.is_empty() {
                if self.query_job.is_some() {
                    ("Loading plugins…", "")
                } else if self.status_tone == Tone::Danger {
                    (
                        "Unable to load plugins",
                        "Press r to retry or d for diagnostics.",
                    )
                } else if self.config_readonly || self.lockfile_readonly {
                    (
                        "No plugins yet",
                        "Edit the managed configuration, then sync.",
                    )
                } else {
                    ("No plugins yet", "Press a to add a plugin.")
                }
            } else {
                ("No matches", "Press Esc to clear filter and search.")
            };
            Some(EmptyState {
                title: title.into(),
                detail: detail.into(),
            })
        } else {
            None
        };
        Node::Table {
            summary: format!(
                "{}/{} plugins · {}",
                visible.len(),
                self.plugins.len(),
                self.filter.label()
            ),
            headers,
            rows,
            empty,
        }
    }

    fn plugin_status_badge(&self, item: &PluginListItem) -> (String, Tone) {
        if let Some(phase) = self.plugin_phases.get(&item.id) {
            if phase.active {
                return (format!("{}...", phase.stage), Tone::Accent);
            }
            if phase.failed {
                return (format!("{} failed", phase.stage), Tone::Danger);
            }
        }
        let mut tags = Vec::new();
        let mut tone = Tone::Ok;
        if !item.enabled {
            tags.push("disabled");
            tone = Tone::Muted;
        }
        if !item.installed {
            tags.push("not installed");
            tone = Tone::Danger;
        }
        if item.needs_build {
            tags.push("needs build");
            tone = Tone::Warn;
        }
        if self.outdated.get(&item.id).is_some_and(|e| e.outdated) {
            tags.push("outdated");
            if tone == Tone::Ok {
                tone = Tone::Warn;
            }
        }
        if item.pin {
            tags.push("pinned");
            if tone == Tone::Ok {
                tone = Tone::Accent;
            }
        }
        if item.dev {
            tags.push("dev");
        }
        if item.transitive {
            tags.push("dep");
        }
        if tags.is_empty() {
            ("installed".into(), Tone::Ok)
        } else {
            (tags.join(", "), tone)
        }
    }

    fn runtime_status(&self, item: &PluginListItem) -> (&'static str, Tone, Option<&RuntimeInfo>) {
        if self.runtime_job.is_some() {
            return ("Checking…", Tone::Muted, None);
        }
        let plugins = match &self.runtime {
            Snapshot::Unknown => return ("Unknown", Tone::Muted, None),
            Snapshot::PendingReload { .. } => return ("Pending reload", Tone::Warn, None),
            Snapshot::Current { plugins, .. } => plugins,
        };
        let Some(info) = plugins.get(&item.id) else {
            if item.needs_build {
                return ("Needs build", Tone::Warn, None);
            }
            if !item.enabled {
                return ("Disabled", Tone::Muted, None);
            }
            return ("Not loaded", Tone::Muted, None);
        };
        let (label, tone) = match info.state {
            LoadState::Registered => ("Pending", Tone::Muted),
            LoadState::Loading => ("Loading", Tone::Accent),
            LoadState::Loaded => ("Loaded", Tone::Ok),
            LoadState::Failed => ("Failed", Tone::Danger),
            LoadState::Blocked => ("Blocked", Tone::Warn),
            LoadState::Disabled => ("Disabled", Tone::Muted),
            LoadState::PendingBuild => ("Needs build", Tone::Warn),
            LoadState::Unknown => ("Unknown", Tone::Muted),
        };
        (label, tone, Some(info))
    }

    fn runtime_server(&self) -> Option<&ServerMeta> {
        match &self.runtime {
            Snapshot::Unknown => None,
            Snapshot::PendingReload { server } | Snapshot::Current { server, .. } => Some(server),
        }
    }

    fn render_details(&self, scroll: usize, width: u16) -> Node {
        let Some(item) = self.selected_plugin() else {
            return self.kv_view(
                "Details".into(),
                0,
                width,
                Vec::new(),
                vec!["No plugin selected".into()],
            );
        };

        let (status_text, status_tone) = self.plugin_status_badge(item);
        let (runtime, runtime_tone, info) = self.runtime_status(item);
        let mut items = vec![
            KvItem {
                key: "Status".into(),
                value: status_text,
                tone: status_tone,
            },
            KvItem {
                key: "Install".into(),
                value: if item.installed {
                    "installed"
                } else {
                    "missing"
                }
                .into(),
                tone: if item.installed {
                    Tone::Ok
                } else {
                    Tone::Danger
                },
            },
            KvItem {
                key: "Runtime".into(),
                value: runtime.into(),
                tone: runtime_tone,
            },
            KvItem {
                key: "Daemon".into(),
                value: item.daemon.as_ref().map_or_else(
                    || "not declared".into(),
                    |d| {
                        format!(
                            "{} ({})",
                            daemon_badge(d.state).0,
                            match d.owner {
                                DaemonOwner::External => "external",
                                DaemonOwner::Rexipe => "rexipe-managed",
                            }
                        )
                    },
                ),
                tone: item
                    .daemon
                    .as_ref()
                    .map_or(Tone::Muted, |d| daemon_badge(d.state).1),
            },
        ];
        if let Some(info) = info {
            if let Some(error) = &info.error {
                items.push(KvItem {
                    key: "Error".into(),
                    value: error.clone(),
                    tone: Tone::Danger,
                });
            }
            for conflict in &info.binding_conflicts {
                let owner = conflict
                    .owner
                    .as_deref()
                    .or(conflict.source.as_deref())
                    .unwrap_or("config");
                let mut value = format!("{} already bound by {owner}", conflict.key);
                if let Some(action) = &conflict.action {
                    value.push_str(&format!(" ({action})"));
                }
                items.push(KvItem {
                    key: "Conflict".into(),
                    value,
                    tone: Tone::Warn,
                });
            }
        }
        if let Some(server) = self.runtime_server() {
            if let Some(gen) = server.config_generation {
                items.push(KvItem {
                    key: "Rex config".into(),
                    value: format!("generation {gen}"),
                    tone: Tone::Muted,
                });
            }
        }
        items.extend([
            KvItem {
                key: "Source".into(),
                value: item.source.clone(),
                tone: Tone::Default,
            },
            KvItem {
                key: "Location".into(),
                value: item.plugin_dir.display().to_string(),
                tone: Tone::Muted,
            },
        ]);
        if let Some(branch) = &item.branch {
            items.push(KvItem {
                key: "Target".into(),
                value: format!("branch:{branch}"),
                tone: Tone::Default,
            });
        }
        if let Some(ver) = item.locked_version.as_deref().or(item.version.as_deref()) {
            items.push(KvItem {
                key: "Version".into(),
                value: ver.to_string(),
                tone: Tone::Default,
            });
        }
        if let Some(rev) = &item.locked_rev {
            items.push(KvItem {
                key: "Revision".into(),
                value: short_rev(rev).to_string(),
                tone: Tone::Muted,
            });
        }
        if let Some(adapter) = &item.adapter {
            items.push(KvItem {
                key: "Adapter".into(),
                value: adapter.clone(),
                tone: Tone::Default,
            });
        }
        let build_steps = item.effective_build_steps();
        if !build_steps.is_empty() {
            let status = match item.build_status {
                crate::build_state::BuildStatus::NotRequired => None,
                crate::build_state::BuildStatus::PendingBuild => Some(("Needs local build", Tone::Warn)),
                crate::build_state::BuildStatus::BuiltUnverified => Some(("Built locally · no declared outputs", Tone::Muted)),
                crate::build_state::BuildStatus::ArtifactsVerified => Some(("Local outputs present", Tone::Ok)),
            };
            if let Some((value, tone)) = status {
                items.push(KvItem { key: "Build status".into(), value: value.into(), tone });
            }
            if !item.missing_build_outputs.is_empty() {
                items.push(KvItem {
                    key: "Missing outputs".into(),
                    value: item.missing_build_outputs.join(", "),
                    tone: Tone::Warn,
                });
            }
            let tone = if item.needs_build {
                Tone::Warn
            } else {
                Tone::Default
            };
            if build_steps.len() > 1 {
                let total = build_steps.len();
                for (idx, step) in build_steps.iter().enumerate() {
                    items.push(KvItem {
                        key: format!("Build {}/{total}", idx + 1),
                        value: (*step).to_string(),
                        tone,
                    });
                }
            } else {
                items.push(KvItem {
                    key: "Build".into(),
                    value: build_steps[0].to_string(),
                    tone,
                });
            }
        }
        if !item.blocks.is_empty() {
            items.push(KvItem {
                key: "Blocks".into(),
                value: item.blocks.join(", "),
                tone: Tone::Accent,
            });
        }
        if !item.deps.is_empty() {
            items.push(KvItem {
                key: "Deps".into(),
                value: item.deps.join(", "),
                tone: Tone::Muted,
            });
        }
        if let Some(obs) = self.observability.get(&item.id) {
            items.extend(obs.detail_items());
        } else if let Some(info) = info {
            let obs = RuntimeObservability {
                load_phase: info.load_phase.clone(),
                load_ms: info.load_ms,
                timing_source: info.timing_source,
                actions: info.actions.clone(),
            };
            items.extend(obs.detail_items());
        }

        if let Some(phase) = self.plugin_phases.get(&item.id) {
            let (value, tone) = if phase.active {
                (format!("{}...", phase.stage), Tone::Accent)
            } else if phase.failed {
                let detail = phase.detail.as_deref().unwrap_or("failed");
                (format!("{} ({detail})", phase.stage), Tone::Danger)
            } else {
                let detail = phase.detail.as_deref().unwrap_or("ok");
                (format!("{}: {detail}", phase.stage), Tone::Ok)
            };
            items.push(KvItem {
                key: "Phase".into(),
                value,
                tone,
            });
        }

        let mut extra_lines = Vec::new();
        if let Some(out) = self.outdated.get(&item.id) {
            if out.outdated {
                extra_lines.push(format!(
                    "Update available: {} -> {}",
                    out.current_rev.as_deref().map(short_rev).unwrap_or("-"),
                    out.latest_rev.as_deref().map(short_rev).unwrap_or("-")
                ));
                for c in &out.commits {
                    extra_lines.push(format!("  {c}"));
                }
            }
        }

        self.kv_view(
            format!("Details   {}", item.id),
            scroll,
            width,
            items,
            extra_lines,
        )
    }

    fn render_patch_diff(&self, patch: &PatchDiffState) -> (Node, String, Vec<KeyHint>) {
        let width = self.viewport.width.saturating_sub(2).max(1) as usize;
        let height = self.page_body_height().saturating_sub(1);
        let cand = patch.selected_candidate();
        let total = patch.candidates().len();
        let position_tag = if total > 1 {
            format!(" ({}/{total})", patch.selected + 1)
        } else {
            String::new()
        };
        let title = format!(
            "Patch  {}{}  {} -> {} ({})",
            cand.id,
            position_tag,
            short_rev(&cand.from),
            short_rev(&cand.to),
            cand.resolved_version
        );

        let fallback;
        let (rows, state_label): (&[LogLine], &str) = if patch.wrapped_width == width {
            (&patch.wrapped_rows, patch.state_label)
        } else {
            fallback = build_patch_rows(cand, &patch.current, width);
            (&fallback.0, fallback.1)
        };

        let total_rows = rows.len();
        let scroll = patch.scroll.min(total_rows.saturating_sub(height));
        let visible_end = (scroll + height).min(total_rows);
        let footer = format!(
            "Patch  {visible_end} / {total_rows} · {state_label}{}",
            if total > 1 {
                format!(" · Candidate {}/{total}", patch.selected + 1)
            } else {
                String::new()
            }
        );

        let mut hints = vec![KeyHint::new("j/k", "Scroll")];
        if total > 1 {
            hints.push(KeyHint::new("n/p", "Next/Prev"));
        }
        if matches!(patch.current, PatchLoadState::Error(_)) {
            hints.push(KeyHint::new("r", "Retry"));
        } else if self
            .query_job
            .as_ref()
            .is_some_and(|job| matches!(job.request, JobRequest::UpdateDiff { .. }) && !job.cancelling)
        {
            hints.push(KeyHint::new("c", "Cancel"));
        }
        hints.push(KeyHint::new("Esc", "Back to review"));

        (
            Node::KvList {
                title,
                scroll,
                total_rows,
                lines: rows[scroll..visible_end].to_vec(),
            },
            footer,
            hints,
        )
    }

    fn render_log(&self) -> Node {
        let rows = self.log_body_rows();
        let position = if self.log.follow {
            self.log.max_scroll(rows)
        } else {
            self.log.scroll.min(self.log.max_scroll(rows))
        };
        let lines: Vec<LogLine> = self
            .log
            .entries
            .iter()
            .flat_map(|entry| &entry.rows)
            .skip(position)
            .take(rows)
            .cloned()
            .collect();
        Node::LogView {
            title: self.log.title.clone(),
            follow: self.log.follow,
            lines,
            position,
            paused_new: self.log.paused_new,
            dropped: self.log.dropped,
        }
    }

    fn render_doctor(&self, scroll: usize) -> Node {
        let Some(report) = &self.doctor else {
            return self.kv_view(
                "Diagnostics".into(),
                0,
                self.viewport.width,
                Vec::new(),
                vec!["Running diagnostics...".into()],
            );
        };
        let mut items = vec![
            KvItem {
                key: "Config".into(),
                value: if report.config_exists {
                    "ok"
                } else {
                    "missing"
                }
                .into(),
                tone: if report.config_exists {
                    Tone::Ok
                } else {
                    Tone::Danger
                },
            },
        ];
        if let Some(source) = &report.install_source {
            let label = match source.as_str() {
                "nix" => "Nix (nixpkgs / flake)",
                "cargo" => "Cargo (~/.cargo/bin)",
                "release_installer" => "Release installer (~/.local/bin)",
                "homebrew" => "Homebrew",
                "source_checkout" => "Source checkout (target)",
                _ => source.as_str(),
            };
            items.push(KvItem {
                key: "Install source".into(),
                value: label.to_string(),
                tone: Tone::Default,
            });
        }
        if let Some(exe) = &report.exe_path {
            items.push(KvItem {
                key: "CLI binary".into(),
                value: exe.display().to_string(),
                tone: Tone::Muted,
            });
        }
        items.extend([
            KvItem {
                key: "Lockfile".into(),
                value: if report.lockfile_exists {
                    "ok"
                } else {
                    "missing"
                }
                .into(),
                tone: if report.lockfile_exists {
                    Tone::Ok
                } else {
                    Tone::Warn
                },
            },
            KvItem {
                key: "Git".into(),
                value: if report.git_available {
                    "available"
                } else {
                    "missing"
                }
                .into(),
                tone: if report.git_available {
                    Tone::Ok
                } else {
                    Tone::Danger
                },
            },
            KvItem {
                key: "Rex".into(),
                value: match (report.rex_available, report.rex_api_revision) {
                    (true, Some(rev)) => format!("available (API {rev})"),
                    (true, None) => "available".into(),
                    (false, _) => "missing".into(),
                },
                tone: if report.rex_available {
                    Tone::Ok
                } else {
                    Tone::Danger
                },
            },
        ]);
        let mut extra_lines = Vec::new();
        if report.issues.is_empty() && report.missing_bins.is_empty() {
            items.push(KvItem {
                key: "Result".into(),
                value: "No issues found".into(),
                tone: Tone::Ok,
            });
        } else {
            for bin in &report.missing_bins {
                extra_lines.push(format!("Missing binary: {bin}"));
            }
            for issue in &report.issues {
                extra_lines.push(format!("Issue: {issue}"));
            }
        }
        self.kv_view(
            "Diagnostics".into(),
            scroll,
            self.viewport.width,
            items,
            extra_lines,
        )
    }

    fn render_services(&self, scroll: usize) -> Node {
        let mut items = Vec::new();
        if self.services.is_empty() {
            items.push(KvItem {
                key: "Services".into(),
                value: "No services configured".into(),
                tone: Tone::Muted,
            });
        } else {
            for svc in &self.services {
                let state = if svc.active {
                    "active"
                } else if svc.installed {
                    "stopped"
                } else {
                    "not installed"
                };
                items.push(KvItem {
                    key: svc.id.clone(),
                    value: format!("{state} ({}) · {}", svc.kind, svc.unit_path.display()),
                    tone: if svc.active { Tone::Ok } else { Tone::Muted },
                });
            }
        }
        self.kv_view(
            "Services".into(),
            scroll,
            self.viewport.width,
            items,
            Vec::new(),
        )
    }

    fn render_history(
        &self,
        selected: usize,
        details_scroll: Option<usize>,
    ) -> (Node, String, Vec<KeyHint>) {
        let rows = self.history_rows();
        let clamped = if rows.is_empty() {
            0
        } else {
            selected.min(rows.len() - 1)
        };
        let width = self.viewport.width;
        let wide = self.viewport.is_wide() && !rows.is_empty();
        let left_width = if wide { width / 2 } else { width };
        let table = self.render_history_table(clamped, left_width as usize);
        let body = if wide {
            Node::Split {
                left_width,
                focus: if details_scroll.is_some() {
                    SplitFocus::Right
                } else {
                    SplitFocus::Left
                },
                left: Box::new(table),
                right: Box::new(self.render_history_details(
                    clamped,
                    details_scroll.unwrap_or(0),
                    width - left_width - 1,
                )),
            }
        } else {
            table
        };

        let mut hints = vec![
            KeyHint::new("Enter", "Details"),
            KeyHint::new("r", "Refresh"),
            KeyHint::new("Esc", "Back"),
        ];
        if rows
            .get(clamped)
            .is_some_and(|(_, change)| change.old_lock.is_some())
        {
            hints.insert(0, KeyHint::new("R", "Preview restore"));
        }
        if wide {
            hints.push(KeyHint::new(
                "Tab",
                if details_scroll.is_some() {
                    "Focus list"
                } else {
                    "Focus details"
                },
            ));
        }
        let footer = match self.history.as_ref().and_then(|h| h.warning.as_ref()) {
            Some(warning) => format!("History warning: {}", warning.message),
            None => format!(
                "Committed update history ({} record(s), limit {})",
                rows.len(),
                self.history.as_ref().map_or(200, |h| h.limit)
            ),
        };
        (body, footer, hints)
    }

    fn render_history_table(&self, selected: usize, width: usize) -> Node {
        let rows = self.history_rows();
        let height = self.page_body_height().saturating_sub(2);
        let start = selected
            .saturating_sub(height / 2)
            .min(rows.len().saturating_sub(height));
        let op_width = 14usize;
        let rev_width = if width >= 54 { 19usize } else { 11usize };
        let id_width = 5usize;
        let name_width = width
            .saturating_sub(8 + id_width + op_width + rev_width)
            .max(8);
        let columns = [
            ("ID", id_width),
            ("PLUGIN", name_width),
            ("OP", op_width),
            ("REV", rev_width),
        ];
        let headers = format!(
            "      {}",
            columns
                .iter()
                .map(|(name, col_w)| pad_cells(name, *col_w))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let table_rows = rows
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(idx, (entry, change))| {
                let old_short = change.old_rev().map(short_rev).unwrap_or("none");
                let new_short = change.new_rev().map(short_rev).unwrap_or("removed");
                let rev_cell = format!("{old_short}->{new_short}");
                let op_tone = match entry.outcome {
                    HistoryOutcome::Committed => Tone::Accent,
                    HistoryOutcome::CommittedCleanupFailed => Tone::Warn,
                };
                let cells = [
                    (format!("#{}", entry.id), Tone::Muted),
                    (change.id.to_string(), Tone::Strong),
                    (entry.operation.as_str().to_string(), op_tone),
                    (rev_cell, Tone::Default),
                ];
                TableRow {
                    id: format!("{}:{}", entry.id, change.id),
                    selected: idx == selected,
                    marked: false,
                    cells: cells
                        .into_iter()
                        .zip(columns)
                        .map(|((value, tone), (_, col_w))| {
                            StyledSpan::styled(pad_cells(&value, col_w), tone)
                        })
                        .collect(),
                }
            })
            .collect();
        let empty = if rows.is_empty() {
            let (title, detail) = match self.history.as_ref().and_then(|h| h.warning.as_ref()) {
                Some(warning) => ("History file malformed", warning.message.as_str()),
                None => (
                    "No committed history yet",
                    "Successful updates, version changes, and restores appear here.",
                ),
            };
            Some(EmptyState {
                title: title.into(),
                detail: detail.into(),
            })
        } else {
            None
        };
        Node::Table {
            summary: format!("{} history change(s)", rows.len()),
            headers,
            rows: table_rows,
            empty,
        }
    }

    fn render_history_details(&self, selected: usize, scroll: usize, width: u16) -> Node {
        let Some((entry, change)) = self.selected_history_change(selected) else {
            return self.kv_view(
                "History details".into(),
                0,
                width,
                Vec::new(),
                vec!["No history record selected".into()],
            );
        };
        let mut items = vec![
            KvItem {
                key: "Entry".into(),
                value: format!("#{}", entry.id),
                tone: Tone::Strong,
            },
            KvItem {
                key: "Plugin".into(),
                value: change.id.to_string(),
                tone: Tone::Strong,
            },
            KvItem {
                key: "Operation".into(),
                value: entry.operation.as_str().into(),
                tone: Tone::Accent,
            },
            KvItem {
                key: "Outcome".into(),
                value: entry.outcome.as_str().into(),
                tone: match entry.outcome {
                    HistoryOutcome::Committed => Tone::Ok,
                    HistoryOutcome::CommittedCleanupFailed => Tone::Warn,
                },
            },
            KvItem {
                key: "Timestamp".into(),
                value: entry.timestamp_unix.to_string(),
                tone: Tone::Muted,
            },
            KvItem {
                key: "Reloaded".into(),
                value: if entry.reloaded { "yes" } else { "no" }.into(),
                tone: Tone::Default,
            },
            KvItem {
                key: "Old rev".into(),
                value: change
                    .old_rev()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "none".into()),
                tone: Tone::Muted,
            },
            KvItem {
                key: "New rev".into(),
                value: change
                    .new_rev()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "removed".into()),
                tone: Tone::Default,
            },
        ];
        if let Some(old_ver) = change
            .old_lock
            .as_ref()
            .map(|e| e.resolved_version.as_str())
            .filter(|v| !v.is_empty())
        {
            items.push(KvItem {
                key: "Old ver".into(),
                value: old_ver.into(),
                tone: Tone::Muted,
            });
        }
        if let Some(new_ver) = change
            .new_lock
            .as_ref()
            .map(|e| e.resolved_version.as_str())
            .filter(|v| !v.is_empty())
        {
            items.push(KvItem {
                key: "New ver".into(),
                value: new_ver.into(),
                tone: Tone::Default,
            });
        }
        if let Some(old_target) = change.old_target() {
            items.push(KvItem {
                key: "Old target".into(),
                value: old_target.to_string(),
                tone: Tone::Muted,
            });
        }
        if let Some(new_target) = change.new_target() {
            items.push(KvItem {
                key: "New target".into(),
                value: new_target.to_string(),
                tone: Tone::Default,
            });
        }
        if let Some(decl) = &change.declaration_change {
            items.push(KvItem {
                key: "Decl file".into(),
                value: decl.declaration.display().to_string(),
                tone: Tone::Muted,
            });
        }
        if change.needs_build {
            items.push(KvItem {
                key: "Build".into(),
                value: "pending build at commit time".into(),
                tone: Tone::Warn,
            });
        }
        let mut extra = Vec::new();
        if let Some(detail) = &entry.detail {
            extra.push(format!("Detail: {detail}"));
        }
        if entry.changes.len() > 1 {
            let others: Vec<String> = entry
                .changes
                .iter()
                .filter(|c| c.id != change.id)
                .map(|c| c.id.to_string())
                .collect();
            extra.push(format!(
                "Other plugins in #{}: {} (restore only moves {})",
                entry.id,
                others.join(", "),
                change.id
            ));
        }
        if change.old_lock.is_some() {
            extra.push("Press R to preview restoring this plugin to its previous commit.".into());
        } else {
            extra.push("Initial install record cannot be restored to an earlier commit.".into());
        }
        self.kv_view(
            format!("History   #{} {}", entry.id, change.id),
            scroll,
            width,
            items,
            extra,
        )
    }

    fn render_actions(&self, selected: usize) -> (Node, String, Vec<KeyHint>) {
        let plugin = self.selected_plugin();
        let width = self.viewport.width.saturating_sub(2) as usize;
        let height = self.viewport.body_height().saturating_sub(1);
        let scroll = selected
            .saturating_sub(height / 2)
            .min(ACTIONS.len().saturating_sub(height));
        let lines = ACTIONS
            .iter()
            .enumerate()
            .skip(scroll)
            .take(height)
            .map(|(index, &(key, label))| {
                let label = match (key, plugin) {
                    ("e", Some(p)) => {
                        if p.enabled {
                            "Disable"
                        } else {
                            "Enable"
                        }
                    }
                    ("p", Some(p)) => {
                        if p.pin {
                            "Unpin"
                        } else {
                            "Pin"
                        }
                    }
                    ("s", _) if self.config_readonly || self.lockfile_readonly => "Sync locked",
                    ("u", _) if !self.marks.is_empty() => "Update marked plugins",
                    _ => label,
                };
                let unavailable = self.action_unavailable(key, plugin);
                let focused = index == selected;
                let prefix = if focused { ">" } else { " " };
                let text = truncate_cells(&format!("{prefix} {key}  {label}"), width);
                let remaining = width.saturating_sub(display_width(&text));
                let mut spans = vec![StyledSpan::styled(
                    text,
                    if focused {
                        Tone::Accent
                    } else if unavailable.is_some() {
                        Tone::Muted
                    } else {
                        Tone::Default
                    },
                )];
                if let Some(reason) =
                    unavailable.filter(|reason| !focused && reason.len() + 2 <= remaining)
                {
                    spans.push(StyledSpan::styled(format!("  {reason}"), Tone::Muted));
                }
                LogLine { spans }
            })
            .collect();
        let unavailable = self.action_unavailable(ACTIONS[selected].0, plugin);
        let mut hints = vec![KeyHint::new("j/k", "Move"), KeyHint::new("Esc", "Back")];
        if unavailable.is_none() {
            hints.insert(0, KeyHint::new("Enter", "Run"));
        }
        (
            Node::KvList {
                title: plugin.map_or_else(|| "Actions".into(), |p| format!("Actions   {}", p.id)),
                scroll,
                total_rows: ACTIONS.len(),
                lines,
            },
            unavailable.unwrap_or("").into(),
            hints,
        )
    }

    fn render_help(&self, scroll: usize) -> Node {
        let keys = [
            ("?", "Open actions"),
            ("H", "Update history & per-plugin restore"),
            ("j/k / arrows", "Move or scroll"),
            ("Enter", "Plugin details or run action"),
            ("Tab", "Toggle details focus on wide screens"),
            ("/", "Search"),
            ("f", "Filter by status"),
            ("Space", "Mark for update or removal"),
            ("c", "Cancel query"),
            ("q", "Close"),
            ("Esc", "Back or clear filters"),
        ];
        let items = keys
            .into_iter()
            .map(|(key, value)| KvItem {
                key: key.into(),
                value: value.into(),
                tone: Tone::Default,
            })
            .collect();
        self.kv_view(
            "Keyboard shortcuts".into(),
            scroll,
            self.viewport.width,
            items,
            Vec::new(),
        )
    }

    fn kv_view(
        &self,
        title: String,
        scroll: usize,
        width: u16,
        items: Vec<KvItem>,
        extra_lines: Vec<String>,
    ) -> Node {
        let width = width.saturating_sub(2).max(1) as usize;
        let height = self.page_body_height().saturating_sub(1);
        let mut rows = Vec::new();
        let label_width = items
            .iter()
            .map(|item| crate::manager::view::display_width(&item.key))
            .max()
            .unwrap_or(0)
            .min(width / 2);
        for item in items {
            let label = format!("{}  ", pad_cells(&item.key, label_width));
            let padding = " ".repeat(label_width + 2);
            for (idx, line) in wrap_text(&item.value, width.saturating_sub(label_width + 2).max(1))
                .into_iter()
                .enumerate()
            {
                rows.push(LogLine {
                    spans: vec![
                        StyledSpan::styled(if idx == 0 { &label } else { &padding }, Tone::Muted),
                        StyledSpan::styled(line, item.tone),
                    ],
                });
            }
        }
        for line in extra_lines {
            rows.extend(wrap_text(&line, width).into_iter().map(|line| LogLine {
                spans: vec![StyledSpan::plain(line)],
            }));
        }
        let total_rows = rows.len();
        let scroll = scroll.min(total_rows.saturating_sub(height));
        Node::KvList {
            title,
            scroll,
            total_rows,
            lines: rows.into_iter().skip(scroll).take(height).collect(),
        }
    }
}

fn patch_cache_key(id: &str, from: &str, to: &str) -> (String, String, String) {
    (
        id.to_owned(),
        from.to_ascii_lowercase(),
        to.to_ascii_lowercase(),
    )
}

fn sanitize_inert_patch_line(raw: &str) -> String {
    let (mut out, clipped) =
        crate::git::sanitize_patch_line_bounded(raw, crate::git::MAX_PATCH_LINE_BYTES);
    if clipped {
        out.push_str(" [line truncated]");
    }
    out
}

fn build_patch_rows(
    cand: &DiffCandidate,
    current: &PatchLoadState,
    width: usize,
) -> (Vec<LogLine>, &'static str) {
    let mut rows: Vec<LogLine> = Vec::new();
    let mut push_line = |text: &str, tone: Tone| {
        let safe = sanitize_inert_patch_line(text);
        for wrapped in wrap_text(&safe, width) {
            if rows.len() + 1 >= MAX_PATCH_WRAPPED_ROWS {
                return true;
            }
            rows.push(LogLine {
                spans: vec![StyledSpan::styled(wrapped, tone)],
            });
        }
        false
    };

    if cand.non_fast_forward {
        push_line(
            "Non-fast-forward: removes commits from current history",
            Tone::Warn,
        );
    }

    let state_label = match current {
        PatchLoadState::Loading => {
            push_line("Loading unified diff...", Tone::Muted);
            "Loading"
        }
        PatchLoadState::Error(msg) => {
            push_line(&format!("Unable to load diff: {msg}"), Tone::Danger);
            "Error"
        }
        PatchLoadState::Loaded(diff) => {
            let binary_capped = !diff.binary_files.is_empty()
                && push_line(
                    &format!(
                        "Binary files changed ({}): {}",
                        diff.binary_files.len(),
                        diff.binary_files.join(", ")
                    ),
                    Tone::Warn,
                );
            let row_cap_hit = binary_capped || if diff.lines.is_empty() {
                push_line("No textual file changes between these commits.", Tone::Muted)
            } else {
                diff.lines.iter().any(|line| push_line(line, patch_line_tone(line)))
            };
            if diff.truncated || row_cap_hit {
                let notice = format!(
                    "[Diff truncated at {} bytes / {} lines (limit {} bytes, {} lines). Run `git -C <checkout> diff {} {}` for full patch.]",
                    diff.captured_bytes,
                    diff.lines.len(),
                    diff.byte_limit,
                    diff.line_limit,
                    short_rev(&diff.from),
                    short_rev(&diff.to),
                );
                for wrapped in wrap_text(&notice, width) {
                    rows.push(LogLine {
                        spans: vec![StyledSpan::styled(wrapped, Tone::Warn)],
                    });
                }
                "Partial diff"
            } else {
                "Full diff"
            }
        }
    };

    (rows, state_label)
}

fn patch_line_tone(line: &str) -> Tone {
    if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("diff --git ") {
        Tone::Strong
    } else if line.starts_with("@@ ") {
        Tone::Accent
    } else if line.starts_with('+') {
        Tone::Ok
    } else if line.starts_with('-') {
        Tone::Danger
    } else if line.starts_with("Binary files ") {
        Tone::Warn
    } else if line.starts_with("index ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with('\\')
    {
        Tone::Muted
    } else {
        Tone::Default
    }
}

fn daemon_badge(state: DaemonState) -> (&'static str, Tone) {
    match state {
        DaemonState::Running => ("running", Tone::Ok),
        DaemonState::Stopped => ("stopped", Tone::Warn),
        DaemonState::NotConfigured => ("not set up", Tone::Muted),
        DaemonState::Unknown => ("unknown", Tone::Warn),
    }
}

fn short_rev(rev: &str) -> &str {
    let val = rev.strip_prefix("sha256:").unwrap_or(rev);
    val.get(..8).unwrap_or(val)
}

fn update_unavailable(plugin: &PluginListItem) -> Option<&'static str> {
    if plugin.dev {
        Some("Dev override")
    } else if plugin.source.starts_with("path:") {
        Some("Local directory")
    } else if !plugin.enabled {
        Some("Plugin is disabled")
    } else if plugin.pin {
        Some("Pinned revision")
    } else if !plugin.installed {
        Some("Missing checkout")
    } else if plugin.locked_rev.is_none() {
        Some("Missing lock entry")
    } else {
        None
    }
}

fn version_target_unavailable(plugin: &PluginListItem) -> Option<&'static str> {
    if plugin.dev {
        Some("Dev override")
    } else if plugin.source.starts_with("path:") {
        Some("Local directory")
    } else if plugin.pin {
        Some("Pinned revision")
    } else if !plugin.enabled {
        Some("Plugin is disabled")
    } else if !plugin.installed {
        Some("Missing checkout")
    } else {
        None
    }
}

fn parse_version_target(input: &str) -> Result<VersionTarget, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a version or branch:name");
    }
    if let Some(branch) = trimmed.strip_prefix("branch:") {
        let branch = branch.trim();
        if branch.is_empty() {
            return Err("Branch name required after branch:");
        }
        Ok(VersionTarget::Branch(branch.to_string()))
    } else {
        Ok(VersionTarget::Version(trimmed.to_string()))
    }
}

fn normalize_key(key: &str, text: Option<&str>) -> String {
    match key {
        "shift+/" => "?".into(),
        "shift+g" => "G".into(),
        "shift+c" => "C".into(),
        "shift+r" => "R".into(),
        "shift+b" => "B".into(),
        "shift+u" => "U".into(),
        "shift+e" => "E".into(),
        "shift+d" => "D".into(),
        "shift+h" => "H".into(),
        "escape" => "esc".into(),
        "pageup" => "pgup".into(),
        "pagedown" => "pgdn".into(),
        "return" => "enter".into(),
        " " => "space".into(),
        "" => text.unwrap_or("").to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version_plugin(id: &str) -> PluginListItem {
        PluginListItem {
            id: id.into(),
            source: format!("github:example/{id}"),
            enabled: true,
            pin: false,
            dev: false,
            transitive: false,
            editable: true,
            version: Some("^1.0.0".into()),
            branch: None,
            locked_version: Some("1.0.0".into()),
            locked_rev: Some("abcdef1234567890".into()),
            adapter: Some("native".into()),
            installed: true,
            needs_build: false,
            build_status: crate::build_state::BuildStatus::NotRequired,
            missing_build_outputs: Vec::new(),
            build_cmd: None,
            build_steps: Vec::new(),
            blocks: Vec::new(),
            has_service: false,
            daemon: None,
            plugin_dir: PathBuf::from(format!("/tmp/plugins/{id}")),
            deps: Vec::new(),
        }
    }

    #[test]
    fn version_target_unavailable_reasons_cover_every_blocked_state() {
        let mut state = ManagerState::new(false, false);
        assert_eq!(state.action_unavailable("t", None), Some("Select a plugin"));

        let mut plugin = version_plugin("alpha");
        assert_eq!(state.action_unavailable("t", Some(&plugin)), None);

        plugin.transitive = true;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Dependency only")
        );
        plugin.transitive = false;

        plugin.editable = false;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Read-only declaration")
        );
        plugin.editable = true;

        plugin.source = "path:/tmp/local".into();
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Local directory")
        );
        plugin.source = "github:example/alpha".into();

        plugin.dev = true;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Dev override")
        );
        plugin.dev = false;

        plugin.pin = true;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Pinned revision")
        );
        plugin.pin = false;

        plugin.enabled = false;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Plugin is disabled")
        );
        plugin.enabled = true;

        plugin.installed = false;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Missing checkout")
        );
        plugin.installed = true;

        state.lockfile_readonly = true;
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Read-only lockfile")
        );
        state.lockfile_readonly = false;

        state.config_readonly = true;
        assert_eq!(state.action_unavailable("t", Some(&plugin)), None);
        state.config_readonly = false;

        state.write_job = Some(RunningJob {
            id: 1,
            request: JobRequest::Sync { locked: false },
            stage_hint: None,
            cancelling: false,
        });
        assert_eq!(
            state.action_unavailable("t", Some(&plugin)),
            Some("Write in progress")
        );
    }

    #[test]
    fn version_target_prompt_routes_from_list_and_details_and_validates_input() {
        let mut state = ManagerState::new(false, false);
        state.resize(120, 24);
        let mut plugin = version_plugin("alpha");
        plugin.pin = true;
        state.plugins = vec![plugin];
        state.selected_id = Some("alpha".into());

        assert!(state.handle_key("t", None).is_empty());
        assert_eq!(state.status, "Pinned revision");
        assert!(matches!(state.mode, ViewMode::List));

        state.handle_key("enter", None);
        assert!(matches!(state.mode, ViewMode::Details { .. }));
        assert!(state.handle_key("t", None).is_empty());
        assert_eq!(state.status, "Pinned revision");
        assert!(matches!(state.mode, ViewMode::Details { .. }));
        state.handle_key("esc", None);

        state.plugins[0].pin = false;
        assert!(state.handle_key("t", None).is_empty());
        let Node::Page { body, .. } = state.render_view() else {
            panic!("missing page")
        };
        let Node::Prompt {
            placeholder, value, ..
        } = *body
        else {
            panic!("missing version target prompt")
        };
        assert_eq!(value, "");
        assert!(placeholder.contains("branch:feature/name"));
        assert!(placeholder.contains("1.2.3"));

        assert!(state.handle_key("enter", None).is_empty());
        assert!(matches!(state.mode, ViewMode::Prompt(_)));
        assert_eq!(state.status, "Enter a version or branch:name");

        state.handle_key("", Some("branch:feature/name"));
        let effects = state.handle_key("enter", None);
        assert!(matches!(
            effects.as_slice(),
            [Effect::StartQuery(_, JobRequest::PreviewVersion { id, target: VersionTarget::Branch(branch) })]
                if id == "alpha" && branch == "feature/name"
        ));
        assert!(!JobRequest::PreviewVersion {
            id: "alpha".into(),
            target: VersionTarget::Branch("feature/name".into()),
        }
        .is_write());
    }

    #[test]
    fn version_target_parses_regular_versions_and_branch_syntax() {
        assert_eq!(
            parse_version_target("  ^2.0 "),
            Ok(VersionTarget::Version("^2.0".into()))
        );
        assert_eq!(
            parse_version_target("branch:feature/name"),
            Ok(VersionTarget::Branch("feature/name".into()))
        );
        assert_eq!(
            parse_version_target("branch: feature/name"),
            Ok(VersionTarget::Branch("feature/name".into()))
        );
        assert_eq!(
            parse_version_target(""),
            Err("Enter a version or branch:name")
        );
        assert_eq!(
            parse_version_target("branch:"),
            Err("Branch name required after branch:")
        );
    }

    fn sample_plan(selection: &str, adapter: Option<&str>, confirm: bool) -> AddPlan {
        AddPlan {
            id: "added".into(),
            source: "github:example/added".into(),
            revision: Some("abc123".into()),
            adapter: adapter.map(str::to_string),
            recipe: None,
            main: None,
            entry: adapter.filter(|kind| *kind == "lua-file").map(|_| "init.lua".into()),
            init: None,
            selection: selection.into(),
            requires_confirmation: confirm,
            alternatives: Vec::new(),
            warnings: Vec::new(),
            plan_hash: "sha256:addplan".into(),
        }
    }

    fn preview_job(effects: &[Effect]) -> JobId {
        match effects {
            [Effect::StartQuery(id, JobRequest::PreviewAdd { .. })] => *id,
            other => panic!("expected add plan query, got {other:?}"),
        }
    }

    #[test]
    fn add_probes_then_confirms_the_plan_hash_before_writing() {
        let mut state = ManagerState::new(false, false);
        state.resize(120, 24);
        state.handle_key("a", None);
        state.handle_key("", Some("github:example/added"));
        let effects = state.handle_key("enter", None);
        let job_id = preview_job(&effects);
        assert!(!JobRequest::PreviewAdd {
            source: "github:example/added".into(),
            version: None,
            choice: AddChoice::default(),
        }
        .is_write());

        state.on_job_event(JobEvent::Finished {
            job_id,
            result: Ok(JobOutcome::AddPreview(Box::new(sample_plan(
                "discovered",
                Some("native"),
                false,
            )))),
        });
        let Node::Page { body, .. } = state.render_view() else {
            panic!("missing page")
        };
        let Node::Confirm { title, lines } = *body else {
            panic!("expected add confirmation")
        };
        assert_eq!(title, "Add added");
        assert!(lines.iter().any(|line| line.contains("sha256:addplan")));
        assert!(state.handle_key("n", None).is_empty());
        assert_eq!(state.status, "Cancelled");

        let effects = state.handle_call(
            "add",
            &serde_json::json!({"source": "github:example/added"}),
        );
        let job_id = preview_job(&effects);
        state.on_job_event(JobEvent::Finished {
            job_id,
            result: Ok(JobOutcome::AddPreview(Box::new(sample_plan(
                "discovered",
                Some("lua-file"),
                true,
            )))),
        });
        let write = state.handle_key("y", None);
        assert!(matches!(
            write.as_slice(),
            [Effect::StartWrite(_, JobRequest::Add { plan_hash, choice, .. })]
                if plan_hash == "sha256:addplan" && choice.adapter.is_none()
        ));
    }

    #[test]
    fn ambiguous_add_plan_requires_choosing_an_alternative() {
        let mut state = ManagerState::new(false, false);
        state.resize(120, 24);
        let effects = state.handle_call(
            "add",
            &serde_json::json!({"source": "path:/tmp/mixed"}),
        );
        let job_id = preview_job(&effects);
        let mut plan = sample_plan("ambiguous", None, true);
        plan.source = "path:/tmp/mixed".into();
        plan.alternatives = vec![
            AddAlternative {
                adapter: "lua-file".into(),
                main: None,
                entry: Some("init.lua".into()),
                reason: "root init.lua".into(),
            },
            AddAlternative {
                adapter: "lua-module".into(),
                main: Some("plugin".into()),
                entry: None,
                reason: "module entry".into(),
            },
        ];
        state.on_job_event(JobEvent::Finished {
            job_id,
            result: Ok(JobOutcome::AddPreview(Box::new(plan))),
        });
        assert!(matches!(state.mode, ViewMode::AddChoice { .. }));
        assert!(state.handle_key("y", None).is_empty());
        state.handle_key("j", None);
        let effects = state.handle_key("enter", None);
        assert!(matches!(
            effects.as_slice(),
            [Effect::StartQuery(_, JobRequest::PreviewAdd { choice, .. })]
                if choice.adapter.as_deref() == Some("lua-module")
                    && choice.main.as_deref() == Some("plugin")
        ));
    }
}
