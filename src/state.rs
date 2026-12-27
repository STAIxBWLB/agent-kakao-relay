//! Relay-local state under `~/.agent-kakao-relay/state/` plus the sync-bus
//! heartbeat writer (`status/relay.json`).

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use jiff::{civil::Date, tz::TimeZone, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const LOG_MAX_BYTES: u64 = 1024 * 1024;
pub const ERROR_TAIL_LEN: usize = 50;
pub const DAILY_CLAIM_FILE: &str = "daily-claimed-kst-date";
pub const DAILY_CLAIM_PREFIX: &str = "daily-claimed-";

/// Fixed KST fixtures pin the original bus format.
#[cfg(test)]
pub fn kst() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(9))
}

pub fn now_local() -> ZonedDateTime {
    ZonedDateTime::now()
}

/// Seconds-precision RFC3339 with the local offset, e.g. `2026-01-02T03:04:05+09:00`.
pub fn fmt_time(dt: &ZonedDateTime) -> String {
    dt.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// The wire format requires seconds and an explicit RFC 3339 offset. Jiff
/// also accepts compact times, missing seconds and zone annotations.
pub fn parse_rfc3339(raw: &str) -> Option<Timestamp> {
    let suffix = raw.get(19..)?;
    let bytes = raw.as_bytes();
    if bytes[4] != b'-' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let offset = if let Some(digits) = suffix.strip_prefix('.') {
        let tail = digits.trim_start_matches(|c: char| c.is_ascii_digit());
        if tail == digits {
            return None;
        }
        tail
    } else {
        suffix
    };
    if !offset.eq_ignore_ascii_case("Z") {
        let hours = offset.strip_prefix(['+', '-', '−'])?;
        if hours.len() != 5 || hours.as_bytes()[2] != b':' || hours.get(..2)? > "23" {
            return None;
        }
    }
    // Older producers may use a Unicode minus or more than nine decimal
    // places. Keep the first nine digits, as in the original reader.
    let precision = suffix.len() - offset.len();
    if precision > 10 || offset.starts_with('−') {
        let time = raw.get(..19 + precision.min(10))?;
        return format!("{time}{}", offset.replace('−', "-")).parse().ok();
    }
    raw.parse().ok()
}

/// Apply the same offset and fractional-second rules to stored JSON times.
pub(crate) fn deserialize_rfc3339<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Timestamp, D::Error> {
    let raw = String::deserialize(deserializer)?;
    parse_rfc3339(&raw).ok_or_else(|| serde::de::Error::custom("invalid RFC 3339 timestamp"))
}

/// Compare persisted instants across UTC offsets. Retain lexical order
/// for the empty resume sentinel and legacy non-timestamp values.
pub(crate) fn time_order(left: &str, right: &str) -> std::cmp::Ordering {
    match (parse_rfc3339(left), parse_rfc3339(right)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => left.cmp(right),
    }
}

pub fn now_local_string() -> String {
    fmt_time(&now_local())
}

pub fn default_state_dir() -> PathBuf {
    crate::config::config_dir().join("state")
}

pub fn home_agents_dir() -> PathBuf {
    crate::config::home_dir().join("Library/LaunchAgents")
}

// ---------------------------------------------------------------------------
// Pause flag

pub fn paused_flag_path(state_dir: &Path) -> PathBuf {
    state_dir.join("paused")
}

pub fn is_paused(state_dir: &Path) -> bool {
    paused_flag_path(state_dir).exists()
}

pub fn set_paused(state_dir: &Path, paused: bool) -> Result<(), String> {
    let flag = paused_flag_path(state_dir);
    if paused {
        crate::atomic_file::create_private_dir_all(state_dir)
            .map_err(|err| format!("cannot create state dir: {err}"))?;
        return crate::atomic_file::write_atomic(&flag, now_local_string().as_bytes());
    }
    if flag.exists() {
        fs::remove_file(&flag).map_err(|err| format!("cannot remove pause flag: {err}"))?;
    }
    Ok(())
}

/// The claim is shared by both occurrences of a repeated clock hour.
pub fn claimed_date(state_dir: &Path, today: Date) -> Option<Date> {
    is_daily_claimed(state_dir, today).then_some(today)
}

pub fn is_daily_claimed(state_dir: &Path, date: Date) -> bool {
    let marker = daily_claim_marker_path(state_dir, date);
    if marker.exists() {
        return true;
    }
    // Read the pre-0.2 marker once for upgrade compatibility. New claims are
    // always date-specific create_new markers.
    fs::read_to_string(state_dir.join(DAILY_CLAIM_FILE))
        .ok()
        .and_then(|raw| Date::strptime("%Y-%m-%d", raw.trim()).ok())
        == Some(date)
}

pub fn daily_claim_marker_path(state_dir: &Path, date: Date) -> PathBuf {
    state_dir.join(format!("{DAILY_CLAIM_PREFIX}{date}"))
}

/// Claim a daily run exactly once for a local date. Paused runs intentionally
/// remain unclaimed for a later resume.
pub fn claim_daily_run(state_dir: &Path, date: Date) -> Result<bool, String> {
    if is_paused(state_dir) {
        return Ok(false);
    }
    if is_daily_claimed(state_dir, date) {
        return Ok(false);
    }
    crate::atomic_file::create_private_dir_all(state_dir)
        .map_err(|err| format!("cannot create state dir: {err}"))?;
    let marker = daily_claim_marker_path(state_dir, date);
    use std::io::ErrorKind;
    match fs::OpenOptions::new()
        .mode(0o600)
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(mut file) => {
            let result = file
                .write_all(format!("{date}\n").as_bytes())
                .and_then(|_| file.sync_all());
            if let Err(err) = result {
                let _ = fs::remove_file(&marker);
                return Err(format!("cannot persist daily claim marker: {err}"));
            }
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(format!("cannot create daily claim marker: {err}")),
    }
}

/// Remove only the current process's date-specific claim when a pause landed
/// before the first room attempt. Legacy markers are never removed.
pub fn unclaim_daily_run(state_dir: &Path, date: Date) -> bool {
    fs::remove_file(daily_claim_marker_path(state_dir, date)).is_ok()
}

/// Days a `daily-claimed-<date>` marker is kept.
const DAILY_CLAIM_KEEP_DAYS: i64 = 30;

/// Remove the `daily-claimed-YYYY-MM-DD` markers dated more than
/// `DAILY_CLAIM_KEEP_DAYS` before `today`, and return how many. Only regular
/// files with exactly that name go: a copy a person kept under a longer name,
/// the legacy marker and a directory stay.
pub fn prune_daily_claims(state_dir: &Path, today: Date) -> Result<usize, String> {
    let entries = match fs::read_dir(state_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(format!("cannot list {}: {err}", state_dir.display())),
    };
    let oldest_kept = today - jiff::Span::new().days(DAILY_CLAIM_KEEP_DAYS);
    let mut removed = 0;
    let mut failed = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                failed = Some(format!("cannot list {}: {err}", state_dir.display()));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(raw) = name
            .to_str()
            .and_then(|name| name.strip_prefix(DAILY_CLAIM_PREFIX))
        else {
            continue;
        };
        // The parser also takes `2031-2-3` and signed years; the marker has
        // neither.
        let old = raw.len() == "YYYY-MM-DD".len()
            && Date::strptime("%Y-%m-%d", raw)
                .is_ok_and(|date| date.to_string() == raw && date < oldest_kept);
        if !old {
            continue;
        }
        let result = match entry.file_type() {
            Ok(kind) if !kind.is_file() => continue,
            Ok(_) => fs::remove_file(entry.path()),
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => removed += 1,
            Err(err) => {
                failed = Some(format!("cannot remove {}: {err}", entry.path().display()));
            }
        }
    }
    failed.map_or(Ok(removed), Err)
}

