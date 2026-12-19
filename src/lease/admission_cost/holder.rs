//! Admission-lock holds that run past the slow threshold, named by their holder
//! (oxide#502). The process that held the lock writes one bounded record when
//! it releases it, so the next long hold names its pid, command and phase
//! instead of leaving the waiter to guess. `oxide status` reads the record.

use super::{read_history, record_history, MANAGED_NAME, SLOW_HOLD_MICROS};
use crate::timing::HoldEnd;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HISTORY: &str = "admission-long-holds.json";
const COMMAND_LEN: usize = 24;
const PHASE_LEN: usize = 32;

/// The hold length that is named. It is the cost history's slow-hold bound.
pub const SLOW_HOLD: Duration = Duration::from_micros(SLOW_HOLD_MICROS);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LongHold {
    pub pid: u32,
    /// The subcommand name only: lowercase letters and hyphens, never a path
    /// or a value.
    pub command: String,
    /// The phase that held most of the hold: the non-wait phase with the most
    /// innermost time while the lock was held.
    pub phase: String,
    pub micros: u64,
    pub ended_unix_ms: u64,
    /// The slowest single disk operation or lock wait made during the hold.
    /// Absent when none was, and in records an older Oxide wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slowest: Option<SlowOperation>,
}

/// One operation and the file it was on, both fixed names, never a path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SlowOperation {
    pub operation: String,
    pub file: String,
    pub micros: u64,
}

/// Record that this process held the admission lock for `held`, and that
/// what `ended` says it spent the time on. The caller has already released the
/// lock.
pub(crate) fn record(control: &Path, held: Duration, ended: &HoldEnd) -> Result<(), String> {
    let entry = LongHold {
        pid: std::process::id(),
        command: command_name(),
        phase: bounded(ended.phase, PHASE_LEN),
        micros: micros(held),
        ended_unix_ms: unix_ms(),
        slowest: ended.slowest.map(|slowest| SlowOperation {
            operation: slowest.operation.to_owned(),
            file: slowest.file.to_owned(),
            micros: micros(slowest.took),
        }),
    };
    record_history(control, HISTORY, entry)
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// The subcommand: the first argument that is not an option.
fn command_name() -> String {
    let name = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .find(|arg| !arg.starts_with('-'))
        .unwrap_or_default();
    let name: String = name
        .chars()
        .filter(|character| character.is_ascii_lowercase() || *character == '-')
        .take(COMMAND_LEN)
        .collect();
    if name.is_empty() {
        "unknown".to_owned()
    } else {
        name
    }
}

fn bounded(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Describe the longest recorded holder, or `None` when none is recorded.
#[allow(
    clippy::cast_precision_loss,
    reason = "Diagnostic timings are rounded to one decimal place"
)]
pub fn recorded(pool: &Path) -> Result<Option<String>, String> {
    let history: Vec<LongHold> = read_history(&pool.join(MANAGED_NAME), HISTORY)?;
    let Some(longest) = history.iter().max_by_key(|hold| hold.micros) else {
        return Ok(None);
    };
    let slowest = longest
        .slowest
        .as_ref()
        .map_or_else(String::new, |slowest| {
            format!(
                "; slowest step {:.1} s in {} of {}",
                slowest.micros as f64 / 1_000_000.0,
                slowest.operation,
                slowest.file
            )
        });
    Ok(Some(format!(
        "recent admission-lock holds over {} s ({}): longest {:.1} s by pid {} ({} at phase {}{slowest})",
        SLOW_HOLD.as_secs(),
        history.len(),
        longest.micros as f64 / 1_000_000.0,
        longest.pid,
        longest.command,
        longest.phase,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn fixture(label: &str) -> (crate::test_fixture::TempDir, PathBuf) {
        let fixture = crate::test_fixture::TempDir::new(label).unwrap();
        let pool = fixture.path().canonicalize().unwrap();
        let control = pool.join(MANAGED_NAME);
        std::fs::create_dir(&control).unwrap();
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700)).unwrap();
        (fixture, pool)
    }

    fn ended(phase: &'static str) -> HoldEnd {
        HoldEnd {
            phase,
            slowest: None,
        }
    }

    #[test]
    fn a_long_hold_names_its_slowest_operation_and_file() {
        let (_fixture, pool) = fixture("long-hold-operation");
        let control = pool.join(MANAGED_NAME);
        let hold = HoldEnd {
            phase: "release_control",
            slowest: Some(crate::timing::HeldOperation {
                operation: "directory sync",
                file: "control directory",
                took: Duration::from_millis(105_200),
            }),
        };
        record(&control, Duration::from_millis(105_800), &hold).unwrap();
        let line = recorded(&pool).unwrap().unwrap();
        assert!(
            line.ends_with(
                "at phase release_control; slowest step 105.2 s in directory sync of control directory)"
            ),
            "{line}"
        );
    }

    #[test]
    fn a_record_from_an_older_oxide_still_reads() {
        let old =
            r#"{"pid":1,"command":"test","phase":"lease","micros":3000000,"ended_unix_ms":1}"#;
        let hold: LongHold = serde_json::from_str(old).unwrap();
        assert_eq!(hold.slowest, None);
        assert_eq!(serde_json::to_string(&hold).unwrap(), old);
    }

    #[test]
    fn the_longest_recorded_hold_names_its_holder() {
        let (_fixture, pool) = fixture("long-hold-names");
        let control = pool.join(MANAGED_NAME);
        assert_eq!(recorded(&pool).unwrap(), None);

        record(&control, Duration::from_millis(2_500), &ended("prune")).unwrap();
        record(&control, Duration::from_millis(10_915), &ended("lease")).unwrap();
        let line = recorded(&pool).unwrap().unwrap();
        assert!(
            line.starts_with("recent admission-lock holds over 2 s (2):"),
            "{line}"
        );
        assert!(line.contains("longest 10.9 s by pid "), "{line}");
        assert!(
            line.contains(&format!("pid {}", std::process::id())),
            "{line}"
        );
        assert!(line.ends_with("at phase lease)"), "{line}");
    }

    #[test]
    fn the_record_keeps_only_the_newest_holds() {
        let (_fixture, pool) = fixture("long-hold-bounded");
        let control = pool.join(MANAGED_NAME);
        for _ in 0..40 {
            record(&control, Duration::from_secs(3), &ended("flush")).unwrap();
        }
        let history: Vec<LongHold> = read_history(&control, HISTORY).unwrap();
        assert_eq!(history.len(), 32);
        assert!(recorded(&pool).unwrap().unwrap().contains("(32):"));
    }

    #[test]
    fn the_command_keeps_a_subcommand_name_only() {
        assert!(command_name()
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-'));
        assert_eq!(bounded("prune", 3), "pru");
    }
}
