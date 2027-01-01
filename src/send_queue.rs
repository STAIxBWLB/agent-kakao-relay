//! Outbox consumer: other machines drop `kakao-send/v1` requests into
//! `outbox/pending/`, this relay validates and sends them through the
//! driver's `send`, then moves them to `outbox/done/` with the result
//! appended.
//!
//! Safety rails, in validation order:
//! 1. `send.enabled` master switch — nothing is even inspected while off.
//! 2. A request with an attachment fails as unsupported, whatever else it
//!    holds: only text is sent, and its text is not sent alone.
//! 3. The chat must be enabled and in the config's `send_allowed` allowlist.
//! 4. The chat name is re-resolved against a fresh chats scan: exactly one
//!    room, not an ambiguous title, else no send (also when the scan
//!    failed). We never guess a room. The driver's `send` then opens it with
//!    `open`'s whole-list check.
//!
//! Every rail but the fourth needs no KakaoTalk: a pass settles those
//! requests first and runs the Chats-tab guard and the scan only when a
//! request is left to send. Enabled, send-allowed and master settings are
//! reloaded after that scan before the in-flight marker is written.
//!
//! A failed, refused or unverified send is archived as failed and never
//! retried: a send whose press went out may have arrived. Before the
//! driver runs, the relay writes an in-flight marker into its own state dir
//! (`<state>/send-inflight/<id>.json`, owner-only, never on the bus, so
//! `done/` only ever holds final results); without it there is no send and
//! the request stays pending. An id with a marker counts as attempted. The
//! driver's outcome is recorded in the marker before the final `done/`
//! write; a marker left behind becomes, at the start of the next pass, the
//! `done/` record of that outcome, or, with none recorded, a failed one
//! saying the message may or may not have been sent. It is never sent
//! again. Refusals also go through the private marker so a failed final
//! write cannot turn a recorded refusal into a send on a later pass.
//!
//! Idempotency: a request id already present in `outbox/done/` is never
//! re-sent. Malformed or unknown requests go to `done/` as failed — no
//! infinite retry.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::config::{Config, RoomKind};
use crate::kakao::{KakaoClient, KakaoError};
use crate::state;

pub const MIN_FILE_AGE: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
// Malformed input can expand sixfold when escaped in a failure record.
// Allow room for that and the result, but bound reads from both stores.
const MAX_RECORD_BYTES: u64 = 8 * MAX_REQUEST_BYTES;

fn try_queue_lock(state_dir: &Path) -> Result<Option<state::StateLock>, String> {
    use std::sync::{LazyLock, Mutex};

    // Report a busy interval once for each state folder. A successful
    // acquisition makes the next contention visible again.
    static BUSY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    let lock = state::try_state_lock(state_dir, "send-queue.lock", "send queue")?;
    let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    if lock.is_some() {
        busy.remove(state_dir);
    } else if busy.insert(state_dir.to_owned()) {
        state::log_line(
            state_dir,
            "send queue is already processing in another pass or relay. Leave pending requests in place and wait for the next pass.",
        );
    }
    Ok(lock)
}

fn queue_lock_or_log(state_dir: &Path) -> Option<state::StateLock> {
    match try_queue_lock(state_dir) {
        Ok(lock) => lock,
        Err(error) => {
            state::log_line(state_dir, &format!("send queue: {error}"));
            None
        }
    }
}

/// Sending backend, abstracted so tests can use a mock.
pub trait Sender {
    fn send_text(&self, chat: &str, kind: Option<RoomKind>, text: &str) -> Result<(), KakaoError>;
}

impl Sender for KakaoClient {
    fn send_text(&self, chat: &str, kind: Option<RoomKind>, text: &str) -> Result<(), KakaoError> {
        self.send(chat, text, kind)
    }
}

/// The fresh scan rail 2 checks against: each scanned title and whether it
/// is ambiguous (`rooms::by_title`), or why the scan failed.
pub type FreshRooms = Result<Vec<(String, bool)>, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOutcome {
    /// Master switch off: file left untouched in pending/.
    Disabled,
    /// File too fresh (still syncing): left for the next pass.
    TooNew,
    /// Id already in done/: stale pending copy removed, never re-sent.
    AlreadyDone,
    /// Sent successfully, moved to done/ with ok=true.
    Sent,
    /// Validation or send failure, moved to done/ with ok=false.
    Failed(String),
    /// Storage needs attention. Keep the request pending for recovery.
    Deferred(String),
}

#[derive(Serialize)]
struct SendResult {
    ok: bool,
    error: Option<String>,
    sent_at: String,
}

/// The error of a send a relay stop cut off.
const STOPPED_MID_SEND: &str = "the relay stopped in the middle of this send: the message may or may not have been sent; it is never sent again";

/// The relay's marker of a send under way: in its own state dir, never on
/// the bus.
fn marker_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join("send-inflight").join(format!("{id}.json"))
}

/// The screened request has no result until the driver returns.
fn write_marker(marker: &Path, request: &serde_json::Value) -> Result<(), String> {
    let json = serde_json::to_vec(request).map_err(|err| err.to_string())?;
    crate::atomic_file::write_atomic_private(marker, &json)
}

/// An inaccessible path is not evidence that a request is new.
fn record_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("cannot inspect {}: {err}", path.display())),
    }
}

fn read_record(path: &Path) -> Result<serde_json::Value, String> {
    let bytes = read_bounded(path, MAX_RECORD_BYTES).map_err(|err| match err {
        QueueReadError::TooLarge => format!(
            "queue record exceeds {MAX_RECORD_BYTES} bytes in {}",
            path.display()
        ),
        QueueReadError::UnsafeOrUnreadable(err) => format!("cannot read {}: {err}", path.display()),
    })?;
    serde_json::from_slice(&bytes)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or_else(|| format!("invalid queue record in {}", path.display()))
}

fn final_record(path: &Path) -> Result<Option<serde_json::Value>, String> {
    if !record_exists(path)? {
        return Ok(None);
    }
    let record = read_record(path)?;
    recorded_result(&record["result"], path)?;
    Ok(Some(record))
}

/// Keep existing malformed-text receipts comparable. Invalid UTF-8 needs
/// a fingerprint of the bytes because replacement characters lose information.
fn malformed_request(raw: &[u8]) -> serde_json::Value {
    use sha2::{Digest, Sha256};

    match std::str::from_utf8(raw) {
        Ok(text) => serde_json::json!({"unparsed": text}),
        Err(_) => serde_json::json!({"unparsed_sha256": format!("{:x}", Sha256::digest(raw))}),
    }
}

/// A synced copy may be replaced even while its sender is running. Never
/// consume an unrelated request just because it has the same filename.
fn remove_pending_copy(
    path: &Path,
    mut record: serde_json::Value,
    supplied_result: Option<serde_json::Value>,
) -> Result<(), String> {
    if !record_exists(path)? {
        return Ok(());
    }
    if let Some(value) = supplied_result {
        // This field made the original request invalid. Compare it too.
        record["result"] = value;
    } else if let Some(fields) = record.as_object_mut() {
        fields.remove("result");
    }
    let raw = read_bounded(path, MAX_REQUEST_BYTES)
        .map_err(|_| "cannot verify pending copy, left in place for review".to_string())?;
    let matches = match serde_json::from_slice::<serde_json::Value>(&raw) {
        Ok(value) if value.is_object() => value == record,
        Ok(value) => record == serde_json::json!({"request": value}),
        Err(_) => record == malformed_request(&raw),
    };
    if !matches {
        return Err("request ID conflict: pending copy differs from the recorded request. Review both before removing either".into());
    }
    fs::remove_file(path).map_err(|err| format!("cannot remove pending copy: {err}"))
}

/// What settling a marker found.
#[derive(Debug, PartialEq, Eq)]
enum Settled {
    /// A final `done/` record was already there.
    AlreadyFinal,
    /// A driver outcome or a refusal was recorded before publication.
    Recorded { ok: bool, error: Option<String> },
    /// No outcome recorded: archived as failed, stopped mid-send.
    Stopped,
}

/// Both stores hold the same receipt. A missing error differs from the
/// explicit null that the relay writes for a successful send.
fn recorded_result(result: &serde_json::Value, path: &Path) -> Result<Settled, String> {
    let invalid = || format!("invalid final result in {}", path.display());
    let ok = result["ok"].as_bool().ok_or_else(invalid)?;
    let error = match (ok, result.get("error")) {
        (true, Some(serde_json::Value::Null)) => None,
        (false, Some(serde_json::Value::String(s))) if !s.trim().is_empty() => Some(s.clone()),
        _ => return Err(invalid()),
    };
    if result["sent_at"]
        .as_str()
        .and_then(state::parse_rfc3339)
        .is_none()
    {
        return Err(invalid());
    }
    Ok(Settled::Recorded { ok, error })
}

fn recover_marker(
    config: &Config,
    marker: &Path,
    id: &str,
) -> Result<(serde_json::Value, Settled), String> {
    let mut record = read_record(marker)?;
    let outcome = if let Some(result) = record.get("result") {
        recorded_result(result, marker)?
    } else {
        // Only a screened request can be an unfinished send. Refusals
        // can have malformed input, but always carry a recorded result.
        validate_schema(&record)?;
        if record["id"] != id || record["text"].as_str().is_none_or(|t| t.trim().is_empty()) {
            return Err(format!("invalid in-flight request in {}", marker.display()));
        }
        record["result"] = serde_json::json!(SendResult {
            ok: false,
            error: Some(STOPPED_MID_SEND.to_string()),
            sent_at: config.now_string(),
        });
        Settled::Stopped
    };
    Ok((record, outcome))
}

/// Settle the send a marker records, which a relay stop (or a failed final
/// write) left unfinished: the driver's recorded outcome becomes the final
/// `done/` record, or, when none was recorded, a failed one saying the
/// relay stopped mid-send (unless a final record is there already); the
/// pending copy is archived and the marker removed. Never sends.
fn settle_interrupted(config: &Config, sync_root: &Path, marker: &Path) -> Result<Settled, String> {
    let id = marker
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let done_path = sync_root.join("outbox/done").join(format!("{id}.json"));
    let (record, settled) = if let Some(record) = final_record(&done_path)? {
        (record, Settled::AlreadyFinal)
    } else {
        let uncertain = |err: String| {
            format!("{err}. Delivery is uncertain. Check the chat before submitting again")
        };
        let (record, outcome) = recover_marker(config, marker, &id).map_err(uncertain)?;
        let json = serde_json::to_vec(&record).map_err(|err| err.to_string())?;
        crate::atomic_file::write_atomic(&done_path, &json).map_err(|err| match outcome {
            Settled::Recorded { ok: false, .. } => {
                format!("cannot archive recorded failure: {err}")
            }
            Settled::Recorded { ok: true, .. } => format!("cannot archive recorded success: {err}"),
            _ => uncertain(err),
        })?;
        (record, outcome)
    };
    let pending = sync_root.join("outbox/pending").join(format!("{id}.json"));
    let cleanup = remove_pending_copy(&pending, record, None);
    match fs::remove_file(marker) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {err}", marker.display()))
        }
        _ => cleanup.map(|()| settled),
    }
}

/// The start of every pass: each send a relay stop left unfinished is
/// settled and never sent again.
pub fn settle_interrupted_sends(sync_root: &Path, state_dir: &Path) {
    let Some(_lock) = queue_lock_or_log(state_dir) else {
        return;
    };
    settle_interrupted_sends_locked(&Config::default(), sync_root, state_dir);
}

fn settle_interrupted_sends_locked(config: &Config, sync_root: &Path, state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir.join("send-inflight")) else {
        return;
    };
    for marker in entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
    {
        let name = display_name(&marker);
        let line = match settle_interrupted(config, sync_root, &marker) {
            Ok(Settled::Stopped) => format!(
                "send queue: {name} was cut off by a relay stop mid-send; archived as failed, not resent"
            ),
            Ok(Settled::Recorded { ok, .. }) => format!(
                "send queue: {name} had finished (ok: {ok}) but its result was not archived; archived now, not resent"
            ),
            Ok(Settled::AlreadyFinal) => {
                format!("send queue: {name} had its result already; in-flight marker removed")
            }
            Err(err) => format!("send queue: cannot recover {name}: {err}. Check queue storage"),
        };
        state::log_line(state_dir, &line);
    }
}

