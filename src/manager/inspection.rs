use crate::fs_util::write_file_atomic;
use crate::manager::view::{KvItem, Tone};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const UPDATE_CHECK_FILE: &str = "last-update-check.json";
const UPDATE_CHECK_SCHEMA: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingSource {
    RexMonotonic,
    LuaCpu,
    #[serde(other)]
    Unknown,
}

impl TimingSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::RexMonotonic => "monotonic",
            Self::LuaCpu => "Lua CPU",
            Self::Unknown => "measured",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeObservability {
    #[serde(default)]
    pub load_phase: Option<String>,
    #[serde(default)]
    pub load_ms: Option<f64>,
    #[serde(default)]
    pub timing_source: Option<TimingSource>,
    #[serde(default)]
    pub actions: Vec<String>,
}

impl RuntimeObservability {
    pub fn is_empty(&self) -> bool {
        self.load_phase.is_none()
            && self.load_ms.is_none()
            && self.timing_source.is_none()
            && self.actions.is_empty()
    }

    pub fn format_timing(&self) -> Option<String> {
        let ms = self.load_ms?;
        if !ms.is_finite() || ms < 0.0 {
            return None;
        }
        let duration = if ms < 0.1 {
            "<0.1 ms".to_string()
        } else if ms < 10.0 {
            format!("{ms:.1} ms")
        } else {
            format!("{ms:.0} ms")
        };
        match self.timing_source {
            Some(source) => Some(format!("{duration} ({})", source.label())),
            None => Some(duration),
        }
    }

