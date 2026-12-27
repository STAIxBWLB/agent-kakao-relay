//! The cycle record (`status/last-cycle.json`, `kakao-cycle/v1`): tells
//! a consumer on the bus that a cycle has ended and what it filed. Counts
//! only: no room name, slug or message text.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::kakao::BlockerCause;
use crate::state;

pub const SCHEMA: &str = "kakao-cycle/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CycleKind {
    Scheduled,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CycleOutcome {
    Completed,
    Blocked,
    Paused,
}

/// One ended cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleEntry {
    pub cycle_id: String,
    pub kind: CycleKind,
    pub outcome: CycleOutcome,
    pub started_at: String,
    pub finished_at: String,
    pub rooms_read: usize,
    pub rooms_failed: usize,
    pub new_messages: usize,
    pub files_captured: u32,
}

impl CycleEntry {
    /// Whether the cycle put anything on the bus, whatever its outcome.
    pub fn has_news(&self) -> bool {
        self.new_messages > 0 || self.files_captured > 0
    }

    fn duration_seconds(&self) -> i64 {
        let seconds = |at: &str| state::parse_rfc3339(at).map_or(0, |at| at.as_second());
        (seconds(&self.finished_at) - seconds(&self.started_at)).max(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleRecord {
    pub schema: String,
    /// The most recent cycle of any outcome.
    pub last_ended: CycleEntry,
    /// The most recent cycle that filed a message or captured a file.
    pub last_with_news: Option<CycleEntry>,
}

/// The newest cycle with news this process knows of, and the bus it filed on:
/// a changed `sync_root` must not announce the old bus's cycle on the new one.
#[derive(Debug, Clone)]
pub struct KnownNews {
    sync_root: PathBuf,
    entry: CycleEntry,
}

/// The last cycle that attempted a room, for the heartbeat and
/// `/api/status`: what the record holds, plus what only an operator needs.
/// In memory only, so absent after a restart until a cycle has run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycleSummary {
    pub cycle_id: String,
    pub kind: CycleKind,
    pub outcome: CycleOutcome,
    pub finished_at: String,
    pub duration_seconds: i64,
    pub rooms_read: usize,
    pub rooms_failed: usize,
    pub rooms_truncated: usize,
    /// For the dashboard; the heartbeat leaves both to `last-cycle.json`.
    #[serde(skip)]
    pub new_messages: usize,
    #[serde(skip)]
    pub files_captured: u32,
    /// Failed rooms per cause; the counts add up to `rooms_failed`.
    pub causes: BTreeMap<BlockerCause, u32>,
    /// Why capture was deferred, for example an unreadable download
    /// folder, file state, receipt file or capture manifest.
    pub files_deferred: Option<String>,
}

impl CycleSummary {
    pub fn new(
        entry: &CycleEntry,
        rooms_truncated: usize,
        causes: BTreeMap<BlockerCause, u32>,
        files_deferred: Option<String>,
    ) -> Self {
        Self {
            cycle_id: entry.cycle_id.clone(),
            kind: entry.kind,
            outcome: entry.outcome,
            finished_at: entry.finished_at.clone(),
            duration_seconds: entry.duration_seconds(),
            rooms_read: entry.rooms_read,
            rooms_failed: entry.rooms_failed,
            rooms_truncated,
            new_messages: entry.new_messages,
            files_captured: entry.files_captured,
            causes,
            files_deferred,
        }
    }
}

pub fn record_path(sync_root: &Path) -> PathBuf {
    sync_root.join("status/last-cycle.json")
}

/// A new cycle id: the current UTC time to the nanosecond. Cycles never
/// overlap, so it is unique without a counter, across restarts too.
pub fn new_cycle_id() -> String {
    jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%S%.9fZ")
        .to_string()
}

/// Publish `entry` as the last ended cycle. `known` is updated before the
/// write, so news whose write failed is published by the next cycle's record;
/// the file is read only when `known` holds nothing for this `sync_root`
/// (after a restart or a changed root).
pub fn publish(
    sync_root: &Path,
    state_dir: &Path,
    entry: CycleEntry,
    known: &mut Option<KnownNews>,
) -> Result<(), String> {
    let news = if entry.has_news() {
        Some(entry.clone())
    } else {
        match known.take().filter(|news| news.sync_root == sync_root) {
            Some(news) => Some(news.entry),
            None => published_news(sync_root, state_dir)?,
        }
    };
    *known = news.clone().map(|entry| KnownNews {
        sync_root: sync_root.to_path_buf(),
        entry,
    });
    let record = CycleRecord {
        schema: SCHEMA.to_string(),
        last_ended: entry,
        last_with_news: news,
    };
    let json = serde_json::to_string_pretty(&record)
        .map_err(|err| format!("cannot serialize the cycle record: {err}"))?;
    crate::atomic_file::write_atomic(&record_path(sync_root), json.as_bytes())
}

/// `last_with_news` of the published record. A missing record has none, and
/// so does one that does not parse (logged, then replaced). A record that
/// cannot be read is an error: replacing it could drop its news.
fn published_news(sync_root: &Path, state_dir: &Path) -> Result<Option<CycleEntry>, String> {
    let path = record_path(sync_root);
    let problem = match read_json::<CycleRecord>(&path)? {
        Stored::Missing => return Ok(None),
        Stored::Value(record) if record.schema == SCHEMA => return Ok(record.last_with_news),
        Stored::Value(record) => format!("schema {:?} is not {SCHEMA}", record.schema),
        Stored::Corrupt(problem) => problem,
    };
    state::log_line(
        state_dir,
        &format!(
            "cycle record {} is not usable ({problem}); replacing it, last_with_news stays empty until a cycle has news",
            path.display()
        ),
    );
    Ok(None)
}

enum Stored<T> {
    Missing,
    Corrupt(String),
    Value(T),
}

/// A file that cannot be read is an error, so no caller replaces it.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Stored<T>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Stored::Missing),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    Ok(match serde_json::from_slice(&raw) {
        Ok(value) => Stored::Value(value),
        Err(err) => Stored::Corrupt(err.to_string()),
    })
}