// ---------------------------------------------------------------------------
// Daemon entry point

fn queue_input_guard(
    client: &KakaoClient,
    state_dir: &Path,
    runner: &dyn crate::kakao_window::ScriptRunner,
) -> Result<bool, String> {
    crate::native::check_export_ui(client.driver(), state_dir)?;
    crate::kakao_window::ensure_chats_tab(client, runner, !crate::files::any_awaiting(state_dir))
}

/// One pass over outbox/pending/, oldest first. Called by the poller loop
/// after each cycle; the caller already checked the pause flag.
pub fn process_queue(config: &Config, client: &KakaoClient, state_dir: &Path, config_path: &Path) {
    if !config.send.enabled {
        return;
    }
    run_queue_with_current_config(
        config,
        client,
        state_dir,
        SystemTime::now,
        || queue_input_guard(client, state_dir, &crate::kakao_window::OsaScript),
        || fresh_rooms(client, config, state_dir),
        || Config::load(config_path).map_err(|error| error.to_string()),
    );
}

/// `process_queue` with the Chats-tab guard and the chats scan passed in.
/// Every request that needs no KakaoTalk to decide (an id already done or
/// cut off, a malformed request, an attachment, a room outside the
/// allowlist, no text) is settled first; the guard and the scan run only
/// when a request is left to send, so an attachment
/// request never drives KakaoTalk.
#[cfg(test)]
fn run_queue(
    config: &Config,
    sender: &dyn Sender,
    state_dir: &Path,
    now: SystemTime,
    mut guard: impl FnMut() -> Result<bool, String>,
    fresh: impl FnOnce() -> FreshRooms,
) {
    run_queue_with_current_config(
        config,
        sender,
        state_dir,
        || now,
        &mut guard,
        fresh,
        || Ok(config.clone()),
    );
}

// The scheduler's snapshot lock is process-local. Another relay can
// publish a rename journal while a queue pass is still running.
pub(crate) fn dispatch_held(state_dir: &Path) -> bool {
    dispatch_hold_reason(state_dir).is_some()
}

fn dispatch_hold_reason(state_dir: &Path) -> Option<&'static str> {
    crate::files::photo_review(state_dir).or_else(|| {
        (state::is_paused(state_dir) || crate::room_rename::pending(state_dir)).then_some(
            "Queue paused or room rename pending. Resume or finish the rename to continue.",
        )
    })
}

fn run_queue_with_current_config(
    config: &Config,
    sender: &dyn Sender,
    state_dir: &Path,
    now: impl Fn() -> SystemTime,
    mut guard: impl FnMut() -> Result<bool, String>,
    fresh: impl FnOnce() -> FreshRooms,
    mut load_current_config: impl FnMut() -> Result<Config, String>,
) {
    if !config.send.enabled {
        return;
    }
    let Some(_lock) = queue_lock_or_log(state_dir) else {
        return;
    };
    if dispatch_held(state_dir) {
        return;
    }
    let sync_root = config.sync_root();
    settle_interrupted_sends_locked(config, &sync_root, state_dir);
    let mut ready = Vec::new();
    for path in pending_files(&sync_root) {
        match screen_one(config, &sync_root, &path, state_dir, now()) {
            Ok(screened) => ready.push((path, screened)),
            Err(outcome) => log_outcome(state_dir, &path, &outcome),
        }
    }
    if ready.is_empty() {
        return;
    }
    // Leave pending requests untouched until a usable Chats window exists.
    match guard() {
        Ok(true) => state::log_line(
            state_dir,
            "chats-tab guard: switched KakaoTalk to Chats (send queue)",
        ),
        Ok(false) => {}
        Err(err) => {
            state::log_line(state_dir, &err);
            return;
        }
    }
    if dispatch_held(state_dir) {
        return;
    }
    // One fresh scan serves the re-resolution check for the whole pass.
    let fresh = fresh();
    for (path, screened) in ready {
        // A pause or rename can arrive during the scan or between sends.
        // Leave the remaining requests pending.
        if dispatch_held(state_dir) {
            break;
        }
        let current_config = match load_current_config() {
            Ok(current) => current,
            Err(error) => {
                log_outcome(
                    state_dir,
                    &path,
                    &QueueOutcome::Deferred(format!(
                        "cannot reload config before dispatch: {error}; not sent"
                    )),
                );
                break;
            }
        };
        if !current_config.send.enabled || dispatch_held(state_dir) {
            break;
        }
        if current_config.sync_root() != sync_root {
            log_outcome(
                state_dir,
                &path,
                &QueueOutcome::Deferred(
                    "sync_root changed after screening; not sent from the old queue".into(),
                ),
            );
            break;
        }
        let outcome = send_one(
            screened,
            &current_config,
            &path,
            &fresh,
            sender,
            state_dir,
            &now,
        );
        log_outcome(state_dir, &path, &outcome);
    }
}

fn log_outcome(state_dir: &Path, path: &Path, outcome: &QueueOutcome) {
    match outcome {
        QueueOutcome::Sent => state::log_line(
            state_dir,
            &format!("send queue: sent {}", display_name(path)),
        ),
        QueueOutcome::Failed(reason) => state::log_line(
            state_dir,
            &format!("send queue: failed {}: {reason}", display_name(path)),
        ),
        QueueOutcome::Deferred(reason) => state::log_line(
            state_dir,
            &format!(
                "send queue: deferred {}: {reason}. Check queue storage before resuming",
                display_name(path)
            ),
        ),
        _ => {}
    }
}

/// The chats scan grouped by title, each with its ambiguity mark.
pub fn fresh_rooms(client: &KakaoClient, config: &Config, state_dir: &Path) -> FreshRooms {
    let scan = client.chats_native().inspect_err(|error| {
        state::log_line(
            state_dir,
            &format!("send queue: cannot re-resolve rooms: {error}"),
        )
    })?;
    Ok(crate::rooms::by_title(&scan, config)
        .into_iter()
        .map(|(row, ambiguous)| (row.title.clone(), ambiguous))
        .collect())
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Keep readable entries even when a directory entry disappears mid-listing.
pub(crate) fn queue_listing(dir: &Path) -> std::io::Result<(Vec<PathBuf>, bool)> {
    let mut files = Vec::new();
    let mut partial = false;
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            partial = true;
            continue;
        };
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        match entry.metadata().and_then(|m| m.modified()) {
            Ok(time) => files.push((time, path)),
            Err(_) => partial = true,
        }
    }
    files.sort();
    Ok((files.into_iter().map(|(_, path)| path).collect(), partial))
}

/// Pending request files, oldest first (by modification time).
pub fn pending_files(sync_root: &Path) -> Vec<PathBuf> {
    queue_listing(&sync_root.join("outbox/pending"))
        .map(|(files, _)| files)
        .unwrap_or_default()
}

/// Only a receipt that would stop recovery can prove a delivery outcome.
/// Never trust a display state supplied by a synced request.
pub(crate) fn receipt_preview(path: &Path) -> Option<serde_json::Value> {
    let mut record = final_record(path).ok()??;
    let result = &record["result"];
    let outcome = if result["ok"] == true {
        "success"
    } else if result["error"]
        .as_str()
        .is_some_and(|error| error == STOPPED_MID_SEND || error.contains("[SEND_UNVERIFIED]"))
    {
        "unverified"
    } else {
        "failure"
    };
    record["receipt_state"] = outcome.into();
    Some(record)
}

/// Files younger than this may still be mid-sync.
pub fn is_too_new(mtime: SystemTime, now: SystemTime) -> bool {
    now.duration_since(mtime)
        .map(|age| age < MIN_FILE_AGE)
        .unwrap_or(true)
}

// ---------------------------------------------------------------------------
// Single request processing (the testable core)

/// A request every rail that needs no KakaoTalk has passed.
struct Screened {
    done_path: PathBuf,
    marker: PathBuf,
    request: serde_json::Value,
    chat: String,
    kind: Option<RoomKind>,
    text: String,
}

/// One request through every rail.
pub fn process_one(
    config: &Config,
    sync_root: &Path,
    pending_path: &Path,
    fresh: &FreshRooms,
    sender: &dyn Sender,
    state_dir: &Path,
    now: SystemTime,
) -> QueueOutcome {
    if !config.send.enabled {
        return QueueOutcome::Disabled;
    }
    let _lock = match try_queue_lock(state_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return QueueOutcome::Deferred("send queue is already processing; not sent".into())
        }
        Err(error) => return QueueOutcome::Deferred(format!("{error}; not sent")),
    };
    match screen_one(config, sync_root, pending_path, state_dir, now) {
        Ok(screened) => send_one(
            screened,
            config,
            pending_path,
            fresh,
            sender,
            state_dir,
            || now,
        ),
        Err(outcome) => outcome,
    }
}

/// The rails that need no KakaoTalk: Err with the outcome when one settles
/// the request, Ok when it is left for the fresh scan and the send.
fn screen_one(
    config: &Config,
    sync_root: &Path,
    pending_path: &Path,
    state_dir: &Path,
    now: SystemTime,
) -> Result<Screened, QueueOutcome> {
    // Rail 0: master switch — leave the file alone entirely.
    if !config.send.enabled {
        return Err(QueueOutcome::Disabled);
    }

    let Some(stem) = pending_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
    else {
        return Err(QueueOutcome::Failed("pending file has no name".to_string()));
    };
    let done_path = sync_root.join("outbox/done").join(format!("{stem}.json"));
    let marker = marker_path(state_dir, &stem);

    check_existing(config, sync_root, pending_path, &done_path, &marker)?;

    // Skip files that are probably still syncing.
    if let Ok(mtime) = fs::metadata(pending_path).and_then(|m| m.modified()) {
        if is_too_new(mtime, now) {
            return Err(QueueOutcome::TooNew);
        }
    }

    let fail = |request: serde_json::Value, reason: String| {
        fail_and_archive(
            config,
            state_dir,
            pending_path,
            &done_path,
            &marker,
            request,
            reason,
        )
    };
    let raw = match read_bounded(pending_path, MAX_REQUEST_BYTES) {
        Ok(raw) => raw,
        Err(QueueReadError::TooLarge) => {
            return Err(fail(
                serde_json::json!({"rejected": "request exceeds maximum size"}),
                format!(
                    "request exceeds the maximum size of {MAX_REQUEST_BYTES} bytes; submit a smaller request with a new id"
                ),
            ));
        }
        Err(QueueReadError::UnsafeOrUnreadable(error)) => {
            return Err(fail(
                serde_json::json!({"unreadable": true}),
                format!("cannot safely read request: {error}"),
            ));
        }
    };
    let request: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(err) => {
            return Err(fail(
                malformed_request(&raw),
                format!("malformed request json: {err}"),
            ));
        }
    };

    let (chat, text, kind) = match eligible_text(config, &stem, &request, now) {
        Ok(fields) => fields,
        Err(reason) => return Err(fail(request, reason)),
    };
    Ok(Screened {
        kind,
        done_path,
        marker,
        request,
        chat,
        text,
    })
}

// The background probe must not archive, settle or edit the queue. Only a
// request which would need the Chats scan can justify bringing the app forward.
pub(crate) fn has_pending_send(config: &Config, state_dir: &Path) -> bool {
    if !config.send.enabled {
        return false;
    }
    let root = config.sync_root();
    let now = SystemTime::now();
    pending_files(&root).iter().any(|path| {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            return false;
        };
        let done = root.join("outbox/done").join(format!("{stem}.json"));
        matches!(record_exists(&done), Ok(false))
            && matches!(record_exists(&marker_path(state_dir, stem)), Ok(false))
            && fs::symlink_metadata(path).is_ok_and(|meta| {
                meta.is_file() && meta.modified().is_ok_and(|mtime| !is_too_new(mtime, now))
            })
            && pending_preview(path)
                .is_some_and(|request| eligible_text(config, stem, &request, now).is_ok())
    })
}