/// Jiff's compatible resolution shifts a skipped minute forward by the
/// gap and chooses the first occurrence of a repeated minute.
pub fn schedule_at(date: Date, minutes: u32, zone: &TimeZone) -> ZonedDateTime {
    let hour = i8::try_from(minutes / 60).expect("validated schedule hour");
    zone.to_zoned_datetime(date.at(hour, (minutes % 60) as i8, 0, 0))
        .expect("validated schedule on a current date")
}

/// Return the next unclaimed schedule timestamp, including today's target
/// when it is due and still waiting to run.
pub fn next_schedule_at(now: &ZonedDateTime, minutes: u32, claimed: Option<Date>) -> ZonedDateTime {
    let today = now.date();
    let date = if claimed == Some(today) {
        today
            .tomorrow()
            .expect("date range supports next daily schedule")
    } else {
        today
    };
    schedule_at(date, minutes, now.time_zone())
}

// ---------------------------------------------------------------------------
// Log

/// Test-only guard: no test may resolve a state dir under the developer's
/// real `~/.agent-kakao-relay/state`: a defaulted state dir in a
/// test writes its log lines into the live relay log. Every
/// state-dir-consuming test must build its own path (typically a
/// `tempfile::TempDir` join) instead of falling back to `default_state_dir`.
#[cfg(test)]
fn forbid_real_home_state_dir(state_dir: &Path) {
    let real = default_state_dir();
    assert!(
        !state_dir.starts_with(&real),
        "test attempted to write relay state into the real state dir {} (got {}); use a tempdir-derived state dir instead",
        real.display(),
        state_dir.display(),
    );
}

pub(crate) struct StateLock(pub(crate) fs::File);

impl Drop for StateLock {
    fn drop(&mut self) {
        // A concurrent spawn can still hold a descriptor between fork and
        // exec. End the lock with this pass instead of waiting for last close.
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

pub const COLLECTION_BUSY: &str = "another collector or room rename is using this state folder. Wait for it to finish or stop the extra relay, then retry.";

pub(crate) fn refresh_contention(state_dir: &Path, runtime: &std::sync::RwLock<RuntimeInfo>) {
    if runtime.read().unwrap().collection_error.as_deref() == Some(COLLECTION_BUSY)
        && collection_lock(state_dir).is_ok()
    {
        let mut rt = runtime.write().unwrap();
        if rt.collection_error.as_deref() == Some(COLLECTION_BUSY) {
            rt.collection_error = None;
        }
    }
}

/// A rename and its recovery replace the same files as a collection.
pub(crate) fn collection_lock(state_dir: &Path) -> Result<StateLock, String> {
    try_state_lock(state_dir, "collection.lock", "collection")?
        .ok_or_else(|| COLLECTION_BUSY.to_owned())
}

/// The lock file is stable and intentionally never removed: unlinking it
/// could let two processes lock different inodes at the same path.
pub(crate) fn try_state_lock(
    state_dir: &Path,
    filename: &str,
    label: &str,
) -> Result<Option<StateLock>, String> {
    let lock_error = |cause: String| {
        format!("{cause}. Check state folder permissions and make sure {filename} is a writable regular file before retrying.")
    };
    crate::atomic_file::create_private_dir_all(state_dir)
        .map_err(|error| lock_error(format!("cannot create state dir: {error}")))?;
    let path = state_dir.join(filename);
    let fd = rustix::fs::open(
        &path,
        rustix::fs::OFlags::RDWR
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .map_err(|error| lock_error(format!("cannot open {label} lock: {error}")))?;
    let file = fs::File::from(fd);
    if !file
        .metadata()
        .map_err(|error| lock_error(format!("cannot inspect {label} lock: {error}")))?
        .is_file()
    {
        return Err(lock_error(format!("{label} lock is not a regular file")));
    }
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(StateLock(file))),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(lock_error(format!("cannot lock {label}: {error}"))),
    }
}

/// Append one timestamped line to `relay.log`, rotating to `relay.log.old`
/// when the file grows past the size cap.
pub fn log_line(state_dir: &Path, message: &str) {
    let _ = try_log_line(state_dir, message);
}

/// `log_line` for a caller that must know the line is in the log.
pub fn try_log_line(state_dir: &Path, message: &str) -> std::io::Result<()> {
    #[cfg(test)]
    forbid_real_home_state_dir(state_dir);
    let _ = crate::atomic_file::create_private_dir_all(state_dir);
    let log_path = state_dir.join("relay.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > LOG_MAX_BYTES {
            let _ = fs::rename(&log_path, state_dir.join("relay.log.old"));
        }
    }
    let mut file = fs::OpenOptions::new()
        .mode(0o600)
        .create(true)
        .append(true)
        .open(&log_path)?;
    let line = format!("{} {}\n", now_local_string(), message.replace('\n', " | "));
    file.write_all(line.as_bytes())
}