    pub fn detail_items(&self) -> Vec<KvItem> {
        let mut items = Vec::new();
        if let Some(phase) = self.load_phase.as_deref().filter(|p| !p.is_empty()) {
            let tone = match phase {
                "loaded" => Tone::Ok,
                "blocked" | "pending_build" => Tone::Warn,
                "disabled" => Tone::Muted,
                _ => Tone::Default,
            };
            items.push(KvItem {
                key: "Load phase".into(),
                value: phase.into(),
                tone,
            });
        }
        if let Some(timing) = self.format_timing() {
            items.push(KvItem {
                key: "Load time".into(),
                value: timing,
                tone: Tone::Muted,
            });
        }
        if !self.actions.is_empty() {
            items.push(KvItem {
                key: "Actions".into(),
                value: self.actions.join(", "),
                tone: Tone::Accent,
            });
        }
        items
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckRecord {
    pub schema: u8,
    pub checked_at_unix: u64,
    pub outdated_count: usize,
    pub checked_count: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UpdateCheckState {
    #[default]
    Never,
    Succeeded(UpdateCheckRecord),
    Failed {
        message: String,
        last_success: Option<UpdateCheckRecord>,
    },
}

impl UpdateCheckState {
    pub fn record_success(
        &mut self,
        checked_at_unix: u64,
        outdated_count: usize,
        checked_count: usize,
    ) -> UpdateCheckRecord {
        let record = UpdateCheckRecord {
            schema: UPDATE_CHECK_SCHEMA,
            checked_at_unix,
            outdated_count,
            checked_count,
        };
        *self = Self::Succeeded(record.clone());
        record
    }

    pub fn record_failure(&mut self, message: impl Into<String>) {
        let last_success = self.last_success().cloned();
        *self = Self::Failed {
            message: message.into(),
            last_success,
        };
    }

    pub fn last_success(&self) -> Option<&UpdateCheckRecord> {
        match self {
            Self::Never => None,
            Self::Succeeded(record) => Some(record),
            Self::Failed { last_success, .. } => last_success.as_ref(),
        }
    }

    pub fn status_summary(&self) -> (String, Tone) {
        match self {
            Self::Never => ("Updates not checked".into(), Tone::Muted),
            Self::Succeeded(record) => {
                let ts = format_utc_timestamp(record.checked_at_unix);
                if record.outdated_count == 0 {
                    (format!("No updates ({ts})"), Tone::Ok)
                } else {
                    (
                        format!("{} plugin(s) outdated ({ts})", record.outdated_count),
                        Tone::Warn,
                    )
                }
            }
            Self::Failed {
                message,
                last_success,
            } => {
                let base = format!("Update check failed: {message}");
                match last_success {
                    Some(record) => (
                        format!(
                            "{base} (last ok {})",
                            format_utc_timestamp(record.checked_at_unix)
                        ),
                        Tone::Danger,
                    ),
                    None => (base, Tone::Danger),
                }
            }
        }
    }

    pub fn footer_summary(&self) -> Option<String> {
        match self {
            Self::Never => None,
            Self::Succeeded(record) => {
                let ts = format_utc_short(record.checked_at_unix);
                if record.outdated_count == 0 {
                    Some(format!("Checked {ts} · No updates"))
                } else {
                    Some(format!("Checked {ts} · {} outdated", record.outdated_count))
                }
            }
            Self::Failed { last_success, .. } => match last_success {
                Some(record) => Some(format!(
                    "Check failed · last ok {} ({} outdated)",
                    format_utc_short(record.checked_at_unix),
                    record.outdated_count
                )),
                None => Some("Check failed".into()),
            },
        }
    }
}

pub fn update_check_path(data_dir: &Path) -> PathBuf {
    data_dir.join(UPDATE_CHECK_FILE)
}

pub fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_update_check(data_dir: &Path) -> Option<UpdateCheckRecord> {
    let raw = fs::read_to_string(update_check_path(data_dir)).ok()?;
    let record: UpdateCheckRecord = serde_json::from_str(&raw).ok()?;
    if record.schema != UPDATE_CHECK_SCHEMA {
        return None;
    }
    Some(record)
}

pub fn save_update_check(data_dir: &Path, record: &UpdateCheckRecord) -> Result<(), String> {
    let serialized = serde_json::to_string_pretty(record)
        .map_err(|err| format!("failed to serialize update check record: {err}"))?;
    write_file_atomic(&update_check_path(data_dir), &serialized).map_err(|err| err.to_string())
}

pub fn format_utc_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

pub fn format_utc_short(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let (_, month, day) = civil_from_days(days);
    format!("{month:02}-{day:02} {hour:02}:{minute:02}Z")
}

// Howard Hinnant's civil-from-days algorithm for proleptic Gregorian calendar.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}


#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn runtime_observability_deserializes_with_defaults_and_formats_timing() {
        let minimal: RuntimeObservability = serde_json::from_str("{}").unwrap();
        assert!(minimal.is_empty());
        assert!(minimal.detail_items().is_empty());

        let populated: RuntimeObservability = serde_json::from_str(
            r#"{
                "load_phase": "loaded",
                "load_ms": 42.6,
                "timing_source": "rex_monotonic",
                "actions": ["hello_greet", "hello_status"]
            }"#,
        )
        .unwrap();
        assert_eq!(
            populated.format_timing().as_deref(),
            Some("43 ms (monotonic)")
        );
        let items = populated.detail_items();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].key, "Load phase");
        assert_eq!(items[0].value, "loaded");
        assert_eq!(items[1].key, "Load time");
        assert_eq!(items[1].value, "43 ms (monotonic)");
        assert_eq!(items[2].key, "Actions");
        assert_eq!(items[2].value, "hello_greet, hello_status");

        let cpu: RuntimeObservability = serde_json::from_str(
            r#"{
                "load_phase": "setup",
                "load_ms": 2.34,
                "timing_source": "lua_cpu",
                "actions": []
            }"#,
        )
        .unwrap();
        assert_eq!(cpu.format_timing().as_deref(), Some("2.3 ms (Lua CPU)"));
    }

    #[test]
    fn update_check_state_distinguishes_never_no_updates_outdated_and_failure() {
        let mut state = UpdateCheckState::Never;
        assert_eq!(state.footer_summary(), None);
        assert_eq!(
            state.status_summary(),
            ("Updates not checked".into(), Tone::Muted)
        );

        state.record_success(1_700_000_000, 0, 3);
        assert_eq!(
            state.status_summary(),
            ("No updates (2023-11-14 22:13:20Z)".into(), Tone::Ok)
        );
        assert_eq!(
            state.footer_summary().as_deref(),
            Some("Checked 11-14 22:13Z · No updates")
        );

        state.record_failure("git fetch timed out");
        let (msg, tone) = state.status_summary();
        assert_eq!(tone, Tone::Danger);
        assert!(msg.contains("Update check failed: git fetch timed out"));
        assert!(msg.contains("last ok 2023-11-14 22:13:20Z"));
        assert_eq!(
            state.footer_summary().as_deref(),
            Some("Check failed · last ok 11-14 22:13Z (0 outdated)")
        );

        state.record_success(1_700_003_600, 2, 3);
        assert_eq!(
            state.status_summary(),
            (
                "2 plugin(s) outdated (2023-11-14 23:13:20Z)".into(),
                Tone::Warn
            )
        );
        assert_eq!(
            state.footer_summary().as_deref(),
            Some("Checked 11-14 23:13Z · 2 outdated")
        );
    }

    #[test]
    fn update_check_persists_and_ignores_corrupt_or_unknown_schema() {
        let dir = TempDir::new().unwrap();
        assert_eq!(load_update_check(dir.path()), None);

        let record = UpdateCheckRecord {
            schema: UPDATE_CHECK_SCHEMA,
            checked_at_unix: 1_766_900_000,
            outdated_count: 1,
            checked_count: 4,
        };
        save_update_check(dir.path(), &record).unwrap();
        assert_eq!(load_update_check(dir.path()), Some(record));

        fs::write(
            update_check_path(dir.path()),
            r#"{"schema":99,"checked_at_unix":1,"outdated_count":0,"checked_count":0}"#,
        )
        .unwrap();
        assert_eq!(load_update_check(dir.path()), None);

        fs::write(update_check_path(dir.path()), "not json").unwrap();
        assert_eq!(load_update_check(dir.path()), None);
    }

    #[test]
    fn utc_timestamp_formatting_matches_known_dates() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14 22:13:20Z");
        assert_eq!(format_utc_timestamp(1_709_164_800), "2024-02-29 00:00:00Z");
    }
}