// ---------------------------------------------------------------------------
// Night history

/// Nights kept in `state/cycle-history.json`.
const HISTORY_NIGHTS: usize = 60;

/// The scheduled cycles of one local date, for the dashboard. Counts only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Night {
    /// The local date the first cycle started on, `YYYY-MM-DD`.
    pub date: String,
    /// Of the night's last cycle.
    pub outcome: CycleOutcome,
    pub finished_at: String,
    /// Of the last cycle that attempted a room.
    pub rooms_read: usize,
    pub rooms_failed: usize,
    /// Highest single-cycle count. Older records and nights without a room
    /// attempt have no observation, which is distinct from a measured zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rooms_truncated: Option<usize>,
    /// Summed over the night's cycles.
    pub new_messages: usize,
    pub files_captured: u32,
    pub duration_seconds: i64,
}

pub fn history_path(state_dir: &Path) -> PathBuf {
    state_dir.join("cycle-history.json")
}

/// The kept nights, oldest first. Reads only. A missing file has none; one
/// that is not usable is an error, so it is not shown as an empty history.
pub fn nights(state_dir: &Path) -> Result<Vec<Night>, String> {
    match read_json(&history_path(state_dir))
        .map_err(|err| format!("{err}; check read permissions on the state folder"))?
    {
        Stored::Missing => Ok(Vec::new()),
        Stored::Value(nights) => Ok(nights),
        Stored::Corrupt(problem) => Err(format!(
            "cycle-history.json is not usable ({problem}); the next scheduled cycle starts it over"
        )),
    }
}