// ---------------------------------------------------------------------------
// Runtime info + heartbeat

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomCycleCount {
    pub chat: String,
    pub slug: String,
    pub read: usize,
    pub new: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Files captured this cycle (only nonzero when `files.enabled`).
    #[serde(default)]
    pub files: u32,
    pub files_failed: u32,
    /// Wall time this room's file pass cost, window close included.
    #[serde(default)]
    pub files_pass_ms: u64,
    /// 1 when this room's `scroll-bottom` failed this cycle, else 0.
    /// A transcript that merely fits its window is not a failure: the driver
    /// reports it as `scrollable:false`. The room's loaded rows were still
    /// listed once.
    #[serde(default)]
    pub files_scroll_failed: u32,
    /// Which reader produced this room's messages (`agent-kakao-driver`).
    /// Empty when the room was never read.
    #[serde(default)]
    pub engine: String,
    /// Reads of this room that failed this cycle.
    #[serde(default)]
    pub native_failures: u32,
    /// Milliseconds this room's opens spent in whole chat-list passes this
    /// cycle, the stale-retry re-open and a failed read's opens included
    /// (`KakaoClient::read_scan_ms`).
    #[serde(default)]
    pub open_scan_ms: u64,
    /// 1 when the read recovered through the stale-dump retry; a read
    /// still stale after it is a `native_failures` instead.
    #[serde(default)]
    pub stale_retries: u32,
    /// The driver's waits for the rendered transcript before this room's
    /// dumps this cycle, summed (the stale retry's too), and the dumps that
    /// came back not rendered (`ready` false; a driver that does not wait
    /// counts none), failed reads included (`KakaoClient::read_waits`).
    #[serde(default)]
    pub read_wait_ms: u64,
    #[serde(default)]
    pub read_not_ready: u32,
    /// Saves this cycle that opened a confirmation dialog, left for the
    /// operator.
    #[serde(default)]
    pub files_awaiting: u32,
    /// Saves this cycle whose non-friend download warning the driver accepted;
    /// also counted in `files` once they land.
    #[serde(default)]
    pub files_confirmed: u32,
    /// Shadow count: the skip-unchanged rule would have skipped this room.
    /// Recorded only; the room was opened as usual.
    #[serde(default)]
    pub would_skip: bool,
    /// The oldest loaded message was dated, newer than the prior
    /// mark and filed this cycle. Earlier messages may be missing.
    #[serde(default)]
    pub truncated: bool,
}

/// The local date of each room's last successful read, by slug, in
/// `state/last-read.json` as
/// `{"rooms": {"<slug>": {"name": "<room>", "date": "YYYY-MM-DD"}}}`. The
/// name guards against a slug that later passes to another room.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRead {
    #[serde(default)]
    pub rooms: BTreeMap<String, LastReadRoom>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastReadRoom {
    pub name: String,
    pub date: Date,
}

impl LastRead {
    /// The room's date, only when the slug's entry names this room (NFC);
    /// anything else is never read.
    pub fn date_of(&self, slug: &str, name: &str) -> Option<Date> {
        self.rooms
            .get(slug)
            .filter(|room| crate::rooms::nfc(&room.name) == crate::rooms::nfc(name))
            .map(|room| room.date)
    }

    pub fn record(&mut self, slug: &str, name: &str, date: Date) {
        let name = name.to_string();
        self.rooms
            .insert(slug.to_string(), LastReadRoom { name, date });
    }

    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("last-read.json")
    }

    /// A missing, unreadable or old-shape file (bare dates) starts empty:
    /// every room reads as never read, which never skips it.
    pub fn load(state_dir: &Path) -> Self {
        fs::read_to_string(Self::path(state_dir))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|err| err.to_string())?;
        crate::atomic_file::write_atomic(&Self::path(state_dir), &json)
    }
}

/// A pending `Save` press waiting on a confirmation dialog, as
/// `/api/status` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AwaitingFile {
    /// Confirmed dialog or an uncertain timed-out press.
    pub awaiting: String,
    pub room: String,
    pub name: String,
    pub pressed_at: String,
}

/// Nights in a row a room fails before it is escalated.
pub const ESCALATE_AFTER_NIGHTS: u32 = 3;

/// Consecutive failed cycles per room slug, persisted in
/// `state/rooms-failing.json` and published in the heartbeat as
/// `rooms_failing`. A skipped open, a failed read or an error storing a
/// message fails the room. Waiting for a complete transcript leaves a
/// previous storage failure unchanged until the relay can retry.
/// A room counts once per cycle id, even on a retry of a blocked cycle.
/// A failed room also carries why (`blocker`), and the read that
/// clears it is kept in `resolved` for 14 days. Both fields are
/// optional so files that lack them, and readers of only `count`/`cycle`,
/// keep working.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomsFailing {
    #[serde(default)]
    pub rooms: BTreeMap<String, FailingRoom>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "lenient_resolved"
    )]
    pub resolved: BTreeMap<String, Resolved>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailingRoom {
    #[serde(default)]
    pub count: u32,
    /// The cycle that counted last.
    #[serde(default)]
    pub cycle: String,
    /// Nights in a row (local dates) a scheduled cycle failed the room;
    /// `count` also counts manual cycles. None in a file from before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nights: Option<u32>,
    /// The night that counted last.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub night: String,
    /// When `nights` reached `ESCALATE_AFTER_NIGHTS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_at: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_blocker"
    )]
    pub blocker: Option<Blocker>,
}

/// A malformed `blocker` (a newer relay's shape) reads as none rather than
/// failing the file, which would drop every `count`/`cycle` on the next save.
fn lenient_blocker<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Blocker>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

/// Same for `resolved`: a malformed entry is skipped.
fn lenient_resolved<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Resolved>, D::Error> {
    let raw = BTreeMap::<String, serde_json::Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .filter_map(|(slug, value)| Some((slug, serde_json::from_value(value).ok()?)))
        .collect())
}

/// Why a room failed, as of its last failed cycle. `first_seen`
/// stays while the cause does; another cause starts it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocker {
    pub cause: crate::kakao::BlockerCause,
    pub detail: String,
    pub first_seen: String,
    pub last_seen: String,
}

/// A blocker a read without error cleared: the evidence the
/// operator's step worked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub cause: crate::kakao::BlockerCause,
    pub blocked_since: String,
    pub resolved_at: String,
    /// Messages that read returned.
    pub read: usize,
}