fn eligible_text(
    config: &Config,
    stem: &str,
    request: &serde_json::Value,
    now: SystemTime,
) -> Result<(String, String, Option<RoomKind>), String> {
    validate_schema(request)?;
    if request["id"].as_str() != Some(stem) {
        return Err("request id does not match pending filename".into());
    }
    let chat = request["chat"].as_str().unwrap_or_default();
    let text = request["text"].as_str().unwrap_or_default();
    // An attachment request never sends its text on its own.
    if request
        .get("attachment")
        .is_some_and(|value| !value.is_null())
    {
        return Err("attachments are not supported: only text is sent".into());
    }

    // Rail 1: reads and sends must both be enabled for this room.
    let Some(room) = config
        .chat(chat)
        .filter(|room| room.enabled && room.send_allowed)
    else {
        return Err(format!(
            "chat '{chat}' is not in the enabled send_allowed allowlist"
        ));
    };
    if text.trim().is_empty() {
        return Err("request has no text".into());
    }
    check_request_age(config, request, now)?;
    Ok((chat.to_owned(), text.to_owned(), room.kind))
}

fn check_existing(
    config: &Config,
    sync_root: &Path,
    pending_path: &Path,
    done_path: &Path,
    marker: &Path,
) -> Result<(), QueueOutcome> {
    if let Some(record) = final_record(done_path).map_err(QueueOutcome::Deferred)? {
        remove_pending_copy(pending_path, record, None).map_err(QueueOutcome::Deferred)?;
        let _ = fs::remove_file(marker);
        return Err(QueueOutcome::AlreadyDone);
    }
    if record_exists(marker).map_err(QueueOutcome::Deferred)? {
        return Err(match settle_interrupted(config, sync_root, marker) {
            Ok(Settled::AlreadyFinal) => QueueOutcome::AlreadyDone,
            Ok(Settled::Recorded { ok: true, .. }) => QueueOutcome::Sent,
            Ok(Settled::Recorded { error, .. }) => QueueOutcome::Failed(error.unwrap_or_default()),
            Ok(Settled::Stopped) => QueueOutcome::Failed(STOPPED_MID_SEND.to_string()),
            Err(err) => QueueOutcome::Deferred(format!("cannot recover queue record: {err}")),
        });
    }
    Ok(())
}

fn check_request_age(
    config: &Config,
    request: &serde_json::Value,
    now: SystemTime,
) -> Result<(), String> {
    let Some(limit) = config.send.max_age_seconds else {
        return Ok(());
    };
    let Some(value) = request.get("requested_at") else {
        return Err("missing requested_at: provide an RFC 3339 timestamp with an offset".into());
    };
    let requested = value
        .as_str()
        .and_then(state::parse_rfc3339)
        .ok_or("invalid requested_at: use RFC 3339 with an offset")?;
    let age = jiff::Timestamp::try_from(now)
        .map_err(|_| "relay clock is outside the supported date range")?
        .duration_since(requested);
    if age < jiff::SignedDuration::ZERO {
        return Err("requested_at is in the future: check the producer and relay clocks".into());
    }
    if age.as_secs() as u64 >= limit {
        return Err(format!("request expired at send.max_age_seconds={limit}. Check whether a new request is still needed"));
    }
    Ok(())
}