/// Add a scheduled cycle to its night. A night that was retried after a block
/// stays one entry. A corrupt file is logged and starts empty.
pub fn record_night(
    state_dir: &Path,
    entry: &CycleEntry,
    rooms_truncated: usize,
) -> Result<(), String> {
    let path = history_path(state_dir);
    let mut nights: Vec<Night> = match read_json(&path)? {
        Stored::Missing => Vec::new(),
        Stored::Value(nights) => nights,
        Stored::Corrupt(problem) => {
            state::log_line(
                state_dir,
                &format!("cycle-history.json is not usable ({problem}); the history starts empty"),
            );
            Vec::new()
        }
    };
    let date = entry.started_at.get(..10).unwrap_or_default().to_string();
    let attempted = entry.rooms_read > 0 || entry.rooms_failed > 0;
    let mut night = Night {
        date,
        outcome: entry.outcome,
        finished_at: entry.finished_at.clone(),
        rooms_read: entry.rooms_read,
        rooms_failed: entry.rooms_failed,
        peak_rooms_truncated: attempted.then_some(rooms_truncated),
        new_messages: entry.new_messages,
        files_captured: entry.files_captured,
        duration_seconds: entry.duration_seconds(),
    };
    if let Some(earlier) = nights.pop_if(|last| last.date == night.date) {
        if !attempted {
            night.rooms_read = earlier.rooms_read;
            night.rooms_failed = earlier.rooms_failed;
        }
        night.peak_rooms_truncated = night.peak_rooms_truncated.max(earlier.peak_rooms_truncated);
        night.new_messages += earlier.new_messages;
        night.files_captured += earlier.files_captured;
        night.duration_seconds += earlier.duration_seconds;
    }
    nights.push(night);
    let excess = nights.len().saturating_sub(HISTORY_NIGHTS);
    nights.drain(..excess);
    let json = serde_json::to_string_pretty(&nights)
        .map_err(|err| format!("cannot serialize the night history: {err}"))?;
    crate::atomic_file::write_atomic(&path, json.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, new_messages: usize, files_captured: u32) -> CycleEntry {
        CycleEntry {
            cycle_id: id.to_string(),
            kind: CycleKind::Scheduled,
            outcome: CycleOutcome::Completed,
            started_at: "2026-12-23T04:30:00+09:00".to_string(),
            finished_at: "2026-12-23T04:55:00+09:00".to_string(),
            rooms_read: 2,
            rooms_failed: 0,
            new_messages,
            files_captured,
        }
    }

    fn load(root: &Path) -> CycleRecord {
        serde_json::from_slice(&std::fs::read(record_path(root)).unwrap()).unwrap()
    }

    fn news_id(root: &Path) -> Option<String> {
        load(root).last_with_news.map(|news| news.cycle_id)
    }

    #[test]
    fn cycle_ids_keep_nine_fractional_digits_and_utc_suffix() {
        let id = new_cycle_id();
        assert_eq!(id.len(), "20261222T193000.000000000Z".len());
        assert!(jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S%.9fZ", &id).is_ok());
    }

    #[test]
    fn the_published_fields_are_the_contract() {
        let tmp = tempfile::tempdir().unwrap();
        publish(tmp.path(), tmp.path(), entry("a", 3, 1), &mut None).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(record_path(tmp.path())).unwrap()).unwrap();
        let cycle = serde_json::json!({
            "cycle_id": "a",
            "kind": "scheduled",
            "outcome": "completed",
            "started_at": "2026-12-23T04:30:00+09:00",
            "finished_at": "2026-12-23T04:55:00+09:00",
            "rooms_read": 2,
            "rooms_failed": 0,
            "new_messages": 3,
            "files_captured": 1,
        });
        assert_eq!(
            json,
            serde_json::json!({
                "schema": "kakao-cycle/v1", "last_ended": cycle, "last_with_news": cycle,
            })
        );
    }

    #[test]
    fn a_cycle_without_news_keeps_the_last_news_across_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut known = None;
        publish(root, root, entry("a", 1, 0), &mut known).unwrap();
        publish(root, root, entry("b", 0, 0), &mut known).unwrap();
        assert_eq!(news_id(root).as_deref(), Some("a"));

        // A restart knows nothing but the file.
        publish(root, root, entry("c", 0, 0), &mut None).unwrap();
        assert_eq!(load(root).last_ended.cycle_id, "c");
        assert_eq!(news_id(root).as_deref(), Some("a"));

        // A captured file alone is news.
        publish(root, root, entry("d", 0, 1), &mut None).unwrap();
        assert_eq!(news_id(root).as_deref(), Some("d"));
    }

    fn night(date: &str, outcome: CycleOutcome, rooms: (usize, usize), new: usize) -> CycleEntry {
        CycleEntry {
            outcome,
            started_at: format!("{date}T04:30:00+09:00"),
            finished_at: format!("{date}T04:31:00+09:00"),
            rooms_read: rooms.0,
            rooms_failed: rooms.1,
            ..entry(date, new, 0)
        }
    }

    #[test]
    fn a_retried_night_is_one_entry_that_survives_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(nights(dir), Ok(Vec::new()));
        // Every call reads the file, so each one is also a restart.
        use CycleOutcome::{Blocked, Completed};
        record_night(dir, &night("2026-12-22", Completed, (5, 0), 1), 0).unwrap();
        record_night(dir, &night("2026-12-23", Blocked, (2, 1), 3), 1).unwrap();
        record_night(dir, &night("2026-12-23", Blocked, (0, 0), 0), 0).unwrap();
        let last = nights(dir).unwrap().pop().unwrap();
        assert_eq!((last.rooms_read, last.rooms_failed), (2, 1));
        assert_eq!(last.peak_rooms_truncated, Some(1));
        record_night(dir, &night("2026-12-23", Completed, (5, 0), 4), 0).unwrap();
        let kept = nights(dir).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1].outcome, Completed);
        assert_eq!((kept[1].rooms_read, kept[1].rooms_failed), (5, 0));
        assert_eq!((kept[1].new_messages, kept[1].duration_seconds), (7, 180));
        assert_eq!(kept[1].peak_rooms_truncated, Some(1));
    }

    #[test]
    fn night_peaks_distinguish_legacy_and_unattempted_nights_from_zero() {
        use CycleOutcome::{Blocked, Completed};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let legacy = serde_json::json!({
            "date": "2026-12-20", "outcome": "completed", "finished_at": "2026-12-20T04:31:00+09:00",
            "rooms_read": 1, "rooms_failed": 0, "new_messages": 0, "files_captured": 0,
            "duration_seconds": 60
        });
        std::fs::write(history_path(dir), serde_json::json!([legacy]).to_string()).unwrap();
        record_night(dir, &night("2026-12-21", Blocked, (0, 0), 0), 0).unwrap();
        record_night(dir, &night("2026-12-22", Completed, (5, 0), 0), 0).unwrap();
        for count in [1, 1, 0] {
            record_night(dir, &night("2026-12-23", Completed, (5, 0), 0), count).unwrap();
        }
        record_night(dir, &night("2026-12-23", Blocked, (0, 0), 0), 0).unwrap();
        let kept = nights(dir).unwrap();
        assert_eq!(serde_json::to_value(&kept[0]).unwrap(), legacy);
        assert_eq!(kept[1].peak_rooms_truncated, None);
        assert_eq!(kept[2].peak_rooms_truncated, Some(0));
        assert_eq!(kept[3].peak_rooms_truncated, Some(1));
        assert_eq!(kept[3].outcome, Blocked);
        record_night(dir, &night("2026-12-23", Completed, (5, 0), 0), 3).unwrap();
        assert_eq!(nights(dir).unwrap()[3].peak_rooms_truncated, Some(3));
    }

    #[test]
    fn the_history_keeps_sixty_nights_and_starts_empty_when_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let first = jiff::civil::Date::new(2026, 1, 1).unwrap();
        for day in 0..63 {
            let date = (first + jiff::Span::new().days(day)).to_string();
            record_night(dir, &night(&date, CycleOutcome::Completed, (1, 0), 0), 0).unwrap();
        }
        let kept = nights(dir).unwrap();
        assert_eq!(kept.len(), 60);
        assert_eq!(kept[0].date, "2026-01-04");

        std::fs::write(history_path(dir), "{").unwrap();
        assert!(nights(dir).unwrap_err().contains("is not usable"));
        let entry = night("2026-12-23", CycleOutcome::Completed, (1, 0), 0);
        record_night(dir, &entry, 0).unwrap();
        assert_eq!(nights(dir).unwrap().len(), 1);
        let log = std::fs::read_to_string(dir.join("relay.log")).unwrap();
        assert!(log.contains("the history starts empty"), "{log}");

        std::fs::remove_file(history_path(dir)).unwrap();
        std::fs::create_dir(history_path(dir)).unwrap();
        let error = nights(dir).unwrap_err();
        assert!(error.contains("cannot read"));
        assert!(error.contains("permissions on the state folder"));
    }

    #[test]
    fn a_missing_or_corrupt_record_starts_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        publish(root, root, entry("a", 0, 0), &mut None).unwrap();
        assert_eq!(news_id(root), None);

        for bad in ["{", r#"{"schema":"kakao-cycle/v1"}"#] {
            std::fs::write(record_path(root), bad).unwrap();
            publish(root, root, entry("b", 0, 0), &mut None).unwrap();
            assert_eq!(load(root).last_ended.cycle_id, "b");
            assert_eq!(news_id(root), None);
        }
    }

    #[test]
    fn news_whose_write_failed_is_in_the_next_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // A directory in the record's place fails the replace.
        std::fs::create_dir_all(record_path(root)).unwrap();
        let mut known = None;
        assert!(publish(root, root, entry("a", 1, 0), &mut known).is_err());
        std::fs::remove_dir(record_path(root)).unwrap();
        publish(root, root, entry("b", 0, 0), &mut known).unwrap();
        assert_eq!(news_id(root).as_deref(), Some("a"));
    }

    #[test]
    fn a_changed_sync_root_keeps_its_own_news() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        publish(&new, tmp.path(), entry("n", 1, 0), &mut None).unwrap();
        let mut known = None;
        publish(&old, tmp.path(), entry("a", 1, 0), &mut known).unwrap();
        publish(&new, tmp.path(), entry("b", 0, 0), &mut known).unwrap();
        assert_eq!(news_id(&new).as_deref(), Some("n"));
        publish(&old, tmp.path(), entry("c", 0, 0), &mut known).unwrap();
        assert_eq!(news_id(&old).as_deref(), Some("a"));
    }

    #[test]
    fn an_unreadable_record_is_not_replaced_by_a_cycle_without_news() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(record_path(root)).unwrap();
        let err = publish(root, root, entry("a", 0, 0), &mut None).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
        assert!(record_path(root).is_dir());
    }
}