impl RoomsFailing {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("rooms-failing.json")
    }

    /// A missing or unreadable file starts empty: alerting is best effort,
    /// never a reason to stop a cycle.
    pub fn load(state_dir: &Path) -> Self {
        fs::read_to_string(Self::path(state_dir))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        crate::atomic_file::create_private_dir_all(state_dir)
            .map_err(|err| format!("cannot create state dir: {err}"))?;
        let json = serde_json::to_vec_pretty(self).map_err(|err| err.to_string())?;
        crate::atomic_file::write_atomic(&Self::path(state_dir), &json)
    }

    /// One room's cycle at `now`: `Ok(read)` for a read without error (the
    /// messages it read), `Err((cause, detail))` for a failed one.
    pub fn record(
        &mut self,
        slug: &str,
        outcome: Result<usize, (crate::kakao::BlockerCause, String)>,
        cycle: &str,
        now: &ZonedDateTime,
    ) {
        let at = fmt_time(now);
        // ponytail: a fixed 14 days; make it configurable if operators need a longer trail.
        let cutoff = now.timestamp() - jiff::SignedDuration::from_hours(14 * 24);
        self.resolved.retain(|_, resolved| {
            parse_rfc3339(&resolved.resolved_at).is_some_and(|when| when >= cutoff)
        });
        let (cause, detail) = match outcome {
            Ok(read) => {
                let blocker = self.rooms.remove(slug).and_then(|room| room.blocker);
                if let Some(blocker) = blocker {
                    let resolved = Resolved {
                        cause: blocker.cause,
                        blocked_since: blocker.first_seen,
                        resolved_at: at,
                        read,
                    };
                    self.resolved.insert(slug.to_string(), resolved);
                }
                return;
            }
            Err(failure) => failure,
        };
        // Blocked again: the earlier resolution no longer holds.
        self.resolved.remove(slug);
        let room = self.rooms.entry(slug.to_string()).or_default();
        if room.nights.is_none() {
            // An entry from before `nights` existed: in daily mode its cycle id is a date
            // and `count` counted dates. An interval-mode count says nothing
            // about nights.
            let daily = Date::strptime("%Y-%m-%d", &room.cycle).is_ok();
            room.nights = Some(if daily { room.count } else { 0 });
            if daily {
                room.night = room.cycle.clone();
            }
        }
        if room.count == 0 || room.cycle != cycle {
            room.count += 1;
            room.cycle = cycle.to_string();
        }
        let first_seen = match &room.blocker {
            Some(blocker) if blocker.cause == cause => blocker.first_seen.clone(),
            _ => at.clone(),
        };
        room.blocker = Some(Blocker {
            cause,
            detail,
            first_seen,
            last_seen: at,
        });
    }

    /// Count the scheduled cycle of `night` against a room `record` has just
    /// failed, once per night. Returns the nights in a row when this
    /// escalates the room: once, until a read without error removes
    /// the entry.
    pub fn count_night(&mut self, slug: &str, night: &str, now: &ZonedDateTime) -> Option<u32> {
        let room = self.rooms.get_mut(slug)?;
        let mut nights = room.nights.unwrap_or(0);
        if room.night != night {
            nights += 1;
            room.nights = Some(nights);
            room.night = night.to_string();
        }
        if nights < ESCALATE_AFTER_NIGHTS || room.escalated_at.is_some() {
            return None;
        }
        room.escalated_at = Some(fmt_time(now));
        Some(nights)
    }
}

#[derive(Serialize)]
struct RoomFailing<'a> {
    slug: &'a str,
    count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualState {
    Queued,
    Running,
    FailedToStart,
    Blocked,
    Partial,
    Completed,
}

/// Evidence for one accepted request. Only the authenticated UI sees this.
#[derive(Debug, Clone, Serialize)]
pub struct ManualOperation {
    pub id: String,
    pub state: ManualState,
    pub selected: usize,
    pub attempted: usize,
    pub failed: usize,
    pub cycle_id: Option<String>,
    pub error: Option<String>,
}

/// In-memory view of the relay, shared between the poller thread and the UI.
/// Serialized into `status/relay.json` every cycle.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RuntimeInfo {
    pub started_at: Option<String>,
    pub last_cycle_started: Option<String>,
    pub last_cycle_finished: Option<String>,
    pub next_poll_at: Option<String>,
    pub next_run_at: Option<String>,
    pub schedule_time: Option<String>,
    pub schedule_timezone: Option<String>,
    /// Kept under the original wire name. The date follows schedule_timezone.
    pub last_claimed_kst_date: Option<String>,
    pub schedule_due: bool,
    pub schedule_mode: Option<String>,
    pub schedule_interval_seconds: Option<u64>,
    pub cycle_in_progress: bool,
    /// What started the current (or most recent) cycle: "scheduled" or
    /// "manual". The UI labels the running cycle with it.
    pub cycle_kind: Option<&'static str>,
    /// Rooms queued by the UI for a manual run, taken by the poll loop on its
    /// next tick. In-memory only: a queued request does not survive a restart.
    #[serde(skip)]
    pub pending_manual: Option<Vec<String>>,
    #[serde(skip)]
    pub manual_active: Option<ManualOperation>,
    #[serde(skip)]
    pub last_manual: Option<ManualOperation>,
    pub room_counts: Vec<RoomCycleCount>,
    pub files_captured_last_cycle: u32,
    /// Total wall time the file pass cost across all rooms last cycle.
    pub files_pass_ms_last_cycle: u64,
    /// Every room's `open_scan_ms` last cycle, summed.
    pub open_scan_ms_last_cycle: u64,
    /// Every room's `stale_retries` last cycle, summed.
    pub stale_retries_last_cycle: u32,
    /// Every room's `read_wait_ms` and `read_not_ready` last cycle, summed.
    pub read_wait_ms_last_cycle: u64,
    pub read_not_ready_last_cycle: u32,
    /// Scrolls and presses refused last cycle because a dialog is open:
    /// a dialog that outlives its awaiting entry stays visible.
    pub files_dialog_refusals_last_cycle: u32,
    /// Every room's `files_confirmed` last cycle, summed.
    pub files_confirmed_last_cycle: u32,
    /// Rooms whose `truncated` was set last cycle.
    pub truncated_last_cycle: u32,
    /// Pending presses waiting on a confirmation dialog, from the file
    /// ring after the cycle-start reconcile and at cycle end.
    pub files_awaiting_confirmation: Vec<AwaitingFile>,
    /// `kakao.ready`: the driver's `status` at cycle start, false on a
    /// block.
    pub kakao_ready: Option<bool>,
    /// What `status` reported, or why the cycle blocked.
    pub kakao_detail: Option<String>,
    pub kakao_driver: Option<String>,
    pub sync_root_writable: Option<bool>,
    pub last_error: Option<String>,
    #[serde(serialize_with = "serialize_tail")]
    pub errors: VecDeque<String>,
    /// State access can block collection independently of sending.
    #[serde(skip)]
    pub collection_error: Option<String>,
    /// A driver, rename or configuration block also stops the send queue.
    #[serde(skip)]
    pub block_logged: Option<String>,
    /// Suppress repeated file storage warnings independently of driver blocks.
    #[serde(skip)]
    pub files_preflight_logged: Option<String>,
    /// Only this reason may be cleared by a passive driver probe.
    #[serde(skip)]
    pub driver_block: Option<String>,
    /// Only this exact block can end when the photo journal is moved aside.
    #[serde(skip)]
    pub photo_block: Option<String>,
    /// The block a config that would not load replaced: back in force once
    /// the config loads, since only a cycle that runs unblocked ends it.
    #[serde(skip)]
    pub block_under_config: Option<String>,
    /// The newest cycle with news, so a failed write of
    /// `status/last-cycle.json` does not lose it for the next record.
    #[serde(skip)]
    pub last_news_cycle: Option<crate::cycle_record::KnownNews>,
    /// The last cycle that attempted a room.
    pub last_cycle_summary: Option<crate::cycle_record::CycleSummary>,
}