enum QueueReadError {
    TooLarge,
    UnsafeOrUnreadable(String),
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, QueueReadError> {
    let file = crate::atomic_file::open_regular(path)
        .map_err(|error| QueueReadError::UnsafeOrUnreadable(error.to_string()))?;
    let metadata = file
        .metadata()
        .map_err(|error| QueueReadError::UnsafeOrUnreadable(error.to_string()))?;
    if metadata.len() > limit {
        return Err(QueueReadError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| QueueReadError::UnsafeOrUnreadable(error.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(QueueReadError::TooLarge);
    }
    Ok(bytes)
}

/// The dashboard can inspect a pending request before the queue screens it.
pub(crate) fn pending_preview(path: &Path) -> Option<serde_json::Value> {
    let bytes = read_bounded(path, MAX_REQUEST_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Rail 2 against the fresh scan, then the send.
fn send_one(
    screened: Screened,
    config: &Config,
    pending_path: &Path,
    fresh: &FreshRooms,
    sender: &dyn Sender,
    state_dir: &Path,
    now: impl FnOnce() -> SystemTime,
) -> QueueOutcome {
    let Screened {
        done_path,
        marker,
        request,
        chat,
        kind,
        text,
    } = screened;

    // The guard, scan and earlier sends may all have blocked. Recheck the
    // evidence and the exact request before acting on this snapshot.
    if let Err(outcome) = check_existing(
        config,
        &config.sync_root(),
        pending_path,
        &done_path,
        &marker,
    ) {
        return outcome;
    }
    let current =
        match read_bounded(pending_path, MAX_REQUEST_BYTES) {
            Ok(raw) => serde_json::from_slice::<serde_json::Value>(&raw).ok(),
            Err(_) => return QueueOutcome::Deferred(
                "pending request removed or unreadable after screening. Check the pending folder"
                    .into(),
            ),
        };
    if current.as_ref() != Some(&request) {
        return fail_and_archive(
            config,
            state_dir,
            pending_path,
            &done_path,
            &marker,
            request,
            "request ID conflict: input changed after screening. Review the pending replacement"
                .into(),
        );
    }

    // The scan resolved duplicate titles using the original room kind.
    // A changed kind would authorize a different destination.
    if !config
        .chat(&chat)
        .is_some_and(|room| room.enabled && room.send_allowed && room.kind == kind)
    {
        return fail_and_archive(
            config,
            state_dir,
            pending_path,
            &done_path,
            &marker,
            request,
            format!("chat '{chat}' is no longer in the enabled send_allowed allowlist; not sent"),
        );
    };

    // Match the title grouping used by rooms::by_title. Keep the original
    // request title for the driver and the archived record.
    let wanted = crate::rooms::nfc(&chat);
    let resolved = match fresh {
        Err(error) => Err(format!(
            "chat '{chat}' cannot be re-resolved: the fresh chats scan failed ({error}); never guessing"
        )),
        Ok(rooms) => match rooms.iter().find(|(name, _)| crate::rooms::nfc(name) == wanted) {
            None => Err(format!(
                "chat '{chat}' not found in the fresh chats scan; never guessing"
            )),
            Some((_, true)) => Err(format!(
                "chat '{chat}' is ambiguous in the fresh chats scan (more than one room has this title); never guessing"
            )),
            Some((_, false)) => Ok(()),
        },
    };
    if let Err(reason) = resolved.and_then(|()| check_request_age(config, &request, now())) {
        return fail_and_archive(
            config,
            state_dir,
            pending_path,
            &done_path,
            &marker,
            request,
            reason,
        );
    }

    if let Some(reason) = dispatch_hold_reason(state_dir) {
        return QueueOutcome::Deferred(reason.into());
    }
    // Never retried: the in-flight marker goes down before the
    // driver runs, so a relay that stops mid-send settles it on its next
    // pass and never sends this id again. Without it, no send.
    if let Err(err) = write_marker(&marker, &request) {
        let reason = format!(
            "cannot write the in-flight marker {}: {err}; not sent, left pending",
            marker.display()
        );
        state::log_line(
            state_dir,
            &format!("send queue: {}: {reason}", display_name(pending_path)),
        );
        return QueueOutcome::Deferred(reason);
    }

    // One send in flight: this function is called sequentially by design.
    let result = match sender.send_text(&chat, kind, &text) {
        Ok(()) => SendResult {
            ok: true,
            error: None,
            sent_at: config.now_string(),
        },
        Err(err) => SendResult {
            ok: false,
            error: Some(format!("send failed: {err}")),
            sent_at: config.now_string(),
        },
    };
    archive(
        state_dir,
        pending_path,
        &done_path,
        &marker,
        request,
        result,
    )
}

fn validate_schema(request: &serde_json::Value) -> Result<(), String> {
    if request.get("schema").and_then(|s| s.as_str()) != Some("kakao-send/v1") {
        return Err("schema is not kakao-send/v1".to_string());
    }
    if request.get("result").is_some() {
        return Err("only the relay can add a result; check the original send before submitting a new request".to_string());
    }
    if request
        .get("id")
        .and_then(|s| s.as_str())
        .is_none_or(|s| s.is_empty())
    {
        return Err("missing request id".to_string());
    }
    if request
        .get("chat")
        .and_then(|s| s.as_str())
        .is_none_or(|s| s.is_empty())
    {
        return Err("missing chat".to_string());
    }
    Ok(())
}

/// Record the same outcome locally and on the bus. Both paths are keyed
/// by the pending filename, including when the request id is missing or wrong.
fn archive(
    state_dir: &Path,
    pending_path: &Path,
    done_path: &Path,
    marker: &Path,
    request: serde_json::Value,
    result: SendResult,
) -> QueueOutcome {
    let outcome = if result.ok {
        QueueOutcome::Sent
    } else {
        QueueOutcome::Failed(result.error.clone().unwrap_or_default())
    };
    let mut record = match request {
        serde_json::Value::Object(_) => request,
        _ => serde_json::json!({"request": request}),
    };
    let supplied_result = record.get_mut("result").map(serde_json::Value::take);
    record["result"] = serde_json::json!(result);
    let json = match serde_json::to_vec(&record) {
        Ok(json) => json,
        Err(err) => return QueueOutcome::Deferred(format!("cannot encode result: {err}")),
    };
    let saved = crate::atomic_file::write_atomic_private(marker, &json);
    if let Err(err) = &saved {
        state::log_line(
            state_dir,
            &format!("cannot record queue result in {}: {err}", marker.display()),
        );
    }
    if let Err(err) = crate::atomic_file::write_atomic(done_path, &json) {
        if saved.is_err() {
            return QueueOutcome::Deferred(format!(
                "cannot record or archive result: {err}; pause the relay and check the pending request"
            ));
        }
        return QueueOutcome::Failed(format!("cannot archive result: {err}"));
    }
    if let Err(error) = remove_pending_copy(pending_path, record, supplied_result) {
        state::log_line(
            state_dir,
            &format!("send queue: {}: {error}", display_name(pending_path)),
        );
    }
    let _ = fs::remove_file(marker);
    outcome
}

fn fail_and_archive(
    config: &Config,
    state_dir: &Path,
    pending_path: &Path,
    done_path: &Path,
    marker: &Path,
    request: serde_json::Value,
    reason: String,
) -> QueueOutcome {
    archive(
        state_dir,
        pending_path,
        done_path,
        marker,
        request,
        SendResult {
            ok: false,
            error: Some(reason),
            sent_at: config.now_string(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockSender {
        texts: Mutex<Vec<(String, Option<RoomKind>, String)>>,
    }

    impl MockSender {
        fn new() -> Self {
            Self {
                texts: Mutex::new(Vec::new()),
            }
        }
    }

    impl Sender for MockSender {
        fn send_text(
            &self,
            chat: &str,
            kind: Option<RoomKind>,
            text: &str,
        ) -> Result<(), KakaoError> {
            self.texts
                .lock()
                .unwrap()
                .push((chat.to_string(), kind, text.to_string()));
            Ok(())
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        sync_root: PathBuf,
        state_dir: PathBuf,
        config: Config,
    }

    impl Fixture {
        fn new(send_enabled: bool) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let sync_root = tmp.path().join("bus");
            for sub in ["outbox/pending", "outbox/done", "outbox/attachments"] {
                fs::create_dir_all(sync_root.join(sub)).unwrap();
            }
            let state_dir = tmp.path().join("state");
            let config = Config {
                sync_root: sync_root.display().to_string(),
                send: crate::config::SendConfig {
                    enabled: send_enabled,
                    ..Default::default()
                },
                chats: vec![crate::config::ChatConfig {
                    name: "Lantern Society".to_string(),
                    enabled: true,
                    priority: crate::config::Priority::High,
                    send_allowed: true,
                    files_allowed: false,
                    photos_allowed: false,
                    export_allowed: false,
                    kind: None,
                }],
                ..Config::default()
            };
            Self {
                _tmp: tmp,
                sync_root,
                state_dir,
                config,
            }
        }

        fn write_pending(&self, id: &str, body: &str) -> PathBuf {
            let path = self
                .sync_root
                .join("outbox/pending")
                .join(format!("{id}.json"));
            fs::write(&path, body).unwrap();
            path
        }

        fn done(&self, id: &str) -> Option<serde_json::Value> {
            let path = self
                .sync_root
                .join("outbox/done")
                .join(format!("{id}.json"));
            fs::read_to_string(path)
                .ok()
                .map(|raw| serde_json::from_str(&raw).unwrap())
        }
    }

    fn valid_request(id: &str, chat: &str) -> String {
        format!(
            r#"{{"schema":"kakao-send/v1","id":"{id}","chat":"{chat}","text":"안녕하세요","attachment":null,"requested_by":"other-mac","requested_at":"2026-07-30T00:00:00+09:00"}}"#
        )
    }

    fn fresh_chats() -> FreshRooms {
        Ok(vec![
            ("Lantern Society".to_string(), false),
            ("Book Swap".to_string(), false),
        ])
    }

    fn future_now() -> SystemTime {
        // Well past any file mtime created during the test.
        SystemTime::now() + Duration::from_secs(3600)
    }

    #[test]
    fn queued_send_requires_one_canonical_title_match_and_preserves_the_request() {
        use unicode_normalization::UnicodeNormalization;

        let nfc = "가든 모임";
        let nfd: String = nfc.nfd().collect();
        assert_ne!(nfc, nfd);
        for (configured, scanned) in [(nfc, nfd.as_str()), (nfd.as_str(), nfc)] {
            let mut fx = Fixture::new(true);
            fx.config.chats[0].name = configured.into();
            let sender = MockSender::new();
            let send = |id, titles: &[&str]| {
                let rows: Vec<_> = titles
                    .iter()
                    .enumerate()
                    .map(|(index, title)| {
                        serde_json::json!({"index": index, "items": [
                            {"role":"AXStaticText","value":title},
                            {"role":"AXStaticText","value":"Sep 15"}
                        ]})
                    })
                    .collect();
                let dump = serde_json::json!({"rows":rows}).to_string();
                let (client, _) = send_rig(fx._tmp.path(), SENT, &dump);
                let fresh = fresh_rooms(&client, &fx.config, &fx.state_dir);
                let path = fx.write_pending(id, &valid_request(id, configured));
                process_one(
                    &fx.config,
                    &fx.sync_root,
                    &path,
                    &fresh,
                    &sender,
                    &fx.state_dir,
                    future_now(),
                )
            };
            assert_eq!(send("single", &[scanned]), QueueOutcome::Sent);
            assert_eq!(sender.texts.lock().unwrap()[0].0, configured);
            assert_eq!(fx.done("single").unwrap()["chat"], configured);

            let missing = send("missing", &["다른 모임"]);
            assert!(matches!(missing, QueueOutcome::Failed(why) if why.contains("not found")));
            let collision = send("collision", &[scanned, configured]);
            assert!(matches!(collision, QueueOutcome::Failed(why) if why.contains("ambiguous")));
            assert_eq!(sender.texts.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_photo_review_holds_the_request_and_names_the_journal() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("held", &valid_request("held", "Lantern Society"));
        fs::create_dir_all(&fx.state_dir).unwrap();
        fs::write(fx.state_dir.join("photo-pending.json"), b"{").unwrap();
        let result = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        assert!(
            matches!(result, QueueOutcome::Deferred(ref reason)
            if reason.contains("state/photo-pending.json") && reason.contains("review")),
            "{result:?}"
        );
        assert!(sender.texts.lock().unwrap().is_empty());
        assert!(path.exists() && fx.done("held").is_none());
    }

    #[test]
    fn master_switch_off_leaves_pending_untouched() {
        let fx = Fixture::new(false);
        let sender = MockSender::new();
        let path = fx.write_pending("req-1", &valid_request("req-1", "Lantern Society"));

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert_eq!(outcome, QueueOutcome::Disabled);
        assert!(path.exists(), "pending file must be left alone");
        assert!(fx.done("req-1").is_none());
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn non_allowlisted_room_fails_without_sending() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("req-2", &valid_request("req-2", "Book Swap"));

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(matches!(outcome, QueueOutcome::Failed(r) if r.contains("allowlist")));
        assert!(!path.exists());
        let done = fx.done("req-2").unwrap();
        assert_eq!(done["result"]["ok"], false);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn unknown_room_after_reresolution_fails() {
        let mut fx = Fixture::new(true);
        let sender = MockSender::new();
        // Config allows it, but the fresh scan does not know the room.
        fx.config.chats.push(crate::config::ChatConfig {
            name: "Ghost Room".to_string(),
            enabled: true,
            priority: crate::config::Priority::Medium,
            send_allowed: true,
            files_allowed: false,
            photos_allowed: false,
            export_allowed: false,
            kind: None,
        });
        let path = fx.write_pending("req-3", &valid_request("req-3", "Ghost Room"));

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(matches!(outcome, QueueOutcome::Failed(r) if r.contains("never guessing")));
        assert!(fx.done("req-3").unwrap()["result"]["ok"] == false);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn malformed_json_is_archived_as_failed() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("req-4", "{not json");

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(matches!(outcome, QueueOutcome::Failed(r) if r.contains("malformed")));
        assert!(!path.exists());
        let done = fx.done("req-4").unwrap();
        assert_eq!(done["result"]["ok"], false);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn invalid_utf8_is_archived_once_without_consuming_a_changed_copy() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("invalid", "");
        let original = [b'{', u8::MAX];
        let pass = || assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
        fs::write(&path, original).unwrap();
        pass();
        let receipt = fx.done("invalid").unwrap();
        assert_eq!(receipt["result"]["ok"], false);
        assert!(!path.exists());

        // These bytes produce the same replacement character under lossy decoding.
        let changed = [b'{', u8::MAX - 1];
        fs::write(&path, changed).unwrap();
        pass();
        assert_eq!(fs::read(&path).unwrap(), changed);
        // A restart can leave the receipt in the private marker alone.
        let marker = marker_path(&fx.state_dir, "invalid");
        fs::rename(fx.sync_root.join("outbox/done/invalid.json"), &marker).unwrap();
        fs::write(&path, original).unwrap();
        pass();
        assert!(!path.exists());
        assert!(!marker.exists());
        assert_eq!(fx.done("invalid").unwrap(), receipt);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn oversized_request_is_rejected_without_archiving_its_body() {
        const EXPECTED_MAX_REQUEST_BYTES: usize = 1024 * 1024;
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let oversized = format!("\"{}\"", "x".repeat(EXPECTED_MAX_REQUEST_BYTES + 1));
        let path = fx.write_pending("req-large", &oversized);
        assert!(pending_preview(&path).is_none());

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(
            matches!(outcome, QueueOutcome::Failed(reason) if reason.contains("request exceeds the maximum size"))
        );
        let done = fx.done("req-large").unwrap();
        assert!(done["result"]["error"]
            .as_str()
            .unwrap()
            .contains("maximum size"));
        assert!(
            done.to_string().len() < 2048,
            "oversized body was copied into done/"
        );
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pending_symlink_is_refused_without_reading_its_target() {
        use std::os::unix::fs::symlink;

        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let target = fx._tmp.path().join("request-target.json");
        fs::write(&target, valid_request("req-link", "Lantern Society")).unwrap();
        let path = fx.sync_root.join("outbox/pending/req-link.json");
        symlink(&target, &path).unwrap();
        assert!(pending_preview(&path).is_none());

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(
            matches!(outcome, QueueOutcome::Failed(reason) if reason.contains("cannot safely read request"))
        );
        assert!(target.exists(), "the symlink target must not be changed");
        assert_eq!(fx.done("req-link").unwrap()["result"]["ok"], false);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn non_object_json_is_archived_and_the_next_request_still_runs() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let malformed = fx.write_pending("req-array", "[1,2,3]");
        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &malformed,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        assert!(matches!(outcome, QueueOutcome::Failed(_)));
        assert_eq!(
            fx.done("req-array").unwrap()["request"],
            serde_json::json!([1, 2, 3])
        );
        assert_eq!(fx.done("req-array").unwrap()["result"]["ok"], false);

        let valid = fx.write_pending(
            "req-after-array",
            &valid_request("req-after-array", "Lantern Society"),
        );
        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &valid,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        assert_eq!(outcome, QueueOutcome::Sent);
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
    }

    #[test]
    fn request_id_must_match_pending_filename() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending(
            "renamed-copy",
            &valid_request("original-id", "Lantern Society"),
        );
        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        assert!(
            matches!(outcome, QueueOutcome::Failed(reason) if reason.contains("does not match pending filename"))
        );
        assert_eq!(fx.done("renamed-copy").unwrap()["result"]["ok"], false);
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn too_new_files_are_skipped() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.sync_root.join("outbox/pending/req-5.json");
        fs::write(&path, valid_request("req-5", "Lantern Society")).unwrap();
        // mtime is "right now": still syncing.

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            SystemTime::now(),
        );

        assert_eq!(outcome, QueueOutcome::TooNew);
        assert!(path.exists());
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn valid_request_is_sent_and_archived() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("req-6", &valid_request("req-6", "Lantern Society"));

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert_eq!(outcome, QueueOutcome::Sent);
        assert!(!path.exists());
        let done = fx.done("req-6").unwrap();
        assert_eq!(done["result"]["ok"], true);
        assert_eq!(done["chat"], "Lantern Society");
        assert_eq!(done["schema"], "kakao-send/v1");
        let texts = sender.texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(
            texts[0],
            (
                "Lantern Society".to_string(),
                None,
                "안녕하세요".to_string()
            )
        );
    }

    fn success_receipt(id: &str) -> String {
        let mut record: serde_json::Value =
            serde_json::from_str(&valid_request(id, "Lantern Society")).unwrap();
        record["result"] = serde_json::json!({
            "ok": true, "error": null, "sent_at": "2026-07-30T00:00:01+09:00"
        });
        record.to_string()
    }

    #[test]
    fn id_already_in_done_is_never_resent() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        // Pre-existing done record for the same id.
        fs::write(
            fx.sync_root.join("outbox/done/req-7.json"),
            success_receipt("req-7"),
        )
        .unwrap();
        let path = fx.write_pending("req-7", &valid_request("req-7", "Lantern Society"));

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert_eq!(outcome, QueueOutcome::AlreadyDone);
        assert!(!path.exists(), "stale pending copy is removed");
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn wrong_schema_is_rejected() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let request =
            r#"{"schema":"kakao-send/v0","id":"req-10","chat":"Lantern Society","text":"hi"}"#;
        let path = fx.write_pending("req-10", request);

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert!(matches!(outcome, QueueOutcome::Failed(r) if r.contains("schema")));
        assert!(fx.done("req-10").unwrap()["result"]["ok"] == false);
    }

    // ---------------------------------------------------------------------
    // Text only, through the driver, never retried

    /// Any attachment value fails the request before any send, its text
    /// included.
    #[test]
    fn an_attachment_request_fails_as_unsupported_without_a_send() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        for (id, attachment) in [
            ("att-1", r#""outbox/attachments/att-1-photo.png""#),
            ("att-2", r#""../../etc/passwd""#),
            ("att-3", r#"{"path":"x"}"#),
        ] {
            let request = format!(
                r#"{{"schema":"kakao-send/v1","id":"{id}","chat":"Lantern Society","text":"see attached","attachment":{attachment}}}"#
            );
            let path = fx.write_pending(id, &request);
            let outcome = process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh_chats(),
                &sender,
                &fx.state_dir,
                future_now(),
            );
            assert!(
                matches!(&outcome, QueueOutcome::Failed(r) if r.contains("attachments are not supported")),
                "{outcome:?}"
            );
            assert!(!path.exists());
            assert_eq!(fx.done(id).unwrap()["result"]["ok"], false);
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    /// Rail 2: an ambiguous title, or a scan that failed, fails the request
    /// without a send.
    #[test]
    fn an_ambiguous_room_or_a_failed_scan_is_refused_by_the_queue() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let ambiguous: FreshRooms = Ok(vec![
            ("Lantern Society".to_string(), true),
            ("Book Swap".to_string(), false),
        ]);
        let failed: FreshRooms = Err("native chats: no chat-list table".to_string());
        for (id, fresh, needle) in [
            ("amb-1", &ambiguous, "is ambiguous"),
            ("amb-2", &failed, "fresh chats scan failed (native chats"),
        ] {
            let path = fx.write_pending(id, &valid_request(id, "Lantern Society"));
            let outcome = process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                fresh,
                &sender,
                &fx.state_dir,
                future_now(),
            );
            assert!(
                matches!(&outcome, QueueOutcome::Failed(r) if r.contains(needle) && r.contains("never guessing")),
                "{outcome:?}"
            );
            assert_eq!(fx.done(id).unwrap()["result"]["ok"], false);
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    /// A driver in `dir` that records its argv in `<driver>.args` and its
    /// stdin in `<driver>.stdin`; `send` prints `send_reply` (exit 1 when it
    /// is an error) and `chats` serves `chats`.
    fn send_rig(dir: &Path, send_reply: &str, chats: &str) -> (KakaoClient, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(dir.join("send-reply.json"), send_reply).unwrap();
        fs::write(dir.join("chats.json"), chats).unwrap();
        let driver = dir.join("agent-kakao-driver");
        fs::write(
            &driver,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  send) cat > "$0.stdin"; cat '{reply}'; grep -q '"error"' '{reply}' && exit 1; exit 0 ;;
  chats) cat '{chats}' ;;
  *) echo 'unknown driver command' >&2; exit 2 ;;
esac
"#,
                reply = dir.join("send-reply.json").display(),
                chats = dir.join("chats.json").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
        (KakaoClient::new(driver.clone()), driver)
    }

    fn lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn args_of(binary: &Path) -> Vec<String> {
        lines(&binary.with_extension("args"))
    }

    const SENT: &str = r#"{"ok":true,"sent":true,"title":"Garden Club","strategy":"list_select"}"#;

    /// The text goes to the driver's stdin, the configured kind to its
    /// `--kind`.
    #[cfg(unix)]
    #[test]
    fn a_text_is_sent_through_the_driver_with_the_kind() {
        let fx = Fixture::new(true);
        let mut config = fx.config.clone();
        config.chats[0].name = "Garden Club".to_string();
        config.chats[0].kind = Some(RoomKind::Direct);
        let (client, driver) = send_rig(fx._tmp.path(), SENT, "{}");
        let text = "first line\n둘째 줄";
        let request = format!(
            r#"{{"schema":"kakao-send/v1","id":"txt-1","chat":"Garden Club","text":{}}}"#,
            serde_json::to_string(text).unwrap()
        );
        let path = fx.write_pending("txt-1", &request);
        let fresh: FreshRooms = Ok(vec![("Garden Club".to_string(), false)]);

        let outcome = process_one(
            &config,
            &fx.sync_root,
            &path,
            &fresh,
            &client,
            &fx.state_dir,
            future_now(),
        );

        assert_eq!(outcome, QueueOutcome::Sent);
        assert_eq!(fx.done("txt-1").unwrap()["result"]["ok"], true);
        assert_eq!(args_of(&driver), ["send Garden Club --kind direct"]);
        assert_eq!(
            fs::read_to_string(driver.with_extension("stdin")).unwrap(),
            text
        );
    }

    /// A refused, unverified or failed send (`[NOT_FRONTMOST]` too), or a
    /// reply that does not confirm it, is archived as failed once: the pending file is gone,
    /// a second pass finds the done record.
    #[cfg(unix)]
    #[test]
    fn a_failed_or_unverified_send_is_archived_failed_without_retry() {
        for (index, reply) in [
            r#"{"error":"[SEND_UNVERIFIED] Send was pressed once but no new row with the text appeared within 5 s"}"#,
            r#"{"error":"[REFUSED] the message input is not empty (a draft is present)"}"#,
            r#"{"error":"[AMBIGUOUS] 2 chat-list rows are titled 'Lantern Society'"}"#,
            r#"{"error":"[WINDOW_NOT_READY] chat window for 'Lantern Society' did not open"}"#,
            // No input went out; a plain failed open, never retried.
            r#"{"error":"[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: Sample Clip com.example.clip): quit or dismiss the app holding focus, then retry"}"#,
            r#"{"ok":true}"#,
        ]
        .into_iter()
        .enumerate()
        {
            let fx = Fixture::new(true);
            let (client, driver) = send_rig(fx._tmp.path(), reply, "{}");
            let id = format!("fail-{index}");
            let path = fx.write_pending(&id, &valid_request(&id, "Lantern Society"));

            let outcome = process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh_chats(),
                &client,
                &fx.state_dir,
                future_now(),
            );
            assert!(
                matches!(&outcome, QueueOutcome::Failed(r) if r.starts_with("send failed")),
                "{reply}: {outcome:?}"
            );
            let done = fx.done(&id).unwrap();
            assert_eq!(done["result"]["ok"], false, "{reply}");
            assert!(!path.exists(), "{reply}");

            // The next pass sees no pending copy; a stale one is dropped unsent.
            assert!(pending_files(&fx.sync_root).is_empty());
            fs::write(&path, valid_request(&id, "Lantern Society")).unwrap();
            let again = process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh_chats(),
                &client,
                &fx.state_dir,
                future_now(),
            );
            assert_eq!(again, QueueOutcome::AlreadyDone, "{reply}");
            assert_eq!(args_of(&driver), ["send Lantern Society"], "{reply}");
        }
    }

    /// The fresh scan from the driver's `chats`: a title on two rows comes
    /// back ambiguous and the queue refuses it, while another room still
    /// sends.
    #[cfg(unix)]
    #[test]
    fn the_queue_refuses_a_title_the_scan_finds_twice() {
        let fx = Fixture::new(true);
        let mut config = fx.config.clone();
        config.chats[0].name = "Garden Club".to_string();
        config.chats.push(crate::config::ChatConfig {
            name: "Chess Circle".to_string(),
            enabled: true,
            send_allowed: true,
            ..Default::default()
        });
        let row = |index: usize, title: &str, label: &str| {
            format!(
                r#"{{"index":{index},"items":[{{"role":"AXStaticText","value":"{title}"}},{{"role":"AXStaticText","value":"{label}"}}]}}"#
            )
        };
        let chats = format!(
            r#"{{"rows":[{},{},{}]}}"#,
            row(0, "Garden Club", "12"),
            row(1, "Chess Circle", "Sep 15"),
            row(2, "Garden Club", "Sep 14")
        );
        let (client, driver) = send_rig(fx._tmp.path(), SENT, &chats);
        let fresh = fresh_rooms(&client, &config, &fx.state_dir);
        assert_eq!(
            fresh,
            Ok(vec![
                ("Garden Club".to_string(), true),
                ("Chess Circle".to_string(), false)
            ])
        );

        let refused = fx.write_pending("twin", &valid_request("twin", "Garden Club"));
        let outcome = process_one(
            &config,
            &fx.sync_root,
            &refused,
            &fresh,
            &client,
            &fx.state_dir,
            future_now(),
        );
        assert!(matches!(&outcome, QueueOutcome::Failed(r) if r.contains("ambiguous")));
        let sent = fx.write_pending("single", &valid_request("single", "Chess Circle"));
        let outcome = process_one(
            &config,
            &fx.sync_root,
            &sent,
            &fresh,
            &client,
            &fx.state_dir,
            future_now(),
        );
        assert_eq!(outcome, QueueOutcome::Sent);
        assert_eq!(args_of(&driver), ["chats --limit 500", "send Chess Circle"]);
    }

    // ---------------------------------------------------------------------
    // A send-queue log line was once written with
    // `state::default_state_dir()` instead of the caller's state dir, so
    // `cargo test` appended into the developer's real
    // `~/.agent-kakao-relay/state/relay.log`. The queue's lines now go to the
    // state dir it is handed, and `state::log_line` panics in test builds if
    // ever handed a path under the real state dir (see
    // `forbid_real_home_state_dir` in state.rs).

    #[cfg(unix)]
    #[test]
    fn a_scan_failure_logs_only_under_the_fixtures_state_dir() {
        let fx = Fixture::new(true);
        let (client, _) = send_rig(fx._tmp.path(), SENT, "not json");
        assert!(fx.state_dir.starts_with(fx._tmp.path()));
        assert!(!fx.state_dir.starts_with(state::default_state_dir()));

        assert!(fresh_rooms(&client, &fx.config, &fx.state_dir).is_err());
        let log = fs::read_to_string(fx.state_dir.join("relay.log"))
            .expect("relay.log must be written under the fixture's state dir");
        assert!(log.contains("send queue: cannot re-resolve rooms"));
    }

    // ---------------------------------------------------------------------
    // The in-flight marker, off the bus

    /// A sender that looks at the marker and done/ at the moment it runs.
    struct RecordingSender {
        marker: PathBuf,
        done_path: PathBuf,
        seen: Mutex<Option<(Option<serde_json::Value>, bool)>>,
    }

    impl Sender for RecordingSender {
        fn send_text(
            &self,
            _chat: &str,
            _kind: Option<RoomKind>,
            _text: &str,
        ) -> Result<(), KakaoError> {
            let marker = fs::read_to_string(&self.marker)
                .ok()
                .map(|raw| serde_json::from_str(&raw).unwrap());
            *self.seen.lock().unwrap() = Some((marker, self.done_path.exists()));
            Ok(())
        }
    }

    /// The marker is down in the state dir before the send, done/ holds
    /// nothing until the final result, and the marker goes after it.
    #[test]
    fn the_in_flight_marker_is_written_before_the_send_and_removed_after() {
        let fx = Fixture::new(true);
        let path = fx.write_pending("fly-1", &valid_request("fly-1", "Lantern Society"));
        let marker = marker_path(&fx.state_dir, "fly-1");
        let sender = RecordingSender {
            marker: marker.clone(),
            done_path: fx.sync_root.join("outbox/done/fly-1.json"),
            seen: Mutex::new(None),
        };

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );

        assert_eq!(outcome, QueueOutcome::Sent);
        let (seen_marker, done_during_send) = sender.seen.lock().unwrap().clone().unwrap();
        let initial = seen_marker.expect("a marker before the send");
        assert_eq!(initial["id"], "fly-1");
        assert!(initial.get("result").is_none());
        assert!(
            !done_during_send,
            "done/ holds no record while the send runs"
        );
        assert!(!marker.exists(), "the marker goes once the result is down");
        assert!(marker.starts_with(&fx.state_dir) && !marker.starts_with(&fx.sync_root));
        assert_eq!(fx.done("fly-1").unwrap()["result"]["ok"], true);
    }

    #[test]
    fn a_second_processor_cannot_settle_an_active_send_marker() {
        use std::sync::mpsc;

        struct BlockingSender {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl Sender for BlockingSender {
            fn send_text(
                &self,
                _chat: &str,
                _kind: Option<RoomKind>,
                _text: &str,
            ) -> Result<(), KakaoError> {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                Ok(())
            }
        }

        let fx = Fixture::new(true);
        let path = fx.write_pending("lock-1", &valid_request("lock-1", "Lantern Society"));
        let marker = marker_path(&fx.state_dir, "lock-1");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let sender = std::sync::Arc::new(BlockingSender {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let config = fx.config.clone();
        let sync_root = fx.sync_root.clone();
        let pending = path.clone();
        let state_dir = fx.state_dir.clone();
        let first_sender = sender.clone();
        let first = std::thread::spawn(move || {
            process_one(
                &config,
                &sync_root,
                &pending,
                &fresh_chats(),
                first_sender.as_ref(),
                &state_dir,
                future_now(),
            )
        });

        if entered_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            let _ = release_tx.send(());
            let _ = first.join();
            panic!("first processor did not enter the fake send");
        }
        let second = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            sender.as_ref(),
            &fx.state_dir,
            future_now(),
        );
        settle_interrupted_sends(&fx.sync_root, &fx.state_dir);
        let marker_remained_during_send = marker.exists();
        let done_during_send = fx.done("lock-1");
        release_tx.send(()).unwrap();
        let first = first.join().unwrap();

        assert!(matches!(second, QueueOutcome::Deferred(_)), "{second:?}");
        assert!(
            marker_remained_during_send,
            "second pass removed the active marker"
        );
        assert!(
            done_during_send.is_none(),
            "second pass wrote a premature final result"
        );
        assert_eq!(first, QueueOutcome::Sent);
        assert_eq!(fx.done("lock-1").unwrap()["result"]["ok"], true);
        assert!(!marker.exists());
    }

    /// A relay that stopped mid-send left its marker and the pending copy:
    /// the next pass writes a final failed record and sends nothing, whether
    /// the start-of-pass sweep or the request itself finds the marker.
    #[test]
    fn a_send_cut_off_by_a_relay_stop_is_archived_failed_and_never_sent() {
        for sweep in [true, false] {
            let fx = Fixture::new(true);
            let sender = MockSender::new();
            let path = fx.write_pending("fly-2", &valid_request("fly-2", "Lantern Society"));
            let marker = marker_path(&fx.state_dir, "fly-2");
            crate::atomic_file::write_atomic(
                &marker,
                valid_request("fly-2", "Lantern Society").as_bytes(),
            )
            .unwrap();

            if sweep {
                settle_interrupted_sends(&fx.sync_root, &fx.state_dir);
                assert!(!path.exists(), "the pending copy is archived");
                let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
                assert!(log.contains("cut off by a relay stop mid-send"), "{log}");
            } else {
                let outcome = process_one(
                    &fx.config,
                    &fx.sync_root,
                    &path,
                    &fresh_chats(),
                    &sender,
                    &fx.state_dir,
                    future_now(),
                );
                assert_eq!(outcome, QueueOutcome::Failed(STOPPED_MID_SEND.to_string()));
                assert!(!path.exists());
            }
            let done = fx.done("fly-2").unwrap();
            assert_eq!(done["result"]["ok"], false, "sweep {sweep}");
            assert!(done["result"]["error"]
                .as_str()
                .unwrap()
                .contains("may or may not have been sent"));
            assert_eq!(done["chat"], "Lantern Society");
            assert!(!marker.exists());
            assert!(sender.texts.lock().unwrap().is_empty());
        }
    }

    /// A marker whose final record is already there (the relay stopped
    /// after writing it) is just removed; the record stands.
    #[test]
    fn a_marker_behind_a_final_record_is_only_removed() {
        let fx = Fixture::new(true);
        fs::write(
            fx.sync_root.join("outbox/done/fly-4.json"),
            r#"{"id":"fly-4","result":{"ok":true,"error":null,"sent_at":"2026-03-15T10:00:00+09:00"}}"#,
        )
        .unwrap();
        let marker = marker_path(&fx.state_dir, "fly-4");
        crate::atomic_file::write_atomic(&marker, b"{}").unwrap();
        settle_interrupted_sends(&fx.sync_root, &fx.state_dir);
        assert!(!marker.exists());
        assert_eq!(fx.done("fly-4").unwrap()["result"]["ok"], true);
    }

    /// Without the marker there is no send: the request stays pending, with
    /// the reason logged, and done/ stays empty.
    #[cfg(unix)]
    #[test]
    fn no_in_flight_marker_means_no_send() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("fly-3", &valid_request("fly-3", "Lantern Society"));
        let markers = fx.state_dir.join("send-inflight");
        fs::create_dir_all(&markers).unwrap();
        fs::set_permissions(&markers, fs::Permissions::from_mode(0o555)).unwrap();

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        fs::set_permissions(&markers, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(&outcome, QueueOutcome::Deferred(r) if r.contains("not sent, left pending")),
            "{outcome:?}"
        );
        assert!(path.exists(), "the request stays pending");
        assert!(fx.done("fly-3").is_none());
        assert!(sender.texts.lock().unwrap().is_empty());
        let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("cannot write the in-flight marker"), "{log}");
    }

    /// done/ only ever holds a final result: `ok` is true or false, never
    /// null, and the record keeps the readers' {ok, error, sent_at} shape.
    #[test]
    fn done_records_hold_only_final_results() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        for (id, chat) in [("fin-1", "Lantern Society"), ("fin-2", "Book Swap")] {
            let path = fx.write_pending(id, &valid_request(id, chat));
            process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh_chats(),
                &sender,
                &fx.state_dir,
                future_now(),
            );
            let result = fx.done(id).unwrap()["result"].clone();
            assert!(result["ok"].is_boolean(), "{id}: {result}");
            let mut keys: Vec<&str> = result
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort();
            assert_eq!(keys, ["error", "ok", "sent_at"], "{id}");
        }
    }

    /// The attachment check comes first: an attachment request fails as
    /// unsupported even for a room the allowlist or the scan would refuse.
    #[test]
    fn an_attachment_request_fails_as_unsupported_before_the_other_rails() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let failed_scan: FreshRooms = Err("no chat-list table".to_string());
        for (id, chat, fresh) in [
            ("att-a", "Book Swap", fresh_chats()),
            ("att-b", "Lantern Society", failed_scan),
        ] {
            let request = format!(
                r#"{{"schema":"kakao-send/v1","id":"{id}","chat":"{chat}","text":"see attached","attachment":"outbox/attachments/{id}.png"}}"#
            );
            let path = fx.write_pending(id, &request);
            let outcome = process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh,
                &sender,
                &fx.state_dir,
                future_now(),
            );
            assert!(
                matches!(&outcome, QueueOutcome::Failed(r) if r.contains("attachments are not supported")),
                "{id}: {outcome:?}"
            );
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    // ---------------------------------------------------------------------
    // The pre-pass, the recorded outcome, the marker mode

    /// Counts of the guard and scan calls `run_queue` made.
    fn queue_pass(
        fx: &Fixture,
        sender: &dyn Sender,
        guard: Result<bool, String>,
        fresh: FreshRooms,
    ) -> (u32, u32) {
        let (mut guards, mut scans) = (0, 0);
        run_queue(
            &fx.config,
            sender,
            &fx.state_dir,
            future_now(),
            || {
                guards += 1;
                guard.clone()
            },
            || {
                scans += 1;
                fresh
            },
        );
        (guards, scans)
    }

    #[test]
    fn dispatch_rechecks_pending_receipts_and_markers_after_the_scan() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        for id in [
            "removed",
            "changed",
            "unreadable",
            "receipt",
            "marker",
            "stable",
        ] {
            fx.write_pending(id, &valid_request(id, "Lantern Society"));
        }
        let pending = fx.sync_root.join("outbox/pending");
        let replacement = valid_request("changed", "Lantern Society").replace("other-mac", "new");
        run_queue(
            &fx.config,
            &sender,
            &fx.state_dir,
            future_now(),
            || Ok(false),
            || {
                fs::remove_file(pending.join("removed.json")).unwrap();
                fx.write_pending("changed", &replacement);
                fs::remove_file(pending.join("unreadable.json")).unwrap();
                fs::create_dir(pending.join("unreadable.json")).unwrap();
                fs::write(
                    fx.sync_root.join("outbox/done/receipt.json"),
                    success_receipt("receipt"),
                )
                .unwrap();
                crate::atomic_file::write_atomic_private(
                    &marker_path(&fx.state_dir, "marker"),
                    valid_request("marker", "Lantern Society").as_bytes(),
                )
                .unwrap();
                fresh_chats()
            },
        );
        assert!(fx.done("removed").is_none());
        assert!(fx.done("unreadable").is_none());
        assert!(pending.join("unreadable.json").is_dir());
        fs::remove_dir(pending.join("unreadable.json")).unwrap();
        assert_eq!(fx.done("stable").unwrap()["result"]["ok"], true);
        assert_eq!(
            fx.done("receipt").unwrap().to_string(),
            success_receipt("receipt")
        );
        assert_eq!(
            fx.done("marker").unwrap()["result"]["error"],
            STOPPED_MID_SEND
        );
        assert_eq!(fx.done("changed").unwrap()["result"]["ok"], false);
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
        assert_eq!(
            fs::read_to_string(pending.join("changed.json")).unwrap(),
            replacement
        );
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
    }

    #[test]
    fn replacements_during_a_send_survive_cleanup_and_restart() {
        struct ReplacingSender<'a>(&'a Fixture, std::cell::Cell<u32>);
        impl Sender for ReplacingSender<'_> {
            fn send_text(&self, _: &str, _: Option<RoomKind>, _: &str) -> Result<(), KakaoError> {
                self.1.set(self.1.get() + 1);
                for id in ["first", "later"] {
                    self.0.write_pending(id, &valid_request(id, "Book Swap"));
                }
                Err(KakaoError::Failed("[SEND_UNVERIFIED] synthetic".into()))
            }
        }
        let fx = Fixture::new(true);
        let sender = ReplacingSender(&fx, std::cell::Cell::new(0));
        for id in ["first", "later"] {
            fx.write_pending(id, &valid_request(id, "Lantern Society"));
        }
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (1, 1));
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
        assert_eq!(sender.1.get(), 1);
        for (id, reason) in [("first", "SEND_UNVERIFIED"), ("later", "ID conflict")] {
            let path = fx.sync_root.join(format!("outbox/pending/{id}.json"));
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                valid_request(id, "Book Swap")
            );
            let record = fx.done(id).unwrap();
            assert_eq!(record["chat"], "Lantern Society");
            assert!(record["result"]["error"].as_str().unwrap().contains(reason));
        }
        let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("ID conflict"));
    }

    #[test]
    fn recovery_preserves_a_conflicting_pending_copy() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let id = "interrupted";
        let replacement = valid_request(id, "Lantern Society");
        let path = fx.write_pending(id, &replacement);
        crate::atomic_file::write_atomic_private(
            &marker_path(&fx.state_dir, id),
            valid_request(id, "Book Swap").as_bytes(),
        )
        .unwrap();
        for _ in 0..2 {
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
            assert_eq!(fx.done(id).unwrap()["result"]["error"], STOPPED_MID_SEND);
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    fn age_request(id: &str, at: Option<&str>) -> String {
        let mut request = serde_json::json!({
            "schema": "kakao-send/v1", "id": id, "chat": "Lantern Society", "text": "fixture"
        });
        if let Some(at) = at {
            request["requested_at"] = serde_json::json!(at);
        }
        request.to_string()
    }

    fn age_clock() -> SystemTime {
        state::parse_rfc3339("2099-01-01T00:01:00Z")
            .unwrap()
            .try_into()
            .unwrap()
    }

    #[test]
    fn age_limit_checks_instants_and_refuses_missing_invalid_or_future_times() {
        let mut fx = Fixture::new(true);
        let sender = MockSender::new();
        fx.config.send.max_age_seconds = Some(60);
        for (id, at, error) in [
            ("fresh", Some("2099-01-01T00:00:01Z"), None),
            ("offset", Some("2099-01-01T09:00:01+09:00"), None),
            ("equal", Some("2099-01-01T00:00:00Z"), Some("expired")),
            ("older", Some("2098-12-31T23:59:59Z"), Some("expired")),
            ("future", Some("2099-01-01T00:01:00.001Z"), Some("future")),
            ("missing", None, Some("missing requested_at")),
            ("bad", Some("bad"), Some("invalid requested_at")),
            (
                "compact",
                Some("20990101T000001Z"),
                Some("invalid requested_at"),
            ),
            (
                "short",
                Some("2099-01-01T00:01Z"),
                Some("invalid requested_at"),
            ),
            (
                "zone",
                Some("2099-01-01T00:00:01Z[UTC]"),
                Some("invalid requested_at"),
            ),
            (
                "local",
                Some("2099-01-01T00:00:01"),
                Some("invalid requested_at"),
            ),
        ] {
            fx.write_pending(id, &age_request(id, at));
            run_queue(
                &fx.config,
                &sender,
                &fx.state_dir,
                age_clock(),
                || {
                    assert!(error.is_none(), "{id}");
                    Ok(false)
                },
                fresh_chats,
            );
            let done = fx.done(id).unwrap();
            assert_eq!(done["result"]["ok"], error.is_none(), "{id}");
            if let Some(reason) = error {
                assert!(done["result"]["error"].as_str().unwrap().contains(reason));
            }
        }
        assert_eq!(sender.texts.lock().unwrap().len(), 2);
        fx.config.send.max_age_seconds = None;
        fx.write_pending("legacy", &age_request("legacy", None));
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (1, 1));
        assert_eq!(sender.texts.lock().unwrap().len(), 3);
    }

    #[test]
    fn age_is_checked_after_a_pause_and_again_after_a_slow_scan() {
        let mut fx = Fixture::new(true);
        fx.config.send.max_age_seconds = Some(60);
        let sender = MockSender::new();
        let clock = std::cell::Cell::new(age_clock());
        let pass = || {
            run_queue_with_current_config(
                &fx.config,
                &sender,
                &fx.state_dir,
                || clock.get(),
                || Ok(false),
                || {
                    clock.set(clock.get() + Duration::from_secs(1));
                    fresh_chats()
                },
                || Ok(fx.config.clone()),
            )
        };
        state::set_paused(&fx.state_dir, true).unwrap();
        fx.write_pending(
            "paused",
            &age_request("paused", Some("2099-01-01T00:00:01Z")),
        );
        pass();
        assert!(fx.done("paused").is_none());
        clock.set(clock.get() + Duration::from_secs(1));
        state::set_paused(&fx.state_dir, false).unwrap();
        fx.write_pending("scan", &age_request("scan", Some("2099-01-01T00:00:02Z")));
        fx.write_pending("fresh", &age_request("fresh", Some("2099-01-01T00:00:03Z")));
        pass();
        pass();
        for id in ["paused", "scan"] {
            assert!(fx.done(id).unwrap()["result"]["error"]
                .as_str()
                .unwrap()
                .contains("expired"));
        }
        assert_eq!(fx.done("fresh").unwrap()["result"]["ok"], true);
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn age_refusal_survives_a_failed_receipt_and_a_restart_without_the_limit() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new(true);
        fx.config.send.max_age_seconds = Some(60);
        let sender = MockSender::new();
        fx.write_pending(
            "expired",
            &age_request("expired", Some("2099-01-01T00:00:00Z")),
        );
        let done = fx.sync_root.join("outbox/done");
        fs::set_permissions(&done, fs::Permissions::from_mode(0o555)).unwrap();
        run_queue(
            &fx.config,
            &sender,
            &fx.state_dir,
            age_clock(),
            || Ok(false),
            fresh_chats,
        );
        fs::set_permissions(&done, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fx.done("expired").is_none());
        assert!(marker_path(&fx.state_dir, "expired").exists());
        fx.config.send.max_age_seconds = None;
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
        assert!(fx.done("expired").unwrap()["result"]["error"]
            .as_str()
            .unwrap()
            .contains("expired"));
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn dispatch_rechecks_enabled_and_send_allowed_after_the_scan() {
        for (id, enabled, send_allowed, kind) in [
            ("disabled", false, true, None),
            ("denied", true, false, None),
            ("changed", true, true, Some(RoomKind::Group)),
        ] {
            let fx = Fixture::new(true);
            let sender = MockSender::new();
            let mut current = fx.config.clone();
            current.chats[0].enabled = enabled;
            current.chats[0].send_allowed = send_allowed;
            current.chats[0].kind = kind;
            let path = fx.write_pending(id, &valid_request(id, "Lantern Society"));

            run_queue_with_current_config(
                &fx.config,
                &sender,
                &fx.state_dir,
                future_now,
                || Ok(false),
                fresh_chats,
                || Ok(current.clone()),
            );

            assert!(!path.exists(), "the refusal must be terminal");
            let done = fx.done(id).expect("terminal refusal is archived");
            assert_eq!(done["result"]["ok"], false);
            assert!(done["result"]["error"]
                .as_str()
                .unwrap()
                .contains("no longer"));
            assert!(sender.texts.lock().unwrap().is_empty());
            assert!(!marker_path(&fx.state_dir, id).exists());
        }
    }

    #[test]
    fn dispatch_leaves_pending_when_master_switch_turns_off_after_the_scan() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let mut current = fx.config.clone();
        current.send.enabled = false;
        let path = fx.write_pending(
            "master-off",
            &valid_request("master-off", "Lantern Society"),
        );

        run_queue_with_current_config(
            &fx.config,
            &sender,
            &fx.state_dir,
            future_now,
            || Ok(false),
            fresh_chats,
            || Ok(current.clone()),
        );

        assert!(path.exists(), "master-off leaves the request pending");
        assert!(fx.done("master-off").is_none());
        assert!(sender.texts.lock().unwrap().is_empty());
        assert!(!marker_path(&fx.state_dir, "master-off").exists());
    }

    #[test]
    fn pending_results_are_refused_before_any_ui_work() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        for (id, result) in [
            ("claimed", serde_json::json!({"ok": true})),
            ("empty", serde_json::Value::Null),
        ] {
            let mut request: serde_json::Value =
                serde_json::from_str(&valid_request(id, "Lantern Society")).unwrap();
            request["result"] = result;
            fx.write_pending(id, &request.to_string());
        }
        let calls = queue_pass(&fx, &sender, Ok(false), fresh_chats());
        assert_eq!(sender.texts.lock().unwrap().len(), 0);
        assert_eq!(calls, (0, 0));
        for id in ["claimed", "empty"] {
            let done = fx.done(id).unwrap();
            assert_eq!(done["result"]["ok"], false);
            assert!(done["result"]["error"].as_str().unwrap().contains("result"));
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn refusals_survive_an_archive_outage_and_changed_eligibility() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new(true);
        let sender = MockSender::new();
        let done = fx.sync_root.join("outbox/done");
        fs::set_permissions(&done, fs::Permissions::from_mode(0o555)).unwrap();
        fx.write_pending("ambiguous", &valid_request("ambiguous", "Lantern Society"));
        fx.write_pending("denied", &valid_request("denied", "Book Swap"));
        fx.write_pending("copy", &valid_request("other", "Lantern Society"));
        fx.write_pending("array", "[1]");
        let scan = Ok(vec![("Lantern Society".into(), true)]);
        let calls = queue_pass(&fx, &sender, Ok(false), scan);
        let retry = queue_pass(&fx, &sender, Ok(false), fresh_chats());
        fs::set_permissions(&done, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(calls, (1, 1));
        assert_eq!(retry, (0, 0));
        let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("recorded failure") && !log.contains("Delivery is uncertain"));
        assert_eq!(pending_files(&fx.sync_root).len(), 4);

        // A new pass could send both requests if it evaluated them again.
        fx.config.chats.push(crate::config::ChatConfig {
            name: "Book Swap".into(),
            ..fx.config.chats[0].clone()
        });
        for _ in 0..2 {
            let calls = queue_pass(&fx, &sender, Ok(false), fresh_chats());
            assert_eq!(sender.texts.lock().unwrap().len(), 0);
            assert_eq!(calls, (0, 0));
        }
        for (id, reason) in [
            ("ambiguous", "ambiguous in the fresh"),
            ("denied", "send_allowed"),
            ("copy", "does not match"),
            ("array", "schema"),
        ] {
            let done = fx.done(id).unwrap();
            assert_eq!(done["result"]["ok"], false);
            assert!(done["result"]["error"].as_str().unwrap().contains(reason));
            assert!(!marker_path(&fx.state_dir, id).exists());
        }
        assert_eq!(fx.done("array").unwrap()["request"], serde_json::json!([1]));
        assert!(fx.done("other").is_none());
        assert!(pending_files(&fx.sync_root).is_empty());
    }

    #[test]
    fn partial_receipts_preserve_pending_and_recovery_files() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let request = valid_request("receipt", "Lantern Society");
        let pending = fx.write_pending("receipt", &request);
        let marker = marker_path(&fx.state_dir, "receipt");
        let done = fx.sync_root.join("outbox/done/receipt.json");
        let at = "2026-03-15T10:00:00+09:00";
        for result in [
            serde_json::json!({"ok": true}),
            serde_json::json!({"ok": false, "error": "refused"}),
            serde_json::json!({"ok": true, "sent_at": at}),
            serde_json::json!({"ok": true, "error": null, "sent_at": 1}),
            serde_json::json!({"ok": true, "error": null, "sent_at": "invalid"}),
            serde_json::json!({"ok": true, "error": "refused", "sent_at": at}),
            serde_json::json!({"ok": false, "error": null, "sent_at": at}),
            serde_json::json!({"ok": false, "error": 42, "sent_at": at}),
            serde_json::json!({"ok": "yes", "error": null, "sent_at": at}),
        ] {
            let receipt = serde_json::json!({"id": "receipt", "result": result}).to_string();
            fs::write(&done, &receipt).unwrap();
            for with_marker in [false, true] {
                if with_marker {
                    crate::atomic_file::write_atomic_private(&marker, request.as_bytes()).unwrap();
                }
                assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
                assert_eq!(fs::read_to_string(&pending).unwrap(), request);
                assert_eq!(fs::read_to_string(&done).unwrap(), receipt);
                if with_marker {
                    assert_eq!(fs::read_to_string(&marker).unwrap(), request);
                }
            }
            fs::remove_file(&done).unwrap();
            crate::atomic_file::write_atomic_private(&marker, receipt.as_bytes()).unwrap();
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert_eq!(fs::read_to_string(&pending).unwrap(), request);
            assert_eq!(fs::read_to_string(&marker).unwrap(), receipt);
            assert!(!done.exists());
            fs::remove_file(&marker).unwrap();
        }
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn oversized_receipts_are_deferred_even_if_the_json_is_valid() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let req = fx.write_pending("large", &valid_request("large", "Lantern Society"));
        let done = fx.sync_root.join("outbox/done/large.json");
        let marker = marker_path(&fx.state_dir, "large");
        let mut record = success_receipt("large").into_bytes();
        record.resize(8 * 1024 * 1024 + 1, b' ');
        for file in [&done, &marker] {
            crate::atomic_file::write_atomic_private(file, &record).unwrap();
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert!(req.exists() && file.exists());
            fs::remove_file(file).unwrap();
            assert!(!done.exists());
        }
        // The same receipt at the limit is valid and clears the stale copy.
        record.pop();
        fs::write(&done, &record).unwrap();
        assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
        assert!(!req.exists() && done.exists());
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn an_unusable_final_record_blocks_dispatch_without_consuming_the_request() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("blocked", &valid_request("blocked", "Lantern Society"));
        let done = fx.sync_root.join("outbox/done/blocked.json");
        let check = || {
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert!(path.exists());
        };
        fs::create_dir(&done).unwrap();
        check();
        fs::remove_dir(&done).unwrap();
        fs::write(&done, "{}").unwrap();
        check();
        fs::remove_file(&done).unwrap();
        let marker = marker_path(&fx.state_dir, "blocked");
        for invalid in [
            b"[]".as_slice(),
            br#"{"schema":"kakao-send/v1","id":"blocked","chat":"A","text":"hi","result":null}"#,
            br#"{"schema":"kakao-send/v1","id":"blocked","chat":"A","text":"hi","result":{"ok":"yes"}}"#,
            b"{}",
            br#"{"schema":"kakao-send/v1","id":"other","chat":"A","text":"hello"}"#,
            br#"{"schema":"kakao-send/v1","id":"blocked","chat":"A"}"#,
        ] {
            crate::atomic_file::write_atomic_private(&marker, invalid).unwrap();
            check();
            assert_eq!(fs::read(&marker).unwrap(), invalid);
            assert!(!done.exists());
        }
        #[cfg(unix)]
        {
            fs::remove_file(&marker).unwrap();
            std::os::unix::fs::symlink(&path, &marker).unwrap();
            check();
            assert!(marker.is_symlink());
            assert!(!done.exists());
        }
        let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("Delivery is uncertain") && !log.contains("not sent"));
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_can_still_be_archived_when_private_storage_is_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("restricted", &valid_request("restricted", "Book Swap"));
        let markers = fx.state_dir.join("send-inflight");
        let done = fx.sync_root.join("outbox/done");
        fs::create_dir_all(&markers).unwrap();
        for dir in [&markers, &done] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let attempt = || {
            process_one(
                &fx.config,
                &fx.sync_root,
                &path,
                &fresh_chats(),
                &sender,
                &fx.state_dir,
                future_now(),
            )
        };
        let both_blocked = attempt();
        fs::set_permissions(&done, fs::Permissions::from_mode(0o755)).unwrap();
        let pending = path.exists();
        let fallback = attempt();
        fs::set_permissions(&markers, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(pending);
        assert!(
            matches!(both_blocked, QueueOutcome::Deferred(reason) if reason.contains("pending"))
        );
        assert!(
            matches!(fallback, QueueOutcome::Failed(reason) if reason.contains("send_allowed"))
        );
        assert_eq!(fx.done("restricted").unwrap()["result"]["ok"], false);
        assert!(!path.exists());
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn busy_queue_is_logged_once_per_state_folder_until_reacquired() {
        let one = Fixture::new(true);
        let two = Fixture::new(true);
        let pass = |fx: &Fixture| {
            assert_eq!(
                queue_pass(fx, &MockSender::new(), Ok(false), fresh_chats()),
                (0, 0)
            );
        };
        let lines = |fx: &Fixture| {
            fs::read_to_string(fx.state_dir.join("relay.log"))
                .unwrap_or_default()
                .matches("send queue is already processing")
                .count()
        };
        let held = try_queue_lock(&one.state_dir).unwrap().unwrap();
        let _other = try_queue_lock(&two.state_dir).unwrap().unwrap();
        pass(&one);
        pass(&two);
        pass(&one);
        assert_eq!((lines(&one), lines(&two)), (1, 1));
        let log = fs::read_to_string(one.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("pending requests") && log.contains("next pass"));
        drop(held);
        pass(&one);
        let _again = try_queue_lock(&one.state_dir).unwrap().unwrap();
        pass(&one);
        pass(&two);
        assert_eq!((lines(&one), lines(&two)), (2, 1));
    }

    #[test]
    fn ending_a_pass_unlocks_even_if_a_descriptor_is_still_open() {
        let fx = Fixture::new(true);
        let lock = try_queue_lock(&fx.state_dir).unwrap().unwrap();
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(try_queue_lock(&fx.state_dir).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn another_queue_pass_cannot_dispatch_a_screened_request_during_the_scan() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        fx.write_pending("scan-race", &valid_request("scan-race", "Lantern Society"));
        run_queue(
            &fx.config,
            &sender,
            &fx.state_dir,
            future_now(),
            || Ok(false),
            || {
                // The request has passed screening, but there is no marker yet.
                std::thread::scope(|s| {
                    s.spawn(|| queue_pass(&fx, &sender, Ok(false), fresh_chats()))
                        .join()
                        .unwrap();
                });
                fresh_chats()
            },
        );
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
        assert_eq!(fx.done("scan-race").unwrap()["result"]["ok"], true);
        assert!(try_queue_lock(&fx.state_dir).unwrap().is_some());
    }

    #[test]
    fn a_pending_rename_during_the_fresh_scan_holds_the_request() {
        for during_scan in [true, false] {
            let fx = Fixture::new(true);
            let sender = MockSender::new();
            let id = "rename-hold";
            let request = valid_request(id, "Lantern Society");
            let path = fx.write_pending(id, &request);
            let journal = fx.state_dir.join(crate::room_rename::JOURNAL);
            // Another relay can start a rename while this pass scans or
            // reloads the configuration, after the scheduler's last check.
            run_queue_with_current_config(
                &fx.config,
                &sender,
                &fx.state_dir,
                future_now,
                || Ok(false),
                || {
                    if during_scan {
                        fs::write(&journal, "{}").unwrap();
                    }
                    fresh_chats()
                },
                || {
                    if !during_scan {
                        fs::write(&journal, "{}").unwrap();
                    }
                    Ok(fx.config.clone())
                },
            );
            assert!(sender.texts.lock().unwrap().is_empty());
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert_eq!(fs::read_to_string(path).unwrap(), request);
            assert!(fx.done(id).is_none());
            assert!(!marker_path(&fx.state_dir, id).exists());

            fs::remove_file(journal).unwrap();
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (1, 1));
            assert_eq!(queue_pass(&fx, &sender, Ok(false), fresh_chats()), (0, 0));
            assert_eq!(sender.texts.lock().unwrap().len(), 1);
            assert_eq!(fx.done(id).unwrap()["result"]["ok"], true);
        }
    }

    #[test]
    fn a_pause_during_the_fresh_scan_leaves_queued_requests_pending() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("req-pause", &valid_request("req-pause", "Lantern Society"));
        run_queue(
            &fx.config,
            &sender,
            &fx.state_dir,
            future_now(),
            || Ok(false),
            || {
                state::set_paused(&fx.state_dir, true).unwrap();
                fresh_chats()
            },
        );
        assert!(path.exists());
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    fn attachment_request(id: &str) -> String {
        format!(
            r#"{{"schema":"kakao-send/v1","id":"{id}","chat":"Lantern Society","text":"see attached","attachment":"outbox/attachments/{id}.png"}}"#
        )
    }

    /// An attachment-only queue never drives KakaoTalk: no guard, no scan,
    /// no send, and the request is archived as failed.
    #[test]
    fn an_attachment_only_queue_makes_no_ui_call() {
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("only-att", &attachment_request("only-att"));

        let calls = queue_pass(&fx, &sender, Ok(false), fresh_chats());

        assert_eq!(calls, (0, 0), "guard and scan calls");
        assert!(!path.exists());
        let done = fx.done("only-att").unwrap();
        assert_eq!(done["result"]["ok"], false);
        assert!(done["result"]["error"]
            .as_str()
            .unwrap()
            .contains("attachments are not supported"));
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn queue_waits_for_export_ui_to_close_and_sends_with_the_marker_still_present() {
        use std::os::unix::fs::PermissionsExt;
        struct Scripts;
        impl crate::kakao_window::ScriptRunner for Scripts {
            fn run_osascript(&self, _: &str) -> Result<String, String> {
                Ok("0".into())
            }
        }
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let dir = fx.state_dir.join("exports");
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("example.pending");
        fs::write(&marker, "Example Room").unwrap();
        let driver = fx.state_dir.join("fake-driver");
        fs::write(
            &driver,
            r#"#!/bin/sh
echo "$1" >> "$0.calls"
case "$1" in
  export-check) cat "$0.check" ;;
  tab) echo '{"tab":"chats"}' ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&driver, fs::Permissions::from_mode(0o700)).unwrap();
        let client = KakaoClient::new(driver.clone());
        let request = fx.write_pending("waiting", &valid_request("waiting", "Lantern Society"));
        let pass = || {
            run_queue(
                &fx.config,
                &sender,
                &fx.state_dir,
                future_now(),
                || queue_input_guard(&client, &fx.state_dir, &Scripts),
                fresh_chats,
            )
        };
        for reply in ["unreadable", r#"{"clear":false}"#] {
            fs::write(driver.with_extension("check"), reply).unwrap();
            pass();
            assert!(request.exists() && fx.done("waiting").is_none());
            assert!(sender.texts.lock().unwrap().is_empty());
            assert!(fs::read_to_string(fx.state_dir.join("relay.log"))
                .unwrap()
                .contains("Example Room"));
        }
        fs::write(driver.with_extension("check"), r#"{"clear":true}"#).unwrap();
        pass();
        assert!(marker.exists() && !request.exists());
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
        assert_eq!(
            fs::read_to_string(driver.with_extension("calls"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["export-check", "export-check", "export-check", "tab"]
        );
    }

    /// In a mixed queue the attachment request fails as unsupported even
    /// when the guard or the scan then fails; the text request stays
    /// pending on a guard failure and fails rail 2 on a scan failure.
    #[test]
    fn a_mixed_queue_fails_the_attachment_request_whatever_the_ui_does() {
        for guard_fails in [true, false] {
            let fx = Fixture::new(true);
            let sender = MockSender::new();
            let attached = fx.write_pending("mix-att", &attachment_request("mix-att"));
            let text = fx.write_pending("mix-txt", &valid_request("mix-txt", "Lantern Society"));
            let guard = if guard_fails {
                Err("missing main KakaoTalk window".to_string())
            } else {
                Ok(false)
            };

            let calls = queue_pass(&fx, &sender, guard, Err("no chat-list table".to_string()));

            assert_eq!(
                calls,
                (1, u32::from(!guard_fails)),
                "guard fails: {guard_fails}"
            );
            assert!(!attached.exists());
            assert!(fx.done("mix-att").unwrap()["result"]["error"]
                .as_str()
                .unwrap()
                .contains("attachments are not supported"));
            if guard_fails {
                assert!(text.exists(), "the text request waits for a usable window");
                assert!(fx.done("mix-txt").is_none());
            } else {
                let error = fx.done("mix-txt").unwrap()["result"]["error"].clone();
                assert!(
                    error.as_str().unwrap().contains("fresh chats scan failed"),
                    "{error}"
                );
            }
            assert!(sender.texts.lock().unwrap().is_empty());
        }
    }

    /// The driver's outcome is recorded in the marker before the final
    /// write: when that write fails, the next pass archives the recorded
    /// outcome (here a verified send, ok true) and sends nothing again.
    #[cfg(unix)]
    #[test]
    fn a_recorded_outcome_survives_a_failed_final_write() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new(true);
        let sender = MockSender::new();
        let path = fx.write_pending("rec-1", &valid_request("rec-1", "Lantern Society"));
        let done_dir = fx.sync_root.join("outbox/done");
        fs::set_permissions(&done_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let outcome = process_one(
            &fx.config,
            &fx.sync_root,
            &path,
            &fresh_chats(),
            &sender,
            &fx.state_dir,
            future_now(),
        );
        fs::set_permissions(&done_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(&outcome, QueueOutcome::Failed(r) if r.contains("cannot archive")),
            "{outcome:?}"
        );
        assert_eq!(sender.texts.lock().unwrap().len(), 1);
        let marker = marker_path(&fx.state_dir, "rec-1");
        let recorded: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&marker).unwrap()).unwrap();
        assert_eq!(recorded["result"]["ok"], true);

        settle_interrupted_sends(&fx.sync_root, &fx.state_dir);
        let done = fx.done("rec-1").unwrap();
        assert_eq!(done["result"]["ok"], true);
        assert!(done["result"]["error"].is_null());
        assert!(!path.exists() && !marker.exists());
        assert_eq!(sender.texts.lock().unwrap().len(), 1, "never sent again");
        let log = fs::read_to_string(fx.state_dir.join("relay.log")).unwrap();
        assert!(log.contains("had finished (ok: true)"), "{log}");
    }

    /// The marker holds the message text: owner-only.
    #[cfg(unix)]
    #[test]
    fn the_marker_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new(true);
        let marker = marker_path(&fx.state_dir, "own-1");
        write_marker(
            &marker,
            &serde_json::json!({"id": "own-1", "text": "private"}),
        )
        .unwrap();
        let mode = fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