fn serialize_tail<S>(tail: &VecDeque<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(tail.len()))?;
    for item in tail {
        seq.serialize_element(item)?;
    }
    seq.end()
}

impl RuntimeInfo {
    pub(crate) fn kakao_block<'a>(&'a self, photo_review: Option<&'a str>) -> Option<&'a str> {
        photo_review
            .or(self.block_logged.as_deref())
            .or(self.collection_error.as_deref())
    }

    pub fn queue_manual(&mut self, id: String, names: Vec<String>) -> bool {
        if self.cycle_in_progress || self.pending_manual.is_some() || self.manual_active.is_some() {
            return false;
        }
        self.manual_active = Some(ManualOperation {
            id,
            state: ManualState::Queued,
            selected: names.len(),
            attempted: 0,
            failed: 0,
            cycle_id: None,
            error: None,
        });
        self.pending_manual = Some(names);
        true
    }

    pub(crate) fn now_string(&self) -> String {
        let zone = self
            .schedule_timezone
            .as_deref()
            .and_then(|name| TimeZone::get(name).ok())
            .unwrap_or_else(TimeZone::system);
        fmt_time(&Timestamp::now().to_zoned_datetime(zone))
    }

    pub fn push_error(&mut self, message: String) {
        let line = format!("{} {message}", self.now_string());
        self.last_error = Some(line.clone());
        self.errors.push_back(line);
        while self.errors.len() > ERROR_TAIL_LEN {
            self.errors.pop_front();
        }
    }
}

/// Relay is the ONLY writer of these sync-bus subtrees.
pub fn ensure_bus_dirs(sync_root: &Path) -> Result<(), String> {
    for sub in [
        "status",
        "rooms",
        "messages",
        "media/_incoming",
        "outbox/pending",
        "outbox/attachments",
        "outbox/done",
    ] {
        crate::atomic_file::create_private_dir_all(&sync_root.join(sub))
            .map_err(|err| format!("cannot create {}: {err}", sync_root.join(sub).display()))?;
    }
    Ok(())
}

/// Probe that the sync root is writable (creates and removes a dotfile).
pub fn sync_root_writable(sync_root: &Path) -> bool {
    let probe = sync_root.join("status/.write-probe");
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[derive(Serialize)]
struct Heartbeat<'a> {
    state: &'static str,
    heartbeat_at: String,
    poll_interval_seconds: u64,
    started_at: Option<&'a str>,
    last_cycle_started: Option<&'a str>,
    last_cycle_finished: Option<&'a str>,
    next_poll_at: Option<&'a str>,
    next_run_at: Option<&'a str>,
    schedule_time: Option<&'a str>,
    schedule_timezone: &'a str,
    last_claimed_kst_date: Option<&'a str>,
    schedule_due: bool,
    heartbeat_interval_seconds: u64,
    interval_seconds: u64,
    schedule: ScheduleHeartbeat<'a>,
    rooms: &'a [RoomCycleCount],
    rooms_failing: Vec<RoomFailing<'a>>,
    files_captured_last_cycle: u32,
    truncated_last_cycle: u32,
    last_cycle_summary: Option<&'a crate::cycle_record::CycleSummary>,
    kakao: KakaoHeartbeat<'a>,
    send_enabled: bool,
    sync_root: String,
    sync_root_writable: Option<bool>,
    last_error: Option<&'a str>,
    error_tail: Vec<&'a str>,
}

#[derive(Serialize)]
struct ScheduleHeartbeat<'a> {
    mode: &'a str,
    time: Option<&'a str>,
    timezone: &'a str,
    next_run_at: Option<&'a str>,
    last_claimed_kst_date: Option<&'a str>,
    due: bool,
    heartbeat_interval_seconds: u64,
    interval_seconds: Option<u64>,
    running: bool,
}

#[derive(Serialize)]
struct KakaoHeartbeat<'a> {
    ready: Option<bool>,
    detail: Option<&'a str>,
    driver: Option<&'a str>,
    block: Option<&'a str>,
}

/// Write `status/relay.json` on the bus. Called by the independent heartbeat
/// thread every 60 seconds, even when paused or idle, so the consumer can tell
/// a live-paused relay from a dead one.
pub fn write_heartbeat(
    config: &Config,
    state_dir: &Path,
    runtime: &RuntimeInfo,
) -> Result<(), String> {
    let sync_root = config.sync_root();
    let paused = is_paused(state_dir);
    // Read from the state file, not the runtime, so a restart publishes the
    // counts at once instead of an empty list until the next cycle.
    let failing = RoomsFailing::load(state_dir);
    let schedule_time = runtime.schedule_time.as_deref().or_else(|| {
        config
            .schedule
            .as_ref()
            .map(|schedule| schedule.time.as_str())
    });
    let schedule_mode = runtime
        .schedule_mode
        .as_deref()
        .unwrap_or(config.schedule_mode());
    let zone = config.time_zone();
    let timezone = zone
        .iana_name()
        .ok_or("Cannot determine the local time zone")?;
    let heartbeat = Heartbeat {
        state: if paused { "paused" } else { "running" },
        heartbeat_at: config.now_string(),
        poll_interval_seconds: config.poll_interval_seconds,
        started_at: runtime.started_at.as_deref(),
        last_cycle_started: runtime.last_cycle_started.as_deref(),
        last_cycle_finished: runtime.last_cycle_finished.as_deref(),
        next_poll_at: runtime.next_poll_at.as_deref(),
        next_run_at: runtime.next_run_at.as_deref(),
        schedule_time,
        schedule_timezone: timezone,
        last_claimed_kst_date: runtime.last_claimed_kst_date.as_deref(),
        schedule_due: runtime.schedule_due,
        heartbeat_interval_seconds: 60,
        interval_seconds: 60,
        schedule: ScheduleHeartbeat {
            mode: schedule_mode,
            time: schedule_time,
            timezone,
            next_run_at: runtime.next_run_at.as_deref(),
            last_claimed_kst_date: runtime.last_claimed_kst_date.as_deref(),
            due: runtime.schedule_due,
            heartbeat_interval_seconds: 60,
            interval_seconds: runtime.schedule_interval_seconds,
            running: runtime.cycle_in_progress,
        },
        rooms: &runtime.room_counts,
        rooms_failing: failing
            .rooms
            .iter()
            .filter(|(_, room)| room.count >= 1)
            .map(|(slug, room)| RoomFailing {
                slug,
                count: room.count,
            })
            .collect(),
        files_captured_last_cycle: runtime.files_captured_last_cycle,
        truncated_last_cycle: runtime.truncated_last_cycle,
        last_cycle_summary: runtime.last_cycle_summary.as_ref(),
        kakao: KakaoHeartbeat {
            ready: runtime.kakao_ready,
            detail: runtime.kakao_detail.as_deref(),
            driver: runtime.kakao_driver.as_deref(),
            block: runtime.kakao_block(crate::files::photo_review(state_dir)),
        },
        send_enabled: config.send.enabled,
        sync_root: sync_root.display().to_string(),
        sync_root_writable: runtime.sync_root_writable,
        last_error: runtime.last_error.as_deref(),
        error_tail: runtime.errors.iter().map(String::as_str).collect(),
    };
    let json = serde_json::to_string_pretty(&heartbeat)
        .map_err(|err| format!("cannot serialize heartbeat: {err}"))?;
    crate::atomic_file::write_atomic(&sync_root.join("status/relay.json"), json.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kakao::BlockerCause;

    #[test]
    fn pause_flag_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!is_paused(tmp.path()));
        set_paused(tmp.path(), true).unwrap();
        assert!(is_paused(tmp.path()));
        set_paused(tmp.path(), false).unwrap();
        assert!(!is_paused(tmp.path()));
    }

    #[test]
    fn heartbeat_is_written_even_when_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_root = tmp.path().join("bus");
        let state_dir = tmp.path().join("state");
        let config = Config {
            sync_root: sync_root.display().to_string(),
            schedule: Some(crate::config::ScheduleConfig::default()),
            timezone: Some(TimeZone::get("Asia/Seoul").unwrap()),
            ..Config::default()
        };
        ensure_bus_dirs(&sync_root).unwrap();
        set_paused(&state_dir, true).unwrap();

        write_heartbeat(&config, &state_dir, &RuntimeInfo::default()).unwrap();

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(sync_root.join("status/relay.json")).unwrap())
                .unwrap();
        assert_eq!(json["state"], "paused");
        assert!(json["heartbeat_at"].is_string());
        // The consumer needs the effective interval to compute staleness.
        assert_eq!(json["poll_interval_seconds"], 300);
        assert_eq!(json["schedule"]["time"], "03:00");
        assert_eq!(json["schedule"]["mode"], "daily");
        assert_eq!(json["schedule"]["timezone"], "Asia/Seoul");
        assert_eq!(json["schedule"]["heartbeat_interval_seconds"], 60);
        assert_eq!(
            json["schedule"]["interval_seconds"],
            serde_json::Value::Null
        );
        assert_eq!(json["heartbeat_interval_seconds"], 60);
        assert_eq!(json["interval_seconds"], 60);
    }

    #[test]
    fn legacy_heartbeat_preserves_interval_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_root = tmp.path().join("bus");
        let state_dir = tmp.path().join("state");
        let config = Config {
            sync_root: sync_root.display().to_string(),
            ..Config::default()
        };
        ensure_bus_dirs(&sync_root).unwrap();
        write_heartbeat(
            &config,
            &state_dir,
            &RuntimeInfo {
                schedule_mode: Some("legacy_interval".to_string()),
                schedule_interval_seconds: Some(300),
                ..RuntimeInfo::default()
            },
        )
        .unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(sync_root.join("status/relay.json")).unwrap())
                .unwrap();
        assert_eq!(json["schedule"]["mode"], "legacy_interval");
        assert_eq!(json["schedule"]["time"], serde_json::Value::Null);
        assert_eq!(json["poll_interval_seconds"], 300);
        assert_eq!(json["interval_seconds"], 60);
        assert_eq!(json["schedule"]["interval_seconds"], 300);
    }

    #[test]
    fn only_exact_claim_markers_older_than_thirty_days_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let today = Date::new(2025, 12, 23).unwrap();
        let old = ["daily-claimed-2025-11-22", "daily-claimed-2025-01-01"];
        let kept = [
            "daily-claimed-2025-11-23", // exactly 30 days
            "daily-claimed-2025-12-23",
            "daily-claimed-2027-01-01",
            "daily-claimed-2025-1-1",
            "daily-claimed-2025-02-30",
            "daily-claimed--0001-01-01",
            "daily-claimed-+2025-01-01",
            "daily-claimed-2025-01-01.recovery-backup",
            "daily-claimed-2025-01-01 ",
            "my-daily-claimed-2025-01-01",
            DAILY_CLAIM_FILE,
        ];
        for name in old.iter().chain(&kept) {
            fs::write(dir.join(name), "2025-01-01\n").unwrap();
        }
        fs::create_dir(dir.join("daily-claimed-2025-01-02")).unwrap();
        std::os::unix::fs::symlink(
            dir.join(DAILY_CLAIM_FILE),
            dir.join("daily-claimed-2025-01-03"),
        )
        .unwrap();

        assert_eq!(prune_daily_claims(dir, today), Ok(old.len()));

        let mut left: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected: Vec<String> = kept.iter().map(|name| name.to_string()).collect();
        expected.push("daily-claimed-2025-01-02".to_string());
        expected.push("daily-claimed-2025-01-03".to_string());
        expected.sort();
        assert_eq!(left, expected);
        assert_eq!(prune_daily_claims(dir, today), Ok(0));
        assert_eq!(prune_daily_claims(&dir.join("missing"), today), Ok(0));
    }

    #[test]
    fn daily_claim_is_persistent_and_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        // claimed_date only reports today's claim, so the test must claim today.
        let date = now_local().date();
        assert_eq!(claimed_date(tmp.path(), date), None);
        set_paused(tmp.path(), true).unwrap();
        assert!(!claim_daily_run(tmp.path(), date).unwrap());
        assert_eq!(claimed_date(tmp.path(), date), None);
        set_paused(tmp.path(), false).unwrap();
        assert!(claim_daily_run(tmp.path(), date).unwrap());
        assert_eq!(claimed_date(tmp.path(), date), Some(date));
        assert!(!claim_daily_run(tmp.path(), date).unwrap());
        assert!(!tmp
            .path()
            .join(format!("{DAILY_CLAIM_PREFIX}{date}"))
            .to_string_lossy()
            .is_empty());
    }

    #[test]
    fn wire_time_accepts_seconds_with_an_offset_and_keeps_kst_precision() {
        let at = parse_rfc3339("2026-12-23T15:00:01.123456789Z").unwrap();
        assert_eq!(
            parse_rfc3339("2026-12-24T00:00:01.123456789+09:00"),
            Some(at)
        );
        assert_eq!(parse_rfc3339("2026-12-23 15:00:01.12345678912Z"), Some(at));
        assert_eq!(
            fmt_time(&at.to_zoned_datetime(kst())),
            "2026-12-24T00:00:01+09:00"
        );
        for invalid in [
            "20261223T150001Z",
            "2026-12-23T15:00Z",
            "2026-12-23T15:00:01",
            "2026-12-23T15:00:01Z[UTC]",
            "2026-12-23T15:00:01+09",
            "2026-12-23T15:00:01+0900",
            "2026-12-23T15:00:01+24:00",
            "2026-12-23T15:00:01.Z",
            "2026-02-30T15:00:01Z",
        ] {
            assert!(parse_rfc3339(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn next_schedule_handles_before_exact_after_and_midnight() {
        let date = Date::new(2026, 8, 23).unwrap();
        let before = date.at(2, 59, 59, 0).to_zoned_datetime(kst()).unwrap();
        let exact = date.at(3, 0, 0, 0).to_zoned_datetime(kst()).unwrap();
        let after = date.at(4, 0, 0, 0).to_zoned_datetime(kst()).unwrap();
        let midnight = jiff::civil::date(2026, 8, 24)
            .at(0, 1, 0, 0)
            .to_zoned_datetime(kst())
            .unwrap();
        assert_eq!(
            next_schedule_at(&before, 180, None),
            schedule_at(date, 180, &kst())
        );
        assert_eq!(
            next_schedule_at(&exact, 180, None),
            schedule_at(date, 180, &kst())
        );
        assert_eq!(
            next_schedule_at(&after, 180, None),
            schedule_at(date, 180, &kst())
        );
        assert_eq!(
            next_schedule_at(&after, 180, Some(date)),
            schedule_at(date.tomorrow().unwrap(), 180, &kst())
        );
        assert_eq!(
            next_schedule_at(&midnight, 180, Some(date)),
            schedule_at(date.tomorrow().unwrap(), 180, &kst())
        );
    }

    #[test]
    fn concurrent_daily_claim_has_one_winner() {
        let tmp = tempfile::tempdir().unwrap();
        let date = now_local().date();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let state_dir = std::sync::Arc::new(tmp.path().to_path_buf());
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = barrier.clone();
            let state_dir = state_dir.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                claim_daily_run(&state_dir, date).unwrap()
            }));
        }
        let winners = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1);
        assert!(daily_claim_marker_path(tmp.path(), date).exists());
    }

    #[test]
    fn legacy_claim_marker_remains_read_compatible() {
        let tmp = tempfile::tempdir().unwrap();
        let date = now_local().date();
        fs::write(tmp.path().join(DAILY_CLAIM_FILE), format!("{date}\n")).unwrap();
        assert!(is_daily_claimed(tmp.path(), date));
        assert!(!claim_daily_run(tmp.path(), date).unwrap());
    }

    #[test]
    fn unclaim_only_removes_date_specific_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let date = now_local().date();
        assert!(claim_daily_run(tmp.path(), date).unwrap());
        assert!(unclaim_daily_run(tmp.path(), date));
        assert!(!is_daily_claimed(tmp.path(), date));
        fs::write(tmp.path().join(DAILY_CLAIM_FILE), format!("{date}\n")).unwrap();
        assert!(!unclaim_daily_run(tmp.path(), date));
        assert!(is_daily_claimed(tmp.path(), date));
    }

    /// Nights in a row, once per night, escalated once; a manual
    /// failure (`record` alone) never counts, even before the same night's
    /// scheduled one, and a success starts over.
    #[test]
    fn a_room_escalates_once_after_three_failed_nights() {
        let mut failing = RoomsFailing::default();
        let now = now_local();
        let fail = |failing: &mut RoomsFailing, night: &str, scheduled: bool| {
            let refused = Err((BlockerCause::SearchMiss, "missed".to_string()));
            failing.record("garden-club", refused, night, &now);
            scheduled
                .then(|| failing.count_night("garden-club", night, &now))
                .flatten()
        };
        assert_eq!(fail(&mut failing, "2026-12-01", true), None);
        assert_eq!(fail(&mut failing, "2026-12-02", true), None);
        failing.record("garden-club", Ok(1), "2026-12-03", &now);

        assert_eq!(fail(&mut failing, "2026-12-04", false), None);
        assert_eq!(failing.rooms["garden-club"].nights, Some(0));
        assert_eq!(fail(&mut failing, "2026-12-04", true), None);
        assert_eq!(fail(&mut failing, "2026-12-04", true), None);
        assert_eq!(fail(&mut failing, "2026-12-05", true), None);
        assert_eq!(fail(&mut failing, "2026-12-06", false), None);
        assert_eq!(failing.rooms["garden-club"].nights, Some(2));
        // The file carries the count and the flag over a restart.
        let tmp = tempfile::tempdir().unwrap();
        failing.save(tmp.path()).unwrap();
        let mut failing = RoomsFailing::load(tmp.path());
        assert_eq!(fail(&mut failing, "2026-12-06", true), Some(3));
        failing.save(tmp.path()).unwrap();
        let mut failing = RoomsFailing::load(tmp.path());
        assert!(failing.rooms["garden-club"].escalated_at.is_some());
        assert_eq!(fail(&mut failing, "2026-12-07", true), None);
        assert_eq!(failing.rooms["garden-club"].nights, Some(4));
        failing.record("garden-club", Ok(1), "2026-12-08", &now);
        assert!(failing.rooms.is_empty());
    }

    /// A room that has been failing since before the night count is
    /// escalated by its next failed night; an interval-mode count is not
    /// nights.
    #[test]
    fn a_count_from_before_the_night_count_is_taken_over_in_daily_mode() {
        for (cycle, expected) in [("2026-12-05", Some(24)), ("1800000000000000000", None)] {
            let raw = format!(r#"{{"rooms":{{"garden-club":{{"count":23,"cycle":"{cycle}"}}}}}}"#);
            let mut failing: RoomsFailing = serde_json::from_str(&raw).unwrap();
            let refused = Err((BlockerCause::SearchMiss, "missed".to_string()));
            failing.record("garden-club", refused, "2026-12-06", &now_local());
            assert_eq!(
                failing.count_night("garden-club", "2026-12-06", &now_local()),
                expected
            );
        }
    }

    /// A room counts at most once per cycle id; a clean read resets it.
    #[test]
    fn rooms_failing_counts_a_room_once_per_cycle() {
        let mut failing = RoomsFailing::default();
        let now = now_local();
        let refused = || Err((BlockerCause::RefusedOther, "refused".to_string()));
        for cycle in [
            "2026-10-03",
            "2026-10-03",
            "2026-10-04",
            "2026-10-04",
            "2026-10-05",
        ] {
            failing.record("garden-club", refused(), cycle, &now);
        }
        assert_eq!(failing.rooms["garden-club"].count, 3);
        failing.record("garden-club", Ok(0), "2026-10-05", &now);
        assert!(failing.rooms.is_empty());
        failing.record("garden-club", refused(), "2026-10-05", &now);
        assert_eq!(failing.rooms["garden-club"].count, 1);
    }

    /// A blocker keeps its first sighting while the cause holds, starts
    /// over on another cause, and a read without error moves it to
    /// `resolved` with the messages read, kept 14 days and dropped when the
    /// room fails again.
    #[test]
    fn a_blocker_lives_until_a_clean_read_resolves_it() {
        let at = |day, hour| {
            jiff::civil::date(2026, 10, day)
                .at(hour, 0, 0, 0)
                .to_zoned_datetime(kst())
                .unwrap()
        };
        let fail = |cause, detail: &str| Err((cause, detail.to_string()));
        let mut failing = RoomsFailing::default();
        failing.record(
            "garden-club",
            fail(BlockerCause::OpenWindowSharedTitle, "first"),
            "2026-10-08",
            &at(8, 3),
        );
        failing.record(
            "garden-club",
            fail(BlockerCause::OpenWindowSharedTitle, "second"),
            "2026-10-09",
            &at(9, 3),
        );
        let blocker = failing.rooms["garden-club"].blocker.clone().unwrap();
        assert_eq!(blocker.cause, BlockerCause::OpenWindowSharedTitle);
        assert_eq!(blocker.detail, "second");
        assert_eq!(blocker.first_seen, "2026-10-08T03:00:00+09:00");
        assert_eq!(blocker.last_seen, "2026-10-09T03:00:00+09:00");
        assert_eq!(failing.rooms["garden-club"].count, 2);

        failing.record(
            "garden-club",
            fail(BlockerCause::SeveralRows, "third"),
            "2026-10-10",
            &at(10, 3),
        );
        let blocker = failing.rooms["garden-club"].blocker.clone().unwrap();
        assert_eq!(blocker.cause, BlockerCause::SeveralRows);
        assert_eq!(blocker.first_seen, "2026-10-10T03:00:00+09:00");

        failing.record("garden-club", Ok(30), "2026-10-10", &at(10, 9));
        assert!(failing.rooms.is_empty());
        assert_eq!(
            failing.resolved["garden-club"],
            Resolved {
                cause: BlockerCause::SeveralRows,
                blocked_since: "2026-10-10T03:00:00+09:00".to_string(),
                resolved_at: "2026-10-10T09:00:00+09:00".to_string(),
                read: 30,
            }
        );
        // A clean read of a room never blocked records nothing.
        failing.record("chess-circle", Ok(5), "2026-10-10", &at(10, 9));
        assert_eq!(failing.resolved.len(), 1);

        // Kept 14 days, then pruned by the next record.
        failing.record("chess-circle", Ok(5), "2026-10-24", &at(24, 9));
        assert_eq!(failing.resolved.len(), 1);
        failing.record("chess-circle", Ok(5), "2026-10-24", &at(24, 10));
        assert!(failing.resolved.is_empty());

        // Failing again drops the room's earlier resolution.
        failing.record(
            "garden-club",
            fail(BlockerCause::SearchMiss, "x"),
            "a",
            &at(24, 11),
        );
        failing.record("garden-club", Ok(1), "a", &at(24, 12));
        failing.record(
            "garden-club",
            fail(BlockerCause::SearchMiss, "y"),
            "b",
            &at(25, 3),
        );
        assert!(failing.resolved.is_empty());
    }

    /// The file from before the blocker fields loads as it was and
    /// saves without them, so readers of `rooms[slug].count/cycle` keep
    /// working.
    #[test]
    fn a_rooms_failing_file_from_before_blockers_still_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let old = r#"{"rooms":{"ab-0a1b2c3d":{"count":1,"cycle":"2026-10-09"}}}"#;
        fs::write(RoomsFailing::path(tmp.path()), old).unwrap();
        let failing = RoomsFailing::load(tmp.path());
        assert_eq!(failing.rooms["ab-0a1b2c3d"].count, 1);
        assert_eq!(failing.rooms["ab-0a1b2c3d"].blocker, None);
        failing.save(tmp.path()).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(RoomsFailing::path(tmp.path())).unwrap())
                .unwrap();
        assert_eq!(
            saved,
            serde_json::from_str::<serde_json::Value>(old).unwrap()
        );
    }

    /// A cause or entry from a newer relay must not drop the file.
    #[test]
    fn a_rooms_failing_file_from_a_newer_relay_keeps_its_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = r#"{"rooms":{"a":{"count":3,"cycle":"c1","blocker":{"cause":"some_future_cause","detail":"d","first_seen":"x","last_seen":"y"}},"b":{"count":2,"cycle":"c2","blocker":{"cause":7}}},"resolved":{"a":{"cause":"search_miss"},"b":{"cause":"row_moved","blocked_since":"s","resolved_at":"r","read":1}}}"#;
        fs::write(RoomsFailing::path(tmp.path()), raw).unwrap();
        let failing = RoomsFailing::load(tmp.path());
        let a = &failing.rooms["a"];
        assert_eq!((a.count, a.cycle.as_str()), (3, "c1"));
        assert_eq!(
            a.blocker.as_ref().unwrap().cause,
            BlockerCause::RefusedOther
        );
        assert_eq!(failing.rooms["b"].count, 2);
        assert_eq!(failing.rooms["b"].blocker, None);
        assert_eq!(failing.resolved.len(), 1);
        assert!(failing.resolved.contains_key("b"));
    }

    #[test]
    fn error_tail_is_capped() {
        let mut runtime = RuntimeInfo::default();
        for i in 0..(ERROR_TAIL_LEN + 10) {
            runtime.push_error(format!("error {i}"));
        }
        assert_eq!(runtime.errors.len(), ERROR_TAIL_LEN);
        assert!(runtime.last_error.unwrap().contains("error 59"));
    }
}
